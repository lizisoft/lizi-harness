# 消息渠道使用说明

## 接收任务通知

从主界面左侧打开「扩展中心 → 消息渠道」，也可通过「设置 → 扩展中心 → 消息渠道」进入。添加渠道，保存后点击「发送测试通知」。接收方确认收到测试通知后启用渠道，再从主界面左侧打开「定时任务」，创建任务时在「完成/失败通知（可选）」中选择已验证并启用的出站渠道。任务运行中的通知尝试可在「详情与历史」核对，实际发送结果以消息渠道回执为准。

- 钉钉群机器人填写群自定义机器人的完整 Webhook 地址。如果机器人启用了加签，同时填写加签密钥。使用关键词验证时可设置关键词“栗子”。
- 企业微信群机器人填写机器人的完整 Webhook 地址，地址中已包含 Key。
- 通用 Webhook 填写支持接收 JSON 的 HTTPS 地址，或明确的本机 `http://127.0.0.1:端口` 地址，并使用至少 32 字节的随机密钥。

任务通知限于任务、运行、状态、时间及回执编号。任务正文、路径、模型回复、工具输入和凭据不随通知发送。通用出站协议使用 `POST` JSON，签名头为 `X-Lizi-Signature`。签名方式与下文入站协议相同，且 JSON 包含 `channel_id`、`delivery_id`、`event_id`、`kind`、`job_id`、`run_id`、`status`、`timestamp_ms`。其中 `kind` 为 `test` 或 `notification`。

修改接入地址、密钥或入站绑定后，重新验证相应方向并启用。Windows 使用当前用户的 DPAPI 保存渠道记录，macOS 使用仅当前用户可读写的本机文件权限。密钥及完整 Webhook 地址在配置保存后不会回显。凭据更换后，原渠道配置仍保留历史回执。

消息回执中的「已接收」指通用接收端返回 HTTP 2xx 或对应机器人返回成功业务码。「已接受」指本机验签通过或任务已成功登记等待执行。「结果未知」表示发送可能已经发生，请先查询回执并在接收方核对。相同渠道、事件和操作的请求不会重复发送或触发。发生进程中断时，尚无确认的发送记录会被标记为结果未知，系统不会自动重发。删除渠道后，原渠道编号对应的回执仍可通过 `GET /api/channels/{id}/receipts` 查询。

## 本机入站触发

先从主界面左侧的「定时任务」创建并启用固定任务，再进入「扩展中心 → 消息渠道」添加通用 Webhook，选择入站触发或双向，绑定已启用的任务并生成随机密钥。保存后点击「验证入站签名」，使用该密钥完成本机验证，然后启用。双向配置还需要完成出站测试。

工作台仅监听本机回环地址。入站接口适用于本机集成程序，钉钉和企业微信的群机器人渠道目前只提供出站通知。入站触发复用原任务，执行模式为只读规划；请求只能填写事件编号、时间戳和固定动作，不接受消息正文、任意命令、项目目录或审批指令。

接口定义

- `POST http://127.0.0.1:<实际端口>/api/channels/<渠道编号>/trigger`
- `Content-Type: application/json`
- `X-Lizi-Signature: sha256=<小写十六进制摘要>`
- JSON 内容为 `{"event_id":"evt_unique_id","timestamp_ms":1700000000000,"action":"verify"}`，时间戳须为请求时的 Unix 毫秒时间，与本机时间误差不超过五分钟。动作 `verify` 只验证本机签名及任务绑定；动作 `trigger` 才登记任务。
- 计算摘要时，将渠道编号、一个换行符和实际提交的原始 JSON 字节按顺序拼接，使用保存的密钥执行 HMAC-SHA256。事件编号须唯一，长度不超过 128，限字母、数字、下划线和连字符。重复请求沿用相同事件编号即可查询原始回执。

下面的 Python 标准库示例在本机控制台运行，读取用户输入的工作台回环 URL、渠道编号和密钥，实时构造验证请求；示例只验证签名。

```python
import getpass
import hashlib
import hmac
import json
import time
import urllib.request
import urllib.parse
import uuid

base = input("本机工作台地址: ").rstrip("/")
parsed = urllib.parse.urlparse(base)
assert parsed.scheme == "http" and parsed.hostname == "127.0.0.1"
assert not parsed.username and not parsed.password and not parsed.query and not parsed.fragment
channel = input("渠道编号: ").strip()
secret = getpass.getpass("签名密钥: ").encode("utf-8")
body = json.dumps({
    "event_id": str(uuid.uuid4()),
    "timestamp_ms": int(time.time() * 1000),
    "action": "verify",
}, separators=(",", ":")).encode("utf-8")
signature = hmac.new(secret, channel.encode("utf-8") + b"\n" + body, hashlib.sha256).hexdigest()
request = urllib.request.Request(
    base + "/api/channels/" + urllib.parse.quote(channel, safe="") + "/trigger",
    data=body,
    headers={"Content-Type": "application/json", "X-Lizi-Signature": "sha256=" + signature},
    method="POST",
)
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
with opener.open(request, timeout=10) as response:
    print(json.load(response)["receipt"])
```

## 协议资料

- [阿里云帮助中心：钉钉群通知](https://help.aliyun.com/zh/rpa/user-guide/send-messages-to-dingtalk-groups)
- [钉钉机器人创建和安装及加签](https://dingtalk.apifox.cn/doc-3550006)
- [腾讯云 CloudBase：企业微信群机器人 Webhook 接入](https://docs.cloudbase.net/recipes/connect-wecom-webhook-cloud-function)
- [GitHub 官方文档：Webhook 签名校验和重放保护](https://docs.github.com/en/webhooks/using-webhooks/best-practices-for-using-webhooks)
- [Microsoft Learn：CryptProtectData](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata)
