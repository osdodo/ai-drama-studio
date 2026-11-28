//! ② Characters & locations and ③ Storyboard: results shown on the cards themselves.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use crate::detail::{self, Detail, Slot};
use crate::shell::RunButton;
use crate::ui;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _, StyledExt as _, WindowExt as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use studio_core::{
    Studio,
    assets::Asset,
    compiler::vocab::{self, label},
    engine::JobView,
    shots::Shot,
    story::{Episode, Scene},
};

/// What a result card shows (four states, icon + word).
#[derive(Clone, Debug, PartialEq)]
pub enum CardState {
    Empty,
    Busy(Cow<'static, str>),
    Done(PathBuf),
    Stale(PathBuf),
    /// A fallback (`degraded`) result waiting for a person to look at it.
    Review(PathBuf),
}

/// Result card: the image itself, or a dashed box with the state in words.
fn media_card(id: impl Into<ElementId>, state: &CardState, w: Rems, h: Rems, cx: &App) -> Div {
    let theme = cx.theme();
    let frame = div()
        .id(id)
        .w(w)
        .h(h)
        .flex_none()
        .rounded(theme.radius)
        .overflow_hidden()
        .border_1()
        .border_color(theme.border);
    let note = |text: String| {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(text)
    };
    let body = match state {
        CardState::Empty => frame
            .border_dashed()
            .child(note(t!("production.not_generated").into())),
        CardState::Busy(word) => frame.border_dashed().child(note(format!("◐ {word}"))),
        CardState::Done(path) | CardState::Stale(path) | CardState::Review(path) => frame
            .relative()
            .child(img(path.clone()).size_full().object_fit(ObjectFit::Cover)),
    };
    let badge = match state {
        CardState::Done(_) => Some(("✓".into(), theme.success)),
        CardState::Stale(_) => Some((t!("production.stale"), theme.warning)),
        CardState::Review(_) => Some((t!("production.review"), theme.warning)),
        _ => None,
    };
    div().child(body.when_some(badge, |el, (text, color)| {
        el.child(
            div()
                .absolute()
                .top_1()
                .right_1()
                .px_1()
                .rounded(theme.radius)
                .bg(theme.background.opacity(0.85))
                .text_xs()
                .text_color(color)
                .child(text),
        )
    }))
}

/// Video result card. Clicking selects it; the detail panel plays it (`detail::Player`).
fn video_card(
    id: impl Into<ElementId>,
    state: &CardState,
    poster: Option<std::path::PathBuf>,
    w: Rems,
    h: Rems,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let (text, color) = match state {
        CardState::Empty => (
            t!("production.not_generated").into(),
            theme.muted_foreground,
        ),
        CardState::Busy(word) => (format!("◐ {word}"), theme.muted_foreground),
        CardState::Done(_) => ("✓".to_string(), theme.success),
        CardState::Stale(_) => (t!("production.stale").into(), theme.warning),
        CardState::Review(_) => (t!("production.review").into(), theme.warning),
    };
    let has_video = matches!(
        state,
        CardState::Done(_) | CardState::Stale(_) | CardState::Review(_)
    );
    let base = div()
        .id(id)
        .relative()
        .w(w)
        .h(h)
        .flex_none()
        .overflow_hidden()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border);
    if !has_video {
        return base
            .border_dashed()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1()
            .text_xs()
            .text_color(color)
            .child(Icon::new(IconName::Film).text_color(theme.muted_foreground.opacity(0.6)))
            .child(text);
    }
    // The first frame as a poster, dimmed, with a play mark and the state in the corner.
    base.bg(theme.background)
        .when_some(poster, |el, p| {
            el.child(
                img(p)
                    .size_full()
                    .object_fit(ObjectFit::Cover)
                    .opacity(0.55),
            )
        })
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .size(rems(2.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(theme.background.opacity(0.75))
                        .child(Icon::new(IconName::Play).size_4()),
                ),
        )
        .child(
            div()
                .absolute()
                .top_1()
                .right_1()
                .px_1()
                .rounded(theme.radius)
                .bg(theme.background.opacity(0.85))
                .text_xs()
                .text_color(color)
                .child(text),
        )
}

