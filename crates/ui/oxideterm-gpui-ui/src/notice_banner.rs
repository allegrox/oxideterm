// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    Animation, AnimationExt, AnyElement, App, Bounds, Div, Element, ElementId, FontWeight,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, ParentElement, Pixels, Styled,
    Transformation, Window, div, point, prelude::*, px, radians, rgb, rgba, size, svg,
};
use oxideterm_theme::ThemeTokens;

use crate::motion::{ExitPhase, ease_in_out_cubic, ease_out_cubic};
use crate::toast::{
    ToastContentParts, ToastVariant, toast_content_column, toast_palette, toast_surface_background,
    toast_tinted_border,
};

/// ElMessage-style vertical translation duration for notice entry, exit and
/// queue reflow.
pub const NOTICE_BANNER_TRANSLATE_MS: u64 = 400;
/// ElMessage-style opacity transition duration, shorter than translation so
/// the label is legible before the row finishes settling.
pub const NOTICE_BANNER_OPACITY_MS: u64 = 300;
/// Spacing between stacked top-center notices, matching Element Plus.
const NOTICE_STACK_GAP: f32 = 20.0;
/// Top banner stack rests just below the desktop titlebar.
const TOP_BANNER_INSET: f32 = 38.0;
/// Fixed top-banner width, aligned with a wider desktop message strip.
const NOTICE_WIDTH: f32 = 480.0;
/// Counts above this collapse to `9+`; the corner chip stays compact.
const BADGE_MAX_COUNT: u32 = 9;
/// Arrival flash duration and shape, mirroring the terminal bell's soft flash.
const NOTICE_FLASH_DURATION_MS: u64 = 500;
const NOTICE_FLASH_MAX_ALPHA: f32 = 110.0;
const NOTICE_FLASH_PULSE_SPAN: f32 = 0.45;
const NOTICE_FLASH_SECOND_PULSE_START: f32 = 1.0 - NOTICE_FLASH_PULSE_SPAN;
const NOTICE_FLASH_ATTACK: f32 = 0.25;
const CLOSE_BUTTON_SIZE: f32 = 20.0;
const CLOSE_ICON_SIZE: f32 = 18.0;
/// Persistent notices show a standalone, larger pin without the circular chip.
const PERSISTENT_PIN_BUTTON_SIZE: f32 = 20.0;
const PERSISTENT_PIN_ICON_SIZE: f32 = 18.0;
/// Duration for the persistent pin <-> close icon swap.
const CLOSE_SWAP_DURATION: Duration = Duration::from_millis(180);
/// The close chip sits on the corner arc, so it must be able to stick out of
/// the rectangle; the hover body grows around it to keep the whole chip live.
const CLOSE_CHIP_SIZE: f32 = 18.0;
/// Type-icon container and glyph scale; the glyph keeps padding inside its
/// 24px container while staying thinner than the original 24.75px glyph.
const VARIANT_ICON_CHIP: f32 = 24.0;
const VARIANT_ICON_SIZE: f32 = 20.0;
/// Element Plus 2.14.5 uses `--el-message-padding: 11px 15px`; match its
/// vertical padding while keeping the existing horizontal text inset.
const NOTICE_VERTICAL_PADDING: f32 = 11.0;

/// Persisted number of persistent notices kept in the stack. The shell enforces
/// the same cap, evicting the oldest persistent notice when a fourth arrives.
pub const PERSISTENT_NOTICE_LIMIT: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoticeBannerKind {
    Info,
    Error,
}

pub fn notice_banner_foreground(tokens: &ThemeTokens, kind: NoticeBannerKind) -> u32 {
    match kind {
        NoticeBannerKind::Info => tokens.ui.text,
        NoticeBannerKind::Error => tokens.ui.error,
    }
}

pub struct NoticeBannerView {
    pub id: u64,
    pub phase: ExitPhase,
    pub count: u32,
    /// Aggregation generation; embedding it in the flash element id replays
    /// the flash when the count grows on an already presented banner. The
    /// first appearance never flashes.
    pub generation: u64,
    pub kind: NoticeBannerKind,
    pub flash: bool,
    /// Per-message font color; `None` falls back to the theme color.
    pub foreground: Option<u32>,
    /// Pointer rests on this notice: reveal the close affordance.
    pub hovered: bool,
    /// Pointer rests on the close/pin symbol: play the icon swap.
    pub close_hovered: bool,
    pub title: AnyElement,
    pub description: Option<AnyElement>,
    pub status_text: Option<String>,
    pub progress: Option<f32>,
    pub actions: Option<AnyElement>,
    pub close: Option<AnyElement>,
    /// Persistent notices stay in the stack until explicitly closed.
    pub persistent: bool,
    pub on_hover: Option<Box<dyn Fn(&bool, &mut gpui::Window, &mut gpui::App)>>,
}

