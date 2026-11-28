//! Assistant: the Showrunner conversation with approval cards. Model calls run in the
//! background; core events refresh the list as tools run.

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, FocusableExt as _, Icon, Sizable as _, StyledExt as _,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::*;
use studio_core::{Studio, agents::showrunner::ChatItem};

pub struct AssistantPanel {
    studio: Arc<Studio>,
    pub(crate) project_id: Option<i64>,
    /// The episode picked on ③, so "scene 3, shot 2" resolves there.
    pub(crate) episode_id: Option<i64>,
    pub(crate) items: Vec<ChatItem>,
    input: Entity<InputState>,
    pub(crate) busy: bool,
    _subscription: Subscription,
}

impl AssistantPanel {
    pub fn new(studio: Arc<Studio>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("assistant.placeholder")));
        let subscription =
            cx.subscribe_in(&input, window, |this, _, e: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = e {
                    this.send(window, cx);
                }
            });
        Self {
            studio,
            project_id: None,
            episode_id: None,
            items: vec![],
            input,
            busy: false,
            _subscription: subscription,
        }
    }

    pub fn reload(&mut self, project_id: Option<i64>, episode_id: Option<i64>) {
        self.project_id = project_id;
        self.episode_id = episode_id;
        self.items = project_id
            .and_then(|p| self.studio.conversation(p).ok())
            .unwrap_or_default();
    }

    /// Runs `work` off the UI thread (it may call the model several times), then refreshes.
    fn background(
        &mut self,
        work: impl FnOnce(&Studio) -> anyhow::Result<()> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        let studio = self.studio.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move { work(&studio) }).await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                if let Err(e) = result {
                    window.push_notification(format!("{e:#}"), cx);
                }
                this.reload(this.project_id, this.episode_id);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pid) = self.project_id else { return };
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() || self.busy {
            return;
        }
        self.input.update(cx, |s, cx| s.set_value("", window, cx));
        // Shown at once; the stored copy replaces it on reload.
        self.items.push(ChatItem::User(text.clone()));
        let episode = self.episode_id;
        self.background(move |s| s.showrunner_send(pid, episode, &text), window, cx);
    }

    fn resolve(
        &mut self,
        pending_id: i64,
        allow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.background(move |s| s.resolve_action(pending_id, allow), window, cx);
    }
}

/// What a tool call did, in words (the log under each answer).
fn tool_label(name: &str) -> String {
    match name {
        "run_writer_step" => t!("tool.plan_generate").into(),
        "get_shot" | "list_shots" | "patch_shot" | "plan_generate" | "commit_plan" | "undo"
        | "delete_shot" | "get_episode" | "update_script" | "confirm_step" | "list_assets"
        | "get_run" | "lock_shot" | "select_version" | "list_reviews" | "resolve_review" => {
            t!(format!("tool.{name}")).into()
        }
        other => other.to_string(),
    }
}

impl Render for AssistantPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let mut list = v_flex().gap_2();
        if self.items.is_empty() {
            list = list.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(t!("assistant.empty")),
            );
        }
        for (i, item) in self.items.iter().enumerate() {
            list = list.child(match item {
                ChatItem::User(t) => h_flex().justify_end().child(
                    div()
                        .max_w(rems(18.))
                        .px_3()
                        .py_2()
                        .rounded(theme.radius)
                        .bg(theme.secondary)
                        .text_sm()
                        .child(t.clone()),
                ),
                ChatItem::Assistant(t) => h_flex().child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px_3()
                        .py_2()
                        .rounded(theme.radius)
                        .bg(theme.secondary.opacity(0.5))
                        .text_sm()
                        .child(t.clone()),
                ),
                ChatItem::Tool { name, ok, note } => h_flex()
                    .gap_1()
                    .items_start()
                    .text_xs()
                    .text_color(if *ok { muted } else { theme.danger })
                    .child(if *ok { "✓" } else { "✗" })
                    .child(div().flex_1().min_w_0().child(format!(
                        "{}{}",
                        tool_label(name),
                        if *ok {
                            String::new()
                        } else {
                            format!("：{note}")
                        }
                    ))),
                ChatItem::Approval {
                    pending_id,
                    summary,
                    status,
                } => {
                    let pid = *pending_id;
                    let card = v_flex()
                        .w_full()
                        .gap_2()
                        .p_3()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.warning)
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .child(t!("assistant.approval")),
                        )
                        .child(div().text_sm().child(summary.clone()));
                    h_flex().child(match status.as_str() {
                        "pending" => card.child(
                            h_flex()
                                .gap_2()
                                .justify_end()
                                .child(
                                    Button::new(("deny", i))
                                        .small()
                                        .outline()
                                        .label(t!("assistant.deny"))
                                        .disabled(self.busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.resolve(pid, false, window, cx)
                                        })),
                                )
                                .child(
                                    Button::new(("allow", i))
                                        .small()
                                        .primary()
                                        .label(t!("assistant.allow"))
                                        .disabled(self.busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.resolve(pid, true, window, cx)
                                        })),
                                ),
                        ),
                        "allowed" => card.child(
                            div()
                                .text_xs()
                                .text_color(theme.success)
                                .child(t!("assistant.allowed")),
                        ),
                        _ => card.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("assistant.denied")),
                        ),
                    })
                }
            });
        }
        if self.busy {
            list = list.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(t!("assistant.working")),
            );
        }
        v_flex()
            .w(px(380.))
            .h_full()
            .flex_none()
            .border_l_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .p_3()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(IconName::Bot))
                            .child(div().font_semibold().child(t!("shell.assistant"))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("assistant.hint")),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_3()
                    .py_3()
                    .overflow_y_scrollbar()
                    .child(list),
            )
            .child(
                h_flex()
                    .p_3()
                    .gap_2()
                    .child(
                        div().flex_1().child(
                            Input::new(&self.input)
                                .focus_ring(false)
                                .id("assistant-input"),
                        ),
                    )
                    .child(
                        Button::new("assistant-send")
                            .small()
                            .primary()
                            .label(t!("assistant.send"))
                            .disabled(self.busy || self.project_id.is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                    ),
            )
    }
}
