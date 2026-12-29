const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { test } = require('node:test');
const vm = require('node:vm');

class Element {
  constructor(tagName) {
    this.tagName = tagName;
    this.children = [];
    this.textContent = '';
    this.html = '';
    this.value = '';
    this.dataset = {};
    this.attributes = new Map();
    this.selectors = new Map();
    this.listeners = new Map();
    this.classes = new Set();
    this.classList = {
      add: (...items) => items.forEach((name) => this.classes.add(name)),
      remove: (...items) => items.forEach((name) => this.classes.delete(name)),
      contains: (name) => this.classes.has(name),
      toggle: (name, active = !this.classes.has(name)) => {
        if (active) this.classes.add(name);
        else this.classes.delete(name);
        return active;
      },
    };
    this.style = {};
  }

  get innerHTML() { return this.html; }
  set innerHTML(value) { this.html = value; this.children = []; this.selectors.clear(); }
  setAttribute(name, value) { this.attributes.set(name, value); }
  appendChild(child) { this.children.push(child); }
  append(...children) { this.children.push(...children); }
  replaceChildren(...children) { this.children = children; }
  contains(node) {
    return this === node || [...this.children, ...this.selectors.values()].some((child) => child.contains(node));
  }
  querySelector(selector) {
    if (!this.selectors.has(selector)) {
      const child = new Element('div');
      for (const [, names] of this.html.matchAll(/class="([^"]*)"/g)) {
        const classes = names.split(/\s+/);
        if (classes.includes(selector.slice(1))) {
          child.classList.add(...classes);
          break;
        }
      }
      this.selectors.set(selector, child);
    }
    return this.selectors.get(selector);
  }
  querySelectorAll(selector) {
    if (selector !== '[data-decision]') return [];
    return [...this.html.matchAll(/data-decision="([^"]+)"/g)].map(([, decision]) => {
      const button = this.querySelector(`[data-decision="${decision}"]`);
      button.dataset.decision = decision;
      return button;
    });
  }
  remove() {}
  focus() { this.focused = true; }
  addEventListener(type, handler) { this.listeners.set(type, handler); }
}

const sourceDir = path.join(__dirname, '../src/routes');
const html = fs.readFileSync(path.join(__dirname, '../assets/index.html'), 'utf8');
const serverSource = fs.readFileSync(path.join(sourceDir, 'mod.rs'), 'utf8');
const bundle = serverSource.match(/const APP_JS: &str = concat!\(([\s\S]*?)\r?\n\);/);
assert.ok(bundle, 'Expected compile-time APP_JS bundle');
const script = [...bundle[1].matchAll(/include_str!\("([^"]+)"\)|("(?:[^"\\]|\\.)*")/g)]
  .map(([, file, literal]) => file ? fs.readFileSync(path.resolve(sourceDir, file), 'utf8') : JSON.parse(literal))
  .join('');
const bootStart = script.lastIndexOf('  // Boot');
assert.notEqual(bootStart, -1);

function loadApp(responses = {}) {
  const elements = new Map();
  const storage = new Map();
  const tabStorage = new Map();
  const requests = [];
  const getElementById = (id) => {
    if (!elements.has(id)) elements.set(id, new Element('div'));
    return elements.get(id);
  };
  const fetch = async (url, options) => {
    assert.ok(Object.hasOwn(responses, url), `Unexpected fetch: ${url}`);
    requests.push({ url, options });
    if (typeof responses[url] === 'function') return responses[url](options);
    return { ok: true, json: async () => responses[url] };
  };
  // Evaluate the production functions without booting the UI or connecting to a server.
  const expose = `
    config = { active_profile_id: 'test', profiles: [{ id: 'test', model: 'test', provider: 'mock' }] };
    return {
      formatUsage, timeline, session, sessions, conversation, cleanPathDisplay, profileReady,
      shouldShowModelOnboarding, syncWelcomeOnboarding, activeProfile,
      resolveModelEffortSpec, clampEffortForSpec, syncEffortControl, visibleModelsForProfile,
      renderModelPopover, renderMarkdown: rendering.renderMarkdown,
      setConfig: (value) => { config = value; },
      setDetail: (value) => { config.output_detail = value; },
    };
  })();`;
  const context = {
    document: { createElement: (tag) => new Element(tag), getElementById, querySelector: () => null, querySelectorAll: () => [], addEventListener() {}, removeEventListener() {}, visibilityState: 'visible', hasFocus: () => true },
    fetch,
    TextDecoder,
    URL,
    AbortController,
    AbortSignal,
    localStorage: { getItem: (key) => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value), removeItem: (key) => storage.delete(key) },
    sessionStorage: { getItem: (key) => tabStorage.get(key) ?? null, setItem: (key, value) => tabStorage.set(key, value), removeItem: (key) => tabStorage.delete(key) },
    addEventListener() {},
    removeEventListener() {},
    clearTimeout() {},
    setTimeout() {},
  };
  context.window = context;
  const app = vm.runInNewContext(script.slice(0, bootStart) + expose, context);
  assert.equal('config' in context, false);
  return { app, getElementById, requests, storage };
}

const usage = {
  raw_input_tokens: 1000,
  input_tokens: 400,
  cache_read_tokens: 600,
  cache_write_tokens: 0,
  output_tokens: 50,
  estimated_cost_usd: 0.001,
  estimated: false,
  price_table_version: 'test-price-table',
};

