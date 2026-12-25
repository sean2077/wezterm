use crate::termwindow::render::window_buttons::traffic_light_width;
use crate::termwindow::{PaneInformation, TabInformation, UIItem, UIItemType};
use crate::utilsprites::RenderMetrics;
use config::{ConfigHandle, DimensionContext, TabBarColors};
use finl_unicode::grapheme_clusters::Graphemes;
use mlua::{FromLua, IntoLua};
use mux::tab::TabZone;
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use termwiz::cell::{unicode_column_width, Cell, CellAttributes};
use termwiz::color::{AnsiColor, ColorSpec, SrgbaTuple};
use termwiz::escape::csi::Sgr;
use termwiz::escape::parser::Parser;
use termwiz::escape::{Action, ControlCode, CSI};
use termwiz::surface::SEQ_ZERO;
use termwiz_funcs::{format_as_escapes, FormatColor, FormatItem};
use wezterm_term::{Line, Progress};
use window::{IntegratedTitleButton, IntegratedTitleButtonAlignment, IntegratedTitleButtonStyle};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentBadgeState {
    #[default]
    None = 0,
    Done = 1,
    Error = 2,
    Running = 3,
    Waiting = 4,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TabGroupEntry {
    pub id: String,
    pub title: String,
    pub color: SrgbaTuple,
    pub collapsed: bool,
    pub tab_indices: Vec<usize>,
    pub first_tab_idx: usize,
    pub last_tab_idx: usize,
    pub agent_waiting: bool,
    pub agent_state: AgentBadgeState,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TabBarZoneLayout {
    pub pinned_gap_px: f32,
    pub shelved_gap_px: f32,
    pub shelved_spacer_px: f32,
    pub pinned_divider_x: Option<f32>,
    pub shelved_divider_x: Option<f32>,
    pub group_gap_px: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TabBarState {
    line: Line,
    items: Vec<TabEntry>,
    groups: Vec<TabGroupEntry>,
    zone_layout: TabBarZoneLayout,
    /// When a tab shows the built-in indeterminate progress spinner, the instant
    /// at which the tab bar should be rebuilt to advance to the next frame;
    /// None when no spinner is visible.
    next_progress_frame_due: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabBarItem {
    None,
    LeftStatus,
    RightStatus,
    Tab { tab_idx: usize, active: bool },
    TabGroup { group_idx: usize },
    NewTabButton,
    WindowButton(IntegratedTitleButton),
}

#[derive(Clone, Debug, PartialEq)]
pub struct TabEntry {
    pub item: TabBarItem,
    pub title: Line,
    pub right_title: Option<Line>,
    /// Drives the full waiting-border ring in the fancy tab bar.
    pub agent_waiting: bool,
    /// The tab's accent color, declared by format-tab-title with U+001D.
    /// Colors the separator and door when this tab is active.
    pub accent: Option<SrgbaTuple>,
    /// Logical tab bar zone (Pinned / Normal / Shelved).
    pub zone: TabZone,
    /// Index into `TabBarState::groups` when this entry is a group chip or
    /// belongs to a tab group.
    pub group_idx: Option<usize>,
    /// Group accent color (for group chips and grouped tabs).
    pub group_color: Option<SrgbaTuple>,
    /// Pre-computed fancy tab width in pixels (compact for Pinned/Shelved/Chips,
    /// uniform share of remaining space for visible Normal tabs).
    pub allocated_width_px: Option<f32>,
    x: usize,
    width: usize,
}

#[derive(Clone, Debug)]
struct TitleText {
    items: Vec<FormatItem>,
    len: usize,
    /// True when the built-in title path rendered an indeterminate spinner
    /// frame. A custom format-tab-title callback always leaves this false.
    has_indeterminate: bool,
    /// Text after a U+001F marker in the callback result. The tab bar renders
    /// this as a right-floated element so it stays on the right edge even with
    /// a proportional title font.
    right: Option<Line>,
    /// Fixed left block (index + badge) marked by U+001E.
    left: Option<Line>,
    /// Foreground color in effect at the first U+001D marker.
    accent: Option<SrgbaTuple>,
}

const RIGHT_MARKER: char = '\u{1f}';
const TITLE_MARKER: char = '\u{1e}';
const ACCENT_MARKER: char = '\u{1d}';

/// Strip U+001D markers from a format-tab-title result. The foreground color
/// in effect at the first marker (`{Foreground={Color=...}}, {Text='\x1d'}`)
/// is the tab's accent; only explicit RGB colors count.
fn take_accent(items: Vec<FormatItem>) -> (Vec<FormatItem>, Option<SrgbaTuple>) {
    let mut fg: Option<FormatColor> = None;
    let mut accent = None;
    let mut seen = false;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            FormatItem::Foreground(color) => {
                fg = Some(color.clone());
                out.push(FormatItem::Foreground(color));
            }
            FormatItem::ResetAttributes => {
                fg = None;
                out.push(FormatItem::ResetAttributes);
            }
            FormatItem::Text(text) if text.contains(ACCENT_MARKER) => {
                if !seen {
                    seen = true;
                    accent = match &fg {
                        Some(FormatColor::Color(s)) => s.parse::<SrgbaTuple>().ok(),
                        _ => None,
                    };
                }
                let rest: String = text.chars().filter(|&c| c != ACCENT_MARKER).collect();
                if !rest.is_empty() {
                    out.push(FormatItem::Text(rest));
                }
            }
            other => out.push(other),
        }
    }
    (out, accent)
}

/// Split a FormatItem list at the first occurrence of `marker`, returning the
/// items before it, the items after it, and whether the marker was present.
fn split_marker(items: Vec<FormatItem>, marker: char) -> (Vec<FormatItem>, Vec<FormatItem>, bool) {
    for (idx, item) in items.iter().enumerate() {
        if let FormatItem::Text(s) = item {
            if let Some(pos) = s.find(marker) {
                let mut left: Vec<FormatItem> = items[..idx].to_vec();
                let left_text = s[..pos].to_string();
                if !left_text.is_empty() {
                    left.push(FormatItem::Text(left_text));
                }
                let mut right: Vec<FormatItem> = Vec::new();
                let right_text = s[pos + marker.len_utf8()..].to_string();
                if !right_text.is_empty() {
                    right.push(FormatItem::Text(right_text));
                }
                right.extend(items[idx + 1..].iter().cloned());
                return (left, right, true);
            }
        }
    }
    (items, vec![], false)
}

struct TabTitleCallback<'lua> {
    lua: &'lua mlua::Lua,
    tabs: Vec<mlua::AnyUserData<'lua>>,
    panes: Vec<mlua::AnyUserData<'lua>>,
    config: mlua::Value<'lua>,
}

impl<'lua> TabTitleCallback<'lua> {
    fn new(
        lua: &'lua mlua::Lua,
        tabs: &[TabInformation],
        panes: &[PaneInformation],
        config: &ConfigHandle,
    ) -> mlua::Result<Option<Self>> {
        if !config::lua::has_event_handler(lua, "format-tab-title")? {
            return Ok(None);
        }
        Ok(Some(Self {
            lua,
            tabs: tabs
                .iter()
                .map(|tab| lua.create_userdata(tab.clone()))
                .collect::<mlua::Result<_>>()?,
            panes: panes
                .iter()
                .map(|pane| lua.create_userdata(pane.clone()))
                .collect::<mlua::Result<_>>()?,
            config: (**config).clone().into_lua(lua)?,
        }))
    }

    fn call(
        &self,
        tab: &TabInformation,
        hover: bool,
        tab_max_width: usize,
    ) -> anyhow::Result<Option<TitleText>> {
        let lua = self.lua;
        // The arrays and config are mutable Lua tables. Give each invocation
        // fresh tables while sharing the read-only tab and pane userdata.
        let tabs = lua.create_sequence_from(self.tabs.iter().cloned())?;
        let panes = lua.create_sequence_from(self.panes.iter().cloned())?;
        let config = clone_lua_snapshot(lua, &self.config)?;
        let v = config::lua::emit_sync_callback(
            lua,
            (
                "format-tab-title".to_owned(),
                (tab.clone(), tabs, panes, config, hover, tab_max_width),
            ),
        )?;
        match &v {
            mlua::Value::Nil => Ok(None),
            mlua::Value::Table(_) => {
                let items = <Vec<FormatItem>>::from_lua(v, lua)?;
                let (items, accent) = take_accent(items);
                // Parse both sides in one pass so the floating suffix keeps
                // the foreground, background and attributes at U+001F.
                let esc = format_as_escapes(items.clone())?;
                let (line, right) = parse_status_text_impl(
                    &esc,
                    CellAttributes::default(),
                    Some(ControlCode::UnitSeparator),
                );
                let (left_items, _, _) = split_marker(items, RIGHT_MARKER);
                // U+001E separates the fixed left block (index + badge)
                // from the title. The tab bar measures the left block and
                // passes the rest of the share to the title as its budget.
                let (left_items, title_items, has_title_marker) =
                    split_marker(left_items, TITLE_MARKER);
                let left = if has_title_marker {
                    let esc = format_as_escapes(left_items.clone())?;
                    Some(parse_status_text(&esc, CellAttributes::default()))
                } else {
                    None
                };
                let mut all_items = left_items;
                all_items.extend(title_items);

                Ok(Some(TitleText {
                    items: all_items,
                    len: line.len(),
                    has_indeterminate: false,
                    right,
                    left,
                    accent,
                }))
            }
            _ => {
                let s = String::from_lua(v, lua)?;
                let (line, right) = parse_status_text_impl(
                    &s,
                    CellAttributes::default(),
                    Some(ControlCode::UnitSeparator),
                );
                let left = match s.find(RIGHT_MARKER) {
                    Some(pos) => s[..pos].to_string(),
                    None => s,
                };
                Ok(Some(TitleText {
                    len: line.len(),
                    items: vec![FormatItem::Text(left)],
                    has_indeterminate: false,
                    right,
                    left: None,
                    accent: None,
                }))
            }
        }
    }
}

fn clone_lua_snapshot<'lua>(
    lua: &'lua mlua::Lua,
    value: &mlua::Value<'lua>,
) -> mlua::Result<mlua::Value<'lua>> {
    if let mlua::Value::Table(table) = value {
        let copy = lua.create_table_with_capacity(table.raw_len(), 0)?;
        for pair in table.clone().pairs::<mlua::Value, mlua::Value>() {
            let (key, value) = pair?;
            copy.raw_set(
                clone_lua_snapshot(lua, &key)?,
                clone_lua_snapshot(lua, &value)?,
            )?;
        }
        Ok(mlua::Value::Table(copy))
    } else {
        Ok(value.clone())
    }
}

