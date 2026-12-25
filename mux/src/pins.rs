//! Persistent pinned-tab registry with single-instance claim/release leases.
//!
//! Pinned tabs are stored in `<DATA_DIR>/pinned-tabs.json` (overrideable via
//! `WEZTERM_PINNED_TABS_PATH` for isolated tests). Each entry keeps a full
//! `TabState` snapshot (split layout, panes, cwd, titles, metadata, and
//! `agent.*` user vars including live model/effort) plus an optional `PinLease`
//! naming the live GUI instance/window/tab currently holding it.
//!
//! Lifecycle (model A — persistent pins with exclusive live leases):
//! * Pinning a tab writes/updates its entry with a live lease to that tab.
//! * Opening a new main window claims every *unconsumed* entry (`lease == None`
//!   or owning PID/tab no longer alive), restores them on the far left as
//!   `TabZone::Pinned`, and marks their leases claimed so a second window
//!   (`Ctrl+Shift+N`) never duplicates them.
//! * Closing a window or quitting snapshots the live pinned tabs and clears
//!   their leases back to `None` so the next launch consumes and restores them.
//! * Explicitly unpinning or confirming close of an individual pinned tab
//!   removes its entry permanently from the registry.

use crate::session::{
    restore_tab_into_window, snapshot_tab_state, write_json_atomic, AgentRestoreStagger, TabState,
    AGENT_RESTORE_STAGGER, MAX_AGENT_RESTORE_STAGGER_TOTAL,
};
use crate::tab::{TabId, TabZone};
use crate::window::{Window, WindowId};
use crate::Mux;
use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const PINS_VERSION: u32 = 1;
const PENDING_TAB_ID: TabId = usize::MAX;
static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinLease {
    pub pid: u32,
    pub instance_id: String,
    pub window_id: WindowId,
    pub tab_id: TabId,
    pub claimed_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinEntry {
    pub pin_id: String,
    pub order: usize,
    pub updated_at: String,
    pub tab: TabState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<PinLease>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinnedTabsFile {
    pub version: u32,
    #[serde(default)]
    pub pins: Vec<PinEntry>,
}

impl Default for PinnedTabsFile {
    fn default() -> Self {
        Self {
            version: PINS_VERSION,
            pins: Vec::new(),
        }
    }
}

pub fn generate_unique_id(prefix: &str) -> String {
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(now_ns);
    hasher.write_u64(seq);
    hasher.write_u32(pid);
    let rand = hasher.finish();
    format!("{prefix}-{pid:x}-{now_ns:x}-{seq:x}-{rand:016x}")
}

pub fn pinned_tabs_path() -> PathBuf {
    if let Ok(raw) = std::env::var("WEZTERM_PINNED_TABS_PATH") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    config::DATA_DIR.join("pinned-tabs.json")
}

pub fn is_quake_mode() -> bool {
    if config::configuration().quake.enabled {
        return true;
    }
    // Linux/macOS quake instances may launch with `--class org.wezfurlong.wezterm.quake`
    // without enabling the Windows-only hotkey dropdown config.
    let mut args = std::env::args();
    while let Some(arg) = args.next() {
        if arg == "--class" {
            if let Some(val) = args.next() {
                if val.to_ascii_lowercase().contains("quake") {
                    return true;
                }
            }
        } else if let Some(val) = arg.strip_prefix("--class=") {
            if val.to_ascii_lowercase().contains("quake") {
                return true;
            }
        }
    }
    false
}

pub fn skip_pin_restore_sentinel_path(pins_path: &Path) -> PathBuf {
    let parent = pins_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join("skip-pin-restore")
}

/// Returns true if a recent (<= 60s) one-shot `skip-pin-restore` sentinel file
/// exists beside `pins_path`, removing the file so subsequent launches restore
/// pins normally. Used by `wezterm-fork.py -Action Restart` (which launches the
/// GUI via Explorer shortcuts on Windows where env vars are not inherited).
fn consume_skip_pin_restore_sentinel(pins_path: &Path) -> bool {
    let sentinel = skip_pin_restore_sentinel_path(pins_path);
    let Ok(meta) = std::fs::symlink_metadata(&sentinel) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let fresh = meta
        .modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_some_and(|age| age <= std::time::Duration::from_secs(60));
    let _ = std::fs::remove_file(&sentinel);
    fresh
}

pub fn skip_pin_restore() -> bool {
    if is_quake_mode() {
        return true;
    }
    if let Ok(val) = std::env::var("WEZTERM_SKIP_PIN_RESTORE") {
        if matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        ) {
            return true;
        }
    }
    consume_skip_pin_restore_sentinel(&pinned_tabs_path())
}

struct PinLockGuard {
    file: File,
}

impl PinLockGuard {
    fn acquire(path: &Path) -> Result<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        config::create_user_owned_dirs(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        let mut lock_os = path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("opening pin lock {}", lock_path.display()))?;
        file.lock()
            .with_context(|| format!("locking {}", lock_path.display()))?;
        Ok(Self { file })
    }
}