test('approval shows the complete guarded file preview without interpreting file text as HTML', () => {
  const { app } = loadApp();
  const hostile = '<img src=x onerror=alert(1)>';
  const before = `\r\n${hostile}\r\nunchanged\n`;
  const after = before.replace('unchanged', 'new') + 'z'.repeat(20000) + '\r\nTAIL';
  const call = { name: 'apply_patch', arguments: { path: `file${hostile}.txt`, merge_source: hostile } };
  const preview = {
    path: call.arguments.path, resolved_path: `C:\\workspace\\file${hostile}.txt`,
    before, after, before_bom: true, after_bom: true,
    before_bytes: 100, after_bytes: 20100, changed: true,
    diff: `--- old\n+++ new\n-${hostile}\n+${after}`, merge_source: hostile,
  };
  const card = app.timeline.createApprovalCard('patch', call, true, preview);
  assert.match(card.innerHTML, /展开修改前后完整文件内容/);
  assert.match(card.innerHTML, /UTF-8 BOM · 2 CRLF \/ 1 LF/);
  assert.match(card.innerHTML, /隔离子代理 &lt;img/);
  assert.match(card.innerHTML, /实际位置/);
  assert.doesNotMatch(card.innerHTML, /<img/);
  assert.match(card.innerHTML, /class="diff-del"/);
  assert.equal(card.querySelector('.approval-before').textContent, before);
  assert.equal(card.querySelector('.approval-after').textContent, after);
  assert.match(card.innerHTML, /data-decision="allow_once"/);
  assert.match(card.innerHTML, /data-decision="deny"/);
  assert.doesNotMatch(card.innerHTML, /data-decision="allow_session"/);

  const history = app.timeline.createApprovalCard('patch', call, false, preview);
  assert.equal(history.querySelector('.approval-after').textContent, after);
  assert.doesNotMatch(history.innerHTML, /data-decision/);

  const browser = app.timeline.createApprovalCard('browser', { name: 'browser_run', arguments: {} });
  assert.doesNotMatch(browser.innerHTML, /data-decision="allow_session"/);
});

test('approval distinguishes failed previews, empty new files and unchanged content', () => {
  const { app } = loadApp();
  const call = { name: 'apply_patch', arguments: { path: 'sample.txt' } };
  const create = app.timeline.createApprovalCard('new', call, true, {
    path: 'sample.txt', before: null, after: '', before_bytes: null, after_bytes: 0, changed: true, diff: '',
  });
  assert.match(create.innerHTML, /新建文件/);
  assert.equal(create.querySelector('.approval-before').textContent, '（文件不存在）');
  assert.equal(create.querySelector('.approval-after').textContent, '（空文件）');
  const same = app.timeline.createApprovalCard('same', call, true, {
    path: 'sample.txt', before: 'same', after: 'same', changed: false, diff: '',
  });
  assert.match(same.innerHTML, /修改前后文件字节一致/);
  assert.match(same.innerHTML, /data-decision="allow_session"/);
  const error = app.timeline.createApprovalCard('bad', call, true, { error: '2 matches <script>oops</script>' });
  assert.match(error.innerHTML, /无法生成修改预览/);
  assert.match(error.innerHTML, /2 matches &lt;script&gt;/);
  assert.doesNotMatch(error.innerHTML, /<script>/);
  assert.match(error.innerHTML, /data-decision="deny"/);
});

test('restores only server-confirmed pending approvals as interactive cards', () => {
  const { app, getElementById } = loadApp();
  const request = request_id => ({ kind: { type: 'tool_approval_requested', request_id, call: { name: 'apply_patch', arguments: {} } } });
  app.session.id='live';
  app.session.events=[
    { kind: { type: 'user_message', content: '调整文件' } },
    request('resolved'),
    { kind: { type: 'tool_approval_resolved', request_id: 'resolved', decision: 'deny' } },
    request('expired'),
    request('pending'),
  ];
  const readCards=()=>getElementById('timeline').querySelector('.timeline-inner').children.filter(card=>card.className==='approval-card');
  app.timeline.renderTimeline(true,['pending']);
  const [resolved,expired,pending]=readCards();
  assert.equal(resolved.querySelector('.approval-status').textContent,'已拒绝');
  assert.doesNotMatch(resolved.innerHTML,/data-decision=/);
  assert.doesNotMatch(expired.innerHTML,/data-decision=/);
  assert.match(expired.innerHTML,/审批已结束或失效/);
  assert.match(pending.innerHTML,/data-decision="allow_once"/);
  app.timeline.renderTimeline(false,['pending']);
  assert(readCards().every(card=>!card.innerHTML.includes('data-decision=')));
});

test('reconciles a dropped approval response without repeating the approval POST', async () => {
  const {app,requests}=loadApp({
    '/api/sessions/live/approve':()=>{throw new Error('connection lost');},
    '/api/sessions/live/events?project_id=':{session_id:'live',running:false,pending_approval_ids:[],events:[
      {kind:{type:'tool_approval_resolved',request_id:'pending',decision:'allow_once'}},
    ]},
  });
  app.session.id='live';
  const card=app.timeline.createApprovalCard('pending',{name:'apply_patch',arguments:{}},true);
  app.timeline.ensureInner().appendChild(card);
  await card.querySelector('[data-decision="allow_once"]').listeners.get('click')();
  assert.deepEqual(requests.map(request=>request.url),['/api/sessions/live/approve','/api/sessions/live/events?project_id=']);
  assert.equal(card.querySelector('.approval-status').textContent,'已允许本次');
});

test('formats independently counted input tokens and both provider cache semantics', () => {
  const { app } = loadApp();
  assert.match(app.formatUsage(usage), /输入 1,000.*缓存命中 60%/);
  assert.match(app.formatUsage({ ...usage, raw_input_tokens: 300, input_tokens: 300, cache_write_tokens: 100 }),
    /输入 1,000.*缓存命中 60%/);
  assert.match(app.formatUsage({ ...usage, raw_input_tokens: 0, input_tokens: 0 }),
    /输入 600.*缓存命中 100%/);
});

test('distinguishes estimated, legacy, mock and missing charges', () => {
  const { app } = loadApp();
  assert.match(app.formatUsage({ ...usage, estimated: true }), /费用估算.*模型价格或用量未确认/);
  assert.match(app.formatUsage({ ...usage, price_table_version: 'legacy' }), /历史费用估算/);
  const oldUsage = app.formatUsage({ ...usage, raw_input_tokens: undefined, price_table_version: null });
  assert.match(oldUsage, /历史输入口径未分项.*历史费用估算/);
  assert.doesNotMatch(oldUsage, /缓存命中/);
  assert.match(app.formatUsage({ ...usage, price_table_version: 'mock' }), /模拟费用/);
  assert.match(app.formatUsage({ ...usage, estimated_cost_usd: null }), /费用未知/);
  assert.equal(app.formatUsage({}), '未获取用量');
});

