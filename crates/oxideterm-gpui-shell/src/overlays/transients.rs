//! Window transients share one deadline, including the exit animation after dismissal.
use gpui::{
    AnchoredPositionMode, Animation, AnimationExt, AnyElement, App, Context, Corner, MouseButton,
    SharedString, Task, Window, anchored, deferred, prelude::*, px,
};
use oxideterm_gpui_ui::{
    motion::{ExitPhase, ExitPresence},
    rising_notice::{RisingNoticeKind, is_docked_notice},
    toast::{ToastVariant, ToastView, toast_close},
    toaster::toaster,
    tooltip::tooltip_surface,
};
use oxideterm_theme::ThemeTokens;
use std::{cell::Cell, collections::HashMap, rc::Rc, time::Duration};
use web_time::Instant;
pub const TOOLTIP_DELAY: Duration = Duration::from_millis(300);
pub const TOOLTIP_EXIT_DURATION: Duration = Duration::from_millis(90);
pub const TOOLTIP_REENTRY_WINDOW: Duration = Duration::from_millis(250);
pub const TOOLTIP_ENTER_OFFSET_Y: f32 = 3.0;
pub const TOOLTIP_SWITCH_ROW_TOLERANCE: f32 = 12.0;
pub const TOOLTIP_SWITCH_MAX_DISTANCE: f32 = 96.0;
/// Rising notices are transient confirmations, so they never take the whole
/// viewport; older rows leave first once the limit is exceeded.
pub const RISING_NOTICE_VISIBLE_LIMIT: usize = 3;
/// Docked persistent notices never expire, so the dock column is capped: once
/// a new arrival lands (`finish_dock_rise`) and the cap is exceeded, the
/// oldest docked notice glides up past the window top (no fade: these are
/// opaque persistent rows) while the remaining rows glide up one slot. Single
/// source of truth with the UI's visible pile cap: deeper rows hold below the
/// pile instead of docking into lower flex slots.
pub use oxideterm_gpui_ui::rising_notice::DOCK_PILE_ROWS as RISING_NOTICE_DOCK_LIMIT;
/// A window that never paints (occluded or minimized) cannot start any dwell
/// clocks, and `enforce_rising_limit` may only evict rows the host has already
/// painted. This ceiling bounds that transient backlog; the oldest never-painted
/// rows go because the user could not have read them, while the newest ones
/// survive so restoring the window still shows what just happened.
pub const RISING_NOTICE_PENDING_LIMIT: usize = RISING_NOTICE_VISIBLE_LIMIT;
/// Painted persistent notices keep their close promise, but a hidden window's
/// unpainted persistent queue still needs a hard bound so a burst cannot grow
/// without limit. The ceiling sits above the dock pile cap: a restored window
/// shows the full pile plus its immediate backlog, and the oldest unseen rows
/// past that point go — the user could not have read them either.
pub const RISING_NOTICE_PENDING_PERSISTENT_LIMIT: usize = RISING_NOTICE_DOCK_LIMIT * 2;
/// Tolerance around the departure line when classifying a duplicate's recall
/// window. A recalled row parks on the line via `row_top + (line - row_top)`,
/// so float rounding can leave the measured top a fraction above it; an exact
/// comparison would reclassify that settled row as above the line on every
/// duplicate.
const RISING_RECALL_LINE_TOLERANCE: f32 = 1.0;
#[derive(Clone, Debug)]
pub struct OverlayToast<N, A> {
    id: u64,
    pub notice: N,
    pub action: Option<A>,
    expires_at: Instant,
    remove_at: Option<Instant>,
    presence: ExitPresence,
}
#[derive(Clone, Debug)]
struct RisingNoticeEntry {
    id: u64,
    key: String,
    /// Resolved display content, cached at push time so per-frame snapshots
    /// never re-derive or clone the message text.
    content: RisingNoticeContent,
    count: u32,
    foreground: Option<u32>,
    /// Persistent notices dock at the top edge once the dwell ends and are
    /// removed only by an explicit close, never by a deadline.
    persistent: bool,
    /// Whether the arrival flash plays for this notice.
    flash: bool,
    /// Whether the dock rise has landed this row into its pile slot. The
    /// overflow eviction prefers docked victims: during a burst the oldest
    /// live row may still be mid-climb, and squeezing it out mid-flight would
    /// send its exit gliding across the whole pile.
    docked: bool,
    ttl: Duration,
    expires_at: Instant,
    remove_at: Option<Instant>,
    presence: ExitPresence,
    /// The row was recalled by a duplicate (presence reopened). Its fresh TTL
    /// expresses the user's intent to see it again, so the held-queue gate
    /// must not trap its re-exit: a pointer resting somewhere else in the
    /// queue cannot hold a freshly re-presented row past its reading time.
    /// Cleared once the exit begins.
    recall_exempt: bool,
    /// Whether the host has painted this notice at least once; the dwell clock
    /// stays stopped until then so a busy UI thread cannot eat the reading time.
    presented: bool,
    /// Bumped on every aggregate so the host can replay the arrival flash when
    /// the counter grows; the flash element id embeds it, and a new id remounts
    /// the animation.
    generation: u64,
    /// Generation recorded when the current exit phase began. Both exits
    /// remount the flash element (a transient flips its motion ancestor, a
    /// persistent row moves into the dock stack), so the host suppresses the
    /// flash while the generations match and only replays it for a count bump
    /// that happens after the exit started.
    exit_generation: u64,
    /// When the pointer started resting on this notice; while set the whole
    /// lifecycle is frozen so hovering cannot consume the reading time.
    hovered_at: Option<Instant>,
    /// When the lifecycle clock started being held, by either the pointer or
    /// the queue pin. The two holds share one window because a row can be
    /// hovered and pinned at once; the deadlines shift only when both let go.
    held_since: Option<Instant>,
}

impl RisingNoticeEntry {
    /// Whether the row has moved into the dock stack (persistent rows after
    /// their dwell ends).
    fn is_dock_stage(&self) -> bool {
        is_docked_notice(self.persistent, self.presence.phase())
    }

    /// A dock-stage row squeezed out by the depth cap: the only leaving row
    /// that carries an armed removal deadline. Single source for the landed
    /// report channel and the view's eviction flag.
    fn is_dock_evicted(&self) -> bool {
        self.is_dock_stage() && self.remove_at.is_some()
    }

    /// Whether the shell owns a lifecycle clock for this row. A dock-stage
    /// persistent row's dwell already expired and the rise element drives its
    /// motion, so no hold may shift a deadline nothing reads there; only an
    /// evicted row keeps its removal deadline.
    fn has_lifecycle_clock(&self) -> bool {
        !self.is_dock_stage() || self.remove_at.is_some()
    }
}

/// Host-supplied display fields for one queued rising notice. Text lives in
/// `SharedString` so the per-frame render snapshot only bumps refcounts.
#[derive(Clone, Debug)]
pub struct RisingNoticeContent {
    pub title: SharedString,
    pub description: Option<SharedString>,
    pub kind: RisingNoticeKind,
}
/// Read-only snapshot consumed by the host that owns text selection and copy.
pub struct RisingNoticeViewData {
    pub id: u64,
    pub phase: ExitPhase,
    pub count: u32,
    /// Aggregation generation; changes whenever the counter grows so the host
    /// can replay the arrival flash.
    pub generation: u64,
    /// Generation of the current exit/recall phase, used to reset retained
    /// motion state so a recalled notice starts a fresh ascent.
    pub phase_generation: u64,
    pub title: SharedString,
    pub description: Option<SharedString>,
    pub kind: RisingNoticeKind,
    pub foreground: Option<u32>,
    pub hovered: bool,
    /// The row has completed its dock rise and sits in the pile. Pile rows
    /// own no hover authority: the pointer only reveals the close chip and
    /// never freezes their motion or blocks the queue feed. A row still
    /// climbing (Exiting but not yet docked) is queue territory and stays
    /// holdable.
    pub in_pile: bool,
    pub persistent: bool,
    /// Whether the arrival flash overlay should render right now: the caller's
    /// intent folded with the replay gate, so a dock-time remount and an exit's
    /// first frame stay dark while a count bump after the exit started replays.
    pub flash: bool,
    /// The dock depth cap chose this docked notice for eviction: it glides up
    /// out of the dock stack instead of rising, and the queue drops its row
    /// once the glide clears the window top.
    pub dock_evicted: bool,
}
#[derive(Clone, Debug)]
pub struct WorkspaceTooltip {
    generation: u64,
    remove_at: Option<Instant>,
    fade_from: f32,
    pub opacity: Rc<Cell<f32>>,
    position_from: gpui::Point<f32>,
    pub position: Rc<Cell<gpui::Point<f32>>>,
    pub switching: bool,
    pub id: String,
    pub label: String,
    pub x: f32,
    pub y: f32,
}

