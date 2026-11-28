<p align="center">
  <img src="assets/logo.png" width="128" alt="AI Drama Studio logo">
</p>

<h1 align="center">AI Drama Studio</h1>

<p align="center">
  A local-first desktop app that turns an idea or a novel into a finished AI-generated short drama.
</p>

<p align="center">
  <b>English</b> · <a href="README.zh-CN.md">简体中文</a>
</p>

---

AI Drama Studio runs the whole short-drama pipeline on your machine: story concept → series design →
episode scripts → scenes → shot list → character, location and prop assets → keyframes → video clips →
voice-over, subtitles and BGM → final cut. You can generate an entire episode in one click, step in and
edit any result, or ask the built-in assistant to make changes in plain language.

It is written in Rust with [gpui-kit](https://crates.io/crates/gpui-kit), stores everything in SQLite and
local files, and talks to the model providers you configure with your own API keys.

> **Note:** The interface speaks English and Simplified Chinese (switch it in **Settings**, or set
> `ADS_LOCALE`). Prompts are in English; generated scripts and dialogue are in Simplified Chinese.

## Features

- **End-to-end pipeline** – a four-step workbench (Script → Characters & Scenes → Storyboard → Final Cut)
  with one Run button. Every step can be reviewed, confirmed, locked or rolled back.
- **Adapt a novel** – upload a `.txt` novel (UTF-8 or GB18030, up to 100,000 characters) and the
  writer keeps its characters, relationships and plot.
- **Multi-agent orchestration** – writer, art, director and QA agents produce structured output.
  A showrunner assistant takes chat instructions such as "make scene 3, shot 2 a low-angle shot and cut
  it to 4 seconds".
- **Multi-provider routing** – text, image, video and speech models from several providers. Rate limits,
  rejections and failures are retried, rerouted or degraded automatically, and every routing decision
  is explained.
- **Consistency** – reference images, first/last frames and per-character voices keep characters
  consistent across shots and episodes.
- **Automatic QA and rework** – deterministic ffmpeg checks plus vision-model scoring, with rule-based
  rework before a person is asked to review.
- **Durable job engine** – a persistent in-process DAG. Work resumes after a restart, and identical
  inputs are never generated twice.
- **Estimate before you spend** – paid operations are planned and costed first, then committed.
- **MCP server** – the same tools that power the UI are exposed over MCP (stdio or local HTTP), so
  agents such as Claude Code can drive a project.
- **Project export / import** – a project, including its media, travels as one `.zip`. Accounts and keys
  are never included.
- **Benchmarking** – compare prompt-template versions side by side on real models.

## Supported providers

| Capability | Protocols |
|---|---|
| Text | OpenAI-compatible chat completions |
| Image | Seedream, OpenAI-compatible images |
| Video | Seedance, Kling, Wan, OpenAI-compatible video, generic JSON video-task relays |
| Speech | OpenAI-compatible speech, Volcengine Doubao, Alibaba DashScope, Xiaomi MiMo |

API keys are stored in the system keychain, never in the database.

## Requirements

- Rust 1.85 or later (edition 2024)
- [ffmpeg](https://ffmpeg.org/) on your `PATH` (required for video, voice and the final cut; it is not bundled)
- macOS or Windows

## Getting started

```sh
git clone https://github.com/osdodo/ai-drama-studio.git
cd ai-drama-studio
cargo run -p ai-drama-studio
```

Open **Settings** to add a model account, then create a project from a one-line idea or an uploaded novel.

### Command line

```sh
cargo run -p ai-drama-studio                          # launch the GUI
cargo run -p ai-drama-studio -- mcp --project <id>    # MCP server over stdio
cargo run -p ai-drama-studio -- mcp --http 8765       # MCP Streamable HTTP at http://127.0.0.1:8765/mcp (localhost only)
cargo run -p ai-drama-studio -- bench --yes           # run the benchmark (makes billable API calls)
```

### Use with Claude Code

```sh
claude mcp add ai-drama-studio -- <path-to-executable> mcp --project <project-id>
```

## Data locations

| What | Where |
|---|---|
| Database and app data | `<data_dir>/ai-drama-studio` (override with `AI_DRAMA_STUDIO_HOME`) |
| Project media | `~/Movies/ai-drama-studio/` |

## Development

```sh
cargo test && cargo clippy --all-targets
cargo test -p studio-core -- --ignored smoke   # live provider smoke tests (billable; keys via ADS_SMOKE_* env vars)
cargo run -p ai-drama-studio --features screenshots -- __screenshots /tmp/ads-shots   # ADS_LOCALE=en for English
```

Interface strings live in `locales/<lang>.yml`; every locale must have the same keys (checked by `cargo test`).

Workspace layout:

| Crate | Purpose |
|---|---|
| `crates/core` (`studio-core`) | Database, job engine, agents, providers, prompt compiler, MCP server, export |
| `crates/app` (`ai-drama-studio`) | Desktop UI and command-line entry point |

### Packaging

```sh
scripts/package-macos.sh          # builds dist/AI Drama Studio.app and a zip
scripts/package-windows.ps1       # builds a Windows zip (run on Windows)
```

## Contributing

Issues and pull requests are welcome. Please run `cargo fmt`, `cargo clippy --all-targets` and
`cargo test` before submitting.

## License

[MIT](LICENSE) © 2026 osdodo