test('uses the same cache math for the footer, trace terminal and SSE completion', () => {
  const { app } = loadApp();
  const footer = app.timeline.buildReplyFooter('回复', usage, 1000);
  assert.match(footer.innerHTML, /data-act="copy"/);
  assert.match(footer.innerHTML, /data-act="fork"/);
  assert.match(footer.children[0].textContent, /50\.0 tok\/s.*缓存命中 60%/);

  const timeline = new Element('div');
  const card = app.timeline.renderTurnStatus(timeline, null, { status: 'verified', total_usage: usage });
  const fromTrace = card.children[1].textContent;
  assert.match(fromTrace, /会话累计.*缓存命中 60%/);
  app.timeline.renderTurnStatus(timeline, card, { status: 'verified', usage });
  assert.equal(card.children[1].textContent, fromTrace);
  assert.equal(timeline.children.length, 1);
});

test('reopens an archived chat with attachment names, usage and resolved approval', async () => {
  const maliciousName = '<img src=x onerror=alert(1)>.png';
  const events = [
    { kind: { type: 'user_message', content: '识别图片', attachments: [
      { name: maliciousName, path: '../private.png', mime_type: 'image/png' },
    ] } },
    { kind: { type: 'tool_approval_requested', request_id: 'request',
      call: { name: 'apply_patch', arguments: {} } } },
    { kind: { type: 'tool_approval_resolved', request_id: 'request', decision: 'deny' } },
    { kind: { type: 'llm_response', content: '识别结果', usage, latency_ms: 1000 } },
    { kind: { type: 'turn_completed', status: 'unverified', total_usage: usage } },
    { kind: { type: 'user_message', content: '旧消息' } },
    { kind: { type: 'turn_completed', status: 'unverified' } },
  ];
  const { app, getElementById, requests } = loadApp({
    '/api/sessions?archived=true&project_id=': { sessions: [{ session_id: 'old chat', title: '相册对话', archived: true }] },
    '/api/sessions/old%20chat/events?project_id=': { session_id: 'old chat', running: false, events },
  });
  app.session.showArchived = true;
  await app.sessions.loadSessions();
  const [heading, row] = getElementById('sessionList').children;
  assert.equal(heading.textContent, '已归档');
  assert.match(row.innerHTML, /相册对话/);
  await row.querySelector('.session-title').listeners.get('click')();
  assert.equal(requests[1].url, '/api/sessions/old%20chat/events?project_id=');
  assert.equal(getElementById('chatTitle').textContent, '相册对话');
  const [bubble, approval, reply, terminal, legacy] = getElementById('timeline').querySelector('.timeline-inner').children;
  const [list, text] = bubble.children;
  assert.equal(list.tagName, 'ul');
  assert.equal(list.attributes.get('aria-label'), '历史附件');
  assert.equal(text.textContent, '识别图片');
  assert.equal(list.children[0].textContent, maliciousName);
  assert.equal(list.children[0].tagName, 'li');
  assert.equal(list.children[0].innerHTML, '');
  assert.doesNotMatch(JSON.stringify(bubble), /private\.png/);

  assert.equal(approval.querySelector('.approval-status').textContent, '已拒绝');
  assert.doesNotMatch(approval.innerHTML, /data-decision/);
  assert.match(reply.children[1].children[0].textContent, /50\.0 tok\/s.*缓存命中 60%/);
  assert.match(terminal.children[1].textContent, /会话累计.*输入 1,000.*缓存命中 60%/);
  assert.equal(legacy.children.length, 1);
  assert.equal(legacy.children[0].textContent, '旧消息');
});

test('parses the complete /app.js bundle with the application boot code', () => {
  assert.doesNotThrow(() => new vm.Script(script));
});

test('describes approval scope and the second verification failure accurately', () => {
  const { app } = loadApp();
  const card = app.timeline.createApprovalCard('request', { name: 'apply_patch', arguments: {} });
  assert.match(card.innerHTML, /data-decision="allow_session">本轮放行/);
  app.timeline.updateApprovalCard(card, 'allow_session');
  assert.equal(card.querySelector('.approval-status').textContent, '本轮已放行');

  const verifier = app.timeline.createVerifierCard('verify', 2);
  app.timeline.updateVerifierCard(verifier, false, '失败输出', 2);
  assert.equal(verifier.querySelector('.verifier-title').textContent, '验证失败');
  assert.equal(verifier.querySelector('.verifier-right').textContent, '第 2 次');
  assert.equal(verifier.querySelector('.verifier-body').textContent, '失败输出');
});

const readCall = { id: 'read', name: 'read_file', arguments: { path: String.raw`\\?\C:\栗子\file.txt` } };
const verifyEvents = [
  { type: 'tool_call_started', call: readCall },
  { type: 'tool_call_completed', result: { call_id: 'read', tool_name: 'read_file', ok: false, duration_ms: 12, content: '找不到文件\n更多详情' } },
  { type: 'tool_approval_requested', request_id: 'request', call: { name: 'exec_cmd', arguments: { command: 'verify' } } },
  { type: 'verifier_started', command: 'verify', attempt: 1 },
  { type: 'verifier_completed', command: 'verify', attempt: 1, passed: false, output: '断言失败 <test>' },
  { type: 'llm_response', content: '结果' },
  { type: 'turn_completed', status: 'verification_failed' },
];