impl WorkspaceTooltip {
    pub fn new(id: String, label: String, position: gpui::Point<f32>, generation: u64) -> Self {
        let position_from = gpui::point(position.x, position.y + TOOLTIP_ENTER_OFFSET_Y);
        Self {
            generation,
            remove_at: None,
            fade_from: 0.0,
            opacity: Rc::new(Cell::new(0.0)),
            position_from,
            position: Rc::new(Cell::new(position_from)),
            switching: false,
            id,
            label,
            x: position.x,
            y: position.y,
        }
    }
}

#[derive(Clone, Debug)]
struct WorkspaceTooltipPending {
    pub id: String,
    pub label: String,
    pub x: f32,
    pub y: f32,
    generation: u64,
    show_at: Instant,
}
/// How a duplicate rising notice may merge into the matching row at the queue
/// tail. The host measures that row's live position; the shell cannot see
/// layout, so the band arrives precomputed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecallWindow {
    /// The row is not being read: it is still inside the overflow pile below
    /// the departure line (drifting), or it is resting below the viewport. Bump
    /// its counter in place and leave its schedule alone: reopening it would
    /// drag it back down through the pile, and restarting its reading time
    /// would let a counted off-screen row block the queue from advancing.
    CountOnly,
    /// The row has risen above the departure line but not yet reached the dock
    /// line: reopen it so it slides back down into the queue, keeping the
    /// updated counter readable.
    Recall,
    /// The row has crossed the dock line and is about to be removed. Showing a
    /// counter there would be invisible, so the duplicate gets a fresh row.
    Closed,
}

pub struct TransientOverlays<N, A> {
    pub control_exit_duration: Duration,
    /// Rising notices drift for much longer than control surfaces; keep their
    /// removal deadline separate so the queue is not cut mid-flight. Zero
    /// until the host configures it: an exit before that removes instantly
    /// instead of cutting a longer animation short.
    rising_exit_duration: Duration,
    /// Time a recalled row spends descending back onto the departure line.
    /// Its reading clock must not start until that descent settles, so the
    /// compensation uses the enter spring's own settle window instead of the
    /// toast exit duration, which only happens to share the control tier.
    rising_enter_duration: Duration,
    next_toast_id: u64,
    pub standard_toasts: Vec<OverlayToast<N, A>>,
    plugin_progress_toasts: HashMap<String, OverlayToast<N, A>>,
    rising_notices: Vec<RisingNoticeEntry>,
    pub tooltip: Option<WorkspaceTooltip>,
    tooltip_pending: Option<WorkspaceTooltipPending>,
    tooltip_generation: u64,
    tooltip_warm_until: Option<Instant>,
}
impl<N, A> TransientOverlays<N, A> {
    pub fn new(control_exit_duration: Duration) -> Self {
        Self {
            control_exit_duration,
            rising_exit_duration: Duration::ZERO,
            rising_enter_duration: Duration::ZERO,
            next_toast_id: 1,
            standard_toasts: Vec::new(),
            plugin_progress_toasts: HashMap::new(),
            rising_notices: Vec::new(),
            tooltip: None,
            tooltip_pending: None,
            tooltip_generation: 0,
            tooltip_warm_until: None,
        }
    }
    pub fn set_rising_exit_duration(&mut self, duration: Duration) {
        self.rising_exit_duration = duration;
    }

    pub fn set_rising_enter_duration(&mut self, duration: Duration) {
        self.rising_enter_duration = duration;
    }

    pub fn set_exit_duration(&mut self, duration: Duration) -> bool {
        self.control_exit_duration = duration;
        if duration.is_zero() && self.tooltip.as_ref().is_some_and(|t| t.remove_at.is_some()) {
            self.tooltip = None;
            true
        } else {
            false
        }
    }
    pub fn push_notice(&mut self, notice: N, ttl: Duration, action: Option<A>, now: Instant) {
        let id = self.alloc_id();
        self.standard_toasts.push(OverlayToast {
            id,
            notice,
            action,
            expires_at: now + ttl,
            remove_at: None,
            presence: ExitPresence::visible(),
        });
    }

    /// Queue a top-center notice. Consecutive updates of the same operation
    /// only bump the counter and restart the timer, so a burst of identical
    /// messages stays one pill instead of stacking duplicates.
    ///
    /// `recall` is measured by the caller from live layout. A drifting row can
    /// only be refreshed in place while it is still in the overflow below the
    /// departure line, and can only be reopened once it has risen above that
    /// line. A resting row that is still below the viewport is backlog rather
    /// than something the user is reading, so `CountOnly` also means its
    /// reading time must not restart. Rows past the dock line are too late to
    /// update and get a new row.
    pub fn push_rising_notice(
        &mut self,
        key: String,
        content: RisingNoticeContent,
        foreground: Option<u32>,
        persistent: bool,
        flash: bool,
        ttl: Duration,
        recall: RecallWindow,
        now: Instant,
    ) {
        let expires_at = now + ttl;
        if let Some(entry) = self.rising_notices.last_mut()
            && entry.key == key
            // A tail the recall window measured as past saving — a transient
            // drifting past the dock line, or a persistent row already gliding
            // out of the dock — is about to be removed: a counter bump there
            // would be invisible, so it gets a fresh row.
            && !(entry.presence.phase() == ExitPhase::Exiting
                && recall == RecallWindow::Closed)
        {
            entry.content = content;
            entry.foreground = foreground;
            entry.count = entry.count.saturating_add(1);
            entry.generation = entry.generation.wrapping_add(1);
            // `persistent` is part of the aggregation key, so it already
            // matches this entry. A recalled persistent row follows the same
            // choreography as a transient one: reopen, descend to the
            // departure line, dwell a fresh TTL, then re-enter the dock queue.
            entry.flash = flash;
            let exiting = entry.presence.phase() == ExitPhase::Exiting;
            // A duplicate measured below the departure line only bumps the
            // counter: the row is off screen, so nobody is reading it yet and
            // its turn in the queue must not move back. Restarting the reading
            // time here would hold an off-screen resting row at its slot while
            // the queue above drains, so the counted row would only enter the
            // viewport after the sends stop. Skipping the restart also keeps
            // the pin hold a drifting row already accrued behind the pile, so
            // its shifted removal deadline cannot fire mid-flight.
            if recall != RecallWindow::CountOnly {
                entry.ttl = ttl;
                entry.expires_at = expires_at;
                if exiting && entry.persistent {
                    // A dock-stage persistent row re-enters through the flow
                    // stack: the remount moves its hover element to a new
                    // path, so GPUI's stateful hover tracking restarts at
                    // "not hovered" and can never deliver the hover-exit
                    // matching a hold armed before the recall. Drop the
                    // shell-side hold (the UI remount gate also queues a host
                    // release for an armed gate); a stationary pointer does
                    // not re-engage hover until it moves over the new mount.
                    entry.hovered_at = None;
                    entry.held_since = None;
                } else {
                    // The reading clock restarts now. Re-anchor an active hover
                    // hold to this instant: keeping the original hover start
                    // would bill the time already spent hovering before this
                    // duplicate again when the pointer leaves, pushing the next
                    // rise out by the whole pre-duplicate hover.
                    entry.held_since = entry.hovered_at.map(|_| now);
                }
            }
            if recall == RecallWindow::Recall {
                if exiting {
                    // Only a row the user can still see rising is worth
                    // dragging back down; below the departure line the counter
                    // updates in place and the exit keeps its existing removal
                    // deadline.
                    entry.remove_at = None;
                    entry.docked = false;
                }
                // A visible tail parked in a hold-frozen chain sits above the
                // departure line; a duplicate recalls it just the same —
                // persistent rows included, matching the transient behaviour:
                // it descends to the line and dwells there for the full TTL.
                // The reopen only bumps the presence generation, which is what
                // the enter path reads to decide on the park descent.
                entry.presence.reopen();
                entry.recall_exempt = true;
                // The reopened row first descends to the departure line before
                // its reading time can start, so the compensation must cover
                // that descent: arming the exit at the merge instant would turn
                // the row around mid-descent — or the moment it lands — instead
                // of letting it dwell for the full TTL after settling on the
                // line.
                entry.expires_at += self.rising_enter_duration;
            }
            // `CountOnly` on a visible row only bumps the counter and the
            // flash: its slot, schedule and presence stay untouched, so there
            // is nothing to reset here.

            // A merge never adds a visible row, so the cap has nothing to trim
            // here. Running it anyway could evict an unrelated resting row
            // because of an unpainted backlog, making every duplicate mutate
            // the queue.
            return;
        }
        let id = self.alloc_id();
        self.rising_notices.push(RisingNoticeEntry {
            id,
            key,
            content,
            count: 1,
            foreground,
            persistent,
            flash,
            docked: false,
            ttl,
            expires_at,
            remove_at: None,
            presence: ExitPresence::visible(),
            recall_exempt: false,
            presented: false,
            generation: 0,
            exit_generation: 0,
            hovered_at: None,
            held_since: None,
        });
        self.enforce_rising_limit(now);
    }

