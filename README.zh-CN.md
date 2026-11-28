<p align="center">
  <img src="assets/logo.png" width="128" alt="AI Drama Studio logo">
</p>

<h1 align="center">AI Drama Studio</h1>

<p align="center">
  本地优先的桌面应用：把一个想法或一部小说，做成一部完整的 AI 短剧。
</p>

<p align="center">
  <a href="README.md">English</a> · <b>简体中文</b>
</p>

---

AI Drama Studio 在你的电脑上跑完整条短剧流水线：创意 → 全剧设计 → 分集剧本 → 分场 → 分镜 →
角色、场景与道具设定 → 首帧 → 视频片段 → 配音、字幕与 BGM → 成片。可以一键生成整集，也可以随时介入修改任何一步的结果，
或者直接用大白话让内置助手帮你改。

项目用 Rust 和 [gpui-kit](https://crates.io/crates/gpui-kit) 编写，所有数据存在 SQLite 和本地文件里，
用你自己配置的 API 密钥调用各家模型服务。

> **说明：** 界面支持简体中文和英文（在 **设置** 里切换，或设置 `ADS_LOCALE`）。提示词是英文的，生成的剧本和台词是简体中文。

## 功能

- **端到端流水线**：四步工作台（剧本 → 角色与场景 → 分镜 → 成片），一个运行按钮。每一步都可以查看、确认、锁定或回滚。
- **改编小说**：上传 `.txt` 小说（UTF-8 或 GB18030，最多 10 万字），编剧会保留原著的人物、关系和情节。
- **多智能体协作**：编剧、美术、分镜导演、质检智能体输出结构化结果。总控助手接受对话指令，比如「把第 3 场第 2 镜改成仰拍，时长缩到 4 秒」。
- **多服务路由**：支持多家的文本、图像、视频、语音模型。限流、拒绝、失败会自动重试、换模型或降级，每次路由决策都有说明。
- **一致性**：参考图、首尾帧和角色专属音色，让人物在镜头和剧集之间保持一致。
- **自动质检与返工**：ffmpeg 确定性检查加视觉模型打分，按规则自动返工，实在不行再交给人审核。
- **可靠的任务引擎**：持久化的进程内 DAG。重启后继续执行，相同输入绝不重复生成。
- **先估后花**：花钱的操作先出计划和预估，确认后才执行。
- **MCP 服务**：界面用到的工具同样通过 MCP（stdio 或本地 HTTP）开放，Claude Code 等智能体可以直接操作项目。
- **工程导入导出**：一个项目连同媒体打包成一个 `.zip`，账号和密钥不会带上。
- **基准测试**：在真实模型上并排对比不同版本的提示词模板。

## 支持的服务

| 能力 | 协议 |
|---|---|
| 文本 | OpenAI 兼容的 chat completions |
| 图像 | Seedream、OpenAI 兼容图像接口 |
| 视频 | Seedance、可灵、万相、OpenAI 兼容视频接口、通用 JSON 视频任务中转 |
| 语音 | OpenAI 兼容语音、火山豆包、阿里百炼、小米 MiMo |

API 密钥保存在系统钥匙串里，不会写进数据库。

## 环境要求

- Rust 1.85 及以上（edition 2024）
- `PATH` 里有 [ffmpeg](https://ffmpeg.org/)（视频、配音和成片都需要；软件不自带）
- macOS 或 Windows

## 快速开始

```sh
git clone https://github.com/osdodo/ai-drama-studio.git
cd ai-drama-studio
cargo run -p ai-drama-studio
```

打开 **设置** 添加模型服务，然后用一句话想法或上传的小说新建项目。

### 命令行

```sh
cargo run -p ai-drama-studio                          # 启动图形界面
cargo run -p ai-drama-studio -- mcp --project <id>    # 通过 stdio 提供 MCP 服务
cargo run -p ai-drama-studio -- mcp --http 8765       # MCP Streamable HTTP，地址 http://127.0.0.1:8765/mcp（仅本机）
cargo run -p ai-drama-studio -- bench --yes           # 跑基准测试（会产生真实费用）
```

### 配合 Claude Code 使用

```sh
claude mcp add ai-drama-studio -- <可执行文件路径> mcp --project <项目 ID>
```

## 数据位置

| 内容 | 位置 |
|---|---|
| 数据库和应用数据 | `<data_dir>/ai-drama-studio`（可用 `AI_DRAMA_STUDIO_HOME` 覆盖） |
| 项目媒体 | `~/Movies/ai-drama-studio/` |

## 开发

```sh
cargo test && cargo clippy --all-targets
cargo test -p studio-core -- --ignored smoke   # 真实服务冒烟测试（会计费；密钥通过 ADS_SMOKE_* 环境变量提供）
cargo run -p ai-drama-studio --features screenshots -- __screenshots /tmp/ads-shots   # 加 ADS_LOCALE=en 出英文截图
```

界面文字在 `locales/<语言>.yml` 里；每种语言的键必须一致（`cargo test` 会检查）。

工作区结构：

| Crate | 用途 |
|---|---|
| `crates/core`（`studio-core`） | 数据库、任务引擎、智能体、模型服务、提示词编译、MCP 服务、导入导出 |
| `crates/app`（`ai-drama-studio`） | 桌面界面和命令行入口 |

### 打包

```sh
scripts/package-macos.sh          # 生成 dist/AI Drama Studio.app 和 zip
scripts/package-windows.ps1       # 生成 Windows zip（在 Windows 上运行）
```

## 参与贡献

欢迎提 Issue 和 Pull Request。提交前请运行 `cargo fmt`、`cargo clippy --all-targets` 和 `cargo test`。

## 许可证

[MIT](LICENSE) © 2026 osdodo