function assertConciseFailure(inner) {
  const groups = inner.children.filter((el) => el.className === 'process-group');
  assert.equal(groups.length, 1);
  const [group] = groups;
  assert.equal(group.classList.contains('failed'), true);
  assert.equal(group.querySelector('.t-dot').className, 't-dot err');
  assert.equal(group.querySelector('.process-summary').textContent, '已执行 2 个步骤');
  assert.match(group.querySelector('.process-failure').textContent, /2 项失败 · 第 1 次自动验证失败 · 断言失败 <test>/);
  const body = group.querySelector('.process-body');
  assert.equal(body.classList.contains('hidden'), true);
  assert.deepEqual(body.children.map((step) => step.className), ['tool-card', 'verifier-card']);
  assert.equal(inner.children.filter((el) => el.className === 'approval-card').length, 1);
}

test('concise history groups steps and leaves failed summaries and approvals visible', () => {
  const { app, getElementById } = loadApp();
  app.setDetail('concise');
  app.session.events = verifyEvents.map((kind) => ({ kind }));
  app.timeline.renderTimeline();
  const inner = getElementById('timeline').querySelector('.timeline-inner');
  assertConciseFailure(inner);
  const group = inner.children.find((el) => el.className === 'process-group');
  const head = group.querySelector('.process-head');
  head.listeners.get('keydown')({ key: 'Enter', preventDefault() {} });
  assert.equal(head.attributes.get('aria-expanded'), 'true');
  assert.equal(group.querySelector('.process-body').classList.contains('hidden'), false);
  head.listeners.get('click')();
  assert.equal(head.attributes.get('aria-expanded'), 'false');
});

test('concise history keeps a late failure on the group where its tool started', () => {
  const { app, getElementById } = loadApp();
  app.setDetail('concise');
  app.session.events = [
    { kind: verifyEvents[0] },
    { kind: { type: 'llm_response', content: '进度' } },
    { kind: verifyEvents[3] },
    { kind: verifyEvents[1] },
    { kind: { type: 'turn_completed', status: 'unverified' } },
  ];
  app.timeline.renderTimeline();
  const groups = getElementById('timeline').querySelector('.timeline-inner').children
    .filter((el) => el.className === 'process-group');
  assert.equal(groups.length, 2);
  assert.equal(groups[0].classList.contains('failed'), true);
  assert.equal(groups[0].querySelector('.process-failure').textContent, '查看文件失败 · 找不到文件');
  assert.equal(groups[1].classList.contains('failed'), false);
});

test('concise live SSE submits an approval, reports failed steps and shows cumulative usage', async () => {
  const event = (type, data) => `event: ${type}\ndata: ${JSON.stringify(data)}\n\n`;
  const initial = Buffer.from([
    event('meta', { session_id: 'live' }),
    ...verifyEvents.slice(0, 3).map((kind) => event('trace', { kind })),
  ].join(''));
  const remainder = Buffer.from([
    event('trace', { kind: { type: 'tool_approval_resolved', request_id: 'request', decision: 'allow_once' } }),
    ...verifyEvents.slice(3).map((kind) => event('trace', { kind })),
    event('done', { status: 'verification_failed', usage }),
  ].join(''));
  let release;
  const released = new Promise((resolve) => { release = resolve; });
  let cursor = 0;
  const { app, getElementById, requests } = loadApp({
    '/api/chat/stream': () => ({ ok: true, body: { getReader: () => ({
      read: async () => {
        cursor += 1;
        if (cursor === 1) return { value: initial, done: false };
        if (cursor === 2) { await released; return { value: remainder, done: false }; }
        return { done: true };
      },
      cancel: async () => {},
    }) } }),
    '/api/sessions/live/approve': { ok: true, resolved: true },
    '/api/sessions?archived=false&project_id=': { sessions: [] },
    '/api/git/diff': { files: [] },
  });
  app.setDetail('concise');
  getElementById('promptInput').value = '请验证项目';
  app.conversation.handlePrimarySubmit();
  await new Promise((resolve) => setImmediate(resolve));
  const inner = getElementById('timeline').querySelector('.timeline-inner');
  const approval = inner.children.find((el) => el.className === 'approval-card');
  assert.ok(approval);
  await approval.querySelector('[data-decision="allow_once"]').listeners.get('click')();
  assert.deepEqual(JSON.parse(requests[1].options.body), { decision: 'allow_once', request_id: 'request', project_id: '' });
  release();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(app.conversation.isStreaming(), false);
  assertConciseFailure(inner);
  assert.equal(approval.querySelector('.approval-status').textContent, '已允许本次');
  const terminal = inner.children.filter((el) => el.className === 'turn-status turn-status-error');
  assert.equal(terminal.length, 1);
  assert.equal(terminal[0].children[1].textContent, `会话累计 · ${app.formatUsage(usage)}`);
});

test('changing detail during live SSE keeps the current render until the terminal trace', async () => {
  const first = Buffer.from(`event: meta\ndata: {"session_id":"live"}\n\nevent: trace\ndata: ${JSON.stringify({ kind: verifyEvents[0] })}\n\n`);
  const rest = Buffer.from(verifyEvents.slice(1).map((kind) => `event: trace\ndata: ${JSON.stringify({ kind })}\n\n`).join(''));
  let cursor = 0;
  let previousInner;
  const { app, getElementById } = loadApp({
    '/api/chat/stream': () => ({ ok: true, body: { getReader: () => ({
      read: async () => {
        cursor += 1;
        if (cursor === 1) return { value: first, done: false };
        if (cursor === 2) {
          previousInner = getElementById('timeline').querySelector('.timeline-inner');
          app.setDetail('detailed');
          return { value: rest, done: false };
        }
        return { done: true };
      },
      cancel: async () => {},
    }) } }),
    '/api/sessions?archived=false&project_id=': { sessions: [] },
  });
  app.setDetail('concise');
  getElementById('promptInput').value = '请验证项目';
  app.conversation.handlePrimarySubmit();
  await new Promise((resolve) => setImmediate(resolve));
  const latest = getElementById('timeline').querySelector('.timeline-inner');
  assert.notEqual(latest, previousInner);
  assertConciseFailure(previousInner);
  assert.ok(latest.children.some((el) => el.className === 'tool-card' && /read_file/.test(el.innerHTML)));
  assert.ok(latest.children.some((el) => el.className === 'turn-status turn-status-error'));
});

