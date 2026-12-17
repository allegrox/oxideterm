use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    Animation, AnimationExt, AnyElement, App, Bounds, Div, Element, ElementId, FontWeight,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, ParentElement, Pixels, Styled,
    Window, div, point, prelude::*, px, relative, rgb, rgba, svg,
};
use oxideterm_theme::ThemeTokens;

use crate::motion::{
    EXIT_FADE_BAND_PX, ExitPhase, MotionDuration, MotionPhase, RecallDescent, RiseFadeY,
    phase_duration, reflow_blend, rise_fade_y, spatial_motion_enabled, surface_opacity,
};

const ENTER_OFFSET_Y: f32 = 14.0;
/// Resting top edge as a fraction of the window height (0.75 of the way up
/// from the bottom).
const RISING_NOTICE_TOP_RATIO: f32 = 0.25;
/// Translucent severity tint behind the count pill.
const BADGE_BACKGROUND_ALPHA: u32 = 0x1a;
/// Arrival flash duration; the decay shape mirrors the terminal bell's soft
/// flash, brightened because a pill is far smaller than a full-screen flash
/// and must read clearly at the same alpha budget. Sized so the second blink
/// ends exactly when the animation does, leaving no idle tail.
const NOTICE_FLASH_DURATION_MS: u64 = 500;
/// Peak alpha of the arrival flash. The bell's 46 is tuned for a full-screen
/// wash; a small pill needs a stronger peak for the pulse to register.
const NOTICE_FLASH_MAX_ALPHA: f32 = 110.0;
/// The arrival flash blinks twice over its duration: each pulse spans this
/// fraction of the timeline (225ms), with a dark gap between them.
const NOTICE_FLASH_PULSE_SPAN: f32 = 0.45;
/// Normalized start of the second blink, pinned to the end of the timeline so
/// changing the span cannot silently clip it; the dark gap between the two
/// blinks is whatever remains between them (50ms at the current values).
const NOTICE_FLASH_SECOND_PULSE_START: f32 = 1.0 - NOTICE_FLASH_PULSE_SPAN;
/// Rise fraction of each blink: a fast attack into the peak makes the pulse
/// read as a blink instead of a single fade.
const NOTICE_FLASH_ATTACK: f32 = 0.25;
/// Almost opaque so the terminal behind the notice cannot wash out the text.
const SURFACE_ALPHA: u32 = 0xf7;
const CLOSE_BUTTON_SIZE: f32 = 16.0;
const CLOSE_ICON_SIZE: f32 = 12.0;
/// The close chip sits on the corner arc, so it must be able to stick out of
/// the rectangle; the hover body grows around it to keep the whole chip live.
const CLOSE_CHIP_SIZE: f32 = 18.0;
/// Severity tile and glyph scale together; the glyph keeps the 26/18 inset
/// ratio at the smaller 24px tile.
const VARIANT_ICON_CHIP: f32 = 28.0;
const VARIANT_ICON_SIZE: f32 = 24.75;
/// Fixed notice width sits above the shared toast metric so descriptions get
/// more room before wrapping.
const NOTICE_EXTRA_WIDTH: f32 = 64.0;
/// A docked persistent notice must keep this much clearance below the window
/// top edge so the protruding close chip and its hover bounds stay inside the
/// viewport. The chip reaches at most half its diameter above the surface.
pub const DOCK_TOP_MARGIN: f32 = CLOSE_CHIP_SIZE / 2.0;

/// Rows that may rest in the dock pile at once. A deeper row holds at the
/// pile's measured bottom edge instead of docking into a lower flex slot, so
/// the backlog queue slides up in order as evictions free slots. Must match
/// the host's eviction limit, which re-exports this constant.
pub const DOCK_PILE_ROWS: usize = 3;

/// The dock line: a transient pill whose painted bottom edge reaches this
/// window-space y has finished its ascent.
pub fn rising_notice_dock_line() -> f32 {
    DOCK_TOP_MARGIN
}
/// Extra travel beyond the resting line so an exiting transient notice clears
/// the top edge before it finishes fading. The dock rise uses the same
/// reference distance so both motions share one exit speed.
pub const EXIT_HEADROOM: f32 = 56.0;

/// Severities exposed by the rising notice. The set stays small so the leading
/// tile and the text color read unambiguously at a glance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RisingNoticeKind {
    Info,
    Error,
}

/// Foreground used for the notice text and its severity accents.
pub fn rising_notice_foreground(tokens: &ThemeTokens, kind: RisingNoticeKind) -> u32 {
    match kind {
        RisingNoticeKind::Info => tokens.ui.text,
        RisingNoticeKind::Error => tokens.ui.error,
    }
}

pub struct RisingNoticeView {
    pub id: u64,
    pub phase: ExitPhase,
    pub count: u32,
    /// Aggregation generation; embedding it in the flash element id replays
    /// the arrival flash whenever the counter grows.
    pub generation: u64,
    /// Presence generation of the current exit/recall phase; each exit bumps
    /// it, so exit element state keyed on it resets per flight instead of
    /// resuming a recalled notice's previous ascent.
    pub phase_generation: u64,
    pub kind: RisingNoticeKind,
    /// Whether the arrival flash overlay should render right now: the caller's
    /// intent folded with the replay gate, so a dock-time remount or an exit's
    /// first frame never replays the flash for free. A count bump after the
    /// exit started is a real arrival and replays it.
    pub flash: bool,
    /// Per-message font color; `None` falls back to the theme color for the
    /// kind so notices follow the active theme by default.
    pub foreground: Option<u32>,
    /// Pointer rests on this notice: freeze the drift and reveal the close
    /// affordance. The host tracks it because hover must outlive a frame.
    pub hovered: bool,
    /// The row sits in the settled dock pile. Pile rows own no hover
    /// authority (chip only); a climbing row is queue territory and its
    /// hover still freezes the rise.
    pub in_pile: bool,
    /// Host-rendered text so callers can plug in their own selection/copy
    /// pipeline instead of accepting a plain label string here.
    pub title: AnyElement,
    pub description: Option<AnyElement>,
    pub close: Option<AnyElement>,
    /// Docks at the top edge after the dwell instead of fading out, and is
    /// dismissed only through the close affordance.
    pub persistent: bool,
    /// The dock depth cap chose this docked notice for eviction: it glides up
    /// out of the dock stack instead of rising, and the queue drops its row
    /// once the glide clears the window top.
    pub dock_evicted: bool,
    /// Called once the dock rise lands in its slot, so the host can mark the
    /// row as settled; the overflow squeeze itself waits for
    /// [`Self::on_reach_pile`], which fires when the next arrival touches the
    /// pile's bottom edge.
    pub on_dock_complete: Option<Rc<dyn Fn(&mut App)>>,
    /// Called once when the climbing row first touches the pile's measured
    /// bottom edge; runs the overflow squeeze before the row itself can settle,
    /// so the freed slot is ready by the time it arrives.
    pub on_reach_pile: Option<Rc<dyn Fn(&mut App)>>,
    /// Host hover lifecycle hook. The UI reports `true` only after real
    /// pointer movement over the pill, reports `false` on pointer exit, and
    /// queues a release when a flow/dock remount disarms the gate; the host
    /// must own the persisted hover authority and clear it for drained ids.
    pub on_hover: Option<Box<dyn Fn(&bool, &mut gpui::Window, &mut gpui::App)>>,
}

/// One flow row's painted geometry, written by `RowGlide` each frame. The exit
/// needs both the row top and the measured pill height to derive the row's own
/// landing offset (bottom edge on the dock line).
#[derive(Default)]
pub struct RowGeometry {
    /// Window-space painted row top; 0 until the first paint, which every
    /// reader treats as "not measured" (`top > 0`).
    pub top: Cell<f32>,
    /// Measured pill height; 0 until the first paint.
    pub height: Cell<f32>,
}

/// Absolute window-space start of one recall descent, captured once per
/// reopen generation. Both modes share it: a persistent dock row captures the
/// dock probe before it leaves the dock stack, while a flow-row reopen captures
/// the painted `row_top + exit_offset` pair.
#[derive(Clone, Copy)]
struct RecallAnchor {
    generation: u64,
    start_top: f32,
    from_dock: bool,
}

/// Which stack owns the pill's current element mount. Transitioning between
/// stacks remounts the pill, so the row state migrates once in
/// [`RisingNoticeMotion::enter_stage`].
#[derive(Clone, Copy)]
enum NoticeStage {
    Flow,
    Dock,
}

/// Per-mount hover activation gate shared by the pill's GPUI hover and mouse
/// move listeners. Named lifecycle operations make the host contract explicit:
/// `engage` reports entry after real pointer movement, `release` reports exit
/// or disarms a remount.
#[derive(Default)]
struct HoverGate {
    active: Cell<bool>,
}

impl HoverGate {
    fn engage(&self) -> bool {
        !self.active.replace(true)
    }

    fn release(&self) -> bool {
        self.active.replace(false)
    }

    fn is_active(&self) -> bool {
        self.active.get()
    }
}

/// All per-row motion handles needed to render one pill, cloned out under a
/// single row-map borrow.
struct RowHandles {
    flow: Rc<RowGeometry>,
    dock: Rc<RowGeometry>,
    exit_offset: Rc<Cell<f32>>,
    finished: Rc<Cell<(u64, bool)>>,
    dock_alpha: Rc<Cell<f32>>,
    hover_gate: Rc<HoverGate>,
}

