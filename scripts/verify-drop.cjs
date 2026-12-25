// Browser acceptance for 2.1 document attachments. Uses only synthetic files in a
// temporary directory and a mock model on loopback. Python Office packages provide
// independent fixture creation and output readback.
'use strict';
const { chromium } = require('playwright');
const { spawn, execFileSync } = require('node:child_process');
const { once } = require('node:events');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const http = require('node:http');

const bin = path.resolve(process.argv[2]);
const shots = process.argv[3];
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'lizi-drop-'));
const input = path.join(root, 'incoming');
const project = path.join(root, 'project');
const requests = [];
const issues = [];
let app, browser, page, model, origin, releaseWait;
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
const hash = file => crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const fixturePath = name => path.join(input, name);
const artifact = path.join(project, '汇总.xlsx');
const marker = '\n\n[用户上传的附件]\n';
const loc = selector => page.locator(selector);

function makeFixtures() {
  fs.mkdirSync(input);
  fs.mkdirSync(project);
  fs.mkdirSync(path.join(root, '.lizi'));
  execFileSync('python', ['-I', '-B', '-X', 'utf8', '-c', `
from pathlib import Path
import sys
from docx import Document
from openpyxl import Workbook
from pptx import Presentation
from pptx.util import Inches
base = Path(sys.argv[1])
doc = Document()
doc.add_paragraph('Word 本机文档样本 GLOBAL_DOC_MARKER')
doc.add_table(rows=1, cols=1).cell(0, 0).text = '表格文字'
doc.save(base / '说明.docx')
for name, label, value in [('甲.xlsx', '甲店', 18), ('乙.xlsx', '乙店', 32)]:
    book = Workbook()
    sheet = book.active
    sheet.title = '金额明细'
    sheet.append(['门店', '金额'])
    sheet.append([label, value])
    book.save(base / name)
ppt = Presentation()
slide = ppt.slides.add_slide(ppt.slide_layouts[6])
slide.shapes.add_textbox(Inches(1), Inches(1), Inches(5), Inches(1)).text = 'PPT 摘要 SLIDE_MARKER'
ppt.save(base / '演示.pptx')
`, input]);
  const stream = Buffer.from('BT /F1 12 Tf 40 100 Td (PDF_DROP_MARKER) Tj ET');
  const objects = [
    '<< /Type /Catalog /Pages 2 0 R >>',
    '<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>',
    '<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>',
    `<< /Length ${stream.length} >>\nstream\n${stream}\nendstream`,
  ];
  let pdf = '%PDF-1.4\n';
  const offsets = [];
  objects.forEach((object, index) => {
    offsets.push(Buffer.byteLength(pdf));
    pdf += `${index + 1} 0 obj\n${object}\nendobj\n`;
  });
  const startXref = Buffer.byteLength(pdf);
  pdf += 'xref\n0 6\n0000000000 65535 f \n';
  pdf += offsets.map(offset => `${String(offset).padStart(10, '0')} 00000 n \n`).join('');
  pdf += `trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n${startXref}\n%%EOF\n`;
  fs.writeFileSync(fixturePath('说明.pdf'), pdf);
  fs.writeFileSync(fixturePath('取消.txt'), '此文件应被移除 CANCEL_MARKER');
  fs.writeFileSync(fixturePath('坏文件.docx'), '不是 Office 压缩包');
}

function userContent(body) {
  const messages = body.messages.filter(message => message.role === 'user').map(message => {
    const user = message.content || '';
    return typeof user === 'string' ? user : user.filter(item => item.type === 'text').map(item => item.text).join('\n');
  });
  return messages.findLast(text => ['合并两份 Excel','综合三类文档','等待队列测试','队列中的 Word'].some(task => text.startsWith(task))) || messages.at(-1) || '';
}

