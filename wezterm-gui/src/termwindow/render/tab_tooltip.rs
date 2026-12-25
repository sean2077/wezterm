//! Floating in-window hover tooltip for tabs (especially compact Pinned /
//! Shelved tabs and truncated Normal tabs).
//!
//! Painted at `TOOLTIP_ZINDEX` (80) above pane contents and tab bar decorations
//! (20..25), below modal overlays (100). Content is customizable from Lua via
//! the synchronous `format-tab-tooltip(tab, tabs, panes, config)` event.

use crate::tabbar::parse_status_text;
use crate::termwindow::box_model::*;
use crate::termwindow::render::fancy_tab_bar::{
    collect_fancy_group_chips, collect_fancy_tab_slots,
};
use crate::termwindow::{TermWindow, TermWindowNotif};
use crate::utilsprites::RenderMetrics;
use config::{Dimension, DimensionContext, TabBarColors};
use mlua::{FromLua, IntoLua};
use mux::tab::TabId;
use std::time::{Duration, Instant};
use termwiz::color::ColorSpec;
use termwiz_funcs::{format_as_escapes, FormatItem};
use wezterm_term::{CellAttributes, Line};
use window::color::SrgbaTuple;
use window::WindowOps;

const TOOLTIP_ZINDEX: i8 = 80;
const TOOLTIP_DELAY: Duration = Duration::from_millis(280);
const TOOLTIP_MAX_LINES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TooltipTarget {
    Tab(usize),
    Group(usize),
}

#[derive(Debug, Default)]
pub struct TabTooltipState {
    pub hovered_target: Option<TooltipTarget>,
    pub hover_since: Option<Instant>,
    pub generation: u64,
    pub visible: bool,
    pub tab_id: Option<TabId>,
    pub lines: Vec<Line>,
    pub anchor_min_x: f32,
    pub anchor_max_x: f32,
}