impl Drop for PinLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

fn read_pins_file(path: &Path) -> Result<PinnedTabsFile> {
    let parse_one = |candidate: &Path| -> Result<Option<PinnedTabsFile>> {
        match std::fs::read(candidate) {
            Ok(bytes) if bytes.is_empty() => Ok(None),
            Ok(bytes) => {
                let parsed: PinnedTabsFile = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parsing {}", candidate.display()))?;
                Ok(Some(parsed))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("reading {}", candidate.display())),
        }
    };
    match parse_one(path) {
        Ok(Some(parsed)) => Ok(parsed),
        Ok(None) => {
            let bak = backup_path_for(path);
            match parse_one(&bak) {
                Ok(Some(parsed)) => {
                    log::warn!("recovered pinned tabs from backup {}", bak.display());
                    Ok(parsed)
                }
                _ => Ok(PinnedTabsFile::default()),
            }
        }
        Err(err) => {
            let bak = backup_path_for(path);
            match parse_one(&bak) {
                Ok(Some(parsed)) => {
                    log::warn!(
                        "pinned tabs {} unreadable ({err:#}); recovered from backup {}",
                        path.display(),
                        bak.display()
                    );
                    Ok(parsed)
                }
                _ => {
                    log::warn!(
                        "pinned tabs {} unreadable ({err:#}) and no valid backup; starting empty",
                        path.display()
                    );
                    Ok(PinnedTabsFile::default())
                }
            }
        }
    }
}

fn write_pins_file(path: &Path, data: &PinnedTabsFile) -> Result<()> {
    write_json_atomic(path, data, "pinned tabs")
}

#[cfg(target_os = "linux")]
fn is_linux_zombie(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    let Some(close_paren) = stat.rfind(')') else {
        return false;
    };
    let state = stat[close_paren + 1..]
        .trim_start()
        .as_bytes()
        .first()
        .copied();
    matches!(state, Some(b'Z' | b'X' | b'x'))
}

#[cfg(not(target_os = "linux"))]
fn is_linux_zombie(_pid: u32) -> bool {
    false
}

pub(crate) fn is_foreign_wezterm_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if is_linux_zombie(pid) {
        return false;
    }
    let Some(exe) = procinfo::LocalProcessInfo::executable_path(pid) else {
        return false;
    };
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.to_ascii_lowercase().contains("wezterm")
}

fn entry_lease_is_alive(mux: &Mux, entry: &PinEntry) -> bool {
    let Some(lease) = &entry.lease else {
        return false;
    };
    if lease.instance_id == mux.instance_id() {
        if lease.tab_id == PENDING_TAB_ID {
            return mux.get_window(lease.window_id).is_some();
        }
        if mux.window_containing_tab(lease.tab_id) != Some(lease.window_id) {
            return false;
        }
        let Some(tab) = mux.get_tab(lease.tab_id) else {
            return false;
        };
        return tab.get_zone() == TabZone::Pinned
            && tab.get_pin_id().as_deref() == Some(entry.pin_id.as_str());
    }
    is_foreign_wezterm_pid_alive(lease.pid)
}

fn normalize_orders(pins: &mut [PinEntry]) {
    pins.sort_by_key(|entry| entry.order);
    for (idx, entry) in pins.iter_mut().enumerate() {
        entry.order = idx;
    }
}

