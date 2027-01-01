//! Window transients share one deadline, including the exit animation after dismissal.
use gpui::{
    AnchoredPositionMode, Animation, AnimationExt, AnyElement, App, Context, Corner, MouseButton,
    Task, Window, anchored, deferred, prelude::*, px,
};
use oxideterm_gpui_ui::{
    motion::{ExitPhase, ExitPresence},
    notice_banner::{NoticeBannerKind, PERSISTENT_NOTICE_LIMIT},
    toast::{ToastVariant, ToastView, toast_close},
    toaster::toaster,
    tooltip::tooltip_surface,
};
use oxideterm_theme::ThemeTokens;
use std::{cell::Cell, collections::HashMap, rc::Rc, time::Duration};
use web_time::Instant;
const TOAST_LIMIT: usize = oxideterm_notification_center::DEFAULT_NOTIFICATION_CAPACITY;
const VISIBLE_TOASTS: usize = 6;

/// Display-only delivery. Action callbacks stay on the owning entity.
#[derive(Clone)]
pub struct ToastInbox<N> {
    pending: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<N>>>,
    wake: oxideterm_workspace::delivery::ActiveDeliveryWake,
    prepare: fn(N) -> N,
    important: fn(&N) -> bool,
    same: fn(&N, &N) -> bool,
}

impl<N> ToastInbox<N> {
    pub fn new(
        wake: oxideterm_workspace::delivery::ActiveDeliveryWake,
        prepare: fn(N) -> N,
        important: fn(&N) -> bool,
        same: fn(&N, &N) -> bool,
    ) -> Self {
        Self {
            pending: Default::default(),
            wake,
            prepare,
            important,
            same,
        }
    }

    pub fn send(&self, notice: N) -> Result<(), std::sync::mpsc::SendError<N>> {
        let notice = (self.prepare)(notice);
        let mut queue = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if self.wake.is_stopped() {
            return Err(std::sync::mpsc::SendError(notice));
        }
        if queue.back().is_some_and(|last| (self.same)(last, &notice)) {
            return Ok(());
        }
        if queue.len() >= TOAST_LIMIT {
            if let Some(i) = queue.iter().position(|item| !(self.important)(item)) {
                queue.remove(i);
            } else if (self.important)(&notice) {
                queue.pop_front();
            } else {
                return Err(std::sync::mpsc::SendError(notice));
            }
        }
        queue.push_back(notice);
        drop(queue);
        self.wake.mark();
        Ok(())
    }

    pub fn drain(&self, mut receive: impl FnMut(N)) -> bool {
        let start = Instant::now();
        let mut processed = 0;
        while oxideterm_workspace::delivery::NOTIFICATION_DELIVERY_BUDGET
            .allows_next(processed, start.elapsed())
        {
            let next = self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            let Some(notice) = next else {
                return false;
            };
            receive(notice);
            processed += 1;
        }
        !self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }
}

pub const TOOLTIP_DELAY: Duration = Duration::from_millis(300);
pub const TOOLTIP_EXIT_DURATION: Duration = Duration::from_millis(90);
pub const TOOLTIP_REENTRY_WINDOW: Duration = Duration::from_millis(250);
pub const TOOLTIP_ENTER_OFFSET_Y: f32 = 3.0;
pub const TOOLTIP_SWITCH_ROW_TOLERANCE: f32 = 12.0;
pub const TOOLTIP_SWITCH_MAX_DISTANCE: f32 = 96.0;
/// Persistent notices stay until closed, so the stack caps them at three and
/// evicts the oldest persistent notice when a fourth arrives.
pub const NOTICE_BANNER_PERSISTENT_LIMIT: usize = PERSISTENT_NOTICE_LIMIT;
#[derive(Clone, Debug)]
pub struct OverlayToast<N, A> {
    id: u64,
    pub notice: N,
    important: bool,
    pub action: Option<A>,
    expires_at: Instant,
    remove_at: Option<Instant>,
    presence: ExitPresence,
}
#[derive(Clone, Debug)]
struct NoticeBannerEntry<A> {
    id: u64,
    key: String,
    content: NoticeBannerContent,
    action: Option<A>,
    count: u32,
    foreground: Option<u32>,
    persistent: bool,
    flash: bool,
    ttl: Duration,
    expires_at: Option<Instant>,
    remove_at: Option<Instant>,
    presence: ExitPresence,
    presented: bool,
    generation: u64,
    hovered: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct NoticeBannerContent {
    pub title: String,
    pub description: Option<String>,
    pub status_text: Option<String>,
    pub progress: Option<f32>,
    pub kind: NoticeBannerKind,
}
pub struct NoticeBannerViewData<A> {
    pub id: u64,
    pub phase: ExitPhase,
    pub count: u32,
    pub generation: u64,
    pub title: String,
    pub description: Option<String>,
    pub status_text: Option<String>,
    pub progress: Option<f32>,
    pub kind: NoticeBannerKind,
    pub foreground: Option<u32>,
    pub hovered: bool,
    pub persistent: bool,
    pub flash: bool,
    pub action: Option<A>,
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
pub struct TransientOverlays<N, A> {
    pub control_exit_duration: Duration,
    /// Notice banners drift for much longer than control surfaces; keep their
    /// removal deadline separate so the queue is not cut mid-flight. Zero
    /// until the host configures it: an exit before that removes instantly
    /// instead of cutting a longer animation short.
    notice_banner_exit_duration: Duration,
    next_toast_id: u64,
    toast_deadline: Option<Instant>,
    pub standard_toasts: Vec<OverlayToast<N, A>>,
    plugin_progress_toasts: HashMap<String, OverlayToast<N, A>>,
    notice_banners: Vec<NoticeBannerEntry<A>>,
    pub tooltip: Option<WorkspaceTooltip>,
    tooltip_pending: Option<WorkspaceTooltipPending>,
    tooltip_generation: u64,
    tooltip_warm_until: Option<Instant>,
    suppressed_tooltip_id: Option<String>,
}
impl<N, A> TransientOverlays<N, A> {
    pub fn new(control_exit_duration: Duration) -> Self {
        Self {
            control_exit_duration,
            notice_banner_exit_duration: Duration::ZERO,
            next_toast_id: 1,
            toast_deadline: None,
            standard_toasts: Vec::new(),
            plugin_progress_toasts: HashMap::new(),
            notice_banners: Vec::new(),
            tooltip: None,
            tooltip_pending: None,
            tooltip_generation: 0,
            tooltip_warm_until: None,
            suppressed_tooltip_id: None,
        }
    }
    pub fn set_notice_banner_exit_duration(&mut self, duration: Duration) {
        self.notice_banner_exit_duration = duration;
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
        self.push_prioritized(notice, ttl, action, now, false);
    }

