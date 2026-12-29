// Isolated live Studio/browser test using a disposable loopback model and project.
'use strict';
const assert = require('node:assert/strict');
const { chromium } = require('playwright');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const http = require('node:http');
const net = require('node:net');

const bin = fs.realpathSync(process.argv[2]);
const shots = process.argv[3];
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'lizi-reconnect-'));
const dataDir = path.join(root, '.lizi');
const project = path.join(root, '接续测试项目');
const file = path.join(project, '报价.txt');
const original = '价格：18 元\n';
const approved = '价格：24 元\n';
const responses = [];
const modelCalls = [];
const postCalls = [];
const errors = [];
const gates = [];
let model, app, browser, context, page, origin, port;

const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
const answer = content => ({ role:'assistant', content });
const tool = (id, name, args) => ({ role:'assistant', content:'', tool_calls:[{
  id, type:'function', function:{ name, arguments:JSON.stringify(args) },
}] });
const loc = selector => page.locator(selector);

function deferred() {
  let release;
  const promise = new Promise(resolve => { release = resolve; });
  return { promise, release };
}

function heldReply(reply) {
  const started = deferred();
  const gate = deferred();
  gates.push(gate);
  return {
    started: started.promise,
    release: gate.release,
    reply: async request => { started.release(request); await gate.promise; return reply; },
  };
}

async function waitUntil(check, label, timeout = 20000) {
  const end = Date.now() + timeout;
  let lastError;
  while (Date.now() < end) {
    try { const result = await check(); if (result) return result; }
    catch (error) { lastError = error; }
    await delay(100);
  }
  throw new Error(`Timed out: ${label}${lastError ? ' (' + lastError.message + ')' : ''}`);
}

async function withTimeout(promise, label, ms = 20000) {
  let timer;
  try {
    return await Promise.race([promise,new Promise((_,reject) => {
      timer = setTimeout(() => reject(new Error(`Timed out: ${label}`)),ms);
    })]);
  } finally { clearTimeout(timer); }
}

async function serve(req, res) {
  res.setHeader('Content-Type','application/json');
  if (req.method === 'GET') {
    const item = { id:'reconnect-model', context_window:120000, capabilities:{tools:true,reasoning_levels:['low','medium','high','max']} };
    return res.end(JSON.stringify(req.url === '/v1/models' ? { data:[item] } : item));
  }
  assert.equal(req.url, '/v1/chat/completions');
  let raw = '';
  for await (const chunk of req) raw += chunk;
  const request = JSON.parse(raw);
  modelCalls.push(request);
  assert(responses.length, 'Unexpected model call');
  const reply = responses.shift();
  const message = typeof reply === 'function' ? await reply(request) : reply;
  if (!res.destroyed) res.end(JSON.stringify({
    choices:[{ message, finish_reason:message.tool_calls ? 'tool_calls' : 'stop' }],
    usage:{prompt_tokens:30,completion_tokens:8},
  }));
}

async function api(route, body) {
  const res = await fetch(origin + '/api/' + route, body === undefined ? {} : {
    method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify(body),
  });
  assert(res.ok, `${route}: HTTP ${res.status}`);
  return res.json();
}

async function snapshot(sid) {
  return api(`sessions/${encodeURIComponent(sid)}/events?project_id=fixture`);
}

async function sidFor(title) {
  return waitUntil(async () => {
    const list = await api('sessions?archived=false&project_id=fixture');
    return list.sessions.find(item => item.title === title)?.session_id;
  }, `session ${title}`);
}

function track(p) {
  p.on('pageerror', error => errors.push(String(error)));
  p.on('request', request => {
    if (request.method() === 'POST' && request.url().startsWith(origin + '/api/')) {
      postCalls.push({ path:new URL(request.url()).pathname, body:request.postDataJSON() || {} });
    }
  });
  return p.route('**/*', route => route.request().url().startsWith(origin + '/') ? route.continue() : route.abort());
}

function posted(suffix) {
  return postCalls.filter(call => call.path.endsWith(suffix));
}

async function send(text) {
  await loc('#promptInput').fill(text);
  await loc('#btnSend').waitFor();
  // Both click handlers run in the same event-loop turn. Only the first
  // can consume the draft and create a run.
  await loc('#btnSend').evaluate(button => { button.click(); button.click(); });
}

