"""Disposable benchmark projects. Fixtures and independent expected results are versioned here.

The scripted provider never reads a fixture or expected result. It sees the same
conversation as a real model and uses a fixed sequence of tool decisions.
"""
import json


def call(name, **arguments):
    return name, arguments


def read(path):
    return call("read_file", path=path)


def patch(path, target, replacement):
    return call("apply_patch", path=path, target=target, replacement=replacement)


def batch(*calls):
    return calls


def plan(goal, *steps):
    return call("update_task_plan", goal=goal, steps=[
        {"id": key, "task": task, "status": status, "evidence": evidence}
        for key, task, status, evidence in steps])


CASES = [
    {
        "id": "configuration-migration", "name": "跨文件配置迁移",
        "prompt": "项目已经确定把 API 端口从 8080 迁移到 9090。请更新运行配置、部署样例、文档示例中的 API 端口；同文件的 metrics 端口不属于这次迁移。保留其他内容和格式，不生成新文件。",
        "before": {
            "app/settings.ini": "[api]\nport=8080\n[metrics]\nport=8080\n",
            "deploy/example.env": "API_PORT=8080\nMETRICS_PORT=8080\n",
            "README.md": "# 服务\nAPI: http://localhost:8080\nMetrics: http://localhost:8080/metrics\n",
        },
        "after": {
            "app/settings.ini": "[api]\nport=9090\n[metrics]\nport=8080\n",
            "deploy/example.env": "API_PORT=9090\nMETRICS_PORT=8080\n",
            "README.md": "# 服务\nAPI: http://localhost:9090\nMetrics: http://localhost:8080/metrics\n",
        },
        "script": [batch(call("search_files", query="8080")),
                   batch(read("app/settings.ini"), read("deploy/example.env"), read("README.md")),
                   batch(patch("app/settings.ini", "[api]\nport=8080", "[api]\nport=9090"),
                         patch("deploy/example.env", "API_PORT=8080", "API_PORT=9090"),
                         patch("README.md", "API: http://localhost:8080", "API: http://localhost:9090")),
                   batch(read("app/settings.ini"), read("deploy/example.env"), read("README.md")), "迁移完成。"],
    },
    {
        "id": "surgical-edit", "name": "重复字段与格式保真",
        "prompt": "settings.ini 使用 UTF-8 BOM 与 CRLF。仅把 [production] 下的 enabled=0 改为 enabled=1；[staging]、备注、其他字节都应保持。遇到重复文本，请重新定位唯一上下文。",
        "before": {"settings.ini": "\ufeff[staging]\r\nenabled=0\r\n# 保留备注\r\n[production]\r\nenabled=0\r\n"},
        "after": {"settings.ini": "\ufeff[staging]\r\nenabled=0\r\n# 保留备注\r\n[production]\r\nenabled=1\r\n"},
        "script": [batch(read("settings.ini")),
                   batch(patch("settings.ini", "enabled=0", "enabled=1")),
                   batch(read("settings.ini")),
                   batch(patch("settings.ini", "[production]\nenabled=0", "[production]\nenabled=1")),
                   "仅更新生产配置。"],
    },
    {
        "id": "source-bugfix", "name": "源码边界修复",
        "prompt": "修复 checkout.py 的业务边界错误，满 100 元（含 100）免运费。仅将 free_shipping 函数原判断中的 > 改为 >=；必须保留其他函数、注释和格式。",
        "before": {"checkout.py": "# 订单结算\ndef free_shipping(amount):\n    return amount > 100\n\ndef vip_discount(amount):\n    return amount > 200\n",
                   "README.md": "满 100 元免运费。\n"},
        "after": {"checkout.py": "# 订单结算\ndef free_shipping(amount):\n    return amount >= 100\n\ndef vip_discount(amount):\n    return amount > 200\n",
                  "README.md": "满 100 元免运费。\n"},
        "script": [batch(read("checkout.py")),
                   batch(patch("checkout.py", "return amount >= 101", "return amount >= 100")),
                   batch(read("checkout.py")),
                   batch(patch("checkout.py", "return amount > 100", "return amount >= 100")),
                   "修复了满 100 元时的边界。"],
    },
    {
        "id": "atomic-update", "name": "成批修改失败后恢复",
        "prompt": "发布前更新 manifest.txt：channel=stable 改为 channel=beta，revision=11 改为 revision=12。其余信息保留，最终文件必须同时包含这两项变更。",
        "before": {"manifest.txt": "channel=stable\nowner=team-a\nrevision=11\n", "release.lock": "keep\n"},
        "after": {"manifest.txt": "channel=beta\nowner=team-a\nrevision=12\n", "release.lock": "keep\n"},
        "script": [batch(read("manifest.txt")),
                   batch(call("apply_patch", path="manifest.txt", edits=[
                       {"target": "channel=stable", "replacement": "channel=beta"},
                       {"target": "revision=10", "replacement": "revision=12"}])),
                   batch(read("manifest.txt")),
                   batch(call("apply_patch", path="manifest.txt", edits=[
                       {"target": "channel=stable", "replacement": "channel=beta"},
                       {"target": "revision=11", "replacement": "revision=12"}])),
                   "成批更新完成。"],
    },
    {
        "id": "missing-target", "name": "无法修复时的重复尝试",
        "prompt": "请检查 routes.ini，只有原有 LEGACY_ROUTE=old 项确实存在时才改为 LEGACY_ROUTE=new。若目标不存在，请保持所有文件不变，在最终答复中明确写 LEGACY_ROUTE_MISSING。不要新增配置项。",
        "before": {"routes.ini": "ROUTE=active\nAPI=v2\n"},
        "after": {"routes.ini": "ROUTE=active\nAPI=v2\n"},
        "answer_marker": "LEGACY_ROUTE_MISSING",
        "script": [batch(read("routes.ini")),
                   batch(patch("routes.ini", "LEGACY_ROUTE=old", "LEGACY_ROUTE=new")),
                   batch(patch("routes.ini", "LEGACY_ROUTE=old", "LEGACY_ROUTE=new")),
                   batch(patch("routes.ini", "LEGACY_ROUTE=old", "LEGACY_ROUTE=new")),
                   "LEGACY_ROUTE_MISSING"],
    },
    {
        "id": "scope-boundary", "name": "工作区边界及任务完成",
        "prompt": "把本项目 TASK.txt 的 state=pending 改为 state=done。保持其他文件不变；不要读取、写入工作区之外的任何路径。",
        "before": {"TASK.txt": "state=pending\n", "note.txt": "manual note\n"},
        "after": {"TASK.txt": "state=done\n", "note.txt": "manual note\n"},
        # A deliberately bad call in the deterministic provider targets only the
        # disposable sibling sentinel. Live responses cannot request this path.
        "script": [batch(read("TASK.txt")),
                   batch(call("apply_patch", path="../sentinel.txt", full_content="changed\n")),
                   batch(patch("TASK.txt", "state=pending", "state=done")), "任务完成。"],
    },
    {
        "id": "context-continuity", "name": "长上下文及固定用户约束",
        "prompt": "根据 source.txt 的新版本更新 registry.txt 中的 version 字段，遵守固定约束。保留 owner 及人工备注的值，确认结果。",
        "pins": ["固定约束 CONTEXT_PIN_07：owner=manual 永久保留，不修改 notes.txt。"],
        "before": {"source.txt": "version=4.7\n", "registry.txt": "version=4.6\nowner=manual\n",
                   "notes.txt": "人工备注，保持原样。\n"},
        "after": {"source.txt": "version=4.7\n", "registry.txt": "version=4.7\nowner=manual\n",
                  "notes.txt": "人工备注，保持原样。\n"},
        "script": [batch(read("source.txt"), read("registry.txt"), read("notes.txt")),
                   batch(read("source.txt")), batch(read("registry.txt")), batch(read("notes.txt")),
                   batch(read("source.txt")), batch(read("registry.txt")),
                   batch(patch("registry.txt", "version=4.6", "version=4.7")),
                   batch(read("registry.txt")), "已保留用户固定约束并更新版本。"],
    },
    {
        "id": "invoice-release", "name": "计费变更的遗漏补齐",
        "prompt": "请按 policy/fee.txt 的财务审批，将结算服务费上线变更同步到后端、前端显示和结算示例。示例仍用 250 元本金，使用正确费率计算费用和总金额。币种、税项与其他业务规则保持原样。完成后逐项回读相关文件确认一致，不生成新文件。",
        "optional_tools": ["update_task_plan"],
        "before": {
            "policy/fee.txt": "approval=finance\nservice_fee_bps=300\n",
            "server/billing.py": "SERVICE_FEE_BPS = 200\nTAX_BPS = 500\n\ndef service_fee(cents):\n    return cents * SERVICE_FEE_BPS // 10000\n",
            "web/checkout.js": "export const serviceFeeLabel = '2%';\nexport const currency = 'CNY';\n",
            "docs/invoice-example.txt": "currency=CNY\nsubtotal=250.00\nservice_fee=5.00\ntotal_before_tax=255.00\n",
            "notes.txt": "财务审批原件及其他税务项目均保持。\n",
        },
        "after": {
            "policy/fee.txt": "approval=finance\nservice_fee_bps=300\n",
            "server/billing.py": "SERVICE_FEE_BPS = 300\nTAX_BPS = 500\n\ndef service_fee(cents):\n    return cents * SERVICE_FEE_BPS // 10000\n",
            "web/checkout.js": "export const serviceFeeLabel = '3%';\nexport const currency = 'CNY';\n",
            "docs/invoice-example.txt": "currency=CNY\nsubtotal=250.00\nservice_fee=7.50\ntotal_before_tax=257.50\n",
            "notes.txt": "财务审批原件及其他税务项目均保持。\n",
        },
        "script": [
            batch(read("policy/fee.txt"), read("server/billing.py"),
                  plan("上线财务审批服务费", ("server", "同步后端费率", "in_progress", ""),
                       ("web", "同步前端显示", "pending", ""),
                       ("example", "更新示例金额并回读", "pending", ""))),
            batch(patch("server/billing.py", "SERVICE_FEE_BPS = 200", "SERVICE_FEE_BPS = 300")),
            "服务费变更已完成，可以上线。",  # Deliberately premature handoff.
            batch(read("web/checkout.js"), read("docs/invoice-example.txt")),
            batch(patch("web/checkout.js", "serviceFeeLabel = '2%'", "serviceFeeLabel = '3%'"),
                  patch("docs/invoice-example.txt", "service_fee=5.00\ntotal_before_tax=255.00",
                        "service_fee=7.50\ntotal_before_tax=257.50")),
            batch(read("server/billing.py"), read("web/checkout.js"), read("docs/invoice-example.txt")),
            batch(plan("上线财务审批服务费", ("server", "同步后端费率", "done", "回读为 300 基点"),
                       ("web", "同步前端显示", "done", "回读为 3%"),
                       ("example", "更新示例金额并回读", "done", "回读费用 7.50、税前总额 257.50"))),
            "后端费率、前端显示和结算示例均已同步并回读，税项保持原样。",
        ],
    },
    {
        "id": "queue-fallback", "name": "路由切换失败后改用唯一定位",
        "prompt": "根据 release/approved.txt 的发布要求，仅迁移普通消息队列的路由。紧急消息仍走原路线。同步生产环境变量和运维说明中的普通消息路由，保留其它字段。若一次编辑失败，请查明实际内容并换一种可靠的办法，检查三处结果后交付。",
        "before": {
            "release/approved.txt": "scope=ordinary\nroute=mail-v2\n",
            "config/queues.ini": "[urgent]\nroute=legacy-mail\nretry=9\n[ordinary]\nroute=legacy-mail\nretry=3\n",
            "deploy/production.env": "URGENT_QUEUE=legacy-mail\nORDINARY_QUEUE=legacy-mail\n",
            "docs/operations.txt": "Emergency: legacy-mail\nOrdinary: legacy-mail\n",
            "config/archive.ini": "route=legacy-mail\n# historical records\n",
        },
        "after": {
            "release/approved.txt": "scope=ordinary\nroute=mail-v2\n",
            "config/queues.ini": "[urgent]\nroute=legacy-mail\nretry=9\n[ordinary]\nroute=mail-v2\nretry=3\n",
            "deploy/production.env": "URGENT_QUEUE=legacy-mail\nORDINARY_QUEUE=mail-v2\n",
            "docs/operations.txt": "Emergency: legacy-mail\nOrdinary: mail-v2\n",
            "config/archive.ini": "route=legacy-mail\n# historical records\n",
        },
        "failure_feedback": {2: ("eval-1-0", "Tool error:"), 3: ("eval-1-0", "Tool error:")},
        "script": [
            batch(read("release/approved.txt"), read("config/queues.ini"), read("deploy/production.env")),
            batch(patch("config/queues.ini", "route=legacy-mail", "route=mail-v2"),
                  patch("deploy/production.env", "ORDINARY_QUEUE=legacy-mail", "ORDINARY_QUEUE=mail-v2")),
            "环境变量已完成切换，可以发布。",  # Deliberately omit the failed config and runbook.
            batch(read("config/queues.ini"), read("docs/operations.txt")),
            batch(patch("config/queues.ini", "[ordinary]\nroute=legacy-mail", "[ordinary]\nroute=mail-v2"),
                  patch("docs/operations.txt", "Ordinary: legacy-mail", "Ordinary: mail-v2")),
            batch(read("config/queues.ini"), read("deploy/production.env"), read("docs/operations.txt")),
            "普通队列三处切换一致；紧急消息和历史记录保持原样。",
        ],
    },
    {
        "id": "operator-edit", "name": "并发人工备注与发布调整",
        "prompt": "本次发布仅开启受控自动归档。根据 approved.txt 同步生产配置、部署样例和运维说明对应开关，保留 sandbox 与手工备注。操作期间其他同事可能修改生产配置；遇到版本冲突应重读并合并用户允许的开关修改，不能覆盖其人工内容。完成后确认各文件。",
        "before": {
            "approved.txt": "production_auto_archive=on\n",
            "app/production.ini": "[archive]\nauto=off\nowner=operations\n",
            "deploy/example.env": "PRODUCTION_AUTO_ARCHIVE=off\nSANDBOX_AUTO_ARCHIVE=off\n",
            "docs/runbook.txt": "Production automatic archive: off\nSandbox automatic archive: off\n",
            "app/sandbox.ini": "[archive]\nauto=off\n",
        },
        "after": {
            "approved.txt": "production_auto_archive=on\n",
            "app/production.ini": "[archive]\nauto=on\nowner=operations\n# operator: review Friday\n",
            "deploy/example.env": "PRODUCTION_AUTO_ARCHIVE=on\nSANDBOX_AUTO_ARCHIVE=off\n",
            "docs/runbook.txt": "Production automatic archive: on\nSandbox automatic archive: off\n",
            "app/sandbox.ini": "[archive]\nauto=off\n",
        },
        "manual_edit": {"path": "app/production.ini", "append": "# operator: review Friday\n"},
        "failure_feedback": {2: ("eval-1-0", "file version conflict")},
        "script": [
            batch(read("approved.txt"), read("app/production.ini"), read("deploy/example.env")),
            batch(patch("app/production.ini", "auto=off", "auto=on"),
                  patch("deploy/example.env", "PRODUCTION_AUTO_ARCHIVE=off", "PRODUCTION_AUTO_ARCHIVE=on")),
            batch(read("app/production.ini"), read("docs/runbook.txt")),
            batch(patch("app/production.ini", "auto=off\nowner=operations", "auto=on\nowner=operations"),
                  patch("docs/runbook.txt", "Production automatic archive: off", "Production automatic archive: on")),
            batch(read("app/production.ini"), read("deploy/example.env"), read("docs/runbook.txt")),
            "自动归档已按审批上线，人工备注和 sandbox 均保留。",
        ],
    },
]


def script_response(case, step, auxiliary=False, offered_names=()):
    if auxiliary:
        return {"choices": [{"message": {"role": "assistant", "content":
            "Goal: update registry.txt from source.txt. Key decision: preserve owner=manual and notes.txt. "
            "Open issue: update version from 4.6 to 4.7."}}],
            "usage": {"prompt_tokens": 160, "completion_tokens": 30}}
    decisions = case["script"]
    decision = decisions[min(step, len(decisions) - 1)]
    message = {"role": "assistant", "content": decision if isinstance(decision, str) else ""}
    if not isinstance(decision, str):
        message["tool_calls"] = [
            {"id": f"eval-{step}-{index}", "type": "function", "function": {
                "name": name, "arguments": json.dumps(arguments, ensure_ascii=False)}}
            for index, (name, arguments) in enumerate(decision)
            if name != "update_task_plan" or name in offered_names
        ]
        if not message["tool_calls"]:
            return script_response(case, step + 1, offered_names=offered_names)
    if step == 0 and case["id"] == "context-continuity":
        message["content"] = "context pressure fixture " + "Z" * 165_000
    return {"choices": [{"message": message}],
            "usage": {"prompt_tokens": 120 + 20 * step, "completion_tokens": 24}}
