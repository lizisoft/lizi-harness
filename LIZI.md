# 栗子开发指南

栗子提供通用对话和本地项目编程。无项目时不开放本地编程工具，用户通过系统文件夹选择器进入项目，退出项目后恢复通用对话。

## 9 个 crate 的职责

| 模块 | 职责 |
| --- | --- |
| lizi-protocol | 定义消息、事件、会话类型、执行模式和任务终态 |
| lizi-store | 保存会话事件、附件、记忆和配置，增量维护会话索引，支持会话分支 |
| lizi-context | 组织稳定前缀、项目约束与滚动上下文，按完整工具调用组压缩 |
| lizi-llm | 适配模型接口、流式回复、模型发现、临时错误重试与离线模拟 |
| lizi-sandbox | 校验路径和命令，管理文件快照、后台进程、Windows Job Object 与 ConPTY |
| lizi-tools | 通过 ToolPolicy 统一校验工具权限，提供文件、网页、Git 和 MCP 工具 |
| lizi-runtime | 协调回合、审批、子代理、并行读取、串行写入、自动检查和回滚 |
| lizi-web | 提供本机 HTTP 接口、流式事件、内嵌页面与系统文件夹选择器 |
| lizi-cli | 提供六个命令以及 Windows（WebView2 + 托盘）/ macOS（WKWebView + 菜单栏）原生桌面启动器 |

## 修改时要守住的行为

- 保持依赖无环。会话列表只展示 Chat，Internal 供内部任务使用。升级时兼容旧记录，不能丢失置顶、归档、图片引用或手工标题。
- 默认使用 Ask 与 OsNative。所有工具调用都要经过统一策略检查，审批结果与 TurnStatus 要反映真实执行结果。简洁模式也必须能看到待审批操作和失败信息。
- apply_patch 每一处都须唯一匹配。先校验整批修改和文件版本，再保存快照并原子写入。保留 UTF-8 BOM 和换行符，写入和恢复均不得覆盖未经确认的手动修改。
- 不向工具、日志或测试暴露真实模型密钥。运行测试使用临时工作区、合成凭据和本机模拟服务。不得把个人数据目录和构建产物提交到源码库。

## 3.1　Word 改稿（个人版种子试用）

- 模型通过 `lizi-runtime` 主循环理解原始要求，自选读取、改写、保护、回读和撤销工具。禁止在 Web 路由或工具中编写业务措辞匹配，禁止直接调用模型绕过运行时。
- 确定性测试只证明工具与护栏行为。正文和表格均须使用对应版本的块标识，修改后回读实际文件，检查保护区、已登记的验收条件、格式和部件。失败以结构化回执交还运行时。候选是内存副本，禁止覆盖用户原稿。
- 常规测试只用临时工作区。真模型验收仅在用户授权后使用可公开传输或已脱敏且获授权的材料，记录原始首次结果、修复、费用或 Token 来源、失败与边界。不要向子进程、回执、工具或日志泄漏密钥。不得把已看过或用于调试的场景当作新题。
- 工作台通过「Word 改稿」和 DOCX 拖入后的「按要求改稿」进入同一流程。核对模型授权、真实差异、保护状态、副本下载、继续修改和撤销。用户在外部修改文件后应重新导入最新版。

## 3.0 自主验收、交付与接续

- 以原始工具回执、最新文件版本和验收结果为准。相同命令复测通过才可清除相应失败，后续写入需复核。已记录的交付项不能因计划被改写就直接消失。普通问答保持简洁。
- 项目修改的 `DeliveryReport` 在 `TurnCompleted` 前保存。只收录有依据的文件、检查和待办，超限或无法回读必须显示范围。恢复界面重新检查当前版本。
- 页面重连只核对会话。只有满足[安全接续条件](docs/autonomy.md)的原项目只读回合才允许一次自动模型请求接续。保留已有设置入口，不增加用户配置步骤。重启、审批中断和跨项目测试必须用临时项目与合成凭据。
- 回归脚本 `verify-acceptance.py`、`verify-delivery.py`、`verify-resume.py`、`verify-restart.py` 均可带 `--bin dist/lizi.exe`。另用 Playwright 执行 `node scripts/verify-delivery-ui.cjs dist/lizi.exe <截图目录>` 和 `node scripts/verify-reconnect.cjs dist/lizi.exe <截图目录>`，覆盖重载、断网、重复操作和迟到的回执。

## 强模型直驱与实战评测

- 沿用 `AutonomyMode::Direct`（`--autonomy direct` / `DIRECT_SYSTEM_PROMPT`）：减少冗余提示和分窗微干预，将规划与重试策略还给强模型，仅保留硬预算、审批、命令隔离、自动检查、防死循环与精简事实回执。
- `TurnReview` 跟踪写入后的失败 `exec_cmd`，若尚未复测通过则触发一次复核提醒；`automatic_check.rs` 新增冲突标记、空白交付文件、CSV 列数一致性与 HTML `<script>`/`<style>` 闭合检查。
- 新增 `evals/practical.py`（10 个带可执行断言的真实复杂任务）：
  - 离线校验：`python -I -B -X utf8 evals/practical.py --bin dist/lizi.exe --self-test --out outputs/eval-practical-30`
  - 真实模型会产生费用且评分器会执行生成代码。仅在明确授权的隔离环境中使用 `python -I -B -X utf8 evals/practical.py --bin dist/lizi.exe --live --allow-model-execution --use-local-config --arms adaptive,direct --out outputs/eval-practical-live`

