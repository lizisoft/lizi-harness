// Real Studio UI and isolated loopback model. No user's files or credentials are read.
'use strict';
const assert = require('node:assert/strict');
const {chromium} = require('playwright');
const {spawn} = require('node:child_process');
const {once} = require('node:events');
const fs = require('node:fs'), os = require('node:os'), path = require('node:path'), http = require('node:http');

const bin = fs.realpathSync(process.argv[2]);
const shots = process.argv[3];
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'lizi-review-ui-'));
const dataDir = path.join(root, '.lizi'), project = path.join(root, '演示项目');
const documentPath = path.join(project, '报价.txt');
const calls = [], replies = [], errors = [];
const delay = t => new Promise(resolve => setTimeout(resolve, t));
const answer = content => ({role:'assistant', content});
const tool = (id, name, args) => ({role:'assistant', content:'', tool_calls:[{
  id, type:'function', function:{name, arguments:JSON.stringify(args)},
}]});
const plan = (id, step, status, outputs=[]) => tool(id, 'update_task_plan', {
  goal:'核对报价资料', steps:[{id:'1',task:'核对现有资料',status:'done'}, {id:'2',task:step,status}], outputs,
});
let app, browser, page, model, origin, releaseReview;
const loc = selector => page.locator(selector);

async function serve(req,res) {
  res.setHeader('Content-Type','application/json');
  if (req.method === 'GET') {
    const info = {id:'review-model',context_window:120000,capabilities:{tools:true,reasoning_levels:['low','medium','high','max']}};
    return res.end(JSON.stringify(req.url==='/v1/models'?{data:[info]}:info));
  }
  assert.equal(req.url,'/v1/chat/completions');
  let raw='';
  for await (const chunk of req) raw+=chunk;
  const request=JSON.parse(raw);
  calls.push(request);
  assert(replies.length,'unexpected model request');
  const reply=replies.shift();
  const message=typeof reply==='function'?await reply(request):reply;
  res.end(JSON.stringify({choices:[{message,finish_reason:message.tool_calls?'tool_calls':'stop'}],
    usage:{prompt_tokens:31,completion_tokens:8}}));
}

async function api(name) {
  const response=await fetch(origin+'/api/'+name);
  assert(response.ok, name);
  return response.json();
}
async function events(title) {
  const {sessions}=await api('sessions?archived=false');
  const entry=sessions.find(item=>item.title===title);
  assert(entry, 'missing session '+title);
  return (await api('sessions/'+entry.session_id+'/events')).events.map(event=>event.kind);
}
async function send(text) {
  await loc('#promptInput').fill(text);
  await loc('#btnSend').click();
}
async function ended() {
  await loc('#btnAbort').waitFor({state:'hidden'});
  await loc('#btnSend').waitFor();
}
async function assertDraft(text, index=0) {
  const draft=loc('.review-draft').nth(index);
  await draft.waitFor();
  assert.equal(await draft.evaluate(e=>e.open),false);
  assert((await draft.textContent()).includes(text));
  assert.equal(await draft.locator('.msg-assistant').isVisible(),false);
}
async function shot(name) {
  const overflow=await page.evaluate(()=>({
    width:innerWidth, page:document.documentElement.scrollWidth,
    content:[...document.querySelectorAll('.task-review,.review-draft,.turn-status,.v2-plan')]
      .filter(el=>el.clientWidth && el.scrollWidth>el.clientWidth+3).map(el=>el.className),
  }));
  assert(overflow.page<=overflow.width+2&&!overflow.content.length,JSON.stringify(overflow));
  if(shots)await page.screenshot({path:path.join(shots,name+'.png')});
}
async function settings() {
  await loc('#btnOpenSettings').click();
  await loc('#stab-general').waitFor();
  assert.deepEqual(await loc('.modal-nav .mnav-btn[data-stab]').evaluateAll(items=>items.map(item=>item.dataset.stab)),
    ['general','models','memories','extensions','security','advanced']);
  await loc('.modal-nav [data-stab=models]').click();
  assert.deepEqual(await loc('#modelPreference [data-preference]').evaluateAll(items=>items.map(item=>item.dataset.preference).sort()),
    ['auto','deep','fast','manual']);
  await loc('.modal-nav [data-stab=advanced]').click();
  await loc('#stab-advanced [data-stab=policy]').click();
  await loc('#policyRoot').waitFor();
  assert(!/自动复核|完成复核|复核次数|复核开关/.test(await loc('#settingsModal').textContent()));
  const controls=await loc('#settingsModal input,#settingsModal select,#settingsModal button').evaluateAll(items=>items.map(item=>[item.id,item.name,item.type,item.getAttribute('data-stab'),item.getAttribute('data-preference')]));
  assert(!controls.some(fields=>fields.some(value=>typeof value==='string'&&/task.?review|review.?attempt|completion.?review/i.test(value))));
  await loc('#btnCloseSettings').click();
  return controls;
}
async function reopen(title) {
  if(await loc('#btnExpandSidebar').isVisible())await loc('#btnExpandSidebar').click();
  await loc('#sessionList .session-title').filter({hasText:title}).click();
  await page.waitForFunction(expected=>document.querySelector('#chatTitle').textContent===expected,title);
}

