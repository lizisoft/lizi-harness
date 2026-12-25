# 本地扩展 SDK

栗子的项目扩展采用 JSON 清单，当前清单版本为 1。扩展可以提供可复用技能和 Agent 预设，并引用已存在的核心工具或 MCP 工具。项目工作台提供导入、校验、确认安装、启用、停用、版本更新、历史版本切换和卸载。扩展不会加载第三方 DLL、脚本或其他可执行程序。

## 开发和安装

1. 从 [`extensions/examples/review-workflow/lizi-extension.json`](../extensions/examples/review-workflow/lizi-extension.json) 复制清单，修改 `id`、`version`、名称、发布者、说明以及技能或预设。
2. 可用 [`sdk/lizi-extension.schema.json`](../sdk/lizi-extension.schema.json) 检查基本 JSON 结构。导入时栗子还会核对模板参数、重复标识、文本字节数、工具名称、凭据特征和版本。SDK 1 清单最多 64 KiB，每类技能和预设最多 16 项。
3. 打开目标项目，在扩展界面选择 JSON 文件或粘贴清单，点击验证，阅读完整预览后确认安装。内置 SDK 示例也可在界面直接加载验证。
4. 在项目扩展列表中查看清单，确认启用。若扩展提供 Agent 预设，可选择其中一个用于此项目的后续工作台对话。

## 技能配置

`skills` 定义一组可调用的声明式模板。`id` 在同一扩展内唯一，`parameters` 声明字符串输入，`template` 用 `{{参数名}}` 引用输入。所有声明参数必须使用，调用时必须提供全部且仅提供声明参数。模板只按字面插入每个输入一次，不会再次解释插入内容。结果为文本，便于模型按已有任务流程调用核心工具。

`tool_refs` 可以引用 `read_file`、`search_files`、`apply_patch` 等栗子核心工具，或已通过正常 MCP 配置注册的工具，例如 `mcp__local_fixture__read_test`。引用提供技能所需能力的描述。栗子实际调用这些工具时继续使用当前执行模式、沙箱和审批。未安装或不可用的 MCP 工具仍不可调用。

项目模型使用这两个内置工具访问已启用的技能。

- `extension_catalog({})` 返回启用扩展的版本、来源、技能参数和工具引用。
- `extension_use({"plugin_id":"review-workflow","version":"1.0.0","skill_id":"review-checklist","inputs":{"scope":"src","goal":"检查边界情况"}})` 返回经校验的技能文本和工具引用。

即使工具名和清单内容包含其他能力，也不能从该调用执行外部程序或直接访问其他文件。

## Agent 预设

`agent_presets` 声明可复用的 `id`、名称、角色、任务说明和 `read_only`。

- `read_only: true` 使选中此预设的工作台对话采用只读规划模式。
- `read_only: false` 沿用当前执行权限。

预设的选择与版本绑定，仅适用于当前项目并可恢复默认。停用、更新、版本切换或卸载会清除该扩展的选中预设。使用云模型时，选中预设的角色、说明和模型调用所使用的技能文本可能被发送给当前配置的模型服务商。

## 来源与版本

清单以用户主动提供的数据导入项目。应用不从扩展目录批量搜索文件，也不读取包内任意相对路径、私密文件、链接和依赖文件。安装后的清单保存在项目的 `.lizi/extensions.json`，扩展模型工具只能读取启用版本中的已审查声明。文件、控制目录链接和状态文件硬链接均被拒绝。第三方发布者为清单自述，界面标明来源；内置示例会校验内容与应用所附示例完全一致。

版本格式为 `major.minor.patch`。同一 ID 的更新必须高于已有全部版本；安装和更新后的版本默认停用，用户确认后启用。历史版本可切换，切换后也须再次启用。每个项目可保留 24 个扩展，每个扩展最多 8 个版本；卸载将移除该项目对应扩展和其全部历史版本。管理操作按项目绑定和修订号提交，避免过期请求覆盖新设置。

## 检查

```powershell
cargo test -p lizi-tools extensions::tests
python -I -B -X utf8 scripts/verify-extensions.py --bin dist/lizi.exe
```

脚本使用临时项目、合成模型凭据和本机回环模型服务。请先构建与当前仓库匹配的二进制。