impl RowHandles {
    fn from_row(row: &RowMotion) -> Self {
        Self {
            flow: row.flow.clone(),
            dock: row.dock.clone(),
            exit_offset: row.exit_offset.clone(),
            finished: row.finished.clone(),
            dock_alpha: row.dock_alpha.clone(),
            hover_gate: row.hover_gate.clone(),
        }
    }
}

/// Every per-row motion cell, grouped so one map owns a row's whole motion
/// state: pruning cannot forget a table that a later field would otherwise
/// need. The cells stay separate `Rc`s because the render elements hold
/// standing handles to them across frames.
struct RowMotion {
    /// Painted geometry of the flow row, written by `RowGlide` each frame.
    flow: Rc<RowGeometry>,
    /// Last painted exit offset; a reopened row starts its enter spring from
    /// here so an aggregated mid-drift notice descends from where it visibly
    /// was instead of teleporting to the enter line. NaN before the first exit
    /// frame.
    exit_offset: Rc<Cell<f32>>,
    /// `(presence generation, landed)` report, written by the exit surface each
    /// frame. The host unmounts a row from this report instead of a wall-clock
    /// deadline: deep rows follow the queue before their ease-out zone, so
    /// their flight outlasts one zone duration and a deadline would remove
    /// them while still visibly rising.
    finished: Rc<Cell<(u64, bool)>>,
    /// Painted geometry of the row in the dock stack, recorded by a probe
    /// inside the dock rise element. The pile's bottom edge — the depth-cap
    /// squeeze trigger — is derived from these cells so rows of varying
    /// heights are measured, never assumed.
    dock: Rc<RowGeometry>,
    /// Eviction fade opacity, written by the rise element's prepaint and
    /// applied by its request_layout one frame later: layout style must be
    /// final before prepaint, so the fresh alpha cannot be applied in the same
    /// frame it is computed.
    dock_alpha: Rc<Cell<f32>>,
    /// The row mounted while a hover-frozen suffix was held. Its entry
    /// placement (departure line, or glued to the chain tail) sticks until the
    /// row departs or is recalled: the pin value is recomputed each frame, but
    /// eligibility must outlive the hover or a release before the dwell ends
    /// would drop the row back onto its layout slot mid-dwell.
    held: bool,
    /// Whether the row rendered in the dock stack last frame, used to detect
    /// the dock→flow transition of a recalled persistent row.
    in_dock: bool,
    /// Absolute start top for the current reopen generation. Parking on a
    /// moving flow slot would otherwise chase the RowGlide lift and slide the
    /// row down before its next departure.
    recall_anchor: Option<RecallAnchor>,
    /// Whether real pointer movement has engaged hover on this pill mount.
    /// GPUI fires `on_hover(true)` when layout merely appears under a
    /// stationary cursor; treating that as user intent would pause a fresh
    /// notice invisible at its enter start and freeze its lifecycle forever.
    /// Only a MouseMove while over the pill may engage the freeze.
    hover_gate: Rc<HoverGate>,
}

impl Default for RowMotion {
    fn default() -> Self {
        Self {
            flow: Rc::new(RowGeometry::default()),
            // NaN marks "never published an exit displacement"; a row without
            // one must start its enter spring from its slot, not from zero.
            exit_offset: Rc::new(Cell::new(f32::NAN)),
            finished: Rc::new(Cell::new((0, false))),
            dock: Rc::new(RowGeometry::default()),
            // Fully opaque until an eviction fade writes a lower value.
            dock_alpha: Rc::new(Cell::new(1.0)),
            held: false,
            in_dock: false,
            recall_anchor: None,
            hover_gate: Rc::new(HoverGate::default()),
        }
    }
}

/// Shared motion state for a workspace's rising notices, keyed by notice id.
/// Owned by the host and handed to [`rising_notice_stack`], so the view struct
/// and the queue carry no shared-cell plumbing. Row entries for notices that
/// are no longer rendered are pruned each frame.
#[derive(Clone, Default)]
pub struct RisingNoticeMotion {
    rows: Rc<RefCell<std::collections::HashMap<u64, RowMotion>>>,
    /// Stage transitions that disarmed an active hover gate, queued for the
    /// host to clear its hover authority after the render pass. Kept next to
    /// the gate so a remount can never reset the UI side without releasing
    /// the host side.
    hover_releases: Rc<RefCell<Vec<u64>>>,
}

impl RisingNoticeMotion {
    /// Run `read` against the row's motion entry, creating it on first use.
    fn with_row<T>(&self, id: u64, read: impl FnOnce(&RowMotion) -> T) -> T {
        let mut rows = self.rows.borrow_mut();
        read(rows.entry(id).or_default())
    }

    /// Painted geometry of a flow row, used both to render and to measure a
    /// row's live position (the duplicate-recall window classification).
    pub fn row_geometry(&self, id: u64) -> Rc<RowGeometry> {
        self.with_row(id, |row| row.flow.clone())
    }

    /// Painted exit displacement cell of a flow row, or NaN before the first
    /// exit frame. Together with [`Self::row_geometry`] this gives the pill's
    /// live painted top, and the render surface resumes its enter spring from
    /// the same cell.
    pub fn exit_offset(&self, id: u64) -> Rc<Cell<f32>> {
        self.with_row(id, |row| row.exit_offset.clone())
    }

    fn held_entry(&self, id: u64) -> bool {
        self.rows.borrow().get(&id).is_some_and(|row| row.held)
    }

    fn mark_held_entry(&self, id: u64) {
        self.rows.borrow_mut().entry(id).or_default().held = true;
    }

    fn clear_held_entry(&self, id: u64) {
        if let Some(row) = self.rows.borrow_mut().get_mut(&id) {
            row.held = false;
        }
    }

    /// Disarms a row's hover gate for a remount and queues the matching host
    /// release. Single entry so clearing the gate cannot forget to tell the
    /// host, which would leave `hovered_at` stuck on the old mount.
    fn disarm_hover(&self, id: u64, gate: &HoverGate) {
        if gate.release() {
            self.hover_releases.borrow_mut().push(id);
        }
    }

    /// Hands the host every release queued by stage transitions during the
    /// last render so it can clear shell hover authority for those rows.
    pub fn drain_hover_releases(&self) -> Vec<u64> {
        self.hover_releases.borrow_mut().drain(..).collect()
    }

    /// Enter the row's render stage, migrate its recall anchor and hover gate
    /// on stack switches, and return every handle the pill needs under one
    /// row-map borrow.
    fn enter_stage(&self, id: u64, stage: NoticeStage, phase_generation: u64) -> RowHandles {
        let mut rows = self.rows.borrow_mut();
        let row = rows.entry(id).or_default();
        match stage {
            NoticeStage::Dock => {
                if !row.in_dock {
                    // Entering the dock remounts the pill under a new element
                    // path; any pending recall anchor belongs to the previous
                    // flow visit and must not leak into the dock stage.
                    self.disarm_hover(id, &row.hover_gate);
                }
                row.in_dock = true;
                row.recall_anchor = None;
            }
            NoticeStage::Flow => {
                if row.in_dock {
                    row.in_dock = false;
                    // Leaving the dock mounts the pill back in the flow stack;
                    // the old dock hover gate does not belong to this mount,
                    // and the dock probe still holds the last painted top for
                    // the reopen generation.
                    self.disarm_hover(id, &row.hover_gate);
                    let top = row.dock.top.get();
                    row.recall_anchor = (top.is_finite() && top > 0.0).then_some(RecallAnchor {
                        generation: phase_generation,
                        start_top: top,
                        from_dock: true,
                    });
                }
            }
        }
        RowHandles::from_row(row)
    }

    /// Absolute window-space top where the current reopen generation started,
    /// captured once per generation. Both modes share it:
    /// - on the first flow frame after dock stage, [`Self::enter_stage`]
    ///   captured the dock probe before the dock element is gone;
    /// - a flow-row reopen captures the painted `row_top + last_offset` pair,
    ///   which stays fixed while the RowGlide slot can still be moving.
    ///
    /// A later reopen bumps the generation and replaces the stale anchor.
    fn recall_start(
        &self,
        id: u64,
        phase_generation: u64,
        row_top: f32,
        last_offset: f32,
    ) -> Option<RecallAnchor> {
        let mut rows = self.rows.borrow_mut();
        let row = rows.entry(id).or_default();
        if let Some(anchor) = row.recall_anchor {
            if anchor.generation == phase_generation {
                return Some(anchor);
            }
            row.recall_anchor = None;
        }
        if phase_generation == 0 {
            return None;
        }
        let start = row_top + last_offset;
        let valid = row_top.is_finite()
            && row_top > 0.0
            && last_offset.is_finite()
            && last_offset != 0.0
            && start.is_finite();
        row.recall_anchor = valid.then_some(RecallAnchor {
            generation: phase_generation,
            start_top: start,
            from_dock: false,
        });
        row.recall_anchor
    }

    /// Painted geometry of a dock-stack row, for the same host-side recall
    /// classification: docked, climbing, and backlog-hold rows all measure
    /// here instead of the stale flow probe.
    pub fn dock_row_geometry(&self, id: u64) -> Rc<RowGeometry> {
        self.with_row(id, |row| row.dock.clone())
    }

    /// Whether the exit flight `generation` of row `id` has painted its fade
    /// endpoint, so the host may unmount it.
    pub fn is_finished(&self, id: u64, generation: u64) -> bool {
        self.rows
            .borrow()
            .get(&id)
            .is_some_and(|row| row.finished.get() == (generation, true))
    }