    /// Recall window for a duplicate of `key`, measured from the tail row's
    /// live painted geometry. Both modes share one resting rule: a tail parked
    /// at or below the departure line (or never painted) only bumps its
    /// counter (`CountOnly`), while a row above the line restarts its reading
    /// time (`Recall`) and slides back down. Persistent rows in the dock
    /// stage measure against the dock stack's painted geometry. A transient
    /// already drifting past the dock line, and a dock-evicted persistent row
    /// gliding out of the pile, are past saving (`Closed` — the duplicate
    /// gets its own row).
    pub fn rising_recall_window(
        &self,
        key: &str,
        motion: &oxideterm_gpui_ui::RisingNoticeMotion,
        resting_top: f32,
    ) -> RecallWindow {
        let Some(entry) = self.rising_notices.last() else {
            return RecallWindow::Closed;
        };
        if entry.key != key {
            return RecallWindow::Closed;
        }
        // An evicted persistent row is already flying out of the dock. Once
        // the rows behind it are dismissed it can become the tail, so it must
        // still classify as past saving instead of being recalled mid-exit.
        if entry.is_dock_evicted() {
            return RecallWindow::Closed;
        }
        let visible = entry.presence.phase() == ExitPhase::Visible;
        // One probe per mode, because a dock-stage row's flow probe froze at
        // the handoff position while the dock element climbed away.
        let docked = entry.is_dock_stage();
        let (painted_top, height) = if docked {
            let geometry = motion.dock_row_geometry(entry.id);
            (geometry.top.get(), geometry.height.get())
        } else {
            let geometry = motion.row_geometry(entry.id);
            (
                geometry.top.get() + motion.exit_offset(entry.id).get(),
                geometry.height.get(),
            )
        };
        if !painted_top.is_finite() || height <= 0.0 {
            // Never painted: a dwelling row has no reading position to protect,
            // so a duplicate only counts; a row already leaving is measured
            // conservatively as above the line, so a duplicate drags it back.
            return if visible {
                RecallWindow::CountOnly
            } else {
                RecallWindow::Recall
            };
        }
        // One resting rule for both modes: at or below the departure line the
        // row is off-screen queue territory — nobody is reading it yet, and
        // restarting its reading time would drag it onto the line and hold its
        // queue turn back. Above the line a duplicate recalls it onto the line.
        // A row parked on the line computes `row_top + (line - row_top)`,
        // whose float round-trip can land a fraction above the line, so the
        // comparison absorbs one pixel like the motion park tolerance.
        if painted_top >= resting_top - RISING_RECALL_LINE_TOLERANCE {
            return RecallWindow::CountOnly;
        }
        // Only a row already leaving can be past saving: a transient whose
        // bottom cleared the dock line gets a fresh row. A visible row still
        // descending from a high recall is heading to the departure line, so
        // it recalls like any other row above it. Dock-stage persistent rows
        // are either recalled above or already returned `Closed` as evicted,
        // so `!docked` only admits transient flights here.
        if !visible && !docked && painted_top + height <= oxideterm_gpui_ui::rising_notice_dock_line()
        {
            return RecallWindow::Closed;
        }
        RecallWindow::Recall
    }

    /// Monotonic id shared by every overlay entry (toasts, plugin progress and
    /// rising notices); 0 stays reserved so a wrapped counter can never collide
    /// with the initial value.
    fn alloc_id(&mut self) -> u64 {
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.wrapping_add(1).max(1);
        id
    }

    /// Marks a persistent row whose dock rise has landed in its pile slot, so
    /// the overflow eviction can prefer docked victims over mid-climb rows.
    pub fn mark_rising_docked(&mut self, id: u64) {
        if let Some(entry) = self.rising_notices.iter_mut().find(|e| e.id == id) {
            entry.docked = true;
        }
    }

    /// A row arrived at its slot line. If the pile already holds the depth
    /// limit of settled rows, evict the oldest settled row: its dock clamp
    /// lifts inside the same rise element and the shared exit curve carries
    /// it out past the window top, so the pile slides open one slot for the
    /// arriving notice, which climbs into the freed slot and settles there.
    /// Only settled rows count toward the cap — mid-climb rows have not
    /// arrived yet, and evicting them (worst case: the arriving row itself,
    /// when nothing is settled) would leave the pile permanently empty.
    pub fn finish_dock_rise(&mut self, now: Instant) -> bool {
        // Settled rows exclude ones already leaving, so repeated arrivals
        // can never squeeze the pile below the cap. One scan counts them and
        // records the oldest (push order) as the victim.
        let is_settled = |entry: &RisingNoticeEntry| {
            entry.is_dock_stage() && !entry.is_dock_evicted() && entry.docked
        };
        let mut settled = 0usize;
        let mut victim = None;
        for (index, entry) in self.rising_notices.iter().enumerate() {
            if is_settled(entry) {
                settled += 1;
                // Hover on a docked row only reveals the close chip; it owns
                // no motion and grants no eviction immunity, so the pile
                // rolls at a steady rate regardless of the pointer.
                if victim.is_none() {
                    victim = Some(index);
                }
            }
        }
        // Rows settle only when they have a free slot (queue index below the
        // cap), so the settled count never exceeds the limit. Reaching the
        // limit while a new row arrives at the pile's bottom edge is exactly
        // the overflow: release one settled row for it.
        if settled < RISING_NOTICE_DOCK_LIMIT {
            return false;
        }
        let Some(index) = victim else {
            return false;
        };
        let entry = &mut self.rising_notices[index];
        // The row is leaving, so its hover freeze must end with the eviction:
        // the evicted view drops its hover handler and GPUI never fires
        // hover-exit for a removed handler, which would leave `hovered_at` set
        // and block the removal deadline forever.
        entry.hovered_at = None;
        // The evicted row's own element reports its flight as finished (the
        // same channel the poll uses for transient rows), so the primary
        // unmount path needs no deadline. The long deadline is only a safety
        // net for a row whose element somehow stops animating.
        entry.remove_at = Some(now + Duration::from_secs(10));
        true
    }

    /// Index of the first hovered row still in the flow column. Rows at or
    /// ahead of this stop must not depart: their exit would lift the flex
    /// slots under the pointer. Dock-stage persistent rows own no queue
    /// authority — their position depends on the dock column, not flow slot
    /// reflow — so hovering a climbing or settled dock row never stops the
    /// flow feed; the climb pause lives in the dock rise element.
    fn hovered_queue_stop(&self) -> Option<usize> {
        self.rising_notices
            .iter()
            .position(|entry| entry.hovered_at.is_some() && !entry.is_dock_stage())
    }

    /// Whether an entry's lifecycle deadline is live right now: painted, not
    /// held by the pointer or the queue pin, and not gated behind a hovered
    /// reading stop. The expiry pass and the wake scheduler share this gate so
    /// they can never disagree about which deadline is pending — a row that
    /// contributes a wake it is not allowed to fire would spin the timer.
    fn rising_deadline_live(
        index: usize,
        entry: &RisingNoticeEntry,
        hovered_stop: Option<usize>,
    ) -> bool {
        entry.presented
            && entry.hovered_at.is_none()
            && entry.held_since.is_none()
            && hovered_stop.is_none_or(|stop| index > stop || entry.recall_exempt)
    }

    fn enforce_rising_limit(&mut self, now: Instant) -> bool {
        let mut visible = self
            .rising_notices
            .iter()
            .filter(|entry| entry.presence.phase() == ExitPhase::Visible)
            .count();
        let mut changed = false;
        while visible > RISING_NOTICE_VISIBLE_LIMIT {
            // Persistent notices only leave on an explicit close, and a row
            // that has never been painted must not be sacrificed for the cap
            // (it would flash through without ever resting); eviction picks
            // the oldest painted transient instead. A hovered row is under
            // active reading: the TTL path already grants it absolute
            // protection, and condemning it here would only freeze its exit
            // under the pointer — the cap yields to the reader first and
            // drains once the pointer lets go.
            let Some(oldest) = self
                .rising_notices
                .iter()
                .find(|entry| {
                    entry.presence.phase() == ExitPhase::Visible
                        && !entry.persistent
                        && entry.presented
                        && entry.hovered_at.is_none()
                })
                .map(|entry| entry.id)
            else {
                break;
            };
            // The candidate filter above guarantees a visible row, so a refusal
            // here would mean the entry vanished or the phase already moved:
            // stop instead of decrementing a count nothing acted on.
            if !self.begin_rising_exit(oldest, now) {
                break;
            }
            visible -= 1;
            changed = true;
        }
        // A hidden window cannot paint, so its rows stay unpainted and the cap
        // above can never evict them. Bound each mode's unseen backlog on its
        // own; painted rows are already covered by the visible and dock limits.
        // Transients go at the visible limit; a persistent notice's close
        // promise starts once the row paints, so its unseen queue only faces
        // the looser ceiling and otherwise waits for the window to return.
        changed |= self.trim_unpainted(false, RISING_NOTICE_PENDING_LIMIT);
        changed |= self.trim_unpainted(true, RISING_NOTICE_PENDING_PERSISTENT_LIMIT);
        changed
    }

