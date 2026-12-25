# 2.0 模型能力与原生接口

栗子支持已有的 OpenAI 兼容 Chat Completions、Anthropic Messages 和离线 Mock。2.0 增加可单独选择的 OpenAI Responses API。模型协议的选择与本地工具执行策略相互独立。模型可通过函数调用自主管理任务，栗子的本地工具权限、审批、并行读写约束和结果回执继续生效。

## 工作台设置

在「模型设置」中选择兼容格式、服务地址和模型并保存。选择 Responses 时，按服务商要求填写 API 根路径，栗子会追加 `/responses`。更改协议或服务地址时重新核对并填写密钥。打开「模型策略」，可按型号读取服务商声明、手动填写缺失的窗口或推理档位，并设置自适应执行参数。保存后从下一轮开始生效。

同一服务商内的模型分配默认关闭。显式启用时，按图片、长输入、项目任务、简短新对话的顺序匹配非空规则。简短新对话指不带附件、最多 240 字的通用新聊天。项目子任务可单独设置。没有相应配置时使用已选模型，手动从对话框切换型号会退出自动分配。现有会话的输入、工具输出和相关上下文可随任务发送给同一接口中选定的型号，请在启用前核查其数据处理和费用规则。

## 能力发现与参数

模型列表使用已有服务地址和用户指定的凭据请求 `/models`，Anthropic 使用 `/v1/models`，并支持其分页游标。单模型详情使用对应的 `/models/{id}`。查询不会触发模型生成。HTTP 重定向被禁用，分页只向原地址发送请求。

`ModelCapabilities` 表达下列信息。只有服务商声明或用户填写的值才能用于扩展上下文窗口及输出上限，空字段表示缺乏依据。

| 字段 | 含义 |
| --- | --- |
| `api` | 已选接口 `chat_completions`、`responses`、`anthropic_messages` 或 `mock` |
| `context_window` | 上下文窗口或 Anthropic 独立输入上限 |
| `max_output_tokens` | 该接口单次生成的最大输出 token，包含推理 token |
| `tools`、`parallel_tools` | 本地函数调用及并行函数请求支持情况 |
| `vision` | 图像输入支持情况 |
| `reasoning_levels` | 该端点已声明的推理强度档位 |
| `reasoning_fixed_on` | 是否无法关闭推理 |
| `adaptive_thinking` | Anthropic 是否声明支持自适应思考 |
| `output_token_parameter` | 兼容 Chat 端点声明的输出限制参数 `max_tokens` 或 `max_completion_tokens` |
| `provenance` | `provider_metadata` 服务商返回、`legacy_compatibility` 原有模型兼容表、`mock` 本地模拟、`unknown` 未取得声明 |

OpenAI 官方模型查询通常返回 ID、创建时间和提供方等基本字段，因此不能由查询结果确定上下文或工具能力。DeepSeek 的查询可返回上下文窗口、最大输出、模态、推理强度和各协议元信息。Anthropic 的模型信息包括输入和输出限制，以及思考、图片等能力。在 OpenAI 兼容服务中也识别常见的 `context_length`、`top_provider.max_completion_tokens`、`input_modalities` 和 `supported_parameters` 字段。例如，模型名为某个 GPT 系列型号无法证明该服务确实开放了对应上下文窗口。旧版推理档位兼容表仍可用于已知模型，但有明确的来源标识。

已确认的共享上下文窗口最多预留四分之一作为生成空间，避免最大输出与上下文同等规模时无法正常输入任务。实际生成根据编译后的输入估计与服务商的最大输出上限动态限制。Anthropic 的 `max_input_tokens` 是独立输入上限。没有有效的容量声明时沿用旧版上下文管理与服务端输出默认值，输入 token 估计仍可能与真实分词不同。

## 原生 Responses API

在模型接口设置中明确选择 `openai_responses`，将 API Base 设置为服务商的 API 根地址（例如 OpenAI 的 `/v1`）。请求发往同一根地址的 `/responses`，采用 `instructions`、`input`、原生函数定义和 `reasoning.effort`。用户已上传的图片以 `input_image` 数据 URI 传递，服务商明确不支持图片或工具时会在请求前给出错误。