    fn prune_rows(&self, keep: &[u64]) {
        self.rows.borrow_mut().retain(|id, _| keep.contains(id));
    }
}

/// Severity badge shown at the leading edge of a notice: an outline-circle
/// glyph (exclamation point for info, letter-x for error) tinted with the
/// severity color. The 3px stroke keeps the glyph legible on elevated surfaces.
pub fn rising_notice_icon(tokens: &ThemeTokens, kind: RisingNoticeKind) -> Div {
    let (path, color) = match kind {
        RisingNoticeKind::Info => ("status/info-i.svg", tokens.ui.success),
        RisingNoticeKind::Error => ("status/error-x.svg", tokens.ui.error),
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

fn rising_notice_badge(tokens: &ThemeTokens, kind: RisingNoticeKind, count: u32) -> Div {
    let color = match kind {
        // Match the leading tile so one notice never mixes two severity hues.
        RisingNoticeKind::Info => tokens.ui.success,
        RisingNoticeKind::Error => tokens.ui.error,
    };
    let height = tokens.metrics.ui_text_xs + tokens.spacing.two;
    // A soft tinted pill keeps the title dominant while the severity color
    // still carries the count.
    let label = if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .min_w(px(height))
        .h(px(height))
        .px(px(tokens.spacing.one))
        // A little extra separation from the title keeps the pill from reading
        // as part of the message text.
        .ml(px(tokens.spacing.one))
        .rounded_full()
        .bg(rgba((color << 8) | BADGE_BACKGROUND_ALPHA))
        .text_size(px(tokens.metrics.ui_text_xs))
        .font_weight(FontWeight::MEDIUM)
        // The fill is a 10% severity tint, so the label must follow the theme's
        // body color; white would vanish on light themes such as paper-oxide.
        .text_color(rgb(tokens.ui.text))
        .child(label)
}

/// A persistent notice whose dwell ended lives in the dock stack. The stack
/// split, the per-notice motion branch, and the queue's dock accounting must
/// agree on this predicate, so it is shared instead of copied.
pub fn is_docked_notice(persistent: bool, phase: ExitPhase) -> bool {
    persistent && phase == ExitPhase::Exiting
}

/// Pointer authority over a row's motion: a hover on a row still in the queue
/// (flow stack, or climbing to the dock) freezes it and the rows behind it,
/// while a settled pile row's hover only reveals the close chip. The dock
/// rise's climb pause reads this rule; the shell's queue gate only treats
/// flow-column rows as reading stops, because a dock row's position does not
/// depend on flow slot reflow.
pub fn hover_holds_queue(hovered: bool, in_pile: bool) -> bool {
    hovered && !in_pile
}

/// Dock-stage placement for one row: the pile slot it floors against and its
/// position in the arriving column. Only dock rows carry one.
#[derive(Clone, Default)]
struct RisingNoticeDockSlot {
    /// Painted geometry of the row docked immediately before this one; its
    /// bottom edge is the squeeze trigger line. `None` for the pile head.
    pile_bottom_cell: Option<Rc<RowGeometry>>,
    /// Zero-based position of this row among the live dock rows (push order).
    /// Rows beyond the visible pile cap never dock: they hold at the pile's
    /// measured bottom edge and slide up in order as evictions free slots, so
    /// the pile itself never grows past the cap during a backlog.
    queue_index: usize,
}

/// Formation slot the queue resolves for one flow row: the shared departure
/// line and the per-row floors are computed once by [`rising_notice_stack`],
/// so a row receives its plan instead of a dozen positional arguments.
#[derive(Clone, Default)]
struct RisingNoticeRowPlan {
    /// Where this row's painted top must end up for the pill's bottom edge to
    /// sit on the dock line. Deep rows travel farther than the shared exit
    /// offset; that extra distance is covered by the constant-speed follow
    /// phase, not by a longer curve.
    landing_offset: f32,
    /// The hovered row itself: frozen in place while the pointer rests on it.
    exit_paused: bool,
    /// Spacing floor under the row ahead's last painted bottom, one pitch.
    exit_hold: Option<f32>,
    /// The same floor applied to a visible row's slot.
    vis_hold: Option<f32>,
    /// Exact entry position for a row that mounted while the chain was
    /// hover-frozen: the departure line, or the frozen tail.
    vis_pin: Option<f32>,
    /// The hovered row and every row behind it freeze with the pointer.
    pinned: bool,
    /// Present only for a row that already moved into the dock stack.
    dock: Option<RisingNoticeDockSlot>,
}

/// `exit_offset` drives the fade-out travel for transient notices resting in
/// the main stack. A persistent notice whose dwell ended moves into the dock
/// stack and instead performs a bounds-aware dock rise (see [`DockRiseElement`])
/// from its former resting row to its dock slot, without fading.
/// `resting_line` is the departure line the whole formation shares, resolved
/// once by the stack so no row re-derives it from `exit_offset`.
fn rising_notice(
    tokens: &ThemeTokens,
    view: RisingNoticeView,
    exit_offset: f32,
    resting_line: f32,
    motion: &RisingNoticeMotion,
    plan: RisingNoticeRowPlan,
) -> AnyElement {
    let RisingNoticeRowPlan {
        landing_offset,
        exit_paused,
        exit_hold,
        vis_hold,
        vis_pin,
        pinned,
        dock,
    } = plan;
    let dock_stage = is_docked_notice(view.persistent, view.phase);
    let stage = if dock_stage {
        NoticeStage::Dock
    } else {
        NoticeStage::Flow
    };
    // Fetch every motion handle under one map borrow; the stage entry also
    // migrates the recall anchor and queues any hover release a remount needs.
    let handles = motion.enter_stage(view.id, stage, view.phase_generation);
    let border_color = match view.kind {
        RisingNoticeKind::Info => rgb(tokens.ui.border),
        RisingNoticeKind::Error => rgba((tokens.ui.error << 8) | 0x80),
    };
    // Notices sit over terminal content, so the surface stays nearly opaque
    // instead of tinting the text background with the severity color.
    let surface_bg = rgba((tokens.ui.bg_elevated << 8) | SURFACE_ALPHA);
    let foreground = view
        .foreground
        .unwrap_or_else(|| rising_notice_foreground(tokens, view.kind));
    // Place the chip centre on the 45° point of the corner arc: the arc sits
    // `radius - radius/√2` inside each edge, so the chip's negative offsets
    // reach exactly that point while the row's hit area stays the pill.
    // Match the bottom-right toast card radius (radii.md) so the two notice
    // surfaces read as one family; the close chip centre derives from this
    // radius to stay on the 45° arc.
    let radius = tokens.radii.md;
    let corner_arc_inset = radius - radius / std::f32::consts::SQRT_2;
    let close_reach = (CLOSE_CHIP_SIZE / 2.0 - corner_arc_inset).max(0.0);
    let text = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(tokens.spacing.one))
        .child(
            div()
                .min_w_0()
                .font_weight(FontWeight::SEMIBOLD)
                .child(view.title),
        )
        .when_some(view.description, |column, description| {
            column.child(div().min_w_0().opacity(0.85).child(description))
        });
    // The arrival flash reuses the terminal bell's soft-flash decay shape
    // (immediate attack, smooth exponential-ish decay) so a new notice draws
    // the eye like BEL does on the terminal. It renders in both stacks, and
    // the aggregation generation embedded in its id replays it whenever the
    // counter grows — including for notices already docked at the top.
    let flash_accent = match view.kind {
        RisingNoticeKind::Info => tokens.ui.accent,
        RisingNoticeKind::Error => tokens.ui.error,
    };
    let surface = div()
        .relative()
        .flex()
        .items_center()
        .gap(px(tokens.spacing.two))
        .min_w_0()
        // Fixed width keeps every notice the same box so the rising column
        // reads as one stack instead of ragged pills.
        .w(px(tokens.metrics.ui_toast_width + NOTICE_EXTRA_WIDTH))
        .overflow_hidden()
        .rounded(px(tokens.radii.md))
        .border_1()
        .border_color(border_color)
        .bg(surface_bg)
        .px(px(tokens.spacing.three))
        .py(px(tokens.spacing.one))
        .text_size(px(tokens.metrics.ui_text_sm))
        .text_color(rgb(foreground))
        .shadow_lg()
        .when(
            tokens.motion.enabled && view.flash,
            |surface| {
                surface.child(
                    div()
                        .absolute()
                        .inset_0()
                        // The surface's overflow_hidden does not clip absolute
                        // children in GPUI, so the flash must round itself.
                        .rounded(px(tokens.radii.md))
                        .with_animations(
                            // The generation in the id remounts the animation whenever
                            // the counter grows, replaying the flash on aggregates.
                            gpui::ElementId::Name(
                                format!("rising-notice-flash-{}-{}", view.id, view.generation)
                                    .into(),
                            ),
                            vec![Animation::new(std::time::Duration::from_millis(
                                NOTICE_FLASH_DURATION_MS,
                            ))],
                            move |flash, _, delta| {
                                // Two bell-style blinks per flash: a fast attack
                                // into the peak, then the bell's smooth decay,
                                // with a dark gap between the blinks.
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
                                    blink(
                                        ((delta - start) / NOTICE_FLASH_PULSE_SPAN).clamp(0.0, 1.0),
                                    )
                                };
                                let fade = pulse(delta, 0.0)
                                    .max(pulse(delta, NOTICE_FLASH_SECOND_PULSE_START));
                                let alpha =
                                    (fade * NOTICE_FLASH_MAX_ALPHA).round().clamp(0.0, 255.0)
                                        as u32;
                                flash.bg(rgba((flash_accent << 8) | alpha))
                            },
                        ),
                )
            },
        )
        .child(rising_notice_icon(tokens, view.kind))
        // Theme divider between the severity glyph and the message; it
        // stretches with the row so multi-line descriptions keep it aligned.
        .child(
            div()
                .flex_none()
                .w(px(1.0))
                .self_stretch()
                .bg(rgb(tokens.ui.border)),
        )
        .child(text)
        .when(view.count > 1, |surface| {
            surface.child(rising_notice_badge(tokens, view.kind, view.count))
        });
    // The hover body is stateful so it can report pointer entry/exit; the
    // plain wrapper keeps the animation element's type independent of that.
    let body = div()
        .relative()
        .id(gpui::ElementId::Name(
            format!("rising-notice-{}", view.id).into(),
        ))
        // Keyboard input (e.g. Ctrl+C after selecting notice text) suppresses
        // hover by default and fires a spurious hover-exit that would release
        // the reading freeze; hit-testing must stay independent of input
        // modality while the pointer has not moved.
        .hover_listener_mode(gpui::HoverListenerMode::InputModalityIndependent)
        // The hover hit area is the pill itself: the pointer on the gap above
        // a row must not hold the queue. The chip keeps its corner-overlap
        // look via negative offsets, which extend only the chip's own hit
        // area, not the row's.
        .child(surface)
        .when_some(view.close, |body, close| {
            // The chip overlaps the rounded corner instead of taking row space;
            // it is revealed by the host hover state rather than group hover so
            // the same state can also freeze the drift.
            body.child(
                div()
                    .absolute()
                    .top(px(-close_reach))
                    .right(px(-close_reach))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(CLOSE_CHIP_SIZE))
                    .rounded_full()
                    .border_1()
                    .border_color(border_color)
                    .bg(surface_bg)
                    .opacity(if view.hovered { 1.0 } else { 0.0 })
                    .child(close),
            )
        })
        .when_some(view.on_hover, |body, on_hover| {
            let on_hover: Rc<dyn Fn(&bool, &mut gpui::Window, &mut gpui::App)> =
                Rc::from(on_hover);
            let hover_gate = handles.hover_gate.clone();
            let hover_exit = on_hover.clone();
            let gate_for_exit = hover_gate.clone();
            body.on_hover(move |hovered, window, cx| {
                // A layout appearing under a stationary cursor also reports
                // hovered=true; only movement may engage the freeze, so ignore
                // entry here and disarm/forward on exit.
                if !hovered && gate_for_exit.release() {
                    hover_exit(&false, window, cx);
                }
            })
            .on_mouse_move(move |_, window, cx| {
                if hover_gate.engage() {
                    on_hover(&true, window, cx);
                }
            })
        });
    let pill = div().child(body);
    if dock_stage {
        let dock = dock.unwrap_or_default();
        // The notice lives in the dock stack; its travel is a bounds-aware
        // opaque rise that starts where it left the flow stack and lands on
        // its own dock slot. An evicted row renders through the very same
        // element: its dock clamp lifts and the shared curve carries it out
        // past the window top, fading over the transient's band — one
        // element, one state, one probe chain, exactly like the flow queue.
        // The probe records the painted geometry so the pile's bottom edge is
        // measured per row, and the row behind it can trigger the depth-cap
        // squeeze exactly when it reaches that edge.
        return DockRiseElement {
            id: gpui::ElementId::Name(format!("rising-notice-dock-{}", view.id).into()),
            child: Some(
                GeometryProbe {
                    geometry: handles.dock,
                    child: Some(pill.into_any_element()),
                }
                .into_any_element(),
            ),
            gap: tokens.spacing.two,
            base_seconds: phase_duration(tokens, MotionDuration::Drift, MotionPhase::Exit)
                .as_secs_f32(),
            animate: spatial_motion_enabled(tokens),
            rise_from_y: handles.flow,
            on_completed: view.on_dock_complete.clone(),
            // Hover freeze applies to a row still climbing (not yet in the
            // pile): the pointer catches it mid-rise and the queue piles up
            // behind the frozen probe, exactly like the flow hold. A settled
            // pile row owns no hover authority — the dock roll must not
            // stall under a stationary cursor.
            paused: hover_holds_queue(view.hovered, view.in_pile),
            // The pile-reach trigger runs the same eviction: when the climb
            // touches the pile's measured bottom edge, the overflow row starts
            // sliding out and the pile glides up to receive this row.
            on_reach_pile: view.on_reach_pile.clone(),
            queue_index: dock.queue_index,
            evicted: view.dock_evicted,
            generation: view.phase_generation,
            finished_cell: handles.finished,
            fade_alpha: handles.dock_alpha,
            pile_bottom_cell: dock.pile_bottom_cell,
        }
        .into_any_element();
    }
    // Transient exits use the ambient drift tier so the notice floats away
    // slowly; the enter uses the control tier. The row keeps the notice's space
    // until the queue drops it right after the exit ends; the row glide in
    // `RowGlide` absorbs the resulting column reflow. The landing offset and
    // hold floor come from the stack, which sees the whole formation.
    let visible = view.phase == ExitPhase::Visible;
    // A recalled row parks on the departure line instead of sliding all the
    // way back into the pile. The absolute anchor drives the spatial descent
    // in window space; `park_offset` is the relative fallback used when
    // reduced motion keeps the row at its slot or no anchor is available.
    let geometry = handles.flow;
    let offset_cell = handles.exit_offset;
    let finished_cell = handles.finished;
    let row_top = geometry.top.get();
    let recall_descent = if !visible {
        None
    } else {
        motion
            .recall_start(view.id, view.phase_generation, row_top, offset_cell.get())
            .and_then(|anchor| {
                RecallDescent::new(
                    anchor.start_top,
                    resting_line,
                    // The stack computed the floor as a displacement relative
                    // to this row; convert it back to window space so the
                    // descent clamps against the same chain tail the relative
                    // path would. Dock recalls keep no flow floor.
                    if anchor.from_dock {
                        None
                    } else {
                        vis_hold.map(|floor| row_top + floor)
                    },
                )
            })
    };
    let uses_absolute_descent =
        spatial_motion_enabled(tokens) && recall_descent.is_some();
    let park_offset = if uses_absolute_descent {
        None
    } else {
        row_top
            .is_finite()
            .then(|| resting_line - row_top)
            .filter(|park| park.is_finite())
    };
    // Per-flight element state: embedding the phase generation in the motion
    // element id gives every flight a fresh spring/exit state, so GPUI cannot
    // resume a settled spring from a previous flight on a reopened row.
    let motion_id = gpui::ElementId::Name(
        format!("rising-notice-motion-{}-{}", view.id, view.phase_generation).into(),
    );
    RowGlide {
        id: gpui::ElementId::Name(format!("rising-notice-row-{}", view.id).into()),
        geometry: geometry.clone(),
        // `pinned` covers the hovered row and every row behind it — exactly
        // the span the pointer's freeze must hold still.
        pinned,
        child: Some(rise_fade_y(
            tokens,
            motion_id,
            pill,
            RiseFadeY {
                enter_offset: ENTER_OFFSET_Y,
                exit_offset,
                // Live glided geometry: prepaint cancels the glide delta so
                // the flight stays invariant to column reflow.
                row_top: Some(geometry.clone()),
                tier: if visible {
                    MotionDuration::Control
                } else {
                    MotionDuration::Drift
                },
                visible,
                // The enter spring freezes only for the pointer's own row; the
                // exit freezes only for the hovered row itself — rows behind
                // it keep rising and queue up one pitch below it
                // (`hold_floor`).
                paused: if visible { view.hovered } else { exit_paused },
                hold_floor: if visible { None } else { exit_hold },
                vis_hold_offset: if visible { vis_hold } else { None },
                vis_pin: if visible { vis_pin } else { None },
                landing_offset,
                park_offset,
                recall_descent,
                phase_generation: view.phase_generation,
                finished_feedback: Some(finished_cell),
                offset_feedback: offset_cell,
            },
        )),
    }
    .into_any_element()
}

