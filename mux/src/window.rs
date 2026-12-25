use crate::pane::CloseReason;
use crate::tab::{TabGroup, TabZone};
use crate::{Mux, MuxNotification, Tab, TabId};
use anyhow::{anyhow, ensure};
use config::GuiPosition;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

static WIN_ID: ::std::sync::atomic::AtomicUsize = ::std::sync::atomic::AtomicUsize::new(0);
pub type WindowId = usize;

/// An atomic horizontal unit in the `Normal` tab bar zone: either a single
/// ungrouped tab or an entire tab group block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NormalUnit {
    Tab(TabId),
    Group(String),
}

pub struct Window {
    id: WindowId,
    tabs: Vec<Arc<Tab>>,
    active_tab_idx: usize,
    last_active_tab_id: Option<TabId>,
    workspace: String,
    title: String,
    initial_position: Option<GuiPosition>,
    groups: HashMap<String, TabGroup>,
}

impl Window {
    /// Create a new Window.
    pub fn new(workspace: Option<String>, initial_position: Option<GuiPosition>) -> Self {
        Self {
            id: WIN_ID.fetch_add(1, ::std::sync::atomic::Ordering::Relaxed),
            tabs: vec![],
            active_tab_idx: 0,
            last_active_tab_id: None,
            title: String::new(),
            workspace: workspace.unwrap_or_else(|| Mux::get().active_workspace()),
            initial_position,
            groups: HashMap::new(),
        }
    }

    /// Return initial position of the window.
    pub fn get_initial_position(&self) -> &Option<GuiPosition> {
        &self.initial_position
    }

    /// Return current workspace.
    pub fn get_workspace(&self) -> &str {
        &self.workspace
    }

    /// Set window title, notifying listeners if it changed.
    pub fn set_title(&mut self, title: &str) {
        if self.title != title {
            self.title = title.to_string();
            Mux::try_get().map(|mux| {
                mux.notify(MuxNotification::WindowTitleChanged {
                    window_id: self.id,
                    title: title.to_string(),
                })
            });
        }
    }

    /// Return current title.
    pub fn get_title(&self) -> &str {
        &self.title
    }

    /// Set window workspace, notifying listeners if it changed.
    pub fn set_workspace(&mut self, workspace: &str) {
        if workspace == self.workspace {
            return;
        }
        self.workspace = workspace.to_string();
        Mux::get().notify(MuxNotification::WindowWorkspaceChanged(self.id));
    }

    pub fn window_id(&self) -> WindowId {
        self.id
    }

    /// Panic if given tab is already present in this window.
    fn assert_tab_isnt_already_in_window(&self, tab: &Arc<Tab>) {
        for t in &self.tabs {
            assert_ne!(t.tab_id(), tab.tab_id(), "tab already added to this window");
        }
    }

    /// Notify that this window's tab layout has changed (add/remove/reorder),
    /// so listeners can refresh any cached view of it.
    fn invalidate(&self) {
        let mux = Mux::get();
        mux.notify(MuxNotification::WindowInvalidated(self.id));
    }

    /// Insert `tab` in window, at given index.
    ///
    /// Preserves group contiguity when inserting an ungrouped (or differently
    /// grouped) tab at an index that would bisect an existing group.
    pub fn insert_tab_at_idx(&mut self, index: usize, tab: &Arc<Tab>) {
        self.assert_tab_isnt_already_in_window(tab);
        let mut insert_idx = index.min(self.tabs.len());
        if insert_idx > 0 && insert_idx < self.tabs.len() {
            let tab_gid = tab.get_group_id();
            let left_gid = self.tabs[insert_idx - 1].get_group_id();
            let right_gid = self.tabs[insert_idx].get_group_id();
            if left_gid.is_some() && left_gid == right_gid && tab_gid != left_gid {
                // Advance past the group's contiguous slice so we never bisect it.
                if let Some((_, g_end)) = left_gid.as_deref().and_then(|g| self.group_bounds(g)) {
                    insert_idx = g_end;
                }
            }
        }
        self.tabs.insert(insert_idx, Arc::clone(tab));
        self.invalidate();
    }

    /// Insert `tab` in window, after other tabs.
    pub fn push_tab(&mut self, tab: &Arc<Tab>) {
        self.assert_tab_isnt_already_in_window(tab);
        self.tabs.push(Arc::clone(tab));
        self.invalidate();
    }

    /// Return true if this window contains no tabs.
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// Count of tabs currently pinned in this window.
    pub fn pinned_count(&self) -> usize {
        self.tabs
            .iter()
            .filter(|tab| tab.get_zone() == TabZone::Pinned)
            .count()
    }

    /// Count of tabs currently shelved in this window.
    pub fn shelved_count(&self) -> usize {
        self.tabs
            .iter()
            .filter(|tab| tab.get_zone() == TabZone::Shelved)
            .count()
    }

    /// Half-open `[start, end)` index range for the given zone assuming
    /// zone order is normalized (`[Pinned][Normal][Shelved]`).
    pub fn zone_bounds(&self, zone: TabZone) -> (usize, usize) {
        let p = self.pinned_count();
        let s = self.shelved_count();
        let total = self.tabs.len();
        let normal_end = total.saturating_sub(s).max(p);
        match zone {
            TabZone::Pinned => (0, p),
            TabZone::Normal => (p, normal_end),
            TabZone::Shelved => (normal_end, total),
        }
    }

    /// Clamp a target tab index so reordering stays within `zone`.
    pub fn clamp_tab_index_for_zone(&self, zone: TabZone, idx: usize) -> usize {
        let (start, end) = self.zone_bounds(zone);
        if start >= end {
            return start.min(self.tabs.len().saturating_sub(1));
        }
        idx.clamp(start, end - 1)
    }