#[derive(Default)]
pub struct RowGeometry {
    pub top: Cell<f32>,
    pub height: Cell<f32>,
}

/// Shared geometry registry for the stack. Exiting rows keep their last
/// painted slot so their ghost leaves from the exact position the user saw.
#[derive(Clone, Default)]
pub struct NoticeBannerMotion {
    rows: Rc<RefCell<HashMap<u64, Rc<RowGeometry>>>>,
}

impl NoticeBannerMotion {
    fn row_geometry(&self, id: u64) -> Rc<RowGeometry> {
        let mut rows = self.rows.borrow_mut();
        rows.entry(id).or_default().clone()
    }

    fn prune_rows(&self, keep: &[u64]) {
        self.rows.borrow_mut().retain(|id, _| keep.contains(id));
    }

    /// Drop retained row geometry after the last banner leaves the stack.
    pub fn clear(&self) {
        self.rows.borrow_mut().clear();
    }
}

pub fn notice_banner_icon(tokens: &ThemeTokens, kind: NoticeBannerKind) -> Div {
    let (path, color) = match kind {
        NoticeBannerKind::Info => ("status/info-i-thin.svg", tokens.ui.success),
        NoticeBannerKind::Error => ("status/error-x-thin.svg", tokens.ui.error),
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(VARIANT_ICON_CHIP))
        .text_color(rgb(color))
        // GPUI svg() does not inherit the parent text color, so the severity
        // tint must be set on the svg element itself.
        .child(
            svg()
                .path(path)
                .size(px(VARIANT_ICON_SIZE))
                .text_color(rgb(color)),
        )
}

fn notice_banner_badge_label(count: u32) -> String {
    if count > BADGE_MAX_COUNT {
        format!("{BADGE_MAX_COUNT}+")
    } else {
        count.to_string()
    }
}

fn notice_banner_badge(
    tokens: &ThemeTokens,
    count: u32,
    surface_rgb: u32,
    border_color: gpui::Rgba,
    accent: u32,
) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .min_w(px(CLOSE_CHIP_SIZE))
        .h(px(CLOSE_CHIP_SIZE))
        .px(px(tokens.spacing.one))
        .rounded_full()
        .border_1()
        .border_color(border_color)
        .bg(rgb(surface_rgb))
        .text_size(px(tokens.metrics.ui_text_xs))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(accent))
        .child(notice_banner_badge_label(count))
}

pub fn notice_banner_close(
    tokens: &ThemeTokens,
    id: u64,
    persistent: bool,
    active: bool,
    motion_enabled: bool,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let button_size = if persistent {
        PERSISTENT_PIN_BUTTON_SIZE
    } else {
        CLOSE_BUTTON_SIZE
    };
    let button = div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(button_size))
        .when(persistent || active, |button| button.cursor_pointer())
        .rounded(px(tokens.radii.xs))
        .group("notice-banner-close");
    let target = if active { 1.0 } else { 0.0 };
    let transition = window
        .use_keyed_transition::<f32>(
            ElementId::Name(format!("notice-banner-close-motion-{id}").into()),
            cx,
            CLOSE_SWAP_DURATION,
            |_, _| target,
        )
        .with_easing(ease_in_out_cubic);
    let t = if motion_enabled {
        transition.update(cx, |goal, _| {
            *goal = target;
        });
        *transition.evaluate(window, cx)
    } else {
        transition.jump_to(target, cx);
        target
    };
    let close_angle = -std::f32::consts::FRAC_PI_2 * (1.0 - t);
    let close_scale = 0.78 + 0.22 * t;
    let close_alpha = t.clamp(0.0, 1.0);
    if !persistent {
        return button.child(
            svg()
                .path("lucide/x.svg")
                .size(px(CLOSE_ICON_SIZE))
                .text_color(rgb(tokens.ui.text_muted))
                .group_hover("notice-banner-close", |icon| {
                    icon.text_color(rgb(tokens.ui.text))
                })
                .with_transformation(
                    Transformation::default()
                        .with_rotation(radians(close_angle))
                        .with_scaling(size(close_scale, close_scale))
                        .with_alpha(close_alpha),
                ),
        );
    }

    let pin_angle = std::f32::consts::FRAC_PI_4 + t * std::f32::consts::FRAC_PI_2;
    let pin_scale = 1.0 - 0.22 * t;
    let pin_alpha = (1.0 - t).clamp(0.0, 1.0);
    button.child(
        div()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size(px(button_size))
            .child(
                div()
                    .absolute()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        svg()
                            .path("lucide/pin.svg")
                            .size(px(PERSISTENT_PIN_ICON_SIZE))
                            .text_color(rgb(tokens.ui.text_muted))
                            .with_transformation(
                                Transformation::default()
                                    .with_rotation(radians(pin_angle))
                                    .with_scaling(size(pin_scale, pin_scale))
                                    .with_alpha(pin_alpha),
                            ),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        svg()
                            .path("lucide/x.svg")
                            .size(px(CLOSE_ICON_SIZE))
                            .text_color(rgb(tokens.ui.text))
                            .with_transformation(
                                Transformation::default()
                                    .with_rotation(radians(close_angle))
                                    .with_scaling(size(close_scale, close_scale))
                                    .with_alpha(close_alpha),
                            ),
                    ),
            ),
    )
}