pub fn rising_notice_close(tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(CLOSE_BUTTON_SIZE))
        .cursor_pointer()
        .rounded(px(tokens.radii.xs))
        .group("rising-notice-close")
        // GPUI SVG elements do not inherit the parent text color, so the hover
        // restyle must land on the svg itself via the group state.
        .child(
            svg()
                .path("lucide/x.svg")
                .size(px(CLOSE_ICON_SIZE))
                .text_color(rgb(tokens.ui.text_muted))
                .group_hover("rising-notice-close", |icon| {
                    icon.text_color(rgb(tokens.ui.text))
                }),
        )
}

/// Splits the queue into two layers: resting and transiently exiting notices
/// stay in the stack anchored at the resting line, while docked persistent
/// notices live in a column anchored at the window top. Splitting the flow
/// keeps docked rows from pushing later notices below the resting line, and
/// the dock column keeps arrival order.
pub fn rising_notice_stack(
    tokens: &ThemeTokens,
    notices: Vec<RisingNoticeView>,
    exit_offset: f32,
    motion: &RisingNoticeMotion,
) -> Div {
    // Drop registry entries for notices that left the queue; present ids are
    // re-inserted on demand by the row wrappers below.
    let ids = notices.iter().map(|view| view.id).collect::<Vec<_>>();
    motion.prune_rows(&ids);
    let (docked_all, flowing): (Vec<_>, Vec<_>) = notices
        .into_iter()
        .partition(|view| is_docked_notice(view.persistent, view.phase));
    // Shared row pitch for both columns: the dock gap and the flow gap/hold
    // floors must stay one value.
    let row_gap = tokens.spacing.two;
    let mut dock = div()
        .id("rising-notice-dock-stack")
        .absolute()
        .top(px(DOCK_TOP_MARGIN))
        .left_0()
        .right_0()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(row_gap))
        .px(px(tokens.metrics.ui_toast_padding));
    // One chain, one element type: evicted rows stay in this loop and render
    // through the same DockRiseElement (an absolute wrapper inside the dock
    // column — no new element id, so their retained flight state survives),
    // freeing their flex slots while the shared curve carries them out past
    // the window top. Every row floors against the row ahead's live probe
    // cell, so the victims lead and the pile follows one pitch behind.
    let mut prev_dock_cell: Option<Rc<RowGeometry>> = None;
    let mut queue_seen = 0usize;
    for notice in docked_all {
        let evicted = notice.dock_evicted;
        let queue_index = queue_seen;
        if !evicted {
            queue_seen += 1;
        }
        let pile_bottom_cell = prev_dock_cell.clone();
        let notice_id = notice.id;
        let row = rising_notice(
            tokens,
            notice,
            // The dock branch returns before the flow exit glide and the
            // departure-line park, so neither travel reference applies here.
            0.0,
            0.0,
            motion,
            RisingNoticeRowPlan {
                // Dock rows own no flow motion: the rise element carries their
                // travel, so only the pile slot and the queue position differ.
                dock: Some(RisingNoticeDockSlot {
                    pile_bottom_cell,
                    queue_index,
                }),
                ..Default::default()
            },
        );
        dock = dock.child(if evicted {
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .flex()
                .flex_col()
                .items_center()
                .child(row)
                .into_any_element()
        } else {
            row
        });
        prev_dock_cell = Some(motion.dock_row_geometry(notice_id));
    }
    // Row pitch for the rising queue: two-thirds of the dock stack gap. The
    // layout gap and the hold floor below must share this value or the
    // formation would settle to a pitch other than the visible spacing.
    let gap_px = f32::from(row_gap);
    let mut flow = div()
        // Named so a notice moving from the flow stack into the dock stack
        // changes its global element-id path: the dock rise must start a fresh
        // element state (its rise origin and clock) instead of inheriting the
        // settled flow-row state.
        .id("rising-notice-flow-stack")
        .absolute()
        // Rest 0.75 of the way up from the bottom; exits drift to the top edge.
        .top(relative(RISING_NOTICE_TOP_RATIO))
        .left_0()
        .right_0()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(row_gap))
        .px(px(tokens.metrics.ui_toast_padding));
    // Row spacing discipline: every exiting row's floor is one pitch below
    // the row IMMEDIATELY AHEAD's last-frame painted position (the hovered
    // row freezes, so its follower anchors on a static position). This is
    // always-on, not just under hover: rows decelerate inside the curve zone
    // while followers still run at the follow speed, so without a spacing
    // floor the follower catches up mid-flight and the queue gaps end up
    // ragged, sometimes overlapping. The one-frame cell lag makes gaps
    // settle a hair tighter than the nominal pitch; the hovered anchor is
    // exact.
    // Seed candidate from the last dock row's LIVE probe: that row no longer
    // renders in the flow stack, so its flow probe froze at the handoff
    // position while its dock element climbs away. Applied below to the
    // first PERSISTENT flow row only — a transient must overtake the pile at
    // its own curve speed, and flooring it under the dock tail would pin it
    // there for the pile's whole lifetime.
    let dock_tail_probe: Option<(f32, f32)> = prev_dock_cell.as_ref().and_then(|cell| {
        let top = cell.top.get();
        let height = cell.height.get();
        (top.is_finite() && top > 0.0 && height > 0.0).then_some((top, height))
    });
    // Same-frame chain propagation: the previous row's expected painted
    // bottom this coming frame, and its measured height (fresh rows reuse
    // the chain's height until their own pill is measured).
    let mut prev_painted: Option<(f32, f32)> = None;
    let mut chain_bottom: Option<f32> = None;
    let mut chain_height: f32 = 0.0;
    let mut flow_first = true;
    // The hold suffix starts at the hovered row: it and every row behind it
    // freeze with the pointer, while rows ahead keep flying.
    let mut held_suffix = false;
    // The line a fresh row enters at: the resting line of the shared exit.
    let resting_line = -exit_offset - EXIT_HEADROOM;
    for notice in flowing {
        // The dock-tail seed binds only a dock-bound row: the first
        // persistent row continues the dock column's formation chain, while
        // a transient in that position is departing and must be free to
        // climb past the pile.
        if flow_first {
            flow_first = false;
            if notice.persistent {
                if let Some((top, height)) = dock_tail_probe {
                    prev_painted = Some((top, height));
                    chain_bottom = Some(top + height);
                    chain_height = height;
                }
            }
        }
        // The row's own landing offset: where its painted top must end up for
        // the pill's bottom edge to sit exactly on the dock line. Deep rows
        // travel farther than the shared exit offset — that extra distance is
        // covered by the constant-speed follow phase, not by a longer curve.
        let geometry = motion.row_geometry(notice.id);
        let row_top = geometry.top.get();
        let row_height = geometry.height.get();
        let landing_offset = if row_top.is_finite() && row_height > 0.0 {
            DOCK_TOP_MARGIN - row_height - row_top
        } else {
            exit_offset
        };
        let painted_top = row_top + motion.exit_offset(notice.id).get();
        let (exit_paused, exit_hold) = if notice.hovered {
            // The hovered row itself: frozen in place.
            (true, None)
        } else {
            let floor = prev_painted
                .and_then(|(prev_top, prev_height)| {
                    (prev_top.is_finite() && prev_height > 0.0 && row_top.is_finite())
                        .then_some(prev_top + prev_height + gap_px - row_top - landing_offset)
                })
                .filter(|floor| floor.is_finite());
            (false, floor)
        };
        // Visible rows queue on the same painted chain: the column's reflow
        // keeps lifting their slots while a hold-frozen chain's painted
        // positions stand still, so an un-exited tail would otherwise glide
        // up through the pile. The floor binds when this row's slot sits
        // closer than one gap under the previous row's expected painted
        // bottom — exactly the frozen-chain case and the fresh-row-inside-a-
        // gliding-column case — so free flight is untouched.
        //
        // The chain is propagated WITHIN this frame (`chain_bottom`): each
        // row's expected painted bottom feeds the next row's floor, so a
        // cluster of fresh rows mounting behind a gliding column floors in
        // one pass. Reading only the previous row's LAST published cell made
        // the clamp ripple one frame per row, visibly colliding the cluster
        // before it snapped into formation.
        // A hovered row is pinned by the user: neither chain may drag it.
        // Without this guard the dock-tail seed keeps feeding a live floor
        // into `vis_hold` and the pointer's frozen row gets hauled along by
        // the climbing dock tail, defeating the hold entirely.
        let vis_hold = if notice.hovered {
            None
        } else {
            chain_bottom
                .and_then(|bottom| {
                    (bottom.is_finite() && row_top.is_finite() && row_top > 0.0)
                        .then(|| bottom + gap_px - row_top)
                })
                .or_else(|| {
                    prev_painted.and_then(|(prev_top, prev_height)| {
                        // The pitch uses the PREVIOUS row's height only: a row
                        // mounting behind a hold-frozen chain has no measured
                        // height on its first frame, and skipping the clamp there
                        // would paint it at its slot before snapping to the chain
                        // tail one frame later. `row_top > 0` guards the
                        // pre-layout placeholder.
                        (prev_top.is_finite()
                            && prev_top > 0.0
                            && prev_height > 0.0
                            && row_top.is_finite()
                            && row_top > 0.0)
                            .then_some(prev_top + prev_height + gap_px - row_top)
                    })
                })
                .filter(|floor| floor.is_finite())
        };
        // Held-suffix entry: a fresh Visible row (pg 0) that mounted while the
        // suffix was hover-frozen does not ride its layout slot — the frozen
        // chain floats far from the slots, so a slot-driven row would render
        // detached, reading as an extra pill appearing out of nowhere below
        // the queue. Per the entry rule: if the chain tail floats above the
        // departure line with room for a full row (heights are per-row
        // measured; they vary), the row enters at the line and dwells there;
        // otherwise it sticks to the tail and follows the chain. Eligibility
        // sticks via `held_entries` until the row departs or is recalled, so
        // releasing the hover mid-dwell cannot drop it back onto its slot;
        // recalled rows (pg >= 1) always fall back to the park descent.
        let was_held = motion.held_entry(notice.id);
        let held_eligible = notice.phase == ExitPhase::Visible
            && notice.phase_generation == 0
            && (was_held || (held_suffix && !notice.hovered));
        let vis_pin = if held_eligible {
            if !was_held {
                motion.mark_held_entry(notice.id);
            }
            // Recomputed each frame so a released chain's flight is followed:
            // a glued row chases the tail, a line-entered row holds the line
            // while reflow lifts its slot beneath it.
            prev_painted
                .and_then(|(prev_top, prev_height)| {
                    (prev_top.is_finite()
                        && prev_top > 0.0
                        && prev_height > 0.0
                        && row_top.is_finite()
                        && row_top > 0.0)
                        .then(|| {
                            let tail_bottom = prev_top + prev_height;
                            let own_height = if row_height > 0.0 {
                                row_height
                            } else {
                                // First frame: the row has no measured height
                                // yet; the tail's height is the best estimate.
                                prev_height
                            };
                            if tail_bottom < resting_line
                                && resting_line - tail_bottom >= own_height
                            {
                                resting_line - row_top
                            } else {
                                tail_bottom + gap_px - row_top
                            }
                        })
                })
                // The chain above has fully flown: a held entry still departs
                // from the line.
                .or_else(|| {
                    (row_top.is_finite() && row_top > 0.0).then_some(resting_line - row_top)
                })
                .filter(|pin| pin.is_finite())
        } else {
            if was_held {
                motion.clear_held_entry(notice.id);
            }
            None
        };
        if notice.hovered {
            held_suffix = true;
        }
        let plan = RisingNoticeRowPlan {
            landing_offset,
            exit_paused,
            exit_hold,
            vis_hold,
            vis_pin,
            pinned: held_suffix,
            dock: None,
        };
        prev_painted = Some((painted_top, row_height));
        // Expected painted top this coming frame: the last published
        // displacement on this row's slot, or the full enter offset for a row
        // that has never painted; then floored by this row's own vis_hold,
        // because the enter surface will publish the clamped position.
        let expected_top = if row_top.is_finite() && row_top > 0.0 {
            let published = motion.exit_offset(notice.id).get();
            let spring_top = if published.is_finite() {
                painted_top
            } else {
                row_top + ENTER_OFFSET_Y
            };
            match vis_hold {
                Some(floor) => spring_top.max(row_top + floor),
                None => spring_top,
            }
        } else {
            f32::NAN
        };
        let est_height = if row_height > 0.0 {
            row_height
        } else {
            chain_height
        };
        chain_bottom = if expected_top.is_finite() && est_height > 0.0 {
            Some(expected_top + est_height)
        } else {
            None
        };
        chain_height = est_height;
        flow = flow.child(rising_notice(
            tokens, notice, exit_offset, resting_line, motion, plan,
        ));
    }
    // The wrapper itself spans the host layer: GPUI positions absolute
    // children against their direct parent, so a zero-height static wrapper
    // would anchor both stacks wherever flow leaves it instead of the window.
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .child(dock)
        .child(flow)
}

