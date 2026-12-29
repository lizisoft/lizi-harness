// Actual Studio and Chromium, with a disposable project and loopback provider.
// The status matrix injects synthetic reports only into the history response.
'use strict';
const assert = require('node:assert/strict');
const { chromium } = require('playwright');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const http = require('node:http');

const bin = fs.realpathSync(process.argv[2]);
const shots = process.argv[3];
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'lizi-delivery-ui-'));
const dataDir = path.join(root, '.lizi');
const project = path.join(root, '交付验收项目');
const file = path.join(project, '报价.txt');
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
const replies = [], requests = [], errors = [];
let app, model, browser, page, origin;
const loc = selector => page.locator(selector);
const answer = content => ({role:'assistant', content});
const tool = (id, name, args) => ({role:'assistant', content:'', tool_calls:[{
  id, type:'function', function:{name, arguments:JSON.stringify(args)},
}]});

async function serve(req, res) {
  res.setHeader('Content-Type','application/json');
  if(req.method==='GET'){
    const info={id:'delivery-fixture',context_window:120000,capabilities:{tools:true,reasoning_levels:['low','medium','high']}};
    return res.end(JSON.stringify(req.url==='/v1/models'?{data:[info]}:info));
  }
  assert.equal(req.url,'/v1/chat/completions');
  let raw='';
  for await(const chunk of req)raw+=chunk;
  const request=JSON.parse(raw);
  requests.push(request);
  assert(replies.length,'unexpected model request');
  const message=replies.shift();
  res.end(JSON.stringify({choices:[{message,finish_reason:message.tool_calls?'tool_calls':'stop'}],usage:{prompt_tokens:31,completion_tokens:8}}));
}

async function api(name) {
  const res=await fetch(origin+'/api/'+name);
  assert(res.ok, name+' '+res.status);
  return res.json();
}
async function sessionId(title) {
  const {sessions}=await api('sessions?archived=false&project_id=demo');
  const sid=sessions.find(item=>item.title===title)?.session_id;
  assert(sid,'test session not found: '+title);
  return sid;
}
async function send(prompt) {
  await loc('#promptInput').fill(prompt);
  await loc('#btnSend').click();
}
async function ended() {
  await loc('#btnAbort').waitFor({state:'hidden'});
  await loc('#btnSend').waitFor();
}
async function reopen(title) {
  if(await loc('#btnExpandSidebar').isVisible())await loc('#btnExpandSidebar').click();
  await loc('#sessionList .session-title').filter({hasText:title}).click();
  await page.waitForFunction(t=>document.querySelector('#chatTitle').textContent===t,title);
}
async function shot(name) {
  const result=await page.evaluate(()=>({
    viewport:innerWidth,
    scroll:document.documentElement.scrollWidth,
    overflow:[...document.querySelectorAll('.delivery-report,.delivery-section,.delivery-file,.delivery-check,.delivery-actions,.delivery-remaining')]
      .filter(el=>el.clientWidth&&el.scrollWidth>el.clientWidth+2).map(el=>el.className),
  }));
  assert(result.scroll<=result.viewport+2&&!result.overflow.length, name+' '+JSON.stringify(result));
  if(shots)await page.screenshot({path:path.join(shots,name+'.png')});
}
async function theme(name) {
  if(await page.evaluate(()=>document.documentElement.dataset.theme)===name)return;
  const collapsed=await loc('#btnExpandSidebar').isVisible();
  if(collapsed)await loc('#btnExpandSidebar').click();
  const saved=page.waitForResponse(r=>r.url().endsWith('/api/config')&&r.request().method()==='POST');
  await loc('#btnToggleTheme').click();
  assert((await saved).ok());
  await page.waitForFunction(t=>document.documentElement.dataset.theme===t,name);
  if(collapsed)await loc('#btnCollapseSidebar').click();
}
async function settingsControls() {
  const collapsed=await loc('#btnExpandSidebar').isVisible();
  if(collapsed)await loc('#btnExpandSidebar').click();
  await loc('#btnOpenSettings').click();
  await loc('#stab-general').waitFor();
  const controls=await loc('#settingsModal input,#settingsModal select,#settingsModal button').evaluateAll(items=>items.map(item=>[item.id,item.name,item.type,item.getAttribute('data-stab'),item.getAttribute('data-preference')]));
  assert(!controls.some(fields=>fields.some(value=>typeof value==='string'&&/delivery.?report|delivery.?enable|acceptance.?mode/i.test(value))));
  await loc('#btnCloseSettings').click();
  if(collapsed)await loc('#btnCollapseSidebar').click();
  return controls;
}

