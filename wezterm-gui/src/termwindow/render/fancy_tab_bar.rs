use crate::color::LinearRgba;
use crate::customglyph::*;
use crate::quad::QuadTrait;
use crate::tabbar::{
    fancy_tab_metrics, group_chip_contrast_fg, parse_status_text, FancyTabMetrics, TabBarItem,
    TabEntry,
};
use crate::termwindow::box_model::*;
use crate::termwindow::mouseevent::TabSlot;
use crate::termwindow::render::corners::*;

use crate::termwindow::render::window_buttons::window_button_element;
use crate::termwindow::{RenderState, TabDragKind, UIItem, UIItemType};
use crate::utilsprites::RenderMetrics;
use config::{Dimension, DimensionContext, TabBarColors};
use mux::Mux;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use wezterm_font::{ClearShapeCache, LoadedFont};
use wezterm_term::color::{ColorAttribute, ColorPalette};
use wezterm_term::{CellAttributes, Line};
use window::color::SrgbaTuple;
use window::{IntegratedTitleButtonAlignment, RectF, WindowOps};

/// Half a stroke in from the near edge / far edge of a corner glyph, so a
/// stroke of `line_width` lands inside the tab's border pixels.
const NEAR: BlockCoord = BlockCoord::FracWithOffset(0, 1, LineScale::Div(2));
const FAR: BlockCoord = BlockCoord::FracWithOffset(1, 1, LineScale::Div(-2));

const TOP_LEFT_ARC: &[Poly] = &[Poly {
    path: &[
        PolyCommand::MoveTo(NEAR, BlockCoord::One),
        PolyCommand::QuadTo {
            control: (NEAR, NEAR),
            to: (BlockCoord::One, NEAR),
        },
    ],
    intensity: BlockAlpha::Full,
    style: PolyStyle::Outline,
}];

const TOP_RIGHT_ARC: &[Poly] = &[Poly {
    path: &[
        PolyCommand::MoveTo(BlockCoord::Zero, NEAR),
        PolyCommand::QuadTo {
            control: (FAR, NEAR),
            to: (FAR, BlockCoord::One),
        },
    ],
    intensity: BlockAlpha::Full,
    style: PolyStyle::Outline,
}];

const BOTTOM_LEFT_ARC: &[Poly] = &[Poly {
    path: &[
        PolyCommand::MoveTo(NEAR, BlockCoord::Zero),
        PolyCommand::QuadTo {
            control: (NEAR, FAR),
            to: (BlockCoord::One, FAR),
        },
    ],
    intensity: BlockAlpha::Full,
    style: PolyStyle::Outline,
}];

const BOTTOM_RIGHT_ARC: &[Poly] = &[Poly {
    path: &[
        PolyCommand::MoveTo(BlockCoord::Zero, FAR),
        PolyCommand::QuadTo {
            control: (FAR, FAR),
            to: (FAR, BlockCoord::Zero),
        },
    ],
    intensity: BlockAlpha::Full,
    style: PolyStyle::Outline,
}];

/// Opacity of the waiting glow rings, innermost first.
const GLOW_ALPHA: [f32; 3] = [0.5, 0.26, 0.12];
/// Above the tab bar (zindex 10 + children), below modal overlays (100).
const DECORATION_ZINDEX: i8 = 20;
/// Z-index boost applied to the tab element being dragged so it glides over
/// sibling tabs (11..=12) and sibling decorations (20) while staying below
/// modal overlays (100).
const DRAGGED_TAB_ZINDEX_OFFSET: i8 = 11;
/// Above the dragged tab (zindex 22..=23), below modal overlays (100).
const DRAGGED_DECORATION_ZINDEX: i8 = 25;
/// Corner radius of every tab, as a fraction of the title font's cell
/// height (same radius on both axes, so the corners are circular).
const TAB_CORNER_RADIUS_CELLS: f32 = 0.40;
/// Radius of the flare where the active tab's door meets the separator,
/// as a fraction of the title font's cell height.
const TAB_DOOR_FLARE_CELLS: f32 = 0.30;

/// Color for the vertical divider between tab bar zones (Pinned / Normal /
/// Shelved). Blended from `inactive_tab_edge` toward `inactive_tab.fg_color` so
/// zone boundaries read a clear tier stronger than ordinary intra-zone tab
/// borders on both dark and light themes without competing with tab accents.
fn zone_divider_color(colors: &TabBarColors) -> LinearRgba {
    let edge: SrgbaTuple = colors.inactive_tab_edge().into();
    let fg: SrgbaTuple = colors.inactive_tab().fg_color.into();
    edge.interpolate(fg, 0.65).to_linear()
}