/// pct is a percentage in the range 0-100.
/// We want to map it to one of the nerdfonts:
///
/// * `md-checkbox_blank_circle_outline` (0xf0130) for an empty circle
/// * `md_circle_slice_1..=7` (0xf0a9e ..= 0xf0aa4) for a partly filled
///   circle
/// * `md_circle_slice_8` (0xf0aa5) for a filled circle
///
/// We use an empty circle for values close to 0%, a filled circle for values
/// close to 100%, and a partly filled circle for the rest (roughly evenly
/// distributed).
fn pct_to_glyph(pct: u8) -> char {
    match pct {
        0..=5 => '\u{f0130}',    // empty circle
        6..=18 => '\u{f0a9e}',   // centered at 12 (slightly smaller than 12.5)
        19..=31 => '\u{f0a9f}',  // centered at 25
        32..=43 => '\u{f0aa0}',  // centered at 37.5
        44..=56 => '\u{f0aa1}',  // half-filled circle, centered at 50
        57..=68 => '\u{f0aa2}',  // centered at 62.5
        69..=81 => '\u{f0aa3}',  // centered at 75
        82..=94 => '\u{f0aa4}',  // centered at 88 (slightly larger than 87.5)
        95..=100 => '\u{f0aa5}', // filled circle
        // Any other value is mapped to a filled circle.
        _ => '\u{f0aa5}',
    }
}

/// How long each indeterminate progress spinner frame is shown before the next
/// is due.
const INDETERMINATE_SPINNER_INTERVAL: Duration = Duration::from_millis(100);

/// Reference instant for the indeterminate spinner. The displayed frame and its
/// next-due time are both derived from the elapsed time since this instant, so
/// they stay in step no matter when a repaint happens to rebuild the tab bar.
static SPINNER_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Renders `value` as a braille cell whose lit dots count up in the cell's
/// reading order, down the left column then down the right column. Stepping
/// `value` through 0..=255 reproduces the `dots8Bit` animation of
/// https://github.com/sindresorhus/cli-spinners without a lookup table.
fn braille_counter(value: u8) -> char {
    // Unicode braille dot bit values in reading order: dots 1, 2, 3, 7 fill the
    // left column and dots 4, 5, 6, 8 the right column.
    const DOTS: [u32; 8] = [0x01, 0x02, 0x04, 0x40, 0x08, 0x10, 0x20, 0x80];
    let mut pattern = 0u32;
    for (bit, dot) in DOTS.iter().enumerate() {
        if value & (1 << bit) != 0 {
            pattern |= dot;
        }
    }
    char::from_u32(0x2800 + pattern).expect("braille pattern is a valid codepoint")
}

/// Returns the spinner glyph to show for the current moment, advancing one
/// frame per INDETERMINATE_SPINNER_INTERVAL. `seed` offsets the starting frame
/// so that tabs busy at the same time do not animate in lock step.
fn indeterminate_spinner_glyph(seed: u64) -> char {
    let elapsed = SPINNER_EPOCH.elapsed().as_millis() as u64;
    let interval = INDETERMINATE_SPINNER_INTERVAL.as_millis() as u64;
    // braille_counter wraps at 256, matching the animation's frame count.
    braille_counter((elapsed / interval + seed) as u8)
}

/// Returns the instant at which the spinner next advances a frame, snapped to
/// the frame grid measured from SPINNER_EPOCH. Because the result falls on a
/// grid boundary rather than a fixed offset from now, repeated rebuilds within
/// one frame all return the same instant and the animation advances steadily
/// even when unrelated repaints rebuild the tab bar in between.
fn next_spinner_frame_due() -> Instant {
    let interval = INDETERMINATE_SPINNER_INTERVAL.as_nanos();
    let elapsed = SPINNER_EPOCH.elapsed().as_nanos();
    let next_frame = elapsed / interval + 1;
    *SPINNER_EPOCH + Duration::from_nanos((next_frame * interval) as u64)
}

/// Scrambles a tab id into a spinner phase offset. Tab ids are usually handed
/// out sequentially, which would leave adjacent tabs only one frame apart; the
/// splitmix64 finalizer avalanches the low bits so their spinners spread across
/// the animation instead.
fn spinner_phase(tab_id: usize) -> u64 {
    let mut z = tab_id as u64;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}

fn compute_tab_title(
    tab: &TabInformation,
    config: &ConfigHandle,
    callback: Option<&TabTitleCallback>,
    hover: bool,
    tab_max_width: usize,
) -> TitleText {
    let title = callback.and_then(|callback| match callback.call(tab, hover, tab_max_width) {
        Ok(title) => title,
        Err(err) => {
            log::warn!("format-tab-title: {err:#}");
            None
        }
    });

    match title {
        Some(title) => title,
        None => {
            let mut items = vec![];
            let mut len = 0;
            let mut has_indeterminate = false;

            if let Some(pane) = &tab.active_pane {
                let mut title = if tab.tab_title.is_empty() {
                    pane.title.clone()
                } else {
                    tab.tab_title.clone()
                };

                let classic_spacing = if config.use_fancy_tab_bar { "" } else { " " };
                if config.show_tab_index_in_tab_bar {
                    let index = format!(
                        "{classic_spacing}{}: ",
                        tab.tab_index
                            + if config.tab_and_split_indices_are_zero_based {
                                0
                            } else {
                                1
                            }
                    );
                    len += unicode_column_width(&index, None);
                    items.push(FormatItem::Text(index));

                    title = format!("{}{classic_spacing}", title);
                }

                match pane.progress {
                    Progress::None => {}
                    Progress::Percentage(pct) | Progress::Error(pct) => {
                        let graphic = format!("{} ", pct_to_glyph(pct));
                        len += unicode_column_width(&graphic, None);
                        let color = if matches!(pane.progress, Progress::Percentage(_)) {
                            FormatItem::Foreground(FormatColor::AnsiColor(AnsiColor::Green))
                        } else {
                            FormatItem::Foreground(FormatColor::AnsiColor(AnsiColor::Red))
                        };
                        items.push(color);
                        items.push(FormatItem::Text(graphic));
                        items.push(FormatItem::Foreground(FormatColor::Default));
                    }
                    Progress::Indeterminate => {
                        has_indeterminate = true;
                        let graphic = format!(
                            "{} ",
                            indeterminate_spinner_glyph(spinner_phase(tab.tab_id))
                        );
                        len += unicode_column_width(&graphic, None);
                        items.push(FormatItem::Foreground(FormatColor::AnsiColor(
                            AnsiColor::Green,
                        )));
                        items.push(FormatItem::Text(graphic));
                        items.push(FormatItem::Foreground(FormatColor::Default));
                    }
                }

                // We have a preferred soft minimum on tab width to make it
                // easier to click on tab titles, but we'll still go below
                // this if there are too many tabs to fit the window at
                // this width.
                if !config.use_fancy_tab_bar {
                    while len + unicode_column_width(&title, None) < 5 {
                        title.push(' ');
                    }
                }

                len += unicode_column_width(&title, None);
                items.push(FormatItem::Text(title));
            } else {
                let title = " no pane ".to_string();
                len += unicode_column_width(&title, None);
                items.push(FormatItem::Text(title));
            };

            TitleText {
                len,
                items,
                has_indeterminate,
                right: None,
                left: None,
                accent: None,
            }
        }
    }
}

fn is_tab_hover(mouse_x: Option<usize>, x: usize, tab_title_len: usize) -> bool {
    return mouse_x
        .map(|mouse_x| mouse_x >= x && mouse_x < x + tab_title_len)
        .unwrap_or(false);
}

/// Width of the integrated window buttons drawn inside the tab bar, in
/// pixels.  These are real elements, not characters, so they cannot be
/// estimated in cells: a Windows glyph button is about four cells wide at
/// 96 DPI and scales with the DPI.
fn window_buttons_width_for_platform(
    config: &config::Config,
    metrics: &RenderMetrics,
    dpi: f32,
    is_macos: bool,
) -> f32 {
    let count = config.integrated_title_buttons.len() as f32;
    if count == 0. {
        return 0.;
    }
    match config.integrated_title_button_style {
        IntegratedTitleButtonStyle::MacOsNative => {
            if is_macos {
                // Drawn in the native titlebar frame, outside the bar.
                0.
            } else {
                count * traffic_light_width(metrics)
            }
        }
        IntegratedTitleButtonStyle::Windows => {
            // Matches window_buttons::windows::window_button_element:
            // 10pt glyph, 17pt/18pt left padding, 18pt right padding, all
            // scaled by 72/96 and then converted at the window DPI.
            let scale = 72.0 / 96.0;
            let px = |pt: f32| (pt * scale * dpi / 72.0).floor();
            let glyph = px(10.);
            let right = px(18.);
            config
                .integrated_title_buttons
                .iter()
                .map(|button| match button {
                    IntegratedTitleButton::Hide => glyph + px(17.) + right,
                    _ => glyph + px(18.) + right,
                })
                .sum()
        }
        IntegratedTitleButtonStyle::Gnome => {
            // 8px glyph + 7px padding + 1px border + 7px margin on each side.
            count * 38.
        }
    }
}

/// Pixel allocations shared by the Lua title budget and the fancy bar layout.
pub(crate) struct FancyTabMetrics {
    tab_pixels: usize,
    tab_count: usize,
    pub cell_px: f32,
    pub border_px: f32,
    close_px: f32,
    pub left_px: f32,
    pub left_status_px: f32,
    pub right_status_px: f32,
    pub left_padding: f32,
    pub native_button_margin: f32,
    pub show_new_tab: bool,
    pub new_tab_px: f32,
}

impl FancyTabMetrics {
    pub fn tab_width(&self, index: usize) -> f32 {
        if self.tab_count == 0 {
            return 0.;
        }
        let base = self.tab_pixels / self.tab_count;
        let extra = usize::from(index < self.tab_pixels % self.tab_count);
        (base + extra) as f32
    }

    pub fn tab_start(&self, index: usize) -> f32 {
        if self.tab_count == 0 {
            return self.left_px;
        }
        let base = self.tab_pixels / self.tab_count;
        let extra_before = index.min(self.tab_pixels % self.tab_count);
        self.left_px + (base * index + extra_before) as f32
    }