pub(crate) fn open_file(path: &std::path::Path) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    if let Err(e) = std::process::Command::new(program).arg(path).spawn() {
        log::warn!("could not open {}: {e}", path.display());
    }
}

fn busy_word(jobs: &[JobView], target_kind: &str, target_id: i64) -> Option<Cow<'static, str>> {
    // Video jobs target shots too but have their own card.
    jobs.iter()
        .find(|j| {
            j.target_kind == target_kind
                && j.target_id == target_id
                && j.kind != "video.shot"
                && j.kind != "video.motion"
        })
        .map(|j| {
            if j.status == "running" {
                t!("shell.job_running")
            } else {
                t!("shell.job_queued")
            }
        })
}

/// A page title with the run button at the right.
fn page_header(title: Cow<'static, str>, run: &Entity<RunButton>) -> Div {
    h_flex()
        .justify_between()
        .child(div().text_lg().font_semibold().child(title))
        .child(run.clone())
}

pub struct AssetsPage {
    studio: Arc<Studio>,
    project_id: i64,
    pub(crate) cards: Vec<(Asset, CardState)>,
    /// The project's art style (`styles.toml` key).
    style: Option<String>,
    run: Entity<RunButton>,
}

impl AssetsPage {
    pub fn new(studio: Arc<Studio>, project_id: i64, run: Entity<RunButton>) -> Self {
        let mut this = Self {
            studio,
            project_id,
            cards: vec![],
            style: None,
            run,
        };
        this.reload();
        this
    }

    pub fn reload(&mut self) {
        let s = &self.studio;
        self.style = s
            .get_project(self.project_id)
            .ok()
            .and_then(|p| p.style_key);
        let active = s
            .queue(self.project_id)
            .map(|q| q.active)
            .unwrap_or_default();
        self.cards = s
            .list_assets(self.project_id)
            .unwrap_or_default()
            .into_iter()
            .map(|a| {
                let state = asset_state(s, &a, &active);
                (a, state)
            })
            .collect();
    }
}

fn asset_state(s: &Studio, a: &Asset, active: &[JobView]) -> CardState {
    if let Some(word) = busy_word(active, &a.kind, a.id) {
        return CardState::Busy(word);
    }
    let Ok(Some(g)) = s.selected_generation(&a.kind, a.id, "ref_sheet") else {
        return CardState::Empty;
    };
    let Ok(path) = s.media_path(&g) else {
        return CardState::Empty;
    };
    let fresh = s
        .compile_asset(a)
        .is_ok_and(|c| c.input_hash == g.input_hash);
    if fresh {
        CardState::Done(path)
    } else {
        CardState::Stale(path)
    }
}

impl Render for AssetsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mut page = v_flex()
            .size_full()
            .p_6()
            .gap_4()
            .overflow_y_scrollbar()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        div()
                            .text_lg()
                            .font_semibold()
                            .child(t!("production.assets")),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(style_picker(self.style.clone(), self.project_id, cx))
                            .child(self.run.clone()),
                    ),
            );
        if self.cards.is_empty() {
            return page.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(t!("production.assets_empty")),
            );
        }
        for kind in ["character", "location", "prop"] {
            let title = t!(format!("production.kind_{kind}"));
            let cards: Vec<_> = self.cards.iter().filter(|(a, _)| a.kind == kind).collect();
            if cards.is_empty() {
                continue;
            }
            page = page.child(div().font_semibold().child(title)).child(
                h_flex()
                    .flex_wrap()
                    .gap_3()
                    .children(cards.into_iter().map(|(a, state)| {
                        let (w, h) = if kind == "prop" {
                            (rems(9.), rems(9.))
                        } else {
                            (rems(16.), rems(9.))
                        };
                        let (name, desc) = (a.name.clone(), a.description.clone());
                        let voice = (kind == "character").then(|| (self.studio.clone(), a.id));
                        let path = match state {
                            CardState::Done(p) | CardState::Stale(p) | CardState::Review(p) => {
                                Some(p.clone())
                            }
                            _ => None,
                        };
                        v_flex()
                            // Asset ids are only unique within a kind.
                            .id(SharedString::from(format!("asset-{kind}-{}", a.id)))
                            .w(w)
                            .gap_1()
                            .cursor_pointer()
                            .on_click(move |_, window, cx| {
                                open_asset(
                                    name.clone(),
                                    desc.clone(),
                                    path.clone(),
                                    voice.clone(),
                                    window,
                                    cx,
                                )
                            })
                            .child(media_card((kind, a.id as u64), state, w, h, cx))
                            .child(div().text_sm().font_semibold().child(a.name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .line_clamp(2)
                                    .child(a.description.clone()),
                            )
                            .test_support()
                    })),
            );
        }
        page
    }
}

