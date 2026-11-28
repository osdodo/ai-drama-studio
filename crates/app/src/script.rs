//! ① Script: one sub-step at a time, with revise and confirm.

use std::{borrow::Cow, collections::HashSet, sync::Arc};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    WindowExt as _,
    alert::Alert,
    button::{Button, ButtonGroup, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputState, Textarea, TextareaState},
    scroll::ScrollableElement as _,
    spinner::Spinner,
    tag::Tag,
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::shell::RunButton;
use crate::ui;
use studio_core::{
    Studio,
    agents::writer::{Creative, SeriesDesign, creative_md, design_md},
    engine::Scope,
    revisions::Actor,
    story::{STAGES, Scene, ScriptView, StageState, stage_name},
};

/// Drops a leading "第 N 集" (episode N) the model often repeats inside the title.
fn strip_episode_prefix(title: &str) -> &str {
    let t = title.trim_start();
    let Some(rest) = t.strip_prefix('第') else {
        return t;
    };
    let rest = rest.trim_start_matches(|c: char| {
        c.is_ascii_digit() || c.is_whitespace() || "零一二三四五六七八九十百".contains(c)
    });
    match rest.strip_prefix('集') {
        Some(r) => r.trim_start_matches(|c: char| c.is_whitespace() || "：:·-—".contains(c)),
        None => t,
    }
}

/// Plans `scope` and commits it at once: on the GUI the estimate sits on the button, so a
/// click is the confirmation.
// shortcut: no auto-approve spending limit dialog yet; text generation is priced at 0 until models.toml (M3).
pub fn run(studio: &Studio, project_id: i64, scope: Scope) -> anyhow::Result<()> {
    let plan = studio.plan(project_id, scope, "gui")?;
    if plan.items.is_empty() {
        anyhow::bail!("{}", plan.label);
    }
    studio.commit_plan(plan.id, "gui")?;
    Ok(())
}

pub struct ScriptPage {
    studio: Arc<Studio>,
    project_id: i64,
    pub(crate) view: Option<ScriptView>,
    /// Picked sub-step; `None` follows the current one.
    picked: Option<usize>,
    /// Episodes folded away in the episode/scene views.
    collapsed: HashSet<i64>,
    error: Option<SharedString>,
    run: Entity<RunButton>,
}

impl ScriptPage {
    pub fn new(studio: Arc<Studio>, project_id: i64, run: Entity<RunButton>) -> Self {
        let mut this = Self {
            studio,
            project_id,
            view: None,
            picked: None,
            collapsed: HashSet::new(),
            error: None,
            run,
        };
        this.reload();
        this
    }

    pub fn reload(&mut self) {
        match self.studio.script_view(self.project_id) {
            Ok(v) => {
                self.view = Some(v);
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}").into()),
        }
    }

    fn stage(&self) -> usize {
        let current = self.view.as_ref().map_or(0, |v| v.current.min(3));
        self.picked.unwrap_or(current)
    }

    fn report(&mut self, result: anyhow::Result<()>, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = result {
            window.push_notification(format!("{e:#}"), cx);
        }
        self.reload();
        cx.notify();
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = STAGES[self.stage()];
        let result = self
            .studio
            .confirm_step(self.project_id, key)
            .and_then(|next| {
                self.picked = None;
                // Confirming moves on and starts the next step right away.
                if next < STAGES.len() {
                    run(&self.studio, self.project_id, Scope::default())?;
                }
                Ok(())
            });
        self.report(result, window, cx);
    }