async function ended() {
  await loc('#btnAbort').waitFor({state:'hidden'});
  await loc('#btnSend').waitFor();
}

async function openTitle(title) {
  await loc('#sessionList .session-title').filter({hasText:title}).click();
  await loc('#chatTitle').filter({hasText:title}).waitFor();
}

async function shot(name) {
  if (shots) await page.screenshot({path:path.join(shots,name + '.png')});
}

async function reservePort() {
  const server = net.createServer();
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  const result = server.address().port;
  await new Promise(resolve => server.close(resolve));
  return result;
}

async function launch() {
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
    /^(Path|SystemRoot|SystemDrive|TMP|TEMP|ComSpec|WINDIR|PATHEXT|ProgramFiles|ProgramFiles\(x86\))$/i.test(key)));
  for (const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA']) env[key] = root;
  app = spawn(bin,['--workspace',root,'ui','--port',String(port)],{env,cwd:root,stdio:'ignore',windowsHide:true});
  await waitUntil(async () => {
    if (app.exitCode !== null) throw new Error(`Studio exited ${app.exitCode}`);
    return (await api('health')).ok;
  }, 'Studio startup');
}

async function stop() {
  if (app && app.exitCode === null && app.signalCode === null) {
    const exit = once(app,'exit');
    app.kill();
    await exit;
  }
  app = null;
}