async function modelFixture(req, res) {
  res.setHeader('Content-Type', 'application/json');
  if (req.method === 'GET') {
    return res.end(JSON.stringify({ id: 'fixture', context_window: 256000, max_output_tokens: 32000, capabilities: { tools: true } }));
  }
  assert.equal(req.url, '/v1/chat/completions');
  req.setEncoding('utf8');
  let raw = '';
  for await (const chunk of req) raw += chunk;
  const body = JSON.parse(raw);
  requests.push(body);
  const content = userContent(body);
  const tools = body.tools?.map(tool => tool.function.name) || [];
  let message = { role: 'assistant', content: '本机模型模拟：文档内容已收到。' };
  if (content.includes('合并两份 Excel')) {
    assert(tools.includes('office_create'), 'project must expose approved Office creation');
    const material = JSON.parse(content.slice(content.lastIndexOf(marker) + marker.length));
    assert.equal(material.kind, 'untrusted_documents');
    assert.deepEqual(material.files.map(file => file.name), ['甲.xlsx', '乙.xlsx']);
    const rows = material.files.map(file => {
      const sheet = JSON.parse(file.content).document.sheets[0];
      return ['A2', 'B2'].map(address => sheet.cells.find(cell => cell.cell === address).value);
    });
    assert.deepEqual(rows, [['甲店',18],['乙店',32]]);
    const receipt = body.messages.find(message => message.role === 'tool' && message.tool_call_id === 'drop-summary');
    if (!receipt) {
      const total = rows.reduce((sum, row) => sum + row[1], 0);
      message = { role: 'assistant', content: '', tool_calls: [{ id: 'drop-summary', type: 'function', function: {
        name: 'office_create', arguments: JSON.stringify({ path: '汇总.xlsx', content: { sheets: [{ name: '汇总', header: true, rows: [['门店','金额'], ...rows, ['合计', total]] }] } }),
      } }] };
    } else {
      assert(receipt.content.includes('汇总.xlsx'));
      message.content = '已根据两份 Excel 创建汇总。';
    }
  } else if (content.includes('综合三类文档')) {
    assert(!tools.some(tool => ['office_create', 'office_edit', 'office_read', 'exec_cmd', 'apply_patch'].includes(tool)), 'general chat has local project write/read tools');
    const material = JSON.parse(content.slice(content.lastIndexOf(marker) + marker.length));
    assert.equal(material.kind, 'untrusted_documents');
    assert.deepEqual(material.files.map(file => file.name), ['说明.docx','演示.pptx','说明.pdf']);
    assert(content.includes('GLOBAL_DOC_MARKER') && content.includes('SLIDE_MARKER') && content.includes('PDF_DROP_MARKER'));
    assert(!content.includes('CANCEL_MARKER'));
  } else if (content.startsWith('等待队列测试')) {
    await new Promise(resolve => { releaseWait = resolve; });
    message.content = '等待测试已完成。';
  } else if (content.startsWith('队列中的 Word')) {
    const queued = JSON.parse(content.slice(content.lastIndexOf(marker) + marker.length));
    assert.deepEqual(queued.files.map(file => file.name), ['说明.docx']);
    message.content = '队列 Word 已接收。';
  }
  res.end(JSON.stringify({ choices: [{ message, finish_reason: message.tool_calls ? 'tool_calls' : 'stop' }], usage: { prompt_tokens: 30, completion_tokens: 12 } }));
}

async function dragFiles(names) {
  const files = names.map(name => ({ name, data: [...fs.readFileSync(fixturePath(name))] }));
  await page.evaluate(files => {
    const transfer = new DataTransfer();
    files.forEach(file => transfer.items.add(new File([new Uint8Array(file.data)], file.name)));
    const composer = document.querySelector('#composerDropZone');
    composer.dispatchEvent(new DragEvent('dragover', { bubbles: true, cancelable: true, dataTransfer: transfer }));
    composer.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: transfer }));
  }, files);
}

async function waitReady(count) {
  await page.waitForFunction(count => document.querySelectorAll('#attachTray .document-chip .attachment-preview').length === count, count);
  assert.equal(await loc('#attachTray .attachment-reading, #attachTray .attachment-error').count(), 0);
}

async function preview(name, expected) {
  await loc('#attachTray .document-chip').filter({ hasText: name }).locator('.attachment-preview').click();
  await loc('.attachment-dialog').waitFor();
  assert((await loc('.attachment-preview-content').textContent()).includes(expected));
  if (shots) await page.screenshot({ path: path.join(shots, 'preview-' + name + '.png') });
  await loc('.attachment-dialog footer button').click();
}

