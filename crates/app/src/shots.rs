//! Offscreen screenshots of every page, for reviewing the UI by eye:
//! `cargo run -p ai-drama-studio --features screenshots -- __screenshots <dir>` writes PNGs there.
//! Uses GPUI's real Metal renderer (main thread, no visible window) and mock models.

use std::sync::Arc;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Bounds, HeadlessAppContext, Point, WindowBounds, WindowOptions, px, size,
};
use studio_core::Studio;
use studio_core::engine::Scope;
use studio_core::model::{NewAccount, NewProject};

use super::{Page, Shell};

fn run_all(s: &Studio, pid: i64, scope: Scope) {
    for _ in 0..10 {
        let plan = s.plan(pid, scope.clone(), "gui").unwrap();
        if plan.items.is_empty() {
            return;
        }
        s.commit_plan(plan.id, "gui").unwrap();
        s.run_until_idle().unwrap();
    }
}

/// A drama rendered to its final cut, all with mock models.
fn data(root: &std::path::Path) -> (Arc<Studio>, i64) {
    let s = Arc::new(Studio::open_ephemeral(root).unwrap());
    s.add_account(NewAccount {
        name: "演示模式".into(),
        protocol: "mock".into(),
        models: vec![
            "mock-text".into(),
            "mock-video".into(),
            "mock-tts".into(),
            "mock-remake".into(),
            "mock-image".into(),
        ],
        ..Default::default()
    })
    .unwrap();
    let drama = s
        .create_project(NewProject {
            title: "雨夜重逢".into(),
            logline: Some("落魄设计师林夏在雨夜重逢多年前不告而别的顾言".into()),
            ..Default::default()
        })
        .unwrap();
    for stage in ["creative", "design", "episodes", "scenes"] {
        run_all(&s, drama.id, Scope::default());
        s.confirm_step(drama.id, stage).unwrap();
    }
    let ep = s.list_episodes(drama.id).unwrap()[0].id;
    run_all(
        &s,
        drama.id,
        Scope {
            stage: Some("final".into()),
            episode_ids: vec![ep],
            ..Default::default()
        },
    );

    // Anything that failed or waits for a person shows up here, so a broken flow is noticed.
    for j in &s.queue(drama.id).unwrap().pending {
        eprintln!("pending: {} {:?}", j.label, j.error);
    }
    (s, drama.id)
}

