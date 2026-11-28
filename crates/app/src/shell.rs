//! The window: home (projects), a project workbench, and settings. One view owns which is shown.

use std::{borrow::Cow, sync::Arc};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, FocusableExt as _, Icon, Selectable as _, Sizable as _,
    StyledExt as _, TitleBar, WindowExt as _,
    alert::Alert,
    button::{Button, ButtonGroup, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    popover::Popover,
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::ui;
use studio_core::{
    Studio,
    engine::{QueueView, Scope},
    formats,
    model::{Account, NewProject, Project},
};

use crate::assistant::AssistantPanel;
use crate::production::{AssetsPage, FinalPage, StoryboardPage};
use crate::script::{self, ScriptPage};
use crate::settings::{AccountsChanged, SettingsView};

/// The run button, shown at the right of each drama page's header so the title bar stays clean.
pub(crate) struct RunButton {
    shell: WeakEntity<Shell>,
    label: SharedString,
    ready: bool,
}

impl Render for RunButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("run")
            .primary()
            .small()
            .icon(IconName::Play)
            .label(self.label.clone())
            .disabled(!self.ready)
            .on_click(cx.listener(|this, _, window, cx| {
                // Deferred: running refreshes this button, which is being updated right now.
                let shell = this.shell.clone();
                window.defer(cx, move |window, cx| {
                    shell.update(cx, |s, cx| s.run(window, cx)).ok();
                });
            }))
    }
}

enum Page {
    Home,
    Project { project: Box<Project>, step: usize },
}

pub struct Shell {
    studio: Arc<Studio>,
    page: Page,
    projects: Vec<Project>,
    accounts: Vec<Account>,
    settings: Entity<SettingsView>,
    /// Index into `ASPECTS` picked in the new-project dialog.
    new_aspect: usize,
    /// Novel picked in the new-project dialog: file name and text.
    new_novel: Option<(String, String)>,
    /// Jobs queued or running per project, for the home cards.
    busy: std::collections::HashMap<i64, usize>,
    /// The open project's name being edited in the title bar.
    renaming: Option<(Entity<InputState>, Subscription)>,
    /// Pages of the open drama project: ① Script ② Characters & locations ③ Storyboard.
    pub(crate) script: Option<Entity<ScriptPage>>,
    pub(crate) assets: Option<Entity<AssetsPage>>,
    pub(crate) storyboard: Option<Entity<StoryboardPage>>,
    pub(crate) final_cut: Option<Entity<FinalPage>>,