    pub fn push_prioritized(
        &mut self,
        notice: N,
        ttl: Duration,
        action: Option<A>,
        now: Instant,
        important: bool,
    ) {
        let important = important || action.is_some();
        if self.standard_toasts.len() >= TOAST_LIMIT {
            let candidate = self
                .standard_toasts
                .iter()
                .position(|t| !t.important)
                .or_else(|| {
                    important
                        .then(|| self.standard_toasts.iter().position(|t| t.action.is_none()))
                        .flatten()
                });
            if let Some(index) = candidate {
                self.standard_toasts.remove(index);
            } else if action.is_none() {
                return;
            } else {
                self.standard_toasts.remove(0);
            }
        }
        self.toast_deadline = min_deadline(self.toast_deadline, Some(now + ttl));
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.wrapping_add(1).max(1);
        self.standard_toasts.push(OverlayToast {
            id,
            notice,
            important,
            action,
            expires_at: now + ttl,
            remove_at: None,
            presence: ExitPresence::visible(),
        });
    }

    /// Push a notice into the top-center stack. Consecutive identical visible
    /// notices aggregate their counter; a new row otherwise appends to the
    /// bottom. Persistent rows never expire and are capped at
    /// `NOTICE_BANNER_PERSISTENT_LIMIT`.
    pub fn push_notice_banner(
        &mut self,
        key: String,
        content: NoticeBannerContent,
        foreground: Option<u32>,
        action: Option<A>,
        persistent: bool,
        flash: bool,
        ttl: Duration,
        now: Instant,
    ) {
        if let Some(entry) = self.notice_banners.last_mut()
            && entry.key == key
            && entry.content == content
            && entry.foreground == foreground
            && entry.persistent == persistent
            && entry.presence.phase() == ExitPhase::Visible
        {
            entry.count = entry.count.saturating_add(1);
            entry.generation = entry.generation.wrapping_add(1);
            // A duplicate that arrives before the first paint must not cause
            // the initial appearance to flash; only presented rows replay it.
            entry.flash = flash && entry.presented;
            if !persistent {
                entry.ttl = ttl;
                // Only a presented row owns a running dwell clock; renewing an
                // unpresented one would arm expiry before its first paint.
                if !entry.hovered && entry.presented {
                    entry.expires_at = Some(now + ttl);
                }
            }
            return;
        }
        let id = self.alloc_id();
        self.notice_banners.push(NoticeBannerEntry {
            id,
            key,
            content,
            action,
            count: 1,
            foreground,
            persistent,
            flash,
            ttl,
            // The dwell clock starts at the first painted frame, so an
            // unpresented row must never carry an armed expiry.
            expires_at: None,
            remove_at: None,
            presence: ExitPresence::visible(),
            presented: false,
            generation: 0,
            hovered: false,
        });
        self.enforce_persistent_limit(now);
    }

