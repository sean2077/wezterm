//! Persistent Chrome-style closed-tab / closed-window LIFO recovery stack
//! with live-session crash auto-snapshot.
//!
//! Two files live under `config::DATA_DIR` (both overrideable via env vars for
//! isolated tests, written atomically with `0600` permissions, `.bak`, and
//! cross-process `File::lock()`):
//!
//! * `closed-tabs.json` (`WEZTERM_CLOSED_TABS_PATH`): LIFO stack (newest at
//!   the back, capped at `MAX_CLOSED_ENTRIES`) of `ClosedEntry::Tab` and
//!   `ClosedEntry::Window` records. Each record carries full `TabState`
//!   snapshots (split tree, cwd, titles, metadata/color mark, zone, and
//!   `agent.*` user vars including `agent.restore_argv`, model, effort).
//! * `live-sessions.json` (`WEZTERM_LIVE_SESSIONS_PATH`): periodic & debounced
//!   snapshots of currently open non-Pinned tabs per `(pid, instance_id,
//!   window_id)`. On clean window close or `QuitApplication`, the window is
//!   removed from `live-sessions.json` and pushed onto `closed-tabs.json`.
//!   If the process crashes, is OOM-killed, or the machine reboots, the next
//!   launch detects dead WezTerm PIDs in `live-sessions.json` and promotes
//!   their snapshots onto the top of `closed-tabs.json` so the same reopen
//!   shortcut recovers crashed windows too.
//!
//! Lock ordering invariant: whenever both files must be locked together,
//! ALWAYS lock `live-sessions.json` FIRST, then `closed-tabs.json`.

use crate::pane::CachePolicy;
use crate::pins::{generate_unique_id, is_foreign_wezterm_pid_alive, is_quake_mode};
use crate::session::{
    restore_tab_into_window, snapshot_tab_state, write_json_atomic, AgentRestoreStagger, TabState,
    AGENT_RESTORE_STAGGER, MAX_AGENT_RESTORE_STAGGER_TOTAL,
};
use crate::tab::{Tab, TabGroup, TabId, TabZone};
use crate::window::{Window, WindowId};
use crate::{Mux, MuxNotification};
use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub const CLOSED_TABS_VERSION: u32 = 1;
pub const LIVE_SESSIONS_VERSION: u32 = 1;
pub const MAX_CLOSED_ENTRIES: usize = 20;
pub const LIVE_SYNC_DEBOUNCE: Duration = Duration::from_secs(2);
pub const LIVE_SYNC_PERIODIC: Duration = Duration::from_secs(30);