/// Art style ▾: changing it makes every reference image and first frame stale.
fn style_picker(
    current: Option<String>,
    project_id: i64,
    cx: &mut Context<AssetsPage>,
) -> impl IntoElement {
    let styles = studio_core::compiler::vocab::style_list();
    let shown = current
        .as_deref()
        .and_then(|k| styles.iter().find(|(key, _)| *key == k))
        .map_or_else(|| t!("style.none").into(), |(k, _)| vocab::style_label(k));
    let this = cx.entity().downgrade();
    Button::new("style")
        .small()
        .outline()
        .label(t!("production.style", name = shown))
        .dropdown_menu(move |mut menu, _, _| {
            menu = menu.scrollable(true).max_h(px(480.));
            let mut group = "";
            for (key, style) in &styles {
                if style.group != group {
                    group = &style.group;
                    menu = menu.label(vocab::style_group_label(group));
                }
                let this = this.clone();
                let key = key.to_string();
                menu = menu.item(
                    PopupMenuItem::new(vocab::style_label(&key))
                        .checked(current.as_deref() == Some(key.as_str()))
                        .on_click(move |_, window, cx| {
                            let _ = this.update(cx, |page, cx| {
                                if let Err(e) = page.studio.set_style(project_id, Some(&key), None)
                                {
                                    window.push_notification(format!("{e:#}"), cx);
                                }
                                page.reload();
                                cx.notify();
                            });
                        }),
                );
            }
            menu
        })
}

/// Large image and the full description, which the card clamps to two lines. Characters also
/// get their voice (`voice`: the studio and character id).
fn open_asset(
    name: String,
    desc: String,
    path: Option<PathBuf>,
    voice: Option<(Arc<Studio>, i64)>,
    window: &mut Window,
    cx: &mut App,
) {
    let voice_input = voice.as_ref().map(|(studio, id)| {
        let current = studio.voice(*id).ok().flatten().unwrap_or_default();
        cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(current)
                .placeholder(t!("production.voice_placeholder"))
        })
    });
    window.open_dialog(cx, move |dialog, _, cx| {
        let muted = cx.theme().muted_foreground;
        let voice_row = voice
            .clone()
            .zip(voice_input.clone())
            .map(|((studio, id), input)| {
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(t!("production.voice")),
                    )
                    .child(div().flex_1().child(Input::new(&input).id("voice")))
                    .child(
                        Button::new("voice-save")
                            .small()
                            .outline()
                            .label(t!("common.save"))
                            .on_click(move |_, window, cx| {
                                let v = input.read(cx).value().to_string();
                                let msg = match studio.set_voice(id, &v) {
                                    Ok(()) => t!("production.voice_saved").to_string(),
                                    Err(e) => format!("{e:#}"),
                                };
                                window.push_notification(msg, cx);
                            }),
                    )
            });
        dialog.title(name.clone()).w(px(960.)).child(
            v_flex()
                .gap_3()
                .children(voice_row)
                .when_some(path.clone(), |el, p| {
                    let open = p.clone();
                    el.child(img(p).w_full().h(px(520.)).object_fit(ObjectFit::Contain))
                        .child(
                            h_flex().justify_end().child(
                                Button::new("asset-open")
                                    .small()
                                    .ghost()
                                    .icon(IconName::ExternalLink)
                                    .label(t!("production.open_viewer"))
                                    .on_click(move |_, _, _| open_file(&open)),
                            ),
                        )
                })
                .child(
                    div()
                        .id("asset-desc")
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .text_sm()
                        .text_color(muted)
                        .child(desc.clone()),
                ),
        )
    });
}

