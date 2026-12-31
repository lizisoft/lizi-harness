# 🌰 Lizi Harness

[简体中文](README.md) · English · [Quick start](#quick-start) · [Model setup](#model-setup) · [MIT license](LICENSE)

**Lizi is a personal AI workbench for code and Word documents.** Run it locally, connect a model, and review proposed edits, check results and recovery options in one place.

> “Change the egg price to 4.72 in this report. Keep my notes and all other rows intact.” Lizi shows the affected cells before you download a revised copy.

| Feature | What it gives you |
| --- | --- |
| Direct mode | The model plans and chooses tools. Approvals, isolation and budget limits stay in place. |
| Snapshots without Git | Restore selected project files. Stale snapshots or subsequent manual edits can block an overwrite. |
| Word revision | Edit text in paragraphs and table cells while preserving supported formatting and structure. |
| Verification and repair | The model can retry failed checks. A delivery report distinguishes verified changes from unfinished work. |

## Quick start

This guide covers [3.1.0 on `main`](Cargo.toml). The `v1.1.0+win.1` [release](https://github.com/lizisoft/lizi-harness/releases) predates Word revision.

- **Windows x64** — Sign in to GitHub, open the [3.1 build run](https://github.com/lizisoft/lizi-harness/actions/runs/52879093452) and download `Lizi-Studio-Windows-…` under **Artifacts**. Unpack it, extract the inner `Lizi-Studio-v3.1.0-windows-x64.zip` and double-click `start-lizi.bat`. The Windows job passed. The macOS packaging job failed.
- **No artifact?** CI downloads expire after 14 days. [Run from source](#run-from-source) instead. GitHub’s **Download ZIP** contains source only.

Under **连接一个模型**, choose a provider, enter your API key and click **测试并开始**. Select a model if prompted. Connection tests may incur charges.

<details>
<summary>Try an edit and restore without an API key</summary>

1. Choose **先离线体验一下**. In a new practice folder, create `bug.txt` with one line, `STATUS=BROKEN`.
2. Open the folder with **＋** beside **工作空间**. Keep **每次确认** enabled.
3. Send `fix bug.txt`, review the diff and click **允许本次**. Check that the file now reads `STATUS=FIXED`.
4. Preview and restore it under **历史恢复**.

The demo writes real files but uses scripted replies. Arbitrary tasks and Word revision require a model.

</details>

## Model setup

Open **设置 → 模型管理** at the bottom left, then **连接真实模型** or **管理模型**. The composer shortcut is **离线体验 → 管理模型**.

| Welcome screen group | Options |
| --- | --- |
| Mainland China | DeepSeek, Alibaba Cloud Model Studio (Qwen), Volcengine Ark (Doubao), SiliconFlow, Moonshot AI (Kimi), Zhipu AI (GLM) |
| International | OpenAI, Claude, Gemini, OpenRouter |
| Custom / local | OpenAI-compatible endpoint, local Ollama |

- **Custom** — For OpenAI Chat Completions gateways such as New API, choose **自定义兼容接口**. Enter your key and Base URL, e.g. `https://gateway.example.com/team/v1`, without `/chat/completions`. Click **测试并开始**, select a model and confirm. Enter its ID manually if discovery fails.
- **Local** — Connect to an existing Ollama service, normally `http://127.0.0.1:11434/v1`. Supply your own model.
- **Other formats** — The connection editor supports OpenAI Responses and the native Claude API. File edits require a tool-capable model. [API guide](docs/models-v2.md)

## Two tasks to try

### Revise a contract, weekly report or proposal

Open **Word 改稿**, or drop a `.docx` into the composer and choose **按要求改稿**. No project folder is required.

> Update clause 4 and the schedule table to March 15, 2027. Preserve the price and penalty rate. Ask about conflicting dates.

After authorization, Lizi reads back the candidate and runs a separate model review. Inspect the diff and registered protections, then download, continue editing or undo. Undo leaves downloaded files alone. **Reimport the latest file after manual edits.**

Use unencrypted `.docx` files up to 16 MiB. Long documents may need splitting. Fields, tracked changes and complex tables can block edits. Check wording, unregistered constraints and pagination yourself. [Document limits](docs/office.md)

### Fix a project and check the result

Open a folder with **＋** beside **工作空间** and give a concrete acceptance criterion.

> Fix the cart total after the last item is removed. Keep the payment API intact. Add and run a regression test, then list anything unverified.

Check **交付与验收** after approving changes. A file check alone cannot prove a feature works. Dependencies, approvals and budgets can limit completion. [Verification and recovery](docs/autonomy.md)

<details>
<summary>Example delivery report from the 3.0 interface</summary>

The price file was verified, but the task still needs an end-to-end check.

![Price changed from 18 to 24. The file check passed while overall acceptance remains open.](docs/screenshots/delivery-30.png)

</details>

## Safety and privacy

- Keep `.lizi/` private. It can contain API keys, conversations, attachments and file snapshots. On portable Windows builds, it sits in the extracted folder.
- Cloud providers receive task context. Word revision may send the entire body and table text over multiple calls. Redact sensitive data and verify custom gateways.
- Keep per-action approval on and maintain backups. Snapshots cannot undo external requests or background process side effects.

## Run from source

Install Git, stable Rust with Cargo and a C/C++ toolchain. Run these commands and open the printed local URL (default port `7860`).

```sh
git clone https://github.com/lizisoft/lizi-harness.git
cd lizi-harness
cargo run --locked -p lizi-cli --bin lizi -- ui
```

Build the CLI and desktop launcher in Cargo’s release directory (normally `target/release/`).

```sh
cargo build --locked --release -p lizi-cli --bins
```

CLI `run` defaults to a simulated model. Set `LIZI_PROVIDER`, `LIZI_MODEL` and `LIZI_API_KEY` for real use. For compatible gateways, use provider `openai` and set `LIZI_API_BASE`. Try direct mode in a read-only task.

```sh
cargo run --locked -p lizi-cli --bin lizi -- run --autonomy direct --mode plan "Find the project entry point and explain the evidence"
```

Building a portable package also requires Node.js and Python 3.11+. See the [developer guide](LIZI.md).

<details>
<summary>Version history</summary>

- **1.x** — Project edits, approvals, diffs and file snapshots.
- **2.x** — More workbench tools, multi-step tasks and direct mode.
- **3.0** — Delivery evidence and recovery after interruptions.
- **3.1** — Word paragraph and table revisions, more providers and custom connections.

See [Releases](https://github.com/lizisoft/lizi-harness/releases) for published packages.

</details>

[MIT License](LICENSE) · [Developer guide](LIZI.md) · [Knowledge base](docs/library.md) · [Extensions](docs/extensions.md) · [Evaluations](docs/evals.md)