函数调用使用 Responses 的 `call_id` 关联 `function_call` 和 `function_call_output`。原生函数并行由服务商决定，服务商声明不允许并行时会设置 `parallel_tool_calls: false`。函数参数必须能解析成 JSON 对象，调用 ID 不可重复，未完整返回的调用不执行。本地 MCP 注册的函数与其他工具同样经栗子的现有策略处理。

服务商使用 SSE 时，文本和推理摘要增量立即传递给运行时，函数调用及实际用量以完整 `response.completed` 回执为准。也支持一次返回完整 JSON 的网关。流式中断、响应未完成、无法识别的输出项和无效函数参数会使本轮失败，避免执行残缺的函数调用。原生 `input_tokens`、`output_tokens` 和 `input_tokens_details.cached_tokens` 用于既有用量统计。

Responses 请求设置 `store: false`。有函数调用的回合在同一模型适配器实例内缓存原生输出项，并核对之前的上下文和 assistant 工具调用记录，随后把原生 reasoning item、函数项与函数结果一起送回服务商。OpenAI 的加密 reasoning 内容保持为服务商返回的原始数据。进程重启、切换模型、上下文压缩或修改导致匹配失败时，只能按照持久化的普通对话和工具回执重建输入，原生加密 reasoning 内容不会被重新构造。对于文本回复，持久化原生输出项也尚未实现。

兼容型 Responses 网关不一定实现 OpenAI 所有字段。默认严格使用已选接口。适配器允许上层明确启用 Chat 兼容降级，对 HTTP 405、501 或具有明确端点不存在错误的 HTTP 404 进行 Chat 请求。认证、模型不存在、速率限制、请求参数错误、流开始后的失败等不触发降级。旧版 Chat 与 Anthropic 的请求入口继续工作。

## Anthropic 与 DeepSeek 的推理回合

Anthropic 声明支持 adaptive thinking 时，使用 `thinking.type: adaptive` 及 `output_config.effort`，依据已声明上限留出输出空间。旧式扩展思考沿用固定预算并适配已知输出上限。同一适配器实例内完整返回的签名思考块可随工具回合原样传回服务商。DeepSeek Flash、V4 和 V3.2 Chat 在携带工具时回传同一实例内匹配历史的 `reasoning_content`；DeepSeek Responses 保留其明文 reasoning item。缓存丢失或上下文发生变化会影响这些推理回合的连续性，具体模型可能返回协议错误。

## 验收范围

`scripts/verify-models-v2.py --bin dist/lizi.exe` 使用临时隔离工作区、合成凭据和本机 HTTP 模拟服务，验证模型发现、原生 Responses 两步工具回合、文本与推理摘要流式传输、函数 ID、真实本地文件读取结果、缓存用量及严格端点错误。单元测试另覆盖模型能力解析、原生并行调用和明确允许的协议降级。实际模型质量和服务商账户开放权限需要使用相应账号另行验证。

当前适配器暴露本地运行时已经注册并受策略约束的函数。OpenAI/DeepSeek 的服务端网络检索、代码执行、远程 MCP、后台模型任务及其他专用输出类型尚未接入本地权限和结果回执体系，当前接口不声明这些云端内置工具。Responses 的消息和图像格式也不代表音视频生成能力。

## 协议参考

- [OpenAI Responses 创建接口](https://developers.openai.com/api/reference/cli/resources/responses/methods/create)
- [OpenAI 函数调用](https://developers.openai.com/api/docs/guides/function-calling)
- [OpenAI 推理与上下文连续性](https://developers.openai.com/api/docs/guides/reasoning)
- [OpenAI 模型详情](https://developers.openai.com/api/reference/resources/models/methods/retrieve/)
- [Anthropic 模型详情](https://platform.claude.com/docs/en/api/http/models/retrieve)
- [Anthropic 自适应思考](https://platform.claude.com/docs/en/build-with-claude/thinking/adaptive)
- [DeepSeek 模型列表](https://api-docs.deepseek.com/api/list-models/)
- [DeepSeek 思考模式](https://api-docs.deepseek.com/guides/thinking_mode/)
- [DeepSeek Responses API](https://api-docs.deepseek.com/guides/responses_api/)