test('balanced and detailed keep separate cards and expand tool details as configured', () => {
  const { app, getElementById } = loadApp();
  app.session.events = [
    { kind: { type: 'tool_call_started', call: readCall } },
    { kind: { type: 'tool_call_completed', result: { call_id: 'read', tool_name: 'read_file', ok: true, content: '内容' } } },
    { kind: { type: 'turn_completed', status: 'unverified' } },
  ];
  const tl = getElementById('timeline');
  app.setDetail('balanced');
  app.timeline.renderTimeline();
  let [card] = tl.querySelector('.timeline-inner').children;
  assert.equal(card.className, 'tool-card');
  assert.match(card.innerHTML, /查看文件/);
  assert.equal(card.querySelector('.tool-body').classList.contains('hidden'), true);

  app.setDetail('detailed');
  app.timeline.renderTimeline();
  [card] = tl.querySelector('.timeline-inner').children;
  assert.equal(card.className, 'tool-card');
  assert.match(card.innerHTML, /read_file/);
  assert.match(card.innerHTML, /&quot;path&quot;/);
  assert.equal(card.querySelector('.tool-body').classList.contains('hidden'), false);
});

test('formats command and path summaries and preserves Windows UNC paths', () => {
  const { app } = loadApp();
  const { friendlyToolLabel, friendlyToolSummary } = app.timeline;
  assert.equal(friendlyToolLabel('web_search'), '联网搜索');
  assert.equal(friendlyToolLabel('mcp__server__search__issues'), '扩展工具 · search__issues');
  assert.equal(friendlyToolLabel('toString'), 'toString');
  assert.equal(friendlyToolSummary({ arguments: { command: 'cargo\n\t test' } }), 'cargo test');
  assert.equal(friendlyToolSummary({ arguments: { command: 'x'.repeat(90) } }), 'x'.repeat(72) + '…');
  assert.equal(app.cleanPathDisplay(readCall.arguments.path), String.raw`C:\栗子\file.txt`);
  assert.equal(friendlyToolSummary(readCall), String.raw`C:\栗子\file.txt`);
  assert.equal(app.cleanPathDisplay(String.raw`\\?\UNC\server\share`), String.raw`\\server\share`);
});

test('Ollama needs a model and first-run guidance honors dismissal and existing profiles', () => {
  const { app } = loadApp();
  const ollama = { provider: 'openai', api_base: 'http://localhost:11434/v1', api_key: '', model: '  ' };
  const ready = { ...ollama, model: 'local-model' };
  assert.equal(app.profileReady(ollama), false);
  assert.equal(app.profileReady(ready), true);
  assert.equal(app.shouldShowModelOnboarding({ provider: 'mock' }), true);
  assert.equal(app.shouldShowModelOnboarding(ollama), true);
  assert.equal(app.shouldShowModelOnboarding(ready), false);
  assert.equal(app.shouldShowModelOnboarding(ollama, true), false);
  assert.equal(app.profileReady({ ...ready, api_base: 'http://localhost.example/v1' }), false);
  assert.equal(app.shouldShowModelOnboarding({ provider: 'openai', model: 'remote', api_key: '••••' }), false);
});

const offlineProfile = { id: 'mock', provider: 'mock', model: 'demo-mock' };
const defaultSetup = { active_profile_id: 'mock', profiles: [offlineProfile] };

function mountOnboarding(app, getElementById, config = defaultSetup) {
  const card = new Element('section');
  const template = html.match(/<template id="modelOnboardingTemplate">([\s\S]*?)<\/template>/);
  assert.ok(template);
  card.innerHTML = template[1];
  card.className = 'model-onboarding';

  const welcome = new Element('div');
  welcome.querySelector = (selector) => welcome.children.find((el) => el.className === selector.slice(1));
  function attach(node) {
    node.isConnected = true;
    node.remove = () => {
      welcome.children = welcome.children.filter((item) => item !== node);
      node.isConnected = false;
    };
    welcome.children.push(node);
  }
  welcome.appendChild = attach;
  welcome.insertBefore = attach;
  getElementById('timeline').querySelector = (selector) => selector === '.welcome' ? welcome : null;
  getElementById('modelOnboardingTemplate').content = { firstElementChild: { cloneNode: () => card } };
  app.setConfig(config);
  app.syncWelcomeOnboarding();
  return {
    card, welcome,
    provider: card.querySelector('#onboardingProvider'),
    key: card.querySelector('#onboardingKey'),
    model: card.querySelector('#onboardingModel'),
    status: card.querySelector('#onboardingStatus'),
    submit: () => card.querySelector('form').listeners.get('submit')({ preventDefault() {} }),
    offline: () => card.querySelector('.model-onboarding-offline').listeners.get('click')(),
  };
}

test('discovers and tests a selected provider before saving and enabling it in one submit', async () => {
  const { app, getElementById, storage, requests } = loadApp({
    '/api/config/models': { ok: true, models: ['text-embedding', 'deepseek-v4-pro', 'deepseek-flash', 'deepseek-flash'] },
    '/api/config/test': { ok: true },
    '/api/config': ({ body }) => {
      const config = JSON.parse(body);
      for (const profile of config.profiles) {
        if (profile.api_key) profile.api_key = '••••';
      }
      return { ok: true, json: async () => ({ ok: true, config }) };
    },
  });
  const { card, key, provider, submit, welcome } = mountOnboarding(app, getElementById);
  assert.match(card.innerHTML, /type="password" id="onboardingKey"/);
  assert.match(card.innerHTML, /测试并开始/);
  assert.ok(welcome.querySelector('.model-onboarding'));
  assert.equal(provider.value, 'deepseek');
  await submit();
  assert.equal(requests.length, 0);
  assert.equal(key.focused, true);

  key.value = 'fixture-key';
  await submit();
  assert.deepEqual(requests.map(({ url }) => url), ['/api/config/models', '/api/config/test', '/api/config']);
  assert.deepEqual(JSON.parse(requests[0].options.body), {
    profile_id: 'deepseek', provider: 'openai', api_base: 'https://api.deepseek.com/v1', api_key: 'fixture-key',
  });
  const { profile } = JSON.parse(requests[1].options.body);
  assert.equal(profile.model, 'deepseek-flash');
  assert.deepEqual(profile.available_models, ['deepseek-v4-pro', 'deepseek-flash']);
  assert.deepEqual(JSON.parse(requests[2].options.body), {
    active_profile_id: 'deepseek', profiles: [offlineProfile, profile],
  });
  assert.equal(app.activeProfile().api_key, '••••');
  assert.equal(key.value, '');
  assert.equal(storage.size, 0);
  assert.equal(welcome.querySelector('.model-onboarding'), undefined);
  assert.equal(getElementById('promptInput').focused, true);
});