fn notice_pill(tokens: &ThemeTokens, view: &mut NoticeBannerView) -> AnyElement {
    let variant = match view.kind {
        NoticeBannerKind::Info => ToastVariant::Success,
        NoticeBannerKind::Error => ToastVariant::Error,
    };
    let palette = toast_palette(tokens, variant);
    let accent = palette.accent;
    let surface_rgb = palette.surface_rgb;
    let border_color = toast_tinted_border(tokens, variant);
    let foreground = view
        .foreground
        .unwrap_or_else(|| notice_banner_foreground(tokens, view.kind));
    let radius = tokens.radii.md;
    let corner_arc_inset = radius - radius / std::f32::consts::SQRT_2;
    let close_reach = (CLOSE_CHIP_SIZE / 2.0 - corner_arc_inset).max(0.0);
    let title = std::mem::replace(&mut view.title, div().into_any_element());
    let description = view.description.take();
    // Keep the visible row and its exit ghost on one width: reserve the same
    // close slot and count clearance in both cases.
    let close_button_size = if view.persistent {
        PERSISTENT_PIN_BUTTON_SIZE
    } else {
        CLOSE_BUTTON_SIZE
    };
    let close_clearance = if view.count > 1 {
        tokens.spacing.two
    } else {
        0.0
    };
    let content_width = (NOTICE_WIDTH
        - tokens.spacing.three * 2.0
        - VARIANT_ICON_CHIP
        - 1.0
        - tokens.spacing.two * 3.0
        - close_button_size
        - close_clearance)
        .max(0.0);
    let interactive = view.phase == ExitPhase::Visible;
    let content = toast_content_column(
        tokens,
        content_width,
        accent,
        ToastContentParts {
            title,
            description,
            status_text: view.status_text.take(),
            progress: view.progress,
            actions: if interactive {
                view.actions.take()
            } else {
                None
            },
        },
    );
    let flash_accent = accent;
    let surface = toast_surface_background(surface_rgb)
        .relative()
        .flex()
        .items_center()
        .gap(px(tokens.spacing.two))
        .min_w_0()
        .w(px(NOTICE_WIDTH))
        .overflow_hidden()
        .rounded(px(tokens.radii.md))
        .border_1()
        .border_color(border_color)
        .px(px(tokens.spacing.three))
        .py(px(NOTICE_VERTICAL_PADDING))
        .text_size(px(tokens.metrics.ui_text_sm))
        .text_color(rgb(foreground))
        .shadow_lg()
        .when(tokens.motion.enabled && view.flash, |surface| {
            surface.child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(tokens.radii.md))
                    .with_animations(
                        ElementId::Name(
                            format!("notice-banner-flash-{}-{}", view.id, view.generation).into(),
                        ),
                        vec![Animation::new(Duration::from_millis(
                            NOTICE_FLASH_DURATION_MS,
                        ))],
                        move |flash, _, delta| {
                            let blink = |local: f32| -> f32 {
                                if local <= NOTICE_FLASH_ATTACK {
                                    (local / NOTICE_FLASH_ATTACK).powf(0.8)
                                } else {
                                    (1.0 - (local - NOTICE_FLASH_ATTACK)
                                        / (1.0 - NOTICE_FLASH_ATTACK))
                                        .powf(1.6)
                                }
                            };
                            let pulse = |delta: f32, start: f32| -> f32 {
                                blink(((delta - start) / NOTICE_FLASH_PULSE_SPAN).clamp(0.0, 1.0))
                            };
                            let fade = pulse(delta, 0.0)
                                .max(pulse(delta, NOTICE_FLASH_SECOND_PULSE_START));
                            let alpha =
                                (fade * NOTICE_FLASH_MAX_ALPHA).round().clamp(0.0, 255.0) as u32;
                            flash.bg(rgba((flash_accent << 8) | alpha))
                        },
                    ),
            )
        })
        .child(notice_banner_icon(tokens, view.kind))
        .child(
            div()
                .flex_none()
                .w(px(1.0))
                .self_stretch()
                .bg(rgb(tokens.ui.border)),
        )
        .child(content);
    let close = if interactive { view.close.take() } else { None };
    let on_hover = if interactive {
        view.on_hover.take()
    } else {
        None
    };
    // Keep the inline close chip clear of the corner count chip whenever they
    // can be visible together.
    let surface = surface.when_some(close, |surface, close| {
        surface.child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .mr(px(close_clearance))
                .child(close),
        )
    });
    div()
        .relative()
        .id(ElementId::Name(format!("notice-banner-{}", view.id).into()))
        .hover_listener_mode(gpui::HoverListenerMode::InputModalityIndependent)
        .child(surface)
        .when(view.count > 1, |body| {
            body.child(
                div()
                    .absolute()
                    .top(px(-close_reach))
                    .right(px(-close_reach))
                    .child(notice_banner_badge(
                        tokens,
                        view.count,
                        surface_rgb,
                        border_color,
                        accent,
                    )),
            )
        })
        .when_some(on_hover, |body, on_hover| {
            body.on_hover(move |hovered, window, cx| on_hover(hovered, window, cx))
        })
        .into_any_element()
}