    fn open_rewrite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stage = self.stage();
        let episode_ids: Vec<i64> = match (&self.view, stage) {
            (Some(v), 2 | 3) => v.episodes.iter().map(|(e, _)| e.id).collect(),
            _ => vec![],
        };
        let note = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(4)
                .placeholder(t!("script.rewrite_placeholder"))
        });
        note.read(cx).focus_handle(cx).focus(window, cx);
        let weak = cx.entity().downgrade();
        let name = stage_name(STAGES[stage]);
        window.open_dialog(cx, move |dialog, _, cx| {
            let note = note.clone();
            let weak = weak.clone();
            let episode_ids = episode_ids.clone();
            dialog
                .title(t!("script.rewrite_title", name = name))
                .w(px(480.))
                .child(ui::textarea(Textarea::new(&note), cx))
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().trigger(|b| b.label(t!("common.cancel"))))
                        .child(
                            DialogAction::new().child(
                                Button::new("rewrite-ok")
                                    .primary()
                                    .label(t!("shell.regenerate")),
                            ),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let text = note.read(cx).value().trim().to_string();
                    if text.is_empty() {
                        window.push_notification(t!("script.need_note"), cx);
                        return false;
                    }
                    let scope = Scope {
                        note: Some(text),
                        episode_ids: episode_ids.clone(),
                        ..Default::default()
                    };
                    weak.update(cx, |this, cx| {
                        let result = run(&this.studio, this.project_id, scope);
                        this.report(result, window, cx);
                    })
                    .is_ok()
                })
        });
    }

    fn open_edit_script(
        &mut self,
        episode_id: i64,
        script: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(18)
                .default_value(script)
        });
        let weak = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let text = text.clone();
            let weak = weak.clone();
            dialog
                .title(t!("script.edit_script"))
                .w(px(720.))
                .child(ui::textarea(Textarea::new(&text), cx))
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().trigger(|b| b.label(t!("common.cancel"))))
                        .child(
                            DialogAction::new().child(
                                Button::new("script-save")
                                    .primary()
                                    .label(t!("common.save")),
                            ),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let value = text.read(cx).value().to_string();
                    weak.update(cx, |this, cx| {
                        let result = this
                            .studio
                            .update_script(episode_id, &value, Actor::User)
                            .map(drop);
                        let ok = result.is_ok();
                        this.report(result, window, cx);
                        ok
                    })
                    .unwrap_or(false)
                })
        });
    }

    /// Edit the concept in place: a form over the fields; saving makes a new version to confirm.
    fn open_edit_creative(&mut self, c: Creative, window: &mut Window, cx: &mut Context<Self>) {
        let mut field =
            |value: String| cx.new(|cx| InputState::new(window, cx).default_value(value));
        let fields = [
            (t!("creative.title"), field(c.title.clone())),
            (t!("creative.genre"), field(c.genre.clone())),
            (t!("creative.hook"), field(c.hook.clone())),
            (t!("creative.tone"), field(c.tone.clone())),
            (
                t!("creative.selling_points"),
                field(c.selling_points.join("、")),
            ),
            (
                t!("creative.episode_count"),
                field(c.episode_count.to_string()),
            ),
        ];
        let logline = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(4)
                .default_value(c.logline.clone())
        });
        let (project_id, weak) = (self.project_id, cx.entity().downgrade());
        window.open_dialog(cx, move |dialog, _, cx| {
            let muted = cx.theme().muted_foreground;
            let row = |label: Cow<'static, str>, el: AnyElement| {
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        div()
                            .w(rems(6.))
                            .pt_1()
                            .text_sm()
                            .text_color(muted)
                            .child(label),
                    )
                    .child(div().flex_1().child(el))
            };
            let mut body = v_flex().gap_2();
            for (i, (label, input)) in fields.iter().enumerate() {
                body = body.child(row(
                    label.clone(),
                    Input::new(input)
                        .id(("creative-field", i))
                        .into_any_element(),
                ));
                if i == 0 {
                    body = body.child(row(
                        t!("creative.logline"),
                        ui::textarea(Textarea::new(&logline), cx).into_any_element(),
                    ));
                }
            }
            let (fields, logline, weak) = (fields.clone(), logline.clone(), weak.clone());
            dialog
                .title(t!("script.edit_creative"))
                .w(px(640.))
                .child(body)
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().trigger(|b| b.label(t!("common.cancel"))))
                        .child(
                            DialogAction::new().child(
                                Button::new("creative-save")
                                    .primary()
                                    .label(t!("common.save")),
                            ),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let v: Vec<String> = fields
                        .iter()
                        .map(|(_, f)| f.read(cx).value().trim().to_string())
                        .collect();
                    let logline = logline.read(cx).value().trim().to_string();
                    let result = v[5]
                        .parse::<u32>()
                        .map_err(|_| anyhow::anyhow!(t!("script.episode_count_number")))
                        .and_then(|episode_count| {
                            let c = Creative {
                                title: v[0].clone(),
                                logline,
                                genre: v[1].clone(),
                                hook: v[2].clone(),
                                tone: v[3].clone(),
                                selling_points: v[4]
                                    .split(['、', ',', '，'])
                                    .map(|p| p.trim().to_string())
                                    .filter(|p| !p.is_empty())
                                    .collect(),
                                episode_count,
                            };
                            weak.update(cx, |this, _| this.studio.edit_creative(project_id, &c))?
                        })
                        .map(drop);
                    let ok = result.is_ok();
                    weak.update(cx, |this, cx| this.report(result, window, cx))
                        .ok();
                    ok
                })
        });
    }

    fn render_stages(&self, view: &ScriptView, cx: &mut Context<Self>) -> impl IntoElement {
        let picked = self.stage();
        ButtonGroup::new("stages")
            .outline()
            .small()
            .children(STAGES.iter().enumerate().map(|(i, key)| {
                let name = stage_name(key);
                let mark = match view.states[i] {
                    StageState::Done => "✓",
                    StageState::Review | StageState::Running | StageState::Todo => "●",
                    StageState::Locked => "○",
                };
                Button::new(("stage", i))
                    .label(format!("{mark} {name}"))
                    .selected(i == picked)
                    .disabled(view.states[i] == StageState::Locked)
            }))
            .on_click(cx.listener(|this, clicked: &Vec<usize>, _, cx| {
                if let Some(&i) = clicked.first() {
                    this.picked = Some(i);
                    cx.notify();
                }
            }))
    }

    fn render_scene(s: &Scene, cx: &App) -> Stateful<Div> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let (tod, tod_color) = match s.time_of_day.as_deref() {
            Some("night") => (t!("tod.night"), theme.blue),
            Some("dawn") => (t!("tod.dawn"), theme.cyan),
            Some("dusk") => (t!("tod.dusk"), theme.warning),
            _ => (t!("tod.day"), theme.yellow),
        };
        let inside = if s.interior.as_deref() == Some("exterior") {
            t!("script.exterior")
        } else {
            t!("script.interior")
        };
        h_flex()
            .id(("scene", s.id as u64))
            .items_start()
            .gap_3()
            .px_3()
            .py_2()
            .rounded(theme.radius)
            .hover(|d| d.bg(theme.secondary.opacity(0.5)))
            .child(
                div()
                    .flex_none()
                    .w(rems(2.5))
                    .pt(px(2.))
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(muted)
                    .child(format!("S{:02}", s.number)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(s.location.clone().unwrap_or_default()),
                            )
                            .child(ui::status_tag(muted, inside))
                            .child(ui::status_tag(tod_color, tod))
                            .when(s.locked, |el| {
                                el.child(Icon::new(IconName::Lock).size_3p5().text_color(muted))
                            }),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(s.summary.clone().unwrap_or_default()),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .max_w(rems(16.))
                    .flex_wrap()
                    .justify_end()
                    .gap_1()
                    .children(
                        s.cast
                            .iter()
                            .map(|c| Tag::secondary().xsmall().rounded_full().child(c.clone())),
                    ),
            )
    }

    fn render_body(&self, view: &ScriptView, cx: &mut Context<Self>) -> AnyElement {
        let stage = self.stage();
        let muted = cx.theme().muted_foreground;
        let note = |text: &str| div().text_sm().text_color(muted).child(text.to_string());
        match view.states[stage] {
            StageState::Running => {
                return h_flex()
                    .gap_2()
                    .child(Spinner::new())
                    .child(note(&t!(
                        "script.generating",
                        name = stage_name(STAGES[stage])
                    )))
                    .into_any_element();
            }
            StageState::Locked => return note(&t!("script.locked")).into_any_element(),
            _ => {}
        }
        let md = match stage {
            0 => view
                .creative
                .as_ref()
                .and_then(|s| serde_json::from_value::<Creative>(s.output.clone()).ok())
                .map(|c| creative_md(&c)),
            1 => view
                .design
                .as_ref()
                .and_then(|s| serde_json::from_value::<SeriesDesign>(s.output.clone()).ok())
                .map(|d| design_md(&d)),
            _ => None,
        };
        if stage < 2 {
            let creative = view
                .creative
                .as_ref()
                .filter(|_| stage == 0)
                .and_then(|s| serde_json::from_value::<Creative>(s.output.clone()).ok());
            return match md {
                Some(md) => v_flex()
                    .gap_2()
                    .children(creative.map(|c| {
                        h_flex().justify_end().child(
                            Button::new("edit-creative")
                                .small()
                                .ghost()
                                .label(t!("common.edit"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_edit_creative(c.clone(), window, cx)
                                })),
                        )
                    }))
                    .child(TextView::markdown(("stage-md", stage), md))
                    .into_any_element(),
                None => note(&t!("script.empty")).into_any_element(),
            };
        }
        v_flex()
            .gap_6()
            .children(view.episodes.iter().map(|(e, scenes)| {
                let title =
                    strip_episode_prefix(e.title.as_deref().unwrap_or_default()).to_string();
                let collapsed = self.collapsed.contains(&e.id);
                let stats = (!scenes.is_empty()).then(|| {
                    let night = scenes
                        .iter()
                        .filter(|s| s.time_of_day.as_deref() == Some("night"))
                        .count();
                    let cast: HashSet<&String> = scenes.iter().flat_map(|s| &s.cast).collect();
                    let mut text: String = t!("script.scene_count", n = scenes.len()).into();
                    if night > 0 {
                        text += &t!("script.night_scenes", n = night);
                    }
                    text + &t!("script.cast_count", n = cast.len())
                });
                let body: AnyElement = if stage == 2 {
                    match &e.script {
                        Some(s) => {
                            TextView::markdown(("script", e.id as u64), s.replace('\n', "  \n"))
                                .into_any_element()
                        }
                        None => note(&t!("production.not_generated")).into_any_element(),
                    }
                } else if scenes.is_empty() {
                    note(&t!("script.not_split")).into_any_element()
                } else {
                    v_flex()
                        .gap_0p5()
                        .children(scenes.iter().map(|s| Self::render_scene(s, cx)))
                        .into_any_element()
                };
                let edit = (stage == 2)
                    .then(|| e.script.clone())
                    .flatten()
                    .map(|script| {
                        let id = e.id;
                        Button::new(("edit-script", id as u64))
                            .small()
                            .ghost()
                            .label(t!("common.edit"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_edit_script(id, script.clone(), window, cx)
                            }))
                    });
                let id = e.id;
                let muted = cx.theme().muted_foreground;
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .pb_2()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(
                                h_flex()
                                    .id(("episode", id as u64))
                                    .gap_2()
                                    .cursor_pointer()
                                    .child(
                                        Icon::new(if collapsed {
                                            IconName::ChevronRight
                                        } else {
                                            IconName::ChevronDown
                                        })
                                        .size_4()
                                        .text_color(muted),
                                    )
                                    .child(
                                        Tag::secondary()
                                            .xsmall()
                                            .child(t!("production.episode", n = e.number)),
                                    )
                                    .child(div().font_semibold().child(title))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.collapsed.remove(&id) {
                                            this.collapsed.insert(id);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                h_flex()
                                    .gap_3()
                                    .children(
                                        stats.map(|t| div().text_xs().text_color(muted).child(t)),
                                    )
                                    .children(edit),
                            ),
                    )
                    .when(!collapsed, |el| el.child(body))
            }))
            .into_any_element()
    }
}