/// Geometry of a centered vertical zone divider inside `bounds`.
fn zone_divider_rect(bounds: RectF, div_x: f32, scale: f32) -> RectF {
    let divider_w = (2. * scale).round().max(2.);
    let divider_h = (bounds.height() * 0.72)
        .round()
        .max(8.)
        .min(bounds.height());
    let divider_x = bounds.min_x() + div_x - (divider_w * 0.5).floor();
    let divider_y = bounds.min_y() + ((bounds.height() - divider_h) * 0.5).round();
    euclid::rect(divider_x, divider_y, divider_w, divider_h)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DecoCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl DecoCorner {
    fn poly(self) -> &'static [Poly] {
        match self {
            Self::TopLeft => TOP_LEFT_ARC,
            Self::TopRight => TOP_RIGHT_ARC,
            Self::BottomLeft => BOTTOM_LEFT_ARC,
            Self::BottomRight => BOTTOM_RIGHT_ARC,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Deco {
    Rect {
        rect: RectF,
        color: LinearRgba,
    },
    Arc {
        corner: DecoCorner,
        rect: RectF,
        line_width: f32,
        color: LinearRgba,
        /// Fill inside the arc. When known, the arc is painted as a filled
        /// quarter disc in `color` with a disc of `inner` inset by
        /// `line_width` on top: both edges are antialiased fills, so the arc
        /// matches the straight strokes. Without it the arc is stroked.
        inner: Option<LinearRgba>,
    },
}

/// (width, height) of each rounded corner; (0, 0) for a square corner.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct CornerSizes {
    top_left: (f32, f32),
    top_right: (f32, f32),
    bottom_left: (f32, f32),
    bottom_right: (f32, f32),
}

impl CornerSizes {
    fn from_pixel(corners: Option<&PixelCorners>) -> Self {
        fn size(p: &PixelSizedPoly) -> (f32, f32) {
            if p.poly.is_empty() || p.width <= 0. || p.height <= 0. {
                (0., 0.)
            } else {
                (p.width, p.height)
            }
        }
        match corners {
            Some(c) => Self {
                top_left: size(&c.top_left),
                top_right: size(&c.top_right),
                bottom_left: size(&c.bottom_left),
                bottom_right: size(&c.bottom_right),
            },
            None => Self::default(),
        }
    }

    /// Concentric corners for a ring `by` pixels outside this one.
    fn grow(self, by: f32) -> Self {
        fn g(c: (f32, f32), by: f32) -> (f32, f32) {
            if c.0 > 0. && c.1 > 0. {
                (c.0 + by, c.1 + by)
            } else {
                (0., 0.)
            }
        }
        Self {
            top_left: g(self.top_left, by),
            top_right: g(self.top_right, by),
            bottom_left: g(self.bottom_left, by),
            bottom_right: g(self.bottom_right, by),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TabGeom {
    active: bool,
    waiting: bool,
    dragged: bool,
    /// The tab's border rect.
    rect: RectF,
    corners: CornerSizes,
    /// The tab's current fill (hover-aware), when it is a plain color.
    fill: Option<LinearRgba>,
    /// Accent declared by format-tab-title (U+001D); colors the separator
    /// and door while this tab is active.
    accent: Option<LinearRgba>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DecoStyle {
    /// Separator and active-door color; None disables both.
    active_edge: Option<LinearRgba>,
    waiting_edge: LinearRgba,
    glow: LinearRgba,
    /// Stroke width of the waiting ring.
    line: f32,
    /// Stroke width of the separator and the active door.
    edge_line: f32,
    /// Width of one glow ring.
    ring: f32,
    /// Height of the waiting indicator bar.
    lamp: f32,
    /// Inner radius of the flare that bends the separator up into the
    /// active door's posts, outside the tab; 0 for a square join.
    flare: f32,
    at_bottom: bool,
}

/// How the active door meets the separator on one side.
#[derive(Debug, Clone, Copy, PartialEq)]
struct DoorFoot {
    /// The square holding the flare: a quarter ring one stroke wide whose
    /// ends are flush with the separator and the post. None when the flare
    /// does not fit inside the bar (a tab at the window edge), which keeps
    /// a square join.
    flare: Option<(DecoCorner, RectF)>,
    /// Where the separator stops (left side) or starts (right side).
    separator_x: f32,
    /// Where the post stops on the separator side.
    post_end: f32,
}

/// The left and right feet of the active door. The flare opens outwards,
/// the way Chrome's tab outline rises from the toolbar line: the arc is
/// centered outside the tab, away from the content, so the separator's
/// inner edge curves up into the post's outer edge.
fn door_feet(bar: RectF, r: RectF, style: &DecoStyle) -> [DoorFoot; 2] {
    let line = style.edge_line;
    let f = style.flare.min((r.height() / 2.).floor()).max(0.).round();
    let size = f + line;
    let at_bottom = style.at_bottom;
    // The square's edge facing away from the content.
    let sq_y = if at_bottom {
        bar.min_y()
    } else {
        bar.max_y() - size
    };
    let (left_corner, right_corner) = if at_bottom {
        (DecoCorner::TopRight, DecoCorner::TopLeft)
    } else {
        (DecoCorner::BottomRight, DecoCorner::BottomLeft)
    };
    let square_post_end = if at_bottom { sq_y + size } else { sq_y };
    let plain_post_end = if at_bottom { bar.min_y() } else { bar.max_y() };
    let foot = |corner: DecoCorner, sq_x: f32, plain_x: f32, flare_x: f32| {
        let sq = euclid::rect(sq_x, sq_y, size, size);
        if f >= 1. && bar.contains_rect(&sq) {
            DoorFoot {
                flare: Some((corner, sq)),
                separator_x: flare_x,
                post_end: square_post_end,
            }
        } else {
            DoorFoot {
                flare: None,
                separator_x: plain_x,
                post_end: plain_post_end,
            }
        }
    };
    [
        foot(left_corner, r.min_x() - f, r.min_x() + line, r.min_x() - f),
        foot(
            right_corner,
            r.max_x() - line,
            r.max_x() - line,
            r.max_x() + f,
        ),
    ]
}

/// How far the door's post must be cut back from the tab's near edge to
/// stop at `post_end`.
fn post_trim(r: RectF, post_end: f32, at_bottom: bool) -> f32 {
    if at_bottom {
        (post_end - r.min_y()).max(0.)
    } else {
        (r.max_y() - post_end).max(0.)
    }
}

fn push_rect(out: &mut Vec<Deco>, rect: RectF, color: LinearRgba) {
    if rect.width() > 0. && rect.height() > 0. {
        out.push(Deco::Rect { rect, color });
    }
}

/// Stroke the outline of `r`, rounded where `corners` says so. An open side
/// is skipped and its corners are treated as square, so the side strokes
/// run all the way to it, less `near_trim` (left post, right post) where
/// the door's posts end at a flare.
/// `inner` is the fill inside the outline (see `Deco::Arc`).
fn push_outline(
    out: &mut Vec<Deco>,
    r: RectF,
    corners: CornerSizes,
    line: f32,
    color: LinearRgba,
    inner: Option<LinearRgba>,
    open_top: bool,
    open_bottom: bool,
    near_trim: (f32, f32),
) {
    let zero = (0., 0.);
    let tl = if open_top { zero } else { corners.top_left };
    let tr = if open_top { zero } else { corners.top_right };
    let bl = if open_bottom {
        zero
    } else {
        corners.bottom_left
    };
    let br = if open_bottom {
        zero
    } else {
        corners.bottom_right
    };
    let trim = |side: f32, open: bool| if open { side } else { 0. };
    let (left_top, left_bottom) = (trim(near_trim.0, open_top), trim(near_trim.0, open_bottom));
    let (right_top, right_bottom) = (trim(near_trim.1, open_top), trim(near_trim.1, open_bottom));

    push_rect(
        out,
        euclid::rect(
            r.min_x(),
            r.min_y() + tl.1 + left_top,
            line,
            r.height() - tl.1 - bl.1 - left_top - left_bottom,
        ),
        color,
    );
    push_rect(
        out,
        euclid::rect(
            r.max_x() - line,
            r.min_y() + tr.1 + right_top,
            line,
            r.height() - tr.1 - br.1 - right_top - right_bottom,
        ),
        color,
    );
    if !open_top {
        push_rect(
            out,
            euclid::rect(r.min_x() + tl.0, r.min_y(), r.width() - tl.0 - tr.0, line),
            color,
        );
    }
    if !open_bottom {
        push_rect(
            out,
            euclid::rect(
                r.min_x() + bl.0,
                r.max_y() - line,
                r.width() - bl.0 - br.0,
                line,
            ),
            color,
        );
    }
    for (corner, size, origin) in [
        (DecoCorner::TopLeft, tl, (r.min_x(), r.min_y())),
        (DecoCorner::TopRight, tr, (r.max_x() - tr.0, r.min_y())),
        (DecoCorner::BottomLeft, bl, (r.min_x(), r.max_y() - bl.1)),
        (
            DecoCorner::BottomRight,
            br,
            (r.max_x() - br.0, r.max_y() - br.1),
        ),
    ] {
        if size.0 > 0. && size.1 > 0. {
            out.push(Deco::Arc {
                corner,
                rect: euclid::rect(origin.0, origin.1, size.0, size.1),
                line_width: line,
                color,
                inner,
            });
        }
    }
}

/// Lay out the tab bar decorations in paint order: waiting glow, separator,
/// active door and waiting rings, indicator bars.
///
/// Decorations belonging to a tab currently being dragged are returned in the
/// second vector so they can be painted on `DRAGGED_DECORATION_ZINDEX` above
/// the elevated tab element, while sibling decorations stay on
/// `DECORATION_ZINDEX` underneath it.
///
/// The "far" edge of a tab faces away from the terminal content (the top
/// edge for a top tab bar); the separator runs along the bar's near edge.
fn tab_bar_decorations_layered(
    bar: RectF,
    tabs: &[TabGeom],
    style: &DecoStyle,
) -> (Vec<Deco>, Vec<Deco>) {
    let mut base = vec![];
    let mut dragged = vec![];
    let at_bottom = style.at_bottom;
    let line = style.line;

    // Glow: concentric rings outside the far edge and both sides, open on
    // the near edge. Only as many rings as fit between the tab and the bar.
    for tab in tabs.iter().filter(|t| t.waiting) {
        let out = if tab.dragged { &mut dragged } else { &mut base };
        let r = tab.rect;
        let room = if at_bottom {
            bar.max_y() - r.max_y()
        } else {
            r.min_y() - bar.min_y()
        };
        let rings = ((room / style.ring).floor().max(0.) as usize).min(GLOW_ALPHA.len());
        for (i, alpha) in GLOW_ALPHA.iter().take(rings).enumerate() {
            let off = style.ring * (i + 1) as f32;
            let top = if at_bottom {
                r.min_y()
            } else {
                r.min_y() - off
            };
            let grect = euclid::rect(r.min_x() - off, top, r.width() + 2. * off, r.height() + off);
            let mut ring = vec![];
            push_outline(
                &mut ring,
                grect,
                tab.corners.grow(off),
                style.ring,
                style.glow.mul_alpha(*alpha),
                None,
                at_bottom,
                !at_bottom,
                (0., 0.),
            );
            for deco in ring {
                match deco {
                    Deco::Rect { rect, color } => {
                        if let Some(rect) = rect.intersection(&bar) {
                            push_rect(out, rect, color);
                        }
                    }
                    arc => out.push(arc),
                }
            }
        }
    }

    if let Some(default_edge) = style.active_edge {
        let line = style.edge_line;
        let active = tabs.iter().find(|t| t.active);
        // The active tab's accent colors the whole separator, tying the
        // content area to the selected tab. While that tab waits for input
        // the separator takes the waiting color with the door, so the line
        // has no seam where it bends into the door.
        let edge = match active {
            Some(a) if a.waiting => style.waiting_edge,
            _ => active.and_then(|a| a.accent).unwrap_or(default_edge),
        };
        let y = if at_bottom {
            bar.min_y()
        } else {
            bar.max_y() - line
        };
        match active {
            Some(a) => {
                let r = a.rect;
                let door = if a.waiting { style.waiting_edge } else { edge };
                let [left, right] = door_feet(bar, r, style);
                // The separator stops where a flare takes over, or at the
                // door's posts for a square join.
                push_rect(
                    &mut base,
                    euclid::rect(bar.min_x(), y, left.separator_x - bar.min_x(), line),
                    edge,
                );
                push_rect(
                    &mut base,
                    euclid::rect(right.separator_x, y, bar.max_x() - right.separator_x, line),
                    edge,
                );
                let foot_out = if a.dragged { &mut dragged } else { &mut base };
                // If the tab does not reach the foot, extend the door posts
                // to it.
                for (x, foot) in [(r.min_x(), left), (r.max_x() - line, right)] {
                    let (from, to) = if at_bottom {
                        (foot.post_end, r.min_y())
                    } else {
                        (r.max_y(), foot.post_end)
                    };
                    push_rect(foot_out, euclid::rect(x, from, line, to - from), door);
                }
                // Flares: the separator bends up into each post along a
                // quarter ring centered outside the tab.
                for (corner, rect) in left.flare.into_iter().chain(right.flare) {
                    foot_out.push(Deco::Arc {
                        corner,
                        rect,
                        line_width: line,
                        color: door,
                        inner: None,
                    });
                }
            }
            None => push_rect(
                &mut base,
                euclid::rect(bar.min_x(), y, bar.width(), line),
                edge,
            ),
        }
    }

    for tab in tabs {
        let out = if tab.dragged { &mut dragged } else { &mut base };
        match (tab.active, style.active_edge) {
            (true, Some(edge)) => {
                let color = if tab.waiting {
                    style.waiting_edge
                } else {
                    tab.accent.unwrap_or(edge)
                };
                let [left, right] = door_feet(bar, tab.rect, style);
                push_outline(
                    out,
                    tab.rect,
                    tab.corners,
                    style.edge_line,
                    color,
                    tab.fill,
                    at_bottom,
                    !at_bottom,
                    (
                        post_trim(tab.rect, left.post_end, at_bottom),
                        post_trim(tab.rect, right.post_end, at_bottom),
                    ),
                );
            }
            _ if tab.waiting => push_outline(
                out,
                tab.rect,
                tab.corners,
                line,
                style.waiting_edge,
                tab.fill,
                false,
                false,
                (0., 0.),
            ),
            _ => {}
        }
    }

    for tab in tabs.iter().filter(|t| t.waiting) {
        let out = if tab.dragged { &mut dragged } else { &mut base };
        let r = tab.rect;
        let c = tab.corners;
        let lamp = if at_bottom {
            euclid::rect(
                r.min_x() + c.bottom_left.0,
                r.max_y() - style.lamp,
                r.width() - c.bottom_left.0 - c.bottom_right.0,
                style.lamp,
            )
        } else {
            euclid::rect(
                r.min_x() + c.top_left.0,
                r.min_y(),
                r.width() - c.top_left.0 - c.top_right.0,
                style.lamp,
            )
        };
        push_rect(out, lamp, style.glow);
    }

    (base, dragged)
}

#[cfg(test)]
fn tab_bar_decorations(bar: RectF, tabs: &[TabGeom], style: &DecoStyle) -> Vec<Deco> {
    let (mut base, dragged) = tab_bar_decorations_layered(bar, tabs, style);
    base.extend(dragged);
    base
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GroupChipSlot {
    pub group_idx: usize,
    pub min_x: f32,
    pub max_x: f32,
}

#[derive(Debug, Clone)]
enum FancyDragVisual {
    Tab {
        tab_idx: usize,
        dx: f32,
    },
    Group {
        group_idx: usize,
        member_tabs: HashSet<usize>,
        dx: f32,
    },
}

/// Geometry of a continuous far-edge accent bar spanning an expanded tab group
/// (from the group header chip to its rightmost visible member tab).
fn group_rail_rect(bar: RectF, min_x: f32, max_x: f32, at_bottom: bool, scale: f32) -> RectF {
    let rail_h = (2.5 * scale).round().max(2.);
    let y = if at_bottom {
        bar.max_y() - rail_h
    } else {
        bar.min_y()
    };
    euclid::rect(min_x, y, (max_x - min_x).max(0.), rail_h)
}

fn collect_tab_geoms(
    element: &ComputedElement,
    dragged_tab: Option<usize>,
    dragged_group: Option<usize>,
    tab_info: &dyn Fn(usize) -> (bool, Option<LinearRgba>, Option<usize>),
    group_info: &dyn Fn(usize) -> Option<(bool, LinearRgba, bool)>,
    fill: &dyn Fn(&ComputedElement) -> Option<LinearRgba>,
    out_tabs: &mut Vec<TabGeom>,
    group_spans: &mut HashMap<usize, (f32, f32, LinearRgba, bool)>,
) {
    match &element.item_type {
        Some(UIItemType::TabBar(TabBarItem::Tab { tab_idx, active })) => {
            // The first match is the tab itself; its right-floated suffix reuses
            // the same item type, so do not descend any further.
            let (waiting, accent, group_idx) = tab_info(*tab_idx);
            let dragged = dragged_tab == Some(*tab_idx)
                || (group_idx.is_some() && group_idx == dragged_group);
            out_tabs.push(TabGeom {
                active: *active,
                waiting,
                dragged,
                rect: element.border_rect,
                corners: CornerSizes::from_pixel(element.border_corners.as_ref()),
                fill: fill(element),
                accent,
            });
            if let Some(g_idx) = group_idx {
                if let Some((_waiting, color, collapsed)) = group_info(g_idx) {
                    if !collapsed {
                        let entry = group_spans.entry(g_idx).or_insert((
                            element.border_rect.min_x(),
                            element.border_rect.max_x(),
                            color,
                            dragged_group == Some(g_idx),
                        ));
                        entry.0 = entry.0.min(element.border_rect.min_x());
                        entry.1 = entry.1.max(element.border_rect.max_x());
                    }
                }
            }
            return;
        }
        Some(UIItemType::TabBar(TabBarItem::TabGroup { group_idx })) => {
            if let Some((waiting, color, collapsed)) = group_info(*group_idx) {
                let dragged = dragged_group == Some(*group_idx);
                if collapsed && waiting {
                    // Collapsed group chip with waiting agent gets the same
                    // waiting ring / lamp / glow as a waiting tab.
                    out_tabs.push(TabGeom {
                        active: false,
                        waiting: true,
                        dragged,
                        rect: element.border_rect,
                        corners: CornerSizes::from_pixel(element.border_corners.as_ref()),
                        fill: fill(element),
                        accent: None,
                    });
                } else if !collapsed {
                    let entry = group_spans.entry(*group_idx).or_insert((
                        element.border_rect.min_x(),
                        element.border_rect.max_x(),
                        color,
                        dragged,
                    ));
                    entry.0 = entry.0.min(element.border_rect.min_x());
                    entry.1 = entry.1.max(element.border_rect.max_x());
                }
            }
            return;
        }
        _ => {}
    }
    if let ComputedElementContent::Children(kids) = &element.content {
        for kid in kids {
            collect_tab_geoms(
                kid,
                dragged_tab,
                dragged_group,
                tab_info,
                group_info,
                fill,
                out_tabs,
                group_spans,
            );
        }
    }
}

pub(crate) fn collect_fancy_tab_slots(element: &ComputedElement) -> Vec<TabSlot> {
    fn walk(element: &ComputedElement, out: &mut Vec<TabSlot>) {
        if let Some(UIItemType::TabBar(TabBarItem::Tab { tab_idx, .. })) = &element.item_type {
            out.push(TabSlot {
                tab_idx: *tab_idx,
                min_x: element.border_rect.min_x(),
                max_x: element.border_rect.max_x(),
            });
            return;
        }
        if let ComputedElementContent::Children(kids) = &element.content {
            for kid in kids {
                walk(kid, out);
            }
        }
    }
    let mut out = vec![];
    walk(element, &mut out);
    out
}

pub(crate) fn collect_fancy_group_chips(element: &ComputedElement) -> Vec<GroupChipSlot> {
    fn walk(element: &ComputedElement, out: &mut Vec<GroupChipSlot>) {
        if let Some(UIItemType::TabBar(TabBarItem::TabGroup { group_idx })) = &element.item_type {
            out.push(GroupChipSlot {
                group_idx: *group_idx,
                min_x: element.border_rect.min_x(),
                max_x: element.border_rect.max_x(),
            });
            return;
        }
        if let ComputedElementContent::Children(kids) = &element.content {
            for kid in kids {
                walk(kid, out);
            }
        }
    }
    let mut out = vec![];
    walk(element, &mut out);
    out
}

fn apply_tab_drag_to_element(element: &mut ComputedElement, dragged_idx: usize, dx: f32) -> bool {
    if let Some(UIItemType::TabBar(TabBarItem::Tab { tab_idx, .. })) = &element.item_type {
        if *tab_idx == dragged_idx {
            if dx != 0. {
                element.translate(euclid::vec2(dx, 0.));
            }
            element.offset_zindex(DRAGGED_TAB_ZINDEX_OFFSET);
            return true;
        }
        return false;
    }
    if let ComputedElementContent::Children(kids) = &mut element.content {
        for kid in kids {
            if apply_tab_drag_to_element(kid, dragged_idx, dx) {
                return true;
            }
        }
    }
    false
}

fn apply_group_drag_to_element(
    element: &mut ComputedElement,
    dragged_group: usize,
    member_tabs: &HashSet<usize>,
    dx: f32,
) {
    let matches = match &element.item_type {
        Some(UIItemType::TabBar(TabBarItem::TabGroup { group_idx })) => {
            *group_idx == dragged_group
        }
        Some(UIItemType::TabBar(TabBarItem::Tab { tab_idx, .. })) => member_tabs.contains(tab_idx),
        _ => false,
    };
    if matches {
        if dx != 0. {
            element.translate(euclid::vec2(dx, 0.));
        }
        element.offset_zindex(DRAGGED_TAB_ZINDEX_OFFSET);
        return;
    }
    if let ComputedElementContent::Children(kids) = &mut element.content {
        for kid in kids {
            apply_group_drag_to_element(kid, dragged_group, member_tabs, dx);
        }
    }
}

impl DecoCorner {
    fn filled_poly(self) -> &'static [Poly] {
        match self {
            Self::TopLeft => TOP_LEFT_ROUNDED_CORNER,
            Self::TopRight => TOP_RIGHT_ROUNDED_CORNER,
            Self::BottomLeft => BOTTOM_LEFT_ROUNDED_CORNER,
            Self::BottomRight => BOTTOM_RIGHT_ROUNDED_CORNER,
        }
    }

    /// The quad of the concentric disc `inset` pixels inside the one that
    /// fills `rect`. The filled corner glyphs center their disc on the rect
    /// corner facing the tab body (TOP_LEFT_ROUNDED_CORNER on its bottom
    /// right, and so on), so the smaller quad keeps that corner and the
    /// ring has the same thickness all the way around.
    fn inset(self, rect: RectF, inset: f32) -> RectF {
        let w = (rect.width() - inset).max(0.);
        let h = (rect.height() - inset).max(0.);
        let (x, y) = match self {
            Self::TopLeft => (rect.max_x() - w, rect.max_y() - h),
            Self::TopRight => (rect.min_x(), rect.max_y() - h),
            Self::BottomLeft => (rect.max_x() - w, rect.min_y()),
            Self::BottomRight => (rect.min_x(), rect.min_y()),
        };
        euclid::rect(x, y, w, h)
    }
}

const X_BUTTON: &[Poly] = &[
    Poly {
        path: &[
            PolyCommand::MoveTo(BlockCoord::One, BlockCoord::Zero),
            PolyCommand::LineTo(BlockCoord::Zero, BlockCoord::One),
        ],
        intensity: BlockAlpha::Full,
        style: PolyStyle::Outline,
    },
    Poly {
        path: &[
            PolyCommand::MoveTo(BlockCoord::Zero, BlockCoord::Zero),
            PolyCommand::LineTo(BlockCoord::One, BlockCoord::One),
        ],
        intensity: BlockAlpha::Full,
        style: PolyStyle::Outline,
    },
];

const PLUS_BUTTON: &[Poly] = &[
    Poly {
        path: &[
            PolyCommand::MoveTo(BlockCoord::Frac(1, 2), BlockCoord::Zero),
            PolyCommand::LineTo(BlockCoord::Frac(1, 2), BlockCoord::One),
        ],
        intensity: BlockAlpha::Full,
        style: PolyStyle::Outline,
    },
    Poly {
        path: &[
            PolyCommand::MoveTo(BlockCoord::Zero, BlockCoord::Frac(1, 2)),
            PolyCommand::LineTo(BlockCoord::One, BlockCoord::Frac(1, 2)),
        ],
        intensity: BlockAlpha::Full,
        style: PolyStyle::Outline,
    },
];

pub(crate) struct StatusWidthCache {
    left: String,
    right: String,
    client_width: f32,
    font: std::rc::Weak<LoadedFont>,
    shape_generation: usize,
    sizes: (f32, f32),
}

impl crate::TermWindow {
    pub fn invalidate_fancy_tab_bar(&mut self) {
        self.fancy_tab_bar.take();
    }

    pub(crate) fn fancy_bar_metrics(
        &self,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        palette: &ColorPalette,
        client_width: f32,
        tab_count: usize,
    ) -> FancyTabMetrics {
        let measure_status = |text: &str| {
            let line = parse_status_text(text, CellAttributes::default());
            if line.len() == 0 {
                return 0.;
            }
            let element = status_element(font, &line, palette);
            self.measure_bar_element(&element, metrics, client_width)
                .unwrap_or_else(|| (line.len() as f32 + 0.5) * metrics.cell_size.width as f32)
                .ceil()
        };
        let cached = self.fancy_status_widths.borrow();
        let status_sizes = cached
            .as_ref()
            .filter(|entry| {
                entry.left == self.left_status
                    && entry.right == self.right_status
                    && entry.shape_generation == self.shape_generation
                    && entry.client_width == client_width
                    && entry.font.ptr_eq(&Rc::downgrade(font))
            })
            .map(|entry| entry.sizes);
        drop(cached);
        let status_sizes = status_sizes.unwrap_or_else(|| {
            let sizes = (
                measure_status(&self.left_status),
                measure_status(&self.right_status),
            );
            if self.render_state.is_some() && self.window.is_some() {
                self.fancy_status_widths.replace(Some(StatusWidthCache {
                    left: self.left_status.clone(),
                    right: self.right_status.clone(),
                    client_width,
                    font: Rc::downgrade(font),
                    shape_generation: self.shape_generation,
                    sizes,
                }));
            }
            sizes
        });
        fancy_tab_metrics(
            &self.config,
            metrics,
            self.dimensions.dpi as f32,
            client_width,
            status_sizes,
            if self.config.show_tabs_in_tab_bar {
                tab_count
            } else {
                0
            },
            self.window_state.contains(window::WindowState::FULL_SCREEN),
        )
    }

    pub(crate) fn measure_tab_suffix(
        &self,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        line: &Line,
        palette: &ColorPalette,
        client_width: f32,
    ) -> f32 {
        self.measure_bar_element(
            &Element::with_line(font, line, palette),
            metrics,
            client_width,
        )
        .unwrap_or_else(|| line.len() as f32 * metrics.cell_size.width as f32)
        .ceil()
    }

    fn measure_bar_element(
        &self,
        element: &Element,
        metrics: &RenderMetrics,
        client_width: f32,
    ) -> Option<f32> {
        let gl_state = self.render_state.as_ref()?;
        self.window.as_ref()?;
        let context = LayoutContext {
            height: DimensionContext {
                dpi: self.dimensions.dpi as f32,
                pixel_max: self.dimensions.pixel_height as f32,
                pixel_cell: metrics.cell_size.height as f32,
            },
            width: DimensionContext {
                dpi: self.dimensions.dpi as f32,
                pixel_max: client_width,
                pixel_cell: metrics.cell_size.width as f32,
            },
            bounds: euclid::rect(0., 0., client_width, self.dimensions.pixel_height as f32),
            gl_state,
            metrics,
            zindex: 10,
        };
        match self.compute_element(&context, element) {
            Ok(computed) => Some(computed.bounds.width()),
            Err(err) => {
                if err.downcast_ref::<ClearShapeCache>().is_some() {
                    // Measuring may be the first shape operation to consume
                    // newly resolved fallback fonts. Keep the renderer's
                    // invalidation signal instead of caching the estimated
                    // width indefinitely after swallowing this error.
                    self.window
                        .as_ref()?
                        .notify(crate::termwindow::TermWindowNotif::InvalidateShapeCache);
                }
                None
            }
        }
    }

    pub fn build_fancy_tab_bar(&self, palette: &ColorPalette) -> anyhow::Result<ComputedElement> {
        let tab_bar_height = self.tab_bar_pixel_height()?;
        let font = self.fonts.title_font()?;
        let metrics = RenderMetrics::with_font_metrics(&font.metrics());
        let items = self.tab_bar.items();
        let border = self.get_os_border();
        let client_width = (self.dimensions.pixel_width as f32
            - (border.left + border.right).get() as f32)
            .max(0.);
        let tab_count = items
            .iter()
            .filter(|item| matches!(item.item, TabBarItem::Tab { .. }))
            .count();
        let layout = self.fancy_bar_metrics(&font, &metrics, palette, client_width, tab_count);
        let colors = self
            .config
            .colors
            .as_ref()
            .and_then(|c| c.tab_bar.as_ref())
            .cloned()
            .unwrap_or_else(TabBarColors::default);

        let mut left_status = vec![];
        let mut left_eles = vec![];
        let mut right_eles = vec![];
        let bar_colors = ElementColors {
            border: BorderColor::default(),
            bg: if self.focused.is_some() {
                self.config.window_frame.active_titlebar_bg
            } else {
                self.config.window_frame.inactive_titlebar_bg
            }
            .to_linear()
            .into(),
            text: if self.focused.is_some() {
                self.config.window_frame.active_titlebar_fg
            } else {
                self.config.window_frame.inactive_titlebar_fg
            }
            .to_linear()
            .into(),
        };
        let tab_vertical_alignment = if self.config.tab_bar_at_bottom {
            VerticalAlign::Top
        } else {
            VerticalAlign::Bottom
        };
        let border_width = layout.border_px;
        // Upstream sizes the rounded tab corners as half a cell in each
        // direction, which is an ellipse (cells are taller than wide) and
        // reads as a chamfer once the corner is outlined. Use one pixel
        // radius for both axes so the corners are circular.
        let corner_radius = Dimension::Pixels(
            (metrics.cell_size.height as f32 * TAB_CORNER_RADIUS_CELLS)
                .round()
                .max(2.),
        );

        let item_to_elem = |item: &TabEntry| -> Element {
            let element = Element::with_line(&font, &item.title, palette);

            let bg_color = item
                .title
                .get_cell(0)
                .and_then(|c| match c.attrs().background() {
                    ColorAttribute::Default => None,
                    col => Some(palette.resolve_bg(col)),
                });
            let fg_color = item
                .title
                .get_cell(0)
                .and_then(|c| match c.attrs().foreground() {
                    ColorAttribute::Default => None,
                    col => Some(palette.resolve_fg(col)),
                });

            let new_tab = colors.new_tab();
            let new_tab_hover = colors.new_tab_hover();
            let active_tab = colors.active_tab();
            let is_bottom = self.config.tab_bar_at_bottom;

            match item.item {
                TabBarItem::RightStatus | TabBarItem::LeftStatus | TabBarItem::None => {
                    let width = if item.item == TabBarItem::LeftStatus {
                        layout.left_status_px
                    } else {
                        layout.right_status_px
                    };
                    let mut element =
                        status_element(&font, &item.title, palette).colors(bar_colors.clone());
                    // Pin label width to allocation even if clipping a wide glyph
                    // leaves a little unused space at the end.
                    element.max_width = Some(Dimension::Pixels(width));
                    element.min_width = Some(Dimension::Pixels(
                        (width - (layout.cell_px * 0.5).floor()).max(0.),
                    ));
                    element
                }
                TabBarItem::NewTabButton => Element::new(
                    &font,
                    ElementContent::Poly {
                        line_width: metrics.underline_height.max(2),
                        poly: SizedPoly {
                            poly: PLUS_BUTTON,
                            width: Dimension::Pixels(metrics.cell_size.height as f32 / 2.),
                            height: Dimension::Pixels(metrics.cell_size.height as f32 / 2.),
                        },
                    },
                )
                .vertical_align(VerticalAlign::Middle)
                .item_type(UIItemType::TabBar(item.item.clone()))
                .margin(BoxDimension {
                    left: Dimension::Cells(0.5),
                    right: Dimension::Cells(0.),
                    top: Dimension::Cells(0.2),
                    bottom: Dimension::Cells(0.),
                })
                .padding(BoxDimension {
                    left: Dimension::Cells(0.5),
                    right: Dimension::Cells(0.5),
                    top: Dimension::Cells(0.2),
                    bottom: Dimension::Cells(0.25),
                })
                .border(BoxDimension::new(Dimension::Pixels(1.)))
                .colors(ElementColors {
                    border: BorderColor::default(),
                    bg: new_tab.bg_color.to_linear().into(),
                    text: new_tab.fg_color.to_linear().into(),
                })
                .hover_colors(Some(ElementColors {
                    border: BorderColor::default(),
                    bg: new_tab_hover.bg_color.to_linear().into(),
                    text: new_tab_hover.fg_color.to_linear().into(),
                })),
                TabBarItem::Tab { active, .. } if active => element
                    .vertical_align(tab_vertical_alignment)
                    .item_type(UIItemType::TabBar(item.item.clone()))
                    .margin(if is_bottom {
                        BoxDimension {
                            left: Dimension::Cells(0.),
                            right: Dimension::Cells(0.),
                            top: Dimension::Cells(0.),
                            bottom: Dimension::Cells(0.2),
                        }
                    } else {
                        BoxDimension {
                            left: Dimension::Cells(0.),
                            right: Dimension::Cells(0.),
                            top: Dimension::Cells(0.2),
                            bottom: Dimension::Cells(0.),
                        }
                    })
                    .padding(BoxDimension {
                        left: Dimension::Cells(0.5),
                        right: Dimension::Cells(0.5),
                        top: Dimension::Cells(0.25),
                        bottom: Dimension::Cells(0.25),
                    })
                    .border(BoxDimension::new(Dimension::Pixels(border_width)))
                    .border_corners(Some(if is_bottom {
                        Corners {
                            top_left: SizedPoly::none(),
                            top_right: SizedPoly::none(),
                            bottom_left: SizedPoly {
                                width: corner_radius,
                                height: corner_radius,
                                poly: BOTTOM_LEFT_ROUNDED_CORNER,
                            },
                            bottom_right: SizedPoly {
                                width: corner_radius,
                                height: corner_radius,
                                poly: BOTTOM_RIGHT_ROUNDED_CORNER,
                            },
                        }
                    } else {
                        Corners {
                            top_left: SizedPoly {
                                width: corner_radius,
                                height: corner_radius,
                                poly: TOP_LEFT_ROUNDED_CORNER,
                            },
                            top_right: SizedPoly {
                                width: corner_radius,
                                height: corner_radius,
                                poly: TOP_RIGHT_ROUNDED_CORNER,
                            },
                            bottom_left: SizedPoly::none(),
                            bottom_right: SizedPoly::none(),
                        }
                    }))
                    .colors(ElementColors {
                        // The active door and the waiting ring are stroked by
                        // paint_tab_bar_decorations. The element border keeps
                        // the fill color: rounded corners are filled quarter
                        // discs in the border color, so a colored border would
                        // turn them into solid blobs.
                        border: BorderColor::new(
                            bg_color
                                .unwrap_or_else(|| active_tab.bg_color.into())
                                .to_linear(),
                        ),
                        bg: bg_color
                            .unwrap_or_else(|| active_tab.bg_color.into())
                            .to_linear()
                            .into(),
                        text: fg_color
                            .unwrap_or_else(|| active_tab.fg_color.into())
                            .to_linear()
                            .into(),
                    }),
                TabBarItem::Tab { .. } => element
                    .vertical_align(tab_vertical_alignment)
                    .item_type(UIItemType::TabBar(item.item.clone()))
                    .margin(if is_bottom {
                        BoxDimension {
                            left: Dimension::Cells(0.),
                            right: Dimension::Cells(0.),
                            top: Dimension::Cells(0.),
                            bottom: Dimension::Cells(0.2),
                        }
                    } else {
                        BoxDimension {
                            left: Dimension::Cells(0.),
                            right: Dimension::Cells(0.),
                            top: Dimension::Cells(0.2),
                            bottom: Dimension::Cells(0.),
                        }
                    })
                    .padding(BoxDimension {
                        left: Dimension::Cells(0.5),
                        right: Dimension::Cells(0.5),
                        top: Dimension::Cells(0.25),
                        bottom: Dimension::Cells(0.25),
                    })
                    .border(BoxDimension::new(Dimension::Pixels(border_width)))
                    .border_corners(Some(if is_bottom {
                        Corners {
                            top_left: SizedPoly {
                                width: Dimension::Cells(0.),
                                height: Dimension::Cells(0.33),
                                poly: &[],
                            },
                            top_right: SizedPoly {
                                width: Dimension::Cells(0.),
                                height: Dimension::Cells(0.33),
                                poly: &[],
                            },
                            bottom_left: SizedPoly {
                                width: corner_radius,
                                height: corner_radius,
                                poly: BOTTOM_LEFT_ROUNDED_CORNER,
                            },
                            bottom_right: SizedPoly {
                                width: corner_radius,
                                height: corner_radius,
                                poly: BOTTOM_RIGHT_ROUNDED_CORNER,
                            },
                        }
                    } else {
                        Corners {
                            top_left: SizedPoly {
                                width: corner_radius,
                                height: corner_radius,
                                poly: TOP_LEFT_ROUNDED_CORNER,
                            },
                            top_right: SizedPoly {
                                width: corner_radius,
                                height: corner_radius,
                                poly: TOP_RIGHT_ROUNDED_CORNER,
                            },
                            bottom_left: SizedPoly {
                                width: Dimension::Cells(0.),
                                height: Dimension::Cells(0.33),
                                poly: &[],
                            },
                            bottom_right: SizedPoly {
                                width: Dimension::Cells(0.),
                                height: Dimension::Cells(0.33),
                                poly: &[],
                            },
                        }
                    }))
                    .colors({
                        let inactive_tab = colors.inactive_tab();
                        let bg = bg_color
                            .unwrap_or_else(|| inactive_tab.bg_color.into())
                            .to_linear();
                        let edge = colors.inactive_tab_edge().to_linear();
                        ElementColors {
                            border: BorderColor {
                                left: bg,
                                right: edge,
                                top: bg,
                                bottom: bg,
                            },
                            bg: bg.into(),
                            text: fg_color
                                .unwrap_or_else(|| inactive_tab.fg_color.into())
                                .to_linear()
                                .into(),
                        }
                    })
                    .hover_colors({
                        let inactive_tab_hover = colors.inactive_tab_hover();
                        let hover_bg = bg_color
                            .unwrap_or_else(|| inactive_tab_hover.bg_color.into())
                            .to_linear();
                        Some(ElementColors {
                            // Keep the inactive divider visible while the
                            // pointer is over the tab; upstream replaced all
                            // four borders with the hover background and the
                            // line disappeared. inactive_tab_edge_hover was
                            // previously defined but never read.
                            border: BorderColor {
                                left: hover_bg,
                                right: colors.inactive_tab_edge_hover().to_linear(),
                                top: hover_bg,
                                bottom: hover_bg,
                            },
                            bg: hover_bg.into(),
                            text: fg_color
                                .unwrap_or_else(|| inactive_tab_hover.fg_color.into())
                                .to_linear()
                                .into(),
                        })
                    }),
                TabBarItem::TabGroup { .. } => {
                    let chip_bg = item
                        .group_color
                        .unwrap_or_else(|| SrgbaTuple(0.0, 0.478, 1.0, 1.0));
                    let chip_fg = group_chip_contrast_fg(chip_bg);
                    let chip_hover_bg = chip_bg.interpolate(SrgbaTuple(1.0, 1.0, 1.0, 1.0), 0.18);
                    let chip_radius = Dimension::Pixels(
                        (metrics.cell_size.height as f32 * 0.30).round().max(3.),
                    );
                    let bg_lin = chip_bg.to_linear();
                    let hover_bg_lin = chip_hover_bg.to_linear();
                    element
                        .vertical_align(VerticalAlign::Middle)
                        .item_type(UIItemType::TabBar(item.item.clone()))
                        .margin(if is_bottom {
                            BoxDimension {
                                left: Dimension::Cells(0.),
                                right: Dimension::Cells(0.),
                                top: Dimension::Cells(0.18),
                                bottom: Dimension::Cells(0.28),
                            }
                        } else {
                            BoxDimension {
                                left: Dimension::Cells(0.),
                                right: Dimension::Cells(0.),
                                top: Dimension::Cells(0.28),
                                bottom: Dimension::Cells(0.18),
                            }
                        })
                        .padding(BoxDimension {
                            left: Dimension::Cells(0.5),
                            right: Dimension::Cells(0.5),
                            top: Dimension::Cells(0.12),
                            bottom: Dimension::Cells(0.12),
                        })
                        .border(BoxDimension::new(Dimension::Pixels(border_width)))
                        .border_corners(Some(Corners {
                            top_left: SizedPoly {
                                width: chip_radius,
                                height: chip_radius,
                                poly: TOP_LEFT_ROUNDED_CORNER,
                            },
                            top_right: SizedPoly {
                                width: chip_radius,
                                height: chip_radius,
                                poly: TOP_RIGHT_ROUNDED_CORNER,
                            },
                            bottom_left: SizedPoly {
                                width: chip_radius,
                                height: chip_radius,
                                poly: BOTTOM_LEFT_ROUNDED_CORNER,
                            },
                            bottom_right: SizedPoly {
                                width: chip_radius,
                                height: chip_radius,
                                poly: BOTTOM_RIGHT_ROUNDED_CORNER,
                            },
                        }))
                        .colors(ElementColors {
                            border: BorderColor::new(bg_lin),
                            bg: bg_lin.into(),
                            text: chip_fg.to_linear().into(),
                        })
                        .hover_colors(Some(ElementColors {
                            border: BorderColor::new(hover_bg_lin),
                            bg: hover_bg_lin.into(),
                            text: chip_fg.to_linear().into(),
                        }))
                }
                TabBarItem::WindowButton(button) => window_button_element(
                    button,
                    self.window_state.contains(window::WindowState::MAXIMIZED),
                    &font,
                    &metrics,
                    &self.config,
                ),
            }
        };

        if layout.native_button_margin > 0. {
            left_status.push(
                Element::new(&font, ElementContent::Text(String::new())).margin(BoxDimension {
                    left: Dimension::Pixels(layout.native_button_margin),
                    ..BoxDimension::default()
                }),
            );
        }

        let zone_layout = self.tab_bar.zone_layout();
        let has_zones =
            zone_layout.pinned_divider_x.is_some() || zone_layout.shelved_divider_x.is_some();
        let (mut last_pinned_idx, mut last_normal_idx, mut last_shelved_idx) = (None, None, None);
        let mut group_tail_tabs: HashSet<usize> = HashSet::new();
        let mut before_group_chip_tabs: HashSet<usize> = HashSet::new();
        let mut prev_tab_in_normal: Option<usize> = None;
        for item in items {
            match item.item {
                TabBarItem::Tab { tab_idx, .. } => {
                    match item.zone {
                        mux::tab::TabZone::Pinned => last_pinned_idx = Some(tab_idx),
                        mux::tab::TabZone::Normal => {
                            last_normal_idx = Some(tab_idx);
                            prev_tab_in_normal = Some(tab_idx);
                        }
                        mux::tab::TabZone::Shelved => last_shelved_idx = Some(tab_idx),
                    }
                }
                TabBarItem::TabGroup { .. } => {
                    if let Some(prev_idx) = prev_tab_in_normal {
                        before_group_chip_tabs.insert(prev_idx);
                    }
                    prev_tab_in_normal = None;
                }
                _ => {}
            }
        }
        for grp in self.tab_bar.groups() {
            if !grp.collapsed {
                group_tail_tabs.insert(grp.last_tab_idx);
            }
        }
        let make_spacer = |px: f32| {
            let mut spacer = Element::new(&font, ElementContent::Text(String::new()))
                .colors(bar_colors.clone());
            spacer.min_width = Some(Dimension::Pixels(px));
            spacer.max_width = Some(Dimension::Pixels(px));
            spacer
        };
        let mut seen_pinned = false;
        let mut emitted_pinned_gap = false;
        let mut emitted_shelved_gap = false;
        let mut seen_normal_unit = false;
        let mut prev_normal_was_group = false;

        for item in items {
            match item.item {
                TabBarItem::LeftStatus if layout.left_status_px > 0. => {
                    left_status.push(item_to_elem(item))
                }
                TabBarItem::RightStatus if layout.right_status_px > 0. => {
                    right_eles.push(item_to_elem(item))
                }
                TabBarItem::None | TabBarItem::LeftStatus | TabBarItem::RightStatus => {}
                TabBarItem::NewTabButton if !layout.show_new_tab => {}
                TabBarItem::NewTabButton => {
                    if seen_pinned && !emitted_pinned_gap && zone_layout.pinned_gap_px > 0. {
                        left_eles.push(make_spacer(zone_layout.pinned_gap_px));
                        emitted_pinned_gap = true;
                    }
                    left_eles.push(item_to_elem(item));
                }
                TabBarItem::WindowButton(_) => {
                    if self.config.integrated_title_button_alignment
                        == IntegratedTitleButtonAlignment::Left
                    {
                        left_eles.push(item_to_elem(item))
                    } else {
                        right_eles.push(item_to_elem(item))
                    }
                }
                TabBarItem::TabGroup { .. } => {
                    if seen_pinned && !emitted_pinned_gap && zone_layout.pinned_gap_px > 0. {
                        left_eles.push(make_spacer(zone_layout.pinned_gap_px));
                        emitted_pinned_gap = true;
                    }
                    if seen_normal_unit && zone_layout.group_gap_px > 0. {
                        left_eles.push(make_spacer(zone_layout.group_gap_px));
                    }
                    let chip_width = item.allocated_width_px.unwrap_or(0.);
                    if chip_width <= 0. {
                        continue;
                    }
                    let (border_px, pad_px) = layout.chrome(chip_width);
                    let content_width = layout.content_width(chip_width);
                    let mut elem = item_to_elem(item);
                    elem.border.left = Dimension::Pixels(border_px);
                    elem.border.right = Dimension::Pixels(border_px);
                    elem.padding.left = Dimension::Pixels(pad_px);
                    elem.padding.right = Dimension::Pixels(pad_px);
                    elem.max_width = Some(Dimension::Pixels(chip_width));
                    elem.min_width = Some(Dimension::Pixels(content_width));
                    left_eles.push(elem);
                    seen_normal_unit = true;
                    prev_normal_was_group = true;
                }
                TabBarItem::Tab { tab_idx, active } => {
                    if item.zone == mux::tab::TabZone::Pinned {
                        seen_pinned = true;
                    } else if seen_pinned && !emitted_pinned_gap && zone_layout.pinned_gap_px > 0. {
                        left_eles.push(make_spacer(zone_layout.pinned_gap_px));
                        emitted_pinned_gap = true;
                    }
                    if item.zone == mux::tab::TabZone::Normal {
                        if item.group_idx.is_none()
                            && seen_normal_unit
                            && prev_normal_was_group
                            && zone_layout.group_gap_px > 0.
                        {
                            left_eles.push(make_spacer(zone_layout.group_gap_px));
                        }
                        seen_normal_unit = true;
                        prev_normal_was_group = item.group_idx.is_some();
                    }
                    if item.zone == mux::tab::TabZone::Shelved && !emitted_shelved_gap {
                        let gap = zone_layout.shelved_spacer_px + zone_layout.shelved_gap_px;
                        if gap > 0. {
                            left_eles.push(make_spacer(gap));
                        }
                        emitted_shelved_gap = true;
                    }
                    let tab_width = item
                        .allocated_width_px
                        .unwrap_or_else(|| layout.tab_width(tab_idx));
                    if tab_width == 0. {
                        continue;
                    }
                    let compact = item.zone.is_compact();
                    let (border_px, pad_px) = layout.chrome(tab_width);
                    let content_width = layout.content_width(tab_width);
                    let close_width = if compact {
                        0.
                    } else {
                        layout.close_width(content_width)
                    };
                    let suffix_limit = content_width - close_width;
                    let suffix = if compact {
                        None
                    } else {
                        item.right_title.as_ref().and_then(|right| {
                            let width = self
                                .measure_tab_suffix(&font, &metrics, right, palette, client_width)
                                .min(suffix_limit);
                            (width > 0.).then_some((right, width))
                        })
                    };
                    let text_width = suffix_limit - suffix.map_or(0., |(_, width)| width);
                    let mut elem = item_to_elem(item);
                    let is_zone_tail = match item.zone {
                        mux::tab::TabZone::Pinned => last_pinned_idx == Some(tab_idx),
                        mux::tab::TabZone::Normal => last_normal_idx == Some(tab_idx),
                        mux::tab::TabZone::Shelved => last_shelved_idx == Some(tab_idx),
                    };
                    let drop_right_border = (has_zones && is_zone_tail)
                        || group_tail_tabs.contains(&tab_idx)
                        || before_group_chip_tabs.contains(&tab_idx);
                    if !active && drop_right_border {
                        // Drop trailing border at zone or group boundaries.
                        elem.colors.border.right = elem.colors.border.left;
                        if let Some(hover) = &mut elem.hover_colors {
                            hover.border.right = hover.border.left;
                        }
                    }
                    elem.border.left = Dimension::Pixels(border_px);
                    elem.border.right = Dimension::Pixels(border_px);
                    elem.padding.left = Dimension::Pixels(pad_px);
                    elem.padding.right = Dimension::Pixels(pad_px);
                    elem.max_width = Some(Dimension::Pixels(tab_width));
                    elem.min_height = Some(Dimension::Pixels(metrics.cell_size.height as f32));
                    if self.config.tab_bar_uniform_width || compact {
                        elem.min_width = Some(Dimension::Pixels(content_width));
                    }
                    let tab_colors = elem.colors.clone();
                    let mut children = Vec::with_capacity(3);
                    if text_width > 0. {
                        let mut title = Element::new(&font, elem.content);
                        title.max_width = Some(Dimension::Pixels(text_width));
                        children.push(title);
                    }
                    if close_width > 0. {
                        children.push(
                            make_x_button(&font, &metrics, &colors, tab_idx, active)
                                .reveal_on_parent_hover(
                                    !active && self.config.tab_bar_close_button_on_hover,
                                ),
                        );
                    }
                    if let Some((right, width)) = suffix {
                        let mut suffix = Element::with_line(&font, right, palette)
                            .vertical_align(tab_vertical_alignment)
                            .float(Float::Right)
                            .zindex(1)
                            .colors(tab_colors);
                        suffix.max_width = Some(Dimension::Pixels(width));
                        children.push(suffix);
                    }
                    elem.content = ElementContent::Children(children);
                    left_eles.push(elem);
                }
            }
        }

        let mut children = vec![];

        if !left_status.is_empty() {
            children.push(
                Element::new(&font, ElementContent::Children(left_status))
                    .colors(bar_colors.clone()),
            );
        }

        children.push(
            Element::new(&font, ElementContent::Children(left_eles))
                .vertical_align(tab_vertical_alignment)
                .colors(bar_colors.clone())
                .padding(BoxDimension {
                    left: Dimension::Pixels(layout.left_padding),
                    right: Dimension::Cells(0.),
                    top: Dimension::Cells(0.),
                    bottom: Dimension::Cells(0.),
                })
                .zindex(1),
        );
        children.push(
            Element::new(&font, ElementContent::Children(right_eles))
                .colors(bar_colors.clone())
                .float(Float::Right),
        );

        let content = ElementContent::Children(children);

        let tabs = Element::new(&font, content)
            .display(DisplayType::Block)
            .item_type(UIItemType::TabBar(TabBarItem::None))
            .min_width(Some(Dimension::Pixels(client_width)))
            .min_height(Some(Dimension::Pixels(tab_bar_height)))
            .vertical_align(tab_vertical_alignment)
            .colors(bar_colors);

        let mut computed = self.compute_element(
            &LayoutContext {
                height: DimensionContext {
                    dpi: self.dimensions.dpi as f32,
                    pixel_max: self.dimensions.pixel_height as f32,
                    pixel_cell: metrics.cell_size.height as f32,
                },
                width: DimensionContext {
                    dpi: self.dimensions.dpi as f32,
                    pixel_max: client_width,
                    pixel_cell: metrics.cell_size.width as f32,
                },
                bounds: euclid::rect(0., 0., client_width, tab_bar_height),
                metrics: &metrics,
                gl_state: self.render_state.as_ref().unwrap(),
                zindex: 10,
            },
            &tabs,
        )?;

        computed.translate(euclid::vec2(
            border.left.get() as f32,
            if self.config.tab_bar_at_bottom {
                self.dimensions.pixel_height as f32
                    - (computed.bounds.height() + border.bottom.get() as f32)
            } else {
                border.top.get() as f32
            },
        ));

        Ok(computed)
    }

    fn fancy_tab_drag_visual(&self, computed: &ComputedElement) -> Option<FancyDragVisual> {
        let drag = self.tab_drag.as_ref().filter(|d| d.active)?;
        match &drag.kind {
            TabDragKind::Tab { tab_id, .. } => {
                let (cur_idx, zone_start, zone_end) = {
                    let mux = Mux::get();
                    let window = mux.get_window(self.mux_window_id)?;
                    let idx = window.get_tab_idx_for_id(*tab_id)?;
                    let zone = window.get_tab_at_idx(idx)?.get_zone();
                    let (start, end) = window.zone_bounds(zone);
                    (idx, start, end)
                };
                let mut slots = collect_fancy_tab_slots(computed);
                slots.retain(|slot| slot.tab_idx >= zone_start && slot.tab_idx < zone_end);
                // Clamp within the full Normal strip (including group chips) when in Normal.
                let cur_pos = slots.iter().position(|slot| slot.tab_idx == cur_idx)?;
                let mut strip_min = slots.first()?.min_x;
                let mut strip_max = slots.last()?.max_x;
                if let Some(window) = Mux::get().get_window(self.mux_window_id) {
                    if window
                        .get_tab_at_idx(cur_idx)
                        .is_some_and(|t| t.get_zone() == mux::tab::TabZone::Normal)
                    {
                        for chip in collect_fancy_group_chips(computed) {
                            strip_min = strip_min.min(chip.min_x);
                            strip_max = strip_max.max(chip.max_x);
                        }
                    }
                }
                let drag_w = (slots[cur_pos].max_x - slots[cur_pos].min_x).max(0.0);
                let clamped_grab = drag.grab_offset_x.clamp(0.0, drag_w);
                let max_min = (strip_max - drag_w).max(strip_min);
                let visual_min = (drag.current_x - clamped_grab).clamp(strip_min, max_min);
                let dx = (visual_min - slots[cur_pos].min_x).round();
                Some(FancyDragVisual::Tab {
                    tab_idx: cur_idx,
                    dx,
                })
            }
            TabDragKind::Group { group_id, .. } => {
                let group_idx = self
                    .tab_bar
                    .groups()
                    .iter()
                    .position(|g| g.id == *group_id)?;
                let grp = self.tab_bar.group(group_idx)?;
                let chips = collect_fancy_group_chips(computed);
                let tab_slots = collect_fancy_tab_slots(computed);
                let chip = chips.iter().find(|c| c.group_idx == group_idx)?;
                let mut block_min = chip.min_x;
                let mut block_max = chip.max_x;
                let mut member_tabs = HashSet::new();
                if !grp.collapsed {
                    for &tidx in &grp.tab_indices {
                        member_tabs.insert(tidx);
                        if let Some(s) = tab_slots.iter().find(|s| s.tab_idx == tidx) {
                            block_min = block_min.min(s.min_x);
                            block_max = block_max.max(s.max_x);
                        }
                    }
                }
                let (n_start, n_end) = {
                    let mux = Mux::get();
                    let window = mux.get_window(self.mux_window_id)?;
                    window.zone_bounds(mux::tab::TabZone::Normal)
                };
                let mut strip_min = block_min;
                let mut strip_max = block_max;
                for c in &chips {
                    strip_min = strip_min.min(c.min_x);
                    strip_max = strip_max.max(c.max_x);
                }
                for s in &tab_slots {
                    if s.tab_idx >= n_start && s.tab_idx < n_end {
                        strip_min = strip_min.min(s.min_x);
                        strip_max = strip_max.max(s.max_x);
                    }
                }
                let block_w = (block_max - block_min).max(0.0);
                let clamped_grab = drag.grab_offset_x.clamp(0.0, block_w);
                let max_min = (strip_max - block_w).max(strip_min);
                let visual_min = (drag.current_x - clamped_grab).clamp(strip_min, max_min);
                let dx = (visual_min - block_min).round();
                Some(FancyDragVisual::Group {
                    group_idx,
                    member_tabs,
                    dx,
                })
            }
        }
    }

    pub fn paint_fancy_tab_bar(&self) -> anyhow::Result<Vec<UIItem>> {
        let computed = self.fancy_tab_bar.as_ref().ok_or_else(|| {
            anyhow::anyhow!("paint_fancy_tab_bar called but fancy_tab_bar is None")
        })?;
        let ui_items = computed.ui_items_with_hover(|element| self.is_element_hovered(element));

        let gl_state = self.render_state.as_ref().unwrap();
        match self.fancy_tab_drag_visual(computed) {
            Some(FancyDragVisual::Tab { tab_idx, dx }) => {
                let mut staged = computed.clone();
                apply_tab_drag_to_element(&mut staged, tab_idx, dx);
                self.render_element(&staged, gl_state, None)?;
                self.paint_tab_bar_decorations(&staged, gl_state, Some(tab_idx), None)?;
            }
            Some(FancyDragVisual::Group {
                group_idx,
                member_tabs,
                dx,
            }) => {
                let mut staged = computed.clone();
                apply_group_drag_to_element(&mut staged, group_idx, &member_tabs, dx);
                self.render_element(&staged, gl_state, None)?;
                self.paint_tab_bar_decorations(&staged, gl_state, None, Some(group_idx))?;
            }
            None => {
                self.render_element(&computed, gl_state, None)?;
                self.paint_tab_bar_decorations(computed, gl_state, None, None)?;
            }
        }

        Ok(ui_items)
    }

    /// Stroke the separator, the active-tab door, expanded group rails and the
    /// waiting ring, glow and indicator bar on a layer above the tab bar.
    /// Nothing here changes the tab bar layout.
    fn paint_tab_bar_decorations(
        &self,
        computed: &ComputedElement,
        gl_state: &RenderState,
        dragged_tab: Option<usize>,
        dragged_group: Option<usize>,
    ) -> anyhow::Result<()> {
        let colors = self
            .config
            .colors
            .as_ref()
            .and_then(|c| c.tab_bar.as_ref())
            .cloned()
            .unwrap_or_else(TabBarColors::default);
        let active_edge = colors.active_tab_edge().map(|c| c.to_linear());
        let zone_layout = self.tab_bar.zone_layout();
        let has_dividers =
            zone_layout.pinned_divider_x.is_some() || zone_layout.shelved_divider_x.is_some();
        let has_groups = !self.tab_bar.groups().is_empty();
        if active_edge.is_none()
            && !has_dividers
            && !has_groups
            && !self.tab_bar.items().iter().any(|item| item.agent_waiting)
        {
            return Ok(());
        }
        // Key tab metadata by mux tab_idx because collapsed group members are
        // omitted from `self.tab_bar.items()`.
        let tab_metadata: HashMap<usize, (bool, Option<LinearRgba>, Option<usize>)> = self
            .tab_bar
            .items()
            .iter()
            .filter_map(|item| match item.item {
                TabBarItem::Tab { tab_idx, .. } => Some((
                    tab_idx,
                    (
                        item.agent_waiting,
                        item.accent.map(|color| color.to_linear()),
                        item.group_idx,
                    ),
                )),
                _ => None,
            })
            .collect();
        let groups = self.tab_bar.groups();
        let mut tabs = vec![];
        let mut group_spans: HashMap<usize, (f32, f32, LinearRgba, bool)> = HashMap::new();
        collect_tab_geoms(
            computed,
            dragged_tab,
            dragged_group,
            &|idx| tab_metadata.get(&idx).copied().unwrap_or((false, None, None)),
            &|g_idx| {
                groups
                    .get(g_idx)
                    .map(|g| (g.agent_waiting, g.color.to_linear(), g.collapsed))
            },
            &|e| self.tab_fill(e),
            &mut tabs,
            &mut group_spans,
        );
        let font = self.fonts.title_font()?;
        let metrics = RenderMetrics::with_font_metrics(&font.metrics());
        let px = |d: Dimension| {
            d.evaluate_as_pixels(DimensionContext {
                dpi: self.dimensions.dpi as f32,
                pixel_max: self.dimensions.pixel_width as f32,
                pixel_cell: metrics.cell_size.width as f32,
            })
            .round()
        };
        let line = px(self.config.tab_bar_tab_border_width).max(1.);
        let edge_line = match px(self.config.tab_bar_active_edge_width) {
            w if w >= 1. => w,
            _ => line,
        };
        let scale = (self.dimensions.dpi as f32 / 96.).max(1.);
        let style = DecoStyle {
            active_edge,
            waiting_edge: colors.waiting_tab_edge().to_linear(),
            glow: colors.waiting_tab_glow().to_linear(),
            line,
            edge_line,
            ring: scale.round().max(1.),
            lamp: (3. * scale).round().max(2.),
            flare: (metrics.cell_size.height as f32 * TAB_DOOR_FLARE_CELLS).round(),
            at_bottom: self.config.tab_bar_at_bottom,
        };

        let (mut base_decos, mut dragged_decos) =
            tab_bar_decorations_layered(computed.bounds, &tabs, &style);
        // Continuous far-edge colored rails for expanded tab groups.
        for (_, (min_x, max_x, color, is_dragged)) in group_spans {
            let rail = group_rail_rect(computed.bounds, min_x, max_x, style.at_bottom, scale);
            if is_dragged {
                push_rect(&mut dragged_decos, rail, color);
            } else {
                push_rect(&mut base_decos, rail, color);
            }
        }
        let divider_color = zone_divider_color(&colors);
        for div_x in [zone_layout.pinned_divider_x, zone_layout.shelved_divider_x]
            .iter()
            .copied()
            .flatten()
        {
            push_rect(
                &mut base_decos,
                zone_divider_rect(computed.bounds, div_x, scale),
                divider_color,
            );
        }
        self.paint_deco_list(gl_state, DECORATION_ZINDEX, base_decos)?;
        self.paint_deco_list(gl_state, DRAGGED_DECORATION_ZINDEX, dragged_decos)?;
        Ok(())
    }

    fn paint_deco_list(
        &self,
        gl_state: &RenderState,
        zindex: i8,
        decos: Vec<Deco>,
    ) -> anyhow::Result<()> {
        if decos.is_empty() {
            return Ok(());
        }
        let layer = gl_state.layer_for_zindex(zindex)?;
        let mut layers = layer.quad_allocator();
        for deco in decos {
            match deco {
                Deco::Rect { rect, color } => {
                    self.filled_rectangle(&mut layers, 0, rect, color)?;
                }
                Deco::Arc {
                    corner,
                    rect,
                    line_width,
                    color,
                    inner: Some(inner),
                } => {
                    let size = |r: RectF| euclid::size2(r.width().round(), r.height().round());
                    self.poly_quad(
                        &mut layers,
                        0,
                        rect.origin,
                        corner.filled_poly(),
                        1,
                        size(rect),
                        color,
                    )?
                    .set_grayscale();
                    let inset = corner.inset(rect, line_width);
                    if inset.width() >= 1. && inset.height() >= 1. {
                        self.poly_quad(
                            &mut layers,
                            0,
                            inset.origin,
                            corner.filled_poly(),
                            1,
                            size(inset),
                            inner,
                        )?
                        .set_grayscale();
                    }
                }
                Deco::Arc {
                    corner,
                    rect,
                    line_width,
                    color,
                    inner: None,
                } => {
                    self.poly_quad(
                        &mut layers,
                        0,
                        rect.origin,
                        corner.poly(),
                        line_width.round().max(1.) as isize,
                        rect.size,
                        color,
                    )?
                    .set_grayscale();
                }
            }
        }
        Ok(())
    }

    /// The fill a tab element is painted with this frame: its hover colors
    /// while the pointer is over it (same test as `render_element`), when
    /// that fill is a plain color.
    fn tab_fill(&self, element: &ComputedElement) -> Option<LinearRgba> {
        let hovering = element.hover_colors.is_some() && self.is_element_hovered(element);
        let colors = match (&element.hover_colors, hovering) {
            (Some(hover), true) => hover,
            _ => &element.colors,
        };
        match colors.bg {
            InheritableColor::Color(color) => Some(color),
            _ => None,
        }
    }
}

fn status_element(font: &Rc<LoadedFont>, line: &Line, palette: &ColorPalette) -> Element {
    Element::with_line(font, line, palette)
        .item_type(UIItemType::TabBar(TabBarItem::None))
        .line_height(Some(1.75))
        .padding(BoxDimension {
            left: Dimension::Cells(0.5),
            ..BoxDimension::default()
        })
}

fn make_x_button(
    font: &Rc<LoadedFont>,
    metrics: &RenderMetrics,
    colors: &TabBarColors,
    tab_idx: usize,
    active: bool,
) -> Element {
    Element::new(
        &font,
        ElementContent::Poly {
            line_width: metrics.underline_height.max(2),
            poly: SizedPoly {
                poly: X_BUTTON,
                width: Dimension::Pixels(metrics.cell_size.height as f32 / 2.),
                height: Dimension::Pixels(metrics.cell_size.height as f32 / 2.),
            },
        },
    )
    // Ensure that we draw our background over the
    // top of the rest of the tab contents
    .zindex(1)
    .vertical_align(VerticalAlign::Middle)
    .float(Float::Right)
    .item_type(UIItemType::CloseTab(tab_idx))
    .hover_colors({
        let inactive_tab_hover = colors.inactive_tab_hover();
        let active_tab = colors.active_tab();

        Some(ElementColors {
            border: BorderColor::default(),
            bg: (if active {
                inactive_tab_hover.bg_color
            } else {
                active_tab.bg_color
            })
            .to_linear()
            .into(),
            text: (if active {
                inactive_tab_hover.fg_color
            } else {
                active_tab.fg_color
            })
            .to_linear()
            .into(),
        })
    })
    .padding(BoxDimension {
        left: Dimension::Cells(0.25),
        right: Dimension::Cells(0.25),
        top: Dimension::Cells(0.25),
        bottom: Dimension::Cells(0.25),
    })
    .margin(BoxDimension {
        left: Dimension::Cells(0.5),
        right: Dimension::Cells(0.),
        top: Dimension::Cells(0.),
        bottom: Dimension::Cells(0.),
    })
}

#[cfg(test)]
mod decoration_tests {
    use super::*;

    const BLUE: LinearRgba = LinearRgba(0., 0., 1., 1.);
    const ORANGE: LinearRgba = LinearRgba(1., 0.5, 0., 1.);
    const GLOW: LinearRgba = LinearRgba(1., 0.6, 0., 1.);
    const FILL: LinearRgba = LinearRgba(0.5, 0.1, 0.1, 1.);

    fn style(at_bottom: bool) -> DecoStyle {
        DecoStyle {
            active_edge: Some(BLUE),
            waiting_edge: ORANGE,
            glow: GLOW,
            line: 1.,
            edge_line: 1.,
            ring: 1.,
            lamp: 3.,
            // Square joins; the flare has its own tests.
            flare: 0.,
            at_bottom,
        }
    }

    fn tab(x: f32, active: bool, waiting: bool) -> TabGeom {
        // The bar is 30px high; tabs sit on its bottom edge with 4px above.
        TabGeom {
            active,
            waiting,
            dragged: false,
            rect: euclid::rect(x, 4., 100., 26.),
            corners: CornerSizes {
                top_left: (5., 10.),
                top_right: (5., 10.),
                ..CornerSizes::default()
            },
            fill: Some(FILL),
            accent: None,
        }
    }

    fn bar() -> RectF {
        euclid::rect(0., 0., 400., 30.)
    }

    fn rects(decos: &[Deco], color: LinearRgba) -> Vec<RectF> {
        decos
            .iter()
            .filter_map(|d| match d {
                Deco::Rect { rect, color: c } if *c == color => Some(*rect),
                _ => None,
            })
            .collect()
    }

    /// Stroked or filled outline arcs (the door's top corners).
    fn arcs(decos: &[Deco], color: LinearRgba) -> Vec<DecoCorner> {
        decos
            .iter()
            .filter_map(|d| match d {
                Deco::Arc {
                    corner, color: c, ..
                } if *c == color => Some(*corner),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn nothing_without_active_edge_or_waiting() {
        let mut s = style(false);
        s.active_edge = None;
        let tabs = [tab(10., true, false), tab(110., false, false)];
        assert!(tab_bar_decorations(bar(), &tabs, &s).is_empty());
    }

    #[test]
    fn separator_folds_around_the_active_tab() {
        let tabs = [tab(10., false, false), tab(110., true, false)];
        let decos = tab_bar_decorations(bar(), &tabs, &style(false));
        let blue = rects(&decos, BLUE);
        // Separator up to the door's left post, and from its right post on.
        assert!(blue.contains(&euclid::rect(0., 29., 111., 1.)));
        assert!(blue.contains(&euclid::rect(209., 29., 191., 1.)));
        // Door: posts reach the separator, top between the rounded corners.
        assert!(blue.contains(&euclid::rect(110., 14., 1., 16.)));
        assert!(blue.contains(&euclid::rect(209., 14., 1., 16.)));
        assert!(blue.contains(&euclid::rect(115., 4., 90., 1.)));
        assert_eq!(
            arcs(&decos, BLUE),
            vec![DecoCorner::TopLeft, DecoCorner::TopRight]
        );
        // Open towards the content: nothing between the posts on the bottom row.
        assert!(!blue
            .iter()
            .any(|r| r.min_x() >= 111. && r.max_x() <= 209. && r.min_y() >= 29.));
    }

    #[test]
    fn waiting_inactive_tab_gets_ring_lamp_and_glow() {
        let tabs = [tab(10., true, false), tab(110., false, true)];
        let decos = tab_bar_decorations(bar(), &tabs, &style(false));
        let orange = rects(&decos, ORANGE);
        // Closed ring: posts, top and bottom.
        assert!(orange.contains(&euclid::rect(110., 14., 1., 16.)));
        assert!(orange.contains(&euclid::rect(209., 14., 1., 16.)));
        assert!(orange.contains(&euclid::rect(115., 4., 90., 1.)));
        assert!(orange.contains(&euclid::rect(110., 29., 100., 1.)));
        // Indicator bar along the far (top) edge between the corners.
        assert!(rects(&decos, GLOW).contains(&euclid::rect(115., 4., 90., 3.)));
        // Three glow rings fit in the 4px above the tab, fading outwards.
        for (i, alpha) in GLOW_ALPHA.iter().enumerate() {
            let off = (i + 1) as f32;
            let ring = rects(&decos, GLOW.mul_alpha(*alpha));
            assert!(
                ring.contains(&euclid::rect(115., 4. - off, 90., 1.)),
                "ring {} top",
                i
            );
            assert!(
                ring.contains(&euclid::rect(110. - off, 14., 1., 16.)),
                "ring {} left",
                i
            );
            assert!(!ring.iter().any(|r| r.max_y() > 30.), "ring {} open", i);
        }
        // The separator is painted first, so the ring wins on the bottom row.
        let sep = decos
            .iter()
            .position(|d| matches!(d, Deco::Rect { color, .. } if *color == BLUE))
            .unwrap();
        let ring_bottom = decos
            .iter()
            .position(|d| {
                matches!(d, Deco::Rect { rect, color } if *color == ORANGE && rect.min_y() == 29.)
            })
            .unwrap();
        assert!(sep < ring_bottom);
    }

    #[test]
    fn waiting_active_tab_uses_the_waiting_door() {
        let tabs = [tab(10., true, true)];
        let decos = tab_bar_decorations(bar(), &tabs, &style(false));
        let orange = rects(&decos, ORANGE);
        assert!(orange.contains(&euclid::rect(15., 4., 90., 1.)));
        // Open towards the content: the separator stops at the posts.
        assert!(!orange
            .iter()
            .any(|r| r.min_y() >= 29. && r.max_x() > 11. && r.min_x() < 109.));
        assert_eq!(
            arcs(&decos, ORANGE),
            vec![DecoCorner::TopLeft, DecoCorner::TopRight]
        );
    }

    #[test]
    fn waiting_without_active_edge_keeps_a_closed_ring() {
        let mut s = style(false);
        s.active_edge = None;
        let decos = tab_bar_decorations(bar(), &[tab(10., true, true)], &s);
        assert!(rects(&decos, BLUE).is_empty());
        assert!(rects(&decos, ORANGE).contains(&euclid::rect(10., 29., 100., 1.)));
    }

    #[test]
    fn glow_rings_are_limited_by_the_room_above() {
        let mut t = tab(10., false, true);
        t.rect = euclid::rect(10., 2., 100., 28.);
        let decos = tab_bar_decorations(bar(), &[t], &style(false));
        assert!(!rects(&decos, GLOW.mul_alpha(GLOW_ALPHA[0])).is_empty());
        assert!(!rects(&decos, GLOW.mul_alpha(GLOW_ALPHA[1])).is_empty());
        assert!(rects(&decos, GLOW.mul_alpha(GLOW_ALPHA[2])).is_empty());
    }

    #[test]
    fn bottom_tab_bar_is_mirrored() {
        let tabs = [TabGeom {
            active: true,
            waiting: false,
            dragged: false,
            rect: euclid::rect(10., 0., 100., 26.),
            corners: CornerSizes {
                bottom_left: (5., 10.),
                bottom_right: (5., 10.),
                ..CornerSizes::default()
            },
            fill: Some(FILL),
            accent: None,
        }];
        let decos = tab_bar_decorations(bar(), &tabs, &style(true));
        let blue = rects(&decos, BLUE);
        assert!(blue.contains(&euclid::rect(0., 0., 11., 1.)));
        assert!(blue.contains(&euclid::rect(15., 25., 90., 1.)));
        // Posts reach the separator, mirrors of the top bar.
        assert!(blue.contains(&euclid::rect(10., 0., 1., 16.)));
        assert_eq!(
            arcs(&decos, BLUE),
            vec![DecoCorner::BottomLeft, DecoCorner::BottomRight]
        );
    }

    #[test]
    fn door_posts_reach_a_separator_below_the_tab() {
        let mut t = tab(10., true, false);
        t.rect = euclid::rect(10., 4., 100., 24.);
        let decos = tab_bar_decorations(bar(), &[t], &style(false));
        let blue = rects(&decos, BLUE);
        assert!(blue.contains(&euclid::rect(10., 28., 1., 2.)));
        assert!(blue.contains(&euclid::rect(109., 28., 1., 2.)));
        assert_eq!(
            arcs(&decos, BLUE),
            vec![DecoCorner::TopLeft, DecoCorner::TopRight]
        );
    }

    #[test]
    fn outline_arcs_are_filled_against_the_tab_fill_and_glow_arcs_are_stroked() {
        let tabs = [tab(10., true, false), tab(110., false, true)];
        let decos = tab_bar_decorations(bar(), &tabs, &style(false));
        for deco in &decos {
            if let Deco::Arc {
                color, inner, rect, ..
            } = deco
            {
                if *color == BLUE || *color == ORANGE {
                    assert_eq!(*inner, Some(FILL), "outline arc {:?}", rect);
                } else {
                    assert_eq!(*inner, None, "glow arc {:?}", rect);
                }
            }
        }
        // Without a known fill the outline falls back to a stroked arc.
        let mut t = tab(10., true, false);
        t.fill = None;
        let decos = tab_bar_decorations(bar(), &[t], &style(false));
        assert!(decos
            .iter()
            .all(|d| !matches!(d, Deco::Arc { inner: Some(_), .. })));
    }

    #[test]
    fn active_tab_accent_colors_separator_and_door() {
        const ACCENT: LinearRgba = LinearRgba(0.6, 0.15, 0.15, 1.);
        let mut active = tab(110., true, false);
        active.accent = Some(ACCENT);
        let mut other = tab(10., false, false);
        // An inactive tab's accent is ignored.
        other.accent = Some(GLOW);
        let decos = tab_bar_decorations(bar(), &[other, active], &style(false));
        let accent = rects(&decos, ACCENT);
        assert!(accent.contains(&euclid::rect(0., 29., 111., 1.)));
        assert!(accent.contains(&euclid::rect(209., 29., 191., 1.)));
        assert!(accent.contains(&euclid::rect(115., 4., 90., 1.)));
        assert_eq!(
            arcs(&decos, ACCENT),
            vec![DecoCorner::TopLeft, DecoCorner::TopRight]
        );
        assert!(rects(&decos, BLUE).is_empty());

        // A waiting active tab turns the door and the separator orange.
        active.waiting = true;
        let decos = tab_bar_decorations(bar(), &[active], &style(false));
        assert!(rects(&decos, ACCENT).is_empty());
        assert!(rects(&decos, ORANGE).contains(&euclid::rect(0., 29., 111., 1.)));
        assert!(rects(&decos, ORANGE).contains(&euclid::rect(115., 4., 90., 1.)));
    }

    #[test]
    fn separator_and_door_use_their_own_width() {
        let mut s = style(false);
        s.edge_line = 3.;
        let tabs = [
            tab(10., false, false),
            tab(110., true, false),
            tab(210., false, true),
        ];
        let decos = tab_bar_decorations(bar(), &tabs, &s);
        let blue = rects(&decos, BLUE);
        // Separator 3px high, joining the 3px door posts.
        assert!(blue.contains(&euclid::rect(0., 27., 113., 3.)));
        assert!(blue.contains(&euclid::rect(207., 27., 193., 3.)));
        assert!(blue.contains(&euclid::rect(110., 14., 3., 16.)));
        assert!(blue.contains(&euclid::rect(115., 4., 90., 3.)));
        // The waiting ring keeps the tab border width.
        let orange = rects(&decos, ORANGE);
        assert!(orange.contains(&euclid::rect(210., 14., 1., 16.)));
        assert!(orange.contains(&euclid::rect(210., 29., 100., 1.)));
    }

    fn flare_style(at_bottom: bool) -> DecoStyle {
        DecoStyle {
            edge_line: 3.,
            flare: 6.,
            ..style(at_bottom)
        }
    }

    /// Outline arcs in `color` with their squares.
    fn arc_rects(decos: &[Deco], color: LinearRgba) -> Vec<(DecoCorner, RectF, f32)> {
        decos
            .iter()
            .filter_map(|d| match d {
                Deco::Arc {
                    corner,
                    rect,
                    line_width,
                    color: c,
                    inner: None,
                } if *c == color => Some((*corner, *rect, *line_width)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn door_flares_out_into_the_separator() {
        let tabs = [tab(10., false, false), tab(110., true, false)];
        let decos = tab_bar_decorations(bar(), &tabs, &flare_style(false));
        let blue = rects(&decos, BLUE);
        // A 6px flare with a 3px stroke: 9px squares outside the tab, on
        // the bar side of the separator, flush with the separator's bottom
        // and the posts' inner edges.
        assert_eq!(
            arc_rects(&decos, BLUE),
            vec![
                (DecoCorner::BottomRight, euclid::rect(104., 21., 9., 9.), 3.),
                (DecoCorner::BottomLeft, euclid::rect(207., 21., 9., 9.), 3.),
            ]
        );
        // The separator stops at the flare's tangent points.
        assert!(blue.contains(&euclid::rect(0., 27., 104., 3.)));
        assert!(blue.contains(&euclid::rect(216., 27., 184., 3.)));
        // The posts stop where the flare starts.
        assert!(blue.contains(&euclid::rect(110., 14., 3., 7.)));
        assert!(blue.contains(&euclid::rect(207., 14., 3., 7.)));
        assert!(!blue.iter().any(|r| r.min_y() < 27. && r.max_y() > 21.));
    }

    #[test]
    fn door_at_the_bar_edge_keeps_a_square_join() {
        let decos = tab_bar_decorations(bar(), &[tab(0., true, false)], &flare_style(false));
        let blue = rects(&decos, BLUE);
        // No room left of the tab: square join on that side only.
        assert_eq!(
            arc_rects(&decos, BLUE),
            vec![(DecoCorner::BottomLeft, euclid::rect(97., 21., 9., 9.), 3.)]
        );
        assert!(blue.contains(&euclid::rect(0., 27., 3., 3.)));
        assert!(blue.contains(&euclid::rect(0., 14., 3., 16.)));
        assert!(blue.contains(&euclid::rect(106., 27., 294., 3.)));
        assert!(blue.contains(&euclid::rect(97., 14., 3., 7.)));
    }

    #[test]
    fn door_flare_is_mirrored_for_a_bottom_bar() {
        let tabs = [TabGeom {
            active: true,
            waiting: false,
            dragged: false,
            rect: euclid::rect(10., 0., 100., 26.),
            corners: CornerSizes {
                bottom_left: (5., 10.),
                bottom_right: (5., 10.),
                ..CornerSizes::default()
            },
            fill: Some(FILL),
            accent: None,
        }];
        let decos = tab_bar_decorations(bar(), &tabs, &flare_style(true));
        let blue = rects(&decos, BLUE);
        assert_eq!(
            arc_rects(&decos, BLUE),
            vec![
                (DecoCorner::TopRight, euclid::rect(4., 0., 9., 9.), 3.),
                (DecoCorner::TopLeft, euclid::rect(107., 0., 9., 9.), 3.),
            ]
        );
        assert!(blue.contains(&euclid::rect(0., 0., 4., 3.)));
        assert!(blue.contains(&euclid::rect(116., 0., 284., 3.)));
        assert!(blue.contains(&euclid::rect(10., 9., 3., 7.)));
        assert!(blue.contains(&euclid::rect(107., 9., 3., 7.)));
    }

    #[test]
    fn waiting_active_door_flares_in_the_waiting_color() {
        let decos = tab_bar_decorations(bar(), &[tab(110., true, true)], &flare_style(false));
        assert_eq!(arc_rects(&decos, ORANGE).len(), 2);
        assert!(arc_rects(&decos, BLUE).is_empty());
        // The separator follows the door, so the flare has no color seam.
        assert!(rects(&decos, BLUE).is_empty());
        assert!(rects(&decos, ORANGE).contains(&euclid::rect(0., 27., 104., 3.)));
    }

    #[test]
    fn inset_disc_shares_the_outer_disc_center() {
        let r = euclid::rect(10., 20., 8., 8.);
        assert_eq!(
            DecoCorner::TopLeft.inset(r, 1.),
            euclid::rect(11., 21., 7., 7.)
        );
        assert_eq!(
            DecoCorner::TopRight.inset(r, 1.),
            euclid::rect(10., 21., 7., 7.)
        );
        assert_eq!(
            DecoCorner::BottomLeft.inset(r, 1.),
            euclid::rect(11., 20., 7., 7.)
        );
        assert_eq!(
            DecoCorner::BottomRight.inset(r, 1.),
            euclid::rect(10., 20., 7., 7.)
        );
        // The glyphs really are centered on those corners.
        for (corner, center) in [
            (DecoCorner::TopLeft, (BlockCoord::One, BlockCoord::One)),
            (DecoCorner::TopRight, (BlockCoord::Zero, BlockCoord::One)),
            (DecoCorner::BottomLeft, (BlockCoord::One, BlockCoord::Zero)),
            (
                DecoCorner::BottomRight,
                (BlockCoord::Zero, BlockCoord::Zero),
            ),
        ] {
            match corner.filled_poly() {
                [Poly {
                    path: [PolyCommand::Oval { center: c, .. }],
                    ..
                }] => assert_eq!(*c, center, "{:?}", corner),
                other => panic!("{:?}: unexpected glyph {:?}", corner, other),
            }
        }
    }

    #[test]
    fn dragged_active_tab_separates_door_above_sibling_waiting_ring() {
        let mut active = tab(135., true, false);
        active.dragged = true;
        let sibling_waiting = tab(110., false, true);
        let (base, dragged) =
            tab_bar_decorations_layered(bar(), &[sibling_waiting, active], &flare_style(false));

        // Separator and sibling's waiting ring/glow/lamp remain on the base layer.
        assert!(rects(&base, BLUE).contains(&euclid::rect(0., 27., 129., 3.)));
        assert!(rects(&base, BLUE).contains(&euclid::rect(241., 27., 159., 3.)));
        assert!(!rects(&base, ORANGE).is_empty());
        assert!(!rects(&base, GLOW).is_empty());
        assert!(arc_rects(&base, BLUE).is_empty());

        // Dragged active tab's door outline and flares move to the elevated drag layer.
        assert_eq!(arc_rects(&dragged, BLUE).len(), 2);
        assert_eq!(
            arcs(&dragged, BLUE),
            vec![
                DecoCorner::BottomRight,
                DecoCorner::BottomLeft,
                DecoCorner::TopLeft,
                DecoCorner::TopRight,
            ]
        );
        assert!(rects(&dragged, BLUE).contains(&euclid::rect(140., 4., 90., 3.)));
        assert!(rects(&dragged, ORANGE).is_empty());
    }

    #[test]
    fn dragged_waiting_active_tab_elevates_its_glow_door_and_lamp() {
        let mut active_waiting = tab(110., true, true);
        active_waiting.dragged = true;
        let (base, dragged) =
            tab_bar_decorations_layered(bar(), &[active_waiting], &flare_style(false));

        // Only the waiting-colored separator stays on the base layer.
        assert_eq!(
            rects(&base, ORANGE),
            vec![
                euclid::rect(0., 27., 104., 3.),
                euclid::rect(216., 27., 184., 3.),
            ]
        );
        assert!(rects(&base, GLOW).is_empty());

        // Glow, door, flares, and indicator bar are all on the elevated drag layer.
        assert_eq!(arc_rects(&dragged, ORANGE).len(), 2);
        assert!(rects(&dragged, ORANGE).contains(&euclid::rect(115., 4., 90., 3.)));
        assert!(rects(&dragged, GLOW).contains(&euclid::rect(115., 4., 90., 3.)));
    }

    #[test]
    fn apply_tab_drag_translates_and_lifts_only_dragged_tab() {
        fn box_el(
            item_type: Option<UIItemType>,
            zindex: i8,
            rect: RectF,
            content: ComputedElementContent,
        ) -> ComputedElement {
            ComputedElement {
                item_type,
                zindex,
                bounds: rect,
                border_rect: rect,
                border: PixelDimension::default(),
                border_corners: None,
                colors: ElementColors::default(),
                hover_colors: None,
                hover_overlay: None,
                reveal_on_parent_hover: false,
                padding: rect,
                content_rect: rect,
                baseline: 0.,
                content,
            }
        }

        let tab0 = box_el(
            Some(UIItemType::TabBar(TabBarItem::Tab {
                tab_idx: 0,
                active: false,
            })),
            11,
            euclid::rect(10., 0., 100., 30.),
            ComputedElementContent::Children(vec![box_el(
                Some(UIItemType::CloseTab(0)),
                12,
                euclid::rect(90., 5., 15., 15.),
                ComputedElementContent::Text(vec![]),
            )]),
        );
        let tab1 = box_el(
            Some(UIItemType::TabBar(TabBarItem::Tab {
                tab_idx: 1,
                active: true,
            })),
            11,
            euclid::rect(110., 0., 100., 30.),
            ComputedElementContent::Children(vec![box_el(
                Some(UIItemType::CloseTab(1)),
                12,
                euclid::rect(190., 5., 15., 15.),
                ComputedElementContent::Text(vec![]),
            )]),
        );
        let mut root = box_el(
            Some(UIItemType::TabBar(TabBarItem::None)),
            10,
            euclid::rect(0., 0., 400., 30.),
            ComputedElementContent::Children(vec![tab0, tab1]),
        );

        assert_eq!(
            collect_fancy_tab_slots(&root),
            vec![
                TabSlot {
                    tab_idx: 0,
                    min_x: 10.,
                    max_x: 110.,
                },
                TabSlot {
                    tab_idx: 1,
                    min_x: 110.,
                    max_x: 210.,
                },
            ]
        );

        assert!(apply_tab_drag_to_element(&mut root, 1, 25.));
        let ComputedElementContent::Children(kids) = &root.content else {
            panic!("expected children");
        };

        // Tab 0 and its close button are untouched.
        assert_eq!(kids[0].border_rect, euclid::rect(10., 0., 100., 30.));
        assert_eq!(kids[0].zindex, 11);

        // Tab 1 and its close button shifted by +25px and lifted above DECORATION_ZINDEX.
        assert_eq!(kids[1].border_rect, euclid::rect(135., 0., 100., 30.));
        assert_eq!(kids[1].zindex, 11 + DRAGGED_TAB_ZINDEX_OFFSET);
        assert!(kids[1].zindex > DECORATION_ZINDEX);
        assert!(kids[1].zindex < DRAGGED_DECORATION_ZINDEX);
        let ComputedElementContent::Children(tab1_kids) = &kids[1].content else {
            panic!("expected tab1 children");
        };
        assert_eq!(tab1_kids[0].border_rect, euclid::rect(215., 5., 15., 15.));
        assert_eq!(tab1_kids[0].zindex, 12 + DRAGGED_TAB_ZINDEX_OFFSET);
        assert!(tab1_kids[0].zindex < DRAGGED_DECORATION_ZINDEX);
    }

    #[test]
    fn zone_divider_is_centered_wider_taller_and_brighter_than_tab_edge() {
        let bounds = euclid::rect(0., 10., 1000., 30.);
        let r1 = zone_divider_rect(bounds, 107., 1.0);
        assert_eq!(r1.width(), 2.);
        assert_eq!(r1.min_x(), 106.);
        assert_eq!(r1.max_x(), 108.);
        assert_eq!(r1.height(), 22.);
        assert_eq!(r1.min_y(), 14.);

        let r2 = zone_divider_rect(bounds, 200., 2.0);
        assert_eq!(r2.width(), 4.);
        assert_eq!(r2.min_x(), 198.);
        assert_eq!(r2.max_x(), 202.);

        let mut colors = TabBarColors::default();
        colors.inactive_tab_edge = Some(config::RgbColor::new_8bpc(0x7f, 0x84, 0x9c).into());
        let mut inactive = colors.inactive_tab();
        inactive.fg_color = config::RgbColor::new_8bpc(0xcd, 0xd6, 0xf4).into();
        colors.inactive_tab = Some(inactive);

        let edge = colors.inactive_tab_edge().to_linear();
        let div = zone_divider_color(&colors);
        assert!(div.0 > edge.0 && div.1 > edge.1 && div.2 > edge.2);
        assert!((div.3 - 1.0).abs() < 1e-4);

        // Light theme: divider shifts darker toward dark inactive_tab.fg_color.
        let mut light = TabBarColors::default();
        light.inactive_tab_edge = Some(config::RgbColor::new_8bpc(0xda, 0xda, 0xc2).into());
        let mut light_inactive = light.inactive_tab();
        light_inactive.fg_color = config::RgbColor::new_8bpc(0x5b, 0x5e, 0x5a).into();
        light.inactive_tab = Some(light_inactive);
        let light_edge = light.inactive_tab_edge().to_linear();
        let light_div = zone_divider_color(&light);
        assert!(light_div.0 < light_edge.0 && light_div.1 < light_edge.1 && light_div.2 < light_edge.2);
    }

    #[test]
    fn group_rail_runs_on_far_edge_and_group_drag_translates_chip_and_members() {
        let bar = euclid::rect(0., 10., 1000., 30.);
        // Bottom tab bar: rail hugs bar.max_y() (far edge, away from content).
        let bottom_rail = group_rail_rect(bar, 120., 460., true, 1.0);
        assert_eq!(bottom_rail.min_x(), 120.);
        assert_eq!(bottom_rail.max_x(), 460.);
        assert_eq!(bottom_rail.max_y(), bar.max_y());
        assert_eq!(bottom_rail.height(), 3.);

        // Top tab bar: rail hugs bar.min_y() (far edge).
        let top_rail = group_rail_rect(bar, 120., 460., false, 1.0);
        assert_eq!(top_rail.min_y(), bar.min_y());
        assert_eq!(top_rail.height(), 3.);

        // Group drag translates chip + member tabs and lifts zindex, leaving outsiders intact.
        let elem = |bounds: RectF, item_type: Option<UIItemType>| ComputedElement {
            item_type,
            zindex: 11,
            bounds,
            border_rect: bounds,
            border: PixelDimension::default(),
            border_corners: None,
            colors: ElementColors::default(),
            hover_colors: None,
            hover_overlay: None,
            reveal_on_parent_hover: false,
            padding: bounds,
            content_rect: bounds,
            baseline: 0.,
            content: ComputedElementContent::Text(vec![]),
        };
        let mut root = ComputedElement {
            item_type: None,
            zindex: 10,
            bounds: bar,
            border_rect: bar,
            border: PixelDimension::default(),
            border_corners: None,
            colors: ElementColors::default(),
            hover_colors: None,
            hover_overlay: None,
            reveal_on_parent_hover: false,
            padding: bar,
            content_rect: bar,
            baseline: 0.,
            content: ComputedElementContent::Children(vec![
                elem(
                    euclid::rect(10., 10., 100., 30.),
                    Some(UIItemType::TabBar(TabBarItem::Tab { tab_idx: 0, active: false })),
                ),
                elem(
                    euclid::rect(116., 10., 44., 30.),
                    Some(UIItemType::TabBar(TabBarItem::TabGroup { group_idx: 0 })),
                ),
                elem(
                    euclid::rect(160., 10., 100., 30.),
                    Some(UIItemType::TabBar(TabBarItem::Tab { tab_idx: 1, active: true })),
                ),
            ]),
        };
        let members: HashSet<usize> = [1usize].iter().copied().collect();
        apply_group_drag_to_element(&mut root, 0, &members, -30.);
        let ComputedElementContent::Children(kids) = &root.content else {
            panic!("expected children");
        };
        assert_eq!(kids[0].border_rect.min_x(), 10.);
        assert_eq!(kids[0].zindex, 11);
        assert_eq!(kids[1].border_rect.min_x(), 86.);
        assert_eq!(kids[1].zindex, 11 + DRAGGED_TAB_ZINDEX_OFFSET);
        assert_eq!(kids[2].border_rect.min_x(), 130.);
        assert_eq!(kids[2].zindex, 11 + DRAGGED_TAB_ZINDEX_OFFSET);
    }
}
