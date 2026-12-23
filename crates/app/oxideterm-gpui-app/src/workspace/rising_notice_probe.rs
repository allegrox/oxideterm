use gpui::{AnyElement, Context, MouseButton, div, prelude::*, px, rgb, rgba};
use oxideterm_gpui_ui::WORKSPACE_STATUS_BAR_HEIGHT;
use oxideterm_gpui_ui::button::{ButtonTone, button};
use oxideterm_gpui_ui::checkbox;
use oxideterm_gpui_ui::text_input::TextInputView;
use oxideterm_gpui_ui::{RisingNoticeKind, rising_notice_icon};

use super::WorkspaceApp;
use super::ime::WorkspaceImeTarget;
use super::overlay::WorkspaceOverlayIntent;

const PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(2);
const PROBE_WIDTH: f32 = 520.0;
const CHIP_SIZE: f32 = 30.0;

/// Temporary debug entry that feeds the rising-notice queue with typed title
/// and description text so severity, aggregation, persistence, and width
/// behavior can be exercised without real triggers.
pub(in crate::workspace) struct RisingNoticeProbe {
    pub(in crate::workspace) title: String,
    pub(in crate::workspace) description: String,
    pub(in crate::workspace) kind: RisingNoticeKind,
    pub(in crate::workspace) persistent: bool,
}

impl Default for RisingNoticeProbe {
    fn default() -> Self {
        Self {
            title: String::new(),
            description: String::new(),
            kind: RisingNoticeKind::Info,
            persistent: false,
        }
    }
}

#[cfg(debug_assertions)]
impl WorkspaceApp {
    fn rising_notice_probe_input<'a>(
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

    pub(in crate::workspace) fn render_rising_notice_probe(
        &self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let title_target = WorkspaceImeTarget::RisingNoticeProbeTitle;
        let description_target = WorkspaceImeTarget::RisingNoticeProbeDescription;
        let title_input = self.text_input_with_workspace_ime(
            title_target,
            self.workspace_text_input(
                title_target,
                self.rising_notice_probe_input(
                    title_target,
                    self.rising_notice_probe.title.as_str(),
                    self.i18n.t("common.probe.rising_title").to_string(),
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
                self.rising_notice_probe_input(
                    description_target,
                    self.rising_notice_probe.description.as_str(),
                    self.i18n.t("common.probe.rising_description").to_string(),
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
                this.send_rising_notice_probe(cx);
                cx.stop_propagation();
            }),
        );
        let probe = cx.weak_entity();
        let chips = [RisingNoticeKind::Info, RisingNoticeKind::Error]
            .into_iter()
            .map(|kind| {
                let probe = probe.clone();
                let selected = self.rising_notice_probe.kind == kind;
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
                    .child(rising_notice_icon(tokens, kind))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        let _ = probe.update(cx, |this, cx| {
                            this.rising_notice_probe.kind = kind;
                            cx.notify();
                        });
                        cx.stop_propagation();
                    })
            });
        let persistent = checkbox(
            tokens,
            "rising-notice-probe-persistent",
            self.i18n.t("common.actions.keep_open").to_string(),
            self.rising_notice_probe.persistent,
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                this.rising_notice_probe.persistent = !this.rising_notice_probe.persistent;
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
            .child(
                div()
                    .flex()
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
                    .child(send),
            )
            .into_any_element()
    }

    pub(in crate::workspace) fn send_rising_notice_probe(&mut self, cx: &mut Context<Self>) {
        let title = self.rising_notice_probe.title.trim().to_string();
        if title.is_empty() {
            return;
        }
        let description = self.rising_notice_probe.description.trim().to_string();
        // The probe keeps its drafts so repeated sends can be compared.
        self.apply_workspace_overlay_intent(
            WorkspaceOverlayIntent::RisingNotice {
                title,
                description: (!description.is_empty()).then_some(description),
                kind: self.rising_notice_probe.kind,
                ttl: PROBE_TTL,
                foreground: None,
                persistent: self.rising_notice_probe.persistent,
                flash: true,
            },
            cx,
        );
    }
}
