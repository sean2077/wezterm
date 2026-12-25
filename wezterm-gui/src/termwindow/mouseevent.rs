use crate::tabbar::TabBarItem;
use crate::termwindow::render::fancy_tab_bar::{
    collect_fancy_group_chips, collect_fancy_tab_slots,
};
use crate::termwindow::{
    GuiWin, MouseCapture, PositionedSplit, ScrollHit, TabDragKind, TabDragState, TermWindowNotif,
    UIItem, UIItemType, TMB,
};
use ::window::{
    CursorIcon, MouseButtons as WMB, MouseEvent, MouseEventKind as WMEK, MousePress,
    WindowDecorations, WindowOps, WindowState,
};
use config::keyassignment::{KeyAssignment, MouseEventTrigger, SpawnTabDomain};
use config::MouseEventAltScreen;
use mux::pane::{Pane, WithPaneLines};
use mux::tab::SplitDirection;
use mux::Mux;
use mux_lua::MuxPane;
use std::convert::TryInto;
use std::ops::Sub;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use termwiz::hyperlink::Hyperlink;
use termwiz::surface::Line;
use wezterm_dynamic::ToDynamic;
use wezterm_term::input::{MouseButton, MouseEventKind as TMEK};
use wezterm_term::{ClickPosition, LastMouseClick, StableRowIndex};

/// Logical pixels the pointer must move horizontally before a tab click turns
/// into a drag-to-reorder gesture.
const TAB_DRAG_THRESHOLD_LOGICAL_PX: f32 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TabSlot {
    pub tab_idx: usize,
    pub min_x: f32,
    pub max_x: f32,
}

pub(crate) fn tab_drag_threshold_px(dpi: usize) -> f32 {
    let scale = (dpi as f32 / 96.0).max(1.0);
    (TAB_DRAG_THRESHOLD_LOGICAL_PX * scale).round().max(4.0)
}

/// Clamped visual left edge of the dragged tab within the visible tab strip.
pub(crate) fn tab_drag_visual_min(
    slots: &[TabSlot],
    cur_pos: usize,
    current_x: f32,
    grab_offset_x: f32,
) -> Option<f32> {
    let cur = slots.get(cur_pos)?;
    let strip_min = slots.first()?.min_x;
    let strip_max = slots.last()?.max_x;
    let drag_w = (cur.max_x - cur.min_x).max(0.0);
    let clamped_grab = grab_offset_x.clamp(0.0, drag_w);
    let max_min = (strip_max - drag_w).max(strip_min);
    Some((current_x - clamped_grab).clamp(strip_min, max_min))
}

/// Target position in `slots` for a tab currently at `cur_pos` whose clamped
/// visual left edge is `visual_min`.
///
/// Moving right crosses neighbor `R` once `visual_max > r_mid`, and moving left
/// crosses neighbor `L` once `visual_min < l_mid`.  Because both directions
/// share the exact same boundary `prefix_x + width(other) / 2` for any
/// combination of tab widths, swapping cannot oscillate on either uniform or
/// variable-width tab bars.
pub(crate) fn tab_drag_target_slot(slots: &[TabSlot], cur_pos: usize, visual_min: f32) -> usize {
    if slots.len() <= 1 || cur_pos >= slots.len() {
        return cur_pos;
    }
    let drag_w = (slots[cur_pos].max_x - slots[cur_pos].min_x).max(0.0);
    let visual_max = visual_min + drag_w;

    let mut target = cur_pos;
    while target + 1 < slots.len() {
        let next = slots[target + 1];
        let r_mid = (next.min_x + next.max_x) * 0.5;
        if visual_max > r_mid {
            target += 1;
        } else {
            break;
        }
    }
    if target == cur_pos {
        while target > 0 {
            let prev = slots[target - 1];
            let l_mid = (prev.min_x + prev.max_x) * 0.5;
            if visual_min < l_mid {
                target -= 1;
            } else {
                break;
            }
        }
    }
    target
}

/// Ordered visual items inside the `Normal` tab bar zone, used for
/// Chrome-style horizontal tab drag (enter/leave expanded groups, reorder
/// within groups, and skip over collapsed group chips intact).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum NormalVisualItem {
    UngroupedTab {
        tab_idx: usize,
        min_x: f32,
        max_x: f32,
    },
    ExpandedChip {
        group_id: String,
        first_tab_idx: usize,
        min_x: f32,
        max_x: f32,
    },
    GroupedTab {
        tab_idx: usize,
        group_id: String,
        min_x: f32,
        max_x: f32,
    },
    CollapsedChip {
        group_id: String,
        first_tab_idx: usize,
        last_tab_idx: usize,
        min_x: f32,
        max_x: f32,
    },
}

/// Decide the next single Chrome-style placement `(dest_tab_idx, new_group_id)`
/// for a dragged Normal-zone tab given its clamped `[visual_min, visual_max]`.
/// Returns `None` when no transition threshold is crossed.
pub(crate) fn chrome_tab_drag_decision(
    items: &[NormalVisualItem],
    cur_tab_idx: usize,
    visual_min: f32,
    visual_max: f32,
    hysteresis_px: f32,
) -> Option<(usize, Option<String>)> {
    let cur_pos = items.iter().position(|item| match item {
        NormalVisualItem::UngroupedTab { tab_idx, .. }
        | NormalVisualItem::GroupedTab { tab_idx, .. } => *tab_idx == cur_tab_idx,
        _ => false,
    })?;
    let (cur_min_x, cur_max_x, cur_gid) = match &items[cur_pos] {
        NormalVisualItem::UngroupedTab { min_x, max_x, .. } => (*min_x, *max_x, None),
        NormalVisualItem::GroupedTab {
            min_x,
            max_x,
            group_id,
            ..
        } => (*min_x, *max_x, Some(group_id.as_str())),
        _ => return None,
    };
    let cur_w = (cur_max_x - cur_min_x).max(0.0);
    let hyst = hysteresis_px.min(cur_w * 0.38).max(8.0);

    // Check rightward motion first when pointer shifted right of current slot.
    if visual_min > cur_min_x + 0.5 {
        let next = items.get(cur_pos + 1);
        match (cur_gid, next) {
            (
                Some(gid),
                Some(NormalVisualItem::GroupedTab {
                    tab_idx: next_idx,
                    group_id: next_gid,
                    min_x,
                    max_x,
                }),
            ) if next_gid == gid => {
                if visual_max > (*min_x + *max_x) * 0.5 {
                    return Some((*next_idx, Some(gid.to_string())));
                }
            }
            (Some(_gid), _) => {
                // Rightmost tab of a group: pulling right past hysteresis pops out of the group in-place.
                if visual_min >= cur_min_x + hyst {
                    return Some((cur_tab_idx, None));
                }
            }
            (
                None,
                Some(NormalVisualItem::UngroupedTab {
                    tab_idx: next_idx,
                    min_x,
                    max_x,
                }),
            ) => {
                if visual_max > (*min_x + *max_x) * 0.5 {
                    return Some((*next_idx, None));
                }
            }
            (
                None,
                Some(NormalVisualItem::ExpandedChip {
                    group_id,
                    min_x,
                    max_x,
                    ..
                }),
            ) => {
                if visual_max > (*min_x + *max_x) * 0.5 {
                    return Some((cur_tab_idx, Some(group_id.clone())));
                }
            }
            (
                None,
                Some(NormalVisualItem::CollapsedChip {
                    last_tab_idx,
                    min_x,
                    max_x,
                    ..
                }),
            ) => {
                if visual_max > (*min_x + *max_x) * 0.5 {
                    return Some((*last_tab_idx, None));
                }
            }
            _ => {}
        }
    }

    // Check leftward motion when pointer shifted left of current slot.
    if visual_min < cur_min_x - 0.5 && cur_pos > 0 {
        let prev = &items[cur_pos - 1];
        match (cur_gid, prev) {
            (
                Some(gid),
                NormalVisualItem::GroupedTab {
                    tab_idx: prev_idx,
                    group_id: prev_gid,
                    min_x,
                    max_x,
                },
            ) if prev_gid == gid => {
                if visual_min < (*min_x + *max_x) * 0.5 {
                    return Some((*prev_idx, Some(gid.to_string())));
                }
            }
            (
                Some(gid),
                NormalVisualItem::ExpandedChip {
                    group_id: chip_gid,
                    min_x,
                    max_x,
                    ..
                },
            ) if chip_gid == gid => {
                // Leftmost tab of a group: pulling left past its chip's midpoint pops out of the group.
                if visual_min < (*min_x + *max_x) * 0.5 {
                    return Some((cur_tab_idx, None));
                }
            }
            (
                None,
                NormalVisualItem::UngroupedTab {
                    tab_idx: prev_idx,
                    min_x,
                    max_x,
                },
            ) => {
                if visual_min < (*min_x + *max_x) * 0.5 {
                    return Some((*prev_idx, None));
                }
            }
            (
                None,
                NormalVisualItem::GroupedTab {
                    group_id, max_x, ..
                },
            ) => {
                // Entering an expanded group from its right edge with hysteresis.
                if visual_min <= *max_x - hyst {
                    return Some((cur_tab_idx, Some(group_id.clone())));
                }
            }
            (
                None,
                NormalVisualItem::CollapsedChip {
                    first_tab_idx,
                    min_x,
                    max_x,
                    ..
                },
            ) => {
                if visual_min < (*min_x + *max_x) * 0.5 {
                    return Some((*first_tab_idx, None));
                }
            }
            _ => {}
        }
    }

    None
}

