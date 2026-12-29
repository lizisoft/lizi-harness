"""Verify native Office tools and approval/recovery against a built Lizi binary.

Usage: python -I -B -X utf8 scripts/verify-office.py --bin dist/lizi.exe
Requires python-docx, openpyxl and python-pptx for independent file open/readback.
Only disposable projects, synthetic documents and local loopback are used.
"""

import argparse
import hashlib
import json
import os
import runpy
import subprocess
import tempfile
import time
import zipfile
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread
from urllib.error import URLError

from docx import Document
from openpyxl import Workbook, load_workbook
from pptx import Presentation
from pptx.util import Inches

helpers = runpy.run_path(str(Path(__file__).with_name("verify-preview.py")))
require = helpers["require"]
send = helpers["send"]
stream_events = helpers["stream_events"]
OfflineChecks = helpers["OfflineChecks"]
MockHandler = helpers["MockHandler"]
tool_reply = helpers["tool_reply"]
write_json = helpers["write_json"]
free_port = helpers["free_port"]


def sha(data):
    return hashlib.sha256(data).hexdigest()


def test_call(base, model, project, tool, args, accepted=True, deny=False, intervene=None, mode="ask"):
    model.replies = deque([tool_reply("office-fixture", tool, **args), {"content": "Fixture complete."}])
    model.unexpected.clear()
    target = project / args["path"] if tool in {"office_create", "office_edit", "office_compose"} else None
    previous = target.read_bytes() if target is not None and target.exists() else None
    expected_rejected = previous
    previews, events, sid = [], [], None
    with send(base, "/api/chat/stream", {"prompt": f"Test {tool}", "execution_mode": mode}) as response:
        for event, body in stream_events(response):
            if event == "meta":
                sid = body["session_id"]
            if event != "trace":
                continue
            kind = body["kind"]
            events.append(kind)
            if kind["type"] != "tool_approval_requested":
                continue
            require(target is not None, "read-only tool asked for approval")
            require((target.read_bytes() if target.exists() else None) == previous, "Office output changed before approval")
            preview = kind["preview"]
            previews.append(preview)
            if accepted or intervene or deny:
                require(preview["before_sha256"] == (sha(previous) if previous is not None else None), "incorrect output preimage hash")
                require(len(preview["after_sha256"]) == 64 and preview["after"], "missing complete Office candidate preview")
            if intervene:
                manual = intervene()
                if manual is not None:
                    expected_rejected = manual
            with send(base, f"/api/sessions/{sid}/approve", {"request_id": kind["request_id"], "decision": "deny" if deny else "allow_once"}) as approval:
                require(approval.status == 200, "approval failed")
    results = [event["result"] for event in events if event["type"] == "tool_call_completed" and event["result"]["tool_name"] == tool]
    require(len(results) == 1 and results[0]["ok"] == accepted, f"unexpected Office result: {results}")
    require(not model.replies and not model.unexpected, "model fixture received unexpected requests")
    checkpoints = [event for event in events if event["type"] == "checkpoint_created"]
    if deny:
        require(len(previews) == 1, "declined Office write must still request approval")
    if target is not None and accepted:
        require(len(checkpoints) == 1 and checkpoints[0]["path"] == args["path"], "write lacks a matching checkpoint")
        if mode == "auto":
            require(not previews, "Auto mode unexpectedly asked for a second Office approval")
            receipt = json.loads(results[0]["content"])
            require(receipt["checkpoint"] == checkpoints[0]["checkpoint_id"], "Auto checkpoint not recorded")
            require(sha(target.read_bytes()) == receipt["sha256"], "Auto output hash does not match its receipt")
        else:
            require(len(previews) == 1, "write lacks approval")
            require(sha(target.read_bytes()) == previews[0]["after_sha256"], "Office candidate hash differs from file")
    elif target is not None:
        require((target.read_bytes() if target.exists() else None) == expected_rejected and not checkpoints, "rejected Office request caused a write")
    print(f"PASS {tool} {args.get('path', '')} accepted={accepted}", flush=True)
    return sid, results[0], checkpoints