    /// Drop the oldest never-painted rows of one mode once its hidden-window
    /// backlog exceeds `limit`. Only unseen rows are sacrificed: the user could
    /// not have read them, while the newest survive to show what just happened
    /// when the window paints again.
    fn trim_unpainted(&mut self, persistent: bool, limit: usize) -> bool {
        let mut changed = false;
        while self
            .rising_notices
            .iter()
            .filter(|entry| !entry.presented && entry.persistent == persistent)
            .count()
            > limit
        {
            let Some(oldest) = self
                .rising_notices
                .iter()
                .find(|entry| !entry.presented && entry.persistent == persistent)
                .map(|entry| entry.id)
            else {
                break;
            };
            self.rising_notices.retain(|entry| entry.id != oldest);
            changed = true;
        }
        changed
    }

    /// `(id, presence generation)` of each row currently in the exit phase
    /// whose flight report the host should consume. The host matches these
    /// against the render's landed report so a row is unmounted exactly when
    /// its pill reaches the terminal offset, regardless of how long the queue
    /// clamp or a hover delayed it. Dock-evicted persistent rows fly through
    /// the same dock rise element and report the same channel, so only the
    /// settled pile rows stay excluded: their lifetime is owned by the close
    /// affordance, not a flight.
    pub fn rising_exiting_rows(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.rising_notices
            .iter()
            .filter(|entry| {
                if entry.persistent {
                    entry.is_dock_evicted()
                } else {
                    entry.presence.phase() == ExitPhase::Exiting
                }
            })
            .map(|entry| (entry.id, entry.presence.generation()))
    }

    /// Snapshot the queue for the host that renders it; text selection and
    /// copy stay owned by that host instead of this shared state. Clones are
    /// refcount bumps because the cached content holds `SharedString` text.
    pub fn rising_notice_views(&self) -> Vec<RisingNoticeViewData> {
        self.rising_notices
            .iter()
            .map(|entry| {
                let RisingNoticeContent {
                    title,
                    description,
                    kind,
                } = entry.content.clone();
                RisingNoticeViewData {
                    id: entry.id,
                    phase: entry.presence.phase(),
                    count: entry.count,
                    generation: entry.generation,
                    phase_generation: entry.presence.generation(),
                    title,
                    description,
                    kind,
                    foreground: entry.foreground,
                    hovered: entry.hovered_at.is_some(),
                    in_pile: entry.docked,
                    persistent: entry.persistent,
                    // Caller intent folded with the replay gate: an exit's
                    // first frame remounts the flash element (the motion
                    // element id changes), which must not replay it for free.
                    // `exit_generation` snapshots the counter at `begin_exit`,
                    // so the remount frame matches and stays dark; any merge
                    // after that advances the counter past the snapshot and the
                    // flash replays for that real count bump — including a
                    // transient tail frozen mid-exit below the departure line
                    // by a held queue, where duplicates must keep flashing.
                    flash: entry.flash
                        && match entry.presence.phase() {
                            ExitPhase::Visible => true,
                            ExitPhase::Exiting => entry.generation != entry.exit_generation,
                        },
                    dock_evicted: entry.is_dock_evicted(),
                }
            })
            .collect()
    }

    pub fn upsert_plugin_progress(&mut self, key: String, notice: N, ttl: Duration, now: Instant) {
        let expires_at = now + ttl;
        if let Some(toast) = self.plugin_progress_toasts.get_mut(&key) {
            toast.notice = notice;
            toast.expires_at = expires_at;
            toast.remove_at = None;
            if toast.presence.phase() == ExitPhase::Exiting {
                toast.presence.reopen();
            }
            return;
        }
        let id = self.alloc_id();
        self.plugin_progress_toasts.insert(
            key,
            OverlayToast {
                id,
                notice,
                action: None,
                expires_at,
                remove_at: None,
                presence: ExitPresence::visible(),
            },
        );
    }

    pub fn queue_tooltip(
        &mut self,
        id: String,
        label: String,
        x: f32,
        y: f32,
        now: Instant,
    ) -> bool {
        if let Some(tooltip) = self.tooltip.as_mut()
            && tooltip.id == id
            && tooltip.remove_at.is_none_or(|deadline| now < deadline)
        {
            let resumed = tooltip.remove_at.take().is_some();
            if resumed {
                self.tooltip_generation = self.tooltip_generation.wrapping_add(1);
                tooltip.generation = self.tooltip_generation;
                tooltip.fade_from = tooltip.opacity.get();
                tooltip.position_from = tooltip.position.get();
                tooltip.switching = true;
                tooltip.x = x;
                tooltip.y = y;
            }
            // A visible hint stays still while the pointer moves within its trigger.
            let changed = resumed || tooltip.label != label;
            tooltip.label = label;
            return changed;
        }
        if let Some(pending) = self.tooltip_pending.as_mut()
            && pending.id == id
        {
            pending.label = label;
            pending.x = x;
            pending.y = y;
            return false;
        }
        self.tooltip_generation = self.tooltip_generation.wrapping_add(1);
        let previous = self
            .tooltip
            .take()
            .filter(|tooltip| tooltip.remove_at.is_none_or(|deadline| now < deadline));
        let warm = previous.is_some() || self.tooltip_warm_until.is_some_and(|until| now < until);
        if warm {
            self.tooltip_pending = None;
            let mut tooltip =
                WorkspaceTooltip::new(id, label, gpui::point(x, y), self.tooltip_generation);
            if let Some(previous) = previous
                && (previous.y - y).abs() <= TOOLTIP_SWITCH_ROW_TOLERANCE
                && (previous.x - x).abs() <= TOOLTIP_SWITCH_MAX_DISTANCE
            {
                tooltip.fade_from = previous.opacity.get();
                tooltip.position_from = previous.position.get();
                tooltip.position.set(tooltip.position_from);
                tooltip.switching = true;
            }
            self.tooltip = Some(tooltip);
            return true;
        }
        self.tooltip_pending = Some(WorkspaceTooltipPending {
            id,
            label,
            x,
            y,
            generation: self.tooltip_generation,
            show_at: now + TOOLTIP_DELAY,
        });
        true
    }

    pub fn clear_tooltip(&mut self, id: &str, now: Instant) -> bool {
        let mut changed = false;
        if self
            .tooltip_pending
            .as_ref()
            .is_some_and(|pending| pending.id == id)
        {
            self.tooltip_pending = None;
            self.tooltip_generation = self.tooltip_generation.wrapping_add(1);
            changed = true;
        }
        if let Some(tooltip) = self.tooltip.as_mut()
            && tooltip.id == id
            && tooltip.remove_at.is_none()
        {
            self.tooltip_warm_until = Some(now + TOOLTIP_REENTRY_WINDOW);
            if self.control_exit_duration.is_zero() {
                self.tooltip = None;
            } else {
                self.tooltip_generation = self.tooltip_generation.wrapping_add(1);
                tooltip.generation = self.tooltip_generation;
                tooltip.fade_from = tooltip.opacity.get();
                tooltip.position_from = tooltip.position.get();
                tooltip.remove_at =
                    Some(now + self.control_exit_duration.min(TOOLTIP_EXIT_DURATION));
            }
            changed = true;
        }
        changed
    }

    pub fn clear_all_tooltips(&mut self) -> bool {
        self.tooltip_warm_until = None;
        let visible = self.tooltip.take().is_some();
        let pending = self.tooltip_pending.take().is_some();
        let changed = visible || pending;
        if changed {
            self.tooltip_generation = self.tooltip_generation.wrapping_add(1);
        }
        changed
    }

    pub fn begin_standard_exit(&mut self, toast_id: u64, now: Instant) -> bool {
        let Some(toast) = self
            .standard_toasts
            .iter_mut()
            .find(|toast| toast.id == toast_id)
        else {
            return false;
        };
        if toast.presence.begin_exit().is_none() {
            return false;
        }
        if self.control_exit_duration.is_zero() {
            self.standard_toasts.retain(|toast| toast.id != toast_id);
        } else {
            toast.remove_at = Some(now + self.control_exit_duration);
        }
        true
    }

    /// Explicit dismissal skips the drift: the user already saw the notice and
    /// asked for it to leave, so waiting for a long rise would feel unresponsive.
    pub fn remove_rising_notice(&mut self, id: u64) -> bool {
        let count = self.rising_notices.len();
        self.rising_notices.retain(|entry| entry.id != id);
        count != self.rising_notices.len()
    }