async function run() {
  if(shots)fs.mkdirSync(shots,{recursive:true});
  fs.mkdirSync(dataDir);fs.mkdirSync(project);
  fs.writeFileSync(file,'报价：18 元\n');
  model=http.createServer((req,res)=>serve(req,res).catch(error=>{errors.push(String(error));res.writeHead(500);res.end('{}');}));
  model.listen(0,'127.0.0.1');await once(model,'listening');
  fs.writeFileSync(path.join(dataDir,'config.json'),JSON.stringify({
    active_profile_id:'fixture',profiles:[{id:'fixture',provider:'openai',label:'本机合成模型',model:'delivery-fixture',available_models:['delivery-fixture'],api_base:'http://127.0.0.1:'+model.address().port+'/v1',api_key:'fixture-key-only'}],
    execution_mode:'ask',model_preference:'auto',output_detail:'concise',max_steps:20,autonomy:{mode:'direct',initial_steps:10},
    active_project_id:'demo',projects:[{id:'demo',name:'交付验收项目',path:project}],
  }));
  const env=Object.fromEntries(Object.entries(process.env).filter(([key])=>/^(Path|SystemRoot|SystemDrive|TMP|TEMP|ComSpec|WINDIR|PATHEXT|ProgramFiles|ProgramFiles\(x86\))$/i.test(key)));
  for(const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA'])env[key]=root;
  app=spawn(bin,['--workspace',root,'ui','--port','0'],{env,cwd:root,stdio:'ignore',windowsHide:true});
  for(let i=0;i<240;i++){
    try {
      const endpoint=JSON.parse(fs.readFileSync(path.join(dataDir,'studio-endpoint.json'),'utf8'));
      origin='http://127.0.0.1:'+endpoint.port;
      if((await api('health')).version==='3.0.0')break;
    }catch{}
    await delay(100);
  }
  assert.equal((await api('health')).version,'3.0.0');
  browser=await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER||undefined});
  page=await browser.newPage({viewport:{width:1320,height:850}});
  page.setDefaultTimeout(15000);
  page.on('pageerror',error=>errors.push(String(error)));
  await page.route('**/*',route=>route.request().url().startsWith(origin+'/')?route.continue():route.abort());
  await page.goto(origin);
  await loc('#btnProjectTools').waitFor();
  const controlsBefore=await settingsControls();

  const title='修正报价并核对实际文件';
  replies.push(tool('patch','apply_patch',{path:'报价.txt',full_content:'报价：24 元\n'}),answer('已将报价改为 24 元。'));
  await send(title);
  await loc('.approval-card [data-decision=allow_once]').waitFor();
  assert.equal(fs.readFileSync(file,'utf8'),'报价：18 元\n');
  const sid=await sessionId(title);
  const approvePattern=new RegExp(`/api/sessions/${sid}/approve$`);
  const eventsPattern=new RegExp(`/api/sessions/${sid}/events\\?project_id=demo$`);
  let posts=0, reads=0, releaseRead, pendingRead;
  const readGate=new Promise(resolve=>{releaseRead=resolve;});
  const readStarted=new Promise(resolve=>{pendingRead=resolve;});
  await page.route(approvePattern,route=>{
    posts++;
    return posts===1?route.abort('failed'):route.continue();
  });
  await page.route(eventsPattern,async route=>{
    reads++;
    if(reads<=2)return route.abort('failed');
    if(reads===3){pendingRead();await readGate;}
    return route.continue();
  });
  const retry=loc('.approval-card [data-approval-reconcile]');
  await loc('.approval-card [data-decision=allow_once]').click();
  await retry.waitFor();
  assert.equal(posts,1);
  assert.equal(reads,1);
  assert(await loc('.approval-card [data-decision=allow_once]').isDisabled());
  assert.equal(fs.readFileSync(file,'utf8'),'报价：18 元\n');
  await retry.click();
  await page.waitForFunction(()=>document.querySelector('.approval-card [data-approval-reconcile]')?.disabled===false);
  assert.equal(reads,2,'second disconnection must return to a retryable state');
  await retry.click();
  await readStarted;
  assert(await retry.isDisabled());
  await retry.evaluate(button=>{button.click();button.click();});
  assert.equal(reads,3,'rapid clicks must not send duplicate GETs');
  await loc('#btnNewChat').click();
  await loc('.approval-card').waitFor({state:'detached'});
  await reopen(title);
  await loc('.approval-card [data-decision=allow_once]').waitFor();
  assert(await loc('.approval-card [data-decision=allow_once]').isDisabled());
  releaseRead();
  await retry.waitFor({state:'detached'});
  await page.waitForFunction(()=>document.querySelector('.approval-card [data-decision="allow_once"]')?.disabled===false);
  assert.equal(posts,1,'reconciliation must never resubmit the decision');
  assert.equal(fs.readFileSync(file,'utf8'),'报价：18 元\n');
  await page.unroute(eventsPattern);
  console.log('PASS failed approval and status GET, repeated failed retry, serialized read-only retry, and safe conversation switch');
  await loc('.approval-card [data-decision=allow_once]').click();
  await loc('.delivery-report').waitFor();
  await ended();
  assert.equal(posts,2,'only the deliberate second approval can write the file');
  await page.unroute(approvePattern);
  assert.equal(await loc('.delivery-report').count(),1);
  assert.equal(fs.readFileSync(file,'utf8'),'报价：24 元\n');
  assert.equal(requests.length,2);
  assert.equal(await loc('.delivery-file .delivery-path').textContent(),'报价.txt');
  assert.match(await loc('.delivery-file').textContent(),/写入|变更/);
  assert(await loc('.delivery-checks').count());
  assert.equal(await loc('.approval-card [data-decision]').count(),0);
  const snapshot=await api(`sessions/${sid}/events?project_id=demo`);
  const reportEvent=snapshot.events.find(event=>event.kind.type==='delivery_report');
  assert(reportEvent,'delivery event was not persisted');
  const report=reportEvent.kind.report;
  assert.equal(report.version,1);
  const fileRecord=report.files.find(record=>record.path==='报价.txt');
  assert(fileRecord?.checkpoint_id,'delivery record must refer to a real checkpoint');
  assert(snapshot.events.some(event=>event.kind.type==='checkpoint_created'&&event.kind.checkpoint_id===fileRecord.checkpoint_id));
  assert(snapshot.events.indexOf(reportEvent)<snapshot.events.findIndex(event=>event.kind.type==='turn_completed'));
  await page.context().grantPermissions(['clipboard-read','clipboard-write'],{origin});
  await loc('.delivery-file').getByRole('button',{name:'复制路径'}).click();
  assert.equal(await page.evaluate(()=>navigator.clipboard.readText()),'报价.txt');
  await loc('.delivery-file').getByRole('button',{name:'核对与恢复'}).click();
  await loc('.recovery-dialog .recovery-file').waitFor();
  assert.match(await loc('.recovery-dialog .recovery-file-info').textContent(),/报价.txt/);
  assert.equal(await loc('.recovery-dialog .recovery-scope').inputValue(),'action');
  assert.equal(await loc('.recovery-dialog .recovery-action').inputValue(),fileRecord.checkpoint_id);
  await loc('.recovery-dialog .recovery-cancel').click();
  assert.equal(fs.readFileSync(file,'utf8'),'报价：24 元\n','opening recovery must not change any file');
  await shot('delivery-live-light');
  console.log('PASS genuine approval, actual write, persisted delivery, path copy and real recovery preview');

  await page.reload();
  await loc('#btnProjectTools').waitFor();
  await reopen(title);
  await loc('.delivery-report').waitFor();
  assert.equal(await loc('.delivery-report').count(),1);
  assert.equal(await loc('.approval-card [data-decision]').count(),0);
  assert.equal(await loc('.delivery-file .delivery-path').textContent(),'报价.txt');
  assert.equal(requests.length,2,'history must not rerun the provider');
  await shot('delivery-history-light');
  console.log('PASS persisted history restores report and resolved approval');

  // Synthetic history responses exercise otherwise slow failure/abort states and
  // paths that cannot be created on Windows. They never enter the actual store.
  const longPath='src/'+('非常长的模块路径_'+ 'X'.repeat(140)+'/').repeat(4)+'报价文档.txt';
  const untrusted='<img id="delivery-injection" src=x onerror=alert(1)>';
  const variants={verified:'验收通过',unverified:'尚未整体验收',partial:'部分完成',verification_failed:'验收失败',aborted:'执行已中断',budget_exhausted:'运行预算已用完',error:'执行出错'};
  let mode='partial';
  const historyPattern=new RegExp(`/api/sessions/${sid}/events(?:\\?|$)`);
  await page.route(historyPattern,route=>{
    const result=structuredClone(snapshot);
    if(mode==='legacy')result.events=result.events.filter(event=>event.kind.type!=='delivery_report');
    else{
      const event=result.events.find(event=>event.kind.type==='delivery_report');
      event.kind.report={...report,status:mode,files:[
        {...fileRecord,path:longPath,checkpoint_id:'',operation:'delete',state:'stale'},
        {path:'unknown.txt',checkpoint_id:'',operation:'change',state:'unknown'},
      ],checks:[
        {label:'真实断言',status:'passed',detail:'2 项断言通过'},
        {label:'浏览器 '+untrusted,status:'failed',detail:'定位失败 · '+longPath},
        {label:'版本核对',status:'stale',detail:'当前版本不同'},
        {label:'外部结果',status:'incomplete',detail:'未收到回执'},
      ],remaining:['未合并 · '+untrusted,'尚待检查项目边界','外部回执未确认','第 4 项任务待处理'],omitted_files:3,omitted_checks:2};
      const terminal=result.events.find(event=>event.kind.type==='turn_completed');
      terminal.kind.status=mode;
    }
    return route.fulfill({status:200,contentType:'application/json',body:JSON.stringify(result)});
  });
  await page.setViewportSize({width:390,height:800});
  // The compact-layout media query collapses the sidebar asynchronously.
  // Reopen only after that transition, so it cannot swallow the first click.
  await loc('#btnExpandSidebar').waitFor();
  const openVariant = async () => {
    const [response] = await Promise.all([
      page.waitForResponse(r=>historyPattern.test(r.url())),
      reopen(title),
    ]);
    assert(response.ok(), 'history response must succeed');
  };
  for(const status of Object.keys(variants)){
    mode=status;
    await openVariant();
    await loc(`.delivery-report[data-status=${status}]`).waitFor();
    assert.equal(await loc('.delivery-report').count(),1);
    assert.equal(await loc('.delivery-badge').textContent(),variants[status]);
    assert.equal(await loc('#delivery-injection').count(),0);
    assert.equal(await loc('.delivery-report .delivery-files > summary').textContent(),'文件变更记录 · 5 个');
    assert.match(await loc('.delivery-report .delivery-checks > summary').textContent(),/6 项/);
    assert.match(await loc('.delivery-report .delivery-check[data-state=failed]').textContent(),/未通过/);
    assert.equal(await loc('.delivery-remaining ul').first().locator('li').count(),3);
    await loc('.delivery-files > summary').click();
    assert.equal(await loc('.delivery-path').first().textContent(),longPath);
    assert.match(await loc('.delivery-file[data-state=stale]').textContent(),/删除 · 当时发现版本变化/);
    assert.match(await loc('.delivery-file[data-state=unknown]').textContent(),/版本未确认/);
    assert.match(await loc('.delivery-files').textContent(),/另有 3 个文件记录/);
    assert.match(await loc('.delivery-checks').textContent(),/另有 2 项检查记录/);
    await loc('.delivery-remaining .delivery-more summary').click();
    assert(await loc('.delivery-remaining .delivery-more li').isVisible());
    if(await loc('#btnCollapseSidebar').isVisible())await loc('#btnCollapseSidebar').click();
    await loc('.delivery-header').scrollIntoViewIfNeeded();
    await shot('delivery-narrow-'+status+'-light');
  }
  mode='partial';
  await openVariant();
  await loc('.delivery-report[data-status=partial]').waitFor();
  if(await loc('#btnCollapseSidebar').isVisible())await loc('#btnCollapseSidebar').click();
  await theme('dark');
  await loc('.delivery-files > summary').click();
  await loc('.delivery-path').first().scrollIntoViewIfNeeded();
  await shot('delivery-narrow-long-path-dark');
  assert.equal(await loc('.delivery-file .delivery-actions button').count(),2,'synthetic record has copy buttons only');
  assert.deepEqual(await settingsControls(),controlsBefore,'no delivery settings or extra controls');
  console.log('PASS all outcomes, omitted evidence, long paths, safe text, expanded remaining work, 390px light and dark');

  mode='legacy';
  await openVariant();
  await page.waitForFunction(()=>!document.querySelector('.delivery-report')&&document.querySelector('.approval-card.resolved'));
  assert.equal(await loc('.delivery-report').count(),0);
  assert.equal(await loc('.approval-card [data-decision]').count(),0);
  assert.equal(requests.length,2);
  await page.unroute(historyPattern);
  await page.setViewportSize({width:1320,height:850});

  // A different client accepts the pending request while the card is checking.
  // Even a delayed GET containing the earlier pending state must not revive it.
  await loc('#btnNewChat').click();
  const secondTitle='验证另一个客户端处理审批';
  replies.push(tool('patch-second','apply_patch',{path:'报价.txt',full_content:'报价：30 元\n'}),answer('已将报价更新为 30 元。'));
  await send(secondTitle);
  await loc('.approval-card [data-decision=allow_once]').waitFor();
  const secondSid=await sessionId(secondTitle);
  const secondApprove=new RegExp(`/api/sessions/${secondSid}/approve$`);
  const secondEvents=new RegExp(`/api/sessions/${secondSid}/events\\?project_id=demo$`);
  const pendingSnapshot=await api(`sessions/${secondSid}/events?project_id=demo`);
  assert(pendingSnapshot.running&&pendingSnapshot.pending_approval_ids.length===1);
  let secondPosts=0, secondReads=0, releaseStale, staleStarted;
  const staleGate=new Promise(resolve=>{releaseStale=resolve;});
  const staleRead=new Promise(resolve=>{staleStarted=resolve;});
  await page.route(secondApprove,route=>{secondPosts++;return route.abort('failed');});
  await page.route(secondEvents,async route=>{
    secondReads++;
    if(secondReads===1)return route.abort('failed');
    if(secondReads>2)return route.continue();
    staleStarted();
    await staleGate;
    return route.fulfill({status:200,contentType:'application/json',body:JSON.stringify(pendingSnapshot)});
  });
  await loc('.approval-card [data-decision=allow_once]').click();
  await retry.waitFor();
  await retry.click();
  await staleRead;
  const accepted=await fetch(`${origin}/api/sessions/${secondSid}/approve`,{
    method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({request_id:pendingSnapshot.pending_approval_ids[0],decision:'allow_once',project_id:'demo'}),
  });
  assert(accepted.ok&& (await accepted.json()).resolved===true);
  await loc('.approval-card.resolved').waitFor();
  const staleResponse=page.waitForResponse(response=>secondEvents.test(response.url()));
  releaseStale();
  await staleResponse;
  await ended();
  assert.equal(secondPosts,1,'the checking client never resubmits approval');
  assert.equal(secondReads,2);
  assert.equal(await loc('.approval-card [data-decision]').count(),0);
  assert.equal(await retry.count(),0);
  assert.equal(fs.readFileSync(file,'utf8'),'报价：30 元\n');
  await page.unroute(secondApprove);
  await page.unroute(secondEvents);
  assert.equal(requests.length,4);
  console.log('PASS real approval completed in another client; delayed pending GET cannot revive resolved controls');

  await loc('#btnExitProject').click();
  await loc('#btnProjectTools').waitFor({state:'hidden'});
  replies.push(answer('你好，欢迎使用栗子。'));
  await send('普通问候');
  await loc('.msg-assistant').getByText('你好，欢迎使用栗子。',{exact:true}).waitFor();
  await ended();
  assert.equal(await loc('.delivery-report').count(),0);
  assert.equal(requests.length,5);
  assert.deepEqual(replies,[]);
  assert.deepEqual(errors,[]);
  console.log('PASS old history without report and ordinary conversation without delivery card');
}

run().catch(async error=>{
  console.error(error,errors);
  if(page&&!page.isClosed()){
    console.error((await loc('body').innerText()).slice(-5000));
    if(shots)await page.screenshot({path:path.join(shots,'delivery-ui-failure.png')}).catch(()=>{});
  }
  process.exitCode=1;
}).finally(async()=>{
  await browser?.close();
  if(app&&app.exitCode===null){const exited=once(app,'exit');app.kill();await exited;}
  if(model){model.closeAllConnections();model.close();}
  if(path.dirname(root)===os.tmpdir()&&path.basename(root).startsWith('lizi-delivery-ui-'))fs.rmSync(root,{recursive:true,force:true,maxRetries:5});
});