pub fn run(out: &std::path::Path) {
    let root = std::env::temp_dir().join(format!("ads-shots-data-{}", std::process::id()));
    std::fs::create_dir_all(out).unwrap();
    let (studio, drama) = data(&root);

    let mut cx = HeadlessAppContext::with_platform(
        gpui_kit::platform::current_platform(true).text_system(),
        Arc::new(gpui_kit::assets::AllAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.update(|cx| {
        gpui_kit::init(cx);
        // Chinese, like the fixtures, unless `ADS_LOCALE` asks for another language.
        let locale = std::env::var("ADS_LOCALE")
            .ok()
            .and_then(|l| studio_core::i18n::normalize(&l))
            .unwrap_or("zh-CN");
        gpui_kit::component::set_locale(locale);
        rust_i18n::set_locale(locale);
        Theme::change(ThemeMode::Dark, None, cx);
        // Dialogs appear at once instead of animating in, so one frame captures them.
        cx.set_reduce_motion(true);
    });
    let studio2 = studio.clone();
    let (handle, shell) = cx
        .update(|cx| {
            let (w, shell) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(1440.), px(900.)),
                    })),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| Shell::new(studio2.clone(), window, cx)),
            )
            .unwrap();
            anyhow::Ok((w, shell))
        })
        .unwrap();
    let shot = |cx: &mut HeadlessAppContext, name: &str| {
        cx.update_window(handle, |_, window, cx| {
            window.refresh();
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        let img = cx.capture_screenshot(handle).unwrap();
        let path = out.join(format!("{name}.png"));
        img.save(&path).unwrap();
        eprintln!("{}", path.display());
    };
    shot(&mut cx, "01-home");
    let project = |id: i64| studio.get_project(id).unwrap();
    for (step, name) in [
        (0, "02-drama-script"),
        (1, "03-drama-assets"),
        (2, "04-drama-storyboard"),
        (3, "06-drama-final"),
    ] {
        shell.update(&mut cx, |s, cx| {
            if s.project_id() != Some(drama) {
                s.open_project(project(drama), cx);
            }
            if let Page::Project { step: st, .. } = &mut s.page {
                *st = step;
            }
            s.refresh_project(cx);
        });
        shot(&mut cx, name);
        if step == 2 {
            // The detail panel on a selected shot, and the assistant.
            let first = studio
                .list_shots(studio.list_episodes(drama).unwrap()[0].id)
                .unwrap()[0]
                .id;
            shell.update(&mut cx, |s, cx| {
                s.storyboard.as_ref().unwrap().update(cx, |p, cx| {
                    p.select(first, "first");
                    cx.notify();
                });
            });
            shot(&mut cx, "05-drama-storyboard-detail");
            shell.update(&mut cx, |s, cx| {
                s.assistant_open = true;
                cx.notify();
            });
            studio
                .showrunner_send(drama, None, "把第 2 场第 1 镜改成仰拍")
                .unwrap();
            shell.update(&mut cx, |s, cx| s.refresh_project(cx));
            shot(&mut cx, "05b-assistant");
            shell.update(&mut cx, |s, cx| {
                s.assistant_open = false;
                cx.notify();
            });
        }
    }
    // The settings dialog draws in an overlay layer the offscreen capture skips, so its view
    // gets a window of the dialog's size instead.
    // A few services of each kind, after every project is made, so the groups show.
    for (name, protocol, url, model) in [
        (
            "DeepSeek",
            "openai",
            "https://api.deepseek.com/v1",
            "deepseek-chat",
        ),
        (
            "MiMo",
            "openai",
            "https://token-plan-cn.xiaomimimo.com/v1",
            "mimo-v2.6-pro",
        ),
        (
            "OpenAI 配音",
            "openai_speech",
            "https://api.openai.com/v1",
            "gpt-4o-mini-tts",
        ),
    ] {
        studio
            .add_account(NewAccount {
                name: name.into(),
                protocol: protocol.into(),
                base_url: Some(url.into()),
                models: vec![model.into()],
                ..Default::default()
            })
            .unwrap();
    }
    // The mock account made everything above; switched off, MiMo is the one in use.
    let ids: Vec<i64> = studio
        .list_accounts()
        .unwrap()
        .iter()
        .map(|a| a.id)
        .collect();
    studio.set_account_enabled(ids[0], false).unwrap();
    studio.set_account_enabled(ids[1], false).unwrap();
    let studio3 = studio.clone();
    let (settings_win, _) = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(1200.), px(800.)),
                    })),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| crate::settings::SettingsView::new(studio3.clone(), window, cx))
                },
            )
        })
        .unwrap();
    let settings_shot = |cx: &mut HeadlessAppContext, name: &str| {
        cx.update_window(settings_win, |_, window, cx| {
            window.refresh();
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        let path = out.join(format!("{name}.png"));
        cx.capture_screenshot(settings_win.into())
            .unwrap()
            .save(&path)
            .unwrap();
        eprintln!("{}", path.display());
    };
    settings_shot(&mut cx, "08-settings-general");
    cx.update_window(settings_win, |_, window, cx| window.click("nav-models", cx))
        .unwrap();
    settings_shot(&mut cx, "09-settings");
    let first = ids[2] as u64;
    cx.update_window(settings_win, |_, window, cx| {
        window.click(("edit", first), cx)
    })
    .unwrap();
    settings_shot(&mut cx, "09a-settings-edit");
    cx.update_window(settings_win, |_, window, cx| window.click("back", cx))
        .unwrap();
    cx.update_window(settings_win, |_, window, cx| {
        window.click("new-account", cx)
    })
    .unwrap();
    settings_shot(&mut cx, "09b-settings-add");
    cx.update_window(settings_win, |_, window, cx| {
        window.click("nav-pipelines", cx)
    })
    .unwrap();
    settings_shot(&mut cx, "10-pipelines");
    std::fs::remove_dir_all(root).ok();
}