struct RowGlide {
    id: ElementId,
    child: Option<AnyElement>,
    geometry: Rc<RowGeometry>,
}

#[derive(Clone, Copy)]
struct RowGlideState {
    row_y: f32,
    from_y: f32,
    target_y: f32,
    started_at: Instant,
}

impl Element for RowGlide {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut child = self.child.take().expect("row glide renders once");
        let layout_id = child.request_layout(window, cx);
        (layout_id, child)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout_y = f32::from(bounds.origin.y);
        let now = Instant::now();
        let global_id = global_id.expect("row glide requires an element id");
        let row_y = window.with_element_state(global_id, |state: Option<RowGlideState>, window| {
            let mut state = state.unwrap_or(RowGlideState {
                row_y: layout_y,
                from_y: layout_y,
                target_y: layout_y,
                started_at: now,
            });
            if (layout_y - state.target_y).abs() > 0.5 {
                state.from_y = state.row_y;
                state.target_y = layout_y;
                state.started_at = now;
            }
            if (state.row_y - state.target_y).abs() >= 0.5 {
                let elapsed = now
                    .saturating_duration_since(state.started_at)
                    .as_secs_f32();
                let progress = elapsed / (NOTICE_BANNER_TRANSLATE_MS as f32 / 1000.0);
                if progress >= 1.0 {
                    state.row_y = state.target_y;
                } else {
                    let eased = ease_out_cubic(progress);
                    state.row_y = state.from_y + (state.target_y - state.from_y) * eased;
                    window.request_animation_frame();
                }
            }
            (state.row_y, state)
        });
        self.geometry.top.set(row_y);
        self.geometry.height.set(f32::from(bounds.size.height));
        window.with_element_offset(point(px(0.0), px(row_y - layout_y)), |window| {
            child.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.paint(window, cx);
    }
}

/// Translates a row by its own measured height on entry or exit. Wrapping the
/// whole row keeps the translation distance exact for multi-line notices
/// without assuming a fixed pill height.
struct HeightSlide {
    id: ElementId,
    child: Option<AnyElement>,
    exiting: bool,
    /// Extra upward travel for an exiting row so it also closes the gap from
    /// its last slot back to the base stack offset, matching ElMessage's
    /// simultaneous `top` and `translateY(-100%)` transitions.
    exit_extra: f32,
}

#[derive(Clone, Copy)]
struct HeightSlideState {
    started_at: Instant,
}

impl Element for HeightSlide {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut child = self.child.take().expect("height slide renders once");
        let layout_id = child.request_layout(window, cx);
        (layout_id, child)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let now = Instant::now();
        let global_id = global_id.expect("height slide requires an element id");
        let progress =
            window.with_element_state(global_id, |state: Option<HeightSlideState>, window| {
                let state = state.unwrap_or(HeightSlideState { started_at: now });
                let elapsed = now
                    .saturating_duration_since(state.started_at)
                    .as_secs_f32();
                let progress =
                    (elapsed / (NOTICE_BANNER_TRANSLATE_MS as f32 / 1000.0)).clamp(0.0, 1.0);
                if progress < 1.0 {
                    window.request_animation_frame();
                }
                (progress, state)
            });
        let offset = slide_offset(
            f32::from(bounds.size.height),
            self.exit_extra,
            progress,
            self.exiting,
        );
        window.with_element_offset(point(px(0.0), px(offset)), |window| {
            child.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.paint(window, cx);
    }
}

/// Enter slides down from one row height above into place; exit first closes
/// the distance from the row's last slot back to the base stack offset, then
/// slides up its own full height. Both share the same duration and easing.
fn slide_offset(height: f32, exit_extra: f32, progress: f32, exiting: bool) -> f32 {
    let eased = ease_out_cubic(progress.clamp(0.0, 1.0));
    if exiting {
        -(height + exit_extra) * eased
    } else {
        -height * (1.0 - eased)
    }
}

fn enter_opacity(element: AnyElement, id: u64) -> AnyElement {
    div()
        .child(element)
        .with_animation(
            ElementId::Name(format!("notice-banner-enter-opacity-{id}").into()),
            Animation::new(Duration::from_millis(NOTICE_BANNER_OPACITY_MS))
                .with_easing(ease_out_cubic),
            |el, delta| el.opacity(delta),
        )
        .into_any_element()
}

fn exit_opacity(element: AnyElement, id: u64) -> AnyElement {
    div()
        .child(element)
        .with_animation(
            ElementId::Name(format!("notice-banner-exit-opacity-{id}").into()),
            Animation::new(Duration::from_millis(NOTICE_BANNER_OPACITY_MS))
                .with_easing(ease_out_cubic),
            |el, delta| el.opacity(1.0 - delta),
        )
        .into_any_element()
}

/// Renders all notices in one top-center stack. Visible rows share a flex
/// column (newest appended bottom); exiting rows leave their slot immediately
/// so the remaining rows glide up over 400ms ease, while the departing row
/// slides upward by its full height from its last painted slot.
pub fn notice_banner_stack(
    tokens: &ThemeTokens,
    views: Vec<NoticeBannerView>,
    motion: &NoticeBannerMotion,
    animate: bool,
) -> Div {
    let views = if animate {
        views
    } else {
        views
            .into_iter()
            .filter(|view| view.phase == ExitPhase::Visible)
            .collect()
    };
    let ids = views.iter().map(|view| view.id).collect::<Vec<_>>();
    motion.prune_rows(&ids);
    let mut column = div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(NOTICE_STACK_GAP));
    let mut exiting = Vec::new();
    for mut view in views {
        view.flash = animate && view.flash;
        if !animate {
            column = column.child(notice_pill(tokens, &mut view));
            continue;
        }
        let geometry = motion.row_geometry(view.id);
        if view.phase == ExitPhase::Exiting {
            let top = geometry.top.get();
            let top = if top.is_finite() && top > 0.0 {
                top
            } else {
                TOP_BANNER_INSET
            };
            let pill = notice_pill(tokens, &mut view);
            let exit_extra = (top - TOP_BANNER_INSET).max(0.0);
            let ghost = HeightSlide {
                id: ElementId::Name(format!("notice-banner-exit-slide-{}", view.id).into()),
                child: Some(exit_opacity(pill, view.id)),
                exiting: true,
                exit_extra,
            }
            .into_any_element();
            exiting.push(
                div()
                    .absolute()
                    .top(px(top))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(ghost)
                    .into_any_element(),
            );
            continue;
        }
        let pill = notice_pill(tokens, &mut view);
        let slide = HeightSlide {
            id: ElementId::Name(format!("notice-banner-enter-slide-{}", view.id).into()),
            child: Some(enter_opacity(pill, view.id)),
            exiting: false,
            exit_extra: 0.0,
        }
        .into_any_element();
        column = column.child(
            RowGlide {
                id: ElementId::Name(format!("notice-banner-row-{}", view.id).into()),
                child: Some(slide),
                geometry,
            }
            .into_any_element(),
        );
    }
    let stack = div()
        .id("notice-banner-flow-stack")
        .absolute()
        .top(px(TOP_BANNER_INSET))
        .left_0()
        .right_0()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(NOTICE_STACK_GAP))
        .px(px(tokens.metrics.ui_toast_padding))
        .child(column);
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .child(stack)
        .children(exiting)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StackHarness {
        tokens: ThemeTokens,
        motion: NoticeBannerMotion,
        persistent: bool,
        rich: bool,
    }