    /// Update an existing visible notice banner by key, keeping its id and
    /// aggregation count intact for continuous progress rendering. If the
    /// previous notice was closed or evicted, a fresh entry is created. The
    /// persistence type is fixed at creation: `persistent` only applies to the
    /// fresh entry and never converts an existing row.
    pub fn upsert_notice_banner(
        &mut self,
        key: String,
        content: NoticeBannerContent,
        foreground: Option<u32>,
        action: Option<A>,
        persistent: bool,
        ttl: Duration,
        now: Instant,
    ) -> u64 {
        if let Some(index) = self
            .notice_banners
            .iter()
            .rposition(|entry| entry.key == key && entry.presence.phase() == ExitPhase::Visible)
        {
            let entry = &mut self.notice_banners[index];
            entry.content = content;
            entry.action = action;
            entry.foreground = foreground;
            entry.ttl = ttl;
            entry.flash = false;
            entry.remove_at = None;
            entry.expires_at =
                (!entry.persistent && !entry.hovered && entry.presented).then(|| now + ttl);
            return entry.id;
        }
        // A closing ghost for the same key must not block a fresh progress
        // notice; replace it instead of leaving a stale row behind.
        self.notice_banners
            .retain(|entry| !(entry.key == key && entry.presence.phase() == ExitPhase::Exiting));
        let id = self.alloc_id();
        self.notice_banners.push(NoticeBannerEntry {
            id,
            key,
            content,
            action,
            count: 1,
            foreground,
            persistent,
            flash: false,
            ttl,
            // The dwell clock starts at the first painted frame, so an
            // unpresented row must never carry an armed expiry.
            expires_at: None,
            remove_at: None,
            presence: ExitPresence::visible(),
            presented: false,
            generation: 0,
            hovered: false,
        });
        self.enforce_persistent_limit(now);
        id
    }

    /// Begin exiting the visible notice banner registered under `key`.
    pub fn begin_notice_banner_exit_by_key(&mut self, key: &str, now: Instant) -> bool {
        let Some(id) = self
            .notice_banners
            .iter()
            .rev()
            .find(|entry| entry.key == key && entry.presence.phase() == ExitPhase::Visible)
            .map(|entry| entry.id)
        else {
            return false;
        };
        self.begin_notice_banner_exit(id, now)
    }

    fn enforce_persistent_limit(&mut self, now: Instant) {
        while self
            .notice_banners
            .iter()
            .filter(|entry| entry.persistent && entry.presence.phase() == ExitPhase::Visible)
            .count()
            > NOTICE_BANNER_PERSISTENT_LIMIT
        {
            let Some(oldest) = self
                .notice_banners
                .iter()
                .find(|entry| entry.persistent && entry.presence.phase() == ExitPhase::Visible)
                .map(|entry| entry.id)
            else {
                break;
            };
            if !self.begin_notice_banner_exit(oldest, now) {
                break;
            }
        }
    }