/// Bounds-aware dock rise for a persistent notice. The notice's layout slot in
/// the dock column depends on the rendered heights of the rows docked before
/// it, which the host cannot predict, so this element reads its real laid-out
/// bounds in prepaint: on the first frame it offsets itself down onto the row
/// the notice last occupied in the flow stack, then eases back to its own slot.
/// Both ends are therefore exact no matter where the slot sits. The travel
/// uses an ease-out curve instead of a spring: a critically damped spring
/// spends a long asymptotic tail crawling into the target, which reads as a
/// sluggish, jittery finish. The duration scales with the actual travel
/// distance against the transient exit reference (resting row plus headroom),
/// and uses the exit tier, so the dock rise moves at the same speed as the
/// transient fade-out ascent.
struct DockRiseElement {
    id: ElementId,
    child: Option<AnyElement>,
    /// Spacing between dock rows; the climb queue-up limit and the pile-reach
    /// trigger both measure the previous row's bottom edge plus this gap.
    gap: f32,
    /// Drift-exit tier duration, the same base the transient exit curve runs
    /// on, so the dock climb and the squeeze flight share its speed field.
    base_seconds: f32,
    /// Motion is enabled; otherwise the notice snaps straight to its slot.
    animate: bool,
    /// Window-space row the notice last painted in the flow stack.
    rise_from_y: Rc<RowGeometry>,
    /// Invoked once when the rise lands on its slot, so the queue can evict
    /// the overflow row after the arrival instead of during the flight.
    on_completed: Option<Rc<dyn Fn(&mut App)>>,
    /// Invoked once when the row first queues up against the previous row's
    /// painted bottom edge; runs the depth cap's release so the pile opens
    /// one slot for the arriving row.
    on_reach_pile: Option<Rc<dyn Fn(&mut App)>>,
    /// Painted geometry of the row docked immediately before this one; its
    /// bottom edge is the squeeze trigger line. `None` for the pile head.
    pile_bottom_cell: Option<Rc<RowGeometry>>,
    /// Zero-based position of this row among the live dock rows (push order).
    /// Rows beyond the visible pile cap never dock: they hold at the pile's
    /// measured bottom edge and slide up in order as evictions free slots, so
    /// the pile itself never grows past the cap during a backlog.
    queue_index: usize,
    /// Whether the depth cap evicted this row: its dock clamp lifts and the
    /// shared curve carries it out past the window top with a fade.
    evicted: bool,
    /// Presence generation of the current exit, reported with the finished
    /// flag so the host's poll unmounts the row exactly when its flight ends.
    generation: u64,
    /// `(generation, landed)` report cell the host's poll reads; the evicted
    /// row's flight sets it instead of a wall-clock removal deadline.
    finished_cell: Rc<Cell<(u64, bool)>>,
    /// Eviction fade opacity shared with the motion registry: prepaint writes
    /// the fresh value, request_layout applies the previous frame's one.
    fade_alpha: Rc<Cell<f32>>,
    /// Hover freeze for a row still climbing: the hovered row's curve
    /// consumes no time and the followers pile up against its frozen probe
    /// cell. Settled pile rows never pause.
    paused: bool,
}

