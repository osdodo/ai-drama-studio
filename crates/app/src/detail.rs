//! Detail panel for a selected shot: preview, versions, common fields, and the
//! "needs attention" block where QA results are reviewed. Lives on the right of ③ Storyboard.

use std::{borrow::Cow, path::PathBuf};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, StyledExt as _,
    WindowExt as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use studio_core::{
    Studio,
    compiler::vocab::{key_of, label},
    generations::Generation,
    qa::{QaIssue, ReviewView},
    revisions::Actor,
    shots::Shot,
};

use crate::production::{StoryboardPage, open_file};

/// Which card was clicked: the shot itself, its first frame, or its video.
pub type Slot = &'static str;

pub struct Detail {
    pub shot: Shot,
    pub slot: Slot,
    /// Newest first.
    pub versions: Vec<Generation>,
    pub preview: Option<PathBuf>,
    /// The selected video's file, for the player.
    pub video_file: Option<PathBuf>,
    /// Performance reference video, when the shot has one.
    pub performance: Option<PathBuf>,
    /// The selected version of `slot`, its QA issues and pending review.
    pub current: Option<Generation>,
    pub issues: Vec<QaIssue>,
    pub review: Option<ReviewView>,
    /// Every pipeline template key, for "pin template".
    pub pipelines: Vec<String>,
    /// The shot's pipeline: (node id, node type), for "skip a step".
    pub nodes: Vec<(String, String)>,
}

/// The in-panel player: the selected video as frames (`media::frames`), stepped by a timer, so
/// a QA issue can be shown at its time. Silent; the system player has the sound.
pub struct Player {
    pub generation_id: i64,
    /// Empty while the frames are being made.
    pub frames: Vec<PathBuf>,
    pub at: usize,
    pub playing: bool,
    /// Bumped on every play/pause, so only the newest timer keeps stepping.
    token: usize,
}

pub const PLAYER_FPS: u32 = 10;

const SIZES: &[&str] = &["els", "ls", "mls", "ms", "mcu", "cu", "ecu"];
const ANGLES: &[&str] = &["overhead", "high", "eye", "low", "worm"];
const MOVES: &[&str] = &[
    "static", "push_in", "pull_out", "pan", "tilt", "dolly", "truck", "crane", "orbit", "tracking",
    "handheld", "zoom",
];
const SECONDS: &[u32] = &[1, 2, 3, 4, 5, 6, 8, 10, 12, 15];
/// Rejection reasons, the QA `Check` names (used to calibrate automatic QA).
const CHECKS: &[&str] = &[
    "anatomy",
    "artifact",
    "character_consistency",
    "spec_adherence",
    "continuity",
    "motion",
];

fn check_label(check: &str) -> Cow<'static, str> {
    t!(format!("check.{check}"))
}

/// The display name ("first-frame QA") for a node `frame_qa` of type `qa_gate`.
fn node_label(kind: &str, id: &str) -> String {
    match kind {
        "keyframe" | "video" | "tts" | "motion" => t!(format!("node.{kind}")).into(),
        "qa_gate" if id.contains("frame") => t!("node.frame_qa").into(),
        "qa_gate" if id.contains("video") => t!("node.video_qa").into(),
        "qa_gate" => t!("node.qa", id = id).into(),
        _ => id.to_string(),
    }
}

fn reason_label(reason: &str) -> Cow<'static, str> {
    match reason {
        "initial" | "stale" | "manual" | "qa_rework" | "degraded" => t!(format!("reason.{reason}")),
        _ => t!("reason.other"),
    }
}