pub struct StoryboardPage {
    pub(crate) studio: Arc<Studio>,
    project_id: i64,
    pub(crate) episodes: Vec<Episode>,
    pub(crate) episode_id: Option<i64>,
    scenes: Vec<Scene>,
    pub(crate) rows: Vec<(Shot, CardState)>,
    videos: HashMap<i64, CardState>,
    /// Clicked card: (shot, slot) and what the detail panel shows for it.
    pub(crate) selected: Option<(i64, Slot)>,
    pub(crate) detail: Option<Detail>,
    /// The detail panel's video player, kept across reloads.
    pub(crate) player: Option<detail::Player>,
    /// Manual box on the first-frame preview: drag start and end, 0–1 of the preview.
    pub(crate) boxing: Option<[Point<f32>; 2]>,
    pub(crate) drawing: bool,
    /// The preview's bounds in the window, from the last paint.
    pub(crate) preview_bounds: Rc<Cell<Bounds<Pixels>>>,
    aspect: String,
    run: Entity<RunButton>,
}

impl StoryboardPage {
    pub fn new(studio: Arc<Studio>, project_id: i64, run: Entity<RunButton>) -> Self {
        let aspect = studio
            .get_project(project_id)
            .map(|p| p.aspect_ratio)
            .unwrap_or_default();
        let mut this = Self {
            studio,
            project_id,
            episodes: vec![],
            episode_id: None,
            scenes: vec![],
            rows: vec![],
            videos: HashMap::new(),
            selected: None,
            detail: None,
            player: None,
            boxing: None,
            drawing: false,
            preview_bounds: Rc::default(),
            aspect,
            run,
        };
        this.reload();
        this
    }

    pub fn reload(&mut self) {
        let s = &self.studio;
        self.episodes = s.list_episodes(self.project_id).unwrap_or_default();
        if self
            .episode_id
            .is_none_or(|id| !self.episodes.iter().any(|e| e.id == id))
        {
            self.episode_id = self.episodes.first().map(|e| e.id);
        }
        let Some(ep) = self.episode_id else {
            self.scenes.clear();
            self.rows.clear();
            return;
        };
        let waiting: Vec<i64> = s
            .list_reviews(self.project_id)
            .unwrap_or_default()
            .iter()
            .map(|r| r.generation_id)
            .collect();
        let active = s
            .queue(self.project_id)
            .map(|q| q.active)
            .unwrap_or_default();
        self.scenes = s.list_scenes(ep).unwrap_or_default();
        self.rows = s
            .list_shots(ep)
            .unwrap_or_default()
            .into_iter()
            .map(|shot| {
                let state = frame_state(s, &shot, &active, &waiting);
                (shot, state)
            })
            .collect();
        self.videos = self
            .rows
            .iter()
            .map(|(shot, _)| (shot.id, video_state(s, shot, &active, &waiting)))
            .collect();
        // Keep the panel in step; drop it when its shot left this episode.
        self.detail = self
            .selected
            .filter(|(id, _)| self.rows.iter().any(|(r, _)| r.id == *id))
            .and_then(|(id, slot)| detail::load(&self.studio, id, slot));
        if self.detail.is_none() {
            self.selected = None;
        }
    }