async function run() {
  makeFixtures();
  const originals = Object.fromEntries(fs.readdirSync(input).map(name => [name, hash(fixturePath(name))]));
  model = http.createServer((req, res) => modelFixture(req, res).catch(error => {
    issues.push(String(error));
    res.writeHead(500);
    res.end('{}');
  }));
  model.listen(0, '127.0.0.1');
  await once(model, 'listening');
  fs.writeFileSync(path.join(root, '.lizi', 'config.json'), JSON.stringify({
    active_profile_id: 'local-fixture', max_steps: 12, repo_map_enabled: false, execution_mode: 'ask',
    profiles: [{ id: 'local-fixture', provider: 'openai', label: '本机验收', model: 'fixture', api_base: `http://127.0.0.1:${model.address().port}/v1`, api_key: 'local-fixture' }],
    projects: [{ id: 'fixture', name: '文档验收项目', path: project }], active_project_id: null,
  }));
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => /^(Path|SystemRoot|SystemDrive|TMP|TEMP|ComSpec|WINDIR|PATHEXT|ProgramFiles|ProgramFiles\(x86\))$/i.test(key)));
  for (const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA']) env[key] = root;
  app = spawn(bin, ['--workspace',root,'ui','--port','0'], { env, cwd: root, stdio:'ignore', windowsHide:true });
  for (let i = 0; i < 160; i++) {
    try {
      const ep = JSON.parse(fs.readFileSync(path.join(root,'.lizi','studio-endpoint.json'),'utf8'));
      origin = `http://127.0.0.1:${ep.port}`;
      if ((await (await fetch(origin + '/api/health')).json()).ok) break;
    } catch {}
    await delay(100);
  }
  assert(origin);
  assert.equal((await (await fetch(origin + '/api/health')).json()).version, '2.1.0');
  browser = await chromium.launch({ headless:true, executablePath:process.env.LIZI_TEST_BROWSER || undefined });
  page = await browser.newPage({ viewport:{width:1320,height:890} });
  page.on('pageerror', error => issues.push(String(error)));
  page.setDefaultTimeout(20000);
  await page.route('**/*', route => route.request().url().startsWith(origin + '/') ? route.continue() : route.abort());
  await page.goto(origin);
  await loc('.project-main').filter({ hasText:'文档验收项目' }).waitFor();

  // Drop mixed formats outside the current project; no model call before send.
  await dragFiles(['说明.docx','演示.pptx','说明.pdf']);
  await waitReady(3);
  await preview('说明.docx','GLOBAL_DOC_MARKER');
  await preview('演示.pptx','SLIDE_MARKER');
  await preview('说明.pdf','PDF_DROP_MARKER');
  await loc('#fileInput').setInputFiles(fixturePath('取消.txt'));
  await waitReady(4);
  await loc('#attachTray .document-chip').filter({ hasText:'取消.txt' }).locator('[data-remove]').click();
  await loc('#fileInput').setInputFiles(fixturePath('坏文件.docx'));
  await loc('#attachTray .attachment-error').waitFor();
  await loc('#promptInput').fill('综合三类文档');
  await loc('#btnSend').click();
  assert.equal(requests.length, 0, 'a failed attachment must block send until removed');
  await loc('#attachTray .attachment-error [data-remove]').click();
  await page.evaluate(() => {
    const transfer = new DataTransfer();
    transfer.items.add(new File([new Uint8Array(8 * 1024 * 1024 + 1)], '超限.pdf'));
    document.querySelector('#composerDropZone').dispatchEvent(new DragEvent('drop',{bubbles:true,cancelable:true,dataTransfer:transfer}));
  });
  await loc('#attachTray .attachment-error').filter({ hasText:'解析上限' }).waitFor();
  assert.equal(requests.length, 0);
  await loc('#attachTray .attachment-error [data-remove]').click();
  await loc('#btnSend').click();
  await loc('.msg-assistant').filter({ hasText:'本机模型模拟' }).waitFor();
  await loc('#btnSend').waitFor();
  assert.equal(requests.length, 1);
  await loc('.session-title').filter({ hasText:'综合三类文档' }).click();
  await loc('.msg-user-attachment-details').waitFor();
  await loc('.msg-user-attachment-details summary').click();
  assert((await loc('.msg-user-attachment-details pre').textContent()).includes('PDF_DROP_MARKER'));
  console.log('PASS Word/PPT/PDF drag, preview, cancel, corrupt/oversize rejection, explicit general chat send, history without write tools');

  // A queued attachment is bound to its own prompt, not a later composer draft.
  await loc('#promptInput').fill('等待队列测试');
  await loc('#btnSend').click();
  for (let i = 0; i < 100 && !releaseWait; i++) await delay(50);
  assert(releaseWait, 'delayed model fixture was not reached');
  await dragFiles(['说明.docx']);
  await waitReady(1);
  await loc('#promptInput').fill('队列中的 Word');
  await loc('#btnQueue').click();
  await loc('#queueTray .queue-item').waitFor();
  await loc('#attachTray').waitFor({ state:'hidden' });
  await dragFiles(['乙.xlsx']);
  await waitReady(1);
  await loc('#promptInput').fill('尚未发送的文字');
  releaseWait();
  await loc('.msg-assistant').filter({ hasText:'队列 Word 已接收' }).waitFor();
  await loc('#btnSend').waitFor();
  assert.equal(requests.length, 3);
  assert((await loc('#attachTray').innerText()).includes('乙.xlsx'));
  assert.equal(await loc('#promptInput').inputValue(), '尚未发送的文字');
  console.log('PASS attachment queue snapshot and unsent next draft isolation');

  // Changing chat/project clears the older files but preserves manually typed text.
  await loc('#btnNewChat').click();
  assert.equal(await loc('#attachTray').isVisible(), false);
  assert.equal(await loc('#promptInput').inputValue(), '尚未发送的文字');
  await dragFiles(['乙.xlsx']);
  await waitReady(1);
  await loc('.project-main').filter({ hasText:'文档验收项目' }).click();
  await page.waitForFunction(() => !document.querySelector('#btnProjectTools').classList.contains('hidden'));
  await loc('#attachTray').waitFor({ state:'hidden' });
  assert.equal(await loc('#promptInput').inputValue(), '尚未发送的文字');
  await dragFiles(['甲.xlsx','乙.xlsx']);
  await waitReady(2);
  await preview('甲.xlsx','甲店');
  await preview('乙.xlsx','乙店');
  assert.equal(requests.length, 3);
  await loc('#promptInput').fill('合并两份 Excel，生成汇总文件');
  await loc('#btnSend').click();
  const approval = loc('.approval-card:not(.resolved) [data-decision="allow_once"]').first();
  await approval.waitFor();
  assert(!fs.existsSync(artifact), 'output existed before approval');
  await approval.click();
  await loc('.msg-assistant').filter({ hasText:'已根据两份 Excel 创建汇总' }).waitFor();
  await loc('#btnSend').waitFor();
  assert(fs.existsSync(artifact));
  execFileSync('python', ['-I','-B','-X','utf8','-c', `
import sys
from openpyxl import load_workbook
book = load_workbook(sys.argv[1])
assert list(book['汇总'].values) == [('门店','金额'), ('甲店',18), ('乙店',32), ('合计',50)]
book.close()
`, artifact]);
  for (const [name, original] of Object.entries(originals)) assert.equal(hash(fixturePath(name)), original);
  assert(!fs.existsSync(path.join(root, '.lizi','uploads')));
  assert(!fs.existsSync(path.join(project, '.lizi','uploads')));
  assert.deepEqual(issues, []);
  console.log('PASS attachment isolation, project Excel cross-file tool write with approval, independent readback 18+32=50, source hashes and no Office copies');
}

run().catch(async error => {
  console.error(error, issues);
  if (page && !page.isClosed()) {
    console.error((await page.locator('body').innerText()).slice(-1800));
    if (shots) await page.screenshot({ path: path.join(shots,'drop-failed.png') }).catch(() => {});
  }
  process.exitCode = 1;
}).finally(async () => {
  if (releaseWait) releaseWait();
  if (browser) await browser.close();
  if (app && app.exitCode === null) { const exit = once(app,'exit'); app.kill(); await exit; }
  if (model) { model.closeAllConnections(); model.close(); }
  if (path.dirname(root) === os.tmpdir() && path.basename(root).startsWith('lizi-drop-')) fs.rmSync(root,{recursive:true,force:true,maxRetries:5});
});