test('leaves the active profile intact after a model test failure and lets the user retry another model', async () => {
  let attempts = 0;
  const { app, getElementById, requests } = loadApp({
    '/api/config/models': { ok: true, models: ['qwen-plus', 'qwen-turbo'] },
    '/api/config/test': () => {
      attempts += 1;
      return { ok: attempts > 1, json: async () => ({ ok: attempts > 1 }) };
    },
    '/api/config': (options) => ({ ok: true, json: async () => ({ config: JSON.parse(options.body) }) }),
  });
  const { card, key, provider, model, status, submit } = mountOnboarding(app, getElementById);
  provider.value = 'dashscope';
  provider.listeners.get('change')();
  key.value = 'fixture-key';
  await submit();
  assert.equal(app.activeProfile().id, 'mock');
  assert.equal(card.querySelector('[data-field="model"]').classList.contains('hidden'), false);
  assert.equal(status.classList.contains('is-error'), true);
  assert.match(status.textContent, /模型未能响应/);
  assert.equal(requests.length, 2);

  model.value = 'qwen-turbo';
  await submit();
  assert.deepEqual(requests.map(({ url }) => url), [
    '/api/config/models', '/api/config/test', '/api/config/test', '/api/config',
  ]);
  assert.equal(app.activeProfile().model, 'qwen-turbo');
});

test('lets the user try offline from the welcome page and reopen the connection card', async () => {
  const { app, getElementById, requests, storage } = loadApp({
    '/api/config': (options) => ({ ok: true, json: async () => ({ config: JSON.parse(options.body) }) }),
  });
  const unconfigured = { id: 'openrouter', provider: 'openai', model: '', api_key: '' };
  const { provider, offline, welcome } = mountOnboarding(app, getElementById, {
    active_profile_id: 'openrouter', profiles: [unconfigured, offlineProfile],
  });
  assert.equal(provider.value, 'openrouter');
  await offline();
  assert.equal(requests.length, 1);
  assert.equal(JSON.parse(requests[0].options.body).active_profile_id, 'mock');
  assert.equal(app.activeProfile().id, 'mock');
  assert.equal(storage.get('lizi:model-onboarding:offline'), '1');
  assert.equal(welcome.querySelector('.model-onboarding'), undefined);
  const reopen = welcome.querySelector('.model-onboarding-reopen');
  assert.equal(reopen.textContent, '连接模型');
  reopen.listeners.get('click')();
  assert.ok(welcome.querySelector('.model-onboarding'));
  assert.equal(requests.length, 1);
});


test('concise keeps interleaved intermediate text in a single group and final answer outside', () => {
  const { app, getElementById } = loadApp();
  app.setDetail('concise');
  app.session.events = [
    {kind:{type:'user_message',content:'check'}},
    ...['a','b'].flatMap(id => {
      const call={...readCall,id};
      return [
        {kind:{type:'llm_response',content:'inspect '+id,tool_calls:[call]}},
        {kind:{type:'tool_call_started',call}},
        {kind:{type:'tool_call_completed',result:{call_id:id,tool_name:'read_file',ok:true,content:'ok'}}},
      ];
    }),
    {kind:{type:'llm_response',content:'final',tool_calls:[]}},
    {kind:{type:'turn_completed',status:'unverified'}},
  ];
  app.timeline.renderTimeline();
  const inner=app.timeline.ensureInner();
  const groups=inner.children.filter(e=>e.className==='process-group');
  assert.equal(groups.length,1);
  assert.equal(inner.children.filter(e=>e.className==='msg-assistant-wrap').length,1);
  assert.equal(groups[0].querySelector('.process-body').children.length,4);
});

test('toggles mainPane is-empty class between welcome and active conversation', () => {
  const { app, getElementById } = loadApp();
  const mainPane = getElementById('mainPane');
  app.session.events = [];
  app.timeline.renderTimeline();
  assert.equal(mainPane.classList.contains('is-empty'), true);

  app.session.events = [{ kind: { type: 'user_message', content: '你好' } }];
  app.timeline.renderTimeline();
  assert.equal(mainPane.classList.contains('is-empty'), false);

  app.session.events = [];
  app.timeline.renderTimeline();
  assert.equal(mainPane.classList.contains('is-empty'), true);

  app.timeline.ensureInner();
  assert.equal(mainPane.classList.contains('is-empty'), false);
});