    pub(crate) fn select(&mut self, shot_id: i64, slot: Slot) {
        self.selected = Some((shot_id, slot));
        self.boxing = None;
        self.detail = detail::load(&self.studio, shot_id, slot);
    }
}

/// `waiting`: generation ids with a pending review.
fn video_state(s: &Studio, shot: &Shot, active: &[JobView], waiting: &[i64]) -> CardState {
    if let Some(word) = active
        .iter()
        .find(|j| (j.kind == "video.shot" || j.kind == "video.motion") && j.target_id == shot.id)
        .map(|j| match j.status.as_str() {
            "running" => t!("shell.job_running"),
            "waiting_external" => t!("production.waiting_service"),
            _ => t!("shell.job_queued"),
        })
    {
        return CardState::Busy(word);
    }
    let Ok(Some(g)) = s.selected_generation("shot", shot.id, "video") else {
        return CardState::Empty;
    };
    let Ok(path) = s.media_path(&g) else {
        return CardState::Empty;
    };
    let fresh = s
        .video_input_hash(shot)
        .is_ok_and(|h| h.as_ref() == Some(&g.input_hash));
    match (fresh, waiting.contains(&g.id)) {
        (false, _) => CardState::Stale(path),
        (true, true) => CardState::Review(path),
        _ => CardState::Done(path),
    }
}

fn frame_state(s: &Studio, shot: &Shot, active: &[JobView], waiting: &[i64]) -> CardState {
    if let Some(word) =
        busy_word(active, "shot", shot.id).or_else(|| busy_word(active, "scene", shot.scene_id))
    {
        return CardState::Busy(word);
    }
    let Ok(Some(g)) = s.selected_generation("shot", shot.id, "first") else {
        return CardState::Empty;
    };
    let Ok(path) = s.media_path(&g) else {
        return CardState::Empty;
    };
    let fresh = s.frame_input_hash(shot).is_ok_and(|h| h == g.input_hash);
    match (fresh, waiting.contains(&g.id)) {
        (false, _) => CardState::Stale(path),
        (true, true) => CardState::Review(path),
        _ => CardState::Done(path),
    }
}

impl Render for StoryboardPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_player(cx);
        let panel = self.detail.as_ref().map(|d| {
            let boxed = self.boxing.map(detail::box_region);
            let bounds = self.preview_bounds.clone();
            detail::render(
                d,
                self.player.as_ref(),
                boxed,
                bounds,
                &self.aspect,
                window,
                cx,
            )
            .into_any_element()
        });
        h_flex()
            .size_full()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.render_board(cx)),
            )
            .children(panel)
    }
}