impl Mux {
    /// Cached per-Mux check of whether startup auto-restore / crash promotion
    /// should be skipped (Quake mode, `WEZTERM_SKIP_PIN_RESTORE`, or the
    /// one-shot `<DATA_DIR>/skip-pin-restore` sentinel written by controlled
    /// `-Action Restart`). Cached once per `Mux` so both `pins` and
    /// `closed_tabs` observe the same decision without racing to consume the
    /// sentinel file.
    pub fn startup_skip_restore_active(&self) -> bool {
        let mut cached = self.startup_skip_restore.lock();
        if let Some(val) = *cached {
            return val;
        }
        let val = skip_pin_restore();
        *cached = Some(val);
        val
    }

    /// Claim all currently unconsumed pins from `pinned-tabs.json` and restore
    /// them into `window_id` on the far left (`TabZone::Pinned`), preserving
    /// the window's active tab.
    pub async fn claim_unconsumed_pins_into_window(&self, window_id: WindowId) -> Result<usize> {
        if self.startup_skip_restore_active() {
            return Ok(0);
        }
        let path = pinned_tabs_path();
        self.claim_unconsumed_pins_into_window_at(window_id, &path)
            .await
    }

    pub async fn claim_unconsumed_pins_into_window_at(
        &self,
        window_id: WindowId,
        path: &Path,
    ) -> Result<usize> {
        if self.get_window(window_id).is_none() {
            return Ok(0);
        }
        let now_str = Utc::now().to_rfc3339();
        let pid = std::process::id();
        let instance_id = self.instance_id().to_string();

        // Phase 1: lock, select all unconsumed entries, and reserve their leases
        // atomically so no concurrent launch can claim the same pins.
        let claimed: Vec<PinEntry> = {
            let _lock = PinLockGuard::acquire(path)?;
            let mut file = read_pins_file(path)?;
            if file.pins.is_empty() {
                return Ok(0);
            }
            normalize_orders(&mut file.pins);
            let mut to_claim = Vec::new();
            let mut changed = false;
            for entry in &mut file.pins {
                if !entry_lease_is_alive(self, entry) {
                    entry.lease = Some(PinLease {
                        pid,
                        instance_id: instance_id.clone(),
                        window_id,
                        tab_id: PENDING_TAB_ID,
                        claimed_at: now_str.clone(),
                    });
                    to_claim.push(entry.clone());
                    changed = true;
                }
            }
            if !changed {
                return Ok(0);
            }
            write_pins_file(path, &file)?;
            to_claim
        };

        let original_active = self
            .get_window(window_id)
            .and_then(|w| w.get_active_tab().map(|t| t.tab_id()));
        let workspace = self
            .get_window(window_id)
            .map(|w| w.get_workspace().to_string())
            .unwrap_or_else(|| crate::DEFAULT_WORKSPACE.to_string());

        // Phase 2: spawn each claimed tab using the shared session restore engine
        // (supports splits, agent.restore_argv, 1.5s stagger, and agy/codex backfill).
        let mut agent_stagger =
            AgentRestoreStagger::new(AGENT_RESTORE_STAGGER, MAX_AGENT_RESTORE_STAGGER_TOTAL);
        let mut restored_map: HashMap<String, TabId> = HashMap::new();
        for entry in &claimed {
            let mut saved_tab = entry.tab.clone();
            saved_tab.zone = TabZone::Pinned;
            saved_tab.pin_id = Some(entry.pin_id.clone());
            match restore_tab_into_window(
                self,
                &saved_tab,
                Some(window_id),
                &workspace,
                &mut agent_stagger,
            )
            .await
            {
                Ok(outcome) => {
                    restored_map.insert(entry.pin_id.clone(), outcome.tab.tab_id());
                }
                Err(err) => {
                    log::warn!("restore pinned tab {}: {err:#}", entry.pin_id);
                }
            }
        }

        // Partition pinned tabs to the far left while keeping the user's
        // initial normal tab active (e.g. fresh shell or "Open WezTerm here").
        if let Some(mut window) = self.get_window_mut(window_id) {
            window.normalize_zone_order();
            if let Some(active_id) = original_active {
                if let Some(idx) = window.get_tab_idx_for_id(active_id) {
                    window.set_active_tab_idx_without_saving(idx);
                }
            }
        }

        // Phase 3: bind real TabIds onto the leases; release any failed entries
        // so they remain recoverable.
        {
            let _lock = PinLockGuard::acquire(path)?;
            let mut file = read_pins_file(path)?;
            let mut changed = false;
            for entry in &mut file.pins {
                if let Some(&tab_id) = restored_map.get(&entry.pin_id) {
                    entry.lease = Some(PinLease {
                        pid,
                        instance_id: instance_id.clone(),
                        window_id,
                        tab_id,
                        claimed_at: now_str.clone(),
                    });
                    changed = true;
                } else if entry.lease.as_ref().is_some_and(|l| {
                    l.instance_id == instance_id
                        && l.window_id == window_id
                        && l.tab_id == PENDING_TAB_ID
                }) {
                    entry.lease = None;
                    changed = true;
                }
            }
            if changed {
                write_pins_file(path, &file)?;
            }
        }

        Ok(restored_map.len())
    }