    /// Start each notice's dwell clock on the first frame that can paint it.
    /// Entries waiting in the queue keep their full TTL even if the UI thread
    /// was blocked past the original enqueue-based deadline.
    pub fn mark_rising_presented(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for entry in &mut self.rising_notices {
            if entry.presented {
                continue;
            }
            entry.presented = true;
            entry.expires_at = now + entry.ttl;
            changed = true;
        }
        if changed {
            // Painting a row makes it an eligible eviction victim: the cap may
            // have been blocked at push time by every candidate being
            // unpainted, and no new push will arrive to retry it.
            changed |= self.enforce_rising_limit(now);
        }
        changed
    }

    /// Hold or release the lifecycle clocks of the rows: pointer hover, and
    /// while motion is enabled, the whole exit phase. Both holds freeze the
    /// same clock, so they share one window and the deadlines shift exactly
    /// once when neither is active. Returns whether any hold ended, so the host
    /// can re-arm the next wake.
    ///
    /// Holding every exiting row while motion is enabled keeps the fallback
    /// deadline from unmounting a row that is still visibly rising: those rows
    /// are removed by the render that observes their landed motion. With
    /// reduced motion there is no landed report, so the deadline still owns
    /// the removal.
    pub fn sync_rising_holds(&mut self, hold_exiting: bool, now: Instant) -> bool {
        let mut changed = false;
        for entry in &mut self.rising_notices {
            // A dock-stage persistent row owns no shell-side clock: its dwell
            // expired, it has no removal deadline, and the rise element pauses
            // its own climb. Arming a hold here would shift a clock nothing
            // reads, so the pointer pause stays entirely in the element.
            let has_clock = entry.has_lifecycle_clock();
            let held = has_clock
                && (entry.hovered_at.is_some()
                    || (!entry.persistent
                        && hold_exiting
                        && entry.presence.phase() == ExitPhase::Exiting));
            match (entry.held_since, held) {
                // Arm from the hover event when the pointer is the reason, so
                // the sub-frame gap between the event and this render is not
                // billed as reading time.
                (None, true) => entry.held_since = Some(entry.hovered_at.unwrap_or(now)),
                (Some(since), false) => {
                    let paused = now - since;
                    entry.expires_at += paused;
                    if let Some(remove_at) = entry.remove_at.as_mut() {
                        *remove_at += paused;
                    }
                    entry.held_since = None;
                    // Clearing the flag re-exposes the row to `next_deadline`;
                    // a wake dropped while it was held must be re-armed even
                    // when the row has no removal deadline yet.
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            // A released hold re-exposes the queue to the visible cap: rows the
            // pointer protected while it rested on them can be trimmed now, and
            // nothing else would retry the cap until the next push.
            changed |= self.enforce_rising_limit(now);
        }
        changed
    }

    /// Freeze a notice while the pointer rests on it. The deadline shift is
    /// applied by `sync_rising_holds`, which owns the combined hover/pin
    /// window so a row that is both hovered and queued is not paused twice.
    pub fn set_rising_hovered(&mut self, id: u64, hovered: bool, now: Instant) -> bool {
        let Some(entry) = self.rising_notices.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        if hovered {
            if entry.hovered_at.is_some() {
                return false;
            }
            entry.hovered_at = Some(now);
            return true;
        }
        entry.hovered_at.take().is_some()
    }

    pub fn begin_rising_exit(&mut self, id: u64, now: Instant) -> bool {
        let Some(index) = self.rising_notices.iter().position(|entry| entry.id == id) else {
            return false;
        };
        if self.rising_notices[index].presence.begin_exit().is_none() {
            return false;
        }
        // Both exits remount the flash element on their first frame: a
        // transient flips its motion ancestor and a persistent row moves into
        // the dock stack. Recording the generation here keeps that remount from
        // replaying the arrival flash; only a later count bump can differ.
        self.rising_notices[index].exit_generation = self.rising_notices[index].generation;
        // The recall exemption is spent: the re-presented row is leaving.
        self.rising_notices[index].recall_exempt = false;
        if self.rising_notices[index].persistent {
            // The dock rise carries the notice into the top dock column, but no
            // removal deadline is armed; only the close affordance clears it.
            // Overflow eviction waits for the rise to land (`finish_dock_rise`)
            // so the pile never shifts while the notice is still traveling.
            self.rising_notices[index].remove_at = None;
        } else if self.rising_exit_duration.is_zero() {
            self.rising_notices.remove(index);
        } else {
            self.rising_notices[index].remove_at = Some(now + self.rising_exit_duration);
        }
        true
    }

    pub fn dismiss_plugin_progress(&mut self, key: &str, now: Instant) -> bool {
        let Some(toast) = self.plugin_progress_toasts.get_mut(key) else {
            return false;
        };
        if toast.presence.begin_exit().is_none() {
            return false;
        }
        if self.control_exit_duration.is_zero() {
            self.plugin_progress_toasts.remove(key);
        } else {
            toast.remove_at = Some(now + self.control_exit_duration);
        }
        true
    }

    pub fn process_due_deadlines(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self
            .tooltip
            .as_ref()
            .is_some_and(|tooltip| tooltip.remove_at.is_some_and(|deadline| deadline <= now))
        {
            self.tooltip = None;
            changed = true;
        }
        if self
            .tooltip_pending
            .as_ref()
            .is_some_and(|pending| pending.show_at <= now)
            && let Some(pending) = self.tooltip_pending.take()
            && pending.generation == self.tooltip_generation
        {
            self.tooltip = Some(WorkspaceTooltip::new(
                pending.id,
                pending.label,
                gpui::point(pending.x, pending.y),
                pending.generation,
            ));
            changed = true;
        }
        let standard_expired = self
            .standard_toasts
            .iter()
            .filter(|toast| toast.expires_at <= now && toast.presence.phase() == ExitPhase::Visible)
            .map(|toast| toast.id)
            .collect::<Vec<_>>();
        for toast_id in standard_expired {
            changed |= self.begin_standard_exit(toast_id, now);
        }
        let standard_count = self.standard_toasts.len();
        self.standard_toasts
            .retain(|toast| !toast.remove_at.is_some_and(|remove_at| remove_at <= now));
        changed |= self.standard_toasts.len() != standard_count;

        // A hovered flow row is a reading stop. Only rows AT OR ABOVE it are
        // gated: their departures would lift the flex slots and yank the pinned
        // row out from under the pointer. Rows BEHIND it may still begin their
        // exit on their own TTL — the exit's hold_floor parks them one pitch
        // below the hovered row, so the queue visibly waits its turn instead of
        // stalling forever. Dock-stage rows never act as a stop: their position
        // follows the dock column, not flow slot reflow.
        let hovered_queue_index = self.hovered_queue_stop();
        let rising_expired = self
            .rising_notices
            .iter()
            .enumerate()
            .filter(|(index, entry)| {
                Self::rising_deadline_live(*index, entry, hovered_queue_index)
                    && entry.expires_at <= now
                    && entry.presence.phase() == ExitPhase::Visible
            })
            .map(|(_, entry)| entry.id)
            .collect::<Vec<_>>();
        for id in rising_expired {
            changed |= self.begin_rising_exit(id, now);
        }
        let rising_count = self.rising_notices.len();
        self.rising_notices.retain(|entry| {
            let due = entry.presented
                && entry.hovered_at.is_none()
                && entry.held_since.is_none()
                && entry.remove_at.is_some_and(|remove_at| remove_at <= now);
            !due
        });
        changed |= self.rising_notices.len() != rising_count;

        let plugin_expired = self
            .plugin_progress_toasts
            .iter()
            .filter(|(_, toast)| {
                toast.expires_at <= now && toast.presence.phase() == ExitPhase::Visible
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in plugin_expired {
            changed |= self.dismiss_plugin_progress(&key, now);
        }
        let plugin_remove = self
            .plugin_progress_toasts
            .iter()
            .filter(|(_, toast)| toast.remove_at.is_some_and(|remove_at| remove_at <= now))
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in plugin_remove {
            self.plugin_progress_toasts.remove(&key);
            changed = true;
        }

        changed
    }
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut next = self.tooltip_pending.as_ref().map(|pending| pending.show_at);
        next = min_deadline(
            next,
            self.tooltip.as_ref().and_then(|tooltip| tooltip.remove_at),
        );
        for toast in &self.standard_toasts {
            next = min_deadline(
                next,
                if toast.presence.phase() == ExitPhase::Visible {
                    Some(toast.expires_at)
                } else {
                    toast.remove_at
                },
            );
        }
        for toast in self.plugin_progress_toasts.values() {
            next = min_deadline(
                next,
                if toast.presence.phase() == ExitPhase::Visible {
                    Some(toast.expires_at)
                } else {
                    toast.remove_at
                },
            );
        }
        // A row behind a hovered reading stop keeps its expiry pending until the
        // pointer leaves; contributing that spent instant to the next wake would
        // re-arm the timer with a deadline already in the past and spin it at
        // full speed for as long as the hover lasts. The release path re-arms
        // (`sync_rising_holds`), so skipping the gated row loses no wake.
        let hovered_stop = self.hovered_queue_stop();
        for (index, entry) in self.rising_notices.iter().enumerate() {
            if !Self::rising_deadline_live(index, entry, hovered_stop) {
                continue;
            }
            next = min_deadline(
                next,
                if entry.presence.phase() == ExitPhase::Visible {
                    Some(entry.expires_at)
                } else {
                    entry.remove_at
                },
            );
        }
        next
    }
    pub fn render_tooltip(&self, tokens: &ThemeTokens) -> Option<AnyElement> {
        self.tooltip.clone().map(|tip| {
            render_tooltip(
                tokens,
                tip,
                self.control_exit_duration.min(TOOLTIP_EXIT_DURATION),
            )
        })
    }
    pub fn render_toasts(
        &self,
        tokens: &ThemeTokens,
        present: impl Fn(&N) -> ToastContent,
        action_label: impl Fn(&A) -> String,
        request: Rc<dyn Fn(ToastRequest, &mut Window, &mut App)>,
    ) -> gpui::Div {
        let render = |toast: &OverlayToast<N, A>, key: Option<&String>| {
            let id = toast.id;
            let ToastContent {
                title,
                description,
                status_text,
                progress,
                variant,
            } = present(&toast.notice);
            let close_request = key.map_or(ToastRequest::Dismiss(id), |k| {
                ToastRequest::DismissProgress(k.clone())
            });
            let dismiss = request.clone();
            ToastView {
                id: key.map_or_else(|| format!("workspace-{id}"), |key| format!("plugin-{key}")),
                phase: toast.presence.phase(),
                title,
                description,
                status_text,
                progress,
                variant,
                actions: toast.action.as_ref().map(|action| {
                    let invoke = request.clone();
                    oxideterm_gpui_ui::button::button_with(
                        tokens,
                        action_label(action),
                        oxideterm_gpui_ui::button::ButtonOptions {
                            variant: oxideterm_gpui_ui::button::ButtonVariant::Outline,
                            size: oxideterm_gpui_ui::button::ButtonSize::Sm,
                            ..Default::default()
                        },
                    )
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        invoke(ToastRequest::Invoke(id), window, cx);
                        cx.stop_propagation()
                    })
                    .into_any_element()
                }),
                close: Some(
                    toast_close(tokens)
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            dismiss(close_request.clone(), window, cx);
                            cx.stop_propagation()
                        })
                        .into_any_element(),
                ),
            }
        };
        toaster(
            tokens,
            self.standard_toasts.iter().map(|t| render(t, None)).chain(
                self.plugin_progress_toasts
                    .iter()
                    .map(|(k, t)| render(t, Some(k))),
            ),
        )
    }
    pub fn action(&self, id: u64) -> Option<&A> {
        self.standard_toasts
            .iter()
            .find(|t| t.id == id && t.presence.phase() == ExitPhase::Visible)?
            .action
            .as_ref()
    }
}
#[derive(Clone)]
pub enum ToastRequest {
    Invoke(u64),
    Dismiss(u64),
    DismissProgress(String),
}
#[derive(Clone)]
pub struct ToastContent {
    pub title: String,
    pub description: Option<String>,
    pub status_text: Option<String>,
    pub progress: Option<f32>,
    pub variant: ToastVariant,
}