impl StoryboardPage {
    fn render_board(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let picked = self.episode_id;
        let done = self
            .rows
            .iter()
            .filter(|(_, s)| matches!(s, CardState::Done(_)))
            .count();
        let attention = self
            .rows
            .iter()
            .filter(|(_, s)| matches!(s, CardState::Stale(_) | CardState::Review(_)))
            .count()
            + self
                .videos
                .values()
                .filter(|s| matches!(s, CardState::Stale(_) | CardState::Review(_)))
                .count();
        let header = h_flex()
            .gap_3()
            .child(
                div()
                    .text_lg()
                    .font_semibold()
                    .child(t!("production.storyboard")),
            )
            .when(!self.episodes.is_empty(), |el| {
                el.child(
                    ButtonGroup::new("episodes")
                        .outline()
                        .small()
                        .children(self.episodes.iter().map(|e| {
                            Button::new(("episode", e.id as u64))
                                .label(t!("production.episode", n = e.number))
                                .selected(Some(e.id) == picked)
                        }))
                        .on_click(cx.listener(|this, clicked: &Vec<usize>, _, cx| {
                            if let Some(e) = clicked.first().and_then(|&i| this.episodes.get(i)) {
                                this.episode_id = Some(e.id);
                                this.reload();
                                cx.notify();
                            }
                        })),
                )
            })
            .when(!self.rows.is_empty(), |el| {
                el.child(div().text_sm().text_color(muted).child(format!(
                    "{}{}",
                    t!("production.shot_count", n = self.rows.len(), done = done),
                    if attention > 0 {
                        t!("production.attention", n = attention).into()
                    } else {
                        String::new()
                    }
                )))
            });
        let mut page = v_flex()
            .size_full()
            .p_6()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                h_flex()
                    .justify_between()
                    .child(header)
                    .child(self.run.clone()),
            );
        if self.rows.is_empty() {
            let ready = self
                .episodes
                .iter()
                .find(|e| Some(e.id) == picked)
                .is_some_and(|e| e.status == "scenes_confirmed");
            return page.child(div().text_sm().text_color(muted).child(if ready {
                t!("production.no_shots")
            } else {
                t!("production.confirm_scenes_first")
            }));
        }
        let (fw, fh) = match self.aspect.as_str() {
            "16:9" => (rems(12.), rems(6.75)),
            "1:1" => (rems(8.), rems(8.)),
            "4:3" => (rems(10.), rems(7.5)),
            "3:4" => (rems(7.5), rems(10.)),
            _ => (rems(6.), rems(10.67)),
        };
        let names: HashMap<i64, String> = self
            .studio
            .list_assets(self.project_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.kind == "character")
            .map(|a| (a.id, a.name))
            .collect();
        let page_handle = cx.entity().downgrade();
        // Last-frame chaining needs a video here and a next shot in this episode.
        let last = self.rows.last().map(|(s, _)| s.id);
        let linkable = |id: i64| {
            Some(id) != last
                && matches!(
                    self.videos.get(&id),
                    Some(CardState::Done(_) | CardState::Stale(_) | CardState::Review(_))
                )
        };
        for scene in &self.scenes {
            let shots: Vec<_> = self
                .rows
                .iter()
                .filter(|(s, _)| s.scene_id == scene.id)
                .collect();
            page = page.child(
                div()
                    .mt_2()
                    .pb_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_sm()
                    .font_semibold()
                    .child(t!(
                        "production.scene",
                        n = scene.number,
                        location = scene.location.clone().unwrap_or_default()
                    )),
            );
            for (shot, state) in shots {
                let s = &shot.spec;
                let line = shot.dialogue.first().map(|l| {
                    let who = l
                        .character_id
                        .and_then(|id| names.get(&id))
                        .cloned()
                        .unwrap_or_else(|| t!("production.narrator").into());
                    format!("{who}: {}", l.text)
                });
                let id = shot.id;
                let picked_slot = self
                    .selected
                    .filter(|(s, _)| *s == id)
                    .map(|(_, slot)| slot);
                let pick = |slot: Slot| {
                    let page = page_handle.clone();
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        let _ = page.update(cx, |this, cx| {
                            this.select(id, slot);
                            cx.notify();
                        });
                    }
                };
                let shot_card = v_flex()
                    .id(("shot-card", id as u64))
                    .cursor_pointer()
                    .on_click(pick("shot"))
                    // Drop a video on the card to make it the performance reference.
                    .drag_over::<ExternalPaths>(|style, _, _, cx| {
                        style.border_color(cx.theme().primary)
                    })
                    .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                        if let Some(p) = paths.paths().first() {
                            this.set_performance(id, p, window, cx);
                        }
                    }))
                    .w(rems(14.))
                    .h(fh)
                    .flex_none()
                    .p_2()
                    .gap_1()
                    .border_1()
                    .border_color(if picked_slot == Some("shot") {
                        theme.primary
                    } else {
                        theme.border
                    })
                    .rounded(theme.radius)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().font_semibold().child(shot.address()))
                            .when(shot.locked, |el| {
                                el.child(div().text_xs().text_color(muted).child(t!("detail.lock")))
                            })
                            .when(
                                shot.spec.mode == studio_core::compiler::spec::GenMode::motion_ref,
                                |el| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.primary)
                                            .child(t!("production.performance")),
                                    )
                                },
                            ),
                    )
                    .child(div().text_sm().child(format!(
                        "{} · {} · {}",
                        label("size", &s.size),
                        label("angle_v", &s.angle_v),
                        label("movement", &s.movement)
                    )))
                    .children(line.map(|l| div().text_sm().line_clamp(2).child(l)))
                    .child(div().text_xs().text_color(muted).child(t!(
                        "common.seconds",
                        n = format!("{:.1}", s.duration_ms as f64 / 1000.0)
                    )));
                page = page.child(
                    h_flex()
                        .id(("shot-row", shot.id as u64))
                        .gap_2()
                        .items_center()
                        .child(shot_card.test_support())
                        .child(div().text_color(muted).child("→"))
                        .child(
                            div()
                                .id(("pick-first", id as u64))
                                .cursor_pointer()
                                .rounded(theme.radius)
                                .when(picked_slot == Some("first"), |el| {
                                    el.border_2().border_color(theme.primary)
                                })
                                .on_click(pick("first"))
                                .child(media_card(("first", id as u64), state, fw, fh, cx))
                                .test_support(),
                        )
                        .child(div().text_color(muted).child("→"))
                        .child(
                            video_card(
                                ("video", id as u64),
                                self.videos.get(&id).unwrap_or(&CardState::Empty),
                                match state {
                                    CardState::Done(p)
                                    | CardState::Stale(p)
                                    | CardState::Review(p) => Some(p.clone()),
                                    _ => None,
                                },
                                fw,
                                fh,
                                cx,
                            )
                            .cursor_pointer()
                            .when(picked_slot == Some("video"), |el| {
                                el.border_2().border_color(theme.primary)
                            })
                            .on_click(pick("video"))
                            .test_support(),
                        )
                        .when(linkable(shot.id), |el| {
                            let id = shot.id;
                            el.child(
                                Button::new(("tail", id as u64))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Link)
                                    .label(t!("production.link_next"))
                                    .tooltip(t!("production.link_next_tip"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Err(e) = this.studio.link_tail_frame(id) {
                                            window.push_notification(format!("{e:#}"), cx);
                                        }
                                        this.reload();
                                        cx.notify();
                                    })),
                            )
                        }),
                );
            }
        }
        page
    }
}