    /// Snapshot all pinned tabs currently owned by `window_id` and update
    /// `pinned-tabs.json`.
    pub fn sync_pinned_tabs_in_window(&self, window_id: WindowId) {
        if is_quake_mode() {
            return;
        }
        let path = pinned_tabs_path();
        if let Err(err) = self.sync_pinned_tabs_in_window_at(window_id, &path) {
            log::warn!("sync pinned tabs for window {window_id}: {err:#}");
        }
    }

    pub fn sync_pinned_tabs_in_window_at(&self, window_id: WindowId, path: &Path) -> Result<()> {
        let snapshots: Vec<(String, TabId, TabState)> = {
            let Some(window) = self.get_window(window_id) else {
                return Ok(());
            };
            let mut skipped = 0usize;
            let mut out = Vec::new();
            for tab in window.iter_tabs() {
                if tab.get_zone() != TabZone::Pinned {
                    continue;
                }
                let pin_id = match tab.get_pin_id() {
                    Some(id) if !id.is_empty() => id,
                    _ => {
                        let id = generate_unique_id("pin");
                        tab.set_pin_id(Some(id.clone()));
                        id
                    }
                };
                if let Some(mut state) = snapshot_tab_state(tab, &mut skipped) {
                    state.zone = TabZone::Pinned;
                    state.pin_id = Some(pin_id.clone());
                    out.push((pin_id, tab.tab_id(), state));
                }
            }
            out
        };

        if snapshots.is_empty() {
            return Ok(());
        }

        let _lock = PinLockGuard::acquire(path)?;
        let mut file = read_pins_file(path)?;
        let now_str = Utc::now().to_rfc3339();
        let pid = std::process::id();
        let instance_id = self.instance_id().to_string();

        let existing_positions: HashMap<String, usize> = file
            .pins
            .iter()
            .enumerate()
            .map(|(idx, e)| (e.pin_id.clone(), idx))
            .collect();

        // Keep existing order for entries owned by other windows, while ordering
        // this window's pinned tabs according to their visual left-to-right order.
        let mut base_order = file.pins.len();
        let mut updated_ids: Vec<String> = Vec::with_capacity(snapshots.len());
        for (pin_id, tab_id, tab_state) in snapshots {
            updated_ids.push(pin_id.clone());
            let lease = PinLease {
                pid,
                instance_id: instance_id.clone(),
                window_id,
                tab_id,
                claimed_at: now_str.clone(),
            };
            if let Some(&idx) = existing_positions.get(&pin_id) {
                let entry = &mut file.pins[idx];
                entry.updated_at = now_str.clone();
                entry.tab = tab_state;
                entry.lease = Some(lease);
            } else {
                file.pins.push(PinEntry {
                    pin_id,
                    order: base_order,
                    updated_at: now_str.clone(),
                    tab: tab_state,
                    lease: Some(lease),
                });
                base_order += 1;
            }
        }

        // Re-order this window's entries to match their current left-to-right order
        // in the tab bar without disturbing foreign entries.
        let updated_set: HashSet<&str> = updated_ids.iter().map(String::as_str).collect();
        let mut others: Vec<PinEntry> = Vec::new();
        let mut ours: HashMap<String, PinEntry> = HashMap::new();
        for entry in file.pins.drain(..) {
            if updated_set.contains(entry.pin_id.as_str()) {
                ours.insert(entry.pin_id.clone(), entry);
            } else {
                others.push(entry);
            }
        }
        for id in updated_ids {
            if let Some(entry) = ours.remove(&id) {
                file.pins.push(entry);
            }
        }
        file.pins.extend(others);
        for (idx, entry) in file.pins.iter_mut().enumerate() {
            entry.order = idx;
        }
        write_pins_file(path, &file)
    }