#[derive(Clone, Copy)]
struct DockRiseState {
    /// Remaining travel to the shared window-exit landing (the row's bottom
    /// edge clearing the window top), driven by the same follow + aligned
    /// cubic curve as a transient exit. The row docks by clamping at its slot
    /// — it never enters the curve's crawl tail, which is exactly the part a
    /// fading transient hides and a docked row (opaque) cannot.
    remaining: f32,
    /// Ease-out curve clock inside the shared zone.
    curve_elapsed: f32,
    /// Docked: the flight is frozen at the slot; slot shifts glide on the
    /// flow reflow blend instead.
    docked: bool,
    /// Painted top while docked, gliding to slot shifts on the reflow blend.
    /// The completion callback has fired; it must run exactly once per mount.
    completed: bool,
    /// Last frame seen, for the real frame gap.
    last_seen: Option<std::time::Instant>,
}

/// Resting row position in window space for a viewport height. The host's
/// exit offset and the dock rise reference must agree on this line, so the
/// formula lives here once instead of being re-derived per call site.
pub fn rest_row(window_height: f32) -> f32 {
    window_height * RISING_NOTICE_TOP_RATIO
}

/// Resting row position in window space for the current viewport height.
fn rest_row_f32(window: &Window) -> f32 {
    rest_row(f32::from(window.viewport_size().height))
}

/// Wraps every notice in the flow stack. Dropping a row (a notice finishing
/// its exit) shrinks the column by a whole row in one frame, so this wrapper
/// glides each row to its new position instead of snapping — otherwise a notice
/// that is still floating away would receive a visible upward shove. It also
/// records the settled row so a dock rise starts where the box was drawn.
struct RowGlide {
    id: ElementId,
    child: Option<AnyElement>,
    /// Painted geometry cells shared with the exit (landing offset) and the
    /// dock rise (departure line).
    geometry: Rc<RowGeometry>,
    /// Row belongs to a hover-held suffix. Its glide base freezes so a slot
    /// reflow — rows above still flying out — cannot drag the pinned row or
    /// the queue behind it away from under the pointer; on release the base
    /// glides to its (possibly lifted) slot as usual.
    pinned: bool,
}