impl super::TermWindow {
    fn resolve_ui_item(&self, event: &MouseEvent) -> Option<UIItem> {
        let x = event.coords.x;
        let y = event.coords.y;
        self.ui_items
            .iter()
            .rev()
            .find(|item| item.hit_test(x, y))
            .cloned()
    }

    fn leave_ui_item(&mut self, item: &UIItem) {
        match item.item_type {
            UIItemType::TabBar(_) => {
                self.update_title_post_status();
            }
            UIItemType::CloseTab(_)
            | UIItemType::AboveScrollThumb
            | UIItemType::BelowScrollThumb
            | UIItemType::ScrollThumb
            | UIItemType::Split(_) => {}
        }
    }

    fn enter_ui_item(&mut self, item: &UIItem) {
        match item.item_type {
            UIItemType::TabBar(TabBarItem::Tab { tab_idx, .. })
            | UIItemType::CloseTab(tab_idx) => {
                self.hover_tab_for_tooltip(tab_idx);
            }
            UIItemType::TabBar(TabBarItem::TabGroup { group_idx }) => {
                self.hover_group_for_tooltip(group_idx);
            }
            UIItemType::TabBar(_)
            | UIItemType::AboveScrollThumb
            | UIItemType::BelowScrollThumb
            | UIItemType::ScrollThumb
            | UIItemType::Split(_) => {
                self.dismiss_tab_tooltip();
            }
        }
    }

    pub fn mouse_event_impl(&mut self, event: MouseEvent, context: &dyn WindowOps) {
        log::trace!("{:?}", event);
        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };

        self.current_mouse_event.replace(event.clone());

        let border = self.get_os_border();

        let first_line_offset = if self.show_tab_bar && !self.config.tab_bar_at_bottom {
            self.tab_bar_pixel_height().unwrap_or(0.) as isize
        } else {
            0
        } + border.top.get() as isize;

        let (padding_left, padding_top) = self.padding_left_top();

        let y = (event
            .coords
            .y
            .sub(padding_top as isize)
            .sub(first_line_offset)
            .max(0)
            / self.render_metrics.cell_size.height) as i64;

        let x = (event
            .coords
            .x
            .sub((padding_left + border.left.get() as f32) as isize)
            .max(0) as f32)
            / self.render_metrics.cell_size.width as f32;
        let x = if !pane.is_mouse_grabbed() {
            // Round the x coordinate so that we're a bit more forgiving of
            // the horizontal position when selecting cells
            x.round()
        } else {
            x
        }
        .trunc() as usize;

        let mut y_pixel_offset = event
            .coords
            .y
            .sub(padding_top as isize)
            .sub(first_line_offset);
        if y > 0 {
            y_pixel_offset = y_pixel_offset.max(0) % self.render_metrics.cell_size.height;
        }

        let mut x_pixel_offset = event
            .coords
            .x
            .sub((padding_left + border.left.get() as f32) as isize);
        if x > 0 {
            x_pixel_offset = x_pixel_offset.max(0) % self.render_metrics.cell_size.width;
        }

        self.last_mouse_coords = (x, y);

        let mut capture_mouse = false;

        match event.kind {
            WMEK::Release(ref press) => {
                self.current_mouse_capture = None;
                self.current_mouse_buttons.retain(|p| p != press);
                if press == &MousePress::Left && self.window_drag_position.take().is_some() {
                    // Completed a window drag
                    return;
                }
                if press == &MousePress::Left && self.dragging.take().is_some() {
                    // Completed a drag
                    return;
                }
                if press == &MousePress::Left && self.tab_drag.is_some() {
                    self.finish_tab_drag(context);
                    return;
                }
            }

            WMEK::Press(ref press) => {
                if press != &MousePress::Left && self.is_tab_drag_active() {
                    // Ignore accidental middle/right clicks while dragging a tab.
                    return;
                }
                if press == &MousePress::Left && self.tab_drag.is_some() {
                    self.finish_tab_drag(context);
                }

                capture_mouse = true;

                // Perform click counting
                let button = mouse_press_to_tmb(press);

                let click_position = ClickPosition {
                    column: x,
                    row: y,
                    x_pixel_offset,
                    y_pixel_offset,
                };

                let click = match self.last_mouse_click.take() {
                    None => LastMouseClick::new(button, click_position),
                    Some(click) => click.add(button, click_position),
                };
                self.last_mouse_click = Some(click);
                self.current_mouse_buttons.retain(|p| p != press);
                self.current_mouse_buttons.push(*press);
            }

            WMEK::Move => {
                if let Some(start) = self.window_drag_position.as_ref() {
                    // Dragging the window
                    // Compute the distance since the initial event
                    let delta_x = start.screen_coords.x - event.screen_coords.x;
                    let delta_y = start.screen_coords.y - event.screen_coords.y;

                    // Now compute a new window position.
                    // We don't have a direct way to get the position,
                    // but we can infer it by comparing the mouse coords
                    // with the screen coords in the initial event.
                    // This computes the original top_left position,
                    // and applies the total drag delta to it.
                    let top_left = ::window::ScreenPoint::new(
                        (start.screen_coords.x - start.coords.x) - delta_x,
                        (start.screen_coords.y - start.coords.y) - delta_y,
                    );
                    // and now tell the window to go there
                    context.set_window_position(top_left);
                    return;
                }

                if let Some((item, start_event)) = self.dragging.take() {
                    self.drag_ui_item(item, start_event, x, y, event, context);
                    return;
                }

                if self.tab_drag.is_some() {
                    self.drag_tab(event, context);
                    return;
                }
            }
            WMEK::VertScrollLines(_) | WMEK::HorzScrollCols(_) if self.is_tab_drag_active() => {
                return;
            }
            _ => {}
        }

        let prior_ui_item = self.last_ui_item.clone();

        let ui_item = if matches!(self.current_mouse_capture, None | Some(MouseCapture::UI)) {
            let ui_item = self.resolve_ui_item(&event);

            match (self.last_ui_item.take(), &ui_item) {
                (Some(prior), Some(item)) => {
                    if prior != *item || !self.config.use_fancy_tab_bar {
                        self.leave_ui_item(&prior);
                        self.enter_ui_item(item);
                        context.invalidate();
                    }
                }
                (Some(prior), None) => {
                    self.leave_ui_item(&prior);
                    context.invalidate();
                }
                (None, Some(item)) => {
                    self.enter_ui_item(item);
                    context.invalidate();
                }
                (None, None) => {}
            }

            ui_item
        } else {
            None
        };

        if let Some(item) = ui_item.clone() {
            if capture_mouse {
                self.current_mouse_capture = Some(MouseCapture::UI);
            }
            self.mouse_event_ui_item(item, pane, y, event, context);
        } else if matches!(
            self.current_mouse_capture,
            None | Some(MouseCapture::TerminalPane(_))
        ) {
            self.dismiss_tab_tooltip();
            self.mouse_event_terminal(
                pane,
                ClickPosition {
                    column: x,
                    row: y,
                    x_pixel_offset,
                    y_pixel_offset,
                },
                event,
                context,
                capture_mouse,
            );
        }