const AGENT_NAME_VAR: &str = "agent.name";
const AGENT_RESTORE_ARGV_VAR: &str = "agent.restore_argv";
const AGENT_STATE_VAR: &str = "agent_state";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClosedEntry {
    Tab {
        id: String,
        closed_at: String,
        #[serde(default)]
        tab_index: usize,
        #[serde(default)]
        workspace: String,
        #[serde(default)]
        from_window_close: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<TabGroup>,
        tab: TabState,
    },
    Group {
        id: String,
        closed_at: String,
        #[serde(default)]
        workspace: String,
        #[serde(default)]
        insert_index: usize,
        group: TabGroup,
        tabs: Vec<TabState>,
    },
    Window {
        id: String,
        closed_at: String,
        #[serde(default)]
        workspace: String,
        #[serde(default)]
        active_tab: usize,
        #[serde(default)]
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        groups: Vec<TabGroup>,
        tabs: Vec<TabState>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClosedTabsFile {
    pub version: u32,
    #[serde(default)]
    pub entries: Vec<ClosedEntry>,
}

impl Default for ClosedTabsFile {
    fn default() -> Self {
        Self {
            version: CLOSED_TABS_VERSION,
            entries: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveWindowSnapshot {
    pub pid: u32,
    pub instance_id: String,
    pub window_id: WindowId,
    pub updated_at: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub active_tab: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<TabGroup>,
    #[serde(default)]
    pub tabs: Vec<TabState>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveSessionsFile {
    pub version: u32,
    #[serde(default)]
    pub windows: Vec<LiveWindowSnapshot>,
}

impl Default for LiveSessionsFile {
    fn default() -> Self {
        Self {
            version: LIVE_SESSIONS_VERSION,
            windows: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReopenOutcome {
    pub kind: String,
    pub tabs: usize,
    pub panes: usize,
    pub failed: usize,
    pub failed_panes: usize,
    pub new_window: bool,
    pub replaced_empty_tab: bool,
    pub window_id: Option<WindowId>,
    pub remaining: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClosedHistorySummary {
    pub id: String,
    pub kind: String,
    pub closed_at: String,
    pub reason: String,
    pub tabs: usize,
    pub summary: String,
}

pub fn closed_tabs_path() -> PathBuf {
    if let Ok(raw) = std::env::var("WEZTERM_CLOSED_TABS_PATH") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if is_quake_mode() {
        config::DATA_DIR.join("closed-tabs-quake.json")
    } else {
        config::DATA_DIR.join("closed-tabs.json")
    }
}

pub fn live_sessions_path() -> PathBuf {
    if let Ok(raw) = std::env::var("WEZTERM_LIVE_SESSIONS_PATH") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if is_quake_mode() {
        config::DATA_DIR.join("live-sessions-quake.json")
    } else {
        config::DATA_DIR.join("live-sessions.json")
    }
}

pub fn skip_session_history() -> bool {
    if let Ok(val) = std::env::var("WEZTERM_SKIP_SESSION_HISTORY") {
        if matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        ) {
            return true;
        }
    }
    false
}

struct FileLockGuard {
    file: File,
}

impl FileLockGuard {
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
            .with_context(|| format!("opening lock {}", lock_path.display()))?;
        file.lock()
            .with_context(|| format!("locking {}", lock_path.display()))?;
        Ok(Self { file })
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

fn read_json_with_backup<T>(path: &Path, label: &str) -> Result<T>
where
    T: serde::de::DeserializeOwned + Default,
{
    let parse_one = |candidate: &Path| -> Result<Option<T>> {
        match std::fs::read(candidate) {
            Ok(bytes) if bytes.is_empty() => Ok(None),
            Ok(bytes) => {
                let parsed: T = serde_json::from_slice(&bytes)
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
                    log::warn!("recovered {label} from backup {}", bak.display());
                    Ok(parsed)
                }
                _ => Ok(T::default()),
            }
        }
        Err(err) => {
            let bak = backup_path_for(path);
            match parse_one(&bak) {
                Ok(Some(parsed)) => {
                    log::warn!(
                        "{label} {} unreadable ({err:#}); recovered from backup {}",
                        path.display(),
                        bak.display()
                    );
                    Ok(parsed)
                }
                _ => {
                    log::warn!(
                        "{label} {} unreadable ({err:#}) and no valid backup; starting empty",
                        path.display()
                    );
                    Ok(T::default())
                }
            }
        }
    }
}

fn read_closed_file(path: &Path) -> Result<ClosedTabsFile> {
    read_json_with_backup(path, "closed tabs")
}

fn write_closed_file(path: &Path, data: &ClosedTabsFile) -> Result<()> {
    write_json_atomic(path, data, "closed tabs")
}

fn read_live_file(path: &Path) -> Result<LiveSessionsFile> {
    read_json_with_backup(path, "live sessions")
}

fn write_live_file(path: &Path, data: &LiveSessionsFile) -> Result<()> {
    write_json_atomic(path, data, "live sessions")
}

fn normalize_dir_for_cmp(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    #[cfg(windows)]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

/// True when a tab is a completely untouched blank default shell sitting at
/// `$HOME` (no splits, no manual title, no agent, idle shell). Closing a 1-tab
/// window containing only such a tab should not bury real prior window history
/// on top of `closed-tabs.json`.
pub(crate) fn is_trivial_home_blank_tab(tab: &TabState) -> bool {
    if tab.zone != TabZone::Normal || !tab.title.is_empty() || tab.panes.len() != 1 {
        return false;
    }
    let pane = &tab.panes[0];
    if pane.user_vars.contains_key(AGENT_NAME_VAR)
        || pane.user_vars.contains_key(AGENT_RESTORE_ARGV_VAR)
    {
        return false;
    }
    if !pane.title.is_empty() && !is_idle_shell_name(&pane.title) {
        return false;
    }
    match pane.cwd.as_deref().filter(|c| !c.is_empty()) {
        None => true,
        Some(cwd) => {
            let home = config::HOME_DIR.to_string_lossy();
            !home.is_empty() && normalize_dir_for_cmp(cwd) == normalize_dir_for_cmp(&home)
        }
    }
}

fn tab_brief_label(tab: &TabState) -> String {
    if !tab.title.trim().is_empty() {
        return tab.title.trim().to_string();
    }
    let pane = tab
        .panes
        .get(tab.active_pane)
        .or_else(|| tab.panes.first());
    let Some(pane) = pane else {
        return "tab".to_string();
    };
    let dir_name = pane
        .cwd
        .as_deref()
        .map(|raw| {
            let trimmed = raw.trim_end_matches(['/', '\\']);
            trimmed
                .rsplit(['/', '\\'])
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(trimmed)
        })
        .unwrap_or("");
    let agent_title = pane
        .user_vars
        .get("agent.title")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let agent_name = pane
        .user_vars
        .get(AGENT_NAME_VAR)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let suffix = if let Some(title) = agent_title {
        title.to_string()
    } else if let Some(name) = agent_name {
        name.to_string()
    } else if !pane.title.trim().is_empty() && !is_idle_shell_name(&pane.title) {
        pane.title.trim().to_string()
    } else {
        String::new()
    };
    match (dir_name.is_empty(), suffix.is_empty()) {
        (false, false) => format!("{dir_name}: {suffix}"),
        (false, true) => dir_name.to_string(),
        (true, false) => suffix,
        (true, true) => "shell".to_string(),
    }
}

fn summarize_entry(entry: &ClosedEntry) -> ClosedHistorySummary {
    match entry {
        ClosedEntry::Tab {
            id,
            closed_at,
            tab,
            from_window_close,
            group,
            ..
        } => {
            let label = tab_brief_label(tab);
            let summary = match group {
                Some(g) if !g.title.is_empty() => format!("[{}] {}", g.title, label),
                _ => label,
            };
            ClosedHistorySummary {
                id: id.clone(),
                kind: "tab".to_string(),
                closed_at: closed_at.clone(),
                reason: if *from_window_close {
                    "window".to_string()
                } else {
                    "tab".to_string()
                },
                tabs: 1,
                summary,
            }
        }
        ClosedEntry::Group {
            id,
            closed_at,
            group,
            tabs,
            ..
        } => {
            let preview: Vec<String> = tabs.iter().take(3).map(tab_brief_label).collect();
            let extra = tabs.len().saturating_sub(preview.len());
            let body = if extra > 0 {
                format!("{} (+{})", preview.join(", "), extra)
            } else {
                preview.join(", ")
            };
            let title = if group.title.is_empty() {
                "●".to_string()
            } else {
                group.title.clone()
            };
            ClosedHistorySummary {
                id: id.clone(),
                kind: "group".to_string(),
                closed_at: closed_at.clone(),
                reason: "group".to_string(),
                tabs: tabs.len(),
                summary: format!("[{}] {}", title, body),
            }
        }
        ClosedEntry::Window {
            id,
            closed_at,
            reason,
            tabs,
            ..
        } => {
            let preview: Vec<String> = tabs.iter().take(3).map(tab_brief_label).collect();
            let extra = tabs.len().saturating_sub(preview.len());
            let summary = if extra > 0 {
                format!("{} (+{})", preview.join(", "), extra)
            } else {
                preview.join(", ")
            };
            ClosedHistorySummary {
                id: id.clone(),
                kind: "window".to_string(),
                closed_at: closed_at.clone(),
                reason: reason.clone(),
                tabs: tabs.len(),
                summary,
            }
        }
    }
}

fn pop_entry_by_id_at(path: &Path, entry_id: &str) -> Result<Option<(ClosedEntry, usize)>> {
    let _lock = FileLockGuard::acquire(path)?;
    let mut file = read_closed_file(path)?;
    let Some(pos) = file.entries.iter().position(|e| match e {
        ClosedEntry::Tab { id, .. }
        | ClosedEntry::Group { id, .. }
        | ClosedEntry::Window { id, .. } => id == entry_id,
    }) else {
        return Ok(None);
    };
    let entry = file.entries.remove(pos);
    let remaining = file.entries.len();
    write_closed_file(path, &file)?;
    Ok(Some((entry, remaining)))
}

fn list_entries_at(path: &Path) -> Result<Vec<ClosedHistorySummary>> {
    let _lock = FileLockGuard::acquire(path)?;
    let file = read_closed_file(path)?;
    Ok(file.entries.iter().rev().map(summarize_entry).collect())
}

fn trim_closed_entries(entries: &mut Vec<ClosedEntry>) {
    if entries.len() > MAX_CLOSED_ENTRIES {
        let excess = entries.len() - MAX_CLOSED_ENTRIES;
        entries.drain(0..excess);
    }
}

fn push_entry_at(path: &Path, entry: ClosedEntry) -> Result<()> {
    let _lock = FileLockGuard::acquire(path)?;
    let mut file = read_closed_file(path)?;
    file.version = CLOSED_TABS_VERSION;
    file.entries.push(entry);
    trim_closed_entries(&mut file.entries);
    write_closed_file(path, &file)
}

fn pop_entry_at(path: &Path) -> Result<Option<(ClosedEntry, usize)>> {
    let _lock = FileLockGuard::acquire(path)?;
    let mut file = read_closed_file(path)?;
    let Some(entry) = file.entries.pop() else {
        return Ok(None);
    };
    let remaining = file.entries.len();
    write_closed_file(path, &file)?;
    Ok(Some((entry, remaining)))
}

fn count_entries_at(path: &Path) -> Result<usize> {
    let _lock = FileLockGuard::acquire(path)?;
    let file = read_closed_file(path)?;
    Ok(file.entries.len())
}

fn process_basename(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_string()
}

fn is_idle_shell_name(name: &str) -> bool {
    matches!(
        process_basename(name).as_str(),
        "zsh"
            | "bash"
            | "sh"
            | "dash"
            | "fish"
            | "nu"
            | "elvish"
            | "tcsh"
            | "csh"
            | "ksh"
            | "pwsh"
            | "powershell"
            | "cmd"
            | "git-bash"
    )
}

/// Snapshot the non-Pinned tabs and referenced groups of a window in visual
/// order, returning `(tabs, groups, adjusted_active_tab_index)`.
fn snapshot_non_pinned_window_tabs(window: &Window) -> (Vec<TabState>, Vec<TabGroup>, usize) {
    let active_tab_id = window.get_active_tab().map(|t| t.tab_id());
    let mut skipped = 0usize;
    let mut tabs = Vec::new();
    let mut active_idx = 0usize;
    for tab in window.iter_tabs() {
        if tab.get_zone() == TabZone::Pinned {
            continue;
        }
        let is_active = Some(tab.tab_id()) == active_tab_id;
        if let Some(mut state) = snapshot_tab_state(tab, &mut skipped) {
            state.pin_id = None;
            if is_active {
                active_idx = tabs.len();
            }
            tabs.push(state);
        }
    }
    if active_idx >= tabs.len() {
        active_idx = tabs.len().saturating_sub(1);
    }
    let referenced: HashSet<&str> = tabs.iter().filter_map(|t| t.group_id.as_deref()).collect();
    let groups = window
        .ordered_groups()
        .into_iter()
        .filter(|g| referenced.contains(g.id.as_str()))
        .collect();
    (tabs, groups, active_idx)
}

/// Returns `Some(tab_id)` when `window` currently holds ONLY 1 untouched
/// ordinary `Normal` tab (ignoring any `Pinned` tabs): ungrouped, single pane,
/// no manual title, no active agent session, and idle shell foreground. In that
/// state, reopening a closed window replaces this fresh default tab in-place
/// instead of opening an extra window.
pub(crate) fn replaceable_single_normal_tab(window: &Window) -> Option<TabId> {
    let mut non_pinned: Vec<&Arc<Tab>> = Vec::new();
    for tab in window.iter_tabs() {
        if tab.get_zone() != TabZone::Pinned {
            non_pinned.push(tab);
        }
    }
    if non_pinned.len() != 1 {
        return None;
    }
    let tab = non_pinned[0];
    if tab.get_zone() != TabZone::Normal || tab.get_group_id().is_some() {
        return None;
    }
    if !tab.get_title().is_empty() {
        return None;
    }
    let panes = tab.iter_panes_ignoring_zoom();
    if panes.len() != 1 {
        return None;
    }
    let pane = &panes[0].pane;
    let vars = pane.copy_user_vars();
    if vars.contains_key(AGENT_NAME_VAR) || vars.contains_key(AGENT_RESTORE_ARGV_VAR) {
        return None;
    }
    if let Some(state) = vars.get(AGENT_STATE_VAR) {
        let base = state.split(':').next().unwrap_or("");
        if matches!(base, "running" | "waiting") {
            return None;
        }
    }
    if let Some(fg) = pane.get_foreground_process_name(CachePolicy::FetchImmediate) {
        if !fg.trim().is_empty() && !is_idle_shell_name(&fg) {
            return None;
        }
    }
    Some(tab.tab_id())
}

fn live_snapshot_is_alive(mux: &Mux, snap: &LiveWindowSnapshot) -> bool {
    if snap.instance_id == mux.instance_id() {
        return mux.get_window(snap.window_id).is_some();
    }
    is_foreign_wezterm_pid_alive(snap.pid)
}

impl Mux {
    /// Returns the number of entries currently waiting in `closed-tabs.json`.
    pub fn closed_history_count(&self) -> usize {
        if skip_session_history() {
            return 0;
        }
        count_entries_at(&closed_tabs_path()).unwrap_or(0)
    }

    pub fn closed_history_count_at(&self, path: &Path) -> Result<usize> {
        count_entries_at(path)
    }

    /// Return summaries of saved closed tabs/windows (most recent first).
    pub fn closed_history_list(&self) -> Vec<ClosedHistorySummary> {
        if skip_session_history() {
            return Vec::new();
        }
        let closed_path = closed_tabs_path();
        let live_path = live_sessions_path();
        let _ = self.promote_crashed_sessions_at(&live_path, &closed_path, false);
        list_entries_at(&closed_path).unwrap_or_default()
    }

    pub fn closed_history_list_at(&self, path: &Path) -> Result<Vec<ClosedHistorySummary>> {
        list_entries_at(path)
    }

    /// Record an individual tab that is about to be closed (explicit close,
    /// last-pane kill, or clean exit). Safe against duplicate calls for the
    /// same `tab_id`.
    pub fn record_closing_tab(&self, tab_id: TabId) {
        if skip_session_history() {
            return;
        }
        let closed_path = closed_tabs_path();
        let live_path = live_sessions_path();
        if let Err(err) = self.record_closing_tab_at(tab_id, &closed_path, &live_path) {
            log::warn!("record closing tab {tab_id}: {err:#}");
        }
    }

    pub fn record_closing_tab_at(
        &self,
        tab_id: TabId,
        closed_path: &Path,
        live_path: &Path,
    ) -> Result<bool> {
        {
            let mut recorded = self.recorded_closed_tabs.lock();
            if !recorded.insert(tab_id) {
                return Ok(false);
            }
        }
        let Some(tab) = self.get_tab(tab_id) else {
            return Ok(false);
        };
        let window_id = self.window_containing_tab(tab_id);
        let (tab_index, workspace, from_window_close, group) = if let Some(wid) = window_id {
            if let Some(window) = self.get_window(wid) {
                let idx = window.get_tab_idx_for_id(tab_id).unwrap_or(0);
                let ws = window.get_workspace().to_string();
                let is_last = window.count_tabs() <= 1;
                let grp = window.tab_group(&tab);
                (idx, ws, is_last, grp)
            } else {
                (0, crate::DEFAULT_WORKSPACE.to_string(), false, None)
            }
        } else {
            (0, crate::DEFAULT_WORKSPACE.to_string(), false, None)
        };

        let mut skipped = 0usize;
        let Some(mut state) = snapshot_tab_state(&tab, &mut skipped) else {
            return Ok(false);
        };
        // A reopened pinned tab gets a fresh pin_id so it re-registers cleanly.
        state.pin_id = None;

        if from_window_close {
            if let Some(wid) = window_id {
                self.recorded_closed_windows.lock().insert(wid);
                let _ = self.remove_live_window_snapshot_at(wid, live_path);
            }
            if group.is_none() && is_trivial_home_blank_tab(&state) {
                return Ok(false);
            }
        }

        let entry = ClosedEntry::Tab {
            id: generate_unique_id("closed-tab"),
            closed_at: Utc::now().to_rfc3339(),
            tab_index,
            workspace,
            from_window_close,
            group,
            tab: state,
        };
        push_entry_at(closed_path, entry)?;
        Ok(true)
    }

    /// Record an entire closing tab group as one `ClosedEntry::Group` entry on
    /// the recovery stack, marking all its member tabs recorded so teardown
    /// never duplicates them as individual `ClosedEntry::Tab` entries.
    pub fn record_closing_group(&self, window_id: WindowId, group_id: &str) {
        if skip_session_history() {
            return;
        }
        let closed_path = closed_tabs_path();
        let live_path = live_sessions_path();
        if let Err(err) =
            self.record_closing_group_at(window_id, group_id, &closed_path, &live_path)
        {
            log::warn!("record closing group {group_id:?} in window {window_id}: {err:#}");
        }
    }

    pub fn record_closing_group_at(
        &self,
        window_id: WindowId,
        group_id: &str,
        closed_path: &Path,
        live_path: &Path,
    ) -> Result<bool> {
        let Some(window) = self.get_window(window_id) else {
            return Ok(false);
        };
        let Some(group) = window.get_group(group_id) else {
            return Ok(false);
        };
        let insert_index = window.group_bounds(group_id).map(|(s, _)| s).unwrap_or(0);
        let workspace = window.get_workspace().to_string();
        let member_tabs: Vec<Arc<Tab>> = window
            .iter_tabs()
            .filter(|t| t.get_group_id().as_deref() == Some(group_id))
            .cloned()
            .collect();
        let closes_whole_window = !member_tabs.is_empty() && member_tabs.len() == window.count_tabs();
        drop(window);

        if member_tabs.is_empty() {
            return Ok(false);
        }

        {
            let mut recorded_tabs = self.recorded_closed_tabs.lock();
            for tab in &member_tabs {
                recorded_tabs.insert(tab.tab_id());
            }
        }
        if closes_whole_window {
            self.recorded_closed_windows.lock().insert(window_id);
            let _ = self.remove_live_window_snapshot_at(window_id, live_path);
        }

        let mut skipped = 0usize;
        let mut states = Vec::with_capacity(member_tabs.len());
        for tab in &member_tabs {
            if let Some(mut state) = snapshot_tab_state(tab, &mut skipped) {
                state.pin_id = None;
                state.zone = TabZone::Normal;
                state.group_id = Some(group.id.clone());
                states.push(state);
            }
        }
        if states.is_empty() {
            return Ok(false);
        }

        let entry = ClosedEntry::Group {
            id: generate_unique_id("closed-grp"),
            closed_at: Utc::now().to_rfc3339(),
            workspace,
            insert_index,
            group,
            tabs: states,
        };
        push_entry_at(closed_path, entry)?;
        Ok(true)
    }

    /// Snapshot tabs that are about to be pruned as dead inside
    /// `prune_dead_windows` (e.g. user typed `exit` or `Ctrl+D` in the last
    /// pane of a tab). Must be called BEFORE `win.prune_dead_tabs(...)` removes
    /// the dead panes from each tab's pane tree.
    pub(crate) fn record_dying_tabs_before_prune(&self, window: &Window) {
        if skip_session_history() {
            return;
        }
        let closed_path = closed_tabs_path();
        let live_path = live_sessions_path();
        if let Err(err) =
            self.record_dying_tabs_before_prune_at(window, &closed_path, &live_path)
        {
            log::warn!(
                "record dying tabs in window {}: {err:#}",
                window.window_id()
            );
        }
    }

    pub fn record_dying_tabs_before_prune_at(
        &self,
        window: &Window,
        closed_path: &Path,
        live_path: &Path,
    ) -> Result<usize> {
        let window_id = window.window_id();
        if self.recorded_closed_windows.lock().contains(&window_id) {
            return Ok(0);
        }

        let live_panes = self.panes.read();
        let mut dying_tabs: Vec<(usize, Arc<Tab>)> = Vec::new();
        let mut surviving_count = 0usize;
        for (idx, tab) in window.iter_tabs().enumerate() {
            let panes = tab.iter_panes_ignoring_zoom();
            if panes.is_empty() {
                continue;
            }
            let all_dead = panes
                .iter()
                .all(|pos| pos.pane.is_dead() || !live_panes.contains_key(&pos.pane.pane_id()));
            if all_dead {
                dying_tabs.push((idx, Arc::clone(tab)));
            } else {
                surviving_count += 1;
            }
        }
        drop(live_panes);

        if dying_tabs.is_empty() {
            return Ok(0);
        }

        // Filter out tabs already recorded by an explicit close call.
        let mut recorded_tabs = self.recorded_closed_tabs.lock();
        dying_tabs.retain(|(_, tab)| recorded_tabs.insert(tab.tab_id()));
        drop(recorded_tabs);

        if dying_tabs.is_empty() {
            return Ok(0);
        }

        let workspace = window.get_workspace().to_string();
        let window_closing = surviving_count == 0;
        let now_str = Utc::now().to_rfc3339();
        let mut skipped = 0usize;

        // Multiple non-pinned tabs dying together as the whole window closes -> Window entry.
        if window_closing && dying_tabs.len() >= 2 {
            let active_tab_id = window.get_active_tab().map(|t| t.tab_id());
            let mut states = Vec::new();
            let mut active_idx = 0usize;
            for (_, tab) in &dying_tabs {
                if tab.get_zone() == TabZone::Pinned {
                    continue;
                }
                if let Some(mut state) = snapshot_tab_state(tab, &mut skipped) {
                    state.pin_id = None;
                    if Some(tab.tab_id()) == active_tab_id {
                        active_idx = states.len();
                    }
                    states.push(state);
                }
            }
            if !states.is_empty() {
                self.recorded_closed_windows.lock().insert(window_id);
                let _ = self.remove_live_window_snapshot_at(window_id, live_path);
                let referenced: HashSet<&str> =
                    states.iter().filter_map(|t| t.group_id.as_deref()).collect();
                let groups = window
                    .ordered_groups()
                    .into_iter()
                    .filter(|g| referenced.contains(g.id.as_str()))
                    .collect();
                let count = states.len();
                push_entry_at(
                    closed_path,
                    ClosedEntry::Window {
                        id: generate_unique_id("closed-win"),
                        closed_at: now_str,
                        workspace,
                        active_tab: active_idx,
                        reason: "close".to_string(),
                        groups,
                        tabs: states,
                    },
                )?;
                return Ok(count);
            }
            return Ok(0);
        }

        let mut pushed = 0usize;
        for (idx, tab) in dying_tabs {
            let group = window.tab_group(&tab);
            if let Some(mut state) = snapshot_tab_state(&tab, &mut skipped) {
                state.pin_id = None;
                if window_closing && group.is_none() && is_trivial_home_blank_tab(&state) {
                    continue;
                }
                push_entry_at(
                    closed_path,
                    ClosedEntry::Tab {
                        id: generate_unique_id("closed-tab"),
                        closed_at: now_str.clone(),
                        tab_index: idx,
                        workspace: workspace.clone(),
                        from_window_close: window_closing,
                        group,
                        tab: state,
                    },
                )?;
                pushed += 1;
            }
        }
        if window_closing {
            self.recorded_closed_windows.lock().insert(window_id);
            let _ = self.remove_live_window_snapshot_at(window_id, live_path);
        }
        Ok(pushed)
    }

    /// Record a closing window's non-Pinned tabs into `closed-tabs.json` and
    /// remove it from `live-sessions.json`. Safe against duplicate calls for
    /// the same `window_id`.
    pub(crate) fn record_closing_window(&self, window_id: WindowId, window: &Window, reason: &str) {
        if skip_session_history() {
            return;
        }
        let closed_path = closed_tabs_path();
        let live_path = live_sessions_path();
        if let Err(err) =
            self.record_closing_window_at(window_id, window, reason, &closed_path, &live_path)
        {
            log::warn!("record closing window {window_id}: {err:#}");
        }
    }

    pub fn record_closing_window_at(
        &self,
        window_id: WindowId,
        window: &Window,
        reason: &str,
        closed_path: &Path,
        live_path: &Path,
    ) -> Result<bool> {
        {
            let mut recorded = self.recorded_closed_windows.lock();
            if !recorded.insert(window_id) {
                return Ok(false);
            }
        }

        // Mark contained tabs recorded so downstream teardown never double-records them.
        {
            let mut recorded_tabs = self.recorded_closed_tabs.lock();
            for tab in window.iter_tabs() {
                recorded_tabs.insert(tab.tab_id());
            }
        }

        let (tabs, groups, active_tab) = snapshot_non_pinned_window_tabs(window);
        // Always remove the closing window from live-sessions.json first (lock order: live -> closed).
        let _ = self.remove_live_window_snapshot_at(window_id, live_path);

        if tabs.is_empty()
            || (tabs.len() == 1 && groups.is_empty() && is_trivial_home_blank_tab(&tabs[0]))
        {
            return Ok(false);
        }

        let workspace = window.get_workspace().to_string();
        let entry = ClosedEntry::Window {
            id: generate_unique_id("closed-win"),
            closed_at: Utc::now().to_rfc3339(),
            workspace,
            active_tab,
            reason: reason.to_string(),
            groups,
            tabs,
        };
        push_entry_at(closed_path, entry)?;
        Ok(true)
    }

    /// Record every currently open window during graceful `QuitApplication`.
    /// `focused_window` (if known) is pushed last so it lands on top of the
    /// LIFO stack and is restored first.
    pub fn record_all_windows_closing(&self, focused_window: Option<WindowId>) {
        if skip_session_history() {
            return;
        }
        let closed_path = closed_tabs_path();
        let live_path = live_sessions_path();
        if let Err(err) =
            self.record_all_windows_closing_at(focused_window, &closed_path, &live_path)
        {
            log::warn!("record all windows closing: {err:#}");
        }
    }

    pub fn record_all_windows_closing_at(
        &self,
        focused_window: Option<WindowId>,
        closed_path: &Path,
        live_path: &Path,
    ) -> Result<usize> {
        let mut window_ids = self.iter_windows();
        window_ids.sort_unstable();
        if let Some(focused) = focused_window {
            if let Some(pos) = window_ids.iter().position(|&id| id == focused) {
                let id = window_ids.remove(pos);
                window_ids.push(id);
            }
        }
        let mut count = 0usize;
        for window_id in window_ids {
            if let Some(window) = self.get_window(window_id) {
                if self.record_closing_window_at(
                    window_id,
                    &window,
                    "quit",
                    closed_path,
                    live_path,
                )? {
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    /// Snapshot all open windows' non-Pinned tabs into `live-sessions.json`
    /// for crash recovery. Skips disk I/O when nothing has changed since the
    /// last snapshot written by this instance.
    pub fn sync_live_sessions(&self) {
        if skip_session_history() {
            return;
        }
        let live_path = live_sessions_path();
        if let Err(err) = self.sync_live_sessions_at(&live_path) {
            log::warn!("sync live sessions: {err:#}");
        }
    }

    pub fn sync_live_sessions_at(&self, live_path: &Path) -> Result<bool> {
        let mut window_ids = self.iter_windows();
        window_ids.sort_unstable();
        let pid = std::process::id();
        let instance_id = self.instance_id().to_string();
        let now_str = Utc::now().to_rfc3339();

        let mut snapshots: Vec<LiveWindowSnapshot> = Vec::new();
        let mut fingerprint: Vec<(WindowId, String, usize, Vec<TabGroup>, Vec<TabState>)> =
            Vec::new();
        for window_id in window_ids {
            let Some(window) = self.get_window(window_id) else {
                continue;
            };
            let (tabs, groups, active_tab) = snapshot_non_pinned_window_tabs(&window);
            if tabs.is_empty() {
                continue;
            }
            let workspace = window.get_workspace().to_string();
            fingerprint.push((
                window_id,
                workspace.clone(),
                active_tab,
                groups.clone(),
                tabs.clone(),
            ));
            snapshots.push(LiveWindowSnapshot {
                pid,
                instance_id: instance_id.clone(),
                window_id,
                updated_at: now_str.clone(),
                workspace,
                active_tab,
                groups,
                tabs,
            });
        }

        let digest = serde_json::to_vec(&fingerprint).unwrap_or_default();
        {
            let last = self.last_live_snapshot_digest.lock();
            if last.as_deref() == Some(digest.as_slice()) {
                return Ok(false);
            }
        }

        let _lock = FileLockGuard::acquire(live_path)?;
        let mut file = read_live_file(live_path)?;
        file.version = LIVE_SESSIONS_VERSION;
        file.windows
            .retain(|entry| entry.instance_id != instance_id);
        file.windows.extend(snapshots);
        write_live_file(live_path, &file)?;

        *self.last_live_snapshot_digest.lock() = Some(digest);
        Ok(true)
    }

    fn remove_live_window_snapshot_at(&self, window_id: WindowId, live_path: &Path) -> Result<()> {
        let instance_id = self.instance_id();
        let _lock = FileLockGuard::acquire(live_path)?;
        let mut file = read_live_file(live_path)?;
        let before = file.windows.len();
        file.windows
            .retain(|entry| !(entry.instance_id == instance_id && entry.window_id == window_id));
        if file.windows.len() != before {
            write_live_file(live_path, &file)?;
            *self.last_live_snapshot_digest.lock() = None;
        }
        Ok(())
    }

    /// Schedule a debounced `sync_live_sessions()` run on the main thread.
    /// Coalesces rapid bursts of tab/pane/cwd updates into a single write.
    pub fn schedule_live_session_sync(&self) {
        if skip_session_history() || !promise::spawn::is_scheduler_configured() {
            return;
        }
        if self
            .live_sync_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        promise::spawn::spawn_into_main_thread(async move {
            smol::Timer::after(LIVE_SYNC_DEBOUNCE).await;
            if let Some(mux) = Mux::try_get() {
                mux.live_sync_scheduled.store(false, Ordering::Release);
                mux.sync_live_sessions();
            }
        })
        .detach();
    }

    /// Start the once-per-process periodic crash-snapshot heartbeat (30s).
    /// Idle windows produce zero disk writes thanks to the digest check.
    pub fn ensure_live_session_timer_started(&self) {
        if skip_session_history() || !promise::spawn::is_scheduler_configured() {
            return;
        }
        if self
            .live_sync_timer_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        promise::spawn::spawn_into_main_thread(async move {
            loop {
                smol::Timer::after(LIVE_SYNC_PERIODIC).await;
                let Some(mux) = Mux::try_get() else {
                    break;
                };
                if mux.is_empty() {
                    continue;
                }
                mux.sync_live_sessions();
            }
        })
        .detach();
    }

    /// Inspect `live-sessions.json` for entries belonging to dead WezTerm
    /// processes (crash / OOM / reboot) and promote their non-Pinned window
    /// snapshots onto the top of `closed-tabs.json`.
    ///
    /// When `skip_promotion` is true (e.g. controlled `wezterm-fork.py -Action
    /// Restart` armed the `skip-pin-restore` sentinel), dead live entries are
    /// simply discarded without pushing duplicate crash entries.
    pub fn promote_crashed_sessions(&self) -> usize {
        if skip_session_history() {
            return 0;
        }
        // Main respects `wezterm-fork -Action Restart`'s skip-pin-restore sentinel
        // (because `restore-workspace --replace` restores main). Quake is not
        // restored by `restore-workspace`, so Quake always promotes its own
        // isolated `live-sessions-quake.json` into `closed-tabs-quake.json`.
        let skip_promotion = !is_quake_mode() && self.startup_skip_restore_active();
        let closed_path = closed_tabs_path();
        let live_path = live_sessions_path();
        match self.promote_crashed_sessions_at(&live_path, &closed_path, skip_promotion) {
            Ok(n) => n,
            Err(err) => {
                log::warn!("promote crashed sessions: {err:#}");
                0
            }
        }
    }

    pub fn promote_crashed_sessions_at(
        &self,
        live_path: &Path,
        closed_path: &Path,
        skip_promotion: bool,
    ) -> Result<usize> {
        // Lock ordering invariant: live-sessions first, then closed-tabs.
        let _live_lock = FileLockGuard::acquire(live_path)?;
        let mut live_file = read_live_file(live_path)?;
        if live_file.windows.is_empty() {
            return Ok(0);
        }

        let mut alive = Vec::new();
        let mut dead = Vec::new();
        for snap in live_file.windows.drain(..) {
            if live_snapshot_is_alive(self, &snap) {
                alive.push(snap);
            } else {
                dead.push(snap);
            }
        }
        if dead.is_empty() {
            return Ok(0);
        }

        let mut promoted = 0usize;
        if !skip_promotion {
            // Oldest first so the most recently updated crashed window lands on top.
            dead.sort_by(|a, b| {
                a.updated_at
                    .cmp(&b.updated_at)
                    .then_with(|| a.window_id.cmp(&b.window_id))
            });
            let _closed_lock = FileLockGuard::acquire(closed_path)?;
            let mut closed_file = read_closed_file(closed_path)?;
            closed_file.version = CLOSED_TABS_VERSION;
            let now_str = Utc::now().to_rfc3339();
            for snap in dead {
                if snap.tabs.is_empty()
                    || (snap.tabs.len() == 1
                        && snap.groups.is_empty()
                        && is_trivial_home_blank_tab(&snap.tabs[0]))
                {
                    continue;
                }
                let active_tab = snap.active_tab.min(snap.tabs.len().saturating_sub(1));
                closed_file.entries.push(ClosedEntry::Window {
                    id: generate_unique_id("closed-crash"),
                    closed_at: now_str.clone(),
                    workspace: snap.workspace,
                    active_tab,
                    reason: "crash".to_string(),
                    groups: snap.groups,
                    tabs: snap.tabs,
                });
                promoted += 1;
            }
            if promoted > 0 {
                trim_closed_entries(&mut closed_file.entries);
                write_closed_file(closed_path, &closed_file)?;
            }
        }

        live_file.windows = alive;
        write_live_file(live_path, &live_file)?;
        Ok(promoted)
    }

    /// Pop the top entry from `closed-tabs.json` and restore it into
    /// `window_id` (or into a newly spawned window when popping a multi-tab
    /// closed window while `window_id` already has active content).
    pub async fn reopen_closed_into_window(&self, window_id: WindowId) -> Result<ReopenOutcome> {
        if skip_session_history() {
            return Ok(ReopenOutcome {
                kind: "empty".to_string(),
                ..Default::default()
            });
        }
        let closed_path = closed_tabs_path();
        let live_path = live_sessions_path();
        self.reopen_closed_into_window_at(window_id, &closed_path, &live_path)
            .await
    }

    /// Pop a specific entry by ID from `closed-tabs.json` and restore it.
    pub async fn reopen_closed_by_id_into_window(
        &self,
        window_id: WindowId,
        entry_id: &str,
    ) -> Result<ReopenOutcome> {
        if skip_session_history() {
            return Ok(ReopenOutcome {
                kind: "empty".to_string(),
                ..Default::default()
            });
        }
        let closed_path = closed_tabs_path();
        let live_path = live_sessions_path();
        self.reopen_closed_selection_into_window_at(
            window_id,
            Some(entry_id),
            &closed_path,
            &live_path,
        )
        .await
    }

    pub async fn reopen_closed_into_window_at(
        &self,
        window_id: WindowId,
        closed_path: &Path,
        live_path: &Path,
    ) -> Result<ReopenOutcome> {
        self.reopen_closed_selection_into_window_at(window_id, None, closed_path, live_path)
            .await
    }

    pub async fn reopen_closed_selection_into_window_at(
        &self,
        window_id: WindowId,
        entry_id: Option<&str>,
        closed_path: &Path,
        live_path: &Path,
    ) -> Result<ReopenOutcome> {
        let _operation = self.session_operation.lock().await;
        if self.get_window(window_id).is_none() {
            anyhow::bail!("no such window {window_id}");
        }

        // Defensively promote any crashed foreign instance before popping.
        let _ = self.promote_crashed_sessions_at(live_path, closed_path, false);

        let popped = match entry_id {
            Some(id) => pop_entry_by_id_at(closed_path, id)?,
            None => pop_entry_at(closed_path)?,
        };
        let Some((entry, remaining)) = popped else {
            return Ok(ReopenOutcome {
                kind: "empty".to_string(),
                ..Default::default()
            });
        };

        let mut agent_stagger =
            AgentRestoreStagger::new(AGENT_RESTORE_STAGGER, MAX_AGENT_RESTORE_STAGGER_TOTAL);

        match entry.clone() {
            ClosedEntry::Tab {
                mut tab,
                tab_index,
                from_window_close,
                group,
                ..
            } => {
                let replaceable = if from_window_close {
                    self.get_window(window_id)
                        .and_then(|w| replaceable_single_normal_tab(&w))
                } else {
                    None
                };
                let workspace = self
                    .get_window(window_id)
                    .map(|w| w.get_workspace().to_string())
                    .unwrap_or_else(|| crate::DEFAULT_WORKSPACE.to_string());
                let restored_is_pinned = tab.zone == TabZone::Pinned;
                if restored_is_pinned {
                    tab.pin_id = Some(generate_unique_id("pin"));
                    tab.group_id = None;
                } else {
                    tab.pin_id = None;
                }

                let outcome = match restore_tab_into_window(
                    self,
                    &tab,
                    Some(window_id),
                    &workspace,
                    &mut agent_stagger,
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        let _ = push_entry_at(closed_path, entry);
                        return Err(err);
                    }
                };

                let restored_tab_id = outcome.tab.tab_id();
                let mut replaced_empty_tab = false;
                if let Some(empty_tab_id) = replaceable {
                    if empty_tab_id != restored_tab_id
                        && self.window_containing_tab(empty_tab_id) == Some(window_id)
                    {
                        self.remove_tab(empty_tab_id);
                        replaced_empty_tab = true;
                    }
                }

                if let Some(mut window) = self.get_window_mut(window_id) {
                    if tab.zone == TabZone::Normal {
                        if let Some(mut saved_grp) = group {
                            if window.get_group(&saved_grp.id).is_some() {
                                // Original group still exists: rejoin at original index and expand on activation.
                                let _ = window.add_tab_to_group(
                                    restored_tab_id,
                                    &saved_grp.id,
                                    Some(tab_index),
                                );
                            } else {
                                // Original group disappeared when its last tab closed: recreate it.
                                saved_grp.collapsed = false;
                                let gid = saved_grp.id.clone();
                                window.insert_group_meta(saved_grp);
                                outcome.tab.set_group_id_raw(Some(gid));
                                window.move_tab_to_zone_index(restored_tab_id, tab_index);
                                window.normalize_zone_order();
                            }
                        } else {
                            window.move_tab_to_zone_index(restored_tab_id, tab_index);
                        }
                    } else {
                        window.move_tab_to_zone_index(restored_tab_id, tab_index);
                    }
                    if let Some(idx) = window.get_tab_idx_for_id(restored_tab_id) {
                        window.remember_and_set_active_tab_idx(idx);
                    }
                }
                if restored_is_pinned {
                    self.sync_pinned_tabs_in_window(window_id);
                }
                self.recompute_pane_count();
                self.schedule_live_session_sync();

                Ok(ReopenOutcome {
                    kind: "tab".to_string(),
                    tabs: 1,
                    panes: outcome.panes,
                    failed: 0,
                    failed_panes: outcome.failed_panes,
                    new_window: false,
                    replaced_empty_tab,
                    window_id: Some(window_id),
                    remaining,
                })
            }
            ClosedEntry::Group {
                mut group,
                tabs: saved_tabs,
                insert_index,
                ..
            } => {
                if saved_tabs.is_empty() {
                    return Ok(ReopenOutcome {
                        kind: "empty".to_string(),
                        remaining,
                        ..Default::default()
                    });
                }

                let workspace = self
                    .get_window(window_id)
                    .map(|w| w.get_workspace().to_string())
                    .unwrap_or_else(|| crate::DEFAULT_WORKSPACE.to_string());

                // Avoid colliding with an already-live group ID in this window.
                let group_id_collides = self
                    .get_window(window_id)
                    .is_some_and(|w| w.get_group(&group.id).is_some());
                if group_id_collides || group.id.trim().is_empty() {
                    group.id = generate_unique_id("grp");
                }
                let final_gid = group.id.clone();
                let was_collapsed = group.collapsed;

                let mut restored_tabs: Vec<TabId> = Vec::new();
                let mut total_panes = 0usize;
                let mut failed_tabs = 0usize;
                let mut failed_panes = 0usize;

                for (idx, saved_tab) in saved_tabs.iter().enumerate() {
                    let mut tab_copy = saved_tab.clone();
                    tab_copy.zone = TabZone::Normal;
                    tab_copy.pin_id = None;
                    tab_copy.group_id = Some(final_gid.clone());
                    match restore_tab_into_window(
                        self,
                        &tab_copy,
                        Some(window_id),
                        &workspace,
                        &mut agent_stagger,
                    )
                    .await
                    {
                        Ok(outcome) => {
                            total_panes += outcome.panes;
                            failed_panes += outcome.failed_panes;
                            restored_tabs.push(outcome.tab.tab_id());
                        }
                        Err(err) => {
                            log::warn!("reopen closed group tab {idx}: {err:#}");
                            failed_tabs += 1;
                            failed_panes += tab_copy.panes.len().max(1);
                        }
                    }
                }

                if restored_tabs.is_empty() {
                    let _ = push_entry_at(closed_path, entry);
                    anyhow::bail!("failed to restore any tab from closed group");
                }

                if let Some(mut window) = self.get_window_mut(window_id) {
                    let has_other_visible = window
                        .iter_tabs()
                        .enumerate()
                        .any(|(i, t)| !restored_tabs.contains(&t.tab_id()) && !window.is_tab_in_collapsed_group(i));
                    group.collapsed = was_collapsed && has_other_visible;
                    window.insert_group_meta(group);
                    // Position the first restored tab near `insert_index` in Normal,
                    // then `normalize_zone_order` compacts the whole group there.
                    window.move_tab_to_zone_index(restored_tabs[0], insert_index);
                    window.normalize_zone_order();
                    if !was_collapsed || !has_other_visible {
                        if let Some(idx) = window.get_tab_idx_for_id(restored_tabs[0]) {
                            window.remember_and_set_active_tab_idx(idx);
                        }
                    }
                }
                self.recompute_pane_count();
                self.schedule_live_session_sync();

                Ok(ReopenOutcome {
                    kind: "group".to_string(),
                    tabs: restored_tabs.len(),
                    panes: total_panes,
                    failed: failed_tabs,
                    failed_panes,
                    new_window: false,
                    replaced_empty_tab: false,
                    window_id: Some(window_id),
                    remaining,
                })
            }
            ClosedEntry::Window {
                tabs: saved_tabs,
                groups: saved_groups,
                active_tab,
                workspace: saved_workspace,
                ..
            } => {
                if saved_tabs.is_empty() {
                    return Ok(ReopenOutcome {
                        kind: "empty".to_string(),
                        remaining,
                        ..Default::default()
                    });
                }

                let replaceable = self
                    .get_window(window_id)
                    .and_then(|w| replaceable_single_normal_tab(&w));
                let use_new_window = replaceable.is_none() && saved_tabs.len() >= 2;
                let current_workspace = self
                    .get_window(window_id)
                    .map(|w| w.get_workspace().to_string())
                    .unwrap_or_else(|| crate::DEFAULT_WORKSPACE.to_string());
                let workspace = if use_new_window && !saved_workspace.is_empty() {
                    saved_workspace.clone()
                } else {
                    current_workspace
                };

                // Remap any group IDs that collide with live groups in target window.
                let mut gid_remap: HashMap<String, String> = HashMap::new();
                let mut remapped_groups: Vec<TabGroup> = Vec::with_capacity(saved_groups.len());
                {
                    let existing_window = if use_new_window {
                        None
                    } else {
                        self.get_window(window_id)
                    };
                    for mut grp in saved_groups {
                        let collides = existing_window
                            .as_ref()
                            .is_some_and(|w| w.get_group(&grp.id).is_some());
                        if collides || grp.id.trim().is_empty() {
                            let new_id = generate_unique_id("grp");
                            gid_remap.insert(grp.id.clone(), new_id.clone());
                            grp.id = new_id;
                        }
                        remapped_groups.push(grp);
                    }
                }

                let mut dest_window: Option<WindowId> = if use_new_window {
                    None
                } else {
                    Some(window_id)
                };
                let mut restored_tabs: Vec<(usize, TabId)> = Vec::new();
                let mut total_panes = 0usize;
                let mut failed_tabs = 0usize;
                let mut failed_panes = 0usize;

                for (idx, saved_tab) in saved_tabs.iter().enumerate() {
                    let mut tab_copy = saved_tab.clone();
                    // Pinned tabs are owned by pinned-tabs.json; avoid creating duplicates.
                    if tab_copy.zone == TabZone::Pinned {
                        tab_copy.zone = TabZone::Normal;
                        tab_copy.group_id = None;
                    }
                    tab_copy.pin_id = None;
                    if let Some(old_gid) = tab_copy.group_id.clone() {
                        if let Some(new_gid) = gid_remap.get(&old_gid) {
                            tab_copy.group_id = Some(new_gid.clone());
                        }
                    }
                    match restore_tab_into_window(
                        self,
                        &tab_copy,
                        dest_window,
                        &workspace,
                        &mut agent_stagger,
                    )
                    .await
                    {
                        Ok(outcome) => {
                            dest_window = Some(outcome.window_id);
                            total_panes += outcome.panes;
                            failed_panes += outcome.failed_panes;
                            restored_tabs.push((idx, outcome.tab.tab_id()));
                        }
                        Err(err) => {
                            log::warn!("reopen closed window tab {idx}: {err:#}");
                            failed_tabs += 1;
                            failed_panes += tab_copy.panes.len().max(1);
                        }
                    }
                }

                if restored_tabs.is_empty() {
                    let _ = push_entry_at(closed_path, entry);
                    anyhow::bail!("failed to restore any tab from closed window");
                }

                let dest_window_id = dest_window.unwrap_or(window_id);
                let mut replaced_empty_tab = false;
                if !use_new_window {
                    if let Some(empty_tab_id) = replaceable {
                        if self.window_containing_tab(empty_tab_id) == Some(dest_window_id) {
                            self.remove_tab(empty_tab_id);
                            replaced_empty_tab = true;
                        }
                    }
                }

                if let Some(mut window) = self.get_window_mut(dest_window_id) {
                    for grp in remapped_groups {
                        window.insert_group_meta(grp);
                    }
                    window.normalize_zone_order();
                    if let Some((_, target_tab_id)) = restored_tabs
                        .iter()
                        .find(|(idx, _)| *idx == active_tab)
                        .or_else(|| restored_tabs.last())
                    {
                        if let Some(idx) = window.get_tab_idx_for_id(*target_tab_id) {
                            window.remember_and_set_active_tab_idx(idx);
                        }
                    }
                }
                if use_new_window {
                    self.notify(MuxNotification::WindowActivationRequested(dest_window_id));
                }
                self.recompute_pane_count();
                self.schedule_live_session_sync();

                Ok(ReopenOutcome {
                    kind: "window".to_string(),
                    tabs: restored_tabs.len(),
                    panes: total_panes,
                    failed: failed_tabs,
                    failed_panes,
                    new_window: use_new_window,
                    replaced_empty_tab,
                    window_id: Some(dest_window_id),
                    remaining,
                })
            }
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{alloc_domain_id, Domain, DomainId, DomainState};
    use crate::pane::{
        ForEachPaneLogicalLine, LogicalLine, Pane, PaneId, WithPaneLines,
    };
    use crate::renderable::{RenderableDimensions, StableCursorPosition};
    use crate::session::{PaneState, SpawnInfo};
    use async_trait::async_trait;
    use parking_lot::{MappedMutexGuard, Mutex};
    use portable_pty::CommandBuilder;
    use rangeset::RangeSet;
    use std::collections::{BTreeMap, HashMap};
    use std::ops::Range;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use url::Url;
    use termwiz::surface::SequenceNo;
    use wezterm_term::color::ColorPalette;
    use wezterm_term::{KeyCode, KeyModifiers, Line, MouseEvent, StableRowIndex, TerminalSize};

    use crate::TEST_MUX_LOCK;
    static NEXT_TEST_PANE_ID: AtomicUsize = AtomicUsize::new(10_000);

    struct TestPane {
        id: PaneId,
        domain_id: DomainId,
        title: Mutex<String>,
        cwd: Mutex<Option<Url>>,
        fg: Mutex<Option<String>>,
        dead: AtomicBool,
        spawn_info: Mutex<Option<SpawnInfo>>,
        user_vars: Mutex<HashMap<String, String>>,
    }

    impl TestPane {
        fn new(domain_id: DomainId, cwd: &str, fg: Option<&str>) -> Arc<Self> {
            let id = NEXT_TEST_PANE_ID.fetch_add(1, Ordering::Relaxed);
            Arc::new(Self {
                id,
                domain_id,
                title: Mutex::new("zsh".to_string()),
                cwd: Mutex::new(Url::from_directory_path(cwd).ok()),
                fg: Mutex::new(fg.map(str::to_string)),
                dead: AtomicBool::new(false),
                spawn_info: Mutex::new(Some(SpawnInfo {
                    argv: vec!["zsh".to_string(), "-i".to_string()],
                    cwd: Some(cwd.to_string()),
                    env: BTreeMap::new(),
                    domain: "local".to_string(),
                    skip_domain_fixup: false,
                })),
                user_vars: Mutex::new(HashMap::new()),
            })
        }

        fn set_user_var(&self, k: &str, v: &str) {
            self.user_vars
                .lock()
                .insert(k.to_string(), v.to_string());
        }

        fn mark_dead(&self) {
            self.dead.store(true, Ordering::Relaxed);
        }
    }

    impl Pane for TestPane {
        fn pane_id(&self) -> PaneId {
            self.id
        }
        fn get_cursor_position(&self) -> StableCursorPosition {
            unimplemented!()
        }
        fn get_current_seqno(&self) -> SequenceNo {
            unimplemented!()
        }
        fn get_changed_since(
            &self,
            _lines: Range<StableRowIndex>,
            _: SequenceNo,
        ) -> RangeSet<StableRowIndex> {
            unimplemented!()
        }
        fn with_lines_mut(
            &self,
            _stable_range: Range<StableRowIndex>,
            _with_lines: &mut dyn WithPaneLines,
        ) {
            unimplemented!()
        }
        fn for_each_logical_line_in_stable_range_mut(
            &self,
            _lines: Range<StableRowIndex>,
            _for_line: &mut dyn ForEachPaneLogicalLine,
        ) {
            unimplemented!()
        }
        fn get_lines(&self, _lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
            unimplemented!()
        }
        fn get_logical_lines(&self, _lines: Range<StableRowIndex>) -> Vec<LogicalLine> {
            unimplemented!()
        }
        fn get_dimensions(&self) -> RenderableDimensions {
            unimplemented!()
        }
        fn get_title(&self) -> String {
            self.title.lock().clone()
        }
        fn send_paste(&self, _text: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn reader(&self) -> anyhow::Result<Option<Box<dyn std::io::Read + Send>>> {
            Ok(None)
        }
        fn writer(&self) -> MappedMutexGuard<'_, dyn std::io::Write> {
            unimplemented!()
        }
        fn resize(&self, _size: TerminalSize) -> anyhow::Result<()> {
            Ok(())
        }
        fn key_down(&self, _key: KeyCode, _mods: KeyModifiers) -> anyhow::Result<()> {
            Ok(())
        }
        fn key_up(&self, _: KeyCode, _: KeyModifiers) -> anyhow::Result<()> {
            Ok(())
        }
        fn mouse_event(&self, _event: MouseEvent) -> anyhow::Result<()> {
            Ok(())
        }
        fn is_dead(&self) -> bool {
            self.dead.load(Ordering::Relaxed)
        }
        fn palette(&self) -> ColorPalette {
            unimplemented!()
        }
        fn domain_id(&self) -> DomainId {
            self.domain_id
        }
        fn is_mouse_grabbed(&self) -> bool {
            false
        }
        fn is_alt_screen_active(&self) -> bool {
            false
        }
        fn get_current_working_dir(&self, _policy: CachePolicy) -> Option<Url> {
            self.cwd.lock().clone()
        }
        fn get_foreground_process_name(&self, _policy: CachePolicy) -> Option<String> {
            self.fg.lock().clone()
        }
        fn get_spawn_info(&self) -> Option<SpawnInfo> {
            self.spawn_info.lock().clone()
        }
        fn set_spawn_info(&self, info: Option<SpawnInfo>) {
            *self.spawn_info.lock() = info;
        }
        fn copy_user_vars(&self) -> HashMap<String, String> {
            self.user_vars.lock().clone()
        }
        fn set_user_var(&self, name: &str, value: Option<&str>) {
            let mut vars = self.user_vars.lock();
            match value {
                Some(v) => {
                    vars.insert(name.to_string(), v.to_string());
                }
                None => {
                    vars.remove(name);
                }
            }
        }
    }

    struct TestDomain {
        id: DomainId,
    }

    impl TestDomain {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                id: alloc_domain_id(),
            })
        }
    }

    #[async_trait(?Send)]
    impl Domain for TestDomain {
        async fn spawn_pane(
            &self,
            _size: TerminalSize,
            command: Option<CommandBuilder>,
            command_dir: Option<String>,
        ) -> anyhow::Result<Arc<dyn Pane>> {
            let cwd = command_dir.unwrap_or_else(|| "/tmp".to_string());
            let pane = TestPane::new(self.id, &cwd, Some("zsh"));
            if let Some(cmd) = command {
                let argv: Vec<String> = cmd
                    .get_argv()
                    .iter()
                    .map(|a| a.to_string_lossy().to_string())
                    .collect();
                if !argv.is_empty() {
                    pane.set_spawn_info(Some(SpawnInfo {
                        argv,
                        cwd: Some(cwd),
                        env: BTreeMap::new(),
                        domain: "local".to_string(),
                        skip_domain_fixup: false,
                    }));
                }
            }
            let pane: Arc<dyn Pane> = pane;
            Mux::get().add_pane(&pane)?;
            Ok(pane)
        }

        async fn spawn_pane_for_restore(
            &self,
            size: TerminalSize,
            command: Option<CommandBuilder>,
            command_dir: Option<String>,
            _skip_domain_fixup: bool,
        ) -> anyhow::Result<Arc<dyn Pane>> {
            self.spawn_pane(size, command, command_dir).await
        }

        fn domain_id(&self) -> DomainId {
            self.id
        }

        fn domain_name(&self) -> &str {
            "local"
        }

        async fn attach(&self, _window_id: Option<WindowId>) -> anyhow::Result<()> {
            Ok(())
        }

        fn detachable(&self) -> bool {
            false
        }

        fn detach(&self) -> anyhow::Result<()> {
            Ok(())
        }

        fn state(&self) -> DomainState {
            DomainState::Attached
        }
    }

    static INIT_TEST_SCHEDULER: std::sync::Once = std::sync::Once::new();

    fn setup_test_mux() -> (Arc<Mux>, Arc<TestDomain>) {
        INIT_TEST_SCHEDULER.call_once(|| {
            if !promise::spawn::is_scheduler_configured() {
                promise::spawn::set_schedulers(Box::new(|_| {}), Box::new(|_| {}));
            }
        });
        let domain = TestDomain::new();
        let domain_arc: Arc<dyn Domain> = domain.clone();
        let mux = Arc::new(Mux::new(Some(domain_arc)));
        Mux::set_mux(&mux);
        (mux, domain)
    }

    fn add_test_tab(
        mux: &Mux,
        domain: &TestDomain,
        window_id: WindowId,
        cwd: &str,
        title: &str,
        zone: TabZone,
        fg: Option<&str>,
    ) -> (Arc<Tab>, Arc<TestPane>) {
        let size = TerminalSize::default();
        let pane = TestPane::new(domain.id, cwd, fg);
        let pane_dyn: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_dyn).unwrap();
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane_dyn);
        if !title.is_empty() {
            tab.set_title(title);
        }
        tab.set_zone_raw(zone);
        mux.add_tab_no_panes(&tab);
        mux.add_tab_to_window(&tab, window_id).unwrap();
        (tab, pane)
    }

    fn sample_tab(title: &str, cwd: &str, zone: TabZone) -> TabState {
        TabState {
            title: title.to_string(),
            pane: None,
            panes: vec![PaneState {
                cwd: Some(cwd.to_string()),
                argv: vec!["zsh".to_string(), "-i".to_string()],
                env: BTreeMap::new(),
                title: "zsh".to_string(),
                domain: Some("local".to_string()),
                skip_domain_fixup: false,
                user_vars: BTreeMap::from([(
                    "agent.model".to_string(),
                    "Gemini Neon".to_string(),
                )]),
            }],
            layout: None,
            active_pane: 0,
            zoomed: false,
            zone,
            pin_id: None,
            group_id: None,
            meta: BTreeMap::from([("color_mark".to_string(), "3".to_string())]),
        }
    }

    #[test]
    fn closed_tabs_file_lifo_and_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("closed-tabs.json");
        assert_eq!(count_entries_at(&path).unwrap(), 0);
        assert!(pop_entry_at(&path).unwrap().is_none());

        for i in 0..(MAX_CLOSED_ENTRIES + 5) {
            push_entry_at(
                &path,
                ClosedEntry::Tab {
                    id: format!("id-{i}"),
                    closed_at: "2026-12-23T00:00:00Z".to_string(),
                    tab_index: i,
                    workspace: "default".to_string(),
                    from_window_close: false,
                    group: None,
                    tab: sample_tab(&format!("tab-{i}"), "/tmp", TabZone::Normal),
                },
            )
            .unwrap();
        }
        assert_eq!(count_entries_at(&path).unwrap(), MAX_CLOSED_ENTRIES);

        let (top, remaining) = pop_entry_at(&path).unwrap().unwrap();
        assert_eq!(remaining, MAX_CLOSED_ENTRIES - 1);
        match top {
            ClosedEntry::Tab { id, tab, .. } => {
                assert_eq!(id, format!("id-{}", MAX_CLOSED_ENTRIES + 4));
                assert_eq!(tab.title, format!("tab-{}", MAX_CLOSED_ENTRIES + 4));
                assert_eq!(
                    tab.meta.get("color_mark").map(String::as_str),
                    Some("3")
                );
            }
            _ => panic!("expected Tab entry"),
        }

        // Pop the rest and ensure oldest 5 were trimmed.
        let mut last_id = String::new();
        while let Some((entry, _)) = pop_entry_at(&path).unwrap() {
            if let ClosedEntry::Tab { id, .. } = entry {
                last_id = id;
            }
        }
        assert_eq!(last_id, "id-5");
        assert_eq!(count_entries_at(&path).unwrap(), 0);
    }

    #[test]
    fn promote_crashed_sessions_moves_dead_windows_to_top_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let live_path = dir.path().join("live-sessions.json");
        let closed_path = dir.path().join("closed-tabs.json");
        let mux = Mux::new(None);

        // Pre-existing closed tab in history.
        push_entry_at(
            &closed_path,
            ClosedEntry::Tab {
                id: "old-tab".to_string(),
                closed_at: "2026-12-23T00:00:00Z".to_string(),
                tab_index: 0,
                workspace: "default".to_string(),
                from_window_close: false,
                group: None,
                tab: sample_tab("old", "/tmp/old", TabZone::Normal),
            },
        )
        .unwrap();

        // Two dead crashed windows (non-existent / non-wezterm PIDs).
        let live_file = LiveSessionsFile {
            version: LIVE_SESSIONS_VERSION,
            windows: vec![
                LiveWindowSnapshot {
                    pid: u32::MAX / 2,
                    instance_id: "dead-inst-2".to_string(),
                    window_id: 2,
                    updated_at: "2026-12-23T01:00:00Z".to_string(),
                    workspace: "work".to_string(),
                    active_tab: 1,
                    groups: vec![],
                    tabs: vec![
                        sample_tab("newer-a", "/tmp/a", TabZone::Normal),
                        sample_tab("newer-b", "/tmp/b", TabZone::Shelved),
                    ],
                },
                LiveWindowSnapshot {
                    pid: u32::MAX / 2 - 1,
                    instance_id: "dead-inst-1".to_string(),
                    window_id: 1,
                    updated_at: "2026-12-23T00:30:00Z".to_string(),
                    workspace: "default".to_string(),
                    active_tab: 0,
                    groups: vec![],
                    tabs: vec![sample_tab("older-win", "/tmp/c", TabZone::Normal)],
                },
            ],
        };
        write_live_file(&live_path, &live_file).unwrap();

        let promoted = mux
            .promote_crashed_sessions_at(&live_path, &closed_path, false)
            .unwrap();
        assert_eq!(promoted, 2);

        // Live file is now clean.
        assert!(read_live_file(&live_path).unwrap().windows.is_empty());

        // Top of closed stack is the more recently updated crashed window.
        let (first, rem1) = pop_entry_at(&closed_path).unwrap().unwrap();
        assert_eq!(rem1, 2);
        match first {
            ClosedEntry::Window {
                reason,
                workspace,
                active_tab,
                tabs,
                ..
            } => {
                assert_eq!(reason, "crash");
                assert_eq!(workspace, "work");
                assert_eq!(active_tab, 1);
                assert_eq!(tabs.len(), 2);
                assert_eq!(tabs[1].zone, TabZone::Shelved);
            }
            _ => panic!("expected Window entry"),
        }

        let (second, rem2) = pop_entry_at(&closed_path).unwrap().unwrap();
        assert_eq!(rem2, 1);
        assert!(matches!(second, ClosedEntry::Window { reason, .. } if reason == "crash"));

        let (third, rem3) = pop_entry_at(&closed_path).unwrap().unwrap();
        assert_eq!(rem3, 0);
        assert!(matches!(third, ClosedEntry::Tab { id, .. } if id == "old-tab"));
    }

    #[test]
    fn promote_crashed_sessions_discards_dead_entries_when_skip_promotion_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let live_path = dir.path().join("live-sessions.json");
        let closed_path = dir.path().join("closed-tabs.json");
        let mux = Mux::new(None);

        let live_file = LiveSessionsFile {
            version: LIVE_SESSIONS_VERSION,
            windows: vec![LiveWindowSnapshot {
                pid: u32::MAX / 2,
                instance_id: "restarted-inst".to_string(),
                window_id: 0,
                updated_at: "2026-12-23T01:00:00Z".to_string(),
                workspace: "default".to_string(),
                active_tab: 0,
                groups: vec![],
                tabs: vec![sample_tab("t1", "/tmp", TabZone::Normal)],
            }],
        };
        write_live_file(&live_path, &live_file).unwrap();

        let promoted = mux
            .promote_crashed_sessions_at(&live_path, &closed_path, true)
            .unwrap();
        assert_eq!(promoted, 0);
        assert!(read_live_file(&live_path).unwrap().windows.is_empty());
        assert_eq!(count_entries_at(&closed_path).unwrap(), 0);
    }

    #[test]
    fn shell_name_detection_cross_platform() {
        assert!(is_idle_shell_name("/usr/bin/zsh"));
        assert!(is_idle_shell_name("C:\\Program Files\\Git\\usr\\bin\\zsh.exe"));
        assert!(is_idle_shell_name("pwsh.exe"));
        assert!(is_idle_shell_name("bash"));
        assert!(!is_idle_shell_name("/usr/bin/vim"));
        assert!(!is_idle_shell_name("agy"));
        assert!(!is_idle_shell_name("claude"));
        assert!(!is_idle_shell_name("codex"));
        assert!(!is_idle_shell_name("ssh"));
    }

    #[test]
    fn replaceable_single_normal_tab_checks_all_guards() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let wid = *mux.new_empty_window(Some("default".to_string()), None);

        // 1 Pinned + 1 untouched Normal tab -> Normal tab is replaceable!
        let (_pin_tab, _) =
            add_test_tab(&mux, &domain, wid, "/tmp/pin", "Pinned", TabZone::Pinned, Some("agy"));
        let (normal_tab, normal_pane) =
            add_test_tab(&mux, &domain, wid, "/tmp", "", TabZone::Normal, Some("zsh"));
        assert_eq!(
            replaceable_single_normal_tab(&mux.get_window(wid).unwrap()),
            Some(normal_tab.tab_id())
        );

        // Foreground running vim -> NOT replaceable.
        *normal_pane.fg.lock() = Some("/usr/bin/vim".to_string());
        assert_eq!(
            replaceable_single_normal_tab(&mux.get_window(wid).unwrap()),
            None
        );
        *normal_pane.fg.lock() = Some("zsh".to_string());

        // Active agent var -> NOT replaceable.
        normal_pane.set_user_var("agent.name", "agy");
        assert_eq!(
            replaceable_single_normal_tab(&mux.get_window(wid).unwrap()),
            None
        );
        normal_pane.user_vars.lock().clear();

        // Manual title -> NOT replaceable.
        normal_tab.set_title("My Work");
        assert_eq!(
            replaceable_single_normal_tab(&mux.get_window(wid).unwrap()),
            None
        );
        normal_tab.set_title("");

        // Shelved tab -> NOT replaceable.
        normal_tab.set_zone_raw(TabZone::Shelved);
        assert_eq!(
            replaceable_single_normal_tab(&mux.get_window(wid).unwrap()),
            None
        );
        normal_tab.set_zone_raw(TabZone::Normal);

        // Adding a 2nd normal tab -> NOT replaceable.
        let (_tab2, _) =
            add_test_tab(&mux, &domain, wid, "/tmp", "", TabZone::Normal, Some("zsh"));
        assert_eq!(
            replaceable_single_normal_tab(&mux.get_window(wid).unwrap()),
            None
        );
    }

    #[test]
    fn reopen_closed_window_replaces_empty_tab_and_preserves_pinned() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed-tabs.json");
        let live_path = dir.path().join("live-sessions.json");

        // Old window with 1 Pinned + 2 Normal + 1 Shelved tabs.
        let old_wid = *mux.new_empty_window(Some("default".to_string()), None);
        let (_p, _) =
            add_test_tab(&mux, &domain, old_wid, "/tmp/pin", "Pin1", TabZone::Pinned, Some("zsh"));
        let (n1, _) =
            add_test_tab(&mux, &domain, old_wid, "/tmp/a", "Alpha", TabZone::Normal, Some("zsh"));
        n1.set_meta("color_mark", Some("2".to_string()));
        let (n2, _) =
            add_test_tab(&mux, &domain, old_wid, "/tmp/b", "Beta", TabZone::Normal, Some("zsh"));
        let (_s1, _) =
            add_test_tab(&mux, &domain, old_wid, "/tmp/s", "Shelf", TabZone::Shelved, Some("zsh"));
        {
            let mut w = mux.get_window_mut(old_wid).unwrap();
            let idx = w.get_tab_idx_for_id(n2.tab_id()).unwrap();
            w.set_active_tab_idx_without_saving(idx);
        }

        // Sync live sessions, then close the old window.
        assert!(mux.sync_live_sessions_at(&live_path).unwrap());
        // Second sync with no changes skips disk write.
        assert!(!mux.sync_live_sessions_at(&live_path).unwrap());

        {
            let w = mux.get_window(old_wid).unwrap();
            assert!(mux
                .record_closing_window_at(old_wid, &w, "close", &closed_path, &live_path)
                .unwrap());
            // Duplicate call for same window_id is ignored.
            assert!(!mux
                .record_closing_window_at(old_wid, &w, "close", &closed_path, &live_path)
                .unwrap());
        }
        // Live sessions no longer holds the closed window.
        assert!(read_live_file(&live_path).unwrap().windows.is_empty());

        // Fresh relaunched window: 1 auto-restored Pinned tab + 1 untouched blank Normal tab.
        let new_wid = *mux.new_empty_window(Some("default".to_string()), None);
        let (live_pin, _) =
            add_test_tab(&mux, &domain, new_wid, "/tmp/pin", "Pin1", TabZone::Pinned, Some("zsh"));
        let (blank_tab, _) =
            add_test_tab(&mux, &domain, new_wid, "/tmp", "", TabZone::Normal, Some("zsh"));

        let outcome = smol::block_on(mux.reopen_closed_into_window_at(
            new_wid,
            &closed_path,
            &live_path,
        ))
        .unwrap();
        assert_eq!(outcome.kind, "window");
        assert_eq!(outcome.tabs, 3); // 2 Normal + 1 Shelved (Pinned excluded!)
        assert!(!outcome.new_window);
        assert!(outcome.replaced_empty_tab);
        assert_eq!(outcome.window_id, Some(new_wid));
        assert_eq!(outcome.remaining, 0);

        // Blank tab was removed; Pinned tab stayed at index 0; Alpha/Beta/Shelf restored in order.
        let w = mux.get_window(new_wid).unwrap();
        assert!(w.get_tab_idx_for_id(blank_tab.tab_id()).is_none());
        let tabs: Vec<(String, TabZone, Option<String>)> = w
            .iter_tabs()
            .map(|t| (t.get_title(), t.get_zone(), t.get_meta("color_mark")))
            .collect();
        assert_eq!(
            tabs,
            vec![
                ("Pin1".to_string(), TabZone::Pinned, None),
                ("Alpha".to_string(), TabZone::Normal, Some("2".to_string())),
                ("Beta".to_string(), TabZone::Normal, None),
                ("Shelf".to_string(), TabZone::Shelved, None),
            ]
        );
        // Existing live Pinned tab is the exact same TabId, never duplicated.
        assert_eq!(w.get_tab_at_idx(0).unwrap().tab_id(), live_pin.tab_id());
        // Active tab matches saved active_tab ("Beta").
        assert_eq!(w.get_active_tab().unwrap().get_title(), "Beta");
    }

    #[test]
    fn reopen_closed_window_spawns_new_window_when_current_has_multiple_tabs() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed-tabs.json");
        let live_path = dir.path().join("live-sessions.json");

        // Push a 2-tab closed window onto history.
        push_entry_at(
            &closed_path,
            ClosedEntry::Window {
                id: "win-1".to_string(),
                closed_at: "2026-12-23T00:00:00Z".to_string(),
                workspace: "default".to_string(),
                active_tab: 0,
                reason: "close".to_string(),
                groups: vec![],
                tabs: vec![
                    sample_tab("RestoredA", "/tmp/a", TabZone::Normal),
                    sample_tab("RestoredB", "/tmp/b", TabZone::Normal),
                ],
            },
        )
        .unwrap();

        // Current window already has 2 normal tabs.
        let cur_wid = *mux.new_empty_window(Some("default".to_string()), None);
        let _ = add_test_tab(&mux, &domain, cur_wid, "/tmp", "Cur1", TabZone::Normal, Some("zsh"));
        let _ = add_test_tab(&mux, &domain, cur_wid, "/tmp", "Cur2", TabZone::Normal, Some("zsh"));

        let outcome = smol::block_on(mux.reopen_closed_into_window_at(
            cur_wid,
            &closed_path,
            &live_path,
        ))
        .unwrap();
        assert_eq!(outcome.kind, "window");
        assert_eq!(outcome.tabs, 2);
        assert!(outcome.new_window);
        assert!(!outcome.replaced_empty_tab);
        let spawned_wid = outcome.window_id.unwrap();
        assert_ne!(spawned_wid, cur_wid);

        // Original window untouched; new window has the 2 restored tabs.
        assert_eq!(mux.get_window(cur_wid).unwrap().count_tabs(), 2);
        let spawned = mux.get_window(spawned_wid).unwrap();
        assert_eq!(spawned.count_tabs(), 2);
        assert_eq!(spawned.get_tab_at_idx(0).unwrap().get_title(), "RestoredA");
        assert_eq!(spawned.get_tab_at_idx(1).unwrap().get_title(), "RestoredB");
    }

    #[test]
    fn reopen_closed_single_tab_restores_into_current_window_in_lifo_order() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed-tabs.json");
        let live_path = dir.path().join("live-sessions.json");

        // Stack bottom: closed window (2 tabs); stack top: just-closed single tab!
        push_entry_at(
            &closed_path,
            ClosedEntry::Window {
                id: "win-old".to_string(),
                closed_at: "2026-12-23T00:00:00Z".to_string(),
                workspace: "default".to_string(),
                active_tab: 0,
                reason: "close".to_string(),
                groups: vec![],
                tabs: vec![
                    sample_tab("WinTab1", "/tmp/w1", TabZone::Normal),
                    sample_tab("WinTab2", "/tmp/w2", TabZone::Normal),
                ],
            },
        )
        .unwrap();

        let wid = *mux.new_empty_window(Some("default".to_string()), None);
        let _ = add_test_tab(&mux, &domain, wid, "/tmp", "Keep0", TabZone::Normal, Some("zsh"));
        let (closing_tab, _) =
            add_test_tab(&mux, &domain, wid, "/tmp/x", "JustClosed", TabZone::Normal, Some("zsh"));
        let _ = add_test_tab(&mux, &domain, wid, "/tmp", "Keep2", TabZone::Normal, Some("zsh"));

        assert!(mux
            .record_closing_tab_at(closing_tab.tab_id(), &closed_path, &live_path)
            .unwrap());
        mux.remove_tab(closing_tab.tab_id());

        // 1st reopen: restores the just-closed single tab back at index 1 in current window!
        let first = smol::block_on(mux.reopen_closed_into_window_at(
            wid,
            &closed_path,
            &live_path,
        ))
        .unwrap();
        assert_eq!(first.kind, "tab");
        assert_eq!(first.tabs, 1);
        assert!(!first.new_window);
        assert_eq!(first.remaining, 1);
        {
            let w = mux.get_window(wid).unwrap();
            let titles: Vec<String> = w.iter_tabs().map(|t| t.get_title()).collect();
            assert_eq!(titles, vec!["Keep0", "JustClosed", "Keep2"]);
            assert_eq!(w.get_active_tab().unwrap().get_title(), "JustClosed");
        }

        // 2nd reopen: pops the older closed window into a new window (current has 3 tabs).
        let second = smol::block_on(mux.reopen_closed_into_window_at(
            wid,
            &closed_path,
            &live_path,
        ))
        .unwrap();
        assert_eq!(second.kind, "window");
        assert_eq!(second.tabs, 2);
        assert!(second.new_window);
        assert_eq!(second.remaining, 0);

        // 3rd reopen: stack empty.
        let third = smol::block_on(mux.reopen_closed_into_window_at(
            wid,
            &closed_path,
            &live_path,
        ))
        .unwrap();
        assert_eq!(third.kind, "empty");
    }

    #[test]
    fn record_dying_tabs_before_prune_captures_exited_shell_tab() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed-tabs.json");
        let live_path = dir.path().join("live-sessions.json");

        let wid = *mux.new_empty_window(Some("default".to_string()), None);
        let _ = add_test_tab(&mux, &domain, wid, "/tmp", "Alive", TabZone::Normal, Some("zsh"));
        let (_dying_tab, dying_pane) =
            add_test_tab(&mux, &domain, wid, "/tmp/work", "Exited", TabZone::Normal, Some("zsh"));
        dying_pane.mark_dead();

        let pushed = mux
            .record_dying_tabs_before_prune_at(
                &mux.get_window(wid).unwrap(),
                &closed_path,
                &live_path,
            )
            .unwrap();
        assert_eq!(pushed, 1);

        let (entry, rem) = pop_entry_at(&closed_path).unwrap().unwrap();
        assert_eq!(rem, 0);
        match entry {
            ClosedEntry::Tab {
                tab_index,
                from_window_close,
                tab,
                ..
            } => {
                assert_eq!(tab_index, 1);
                assert!(!from_window_close);
                assert_eq!(tab.title, "Exited");
                assert_eq!(
                    tab.panes[0].cwd.as_deref().map(|s| s.trim_end_matches('/')),
                    Some("/tmp/work")
                );
            }
            _ => panic!("expected Tab entry"),
        }
    }

    #[test]
    fn record_all_windows_closing_puts_focused_window_on_top() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed-tabs.json");
        let live_path = dir.path().join("live-sessions.json");

        let w1 = *mux.new_empty_window(Some("default".to_string()), None);
        let _ = add_test_tab(&mux, &domain, w1, "/tmp/1", "FocusedWin", TabZone::Normal, Some("zsh"));
        let w2 = *mux.new_empty_window(Some("default".to_string()), None);
        let _ = add_test_tab(&mux, &domain, w2, "/tmp/2", "OtherWin", TabZone::Normal, Some("zsh"));

        let count = mux
            .record_all_windows_closing_at(Some(w1), &closed_path, &live_path)
            .unwrap();
        assert_eq!(count, 2);

        // Top of stack must be w1 (the focused window).
        let (top, _) = pop_entry_at(&closed_path).unwrap().unwrap();
        match top {
            ClosedEntry::Window { reason, tabs, .. } => {
                assert_eq!(reason, "quit");
                assert_eq!(tabs[0].title, "FocusedWin");
            }
            _ => panic!("expected Window entry"),
        }
        let (second, _) = pop_entry_at(&closed_path).unwrap().unwrap();
        match second {
            ClosedEntry::Window { tabs, .. } => {
                assert_eq!(tabs[0].title, "OtherWin");
            }
            _ => panic!("expected Window entry"),
        }
    }

    #[test]
    fn corrupted_closed_tabs_recovers_from_bak_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("closed-tabs.json");
        let bak = backup_path_for(&path);

        let valid = ClosedTabsFile {
            version: CLOSED_TABS_VERSION,
            entries: vec![ClosedEntry::Tab {
                id: "bak-tab-1".to_string(),
                closed_at: "2026-12-23T00:00:00Z".to_string(),
                tab_index: 0,
                workspace: "default".to_string(),
                from_window_close: false,
                group: None,
                tab: sample_tab("SavedInBak", "/tmp/project", TabZone::Normal),
            }],
        };
        write_closed_file(&bak, &valid).unwrap();
        std::fs::write(&path, b"{truncated-corrupt-json").unwrap();

        let loaded = read_closed_file(&path).unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert!(matches!(&loaded.entries[0], ClosedEntry::Tab { id, .. } if id == "bak-tab-1"));
    }

    #[test]
    fn trivial_home_blank_single_tab_window_does_not_bury_real_history() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed-tabs.json");
        let live_path = dir.path().join("live-sessions.json");

        // Existing valuable window in history.
        push_entry_at(
            &closed_path,
            ClosedEntry::Window {
                id: "real-win".to_string(),
                closed_at: "2026-12-23T00:00:00Z".to_string(),
                workspace: "default".to_string(),
                active_tab: 0,
                reason: "close".to_string(),
                groups: vec![],
                tabs: vec![
                    sample_tab("Work1", "/tmp/proj1", TabZone::Normal),
                    sample_tab("Work2", "/tmp/proj2", TabZone::Normal),
                ],
            },
        )
        .unwrap();

        // Untouched single-tab window at $HOME.
        let home = config::HOME_DIR.to_string_lossy().into_owned();
        let blank_wid = *mux.new_empty_window(Some("default".to_string()), None);
        let _ = add_test_tab(&mux, &domain, blank_wid, &home, "", TabZone::Normal, Some("zsh"));
        {
            let w = mux.get_window(blank_wid).unwrap();
            assert!(!mux
                .record_closing_window_at(blank_wid, &w, "close", &closed_path, &live_path)
                .unwrap());
        }

        // Top of stack is still the real 2-tab window!
        let list = mux.closed_history_list_at(&closed_path).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "real-win");
        assert_eq!(list[0].summary, "Work1, Work2");
    }

    #[test]
    fn reopen_closed_by_id_restores_specific_entry_leaving_others_intact() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed-tabs.json");
        let live_path = dir.path().join("live-sessions.json");

        push_entry_at(
            &closed_path,
            ClosedEntry::Tab {
                id: "entry-older".to_string(),
                closed_at: "2026-12-23T00:00:00Z".to_string(),
                tab_index: 0,
                workspace: "default".to_string(),
                from_window_close: false,
                group: None,
                tab: sample_tab("OlderTab", "/tmp/older", TabZone::Normal),
            },
        )
        .unwrap();
        push_entry_at(
            &closed_path,
            ClosedEntry::Tab {
                id: "entry-newer".to_string(),
                closed_at: "2026-12-23T00:01:00Z".to_string(),
                tab_index: 0,
                workspace: "default".to_string(),
                from_window_close: false,
                group: None,
                tab: sample_tab("NewerTab", "/tmp/newer", TabZone::Normal),
            },
        )
        .unwrap();

        let list = mux.closed_history_list_at(&closed_path).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "entry-newer");
        assert_eq!(list[1].id, "entry-older");

        let wid = *mux.new_empty_window(Some("default".to_string()), None);
        let _ = add_test_tab(&mux, &domain, wid, "/tmp", "Cur", TabZone::Normal, Some("zsh"));

        let outcome = smol::block_on(mux.reopen_closed_selection_into_window_at(
            wid,
            Some("entry-older"),
            &closed_path,
            &live_path,
        ))
        .unwrap();
        assert_eq!(outcome.kind, "tab");
        assert_eq!(outcome.remaining, 1);
        assert_eq!(
            mux.get_window(wid).unwrap().get_active_tab().unwrap().get_title(),
            "OlderTab"
        );
        // Newer entry remains untouched on top of the stack.
        let after = mux.closed_history_list_at(&closed_path).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, "entry-newer");
    }

    #[test]
    fn close_and_reopen_tab_group_preserves_metadata_and_members() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed-tabs.json");
        let live_path = dir.path().join("live-sessions.json");

        let wid = *mux.new_empty_window(Some("default".to_string()), None);
        let (t0, _) = add_test_tab(&mux, &domain, wid, "/tmp", "Keep", TabZone::Normal, Some("zsh"));
        let (t1, _) = add_test_tab(&mux, &domain, wid, "/tmp/g1", "G1", TabZone::Normal, Some("zsh"));
        let (t2, _) = add_test_tab(&mux, &domain, wid, "/tmp/g2", "G2", TabZone::Normal, Some("zsh"));

        let grp = mux
            .create_tab_group(wid, &[t1.tab_id(), t2.tab_id()], "proj".to_string(), "#007aff".to_string())
            .unwrap();
        assert!(mux.record_closing_group_at(wid, &grp.id, &closed_path, &live_path).unwrap());
        mux.remove_tab(t1.tab_id());
        mux.remove_tab(t2.tab_id());
        assert_eq!(mux.get_window(wid).unwrap().count_tabs(), 1);
        assert_eq!(mux.get_window(wid).unwrap().get_tab_at_idx(0).unwrap().tab_id(), t0.tab_id());

        let list = mux.closed_history_list_at(&closed_path).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].kind, "group");
        assert_eq!(list[0].tabs, 2);
        assert!(list[0].summary.contains("[proj]"));

        let outcome = smol::block_on(mux.reopen_closed_into_window_at(wid, &closed_path, &live_path)).unwrap();
        assert_eq!(outcome.kind, "group");
        assert_eq!(outcome.tabs, 2);
        assert_eq!(outcome.remaining, 0);

        let w = mux.get_window(wid).unwrap();
        assert_eq!(w.count_tabs(), 3);
        let groups = w.ordered_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].title, "proj");
        assert_eq!(groups[0].color, "#007aff");
        assert_eq!(w.group_tab_ids(&groups[0].id).len(), 2);
    }

    #[test]
    fn reopen_single_closed_grouped_tab_rejoins_or_recreates_group() {
        let _guard = TEST_MUX_LOCK.lock();
        let (mux, domain) = setup_test_mux();
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed-tabs.json");
        let live_path = dir.path().join("live-sessions.json");

        let wid = *mux.new_empty_window(Some("default".to_string()), None);
        let _ = add_test_tab(&mux, &domain, wid, "/tmp", "Outside", TabZone::Normal, Some("zsh"));
        let (g1, _) = add_test_tab(&mux, &domain, wid, "/tmp/1", "One", TabZone::Normal, Some("zsh"));
        let (g2, _) = add_test_tab(&mux, &domain, wid, "/tmp/2", "Two", TabZone::Normal, Some("zsh"));
        let grp = mux
            .create_tab_group(wid, &[g1.tab_id(), g2.tab_id()], "dev".to_string(), "#34c759".to_string())
            .unwrap();

        // Close one tab while group still survives, then collapse the group.
        assert!(mux.record_closing_tab_at(g2.tab_id(), &closed_path, &live_path).unwrap());
        mux.remove_tab(g2.tab_id());
        assert!(mux.set_tab_group_collapsed(wid, &grp.id, true).unwrap());

        // Reopen: rejoins existing group and auto-expands it.
        let out = smol::block_on(mux.reopen_closed_into_window_at(wid, &closed_path, &live_path)).unwrap();
        assert_eq!(out.kind, "tab");
        {
            let w = mux.get_window(wid).unwrap();
            let live_grp = w.get_group(&grp.id).unwrap();
            assert!(!live_grp.collapsed);
            assert_eq!(w.group_tab_ids(&grp.id).len(), 2);
        }

        // Now close ALL members one by one so the group vanishes, then reopen last closed.
        let member_ids = mux.get_window(wid).unwrap().group_tab_ids(&grp.id);
        for tid in member_ids {
            assert!(mux.record_closing_tab_at(tid, &closed_path, &live_path).unwrap());
            mux.remove_tab(tid);
        }
        assert!(mux.get_window(wid).unwrap().ordered_groups().is_empty());

        let out2 = smol::block_on(mux.reopen_closed_into_window_at(wid, &closed_path, &live_path)).unwrap();
        assert_eq!(out2.kind, "tab");
        let w = mux.get_window(wid).unwrap();
        let recreated = w.ordered_groups();
        assert_eq!(recreated.len(), 1);
        assert_eq!(recreated[0].title, "dev");
        assert_eq!(recreated[0].color, "#34c759");
    }
}