    /// Permanently delete a pin entry (called on explicit unpin or confirmed
    /// close of a single pinned tab).
    pub fn remove_pin_entry(&self, pin_id: &str) {
        if pin_id.is_empty() || is_quake_mode() {
            return;
        }
        let path = pinned_tabs_path();
        if let Err(err) = self.remove_pin_entry_at(pin_id, &path) {
            log::warn!("remove pin entry {pin_id}: {err:#}");
        }
    }

    pub fn remove_pin_entry_at(&self, pin_id: &str, path: &Path) -> Result<()> {
        let _lock = PinLockGuard::acquire(path)?;
        let mut file = read_pins_file(path)?;
        let before = file.pins.len();
        file.pins.retain(|entry| entry.pin_id != pin_id);
        if file.pins.len() != before {
            for (idx, entry) in file.pins.iter_mut().enumerate() {
                entry.order = idx;
            }
            write_pins_file(path, &file)?;
        }
        Ok(())
    }

    /// Snapshot live pinned tabs of a closing window and release their leases
    /// back to `None` (unconsumed) so the next launch restores them.
    pub(crate) fn release_pins_for_closing_window(&self, window_id: WindowId, window: &Window) {
        if is_quake_mode() {
            return;
        }
        let path = pinned_tabs_path();
        if let Err(err) = self.release_pins_for_closing_window_at(window_id, window, &path) {
            log::warn!("release pins for closing window {window_id}: {err:#}");
        }
    }

    pub fn release_pins_for_closing_window_at(
        &self,
        window_id: WindowId,
        window: &Window,
        path: &Path,
    ) -> Result<()> {
        let mut skipped = 0usize;
        let mut live_snapshots: HashMap<String, TabState> = HashMap::new();
        for tab in window.iter_tabs() {
            if tab.get_zone() != TabZone::Pinned {
                continue;
            }
            if let Some(pin_id) = tab.get_pin_id() {
                if let Some(mut state) = snapshot_tab_state(tab, &mut skipped) {
                    state.zone = TabZone::Pinned;
                    state.pin_id = Some(pin_id.clone());
                    live_snapshots.insert(pin_id, state);
                }
            }
        }
        let instance_id = self.instance_id();
        let _lock = PinLockGuard::acquire(path)?;
        let mut file = read_pins_file(path)?;
        if file.pins.is_empty() {
            return Ok(());
        }
        let now_str = Utc::now().to_rfc3339();
        let mut changed = false;
        for entry in &mut file.pins {
            let owned_by_window = entry
                .lease
                .as_ref()
                .is_some_and(|l| l.instance_id == instance_id && l.window_id == window_id);
            if let Some(state) = live_snapshots.remove(&entry.pin_id) {
                entry.tab = state;
                entry.updated_at = now_str.clone();
                entry.lease = None;
                changed = true;
            } else if owned_by_window {
                entry.lease = None;
                changed = true;
            }
        }
        if changed {
            write_pins_file(path, &file)?;
        }
        Ok(())
    }

    /// Release leases held by specific tab IDs in `window_id` (used when
    /// `restore-workspace --replace` swaps out old tabs).
    pub(crate) fn release_pins_for_tab_ids(&self, window_id: WindowId, tab_ids: &[TabId]) {
        if tab_ids.is_empty() || is_quake_mode() {
            return;
        }
        let path = pinned_tabs_path();
        let tab_set: HashSet<TabId> = tab_ids.iter().copied().collect();
        let instance_id = self.instance_id();
        let Ok(_lock) = PinLockGuard::acquire(&path) else {
            return;
        };
        let Ok(mut file) = read_pins_file(&path) else {
            return;
        };
        let mut changed = false;
        for entry in &mut file.pins {
            if entry.lease.as_ref().is_some_and(|l| {
                l.instance_id == instance_id
                    && l.window_id == window_id
                    && tab_set.contains(&l.tab_id)
            }) {
                entry.lease = None;
                changed = true;
            }
        }
        if changed {
            let _ = write_pins_file(&path, &file);
        }
    }

