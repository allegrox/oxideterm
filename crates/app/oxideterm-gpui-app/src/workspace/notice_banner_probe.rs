use std::collections::HashMap;

use gpui::{AnyElement, Context, MouseButton, Task, Timer, div, prelude::*, px, rgb, rgba};
use oxideterm_gpui_terminal::{TerminalNotice, TerminalNoticeVariant};
use oxideterm_gpui_ui::WORKSPACE_STATUS_BAR_HEIGHT;
use oxideterm_gpui_ui::button::{ButtonTone, button};
use oxideterm_gpui_ui::checkbox;
use oxideterm_gpui_ui::text_input::TextInputView;
use oxideterm_gpui_ui::{NoticeBannerKind, notice_banner_icon};

use super::WorkspaceApp;
use super::ime::WorkspaceImeTarget;
use super::overlay::{
    NoticeAction, NoticeActionTarget, NoticeBannerMessage, NoticeBannerOptions,
    NoticeBannerProgressOptions, WorkspaceOverlayIntent,
};

const PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(2);
const PROBE_WIDTH: f32 = 520.0;
const CHIP_SIZE: f32 = 30.0;
const OXIDE_SIMULATION_STEPS: usize = 20;
const OXIDE_SIMULATION_STEP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(950);
const OXIDE_SIMULATION_DONE_HOLD: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone, Copy)]
enum OxideSimulationKind {
    Import,
    Export,
    Preview,
}

impl OxideSimulationKind {
    fn key(self) -> &'static str {
        match self {
            Self::Import => "probe:oxide:import",
            Self::Export => "probe:oxide:export",
            Self::Preview => "probe:oxide:preview",
        }
    }

    fn title_key(self) -> &'static str {
        match self {
            Self::Import => "common.probe.banner_oxide_import",
            Self::Export => "common.probe.banner_oxide_export",
            Self::Preview => "common.probe.banner_oxide_preview",
        }
    }

    fn stages(self) -> &'static [&'static str] {
        match self {
            Self::Import => &["prepare", "connections", "keys", "settings", "complete"],
            Self::Export => &["prepare", "connections", "keys", "serialize", "complete"],
            Self::Preview => &["read", "validate", "decode", "connections", "complete"],
        }
    }
}

/// Temporary debug entry that feeds the notice-banner queue with typed title
/// and description text so severity, aggregation, persistence, and width
/// behavior can be exercised without real triggers.
pub(in crate::workspace) struct NoticeBannerProbe {
    pub(in crate::workspace) title: String,
    pub(in crate::workspace) description: String,
    pub(in crate::workspace) status_text: String,
    pub(in crate::workspace) kind: NoticeBannerKind,
    pub(in crate::workspace) persistent: bool,
    pub(in crate::workspace) show_progress: bool,
    pub(in crate::workspace) show_action: bool,
    oxide_tasks: HashMap<String, Task<()>>,
}

impl Default for NoticeBannerProbe {
    fn default() -> Self {
        Self {
            title: String::new(),
            description: String::new(),
            status_text: String::new(),
            kind: NoticeBannerKind::Info,
            persistent: false,
            show_progress: false,
            show_action: false,
            oxide_tasks: HashMap::new(),
        }
    }
}

