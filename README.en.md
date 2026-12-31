<h1 align="center">🌰 Lizi Harness 3.1</h1>

<p align="center"><strong>Ask a question, edit a file, and review the change in one window.</strong></p>
<p align="center"><a href="README.md">简体中文</a> · English</p>
<p align="center"><a href="https://github.com/lizisoft/lizi-harness/releases">Published versions</a> · <a href="LICENSE">MIT license</a></p>

This branch contains **3.1.0**. Check the version on the Releases page before downloading. You can also download the temporary packages from a passing [CI run](https://github.com/lizisoft/lizi-harness/actions/workflows/ci.yml) or follow the build instructions below. Earlier screenshots show the 1.1 offline example.

## 3.1 Word editing · personal edition seed trial

1. Extract the entire portable Windows package and open `start-lizi.bat` (or `dist/lizi-studio.exe`). Connect a model that supports tool calls.
2. Click Word 改稿 (Word editing) and choose a DOCX, or drag in a DOCX and click 按要求改稿 (Edit as requested).
3. Describe your edits in plain language, for example, “Move the delivery date to next Friday and preserve the quotation and payment terms.” Confirm that the current model may receive the document content and your instructions. Model usage may incur charges.
4. Review the actual differences and the status of protected content, then download the revised copy. Continue editing or undo changes as needed. The original is kept intact. If you edit the document outside Lizi, drop in the latest version before editing again.

See the [document editing guide](docs/office.md) (in Chinese).

## What's new in 3.0

Ask Lizi to update a price in a document and on a page, keep the tax rate fixed, and report what it verified. Studio uses the same six settings categories.

- **Check the work.** Lizi reads recorded writes back, checks supported file formats and catches selected broken local references. A failed command needs a matching successful retest. Subsequent edits can invalidate earlier evidence.
- **Review the delivery.** See the files, checks and outstanding work in the conversation. Copy a path or preview changes before restoring a file. Simple chats stay uncluttered.
- **Pick up where you left off.** After a refresh, the page reconnects to a running task and recovers pending approvals. Following a process interruption, the original tab may automatically resume a confirmed read-only checkpoint once within the remaining budget. Unknown writes, pending approvals and user stops require review.

![Studio 3.0 delivery report showing verified file contents and incomplete overall acceptance](docs/screenshots/delivery-30.png)

This example used a local fixture model and a real temporary file. The receipt confirms the file update. Checking the page and its calculations would require additional tests.

## Direct mode and practical evaluations

Direct mode (`--autonomy direct`) retains flexible planning alongside hard budgets, approval rules, isolation and automatic checks. [Ten practical scenarios](docs/evals.md) cover coding, spreadsheets and multi-file changes. The offline suite exercises the workflow and scoring logic. Live comparisons require explicit permission and may incur charges.

## Working on complex tasks

Describe the outcome, the files involved and what should stay unchanged. Adaptive project turns can reconcile a provisional answer with the working plan and recorded changes. A remaining gap may prompt a correction within the existing budget and permissions. A second review requires a new write and fewer open items. The workspace flags unresolved items and keeps earlier replies available as drafts. Simple questions incur no extra review request.

On resumption, Lizi checks recent recorded writes and distinguishes interrupted operations, denials and confirmed receipts. A compacted turn retains references to earlier tools. Reviewed skills can be ranked using verification history across independent sessions. The six settings categories are unchanged. See [the execution rules](docs/autonomy.md) and [paired tasks](docs/evals.md).

![Studio 2.2 detects a missing file edit and resumes work in a local test project](docs/screenshots/review-22.png)

Before upgrading, quit the previous service from the system tray or menu bar. Closing the window leaves the service running.

## Getting started

Describe your task or drop DOCX, XLSX, PPTX or text-based PDF files into the composer. Extraction runs locally. Review the extracted content before sending it to your chosen provider. Open a project folder to create or edit files.

![Studio 2.1 home screen with direct access to documents, knowledge and scheduled tasks](docs/screenshots/studio-21.png)

Settings now groups controls into General, Models, Personalization, Extensions, Security and Advanced. The default adapts reasoning effort to the task. Switching to another model requires a saved rule or an authorized candidate on the same connection. Previously saved manual preferences, permissions and spending limits remain available.

Adaptive runs check recorded file changes locally where possible. Format and integrity checks alone do not establish that an application works. Review test results and browser evidence separately.

## Features

- **Model policy** (模型策略) lets you use native Responses, compatible Chat Completions and Anthropic Messages, inspect provider metadata and set per-model overrides. Optional routing stays within the configured provider. Adaptive execution lets the model plan and delegate when helpful. Step limits and estimated spending limits still apply.
- **Project tools** (项目工具) include isolated parallel edits and browser checks for local HTML or approved loopback previews. **Engineering** (工程分析) shows syntax-based definitions, references, calls and possible impact. The [VS Code extension](editors/vscode/README.md) uses the editor's language services.
- **Office documents** (办公文档) supports natural-language Word editing with copy review alongside local DOCX, XLSX and PPTX creation, review, copy editing and aggregation. Text extraction from PDFs is limited. Office writes require separate confirmation. Spreadsheet formulas are stored without evaluation.
- **Knowledge** (知识库) supports explicit per-document access, source citations, local search, optional local embeddings and reviewed skill revisions. **Extensions** (插件与角色) accepts versioned manifests and project role presets. Existing MCP controls remain available.
- **Remote tasks** (远程任务) uses an optional self-hosted relay for approved, read-only jobs and messages. Free-form instructions require local review. Remote access starts disabled. **Paired evaluations** (对照评测) displays imported Basic and Adaptive results. Local scripted cases test harness behavior. They cannot establish the quality of a live model.
- The portable ZIP includes the core desktop app. The optional evaluation and relay scripts use Python 3.10 or later. See [the 2.2 guide](README.md) for detailed module references.

![Lizi Studio showing an approved edit and the file snapshot menu in the top right](docs/screenshots/review.png)

**Start with a chat.** Ask a question, read a web page, or turn notes into a to-do list. When you want to work on files, click **＋** next to 工作空间 (Workspace), pick a folder, and describe what you want to change.

In the screenshot, we asked Lizi to change an order’s status while keeping the order number and product name intact. The offline demo simulates the model’s replies. The approval, file edit, and restore all happened on a real sample file.

## When is Lizi useful?

| What you want to do | How Lizi helps |
| --- | --- |
| Try it before signing up for a model service | Unzip the download, double-click the app, and try the offline demo. No developer tools or API key required. |
| Explore an unfamiliar project without changing it | Choose 只看不改 (Read only). Ask “How do I run this project? Which file contains the home page?” |
| Change one line without copying code between a chat and an editor | Keep 每次确认 (Ask each time) on. Check the file name and approve just that edit. |
| Skip the running commentary | Choose 简洁 (Concise) to fold the steps into one line. Approval requests and failures stay visible. |
| Try a different model | Connect a provider in 设置 → 模型管理 (Settings → Models), then switch models below the message box. You can also connect to Ollama running on your computer. |

## Open Lizi for the first time

The current interface is in Chinese. The labels below match the buttons you’ll see.

1. **[Download the ZIP](https://github.com/lizisoft/lizi-harness/releases)** and extract the entire archive to a folder you can write to. Open `dist` and double-click **`lizi-studio.exe`**. Lizi opens in a native desktop window (using WebView2 on Windows and WKWebView on macOS). Pass `--browser` to open in your default browser instead.
2. **Pick a way to start.** Choose 先离线体验一下 (Try offline) for a guided example. For your own questions, pick a provider, paste the API key you got from that provider, and click 测试并开始 (Test and start). For Ollama, start the local service with a model installed first.
3. **Ask a question.** For example, paste meeting notes and ask “Group the tasks by owner. Mark missing deadlines as unconfirmed.” You can chat without opening a project.

![First launch with a provider selector, an empty API key field, and the offline option](docs/screenshots/welcome.png)

> Closing the desktop window hides Lizi to the Windows system tray or macOS menu bar while keeping the background service running. Click the tray icon to reopen the window, or right-click to open in a browser or quit.

## Try a real edit without an API key

Choose the offline demo. Create an empty folder and use Notepad to save a plain text file named `bug.txt` inside it. **Use a separate practice folder.** The demo writes to the file you give it.

```text
ORDER=1001
STATUS=BROKEN
ITEM=Coffee
```

### 1. Open the practice folder with ＋ and send this message

> Please fix the order status in bug.txt. Change BROKEN to FIXED and leave the other lines alone.

The offline demo follows a built-in example. Keep the file name and status values as shown. Connect a model for other tasks.

### 2. Check the file name before approving

With the default permissions, Lizi shows the file and the text it found. Click 允许本次 (Allow once) to approve this edit alone. If the file looks wrong, choose 拒绝 (Reject).

![Approval card showing bug.txt and the original text STATUS=BROKEN](docs/screenshots/approval.png)

### 3. Check the result and undo it

Reopen the file in Notepad. The second line should now read `STATUS=FIXED`. If Git already tracks the file, click Git 变更 (Git changes) in the top right. Red shows what was removed and green shows what replaced it.

![Only the status line changed. The order number and product stayed the same.](docs/screenshots/diff.png)

To undo the edit, wait for the task to finish and choose **历史恢复 (History) → 恢复历史版本 / 回合 (Restore) → 确认恢复 (Confirm)**. Reopen the file to see `BROKEN` again. A snapshot covers that file edit. It can’t undo arbitrary commands, and Lizi won’t overwrite a file that has changed since the edit.

## How it works

```mermaid
flowchart TD
    A[Ask in the local workspace] --> B{Project open?}
    B -->|No| C[Chat without project file tools]
    B -->|Yes| D[Find relevant project files]
    C --> E[Your cloud or local model]
    D --> E
    E -->|Answer| F[Review the result in chat]
    E -->|Proposed edit| G[Ask you first by default]
    G -->|Allow once| H[Local editor saves a snapshot and edits the file]
    H --> F
```

**What stays on your computer?** Lizi stores conversations, attachments, and settings locally. Cloud providers receive your prompts and relevant context, including file excerpts, and may charge for usage. Your API key is stored in a local configuration file. Keep the `.lizi` folder private. External commands and extensions can use your system permissions, so approve only actions you trust.

<details>
<summary>For developers · CLI, source builds, and architecture</summary>

Run `.\dist\lizi.exe ui` from the extracted folder. Lizi starts on port 7860 by default, tries another port if needed, and reuses an existing instance for the same workspace.

| Command | Purpose |
| --- | --- |
| `run "task" --provider mock` | Run an offline example |
| `sessions` / `replay <session-id>` | List or review conversations |
| `fork <session-id>` | Branch a conversation |
| `rewind <session-id> <checkpoint-id>` | Restore a file snapshot |

The CLI uses the current directory by default. Use `--workspace` to choose another folder and `run --help` to see options.

To build from source on Windows, install Rust, a matching C toolchain, Python 3.11 or newer and Node.js, quit Lizi, and run `.\scripts\build-release.ps1` from the repository root. It checks, tests, builds and packages the app. Inno Setup 6 is required for the installer. The ZIP works without the installer. See the [nine Rust modules and their roles](LIZI.md) (in Chinese).

</details>