test('adapts reasoning effort stops and clamps values per model capability', () => {
  const { app, getElementById } = loadApp();

  const dsFlash = app.resolveModelEffortSpec({
    provider: 'openai', api_base: 'https://api.deepseek.com/v1', model: 'deepseek-flash',
  });
  assert.deepEqual(Array.from(dsFlash.levels), ['off', 'low', 'high', 'max']);
  assert.equal(dsFlash.fixedOn, false);
  assert.equal(app.clampEffortForSpec('medium', dsFlash), 'high');

  const gpt54 = app.resolveModelEffortSpec({
    provider: 'openai', api_base: 'https://api.openai.com/v1', model: 'gpt-5.4',
  });
  assert.deepEqual(Array.from(gpt54.levels), ['off', 'low', 'medium', 'high', 'xhigh']);

  const opus46 = app.resolveModelEffortSpec({
    provider: 'anthropic', api_base: 'https://api.anthropic.com', model: 'claude-opus-4-6',
  });
  assert.deepEqual(Array.from(opus46.levels), ['off', 'low', 'medium', 'high', 'xhigh', 'max']);

  const o3 = app.resolveModelEffortSpec({
    provider: 'openai', api_base: 'https://api.openai.com/v1', model: 'o3',
  });
  assert.deepEqual(Array.from(o3.levels), ['low', 'medium', 'high']);
  assert.equal(app.clampEffortForSpec('off', o3), 'low');

  const gpt4o = app.resolveModelEffortSpec({
    provider: 'openai', api_base: 'https://api.openai.com/v1', model: 'gpt-4o',
  });
  assert.deepEqual(Array.from(gpt4o.levels), []);
  assert.equal(gpt4o.fixedOn, false);

  const dsReasoner = app.resolveModelEffortSpec({
    provider: 'openai', api_base: 'https://api.deepseek.com/v1', model: 'deepseek-reasoner',
  });
  assert.deepEqual(Array.from(dsReasoner.levels), []);
  assert.equal(dsReasoner.fixedOn, true);

  app.setConfig({
    active_profile_id: 'ds',
    profiles: [{ id: 'ds', provider: 'openai', api_base: 'https://api.deepseek.com/v1', model: 'deepseek-flash', api_key: 'k' }],
  });
  assert.equal(app.syncEffortControl('medium'), 'high');
  assert.equal(getElementById('effortCapsule').classList.contains('hidden'), false);
  assert.equal(getElementById('popEffortValue').textContent, '高思考');
  assert.equal(getElementById('effortCapsule').dataset.tier, 'high');

  app.setConfig({
    active_profile_id: 'old',
    profiles: [{ id: 'old', provider: 'openai', api_base: 'https://api.openai.com/v1', model: 'gpt-4o', api_key: 'k' }],
  });
  assert.equal(app.syncEffortControl('high'), null);
  assert.equal(getElementById('effortCapsule').classList.contains('hidden'), true);
  assert.equal(getElementById('popEffortValue').textContent, '不支持');
});

test('streams reasoning and text deltas, wires copy buttons once, and skips git diff on pure chat turns', async () => {
  const event = (type, data) => `event: ${type}\ndata: ${JSON.stringify(data)}\n\n`;
  const stream = Buffer.from([
    event('meta', { session_id: 'qa' }),
    event('trace', { kind: { type: 'llm_reasoning_delta', delta: '先思考' } }),
    event('trace', { kind: { type: 'llm_reasoning_delta', delta: '一下' } }),
    event('trace', { kind: { type: 'llm_text_delta', delta: '你好，' } }),
    event('trace', { kind: { type: 'llm_text_delta', delta: '这是回复。' } }),
    event('trace', { kind: { type: 'llm_response', content: '你好，这是回复。', usage, latency_ms: 500 } }),
    event('trace', { kind: { type: 'turn_completed', status: 'unverified', total_usage: usage } }),
    event('done', { status: 'unverified', usage }),
  ].join(''));
  let sent = false;
  const { app, getElementById, requests } = loadApp({
    '/api/chat/stream': () => ({ ok: true, body: { getReader: () => ({
      read: async () => {
        if (sent) return { done: true };
        sent = true;
        return { value: stream, done: false };
      },
      cancel: async () => {},
    }) } }),
    '/api/sessions?archived=false&project_id=': { sessions: [] },
  });
  app.setDetail('balanced');
  const drawer = getElementById('gitDrawerBackdrop');
  drawer.classList.add('hidden');
  getElementById('promptInput').value = '打个招呼';
  app.conversation.handlePrimarySubmit();
  await new Promise((resolve) => setImmediate(resolve));
  const inner = getElementById('timeline').querySelector('.timeline-inner');
  assert.ok(inner.children.some((el) => el.className === 'msg-assistant-wrap'));
  assert.match(inner.children.find((el) => el.className === 'msg-assistant-wrap').children[1].innerHTML, /你好，这是回复。/);
  assert.equal(requests.some((req) => req.url === '/api/git/diff'), false);
});

test('clicking session row opens it, ignores ops clicks, and gives a safe retry on fetch error', async () => {
  let failSecond = false;
  const { app, getElementById, requests } = loadApp({
    '/api/sessions?archived=false&project_id=': {
      sessions: [
        { session_id: 's1', title: '会话一', archived: false },
        { session_id: 's2', title: '会话二', archived: false },
      ],
    },
    '/api/sessions/s1/events?project_id=': { session_id: 's1', running: false, events: [{ kind: { type: 'user_message', content: 'hi' } }] },
    '/api/sessions/s2/events?project_id=': () => {
      if (failSecond) return { ok: false, status: 503, json: async () => ({ error: '读取出错' }) };
      return { ok: true, json: async () => ({ session_id: 's2', running: false, events: [] }) };
    },
  });
  await app.sessions.loadSessions();
  const [, row1, row2] = getElementById('sessionList').children;

  // Click inside .session-ops should be ignored.
  await row1.listeners.get('click')({ target: { closest: (sel) => (sel.includes('.session-ops') ? {} : null) } });
  assert.equal(app.session.id, null);
  assert.equal(requests.length, 1);

  // Click on the row opens s1.
  await row1.listeners.get('click')({ target: { closest: () => null } });
  assert.equal(app.session.id, 's1');
  assert.equal(getElementById('chatTitle').textContent, '会话一');
  assert.equal(requests.length, 2);

  // Failing s2 fetch keeps the intended selection but removes stale s1 content.
  failSecond = true;
  await row2.listeners.get('click')({ target: { closest: () => null } });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(app.session.id, 's2');
  assert.equal(app.session.title, '会话二');
  assert.equal(app.session.loading, true);
  assert.equal(app.session.events.length, 0);
  assert.equal(getElementById('chatTitle').textContent, '会话二');
  const notice = getElementById('timeline').children[0].children[0];
  assert.equal(notice.dataset.state, 'offline');
  assert.match(notice.textContent, /读取出错/);
  const retry = notice.children.find(element => element.tagName === 'button');
  assert.equal(retry.textContent, '重新连接');
  failSecond = false;
  retry.listeners.get('click')();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(app.session.id, 's2');
  assert.equal(app.session.loading, false);
  assert.equal(requests.length,4);
});