    pub(crate) assistant: Entity<AssistantPanel>,
    pub(crate) assistant_open: bool,
    /// Checked once at start: video, voice and the final cut need it.
    has_ffmpeg: bool,
    queue: QueueView,
    /// Run-button text and whether clicking it would run anything.
    pub(crate) run_label: SharedString,
    run_ready: bool,
    pub(crate) run_button: Entity<RunButton>,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl Shell {
    pub fn new(studio: Arc<Studio>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = cx.new(|cx| SettingsView::new(studio.clone(), window, cx));
        let assistant = cx.new(|cx| AssistantPanel::new(studio.clone(), window, cx));
        let shell = cx.entity().downgrade();
        let run_button = cx.new(|_| RunButton {
            shell,
            label: "".into(),
            ready: false,
        });
        let subscription = cx.subscribe(&settings, |this, _, _: &AccountsChanged, cx| {
            this.reload();
            cx.notify();
        });
        // Core changes arrive as events from worker threads; coalesce bursts into one refresh.
        let events = studio.events();
        cx.spawn(async move |this, cx| {
            while events.recv_async().await.is_ok() {
                while events.try_recv().is_ok() {}
                if this
                    .update(cx, |this, cx| this.refresh_project(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let mut this = Self {
            studio,
            page: Page::Home,
            projects: vec![],
            accounts: vec![],
            settings,
            new_aspect: 0,
            new_novel: None,
            renaming: None,
            busy: Default::default(),
            script: None,
            assets: None,
            storyboard: None,
            final_cut: None,
            assistant,
            assistant_open: false,
            has_ffmpeg: studio_core::media::has_ffmpeg(),
            queue: QueueView::default(),
            run_label: "".into(),
            run_ready: false,
            run_button,
            error: None,
            _subscriptions: vec![subscription],
        };
        this.reload();
        this
    }

    fn project_id(&self) -> Option<i64> {
        match &self.page {
            Page::Project { project, .. } => Some(project.id),
            _ => None,
        }
    }

    /// What the run button covers on the current step.
    fn scope(&self, cx: &App) -> Scope {
        let step = match &self.page {
            Page::Project { step, .. } => *step,
            _ => 0,
        };
        // Other formats: the run button covers the step's own stage (its key).
        if let Page::Project { project, .. } = &self.page
            && project.format != "drama"
        {
            return Scope {
                stage: formats::get(&project.format)
                    .and_then(|f| f.steps().get(step))
                    .map(|s| s.key.to_string()),
                ..Default::default()
            };
        }
        match step {
            1 => Scope {
                stage: Some("assets".into()),
                ..Default::default()
            },
            2 | 3 => Scope {
                stage: Some(if step == 2 { "storyboard" } else { "final" }.into()),
                episode_ids: self
                    .storyboard
                    .as_ref()
                    .and_then(|p| p.read(cx).episode_id)
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            _ => Scope::default(),
        }
    }

    // shortcut: these are small indexed reads on the UI thread; move to background_spawn if
    // a project ever grows enough for them to show up in a frame.
    pub(crate) fn refresh_project(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.project_id() else {
            // Work keeps running with no project open; the home cards show it.
            if matches!(self.page, Page::Home) {
                self.reload();
                cx.notify();
            }
            return;
        };
        if let Some(page) = &self.storyboard {
            page.update(cx, |p, _| p.reload());
        }
        let episode = self.storyboard.as_ref().and_then(|p| p.read(cx).episode_id);
        self.assistant.update(cx, |p, cx| {
            p.reload(Some(id), episode);
            cx.notify();
        });
        if let Some(page) = &self.final_cut {
            page.update(cx, |p, cx| {
                p.reload(episode);
                cx.notify();
            });
        }
        match self.studio.preview(id, &self.scope(cx)) {
            Ok(draft) => {
                self.run_ready = !draft.items.is_empty();
                self.run_label = draft.label.into();
            }
            Err(e) => {
                self.run_ready = false;
                self.run_label = format!("{e:#}").into();
            }
        }
        let (label, ready) = (self.run_label.clone(), self.run_ready);
        self.run_button.update(cx, |b, cx| {
            b.label = label;
            b.ready = ready;
            cx.notify();
        });
        self.queue = self.studio.queue(id).unwrap_or_default();
        if let Some(page) = &self.script {
            page.update(cx, |p, cx| {
                p.reload();
                cx.notify();
            });
        }
        if let Some(page) = &self.assets {
            page.update(cx, |p, cx| {
                p.reload();
                cx.notify();
            });
        }
        if let Some(page) = &self.storyboard {
            page.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.project_id() else {
            return;
        };
        if let Err(e) = script::run(&self.studio, id, self.scope(cx)) {
            window.push_notification(format!("{e:#}"), cx);
        }
        self.refresh_project(cx);
    }

    fn job_action(
        &mut self,
        result: anyhow::Result<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = result {
            window.push_notification(format!("{e:#}"), cx);
        }
        self.refresh_project(cx);
    }

    fn reload(&mut self) {
        let result = self
            .studio
            .list_projects()
            .and_then(|p| Ok((p, self.studio.list_accounts()?)));
        match result {
            Ok((projects, accounts)) => {
                self.busy = projects
                    .iter()
                    .filter_map(|p| {
                        let n = self.studio.queue(p.id).ok()?.active.len();
                        (n > 0).then_some((p.id, n))
                    })
                    .collect();
                self.projects = projects;
                self.accounts = accounts;
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}").into()),
        }
    }

    fn open_project(&mut self, project: Project, cx: &mut Context<Self>) {
        let drama = project.format == "drama";
        let (studio, id, run) = (self.studio.clone(), project.id, self.run_button.clone());
        self.script = drama.then(|| cx.new(|_| ScriptPage::new(studio.clone(), id, run.clone())));
        self.assets = drama.then(|| cx.new(|_| AssetsPage::new(studio.clone(), id, run.clone())));
        self.storyboard =
            drama.then(|| cx.new(|_| StoryboardPage::new(studio.clone(), id, run.clone())));
        self.final_cut = drama.then(|| cx.new(|_| FinalPage::new(studio.clone(), run.clone())));
        self.page = Page::Project {
            project: Box::new(project),
            step: 0,
        };
        self.refresh_project(cx);
    }

    /// Open project: a `.zip` from Export project becomes a new project.
    fn import_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t!("shell.open_project").into()),
        });
        let studio = self.studio.clone();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let result = cx
                .background_spawn(async move { studio.import_project(&path) })
                .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(project) => {
                    this.reload();
                    this.open_project(project, cx);
                }
                Err(e) => window
                    .push_notification(t!("shell.import_failed", error = format!("{e:#}")), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Export project…: a project as one `.zip` (media included, accounts and keys not).
    fn export_project(
        &mut self,
        id: i64,
        title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = format!("{title}.zip");
        let home = std::env::home_dir().unwrap_or_default();
        let picked = cx.prompt_for_new_path(&home, Some(&name));
        let studio = self.studio.clone();
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(path))) = picked.await else {
                return;
            };
            let target = path.clone();
            let result = cx
                .background_spawn(async move { studio.export_project(id, &target) })
                .await;
            cx.update(|window, cx| {
                window.push_notification(
                    match result {
                        Ok(()) => t!("shell.exported", path = path.display()),
                        Err(e) => t!("shell.export_failed", error = format!("{e:#}")),
                    },
                    cx,
                )
            })
            .ok();
        })
        .detach();
    }

    fn confirm_delete_project(
        &mut self,
        id: i64,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            alert
                .title(t!("shell.delete_title", name = title))
                .description(t!("shell.delete_body"))
                .show_cancel(true)
                .cancel_text(t!("common.cancel"))
                .ok_text(t!("common.delete"))
                .on_ok(move |_, window, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| {
                            if let Err(e) = this.studio.delete_project(id) {
                                window.push_notification(format!("{e:#}"), cx);
                            }
                            this.reload();
                            cx.notify();
                        });
                    }
                    true
                })
        });
    }

    /// The title bar's name becomes an input; Enter or leaving it saves.
    pub(crate) fn start_rename_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Page::Project { project, .. } = &self.page else {
            return;
        };
        let state = cx.new(|cx| InputState::new(window, cx).default_value(project.title.clone()));
        state.update(cx, |s, cx| s.focus(window, cx));
        let sub = cx.subscribe_in(&state, window, |this, state, e: &InputEvent, window, cx| {
            if !matches!(e, InputEvent::PressEnter { .. } | InputEvent::Blur)
                || this.renaming.is_none()
            {
                return;
            }
            this.renaming = None;
            let title = state.read(cx).value().to_string();
            if let Page::Project { project, .. } = &mut this.page
                && title.trim() != project.title
            {
                match this.studio.rename_project(project.id, &title) {
                    Ok(p) => **project = p,
                    Err(e) => window.push_notification(format!("{e:#}"), cx),
                }
            }
            cx.notify();
        });
        self.renaming = Some((state, sub));
        cx.notify();
    }

    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.settings.clone();
        // As large as the window allows, up to 1200×860, leaving the title bar clear.
        let top = px(48.);
        let height = (window.viewport_size().height - top * 2.).min(px(860.));
        view.update(cx, |s, cx| {
            s.height = Some(height);
            s.reload(cx)
        });
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .w(px(1200.))
                .margin_top(top)
                .p_0()
                .child(view.clone())
        });
    }

    fn go_home(&mut self, cx: &mut Context<Self>) {
        self.renaming = None;
        self.script = None;
        self.assets = None;
        self.storyboard = None;
        self.final_cut = None;
        self.reload();
        self.page = Page::Home;
        cx.notify();
    }

    fn open_new_project_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("shell.title_placeholder")));
        let logline = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(4)
                .placeholder(t!("shell.logline_placeholder"))
        });
        title.read(cx).focus_handle(cx).focus(window, cx);
        self.new_aspect = 0;
        self.new_novel = None;
        let weak = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let Some(this) = weak.upgrade() else {
                return dialog;
            };
            let aspect = this.read(cx).new_aspect;
            let aspect_group = ButtonGroup::new("new-aspect")
                .outline()
                .small()
                .children(ASPECTS.iter().enumerate().map(|(i, (_, key))| {
                    Button::new(("aspect", i))
                        .label(t!(*key))
                        .selected(i == aspect)
                }))
                .on_click({
                    let this = this.clone();
                    move |clicked: &Vec<usize>, window, cx| {
                        if let Some(&i) = clicked.first() {
                            this.update(cx, |this, _| this.new_aspect = i);
                            window.refresh();
                        }
                    }
                });
            let novel_label: SharedString = match &this.read(cx).new_novel {
                Some((name, text)) => {
                    t!("shell.novel_picked", name = name, n = text.chars().count()).into()
                }
                None => t!("shell.novel_hint").into(),
            };
            let novel = h_flex()
                .gap_2()
                .child(
                    Button::new("pick-novel")
                        .outline()
                        .small()
                        .label(t!("shell.pick_file"))
                        .on_click({
                            let (this, title) = (this.clone(), title.clone());
                            move |_, window, cx| {
                                this.update(cx, |s, cx| s.pick_novel(title.clone(), window, cx))
                            }
                        }),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(novel_label),
                );
            let (title, logline, weak) = (title.clone(), logline.clone(), weak.clone());
            dialog
                .title(t!("shell.new_project"))
                .w(px(480.)) // Dialog width takes Pixels.
                .child(
                    v_flex()
                        .gap_3()
                        .child(field(t!("shell.aspect"), aspect_group, cx))
                        .child(field(
                            t!("shell.name"),
                            Input::new(&title).focus_ring(false).id("title"),
                            cx,
                        ))
                        .child(field(
                            t!("shell.logline"),
                            ui::textarea(Textarea::new(&logline), cx),
                            cx,
                        ))
                        .child(field(t!("shell.novel"), novel, cx)),
                )
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().trigger(|b| b.label(t!("common.cancel"))))
                        .child(
                            DialogAction::new()
                                .child(Button::new("create").primary().label(t!("shell.create"))),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let Some(this) = weak.upgrade() else {
                        return false;
                    };
                    let new = NewProject {
                        title: title.read(cx).value().to_string(),
                        format: None,
                        logline: Some(logline.read(cx).value().to_string())
                            .filter(|s| !s.trim().is_empty()),
                        aspect_ratio: Some(ASPECTS[this.read(cx).new_aspect].0.into()),
                        source_text: this.read(cx).new_novel.as_ref().map(|(_, t)| t.clone()),
                    };
                    this.update(cx, |this, cx| match this.studio.create_project(new) {
                        Ok(project) => {
                            this.reload();
                            // A drama starts writing its creative straight away.
                            if let Err(e) = script::run(&this.studio, project.id, Scope::default())
                            {
                                window.push_notification(format!("{e:#}"), cx);
                            }
                            this.open_project(project, cx);
                            true
                        }
                        Err(e) => {
                            window.push_notification(format!("{e:#}"), cx);
                            false
                        }
                    })
                })
        });
    }

    /// New project → From novel: reads a `.txt`; an empty name takes the file's name.
    fn pick_novel(
        &mut self,
        title: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t!("shell.pick_novel").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let stem = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let result = cx
                .background_spawn(async move { studio_core::read_novel(&path) })
                .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(text) => {
                    this.new_novel = Some((name, text));
                    if title.read(cx).value().trim().is_empty() {
                        title.update(cx, |s, cx| s.set_value(stem, window, cx));
                    }
                    window.refresh();
                }
                Err(e) => window.push_notification(format!("{e:#}"), cx),
            })
            .ok();
        })
        .detach();
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let left = match &self.page {
            Page::Home => h_flex().child(div().text_sm().font_semibold().child("AI Drama Studio")),
            Page::Project { project, .. } => {
                let title: SharedString = project.title.clone().into();
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("home")
                            .ghost()
                            .xsmall()
                            .icon(IconName::House)
                            .tooltip(t!("shell.home"))
                            .on_click(cx.listener(|this, _, _, cx| this.go_home(cx))),
                    )
                    .child(match (&self.renaming, &self.page) {
                        (Some((state, _)), Page::Project { .. }) => div()
                            .w(rems(16.))
                            .child(Input::new(state).xsmall().focus_ring(false))
                            .into_any_element(),
                        _ => div()
                            .text_sm()
                            .font_semibold()
                            .truncate()
                            .child(title)
                            .into_any_element(),
                    })
                    .when(
                        matches!(self.page, Page::Project { .. }) && self.renaming.is_none(),
                        |el| {
                            el.child(
                                Button::new("rename-project")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Pencil)
                                    .tooltip(t!("shell.rename"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.start_rename_project(window, cx)
                                    })),
                            )
                        },
                    )
            }
        };
        let center = match &self.page {
            Page::Project { project, step } => {
                let steps = formats::get(&project.format)
                    .map(|f| f.steps())
                    .unwrap_or_default();
                let picked = *step;
                (steps.len() > 1).then(|| {
                    ButtonGroup::new("steps")
                        .compact()
                        .children(steps.iter().enumerate().map(|(i, s)| {
                            Button::new(("step", i))
                                .small()
                                .label(format!("{} {}", i + 1, s.name()))
                                .selected(i == picked)
                        }))
                        .on_click(cx.listener(|this, clicked: &Vec<usize>, _, cx| {
                            if let (Page::Project { step, .. }, Some(&i)) =
                                (&mut this.page, clicked.first())
                            {
                                *step = i;
                                this.refresh_project(cx);
                            }
                        }))
                })
            }
            _ => None,
        };
        let in_project = self.project_id().is_some();
        TitleBar::new().child(
            h_flex()
                .flex_1()
                .h_full()
                .pr_2()
                .gap_2()
                .justify_between()
                .child(left)
                .children(center.map(|c| div().occlude().child(c)))
                .child(
                    h_flex()
                        .gap_2()
                        .occlude()
                        .when(in_project, |d| d.child(self.render_queue(cx)))
                        .when(in_project, |d| {
                            d.child(
                                Button::new("assistant")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Bot)
                                    .label(t!("shell.assistant"))
                                    .selected(self.assistant_open)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.assistant_open = !this.assistant_open;
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(
                            Button::new("settings")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Settings)
                                .tooltip(t!("settings.title"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_settings(window, cx)
                                })),
                        ),
                ),
        )
    }

    /// Run details: the latest run, job by job, with the model each ended on and why.
    fn open_run_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.project_id() else { return };
        let jobs = match self.studio.run_details(id) {
            Ok(j) => j,
            Err(e) => return window.push_notification(format!("{e:#}"), cx),
        };
        window.open_dialog(cx, move |dialog, _, cx| {
            let muted = cx.theme().muted_foreground;
            let danger = cx.theme().danger;
            let total: f64 = jobs.iter().map(|j| j.cost).sum();
            let rows = jobs.iter().map(|j| {
                let status = match j.status.as_str() {
                    "succeeded" => "✓",
                    "failed" => "✕",
                    "cancelled" => "–",
                    _ => "◐",
                };
                let mut facts = vec![j.model.clone().unwrap_or_default()];
                if let Some(s) = j.seconds {
                    facts.push(t!("common.seconds", n = format!("{s:.0}")).into());
                }
                if j.cost > 0.0 {
                    facts.push(format!("¥{:.2}", j.cost));
                }
                v_flex()
                    .py_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(div().w(rems(1.)).child(status))
                            .child(div().flex_1().child(j.label.clone()))
                            .child(
                                div().text_xs().text_color(muted).child(
                                    facts
                                        .into_iter()
                                        .filter(|f| !f.is_empty())
                                        .collect::<Vec<_>>()
                                        .join(" · "),
                                ),
                            ),
                    )
                    .when(!j.why.is_empty(), |el| {
                        el.child(
                            div()
                                .pl(rems(1.5))
                                .text_xs()
                                .text_color(muted)
                                .child(j.why.clone()),
                        )
                    })
                    .when_some(j.error.clone(), |el, e| {
                        el.child(div().pl(rems(1.5)).text_xs().text_color(danger).child(e))
                    })
            });
            dialog
                .title(t!(
                    "shell.run_details_title",
                    n = jobs.len(),
                    total = format!("{total:.2}")
                ))
                .w(px(720.))
                .child(
                    v_flex()
                        .id("run-details-list")
                        .max_h(px(560.))
                        .overflow_y_scroll()
                        .when(jobs.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(t!("shell.never_run")),
                            )
                        })
                        .children(rows),
                )
        });
    }

    /// Queue · Needs attention.
    fn render_queue(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let q = &self.queue;
        let theme = cx.theme();
        let pending = q.pending.len() + q.paused_runs.len() + q.reviews.len();
        let trigger = if pending > 0 {
            t!("shell.queue_pending", n = q.active.len(), pending = pending)
        } else {
            t!("shell.queue_n", n = q.active.len())
        };
        let section = |title: Cow<'static, str>| {
            div()
                .mt_2()
                .text_xs()
                .font_semibold()
                .text_color(theme.muted_foreground)
                .child(title)
        };
        let line = |mark: &'static str, label: &str, detail: String| {
            h_flex()
                .gap_2()
                .text_sm()
                .child(div().w(rems(1.)).child(mark))
                .child(div().flex_none().child(label.to_string()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(detail),
                )
        };
        let mut body = v_flex().w(px(420.)).gap_1().child(
            h_flex()
                .justify_between()
                .child(div().font_semibold().child(t!("shell.queue")))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(t!("shell.spent", n = format!("{:.2}", q.spent))),
                        )
                        .child(
                            Button::new("run-details")
                                .xsmall()
                                .ghost()
                                .label(t!("shell.run_details"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_run_details(window, cx)
                                })),
                        ),
                ),
        );
        if pending > 0 {
            body = body.child(section(t!("shell.pending", n = pending)));
        }
        for (run_id, reason) in &q.paused_runs {
            let run_id = *run_id;
            body = body.child(
                line("!", &t!("shell.run_paused"), reason.clone()).child(
                    Button::new(("resume", run_id as u64))
                        .xsmall()
                        .label(t!("shell.resume"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let r = this.studio.resume_run(run_id);
                            this.job_action(r, window, cx)
                        })),
                ),
            );
        }
        for r in &q.reviews {
            let id = r.id;
            body = body.child(
                line("!", &r.label, r.note.clone())
                    .child(
                        Button::new(("approve", id as u64))
                            .xsmall()
                            .label(t!("shell.use_this"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let r = this.studio.resolve_review(id, true, &[], None);
                                this.job_action(r, window, cx)
                            })),
                    )
                    .child(
                        Button::new(("redo", id as u64))
                            .xsmall()
                            .outline()
                            .label(t!("shell.regenerate"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                // Quick redo; reject with a reason and box redraw live in the shot detail panel.
                                let r = this.studio.resolve_review(
                                    id,
                                    false,
                                    &["regenerate".into()],
                                    None,
                                );
                                this.job_action(r, window, cx)
                            })),
                    ),
            );
        }
        for j in &q.pending {
            let id = j.id;
            body = body.child(
                line(
                    "!",
                    &j.label,
                    j.error.clone().unwrap_or_else(|| t!("shell.failed").into()),
                )
                .child(
                    Button::new(("retry", id as u64))
                        .xsmall()
                        .label(t!("shell.retry"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let r = this.studio.retry_job(id);
                            this.job_action(r, window, cx)
                        })),
                )
                .child(
                    Button::new(("dismiss", id as u64))
                        .xsmall()
                        .ghost()
                        .label(t!("shell.dismiss"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let r = this.studio.dismiss_job(id);
                            this.job_action(r, window, cx)
                        })),
                ),
            );
        }
        if !q.active.is_empty() {
            let paused = |run: i64| q.paused_runs.iter().any(|(id, _)| *id == run);
            let mut running: Vec<i64> = q
                .active
                .iter()
                .map(|j| j.run_id)
                .filter(|r| !paused(*r))
                .collect();
            running.sort_unstable();
            running.dedup();
            body = body.child(
                h_flex()
                    .justify_between()
                    .child(section(t!("shell.active", n = q.active.len())))
                    .when(!running.is_empty(), |el| {
                        el.child(
                            Button::new("pause-all")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Pause)
                                .label(t!("shell.pause"))
                                .tooltip(t!("shell.pause_tip"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let r = running
                                        .iter()
                                        .try_for_each(|id| this.studio.pause_run(*id));
                                    this.job_action(r, window, cx)
                                })),
                        )
                    }),
            );
            for j in &q.active {
                let (mark, word) = match j.status.as_str() {
                    "running" => ("◐", t!("shell.job_running")),
                    "waiting_external" => ("◐", t!("shell.job_waiting")),
                    "blocked" => ("!", t!("shell.job_blocked")),
                    _ if paused(j.run_id) => ("‖", t!("shell.job_paused")),
                    _ => ("○", t!("shell.job_queued")),
                };
                body = body.child(line(mark, &j.label, word.into()));
            }
        }
        if !q.recent.is_empty() {
            body = body.child(section(t!("shell.recent")));
            for j in &q.recent {
                body = body.child(line(
                    "✓",
                    &j.label,
                    j.finished_at.clone().unwrap_or_default(),
                ));
            }
        }
        if q.active.is_empty() && pending == 0 && q.recent.is_empty() {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(t!("shell.never_run")),
            );
        }
        Popover::new("queue-popover")
            .anchor(Anchor::TopRight)
            .trigger(
                Button::new("queue")
                    .ghost()
                    .small()
                    .icon(IconName::ListChecks)
                    .label(trigger),
            )
            // Long runs list dozens of jobs; keep the popover inside a small window.
            .child(body.max_h(px(560.)).overflow_y_scrollbar())
    }

    fn render_home(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let mut page = v_flex()
            .size_full()
            .px_8()
            .py_6()
            .gap_6()
            .overflow_y_scrollbar()
            // Header: the projects, and the two ways in.
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .child(t!("shell.recent_projects")),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("import-project")
                                    .outline()
                                    .icon(IconName::FolderOpen)
                                    .label(t!("shell.open_project"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.import_project(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("new-project")
                                    .primary()
                                    .icon(IconName::Plus)
                                    .label(t!("shell.new_project"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_new_project_dialog(window, cx)
                                    })),
                            ),
                    ),
            );
        if self.accounts.is_empty() {
            page = page.child(
                h_flex()
                    .gap_4()
                    .p_4()
                    .items_center()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.info.opacity(0.4))
                    .bg(theme.info.opacity(0.08))
                    .child(Icon::new(IconName::Sparkles).text_color(theme.info))
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(div().font_semibold().child(t!("settings.empty")))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(t!("shell.no_services_hint")),
                            ),
                    )
                    .child(
                        Button::new("add-account")
                            .small()
                            .primary()
                            .label(t!("settings.add_title"))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_settings(window, cx)),
                            ),
                    ),
            );
        }
        if let Some(e) = self.error.clone() {
            page = page.child(Alert::error("home-error", e));
        }
        if !self.has_ffmpeg {
            page = page.child(
                Alert::warning("no-ffmpeg", SharedString::from(t!("shell.ffmpeg_missing")))
                    .title(t!("shell.ffmpeg_missing_title")),
            );
        }

        // Recent projects as cover cards.
        if self.projects.is_empty() {
            page = page.child(
                v_flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py_10()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_dashed()
                    .border_color(theme.border)
                    .child(Icon::new(IconName::Clapperboard).size_8().text_color(muted))
                    .child(div().font_semibold().child(t!("shell.no_projects")))
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(t!("shell.no_projects_hint")),
                    ),
            );
        } else {
            page = page.child(
                h_flex()
                    .flex_wrap()
                    .gap_4()
                    .children(self.projects.iter().map(|p| {
                        let format = formats::get(&p.format)
                            .map(|f| f.name())
                            .unwrap_or_default();
                        let project = p.clone();
                        let cover = self.studio.project_cover(p.id);
                        let updated = p.updated_at.get(5..16).unwrap_or("").replace('T', " ");
                        let (pid, title) = (p.id, p.title.clone());
                        let busy = self.busy.get(&p.id).copied();
                        v_flex()
                            .id(("project", p.id as u64))
                            .relative()
                            .group("project-card")
                            .w(rems(15.))
                            .rounded(theme.radius_lg)
                            .overflow_hidden()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary.opacity(0.4))
                            .cursor_pointer()
                            .hover(|el| el.border_color(theme.primary.opacity(0.6)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_project(project.clone(), cx)
                            }))
                            .child(
                                div()
                                    .w_full()
                                    .h(rems(8.5))
                                    .bg(theme.background)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .map(|el| match cover {
                                        Some(c) => el
                                            .child(img(c).size_full().object_fit(ObjectFit::Cover)),
                                        None => el.child(
                                            Icon::new(IconName::Clapperboard)
                                                .size_8()
                                                .text_color(muted),
                                        ),
                                    }),
                            )
                            .child(
                                v_flex()
                                    .p_3()
                                    .gap_1()
                                    .child(div().font_semibold().truncate().child(p.title.clone()))
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(Icon::new(IconName::Clapperboard).size_3())
                                            .child(format!(
                                                "{format} · {} · {updated}",
                                                p.aspect_ratio
                                            )),
                                    ),
                            )
                            // Generating in the background, also with the project closed.
                            .children(busy.map(|n| {
                                h_flex()
                                    .absolute()
                                    .top_2()
                                    .left_2()
                                    .gap_1()
                                    .items_center()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(theme.radius)
                                    .bg(gpui_kit::black().opacity(0.65))
                                    .text_xs()
                                    .text_color(gpui_kit::white())
                                    .child(div().size(px(6.)).rounded_full().bg(theme.info))
                                    .child(t!("shell.generating_n", n = n))
                            }))
                            // Shown on hover, so the cards stay clean.
                            .child(
                                div()
                                    .absolute()
                                    .top_2()
                                    .right_2()
                                    .invisible()
                                    .group_hover("project-card", |s| s.visible())
                                    .flex()
                                    .gap_1()
                                    .child({
                                        let title = title.clone();
                                        Button::new(("export-project", pid as u64))
                                            .small()
                                            .icon(IconName::Download)
                                            .tooltip(t!("shell.export_tip"))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.export_project(pid, &title, window, cx)
                                            }))
                                    })
                                    .child(
                                        Button::new(("delete-project", pid as u64))
                                            .small()
                                            .icon(IconName::Trash)
                                            .tooltip(t!("shell.delete_project"))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.confirm_delete_project(
                                                    pid,
                                                    title.clone(),
                                                    window,
                                                    cx,
                                                )
                                            })),
                                    ),
                            )
                            .test_support()
                    })),
            );
        }

        page
    }

    fn render_project(
        &self,
        project: &Project,
        step: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let name = formats::get(&project.format)
            .and_then(|f| f.steps().get(step))
            .map(|s| s.name())
            .unwrap_or_default();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .child(div().text_lg().font_semibold().child(name))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("shell.coming_soon")),
            )
            .when_some(project.logline.clone(), |el, l| {
                el.child(div().max_w(rems(36.)).text_sm().text_center().child(l))
            })
    }
}