## 模型适配与验收

- 新模型优先使用服务商元数据和用户显式配置。保留未声明能力的未知状态。服务地址改变时清除原绑定路由，不将同一份对话或密钥自动转交其他服务商。
- 将计划作为可选工具。模型自主选择直接处理或并行委派，运行时记录实际进展和验收证据。用户的授权、项目边界、写入确认、硬预算和取消信号优先。
- 使用 `--autonomy basic` 和 `--autonomy adaptive` 对照相同任务，保持模型、工具、预算、初始文件一致。合成模型只比较可复现的运行行为。对照条件和脚本见 [配对评测](docs/evals.md)。
- 在完成全工作区检查后，除上述脚本外还要运行 `verify-choices.py`、`verify-sensible-checks.py`、`verify-autonomy.py`、`verify-models-v2.py`、`verify-engineering.py`、`verify-extensions.py`、`verify-library.py`、`verify-office.py`、`verify-remote.py`。使用同一参数 `--bin dist/lizi.exe`。Office 回读测试需要 python-docx、openpyxl 和 python-pptx。
- 2.2 新增回归使用相同的 `--bin dist/lizi.exe` 运行 `verify-completion.py`、`verify-continuity.py`、`verify-repair-strategy.py` 和 `verify-adaptive-effort.py`。界面验收使用 `node scripts/verify-review-ui.cjs dist/lizi.exe <截图目录>`。Windows 可在有 WebView2 和 Python websockets 的环境运行 `python -I -B -X utf8 scripts/verify-desktop-window.py --bin dist/lizi-studio.exe`。
- 首先测试配置迁移、模型与账号绑定、手动覆盖和费用限制。自动检查只核验记录到的文件，不冒充功能验收。使用隔离测试目录运行 `node scripts/verify-studio-21.cjs dist/lizi.exe <截图目录>`，同参数可运行 `verify-drop.cjs`、`verify-office-easy.cjs`、`verify-library-quick.cjs` 和 `verify-project-easy.cjs`。
- 浏览器验收运行 `node scripts/verify-v2-ui.cjs dist/lizi.exe <截图目录> <评测目录>/results.json`，同时检查 `verify-first-use.cjs` 的六个一级入口、八个二级页面和五个工作区页面在两种主题、两种窗口宽度下的排版。扩展独立验收方法见 [工程分析](docs/engineering.md)。

## 文件与会话回归

- 审批与恢复分别复核原始版本和写入后的版本。文件编辑、子任务合并与受审前台命令均须在真实写入后登记检查点。中断后保留已完成的回执，禁止无条件补发状态未知的写操作。
- 项目切换、配置、自动验收、任务登记和合并都要核对当前项目。严格命令无法启动时返回失败。模型和扩展均不可自行打开本机兼容模式。
- 测试模型使用本机回环地址和临时伪凭据。渠道测试只接本机接收端。检查消息回执和重复触发，禁止使用生产机器人或用户的日常工作目录。
- 在 Windows 上用 `python -I -B -X utf8 scripts/verify-preview.py --bin dist/lizi.exe` 验证写入、拒绝、取消、手改冲突和回退。同参还可运行 `verify-offline.py`、`verify-recovery.py`、`verify-isolation.py`、`verify-browser.py`、`verify-knowledge.py`、`verify-channels.py` 和 `verify-resume.py`。定时任务脚本用 `verify-jobs.py --exe dist/lizi.exe`，启动器脚本用 `verify-launcher.py --bin dist/lizi-studio.exe`。
- 工作台验收在具备 Playwright 的环境运行 `node scripts/verify-workbench.cjs dist/lizi.exe`。可将环境变量 `LIZI_TEST_BROWSER` 指向 Edge，并以第二个参数提供已有截图目录。另运行同参的 `verify-ui.cjs`、`verify-first-use.cjs` 覆盖旧版入口和窄屏布局。

## 发布检查

在根目录依次运行以下命令，确保无警告、无失败。发布后核对产物哈希，并用临时工作区验证首次连接、审批、回滚和重复启动。

```powershell
cargo check --workspace --all-targets --locked
cargo test --workspace --locked --no-fail-fast
node --test crates/lizi-web/tests/usage-history.test.cjs scripts/verify-engineering.cjs
$env:LIZI_BUILD_SOURCE_SHA256 = python -I -B -X utf8 scripts/verify-distribution.py fingerprint
cargo build --release -p lizi-cli --bins --locked
```

正式包使用 Python 3.11 或更高版本。平台脚本会自行设置源码指纹、检查启动器和 CLI 的版本，并校验压缩包及摘要清单。主分支 CI 保留已验证的临时附件，正式 Release 另需版本标签或手动触发。

- Windows：`scripts/build-release.ps1`、`scripts/package-windows.ps1`（安装版使用 `packaging/windows-installer.iss`）
- macOS：`scripts/package-macos.sh [--universal]`（生成 `Lizi Studio.app` 与 `.dmg`）
- CI / Releases：`.github/workflows/ci.yml` 与 `.github/workflows/release.yml`