/// Drop or replace the returned task when the owning window changes its earliest deadline.
pub fn at_deadline<T: 'static>(
    deadline: Instant,
    cx: &mut Context<T>,
    due: impl FnOnce(&mut T, Instant, &mut Context<T>) + 'static,
) -> Task<()> {
    let timer = cx
        .background_executor()
        .timer(deadline.saturating_duration_since(cx.background_executor().now()));
    cx.spawn(async move |owner, cx| {
        timer.await;
        let _ = owner.update(cx, |owner, cx| {
            due(owner, cx.background_executor().now(), cx)
        });
    })
}
pub fn min_deadline(current: Option<Instant>, candidate: Option<Instant>) -> Option<Instant> {
    match (current, candidate) {
        (Some(current), Some(candidate)) => Some(current.min(candidate)),
        (Some(current), None) => Some(current),
        (None, candidate) => candidate,
    }
}
pub fn render_tooltip(
    tokens: &ThemeTokens,
    tooltip: WorkspaceTooltip,
    exit_duration: Duration,
) -> AnyElement {
    let exiting = tooltip.remove_at.is_some();
    let target = if exiting { 0.0 } else { 1.0 };
    let target_position = if exiting {
        tooltip.position_from
    } else {
        gpui::point(tooltip.x, tooltip.y)
    };
    let surface = tooltip_surface(tokens, tooltip.label, None)
        .debug_selector(|| "workspace-tooltip-surface".into());
    let anchored_surface = if !tokens.motion.enabled {
        tooltip.opacity.set(target);
        tooltip.position.set(target_position);
        anchored()
            .anchor(Corner::TopLeft)
            .position(gpui::point(px(target_position.x), px(target_position.y)))
            .position_mode(AnchoredPositionMode::Window)
            .child(surface.opacity(target))
            .into_any_element()
    } else {
        let duration = if exiting {
            exit_duration
        } else {
            oxideterm_gpui_ui::motion::duration(
                tokens,
                if tooltip.switching {
                    oxideterm_gpui_ui::motion::MotionDuration::Control
                } else {
                    oxideterm_gpui_ui::motion::MotionDuration::Micro
                },
            )
        };
        let opacity = tooltip.opacity;
        let from = tooltip.fade_from;
        let position = tooltip.position;
        let position_from = tooltip.position_from;
        let spatial = tokens.motion.spatial_enabled;
        let easing = if tooltip.switching && !exiting {
            oxideterm_gpui_ui::motion::ease_in_out_cubic
        } else {
            oxideterm_gpui_ui::motion::ease_out_cubic
        };
        let surface = surface.with_animation(
            ("workspace-tooltip-fade", tooltip.generation as usize),
            Animation::new(duration).with_easing(easing),
            move |surface, progress| {
                let value = from + (target - from) * progress;
                opacity.set(value);
                oxideterm_gpui_ui::motion::surface_opacity(surface, value)
            },
        );
        let anchor = anchored()
            .anchor(Corner::TopLeft)
            .position_mode(AnchoredPositionMode::Window)
            .child(surface);
        if spatial {
            // Move the anchor so viewport fitting applies to every animation frame.
            anchor
                .with_animation(
                    ("workspace-tooltip-position", tooltip.generation as usize),
                    Animation::new(duration).with_easing(easing),
                    move |anchor, progress| {
                        let point = gpui::point(
                            position_from.x + (target_position.x - position_from.x) * progress,
                            position_from.y + (target_position.y - position_from.y) * progress,
                        );
                        position.set(point);
                        anchor.position(gpui::point(px(point.x), px(point.y)))
                    },
                )
                .into_any_element()
        } else {
            position.set(target_position);
            anchor
                .position(gpui::point(px(target_position.x), px(target_position.y)))
                .into_any_element()
        }
    };
    deferred(anchored_surface)
        .with_priority(oxideterm_gpui_ui::modal::TAURI_TOOLTIP_LAYER_PRIORITY)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(title: &str) -> RisingNoticeContent {
        RisingNoticeContent {
            title: title.into(),
            description: None,
            kind: RisingNoticeKind::Info,
        }
    }

    /// One painted notice already drifting out, with a known exit deadline so
    /// the aggregation can be checked for preserving it.
    fn drifting_overlay(now: Instant) -> (TransientOverlays<(), ()>, u64) {
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_rising_exit_duration(Duration::from_secs(10));
        overlays.push_rising_notice(
            "same".to_string(),
            content("same"),
            None,
            false,
            // Flash intent is exactly what callers pass; the snapshot gate
            // decides when it may render.
            true,
            Duration::from_secs(5),
            RecallWindow::Recall,
            now,
        );
        overlays.mark_rising_presented(now);
        let id = overlays.rising_notice_views()[0].id;
        assert!(overlays.begin_rising_exit(id, now));
        (overlays, id)
    }

    fn push_duplicate(
        overlays: &mut TransientOverlays<(), ()>,
        recall: RecallWindow,
        now: Instant,
    ) {
        overlays.push_rising_notice(
            "same".to_string(),
            content("same"),
            None,
            false,
            true,
            Duration::from_secs(5),
            recall,
            now,
        );
    }

    #[test]
    fn count_only_duplicate_updates_drifting_row_without_recalling_it() {
        let now = Instant::now();
        let (mut overlays, id) = drifting_overlay(now);
        // The exit's first frame remounts the flash element (its motion
        // ancestor changes); that remount must stay quiet, or the flash would
        // replay for free the moment the row starts drifting.
        assert!(!overlays.rising_notice_views()[0].flash);

        push_duplicate(
            &mut overlays,
            RecallWindow::CountOnly,
            now + Duration::from_secs(1),
        );

        let views = overlays.rising_notice_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id, id);
        assert_eq!(views[0].phase, ExitPhase::Exiting);
        assert_eq!(views[0].count, 2);
        // The counter grew after the exit started, so the pill drifting out
        // from below the departure line must flash like any other arrival.
        assert!(views[0].flash);

        // The count update must not clear the armed removal deadline, or the
        // drifting row would linger forever as an invisible ghost.
        assert!(overlays.process_due_deadlines(now + Duration::from_secs(10)));
        assert!(overlays.rising_notice_views().is_empty());
    }

    #[test]
    fn recall_duplicate_reopens_the_same_row() {
        let now = Instant::now();
        let (mut overlays, id) = drifting_overlay(now);
        push_duplicate(
            &mut overlays,
            RecallWindow::Recall,
            now + Duration::from_secs(1),
        );

        let views = overlays.rising_notice_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id, id);
        assert_eq!(views[0].phase, ExitPhase::Visible);
        assert_eq!(views[0].count, 2);
    }

    #[test]
    fn recall_while_hovered_restarts_the_reading_time_from_the_duplicate() {
        let start = Instant::now();
        let (mut overlays, id) = drifting_overlay(start);
        // The pointer catches the drifting pill three seconds before the
        // duplicate arrives, and the render loop keeps the hold armed.
        assert!(overlays.set_rising_hovered(id, true, start));
        overlays.sync_rising_holds(false, start);

        let duplicate_at = start + Duration::from_secs(3);
        push_duplicate(&mut overlays, RecallWindow::Recall, duplicate_at);
        assert_eq!(overlays.rising_notice_views()[0].phase, ExitPhase::Visible);
        // The next frame still sees the pointer down; the restarted hold must
        // anchor at the duplicate, not at the original hover.
        overlays.sync_rising_holds(false, duplicate_at + Duration::from_millis(16));

        // The pointer leaves two seconds later. Only those two seconds may be
        // added to the restarted five-second reading time.
        let unhover_at = duplicate_at + Duration::from_secs(2);
        assert!(overlays.set_rising_hovered(id, false, unhover_at));
        assert!(overlays.sync_rising_holds(false, unhover_at));

        // Four seconds after leaving, one second of the reading time remains.
        // Counting the whole pre-duplicate hover here would keep the row
        // resting for another few seconds instead of starting its rise.
        assert!(!overlays.process_due_deadlines(unhover_at + Duration::from_secs(4)));
        assert_eq!(overlays.rising_notice_views()[0].phase, ExitPhase::Visible);
        assert!(overlays.process_due_deadlines(unhover_at + Duration::from_secs(5)));
        assert_eq!(overlays.rising_notice_views()[0].phase, ExitPhase::Exiting);
    }

    #[test]
    fn count_only_duplicate_does_not_postpone_a_resting_rows_reading_time() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_rising_exit_duration(Duration::from_secs(10));
        overlays.push_rising_notice(
            "same".to_string(),
            content("same"),
            None,
            false,
            false,
            Duration::from_secs(2),
            RecallWindow::Recall,
            now,
        );
        overlays.mark_rising_presented(now);
        let id = overlays.rising_notice_views()[0].id;

        // Counted while still below the viewport: only the counter changes, so
        // the row keeps its turn and starts drifting on the original schedule.
        push_duplicate(
            &mut overlays,
            RecallWindow::CountOnly,
            now + Duration::from_secs(1),
        );
        let views = overlays.rising_notice_views();
        assert_eq!(views[0].id, id);
        assert_eq!(views[0].count, 2);
        assert_eq!(views[0].phase, ExitPhase::Visible);

        assert!(overlays.process_due_deadlines(now + Duration::from_secs(2)));
        let views = overlays.rising_notice_views();
        assert_eq!(views[0].id, id);
        assert_eq!(views[0].phase, ExitPhase::Exiting);
    }

    #[test]
    fn closed_duplicate_spawns_a_fresh_row_instead_of_counting() {
        let now = Instant::now();
        let (mut overlays, first) = drifting_overlay(now);
        push_duplicate(
            &mut overlays,
            RecallWindow::Closed,
            now + Duration::from_secs(1),
        );

        let views = overlays.rising_notice_views();
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].id, first);
        assert_eq!(views[0].phase, ExitPhase::Exiting);
        assert_eq!(views[0].count, 1);
        assert_ne!(views[1].id, first);
        assert_eq!(views[1].phase, ExitPhase::Visible);
        assert_eq!(views[1].count, 1);
    }

    #[test]
    fn persistent_tail_below_the_departure_line_only_counts_like_a_transient() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_rising_exit_duration(Duration::from_secs(10));
        overlays.push_rising_notice(
            "same".to_string(),
            content("same"),
            None,
            true,
            true,
            Duration::from_secs(5),
            RecallWindow::Recall,
            now,
        );
        overlays.mark_rising_presented(now);
        let id = overlays.rising_notice_views()[0].id;
        let motion = oxideterm_gpui_ui::RisingNoticeMotion::default();
        let resting_top = 100.0;

        // A persistent tail parked at or below the departure line — the
        // fixture's unpainted geometry reads as the same conservative case —
        // must classify like a transient. The old unconditional recall dragged
        // the off-screen backlog tail onto the departure line and restarted
        // its reading time on every duplicate.
        assert_eq!(
            overlays.rising_recall_window("same", &motion, resting_top),
            RecallWindow::CountOnly
        );
        overlays.push_rising_notice(
            "same".to_string(),
            content("same"),
            None,
            true,
            true,
            Duration::from_secs(5),
            RecallWindow::CountOnly,
            now + Duration::from_secs(1),
        );
        let views = overlays.rising_notice_views();
        assert_eq!(views[0].id, id);
        assert_eq!(views[0].count, 2);
        assert_eq!(views[0].phase, ExitPhase::Visible);
        // CountOnly must not reopen the presence: the row keeps its original
        // entry choreography and its original reading schedule.
        assert_eq!(views[0].phase_generation, 0);

        // A tail already in the dock stage (climbing or docked) is measured
        // against the dock stack's painted geometry. Unpainted dock geometry
        // (first climb frame) falls back to the recall.
        assert!(overlays.begin_rising_exit(id, now + Duration::from_secs(2)));
        assert_eq!(
            overlays.rising_recall_window("same", &motion, resting_top),
            RecallWindow::Recall
        );
        // A backlog row holding at the pile's bottom edge below the line is
        // off-screen queue territory: count only, like a resting visible tail.
        let dock = motion.dock_row_geometry(id);
        dock.top.set(resting_top + 40.0);
        dock.height.set(34.0);
        assert_eq!(
            overlays.rising_recall_window("same", &motion, resting_top),
            RecallWindow::CountOnly
        );
        // A settled pile row above the line recalls onto the departure line.
        dock.top.set(resting_top - 40.0);
        assert_eq!(
            overlays.rising_recall_window("same", &motion, resting_top),
            RecallWindow::Recall
        );
    }

    /// The capacity-eviction path must honor the same reading protection as
    /// the TTL exit path: a hovered row is under active reading, so the cap
    /// condemns the oldest painted transient that is not under the pointer.
    /// The cap degrades to a soft bound while the reader holds a row and
    /// drains once the pointer lets go.
    #[test]
    fn capacity_eviction_skips_the_hovered_row() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_rising_exit_duration(Duration::from_secs(10));
        for index in 0..3 {
            let key = format!("row{index}");
            overlays.push_rising_notice(
                key.clone(),
                content(&key),
                None,
                false,
                true,
                Duration::from_secs(60),
                RecallWindow::Closed,
                now,
            );
        }
        overlays.mark_rising_presented(now);
        let oldest = overlays.rising_notice_views()[0].id;
        assert!(overlays.set_rising_hovered(oldest, true, now));

        // A fourth visible arrival trips the cap while the pointer rests on
        // the oldest row's dwell.
        overlays.push_rising_notice(
            "row3".to_string(),
            content("row3"),
            None,
            false,
            true,
            Duration::from_secs(60),
            RecallWindow::Closed,
            now + Duration::from_secs(1),
        );

        let views = overlays.rising_notice_views();
        assert_eq!(views.len(), 4);
        // The hovered oldest row keeps dwelling; the second-oldest painted
        // row is condemned instead, keeping the visible count at the cap.
        let phases: Vec<_> = views.iter().map(|v| v.phase).collect();
        assert_eq!(
            phases,
            vec![ExitPhase::Visible, ExitPhase::Exiting, ExitPhase::Visible, ExitPhase::Visible]
        );
    }

    /// A row held behind a hovered reading stop keeps its expiry pending; if
    /// that spent instant still reached `next_deadline`, the host would re-arm
    /// a zero-delay timer on every wake and spin until the pointer left.
    #[test]
    fn gated_expired_row_does_not_rearm_a_past_deadline() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_rising_exit_duration(Duration::from_secs(10));
        for key in ["older", "hovered"] {
            overlays.push_rising_notice(
                key.to_string(),
                content(key),
                None,
                false,
                true,
                Duration::from_secs(5),
                RecallWindow::Closed,
                now,
            );
        }
        overlays.mark_rising_presented(now);
        let views = overlays.rising_notice_views();
        let hovered = views[1].id;
        assert!(overlays.set_rising_hovered(hovered, true, now));
        // The host runs this every render: it arms the combined hover hold.
        assert!(!overlays.sync_rising_holds(false, now));

        // The older row's TTL passes while the pointer rests on the row behind
        // it: the gate keeps it Visible, so nothing depart-able is waiting.
        assert!(!overlays.process_due_deadlines(now + Duration::from_secs(6)));
        assert_eq!(
            overlays.rising_notice_views()[0].phase,
            ExitPhase::Visible
        );
        assert_eq!(overlays.next_deadline(), None);

        // Releasing the pointer re-exposes the spent expiry, so the row leaves
        // on the next processing pass instead of being stranded.
        assert!(overlays.set_rising_hovered(hovered, false, now + Duration::from_secs(7)));
        assert!(overlays.sync_rising_holds(false, now + Duration::from_secs(7)));
        assert_eq!(
            overlays.next_deadline(),
            Some(now + Duration::from_secs(5))
        );
        assert!(overlays.process_due_deadlines(now + Duration::from_secs(7)));
        let phases: Vec<_> = overlays
            .rising_notice_views()
            .iter()
            .map(|v| v.phase)
            .collect();
        assert_eq!(phases, vec![ExitPhase::Exiting, ExitPhase::Visible]);
    }

    /// The visible cap is a standing invariant, not a push-time check: a row
    /// that becomes evictable later (painted, or released by the pointer) must
    /// still be trimmed, or the queue silently stays over the limit until the
    /// next arrival retries.
    #[test]
    fn capacity_cap_re_enforces_after_the_blocker_clears() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_rising_exit_duration(Duration::from_secs(10));
        for index in 0..3 {
            let key = format!("pinned{index}");
            overlays.push_rising_notice(
                key.clone(),
                content(&key),
                None,
                true,
                true,
                Duration::from_secs(60),
                RecallWindow::Closed,
                now,
            );
        }
        overlays.mark_rising_presented(now);
        // A fourth visible row that no candidate filter may evict yet: it is
        // still unpainted, and every other visible row is persistent.
        overlays.push_rising_notice(
            "transient".to_string(),
            content("transient"),
            None,
            false,
            true,
            Duration::from_secs(60),
            RecallWindow::Closed,
            now + Duration::from_secs(1),
        );
        let transient = overlays.rising_notice_views()[3].id;
        assert!(overlays.set_rising_hovered(transient, true, now + Duration::from_secs(1)));
        assert!(!overlays.sync_rising_holds(false, now + Duration::from_secs(1)));
        assert_eq!(overlays.rising_notice_views().len(), 4);
        assert_eq!(
            overlays.rising_notice_views()[3].phase,
            ExitPhase::Visible
        );

        // Painting makes it a candidate, but the pointer still protects it.
        overlays.mark_rising_presented(now + Duration::from_secs(1));
        assert_eq!(
            overlays.rising_notice_views()[3].phase,
            ExitPhase::Visible
        );

        // Releasing the pointer drains the queue back to the cap without
        // waiting for another push.
        assert!(overlays.set_rising_hovered(transient, false, now + Duration::from_secs(2)));
        assert!(overlays.sync_rising_holds(false, now + Duration::from_secs(2)));
        assert_eq!(
            overlays.rising_notice_views()[3].phase,
            ExitPhase::Exiting
        );
    }

    /// A burst of persistent notices into a hidden window must stay bounded:
    /// the close promise protects painted rows, but an unseen backlog grows
    /// without limit otherwise and floods the queue on restore.
    #[test]
    fn unseen_persistent_backlog_is_bounded() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        for index in 0..RISING_NOTICE_PENDING_PERSISTENT_LIMIT + 2 {
            let key = format!("p{index}");
            overlays.push_rising_notice(
                key.clone(),
                content(&key),
                None,
                true,
                true,
                Duration::from_secs(5),
                RecallWindow::Closed,
                now,
            );
        }
        let views = overlays.rising_notice_views();
        assert_eq!(views.len(), RISING_NOTICE_PENDING_PERSISTENT_LIMIT);
        // The oldest unseen rows went and the newest survived, in order.
        assert_eq!(views[0].title.as_str(), "p2");
        assert_eq!(
            views[views.len() - 1].title.as_str(),
            format!("p{}", RISING_NOTICE_PENDING_PERSISTENT_LIMIT + 1)
        );
    }

    /// An evicted persistent row can become the queue tail once the rows
    /// behind it are dismissed; a duplicate for it must start a fresh row
    /// instead of recalling the row that is already gliding out of the dock.
    #[test]
    fn dock_evicted_tail_spawns_a_fresh_row_instead_of_recalling() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_rising_exit_duration(Duration::from_secs(10));
        for index in 0..RISING_NOTICE_DOCK_LIMIT {
            let key = format!("k{index}");
            overlays.push_rising_notice(
                key.clone(),
                content(&key),
                None,
                true,
                true,
                Duration::from_secs(5),
                RecallWindow::Closed,
                now,
            );
        }
        overlays.mark_rising_presented(now);
        let views = overlays.rising_notice_views();
        let evicted = views[0].id;
        for view in &views {
            assert!(overlays.begin_rising_exit(view.id, now));
            overlays.mark_rising_docked(view.id);
        }
        assert!(overlays.finish_dock_rise(now));
        for view in &views[1..] {
            assert!(overlays.remove_rising_notice(view.id));
        }
        let motion = oxideterm_gpui_ui::RisingNoticeMotion::default();
        let dock = motion.dock_row_geometry(evicted);
        dock.top.set(10.0);
        dock.height.set(34.0);
        let recall = overlays.rising_recall_window("k0", &motion, 100.0);
        assert_eq!(recall, RecallWindow::Closed);
        overlays.push_rising_notice(
            "k0".to_string(),
            content("k0"),
            None,
            true,
            true,
            Duration::from_secs(5),
            recall,
            now + Duration::from_secs(1),
        );
        let views = overlays.rising_notice_views();
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].id, evicted);
        assert!(views[0].dock_evicted);
        assert_eq!(views[0].count, 1);
        assert_ne!(views[1].id, evicted);
        assert_eq!(views[1].phase, ExitPhase::Visible);
        assert_eq!(views[1].count, 1);
    }

    /// A row parked on the departure line sums `row_top + (line - row_top)`,
    /// so its measured top can round a fraction above the line; the tolerance
    /// keeps that parked row counting instead of recalling on every duplicate.
    #[test]
    fn subpixel_parked_row_at_departure_line_still_counts_only() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.push_rising_notice(
            "same".to_string(),
            content("same"),
            None,
            true,
            true,
            Duration::from_secs(5),
            RecallWindow::Recall,
            now,
        );
        overlays.mark_rising_presented(now);
        let id = overlays.rising_notice_views()[0].id;
        assert!(overlays.begin_rising_exit(id, now));
        let motion = oxideterm_gpui_ui::RisingNoticeMotion::default();
        let resting_top = 100.0;
        let dock = motion.dock_row_geometry(id);
        dock.height.set(34.0);
        dock.top.set(resting_top - 0.25);
        assert_eq!(
            overlays.rising_recall_window("same", &motion, resting_top),
            RecallWindow::CountOnly
        );
        dock.top.set(resting_top - 2.0);
        assert_eq!(
            overlays.rising_recall_window("same", &motion, resting_top),
            RecallWindow::Recall
        );
    }

    /// Hovering a persistent row still climbing to the dock pauses only that
    /// climb; its position does not depend on flow slot reflow, so it must
    /// not hold an older visible flow row past its reading time.
    #[test]
    fn hover_on_climbing_dock_row_does_not_stop_the_flow_queue() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_rising_exit_duration(Duration::from_secs(10));
        overlays.push_rising_notice(
            "flow".to_string(),
            content("flow"),
            None,
            false,
            true,
            Duration::from_secs(5),
            RecallWindow::Closed,
            now,
        );
        overlays.push_rising_notice(
            "dock".to_string(),
            content("dock"),
            None,
            true,
            true,
            Duration::from_secs(5),
            RecallWindow::Closed,
            now,
        );
        overlays.mark_rising_presented(now);
        let dock_id = overlays.rising_notice_views()[1].id;
        assert!(overlays.begin_rising_exit(dock_id, now));
        assert!(overlays.set_rising_hovered(dock_id, true, now));
        overlays.sync_rising_holds(false, now);

        assert!(overlays.process_due_deadlines(now + Duration::from_secs(6)));
        let views = overlays.rising_notice_views();
        assert_eq!(views[0].phase, ExitPhase::Exiting);
        assert_eq!(views[1].phase, ExitPhase::Exiting);
        assert!(views[1].hovered);
        assert!(!views[1].in_pile);
    }
}