pub fn load(s: &Studio, shot_id: i64, slot: Slot) -> Option<Detail> {
    let shot = s.get_shot(shot_id).ok()?;
    let media_slot = if slot == "shot" { "first" } else { slot };
    let versions = if slot == "shot" {
        vec![]
    } else {
        s.list_generations("shot", shot_id, slot)
            .unwrap_or_default()
    };
    let current = s
        .selected_generation("shot", shot_id, media_slot)
        .ok()
        .flatten();
    // A video is previewed by its first frame; the player opens on demand.
    let preview = s
        .selected_generation("shot", shot_id, "first")
        .ok()
        .flatten()
        .and_then(|g| s.media_path(&g).ok());
    let (issues, review) = match (&current, slot) {
        (Some(g), "first" | "video") => (
            s.qa_issues(g.id).unwrap_or_default(),
            s.list_reviews(g.project_id)
                .unwrap_or_default()
                .into_iter()
                .find(|r| r.generation_id == g.id),
        ),
        _ => (vec![], None),
    };
    let video_file = s
        .selected_generation("shot", shot_id, "video")
        .ok()
        .flatten()
        .and_then(|g| s.media_path(&g).ok());
    let performance = s
        .performance(&shot)
        .ok()
        .flatten()
        .and_then(|g| s.media_path(&g).ok())
        .filter(|_| shot.spec.mode == studio_core::compiler::spec::GenMode::motion_ref);
    let pipelines = s
        .pipelines()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.key)
        .collect();
    let nodes = s
        .pipeline_for(&shot)
        .map(|p| p.nodes.into_iter().map(|(id, n)| (id, n.kind)).collect())
        .unwrap_or_default();
    Some(Detail {
        pipelines,
        nodes,
        performance,
        shot,
        slot,
        versions,
        preview,
        video_file,
        current: current.filter(|_| slot != "shot"),
        issues,
        review,
    })
}