#[cfg(debug_assertions)]
impl WorkspaceApp {
    fn notice_banner_probe_input<'a>(
        &'a self,
        target: WorkspaceImeTarget,
        value: &'a str,
        placeholder: String,
        cx: &'a Context<Self>,
    ) -> oxideterm_gpui_ui::text_input::TextInputView<'a> {
        let focused = self.ime_target_selected(target);
        TextInputView {
            value,
            placeholder,
            focused,
            caret_visible: self.input_caret.visible(),
            secret: false,
            selected_all: false,
            selected_range: self.ime_selected_range_for_target(target, cx),
            marked_text: self.marked_text_for_target(target, cx),
        }
    }

    pub(in crate::workspace) fn render_notice_banner_probe(
        &self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let title_target = WorkspaceImeTarget::NoticeBannerProbeTitle;
        let description_target = WorkspaceImeTarget::NoticeBannerProbeDescription;
        let status_target = WorkspaceImeTarget::NoticeBannerProbeStatus;
        let title_input = self.text_input_with_workspace_ime(
            title_target,
            self.workspace_text_input(
                title_target,
                self.notice_banner_probe_input(
                    title_target,
                    self.notice_banner_probe.title.as_str(),
                    self.i18n.t("common.probe.banner_title").to_string(),
                    cx,
                ),
            )
            .flex_1(),
            |_, _| {},
            cx,
        );
        let description_input = self.text_input_with_workspace_ime(
            description_target,
            self.workspace_text_input(
                description_target,
                self.notice_banner_probe_input(
                    description_target,
                    self.notice_banner_probe.description.as_str(),
                    self.i18n.t("common.probe.banner_description").to_string(),
                    cx,
                ),
            )
            .flex_1(),
            |_, _| {},
            cx,
        );
        let status_input = self.text_input_with_workspace_ime(
            status_target,
            self.workspace_text_input(
                status_target,
                self.notice_banner_probe_input(
                    status_target,
                    self.notice_banner_probe.status_text.as_str(),
                    self.i18n.t("common.probe.banner_status").to_string(),
                    cx,
                ),
            )
            .flex_1(),
            |_, _| {},
            cx,
        );
        let send = button(
            tokens,
            self.i18n.t("ai.input.send_btn").to_string(),
            ButtonTone::Primary,
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                this.send_notice_banner_probe(cx);
                cx.stop_propagation();
            }),
        );
        let probe = cx.weak_entity();
        let chips = [NoticeBannerKind::Info, NoticeBannerKind::Error]
            .into_iter()
            .map(|kind| {
                let probe = probe.clone();
                let selected = self.notice_banner_probe.kind == kind;
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(CHIP_SIZE))
                    .rounded(px(tokens.radii.sm))
                    .border_1()
                    .border_color(if selected {
                        rgb(tokens.ui.text)
                    } else {
                        rgba((tokens.ui.border << 8) | 0x80)
                    })
                    .cursor_pointer()
                    .child(notice_banner_icon(tokens, kind))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        let _ = probe.update(cx, |this, cx| {
                            this.notice_banner_probe.kind = kind;
                            cx.notify();
                        });
                        cx.stop_propagation();
                    })
            });
        let persistent = checkbox(
            tokens,
            "notice-banner-probe-persistent",
            self.i18n.t("common.actions.keep_open").to_string(),
            self.notice_banner_probe.persistent,
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                this.notice_banner_probe.persistent = !this.notice_banner_probe.persistent;
                cx.notify();
                cx.stop_propagation();
            }),
        );
        let progress = checkbox(
            tokens,
            "notice-banner-probe-progress",
            self.i18n.t("common.probe.banner_progress").to_string(),
            self.notice_banner_probe.show_progress,
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                this.notice_banner_probe.show_progress = !this.notice_banner_probe.show_progress;
                cx.notify();
                cx.stop_propagation();
            }),
        );
        let action = checkbox(
            tokens,
            "notice-banner-probe-action",
            self.i18n.t("common.probe.banner_action").to_string(),
            self.notice_banner_probe.show_action,
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                this.notice_banner_probe.show_action = !this.notice_banner_probe.show_action;
                cx.notify();
                cx.stop_propagation();
            }),
        );
        div()
            .absolute()
            .bottom(px(WORKSPACE_STATUS_BAR_HEIGHT + tokens.spacing.three))
            .left(px(tokens.spacing.three))
            .w(px(PROBE_WIDTH))
            .flex()
            .flex_col()
            .gap(px(tokens.spacing.one))
            .p(px(tokens.spacing.two))
            .rounded(px(tokens.radii.md))
            .border_1()
            .border_color(rgb(tokens.ui.border))
            .bg(rgba((tokens.ui.bg_elevated << 8) | 0xf2))
            .shadow_lg()
            .child(title_input)
            .child(description_input)
            .child(status_input)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(tokens.spacing.two))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(tokens.spacing.one))
                            .children(chips),
                    )
                    .child(persistent)
                    .child(progress)
                    .child(action)
                    .child(send),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(tokens.spacing.two))
                    .children(
                        [
                            (
                                OxideSimulationKind::Import,
                                "common.probe.banner_oxide_import",
                            ),
                            (
                                OxideSimulationKind::Export,
                                "common.probe.banner_oxide_export",
                            ),
                            (
                                OxideSimulationKind::Preview,
                                "common.probe.banner_oxide_preview",
                            ),
                        ]
                        .into_iter()
                        .map(|(kind, key)| {
                            button(tokens, self.i18n.t(key).to_string(), ButtonTone::Secondary)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &gpui::MouseDownEvent, _, cx| {
                                        this.start_notice_banner_oxide_simulation(kind, cx);
                                        cx.stop_propagation();
                                    }),
                                )
                        }),
                    ),
            )
            .into_any_element()
    }

    fn start_notice_banner_oxide_simulation(
        &mut self,
        kind: OxideSimulationKind,
        cx: &mut Context<Self>,
    ) {
        let key = kind.key().to_string();
        let stages = kind.stages();
        let spawn_key = key.clone();
        let task = cx.spawn(async move |weak, cx| {
            for step in 0..=OXIDE_SIMULATION_STEPS {
                if step > 0 {
                    Timer::after(OXIDE_SIMULATION_STEP_INTERVAL).await;
                }
                let progress = (step * 5) as f32;
                let stage_index = if step == OXIDE_SIMULATION_STEPS {
                    4
                } else {
                    (step / 5).min(3)
                };
                let stage = stages[stage_index];
                let applied = weak
                    .update(cx, |this, cx| {
                        if !this
                            .notice_banner_probe
                            .oxide_tasks
                            .contains_key(&spawn_key)
                        {
                            return false;
                        }
                        let notice = TerminalNotice {
                            title: this.i18n.t(kind.title_key()).to_string(),
                            description: Some(stage.to_string()),
                            status_text: Some(format!("{progress:.0}%")),
                            progress: Some(progress),
                            variant: TerminalNoticeVariant::Default,
                        };
                        this.apply_workspace_overlay_intent(
                            WorkspaceOverlayIntent::NoticeBannerProgress {
                                key: spawn_key.clone(),
                                notice,
                                ttl: std::time::Duration::ZERO,
                                options: NoticeBannerProgressOptions {
                                    persistent: true,
                                    ..Default::default()
                                },
                            },
                            cx,
                        );
                        true
                    })
                    .unwrap_or(false);
                if !applied {
                    return;
                }
            }
            Timer::after(OXIDE_SIMULATION_DONE_HOLD).await;
            let _ = weak.update(cx, |this, cx| {
                if this
                    .notice_banner_probe
                    .oxide_tasks
                    .remove(&spawn_key)
                    .is_some()
                {
                    this.apply_workspace_overlay_intent(
                        WorkspaceOverlayIntent::DismissNoticeBanner {
                            key: spawn_key.clone(),
                        },
                        cx,
                    );
                }
            });
        });
        self.notice_banner_probe.oxide_tasks.insert(key, task);
    }

    pub(in crate::workspace) fn send_notice_banner_probe(&mut self, cx: &mut Context<Self>) {
        let title = self.notice_banner_probe.title.trim().to_string();
        if title.is_empty() {
            return;
        }
        let description = self.notice_banner_probe.description.trim().to_string();
        let status_text = self.notice_banner_probe.status_text.trim().to_string();
        let action = self.notice_banner_probe.show_action.then(|| NoticeAction {
            target: NoticeActionTarget::Probe,
            label: self.i18n.t("common.actions.retry").to_string(),
            workspace: cx.weak_entity(),
        });
        let variant = match self.notice_banner_probe.kind {
            NoticeBannerKind::Info => TerminalNoticeVariant::Default,
            NoticeBannerKind::Error => TerminalNoticeVariant::Error,
        };
        // The probe keeps its drafts so repeated sends can be compared.
        if self.notice_banner_probe.show_progress {
            let key = format!("probe:progress:{title}");
            self.apply_workspace_overlay_intent(
                WorkspaceOverlayIntent::NoticeBannerProgress {
                    key,
                    notice: TerminalNotice {
                        title,
                        description: (!description.is_empty()).then_some(description),
                        status_text: (!status_text.is_empty()).then_some(status_text),
                        progress: Some(60.0),
                        variant,
                    },
                    ttl: PROBE_TTL,
                    options: NoticeBannerProgressOptions {
                        action,
                        foreground: None,
                        persistent: self.notice_banner_probe.persistent,
                    },
                },
                cx,
            );
            return;
        }
        self.apply_workspace_overlay_intent(
            WorkspaceOverlayIntent::NoticeBanner {
                notice: NoticeBannerMessage {
                    title,
                    description: (!description.is_empty()).then_some(description),
                    status_text: (!status_text.is_empty()).then_some(status_text),
                    variant,
                },
                ttl: PROBE_TTL,
                options: NoticeBannerOptions {
                    action,
                    persistent: self.notice_banner_probe.persistent,
                    flash: true,
                    ..Default::default()
                },
            },
            cx,
        );
    }
}