/// Aspect ratio and its label key.
const ASPECTS: &[(&str, &str)] = &[("9:16", "shell.aspect_9_16"), ("16:9", "shell.aspect_16_9")];

fn field(label: Cow<'static, str>, control: impl IntoElement, cx: &App) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(control)
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.page {
            Page::Home => self.render_home(cx).into_any_element(),
            Page::Project { step: 0, .. } if self.script.is_some() => {
                self.script.clone().unwrap().into_any_element()
            }
            Page::Project { step: 1, .. } if self.assets.is_some() => {
                self.assets.clone().unwrap().into_any_element()
            }
            Page::Project { step: 2, .. } if self.storyboard.is_some() => {
                self.storyboard.clone().unwrap().into_any_element()
            }
            Page::Project { step: 3, .. } if self.final_cut.is_some() => {
                self.final_cut.clone().unwrap().into_any_element()
            }
            Page::Project { project, step } => {
                self.render_project(project, *step, cx).into_any_element()
            }
        };
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_title_bar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(div().flex_1().min_w_0().h_full().child(body))
                    .when(self.assistant_open && self.project_id().is_some(), |el| {
                        el.child(self.assistant.clone())
                    }),
            )
    }
}

#[cfg(feature = "screenshots")]
#[path = "shots.rs"]
pub mod shots;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Bounds, Point, TestAppContext, WindowBounds, WindowOptions, base::Root,
        px, size,
    };
    use studio_core::Studio;

    use super::{Page, Shell};

    /// The UI tests drive the Chinese interface their fixtures are written in.
    fn init(cx: &mut gpui_kit::App) {
        gpui_kit::init(cx);
        rust_i18n::set_locale("zh-CN");
    }

    #[gpui_kit::test]
    fn new_project_then_settings(cx: &mut TestAppContext) {
        cx.update(init);
        let dir = std::env::temp_dir().join(format!("ads-ui-{}", std::process::id()));
        let studio = Arc::new(Studio::open_ephemeral(&dir).unwrap());
        studio
            .add_account(studio_core::model::NewAccount {
                name: "mock".into(),
                protocol: "mock".into(),
                models: vec!["mock-text".into(), "mock-video".into(), "mock-tts".into()],
                ..Default::default()
            })
            .unwrap();
        let (window, shell) = cx.update(|cx| {
            let (w, shell) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(1280.), px(800.)),
                    })),
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| Shell::new(studio.clone(), window, cx)),
            )
            .unwrap();
            (w.downcast::<Root>().unwrap(), shell)
        });

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("new-project", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("title", cx);
            window.input("甜宠逆袭", cx);
            window.click("create", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.accounts.len(), 1);
            assert!(matches!(&shell.page, Page::Project { project, step: 0 } if project.title == "甜宠逆袭"));
            // A new drama starts writing its creative at once.
            assert_eq!(shell.run_label.as_ref(), "正在生成创意");
        });

        // Work finishes on the runner; the event refreshes the run button and the script page.
        studio.run_until_idle().unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.run_label.as_ref(), "等待确认创意");
            let view = shell
                .script
                .as_ref()
                .unwrap()
                .read(cx)
                .view
                .clone()
                .unwrap();
            assert_eq!(view.current, 0);
            assert!(view.creative.is_some());
        });
        // Edit saves a hand-edited version, still waiting for confirmation.
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("edit-creative", cx);
            window.render_frame(cx);
            window.click(("creative-field", 0usize), cx);
            window.press("cmd-a", cx);
            window.input("改过的标题", cx);
            window.click("creative-save", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        let step = studio
            .latest_step(studio.list_projects().unwrap()[0].id, "creative")
            .unwrap()
            .unwrap();
        assert_eq!(
            (step.version, step.output["title"].as_str()),
            (2, Some("改过的标题"))
        );
        // Confirm moves on and starts the design.
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("confirm", cx);
        })
        .unwrap();
        studio.run_until_idle().unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.run_label.as_ref(), "等待确认全剧设计");
            let view = shell
                .script
                .as_ref()
                .unwrap()
                .read(cx)
                .view
                .clone()
                .unwrap();
            assert_eq!(view.current, 1);
        });

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("settings", cx);
            window.render_frame(cx);
            window.click("nav-models", cx);
            window.render_frame(cx);
            window.click("new-account", cx);
            window.render_frame(cx);
            // "OpenAI compatible" is picked by default; nothing listens on port 9, so the test fails fast.
            window.click("account-name", cx);
            window.input("MiMo", cx);
            window.click("account-model", cx);
            window.input("mimo-v2.6-pro", cx);
            window.click("account-url", cx);
            window.input("http://127.0.0.1:9/v1", cx);
            window.click("add", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.accounts.len(), 2);
            let settings = shell.settings.read(cx);
            let id = settings.accounts[1].id;
            assert_eq!(settings.accounts[1].protocol, "openai");
            assert!(matches!(
                settings.tests.get(&id),
                Some(crate::settings::TestState::Failed(_))
            ));
        });
        // Editing fills the form from the account (never the key) and saves in place.
        let id = cx.update(|cx| shell.read(cx).settings.read(cx).accounts[1].id);
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(("edit", id as u64), cx);
            window.render_frame(cx);
            window.click("account-model", cx);
            window.input(", mimo-lite", cx);
            window.click("add", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.accounts.len(), 2);
            let a = &shell.settings.read(cx).accounts[1];
            assert_eq!(a.name, "MiMo");
            assert_eq!(a.models, ["mimo-v2.6-pro", "mimo-lite"]);
        });
        // The switch turns an account off (skipped when picking models) and back on.
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(("enabled", id as u64), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(!studio.get_account(id).unwrap().enabled);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui_kit::test]
    fn storyboard_run_button_goes_to_keyframes(cx: &mut TestAppContext) {
        use studio_core::engine::Scope;
        use studio_core::model::{NewAccount, NewProject};

        cx.update(init);
        let dir = std::env::temp_dir().join(format!("ads-ui-sb-{}", std::process::id()));
        let studio = Arc::new(Studio::open_ephemeral(&dir).unwrap());
        studio
            .add_account(NewAccount {
                name: "演示".into(),
                protocol: "mock".into(),
                models: vec!["mock".into(), "mock-video".into()],
                ..Default::default()
            })
            .unwrap();
        let project = studio
            .create_project(NewProject {
                title: "雨夜".into(),
                ..Default::default()
            })
            .unwrap();
        for stage in ["creative", "design", "episodes", "scenes"] {
            let plan = studio.plan(project.id, Scope::default(), "gui").unwrap();
            studio.commit_plan(plan.id, "gui").unwrap();
            studio.run_until_idle().unwrap();
            studio.confirm_step(project.id, stage).unwrap();
        }
        let (window, shell) = cx.update(|cx| {
            let (w, shell) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(1280.), px(800.)),
                    })),
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| Shell::new(studio.clone(), window, cx)),
            )
            .unwrap();
            (w.downcast::<Root>().unwrap(), shell)
        });
        let project_id = project.id;
        shell.update(cx, |shell, cx| shell.open_project(project, cx));
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(("step", 2usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(shell.read(cx).run_label.as_ref(), "设计角色与场景"));
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("run", cx);
        })
        .unwrap();
        studio.run_until_idle().unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.run_label.as_ref(), "第 1 集已是最新");
            let page = shell.storyboard.as_ref().unwrap().read(cx);
            assert_eq!(page.rows.len(), 4);
            assert!(
                page.rows
                    .iter()
                    .all(|(_, s)| matches!(s, crate::production::CardState::Done(_)))
            );
            let assets = shell.assets.as_ref().unwrap().read(cx);
            assert_eq!(assets.cards.len(), 4);
        });

        // Queue → Run details opens the per-job breakdown of that run.
        cx.update_window(window.into(), |_, window, cx| {
            use gpui_kit::component::WindowExt as _;
            window.render_frame(cx);
            window.click("queue", cx);
            window.render_frame(cx);
            window.click("run-details", cx);
            window.render_frame(cx);
            assert!(window.has_active_dialog(cx));
            window.close_all_dialogs(cx);
            window.press("escape", cx);
        })
        .unwrap();

        // Every asset card opens its large view, even when ids repeat across kinds.
        cx.update_window(window.into(), |_, window, cx| {
            window.click(("step", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        for a in studio.list_assets(project_id).unwrap() {
            cx.update_window(window.into(), |_, window, cx| {
                use gpui_kit::component::WindowExt as _;
                window.render_frame(cx);
                window.click(
                    gpui_kit::SharedString::from(format!("asset-{}-{}", a.kind, a.id)),
                    cx,
                );
                window.render_frame(cx);
                assert!(window.has_active_dialog(cx), "{} {}", a.kind, a.name);
                // A character's large view sets its voice.
                if a.kind == "character" {
                    window.click("voice", cx);
                    window.input("nova", cx);
                    window.click("voice-save", cx);
                }
                window.close_all_dialogs(cx);
            })
            .unwrap();
            cx.run_until_parked();
            if a.kind == "character" {
                assert_eq!(studio.voice(a.id).unwrap().as_deref(), Some("nova"));
            }
        }
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(("step", 2usize), cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Clicking a first-frame card opens its details; the lock switch acts on the shot.
        let first = studio
            .list_shots(studio.list_episodes(project_id).unwrap()[0].id)
            .unwrap()[0]
            .id;
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(("pick-first", first as u64), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            let page = shell.read(cx).storyboard.as_ref().unwrap().read(cx);
            let d = page.detail.as_ref().expect("detail panel");
            assert_eq!((d.shot.id, d.slot, d.versions.len()), (first, "first", 1));
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.click("lock", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(studio.get_shot(first).unwrap().locked);
        studio.lock_shot(first, false).unwrap();

        // The shot tab skips a step for this shot (nodes in id order: frame, frame_qa, video, …).
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("shot", cx);
            window.render_frame(cx);
            window.click(("skip", 2usize), cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(studio.get_shot(first).unwrap().skip, ["video"]);
        studio.set_skip(first, "video", false).unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.click(("pick-first", first as u64), cx);
            window.render_frame(cx);
        })
        .unwrap();

        // Manual box: drag a box on the first frame, then Inpaint queues a redraw of just that box.
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let b = window.find("preview").bounds();
            let at = |fx: f32, fy: f32| {
                b.origin + gpui_kit::point(b.size.width * fx, b.size.height * fy)
            };
            window.drag(at(0.2, 0.2), at(0.6, 0.5), cx);
            window.render_frame(cx);
            window.click("inpaint-box", cx);
            window.render_frame(cx);
        })
        .unwrap();
        let boxed = studio
            .selected_generation("shot", first, "first")
            .unwrap()
            .unwrap();
        let [x, y, w, h] = studio
            .qa_issues(boxed.id)
            .unwrap()
            .last()
            .unwrap()
            .region
            .unwrap();
        assert!(
            (x - 0.2).abs() < 0.02
                && (y - 0.2).abs() < 0.02
                && (w - 0.4).abs() < 0.02
                && (h - 0.3).abs() < 0.02,
            "{:?}",
            [x, y, w, h]
        );
        let storyboard = Scope {
            stage: Some("storyboard".into()),
            episode_ids: vec![studio.get_shot(first).unwrap().episode_id],
            ..Default::default()
        };
        let plan = studio.plan(project_id, storyboard, "gui").unwrap();
        assert!(
            plan.items
                .iter()
                .any(|i| i.target_id == first && i.payload["action"] == "inpaint"),
            "{}",
            plan.label
        );

        // The video card plays in the panel: frames load, the scrub bar seeks, ▶ plays.
        if studio_core::media::has_ffmpeg() {
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.click(("video", first as u64), cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
            let frames = cx.update(|cx| {
                let page = shell.read(cx).storyboard.as_ref().unwrap().read(cx);
                page.player.as_ref().expect("player").frames.len()
            });
            assert!(frames > 10, "{frames}");
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.click(("scrub", 10usize), cx);
                window.render_frame(cx);
                window.click("play", cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.update(|cx| {
                let page = shell.read(cx).storyboard.as_ref().unwrap().read(cx);
                let p = page.player.as_ref().unwrap();
                assert_eq!(p.at, 10 * frames / frames.min(80));
                assert!(p.playing);
            });
            // Back to the first frame for what follows.
            cx.update_window(window.into(), |_, window, cx| {
                window.click(("pick-first", first as u64), cx);
                window.render_frame(cx);
            })
            .unwrap();
        }

        // Dropping a video on a shot card makes it the shot's performance reference.
        if studio_core::media::has_ffmpeg() {
            let acted = dir.join("acted.mp4");
            studio_core::media::testsrc(&acted, 2000, 160, 284).unwrap();
            let second = studio
                .list_shots(studio.list_episodes(project_id).unwrap()[0].id)
                .unwrap()[1]
                .id;
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                let at = window.find(("shot-card", second as u64)).bounds().center();
                let paths = gpui_kit::ExternalPaths(vec![acted.clone()].into());
                window.dispatch_event(
                    gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Entered {
                        position: at,
                        paths,
                    }),
                    cx,
                );
                window.dispatch_event(
                    gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Submit {
                        position: at,
                    }),
                    cx,
                );
                window.render_frame(cx);
            })
            .unwrap();
            let shot = studio.get_shot(second).unwrap();
            assert_eq!(
                shot.spec.mode,
                studio_core::compiler::spec::GenMode::motion_ref
            );
            assert!(studio.performance(&shot).unwrap().is_some());
            studio.clear_performance(second).unwrap();
        }

        // Assistant: a patch in plain words, then a plan that waits on an approval card.
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("assistant", cx);
            window.render_frame(cx);
            window.click("assistant-input", cx);
            window.input("把第 1 场第 1 镜改成仰拍", cx);
            window.click("assistant-send", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            studio_core::compiler::vocab::key_of(&studio.get_shot(first).unwrap().spec.angle_v),
            "low"
        );
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("assistant-input", cx);
            window.input("重新生成", cx);
            window.click("assistant-send", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let card = cx.update(|cx| {
            let panel = shell.read(cx).assistant.read(cx);
            panel
                .items
                .iter()
                .position(|i| {
                    matches!(
                        i,
                        studio_core::agents::showrunner::ChatItem::Approval { .. }
                    )
                })
                .expect("approval card")
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(("allow", card), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let panel = shell.read(cx).assistant.read(cx);
            assert!(matches!(
                panel.items.last(),
                Some(studio_core::agents::showrunner::ChatItem::Assistant(t)) if t.contains("已开始运行")
            ), "{:?}", panel.items);
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(("step", 1usize), cx);
            window.render_frame(cx);
        })
        .unwrap();
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui_kit::test]
    fn pipeline_editor_rewires_validates_and_saves(cx: &mut TestAppContext) {
        cx.update(init);
        let dir = std::env::temp_dir().join(format!("ads-ui-pipe-{}", std::process::id()));
        let studio = Arc::new(Studio::open_ephemeral(&dir).unwrap());
        let (window, shell) = cx.update(|cx| {
            let (w, shell) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(1280.), px(800.)),
                    })),
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| Shell::new(studio.clone(), window, cx)),
            )
            .unwrap();
            (w.downcast::<Root>().unwrap(), shell)
        });
        let click = |cx: &mut TestAppContext, id: &'static str| {
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.click(id, cx);
                window.render_frame(cx);
            })
            .unwrap();
        };
        click(cx, "settings");
        click(cx, "nav-pipelines");
        let error = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                shell
                    .read(cx)
                    .settings
                    .read(cx)
                    .pipelines
                    .read(cx)
                    .error
                    .clone()
            })
        };
        assert_eq!(error(cx), None);
        // Cutting the frame → video wire makes the graph invalid…
        click(cx, "in-video-first");
        assert!(error(cx).unwrap().contains("没有连接"));
        // …and wiring it back from the QA gate fixes it.
        click(cx, "out-frame_qa-passed");
        click(cx, "in-video-first");
        assert_eq!(error(cx), None);
        // Drop the video QA gate and save: the default template gets a new version without it.
        click(cx, "remove-video_qa");
        click(cx, "pipeline-save");
        let saved = studio
            .pipelines()
            .unwrap()
            .into_iter()
            .find(|p| p.key == "default")
            .unwrap();
        assert!(saved.version > 2);
        assert!(!saved.nodes.contains_key("video_qa"));
        assert!(saved.ui["positions"]["video"].is_array(), "layout saved");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui_kit::test]
    fn work_goes_on_after_closing_the_project(cx: &mut TestAppContext) {
        use studio_core::model::{NewAccount, NewProject};
        cx.update(init);
        let dir = std::env::temp_dir().join(format!("ads-ui-bg-{}", std::process::id()));
        let studio = Arc::new(Studio::open_ephemeral(&dir).unwrap());
        studio
            .add_account(NewAccount {
                name: "演示".into(),
                protocol: "mock".into(),
                models: vec!["mock-text".into()],
                ..Default::default()
            })
            .unwrap();
        let project = studio
            .create_project(NewProject {
                title: "后台".into(),
                ..Default::default()
            })
            .unwrap();
        let (_window, shell) = cx.update(|cx| {
            let (w, shell) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Shell::new(studio.clone(), window, cx))
            })
            .unwrap();
            (w.downcast::<Root>().unwrap(), shell)
        });
        shell.update(cx, |shell, cx| {
            shell.open_project(project.clone(), cx);
            crate::script::run(
                &shell.studio,
                project.id,
                studio_core::engine::Scope::default(),
            )
            .unwrap();
            shell.go_home(cx);
        });
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(shell.read(cx).busy.get(&project.id), Some(&1)));
        // The work runs with the project closed; the badge goes when it is done.
        studio.run_until_idle().unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert!(shell.read(cx).busy.is_empty()));
        assert!(
            studio
                .latest_step(project.id, "creative")
                .unwrap()
                .is_some()
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