    pub fn upsert_plugin_progress(&mut self, key: String, notice: N, ttl: Duration, now: Instant) {
        let expires_at = now + ttl;
        self.toast_deadline = min_deadline(self.toast_deadline, Some(expires_at));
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
        if self.plugin_progress_toasts.len() >= TOAST_LIMIT
            && let Some(old) = self
                .plugin_progress_toasts
                .iter()
                .min_by_key(|(_, t)| t.id)
                .map(|(k, _)| k.clone())
        {
            self.plugin_progress_toasts.remove(&old);
        }
        self.plugin_progress_toasts.insert(
            key,
            OverlayToast {
                id,
                notice,
                action: None,
                important: false,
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
        if self.suppressed_tooltip_id.as_deref() == Some(id.as_str()) {
            return false;
        }
        // Entering another trigger lifts any previous trigger's press suppression.
        self.suppressed_tooltip_id = None;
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
        if self.suppressed_tooltip_id.as_deref() == Some(id) {
            self.suppressed_tooltip_id = None;
        }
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

    /// Immediately dismisses any active or pending tooltip (without exit animation)
    /// and prevents the given trigger from re-queuing until the pointer leaves it.
    pub fn suppress_tooltip(&mut self, id: String) -> bool {
        self.suppressed_tooltip_id = Some(id);
        self.tooltip_warm_until = None;
        let visible = self.tooltip.take().is_some();
        let pending = self.tooltip_pending.take().is_some();
        let changed = visible || pending;
        if changed {
            self.tooltip_generation = self.tooltip_generation.wrapping_add(1);
        }
        changed
    }

    /// Suppresses whichever tooltip is currently visible or queued, typically on pointer press.
    pub fn suppress_active_tooltip(&mut self) -> bool {
        let active_id = self
            .tooltip
            .as_ref()
            .map(|tooltip| tooltip.id.clone())
            .or_else(|| {
                self.tooltip_pending
                    .as_ref()
                    .map(|pending| pending.id.clone())
            });
        if let Some(id) = active_id {
            self.suppress_tooltip(id)
        } else {
            self.tooltip_warm_until = None;
            false
        }
    }

    pub fn clear_all_tooltips(&mut self) -> bool {
        self.tooltip_warm_until = None;
        self.suppressed_tooltip_id = None;
        let visible = self.tooltip.take().is_some();
        let pending = self.tooltip_pending.take().is_some();
        let changed = visible || pending;
        if changed {
            self.tooltip_generation = self.tooltip_generation.wrapping_add(1);
        }
        changed
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.wrapping_add(1).max(1);
        id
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
        self.recompute_toast_deadline();
        true
    }

    pub fn notice_banner_views(&self) -> Vec<NoticeBannerViewData<A>>
    where
        A: Clone,
    {
        self.notice_banners
            .iter()
            .map(|entry| {
                let NoticeBannerContent {
                    title,
                    description,
                    status_text,
                    progress,
                    kind,
                } = &entry.content;
                NoticeBannerViewData {
                    id: entry.id,
                    phase: entry.presence.phase(),
                    count: entry.count,
                    generation: entry.generation,
                    title: oxideterm_gpui_ui::mask_if_privacy_text(title),
                    description: description
                        .as_deref()
                        .map(oxideterm_gpui_ui::mask_if_privacy_text),
                    status_text: status_text
                        .as_deref()
                        .map(oxideterm_gpui_ui::mask_if_privacy_text),
                    progress: *progress,
                    kind: *kind,
                    foreground: entry.foreground,
                    hovered: entry.hovered,
                    persistent: entry.persistent,
                    flash: entry.presented
                        && entry.count > 1
                        && entry.presence.phase() == ExitPhase::Visible
                        && entry.flash,
                    action: entry.action.clone(),
                }
            })
            .collect()
    }

    /// ElMessage pauses a transient notice's close timer while hovered and
    /// restarts the full duration when the pointer leaves.
    pub fn set_notice_banner_hovered(&mut self, id: u64, hovered: bool, now: Instant) -> bool {
        let Some(entry) = self.notice_banners.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        // Persistent rows never expire and always show their close affordance;
        // row hover has no effect on them and should not trigger a redraw.
        if entry.persistent || entry.hovered == hovered {
            return false;
        }
        entry.hovered = hovered;
        if !entry.persistent && entry.presence.phase() == ExitPhase::Visible {
            if hovered {
                entry.expires_at = None;
            } else if entry.presented {
                entry.expires_at = Some(now + entry.ttl);
            }
        }
        true
    }

    pub fn begin_notice_banner_exit(&mut self, id: u64, now: Instant) -> bool {
        let Some(index) = self.notice_banners.iter().position(|entry| entry.id == id) else {
            return false;
        };
        if self.notice_banners[index].presence.begin_exit().is_none() {
            return false;
        }
        self.notice_banners[index].hovered = false;
        if self.notice_banner_exit_duration.is_zero() {
            self.notice_banners.remove(index);
        } else {
            self.notice_banners[index].remove_at = Some(now + self.notice_banner_exit_duration);
        }
        true
    }

    /// Whether a banner with this id is currently visible. Cheaper than
    /// building full [`Self::notice_banner_views`] for a single id check.
    pub fn notice_banner_visible(&self, id: u64) -> bool {
        self.notice_banners
            .iter()
            .any(|entry| entry.id == id && entry.presence.phase() == ExitPhase::Visible)
    }

    /// Start each transient's dwell clock on the first painted frame. A
    /// persistent row never auto-expires, so its expiry stays unset. Exiting
    /// ghosts never dwell, so they stay unpresented.
    pub fn mark_notice_banner_presented(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for entry in &mut self.notice_banners {
            if entry.presented || entry.presence.phase() != ExitPhase::Visible {
                continue;
            }
            entry.presented = true;
            if !entry.persistent && !entry.hovered {
                entry.expires_at = Some(now + entry.ttl);
            }
            changed = true;
        }
        changed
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
        self.recompute_toast_deadline();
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
        if self.toast_deadline.is_some_and(|at| at <= now) {
            let mut next = None;
            let duration = self.control_exit_duration;
            let mut keep = |toast: &mut OverlayToast<N, A>| {
                if toast.remove_at.is_none()
                    && toast.expires_at <= now
                    && toast.presence.begin_exit().is_some()
                {
                    changed = true;
                    toast.remove_at = Some(now + duration);
                }
                let deadline = toast.remove_at.unwrap_or(toast.expires_at);
                if deadline <= now {
                    changed = true;
                    return false;
                }
                next = min_deadline(next, Some(deadline));
                true
            };
            self.standard_toasts.retain_mut(&mut keep);
            self.plugin_progress_toasts.retain(|_, toast| keep(toast));
            self.toast_deadline = next;
        }

        let banner_expired = self
            .notice_banners
            .iter()
            .filter(|entry| {
                entry.presence.phase() == ExitPhase::Visible
                    && entry.expires_at.is_some_and(|deadline| deadline <= now)
            })
            .map(|entry| entry.id)
            .collect::<Vec<_>>();
        for id in banner_expired {
            changed |= self.begin_notice_banner_exit(id, now);
        }
        let banner_count = self.notice_banners.len();
        self.notice_banners
            .retain(|entry| !entry.remove_at.is_some_and(|deadline| deadline <= now));
        changed |= self.notice_banners.len() != banner_count;
        changed
    }

    fn recompute_toast_deadline(&mut self) {
        self.toast_deadline = self
            .standard_toasts
            .iter()
            .chain(self.plugin_progress_toasts.values())
            .map(|t| t.remove_at.unwrap_or(t.expires_at))
            .min();
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let mut next = self.tooltip_pending.as_ref().map(|pending| pending.show_at);
        next = min_deadline(
            next,
            self.tooltip.as_ref().and_then(|tooltip| tooltip.remove_at),
        );
        for entry in &self.notice_banners {
            next = min_deadline(
                next,
                if entry.presence.phase() == ExitPhase::Visible {
                    entry.expires_at
                } else {
                    entry.remove_at
                },
            );
        }
        min_deadline(next, self.toast_deadline)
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
        let mut visible: Vec<_> = self
            .standard_toasts
            .iter()
            .rev()
            .filter(|t| t.important)
            .map(|t| (t, None))
            .chain(
                self.plugin_progress_toasts
                    .iter()
                    .map(|(k, t)| (t, Some(k))),
            )
            .chain(
                self.standard_toasts
                    .iter()
                    .rev()
                    .filter(|t| !t.important)
                    .map(|t| (t, None)),
            )
            .take(VISIBLE_TOASTS)
            .collect();
        visible.sort_unstable_by_key(|(t, _)| t.id);
        toaster(tokens, visible.into_iter().map(|(t, key)| render(t, key)))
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

    fn content(title: &str) -> NoticeBannerContent {
        NoticeBannerContent {
            title: title.into(),
            description: None,
            status_text: None,
            progress: None,
            kind: NoticeBannerKind::Info,
        }
    }

    fn push(
        overlays: &mut TransientOverlays<(), ()>,
        key: &str,
        persistent: bool,
        ttl: Duration,
        now: Instant,
    ) {
        overlays.push_notice_banner(
            key.to_string(),
            content(key),
            None,
            None,
            persistent,
            true,
            ttl,
            now,
        );
    }

    #[test]
    fn notice_banner_carries_status_progress_and_action() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), u32>::new(Duration::ZERO);
        let content = NoticeBannerContent {
            title: "Sync".into(),
            description: Some("Uploading archive".into()),
            status_text: Some("Uploading".into()),
            progress: Some(42.0),
            kind: NoticeBannerKind::Error,
        };
        overlays.push_notice_banner(
            "sync".into(),
            content,
            Some(0x123456),
            Some(7),
            false,
            true,
            Duration::from_secs(2),
            now,
        );
        let views = overlays.notice_banner_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].status_text.as_deref(), Some("Uploading"));
        assert_eq!(views[0].progress, Some(42.0));
        assert_eq!(views[0].action, Some(7));
        assert_eq!(views[0].foreground, Some(0x123456));
    }