    /// Snapshot and release pin leases for every open window (called on
    /// graceful `QuitApplication` / message loop termination).
    pub fn release_all_pins(&self) {
        if is_quake_mode() {
            return;
        }
        let window_ids = self.iter_windows();
        for window_id in window_ids {
            if let Some(window) = self.get_window(window_id) {
                self.release_pins_for_closing_window(window_id, &window);
            }
        }
    }

    /// Bind pin leases for any pinned tabs restored via `restore-workspace`.
    pub(crate) fn adopt_restored_pin_leases(&self, window_id: WindowId) {
        self.sync_pinned_tabs_in_window(window_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::PaneState;
    use std::collections::BTreeMap;

    fn sample_tab_state(pin_id: &str, title: &str) -> TabState {
        TabState {
            title: title.to_string(),
            pane: None,
            panes: vec![PaneState {
                cwd: Some("/tmp".to_string()),
                argv: vec!["sh".to_string()],
                env: BTreeMap::new(),
                title: "sh".to_string(),
                domain: Some("local".to_string()),
                skip_domain_fixup: false,
                user_vars: BTreeMap::from([
                    ("agent.name".to_string(), "agy".to_string()),
                    ("agent.model".to_string(), "Gemini Neon (XHigh)".to_string()),
                    ("agent.effort".to_string(), "xhigh".to_string()),
                ]),
            }],
            layout: None,
            active_pane: 0,
            zoomed: false,
            zone: TabZone::Pinned,
            pin_id: Some(pin_id.to_string()),
            group_id: None,
            meta: BTreeMap::from([("color_mark".to_string(), "4".to_string())]),
        }
    }

    #[test]
    fn pinned_tabs_file_round_trips_and_handles_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pinned-tabs.json");
        assert_eq!(read_pins_file(&path).unwrap(), PinnedTabsFile::default());

        let file = PinnedTabsFile {
            version: PINS_VERSION,
            pins: vec![PinEntry {
                pin_id: "pin-1".to_string(),
                order: 0,
                updated_at: "2026-12-19T00:00:00Z".to_string(),
                tab: sample_tab_state("pin-1", "Main Agent"),
                lease: Some(PinLease {
                    pid: 999_999,
                    instance_id: "inst-dead".to_string(),
                    window_id: 0,
                    tab_id: 1,
                    claimed_at: "2026-12-19T00:00:00Z".to_string(),
                }),
            }],
        };
        write_pins_file(&path, &file).unwrap();
        let decoded = read_pins_file(&path).unwrap();
        assert_eq!(decoded, file);
        assert_eq!(decoded.pins[0].tab.meta.get("color_mark").map(String::as_str), Some("4"));
        assert_eq!(
            decoded.pins[0].tab.panes[0]
                .user_vars
                .get("agent.effort")
                .map(String::as_str),
            Some("xhigh")
        );
    }

    #[test]
    fn dead_foreign_pid_is_treated_as_unconsumed() {
        assert!(!is_foreign_wezterm_pid_alive(0));
        // A non-existent or non-wezterm PID (current test binary is mux-..., not wezterm)
        // must not block pin claim.
        assert!(!is_foreign_wezterm_pid_alive(u32::MAX / 2));
        assert!(!is_foreign_wezterm_pid_alive(std::process::id()));
    }

    #[test]
    fn normalize_orders_sorts_and_compacts_indices() {
        let mut pins = vec![
            PinEntry {
                pin_id: "b".to_string(),
                order: 5,
                updated_at: String::new(),
                tab: sample_tab_state("b", "B"),
                lease: None,
            },
            PinEntry {
                pin_id: "a".to_string(),
                order: 2,
                updated_at: String::new(),
                tab: sample_tab_state("a", "A"),
                lease: None,
            },
        ];
        normalize_orders(&mut pins);
        assert_eq!(pins[0].pin_id, "a");
        assert_eq!(pins[0].order, 0);
        assert_eq!(pins[1].pin_id, "b");
        assert_eq!(pins[1].order, 1);
    }

    #[test]
    fn pin_lock_guard_acquires_and_releases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pinned-tabs.json");
        {
            let _guard = PinLockGuard::acquire(&path).unwrap();
            assert!(dir.path().join("pinned-tabs.json.lock").exists());
        }
        // Re-acquiring immediately succeeds after drop.
        let _guard2 = PinLockGuard::acquire(&path).unwrap();
    }
}
