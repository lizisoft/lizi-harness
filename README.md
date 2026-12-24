# 栗子 · 个人 AI 助手与本地编程助手

**[下载 Windows x64 免安装版](https://github.com/lizisoft/lizi-harness/releases/latest/download/Lizi-Harness-Windows-x64.zip)** · [查看发布记录](https://github.com/lizisoft/lizi-harness/releases) · [MIT 许可](https://github.com/lizisoft/lizi-harness/blob/main/LICENSE)

压缩包不含任何个人密钥、会话或项目。请完整解压到自己有写入权限的目录，在 Windows 上双击 `dist\lizi-studio.exe`，或运行 `start-lizi.bat`。网页和服务已打包，使用发布版无需安装 Rust、Node.js 或 Python。关闭网页后可从系统托盘重新打开或退出。

## 第一次使用

1. 在欢迎页选服务商，粘贴访问密钥，点击「测试并开始」。栗子会获取可用模型，测试成功后再启用。使用本地 Ollama 时，请先启动本地服务。
2. 想先看操作方式，可点「先离线体验」。离线演示使用模拟回复。云端对话和联网检索需要网络，模型服务商可能收费。
3. 默认进入通用对话，可以搜索网页、阅读链接、管理记忆，也能给支持识图的模型发送图片。要处理代码，点左侧「项目 +」选择本机文件夹。点项目名旁的退出按钮即可返回通用对话。

## 日常操作

- 在输入框的模型菜单选择「简洁」「标准」或「详细」。简洁模式把过程收成一行，审批仍可直接操作。
- 默认逐次确认写文件和执行命令的请求。先看改动范围，再决定是否允许。可从 Git 抽屉查看差异，或在会话里选择检查点恢复文件。检查点不能撤销任意终端命令的副作用。
- 在设置里管理模型、记忆和扩展工具。会话、附件与设置保存在本机。使用云模型时，发送的内容会交给所选服务商处理。
- 请勿分享或提交 `.lizi` 目录。密钥保存在本地配置文件中。内置文件工具会保护配置路径，外部命令和扩展仍可能使用当前用户的文件权限，请只批准可信操作。

## 命令行

在安装目录执行 `.\dist\lizi.exe ui`，按输出的本机地址打开页面。默认端口为 7860，同一工作区重复启动会复用已有服务，端口冲突时自动换用空闲端口。

| 命令 | 用途 |
| --- | --- |
| `ui` | 启动本机界面 |
| `run "任务" --provider mock` | 离线演示一次项目任务 |
| `sessions` | 列出聊天会话 |
| `replay <会话ID>` | 回看会话记录 |
| `fork <会话ID>` | 从已有对话创建分支 |
| `rewind <会话ID> <检查点ID>` | 恢复检查点中的文件 |

命令行默认使用当前目录，可用 `--workspace` 指定其他目录。用 `run --help` 查看模型与执行参数。

## 源码与构建

工作区由 9 个 Rust crate 组成。入口为 `lizi-cli` 和 `lizi-web`，任务由 `lizi-runtime` 协调，`lizi-context` 与 `lizi-llm` 负责上下文和模型，`lizi-tools` 与 `lizi-sandbox` 负责工具和本机执行，`lizi-store` 与 `lizi-protocol` 负责存储和数据类型。详见 [LIZI.md](LIZI.md)。

在 Windows 开发环境安装 Rust 和 Node.js 后，退出运行中的栗子，执行 `.\scripts\build-release.ps1` 进行检查、测试和打包。
