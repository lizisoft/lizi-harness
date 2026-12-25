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
]


def script_response(case, step, auxiliary=False):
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
        ]
    if step == 0 and case["id"] == "context-continuity":
        message["content"] = "context pressure fixture " + "Z" * 165_000
    return {"choices": [{"message": message}],
            "usage": {"prompt_tokens": 120 + 20 * step, "completion_tokens": 24}}