impl StoryboardPage {
    /// Makes the player follow the panel: frames for the selected video, nothing otherwise.
    pub(crate) fn sync_player(&mut self, cx: &mut Context<Self>) {
        let want = self
            .detail
            .as_ref()
            .filter(|d| d.slot == "video")
            .and_then(|d| Some((d.current.as_ref()?.id, d.video_file.clone()?)));
        let Some((gid, file)) = want else {
            self.player = None;
            return;
        };
        if self.player.as_ref().is_some_and(|p| p.generation_id == gid) {
            return;
        }
        self.player = Some(Player {
            generation_id: gid,
            frames: vec![],
            at: 0,
            playing: false,
            token: 0,
        });
        let task = cx.background_spawn(async move {
            studio_core::media::frames(&file, &file.with_extension("frames"), PLAYER_FPS)
        });
        cx.spawn(async move |this, cx| {
            let frames = task.await;
            this.update(cx, |this, cx| {
                if let Some(p) = this.player.as_mut().filter(|p| p.generation_id == gid) {
                    match frames {
                        Ok(f) => p.frames = f,
                        Err(e) => log::warn!("player frames: {e:#}"),
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Shows the frame at `ms` and stops there.
    pub(crate) fn seek(&mut self, ms: u32, cx: &mut Context<Self>) {
        if let Some(p) = self.player.as_mut() {
            let i = (ms as usize * PLAYER_FPS as usize) / 1000;
            p.at = i.min(p.frames.len().saturating_sub(1));
            p.playing = false;
            p.token += 1;
            cx.notify();
        }
    }

    pub(crate) fn toggle_play(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.player.as_mut().filter(|p| !p.frames.is_empty()) else {
            return;
        };
        p.playing = !p.playing;
        p.token += 1;
        if !p.playing {
            return cx.notify();
        }
        if p.at + 1 >= p.frames.len() {
            p.at = 0;
        }
        let (gid, token) = (p.generation_id, p.token);
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(1000 / PLAYER_FPS as u64))
                    .await;
                let more = this
                    .update(cx, |this, cx| {
                        let Some(p) = this
                            .player
                            .as_mut()
                            .filter(|p| p.generation_id == gid && p.token == token && p.playing)
                        else {
                            return false;
                        };
                        p.at += 1;
                        if p.at + 1 >= p.frames.len() {
                            p.at = p.frames.len() - 1;
                            p.playing = false;
                        }
                        cx.notify();
                        p.playing
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        })
        .detach();
    }

    fn patch(
        &mut self,
        field: &'static str,
        value: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(d) = &self.detail else { return };
        let patch = serde_json::json!({ field: value });
        if let Err(e) = self.studio.patch_shot(d.shot.id, &patch, Actor::User) {
            window.push_notification(format!("{e:#}"), cx);
        }
        self.reload();
        cx.notify();
    }

    fn pick_performance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.detail.as_ref().map(|d| d.shot.id) else {
            return;
        };
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t!("detail.pick_performance").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                this.set_performance(id, &path, window, cx)
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn set_performance(
        &mut self,
        shot: i64,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let r = self.studio.set_performance(shot, path).map(|_| ());
        if r.is_ok() {
            window.push_notification(t!("detail.performance_set"), cx);
        }
        self.act(r, window, cx);
    }

    fn act(&mut self, result: anyhow::Result<()>, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = result {
            window.push_notification(format!("{e:#}"), cx);
        }
        self.reload();
        cx.notify();
    }
}

/// A drag on the preview as `[x, y, w, h]`, 0–1 of the picture.
pub fn box_region([a, b]: [Point<f32>; 2]) -> [f32; 4] {
    [
        a.x.min(b.x),
        a.y.min(b.y),
        (a.x - b.x).abs(),
        (a.y - b.y).abs(),
    ]
}

/// Where `pos` falls inside `bounds`, 0–1 on each axis.
fn relative_in(bounds: Bounds<Pixels>, pos: Point<Pixels>) -> Point<f32> {
    let d = pos - bounds.origin;
    let (w, h) = (
        f32::from(bounds.size.width).max(1.),
        f32::from(bounds.size.height).max(1.),
    );
    point(
        (f32::from(d.x) / w).clamp(0., 1.),
        (f32::from(d.y) / h).clamp(0., 1.),
    )
}

/// `m:ss.s`
fn clock(ms: u32) -> String {
    format!("{}:{:04.1}", ms / 60_000, (ms % 60_000) as f64 / 1000.0)
}

/// Play / pause, a scrub bar with the QA issue times marked, and the system player for sound.
fn player_controls(
    d: &Detail,
    player: Option<&Player>,
    video: PathBuf,
    cx: &mut Context<StoryboardPage>,
) -> impl IntoElement {
    let theme = cx.theme().clone();
    let total_ms = d.current.as_ref().and_then(|g| g.duration_ms).unwrap_or(0);
    let frames = player.map_or(0, |p| p.frames.len());
    let at = player.map_or(0, |p| p.at);
    let playing = player.is_some_and(|p| p.playing);
    let now_ms = (at as u32 * 1000) / PLAYER_FPS;
    // One cell per frame, grouped down to at most 80 cells.
    let cells = frames.min(80);
    let bar = div()
        .relative()
        .h(px(10.))
        .w_full()
        .child(
            h_flex()
                .size_full()
                .rounded(px(3.))
                .overflow_hidden()
                .bg(theme.secondary)
                .children((0..cells).map(|c| {
                    let frame = c * frames / cells.max(1);
                    div()
                        .id(("scrub", c))
                        .flex_1()
                        .h_full()
                        .when(frame <= at, |el| el.bg(theme.primary.opacity(0.6)))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.seek((frame as u32 * 1000) / PLAYER_FPS, cx)
                            }),
                        )
                        .test_support()
                })),
        )
        .children(
            d.issues
                .iter()
                .filter_map(|i| i.at_ms)
                .filter(|_| total_ms > 0)
                .map(|ms| {
                    div()
                        .absolute()
                        .top_0()
                        .h_full()
                        .w(px(2.))
                        .left(relative((ms as f32 / total_ms as f32).min(1.)))
                        .bg(theme.danger)
                }),
        );
    v_flex().gap_1().child(bar).child(
        h_flex()
            .gap_2()
            .items_center()
            .child(
                Button::new("play")
                    .small()
                    .disabled(frames == 0)
                    .label(match (frames, playing) {
                        (0, _) => t!("detail.preparing"),
                        (_, true) => t!("detail.pause"),
                        _ => t!("detail.play"),
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{} / {}", clock(now_ms), clock(total_ms))),
            )
            .child(div().flex_1())
            .child(
                Button::new("play-external")
                    .xsmall()
                    .ghost()
                    .label(t!("detail.play_sound"))
                    .tooltip(t!("detail.play_sound_tip"))
                    .on_click(move |_, _, _| open_file(&video)),
            ),
    )
}

/// A field shown as `label [current ▾]`, choosing from vocab keys.
fn choice(
    id: &'static str,
    field: &'static str,
    keys: &'static [&'static str],
    current: String,
    this: WeakEntity<StoryboardPage>,
) -> impl IntoElement {
    let shown = label(field, &current);
    Button::new(id)
        .small()
        .outline()
        .label(format!("{shown} ▾"))
        .dropdown_menu(move |mut menu, _, _| {
            for key in keys {
                let label = label(field, key);
                let this = this.clone();
                menu = menu.item(PopupMenuItem::new(label).checked(*key == current).on_click(
                    move |_, window, cx| {
                        let _ = this.update(cx, |p, cx| {
                            p.patch(field, serde_json::json!(key), window, cx)
                        });
                    },
                ));
            }
            menu
        })
}

pub fn render(
    d: &Detail,
    player: Option<&Player>,
    boxed: Option<[f32; 4]>,
    preview_bounds: std::rc::Rc<std::cell::Cell<Bounds<Pixels>>>,
    aspect: &str,
    window: &mut Window,
    cx: &mut Context<StoryboardPage>,
) -> impl IntoElement {
    let _ = window;
    let theme = cx.theme().clone();
    let muted = theme.muted_foreground;
    let this = cx.entity().downgrade();
    let shot = &d.shot;
    let id = shot.id;
    let row = |name: Cow<'static, str>, control: AnyElement| {
        h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .w(rems(6.))
                    .flex_none()
                    .text_sm()
                    .text_color(muted)
                    .child(name),
            )
            .child(control)
    };

    // Preview, with the QA region boxed when there is one.
    let (pw, ph) = match aspect {
        "16:9" => (rems(20.), rems(11.25)),
        "1:1" => (rems(14.), rems(14.)),
        "4:3" => (rems(18.), rems(13.5)),
        "3:4" => (rems(12.), rems(16.)),
        _ => (rems(10.), rems(17.8)),
    };
    let region = d.issues.iter().find_map(|i| i.region);
    let frame = player.and_then(|p| p.frames.get(p.at)).cloned();
    // Manual box: drag on a first frame to box the part to redraw.
    let can_box = d.slot == "first" && d.current.is_some();
    let box_el = |[x, y, w, h]: [f32; 4], color: Hsla| {
        div()
            .absolute()
            .left(relative(x))
            .top(relative(y))
            .w(relative(w))
            .h(relative(h))
            .border_2()
            .border_color(color)
    };
    let seen = preview_bounds.clone();
    let preview = div()
        .id("preview")
        .test_support()
        .relative()
        .w(pw)
        .h(ph)
        .rounded(theme.radius)
        .overflow_hidden()
        .border_1()
        .border_color(theme.border)
        .map(|el| match frame.as_ref().or(d.preview.as_ref()) {
            Some(p) => el.child(img(p.clone()).size_full().object_fit(ObjectFit::Cover)),
            None => el
                .border_dashed()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(t!("detail.no_first_frame")),
                ),
        })
        .when_some(region.filter(|_| d.slot == "first"), |el, r| {
            el.child(box_el(r, theme.danger))
        })
        .when_some(boxed.filter(|_| can_box), |el, r| {
            el.child(box_el(r, theme.primary))
        })
        .when(can_box, |el| {
            el.cursor_crosshair()
                .child(
                    canvas(move |b, _, _| seen.set(b), |_, _, _, _| {})
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, e: &MouseDownEvent, _, cx| {
                        let p = relative_in(this.preview_bounds.get(), e.position);
                        this.boxing = Some([p, p]);
                        this.drawing = true;
                        cx.notify();
                    }),
                )
                .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                    if !this.drawing {
                        return;
                    }
                    if e.pressed_button != Some(MouseButton::Left) {
                        this.drawing = false;
                        return;
                    }
                    if let Some(b) = this.boxing.as_mut() {
                        b[1] = relative_in(this.preview_bounds.get(), e.position);
                        cx.notify();
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.drawing = false;
                        // A click without a drag clears the box.
                        if this
                            .boxing
                            .is_some_and(|b| box_region(b)[2] < 0.02 || box_region(b)[3] < 0.02)
                        {
                            this.boxing = None;
                        }
                        cx.notify();
                    }),
                )
        });

    let mut panel = v_flex()
        .w(px(380.))
        .h_full()
        .flex_none()
        .p_4()
        .gap_3()
        .border_l_1()
        .border_color(theme.border)
        .overflow_y_scrollbar()
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .child(div().font_semibold().child(t!(
                    "detail.title",
                    address = shot.address(),
                    scene = shot.scene_number
                )))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Switch::new("lock")
                                .small()
                                .label(t!("detail.lock").to_string())
                                .checked(shot.locked)
                                .on_click(cx.listener(move |this, on: &bool, window, cx| {
                                    let r = this.studio.lock_shot(id, *on);
                                    this.act(r, window, cx)
                                })),
                        )
                        .child(
                            Button::new("close-detail")
                                .ghost()
                                .xsmall()
                                .label("✕")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected = None;
                                    this.detail = None;
                                    cx.notify();
                                })),
                        ),
                ),
        )
        .child(
            ButtonGroup::new("detail-slot")
                .outline()
                .small()
                .children(["shot", "first", "video"].map(|s| {
                    Button::new(s)
                        .label(t!(format!("detail.tab_{s}")))
                        .selected(d.slot == s)
                }))
                .on_click(cx.listener(move |this, clicked: &Vec<usize>, _, cx| {
                    if let Some(&i) = clicked.first() {
                        this.select(id, ["shot", "first", "video"][i]);
                        cx.notify();
                    }
                })),
        )
        .child(preview);

    if can_box {
        let gid = d.current.as_ref().map_or(0, |g| g.id);
        panel = panel.child(match boxed.filter(|b| b[2] >= 0.02 && b[3] >= 0.02) {
            Some(r) => h_flex()
                .gap_2()
                .child(
                    Button::new("inpaint-box")
                        .small()
                        .primary()
                        .label(t!("detail.inpaint_box"))
                        .tooltip(t!("detail.inpaint_box_tip"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let res = this.studio.request_inpaint(gid, r, "");
                            if res.is_ok() {
                                this.boxing = None;
                            }
                            this.act(res, window, cx)
                        })),
                )
                .child(
                    Button::new("clear-box")
                        .small()
                        .ghost()
                        .label(t!("common.cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.boxing = None;
                            cx.notify();
                        })),
                ),
            None => h_flex().child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(t!("detail.box_hint")),
            ),
        });
    }

    if d.slot == "video"
        && let Some(video) = d.video_file.clone()
    {
        panel = panel.child(player_controls(d, player, video, cx));
    }

    // Performance reference: film the shot yourself; the character performs it.
    let acting = match d.performance.clone() {
        Some(p) => h_flex()
            .gap_2()
            .child(
                Button::new("play-performance")
                    .small()
                    .outline()
                    .label(t!("detail.play_performance"))
                    .on_click(move |_, _, _| open_file(&p)),
            )
            .child(
                Button::new("set-performance")
                    .small()
                    .ghost()
                    .label(t!("detail.replace_performance"))
                    .on_click(cx.listener(|this, _, w, cx| this.pick_performance(w, cx))),
            )
            .child(
                Button::new("clear-performance")
                    .small()
                    .ghost()
                    .label(t!("detail.clear_performance"))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        let r = this.studio.clear_performance(id);
                        this.act(r, w, cx)
                    })),
            ),
        None => h_flex().gap_2().child(
            Button::new("set-performance")
                .small()
                .outline()
                .label(t!("detail.set_performance"))
                .tooltip(t!("detail.set_performance_tip"))
                .on_click(cx.listener(|this, _, w, cx| this.pick_performance(w, cx))),
        ),
    };
    panel = panel.child(row(t!("detail.performance"), acting.into_any_element()));

    // Pin template and skip a step, on the shot tab.
    if d.slot == "shot" {
        let pin = shot.pipeline_pin.clone();
        let keys = d.pipelines.clone();
        let this = this.clone();
        panel = panel.child(row(
            t!("detail.pipeline"),
            Button::new("f-pipeline")
                .small()
                .outline()
                .label(format!(
                    "{} ▾",
                    pin.clone().unwrap_or_else(|| t!("detail.auto").into())
                ))
                .dropdown_menu(move |mut menu, _, _| {
                    for key in std::iter::once(None).chain(keys.iter().cloned().map(Some)) {
                        let this = this.clone();
                        let label = key
                            .clone()
                            .unwrap_or_else(|| t!("detail.auto_by_class").into());
                        menu = menu.item(PopupMenuItem::new(label).checked(key == pin).on_click(
                            move |_, window, cx| {
                                let _ = this.update(cx, |p, cx| {
                                    let r = p.studio.set_pipeline_pin(id, key.as_deref());
                                    p.act(r, window, cx)
                                });
                            },
                        ));
                    }
                    menu
                })
                .into_any_element(),
        ));
        panel = panel.child(row(
            t!("detail.skip"),
            h_flex()
                .flex_wrap()
                .gap_1()
                .children(d.nodes.iter().enumerate().map(|(i, (node, kind))| {
                    let skipped = shot.skip.contains(node);
                    let node = node.clone();
                    Button::new(("skip", i))
                        .xsmall()
                        .outline()
                        .selected(skipped)
                        .label(node_label(kind, &node))
                        .tooltip(t!("detail.skip_tip"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let r = this.studio.set_skip(id, &node, !skipped);
                            this.act(r, window, cx)
                        }))
                }))
                .into_any_element(),
        ));
    }

    if !d.versions.is_empty() {
        let n = d.versions.len();
        panel = panel.child(row(
            t!("detail.versions"),
            h_flex()
                .flex_wrap()
                .gap_1()
                .children(d.versions.iter().enumerate().map(|(i, g)| {
                    let gid = g.id;
                    Button::new(("version", gid as u64))
                        .xsmall()
                        .outline()
                        .selected(g.selected)
                        .label(format!("v{} {}", n - i, reason_label(&g.reason)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let r = this.studio.select_version(gid).map(|_| ());
                            this.act(r, window, cx)
                        }))
                }))
                .into_any_element(),
        ));
    }

    let s = &shot.spec;
    panel = panel
        .child(row(
            t!("detail.size"),
            choice("f-size", "size", SIZES, key_of(&s.size), this.clone()).into_any_element(),
        ))
        .child(row(
            t!("detail.angle"),
            choice(
                "f-angle",
                "angle_v",
                ANGLES,
                key_of(&s.angle_v),
                this.clone(),
            )
            .into_any_element(),
        ))
        .child(row(
            t!("detail.movement"),
            choice(
                "f-move",
                "movement",
                MOVES,
                key_of(&s.movement),
                this.clone(),
            )
            .into_any_element(),
        ))
        .child(row(t!("detail.duration"), {
            let current = s.duration_ms;
            let this = this.clone();
            Button::new("f-duration")
                .small()
                .outline()
                .label(format!(
                    "{} ▾",
                    t!(
                        "common.seconds",
                        n = format!("{:.1}", current as f64 / 1000.0)
                    )
                ))
                .dropdown_menu(move |mut menu, _, _| {
                    for sec in SECONDS {
                        let this = this.clone();
                        let ms = sec * 1000;
                        menu = menu.item(
                            PopupMenuItem::new(t!("common.seconds", n = sec))
                                .checked(ms == current)
                                .on_click(move |_, window, cx| {
                                    let _ = this.update(cx, |p, cx| {
                                        p.patch("duration_ms", serde_json::json!(ms), window, cx)
                                    });
                                }),
                        );
                    }
                    menu
                })
                .into_any_element()
        }))
        .children(
            shot.dialogue
                .iter()
                .map(|l| div().text_sm().child(t!("detail.line", text = l.text))),
        )
        .child(div().text_xs().text_color(muted).child(format!(
            "{} · {}",
            label("class", &s.class),
            label("mode", &s.mode)
        )));

    // Needs attention: what QA found, and the decision when it is waiting for a person.
    if !d.issues.is_empty() || d.review.is_some() {
        panel = panel.child(
            div()
                .mt_2()
                .pt_2()
                .border_t_1()
                .border_color(theme.border)
                .font_semibold()
                .child(t!("detail.attention")),
        );
        if let Some(r) = d.review.as_ref().filter(|_| d.issues.is_empty()) {
            panel = panel.child(
                div()
                    .text_sm()
                    .text_color(theme.warning)
                    .child(format!("! {}", r.note)),
            );
        }
        for (n, i) in d.issues.iter().enumerate() {
            let line = div().text_sm().text_color(theme.warning).child(format!(
                "! {} ({}): {}",
                check_label(&i.check),
                i.severity,
                i.note
            ));
            // A video issue with a time jumps the player there.
            let jump = i.at_ms.filter(|_| player.is_some()).map(|ms| {
                Button::new(("issue-at", n))
                    .xsmall()
                    .outline()
                    .label(t!("detail.jump_to", time = clock(ms)))
                    .on_click(cx.listener(move |this, _, _, cx| this.seek(ms, cx)))
            });
            panel = panel.child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(div().flex_1().min_w_0().child(line))
                    .children(jump),
            );
        }
        if let Some(r) = &d.review {
            let rid = r.id;
            let this = this.clone();
            // Reject asks why: the reason calibrates automatic QA; the run button then regenerates.
            let reject = Button::new("reject")
                .small()
                .outline()
                .label(t!("detail.reject"))
                .dropdown_menu(move |mut menu, _, _| {
                    for check in CHECKS {
                        let this = this.clone();
                        menu = menu.item(PopupMenuItem::new(check_label(check)).on_click(
                            move |_, window, cx| {
                                let _ = this.update(cx, |p, cx| {
                                    let r = p.studio.resolve_review(
                                        rid,
                                        false,
                                        &[check.to_string()],
                                        None,
                                    );
                                    p.act(r, window, cx)
                                });
                            },
                        ));
                    }
                    menu
                });
            // Inpaint: redo only the boxed part of a first frame.
            let inpaint = (d.slot == "first" && region.is_some()).then(|| {
                Button::new("inpaint")
                    .small()
                    .outline()
                    .label(t!("detail.inpaint"))
                    .tooltip(t!("detail.inpaint_tip"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let r = this
                            .studio
                            .resolve_review(rid, false, &["inpaint".into()], None);
                        this.act(r, window, cx)
                    }))
            });
            panel = panel.child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .flex_wrap()
                    .child(reject)
                    .children(inpaint)
                    .child(
                        Button::new("redo")
                            .small()
                            .outline()
                            .label(t!("shell.regenerate"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let r = this.studio.resolve_review(
                                    rid,
                                    false,
                                    &["regenerate".into()],
                                    None,
                                );
                                this.act(r, window, cx)
                            })),
                    )
                    .child(
                        Button::new("approve")
                            .small()
                            .primary()
                            .label(t!("shell.use_this"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let r = this.studio.resolve_review(rid, true, &[], None);
                                this.act(r, window, cx)
                            })),
                    ),
            );
        }
    }
    panel
}
