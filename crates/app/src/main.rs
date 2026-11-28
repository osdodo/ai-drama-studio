#[macro_use]
extern crate rust_i18n;

rust_i18n::i18n!("../../locales", fallback = "en");

mod assistant;
mod detail;
mod pipeline_editor;
mod production;
mod script;
mod settings;
mod shell;
mod ui;

use std::sync::Arc;

use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use gpui_kit::*;
use studio_core::{Studio, storage};

actions!(app, [Quit]);

fn main() {
    env_logger::init();
    let root = match storage::default_root() {
        Ok(root) => root,
        Err(e) => exit(e),
    };
    studio_core::i18n::init(&root);
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => {}
        Some("mcp") => exit_with(mcp(&root, &args[1..])),
        #[cfg(feature = "screenshots")]
        Some("__screenshots") => {
            shell::shots::run(std::path::Path::new(
                args.get(1).map_or("ads-shots", String::as_str),
            ));
            std::process::exit(0)
        }
        Some("bench") => exit_with(bench(&root, &args[1..])),
        Some(other) => exit(anyhow::anyhow!(t!("cli.unknown_command", cmd = other))),
    }
    let studio = match Studio::open(&root) {
        Ok(s) => Arc::new(s),
        Err(e) => exit(e),
    };
    log::info!("data dir: {}", root.display());
    studio_core::engine::spawn_runner(studio.clone());

    let app = application().with_assets(gpui_kit::assets::AllAssets);
    // macOS: closing the window keeps the app (and its queued work) running; the Dock icon
    // brings a window back, ⌘Q quits.
    #[cfg(target_os = "macos")]
    {
        let studio = studio.clone();
        app.on_reopen(move |cx| {
            if cx.windows().is_empty() {
                open_main(studio.clone(), cx);
            }
        });
    }
    app.run(move |cx| {
        gpui_kit::init(cx);
        gpui_kit::component::set_locale(&studio_core::i18n::current());
        Theme::change(ThemeMode::Dark, None, cx);
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        // shortcut: elsewhere there is no Dock to come back from, so the last window still
        // quits; keep running there once there is a tray icon.
        #[cfg(not(target_os = "macos"))]
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        open_main(studio, cx);
    });
}

fn open_main(studio: Arc<Studio>, cx: &mut App) {
    gpui_kit::open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(1280.), px(800.)), cx)),
            window_min_size: Some(size(px(1180.), px(720.))),
            ..TitleBar::window_options()
        },
        cx,
        move |window, cx| cx.new(|cx| shell::Shell::new(studio, window, cx)),
    )
    .expect("failed to open window");
    cx.activate(true);
}

/// `ai-drama-studio mcp [--project <id>] [--http <port>]`: MCP over stdin/stdout (logs on
/// stderr), or Streamable HTTP at `http://127.0.0.1:<port>/mcp`. Executes queued work itself
/// unless the GUI already holds the runner lease.
fn mcp(root: &std::path::Path, args: &[String]) -> anyhow::Result<()> {
    let usage = t!("cli.mcp_usage");
    let (mut project, mut port) = (None, None::<u16>);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it.next().ok_or_else(|| anyhow::anyhow!(usage.clone()))?;
        match flag.as_str() {
            "--project" => {
                project = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| anyhow::anyhow!(t!("cli.project_id")))?,
                )
            }
            "--http" => {
                port = Some(
                    value
                        .parse()
                        .map_err(|_| anyhow::anyhow!(t!("cli.http_port")))?,
                )
            }
            _ => anyhow::bail!(usage),
        }
    }
    let studio = Arc::new(Studio::open(root)?);
    if let Some(id) = project {
        studio.get_project(id)?;
    }
    studio_core::engine::spawn_runner(studio.clone());
    match port {
        Some(port) => {
            let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
            eprintln!("MCP: http://{}/mcp", listener.local_addr()?);
            studio_core::mcp::serve_http(&studio, project, listener)
        }
        None => studio_core::mcp::serve(
            &studio,
            project,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        ),
    }
}

/// `ai-drama-studio bench [--policy quality|balanced|cheap] --yes`: runs the benchmark with the
/// configured accounts and writes `<data_dir>/bench/<time>/report.{md,json}`.
fn bench(root: &std::path::Path, args: &[String]) -> anyhow::Result<()> {
    let mut policy = "balanced".to_string();
    let mut yes = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--policy" => policy = it.next().cloned().unwrap_or_default(),
            "--yes" => yes = true,
            other => anyhow::bail!(t!("cli.bench_usage", arg = other)),
        }
    }
    if !yes {
        // Estimate before running: a whole series per variant is real money with real accounts.
        eprintln!("{}", t!("cli.bench_confirm"));
        return Ok(());
    }
    let studio = Studio::open(root)?;
    let report = studio.bench(&policy)?;
    let dir = root.join("bench").join(chrono_stamp());
    std::fs::create_dir_all(&dir)?;
    let md = studio_core::bench::markdown(&report);
    std::fs::write(dir.join("report.md"), &md)?;
    std::fs::write(
        dir.join("report.json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    println!("{md}\n{}", t!("cli.report", path = dir.display()));
    Ok(())
}

/// `20261126-120301`, for report folders.
fn chrono_stamp() -> String {
    studio_core::db::now()
        .replace(['-', ':'], "")
        .replace('T', "-")
        .trim_end_matches('Z')
        .to_string()
}

fn exit_with(result: anyhow::Result<()>) -> ! {
    match result {
        Ok(()) => std::process::exit(0),
        Err(e) => exit(e),
    }
}

fn exit(e: anyhow::Error) -> ! {
    eprintln!("ai-drama-studio: {e:#}");
    std::process::exit(1)
}
