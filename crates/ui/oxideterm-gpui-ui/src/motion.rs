use std::{cell::Cell, rc::Rc, time::Duration};

use gpui::{
    Animation, AnimationExt, AnyElement, App, Bounds, Div, Element, ElementId, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, ParentElement, Pixels, Point, SpringAnimation,
    SpringConfig, SpringPlayback, Styled, Svg, Transformation, Window, point, px, radians, size,
};
use oxideterm_theme::ThemeTokens;

mod auto_height;
pub use auto_height::auto_height;

mod inline_transition;
pub use inline_transition::{
    InlinePresence, StatusCrossfade, crossfade_opacities, inline_presence, status_crossfade,
};

mod segmented_state;
mod sidebar;
pub use segmented_state::UserSegmentedControlMotionState;
pub use sidebar::{DrawerEdge, SidebarMotion};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MotionDuration {
    Micro,
    Control,
    Overlay,
    /// Long ambient drifts (for example a notice floating away) need to stay
    /// readable instead of snapping off screen.
    Drift,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MotionPhase {
    Enter,
    Exit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitPhase {
    Visible,
    Exiting,
}

const FORM_ENTER_OFFSET_Y: f32 = 12.0;
/// Pixel band at the end of the transient-exit travel over which the fade
/// runs. Expressed in absolute distance so every row, no matter how deep it
/// started in the queue, dissolves at the same height near the dock line.
pub const EXIT_FADE_BAND_PX: f32 = 112.0;
/// Time constant for absorbing a column reflow into a notice row. Removing a
/// row above shifts every row below it in a single frame; without this glide a
/// notice still mid-flight would snap by a whole row height.
pub(crate) const ROW_REFLOW_TAU_SECONDS: f32 = 0.22;
// Opacity and clipped fades settle briskly without overshoot.
const SETTLE_RESPONSE: f32 = 5.6;
// Spatial springs stay responsive for daily keyboard/pointer work while keeping
// a smooth deceleration tail instead of snapping abruptly.
const SPATIAL_SETTLE_RESPONSE: f32 = 5.2;
// Physical spring tuned for sliding thumbs and active selection pills (switches,
// segmented controls, and rail indicators).
const GLIDE_BASELINE_MS: u64 = 195;
const GLIDE_SETTLE_RESPONSE: f32 = 5.0;
const GLIDE_DAMPING_RATIO: f32 = 0.90;

/// Share of one frame's reflow a row should cover, derived from the frame's
/// active time so a paused drive also freezes the glide.
pub(crate) fn reflow_blend(dt_seconds: f32) -> f32 {
    reflow_blend_tau(dt_seconds, ROW_REFLOW_TAU_SECONDS)
}

/// Exponential blend with an explicit time constant: the same glide stretched
/// over a longer travel keeps the speed profile of one reflow pitch.
pub(crate) fn reflow_blend_tau(dt_seconds: f32, tau_seconds: f32) -> f32 {
    1.0 - (-dt_seconds.max(0.0) / tau_seconds.max(0.001)).exp()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExitPresence {
    phase: ExitPhase,
    generation: u64,
}

impl ExitPresence {
    pub fn visible() -> Self {
        Self {
            phase: ExitPhase::Visible,
            generation: 0,
        }
    }

    pub fn phase(self) -> ExitPhase {
        self.phase
    }

    /// Generation of the current phase; advances on every exit and recall so
    /// callers can key per-flight state on it.
    pub fn generation(self) -> u64 {
        self.generation
    }

    pub fn begin_exit(&mut self) -> Option<u64> {
        if self.phase == ExitPhase::Exiting {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.phase = ExitPhase::Exiting;
        Some(self.generation)
    }

    pub fn finish_exit(self, generation: u64) -> bool {
        self.phase == ExitPhase::Exiting && self.generation == generation
    }

    pub fn reopen(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.phase = ExitPhase::Visible;
    }
}

pub fn duration(tokens: &ThemeTokens, tier: MotionDuration) -> Duration {
    let millis = match tier {
        MotionDuration::Micro => tokens.motion.short_duration_ms,
        MotionDuration::Control => tokens.motion.normal_duration_ms,
        MotionDuration::Overlay => tokens.motion.long_duration_ms,
        // A fixed multiple keeps ambient drift slow without introducing another
        // theme token that every preset would have to maintain.
        MotionDuration::Drift => tokens.motion.long_duration_ms.saturating_mul(24),
    };
    Duration::from_millis(millis)
}

pub fn scaled_duration(tokens: &ThemeTokens, normal_baseline_ms: u64) -> Duration {
    Duration::from_millis(tokens.motion.scaled_duration_ms(normal_baseline_ms))
}

/// Wait slightly past the nominal spring tier before unmounting closing panels so
/// the softer spring tail settles within a subpixel instead of snapping shut.
pub fn settle_duration(tokens: &ThemeTokens, tier: MotionDuration) -> Duration {
    let millis = duration(tokens, tier).as_millis() as u64;
    Duration::from_millis((millis.saturating_mul(3)).div_ceil(2))
}

/// Exits should finish noticeably brisker than entrances (~62%) so dismissing
/// overlays or drawers feels crisp instead of lingering.
pub fn exit_duration(tokens: &ThemeTokens, tier: MotionDuration) -> Duration {
    let millis = duration(tokens, tier).as_millis() as u64;
    Duration::from_millis((millis.saturating_mul(62)).div_ceil(100))
}

/// Opacity transitions outpace spatial motion (~62%) so entering surfaces become
/// legible before their glide finishes, avoiding muddy early frames or subpixel blur.
/// In reduced-motion mode (`!spatial_enabled`) opacity is the sole transition, so
/// keep the full tier duration for a gentle crossfade instead of a flash.
fn opacity_phase_duration(
    tokens: &ThemeTokens,
    tier: MotionDuration,
    phase: MotionPhase,
) -> Duration {
    let base = phase_duration(tokens, tier, phase);
    if !tokens.motion.spatial_enabled {
        return base;
    }
    let millis = base.as_millis() as u64;
    Duration::from_millis((millis.saturating_mul(62)).div_ceil(100))
}

pub fn phase_duration(tokens: &ThemeTokens, tier: MotionDuration, phase: MotionPhase) -> Duration {
    match phase {
        MotionPhase::Enter => duration(tokens, tier),
        MotionPhase::Exit => exit_duration(tokens, tier),
    }
}

pub fn exit_settle_duration(tokens: &ThemeTokens, tier: MotionDuration) -> Duration {
    let millis = exit_duration(tokens, tier).as_millis() as u64;
    Duration::from_millis((millis.saturating_mul(3)).div_ceil(2))
}

pub fn ease_out_cubic(progress: f32) -> f32 {
    let progress = progress.clamp(0.0, 1.0);
    1.0 - (1.0 - progress).powi(3)
}

pub fn ease_in_out_cubic(progress: f32) -> f32 {
    let progress = progress.clamp(0.0, 1.0);
    if progress < 0.5 {
        4.0 * progress.powi(3)
    } else {
        1.0 - (-2.0 * progress + 2.0).powi(3) / 2.0
    }
}

/// Wall-clock state for a fixed-duration motion. The transient exit and the
/// dock rise both advance through this, so their pacing cannot drift apart.
#[derive(Clone, Copy)]
pub(crate) struct MotionClock {
    started_at: std::time::Instant,
    paused_for: f32,
    paused_since: Option<std::time::Instant>,
}

impl MotionClock {
    pub(crate) fn started(now: std::time::Instant) -> Self {
        Self {
            started_at: now,
            paused_for: 0.0,
            paused_since: None,
        }
    }

    /// Progress in 0..=1 for a fixed duration. Pausing freezes it and resuming
    /// subtracts the pause, so the motion tracks real elapsed time instead of
    /// accumulating per-frame deltas: a low frame rate or a stall cannot stretch
    /// it past the nominal duration. Disabled or reduced motion reports the
    /// settled end state without scheduling another frame.
    pub(crate) fn advance(
        &mut self,
        window: &mut Window,
        now: std::time::Instant,
        duration_seconds: f32,
        animate: bool,
        paused: bool,
    ) -> f32 {
        if !animate {
            return 1.0;
        }
        let progress = (self.active_elapsed(now, paused) / duration_seconds).clamp(0.0, 1.0);
        if !paused && progress < 1.0 {
            window.request_animation_frame();
        }
        progress
    }

    fn active_elapsed(&mut self, now: std::time::Instant, paused: bool) -> f32 {
        if paused {
            self.paused_since.get_or_insert(now);
        } else if let Some(since) = self.paused_since.take() {
            self.paused_for += now.saturating_duration_since(since).as_secs_f32();
        }
        let current_pause = self.paused_since.map_or(0.0, |since| {
            now.saturating_duration_since(since).as_secs_f32()
        });
        (now.saturating_duration_since(self.started_at).as_secs_f32()
            - self.paused_for
            - current_pause)
            .max(0.0)
    }
}

/// Critically damped spring for opacity and clipped reveals.
pub fn spring_config(tokens: &ThemeTokens, tier: MotionDuration) -> SpringConfig {
    phase_spring_config(tokens, tier, MotionPhase::Enter)
}

pub fn phase_spring_config(
    tokens: &ThemeTokens,
    tier: MotionDuration,
    phase: MotionPhase,
) -> SpringConfig {
    // Critically damped profile tuned to settle within the tier duration.
    let seconds = phase_duration(tokens, tier, phase).as_secs_f32().max(0.001);
    let frequency = SETTLE_RESPONSE / seconds;
    SpringConfig::new(frequency * frequency, 2.0 * frequency, 1.0)
}

/// Mass-aware spatial spring: slightly underdamped on enter so travel and scale
/// feel fluid rather than stiff, and critically damped on exit for crisp dismissal.
pub fn phase_spatial_spring_config(
    tokens: &ThemeTokens,
    tier: MotionDuration,
    phase: MotionPhase,
) -> SpringConfig {
    let seconds = phase_duration(tokens, tier, phase).as_secs_f32().max(0.001);
    let frequency = SPATIAL_SETTLE_RESPONSE / seconds;
    let damping_ratio = match phase {
        MotionPhase::Enter => match tier {
            MotionDuration::Micro => 0.88,
            MotionDuration::Control => 0.90,
            MotionDuration::Overlay | MotionDuration::Drift => 0.93,
        },
        MotionPhase::Exit => 1.0,
    };
    SpringConfig::new(frequency * frequency, 2.0 * damping_ratio * frequency, 1.0)
}

fn phase_opacity_spring(
    tokens: &ThemeTokens,
    tier: MotionDuration,
    phase: MotionPhase,
    target: f32,
) -> SpringAnimation<f32> {
    let seconds = opacity_phase_duration(tokens, tier, phase)
        .as_secs_f32()
        .max(0.001);
    let frequency = SETTLE_RESPONSE / seconds;
    SpringAnimation::new(SpringConfig::new(
        frequency * frequency,
        2.0 * frequency,
        1.0,
    ))
    .to(target)
    .playback(if tokens.motion.enabled {
        SpringPlayback::Running
    } else {
        SpringPlayback::Completed
    })
}

pub fn spring(tokens: &ThemeTokens, tier: MotionDuration, target: f32) -> SpringAnimation<f32> {
    phase_spring(tokens, tier, MotionPhase::Enter, target)
}

pub fn phase_spring(
    tokens: &ThemeTokens,
    tier: MotionDuration,
    phase: MotionPhase,
    target: f32,
) -> SpringAnimation<f32> {
    SpringAnimation::new(phase_spring_config(tokens, tier, phase))
        .to(target)
        .playback(if tokens.motion.enabled {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        })
}

pub fn spatial_spring(
    tokens: &ThemeTokens,
    tier: MotionDuration,
    target: f32,
) -> SpringAnimation<f32> {
    phase_spatial_spring(tokens, tier, MotionPhase::Enter, target)
}

/// Whether spatial transforms should animate at all. Motion disabled stops the
/// whole timeline, and reduced motion keeps fades while disabling spatial
/// interpolation everywhere; every spatial gate shares this predicate so a
/// spring cannot complete while an absolute or dock transform still applies.
pub fn spatial_motion_enabled(tokens: &ThemeTokens) -> bool {
    tokens.motion.enabled && tokens.motion.spatial_enabled
}

pub fn phase_spatial_spring(
    tokens: &ThemeTokens,
    tier: MotionDuration,
    phase: MotionPhase,
    target: f32,
) -> SpringAnimation<f32> {
    SpringAnimation::new(phase_spatial_spring_config(tokens, tier, phase))
        .to(target)
        .playback(if tokens.motion.enabled && tokens.motion.spatial_enabled {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        })
}

pub fn glide_duration(tokens: &ThemeTokens) -> Duration {
    scaled_duration(tokens, GLIDE_BASELINE_MS)
}

pub fn glide_spring_config(tokens: &ThemeTokens) -> SpringConfig {
    let seconds = glide_duration(tokens).as_secs_f32().max(0.001);
    let frequency = GLIDE_SETTLE_RESPONSE / seconds;
    SpringConfig::new(
        frequency * frequency,
        2.0 * GLIDE_DAMPING_RATIO * frequency,
        1.0,
    )
}

/// Physical spring tuned for sliding thumbs and active selection pills (switches,
/// segmented controls, and rail indicators). Retains velocity across rapid
/// clicks and collapses to an instant settle when spatial motion is disabled.
pub fn glide_spring(tokens: &ThemeTokens, target: f32) -> SpringAnimation<f32> {
    SpringAnimation::new(glide_spring_config(tokens))
        .to(target)
        .playback(if tokens.motion.enabled && tokens.motion.spatial_enabled {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        })
}

/// GPUI fades individual primitives; fading the surface alone exposes its own
/// shadow through the fill. Delay shadow ink until the fill can cover it.
pub fn surface_opacity<E: Styled>(mut element: E, visibility: f32) -> E {
    let visibility = visibility.clamp(0.0, 1.0);
    if let Some(shadows) = element.style().box_shadow.as_mut() {
        for shadow in shadows {
            shadow.color.a *= visibility * visibility;
        }
    }
    element.opacity(visibility)
}

/// A bounded settle for finite handoffs that must finish before their owner
/// releases the old surface. Continuous controls use retained springs instead.
pub fn ease_settle(progress: f32) -> f32 {
    let progress = progress.clamp(0.0, 1.0);
    if progress == 0.0 {
        return 0.0;
    }
    if progress == 1.0 {
        return 1.0;
    }
    let settled = 1.0 - (1.0 + SETTLE_RESPONSE) * (-SETTLE_RESPONSE).exp();
    ((1.0 - (1.0 + SETTLE_RESPONSE * progress) * (-SETTLE_RESPONSE * progress).exp()) / settled)
        .clamp(0.0, 1.0)
}

pub fn lerp(from: f32, to: f32, progress: f32) -> f32 {
    from + (to - from) * progress.clamp(0.0, 1.0)
}

/// Maps `value` onto `[0.0, 1.0]` across `[start, end]` with zero-slope endpoints.
fn hermite_window(value: f32, start: f32, end: f32) -> f32 {
    if end <= start {
        return if value >= end { 1.0 } else { 0.0 };
    }
    let unit = ((value - start) / (end - start)).clamp(0.0, 1.0);
    unit * unit * (3.0 - 2.0 * unit)
}

/// Splits a clipped reveal scalar into `(extent_factor, content_opacity)` so the
/// clipping container never teleports on mid-flight reversal while child glyphs
/// stay hidden until most of the container is open (`0.68..1.0`) and fade out
/// completely during the first 28% of collapse (`1.0..0.72`).
pub fn staggered_reveal_factors(progress: f32, expanding: bool) -> (f32, f32) {
    const ENTER_REVEAL_START: f32 = 0.68;
    const EXIT_FADE_END: f32 = 0.72;

    let extent = progress.clamp(0.0, 1.0);
    let opacity = if expanding {
        hermite_window(extent, ENTER_REVEAL_START, 1.0)
    } else {
        hermite_window(extent, EXIT_FADE_END, 1.0)
    };
    (extent, opacity)
}

pub fn fade_in<E>(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: E,
    tier: MotionDuration,
) -> AnyElement
where
    E: IntoElement + Styled + 'static,
{
    fade(tokens, id, element, tier, true)
}

struct VisualOffsetElement {
    child: AnyElement,
    offset: Point<Pixels>,
}

impl Element for VisualOffsetElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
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
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_element_offset(self.offset, |window| {
            self.child.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

/// Translates an element visually in prepaint without shifting Taffy layout bounds.
pub fn visual_offset(element: impl IntoElement, offset: Point<Pixels>) -> AnyElement {
    VisualOffsetElement {
        child: element.into_any_element(),
        offset,
    }
    .into_any_element()
}

struct VisualSlideSurface {
    element: Option<Div>,
    opacity: f32,
    offset: Point<Pixels>,
    scale: f32,
    transform_origin: Point<f32>,
    rendered: Option<AnyElement>,
    /// When set, `offset.y` is an absolute window-space top edge instead of a
    /// translation relative to the layout bounds; prepaint rebases it against
    /// the live bounds origin so a fresh flow slot or column reflow cannot
    /// shift an anchored descent.
    absolute_top: bool,
    /// Reports the final relative vertical offset used for painting, after
    /// prepaint rebasing when `absolute_top` is set.
    offset_report: Option<Rc<Cell<f32>>>,
}

/// Distance above this row's landing point where the exit fade completes: the
/// pill is fully transparent here, so the host can unmount it invisibly and
/// the follower behind never overlaps a visible pill.
const EXIT_FADE_LAND_PX: f32 = 28.0;
/// Wall-clock gap cap for one exit advance, so a frozen formation that stops
/// rendering does not bill the whole idle gap as travel on the frame it
/// resumes.
const MAX_EXIT_FRAME_SECONDS: f32 = 0.05;

/// Element state of one row's exit flight: the remaining distance to this
/// row's landing point, the accumulated time inside the ease-out zone, and the
/// last advance instant. The flight has two phases — a constant-speed follow
/// at the curve's departure speed while the row is deeper than one travel
/// length, then the original ease-out curve over the final travel length — so
/// deep rows keep up with the queue instead of running out of travel mid
/// screen, and the curve itself is unchanged from the original design.
#[derive(Clone, Copy)]
struct TimeExitState {
    remaining: f32,
    curve_elapsed: f32,
    started: bool,
    last_seen: Option<std::time::Instant>,
    finished_reported: bool,
    phase_generation: u64,
    /// Speed inherited from the row ahead once this row attaches to its floor.
    /// Retained after that row leaves the queue so the new head keeps the
    /// formation speed instead of accelerating from its lower curve position.
    inherited_speed: Option<f32>,
    /// Floor observed on the previous frame, used to measure the row ahead's
    /// speed from the floor delta. `None` outside the formation chain.
    last_floor: Option<f32>,
}

impl Default for TimeExitState {
    fn default() -> Self {
        Self {
            remaining: 0.0,
            curve_elapsed: 0.0,
            started: false,
            last_seen: None,
            finished_reported: false,
            phase_generation: 0,
            inherited_speed: None,
            last_floor: None,
        }
    }
}

/// Advances one exit row by `dt` seconds under the formation speed contract:
/// - a free head follows its own position curve;
/// - a row catching or resting on the floor of the row ahead inherits that
///   row's speed (a stationary predecessor holds it still);
/// - after the row ahead leaves the queue the row keeps the inherited speed
///   as the new head, so the queue speed stays continuous across handoffs;
/// - a stopped row drops its speed, and once released resumes at the speed of
///   its own current position curve.
fn advance_time_exit(
    state: &mut TimeExitState,
    dt: f32,
    zone: f32,
    duration_seconds: f32,
    follow_speed: f32,
    hold_floor: Option<f32>,
    paused: bool,
) {
    if paused {
        // A stopped row owns no speed: the next free flight reads its own
        // current curve position instead of an inherited or stale speed.
        state.inherited_speed = None;
        state.last_floor = None;
        return;
    }
    // The floor moves with the row ahead in remaining-distance coordinates;
    // clamping keeps layout/reflow jumps from being mistaken for queue speed.
    let floor_speed = hold_floor.and_then(|floor| {
        state.last_floor.and_then(|prev_floor| {
            (dt > 0.0).then(|| ((prev_floor - floor) / dt).clamp(0.0, follow_speed))
        })
    });
    state.last_floor = hold_floor;
    if dt <= 0.0 {
        return;
    }
    let advance_free = |state: &mut TimeExitState| {
        if state.remaining > zone {
            let next = (state.remaining - follow_speed * dt).max(0.0);
            state.remaining = next;
            if next <= zone && zone > 0.0 {
                state.curve_elapsed = duration_seconds * (1.0 - (next / zone).cbrt());
            }
        } else if zone > 0.0 {
            state.curve_elapsed += dt;
            let s = (state.curve_elapsed / duration_seconds).clamp(0.0, 1.0);
            state.remaining = zone * (1.0 - s).powi(3);
        }
    };
    if let Some(floor) = hold_floor {
        if state.remaining < floor {
            // Above the formation slot: descend at the queue's own pace until
            // touching the floor, which attaches this row to the row ahead.
            let descended = state.remaining + follow_speed * dt;
            state.remaining = descended.min(floor);
            if descended >= floor {
                state.inherited_speed = floor_speed;
                state.curve_elapsed = aligned_curve_elapsed(floor, zone, duration_seconds);
            } else {
                state.inherited_speed = None;
            }
        } else {
            advance_free(state);
            if state.remaining <= floor {
                // Attached: pin the position and adopt the predecessor's speed
                // so this row can never overtake or drift from the row ahead.
                state.remaining = floor;
                state.inherited_speed = floor_speed;
                state.curve_elapsed = aligned_curve_elapsed(floor, zone, duration_seconds);
            } else {
                // Still catching up, so no inherited speed applies yet.
                state.inherited_speed = None;
            }
        }
    } else if let Some(speed) = state.inherited_speed.filter(|speed| *speed > 0.0) {
        // Head handoff: keep the speed handed down by the departed row ahead.
        // A zero inherited speed means the departed row was stationary (for
        // example hovered then dismissed); resuming the own curve prevents
        // the new head from being frozen forever.
        state.remaining = (state.remaining - speed * dt).max(0.0);
    } else {
        state.inherited_speed = None;
        advance_free(state);
    }
}

/// Curve clock matching a remaining distance inside the ease-out zone. Rows
/// pinned onto a moving floor keep the clock aligned so a later free flight
/// resumes from the same position without a teleport.
fn aligned_curve_elapsed(remaining: f32, zone: f32, duration_seconds: f32) -> f32 {
    if zone > 0.0 && remaining <= zone {
        duration_seconds * (1.0 - (remaining / zone).cbrt())
    } else {
        0.0
    }
}

/// Time-driven exit surface: constant-speed follow below the departure zone,
/// the original ease-out over the final travel length, a fade band tied to the
/// painted distance to the dock line, and a landed report the host unmounts
/// from. Split from the spring-driven [`VisualSlideSurface`] so the two motion
/// models own separate element types and state shapes.
struct TimeExit {
    /// Element-state key for the flight state; suffixed so it never collides
    /// with the enter spring's state at the same tree position.
    state_id: ElementId,
    element: Option<Div>,
    /// Duration of the original ease-out over the departure zone.
    duration: Duration,
    /// Length of the departure zone: the original design's shared travel.
    exit_offset_y: f32,
    /// This row's own landing offset: the painted displacement at which its
    /// bottom edge sits exactly on the dock line. Deep rows land here instead
    /// of `exit_offset_y` short of the top, which is what erased them mid
    /// screen under the original shared travel.
    landing_offset: f32,
    paused: bool,
    /// Floor on the remaining distance while a row behind a hover-frozen row
    /// catches up: the row advances until its painted top reaches one pitch
    /// below the frozen row's, then holds there (queueing behind it) until the
    /// hover releases. The moving floor also carries the row ahead's speed,
    /// which this row inherits and keeps after that row leaves the queue.
    /// `None` when no hold applies.
    hold_floor: Option<f32>,
    /// The theme allows the motion; `App::reduce_motion` wins at run time.
    animate: bool,
    /// Which exit flight this is; a change resets the flight state so a
    /// recalled notice starts a fresh ascent instead of resuming the old one.
    phase_generation: u64,
    /// Receives the current offset each frame so a later enter phase can
    /// resume from the visible position instead of teleporting.
    offset_report: Option<Rc<Cell<f32>>>,
    /// Reports `(presence generation, landed)` once the pill reaches its fade
    /// endpoint. The host unmounts the row from this instead of the wall clock,
    /// so a deep row — whose flight is longer than one zone duration — is
    /// never removed while it is still visibly rising.
    finished_report: Option<Rc<Cell<(u64, bool)>>>,
    /// Live glided top of this row, written by `RowGlide` at prepaint. The
    /// layout pass reads the previous frame's value, so the difference between
    /// the two is the glide's frame delta.
    row_top: Option<Rc<crate::notice_banner::RowGeometry>>,
    /// Glided top observed at layout time; compared against the live value at
    /// prepaint to cancel the glide delta (see `row_top`).
    layout_top: f32,
    opacity: f32,
    offset_y: f32,
    rendered: Option<AnyElement>,
}

impl Element for TimeExit {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.state_id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        if let Some(global_id) = global_id {
            // The OS preference outranks the theme: reduced motion renders the
            // settled start state and schedules no frames; the wall-clock
            // deadline in the host owns removal then.
            let animate = self.animate && !cx.reduce_motion();
            let duration_seconds = self.duration.as_secs_f32().max(0.001);
            let zone = self.exit_offset_y.abs();
            // Departure speed of the original curve: the ease-out's initial
            // slope, `3 * zone / duration`.
            let follow_speed = 3.0 * zone / duration_seconds;
            let phase_generation = self.phase_generation;
            let (offset_y, landed) =
                window.with_element_state(global_id, |state: Option<TimeExitState>, window| {
                    let now = std::time::Instant::now();
                    let mut state = state.unwrap_or_default();
                    let reset = state.phase_generation != phase_generation;
                    if reset {
                        state = TimeExitState {
                            phase_generation,
                            ..TimeExitState::default()
                        };
                    }
                    // Advance by the real frame gap, capped so an idle render
                    // gap (a frozen formation paints nothing) is not billed as
                    // travel. A paused row — hovered, or frozen with the rows
                    // behind it — consumes no time at all.
                    let dt = if animate && !self.paused {
                        state
                            .last_seen
                            .map_or(0.0, |seen| {
                                now.saturating_duration_since(seen).as_secs_f32()
                            })
                            .min(MAX_EXIT_FRAME_SECONDS)
                    } else {
                        0.0
                    };
                    state.last_seen = Some(now);
                    if !state.started {
                        // First frame: continue from the painted position the
                        // enter spring (or the previous flight) left the pill
                        // at, so a re-exit mid-recall-descent never snaps back
                        // to the slot.
                        let painted = self
                            .offset_report
                            .as_ref()
                            .map_or(f32::NAN, |cell| cell.get());
                        state.remaining = if painted.is_finite() {
                            painted - self.landing_offset
                        } else {
                            -self.landing_offset
                        };
                        state.started = true;
                        // A row that starts already inside the ease-out zone
                        // (the common case: its own travel to the dock line is
                        // shorter than the shared zone) must align the curve
                        // clock to that start distance, exactly like the
                        // follow phase does on zone entry; otherwise the first
                        // curve frame overwrites `remaining` with the full
                        // zone and the row teleports downward before its
                        // flight begins.
                        if zone > 0.0 && state.remaining <= zone {
                            state.curve_elapsed =
                                duration_seconds * (1.0 - (state.remaining / zone).cbrt());
                        }
                    }
                    // The queue speed always belongs to the head: attached rows
                    // inherit the speed of the row ahead through the moving
                    // floor, and keep it when that row leaves the queue, so a
                    // head handoff cannot bump the formation speed.
                    if animate {
                        advance_time_exit(
                            &mut state,
                            dt,
                            zone,
                            duration_seconds,
                            follow_speed,
                            self.hold_floor,
                            self.paused,
                        );
                    }
                    let landed = state.remaining <= EXIT_FADE_LAND_PX;
                    let offset_y = if animate {
                        self.landing_offset + state.remaining
                    } else {
                        0.0
                    };
                    if landed && !state.finished_reported {
                        // One extra paint lets the host observe the report and
                        // unmount the invisible pill.
                        window.request_animation_frame();
                    }
                    if landed {
                        state.finished_reported = true;
                    } else if animate && !self.paused {
                        window.request_animation_frame();
                    }
                    ((offset_y, landed), state)
                });
            self.offset_y = offset_y;
            // Snapshot the glided top this layout pass read; at prepaint
            // RowGlide has written the current frame's value, and the delta is
            // the glide step this layout could not see.
            self.layout_top = self.row_top.as_ref().map_or(f32::NAN, |g| g.top.get());
            // Fade over the last band above the landing point: full opacity
            // while the row is still visibly below it, dissolving as the
            // painted top approaches the dock line.
            let remaining = (self.offset_y - self.landing_offset).max(0.0);
            let fade_progress =
                1.0 - ((remaining - EXIT_FADE_LAND_PX) / EXIT_FADE_BAND_PX).clamp(0.0, 1.0);
            self.opacity = 1.0 - ease_in_out_cubic(fade_progress);
            if let Some(finished_report) = &self.finished_report {
                finished_report.set((phase_generation, landed));
            }
        }
        let div = surface_opacity(
            self.element.take().expect("time exit element"),
            self.opacity,
        );
        let mut rendered = div.into_any_element();
        let layout = rendered.request_layout(window, cx);
        self.rendered = Some(rendered);
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let rendered = self.rendered.as_mut().expect("rendered time exit");
        // Cancel the glide delta: RowGlide has already written this frame's
        // glided top, while `offset_y` was derived from the previous frame's.
        // Subtracting the difference makes the pill's painted position
        // invariant to column reflow, and the offset report below now carries
        // the corrected offset so the follower floors anchor on it.
        let raw_delta = self
            .row_top
            .as_ref()
            .map_or(f32::NAN, |g| g.top.get() - self.layout_top);
        let delta = if raw_delta.is_finite() {
            raw_delta
        } else {
            0.0
        };
        let painted = self.offset_y - delta;
        if let Some(offset_report) = &self.offset_report {
            offset_report.set(painted);
        }
        window.with_element_offset(point(px(0.0), px(painted)), |window| {
            rendered.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.rendered
            .as_mut()
            .expect("rendered time exit")
            .paint(window, cx);
    }
}

impl Element for VisualSlideSurface {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        // Spring-driven callers attach their own ids via `with_spring`.
        None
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
    ) -> (LayoutId, ()) {
        let div = surface_opacity(
            self.element.take().expect("visual slide surface element"),
            self.opacity,
        );
        let mut rendered = div.into_any_element();
        let layout = rendered.request_layout(window, cx);
        self.rendered = Some(rendered);
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.absolute_top {
            self.offset = point(self.offset.x, self.offset.y - bounds.origin.y);
        }
        if let Some(report) = &self.offset_report {
            report.set(f32::from(self.offset.y));
        }
        let rendered = self
            .rendered
            .as_mut()
            .expect("rendered visual slide surface");
        window.with_element_offset(self.offset, |window| {
            rendered.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let rendered = self
            .rendered
            .as_mut()
            .expect("rendered visual slide surface");
        let pivot = point(
            bounds.origin.x + self.offset.x + bounds.size.width * self.transform_origin.x,
            bounds.origin.y + self.offset.y + bounds.size.height * self.transform_origin.y,
        );
        window.with_element_scale(self.scale, pivot, |window| {
            rendered.paint(window, cx);
        });
    }
}

pub fn fade<E>(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: E,
    tier: MotionDuration,
    visible: bool,
) -> AnyElement
where
    E: IntoElement + Styled + 'static,
{
    let phase = if visible {
        MotionPhase::Enter
    } else {
        MotionPhase::Exit
    };
    element
        .with_spring(
            id,
            phase_spring(tokens, tier, phase, if visible { 1.0 } else { 0.0 }).from(if visible {
                0.0
            } else {
                1.0
            }),
            surface_opacity,
        )
        .into_any_element()
}

fn zoom_slide_fade_axis(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    offset: Point<f32>,
    from_scale: f32,
    transform_origin: Point<f32>,
    tier: MotionDuration,
    visible: bool,
) -> AnyElement {
    let spatial = spatial_motion_enabled(tokens);
    let phase = if visible {
        MotionPhase::Enter
    } else {
        MotionPhase::Exit
    };
    let zoom_span = (1.0 - from_scale).max(0.0);
    let zoomed_overlay = zoom_span > f32::EPSILON;
    let exit_zoom_span = zoom_span.min(0.02);
    // Zoomed overlays (dialogs, palettes, popovers) settle in place on exit with a
    // subtle 2% scale tuck instead of sliding away; pure slide surfaces (toasts)
    // keep their directional exit travel.
    let target_travel = if !spatial || visible {
        0.0
    } else if zoomed_overlay {
        -1.0
    } else {
        0.5
    };
    VisualSlideSurface {
        element: Some(element),
        opacity: if visible { 0.0 } else { 1.0 },
        offset: point(px(0.0), px(0.0)),
        scale: if spatial && visible { from_scale } else { 1.0 },
        transform_origin,
        rendered: None,
        absolute_top: false,
        offset_report: None,
    }
    // Positive travel maps entrance offset and scale (1.0 -> 0.0); negative travel
    // maps zoomed-overlay exit tuck (0.0 -> -1.0) on the same spring so mid-flight
    // reversals remain continuous without visual jumps.
    .with_spring(
        "slide-travel",
        phase_spatial_spring(tokens, tier, phase, target_travel).from(if spatial && visible {
            1.0
        } else {
            0.0
        }),
        move |mut surface, travel| {
            let offset_factor = if zoomed_overlay {
                travel.max(0.0)
            } else {
                travel
            };
            surface.offset = point(px(offset.x * offset_factor), px(offset.y * offset_factor));
            surface.scale = if !spatial {
                1.0
            } else if travel >= 0.0 {
                (1.0 - zoom_span * travel).clamp(0.5, 1.5)
            } else {
                (1.0 - exit_zoom_span * (-travel)).clamp(0.5, 1.5)
            };
            surface
        },
    )
    .with_spring(
        id,
        phase_opacity_spring(tokens, tier, phase, if visible { 1.0 } else { 0.0 })
            .from(if visible { 0.0 } else { 1.0 }),
        |slide, opacity| {
            slide.map_element(|mut surface| {
                surface.opacity = opacity;
                surface
            })
        },
    )
    .into_any_element()
}

pub fn slide_fade_in_y(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    offset: f32,
    tier: MotionDuration,
) -> AnyElement {
    slide_fade_y(tokens, id, element, offset, tier, true)
}

pub fn slide_fade_y(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    offset: f32,
    tier: MotionDuration,
    visible: bool,
) -> AnyElement {
    zoom_slide_fade_axis(
        tokens,
        id,
        element,
        point(0.0, offset),
        1.0,
        point(0.5, 0.5),
        tier,
        visible,
    )
}

/// Absolute window-space endpoints for a recalled row descending back to the
/// departure line. The flow offset cell and geometry probe can lag the live
/// row position (a pinned row's frozen row, or a row recalled out of the dock
/// stack), so the descent is anchored in window coordinates and rebased
/// against the live layout at prepaint instead of chasing the gliding slot.
#[derive(Clone, Copy, Debug)]
pub struct RecallDescent {
    start_top: f32,
    park_top: f32,
    floor_top: Option<f32>,
}

impl RecallDescent {
    /// Validates the absolute descent endpoints once at construction so the
    /// render closure never interpolates non-finite coordinates. A non-finite
    /// floor is dropped rather than rejecting the whole descent: the row still
    /// returns to the departure line without the optional chain-tail clamp.
    pub fn new(start_top: f32, park_top: f32, floor_top: Option<f32>) -> Option<Self> {
        if !start_top.is_finite() || !park_top.is_finite() {
            return None;
        }
        Some(Self {
            start_top,
            park_top,
            floor_top: floor_top.filter(|floor| floor.is_finite()),
        })
    }
}

/// Motion parameters for [`rise_fade_y`], keeping call sites readable instead
/// of threading a row of adjacent booleans positionally.
pub struct RiseFadeY {
    /// Enter phase: signed distance the surface starts below its resting row.
    pub enter_offset: f32,
    /// Exit phase: signed distance the surface travels from its resting row.
    pub exit_offset: f32,
    /// Duration tier shared by both phases; exits typically use the slower
    /// ambient drift tier.
    pub tier: MotionDuration,
    /// Whether the surface is in its enter (visible) or exit phase.
    pub visible: bool,
    /// Freezes the motion in place; the caller resumes it by re-rendering with
    /// `false`, so hovering a notice keeps it readable instead of drifting on.
    /// Visible rows pass the pointer's own hover state; exits pass the G2
    /// freeze (the hovered row and every row behind it).
    pub paused: bool,
    /// Exit-only: this row's own landing offset (painted displacement at which
    /// its bottom edge sits on the dock line). The exit's follow phase runs
    /// until the remaining distance reaches the departure zone, then the
    /// original ease-out carries the row the rest of the way.
    pub landing_offset: f32,
    /// Exit-only: floor on the remaining distance while queued behind a
    /// hover-frozen row (see [`TimeExit::hold_floor`]). `None` when the row is
    /// free to advance.
    pub hold_floor: Option<f32>,
    /// Enter-only: painted-offset floor while queued behind a hold-frozen
    /// chain. The column's reflow keeps lifting un-exited rows' slots while
    /// the frozen chain's painted positions stand still, so without this a
    /// waiting row glides up through the pile. The surface clamps its offset
    /// to at least this value and publishes the clamped position, so the
    /// subsequent exit starts from where the row actually is. `None` when no
    /// hold applies.
    pub vis_hold_offset: Option<f32>,
    /// Enter-only: exact painted displacement for a Visible row queued in a
    /// hold-frozen suffix. Takes precedence over the slot spring entirely:
    /// the row either enters at the departure line (dwell) or sticks to the
    /// frozen chain tail, per the entry rule; a soft floor would only keep it
    /// from rising, not hold it against the slot's downward pull. `None` when
    /// no pin applies.
    pub vis_pin: Option<f32>,
    /// Enter-only: painted displacement of the departure line relative to this
    /// row's slot. Used as the recalled-row parking target when no spatial
    /// absolute descent applies (reduced motion or an unavailable anchor), so
    /// the next departure starts from where the row is drawn.
    pub park_offset: Option<f32>,
    /// Enter-only: absolute descent endpoints for a recalled row returning to
    /// the departure line. When spatial motion is enabled it takes precedence
    /// over the relative offset resume so the descent stays anchored when the
    /// flow slot glides under it or the dock element never wrote the flow
    /// offset cell; reduced motion ignores it and keeps the row at its slot.
    pub recall_descent: Option<RecallDescent>,
    /// Exit-only: presence generation of this flight; a change resets the
    /// flight state so a recalled notice starts fresh.
    pub phase_generation: u64,
    /// Exit-only: per-frame `(presence generation, landed)` report. The host
    /// unmounts the row from this instead of a wall clock, so a deep row whose
    /// flight outlasts one zone duration is never removed while rising.
    pub finished_feedback: Option<Rc<Cell<(u64, bool)>>>,
    /// Per-frame feedback of the surface's vertical offset: the exit phase
    /// writes it, and a re-entering surface reads it to start its spring from
    /// the position the exit left off at instead of teleporting to the enter
    /// line. Pre-seed with `f32::NAN` for a first arrival.
    pub offset_feedback: Rc<Cell<f32>>,
    /// Exit-only: live handle on this row's glided geometry. The prepaint pass
    /// cancels the difference between the glided top it observes and the one
    /// the layout pass read, keeping the pill's painted position invariant to
    /// column reflow; without this the flight offset absorbs the glide and the
    /// row twitches by the glide's frame delta (amplified down the follower
    /// chain by the hold floors). `None` outside the notice stack.
    pub row_top: Option<Rc<crate::notice_banner::RowGeometry>>,
}

/// Distinct element-state key for an exit-phase element, so the enter spring's
/// state never lingers under the same key once the phase flips.
fn exit_state_id(id: &ElementId) -> ElementId {
    ElementId::Name(format!("{id:?}-exit").into())
}

/// Rises a surface into its resting row and lets it keep travelling upward
/// while fading out. The enter phase is a spring, while the exit is a
/// time-driven ease-out over the exit tier so it can share one curve and one
/// clock with the dock rise. `slide_fade_y` shares one signed offset between
/// both phases, so an entering surface would start above its resting position.
pub fn rise_fade_y(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    mut params: RiseFadeY,
) -> AnyElement {
    let RiseFadeY {
        enter_offset,
        exit_offset,
        tier,
        visible,
        paused,
        landing_offset,
        hold_floor,
        vis_hold_offset,
        vis_pin,
        park_offset,
        recall_descent,
        phase_generation,
        finished_feedback,
        offset_feedback,
        ..
    } = params;
    let spatial = spatial_motion_enabled(tokens);
    let id = id.into();
    if !visible {
        // The transient exit follows the queue at the curve's departure speed
        // until it enters the departure zone, then runs the original ease-out
        // over the final travel; the fade is tied to the painted distance to
        // the dock line and the landed report replaces the wall clock.
        return TimeExit {
            // Suffixed so the enter spring's state never lingers under the
            // same element-state key once the phase flips.
            state_id: exit_state_id(&id),
            element: Some(element),
            duration: phase_duration(tokens, tier, MotionPhase::Exit),
            exit_offset_y: exit_offset,
            landing_offset,
            paused,
            hold_floor,
            animate: spatial,
            phase_generation,
            offset_report: Some(offset_feedback),
            finished_report: finished_feedback,
            row_top: params.row_top.take(),
            layout_top: f32::NAN,
            opacity: 1.0,
            offset_y: 0.0,
            rendered: None,
        }
        .into_any_element();
    }
    // Reduced motion keeps every surface at its layout slot; an absolute
    // window-space descent is itself spatial motion and must not apply there.
    // Endpoints were validated once in `RecallDescent::new`.
    let absolute_descent = if spatial { recall_descent } else { None };
    let (from, target, recalled) = if absolute_descent.is_some() {
        // An absolute recall descent runs as a normal 0..=1 enter spring; the
        // closure maps travel onto the absolute window-space top interval
        // instead of a displacement relative to the slot.
        (0.0, 1.0, true)
    } else {
        // A re-entering surface resumes from the offset the exit left behind:
        // the enter maps progress -> `enter_offset * (1 - progress)`, so
        // resuming at `last` px means starting the spring at
        // `1 - last/enter_offset` (a value above 1 for an offset carried above
        // the resting row).
        let last = offset_feedback.get();
        // Unclamped: the resume start must map back to the exact painted
        // offset (`enter_offset * (1 - from) == last`) for both signs. A row
        // frozen below its slot by a hold floor carries a positive `last`;
        // clamping it to 0 would misread the recall as a fresh arrival and
        // slide the row up to its slot instead of down to the departure line.
        let from = if spatial && last.is_finite() && last != 0.0 {
            1.0 - last / enter_offset
        } else {
            // A row mounting behind a hold-frozen or gliding chain must not
            // paint at its slot first and jump down to the chain tail on the
            // next frame (the per-frame floor clamp would slam it there):
            // start the slide-up from the tail itself. `start_offset` stays at
            // the enter offset when the floor is inert or below it, leaving the
            // fresh-arrival start unchanged.
            let start_offset = if spatial {
                vis_hold_offset.unwrap_or(0.0).max(enter_offset)
            } else {
                0.0
            };
            1.0 - start_offset / enter_offset
        };
        // A recall descent always parks on the departure line, no matter how
        // far the climb had progressed when the duplicate arrived: a tail row
        // recalled mid-climb still sits far above a deep slot, and sliding back
        // to that slot re-crosses the departure position the user just watched
        // it leave — reading as an oversized overshoot below it. Parking on
        // the line keeps the next departure starting from where the user last
        // saw the row. The gate is the presence generation, not the resumed
        // offset's sign: a reopen pushes the generation to at least 1 — from a
        // visible hold (0->1) or from a flight (even, >=2) — while a fresh
        // arrival is 0; the offset feedback alone cannot tell them apart
        // because the enter spring publishes into the same cell it resumes
        // from. A zero offset has no carried position to resume, so it stays
        // on the fresh-arrival path.
        let recalled = params.phase_generation >= 1 && last.is_finite() && last != 0.0;
        (
            from,
            match park_offset {
                Some(park) if recalled => 1.0 - park / enter_offset,
                _ => 1.0,
            },
            recalled,
        )
    };
    let travel = phase_spatial_spring(tokens, tier, MotionPhase::Enter, target).from(from);
    // Hover freezes only a fresh-arrival slide-up: a recalled row (relative or
    // absolute) must finish returning to its parking position even while the
    // pointer rests on it, or the row stays stranded mid-air. A hovered row is
    // itself the pointer target, so the stack clears its hold floor and the
    // fallback enter starts from 0; no `from` range gate is needed.
    let is_fresh_arrival = !recalled;
    let travel = if paused && is_fresh_arrival {
        travel.playback(SpringPlayback::Paused)
    } else {
        travel
    };
    // Publish the spring's painted displacement every frame: a recall descent
    // may be interrupted by a re-exit, and the exit must continue from the
    // position the user actually sees instead of snapping back to the slot.
    VisualSlideSurface {
        element: Some(element),
        opacity: 0.0,
        offset: point(px(0.0), px(0.0)),
        scale: 1.0,
        transform_origin: point(0.5, 0.5),
        rendered: None,
        absolute_top: false,
        offset_report: None,
    }
    .with_spring(id, travel, move |mut surface, travel| {
        // A resumed (recalled) row was fully visible when the duplicate
        // arrived, so its opacity stays 1 regardless of where the spring
        // starts; only a fresh arrival fades in with its slide-up.
        let progress = if recalled {
            1.0
        } else {
            travel.clamp(0.0, 1.0)
        };
        // Hold floor: while the row queues behind a frozen chain, its painted
        // offset may not rise above the chain tail's slot. The clamp also
        // feeds the offset report, so the exit that eventually starts picks
        // up from the clamped position instead of the unclamped slot.
        let mut y = if let Some(descent) = absolute_descent {
            let mut top =
                descent.park_top + (descent.start_top - descent.park_top) * (1.0 - travel);
            if let Some(floor) = descent.floor_top {
                top = top.max(floor);
            }
            top
        } else if let Some(pin) = vis_pin {
            // Exact pin overrides the slot spring in both directions: the row
            // must sit precisely on the departure line or glued to the frozen
            // chain tail, not merely below it.
            pin
        } else if spatial {
            // Unclamped spring: a resumed spring starts above 1 (the exit
            // offset the surface carried), and clamping would snap it to the
            // resting row.
            enter_offset * (1.0 - travel)
        } else {
            // Reduced motion keeps the surface in place and only fades it.
            0.0
        };
        if absolute_descent.is_none()
            && let Some(floor) = vis_hold_offset
        {
            y = y.max(floor);
        }
        surface.offset = point(px(0.0), px(y));
        surface.opacity = progress;
        surface.absolute_top = absolute_descent.is_some();
        surface.offset_report = Some(offset_feedback.clone());
        surface
    })
    .into_any_element()
}

pub fn zoom_fade_in_y(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    offset_y: f32,
    from_scale: f32,
    transform_origin: Point<f32>,
    tier: MotionDuration,
) -> AnyElement {
    zoom_fade_y(
        tokens,
        id,
        element,
        offset_y,
        from_scale,
        transform_origin,
        tier,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn zoom_fade_y(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    offset_y: f32,
    from_scale: f32,
    transform_origin: Point<f32>,
    tier: MotionDuration,
    visible: bool,
) -> AnyElement {
    zoom_slide_fade_axis(
        tokens,
        id,
        element,
        point(0.0, offset_y),
        from_scale,
        transform_origin,
        tier,
        visible,
    )
}

pub fn popover_zoom_enter(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    offset_y: f32,
    transform_origin: Point<f32>,
) -> AnyElement {
    zoom_fade_in_y(
        tokens,
        id,
        element,
        offset_y,
        0.96,
        transform_origin,
        MotionDuration::Micro,
    )
}

pub fn form_enter(tokens: &ThemeTokens, id: impl Into<ElementId>, form: Div) -> AnyElement {
    form_transition(tokens, id, form, true)
}

pub fn form_transition(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    form: Div,
    visible: bool,
) -> AnyElement {
    zoom_fade_y(
        tokens,
        id,
        form,
        10.0,
        0.965,
        point(0.5, 0.5),
        MotionDuration::Control,
        visible,
    )
}

pub fn slide_fade_in_x(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    offset: f32,
    tier: MotionDuration,
) -> AnyElement {
    slide_fade_x(tokens, id, element, offset, tier, true)
}

pub fn slide_fade_x(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    offset: f32,
    tier: MotionDuration,
    visible: bool,
) -> AnyElement {
    zoom_slide_fade_axis(
        tokens,
        id,
        element,
        point(offset, 0.0),
        1.0,
        point(0.5, 0.5),
        tier,
        visible,
    )
}

pub fn toast_transition(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    visible: bool,
) -> AnyElement {
    zoom_slide_fade_axis(
        tokens,
        id,
        element,
        point(14.0, 0.0),
        0.97,
        point(1.0, 0.5),
        MotionDuration::Control,
        visible,
    )
}

pub fn horizontal_reveal(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    expanded_width: f32,
    expanded: bool,
) -> AnyElement {
    let spatial = spatial_motion_enabled(tokens);
    let target = if expanded { 1.0 } else { 0.0 };
    let phase = if expanded {
        MotionPhase::Enter
    } else {
        MotionPhase::Exit
    };
    // Keep the child at natural width while the viewport clips its reveal.
    gpui::div()
        .h_full()
        .flex_none()
        .overflow_hidden()
        .child(element.w(gpui::px(expanded_width)).flex_none())
        .with_spring(
            id,
            phase_spring(tokens, MotionDuration::Control, phase, target),
            move |element, progress| {
                let (extent, opacity) = staggered_reveal_factors(progress, expanded);
                element.opacity(opacity).w(gpui::px(
                    expanded_width * if spatial { extent } else { target },
                ))
            },
        )
        .into_any_element()
}

pub fn vertical_reveal(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    element: Div,
    expanded_height: f32,
    expanded: bool,
) -> AnyElement {
    let spatial = spatial_motion_enabled(tokens);
    let target = if expanded { 1.0 } else { 0.0 };
    let phase = if expanded {
        MotionPhase::Enter
    } else {
        MotionPhase::Exit
    };
    element
        .overflow_hidden()
        .with_spring(
            id,
            phase_spring(tokens, MotionDuration::Micro, phase, target),
            move |element, progress| {
                let (extent, opacity) = staggered_reveal_factors(progress, expanded);
                element.opacity(opacity).h(gpui::px(
                    expanded_height * if spatial { extent } else { target },
                ))
            },
        )
        .into_any_element()
}

pub fn animated_checkmark(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    icon: Svg,
    checked: bool,
) -> AnyElement {
    let spatial = tokens.motion.spatial_enabled;
    let target = if checked { 1.0 } else { 0.0 };
    let motion = if spatial {
        spatial_spring(tokens, MotionDuration::Micro, target)
    } else {
        spring(tokens, MotionDuration::Micro, target)
    };
    icon.with_spring(id, motion, move |icon, visibility| {
        let icon = icon.opacity(visibility.clamp(0.0, 1.0));
        if spatial {
            let scale = lerp(0.84, 1.0, visibility);
            icon.with_transformation(Transformation::scale(size(scale, scale)))
        } else {
            icon
        }
    })
    .into_any_element()
}

pub fn animated_chevron(
    tokens: &ThemeTokens,
    id: impl Into<ElementId>,
    icon: Svg,
    expanded: bool,
) -> AnyElement {
    icon.with_spring(
        id,
        spatial_spring(
            tokens,
            MotionDuration::Control,
            if expanded { 1.0 } else { 0.0 },
        ),
        move |icon, progress| {
            icon.with_transformation(Transformation::rotate(radians(
                progress * std::f32::consts::FRAC_PI_2,
            )))
        },
    )
    .into_any_element()
}

pub fn animated_spinner(tokens: &ThemeTokens, id: impl Into<ElementId>, icon: Svg) -> AnyElement {
    if !spatial_motion_enabled(tokens) {
        return icon.into_any_element();
    }
    icon.with_animation(
        id,
        Animation::new(scaled_duration(tokens, 900))
            .repeat()
            .with_easing(|progress| progress),
        |icon, progress| {
            icon.with_transformation(Transformation::rotate(radians(
                progress * std::f32::consts::TAU,
            )))
        },
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_ZONE: f32 = 200.0;
    const TEST_DURATION: f32 = 1.0;
    const TEST_DT: f32 = 1.0 / 60.0;
    const TEST_FOLLOW_SPEED: f32 = 3.0 * TEST_ZONE / TEST_DURATION;

    fn exit_state_at(remaining: f32) -> TimeExitState {
        TimeExitState {
            remaining,
            curve_elapsed: aligned_curve_elapsed(remaining, TEST_ZONE, TEST_DURATION),
            ..TimeExitState::default()
        }
    }

    fn step_exit(state: &mut TimeExitState, floor: Option<f32>) {
        advance_time_exit(
            state,
            TEST_DT,
            TEST_ZONE,
            TEST_DURATION,
            TEST_FOLLOW_SPEED,
            floor,
            false,
        );
    }

    fn step_paused_exit(state: &mut TimeExitState) {
        advance_time_exit(
            state,
            TEST_DT,
            TEST_ZONE,
            TEST_DURATION,
            TEST_FOLLOW_SPEED,
            None,
            true,
        );
    }

    #[test]
    fn exit_presence_rejects_stale_completion_after_reopen() {
        let mut presence = ExitPresence::visible();
        let generation = presence.begin_exit().expect("visible state can exit");
        assert_eq!(presence.phase(), ExitPhase::Exiting);
        presence.reopen();
        assert_eq!(presence.phase(), ExitPhase::Visible);
        assert!(!presence.finish_exit(generation));
    }

    #[test]
    fn free_head_follows_its_position_curve() {
        let mut state = TimeExitState {
            remaining: 260.0,
            ..TimeExitState::default()
        };
        step_exit(&mut state, None);
        let expected_follow = 260.0 - TEST_FOLLOW_SPEED * TEST_DT;
        assert!(
            (state.remaining - expected_follow).abs() < 1e-3,
            "free head below the zone must advance at the follow speed: expected {expected_follow}, got {}",
            state.remaining
        );

        let mut state = exit_state_at(TEST_ZONE);
        step_exit(&mut state, None);
        let expected_curve = TEST_ZONE * (1.0 - TEST_DT / TEST_DURATION).powi(3);
        assert!(
            (state.remaining - expected_curve).abs() < 1e-3,
            "free head inside the zone must stay on the cubic curve: expected {expected_curve}, got {}",
            state.remaining
        );
    }

    #[test]
    fn follower_catches_a_stationary_predecessor_and_stops() {
        let floor = 70.0;
        let mut state = exit_state_at(floor + 15.0);
        let mut reached = false;
        for frame in 0..30 {
            step_exit(&mut state, Some(floor));
            assert!(
                state.remaining >= floor - 1e-3,
                "follower must never overtake the formation floor: frame {frame}, remaining {}",
                state.remaining
            );
            if (state.remaining - floor).abs() < 1e-3 {
                reached = true;
                break;
            }
        }
        assert!(reached, "follower must catch the stationary floor");
        for frame in 0..10 {
            let before = state.remaining;
            step_exit(&mut state, Some(floor));
            assert!(
                (state.remaining - before).abs() < 1e-4,
                "attached follower must stay still behind a stationary predecessor: frame {frame}, moved {}",
                before - state.remaining
            );
        }
    }

    #[test]
    fn follower_adopts_a_moving_predecessors_speed() {
        let mut floor = 100.0;
        let leader_step = 4.0;
        let mut state = exit_state_at(floor);
        for frame in 0..6 {
            if frame > 0 {
                floor -= leader_step;
            }
            let before = state.remaining;
            step_exit(&mut state, Some(floor));
            if frame > 0 {
                assert!(
                    (state.remaining - floor).abs() < 1e-3,
                    "follower must stay attached to the moving floor: frame {frame}, expected {floor}, got {}",
                    state.remaining
                );
                let moved = before - state.remaining;
                assert!(
                    (moved - leader_step).abs() < 1e-2,
                    "attached follower must move at the leader's speed: frame {frame}, moved {moved}, leader moved {leader_step}"
                );
            }
        }
    }

    /// The queue speed is owned by the head: rows hand off at the departed
    /// head's final speed and keep it through every following handoff instead
    /// of re-reading their own lower curve position (which would bump the
    /// whole formation on each removal).
    #[test]
    fn head_handoff_keeps_the_queue_speed_constant() {
        const PITCH: f32 = 40.0;
        const LAND_PX: f32 = 28.0;
        let mut rows: Vec<(usize, TimeExitState)> = [60.0, 100.0, 140.0]
            .into_iter()
            .enumerate()
            .map(|(id, remaining)| (id, exit_state_at(remaining)))
            .collect();
        let mut deltas: Vec<Vec<f32>> = vec![Vec::new(); 3];
        let mut first_handoff: Option<usize> = None;
        for frame in 0..40 {
            let previous = rows
                .iter()
                .map(|(_, state)| state.remaining)
                .collect::<Vec<_>>();
            for (index, (_, state)) in rows.iter_mut().enumerate() {
                let floor = (index > 0).then(|| previous[index - 1] + PITCH);
                step_exit(state, floor);
            }
            for (index, (id, state)) in rows.iter().enumerate() {
                deltas[*id].push(previous[index] - state.remaining);
            }
            let head_landed = rows[0].1.remaining <= LAND_PX;
            if head_landed {
                first_handoff.get_or_insert(frame);
                rows.remove(0);
            }
            if rows.is_empty() {
                break;
            }
        }
        let handoff_frame = first_handoff.expect("the head must reach its landing point");
        let reference = deltas[1][handoff_frame];
        assert!(
            reference > 0.0,
            "the head must hand off a positive queue speed, got {reference}"
        );
        // The new head's first moved frame after handoff must already equal
        // its pre-handoff speed; the old per-row curve would jump upward.
        assert!(
            (deltas[1][handoff_frame + 1] - reference).abs() < 1e-2,
            "new head speed must stay continuous across handoff: before {reference}, after {}",
            deltas[1][handoff_frame + 1]
        );
        for id in [1, 2] {
            for (offset, delta) in deltas[id].iter().enumerate().skip(handoff_frame + 1) {
                assert!(
                    (delta - reference).abs() < 1e-2,
                    "row {id} must keep the final queue speed after handoff: frame {offset}, expected {reference}, got {delta}"
                );
            }
        }
    }

    /// A row held while the head keeps moving loses its speed; after the head
    /// leaves and the hold releases, the new head picks up the speed of its
    /// own current position curve instead of the stale inherited speed.
    #[test]
    fn released_stopped_row_uses_its_current_curve_speed() {
        let mut floor = 100.0;
        let leader_step = 4.0;
        let mut state = exit_state_at(floor);
        for frame in 0..3 {
            if frame > 0 {
                floor -= leader_step;
            }
            step_exit(&mut state, Some(floor));
        }
        let held_remaining = state.remaining;
        assert!((held_remaining - floor).abs() < 1e-3);
        for frame in 0..3 {
            step_paused_exit(&mut state);
            assert!(
                (state.remaining - held_remaining).abs() < 1e-4,
                "a stopped row must have zero speed: frame {frame}, remaining {}",
                state.remaining
            );
        }
        // The predecessor left while the row was held; release as new head.
        let before = state.remaining;
        step_exit(&mut state, None);
        let moved = before - state.remaining;
        let s = 1.0 - (before / TEST_ZONE).cbrt();
        let expected_remaining = TEST_ZONE * (1.0 - (s + TEST_DT / TEST_DURATION)).powi(3);
        let expected_moved = before - expected_remaining;
        assert!(
            (moved - expected_moved).abs() < 1e-2,
            "released row must take its current position curve speed: expected {expected_moved}, got {moved}"
        );
        assert!(
            (moved - leader_step).abs() > 1e-2,
            "released row must not reuse the inherited speed {leader_step}, got {moved}"
        );
    }

    #[test]
    fn follower_resumes_its_curve_when_a_stationary_predecessor_leaves() {
        let floor = 70.0;
        let mut state = exit_state_at(floor);
        for _ in 0..5 {
            step_exit(&mut state, Some(floor));
        }
        assert!((state.remaining - floor).abs() < 1e-3);
        let before = state.remaining;
        step_exit(&mut state, None);
        assert!(
            before - state.remaining > 1e-3,
            "a new head must resume its own curve when a stationary predecessor leaves instead of freezing at zero inherited speed: moved {}",
            before - state.remaining
        );
    }
}