        if prior_ui_item != ui_item {
            self.update_title_post_status();
        }
    }

    pub fn mouse_leave_impl(&mut self, context: &dyn WindowOps) {
        self.current_mouse_event = None;
        self.dismiss_tab_tooltip();
        if self.tab_drag.is_some() && !self.current_mouse_buttons.contains(&MousePress::Left) {
            self.finish_tab_drag(context);
        }
        self.update_title();
        if !self.is_tab_drag_active() {
            context.set_cursor(Some(CursorIcon::Default));
        }
        context.invalidate();
    }

    fn tab_slots_for_drag(&mut self) -> Vec<TabSlot> {
        if self.config.use_fancy_tab_bar {
            if self.fancy_tab_bar.is_none() && self.render_state.is_some() {
                let palette = self.palette().clone();
                if let Ok(tab_bar) = self.build_fancy_tab_bar(&palette) {
                    self.fancy_tab_bar.replace(tab_bar);
                }
            }
            if let Some(computed) = self.fancy_tab_bar.as_ref() {
                let slots = collect_fancy_tab_slots(computed);
                if !slots.is_empty() {
                    return slots;
                }
            }
        } else {
            let items =
                self.tab_bar
                    .compute_ui_items(0, 1, self.render_metrics.cell_size.width as usize);
            let slots: Vec<TabSlot> = items
                .into_iter()
                .filter_map(|item| match item.item_type {
                    UIItemType::TabBar(TabBarItem::Tab { tab_idx, .. }) if item.width > 0 => {
                        Some(TabSlot {
                            tab_idx,
                            min_x: item.x as f32,
                            max_x: (item.x + item.width) as f32,
                        })
                    }
                    _ => None,
                })
                .collect();
            if !slots.is_empty() {
                return slots;
            }
        }

        self.ui_items
            .iter()
            .filter_map(|item| match item.item_type {
                UIItemType::TabBar(TabBarItem::Tab { tab_idx, .. }) if item.width > 0 => {
                    Some(TabSlot {
                        tab_idx,
                        min_x: item.x as f32,
                        max_x: (item.x + item.width) as f32,
                    })
                }
                _ => None,
            })
            .collect()
    }

    fn finish_tab_drag(&mut self, context: &dyn WindowOps) {
        let Some(drag) = self.tab_drag.take() else {
            return;
        };
        if !drag.active {
            // Left-click (without drag) on a group header chip toggles collapse/expand.
            if let TabDragKind::Group { group_id, .. } = drag.kind {
                let toggle_res = {
                    let mux = Mux::get();
                    let cur_collapsed = mux
                        .get_window(self.mux_window_id)
                        .and_then(|w| w.get_group(&group_id))
                        .map(|g| g.collapsed);
                    cur_collapsed.map(|was_collapsed| {
                        let next = !was_collapsed;
                        let ok = mux
                            .set_tab_group_collapsed(self.mux_window_id, &group_id, next)
                            .unwrap_or(false);
                        (next, ok)
                    })
                };
                if let Some((want_collapsed, applied)) = toggle_res {
                    if want_collapsed && !applied {
                        self.do_tab_bar_group_collapse_refused(&group_id);
                    } else {
                        self.update_title();
                        self.update_scrollbar();
                        context.invalidate();
                    }
                }
            }
            return;
        }

        let mux = Mux::get();
        if let TabDragKind::Tab { tab_id, .. } = &drag.kind {
            if mux
                .get_tab(*tab_id)
                .is_some_and(|tab| tab.get_zone() == mux::tab::TabZone::Pinned)
            {
                mux.sync_pinned_tabs_in_window(self.mux_window_id);
            }
        }
        mux.schedule_live_session_sync();
        self.last_ui_item = None;
        context.set_cursor(Some(CursorIcon::Default));
        self.update_title_post_status();
        context.invalidate();
    }

    pub(crate) fn cancel_tab_drag(&mut self, context: &dyn WindowOps) -> bool {
        if !self.is_tab_drag_active() {
            return false;
        }
        let Some(drag) = self.tab_drag.take() else {
            return false;
        };
        self.current_mouse_capture = None;
        self.last_ui_item = None;

        match drag.kind {
            TabDragKind::Tab {
                tab_id,
                origin_idx,
                origin_group,
            } => {
                let mux = Mux::get();
                if let Some(mut window) = mux.get_window_mut(self.mux_window_id) {
                    window.restore_drag_origin(tab_id, origin_idx, origin_group);
                };
            }
            TabDragKind::Group {
                group_id,
                origin_unit_pos,
            } => {
                let mux = Mux::get();
                if let Some(mut window) = mux.get_window_mut(self.mux_window_id) {
                    window.move_group_to_unit_pos(&group_id, origin_unit_pos);
                };
            }
        }

        context.set_cursor(Some(CursorIcon::Default));
        self.update_title_post_status();
        context.invalidate();
        true
    }

    fn normal_visual_items_for_drag(&mut self) -> Vec<NormalVisualItem> {
        let mut out = Vec::new();
        let tab_slots = self.tab_slots_for_drag();
        let chip_slots = if self.config.use_fancy_tab_bar {
            self.fancy_tab_bar
                .as_ref()
                .map(collect_fancy_group_chips)
                .unwrap_or_default()
        } else {
            self.ui_items
                .iter()
                .filter_map(|item| match item.item_type {
                    UIItemType::TabBar(TabBarItem::TabGroup { group_idx }) if item.width > 0 => {
                        Some(
                            crate::termwindow::render::fancy_tab_bar::GroupChipSlot {
                                group_idx,
                                min_x: item.x as f32,
                                max_x: (item.x + item.width) as f32,
                            },
                        )
                    }
                    _ => None,
                })
                .collect()
        };
        let groups = self.tab_bar.groups().to_vec();
        let tab_slot_map: std::collections::HashMap<usize, TabSlot> =
            tab_slots.into_iter().map(|s| (s.tab_idx, s)).collect();
        let chip_slot_map: std::collections::HashMap<usize, (f32, f32)> = chip_slots
            .into_iter()
            .map(|c| (c.group_idx, (c.min_x, c.max_x)))
            .collect();

        for entry in self.tab_bar.items() {
            match entry.item {
                TabBarItem::TabGroup { group_idx } => {
                    if let (Some(grp), Some(&(min_x, max_x))) =
                        (groups.get(group_idx), chip_slot_map.get(&group_idx))
                    {
                        if grp.collapsed {
                            out.push(NormalVisualItem::CollapsedChip {
                                group_id: grp.id.clone(),
                                first_tab_idx: grp.first_tab_idx,
                                last_tab_idx: grp.last_tab_idx,
                                min_x,
                                max_x,
                            });
                        } else {
                            out.push(NormalVisualItem::ExpandedChip {
                                group_id: grp.id.clone(),
                                first_tab_idx: grp.first_tab_idx,
                                min_x,
                                max_x,
                            });
                        }
                    }
                }
                TabBarItem::Tab { tab_idx, .. } if entry.zone == mux::tab::TabZone::Normal => {
                    if let Some(slot) = tab_slot_map.get(&tab_idx) {
                        if let Some(g_idx) = entry.group_idx {
                            if let Some(grp) = groups.get(g_idx) {
                                out.push(NormalVisualItem::GroupedTab {
                                    tab_idx,
                                    group_id: grp.id.clone(),
                                    min_x: slot.min_x,
                                    max_x: slot.max_x,
                                });
                                continue;
                            }
                        }
                        out.push(NormalVisualItem::UngroupedTab {
                            tab_idx,
                            min_x: slot.min_x,
                            max_x: slot.max_x,
                        });
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn drag_tab(&mut self, event: MouseEvent, context: &dyn WindowOps) {
        if !event.mouse_buttons.contains(WMB::LEFT)
            || !self.show_tab_bar
            || self.get_modal().is_some()
        {
            self.finish_tab_drag(context);
            return;
        }

        let current_x = event.coords.x as f32;
        let (drag_kind, grab_offset_x, just_activated) = {
            let Some(drag) = self.tab_drag.as_mut() else {
                return;
            };
            drag.current_x = current_x;
            let mut just_activated = false;
            if !drag.active {
                let threshold = tab_drag_threshold_px(self.dimensions.dpi);
                if (current_x - drag.press_x).abs() < threshold {
                    return;
                }
                drag.active = true;
                just_activated = true;
            }
            (drag.kind.clone(), drag.grab_offset_x, just_activated)
        };

        if just_activated {
            self.dismiss_tab_tooltip();
            self.update_title_post_status();
        }

        match drag_kind {
            TabDragKind::Tab { tab_id, .. } => {
                let drag_zone_info = {
                    let mux = Mux::get();
                    mux.get_window(self.mux_window_id).and_then(|window| {
                        let idx = window.get_tab_idx_for_id(tab_id)?;
                        let zone = window.get_tab_at_idx(idx)?.get_zone();
                        let (start, end) = window.zone_bounds(zone);
                        let has_groups = !window.ordered_groups().is_empty();
                        if window.count_tabs() <= 1 && !has_groups {
                            return None;
                        }
                        Some((idx, zone, start, end, has_groups))
                    })
                };
                let Some((cur_idx, zone, zone_start, zone_end, has_groups)) = drag_zone_info else {
                    self.finish_tab_drag(context);
                    return;
                };

                if zone == mux::tab::TabZone::Normal && has_groups {
                    let items = self.normal_visual_items_for_drag();
                    let cur_item = items.iter().find(|it| match it {
                        NormalVisualItem::UngroupedTab { tab_idx, .. }
                        | NormalVisualItem::GroupedTab { tab_idx, .. } => *tab_idx == cur_idx,
                        _ => false,
                    });
                    if let Some(cur) = cur_item {
                        let (cur_min, cur_max) = match cur {
                            NormalVisualItem::UngroupedTab { min_x, max_x, .. }
                            | NormalVisualItem::GroupedTab { min_x, max_x, .. } => (*min_x, *max_x),
                            _ => (0.0, 0.0),
                        };
                        let strip_min = items
                            .first()
                            .map(|it| match it {
                                NormalVisualItem::UngroupedTab { min_x, .. }
                                | NormalVisualItem::ExpandedChip { min_x, .. }
                                | NormalVisualItem::GroupedTab { min_x, .. }
                                | NormalVisualItem::CollapsedChip { min_x, .. } => *min_x,
                            })
                            .unwrap_or(cur_min);
                        let strip_max = items
                            .last()
                            .map(|it| match it {
                                NormalVisualItem::UngroupedTab { max_x, .. }
                                | NormalVisualItem::ExpandedChip { max_x, .. }
                                | NormalVisualItem::GroupedTab { max_x, .. }
                                | NormalVisualItem::CollapsedChip { max_x, .. } => *max_x,
                            })
                            .unwrap_or(cur_max);
                        let drag_w = (cur_max - cur_min).max(0.0);
                        let clamped_grab = grab_offset_x.clamp(0.0, drag_w);
                        let max_min = (strip_max - drag_w).max(strip_min);
                        let visual_min = (current_x - clamped_grab).clamp(strip_min, max_min);
                        let visual_max = visual_min + drag_w;
                        let scale = (self.dimensions.dpi as f32 / 96.0).max(1.0);
                        let hyst = (24.0 * scale).round();

                        if let Some((dest_idx, new_gid)) = chrome_tab_drag_decision(
                            &items,
                            cur_idx,
                            visual_min,
                            visual_max,
                            hyst,
                        ) {
                            let changed = {
                                let mux = Mux::get();
                                mux.get_window_mut(self.mux_window_id)
                                    .is_some_and(|mut w| w.drag_place_tab(tab_id, dest_idx, new_gid))
                            };
                            if changed {
                                self.update_title();
                                self.update_scrollbar();
                            }
                        }
                    }
                } else {
                    let mut slots = self.tab_slots_for_drag();
                    slots.retain(|slot| slot.tab_idx >= zone_start && slot.tab_idx < zone_end);
                    if let Some(cur_pos) = slots.iter().position(|slot| slot.tab_idx == cur_idx) {
                        if let Some(visual_min) =
                            tab_drag_visual_min(&slots, cur_pos, current_x, grab_offset_x)
                        {
                            let target_pos = tab_drag_target_slot(&slots, cur_pos, visual_min);
                            if target_pos != cur_pos {
                                let target_idx = slots[target_pos].tab_idx;
                                let _ = self.move_tab_to_idx(cur_idx, target_idx);
                            }
                        }
                    }
                }
            }
            TabDragKind::Group { group_id, .. } => {
                // Build atomic visual slots for Normal units (ungrouped tabs + whole groups).
                let items = self.normal_visual_items_for_drag();
                let mut unit_slots: Vec<TabSlot> = Vec::new();
                let mut cur_unit_pos: Option<usize> = None;
                let mut i = 0;
                while i < items.len() {
                    match &items[i] {
                        NormalVisualItem::UngroupedTab { min_x, max_x, .. } => {
                            unit_slots.push(TabSlot {
                                tab_idx: unit_slots.len(),
                                min_x: *min_x,
                                max_x: *max_x,
                            });
                            i += 1;
                        }
                        NormalVisualItem::CollapsedChip {
                            group_id: gid,
                            min_x,
                            max_x,
                            ..
                        } => {
                            let pos = unit_slots.len();
                            if gid == &group_id {
                                cur_unit_pos = Some(pos);
                            }
                            unit_slots.push(TabSlot {
                                tab_idx: pos,
                                min_x: *min_x,
                                max_x: *max_x,
                            });
                            i += 1;
                        }
                        NormalVisualItem::ExpandedChip {
                            group_id: gid,
                            min_x,
                            max_x,
                            ..
                        } => {
                            let pos = unit_slots.len();
                            if gid == &group_id {
                                cur_unit_pos = Some(pos);
                            }
                            let b_min = *min_x;
                            let mut b_max = *max_x;
                            i += 1;
                            while i < items.len() {
                                if let NormalVisualItem::GroupedTab {
                                    group_id: tgid,
                                    max_x: tmax,
                                    ..
                                } = &items[i]
                                {
                                    if tgid == gid {
                                        b_max = b_max.max(*tmax);
                                        i += 1;
                                        continue;
                                    }
                                }
                                break;
                            }
                            unit_slots.push(TabSlot {
                                tab_idx: pos,
                                min_x: b_min,
                                max_x: b_max,
                            });
                        }
                        NormalVisualItem::GroupedTab { min_x, max_x, .. } => {
                            unit_slots.push(TabSlot {
                                tab_idx: unit_slots.len(),
                                min_x: *min_x,
                                max_x: *max_x,
                            });
                            i += 1;
                        }
                    }
                }
                if let Some(cur_pos) = cur_unit_pos {
                    if let Some(visual_min) =
                        tab_drag_visual_min(&unit_slots, cur_pos, current_x, grab_offset_x)
                    {
                        let target_pos = tab_drag_target_slot(&unit_slots, cur_pos, visual_min);
                        if target_pos != cur_pos {
                            let changed = {
                                let mux = Mux::get();
                                mux.get_window_mut(self.mux_window_id)
                                    .is_some_and(|mut w| w.move_group_to_unit_pos(&group_id, target_pos))
                            };
                            if changed {
                                self.update_title();
                                self.update_scrollbar();
                            }
                        }
                    }
                }
            }
        }

        context.set_cursor(Some(CursorIcon::Grabbing));
        context.invalidate();
    }

    fn drag_split(
        &mut self,
        mut item: UIItem,
        split: PositionedSplit,
        start_event: MouseEvent,
        x: usize,
        y: i64,
        context: &dyn WindowOps,
    ) {
        let mux = Mux::get();
        let tab = match mux.get_active_tab_for_window(self.mux_window_id) {
            Some(tab) => tab,
            None => return,
        };
        let delta = match split.direction {
            SplitDirection::Horizontal => (x as isize).saturating_sub(split.left as isize),
            SplitDirection::Vertical => (y as isize).saturating_sub(split.top as isize),
        };

        if delta != 0 {
            tab.resize_split_by(split.index, delta);
            if let Some(split) = tab.iter_splits().into_iter().nth(split.index) {
                item.item_type = UIItemType::Split(split);
                context.invalidate();
            }
        }
        self.dragging.replace((item, start_event));
    }

    fn drag_scroll_thumb(
        &mut self,
        item: UIItem,
        start_event: MouseEvent,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };

        let dims = pane.get_dimensions();
        let current_viewport = self.get_viewport(pane.pane_id());

        let tab_bar_height = if self.show_tab_bar {
            self.tab_bar_pixel_height().unwrap_or(0.)
        } else {
            0.
        };
        let (top_bar_height, bottom_bar_height) = if self.config.tab_bar_at_bottom {
            (0.0, tab_bar_height)
        } else {
            (tab_bar_height, 0.0)
        };

        let border = self.get_os_border();
        let y_offset = top_bar_height + border.top.get() as f32;

        let from_top = start_event.coords.y.saturating_sub(item.y as isize);
        let effective_thumb_top = event
            .coords
            .y
            .saturating_sub(y_offset as isize + from_top)
            .max(0) as usize;

        // Convert thumb top into a row index by reversing the math
        // in ScrollHit::thumb
        let row = ScrollHit::thumb_top_to_scroll_top(
            effective_thumb_top,
            &*pane,
            current_viewport,
            self.dimensions.pixel_height.saturating_sub(
                y_offset as usize + border.bottom.get() + bottom_bar_height as usize,
            ),
            self.min_scroll_bar_height() as usize,
        );
        self.set_viewport(pane.pane_id(), Some(row), dims);
        context.invalidate();
        self.dragging.replace((item, start_event));
    }

    fn drag_ui_item(
        &mut self,
        item: UIItem,
        start_event: MouseEvent,
        x: usize,
        y: i64,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        match item.item_type {
            UIItemType::Split(split) => {
                self.drag_split(item, split, start_event, x, y, context);
            }
            UIItemType::ScrollThumb => {
                self.drag_scroll_thumb(item, start_event, event, context);
            }
            _ => {
                log::error!("drag not implemented for {:?}", item);
            }
        }
    }

    fn mouse_event_ui_item(
        &mut self,
        item: UIItem,
        pane: Arc<dyn Pane>,
        _y: i64,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        self.last_ui_item.replace(item.clone());
        match item.item_type {
            UIItemType::TabBar(tab_item) => {
                self.mouse_event_tab_bar(tab_item, item, event, context);
            }
            UIItemType::AboveScrollThumb => {
                self.mouse_event_above_scroll_thumb(item, pane, event, context);
            }
            UIItemType::ScrollThumb => {
                self.mouse_event_scroll_thumb(item, pane, event, context);
            }
            UIItemType::BelowScrollThumb => {
                self.mouse_event_below_scroll_thumb(item, pane, event, context);
            }
            UIItemType::Split(split) => {
                self.mouse_event_split(item, split, event, context);
            }
            UIItemType::CloseTab(idx) => {
                self.mouse_event_close_tab(idx, event, context);
            }
        }
    }

    pub fn mouse_event_close_tab(
        &mut self,
        idx: usize,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        match event.kind {
            WMEK::Press(MousePress::Left) => {
                log::debug!("Should close tab {}", idx);
                self.close_specific_tab(idx, true);
            }
            _ => {}
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    fn do_new_tab_button_click(&mut self, button: MousePress) {
        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };
        let action = match button {
            MousePress::Left => Some(KeyAssignment::SpawnTab(SpawnTabDomain::CurrentPaneDomain)),
            MousePress::Right => Some(KeyAssignment::ShowLauncher),
            MousePress::Middle => None,
        };

        async fn dispatch_new_tab_button(
            lua: Option<Rc<mlua::Lua>>,
            window: GuiWin,
            pane: MuxPane,
            button: MousePress,
            action: Option<KeyAssignment>,
        ) -> anyhow::Result<()> {
            let default_action = match lua {
                Some(lua) => {
                    let args = lua.pack_multi((
                        window.clone(),
                        pane,
                        format!("{button:?}"),
                        action.clone(),
                    ))?;
                    config::lua::emit_event(&lua, ("new-tab-button-click".to_string(), args))
                        .await
                        .map_err(|e| {
                            log::error!("while processing new-tab-button-click event: {:#}", e);
                            e
                        })?
                }
                None => true,
            };
            if let (true, Some(assignment)) = (default_action, action) {
                window.window.notify(TermWindowNotif::PerformAssignment {
                    pane_id: pane.0,
                    assignment,
                    tx: None,
                });
            }
            Ok(())
        }
        let window = GuiWin::new(self);
        let pane = MuxPane(pane.pane_id());
        promise::spawn::spawn(config::with_lua_config_on_main_thread(move |lua| {
            dispatch_new_tab_button(lua, window, pane, button, action)
        }))
        .detach();
    }

    fn do_tab_bar_tab_click(&mut self, tab_idx: usize, button: MousePress) {
        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };
        let tab_id = {
            let mux = Mux::get();
            mux.get_window(self.mux_window_id)
                .and_then(|w| w.get_tab_at_idx(tab_idx).map(|t| t.tab_id()))
        };
        let Some(tab_id) = tab_id else {
            return;
        };

        async fn dispatch_tab_click(
            lua: Option<Rc<mlua::Lua>>,
            window: GuiWin,
            pane: MuxPane,
            tab_id: mux::tab::TabId,
            tab_idx: usize,
            button: MousePress,
        ) -> anyhow::Result<()> {
            let default_action = match lua {
                Some(lua) => {
                    let args =
                        lua.pack_multi((window.clone(), pane, tab_id, tab_idx, format!("{button:?}")))?;
                    config::lua::emit_event(&lua, ("tab-bar-tab-click".to_string(), args))
                        .await
                        .map_err(|e| {
                            log::error!("while processing tab-bar-tab-click event: {:#}", e);
                            e
                        })?
                }
                None => true,
            };
            if default_action && button == MousePress::Right {
                window.window.notify(TermWindowNotif::PerformAssignment {
                    pane_id: pane.0,
                    assignment: KeyAssignment::ShowTabNavigator,
                    tx: None,
                });
            }
            Ok(())
        }
        let window = GuiWin::new(self);
        let pane = MuxPane(pane.pane_id());
        promise::spawn::spawn(config::with_lua_config_on_main_thread(move |lua| {
            dispatch_tab_click(lua, window, pane, tab_id, tab_idx, button)
        }))
        .detach();
    }

    fn do_tab_bar_group_click(&mut self, group_idx: usize, button: MousePress) {
        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };
        let Some(grp_entry) = self.tab_bar.group(group_idx) else {
            return;
        };
        let group_id = grp_entry.id.clone();
        let group_info = {
            let mux = Mux::get();
            mux.get_window(self.mux_window_id)
                .and_then(|w| w.get_group(&group_id).map(|g| (g, w.group_tab_ids(&group_id).len())))
        };
        let Some((group, tab_count)) = group_info else {
            return;
        };

        async fn dispatch_group_click(
            lua: Option<Rc<mlua::Lua>>,
            window: GuiWin,
            pane: MuxPane,
            group: mux::tab::TabGroup,
            tab_count: usize,
            button: MousePress,
        ) -> anyhow::Result<()> {
            if let Some(lua) = lua {
                let tbl = lua.create_table()?;
                tbl.set("id", group.id)?;
                tbl.set("title", group.title)?;
                tbl.set("color", group.color)?;
                tbl.set("collapsed", group.collapsed)?;
                tbl.set("tab_count", tab_count)?;
                let args = lua.pack_multi((window, pane, tbl, format!("{button:?}")))?;
                config::lua::emit_event(&lua, ("tab-bar-group-click".to_string(), args))
                    .await
                    .map_err(|e| {
                        log::error!("while processing tab-bar-group-click event: {:#}", e);
                        e
                    })?;
            }
            Ok(())
        }
        let window = GuiWin::new(self);
        let pane = MuxPane(pane.pane_id());
        promise::spawn::spawn(config::with_lua_config_on_main_thread(move |lua| {
            dispatch_group_click(lua, window, pane, group, tab_count, button)
        }))
        .detach();
    }

    fn do_tab_bar_group_collapse_refused(&mut self, group_id: &str) {
        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };
        let group_id = group_id.to_string();
        let window = GuiWin::new(self);
        let pane = MuxPane(pane.pane_id());
        promise::spawn::spawn(config::with_lua_config_on_main_thread(move |lua| async move {
            if let Some(lua) = lua {
                let args = lua.pack_multi((window, pane, group_id))?;
                let _ = config::lua::emit_event(
                    &lua,
                    ("tab-bar-group-collapse-refused".to_string(), args),
                )
                .await;
            }
            Ok(())
        }))
        .detach();
    }

    pub fn mouse_event_tab_bar(
        &mut self,
        item: TabBarItem,
        ui_item: UIItem,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        match event.kind {
            WMEK::Press(MousePress::Left) => {
                self.dismiss_tab_tooltip();
                match item {
                TabBarItem::Tab { tab_idx, .. } => {
                    let tab_slot = if self.config.use_fancy_tab_bar {
                        self.fancy_tab_bar.as_ref().and_then(|computed| {
                            collect_fancy_tab_slots(computed)
                                .into_iter()
                                .find(|slot| slot.tab_idx == tab_idx)
                        })
                    } else {
                        None
                    };
                    let tab_info = {
                        let mux = Mux::get();
                        mux.get_window(self.mux_window_id).and_then(|window| {
                            let count = window.count_tabs();
                            let tab_id = window.get_tab_at_idx(tab_idx)?.tab_id();
                            let origin_group = window.tab_group_at_idx(tab_idx);
                            let has_groups = !window.ordered_groups().is_empty();
                            Some((tab_id, count, origin_group, has_groups))
                        })
                    };

                    self.activate_tab(tab_idx as isize).ok();

                    if let Some((tab_id, count, origin_group, has_groups)) = tab_info {
                        if count > 1 || has_groups {
                            let press_x = event.coords.x as f32;
                            let (min_x, width) = match tab_slot {
                                Some(slot) => (slot.min_x, (slot.max_x - slot.min_x).max(0.0)),
                                None => (ui_item.x as f32, ui_item.width as f32),
                            };
                            self.tab_drag = Some(TabDragState {
                                kind: TabDragKind::Tab {
                                    tab_id,
                                    origin_idx: tab_idx,
                                    origin_group,
                                },
                                press_x,
                                current_x: press_x,
                                grab_offset_x: (press_x - min_x).clamp(0.0, width),
                                active: false,
                            });
                        }
                    }
                }
                TabBarItem::TabGroup { group_idx } => {
                    if let Some(grp) = self.tab_bar.group(group_idx).cloned() {
                        let chip_min_x = if self.config.use_fancy_tab_bar {
                            self.fancy_tab_bar
                                .as_ref()
                                .and_then(|computed| {
                                    collect_fancy_group_chips(computed)
                                        .into_iter()
                                        .find(|c| c.group_idx == group_idx)
                                        .map(|c| c.min_x)
                                })
                                .unwrap_or(ui_item.x as f32)
                        } else {
                            ui_item.x as f32
                        };
                        let origin_unit_pos = {
                            let mux = Mux::get();
                            mux.get_window(self.mux_window_id)
                                .and_then(|w| {
                                    w.normal_units().iter().position(|u| {
                                        matches!(u, mux::window::NormalUnit::Group(g) if g == &grp.id)
                                    })
                                })
                                .unwrap_or(0)
                        };
                        let press_x = event.coords.x as f32;
                        self.tab_drag = Some(TabDragState {
                            kind: TabDragKind::Group {
                                group_id: grp.id,
                                origin_unit_pos,
                            },
                            press_x,
                            current_x: press_x,
                            grab_offset_x: (press_x - chip_min_x).max(0.0),
                            active: false,
                        });
                    }
                }
                TabBarItem::NewTabButton { .. } => {
                    self.do_new_tab_button_click(MousePress::Left);
                }
                TabBarItem::None | TabBarItem::LeftStatus | TabBarItem::RightStatus => {
                    let maximized = self
                        .window_state
                        .intersects(WindowState::MAXIMIZED | WindowState::FULL_SCREEN);
                    if let Some(ref window) = self.window {
                        if self.config.window_decorations
                            == WindowDecorations::INTEGRATED_BUTTONS | WindowDecorations::RESIZE
                        {
                            if self.last_mouse_click.as_ref().map(|c| c.streak) == Some(2) {
                                if maximized {
                                    window.restore();
                                } else {
                                    window.maximize();
                                }
                            }
                        }
                    }
                    // Potentially starting a drag by the tab bar
                    if !maximized {
                        self.window_drag_position.replace(event.clone());
                    }
                    context.request_drag_move();
                }
                TabBarItem::WindowButton(button) => {
                    use window::IntegratedTitleButton as Button;
                    if let Some(ref window) = self.window {
                        match button {
                            Button::Hide => window.hide(),
                            Button::Maximize => {
                                let maximized = self
                                    .window_state
                                    .intersects(WindowState::MAXIMIZED | WindowState::FULL_SCREEN);
                                if maximized {
                                    window.restore();
                                } else {
                                    window.maximize();
                                }
                            }
                            Button::Close => self.close_requested(&window.clone()),
                        }
                    }
                }
                }
            }
            WMEK::Press(MousePress::Middle) => {
                self.dismiss_tab_tooltip();
                match item {
                    TabBarItem::Tab { tab_idx, .. } => {
                        self.close_specific_tab(tab_idx, true);
                    }
                    TabBarItem::NewTabButton { .. } => {
                        self.do_new_tab_button_click(MousePress::Middle);
                    }
                    TabBarItem::TabGroup { .. }
                    | TabBarItem::None
                    | TabBarItem::LeftStatus
                    | TabBarItem::RightStatus
                    | TabBarItem::WindowButton(_) => {}
                }
            }
            WMEK::Press(MousePress::Right) => {
                self.dismiss_tab_tooltip();
                match item {
                    TabBarItem::Tab { tab_idx, .. } => {
                        self.do_tab_bar_tab_click(tab_idx, MousePress::Right);
                    }
                    TabBarItem::TabGroup { group_idx } => {
                        self.do_tab_bar_group_click(group_idx, MousePress::Right);
                    }
                    TabBarItem::NewTabButton { .. } => {
                        self.do_new_tab_button_click(MousePress::Right);
                    }
                    TabBarItem::None
                    | TabBarItem::LeftStatus
                    | TabBarItem::RightStatus
                    | TabBarItem::WindowButton(_) => {}
                }
            }
            WMEK::Move => match item {
                TabBarItem::None | TabBarItem::LeftStatus | TabBarItem::RightStatus => {
                    self.dismiss_tab_tooltip();
                    context.set_window_drag_position(event.screen_coords);
                }
                TabBarItem::WindowButton(window::IntegratedTitleButton::Maximize) => {
                    self.dismiss_tab_tooltip();
                    let item = self.last_ui_item.clone().unwrap();
                    let bounds: ::window::ScreenRect = euclid::rect(
                        item.x as isize - (event.coords.x as isize - event.screen_coords.x),
                        item.y as isize - (event.coords.y as isize - event.screen_coords.y),
                        item.width as isize,
                        item.height as isize,
                    );
                    context.set_maximize_button_position(bounds);
                }
                TabBarItem::Tab { tab_idx, .. } => {
                    self.hover_tab_for_tooltip(tab_idx);
                }
                TabBarItem::TabGroup { group_idx } => {
                    self.hover_group_for_tooltip(group_idx);
                }
                TabBarItem::WindowButton(_) | TabBarItem::NewTabButton { .. } => {
                    self.dismiss_tab_tooltip();
                }
            },
            WMEK::VertScrollLines(n) => {
                self.dismiss_tab_tooltip();
                if self.config.mouse_wheel_scrolls_tabs {
                    self.activate_tab_relative(if n < 1 { 1 } else { -1 }, true)
                        .ok();
                }
            }
            _ => {}
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    pub fn mouse_event_above_scroll_thumb(
        &mut self,
        _item: UIItem,
        pane: Arc<dyn Pane>,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        if let WMEK::Press(MousePress::Left) = event.kind {
            let dims = pane.get_dimensions();
            let current_viewport = self.get_viewport(pane.pane_id());
            // Page up
            self.set_viewport(
                pane.pane_id(),
                Some(
                    current_viewport
                        .unwrap_or(dims.physical_top)
                        .saturating_sub(self.terminal_size.rows.try_into().unwrap()),
                ),
                dims,
            );
            context.invalidate();
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    pub fn mouse_event_below_scroll_thumb(
        &mut self,
        _item: UIItem,
        pane: Arc<dyn Pane>,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        if let WMEK::Press(MousePress::Left) = event.kind {
            let dims = pane.get_dimensions();
            let current_viewport = self.get_viewport(pane.pane_id());
            // Page down
            self.set_viewport(
                pane.pane_id(),
                Some(
                    current_viewport
                        .unwrap_or(dims.physical_top)
                        .saturating_add(self.terminal_size.rows.try_into().unwrap()),
                ),
                dims,
            );
            context.invalidate();
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    pub fn mouse_event_scroll_thumb(
        &mut self,
        item: UIItem,
        _pane: Arc<dyn Pane>,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        if let WMEK::Press(MousePress::Left) = event.kind {
            // Start a scroll drag
            // self.scroll_drag_start = Some(from_top);
            self.dragging = Some((item, event));
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    pub fn mouse_event_split(
        &mut self,
        item: UIItem,
        split: PositionedSplit,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        context.set_cursor(Some(match &split.direction {
            SplitDirection::Horizontal => CursorIcon::EwResize,
            SplitDirection::Vertical => CursorIcon::NsResize,
        }));

        if event.kind == WMEK::Press(MousePress::Left) {
            self.dragging.replace((item, event));
        }
    }

    fn mouse_event_terminal(
        &mut self,
        mut pane: Arc<dyn Pane>,
        position: ClickPosition,
        event: MouseEvent,
        context: &dyn WindowOps,
        capture_mouse: bool,
    ) {
        let mut is_click_to_focus_pane = false;

        let ClickPosition {
            mut column,
            mut row,
            mut x_pixel_offset,
            mut y_pixel_offset,
        } = position;

        let is_already_captured = matches!(
            self.current_mouse_capture,
            Some(MouseCapture::TerminalPane(_))
        );

        for pos in self.get_panes_to_render() {
            if !is_already_captured
                && row >= pos.top as i64
                && row <= (pos.top + pos.height) as i64
                && column >= pos.left
                && column <= pos.left + pos.width
            {
                if pane.pane_id() != pos.pane.pane_id() {
                    // We're over a pane that isn't active
                    match &event.kind {
                        WMEK::Press(_) => {
                            let mux = Mux::get();
                            mux.get_active_tab_for_window(self.mux_window_id)
                                .map(|tab| tab.set_active_idx(pos.index));

                            pane = Arc::clone(&pos.pane);
                            is_click_to_focus_pane = true;
                        }
                        WMEK::Move => {
                            if self.config.pane_focus_follows_mouse {
                                let mux = Mux::get();
                                mux.get_active_tab_for_window(self.mux_window_id)
                                    .map(|tab| tab.set_active_idx(pos.index));

                                pane = Arc::clone(&pos.pane);
                                context.invalidate();
                            }
                        }
                        WMEK::Release(_) | WMEK::HorzScrollCols(_) => {}
                        WMEK::VertScrollLines(_) => {
                            // Let wheel events route to the hovered pane,
                            // even if it doesn't have focus
                            pane = Arc::clone(&pos.pane);
                            context.invalidate();
                        }
                    }
                }
                column = column.saturating_sub(pos.left);
                row = row.saturating_sub(pos.top as i64);
                break;
            } else if is_already_captured && pane.pane_id() == pos.pane.pane_id() {
                column = column.saturating_sub(pos.left);
                row = row.saturating_sub(pos.top as i64).max(0);

                if position.column < pos.left {
                    x_pixel_offset -= self.render_metrics.cell_size.width
                        * (pos.left as isize - position.column as isize);
                }
                if position.row < pos.top as i64 {
                    y_pixel_offset -= self.render_metrics.cell_size.height
                        * (pos.top as isize - position.row as isize);
                }

                break;
            }
        }

        if capture_mouse {
            self.current_mouse_capture = Some(MouseCapture::TerminalPane(pane.pane_id()));
        }

        let is_focused = if let Some(focused) = self.focused.as_ref() {
            !self.config.swallow_mouse_click_on_window_focus
                || (focused.elapsed() > Duration::from_millis(200))
        } else {
            false
        };

        if self.focused.is_some() && !is_focused {
            if matches!(&event.kind, WMEK::Press(_))
                && self.config.swallow_mouse_click_on_window_focus
            {
                // Entering click to focus state
                self.is_click_to_focus_window = true;
                context.invalidate();
                log::trace!("enter click to focus");
                return;
            }
        }
        if self.is_click_to_focus_window && matches!(&event.kind, WMEK::Release(_)) {
            // Exiting click to focus state
            self.is_click_to_focus_window = false;
            context.invalidate();
            log::trace!("exit click to focus");
            return;
        }

        let allow_action = if self.is_click_to_focus_window || !is_focused {
            matches!(
                &event.kind,
                WMEK::VertScrollLines(_) | WMEK::HorzScrollCols(_)
            )
        } else {
            true
        };

        log::trace!(
            "is_focused={} allow_action={} event={:?}",
            is_focused,
            allow_action,
            event
        );

        let dims = pane.get_dimensions();
        let stable_row = self
            .get_viewport(pane.pane_id())
            .unwrap_or(dims.physical_top)
            + row as StableRowIndex;

        self.pane_state(pane.pane_id())
            .mouse_terminal_coords
            .replace((
                ClickPosition {
                    column,
                    row,
                    x_pixel_offset,
                    y_pixel_offset,
                },
                stable_row,
            ));

        pane.apply_hyperlinks(stable_row..stable_row + 1, &self.config.hyperlink_rules);

        struct FindCurrentLink {
            current: Option<Arc<Hyperlink>>,
            stable_row: StableRowIndex,
            column: usize,
        }

        impl WithPaneLines for FindCurrentLink {
            fn with_lines_mut(&mut self, stable_top: StableRowIndex, lines: &mut [&mut Line]) {
                if stable_top == self.stable_row {
                    if let Some(line) = lines.get(0) {
                        if let Some(cell) = line.get_cell(self.column) {
                            self.current = cell.attrs().hyperlink().cloned();
                        }
                    }
                }
            }
        }

        let mut find_link = FindCurrentLink {
            current: None,
            stable_row,
            column,
        };
        pane.with_lines_mut(stable_row..stable_row + 1, &mut find_link);
        let new_highlight = find_link.current;

        match (self.current_highlight.as_ref(), new_highlight) {
            (Some(old_link), Some(new_link)) if Arc::ptr_eq(&old_link, &new_link) => {
                // Unchanged
            }
            (None, None) => {
                // Unchanged
            }
            (_, rhs) => {
                // We're hovering over a different URL, so invalidate and repaint
                // so that we render the underline correctly
                self.current_highlight = rhs;
                context.invalidate();
            }
        };

        let outside_window = event.coords.x < 0
            || event.coords.x as usize > self.dimensions.pixel_width
            || event.coords.y < 0
            || event.coords.y as usize > self.dimensions.pixel_height;

        context.set_cursor(Some(if self.current_highlight.is_some() {
            // When hovering over a hyperlink, show an appropriate
            // mouse cursor to give the cue that it is clickable
            CursorIcon::Pointer
        } else if pane.is_mouse_grabbed() || outside_window {
            CursorIcon::Default
        } else {
            CursorIcon::Text
        }));

        let event_trigger_type = match &event.kind {
            WMEK::Press(press) => {
                let press = mouse_press_to_tmb(press);
                match self.last_mouse_click.as_ref() {
                    Some(LastMouseClick { streak, button, .. }) if *button == press => {
                        Some(MouseEventTrigger::Down {
                            streak: *streak,
                            button: press,
                        })
                    }
                    _ => None,
                }
            }
            WMEK::Release(press) => {
                let press = mouse_press_to_tmb(press);
                match self.last_mouse_click.as_ref() {
                    Some(LastMouseClick { streak, button, .. }) if *button == press => {
                        Some(MouseEventTrigger::Up {
                            streak: *streak,
                            button: press,
                        })
                    }
                    _ => None,
                }
            }
            WMEK::Move => {
                if !self.current_mouse_buttons.is_empty() {
                    if let Some(LastMouseClick { streak, button, .. }) =
                        self.last_mouse_click.as_ref()
                    {
                        if Some(*button)
                            == self.current_mouse_buttons.last().map(mouse_press_to_tmb)
                        {
                            Some(MouseEventTrigger::Drag {
                                streak: *streak,
                                button: *button,
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            WMEK::VertScrollLines(amount) => Some(match *amount {
                0 => return,
                1.. => MouseEventTrigger::Down {
                    streak: 1,
                    button: MouseButton::WheelUp(amount.unsigned_abs() as usize),
                },
                // Wheel buttons take a magnitude; the sign only picks the direction.
                _ => MouseEventTrigger::Down {
                    streak: 1,
                    button: MouseButton::WheelDown(amount.unsigned_abs() as usize),
                },
            }),
            WMEK::HorzScrollCols(amount) => Some(match *amount {
                0 => return,
                1.. => MouseEventTrigger::Down {
                    streak: 1,
                    button: MouseButton::WheelLeft(amount.unsigned_abs() as usize),
                },
                // Wheel buttons take a magnitude; the sign only picks the direction.
                _ => MouseEventTrigger::Down {
                    streak: 1,
                    button: MouseButton::WheelRight(amount.unsigned_abs() as usize),
                },
            }),
        };

        if allow_action {
            if let Some(mut event_trigger_type) = event_trigger_type {
                self.current_event = Some(event_trigger_type.to_dynamic());
                let mut modifiers = event.modifiers;

                // Since we use shift to force assessing the mouse bindings, pretend
                // that shift is not one of the mods when the mouse is grabbed.
                let mut mouse_reporting = pane.is_mouse_grabbed();
                if mouse_reporting {
                    if modifiers.contains(self.config.bypass_mouse_reporting_modifiers) {
                        modifiers.remove(self.config.bypass_mouse_reporting_modifiers);
                        mouse_reporting = false;
                    }
                }

                if mouse_reporting {
                    // If they were scrolled back prior to launching an
                    // application that captures the mouse, then mouse based
                    // scrolling assignments won't have any effect.
                    // Ensure that we scroll to the bottom if they try to
                    // use the mouse so that things are less surprising
                    self.scroll_to_bottom(&pane);
                }

                // normalize delta and streak to make mouse assignment
                // easier to wrangle
                match event_trigger_type {
                    MouseEventTrigger::Down {
                        ref mut streak,
                        button:
                            MouseButton::WheelUp(ref mut delta)
                            | MouseButton::WheelDown(ref mut delta)
                            | MouseButton::WheelLeft(ref mut delta)
                            | MouseButton::WheelRight(ref mut delta),
                    }
                    | MouseEventTrigger::Up {
                        ref mut streak,
                        button:
                            MouseButton::WheelUp(ref mut delta)
                            | MouseButton::WheelDown(ref mut delta)
                            | MouseButton::WheelLeft(ref mut delta)
                            | MouseButton::WheelRight(ref mut delta),
                    }
                    | MouseEventTrigger::Drag {
                        ref mut streak,
                        button:
                            MouseButton::WheelUp(ref mut delta)
                            | MouseButton::WheelDown(ref mut delta)
                            | MouseButton::WheelLeft(ref mut delta)
                            | MouseButton::WheelRight(ref mut delta),
                    } => {
                        *streak = 1;
                        *delta = 1;
                    }
                    _ => {}
                };

                let mouse_mods = config::MouseEventTriggerMods {
                    mods: modifiers,
                    mouse_reporting,
                    alt_screen: if pane.is_alt_screen_active() {
                        MouseEventAltScreen::True
                    } else {
                        MouseEventAltScreen::False
                    },
                };

                if let Some(action) = self.input_map.lookup_mouse(event_trigger_type, mouse_mods) {
                    self.perform_key_assignment(&pane, &action).ok();
                    return;
                }
            }
        }

        let mouse_event = wezterm_term::MouseEvent {
            kind: match event.kind {
                WMEK::Move => TMEK::Move,
                WMEK::VertScrollLines(_) | WMEK::HorzScrollCols(_) | WMEK::Press(_) => TMEK::Press,
                WMEK::Release(_) => TMEK::Release,
            },
            button: match event.kind {
                WMEK::Release(ref press) | WMEK::Press(ref press) => mouse_press_to_tmb(press),
                WMEK::Move => {
                    if event.mouse_buttons == WMB::LEFT {
                        TMB::Left
                    } else if event.mouse_buttons == WMB::RIGHT {
                        TMB::Right
                    } else if event.mouse_buttons == WMB::MIDDLE {
                        TMB::Middle
                    } else {
                        TMB::None
                    }
                }
                WMEK::VertScrollLines(amount) => {
                    if amount > 0 {
                        TMB::WheelUp(amount.unsigned_abs() as usize)
                    } else {
                        TMB::WheelDown(amount.unsigned_abs() as usize)
                    }
                }
                WMEK::HorzScrollCols(amount) => {
                    if amount > 0 {
                        TMB::WheelLeft(amount.unsigned_abs() as usize)
                    } else {
                        TMB::WheelRight(amount.unsigned_abs() as usize)
                    }
                }
            },
            x: column,
            y: row,
            x_pixel_offset,
            y_pixel_offset,
            modifiers: event.modifiers,
        };

        if allow_action
            && !(self.config.swallow_mouse_click_on_pane_focus && is_click_to_focus_pane)
        {
            pane.mouse_event(mouse_event).ok();
        }

        match event.kind {
            WMEK::Move => {}
            _ => {
                context.invalidate();
            }
        }
    }
}

fn mouse_press_to_tmb(press: &MousePress) -> TMB {
    match press {
        MousePress::Left => TMB::Left,
        MousePress::Right => TMB::Right,
        MousePress::Middle => TMB::Middle,
    }
}

#[cfg(test)]
mod tab_drag_tests {
    use super::*;

    fn slot(tab_idx: usize, min_x: f32, max_x: f32) -> TabSlot {
        TabSlot {
            tab_idx,
            min_x,
            max_x,
        }
    }

    fn layout_widths(widths: &[f32]) -> Vec<TabSlot> {
        let mut x = 10.0;
        widths
            .iter()
            .enumerate()
            .map(|(idx, &w)| {
                let s = slot(idx, x, x + w);
                x += w;
                s
            })
            .collect()
    }

    #[test]
    fn threshold_scales_with_dpi() {
        assert_eq!(tab_drag_threshold_px(96), 5.0);
        assert_eq!(tab_drag_threshold_px(144), 8.0);
        assert_eq!(tab_drag_threshold_px(192), 10.0);
        assert_eq!(tab_drag_threshold_px(72), 5.0);
    }

    #[test]
    fn visual_min_clamps_to_tab_strip_and_grab_offset() {
        let slots = layout_widths(&[100.0, 100.0, 100.0]);
        // Strip is [10, 310]; tab 1 width is 100, so visual_min must stay in [10, 210].
        assert_eq!(tab_drag_visual_min(&slots, 1, 160.0, 50.0), Some(110.0));
        assert_eq!(tab_drag_visual_min(&slots, 1, -50.0, 50.0), Some(10.0));
        assert_eq!(tab_drag_visual_min(&slots, 1, 500.0, 50.0), Some(210.0));
        // Oversized stale grab offset clamps to drag width (100).
        assert_eq!(tab_drag_visual_min(&slots, 1, 200.0, 250.0), Some(100.0));
        assert_eq!(tab_drag_visual_min(&slots, 1, 200.0, -30.0), Some(200.0));
    }

    #[test]
    fn uniform_width_swaps_at_neighbor_midpoint_without_oscillation() {
        let slots = layout_widths(&[100.0, 100.0, 100.0]);
        // Tab 0 is [10, 110], Tab 1 is [110, 210] (midpoint 160).
        assert_eq!(tab_drag_target_slot(&slots, 0, 59.0), 0); // visual_max 159 <= 160
        assert_eq!(tab_drag_target_slot(&slots, 0, 60.0), 0); // visual_max 160 == 160
        assert_eq!(tab_drag_target_slot(&slots, 0, 61.0), 1); // visual_max 161 > 160

        // After swapping 0 <-> 1, the dragged tab is at slot 1 ([110, 210]),
        // left neighbor is [10, 110] (midpoint 60). Same visual_min=61 must NOT swap back.
        assert_eq!(tab_drag_target_slot(&slots, 1, 61.0), 1);
        assert_eq!(tab_drag_target_slot(&slots, 1, 60.0), 1);
        assert_eq!(tab_drag_target_slot(&slots, 1, 59.0), 0);
    }

    #[test]
    fn variable_width_wide_over_narrow_never_oscillates() {
        // Wide tab 0: [10, 310] (w=300); narrow tab 1: [310, 410] (w=100, mid=360).
        let before = layout_widths(&[300.0, 100.0]);
        // visual_min is clamped to [10, 110]. At visual_min=61, visual_max=361 > 360 -> swap!
        assert_eq!(tab_drag_target_slot(&before, 0, 60.0), 0);
        assert_eq!(tab_drag_target_slot(&before, 0, 61.0), 1);

        // After swap: narrow tab is [10, 110] (mid=60), wide tab is [110, 410].
        let after = layout_widths(&[100.0, 300.0]);
        assert_eq!(tab_drag_target_slot(&after, 1, 61.0), 1);
        assert_eq!(tab_drag_target_slot(&after, 1, 60.0), 1);
        assert_eq!(tab_drag_target_slot(&after, 1, 59.0), 0);
    }

    #[test]
    fn variable_width_narrow_over_wide_never_oscillates() {
        // Narrow tab 0: [10, 110] (w=100); wide tab 1: [110, 410] (w=300, mid=260).
        let before = layout_widths(&[100.0, 300.0]);
        assert_eq!(tab_drag_target_slot(&before, 0, 160.0), 0);
        assert_eq!(tab_drag_target_slot(&before, 0, 161.0), 1);

        // After swap: wide tab is [10, 310] (mid=160), narrow tab is [310, 410].
        let after = layout_widths(&[300.0, 100.0]);
        assert_eq!(tab_drag_target_slot(&after, 1, 161.0), 1);
        assert_eq!(tab_drag_target_slot(&after, 1, 160.0), 1);
        assert_eq!(tab_drag_target_slot(&after, 1, 159.0), 0);
    }

    #[test]
    fn fast_flick_crosses_multiple_tabs_in_one_step() {
        let slots = layout_widths(&[100.0, 100.0, 100.0, 100.0]);
        // Tab 0 [10, 110] flicked all the way right: visual_min = 310 (visual_max = 410).
        assert_eq!(tab_drag_target_slot(&slots, 0, 310.0), 3);
        // Tab 3 [310, 410] flicked all the way left: visual_min = 10.
        assert_eq!(tab_drag_target_slot(&slots, 3, 10.0), 0);
    }

    #[test]
    fn single_tab_or_out_of_bounds_is_noop() {
        let single = layout_widths(&[200.0]);
        assert_eq!(tab_drag_target_slot(&single, 0, 10.0), 0);
        assert_eq!(tab_drag_target_slot(&[], 0, 10.0), 0);
        assert_eq!(tab_drag_target_slot(&single, 5, 10.0), 5);
    }

    #[test]
    fn chrome_tab_drag_enters_exits_and_skips_collapsed_groups_without_jitter() {
        // Layout: [U0: 0..100] [ChipG1: 106..146] [G1_t1: 146..246] [G1_t2: 246..346] [U3: 352..452] [CollapsedG2: 458..518 (tabs 4..=5)]
        let items = vec![
            NormalVisualItem::UngroupedTab { tab_idx: 0, min_x: 0.0, max_x: 100.0 },
            NormalVisualItem::ExpandedChip { group_id: "g1".into(), first_tab_idx: 1, min_x: 106.0, max_x: 146.0 },
            NormalVisualItem::GroupedTab { tab_idx: 1, group_id: "g1".into(), min_x: 146.0, max_x: 246.0 },
            NormalVisualItem::GroupedTab { tab_idx: 2, group_id: "g1".into(), min_x: 246.0, max_x: 346.0 },
            NormalVisualItem::UngroupedTab { tab_idx: 3, min_x: 352.0, max_x: 452.0 },
            NormalVisualItem::CollapsedChip { group_id: "g2".into(), first_tab_idx: 4, last_tab_idx: 5, min_x: 458.0, max_x: 518.0 },
        ];
        // Drag U0 right across ChipG1 midpoint (126): enters g1.
        assert_eq!(chrome_tab_drag_decision(&items, 0, 20.0, 120.0, 24.0), None);
        assert_eq!(
            chrome_tab_drag_decision(&items, 0, 27.0, 127.0, 24.0),
            Some((0, Some("g1".to_string())))
        );

        // Drag G1_t1 left across ChipG1 midpoint (126): exits g1 to left of chip.
        assert_eq!(chrome_tab_drag_decision(&items, 1, 130.0, 230.0, 24.0), None);
        assert_eq!(chrome_tab_drag_decision(&items, 1, 125.0, 225.0, 24.0), Some((1, None)));

        // Drag G1_t2 right past hysteresis (246 + 24 = 270): exits g1 in-place without jitter.
        assert_eq!(chrome_tab_drag_decision(&items, 2, 265.0, 365.0, 24.0), None);
        assert_eq!(chrome_tab_drag_decision(&items, 2, 270.0, 370.0, 24.0), Some((2, None)));

        // Drag U3 left into G1_t2 with hysteresis (346 - 24 = 322): enters g1 at right edge.
        assert_eq!(chrome_tab_drag_decision(&items, 3, 330.0, 430.0, 24.0), None);
        assert_eq!(
            chrome_tab_drag_decision(&items, 3, 322.0, 422.0, 24.0),
            Some((3, Some("g1".to_string())))
        );

        // Drag U3 right across CollapsedG2 midpoint (488): skips entire collapsed group intact (to idx 5, ungrouped).
        assert_eq!(chrome_tab_drag_decision(&items, 3, 385.0, 485.0, 24.0), None);
        assert_eq!(chrome_tab_drag_decision(&items, 3, 389.0, 489.0, 24.0), Some((5, None)));
    }
}