    impl gpui::Render for StackHarness {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let notice = NoticeBannerView {
                id: 7,
                phase: ExitPhase::Visible,
                count: 1,
                generation: 1,
                kind: NoticeBannerKind::Info,
                flash: false,
                foreground: None,
                hovered: false,
                close_hovered: false,
                title: div().child("Notice").into_any_element(),
                description: Some(div().child("Detail").into_any_element()),
                status_text: self.rich.then(|| "Working".to_string()),
                progress: self.rich.then_some(40.0),
                actions: self.rich.then(|| div().child("Retry").into_any_element()),
                close: None,
                persistent: self.persistent,
                on_hover: None,
            };
            div().relative().size_full().child(notice_banner_stack(
                &self.tokens,
                vec![notice],
                &self.motion,
                true,
            ))
        }
    }

    /// Persistent and transient notices share the same top stack, so both
    /// record real painted geometry instead of splitting into separate layers.
    #[gpui::test]
    fn persistent_and_transient_share_the_top_stack(cx: &mut gpui::TestAppContext) {
        for persistent in [false, true] {
            let motion = NoticeBannerMotion::default();
            let render_motion = motion.clone();
            let (_view, cx) = cx.add_window_view(move |_, _| StackHarness {
                tokens: oxideterm_theme::default_tokens(),
                motion: render_motion,
                persistent,
                rich: false,
            });
            cx.simulate_resize(gpui::size(gpui::px(360.0), gpui::px(800.0)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let geometry = motion.row_geometry(7);
            assert!(
                geometry.top.get() >= TOP_BANNER_INSET,
                "notice must rest in the shared top stack, got {}",
                geometry.top.get()
            );
            assert!(geometry.height.get() > 0.0);
        }
    }

    /// The shared Toast content structure adds status, progress and action rows
    /// to a notice banner when those fields are present.
    #[gpui::test]
    fn shared_toast_structure_renders_status_progress_and_actions(cx: &mut gpui::TestAppContext) {
        let motion = NoticeBannerMotion::default();
        let render_motion = motion.clone();
        let (_view, cx) = cx.add_window_view(move |_, _| StackHarness {
            tokens: oxideterm_theme::default_tokens(),
            motion: render_motion,
            persistent: false,
            rich: true,
        });
        cx.simulate_resize(gpui::size(gpui::px(520.0), gpui::px(800.0)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let geometry = motion.row_geometry(7);
        assert!(
            geometry.height.get() > 80.0,
            "rich notice should include status, progress and action rows, got {}",
            geometry.height.get()
        );
    }

    #[test]
    fn enter_and_exit_slide_in_opposite_vertical_directions() {
        let height = 64.0;
        assert!(slide_offset(height, 0.0, 0.0, false) < -height + 0.01);
        assert_eq!(slide_offset(height, 0.0, 1.0, false), 0.0);
        assert_eq!(slide_offset(height, 0.0, 0.0, true), 0.0);
        assert!(slide_offset(height, 0.0, 0.5, true) < 0.0);
        assert!(slide_offset(height, 0.0, 1.0, true) < -height + 0.01);
    }

    #[test]
    fn count_badge_caps_at_nine_plus() {
        assert_eq!(notice_banner_badge_label(1), "1");
        assert_eq!(notice_banner_badge_label(9), "9");
        assert_eq!(notice_banner_badge_label(10), "9+");
        assert_eq!(notice_banner_badge_label(999), "9+");
    }

    #[test]
    fn exiting_below_a_persistent_row_moves_past_it_like_el_message() {
        let height = 44.0;
        let persistent_height = 48.0;
        let top = TOP_BANNER_INSET + persistent_height + NOTICE_STACK_GAP;
        let exit_extra = top - TOP_BANNER_INSET;
        assert_eq!(NOTICE_STACK_GAP, 20.0);
        assert_eq!(
            slide_offset(height, exit_extra, 1.0, true),
            -(height + persistent_height + NOTICE_STACK_GAP)
        );
        assert!(slide_offset(height, exit_extra, 0.5, true) < slide_offset(height, 0.0, 0.5, true));
    }
}