#[derive(Clone, Copy)]
struct RowGlideState {
    row_y: f32,
    updated_at: std::time::Instant,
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
        let now = std::time::Instant::now();
        let global_id = global_id.expect("row glide requires an element id");
        let row_y = window.with_element_state(global_id, |state: Option<RowGlideState>, window| {
            let mut state = state.unwrap_or(RowGlideState {
                row_y: layout_y,
                updated_at: now,
            });
            let dt = now
                .saturating_duration_since(state.updated_at)
                .as_secs_f32();
            state.updated_at = now;
            if self.pinned {
                // Hover-held: keep the glide base where the pointer caught it;
                // the flight inside is reflow-invariant, so the row stays put.
            } else if (layout_y - state.row_y).abs() < 0.5 {
                state.row_y = layout_y;
            } else {
                state.row_y += (layout_y - state.row_y) * reflow_blend(dt);
                // Keep frames coming until the glide settles; an otherwise idle
                // row would otherwise stall a few pixels off its row.
                window.request_animation_frame();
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

/// Records a row's painted geometry (offset-applied top and measured height)
/// into a shared cell each frame, applying no motion of its own. Dock rows
/// use it so the pile's bottom edge — the depth-cap squeeze trigger — comes
/// from measured, per-row values instead of a fixed pitch assumption.
struct GeometryProbe {
    geometry: Rc<RowGeometry>,
    child: Option<AnyElement>,
}

impl Element for GeometryProbe {
    type RequestLayoutState = AnyElement;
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
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut child = self.child.take().expect("geometry probe renders once");
        let layout_id = child.request_layout(window, cx);
        (layout_id, child)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Ancestor element offsets are baked into prepaint bounds, so this is
        // the row's painted position including any dock-rise displacement.
        self.geometry.top.set(f32::from(bounds.origin.y));
        self.geometry.height.set(f32::from(bounds.size.height));
        child.prepaint(window, cx);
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

/// Curve clock that places `remaining` on the shared exit's ease-out segment.
/// `None` before the remaining distance enters the curve zone, matching the
/// follow segment's handoff.
fn curve_elapsed_for(remaining: f32, zone: f32, base_seconds: f32) -> Option<f32> {
    (zone > 0.0 && remaining <= zone).then(|| base_seconds * (1.0 - (remaining / zone).cbrt()))
}

impl Element for DockRiseElement {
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
        let child = self.child.take().expect("dock rise element renders once");
        // Apply the fade opacity the last prepaint published: layout style is
        // final before prepaint runs, so the fresh alpha lands one frame later
        // — imperceptible at 60fps and only active inside the short eviction
        // fade band. The wrapper mirrors the dock column's flex centering so
        // the pill keeps the exact sizing it has as a direct child.
        let mut child = surface_opacity(
            div().flex().flex_col().items_center().child(child),
            self.fade_alpha.get(),
        )
        .into_any_element();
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
        let now = std::time::Instant::now();
        let global_id = global_id.expect("dock rise state requires an element id");
        let animate = self.animate && !cx.reduce_motion();
        let slot_y = f32::from(bounds.origin.y);
        let on_completed = self.on_completed.clone();
        let on_reach_pile = self.on_reach_pile.clone();
        let pile_bottom_cell = self.pile_bottom_cell.clone();
        let fade_alpha = self.fade_alpha.clone();
        let offset_y =
            window.with_element_state(global_id, |state: Option<DockRiseState>, window| {
                let zone = (rest_row_f32(window) + EXIT_HEADROOM).max(1.0);
                // The shared window-exit landing: the row's bottom edge
                // clears the window top, the same endpoint a fading
                // transient flies to. Anchoring the curve here — not at
                // the dock slot — makes the dock climb's speed at every
                // height identical to the transient's.
                let end_y = -f32::from(bounds.size.height) - self.gap;
                let finished_cell = self.finished_cell.clone();
                let mut state = state.unwrap_or_else(|| {
                    // The first frame starts on the row the notice occupied
                    // in the flow stack — never on its flex slot: an overflow
                    // row's slot sits deep below the departure line, and
                    // starting there teleports the row down through its
                    // followers. The formation floor bounds it from above
                    // instead: the predecessor has already been climbing in
                    // the dock while this row finished its flow rise, so the
                    // measured gap can be tighter than one pitch, and
                    // mounting above the floor line would get slammed down a
                    // frame later — visible as a collision cascade.
                    let recorded = self.rise_from_y.top.get();
                    let floor_y = self
                        .pile_bottom_cell
                        .as_ref()
                        .map(|cell| cell.top.get() + cell.height.get() + self.gap)
                        .filter(|v| v.is_finite() && *v > 0.0);
                    let from_y = if recorded.is_finite() {
                        recorded
                    } else {
                        slot_y
                    };
                    let painted0 = if animate {
                        from_y.max(floor_y.unwrap_or(f32::NEG_INFINITY))
                    } else {
                        slot_y
                    };
                    let remaining0 = painted0 - end_y;
                    DockRiseState {
                        remaining: remaining0,
                        curve_elapsed: curve_elapsed_for(remaining0, zone, self.base_seconds)
                            .unwrap_or(0.0),
                        docked: !animate,
                        completed: false,
                        last_seen: None,
                    }
                });
                // A paused (climbing, hovered) row consumes no time — the same
                // contract as the flow hold, so the queue piles up behind it
                // and resumes without a time jump on release.
                let dt = if animate && !self.paused {
                    state
                        .last_seen
                        .map_or(0.0, |at| (now - at).as_secs_f32())
                        .min(0.05)
                } else {
                    0.0
                };
                state.last_seen = Some(now);
                // Rest test: a docked, un-evicted row rests while its slot
                // sits at/below its frozen curve position. When the row
                // ahead departs, the flex slot shifts up, the rest
                // condition breaks and the very same curve resumes from
                // the frozen remaining — the pin/unpin pair replaces any
                // separate shift glide.
                let curve_painted = end_y + state.remaining;
                let resting =
                    !self.evicted && state.docked && animate && curve_painted <= slot_y + 0.5;
                if !resting && animate && !self.paused {
                    if state.remaining > zone {
                        // Follow segment: the transient's departure speed.
                        let follow_speed = 3.0 * zone / self.base_seconds.max(0.001);
                        let next = state.remaining - follow_speed * dt;
                        state.remaining = next;
                        if let Some(elapsed) = curve_elapsed_for(next, zone, self.base_seconds) {
                            state.curve_elapsed = elapsed;
                        }
                        window.request_animation_frame();
                    } else if zone > 0.0 {
                        // Ease-out segment: the aligned cubic curve,
                        // identical to the transient fade-out's.
                        state.curve_elapsed += dt;
                        let s = (state.curve_elapsed / self.base_seconds).clamp(0.0, 1.0);
                        state.remaining = zone * (1.0 - s).powi(3);
                        window.request_animation_frame();
                    }
                }
                let mut painted = end_y + state.remaining;
                if !animate {
                    // Reduced motion snaps: a docked row sits on its slot,
                    // an evicted row is already gone.
                    painted = if self.evicted {
                        end_y
                    } else {
                        painted.min(slot_y)
                    };
                    state.remaining = painted - end_y;
                }
                // Formation floor, the same clamp the flow exit uses: the
                // painted top may never overlap the row ahead's painted
                // bottom plus the gap. This chains the whole dock region —
                // victims lead, the pile follows one pitch behind — and
                // the frozen span is not billed as travel, so the curve
                // resumes smoothly when the floor lifts.
                if let Some((prev_top, prev_height)) = pile_bottom_cell
                    .as_ref()
                    .map(|cell| (cell.top.get(), cell.height.get()))
                    .filter(|(top, height)| {
                        top.is_finite() && *top > 0.0 && height.is_finite() && *height > 0.0
                    })
                {
                    let floor = prev_top + prev_height + self.gap;
                    if painted < floor {
                        painted = floor;
                        state.remaining = floor - end_y;
                        if let Some(elapsed) =
                            curve_elapsed_for(state.remaining, zone, self.base_seconds)
                        {
                            state.curve_elapsed = elapsed;
                        }
                    }
                }
                // Dock pin: an un-evicted row at/below its slot rests
                // there — the curve's crawl tail below this height is
                // what a fading transient hides and a docked row (opaque)
                // cannot enter.
                // The 1px tolerance absorbs the sub-pixel gap between the
                // predecessor's measured probe (which drives the formation
                // floor) and the flex pitch (which defines this row's slot):
                // without it a floored row rests ~0.5px below its slot line,
                // never pins, and the settled count never reaches the cap.
                // Clamping also finishes the reflow glide's asymptotic tail.
                if !self.evicted && painted <= slot_y + 1.0 && self.queue_index < DOCK_PILE_ROWS {
                    painted = slot_y;
                    state.remaining = slot_y - end_y;
                    if let Some(elapsed) =
                        curve_elapsed_for(state.remaining, zone, self.base_seconds)
                    {
                        state.curve_elapsed = elapsed;
                    }
                    state.docked = true;
                }
                // Evicted rows fade over the transient's band and report
                // completion so the host's poll unmounts them exactly when
                // their flight ends — no separate removal deadline.
                let alpha = if self.evicted {
                    (state.remaining / EXIT_FADE_BAND_PX).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if self.evicted && state.remaining <= 0.5 {
                    state.remaining = 0.0;
                    finished_cell.set((self.generation, true));
                }
                if state.docked && !state.completed {
                    state.completed = true;
                    if let Some(on_completed) = on_completed {
                        on_completed(cx);
                    }
                }
                // Pile-overflow release: the first overflow row (queue index
                // == cap) rests at the pile's bottom edge. While it waits
                // there, release one settled row per frame so the pile opens
                // a slot for it; its queue index then drops below the cap and
                // it climbs in. Continuous firing replaces the one-shot
                // arrival: a mounted queue starts exactly on its slot lines,
                // which would spend a one-shot before the pile ever fills.
                if !self.evicted && self.queue_index == DOCK_PILE_ROWS && painted <= slot_y + 1.0 {
                    if let Some(on_reach_pile) = on_reach_pile.as_ref() {
                        on_reach_pile(cx);
                    }
                }
                fade_alpha.set(alpha);
                (painted - slot_y, state)
            });
        window.with_element_offset(point(px(0.0), px(offset_y)), |window| {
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

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Context, Render};

    struct DockRecallHarness {
        tokens: oxideterm_theme::ThemeTokens,
        motion: RisingNoticeMotion,
    }

    impl Render for DockRecallHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let notice = RisingNoticeView {
                id: 7,
                phase: ExitPhase::Visible,
                count: 1,
                generation: 1,
                phase_generation: 1,
                kind: RisingNoticeKind::Info,
                flash: false,
                foreground: None,
                hovered: false,
                in_pile: false,
                title: div().child("Recalled notice").into_any_element(),
                description: None,
                close: None,
                persistent: true,
                dock_evicted: false,
                on_dock_complete: None,
                on_reach_pile: None,
                on_hover: None,
            };
            div().relative().size_full().child(rising_notice_stack(
                &self.tokens,
                vec![notice],
                -(rest_row(800.0) + EXIT_HEADROOM),
                &self.motion,
            ))
        }
    }

    /// A persistent row recalled out of the dock stack still has a zero flow
    /// offset cell and a pre-dock flow geometry, so its flow enter must be
    /// anchored to the dock probe's painted top rather than replaying a fresh
    /// slide-up from below the departure line.
    #[gpui::test]
    fn dock_recalled_row_descends_from_its_dock_painted_top(cx: &mut gpui::TestAppContext) {
        let motion = RisingNoticeMotion::default();
        let dock_top = 120.0;
        let resting_top = rest_row(800.0);
        assert!(dock_top < resting_top);
        let dock = motion.dock_row_geometry(7);
        dock.top.set(dock_top);
        dock.height.set(34.0);
        motion.enter_stage(7, NoticeStage::Dock, 1);

        let render_motion = motion.clone();
        let (_view, cx) = cx.add_window_view(move |_, _| DockRecallHarness {
            tokens: oxideterm_theme::default_tokens(),
            motion: render_motion,
        });
        cx.simulate_resize(gpui::size(gpui::px(360.0), gpui::px(800.0)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let geometry = motion.row_geometry(7);
        let painted_top = geometry.top.get() + motion.exit_offset(7).get();
        assert!(
            (painted_top - dock_top).abs() <= 1.0,
            "a dock-recalled row must start at its dock painted top {dock_top}, got {painted_top} (resting line {resting_top})"
        );
    }

    #[test]
    fn dock_recall_anchor_is_cleared_by_flow_reopen_and_dock_reentry() {
        let motion = RisingNoticeMotion::default();
        let dock = motion.dock_row_geometry(9);
        dock.top.set(120.0);
        dock.height.set(34.0);
        let handles = motion.enter_stage(9, NoticeStage::Dock, 0);
        let hover_gate = handles.hover_gate.clone();
        assert!(motion.drain_hover_releases().is_empty());
        assert!(hover_gate.engage());
        // Leaving the dock mounts the pill back in the flow stack; hover must
        // start disarmed and the host must receive the matching release.
        motion.enter_stage(9, NoticeStage::Flow, 1);
        assert!(!hover_gate.is_active());
        assert_eq!(motion.drain_hover_releases(), vec![9]);
        let from_dock = motion.recall_start(9, 1, 0.0, 0.0).unwrap();
        assert_eq!((from_dock.start_top, from_dock.from_dock), (120.0, true));
        // A reopen within the flow stack bumps the generation, drops the stale
        // dock anchor, and captures the flow painted start once for the new
        // generation.
        let from_flow = motion.recall_start(9, 2, 200.0, -30.0).unwrap();
        assert_eq!((from_flow.start_top, from_flow.from_dock), (170.0, false));
        let repeated = motion.recall_start(9, 2, 0.0, 0.0).unwrap();
        assert_eq!(repeated.start_top, 170.0);
        // Re-entering the dock clears the anchor and disarms hover; the next
        // flow stage captures the latest dock top.
        dock.top.set(90.0);
        assert!(hover_gate.engage());
        motion.enter_stage(9, NoticeStage::Dock, 2);
        assert!(!hover_gate.is_active());
        assert_eq!(motion.drain_hover_releases(), vec![9]);
        motion.enter_stage(9, NoticeStage::Flow, 3);
        let reentered = motion.recall_start(9, 3, 0.0, 0.0).unwrap();
        assert_eq!((reentered.start_top, reentered.from_dock), (90.0, true));
    }

    struct RecalledParkHarness {
        tokens: oxideterm_theme::ThemeTokens,
        motion: RisingNoticeMotion,
    }

    impl Render for RecalledParkHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let notice = RisingNoticeView {
                id: 11,
                phase: ExitPhase::Visible,
                count: 1,
                generation: 1,
                phase_generation: 1,
                kind: RisingNoticeKind::Info,
                flash: false,
                foreground: None,
                hovered: false,
                in_pile: false,
                title: div().child("Recalled notice").into_any_element(),
                description: None,
                close: None,
                persistent: false,
                dock_evicted: false,
                on_dock_complete: None,
                on_reach_pile: None,
                on_hover: None,
            };
            div().relative().size_full().child(rising_notice_stack(
                &self.tokens,
                vec![notice],
                -(rest_row(800.0) + EXIT_HEADROOM),
                &self.motion,
            ))
        }
    }

    /// A recalled transient row parked on the departure line must stay there
    /// when its flow slot lifts: the frozen RowGlide row from a hover-held
    /// suffix leaves the relative park target chasing the glide, so the row
    /// first slides down toward the line before its next departure instead of
    /// holding its window-space position.
    #[gpui::test]
    fn recalled_parked_row_stays_on_departure_line_after_slot_lift(
        cx: &mut gpui::TestAppContext,
    ) {
        let motion = RisingNoticeMotion::default();
        let resting_top = rest_row(800.0);
        let frozen_top = resting_top + 60.0;
        let geometry = motion.row_geometry(11);
        geometry.top.set(frozen_top);
        geometry.height.set(34.0);
        // The row was visibly parked on the line even though its frozen
        // RowGlide base still sits one slot below.
        motion.exit_offset(11).set(resting_top - frozen_top);

        let render_motion = motion.clone();
        let (_view, cx) = cx.add_window_view(move |_, _| RecalledParkHarness {
            tokens: oxideterm_theme::default_tokens(),
            motion: render_motion,
        });
        cx.simulate_resize(gpui::size(gpui::px(360.0), gpui::px(800.0)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let painted_top = geometry.top.get() + motion.exit_offset(11).get();
        assert!(
            (painted_top - resting_top).abs() <= 1.0,
            "a recalled row parked on departure line {resting_top} must not follow its stale frozen slot {frozen_top}, got {painted_top}"
        );
    }

    struct HoverGateHarness {
        tokens: oxideterm_theme::ThemeTokens,
        motion: RisingNoticeMotion,
        shown: bool,
        hover_events: Rc<RefCell<Vec<bool>>>,
    }

    impl Render for HoverGateHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            if !self.shown {
                return div().relative().size_full();
            }
            let hover_events = self.hover_events.clone();
            let notice = RisingNoticeView {
                id: 21,
                phase: ExitPhase::Visible,
                count: 1,
                generation: 1,
                phase_generation: 0,
                kind: RisingNoticeKind::Info,
                flash: false,
                foreground: None,
                hovered: false,
                in_pile: false,
                title: div().child("Stationary pointer notice").into_any_element(),
                description: None,
                close: None,
                persistent: false,
                dock_evicted: false,
                on_dock_complete: None,
                on_reach_pile: None,
                on_hover: Some(Box::new(move |hovered, _, _| {
                    hover_events.borrow_mut().push(*hovered);
                })),
            };
            div().relative().size_full().child(rising_notice_stack(
                &self.tokens,
                vec![notice],
                -(rest_row(800.0) + EXIT_HEADROOM),
                &self.motion,
            ))
        }
    }

    /// A notice mounting under a stationary pointer must not engage the hover
    /// freeze just because GPUI notices the new layout under the cursor: that
    /// `on_hover(true)` would pause the enter spring at opacity 0 and hold the
    /// lifecycle forever. Only a real mouse move over the pill may report
    /// hovered, and moving out must report the matching exit.
    #[gpui::test]
    fn stationary_pointer_does_not_engage_notice_hover_until_mouse_moves(
        cx: &mut gpui::TestAppContext,
    ) {
        let hover_events = Rc::new(RefCell::new(Vec::new()));
        let events = hover_events.clone();
        let (view, cx) = cx.add_window_view(move |_, _| HoverGateHarness {
            tokens: oxideterm_theme::default_tokens(),
            motion: RisingNoticeMotion::default(),
            shown: false,
            hover_events: events,
        });
        cx.simulate_resize(gpui::size(gpui::px(720.0), gpui::px(800.0)));
        // Park the pointer where the first flow row will mount.
        let over_pill = gpui::point(gpui::px(360.0), gpui::px(rest_row(800.0) + 15.0));
        cx.simulate_mouse_move(over_pill, None, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.update(|_window, cx| {
            view.update(cx, |harness, cx| {
                harness.shown = true;
                cx.notify();
            });
        });
        // Two frames let GPUI's deferred layout-hover callback run.
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(
            hover_events.borrow().is_empty(),
            "a stationary pointer must not report hover for a notice that mounted under it: {:?}",
            hover_events.borrow()
        );

        // Real movement over the pill arms the gate and reports entry once.
        cx.simulate_mouse_move(
            gpui::point(gpui::px(365.0), gpui::px(rest_row(800.0) + 16.0)),
            None,
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        assert_eq!(*hover_events.borrow(), vec![true]);

        // Moving away releases the hover through the matching exit.
        cx.simulate_mouse_move(
            gpui::point(gpui::px(10.0), gpui::px(10.0)),
            None,
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        assert_eq!(*hover_events.borrow(), vec![true, false]);

        // Re-entering from outside the pill is real movement too; GPUI's
        // hover-in and our mouse-move listener arrive in the same dispatch and
        // must report exactly one entry.
        cx.simulate_mouse_move(over_pill, None, gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(*hover_events.borrow(), vec![true, false, true]);
    }
}