    pub fn chrome(&self, tab_width: f32) -> (f32, f32) {
        let border = self.border_px.min((tab_width * 0.5).floor());
        let padding = (self.cell_px * 0.5)
            .floor()
            .min(((tab_width - 2. * border) * 0.5).floor());
        (border, padding)
    }

    pub fn content_width(&self, tab_width: f32) -> f32 {
        let (border, padding) = self.chrome(tab_width);
        tab_width - 2. * (border + padding)
    }

    pub fn close_width(&self, content_width: f32) -> f32 {
        if content_width >= self.close_px {
            self.close_px
        } else {
            0.
        }
    }

    fn title_columns(&self, index: usize, suffix_px: f32) -> usize {
        let content = self.content_width(self.tab_width(index));
        ((content - self.close_width(content) - suffix_px).max(0.) / self.cell_px).floor() as usize
    }

    fn title_columns_for_width(&self, tab_width: f32, compact: bool, suffix_px: f32) -> usize {
        let content = self.content_width(tab_width);
        let close = if compact {
            0.
        } else {
            self.close_width(content)
        };
        ((content - close - suffix_px).max(0.) / self.cell_px).floor() as usize
    }
}

/// High-contrast foreground text color for a group header pill background.
pub(crate) fn group_chip_contrast_fg(bg: SrgbaTuple) -> SrgbaTuple {
    let lum = 0.2126 * bg.0 + 0.7152 * bg.1 + 0.0722 * bg.2;
    if lum > 0.34 {
        // Catppuccin Mocha crust (#11111b)
        SrgbaTuple(0.067, 0.067, 0.106, 1.0)
    } else {
        // Bright text (#eff1f5)
        SrgbaTuple(0.937, 0.945, 0.961, 1.0)
    }
}