def write_pdf(path):
    content = b"BT /F1 12 Tf 40 100 Td (Office PDF fixture) Tj ET"
    objects = [b"<< /Type /Catalog /Pages 2 0 R >>", b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
               b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
               b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
               b"<< /Length %d >>\nstream\n" % len(content) + content + b"\nendstream"]
    data = bytearray(b"%PDF-1.4\n")
    offsets = [0]
    for index, obj in enumerate(objects, 1):
        offsets.append(len(data))
        data += f"{index} 0 obj\n".encode() + obj + b"\nendobj\n"
    xref = len(data)
    data += b"xref\n0 6\n0000000000 65535 f \n"
    data += b"".join(f"{offset:010d} 00000 n \n".encode() for offset in offsets[1:])
    data += f"trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    path.write_bytes(data)


def exercise(base, model, project):
    original = project / "original.docx"
    document = Document()
    p = document.add_paragraph()
    p.add_run("旧").bold = True
    p.add_run("项目")
    document.add_table(rows=1, cols=1).cell(0, 0).text = "保留表格"
    document.save(original)
    word_hash = sha(original.read_bytes())

    book = Workbook()
    sheet = book.active
    sheet.title = "数据"
    sheet.append(["名称", "金额"])
    sheet.append(["A", 3])
    sheet.append(["B", "=SUM(B2,2)"])
    book.save(project / "original.xlsx")
    excel_hash = sha((project / "original.xlsx").read_bytes())

    presentation = Presentation()
    slide = presentation.slides.add_slide(presentation.slide_layouts[6])
    shape = slide.shapes.add_textbox(Inches(1), Inches(1), Inches(5), Inches(1))
    shape.text = "旧幻灯片"
    presentation.save(project / "original.pptx")
    ppt_hash = sha((project / "original.pptx").read_bytes())
    write_pdf(project / "source.pdf")

    for suffix, expected in [("docx", "旧项目"), ("xlsx", "数据"), ("pptx", "旧幻灯片")]:
        _, result, _ = test_call(base, model, project, "office_read", {"path": "original." + suffix})
        require(expected in result["content"], f"missing {suffix} extracted content")
    _, result, _ = test_call(base, model, project, "office_read", {"path": "source.pdf"})
    require("Office PDF fixture" in result["content"], "missing PDF text")
    _, result, _ = test_call(base, model, project, "office_search", {"paths": ["original.docx", "original.pptx"], "query": "旧"})
    matches = json.loads(result["content"])["matches"]
    require(len(matches) == 2 and {match["path"] for match in matches} == {"original.docx", "original.pptx"}, "Office search result is invalid")

    test_call(base, model, project, "office_edit", {"source": "original.docx", "path": "edited.docx", "edits": [{"paragraph": 1, "target": "旧项目", "replacement": "新项目"}]})
    edited = Document(project / "edited.docx")
    require(edited.paragraphs[0].text == "新项目" and edited.paragraphs[0].runs[0].bold and edited.tables[0].cell(0, 0).text == "保留表格", "DOCX run format/table lost")
    require(sha(original.read_bytes()) == word_hash, "DOCX source modified")

    test_call(base, model, project, "office_edit", {"source": "original.xlsx", "path": "edited.xlsx", "edits": [{"sheet": "数据", "cell": "B2", "value": 9}]})
    edited = load_workbook(project / "edited.xlsx")
    require(edited["数据"]["B2"].value == 9 and edited["数据"]["B3"].value == "=SUM(B2,2)", "XLSX value or formula lost")
    edited.close()
    require(sha((project / "original.xlsx").read_bytes()) == excel_hash, "XLSX source modified")

    test_call(base, model, project, "office_edit", {"source": "original.pptx", "path": "edited.pptx", "edits": [{"slide": 1, "paragraph": 1, "target": "旧幻灯片", "replacement": "新幻灯片"}]})
    require(Presentation(project / "edited.pptx").slides[0].shapes[0].text == "新幻灯片", "PPTX text mismatch")
    require(sha((project / "original.pptx").read_bytes()) == ppt_hash, "PPTX source modified")

    sid, _, _ = test_call(base, model, project, "office_create", {"path": "created.docx", "content": {"blocks": [{"type": "title", "text": "报告"}, {"type": "heading1", "text": "章节"}, "正文", {"type": "table", "rows": [["姓名", "金额"], ["A", 9]]}]}})
    created = Document(project / "created.docx")
    require(created.paragraphs[0].style.name == "Title" and created.paragraphs[1].style.name == "Heading 1", "DOCX heading hierarchy absent")
    require(created.styles["Normal"].font.name == "宋体" and created.styles["Normal"].font.size.pt == 10.5, "DOCX default font or body size incorrect")
    require(created.tables[0].cell(1, 1).text == "9", "DOCX table value wrong")
    endpoint = f"/api/sessions/{sid}/recovery"
    with send(base, endpoint) as response:
        turn = json.load(response)["turns"][0]
    with send(base, endpoint + "/preview", {"turn_event_id": turn["event_id"]}) as response:
        plan = json.load(response)
    with send(base, endpoint, {"head_event_id": plan["head_event_id"], "mode": "files", "selections": [{"checkpoint_id": f["checkpoint_id"], "token": f["token"]} for f in plan["files"]]}) as response:
        result = json.load(response)
    require(result["restored_files"] == 1 and not (project / "created.docx").exists(), "Office create recovery did not remove output")

    test_call(base, model, project, "office_create", {"path": "created.xlsx", "content": {"sheets": [{"name": "报表", "header": True, "rows": [["项目", "金额"], ["甲", 4], ["乙", {"formula": "SUM(B2,5)", "style": "decimal"}]], "chart": {"type": "column", "title": "金额图", "categories": "A2:A3", "values": "B2:B3"}}]}})
    created = load_workbook(project / "created.xlsx")
    sheet = created["报表"]
    require(sheet["B3"].value == "=SUM(B2,5)" and sheet["B3"].number_format == "0.00" and sheet["A1"].font.bold and len(sheet._charts) == 1, "XLSX style, formula or chart not present")
    created.close()

    test_call(base, model, project, "office_create", {"path": "created.pptx", "content": {"slides": [{"title": "报告", "body": ["第一段", "第二段"]}]}})
    created = Presentation(project / "created.pptx")
    require(created.slides[0].shapes[0].text == "报告" and created.slides[0].shapes[1].text == "第一段\n第二段", "PPTX generated slide content mismatch")

    test_call(base, model, project, "office_compose", {"path": "summary.docx", "sources": ["original.docx", "original.xlsx", "original.pptx", "source.pdf"], "title": "汇总"})
    summary = "\n".join(p.text for p in Document(project / "summary.docx").paragraphs)
    require(all(word in summary for word in ("旧项目", "SUM(B2,2)", "旧幻灯片", "Office PDF fixture")), "cross-document extraction lost input")
    test_call(base, model, project, "office_compose", {"path": "summary.xlsx", "sources": ["original.docx", "source.pdf"]})
    summary_book = load_workbook(project / "summary.xlsx")
    require(summary_book.sheetnames == ["来源1", "来源2"] and "Office PDF fixture" in summary_book["来源2"]["B2"].value, "cross-document XLSX content mismatch")
    summary_book.close()
    test_call(base, model, project, "office_compose", {"path": "summary.pptx", "sources": ["original.docx", "source.pdf"]})
    summary_slides = Presentation(project / "summary.pptx")
    require(len(summary_slides.slides) == 2 and "Office PDF fixture" in summary_slides.slides[1].shapes[1].text, "cross-document PPTX content mismatch")
    test_call(base, model, project, "office_create", {"path": "denied.docx", "content": {"blocks": ["不要创建"]}}, accepted=False, deny=True)
    test_call(base, model, project, "office_create", {"path": "auto.docx", "content": {"blocks": ["自动模式验收"]}}, mode="auto")
    require("自动模式验收" in [p.text for p in Document(project / "auto.docx").paragraphs], "Auto Office content mismatch")
    test_call(base, model, project, "office_create", {"path": "unsafe.xlsx", "content": {"sheets": [{"name": "表", "rows": [[{"formula": "WEBSERVICE(\"http://invalid\")"}]]}]}}, accepted=False)
    test_call(base, model, project, "office_edit", {"source": "original.docx", "path": "original.docx", "edits": [{"target": "旧项目", "replacement": "拒绝"}]}, accepted=False)

    def manual_target():
        target = project / "stale-output.docx"
        doc = Document()
        doc.add_paragraph("手工创建")
        doc.save(target)
        return target.read_bytes()

    test_call(base, model, project, "office_create", {"path": "stale-output.docx", "content": {"blocks": ["不能覆盖"]}}, accepted=False, intervene=manual_target)
    # Exercise only a synthetic control path and hardlink inside the disposable project.
    (project / ".lizi").mkdir(exist_ok=True)
    (project / ".lizi" / "private.docx").write_bytes(original.read_bytes())
    test_call(base, model, project, "office_read", {"path": ".lizi/private.docx"}, accepted=False)
    link = project / "hardlink.docx"
    os.link(original, link)
    try:
        test_call(base, model, project, "office_read", {"path": "hardlink.docx"}, accepted=False)
    finally:
        link.unlink()
    unsafe = project / "archive-traversal.docx"
    unsafe.write_bytes(original.read_bytes())
    with zipfile.ZipFile(unsafe, "a") as archive:
        archive.writestr("../escaped.txt", "must not be extracted")
    test_call(base, model, project, "office_read", {"path": "archive-traversal.docx"}, accepted=False)
    require(not (project.parent / "escaped.txt").exists(), "unsafe archive path escaped the project")

    def manual_change():
        doc = Document(original)
        doc.add_paragraph("手工改动")
        doc.save(original)

    test_call(base, model, project, "office_edit", {"source": "original.docx", "path": "stale.docx", "edits": [{"target": "旧项目", "replacement": "拒绝"}]}, accepted=False, intervene=manual_change)
    require("手工改动" in [p.text for p in Document(original).paragraphs], "stale approval overwrote manual source edit")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-office-") as temporary, ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.requests, model.unexpected, model.replies, model.callback = [], [], deque(), None
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        root = Path(temporary).resolve()
        fixture = OfflineChecks(binary, root, model, 30)
        project = fixture.workspace("project")
        (root / ".lizi").mkdir()
        write_json(root / ".lizi" / "config.json", {"active_profile_id": "fixture", "max_steps": 8, "execution_mode": "ask", "sandbox_mode": "local_guarded", "repo_map_enabled": False, "profiles": [{"id": "fixture", "model": "offline-fixture", "api_key": "offline-placeholder", "provider": "openai", "api_base": f"http://127.0.0.1:{model.server_port}/v1", "label": "Offline fixture"}], "projects": [{"id": "project", "name": "Fixture project", "path": str(project)}], "active_project_id": "project"})
        port = free_port()
        base = f"http://127.0.0.1:{port}"
        process = subprocess.Popen([str(binary), "--workspace", str(root), "ui", "--port", str(port)], cwd=root, env=fixture.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        try:
            deadline = time.monotonic() + 15
            while True:
                try:
                    with send(base, "/api/health") as response:
                        require(response.status == 200, "local health check failed")
                    break
                except URLError:
                    require(process.poll() is None and time.monotonic() < deadline, "local service did not start")
                    time.sleep(0.1)
            exercise(base, model, project)
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            model.shutdown()
            thread.join()


if __name__ == "__main__":
    main()
