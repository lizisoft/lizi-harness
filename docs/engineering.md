# 栗子 2.0 工程索引与编辑器协同

## 使用工程工作台

打开本机项目后进入工程索引面板。索引读取项目源码，使用 Tree-sitter 识别符号声明、标识符引用和调用表达式，提供以下查询。

| 查询 | 结果 |
| --- | --- |
| 符号搜索 | 按符号名称或限定名称部分匹配函数、类型、类、变量等声明 |
| 定义 | 精确名称的声明候选，支持按调用文件、行号优先排序 |
| 引用 | 精确名称的标识符出现位置和所在声明 |
| 调用关系 | 调用者、被调用名称和调用位置 |
| 影响分析 | 从被调用符号回溯潜在调用者，默认两层，最多五层 |

查询结果可复制源码位置或交给聊天继续分析。索引使用 UTF-8 字节列号和从 1 开始的行号。覆盖状态展示索引文件数、符号数、本次解析和复用数量，以及超出资源上限或解析错误的情况。

## 模型工具

只有项目模式注册以下六个只读工具，Plan 模式也可使用。所有调用通过已有 ToolPolicy。工具结果保留覆盖和候选性质说明。

- `project_index` 构建或检查索引，忽略元数据缓存会重新核对内容指纹。
- `symbol_search` 模糊查找项目声明。
- `symbol_definition` 查找定义候选，可提供项目相对路径和行号。
- `symbol_references` 查找标识符引用候选。
- `symbol_calls` 查看传入与传出调用。
- `symbol_impact` 查看可能影响的文件与调用链，支持 `depth` 和 `limit`。

## VS Code 集成

安装本地 VSIX 后，在 VS Code 命令面板中输入 `栗子：`。先启动栗子工作台，并将相同本机文件夹设为活动项目和 VS Code 工作区。执行「栗子：核对本机工作台连接」，它会验证本机服务、实例和工作区路径。实际工作台端口不同，可在 VS Code 用户级设置中指定 `lizi.studioUrl`。

| 命令 | 行为 |
| --- | --- |
| 搜索项目索引 | 查询栗子语法索引，可打开项目内的候选声明 |
| 语言服务定义跳转 | 调用 `vscode.executeDefinitionProvider` 并选择跳转位置 |
| 语言服务引用查询 | 调用 `vscode.executeReferenceProvider` 并选择引用位置 |
| 语言服务文档符号 | 调用 `vscode.executeDocumentSymbolProvider` 查看符号 |
| 语言服务诊断 | 读取 VS Code 当前语言扩展提供的诊断信息，并导航至相应位置 |
| 语言服务补全 | 获取语言服务候选，打开 VS Code 自带的补全选择界面 |
| 语言服务重命名预览 | 调用 `vscode.executeDocumentRenameProvider`，展示项目内文本编辑的只读差异 |
| 选区转工作台任务草稿 | 明确选择内容、填写任务并确认后打开本机聊天草稿，核对后由用户发送 |
| 核对项目 Git 差异 | 通过栗子已有 Git 只读核对能力显示工作区或暂存区差异 |
| 打开项目终端 | 打开 VS Code 原生终端，工作目录为已确认的栗子活动项目 |

重命名预览支持语言服务返回的文本编辑。文件级资源操作需要在 VS Code 原生重构界面核对。VS Code 的语言入口需要当前语言的内置语言服务或已安装的语言扩展。无诊断或补全候选时，根据语言服务返回结果提示用户。

选区草稿仅保存于栗子进程内存，十分钟后过期，领取一次后失效。确认打开草稿会将选区发送至本机 HTTP 服务，模型调用沿用工作台用户主动发送的正常入口。

## 索引与安全边界

索引覆盖 Rust、Python、JavaScript（含 JSX）、TypeScript（含 TSX）和 Go。按文件保存摘要、内容指纹、定义、引用、调用和名称倒排路径；文件发生变更时更新其记录及倒排项，文件删除时移除记录。`project_index` 可显式检查内容，其他查询根据文件修改时间和大小复用已有解析。索引只存进程内存，重启后重建，最多保留两个项目的缓存。

Tree-sitter 是语法解析器。栗子服务端将重名符号、动态调用、类型重载、导入绑定以及跨语言同名符号都视为待验证候选，编译器级跳转由 VS Code 语言服务提供。索引也可能部分覆盖有语法错误、依赖生成或不支持语法的文件。

每个索引限制 25,000 个源码文件、192 MiB 已索引源码总量、单文件 1 MiB、单文件约 15,000 个符号/引用/调用以及整体 100 万个记录。忽略 `.gitignore` 规则中的排除路径，以及隐藏目录、构建输出、依赖目录和 `.lizi`。通过原有 SandboxPolicy 校验规范路径、私有路径及别名，再读取文件；Web 端额外使用项目租约及精确项目 ID。VS Code 扩展只连接显式的 HTTP 回环地址，不跟随重定向。对编辑器文件路径进行物理路径和链接检查，再由本机工作台复核权限。远程、虚拟和不信任的工作区不受支持。扩展不会自行启动语言服务器或栗子工作台。

## 构建和验证

在 `editors/vscode` 目录使用官方 `@vscode/vsce` 打包，扩展没有运行时 npm 依赖：

```powershell
npx @vscode/vsce package --no-dependencies --allow-missing-repository
```

在项目根目录运行以下检查：

```powershell
cargo test -p lizi-tools engineering
node --test scripts/verify-engineering.cjs
python -I -B -X utf8 scripts/verify-engineering.py --bin dist/lizi.exe
```

HTTP 验收仅启动临时工作台及合成项目，不连接模型。测试覆盖多语言索引、语法候选、增量刷新、删除文件、私有路径、草稿单次领取和活动项目切换。Node.js 测试覆盖扩展命令注册、回环地址边界、相对路径检查及传输限制。真实的 VS Code 语言服务器行为需要在安装了相应语言扩展的本机 VS Code 中交互验收。

另可在独立临时 npm 目录中安装 `typescript@5.9.3` 和 `typescript-language-server@6.1.0`，执行真实 TypeScript 语言服务的无窗口测试。

```powershell
npm --prefix <临时目录> install --no-audit --no-fund --ignore-scripts typescript@5.9.3 typescript-language-server@6.1.0
node scripts/verify-engineering-lsp.cjs <临时目录>/node_modules
```

此测试启动真实 `typescript-language-server` 和 `tsserver`，使用临时 TypeScript 文件、禁用插件及自动类型依赖安装。通过替身 VS Code API 将扩展命令处理器的请求映射为语言服务器协议，检查定义跳转、引用位置、文档符号、TS2322 类型诊断、`alpha` 补全建议和跨声明及引用的重命名差异，确认预览不写源文件。该验收覆盖真实语言服务响应与扩展处理逻辑，VS Code 的实际 Extension Development Host、原生补全界面和交互体验仍需在编辑器中验收。