fn truncate_columns(text: &str, max_cols: usize) -> String {
    if unicode_column_width(text, None) <= max_cols {
        return text.to_string();
    }
    if max_cols <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let budget = max_cols.saturating_sub(2).max(1);
    for g in Graphemes::new(text) {
        let w = unicode_column_width(g, None);
        if used + w > budget {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out.push('…');
    out
}

/// Format the display label inside a Chrome-style group header chip.
/// - Expanded: group title (or compact `●` for unnamed groups)
/// - Collapsed: optional aggregate agent badge + `title (N)` / `● (N)`
pub(crate) fn format_group_chip_label(
    title: &str,
    count: usize,
    collapsed: bool,
    state: AgentBadgeState,
    now_secs: u64,
) -> String {
    let trimmed = title.trim();
    let name = if trimmed.is_empty() {
        "●".to_string()
    } else {
        truncate_columns(trimmed, 12)
    };
    if !collapsed {
        return name;
    }
    let base = format!("{name} ({count})");
    match state {
        AgentBadgeState::Waiting => format!("🔔 {base}"),
        AgentBadgeState::Running => {
            let sand = if now_secs % 2 == 0 { "⌛" } else { "⏳" };
            format!("{sand} {base}")
        }
        AgentBadgeState::Error => format!("⚠ {base}"),
        AgentBadgeState::Done => format!("✅ {base}"),
        AgentBadgeState::None => base,
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ZonedTabPlan {
    widths: Vec<f32>,
    starts: Vec<f32>,
    chip_widths: Vec<f32>,
    chip_starts: Vec<f32>,
    zone_layout: TabBarZoneLayout,
}

#[derive(Clone, Copy, Debug)]
struct GroupLayoutInput {
    collapsed: bool,
    chip_content_px: f32,
}

/// Compute per-tab pixel widths and start coordinates across the 3 zones:
/// `[Pinned (compact)] | [Normal (chips + visible uniform fill)] [+] | [Shelved (compact)]`.
///
/// When there are no Pinned, Shelved, or grouped tabs, widths and coordinates
/// match the legacy uniform allocation bit-for-bit.
fn compute_zoned_tab_layout_with_groups(
    fancy: &FancyTabMetrics,
    zones: &[TabZone],
    compact_content_px: &[Option<f32>],
    tab_group_idx: &[Option<usize>],
    groups: &[GroupLayoutInput],
) -> ZonedTabPlan {
    let n = zones.len();
    if n == 0 {
        return ZonedTabPlan {
            widths: vec![],
            starts: vec![],
            chip_widths: vec![],
            chip_starts: vec![],
            zone_layout: TabBarZoneLayout::default(),
        };
    }

    let pinned_n = zones.iter().filter(|&&z| z == TabZone::Pinned).count();
    let shelved_n = zones.iter().filter(|&&z| z == TabZone::Shelved).count();

    if pinned_n == 0 && shelved_n == 0 && groups.is_empty() {
        let widths = (0..n).map(|i| fancy.tab_width(i)).collect();
        let starts = (0..n).map(|i| fancy.tab_start(i)).collect();
        return ZonedTabPlan {
            widths,
            starts,
            chip_widths: vec![],
            chip_starts: vec![],
            zone_layout: TabBarZoneLayout::default(),
        };
    }

    let is_tab_hidden = |idx: usize| -> bool {
        tab_group_idx
            .get(idx)
            .copied()
            .flatten()
            .and_then(|g| groups.get(g))
            .is_some_and(|grp| grp.collapsed)
    };
    let visible_normal_n = (0..n)
        .filter(|&i| zones[i] == TabZone::Normal && !is_tab_hidden(i))
        .count();
    let has_normal_content = visible_normal_n > 0 || !groups.is_empty();

    let pad_px = (fancy.cell_px * 0.5).floor();
    let chrome_px = 2. * (fancy.border_px + pad_px);
    let min_compact_px = (3. * fancy.cell_px + chrome_px).ceil();
    let max_compact_px = (16. * fancy.cell_px + chrome_px).ceil().max(min_compact_px);
    let min_chip_px = (1.5 * fancy.cell_px + chrome_px).ceil();
    let max_chip_px = (18. * fancy.cell_px + chrome_px).ceil().max(min_chip_px);
    let zone_gap_px = (fancy.cell_px * 1.75).round().max(14.);
    let group_gap_px = if groups.is_empty() {
        0.
    } else {
        (fancy.cell_px * 0.6).round().max(5.)
    };

    let pinned_gap = if pinned_n > 0 && (has_normal_content || fancy.show_new_tab || shelved_n > 0) {
        zone_gap_px
    } else {
        0.
    };
    let shelved_gap = if shelved_n > 0 { zone_gap_px } else { 0. };

    // Count inter-unit group gaps inside Normal: one gap between adjacent Normal
    // units whenever at least one side of the boundary is a group.
    let mut normal_units: Vec<Option<usize>> = Vec::new();
    for i in 0..n {
        if zones[i] != TabZone::Normal {
            continue;
        }
        let g = tab_group_idx.get(i).copied().flatten();
        match g {
            Some(gid) => {
                if normal_units.last().copied().flatten() != Some(gid) {
                    normal_units.push(Some(gid));
                }
            }
            None => normal_units.push(None),
        }
    }
    let group_gap_count = normal_units
        .windows(2)
        .filter(|pair| pair[0].is_some() || pair[1].is_some())
        .count();
    let group_gaps_sum = group_gap_px * group_gap_count as f32;

    let mut raw_compact = vec![0.0_f32; n];
    let mut raw_compact_sum = 0.0_f32;
    for i in 0..n {
        if zones[i].is_compact() {
            let content = compact_content_px
                .get(i)
                .copied()
                .flatten()
                .unwrap_or(6. * fancy.cell_px);
            // Small safety margin (+2px) prevents subpixel clipping of emoji/CJK prefixes.
            let w = (content + chrome_px + 2.)
                .ceil()
                .clamp(min_compact_px, max_compact_px);
            raw_compact[i] = w;
            raw_compact_sum += w;
        }
    }
    let mut raw_chips = vec![0.0_f32; groups.len()];
    for (g_idx, grp) in groups.iter().enumerate() {
        let w = (grp.chip_content_px + chrome_px + 4.)
            .ceil()
            .clamp(min_chip_px, max_chip_px);
        raw_chips[g_idx] = w;
        raw_compact_sum += w;
    }

    let total_budget = fancy.tab_pixels as f32;
    let gaps_sum = pinned_gap + shelved_gap + group_gaps_sum;
    let avail = (total_budget - gaps_sum).max(0.);
    let compact_cap = if visible_normal_n > 0 {
        avail * 0.65
    } else {
        avail
    };
    let scale = if raw_compact_sum > compact_cap && raw_compact_sum > 0. {
        compact_cap / raw_compact_sum
    } else {
        1.0
    };

    let mut widths = vec![0.0_f32; n];
    let mut chip_widths = vec![0.0_f32; groups.len()];
    let mut final_compact_sum = 0.0_f32;
    for i in 0..n {
        if zones[i].is_compact() {
            let w = (raw_compact[i] * scale).floor().max(1.);
            widths[i] = w;
            final_compact_sum += w;
        }
    }
    for (g_idx, raw_w) in raw_chips.iter().enumerate() {
        let w = (*raw_w * scale).floor().max(1.);
        chip_widths[g_idx] = w;
        final_compact_sum += w;
    }

    let remaining = (avail - final_compact_sum).max(0.);
    let shelved_spacer = if visible_normal_n > 0 {
        let rem_int = remaining.floor() as usize;
        let base = rem_int / visible_normal_n;
        let rem_extra = rem_int % visible_normal_n;
        let mut normal_seen = 0usize;
        for i in 0..n {
            if zones[i] == TabZone::Normal && !is_tab_hidden(i) {
                let extra = usize::from(normal_seen < rem_extra);
                widths[i] = (base + extra) as f32;
                normal_seen += 1;
            }
        }
        0.0
    } else if shelved_n > 0 {
        remaining.floor()
    } else {
        0.0
    };

    let mut starts = vec![0.0_f32; n];
    let mut chip_starts = vec![0.0_f32; groups.len()];
    let mut cursor = fancy.left_px;
    let mut pinned_divider_x = None;
    let mut shelved_divider_x = None;

    for i in 0..n {
        if zones[i] == TabZone::Pinned {
            starts[i] = cursor;
            cursor += widths[i];
        }
    }
    if pinned_gap > 0. {
        pinned_divider_x = Some(cursor + (pinned_gap * 0.5).floor());
        cursor += pinned_gap;
    }

    let mut seen_normal_unit = false;
    let mut prev_normal_was_group = false;
    let mut emitted_chips = vec![false; groups.len()];
    for i in 0..n {
        if zones[i] != TabZone::Normal {
            continue;
        }
        if let Some(g_idx) = tab_group_idx.get(i).copied().flatten() {
            if !emitted_chips[g_idx] {
                if seen_normal_unit {
                    cursor += group_gap_px;
                }
                chip_starts[g_idx] = cursor;
                cursor += chip_widths[g_idx];
                emitted_chips[g_idx] = true;
                seen_normal_unit = true;
                prev_normal_was_group = true;
            }
            if !groups[g_idx].collapsed {
                starts[i] = cursor;
                cursor += widths[i];
            } else {
                starts[i] = chip_starts[g_idx];
            }
        } else {
            if seen_normal_unit && prev_normal_was_group {
                cursor += group_gap_px;
            }
            starts[i] = cursor;
            cursor += widths[i];
            seen_normal_unit = true;
            prev_normal_was_group = false;
        }
    }

    if fancy.show_new_tab {
        cursor += fancy.new_tab_px;
    }
    if shelved_n > 0 {
        cursor += shelved_spacer;
        shelved_divider_x = Some(cursor + (shelved_gap * 0.5).floor());
        cursor += shelved_gap;
        for i in 0..n {
            if zones[i] == TabZone::Shelved {
                starts[i] = cursor;
                cursor += widths[i];
            }
        }
    }

    ZonedTabPlan {
        widths,
        starts,
        chip_widths,
        chip_starts,
        zone_layout: TabBarZoneLayout {
            pinned_gap_px: pinned_gap,
            shelved_gap_px: shelved_gap,
            shelved_spacer_px: shelved_spacer,
            pinned_divider_x,
            shelved_divider_x,
            group_gap_px,
        },
    }
}

#[cfg(test)]
fn compute_zoned_tab_layout(
    fancy: &FancyTabMetrics,
    zones: &[TabZone],
    compact_content_px: &[Option<f32>],
) -> ZonedTabPlan {
    let tab_group_idx = vec![None; zones.len()];
    compute_zoned_tab_layout_with_groups(fancy, zones, compact_content_px, &tab_group_idx, &[])
}

pub(crate) fn fancy_tab_metrics(
    config: &ConfigHandle,
    metrics: &RenderMetrics,
    dpi: f32,
    window_px: f32,
    status_widths: (f32, f32),
    tab_count: usize,
    is_full_screen: bool,
) -> FancyTabMetrics {
    fancy_tab_metrics_for_platform(
        config,
        metrics,
        dpi,
        window_px,
        status_widths,
        tab_count,
        is_full_screen,
        cfg!(target_os = "macos"),
    )
}

fn fancy_tab_metrics_for_platform(
    config: &config::Config,
    metrics: &RenderMetrics,
    dpi: f32,
    window_px: f32,
    status_widths: (f32, f32),
    tab_count: usize,
    is_full_screen: bool,
    is_macos: bool,
) -> FancyTabMetrics {
    let cell_px = (metrics.cell_size.width as f32).max(1.);
    let cell_h = metrics.cell_size.height as f32;
    let half_cell = (0.5 * cell_px).floor();
    let quarter_cell = (0.25 * cell_px).floor();
    let integrated = config
        .window_decorations
        .contains(window::WindowDecorations::INTEGRATED_BUTTONS);
    let buttons_px = if integrated {
        window_buttons_width_for_platform(config, metrics, dpi, is_macos)
    } else {
        0.
    };
    let native_mac = integrated
        && config.integrated_title_button_style == IntegratedTitleButtonStyle::MacOsNative
        && is_macos;
    let buttons_at_left = integrated
        && config.integrated_title_button_alignment == IntegratedTitleButtonAlignment::Left;
    // macOS draws its native traffic lights in the top-left titlebar frame,
    // never inside a bottom tab bar. Only reserve left clearance when the
    // fancy tab bar shares that top edge (matching the retro bar).
    let (left_padding, native_button_margin) =
        if native_mac && !is_full_screen && !config.tab_bar_at_bottom {
            (70., (4. * cell_px).floor())
        } else if buttons_at_left && !native_mac {
            (0., 0.)
        } else {
            (half_cell, 0.)
        };
    let new_tab_width = (0.5 * cell_h).floor() + 3. * half_cell + 2.;
    let side_fixed = buttons_px + left_padding + native_button_margin;
    let show_new_tab =
        config.show_new_tab_button_in_tab_bar && window_px >= side_fixed + new_tab_width;
    let free_pixels =
        (window_px - side_fixed - if show_new_tab { new_tab_width } else { 0. }).max(0.);
    let ratio = (config.tab_bar_side_reserve_ratio as f32).clamp(0.0, 1.0);
    let mut left_status_px = (status_widths.0 * ratio).floor();
    let mut right_status_px = (status_widths.1 * ratio).floor();
    let status_total = left_status_px + right_status_px;
    if status_total > free_pixels {
        left_status_px = (left_status_px * free_pixels / status_total).floor();
        right_status_px = (right_status_px * free_pixels / status_total).floor();
    }
    // The padding alone is wider than these allocations. Omit these labels.
    if left_status_px <= half_cell {
        left_status_px = 0.;
    }
    if right_status_px <= half_cell {
        right_status_px = 0.;
    }
    let tab_pixels = (free_pixels - left_status_px - right_status_px).max(0.) as usize;

    FancyTabMetrics {
        tab_pixels,
        tab_count,
        cell_px,
        border_px: config
            .tab_bar_tab_border_width
            .evaluate_as_pixels(DimensionContext {
                dpi,
                pixel_max: window_px,
                pixel_cell: cell_px,
            })
            .max(0.),
        close_px: if config.show_close_tab_button_in_tabs {
            (0.5 * cell_h).floor() + half_cell + 2. * quarter_cell
        } else {
            0.
        },
        left_px: left_padding
            + native_button_margin
            + left_status_px
            + if buttons_at_left { buttons_px } else { 0. },
        left_status_px,
        right_status_px,
        left_padding,
        native_button_margin,
        show_new_tab,
        new_tab_px: new_tab_width,
    }
}

/// Returns whether the pane is waiting and the time at which its ring expires.
pub(crate) fn agent_waiting_state(
    value: &str,
    now: SystemTime,
    ttl_seconds: u64,
) -> (bool, Option<SystemTime>) {
    let (state, expiry) = agent_effective_state(value, now, ttl_seconds);
    (state == AgentBadgeState::Waiting, expiry)
}

/// Parse an `agent_state` user var (e.g. `waiting:1730000000`, `running`,
/// `done:1730000000`, `error:1730000000`) applying TTL rules consistent with
/// Lua's badge logic. Returns the active state and (for `waiting`) expiry.
pub(crate) fn agent_effective_state(
    value: &str,
    now: SystemTime,
    waiting_ttl_seconds: u64,
) -> (AgentBadgeState, Option<SystemTime>) {
    let (state_str, epoch_opt) = match value.split_once(':') {
        Some((s, e)) => (s, Some(e)),
        None => (value, None),
    };
    let (badge, ttl_seconds) = match state_str {
        "waiting" => (AgentBadgeState::Waiting, waiting_ttl_seconds),
        "running" => (AgentBadgeState::Running, 1800),
        "error" => (AgentBadgeState::Error, 1800),
        "done" => (AgentBadgeState::Done, 600),
        _ => return (AgentBadgeState::None, None),
    };
    let Some(epoch) = epoch_opt else {
        return (badge, None);
    };
    if ttl_seconds == 0 {
        return (badge, None);
    }
    // Preserve the untimed form used by callers without a numeric timestamp.
    if epoch.is_empty() || !epoch.bytes().all(|b| b.is_ascii_digit()) {
        return (badge, None);
    }
    let Some(timestamp) = epoch
        .parse::<u64>()
        .ok()
        .and_then(|epoch| UNIX_EPOCH.checked_add(Duration::from_secs(epoch)))
    else {
        return (AgentBadgeState::None, None);
    };
    // Allow modest clock skew between the pane and GUI without scheduling a
    // timer arbitrarily far into the future for a malformed terminal value.
    if timestamp
        .duration_since(now)
        .is_ok_and(|d| d > Duration::from_secs(300))
    {
        return (AgentBadgeState::None, None);
    }
    match timestamp.checked_add(Duration::from_secs(ttl_seconds)) {
        Some(expiry) if expiry > now => (
            badge,
            if badge == AgentBadgeState::Waiting {
                Some(expiry)
            } else {
                None
            },
        ),
        _ => (AgentBadgeState::None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        agent_waiting_state, take_accent, Duration, FormatColor, FormatItem, SrgbaTuple, UNIX_EPOCH,
    };
    use mlua::FromLua;

    #[test]
    fn detects_waiting_agent_state() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let active = now + Duration::from_secs(10);
        assert_eq!(agent_waiting_state("waiting", now, 0), (true, None));
        assert_eq!(
            agent_waiting_state("waiting:100", now, 10),
            (true, Some(active))
        );
        assert_eq!(
            agent_waiting_state("waiting:100", active, 10),
            (false, None)
        );
        assert_eq!(
            agent_waiting_state("waiting:105", now, 10),
            (true, Some(active + Duration::from_secs(5)))
        );
        assert_eq!(agent_waiting_state("waiting:soon", now, 10), (true, None));
        assert_eq!(agent_waiting_state("waiting:", now, 10), (true, None));
        for value in ["running:100", "done:100", "error:100", "waiting-room", ""] {
            assert_eq!(agent_waiting_state(value, now, 10), (false, None));
        }
    }

    #[test]
    fn rejects_unrepresentable_or_far_future_waiting_expiry() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        assert_eq!(agent_waiting_state("waiting:500", now, 10), (false, None));
        assert_eq!(
            agent_waiting_state(&format!("waiting:{}", u64::MAX), now, 10),
            (false, None)
        );
        assert_eq!(
            agent_waiting_state("waiting:100", now, u64::MAX),
            (false, None)
        );
    }

    #[test]
    fn narrow_tab_allocations_have_no_invisible_close_button() {
        let layout = super::FancyTabMetrics {
            tab_pixels: 38,
            tab_count: 3,
            cell_px: 9.,
            border_px: 1.,
            close_px: 16.,
            left_px: 17.,
            left_status_px: 5.,
            right_status_px: 5.,
            left_padding: 4.,
            native_button_margin: 0.,
            show_new_tab: true,
            new_tab_px: 20.,
        };
        assert_eq!(layout.tab_width(0), 13.);
        assert_eq!(layout.tab_start(1), 30.);
        assert_eq!(layout.tab_start(2), 43.);
        assert_eq!(layout.tab_start(3), 55.);
        assert_eq!(layout.content_width(13.), 3.);
        assert_eq!(layout.close_width(3.), 0.);
        assert_eq!(layout.close_width(16.), 16.);
        assert_eq!(layout.title_columns(2, 11.), 0);
    }

    #[test]
    fn macos_bottom_fancy_tab_bar_omits_native_button_left_reserve() {
        use super::{
            IntegratedTitleButtonAlignment, IntegratedTitleButtonStyle, RenderMetrics,
        };
        let mut cfg = config::Config::default_config();
        cfg.window_decorations =
            window::WindowDecorations::INTEGRATED_BUTTONS | window::WindowDecorations::RESIZE;
        cfg.integrated_title_button_style = IntegratedTitleButtonStyle::MacOsNative;
        cfg.integrated_title_button_alignment = IntegratedTitleButtonAlignment::Right;
        let metrics = RenderMetrics {
            descender: wezterm_font::units::PixelLength::new(0.),
            descender_row: 0,
            descender_plus_two: 0,
            underline_height: 1,
            strike_row: 0,
            cell_size: window::Size::new(10, 20),
        };

        cfg.tab_bar_at_bottom = false;
        let top = super::fancy_tab_metrics_for_platform(&cfg, &metrics, 144., 1000., (0., 0.), 2, false, true);
        assert_eq!(top.left_padding, 70.);
        assert_eq!(top.native_button_margin, 40.);
        assert_eq!(top.left_px, 110.);

        let top_fullscreen =
            super::fancy_tab_metrics_for_platform(&cfg, &metrics, 144., 1000., (0., 0.), 2, true, true);
        assert_eq!(top_fullscreen.left_padding, 5.);
        assert_eq!(top_fullscreen.native_button_margin, 0.);
        assert_eq!(top_fullscreen.left_px, 5.);

        cfg.tab_bar_at_bottom = true;
        let bottom =
            super::fancy_tab_metrics_for_platform(&cfg, &metrics, 144., 1000., (0., 0.), 2, false, true);
        assert_eq!(bottom.left_padding, 5.);
        assert_eq!(bottom.native_button_margin, 0.);
        assert_eq!(bottom.left_px, 5.);
        assert!(bottom.tab_width(0) > top.tab_width(0));
    }

    #[test]
    fn callback_config_snapshot_isolates_nested_mutations() -> mlua::Result<()> {
        let lua = mlua::Lua::new();
        let snapshot: mlua::Value = lua.load("return { nested = { value = 1 } }").eval()?;
        let first = super::clone_lua_snapshot(&lua, &snapshot)?;
        let second = super::clone_lua_snapshot(&lua, &snapshot)?;
        let nested = |value| mlua::Table::from_lua(value, &lua)?.get::<_, mlua::Table>("nested");
        nested(first)?.set("value", 2)?;
        assert_eq!(nested(second)?.get::<_, i64>("value")?, 1);
        Ok(())
    }

    fn tab() -> super::TabInformation {
        super::TabInformation {
            tab_id: 0,
            tab_index: 0,
            is_active: true,
            is_last_active: true,
            active_pane: None,
            window_id: 0,
            tab_title: String::new(),
            agent_waiting: false,
            agent_state: super::AgentBadgeState::None,
            zone: super::TabZone::Normal,
            pin_id: None,
            color_mark: None,
            group_id: None,
            group_title: None,
            group_color: None,
            group_collapsed: false,
        }
    }

    #[test]
    fn unused_title_callback_skips_snapshots_but_sees_later_registration() -> anyhow::Result<()> {
        let lua = mlua::Lua::new();
        let config = config::ConfigHandle::default_config();
        assert!(super::TabTitleCallback::new(&lua, &[], &[], &config)?.is_none());

        // Registration may occur after startup; never cache a negative lookup
        // across tab bar rebuilds or across Lua contexts after config reload.
        let callback = lua.create_function(|_, _: mlua::MultiValue| Ok("custom title"))?;
        config::lua::register_event(&lua, ("format-tab-title".into(), callback))?;
        let callbacks = super::TabTitleCallback::new(&lua, &[], &[], &config)?.unwrap();
        assert_eq!(callbacks.call(&tab(), false, 30)?.unwrap().len, 12);

        let reloaded = mlua::Lua::new();
        assert!(super::TabTitleCallback::new(&reloaded, &[], &[], &config)?.is_none());
        Ok(())
    }

    #[test]
    fn floating_title_suffix_inherits_styles_and_honors_resets() -> anyhow::Result<()> {
        use super::{format_as_escapes, parse_status_text, CellAttributes};
        use termwiz::cell::Intensity;
        use termwiz::color::ColorAttribute;

        // Exercise both supported callback result forms. The separator must
        // change placement without resetting SGR attributes; an explicit reset
        // inside the suffix must still restore the default attributes.
        for source in [
            r##"return function()
                return {
                    { Foreground = { Color = '#12ab34' } },
                    { Background = { Color = '#112233' } },
                    { Attribute = { Intensity = 'Bold' } },
                    { Text = 'A\31B' },
                    'ResetAttributes',
                    { Text = 'C' },
                }
            end"##,
            r#"return function()
                return '\27[38;2;18;171;52m\27[48;2;17;34;51m\27[1mA\31B\27[0mC'
            end"#,
        ] {
            let lua = mlua::Lua::new();
            let callback: mlua::Function = lua.load(source).eval()?;
            config::lua::register_event(&lua, ("format-tab-title".into(), callback))?;
            let config = config::ConfigHandle::default_config();
            let callbacks = super::TabTitleCallback::new(&lua, &[], &[], &config)?.unwrap();
            let title = callbacks.call(&tab(), false, 30)?.unwrap();
            assert_eq!(title.len, 1);
            let left =
                parse_status_text(&format_as_escapes(title.items)?, CellAttributes::default());
            let right = title.right.unwrap();
            assert_eq!(right.len(), 2);
            let before = left.get_cell(0).unwrap();
            let inherited = right.get_cell(0).unwrap();
            assert_ne!(before.attrs().foreground(), ColorAttribute::Default);
            assert_ne!(before.attrs().background(), ColorAttribute::Default);
            assert_eq!(before.attrs().intensity(), Intensity::Bold);
            assert_eq!(inherited.attrs(), before.attrs());
            assert_eq!(
                right.get_cell(1).unwrap().attrs(),
                &CellAttributes::default()
            );
        }
        Ok(())
    }

    #[test]
    fn floating_suffix_survives_a_newline_before_the_separator() {
        // A CR/LF ends the visible title line, but U+001F still starts the
        // right-floating suffix instead of being swallowed by the newline.
        let (line, right) = super::parse_status_text_impl(
            "visible\nignored\x1fsuffix",
            super::CellAttributes::default(),
            Some(super::ControlCode::UnitSeparator),
        );
        assert_eq!(line.len(), 7);
        assert_eq!(right.unwrap().len(), 6);
    }

    fn fg(s: &str) -> FormatItem {
        FormatItem::Foreground(FormatColor::Color(s.to_string()))
    }

    fn text(s: &str) -> FormatItem {
        FormatItem::Text(s.to_string())
    }

    #[test]
    fn accent_is_the_foreground_at_the_marker_and_the_marker_is_removed() {
        let (items, accent) = take_accent(vec![
            fg("#a02a28"),
            text("\u{1d}"),
            fg("#eff1f5"),
            text("1|"),
        ]);
        assert_eq!(accent, "#a02a28".parse::<SrgbaTuple>().ok());
        assert_eq!(items, vec![fg("#a02a28"), fg("#eff1f5"), text("1|")]);
    }

    #[test]
    fn accent_marker_inside_text_keeps_the_rest_and_first_marker_wins() {
        let (items, accent) = take_accent(vec![
            fg("#123456"),
            text("a\u{1d}b"),
            fg("#654321"),
            text("\u{1d}c"),
        ]);
        assert_eq!(accent, "#123456".parse::<SrgbaTuple>().ok());
        assert_eq!(
            items,
            vec![fg("#123456"), text("ab"), fg("#654321"), text("c")]
        );
    }

    #[test]
    fn no_marker_or_no_rgb_foreground_means_no_accent() {
        let (items, accent) = take_accent(vec![fg("#123456"), text("plain")]);
        assert_eq!(accent, None);
        assert_eq!(items, vec![fg("#123456"), text("plain")]);
        let (_, accent) = take_accent(vec![
            fg("#123456"),
            FormatItem::ResetAttributes,
            text("\u{1d}"),
        ]);
        assert_eq!(accent, None);
    }

    #[test]
    fn zoned_layout_compacts_pinned_and_shelved_and_uniforms_normal() {
        let fancy = super::FancyTabMetrics {
            tab_pixels: 1000,
            tab_count: 5,
            cell_px: 10.,
            border_px: 1.,
            close_px: 16.,
            left_px: 10.,
            left_status_px: 0.,
            right_status_px: 100.,
            left_padding: 5.,
            native_button_margin: 0.,
            show_new_tab: true,
            new_tab_px: 26.,
        };
        let zones = [
            super::TabZone::Pinned,
            super::TabZone::Normal,
            super::TabZone::Normal,
            super::TabZone::Shelved,
            super::TabZone::Shelved,
        ];
        let compact = [Some(60.), None, None, Some(50.), Some(55.)];
        let plan = super::compute_zoned_tab_layout(&fancy, &zones, &compact);
        // Pinned + Shelved get exact compact widths (content + 12px chrome + 2px margin).
        assert_eq!(plan.widths[0], 74.);
        assert_eq!(plan.widths[3], 64.);
        assert_eq!(plan.widths[4], 69.);
        // Both normal tabs evenly share the remainder.
        assert!((plan.widths[1] - plan.widths[2]).abs() <= 1.0);
        assert!(plan.widths[1] > 350.);
        assert_eq!(plan.zone_layout.shelved_spacer_px, 0.);
        assert_eq!(plan.zone_layout.pinned_gap_px, 18.);
        assert_eq!(plan.zone_layout.shelved_gap_px, 18.);
        assert!(plan.zone_layout.pinned_divider_x.is_some());
        assert!(plan.zone_layout.shelved_divider_x.is_some());
        // Starts are strictly increasing and account for + button before shelved.
        assert_eq!(plan.starts[0], 10.);
        assert!(plan.starts[1] > plan.starts[0] + plan.widths[0]);
        assert!(plan.starts[3] > plan.starts[2] + plan.widths[2] + fancy.new_tab_px);
    }

    #[test]
    fn zoned_layout_pushes_shelved_right_when_no_normal_tabs_exist() {
        let fancy = super::FancyTabMetrics {
            tab_pixels: 800,
            tab_count: 2,
            cell_px: 10.,
            border_px: 1.,
            close_px: 16.,
            left_px: 10.,
            left_status_px: 0.,
            right_status_px: 100.,
            left_padding: 5.,
            native_button_margin: 0.,
            show_new_tab: true,
            new_tab_px: 26.,
        };
        let zones = [super::TabZone::Pinned, super::TabZone::Shelved];
        let compact = [Some(60.), Some(60.)];
        let plan = super::compute_zoned_tab_layout(&fancy, &zones, &compact);
        assert!(plan.zone_layout.shelved_spacer_px > 500.);
        assert!(plan.starts[1] > 600.);
    }

    #[test]
    fn zoned_layout_handles_expanded_and_collapsed_tab_groups() {
        let fancy = super::FancyTabMetrics {
            tab_pixels: 1000,
            tab_count: 5,
            cell_px: 10.,
            border_px: 1.,
            close_px: 16.,
            left_px: 10.,
            left_status_px: 0.,
            right_status_px: 100.,
            left_padding: 5.,
            native_button_margin: 0.,
            show_new_tab: true,
            new_tab_px: 26.,
        };
        // Normal tabs: [ungrouped 0] [Group0 expanded: 1, 2] [Group1 collapsed: 3, 4]
        let zones = [super::TabZone::Normal; 5];
        let compact = [None; 5];
        let tab_groups = [None, Some(0), Some(0), Some(1), Some(1)];
        let groups = [
            super::GroupLayoutInput {
                collapsed: false,
                chip_content_px: 40.,
            },
            super::GroupLayoutInput {
                collapsed: true,
                chip_content_px: 70.,
            },
        ];
        let plan = super::compute_zoned_tab_layout_with_groups(
            &fancy,
            &zones,
            &compact,
            &tab_groups,
            &groups,
        );
        // Collapsed tabs take 0 width; only 3 visible Normal tabs share remaining pixels.
        assert_eq!(plan.widths[3], 0.);
        assert_eq!(plan.widths[4], 0.);
        assert!((plan.widths[0] - plan.widths[1]).abs() <= 1.);
        assert!((plan.widths[1] - plan.widths[2]).abs() <= 1.);
        assert!(plan.widths[0] > 250.);
        // Group chips get compact widths and sit immediately before their tabs.
        assert!(plan.chip_widths[0] > 40. && plan.chip_widths[0] < 100.);
        assert!(plan.chip_widths[1] > 70. && plan.chip_widths[1] < 130.);
        assert!(plan.chip_starts[0] > plan.starts[0] + plan.widths[0]);
        assert_eq!(plan.starts[1], plan.chip_starts[0] + plan.chip_widths[0]);
        assert!(plan.chip_starts[1] > plan.starts[2] + plan.widths[2]);
    }

    #[test]
    fn group_chip_label_formats_expanded_and_collapsed_badges() {
        assert_eq!(
            super::format_group_chip_label("api", 3, false, super::AgentBadgeState::Waiting, 0),
            "api"
        );
        assert_eq!(
            super::format_group_chip_label("", 2, false, super::AgentBadgeState::None, 0),
            "●"
        );
        assert_eq!(
            super::format_group_chip_label("api", 3, true, super::AgentBadgeState::Waiting, 0),
            "🔔 api (3)"
        );
        assert_eq!(
            super::format_group_chip_label("", 2, true, super::AgentBadgeState::Running, 1),
            "⏳ ● (2)"
        );
        assert_eq!(
            super::format_group_chip_label("gs", 4, true, super::AgentBadgeState::None, 0),
            "gs (4)"
        );
    }
}

impl TabBarState {
    pub fn default() -> Self {
        Self {
            line: Line::with_width(1, SEQ_ZERO),
            items: vec![TabEntry {
                item: TabBarItem::None,
                title: Line::from_text(" ", &CellAttributes::blank(), 1, None),
                right_title: None,
                agent_waiting: false,
                accent: None,
                zone: TabZone::Normal,
                group_idx: None,
                group_color: None,
                allocated_width_px: None,
                x: 1,
                width: 1,
            }],
            groups: vec![],
            zone_layout: TabBarZoneLayout::default(),
            next_progress_frame_due: None,
        }
    }

    pub fn line(&self) -> &Line {
        &self.line
    }

    pub fn items(&self) -> &[TabEntry] {
        &self.items
    }

    pub fn groups(&self) -> &[TabGroupEntry] {
        &self.groups
    }

    pub fn group(&self, idx: usize) -> Option<&TabGroupEntry> {
        self.groups.get(idx)
    }

    pub fn zone_layout(&self) -> &TabBarZoneLayout {
        &self.zone_layout
    }

    pub fn next_progress_frame_due(&self) -> Option<Instant> {
        self.next_progress_frame_due
    }

    fn integrated_title_buttons(
        mouse_x: Option<usize>,
        x: &mut usize,
        config: &ConfigHandle,
        items: &mut Vec<TabEntry>,
        line: &mut Line,
        colors: &TabBarColors,
    ) {
        let default_cell = if config.use_fancy_tab_bar {
            CellAttributes::default()
        } else {
            colors.new_tab().as_cell_attributes()
        };

        let default_cell_hover = if config.use_fancy_tab_bar {
            CellAttributes::default()
        } else {
            colors.new_tab_hover().as_cell_attributes()
        };

        let window_hide =
            parse_status_text(&config.tab_bar_style.window_hide, default_cell.clone());
        let window_hide_hover = parse_status_text(
            &config.tab_bar_style.window_hide_hover,
            default_cell_hover.clone(),
        );

        let window_maximize =
            parse_status_text(&config.tab_bar_style.window_maximize, default_cell.clone());
        let window_maximize_hover = parse_status_text(
            &config.tab_bar_style.window_maximize_hover,
            default_cell_hover.clone(),
        );

        let window_close =
            parse_status_text(&config.tab_bar_style.window_close, default_cell.clone());
        let window_close_hover = parse_status_text(
            &config.tab_bar_style.window_close_hover,
            default_cell_hover.clone(),
        );

        for button in &config.integrated_title_buttons {
            use IntegratedTitleButton as Button;
            let title = match button {
                Button::Hide => {
                    let hover = is_tab_hover(mouse_x, *x, window_hide_hover.len());

                    if hover {
                        &window_hide_hover
                    } else {
                        &window_hide
                    }
                }
                Button::Maximize => {
                    let hover = is_tab_hover(mouse_x, *x, window_maximize_hover.len());

                    if hover {
                        &window_maximize_hover
                    } else {
                        &window_maximize
                    }
                }
                Button::Close => {
                    let hover = is_tab_hover(mouse_x, *x, window_close_hover.len());

                    if hover {
                        &window_close_hover
                    } else {
                        &window_close
                    }
                }
            };

            line.append_line(title.to_owned(), SEQ_ZERO);

            let width = title.len();
            items.push(TabEntry {
                item: TabBarItem::WindowButton(*button),
                title: title.to_owned(),
                right_title: None,
                agent_waiting: false,
                accent: None,
                zone: TabZone::Normal,
                group_idx: None,
                group_color: None,
                allocated_width_px: None,
                x: *x,
                width,
            });

            *x += width;
        }
    }

    /// Build a new tab bar from the current state
    /// mouse_x is some if the mouse is on the same row as the tab bar.
    /// title_width is the total number of cell columns in the window.
    /// window allows access to the tabs associated with the window.
    pub fn new(
        title_width: usize,
        mouse_x: Option<usize>,
        tab_info: &[TabInformation],
        pane_info: &[PaneInformation],
        colors: Option<&TabBarColors>,
        config: &ConfigHandle,
        left_status: &str,
        right_status: &str,
        fancy_tab: Option<&FancyTabMetrics>,
        mouse_px: Option<f32>,
        measure_suffix: impl Fn(&Line) -> f32,
    ) -> Self {
        let build = |callback: Option<&TabTitleCallback<'_>>| {
            Self::build(
                title_width,
                mouse_x,
                tab_info,
                colors,
                config,
                left_status,
                right_status,
                fancy_tab,
                mouse_px,
                &measure_suffix,
                callback,
            )
        };
        if !config.show_tabs_in_tab_bar || tab_info.is_empty() {
            return build(None);
        }
        match config::run_immediate_with_lua_config(|lua| {
            let callback = match lua.as_deref() {
                Some(lua) => TabTitleCallback::new(lua, tab_info, pane_info, config)?,
                None => None,
            };
            Ok(build(callback.as_ref()))
        }) {
            Ok(state) => state,
            Err(err) => {
                log::warn!("format-tab-title: {err:#}");
                build(None)
            }
        }
    }

    fn build(
        title_width: usize,
        mouse_x: Option<usize>,
        tab_info: &[TabInformation],
        colors: Option<&TabBarColors>,
        config: &ConfigHandle,
        left_status: &str,
        right_status: &str,
        fancy_tab: Option<&FancyTabMetrics>,
        mouse_px: Option<f32>,
        measure_suffix: &dyn Fn(&Line) -> f32,
        callback: Option<&TabTitleCallback>,
    ) -> Self {
        let colors = colors.cloned().unwrap_or_else(TabBarColors::default);

        let active_cell_attrs = colors.active_tab().as_cell_attributes();
        let inactive_hover_attrs = colors.inactive_tab_hover().as_cell_attributes();
        let inactive_cell_attrs = colors.inactive_tab().as_cell_attributes();
        let new_tab_hover_attrs = colors.new_tab_hover().as_cell_attributes();
        let new_tab_attrs = colors.new_tab().as_cell_attributes();

        let new_tab = parse_status_text(
            &config.tab_bar_style.new_tab,
            if config.use_fancy_tab_bar {
                CellAttributes::default()
            } else {
                new_tab_attrs.clone()
            },
        );
        let new_tab_hover = parse_status_text(
            &config.tab_bar_style.new_tab_hover,
            if config.use_fancy_tab_bar {
                CellAttributes::default()
            } else {
                new_tab_hover_attrs.clone()
            },
        );

        let use_integrated_title_buttons = config
            .window_decorations
            .contains(window::WindowDecorations::INTEGRATED_BUTTONS);

        // We ultimately want to produce a line looking like this:
        // ` | tab1-title x | tab2-title x |  +      . - X `
        // Where the `+` sign will spawn a new tab (or show a context
        // menu with tab creation options) and the other three chars
        // are symbols representing minimize, maximize and close.

        let mut active_tab_no = 0;
        let number_of_tabs = tab_info.len();
        let first_pass_max = |index: usize| {
            if tab_info
                .get(index)
                .is_some_and(|t| t.zone.is_compact())
            {
                return 16;
            }
            fancy_tab.map_or(config.tab_max_width, |fancy| {
                fancy.title_columns(index, 0.).max(1)
            })
        };

        let tab_titles: Vec<TitleText> = if config.show_tabs_in_tab_bar {
            tab_info
                .iter()
                .map(|tab| {
                    if tab.is_active {
                        active_tab_no = tab.tab_index;
                    }
                    if tab.group_collapsed {
                        return TitleText {
                            items: vec![],
                            len: 0,
                            has_indeterminate: false,
                            right: None,
                            left: None,
                            accent: None,
                        };
                    }
                    compute_tab_title(tab, config, callback, false, first_pass_max(tab.tab_index))
                })
                .collect()
        } else {
            vec![]
        };

        // Collect contiguous Normal-zone tab groups in visual order.
        let mut groups: Vec<TabGroupEntry> = Vec::new();
        let mut tab_group_idx: Vec<Option<usize>> = vec![None; tab_info.len()];
        if config.show_tabs_in_tab_bar {
            for (idx, tab) in tab_info.iter().enumerate() {
                if tab.zone != TabZone::Normal {
                    continue;
                }
                let Some(ref gid) = tab.group_id else {
                    continue;
                };
                if let Some(last) = groups.last_mut() {
                    if last.id == *gid && last.last_tab_idx + 1 == idx {
                        last.tab_indices.push(idx);
                        last.last_tab_idx = idx;
                        last.agent_waiting |= tab.agent_waiting;
                        last.agent_state = last.agent_state.max(tab.agent_state);
                        tab_group_idx[idx] = Some(groups.len() - 1);
                        continue;
                    }
                }
                let color = tab
                    .group_color
                    .as_deref()
                    .and_then(|s| s.parse::<SrgbaTuple>().ok())
                    .unwrap_or_else(|| SrgbaTuple(0.0, 0.478, 1.0, 1.0));
                let g_idx = groups.len();
                groups.push(TabGroupEntry {
                    id: gid.clone(),
                    title: tab.group_title.clone().unwrap_or_default(),
                    color,
                    collapsed: tab.group_collapsed,
                    tab_indices: vec![idx],
                    first_tab_idx: idx,
                    last_tab_idx: idx,
                    agent_waiting: tab.agent_waiting,
                    agent_state: tab.agent_state,
                });
                tab_group_idx[idx] = Some(g_idx);
            }
        }

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let group_chip_lines: Vec<Line> = groups
            .iter()
            .map(|grp| {
                let label = format_group_chip_label(
                    &grp.title,
                    grp.tab_indices.len(),
                    grp.collapsed,
                    grp.agent_state,
                    now_secs,
                );
                let fg = group_chip_contrast_fg(grp.color);
                let mut attrs = CellAttributes::default();
                attrs
                    .set_background(ColorSpec::TrueColor(grp.color))
                    .set_foreground(ColorSpec::TrueColor(fg));
                parse_status_text(&label, attrs)
            })
            .collect();

        let zoned_plan = fancy_tab.map(|fancy| {
            let zones: Vec<TabZone> = tab_info.iter().map(|t| t.zone).collect();
            let compact_content_px: Vec<Option<f32>> = tab_titles
                .iter()
                .enumerate()
                .map(|(idx, tt)| {
                    if !zones[idx].is_compact() {
                        return None;
                    }
                    let esc = format_as_escapes(tt.items.clone()).ok()?;
                    let measured_line = parse_status_text(&esc, CellAttributes::default());
                    Some(measure_suffix(&measured_line))
                })
                .collect();
            let group_inputs: Vec<GroupLayoutInput> = groups
                .iter()
                .enumerate()
                .map(|(g_idx, grp)| GroupLayoutInput {
                    collapsed: grp.collapsed,
                    chip_content_px: measure_suffix(&group_chip_lines[g_idx]),
                })
                .collect();
            compute_zoned_tab_layout_with_groups(
                fancy,
                &zones,
                &compact_content_px,
                &tab_group_idx,
                &group_inputs,
            )
        });
        let zone_layout = zoned_plan
            .as_ref()
            .map(|p| p.zone_layout.clone())
            .unwrap_or_default();

        let titles_len: usize = tab_titles.iter().map(|s| s.len).sum();

        let available_cells =
            title_width.saturating_sub(number_of_tabs.saturating_sub(1) + new_tab.len());
        let retro_tab_width_max = (if available_cells >= titles_len {
            usize::MAX
        } else {
            available_cells / number_of_tabs.max(1)
        })
        .min(config.tab_max_width);

        let mut line = Line::with_width(0, SEQ_ZERO);

        let mut x = 0;
        let mut items = vec![];
        let mut has_indeterminate_progress = false;

        let black_cell = Cell::blank_with_attrs(
            CellAttributes::default()
                .set_background(ColorSpec::TrueColor(*colors.background()))
                .clone(),
        );

        // macOS draws the traffic lights itself; elsewhere the fork renders
        // them, so the buttons go through the regular item path below.
        let native_macos_buttons = config.integrated_title_button_style
            == IntegratedTitleButtonStyle::MacOsNative
            && cfg!(target_os = "macos");

        if use_integrated_title_buttons
            && native_macos_buttons
            && config.use_fancy_tab_bar == false
            && config.tab_bar_at_bottom == false
        {
            for _ in 0..10 as usize {
                line.insert_cell(0, black_cell.clone(), title_width, SEQ_ZERO);
                x += 1;
            }
        }

        if use_integrated_title_buttons
            && !native_macos_buttons
            && config.integrated_title_button_alignment == IntegratedTitleButtonAlignment::Left
        {
            Self::integrated_title_buttons(mouse_x, &mut x, config, &mut items, &mut line, &colors);
        }

        let left_status_line = parse_status_text(left_status, black_cell.attrs().clone());
        if left_status_line.len() > 0 {
            items.push(TabEntry {
                item: TabBarItem::LeftStatus,
                title: left_status_line.clone(),
                right_title: None,
                agent_waiting: false,
                accent: None,
                zone: TabZone::Normal,
                group_idx: None,
                group_color: None,
                allocated_width_px: None,
                x,
                width: left_status_line.len(),
            });
            x += left_status_line.len();
            line.append_line(left_status_line, SEQ_ZERO);
        }

        let first_shelved_idx = tab_info
            .iter()
            .position(|t| t.zone == TabZone::Shelved);
        let mut new_tab_emitted = false;
        let emit_new_tab_button = |x: &mut usize,
                                   line: &mut Line,
                                   items: &mut Vec<TabEntry>| {
            if !config.show_new_tab_button_in_tab_bar {
                return;
            }
            let hover = is_tab_hover(mouse_x, *x, new_tab_hover.len());
            let new_tab_button = if hover { &new_tab_hover } else { &new_tab };
            let button_start = *x;
            let width = new_tab_button.len();
            line.append_line(new_tab_button.clone(), SEQ_ZERO);
            items.push(TabEntry {
                item: TabBarItem::NewTabButton,
                title: new_tab_button.clone(),
                right_title: None,
                agent_waiting: false,
                accent: None,
                zone: TabZone::Normal,
                group_idx: None,
                group_color: None,
                allocated_width_px: None,
                x: button_start,
                width,
            });
            *x += width;
        };

        let mut emitted_group_chips = vec![false; groups.len()];
        for (tab_idx, tab_title) in tab_titles.iter().enumerate() {
            if !new_tab_emitted && first_shelved_idx == Some(tab_idx) {
                emit_new_tab_button(&mut x, &mut line, &mut items);
                new_tab_emitted = true;
            }
            let g_idx_opt = tab_group_idx[tab_idx];
            if let Some(g_idx) = g_idx_opt {
                if !emitted_group_chips[g_idx] {
                    emitted_group_chips[g_idx] = true;
                    let grp = &groups[g_idx];
                    let chip_line = if config.use_fancy_tab_bar {
                        group_chip_lines[g_idx].clone()
                    } else {
                        let retro_label = format!(
                            " {} ",
                            format_group_chip_label(
                                &grp.title,
                                grp.tab_indices.len(),
                                grp.collapsed,
                                grp.agent_state,
                                now_secs,
                            )
                        );
                        let mut attrs = CellAttributes::default();
                        attrs
                            .set_background(ColorSpec::TrueColor(grp.color))
                            .set_foreground(ColorSpec::TrueColor(group_chip_contrast_fg(
                                grp.color,
                            )));
                        parse_status_text(&retro_label, attrs)
                    };
                    let chip_w = chip_line.len();
                    let chip_alloc = zoned_plan
                        .as_ref()
                        .and_then(|plan| plan.chip_widths.get(g_idx).copied());
                    items.push(TabEntry {
                        item: TabBarItem::TabGroup { group_idx: g_idx },
                        title: chip_line.clone(),
                        right_title: None,
                        agent_waiting: grp.collapsed && grp.agent_waiting,
                        accent: Some(grp.color),
                        zone: TabZone::Normal,
                        group_idx: Some(g_idx),
                        group_color: Some(grp.color),
                        allocated_width_px: chip_alloc,
                        x,
                        width: chip_w,
                    });
                    line.append_line(chip_line, SEQ_ZERO);
                    x += chip_w;
                }
                if groups[g_idx].collapsed {
                    // Collapsed member tabs are hidden from the tab bar.
                    continue;
                }
            }
            let zone = tab_info[tab_idx].zone;
            let compact = zone.is_compact();
            let allocated_width_px = zoned_plan
                .as_ref()
                .and_then(|plan| plan.widths.get(tab_idx).copied());
            let tab_width_max = if config.use_fancy_tab_bar {
                match (fancy_tab, allocated_width_px) {
                    (Some(fancy), Some(w)) => fancy.title_columns_for_width(w, compact, 0.).max(1),
                    _ => first_pass_max(tab_idx),
                }
            } else {
                retro_tab_width_max
            };
            let tab_title_len = tab_title.len.min(tab_width_max);
            let active = tab_idx == active_tab_no;
            let hover = !active
                && match (fancy_tab, zoned_plan.as_ref()) {
                    (Some(_), Some(plan)) if config.tab_bar_uniform_width => {
                        let start = plan.starts[tab_idx];
                        let width = plan.widths[tab_idx];
                        mouse_px.is_some_and(|mouse| mouse >= start && mouse < start + width)
                    }
                    _ => is_tab_hover(mouse_x, x, tab_title_len),
                };

            // Keep the fixed title prefix, suffix and close button inside the
            // same pixel allocation used by layout.
            let (second_pass_max, line_cap) = match (fancy_tab, allocated_width_px) {
                (Some(fancy), Some(w)) => {
                    let suffix_px = if compact {
                        0.
                    } else {
                        tab_title
                            .right
                            .as_ref()
                            .map(&measure_suffix)
                            .unwrap_or_default()
                    };
                    let prefix_px = tab_title
                        .left
                        .as_ref()
                        .map(&measure_suffix)
                        .unwrap_or_default();
                    let cap = if compact {
                        // Compact tabs already measured their full prefix width; keep
                        // an upper cap that never clips wide emoji glyphs.
                        16.max(fancy.title_columns_for_width(w, true, 0.) + 2)
                    } else {
                        fancy.title_columns_for_width(w, false, suffix_px)
                    };
                    let budget = if compact {
                        16
                    } else {
                        fancy
                            .title_columns_for_width(w, false, suffix_px + prefix_px)
                            .max(1)
                    };
                    (budget, cap)
                }
                _ => (tab_title_len, tab_width_max),
            };
            let tab_title = if callback.is_some() {
                compute_tab_title(&tab_info[tab_idx], config, callback, hover, second_pass_max)
            } else {
                tab_title.clone()
            };

            let cell_attrs = if active {
                &active_cell_attrs
            } else if hover {
                &inactive_hover_attrs
            } else {
                &inactive_cell_attrs
            };

            let tab_start_idx = x;

            has_indeterminate_progress |= tab_title.has_indeterminate;

            let esc = format_as_escapes(tab_title.items.clone()).expect("already parsed ok above");
            let mut tab_line = parse_status_text(
                &esc,
                if config.use_fancy_tab_bar {
                    CellAttributes::default()
                } else {
                    cell_attrs.clone()
                },
            );

            if tab_line.len() > line_cap {
                tab_line.resize(line_cap, SEQ_ZERO);
            }
            let title = tab_line.clone();

            let width = tab_line.len();

            items.push(TabEntry {
                item: TabBarItem::Tab { tab_idx, active },
                title,
                right_title: if compact { None } else { tab_title.right.clone() },
                agent_waiting: tab_info[tab_idx].agent_waiting,
                accent: tab_title.accent,
                zone,
                group_idx: g_idx_opt,
                group_color: g_idx_opt.map(|g| groups[g].color),
                allocated_width_px,
                x: tab_start_idx,
                width,
            });

            line.append_line(tab_line, SEQ_ZERO);
            x += width;
        }

        // New tab button (if no shelved tabs preceded it)
        if !new_tab_emitted {
            emit_new_tab_button(&mut x, &mut line, &mut items);
        }

        // Reserve place for integrated title buttons
        let title_width = if use_integrated_title_buttons
            && !native_macos_buttons
            && config.integrated_title_button_alignment == IntegratedTitleButtonAlignment::Right
        {
            let window_hide =
                parse_status_text(&config.tab_bar_style.window_hide, CellAttributes::default());
            let window_hide_hover = parse_status_text(
                &config.tab_bar_style.window_hide_hover,
                CellAttributes::default(),
            );

            let window_maximize = parse_status_text(
                &config.tab_bar_style.window_maximize,
                CellAttributes::default(),
            );
            let window_maximize_hover = parse_status_text(
                &config.tab_bar_style.window_maximize_hover,
                CellAttributes::default(),
            );
            let window_close = parse_status_text(
                &config.tab_bar_style.window_close,
                CellAttributes::default(),
            );
            let window_close_hover = parse_status_text(
                &config.tab_bar_style.window_close_hover,
                CellAttributes::default(),
            );

            let hide_len = window_hide.len().max(window_hide_hover.len());
            let maximize_len = window_maximize.len().max(window_maximize_hover.len());
            let close_len = window_close.len().max(window_close_hover.len());

            let mut width_to_reserve = 0;
            for button in &config.integrated_title_buttons {
                use IntegratedTitleButton as Button;
                let button_len = match button {
                    Button::Hide => hide_len,
                    Button::Maximize => maximize_len,
                    Button::Close => close_len,
                };
                width_to_reserve += button_len;
            }

            title_width.saturating_sub(width_to_reserve)
        } else {
            title_width
        };

        let status_space_available = title_width.saturating_sub(x);

        let mut right_status_line = parse_status_text(right_status, black_cell.attrs().clone());
        items.push(TabEntry {
            item: TabBarItem::RightStatus,
            title: right_status_line.clone(),
            right_title: None,
            agent_waiting: false,
            accent: None,
            zone: TabZone::Normal,
            group_idx: None,
            group_color: None,
            allocated_width_px: None,
            x,
            width: status_space_available,
        });

        while right_status_line.len() > status_space_available {
            right_status_line.remove_cell(0, SEQ_ZERO);
        }

        line.append_line(right_status_line, SEQ_ZERO);
        while line.len() < title_width {
            line.insert_cell(x, black_cell.clone(), title_width, SEQ_ZERO);
        }

        if use_integrated_title_buttons
            && !native_macos_buttons
            && config.integrated_title_button_alignment == IntegratedTitleButtonAlignment::Right
        {
            x = title_width;
            Self::integrated_title_buttons(mouse_x, &mut x, config, &mut items, &mut line, &colors);
        }

        Self {
            line,
            items,
            groups,
            zone_layout,
            next_progress_frame_due: has_indeterminate_progress.then(next_spinner_frame_due),
        }
    }

    pub fn compute_ui_items(&self, y: usize, cell_height: usize, cell_width: usize) -> Vec<UIItem> {
        let mut items = vec![];

        for entry in self.items.iter() {
            items.push(UIItem {
                x: entry.x * cell_width,
                width: entry.width * cell_width,
                y,
                height: cell_height,
                item_type: UIItemType::TabBar(entry.item),
            });
        }

        items
    }
}

pub fn parse_status_text(text: &str, default_cell: CellAttributes) -> Line {
    parse_status_text_impl(text, default_cell, None).0
}

fn parse_status_text_impl(
    text: &str,
    default_cell: CellAttributes,
    split_at: Option<ControlCode>,
) -> (Line, Option<Line>) {
    let mut pen = default_cell.clone();
    let mut cells = vec![];
    let mut left_cells = None;
    let mut ignoring = false;
    let mut print_buffer = String::new();

    fn flush_print(buf: &mut String, cells: &mut Vec<Cell>, pen: &CellAttributes) {
        for g in Graphemes::new(buf.as_str()) {
            let cell = Cell::new_grapheme(g, pen.clone(), None);
            let width = cell.width();
            cells.push(cell);
            for _ in 1..width {
                // Line/Screen expect double wide graphemes to be followed by a blank in
                // the next column position, otherwise we'll render incorrectly
                cells.push(Cell::blank_with_attrs(pen.clone()));
            }
        }
        buf.clear();
    }

    let mut parser = Parser::new();
    parser.parse(text.as_bytes(), |action| {
        if ignoring {
            // A CR/LF ends the single visible line, but the U+001F separator
            // still starts the floating suffix. Resume collecting after it
            // rather than dropping the suffix from a multi-line title.
            if let Action::Control(c) = action {
                if split_at == Some(c) && left_cells.is_none() {
                    left_cells = Some(std::mem::take(&mut cells));
                    ignoring = false;
                }
            }
            return;
        }
        match action {
            Action::Print(c) => print_buffer.push(c),
            Action::PrintString(s) => print_buffer.push_str(&s),
            Action::Control(c) => {
                flush_print(&mut print_buffer, &mut cells, &pen);
                if split_at == Some(c) && left_cells.is_none() {
                    left_cells = Some(std::mem::take(&mut cells));
                }
                match c {
                    ControlCode::CarriageReturn | ControlCode::LineFeed => {
                        ignoring = true;
                    }
                    _ => {}
                }
            }
            Action::CSI(csi) => {
                flush_print(&mut print_buffer, &mut cells, &pen);
                match csi {
                    CSI::Sgr(sgr) => match sgr {
                        Sgr::Reset => pen = default_cell.clone(),
                        Sgr::Intensity(i) => {
                            pen.set_intensity(i);
                        }
                        Sgr::Underline(u) => {
                            pen.set_underline(u);
                        }
                        Sgr::Overline(o) => {
                            pen.set_overline(o);
                        }
                        Sgr::VerticalAlign(o) => {
                            pen.set_vertical_align(o);
                        }
                        Sgr::Blink(b) => {
                            pen.set_blink(b);
                        }
                        Sgr::Italic(i) => {
                            pen.set_italic(i);
                        }
                        Sgr::Inverse(inverse) => {
                            pen.set_reverse(inverse);
                        }
                        Sgr::Invisible(invis) => {
                            pen.set_invisible(invis);
                        }
                        Sgr::StrikeThrough(strike) => {
                            pen.set_strikethrough(strike);
                        }
                        Sgr::Foreground(col) => {
                            if let ColorSpec::Default = col {
                                pen.set_foreground(default_cell.foreground());
                            } else {
                                pen.set_foreground(col);
                            }
                        }
                        Sgr::Background(col) => {
                            if let ColorSpec::Default = col {
                                pen.set_background(default_cell.background());
                            } else {
                                pen.set_background(col);
                            }
                        }
                        Sgr::UnderlineColor(col) => {
                            pen.set_underline_color(col);
                        }
                        Sgr::Font(_) => {}
                    },
                    _ => {}
                }
            }
            Action::OperatingSystemCommand(_)
            | Action::DeviceControl(_)
            | Action::Esc(_)
            | Action::KittyImage(_)
            | Action::XtGetTcap(_)
            | Action::Sixel(_) => {
                flush_print(&mut print_buffer, &mut cells, &pen);
            }
        }
    });
    flush_print(&mut print_buffer, &mut cells, &pen);
    let line = Line::from_cells(cells, SEQ_ZERO);
    match left_cells {
        Some(left) => (Line::from_cells(left, SEQ_ZERO), Some(line)),
        None => (line, None),
    }
}