    #[test]
    fn upsert_notice_banner_keeps_id_and_ignores_counting() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        let first = content("Import");
        let id = overlays.upsert_notice_banner(
            "oxide:import".into(),
            first,
            None,
            None,
            true,
            Duration::from_secs(4),
            now,
        );
        let mut next = content("Import");
        next.status_text = Some("50%".into());
        next.progress = Some(50.0);
        let updated = overlays.upsert_notice_banner(
            "oxide:import".into(),
            next,
            None,
            None,
            true,
            Duration::from_secs(4),
            now,
        );
        assert_eq!(updated, id);
        let views = overlays.notice_banner_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id, id);
        assert_eq!(views[0].count, 1);
        assert!(!views[0].flash);
        assert!(views[0].persistent);
        assert_eq!(views[0].progress, Some(50.0));
        assert_eq!(views[0].status_text.as_deref(), Some("50%"));
    }

    #[test]
    fn upsert_notice_banner_rebuilds_after_close_or_eviction() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        let id = overlays.upsert_notice_banner(
            "oxide:import".into(),
            content("Import"),
            None,
            None,
            true,
            Duration::from_secs(4),
            now,
        );
        assert!(overlays.begin_notice_banner_exit_by_key("oxide:import", now));
        let rebuilt = overlays.upsert_notice_banner(
            "oxide:import".into(),
            content("Import"),
            None,
            None,
            true,
            Duration::from_secs(4),
            now,
        );
        assert_ne!(rebuilt, id);
        let views = overlays.notice_banner_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id, rebuilt);
        assert_eq!(views[0].count, 1);

        for key in ["one", "two", "three"] {
            overlays.upsert_notice_banner(
                key.into(),
                content(key),
                None,
                None,
                true,
                Duration::from_secs(4),
                now,
            );
        }
        // The progress entry is now the oldest persistent row and gets evicted.
        let rebuilt_again = overlays.upsert_notice_banner(
            "oxide:import".into(),
            content("Import"),
            None,
            None,
            true,
            Duration::from_secs(4),
            now,
        );
        assert_ne!(rebuilt_again, rebuilt);
        let views = overlays.notice_banner_views();
        assert_eq!(
            views
                .iter()
                .filter(|view| view.id == rebuilt_again && view.phase == ExitPhase::Visible)
                .count(),
            1
        );
        assert!(
            views
                .iter()
                .all(|view| !(view.id == rebuilt && view.phase == ExitPhase::Visible))
        );
    }

    #[test]
    fn upsert_notice_banner_preserves_hover_pause_and_keeps_persistence_type() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_notice_banner_exit_duration(Duration::from_millis(400));
        let id = overlays.upsert_notice_banner(
            "progress".into(),
            content("Import"),
            None,
            None,
            false,
            Duration::from_secs(2),
            now,
        );
        overlays.mark_notice_banner_presented(now);
        assert!(overlays.set_notice_banner_hovered(id, true, now + Duration::from_secs(1)));
        let mut next = content("Import");
        next.status_text = Some("50%".into());
        assert_eq!(
            overlays.upsert_notice_banner(
                "progress".into(),
                next,
                None,
                None,
                false,
                Duration::from_secs(2),
                now + Duration::from_secs(1),
            ),
            id
        );
        assert!(!overlays.process_due_deadlines(now + Duration::from_secs(30)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Visible);
        assert!(overlays.set_notice_banner_hovered(id, false, now + Duration::from_secs(30)));
        assert!(overlays.process_due_deadlines(now + Duration::from_secs(32)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Exiting);

        // The persistence type is fixed at creation: upserting a full
        // persistent stack with `persistent = true` must neither convert the
        // transient row nor evict the oldest pinned row.
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        for key in ["p1", "p2", "p3"] {
            overlays.push_notice_banner(
                key.into(),
                content(key),
                None,
                None,
                true,
                false,
                Duration::ZERO,
                now,
            );
        }
        let progress_id = overlays.upsert_notice_banner(
            "progress".into(),
            content("Progress"),
            None,
            None,
            false,
            Duration::from_secs(2),
            now,
        );
        assert_eq!(
            overlays.upsert_notice_banner(
                "progress".into(),
                content("Progress"),
                None,
                None,
                true,
                Duration::ZERO,
                now,
            ),
            progress_id
        );
        let views = overlays.notice_banner_views();
        let visible: Vec<&NoticeBannerViewData<()>> = views
            .iter()
            .filter(|view| view.phase == ExitPhase::Visible)
            .collect();
        assert_eq!(visible.len(), 4);
        assert_eq!(visible[3].title, "Progress");
        assert!(!visible[3].persistent);
        assert_eq!(visible[0].title, "p1");
    }

    #[test]
    fn notice_banner_views_mask_endpoints_in_privacy_mode() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.push_notice_banner(
            "privacy".into(),
            NoticeBannerContent {
                title: "Connected to user@example.com:22".into(),
                description: Some("Host db.internal:5432".into()),
                status_text: Some("nodes: 10.0.0.5".into()),
                progress: None,
                kind: NoticeBannerKind::Info,
            },
            None,
            None,
            false,
            false,
            Duration::from_secs(2),
            now,
        );
        let previous = oxideterm_gpui_ui::privacy_mode_enabled();
        oxideterm_gpui_ui::set_privacy_mode(true);
        let masked = overlays.notice_banner_views();
        oxideterm_gpui_ui::set_privacy_mode(previous);
        let masked = &masked[0];
        assert!(!masked.title.contains("example.com"));
        assert!(!masked.title.contains("user@"));
        assert!(
            !masked
                .description
                .as_deref()
                .unwrap_or_default()
                .contains("db.internal")
        );
        assert!(
            !masked
                .status_text
                .as_deref()
                .unwrap_or_default()
                .contains("10.0.0.5")
        );
        let visible = overlays.notice_banner_views();
        assert_eq!(visible[0].title, "Connected to user@example.com:22");
        assert_eq!(
            visible[0].description.as_deref(),
            Some("Host db.internal:5432")
        );
        assert_eq!(visible[0].status_text.as_deref(), Some("nodes: 10.0.0.5"));
    }

    #[test]
    fn same_key_with_different_content_starts_a_new_notice() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        push(&mut overlays, "same", false, Duration::from_secs(2), now);
        let mut changed = content("same");
        changed.status_text = Some("50%".into());
        changed.progress = Some(50.0);
        overlays.push_notice_banner(
            "same".into(),
            changed,
            None,
            None,
            false,
            true,
            Duration::from_secs(2),
            now,
        );
        let views = overlays.notice_banner_views();
        assert_eq!(views.len(), 2);
        assert!(views.iter().all(|view| view.count == 1));
        assert_eq!(views[1].status_text.as_deref(), Some("50%"));
        assert_eq!(views[1].progress, Some(50.0));
    }

    #[test]
    fn transient_notice_exits_after_ttl_and_grace() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_notice_banner_exit_duration(Duration::from_millis(400));
        push(&mut overlays, "saved", false, Duration::from_secs(2), now);
        overlays.mark_notice_banner_presented(now);
        let id = overlays.notice_banner_views()[0].id;
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Visible);
        assert!(overlays.process_due_deadlines(now + Duration::from_secs(2)));
        let views = overlays.notice_banner_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id, id);
        assert_eq!(views[0].phase, ExitPhase::Exiting);
        assert!(!overlays.process_due_deadlines(now + Duration::from_millis(2300)));
        assert!(overlays.process_due_deadlines(now + Duration::from_millis(2400)));
        assert!(overlays.notice_banner_views().is_empty());
    }

    #[test]
    fn unpresented_transient_notice_does_not_expire_before_first_paint() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_notice_banner_exit_duration(Duration::from_millis(400));
        push(&mut overlays, "saved", false, Duration::from_secs(2), now);
        // A blocked UI thread must not expire a notice that was never painted.
        assert!(!overlays.process_due_deadlines(now + Duration::from_secs(60)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Visible);
        assert!(overlays.mark_notice_banner_presented(now + Duration::from_secs(60)));
        assert!(overlays.process_due_deadlines(now + Duration::from_secs(62)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Exiting);

        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_notice_banner_exit_duration(Duration::from_millis(400));
        overlays.upsert_notice_banner(
            "progress".into(),
            content("Import"),
            None,
            None,
            false,
            Duration::from_secs(2),
            now,
        );
        assert!(!overlays.process_due_deadlines(now + Duration::from_secs(60)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Visible);
        assert!(overlays.mark_notice_banner_presented(now + Duration::from_secs(60)));
        assert!(overlays.process_due_deadlines(now + Duration::from_secs(62)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Exiting);
    }

    #[test]
    fn hovered_before_first_paint_pauses_dwell_clock() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_notice_banner_exit_duration(Duration::from_millis(400));
        push(&mut overlays, "saved", false, Duration::from_secs(2), now);
        let id = overlays.notice_banner_views()[0].id;
        assert!(overlays.set_notice_banner_hovered(id, true, now));
        assert!(overlays.mark_notice_banner_presented(now));
        assert!(!overlays.process_due_deadlines(now + Duration::from_secs(60)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Visible);
        assert!(overlays.set_notice_banner_hovered(id, false, now + Duration::from_secs(60)));
        assert!(overlays.process_due_deadlines(now + Duration::from_secs(62)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Exiting);
    }

    #[test]
    fn persistent_notice_never_expires_and_close_begins_exit() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_notice_banner_exit_duration(Duration::from_millis(400));
        push(&mut overlays, "keep", true, Duration::from_secs(2), now);
        overlays.mark_notice_banner_presented(now);
        let id = overlays.notice_banner_views()[0].id;
        assert!(!overlays.process_due_deadlines(now + Duration::from_secs(60)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Visible);
        assert!(overlays.begin_notice_banner_exit(id, now + Duration::from_secs(60)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Exiting);
        assert!(overlays.process_due_deadlines(now + Duration::from_millis(60_400)));
        assert!(overlays.notice_banner_views().is_empty());
    }

    #[test]
    fn fourth_persistent_notice_evicts_the_oldest() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_notice_banner_exit_duration(Duration::from_millis(400));
        for index in 0..4 {
            push(
                &mut overlays,
                &format!("p{index}"),
                true,
                Duration::from_secs(2),
                now,
            );
        }
        overlays.mark_notice_banner_presented(now);
        let views = overlays.notice_banner_views();
        assert_eq!(views.len(), 4);
        let active: Vec<String> = views
            .iter()
            .filter(|view| view.phase == ExitPhase::Visible)
            .map(|view| view.title.clone())
            .collect();
        assert_eq!(active, vec!["p1", "p2", "p3"]);
        assert_eq!(views[0].phase, ExitPhase::Exiting);
        assert!(overlays.process_due_deadlines(now + Duration::from_millis(400)));
        let remaining: Vec<_> = overlays
            .notice_banner_views()
            .into_iter()
            .map(|view| view.title)
            .collect();
        assert_eq!(remaining, vec!["p1", "p2", "p3"]);
    }

    #[test]
    fn hovering_pauses_transient_expiry_until_pointer_leaves() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_notice_banner_exit_duration(Duration::from_millis(400));
        push(&mut overlays, "hover", false, Duration::from_secs(2), now);
        overlays.mark_notice_banner_presented(now);
        let id = overlays.notice_banner_views()[0].id;
        assert!(overlays.set_notice_banner_hovered(id, true, now + Duration::from_secs(1)));
        assert!(!overlays.process_due_deadlines(now + Duration::from_secs(30)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Visible);
        assert!(overlays.set_notice_banner_hovered(id, false, now + Duration::from_secs(30)));
        assert!(!overlays.process_due_deadlines(now + Duration::from_secs(31)));
        assert!(overlays.process_due_deadlines(now + Duration::from_secs(32)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Exiting);
    }

    #[test]
    fn transient_notices_have_no_total_visible_cap() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        for index in 0..5 {
            push(
                &mut overlays,
                &format!("t{index}"),
                false,
                Duration::from_secs(2),
                now,
            );
        }
        overlays.mark_notice_banner_presented(now);
        let views = overlays.notice_banner_views();
        assert_eq!(views.len(), 5);
        assert!(views.iter().all(|view| view.phase == ExitPhase::Visible));
    }

    #[test]
    fn duplicate_visible_notice_aggregates_and_restarts_ttl() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        overlays.set_notice_banner_exit_duration(Duration::from_millis(400));
        push(&mut overlays, "same", false, Duration::from_secs(2), now);
        overlays.mark_notice_banner_presented(now);
        let id = overlays.notice_banner_views()[0].id;
        assert!(!overlays.notice_banner_views()[0].flash);
        push(
            &mut overlays,
            "same",
            false,
            Duration::from_secs(2),
            now + Duration::from_secs(1),
        );
        let views = overlays.notice_banner_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id, id);
        assert_eq!(views[0].count, 2);
        assert!(views[0].flash);
        assert_eq!(views[0].phase, ExitPhase::Visible);
        assert!(!overlays.process_due_deadlines(now + Duration::from_secs(2)));
        assert!(overlays.process_due_deadlines(now + Duration::from_secs(3)));
        assert_eq!(overlays.notice_banner_views()[0].phase, ExitPhase::Exiting);
    }

    #[test]
    fn duplicate_before_first_paint_does_not_flash_on_initial_presentation() {
        let now = Instant::now();
        let mut overlays = TransientOverlays::<(), ()>::new(Duration::ZERO);
        push(&mut overlays, "same", false, Duration::from_secs(2), now);
        push(&mut overlays, "same", false, Duration::from_secs(2), now);
        assert_eq!(overlays.notice_banner_views()[0].count, 2);
        overlays.mark_notice_banner_presented(now);
        let views = overlays.notice_banner_views();
        assert_eq!(views[0].count, 2);
        assert!(!views[0].flash);
        push(
            &mut overlays,
            "same",
            false,
            Duration::from_secs(2),
            now + Duration::from_millis(50),
        );
        assert!(overlays.notice_banner_views()[0].flash);
    }

    #[test]
    fn burst_expiry_preserves_actions_and_only_removes_due_toasts() {
        let inbox = ToastInbox::new(
            Default::default(),
            |id: usize| id,
            |id| *id == 0,
            |a, b| a == b,
        );
        for id in 0..=TOAST_LIMIT {
            inbox.send(id).unwrap();
            inbox.send(id).unwrap();
        }
        let mut delivered = Vec::new();
        while inbox.drain(|id| delivered.push(id)) {}
        assert_eq!(
            delivered,
            std::iter::once(0)
                .chain(2..=TOAST_LIMIT)
                .collect::<Vec<_>>()
        );

        let now = Instant::now();
        for exit in [Duration::ZERO, Duration::from_millis(80)] {
            let mut overlays = TransientOverlays::new(exit);
            overlays.push_notice("install", Duration::from_secs(5), Some("plugin"), now);
            for _ in 0..TOAST_LIMIT + 10 {
                overlays.push_notice("update", Duration::from_secs(1), None, now);
            }
            assert_eq!(overlays.action(1), Some(&"plugin"));
            let due = now + Duration::from_secs(1);
            overlays.process_due_deadlines(due);
            if !exit.is_zero() {
                assert_eq!(overlays.next_deadline(), Some(due + exit));
                overlays.process_due_deadlines(due + exit);
            }
            assert_eq!(
                overlays
                    .standard_toasts
                    .iter()
                    .map(|t| t.notice)
                    .collect::<Vec<_>>(),
                ["install"]
            );
            assert_eq!(overlays.next_deadline(), Some(now + Duration::from_secs(5)));
        }
    }

    #[test]
    fn suppressed_tooltip_dismisses_immediately_and_stays_hidden_until_leave() {
        let mut overlays: TransientOverlays<(), ()> =
            TransientOverlays::new(Duration::from_millis(120));
        let t0 = Instant::now();

        assert!(overlays.queue_tooltip("copy-btn".into(), "Copy".into(), 10.0, 20.0, t0,));
        let t_shown = t0 + TOOLTIP_DELAY + Duration::from_millis(1);
        assert!(overlays.process_due_deadlines(t_shown));
        assert_eq!(
            overlays.tooltip.as_ref().map(|t| t.id.as_str()),
            Some("copy-btn")
        );

        // Pressing the trigger removes the tooltip immediately (no exit fade)
        // and blocks re-queueing while the pointer remains inside the trigger.
        assert!(overlays.suppress_active_tooltip());
        assert!(overlays.tooltip.is_none());
        assert!(!overlays.queue_tooltip(
            "copy-btn".into(),
            "Copy".into(),
            11.0,
            20.0,
            t_shown + Duration::from_millis(10),
        ));
        assert!(overlays.tooltip.is_none());
        assert!(overlays.next_deadline().is_none());

        // Leaving the trigger lifts suppression so a future hover queues normally.
        overlays.clear_tooltip("copy-btn", t_shown + Duration::from_millis(20));
        assert!(overlays.queue_tooltip(
            "copy-btn".into(),
            "Copy".into(),
            10.0,
            20.0,
            t_shown + Duration::from_millis(30),
        ));
        assert!(overlays.next_deadline().is_some());

        // Suppressing one trigger still allows hovering a different trigger immediately.
        assert!(overlays.suppress_tooltip("copy-btn".into()));
        assert!(overlays.queue_tooltip(
            "paste-btn".into(),
            "Paste".into(),
            40.0,
            20.0,
            t_shown + Duration::from_millis(40),
        ));
        assert!(overlays.next_deadline().is_some());
    }
}