async function run() {
  if(shots)fs.mkdirSync(shots,{recursive:true});
  fs.mkdirSync(dataDir);fs.mkdirSync(project);
  fs.writeFileSync(documentPath,'价格：18 元\n');
  model=http.createServer((req,res)=>serve(req,res).catch(error=>{errors.push(String(error));res.writeHead(500);res.end('{}');}));
  model.listen(0,'127.0.0.1');await once(model,'listening');
  const profile={id:'fixture',provider:'openai',label:'本机演示',model:'review-model',available_models:['review-model'],
    api_base:'http://127.0.0.1:'+model.address().port+'/v1',api_key:'fixture-key-only'};
  fs.writeFileSync(path.join(dataDir,'config.json'),JSON.stringify({
    active_profile_id:'fixture',profiles:[profile],execution_mode:'ask',model_preference:'auto',output_detail:'concise',
    max_steps:20,autonomy:{mode:'adaptive',initial_steps:10},active_project_id:'demo',projects:[{id:'demo',name:'核对演示',path:project}],
  }));
  const env=Object.fromEntries(Object.entries(process.env).filter(([key])=>/^(Path|SystemRoot|SystemDrive|TMP|TEMP|ComSpec|WINDIR|PATHEXT|ProgramFiles|ProgramFiles\(x86\))$/i.test(key)));
  for(const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA'])env[key]=root;
  app=spawn(bin,['--workspace',root,'ui','--port','0'],{env,cwd:root,stdio:'ignore',windowsHide:true});
  for(let i=0;i<240;i++) {
    try {
      const endpoint=JSON.parse(fs.readFileSync(path.join(dataDir,'studio-endpoint.json'),'utf8'));
      origin='http://127.0.0.1:'+endpoint.port;
      if((await api('health')).version==='2.2.0')break;
    }catch{}
    await delay(100);
  }
  assert.equal((await api('health')).version,'2.2.0');
  browser=await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER||undefined});
  page=await browser.newPage({viewport:{width:1320,height:850}});
  page.setDefaultTimeout(12000);
  page.on('pageerror',error=>errors.push(String(error)));
  await page.route('**/*',route=>route.request().url().startsWith(origin+'/')?route.continue():route.abort());
  await page.goto(origin);
  await loc('#btnProjectTools').waitFor();
  const controlsBefore=await settings();
  const configBefore=(await api('config')).config;

  const first='核对并更正报价';
  const earlyReply='初步答复：已经修改全部报价。';
  const finalReply='已更正报价为 24 元。';
  const gate=new Promise(resolve=>{releaseReview=resolve;});
  replies.push(plan('p1','更正报价','pending',['报价.txt']),answer(earlyReply),async request=>{
    assert(request.messages.some(m=>typeof m.content==='string'&&m.content.includes('[Lizi task review]')));
    await gate;
    return tool('patch','apply_patch',{path:'报价.txt',full_content:'价格：24 元\n'});
  },plan('p2','更正报价','done',['报价.txt']),answer(finalReply));
  await send(first);
  await loc('.task-review[data-state=reviewing]').waitFor();
  assert.equal(await loc('.task-review').count(),1);
  await assertDraft(earlyReply);
  assert(await loc('.task-review-reasons').isVisible());
  assert.equal(fs.readFileSync(documentPath,'utf8'),'价格：18 元\n');
  await shot('review-running');
  releaseReview();
  await loc('.approval-card [data-decision=allow_once]').waitFor();
  assert.equal(fs.readFileSync(documentPath,'utf8'),'价格：18 元\n');
  assert.equal(await loc('.review-draft .approval-card,.review-draft .tool-card').count(),0);
  await shot('review-approval');
  await loc('.approval-card [data-decision=allow_once]').click();
  await loc('.task-review[data-state=resolved]').waitFor();
  await ended();
  assert.equal(calls.length,5);
  assert.equal(fs.readFileSync(documentPath,'utf8'),'价格：24 元\n');
  await loc('.approval-card.resolved').waitFor();
  await loc('.msg-assistant').getByText(finalReply,{exact:true}).waitFor();
  assert.equal(await loc('.task-review').count(),1);
  assert.equal(await loc('.v2-plan').count(),1);
  assert.match(await loc('.v2-plan summary').textContent(),/2\/2/);
  const finished=await events(first);
  assert.deepEqual(finished.filter(k=>k.type==='task_review').map(k=>k.state),['reviewing','resolved']);
  assert(finished.some(k=>k.type==='tool_call_completed'&&k.result.tool_name==='apply_patch'&&k.result.ok));
  assert(finished.some(k=>k.type==='checkpoint_created'&&k.path==='报价.txt'));
  await shot('review-resolved');
  console.log('PASS live reviewing, folded preliminary answer, genuine approval and write receipt, resolved review');

  await loc('#btnNewChat').click();
  const second='核对缺失的报价材料';
  const untrusted='补齐资料 <img id="review-injection" src=x>';
  replies.push(plan('p3',untrusted,'in_progress'),answer('仍有遗漏，但我声称已结束。'),answer('再次声称已经处理。'));
  await send(second);
  await loc('.turn-status[data-outcome=partial]').waitFor();
  await ended();
  assert.equal(calls.length,8);
  assert.equal(await loc('.task-review[data-state=incomplete]').count(),1);
  assert.equal(await loc('.review-draft').count(),2);
  await assertDraft('仍有遗漏，但我声称已结束。');
  await assertDraft('再次声称已经处理。',1);
  assert((await loc('.turn-status[data-outcome=partial]').textContent()).includes('任务部分完成'));
  assert((await loc('.turn-status[data-outcome=partial]').textContent()).includes(untrusted));
  assert.equal(await loc('#review-injection').count(),0);
  assert.deepEqual((await events(second)).filter(k=>k.type==='task_review').map(k=>k.state),['reviewing','incomplete']);
  await shot('review-incomplete');
  console.log('PASS stalled project stays partial with explicit and safely rendered remaining issue');

  await page.reload();
  await loc('#btnProjectTools').waitFor();
  await reopen(first);
  await loc('.task-review[data-state=resolved]').waitFor();
  await assertDraft(earlyReply);
  await loc('.approval-card.resolved').waitFor();
  await loc('.msg-assistant').getByText(finalReply,{exact:true}).waitFor();
  await reopen(second);
  await loc('.task-review[data-state=incomplete]').waitFor();
  assert.equal(await loc('.review-draft').count(),2);
  await assertDraft('再次声称已经处理。',1);
  assert.equal(calls.length,8,'historical session must not rerun the model');
  assert.deepEqual((await api('config')).config,configBefore);
  assert.deepEqual(await settings(),controlsBefore);
  await page.setViewportSize({width:390,height:800});
  await loc('#btnExpandSidebar').waitFor();
  await shot('review-narrow');
  await loc('.review-draft').last().locator('summary').click();
  assert(await loc('.review-draft').last().locator('.msg-assistant').isVisible());
  await shot('review-draft-narrow');
  console.log('PASS historical restoration, 390px layout, unchanged settings and controls');

  await page.setViewportSize({width:1320,height:850});
  await loc('#btnExitProject').click();
  await loc('#btnProjectTools').waitFor({state:'hidden'});
  replies.push(request=>{
    assert(!request.tools?.some(item=>item.function?.name==='update_task_plan'));
    return answer('普通问候，只有一次回答。');
  });
  await send('普通问候');
  await loc('.msg-assistant').getByText('普通问候，只有一次回答。',{exact:true}).waitFor();
  await ended();
  assert.equal(calls.length,9);
  assert.equal(await loc('.review-draft,.task-review').count(),0);
  assert.deepEqual(replies,[]);
  assert.deepEqual(errors,[]);
  console.log('PASS ordinary chat remains a single response with no project review or planning controls');
}

run().catch(async error=>{
  console.error(error,errors);
  if(page&&!page.isClosed()){
    console.error((await loc('body').innerText()).slice(-2400));
    if(shots)await page.screenshot({path:path.join(shots,'review-ui-failure.png')}).catch(()=>{});
  }
  process.exitCode=1;
}).finally(async()=>{
  releaseReview?.();
  await browser?.close();
  if(app&&app.exitCode===null){const exit=once(app,'exit');app.kill();await exit;}
  if(model){model.closeAllConnections();model.close();}
  if(path.dirname(root)===os.tmpdir()&&path.basename(root).startsWith('lizi-review-ui-'))fs.rmSync(root,{recursive:true,force:true,maxRetries:5});
});