/// Split a `Vec<FormatItem>` on embedded `\n` newlines into per-line item lists,
/// carrying forward the active foreground/background/attribute state across lines.
fn split_format_items_lines(items: Vec<FormatItem>) -> Vec<Vec<FormatItem>> {
    let mut lines: Vec<Vec<FormatItem>> = Vec::new();
    let mut cur: Vec<FormatItem> = Vec::new();
    let mut cur_fg: Option<FormatItem> = None;
    let mut cur_bg: Option<FormatItem> = None;

    for item in items {
        match item {
            FormatItem::Foreground(ref col) => {
                cur_fg = Some(FormatItem::Foreground(col.clone()));
                cur.push(item);
            }
            FormatItem::Background(ref col) => {
                cur_bg = Some(FormatItem::Background(col.clone()));
                cur.push(item);
            }
            FormatItem::ResetAttributes => {
                cur_fg = None;
                cur_bg = None;
                cur.push(item);
            }
            FormatItem::Text(text) if text.contains('\n') => {
                let mut first = true;
                for segment in text.split('\n') {
                    if !first {
                        lines.push(std::mem::take(&mut cur));
                        if lines.len() >= TOOLTIP_MAX_LINES {
                            return lines;
                        }
                        if let Some(ref fg) = cur_fg {
                            cur.push(fg.clone());
                        }
                        if let Some(ref bg) = cur_bg {
                            cur.push(bg.clone());
                        }
                    }
                    first = false;
                    let clean = segment.trim_end_matches('\r');
                    if !clean.is_empty() {
                        cur.push(FormatItem::Text(clean.to_string()));
                    }
                }
            }
            FormatItem::Text(text) => {
                let clean = text.replace('\r', "");
                if !clean.is_empty() {
                    cur.push(FormatItem::Text(clean));
                }
            }
            other => cur.push(other),
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines.truncate(TOOLTIP_MAX_LINES);
    lines
}

/// Compute clamped `(x, y)` origin for a tooltip box anchored to a tab span.
fn tooltip_position(
    anchor_min_x: f32,
    anchor_max_x: f32,
    tip_width: f32,
    tip_height: f32,
    client_left: f32,
    client_width: f32,
    window_top: f32,
    window_bottom: f32,
    tab_bar_y: f32,
    tab_bar_height: f32,
    tab_bar_at_bottom: bool,
    scale: f32,
) -> (f32, f32) {
    let margin = (8. * scale).round();
    let gap = (6. * scale).round();
    let center_x = (anchor_min_x + anchor_max_x) * 0.5;
    let min_x = client_left + margin;
    let max_x = (client_left + client_width - tip_width - margin).max(min_x);
    let x = (center_x - tip_width * 0.5).clamp(min_x, max_x).round();

    let y = if tab_bar_at_bottom {
        (tab_bar_y - tip_height - gap).max(window_top + margin)
    } else {
        let max_y = (window_bottom - tip_height - margin).max(window_top + margin);
        (tab_bar_y + tab_bar_height + gap).min(max_y)
    }
    .round();

    (x, y)
}

impl TermWindow {
    pub(crate) fn dismiss_tab_tooltip(&mut self) {
        let was_visible = self.tab_tooltip.visible;
        self.tab_tooltip.generation = self.tab_tooltip.generation.wrapping_add(1);
        self.tab_tooltip.hovered_target = None;
        self.tab_tooltip.hover_since = None;
        self.tab_tooltip.visible = false;
        self.tab_tooltip.tab_id = None;
        self.tab_tooltip.lines.clear();
        if was_visible {
            if let Some(window) = self.window.as_ref() {
                window.invalidate();
            }
        }
    }

    pub(crate) fn hover_tab_for_tooltip(&mut self, tab_idx: usize) {
        self.hover_target_for_tooltip(TooltipTarget::Tab(tab_idx));
    }

    pub(crate) fn hover_group_for_tooltip(&mut self, group_idx: usize) {
        self.hover_target_for_tooltip(TooltipTarget::Group(group_idx));
    }

    fn hover_target_for_tooltip(&mut self, target: TooltipTarget) {
        if self.is_tab_drag_active() || self.get_modal().is_some() || !self.show_tab_bar {
            self.dismiss_tab_tooltip();
            return;
        }
        if self.tab_tooltip.hovered_target == Some(target) {
            return;
        }
        self.tab_tooltip.generation = self.tab_tooltip.generation.wrapping_add(1);
        let gen = self.tab_tooltip.generation;
        self.tab_tooltip.hovered_target = Some(target);
        self.tab_tooltip.hover_since = Some(Instant::now());

        // Classic browser polish: sliding horizontally across tabs/groups while
        // the tooltip is already open switches immediately (0ms).
        if self.tab_tooltip.visible {
            if self.populate_tooltip_for_target(target) {
                if let Some(window) = self.window.as_ref() {
                    window.invalidate();
                }
            } else {
                self.dismiss_tab_tooltip();
            }
            return;
        }

        if let Some(window) = self.window.clone() {
            promise::spawn::spawn_into_main_thread(async move {
                smol::Timer::after(TOOLTIP_DELAY).await;
                window.notify(TermWindowNotif::Apply(Box::new(move |tw| {
                    tw.check_tab_tooltip_timer(gen);
                })));
            })
            .detach();
        }
    }

    pub(crate) fn check_tab_tooltip_timer(&mut self, gen: u64) {
        if self.tab_tooltip.generation != gen
            || self.is_tab_drag_active()
            || self.get_modal().is_some()
            || !self.show_tab_bar
            || self.focused.is_none()
        {
            return;
        }
        let Some(target) = self.tab_tooltip.hovered_target else {
            return;
        };
        if self.populate_tooltip_for_target(target) {
            self.tab_tooltip.visible = true;
            if let Some(window) = self.window.as_ref() {
                window.invalidate();
            }
        }
    }

    fn populate_tooltip_for_target(&mut self, target: TooltipTarget) -> bool {
        match target {
            TooltipTarget::Tab(tab_idx) => self.populate_tab_tooltip(tab_idx),
            TooltipTarget::Group(group_idx) => self.populate_group_tooltip(group_idx),
        }
    }

    fn group_anchor_span(&self, group_idx: usize) -> Option<(f32, f32)> {
        if self.config.use_fancy_tab_bar {
            let computed = self.fancy_tab_bar.as_ref()?;
            let chip = collect_fancy_group_chips(computed)
                .into_iter()
                .find(|c| c.group_idx == group_idx)?;
            return Some((chip.min_x, chip.max_x));
        }
        let item = self.ui_items.iter().find(|item| {
            matches!(
                item.item_type,
                crate::termwindow::UIItemType::TabBar(crate::tabbar::TabBarItem::TabGroup {
                    group_idx: idx,
                }) if idx == group_idx
            )
        })?;
        Some((item.x as f32, (item.x + item.width) as f32))
    }

    fn populate_group_tooltip(&mut self, group_idx: usize) -> bool {
        let Some((anchor_min_x, anchor_max_x)) = self.group_anchor_span(group_idx) else {
            return false;
        };
        let Some(grp) = self.tab_bar.group(group_idx).cloned() else {
            return false;
        };
        let (tabs, _) = self.get_tab_information();
        let group_tabs: Vec<_> = tabs
            .iter()
            .filter(|t| t.group_id.as_deref() == Some(grp.id.as_str()))
            .cloned()
            .collect();
        if group_tabs.is_empty() {
            return false;
        }
        let panes = self.get_pane_information();
        let default_fg = ColorSpec::TrueColor(SrgbaTuple(0.937, 0.945, 0.961, 1.0));
        let default_attrs = CellAttributes::default()
            .set_foreground(default_fg)
            .clone();
        let group_color_hex = group_tabs
            .first()
            .and_then(|t| t.group_color.clone())
            .unwrap_or_else(|| "#007aff".to_string());

        let lua_lines: Option<Vec<Line>> = match config::run_immediate_with_lua_config(|lua| {
            let Some(lua) = lua else {
                return Ok(None);
            };
            if !config::lua::has_event_handler(&*lua, "format-group-tooltip")? {
                return Ok(None);
            }
            let grp_tbl = lua.create_table()?;
            grp_tbl.set("id", grp.id.clone())?;
            grp_tbl.set("title", grp.title.clone())?;
            grp_tbl.set("color", group_color_hex.clone())?;
            grp_tbl.set("collapsed", grp.collapsed)?;
            grp_tbl.set("tab_count", group_tabs.len())?;
            let lua_group_tabs = lua.create_sequence_from(group_tabs.iter().cloned())?;
            let lua_all_tabs = lua.create_sequence_from(tabs.iter().cloned())?;
            let lua_panes = lua.create_sequence_from(panes.iter().cloned())?;
            let lua_cfg = (*self.config).clone().into_lua(&*lua)?;
            let v = config::lua::emit_sync_callback(
                &*lua,
                (
                    "format-group-tooltip".to_string(),
                    (grp_tbl, lua_group_tabs, lua_all_tabs, lua_panes, lua_cfg),
                ),
            )?;
            match v {
                mlua::Value::Nil => Ok(None),
                mlua::Value::Table(_) => {
                    let items = <Vec<FormatItem>>::from_lua(v, &*lua)?;
                    let per_line = split_format_items_lines(items);
                    let mut parsed = Vec::with_capacity(per_line.len());
                    for line_items in per_line {
                        let esc = format_as_escapes(line_items)?;
                        parsed.push(parse_status_text(&esc, default_attrs.clone()));
                    }
                    Ok(Some(parsed))
                }
                _ => {
                    let s = String::from_lua(v, &*lua)?;
                    let parsed: Vec<Line> = s
                        .lines()
                        .take(TOOLTIP_MAX_LINES)
                        .map(|l| parse_status_text(l, default_attrs.clone()))
                        .collect();
                    Ok(Some(parsed))
                }
            }
        }) {
            Ok(lines) => lines,
            Err(err) => {
                log::warn!("format-group-tooltip: {err:#}");
                None
            }
        };

        let lines = match lua_lines {
            Some(lines) if !lines.is_empty() => lines,
            _ => {
                let mut fallback = Vec::new();
                let name = if grp.title.is_empty() {
                    "● Group".to_string()
                } else {
                    grp.title.clone()
                };
                let state_tag = if grp.collapsed { " [Collapsed]" } else { "" };
                fallback.push(parse_status_text(
                    &format!("{} ({} tabs){}", name, group_tabs.len(), state_tag),
                    default_attrs.clone(),
                ));
                for tab in group_tabs.iter().take(TOOLTIP_MAX_LINES.saturating_sub(1)) {
                    let title = if !tab.tab_title.is_empty() {
                        tab.tab_title.clone()
                    } else if let Some(p) = &tab.active_pane {
                        p.title.clone()
                    } else {
                        "Terminal".to_string()
                    };
                    fallback.push(parse_status_text(
                        &format!("#{} {}", tab.tab_index + 1, title),
                        default_attrs.clone(),
                    ));
                }
                fallback
            }
        };

        self.tab_tooltip.tab_id = None;
        self.tab_tooltip.lines = lines;
        self.tab_tooltip.anchor_min_x = anchor_min_x;
        self.tab_tooltip.anchor_max_x = anchor_max_x;
        true
    }

    fn tab_anchor_span(&self, tab_idx: usize) -> Option<(f32, f32)> {
        if self.config.use_fancy_tab_bar {
            let computed = self.fancy_tab_bar.as_ref()?;
            let slot = collect_fancy_tab_slots(computed)
                .into_iter()
                .find(|s| s.tab_idx == tab_idx)?;
            return Some((slot.min_x, slot.max_x));
        }
        let item = self.ui_items.iter().find(|item| {
            matches!(
                item.item_type,
                crate::termwindow::UIItemType::TabBar(crate::tabbar::TabBarItem::Tab {
                    tab_idx: idx,
                    ..
                }) if idx == tab_idx
            )
        })?;
        Some((item.x as f32, (item.x + item.width) as f32))
    }

    fn populate_tab_tooltip(&mut self, tab_idx: usize) -> bool {
        let Some((anchor_min_x, anchor_max_x)) = self.tab_anchor_span(tab_idx) else {
            return false;
        };
        let (tabs, _) = self.get_tab_information();
        let Some(tab) = tabs.get(tab_idx).cloned() else {
            return false;
        };
        let panes = self.get_pane_information();
        let default_fg = ColorSpec::TrueColor(SrgbaTuple(0.937, 0.945, 0.961, 1.0));
        let default_attrs = CellAttributes::default()
            .set_foreground(default_fg)
            .clone();

        let lua_lines: Option<Vec<Line>> = match config::run_immediate_with_lua_config(|lua| {
            let Some(lua) = lua else {
                return Ok(None);
            };
            if !config::lua::has_event_handler(&*lua, "format-tab-tooltip")? {
                return Ok(None);
            }
            let lua_tabs = lua.create_sequence_from(tabs.iter().cloned())?;
            let lua_panes = lua.create_sequence_from(panes.iter().cloned())?;
            let lua_cfg = (*self.config).clone().into_lua(&*lua)?;
            let v = config::lua::emit_sync_callback(
                &*lua,
                (
                    "format-tab-tooltip".to_string(),
                    (tab.clone(), lua_tabs, lua_panes, lua_cfg),
                ),
            )?;
            match v {
                mlua::Value::Nil => Ok(None),
                mlua::Value::Table(_) => {
                    let items = <Vec<FormatItem>>::from_lua(v, &*lua)?;
                    let per_line = split_format_items_lines(items);
                    let mut parsed = Vec::with_capacity(per_line.len());
                    for line_items in per_line {
                        let esc = format_as_escapes(line_items)?;
                        parsed.push(parse_status_text(&esc, default_attrs.clone()));
                    }
                    Ok(Some(parsed))
                }
                _ => {
                    let s = String::from_lua(v, &*lua)?;
                    let parsed: Vec<Line> = s
                        .lines()
                        .take(TOOLTIP_MAX_LINES)
                        .map(|l| parse_status_text(l, default_attrs.clone()))
                        .collect();
                    Ok(Some(parsed))
                }
            }
        }) {
            Ok(lines) => lines,
            Err(err) => {
                log::warn!("format-tab-tooltip: {err:#}");
                None
            }
        };

        let lines = match lua_lines {
            Some(lines) if !lines.is_empty() => lines,
            _ => {
                // Sensible default tooltip when no Lua handler is registered.
                let mut fallback = Vec::new();
                let header = if !tab.tab_title.is_empty() {
                    format!("#{} {}", tab.tab_index + 1, tab.tab_title)
                } else if let Some(pane) = &tab.active_pane {
                    format!("#{} {}", tab.tab_index + 1, pane.title)
                } else {
                    format!("#{}", tab.tab_index + 1)
                };
                fallback.push(parse_status_text(&header, default_attrs.clone()));
                if let Some(pane) = &tab.active_pane {
                    if let Some(mux_pane) = mux::Mux::get().get_pane(pane.pane_id) {
                        if let Some(cwd) = mux_pane
                            .get_current_working_dir(mux::pane::CachePolicy::AllowStale)
                        {
                            fallback.push(parse_status_text(&cwd.to_string(), default_attrs.clone()));
                        }
                    }
                }
                fallback
            }
        };

        self.tab_tooltip.tab_id = Some(tab.tab_id);
        self.tab_tooltip.lines = lines;
        self.tab_tooltip.anchor_min_x = anchor_min_x;
        self.tab_tooltip.anchor_max_x = anchor_max_x;
        true
    }

    pub fn paint_tab_tooltip(&mut self) -> anyhow::Result<()> {
        if !self.tab_tooltip.visible
            || self.tab_tooltip.lines.is_empty()
            || self.is_tab_drag_active()
            || self.get_modal().is_some()
            || !self.show_tab_bar
        {
            return Ok(());
        }
        let palette = self.palette().clone();
        let Some(gl_state) = self.render_state.as_ref() else {
            return Ok(());
        };
        let font = self.fonts.title_font()?;
        let metrics = RenderMetrics::with_font_metrics(&font.metrics());
        let border = self.get_os_border();
        let client_left = border.left.get() as f32;
        let client_width = (self.dimensions.pixel_width as f32
            - (border.left + border.right).get() as f32)
            .max(1.);
        let scale = (self.dimensions.dpi as f32 / 96.).max(1.);
        let max_tip_width = (client_width - (16. * scale).round())
            .min((560. * scale).round())
            .max(120.);

        let tab_bar_colors = self
            .config
            .colors
            .as_ref()
            .and_then(|c| c.tab_bar.as_ref())
            .cloned()
            .unwrap_or_else(TabBarColors::default);
        let card_bg = SrgbaTuple(0.094, 0.094, 0.145, 0.97).to_linear();
        let card_border = tab_bar_colors.inactive_tab_edge().to_linear();
        let card_fg = SrgbaTuple(0.937, 0.945, 0.961, 1.0).to_linear();
        let card_colors = ElementColors {
            border: BorderColor::new(card_border),
            bg: card_bg.into(),
            text: card_fg.into(),
        };
        let line_colors = ElementColors {
            border: BorderColor::default(),
            bg: InheritableColor::Inherited,
            text: card_fg.into(),
        };

        let pad_h = (10. * scale).round();
        let pad_v = (6. * scale).round();
        let border_px = scale.round().max(1.);
        let inner_max_w = (max_tip_width - 2. * (pad_h + border_px)).max(60.);

        let mut line_elems = Vec::with_capacity(self.tab_tooltip.lines.len());
        for (idx, line) in self.tab_tooltip.lines.iter().enumerate() {
            let mut el = Element::with_line(&font, line, &palette)
                .display(DisplayType::Block)
                .colors(line_colors.clone());
            el.max_width = Some(Dimension::Pixels(inner_max_w));
            if idx > 0 {
                el.padding.top = Dimension::Pixels((2. * scale).round());
            }
            line_elems.push(el);
        }

        let card = Element::new(&font, ElementContent::Children(line_elems))
            .display(DisplayType::Block)
            .colors(card_colors)
            .border(BoxDimension::new(Dimension::Pixels(border_px)))
            .padding(BoxDimension {
                left: Dimension::Pixels(pad_h),
                right: Dimension::Pixels(pad_h),
                top: Dimension::Pixels(pad_v),
                bottom: Dimension::Pixels(pad_v),
            })
            .max_width(Some(Dimension::Pixels(max_tip_width)));

        let mut computed = self.compute_element(
            &LayoutContext {
                height: DimensionContext {
                    dpi: self.dimensions.dpi as f32,
                    pixel_max: self.dimensions.pixel_height as f32,
                    pixel_cell: metrics.cell_size.height as f32,
                },
                width: DimensionContext {
                    dpi: self.dimensions.dpi as f32,
                    pixel_max: max_tip_width,
                    pixel_cell: metrics.cell_size.width as f32,
                },
                bounds: euclid::rect(0., 0., max_tip_width, self.dimensions.pixel_height as f32),
                metrics: &metrics,
                gl_state,
                zindex: TOOLTIP_ZINDEX,
            },
            &card,
        )?;

        let tab_bar_height = self.tab_bar_pixel_height().unwrap_or(0.);
        let tab_bar_y = if self.config.tab_bar_at_bottom {
            (self.dimensions.pixel_height as f32 - tab_bar_height - border.bottom.get() as f32)
                .max(0.)
        } else {
            border.top.get() as f32
        };

        let (x, y) = tooltip_position(
            self.tab_tooltip.anchor_min_x,
            self.tab_tooltip.anchor_max_x,
            computed.bounds.width(),
            computed.bounds.height(),
            client_left,
            client_width,
            border.top.get() as f32,
            self.dimensions.pixel_height as f32 - border.bottom.get() as f32,
            tab_bar_y,
            tab_bar_height,
            self.config.tab_bar_at_bottom,
            scale,
        );
        computed.translate(euclid::vec2(x, y));
        self.render_element(&computed, gl_state, None)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termwiz_funcs::FormatColor;

    #[test]
    fn split_format_items_preserves_colors_across_newlines() {
        let lines = split_format_items_lines(vec![
            FormatItem::Foreground(FormatColor::Color("#89b4fa".into())),
            FormatItem::Text("line1\nline2".into()),
            FormatItem::ResetAttributes,
            FormatItem::Text("\nline3".into()),
        ]);
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            vec![
                FormatItem::Foreground(FormatColor::Color("#89b4fa".into())),
                FormatItem::Text("line1".into()),
            ]
        );
        assert_eq!(
            lines[1],
            vec![
                FormatItem::Foreground(FormatColor::Color("#89b4fa".into())),
                FormatItem::Text("line2".into()),
                FormatItem::ResetAttributes,
            ]
        );
        assert_eq!(lines[2], vec![FormatItem::Text("line3".into())]);
    }

    #[test]
    fn tooltip_position_clamps_left_right_and_anchors_above_bottom_bar() {
        // Leftmost pinned tab: clamps to left margin instead of going negative.
        let (x, y) = tooltip_position(0., 70., 300., 80., 0., 1200., 0., 800., 764., 36., true, 1.);
        assert_eq!(x, 8.);
        assert_eq!(y, 764. - 80. - 6.);

        // Rightmost shelved tab: clamps to right margin.
        let (x2, _) =
            tooltip_position(1120., 1190., 300., 80., 0., 1200., 0., 800., 764., 36., true, 1.);
        assert_eq!(x2, 1200. - 300. - 8.);

        // Top tab bar anchors below the bar.
        let (_, y_top) =
            tooltip_position(200., 300., 240., 70., 0., 1200., 0., 800., 0., 36., false, 1.);
        assert_eq!(y_top, 36. + 6.);
    }
}