    /// Stable-partition tabs into `[Pinned][Normal][Shelved]`, enforce Normal-only
    /// membership and group contiguity, prune empty groups, and keep the
    /// previously active tab active and visible.
    pub fn normalize_zone_order(&mut self) {
        let active_id = self.get_active_tab().map(|tab| tab.tab_id());
        let mut pinned = Vec::new();
        let mut normal_raw = Vec::new();
        let mut shelved = Vec::new();
        for tab in self.tabs.drain(..) {
            match tab.get_zone() {
                TabZone::Pinned => {
                    tab.set_group_id_raw(None);
                    pinned.push(tab);
                }
                TabZone::Normal => {
                    if let Some(gid) = tab.get_group_id() {
                        if !self.groups.contains_key(&gid) {
                            tab.set_group_id_raw(None);
                        }
                    }
                    normal_raw.push(tab);
                }
                TabZone::Shelved => {
                    tab.set_group_id_raw(None);
                    shelved.push(tab);
                }
            }
        }

        // Compact grouped tabs in Normal so each group occupies one contiguous
        // slice anchored at its first member's position.
        let mut by_group: HashMap<String, Vec<Arc<Tab>>> = HashMap::new();
        for tab in &normal_raw {
            if let Some(gid) = tab.get_group_id() {
                by_group.entry(gid).or_default().push(Arc::clone(tab));
            }
        }
        let mut emitted_groups: HashSet<String> = HashSet::new();
        let mut normal = Vec::with_capacity(normal_raw.len());
        for tab in normal_raw {
            if let Some(gid) = tab.get_group_id() {
                if emitted_groups.insert(gid.clone()) {
                    if let Some(members) = by_group.remove(&gid) {
                        normal.extend(members);
                    }
                }
            } else {
                normal.push(tab);
            }
        }

        self.tabs.extend(pinned);
        self.tabs.extend(normal);
        self.tabs.extend(shelved);
        self.prune_empty_groups();
        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.active_tab_idx = idx;
                self.ensure_group_expanded_for_tab(idx);
            }
        }
        self.invalidate();
    }

    /// Move `tab_id` to `desired_idx` clamped inside its own zone after
    /// normalizing zone order (`[Pinned][Normal][Shelved]`).
    pub fn move_tab_to_zone_index(&mut self, tab_id: TabId, desired_idx: usize) {
        self.normalize_zone_order();
        let Some(cur_idx) = self.get_tab_idx_for_id(tab_id) else {
            return;
        };
        let zone = self.tabs[cur_idx].get_zone();
        let target_idx = self.clamp_tab_index_for_zone(zone, desired_idx);
        if cur_idx == target_idx {
            return;
        }
        let active_id = self.get_active_tab().map(|tab| tab.tab_id());
        let tab = self.tabs.remove(cur_idx);
        self.tabs.insert(target_idx.min(self.tabs.len()), tab);
        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.active_tab_idx = idx;
            }
        }
        self.invalidate();
    }

    /// Move `tab_id` to the canonical entry slot of `target_zone` after its
    /// zone flag has already been updated. Leaving `Normal` automatically
    /// removes the tab from any group and prunes empty groups.
    pub fn place_tab_in_zone(&mut self, tab_id: TabId, old_zone: TabZone, target_zone: TabZone) {
        let Some(cur_idx) = self.get_tab_idx_for_id(tab_id) else {
            return;
        };
        let active_id = self.get_active_tab().map(|tab| tab.tab_id());
        let tab = self.tabs.remove(cur_idx);
        if target_zone != TabZone::Normal {
            tab.set_group_id_raw(None);
        }
        let p = self.pinned_count();
        let s = self.shelved_count();
        let normal_end = self.tabs.len().saturating_sub(s).max(p);
        let dest = match (old_zone, target_zone) {
            // Pinning appends to the right end of the pinned strip (Chrome-like).
            (_, TabZone::Pinned) => p,
            // Unpinning lands at the start of Normal, immediately right of pins.
            (TabZone::Pinned, TabZone::Normal) => p,
            // Unshelving returns to the right end of Normal, closest to Shelved.
            (TabZone::Shelved, TabZone::Normal) => normal_end,
            // Shelving parks at the left edge of Shelved (most recent closest to active).
            (_, TabZone::Shelved) => normal_end,
            (TabZone::Normal, TabZone::Normal) => cur_idx.clamp(p, normal_end),
        };
        self.tabs.insert(dest.min(self.tabs.len()), tab);
        self.prune_empty_groups();
        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.active_tab_idx = idx;
            }
        }
        self.normalize_zone_order();
    }

    // ---- Tab Group queries & mutations ----

    pub fn get_group(&self, group_id: &str) -> Option<TabGroup> {
        self.groups.get(group_id).cloned()
    }

    pub fn tab_group(&self, tab: &Tab) -> Option<TabGroup> {
        let gid = tab.get_group_id()?;
        self.groups.get(&gid).cloned()
    }

    pub fn tab_group_at_idx(&self, idx: usize) -> Option<TabGroup> {
        self.tabs.get(idx).and_then(|t| self.tab_group(t))
    }

    pub fn is_tab_in_collapsed_group(&self, idx: usize) -> bool {
        self.tab_group_at_idx(idx).is_some_and(|g| g.collapsed)
    }

    /// Return all non-empty groups in their left-to-right order in the tab bar.
    pub fn ordered_groups(&self) -> Vec<TabGroup> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for tab in &self.tabs {
            if let Some(gid) = tab.get_group_id() {
                if seen.insert(gid.clone()) {
                    if let Some(group) = self.groups.get(&gid) {
                        out.push(group.clone());
                    }
                }
            }
        }
        out
    }

    /// Half-open `[start, end)` index range of `group_id` assuming contiguous layout.
    pub fn group_bounds(&self, group_id: &str) -> Option<(usize, usize)> {
        let mut start = None;
        let mut end = 0;
        for (idx, tab) in self.tabs.iter().enumerate() {
            if tab.get_group_id().as_deref() == Some(group_id) {
                if start.is_none() {
                    start = Some(idx);
                }
                end = idx + 1;
            }
        }
        start.map(|s| (s, end))
    }

    pub fn group_tab_ids(&self, group_id: &str) -> Vec<TabId> {
        self.tabs
            .iter()
            .filter(|t| t.get_group_id().as_deref() == Some(group_id))
            .map(|t| t.tab_id())
            .collect()
    }

    /// Indices of all tabs that are currently visible (not inside a collapsed group).
    pub fn visible_tab_indices(&self) -> Vec<usize> {
        self.tabs
            .iter()
            .enumerate()
            .filter_map(|(idx, _)| (!self.is_tab_in_collapsed_group(idx)).then_some(idx))
            .collect()
    }

    /// True if at least one visible tab exists outside `group_id`.
    pub fn has_other_visible_tab_outside_group(&self, group_id: &str) -> bool {
        self.tabs.iter().enumerate().any(|(idx, tab)| {
            tab.get_group_id().as_deref() != Some(group_id) && !self.is_tab_in_collapsed_group(idx)
        })
    }

    /// Find the nearest visible tab index for `from_idx` outside `excluded_group`.
    fn nearest_visible_tab_outside(&self, from_idx: usize, excluded_group: Option<&str>) -> Option<usize> {
        let len = self.tabs.len();
        if len == 0 {
            return None;
        }
        let is_eligible = |idx: usize| -> bool {
            if let Some(excl) = excluded_group {
                if self.tabs[idx].get_group_id().as_deref() == Some(excl) {
                    return false;
                }
            }
            !self.is_tab_in_collapsed_group(idx)
        };
        // Prefer the nearest visible tab to the right, then left, expanding outward.
        for dist in 0..len {
            if from_idx + dist < len && is_eligible(from_idx + dist) {
                return Some(from_idx + dist);
            }
            if dist > 0 && from_idx >= dist && is_eligible(from_idx - dist) {
                return Some(from_idx - dist);
            }
        }
        None
    }

    /// Compute the next visible tab index for relative cycling (`Ctrl+Tab`),
    /// skipping tabs hidden inside collapsed groups.
    pub fn next_visible_tab_idx(&self, active_idx: usize, delta: isize, wrap: bool) -> Option<usize> {
        let visible = self.visible_tab_indices();
        if visible.is_empty() {
            return None;
        }
        if let Some(pos) = visible.iter().position(|&idx| idx == active_idx) {
            let max = visible.len() as isize;
            let raw = pos as isize + delta;
            let target_pos = if wrap {
                ((raw % max) + max) as usize % visible.len()
            } else {
                raw.clamp(0, max - 1) as usize
            };
            return Some(visible[target_pos]);
        }
        // Active tab wasn't in visible list (shouldn't happen); pick nearest.
        if delta >= 0 {
            visible
                .iter()
                .copied()
                .find(|&idx| idx > active_idx)
                .or_else(|| if wrap { visible.first().copied() } else { visible.last().copied() })
        } else {
            visible
                .iter()
                .rev()
                .copied()
                .find(|&idx| idx < active_idx)
                .or_else(|| if wrap { visible.last().copied() } else { visible.first().copied() })
        }
    }

    /// Insert or replace group metadata directly (for restore / reopen / window transfer).
    pub fn insert_group_meta(&mut self, group: TabGroup) {
        self.groups.insert(group.id.clone(), group);
    }

    /// Remove any group metadata with zero member tabs.
    pub fn prune_empty_groups(&mut self) -> bool {
        if self.groups.is_empty() {
            return false;
        }
        let active_ids: HashSet<String> = self
            .tabs
            .iter()
            .filter_map(|t| t.get_group_id())
            .collect();
        let before = self.groups.len();
        self.groups.retain(|id, _| active_ids.contains(id));
        self.groups.len() != before
    }

    /// Ensure the group containing `idx` (if any) is expanded so an active tab
    /// is never hidden inside a collapsed group.
    pub fn ensure_group_expanded_for_tab(&mut self, idx: usize) -> bool {
        let Some(gid) = self.tabs.get(idx).and_then(|t| t.get_group_id()) else {
            return false;
        };
        if let Some(group) = self.groups.get_mut(&gid) {
            if group.collapsed {
                group.collapsed = false;
                return true;
            }
        }
        false
    }

    /// Create a new tab group containing the given Normal tabs.
    pub fn create_group(
        &mut self,
        tab_ids: &[TabId],
        title: String,
        color: String,
        preferred_id: Option<String>,
    ) -> anyhow::Result<TabGroup> {
        let mut normal_ids: Vec<TabId> = Vec::new();
        for &tid in tab_ids {
            if let Some(idx) = self.get_tab_idx_for_id(tid) {
                if self.tabs[idx].get_zone() == TabZone::Normal && !normal_ids.contains(&tid) {
                    normal_ids.push(tid);
                }
            }
        }
        ensure!(
            !normal_ids.is_empty(),
            "tab group requires at least one Normal-zone tab in this window"
        );
        let id = match preferred_id.filter(|s| !s.trim().is_empty() && !self.groups.contains_key(s)) {
            Some(id) => id,
            None => loop {
                let candidate = crate::pins::generate_unique_id("grp");
                if !self.groups.contains_key(&candidate) {
                    break candidate;
                }
            },
        };
        let group = TabGroup {
            id: id.clone(),
            title: title.trim().to_string(),
            color,
            collapsed: false,
        };
        self.groups.insert(id.clone(), group.clone());
        for tid in &normal_ids {
            if let Some(idx) = self.get_tab_idx_for_id(*tid) {
                self.tabs[idx].set_group_id_raw(Some(id.clone()));
            }
        }
        self.normalize_zone_order();
        Ok(group)
    }

    /// Add a Normal-zone tab into an existing group (optionally at a specific
    /// window index clamped to the group's contiguous range).
    pub fn add_tab_to_group(
        &mut self,
        tab_id: TabId,
        group_id: &str,
        insert_at_idx: Option<usize>,
    ) -> anyhow::Result<()> {
        ensure!(
            self.groups.contains_key(group_id),
            "tab group {group_id:?} not found in window {}",
            self.id
        );
        let cur_idx = self
            .get_tab_idx_for_id(tab_id)
            .ok_or_else(|| anyhow!("tab {tab_id} not found in window {}", self.id))?;
        ensure!(
            self.tabs[cur_idx].get_zone() == TabZone::Normal,
            "only Normal-zone tabs can join a tab group"
        );
        let active_id = self.get_active_tab().map(|t| t.tab_id());
        let tab = self.tabs.remove(cur_idx);
        tab.set_group_id_raw(Some(group_id.to_string()));
        let dest = if let Some((g_start, g_end)) = self.group_bounds(group_id) {
            match insert_at_idx {
                Some(idx) => idx.clamp(g_start, g_end),
                None => g_end,
            }
        } else {
            cur_idx.min(self.tabs.len())
        };
        self.tabs.insert(dest.min(self.tabs.len()), tab);
        if active_id == Some(tab_id) {
            if let Some(group) = self.groups.get_mut(group_id) {
                group.collapsed = false;
            }
        }
        self.prune_empty_groups();
        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.active_tab_idx = idx;
                self.ensure_group_expanded_for_tab(idx);
            }
        }
        self.invalidate();
        Ok(())
    }

    /// Remove `tab_id` from its group, placing it immediately after the group
    /// if it was in the middle so the remaining group stays contiguous.
    pub fn remove_tab_from_group(&mut self, tab_id: TabId) -> bool {
        let Some(cur_idx) = self.get_tab_idx_for_id(tab_id) else {
            return false;
        };
        let Some(gid) = self.tabs[cur_idx].get_group_id() else {
            return false;
        };
        let active_id = self.get_active_tab().map(|t| t.tab_id());
        let bounds = self.group_bounds(&gid);
        self.tabs[cur_idx].set_group_id_raw(None);
        if let Some((g_start, g_end)) = bounds {
            // If removed from the strict interior, relocate right after the group.
            if cur_idx > g_start && cur_idx + 1 < g_end {
                let tab = self.tabs.remove(cur_idx);
                let dest = (g_end - 1).min(self.tabs.len());
                self.tabs.insert(dest, tab);
            }
        }
        self.prune_empty_groups();
        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.active_tab_idx = idx;
            }
        }
        self.invalidate();
        true
    }

    /// Update a group's title and/or color.
    pub fn update_group(
        &mut self,
        group_id: &str,
        title: Option<String>,
        color: Option<String>,
    ) -> anyhow::Result<TabGroup> {
        let window_id = self.id;
        let group = self
            .groups
            .get_mut(group_id)
            .ok_or_else(|| anyhow!("tab group {group_id:?} not found in window {window_id}"))?;
        if let Some(t) = title {
            group.title = t.trim().to_string();
        }
        if let Some(c) = color {
            let trimmed = c.trim();
            if !trimmed.is_empty() {
                group.color = trimmed.to_string();
            }
        }
        let updated = group.clone();
        self.invalidate();
        Ok(updated)
    }

    /// Collapse or expand `group_id`.
    ///
    /// Returns `Ok(false)` when collapsing is refused because `group_id` holds
    /// the active tab and no other visible tab exists in the window.
    pub fn set_group_collapsed(&mut self, group_id: &str, collapsed: bool) -> anyhow::Result<bool> {
        let cur_collapsed = self
            .groups
            .get(group_id)
            .ok_or_else(|| anyhow!("tab group {group_id:?} not found in window {}", self.id))?
            .collapsed;
        if cur_collapsed == collapsed {
            return Ok(true);
        }
        if !collapsed {
            if let Some(group) = self.groups.get_mut(group_id) {
                group.collapsed = false;
            }
            self.invalidate();
            return Ok(true);
        }

        let active_in_group = self
            .get_active_tab()
            .and_then(|t| t.get_group_id())
            .as_deref()
            == Some(group_id);
        if active_in_group {
            let anchor = self
                .group_bounds(group_id)
                .map(|(_, g_end)| g_end.min(self.tabs.len().saturating_sub(1)))
                .unwrap_or(self.active_tab_idx);
            let Some(fallback_idx) = self.nearest_visible_tab_outside(anchor, Some(group_id)) else {
                return Ok(false);
            };
            self.remember_and_set_active_tab_idx(fallback_idx);
        }

        if let Some(group) = self.groups.get_mut(group_id) {
            group.collapsed = true;
        }
        self.invalidate();
        Ok(true)
    }

    /// Dissolve `group_id`, keeping all member tabs in their current positions.
    pub fn ungroup(&mut self, group_id: &str) -> bool {
        if self.groups.remove(group_id).is_none() {
            return false;
        }
        for tab in &self.tabs {
            if tab.get_group_id().as_deref() == Some(group_id) {
                tab.set_group_id_raw(None);
            }
        }
        self.invalidate();
        true
    }

    /// Decompose the `Normal` zone into atomic visual/drag units (each ungrouped
    /// tab is one unit; each group is one contiguous unit).
    pub fn normal_units(&self) -> Vec<NormalUnit> {
        let (n_start, n_end) = self.zone_bounds(TabZone::Normal);
        let mut units = Vec::new();
        let mut last_gid: Option<String> = None;
        for tab in &self.tabs[n_start..n_end] {
            match tab.get_group_id() {
                Some(gid) => {
                    if last_gid.as_deref() != Some(gid.as_str()) {
                        units.push(NormalUnit::Group(gid.clone()));
                        last_gid = Some(gid);
                    }
                }
                None => {
                    units.push(NormalUnit::Tab(tab.tab_id()));
                    last_gid = None;
                }
            }
        }
        units
    }

    /// Reorder `group_id` as an atomic block to `target_unit_pos` within
    /// `self.normal_units()`.
    pub fn move_group_to_unit_pos(&mut self, group_id: &str, target_unit_pos: usize) -> bool {
        let mut units = self.normal_units();
        let Some(cur_pos) = units
            .iter()
            .position(|u| matches!(u, NormalUnit::Group(g) if g == group_id))
        else {
            return false;
        };
        let clamped_target = target_unit_pos.min(units.len().saturating_sub(1));
        if cur_pos == clamped_target {
            return false;
        }
        let unit = units.remove(cur_pos);
        units.insert(clamped_target, unit);

        let active_id = self.get_active_tab().map(|t| t.tab_id());
        let (n_start, n_end) = self.zone_bounds(TabZone::Normal);
        let normal_slice: Vec<Arc<Tab>> = self.tabs.drain(n_start..n_end).collect();
        let mut tab_map: HashMap<TabId, Arc<Tab>> = HashMap::new();
        let mut group_map: HashMap<String, Vec<Arc<Tab>>> = HashMap::new();
        for tab in normal_slice {
            if let Some(gid) = tab.get_group_id() {
                group_map.entry(gid).or_default().push(tab);
            } else {
                tab_map.insert(tab.tab_id(), tab);
            }
        }
        let mut rebuilt = Vec::with_capacity(n_end - n_start);
        for unit in units {
            match unit {
                NormalUnit::Tab(tid) => {
                    if let Some(tab) = tab_map.remove(&tid) {
                        rebuilt.push(tab);
                    }
                }
                NormalUnit::Group(gid) => {
                    if let Some(members) = group_map.remove(&gid) {
                        rebuilt.extend(members);
                    }
                }
            }
        }
        self.tabs.splice(n_start..n_start, rebuilt);
        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.active_tab_idx = idx;
            }
        }
        self.invalidate();
        true
    }

    /// Chrome-style relative tab move (`Ctrl+Shift+PageUp/PageDown`):
    /// - Inside `Pinned`/`Shelved`: moves by `delta` within zone.
    /// - Inside `Normal`:
    ///   - Grouped tab at its group boundary steps out of the group;
    ///   - Grouped tab inside its group swaps with its sibling;
    ///   - Ungrouped tab stepping onto an expanded group joins that group at
    ///     the touched edge;
    ///   - Ungrouped tab stepping across a collapsed group jumps over the
    ///     entire collapsed group intact.
    pub fn move_tab_relative_chrome(&mut self, tab_id: TabId, delta: isize) -> bool {
        if delta == 0 {
            return false;
        }
        let steps = delta.unsigned_abs();
        let dir = delta.signum();
        let mut moved_any = false;
        for _ in 0..steps {
            if !self.step_move_tab_chrome(tab_id, dir) {
                break;
            }
            moved_any = true;
        }
        moved_any
    }

    fn step_move_tab_chrome(&mut self, tab_id: TabId, dir: isize) -> bool {
        let Some(cur_idx) = self.get_tab_idx_for_id(tab_id) else {
            return false;
        };
        let zone = self.tabs[cur_idx].get_zone();
        let (z_start, z_end) = self.zone_bounds(zone);
        let active_id = self.get_active_tab().map(|t| t.tab_id());

        if zone != TabZone::Normal {
            let target = if dir < 0 {
                cur_idx.saturating_sub(1).max(z_start)
            } else {
                (cur_idx + 1).min(z_end.saturating_sub(1))
            };
            if target == cur_idx {
                return false;
            }
            let tab = self.tabs.remove(cur_idx);
            self.tabs.insert(target, tab);
            if let Some(active_id) = active_id {
                if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                    self.active_tab_idx = idx;
                }
            }
            self.invalidate();
            return true;
        }

        let cur_gid = self.tabs[cur_idx].get_group_id();
        if let Some(gid) = cur_gid {
            let Some((g_start, g_end)) = self.group_bounds(&gid) else {
                return false;
            };
            if dir < 0 {
                if cur_idx > g_start {
                    self.tabs.swap(cur_idx, cur_idx - 1);
                } else {
                    // Pop out at left edge of group.
                    self.tabs[cur_idx].set_group_id_raw(None);
                    self.prune_empty_groups();
                }
            } else if cur_idx + 1 < g_end {
                self.tabs.swap(cur_idx, cur_idx + 1);
            } else {
                // Pop out at right edge of group.
                self.tabs[cur_idx].set_group_id_raw(None);
                self.prune_empty_groups();
            }
        } else if dir < 0 {
            if cur_idx <= z_start {
                return false;
            }
            let neighbor_idx = cur_idx - 1;
            if let Some(lgid) = self.tabs[neighbor_idx].get_group_id() {
                let collapsed = self.groups.get(&lgid).is_some_and(|g| g.collapsed);
                if collapsed {
                    let Some((lg_start, _)) = self.group_bounds(&lgid) else {
                        return false;
                    };
                    let tab = self.tabs.remove(cur_idx);
                    self.tabs.insert(lg_start, tab);
                } else {
                    // Enter expanded group at its right edge.
                    self.tabs[cur_idx].set_group_id_raw(Some(lgid));
                }
            } else {
                self.tabs.swap(cur_idx, neighbor_idx);
            }
        } else {
            if cur_idx + 1 >= z_end {
                return false;
            }
            let neighbor_idx = cur_idx + 1;
            if let Some(rgid) = self.tabs[neighbor_idx].get_group_id() {
                let collapsed = self.groups.get(&rgid).is_some_and(|g| g.collapsed);
                if collapsed {
                    let Some((_, rg_end)) = self.group_bounds(&rgid) else {
                        return false;
                    };
                    let tab = self.tabs.remove(cur_idx);
                    self.tabs.insert((rg_end - 1).min(self.tabs.len()), tab);
                } else {
                    // Enter expanded group at its left edge.
                    self.tabs[cur_idx].set_group_id_raw(Some(rgid));
                }
            } else {
                self.tabs.swap(cur_idx, neighbor_idx);
            }
        }

        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.active_tab_idx = idx;
            }
        }
        self.invalidate();
        true
    }

    /// Atomically place a dragged tab at `dest_idx` within its zone and assign
    /// `new_group_id` (only honored in `Normal` when the group exists).
    pub fn drag_place_tab(
        &mut self,
        tab_id: TabId,
        dest_idx: usize,
        new_group_id: Option<String>,
    ) -> bool {
        let Some(cur_idx) = self.get_tab_idx_for_id(tab_id) else {
            return false;
        };
        let zone = self.tabs[cur_idx].get_zone();
        let target_idx = self.clamp_tab_index_for_zone(zone, dest_idx);
        let validated_gid = if zone == TabZone::Normal {
            new_group_id.filter(|g| self.groups.contains_key(g))
        } else {
            None
        };
        let old_gid = self.tabs[cur_idx].get_group_id();
        if cur_idx == target_idx && old_gid == validated_gid {
            return false;
        }
        let active_id = self.get_active_tab().map(|t| t.tab_id());
        let tab = self.tabs.remove(cur_idx);
        tab.set_group_id_raw(validated_gid);
        self.tabs.insert(target_idx.min(self.tabs.len()), tab);
        self.prune_empty_groups();
        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.active_tab_idx = idx;
                self.ensure_group_expanded_for_tab(idx);
            }
        }
        self.invalidate();
        true
    }

    /// Restore a cancelled tab drag back to its original slot and group
    /// (recreating the group if dragging out had emptied it).
    pub fn restore_drag_origin(
        &mut self,
        tab_id: TabId,
        origin_idx: usize,
        origin_group: Option<TabGroup>,
    ) {
        let Some(cur_idx) = self.get_tab_idx_for_id(tab_id) else {
            return;
        };
        let zone = self.tabs[cur_idx].get_zone();
        let target_idx = self.clamp_tab_index_for_zone(zone, origin_idx);
        let active_id = self.get_active_tab().map(|t| t.tab_id());
        let tab = self.tabs.remove(cur_idx);
        if zone == TabZone::Normal {
            if let Some(mut grp) = origin_group {
                grp.collapsed = false;
                let gid = grp.id.clone();
                self.groups.entry(gid.clone()).or_insert(grp);
                tab.set_group_id_raw(Some(gid));
            } else {
                tab.set_group_id_raw(None);
            }
        }
        self.tabs.insert(target_idx.min(self.tabs.len()), tab);
        self.normalize_zone_order();
        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.active_tab_idx = idx;
                self.ensure_group_expanded_for_tab(idx);
            }
        }
        self.invalidate();
    }

    /// Detach all live tabs belonging to `group_id` from this window without
    /// killing their panes, returning `(group, tabs, relative_active_idx)`.
    /// Returns `None` if the group does not exist or occupies the entire window.
    pub fn take_group(&mut self, group_id: &str) -> Option<(TabGroup, Vec<Arc<Tab>>, usize)> {
        let group = self.groups.get(group_id)?.clone();
        let member_count = self
            .tabs
            .iter()
            .filter(|t| t.get_group_id().as_deref() == Some(group_id))
            .count();
        if member_count == 0 || member_count == self.tabs.len() {
            return None;
        }
        let active_id = self.get_active_tab().map(|t| t.tab_id());
        let mut taken = Vec::with_capacity(member_count);
        let mut remaining = Vec::with_capacity(self.tabs.len() - member_count);
        let mut rel_active = 0usize;
        let first_removed_idx = self.group_bounds(group_id).map(|(s, _)| s).unwrap_or(0);

        for tab in self.tabs.drain(..) {
            if tab.get_group_id().as_deref() == Some(group_id) {
                if active_id == Some(tab.tab_id()) {
                    rel_active = taken.len();
                }
                taken.push(tab);
            } else {
                remaining.push(tab);
            }
        }
        self.tabs = remaining;
        self.groups.remove(group_id);

        if let Some(active_id) = active_id {
            if let Some(idx) = self.get_tab_idx_for_id(active_id) {
                self.set_active_tab_idx_without_saving(idx);
            } else if !self.tabs.is_empty() {
                let fallback = self
                    .nearest_visible_tab_outside(first_removed_idx.min(self.tabs.len() - 1), None)
                    .unwrap_or_else(|| first_removed_idx.min(self.tabs.len() - 1));
                self.set_active_tab_idx_without_saving(fallback);
            }
        }
        self.invalidate();
        Some((group, taken, rel_active))
    }

    /// Return number of tabs in this window.
    pub fn count_tabs(&self) -> usize {
        self.tabs.len()
    }

    /// Return tab at given index, if any.
    pub fn get_tab_at_idx(&self, idx: usize) -> Option<&Arc<Tab>> {
        self.tabs.get(idx)
    }

    /// Return true if every tab can be closed without prompting the user.
    pub fn can_close_without_prompting(&self) -> bool {
        for tab in &self.tabs {
            if !tab.can_close_without_prompting(CloseReason::Window) {
                return false;
            }
        }
        true
    }

    /// Return index of tab with given id, if it is found in this window.
    pub fn get_tab_idx_for_id(&self, id: TabId) -> Option<usize> {
        for (idx, t) in self.tabs.iter().enumerate() {
            if t.tab_id() == id {
                return Some(idx);
            }
        }
        None
    }

    /// Re-establish a valid, visible active tab after a tab removal.
    fn fixup_active_tab_after_removal(
        &mut self,
        active: Option<Arc<Tab>>,
        removed_idx: usize,
        preferred_fallback: Option<TabId>,
    ) {
        let len = self.tabs.len();
        if let Some(active) = active {
            for (idx, tab) in self.tabs.iter().enumerate() {
                if tab.tab_id() == active.tab_id() {
                    self.set_active_tab_idx_without_saving(idx);
                    return;
                }
            }
        }

        if len == 0 {
            self.invalidate();
            return;
        }

        // Prefer the previously active tab only if it is currently visible
        // (avoid unexpectedly popping open an unrelated collapsed group).
        if let Some(fb_id) = preferred_fallback {
            if let Some(idx) = self.get_tab_idx_for_id(fb_id) {
                if !self.is_tab_in_collapsed_group(idx) {
                    self.set_active_tab_idx_without_saving(idx);
                    return;
                }
            }
        }

        let anchor = removed_idx.min(len - 1);
        let target = self
            .nearest_visible_tab_outside(anchor, None)
            .unwrap_or(anchor);
        self.set_active_tab_idx_without_saving(target);
    }

    /// Remove tab at given index and return it.
    pub fn remove_tab_idx(&mut self, idx: usize) -> Arc<Tab> {
        self.invalidate();
        let active = self.get_active_tab().map(Arc::clone);
        self.do_remove_tab_idx(idx, active)
    }

    /// Remove tab with given id, if present.
    pub fn remove_tab_id(&mut self, id: TabId) {
        let active = self.get_active_tab().map(Arc::clone);
        if let Some(idx) = self.get_tab_idx_for_id(id) {
            // Removing a tab can also change the active tab without changing the
            // active index, so listeners must be notified independently of that.
            self.invalidate();
            self.do_remove_tab_idx(idx, active);
        }
    }

    /// Remove tab at given index, switching to previous active visible tab if needed.
    fn do_remove_tab_idx(&mut self, idx: usize, active: Option<Arc<Tab>>) -> Arc<Tab> {
        let preferred_fallback = if let (Some(active), Some(removing)) = (&active, self.tabs.get(idx))
        {
            if active.tab_id() == removing.tab_id()
                && config::configuration().switch_to_last_active_tab_when_closing_tab
            {
                self.last_active_tab_id
            } else {
                None
            }
        } else {
            None
        };
        let tab = self.tabs.remove(idx);
        self.prune_empty_groups();
        self.fixup_active_tab_after_removal(active, idx, preferred_fallback);
        tab
    }

    /// Return currently active tab.
    pub fn get_active_tab(&self) -> Option<&Arc<Tab>> {
        // FIXME: `self.active_tab_idx` is supposed to be always valid, so this should really always
        // return the Tab.. and warn/panic(?) if active tab index isn't valid somehow (logic error!)
        self.get_tab_at_idx(self.active_tab_idx)
    }

    /// Return index of currently active tab.
    #[inline]
    pub fn get_active_tab_idx(&self) -> usize {
        self.active_tab_idx
    }

    /// Remember current tab as the "last active" tab.
    pub fn remember_current_as_last_active_tab(&mut self) {
        self.last_active_tab_id = self
            .get_tab_at_idx(self.active_tab_idx)
            .map(|tab| tab.tab_id());
    }

    /// Return index of previously active tab, if any.
    #[inline]
    pub fn get_last_active_tab_idx(&self) -> Option<usize> {
        if let Some(tab_id) = self.last_active_tab_id {
            self.get_tab_idx_for_id(tab_id)
        } else {
            None
        }
    }

    /// Remember current tab as the "last active" tab, then make tab at given index active.
    /// No-op when given index is already the active tab.
    pub fn remember_and_set_active_tab_idx(&mut self, idx: usize) {
        if idx == self.get_active_tab_idx() {
            return;
        }
        self.remember_current_as_last_active_tab();
        self.set_active_tab_idx_without_saving(idx);
    }

    /// Make given index the active tab without remembering current tab as the "last active" tab.
    /// Automatically expands the tab's group if it was collapsed so the active tab is always visible.
    pub fn set_active_tab_idx_without_saving(&mut self, idx: usize) {
        assert!(idx < self.tabs.len());
        self.ensure_group_expanded_for_tab(idx);
        if self.active_tab_idx != idx {
            if let Some(tab) = self.tabs.get(self.active_tab_idx) {
                if let Some(pane) = tab.get_active_pane() {
                    pane.focus_changed(false);
                }
            }
        }
        self.active_tab_idx = idx;
        self.invalidate();
    }

    /// Iterate over tabs in this window.
    pub fn iter_tabs(&self) -> impl Iterator<Item = &Arc<Tab>> {
        self.tabs.iter()
    }

    /// Remove dead tabs, and any tabs not present in given `live_tab_ids`.
    pub fn prune_dead_tabs(&mut self, live_tab_ids: &[TabId]) {
        let mut invalidated = false;
        let dead: Vec<TabId> = self
            .tabs
            .iter()
            .filter_map(|tab| {
                if tab.prune_dead_panes() {
                    invalidated = true;
                }
                if tab.is_dead() {
                    Some(tab.tab_id())
                } else {
                    None
                }
            })
            .collect();

        for tab_id in dead {
            log::trace!("Window::prune_dead_tabs: tab_id {} is dead", tab_id);
            self.remove_tab_id(tab_id);
            invalidated = true;
        }

        let dead: Vec<TabId> = self
            .tabs
            .iter()
            .filter_map(|tab| {
                if live_tab_ids
                    .iter()
                    .find(|&&id| id == tab.tab_id())
                    .is_none()
                {
                    Some(tab.tab_id())
                } else {
                    None
                }
            })
            .collect();
        for tab_id in dead {
            log::trace!("Window::prune_dead_tabs: (live) tab_id {} is dead", tab_id);
            self.remove_tab_id(tab_id);
        }

        if invalidated {
            self.invalidate();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MuxNotification;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MuxGuard;

    impl Drop for MuxGuard {
        fn drop(&mut self) {
            Mux::shutdown();
        }
    }

    #[test]
    fn removing_active_tab_by_id_invalidates_window() {
        let _mux_lock = crate::TEST_MUX_LOCK.lock();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let size = wezterm_term::TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };
        let mut window = Window::new(Some("test".to_string()), None);
        let first_tab = Arc::new(Tab::new(&size));
        let second_tab = Arc::new(Tab::new(&size));
        window.push_tab(&first_tab);
        window.push_tab(&second_tab);
        window.remember_and_set_active_tab_idx(1);

        let invalidated = Arc::new(AtomicBool::new(false));
        let invalidated_for_subscriber = Arc::clone(&invalidated);
        let window_id = window.window_id();
        mux.subscribe(move |notif| {
            if matches!(
                notif,
                MuxNotification::WindowInvalidated(id) if id == window_id
            ) {
                invalidated_for_subscriber.store(true, Ordering::Relaxed);
            }
            true
        });

        window.remove_tab_id(second_tab.tab_id());

        assert!(invalidated.load(Ordering::Relaxed));
    }

    #[test]
    fn tab_group_invariants_collapse_navigation_and_chrome_moves() {
        let _mux_lock = crate::TEST_MUX_LOCK.lock();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let size = wezterm_term::TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };
        let mut window = Window::new(Some("test".to_string()), None);
        let t0 = Arc::new(Tab::new(&size));
        let t1 = Arc::new(Tab::new(&size));
        let t2 = Arc::new(Tab::new(&size));
        let t3 = Arc::new(Tab::new(&size));
        for t in [&t0, &t1, &t2, &t3] {
            window.push_tab(t);
        }

        // Create group from non-adjacent tabs t1 and t3 -> compacted contiguously!
        let grp = window
            .create_group(&[t1.tab_id(), t3.tab_id()], "api".into(), "#007aff".into(), None)
            .unwrap();
        assert_eq!(window.group_bounds(&grp.id), Some((1, 3)));
        assert_eq!(window.get_tab_at_idx(1).unwrap().tab_id(), t1.tab_id());
        assert_eq!(window.get_tab_at_idx(2).unwrap().tab_id(), t3.tab_id());
        assert_eq!(window.get_tab_at_idx(3).unwrap().tab_id(), t2.tab_id());

        // Collapse while active tab is inside the group -> switches to adjacent visible tab.
        window.remember_and_set_active_tab_idx(1);
        assert!(window.set_group_collapsed(&grp.id, true).unwrap());
        assert!(window.get_group(&grp.id).unwrap().collapsed);
        assert_ne!(window.get_active_tab().unwrap().get_group_id().as_deref(), Some(grp.id.as_str()));

        // Ctrl+Tab skips collapsed group.
        window.remember_and_set_active_tab_idx(0);
        assert_eq!(window.next_visible_tab_idx(0, 1, true), Some(3));
        assert_eq!(window.next_visible_tab_idx(3, 1, true), Some(0));

        // Moving t0 right across collapsed group jumps over it intact.
        assert!(window.move_tab_relative_chrome(t0.tab_id(), 1));
        assert_eq!(window.get_tab_idx_for_id(t0.tab_id()), Some(2));
        assert_eq!(t0.get_group_id(), None);
        assert_eq!(window.group_bounds(&grp.id), Some((0, 2)));

        // Explicit activation of a tab inside collapsed group auto-expands it.
        window.remember_and_set_active_tab_idx(0);
        assert!(!window.get_group(&grp.id).unwrap().collapsed);

        // Chrome step-move right from inside group: swaps inside, then pops out right edge.
        assert!(window.move_tab_relative_chrome(t1.tab_id(), 1));
        assert_eq!(window.get_tab_idx_for_id(t1.tab_id()), Some(1));
        assert_eq!(t1.get_group_id().as_deref(), Some(grp.id.as_str()));
        assert!(window.move_tab_relative_chrome(t1.tab_id(), 1));
        assert_eq!(t1.get_group_id(), None);
        assert_eq!(window.group_bounds(&grp.id), Some((0, 1)));

        // Pinning the sole remaining tab removes it from the group and prunes empty group.
        t3.set_zone_raw(TabZone::Pinned);
        window.place_tab_in_zone(t3.tab_id(), TabZone::Normal, TabZone::Pinned);
        assert!(t3.get_group_id().is_none());
        assert!(window.ordered_groups().is_empty());

        // Refusing collapse when group holds all visible tabs.
        let sole = window
            .create_group(
                &[t1.tab_id(), t0.tab_id(), t2.tab_id()],
                "all".into(),
                "#34c759".into(),
                None,
            )
            .unwrap();
        // Remove the pinned tab so the group is the entire window.
        window.remove_tab_id(t3.tab_id());
        window.remember_and_set_active_tab_idx(0);
        assert!(!window.set_group_collapsed(&sole.id, true).unwrap());
        assert!(!window.get_group(&sole.id).unwrap().collapsed);
        // take_group also refuses when group owns the entire window.
        assert!(window.take_group(&sole.id).is_none());
    }
}