/// ④ Final cut: the merged episode and its subtitles. Uses the episode picked on ③.
pub struct FinalPage {
    studio: Arc<Studio>,
    pub(crate) episode_id: Option<i64>,
    pub(crate) merged: Option<(PathBuf, bool, u32)>,
    voiced: (usize, usize),
    /// Stats for the whole project.
    pub(crate) metrics: Option<studio_core::metrics::Metrics>,
    run: Entity<RunButton>,
}

impl FinalPage {
    pub fn new(studio: Arc<Studio>, run: Entity<RunButton>) -> Self {
        Self {
            studio,
            episode_id: None,
            merged: None,
            voiced: (0, 0),
            metrics: None,
            run,
        }
    }

    pub fn reload(&mut self, episode_id: Option<i64>) {
        self.episode_id = episode_id;
        self.merged = None;
        self.voiced = (0, 0);
        let Some(ep) = episode_id else {
            return;
        };
        let s = &self.studio;
        self.metrics = s
            .get_episode(ep)
            .ok()
            .and_then(|e| s.metrics(e.project_id).ok());
        let shots = s.list_shots(ep).unwrap_or_default();
        for shot in &shots {
            if let Ok(Some(h)) = s.dialogue_input_hash(shot) {
                self.voiced.1 += 1;
                if s.selected_generation("shot", shot.id, "dialogue")
                    .ok()
                    .flatten()
                    .is_some_and(|g| g.input_hash == h)
                {
                    self.voiced.0 += 1;
                }
            }
        }
        if let Ok(Some(g)) = s.selected_generation("episode", ep, "merged")
            && let Ok(path) = s.media_path(&g)
        {
            // Fresh when it was rendered from the timeline the episode has now.
            let fresh = s.render_input_hash(ep).is_ok_and(|h| h == g.input_hash);
            self.merged = Some((path, fresh, g.duration_ms.unwrap_or(0)));
        }
    }
}