impl Render for ScriptPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(view) = self.view.clone() else {
            return div()
                .p_6()
                .children(self.error.clone().map(|e| Alert::error("script-error", e)))
                .into_any_element();
        };
        let stage = self.stage();
        let review = view.states[stage] == StageState::Review;
        let has_content = matches!(view.states[stage], StageState::Review | StageState::Done);
        v_flex()
            .size_full()
            .p_6()
            .gap_4()
            .overflow_y_scrollbar()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_3()
                            .child(div().text_lg().font_semibold().child(t!("script.title")))
                            .child(self.render_stages(&view, cx)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .when(has_content, |el| {
                                el.child(
                                    Button::new("rewrite")
                                        .small()
                                        .label(t!("script.rewrite"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_rewrite(window, cx)
                                        })),
                                )
                            })
                            .when(review, |el| {
                                el.child(
                                    Button::new("confirm")
                                        .small()
                                        .outline()
                                        .label(t!("script.confirm"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm(window, cx)
                                        })),
                                )
                            })
                            .child(self.run.clone()),
                    ),
            )
            .when_some(self.error.clone(), |el, e| {
                el.child(Alert::error("script-error", e))
            })
            .child(
                div()
                    .p_4()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(self.render_body(&view, cx)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::strip_episode_prefix as strip;

    #[test]
    fn strips_repeated_episode_prefix() {
        assert_eq!(strip("第1集 0.1米的版权费"), "0.1米的版权费");
        assert_eq!(strip("第 2 集：打假赛"), "打假赛");
        assert_eq!(strip("第三集 版权费计算器"), "版权费计算器");
        assert_eq!(strip("第一印象"), "第一印象");
    }
}
