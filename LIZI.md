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
| lizi-cli | 提供六个命令和 Windows 托盘启动器 |

## 修改时要守住的行为

- 保持依赖无环。会话列表只展示 Chat，Internal 供内部任务使用。升级时兼容旧记录，不能丢失置顶、归档、图片引用或手工标题。
- 默认使用 Ask 与 OsNative。所有工具调用都要经过统一策略检查，审批结果与 TurnStatus 要反映真实执行结果。简洁模式也必须能看到待审批操作和失败信息。
- apply_patch 每一处都须唯一匹配。先校验整批修改和文件版本，再保存快照并原子写入。保留 UTF-8 BOM 和换行符，写入和恢复均不得覆盖未经确认的手动修改。
- 不向工具、日志或测试暴露真实模型密钥。运行测试使用临时工作区、合成凭据和本机模拟服务。不得把个人数据目录和构建产物提交到源码库。

## 发布检查

在根目录依次运行以下命令，确保无警告、无失败。发布后核对两个程序的哈希，并用临时工作区验证首次连接、审批、回滚和重复启动。

```powershell
cargo check --workspace --all-targets
cargo test --workspace
node --test crates/lizi-web/tests/usage-history.test.cjs
cargo build --release -p lizi-cli --bins --locked
```