test('buildReplyFooter includes SVG icons for copy, fork, and usage buttons', () => {
  const { app } = loadApp();
  const footer = app.timeline.buildReplyFooter('回复内容', usage, 1000);
  assert.match(footer.innerHTML, /data-act="copy"[\s\S]*?<svg[\s\S]*?复制/);
  assert.match(footer.innerHTML, /data-act="fork"[\s\S]*?<svg[\s\S]*?分叉/);
  assert.match(footer.innerHTML, /data-act="usage"[\s\S]*?<svg[\s\S]*?用量/);
  assert.match(footer.children[0].textContent, /50\.0 tok\/s/);
});

test('visibleModelsForProfile falls back to available_models and always keeps current model', () => {
  const { app } = loadApp();
  const profile = {
    id: 'openai',
    model: 'gpt-5.4',
    available_models: ['gpt-5.4', 'gpt-5-mini', 'gpt-4.1', 'o3'],
    visible_models: [],
  };
  assert.deepEqual(Array.from(app.visibleModelsForProfile(profile)), ['gpt-5.4', 'gpt-5-mini', 'gpt-4.1', 'o3']);

  const curated = { ...profile, visible_models: ['gpt-5-mini', 'o3', 'o3'] };
  assert.deepEqual(Array.from(app.visibleModelsForProfile(curated)), ['gpt-5.4', 'gpt-5-mini', 'o3']);
});

test('can switch to another session while a stream is running and reattach without losing progress', async () => {
  const sse = (type, data) => `event: ${type}\ndata: ${JSON.stringify(data)}\n\n`;
  const chunk1 = Buffer.from([
    sse('meta', { session_id: 'live_a' }),
    sse('trace', { kind: verifyEvents[0] }),
  ].join(''));
  const chunk2 = Buffer.from([
    sse('trace', { kind: verifyEvents[3] }),
    sse('trace', { kind: { type: 'turn_completed', status: 'unverified' } }),
    sse('done', { status: 'unverified', usage }),
  ].join(''));
  let releaseMid;
  const midReady = new Promise((resolve) => { releaseMid = resolve; });
  let releaseEnd;
  const endReady = new Promise((resolve) => { releaseEnd = resolve; });
  let cursor = 0;

  const { app, getElementById } = loadApp({
    '/api/chat/stream': () => ({
      ok: true,
      body: {
        getReader: () => ({
          read: async () => {
            cursor += 1;
            if (cursor === 1) return { value: chunk1, done: false };
            if (cursor === 2) { await midReady; return { value: chunk2, done: false }; }
            await endReady;
            return { done: true };
          },
          cancel: async () => {},
        }),
      },
    }),
    '/api/sessions/s2/events?project_id=': {
      session_id: 's2',
      events: [{ kind: { type: 'user_message', content: '会话二历史' } }],
      running: false,
      interruption: null,
    },
    '/api/sessions?archived=false&project_id=': { sessions: [] },
    '/api/git/diff': { files: [] },
  });

  app.setDetail('concise');
  getElementById('promptInput').value = '会话一任务';
  app.conversation.handlePrimarySubmit();
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(app.session.id, 'live_a');
  assert.equal(app.conversation.isStreaming(), true);
  assert.equal(app.conversation.isSessionStreaming('live_a'), true);
  assert.equal(app.conversation.hasAnyStreaming(), true);

  // Switch to session s2 while live_a is still streaming.
  await app.sessions.openSession('s2', '会话二');
  assert.equal(app.session.id, 's2');
  assert.equal(app.conversation.isStreaming(), false);
  assert.equal(app.conversation.isSessionStreaming('live_a'), true);
  assert.equal(app.session.events.length, 1);

  // Emit remaining trace events for live_a while s2 is open.
  releaseMid();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(app.session.id, 's2');
  assert.equal(app.session.events.length, 1);

  // Reattach live_a while its stream is still open (before EOF) and finish cleanly.
  await app.sessions.openSession('live_a', '会话一任务');
  assert.equal(app.session.id, 'live_a');
  assert.equal(app.conversation.isStreaming(), true);
  assert.ok(app.session.events.length >= 3);

  releaseEnd();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(app.conversation.isStreaming(), false);
  assert.equal(app.conversation.hasAnyStreaming(), false);
  const inner = getElementById('timeline').children[0];
  assert.ok(inner);
  assert.ok(inner.children.some((el) => String(el.className).includes('turn-status')));
});

test('renderMarkdown wraps tables in .md-table-wrap for safe horizontal scrolling', () => {
  const { app } = loadApp();
  const htmlOut = app.renderMarkdown('| 模块 | 作用 |\n| --- | --- |\n| lizi-sandbox | 沙箱 |');
  assert.match(htmlOut, /^<div class="md-table-wrap"><table>[\s\S]*<\/table><\/div>$/);
});

test('renderModelPopover pins current model first and places manage button in footer', () => {
  const { app, getElementById } = loadApp();
  app.setConfig({
    active_profile_id: 'openai',
    profiles: [{
      id: 'openai',
      label: 'OpenAI',
      provider: 'openai',
      model: 'gpt-6.3-astra',
      available_models: ['chat-latest', 'gpt-4.1', 'gpt-4.1-mini', 'gpt-6.3-astra'],
      visible_models: [],
    }],
  });
  app.renderModelPopover();
  const list = getElementById('popModelList');
  const footer = getElementById('popModelFooter');
  assert.ok(list.children.length === 4);
  assert.match(list.children[0].innerHTML, /gpt-6\.3-astra/);
  assert.match(list.children[0].className, /\bactive\b/);
  assert.equal(footer.classList.contains('hidden'), false);
  assert.equal(footer.children.length, 1);
  assert.match(footer.children[0].textContent, /筛选常用展示模型/);
});