async function run() {
  if (shots) fs.mkdirSync(shots,{recursive:true});
  fs.mkdirSync(dataDir);
  fs.mkdirSync(project);
  fs.writeFileSync(file,original);
  model = http.createServer((req,res) => serve(req,res).catch(error => {
    errors.push(String(error));
    if (!res.destroyed) { res.statusCode = 500; res.end('{}'); }
  }));
  model.listen(0,'127.0.0.1');
  await once(model,'listening');
  fs.writeFileSync(path.join(dataDir,'config.json'),JSON.stringify({
    active_profile_id:'fixture', profiles:[{
      id:'fixture',provider:'openai',label:'本机接续测试',model:'reconnect-model',available_models:['reconnect-model'],
      api_key:'fixture-key-only',api_base:'http://127.0.0.1:'+model.address().port+'/v1',
    }],
    execution_mode:'ask', model_preference:'auto', output_detail:'concise', max_steps:8,
    autonomy:{mode:'basic'}, reopen_recent:false, repo_map_enabled:false,
    active_project_id:'fixture', projects:[{id:'fixture',name:'接续测试项目',path:project}],
  }));
  port = await reservePort();
  origin = `http://127.0.0.1:${port}`;
  await launch();
  browser = await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER || undefined});
  context = await browser.newContext({viewport:{width:1320,height:850}});
  page = await context.newPage();
  page.setDefaultTimeout(15000);
  await track(page);
  await page.goto(origin);
  await loc('#btnProjectTools').waitFor();

  // 1. Real approval survives refresh. No model request or approval is
  // repeated, and offline progress is recovered from the existing session.
  const approvalTitle = '修改报价后继续';
  const afterApproval = heldReply(answer('报价已按批准的内容更正。'));
  responses.push(tool('patch','apply_patch',{path:'报价.txt',full_content:approved}), afterApproval.reply);
  await send(approvalTitle);
  await loc('.approval-card [data-decision=allow_once]').waitFor();
  const approvalSid = await sidFor(approvalTitle);
  const before = await waitUntil(async () => {
    const data = await snapshot(approvalSid);
    return data.pending_approval_ids.length === 1 ? data : null;
  }, 'server records pending approval');
  assert(before.running);
  assert.equal(before.pending_approval_ids.length,1);
  assert.equal(modelCalls.length,1);
  assert.equal(fs.readFileSync(file,'utf8'),original);

  await page.reload();
  await loc('#chatTitle').filter({hasText:approvalTitle}).waitFor();
  await loc('.reconnect-state[data-state=connected]').waitFor();
  const button = loc('.approval-card [data-decision=allow_once]');
  await button.waitFor();
  assert.equal(await button.count(),1);
  assert.equal(await button.evaluate(el => el.closest('.approval-card').dataset.requestId),before.pending_approval_ids[0]);
  assert.equal(posted('/chat/stream').length,1);
  assert.equal(posted('/approve').length,0);
  assert.equal(fs.readFileSync(file,'utf8'),original);
  await shot('refresh-pending-approval');
  await button.evaluate(el => { el.click(); el.click(); });
  await withTimeout(afterApproval.started,'provider after approval');
  assert.equal(posted('/approve').length,1);
  assert.equal(fs.readFileSync(file,'utf8'),approved);

  await context.setOffline(true);
  await loc('.reconnect-state[data-state=offline]').waitFor();
  assert(await loc('#btnAbort').isDisabled());
  assert(await loc('#btnSteer').isDisabled());
  await shot('disconnected-running');
  afterApproval.release();
  const finished = await waitUntil(async () => {
    const result = await snapshot(approvalSid);
    return !result.running && result.events.some(event => event.kind.type === 'turn_completed') ? result : null;
  }, 'server finishes during page outage');
  await context.setOffline(false);
  await ended();
  await loc('.msg-assistant').filter({hasText:'报价已按批准的内容更正。'}).waitFor();
  assert.equal(await loc('.approval-card [data-decision]').count(),0);
  assert.equal(finished.events.filter(event => event.kind.type === 'user_message').length,1);
  assert.equal(finished.events.filter(event => event.kind.type === 'tool_approval_resolved').length,1);
  assert.equal(finished.events.filter(event => event.kind.type === 'checkpoint_created').length,1);
  assert.equal(posted('/chat/stream').length,1);
  assert.equal(modelCalls.length,2);
  await shot('reconnected-finished');
  console.log('PASS refresh, pending approval, double click, offline completion, no duplicate request or write');

  // 2. A resumed view can send a correction. A queued message created in
  // another conversation remains bound there, even when this task finishes.
  const titleA = '后台任务甲';
  const titleB = '后台任务乙';
  const firstA = heldReply(answer('甲尚未应用纠正。'));
  const firstB = heldReply(answer('乙原始回复。'));
  responses.push(firstA.reply, firstB.reply, answer('甲已应用纠正，只检查最终报价。'));
  await loc('#btnNewChat').click();
  await send(titleA);
  await withTimeout(firstA.started,'provider for A');
  const sidA = await sidFor(titleA);
  await page.reload();
  await loc('#chatTitle').filter({hasText:titleA}).waitFor();
  await loc('.reconnect-state[data-state=connected]').waitFor();
  const wrongProject = await fetch(`${origin}/api/sessions/${encodeURIComponent(sidA)}/steer?project_id=wrong`,{
    method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({prompt:'不应送达',project_id:'wrong'}),
  });
  assert.equal(wrongProject.status,409);
  await loc('#promptInput').fill('只检查最终报价');
  await loc('#btnSteer').evaluate(el => { el.click(); el.click(); });
  await waitUntil(() => posted('/steer').length === 1,'one correction POST');

  await loc('#btnNewChat').click();
  await send(titleB);
  await withTimeout(firstB.started,'provider for B');
  const sidB = await sidFor(titleB);
  await loc('#promptInput').fill('乙的待执行消息');
  await loc('#btnQueue').click();
  await loc('#queueTray .queue-item').filter({hasText:'乙的待执行消息'}).waitFor();
  await openTitle(titleA);
  assert.equal(await loc('#queueTray').isVisible(),false);
  firstA.release();
  await ended();
  await loc('.msg-assistant').filter({hasText:'甲已应用纠正'}).waitFor();
  const eventsA = (await snapshot(sidA)).events;
  assert.deepEqual(eventsA.filter(event => event.kind.type === 'user_steered').map(event => event.kind.content),['只检查最终报价']);
  assert((await snapshot(sidB)).running);
  await openTitle(titleB);
  await loc('#queueTray .queue-item').filter({hasText:'乙的待执行消息'}).waitFor();
  await loc('#btnAbort').evaluate(el => { el.click(); el.click(); });
  await ended();
  firstB.release();
  const eventsB = (await snapshot(sidB)).events;
  assert.equal(eventsB.filter(event => event.kind.type === 'user_message').length,1);
  assert(eventsB.some(event => event.kind.type === 'turn_completed' && event.kind.status === 'aborted'));
  assert.equal(posted('/abort').length,1);
  assert.equal(posted('/steer').length,1);
  assert.equal(posted('/chat/stream').length,3);
  await loc('#queueTray .queue-item').filter({hasText:'待确认发送'}).waitFor();
  await shot('stopped-queue-isolated');
  console.log('PASS correction after reload, cross-project rejection, independent conversation queues, double-stop suppression');

  // 3. A delayed history response cannot replace a newer blank conversation.
  const oldGet = new RegExp(`/api/sessions/${encodeURIComponent(approvalSid)}/events\\?`);
  const delayed = deferred();
  const releaseOld = deferred();
  const handler = async route => {
    delayed.release();
    await releaseOld.promise;
    await route.continue().catch(() => {});
  };
  await page.route(oldGet,handler);
  await openTitle(approvalTitle);
  await withTimeout(delayed.promise,'delayed history request');
  assert(await loc('#btnSend').isDisabled());
  await loc('#btnNewChat').click();
  releaseOld.release();
  await page.unroute(oldGet,handler);
  await delay(350);
  assert.equal(await loc('#chatTitle').textContent(),'新对话');
  assert.equal(await loc('.approval-card').count(),0);
  assert(await loc('#btnSend').isEnabled());
  console.log('PASS stale history response cannot overwrite a newer conversation');

  // 4. A real server crash with an unapproved write offers explicit
  // continuation only. It must neither execute the write nor dispatch a
  // provider request when the page reconnects.
  const crashTitle = '等待审批时进程退出';
  responses.push(tool('pending-patch','apply_patch',{path:'报价.txt',full_content:'禁止自动写入\n'}));
  await send(crashTitle);
  await loc('.approval-card [data-decision=allow_once]').waitFor();
  const crashSid = await sidFor(crashTitle);
  assert.equal((await snapshot(crashSid)).pending_approval_ids.length,1);
  const beforeCrashCalls = modelCalls.length;
  await stop();
  await launch();
  await loc('#resumeInterrupted').waitFor();
  assert.equal((await snapshot(crashSid)).interruption.auto_resume.eligible,false);
  assert.equal(await loc('.lz-resume').count(),1);
  assert.equal(await loc('.turn-status[data-outcome="disconnected"]').count(),0);
  assert.match(await loc('.lz-resume').textContent(),/修改仍须逐项确认/);
  assert.equal(fs.readFileSync(file,'utf8'),approved);
  assert.equal(modelCalls.length,beforeCrashCalls);
  assert.equal(await loc('.approval-card [data-decision]').count(),0);
  await shot('crashed-write-confirmation');
  console.log('PASS process loss during approval exposes manual continuation without replay or automatic spending');

  // 5. Establish a genuine Plan trace and token in this browser. Reproduce
  // the exact safe crash boundary immediately after a completed read using
  // that durable trace prefix (the natural gap before the next request is
  // too short for deterministic process termination in a browser test).
  const savedMode = page.waitForResponse(r => r.url().endsWith('/api/config') && r.request().method() === 'POST');
  await loc('#btnModeToggle').click();
  await loc('#modePopover [data-mode=plan]').click();
  assert((await savedMode).ok());
  await loc('#btnNewChat').click();
  const readTitle = '只读核对报价';
  const secondRead = heldReply(answer('原进程的第二次推理。'));
  responses.push(tool('read','read_file',{path:'报价.txt'}),secondRead.reply);
  await send(readTitle);
  await withTimeout(secondRead.started,'provider after initial read');
  const readSid = await sidFor(readTitle);
  // A draft in the original window also suppresses hands-free continuation
  // until the user returns to the task and reloads its saved view.
  await loc('#promptInput').fill('尚未发送的草稿');
  await context.setOffline(true);
  await stop();
  secondRead.release();
  const tracePath = path.join(project,'.lizi','sessions',readSid,'trace.jsonl');
  const trace = fs.readFileSync(tracePath,'utf8').trim().split(/\r?\n/).map(JSON.parse);
  const safeEnd = trace.findIndex(event => event.kind.type === 'tool_call_completed' && event.kind.result.call_id === 'read');
  assert(safeEnd >= 0 && trace.slice(safeEnd + 1).some(event => event.kind.type === 'llm_request_started'));
  fs.writeFileSync(tracePath,trace.slice(0,safeEnd + 1).map(event => JSON.stringify(event)+'\n').join(''));
  await launch();
  const interrupted = await snapshot(readSid);
  assert.equal(interrupted.interruption.auto_resume.eligible,true);

  // Another tab has access to history but has no original tab-local nonce.
  // It cannot trigger automatic recovery simply by viewing the same task.
  const other = await context.newPage();
  await track(other);
  await other.bringToFront();
  await context.setOffline(false);
  await other.goto(origin);
  await other.locator('#sessionList .session-title').filter({hasText:readTitle}).click();
  await other.locator('#resumeInterrupted').waitFor();
  const beforeAuto = posted('/chat/stream').length;
  const callsBeforeAuto = modelCalls.length;
  assert.equal(posted('/chat/stream').filter(call => call.body.auto_resume_token).length,0);
  responses.push(answer('已从安全断点继续，只读取了现有报价。'));
  await page.bringToFront();
  await page.reload();
  await loc('.msg-assistant').filter({hasText:'已从安全断点继续'}).waitFor();
  await ended();
  const autoPosts = posted('/chat/stream').filter(call => call.body.auto_resume_token);
  assert.equal(posted('/chat/stream').length,beforeAuto + 1);
  assert.equal(modelCalls.length,callsBeforeAuto + 1);
  assert.equal(autoPosts.length,1);
  assert.equal(autoPosts[0].body.session_id,readSid);
  assert.equal(autoPosts[0].body.continue_from,interrupted.interruption.last_event_id);
  assert.equal(autoPosts[0].body.prompt,'');
  assert.equal(autoPosts[0].body.attachments.length,0);
  const resumed = await snapshot(readSid);
  assert.equal(resumed.events.filter(event => event.kind.type === 'user_message').length,1);
  assert.equal(resumed.events.filter(event => event.kind.type === 'turn_resumed').length,1);
  assert.equal(resumed.interruption,null);
  assert.equal(fs.readFileSync(file,'utf8'),approved);
  await shot('safe-original-tab-auto-resume');
  await page.reload();
  await delay(900);
  assert.equal(posted('/chat/stream').filter(call => call.body.auto_resume_token).length,1);
  await other.close();
  console.log('PASS deterministic safe crash boundary, original-tab-only grant, single automatic resume, no duplicated prompt');

  // Standard centre clicks must open a chat, even when actions are visible.
  const row = loc(`#sessionList .session-row[data-sid="${readSid}"]`);
  const more = row.locator('.session-more');
  const menu = loc('body > .session-menu:not([hidden])');
  await row.locator('.session-title').hover();
  const titleBox = await row.locator('.session-title').boundingBox();
  const moreBox = await more.boundingBox();
  assert(titleBox.x + titleBox.width <= moreBox.x, 'actions obscure the title');
  await more.click();
  await menu.waitFor();
  assert.equal(await menu.getByRole('button').count(), 4);
  await page.keyboard.press('Escape');
  await menu.waitFor({state:'hidden'});
  assert(await more.evaluate(button => document.activeElement === button));
  await more.click();
  await menu.locator('[data-op=pin]').click();
  await row.locator('[data-op=pin].is-pinned').waitFor({state:'attached'});
  await more.click();
  await menu.locator('[data-op=rename]').click();
  const name = row.locator('.session-rename-input');
  await name.fill('应取消的改名');
  await name.press('Escape');
  await row.locator('.session-title').filter({hasText:readTitle}).waitFor();
  await more.click();
  await menu.locator('[data-op=rename]').click();
  await name.fill('已接续的只读报价');
  await name.press('Enter');
  await row.locator('.session-title').filter({hasText:'已接续的只读报价'}).waitFor();
  await more.click();
  await menu.locator('[data-op=delete]').click();
  await loc('.confirm-dialog [data-confirm=cancel]').click();
  assert.equal(await sidFor('已接续的只读报价'), readSid);
  assert.equal(posted('/chat/stream').filter(call => call.body.auto_resume_token).length,1);
  console.log('PASS unobstructed title, keyboard dismissal, pin, rename cancel and save, cancelled deletion');

  assert.deepEqual(errors,[]);
  assert.equal(responses.length,0);
}

run().catch(error => { console.error(error); process.exitCode = 1; }).finally(async () => {
  for (const gate of gates) gate.release();
  await browser?.close().catch(() => {});
  await stop().catch(() => {});
  model?.closeAllConnections();
  if (model) await new Promise(resolve => model.close(resolve));
  fs.rmSync(root,{recursive:true,force:true});
});