impl Render for FinalPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let page = v_flex()
            .size_full()
            .p_6()
            .gap_4()
            .child(page_header(t!("production.final"), &self.run));
        if self.episode_id.is_none() {
            return page.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(t!("production.no_episodes")),
            );
        }
        let (done, all) = self.voiced;
        let page = page.child(div().text_sm().text_color(muted).child(t!(
            "production.final_hint",
            done = done,
            all = all
        )));
        // The result first: that's what people come here for.
        let result = match self.merged.clone() {
            None => ui::card(cx).child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(t!("production.no_final")),
            ),
            Some((path, fresh, ms)) => {
                let srt = path.with_file_name("subtitles.srt");
                ui::card(cx).child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(Icon::new(IconName::Film).size_6())
                        .child(
                            v_flex()
                                .flex_1()
                                .child(div().font_semibold().child(t!("production.episode_final")))
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(if fresh {
                                            theme.success
                                        } else {
                                            theme.warning
                                        })
                                        .child(format!(
                                            "{} · {}",
                                            t!(
                                                "common.seconds",
                                                n = format!("{:.1}", ms as f64 / 1000.0)
                                            ),
                                            if fresh {
                                                t!("production.fresh")
                                            } else {
                                                t!("production.final_stale")
                                            }
                                        )),
                                ),
                        )
                        .child(
                            Button::new("open-merged")
                                .primary()
                                .icon(IconName::Play)
                                .label(t!("production.play"))
                                .on_click(move |_, _, _| open_file(&path)),
                        )
                        .child(
                            Button::new("open-srt")
                                .outline()
                                .label(t!("production.open_srt"))
                                .on_click(move |_, _, _| open_file(&srt)),
                        ),
                )
            }
        };
        let stats = self.metrics.as_ref().map(|m| {
            let pct = |x: f64| format!("{:.0}%", x * 100.0);
            v_flex()
                .mt_2()
                .gap_2()
                .child(div().font_semibold().child(t!("production.stats")))
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_3()
                        .child(ui::stat(
                            t!("production.usable_rate"),
                            t!(
                                "production.usable_value",
                                pct = pct(m.usable_rate),
                                usable = m.usable,
                                shots = m.shots
                            ),
                            cx,
                        ))
                        .child(ui::stat(
                            t!("production.cost_per_minute"),
                            m.cost_per_minute.map_or("-".into(), |c| format!("¥{c:.2}")),
                            cx,
                        ))
                        .child(ui::stat(
                            t!("production.rework_rate"),
                            pct(m.rework_rate),
                            cx,
                        ))
                        .child(ui::stat(
                            t!("production.interventions"),
                            t!("production.times", n = m.interventions),
                            cx,
                        ))
                        .child(ui::stat(
                            t!("production.degraded_rate"),
                            pct(m.degraded_rate),
                            cx,
                        ))
                        .child(ui::stat(
                            t!("production.time"),
                            t!(
                                "common.seconds",
                                n = format!(
                                    "{:.0}/{:.0}/{:.0}",
                                    m.queue_ms as f64 / 1000.0,
                                    m.exec_ms as f64 / 1000.0,
                                    m.external_ms as f64 / 1000.0
                                )
                            ),
                            cx,
                        )),
                )
                .children(
                    m.by_template
                        .iter()
                        .filter(|_| m.by_template.len() > 1)
                        .map(|t| {
                            div().text_sm().text_color(muted).child(t!(
                                "production.template_row",
                                key = t.key,
                                version = t.version,
                                shots = t.shots,
                                pct = pct(t.usable_rate)
                            ))
                        }),
                )
        });
        page.child(result).children(stats)
    }
}
