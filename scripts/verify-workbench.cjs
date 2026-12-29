// Browser acceptance uses only a temporary project, synthetic responses and local loopback.
'use strict';
const {chromium}=require('playwright');
const {spawn}=require('node:child_process');
const fs=require('node:fs'), os=require('node:os'), http=require('node:http'), path=require('node:path');
const assert=require('node:assert/strict');
const {once}=require('node:events');
const exe=path.resolve(process.argv[2]);
const shots=process.argv[3];
const nap=ms=>new Promise(resolve=>setTimeout(resolve,ms));
const startServer=async server=>{server.listen(0,'127.0.0.1');await once(server,'listening');return server.address().port;};
const replyTool=(id,file,content)=>({role:'assistant',content:'',tool_calls:[{id,type:'function',function:{name:'apply_patch',arguments:JSON.stringify({path:file,full_content:content})}}]});
const root=fs.mkdtempSync(path.join(os.tmpdir(),'lizi-workbench-'));
const project=path.join(root,'中文项目');
const a=path.join(project,'甲.txt'), b=path.join(project,'乙.txt');
const original='单价 18\r\n', proposal='单价 24\r\n';
const barriers=new Map();
const issues=[],requests=[];
let app,browser,page,model,origin;
async function fixture(req,res) {
  let raw='';
  for await (const s of req) raw+=s;
  const body=JSON.parse(raw);requests.push(body);
  const msgs=body.messages||[];
  const text=msgs.filter(m=>m.role==='user').at(-1)?.content||'';
  const prior=msgs.at(-1)?.role==='tool';
  const tools=body.tools?.map(t=>t.function.name)||[];
  let msg={role:'assistant',content:'完成检查'};
  if(String(text).includes('分工测试')&&!tools.includes('spawn_subagent')&&!prior){
    const left=String(text).includes('分工测试甲');
    const key=left?'甲':'乙';
    assert(!tools.some(t=>['exec_cmd','web_fetch','save_memory','spawn_subagent','browser_run'].includes(t)), 'worker tool boundary');
    await new Promise((resolve,reject)=>{
      const deadline=setTimeout(()=>reject(Error('两个子任务没有同时到达独立模型服务')),12000);
      barriers.set(key,()=>{clearTimeout(deadline);resolve();});
      if(barriers.size===2)for(const done of barriers.values())done();
    });
    msg=replyTool('patch-'+key, key+'.txt',left?proposal:'乙的新内容');
  } else if(String(text).includes('审查命令改动')&&!prior){
    const command=process.platform==='win32'?'ren remove-me.txt command.txt && echo PUBLISHED>command.txt':'echo PUBLISHED > command.txt && rm remove-me.txt';
    msg={role:'assistant',content:'',tool_calls:[{id:'cmd-check',type:'function',function:{name:'exec_cmd',arguments:JSON.stringify({command})}}]};
  } else if(String(text).includes('检查单价')&&!prior) {
    msg=replyTool('price','甲.txt',proposal);
  } else if(String(text).includes('断点测试')&&!prior) {
    // A deliberately slow read-only completion; the submitting user stops it.
    await nap(2400);
    msg.content='不应覆盖中断结果';
  } else if(String(text).includes('恢复执行')) {
    msg.content='已从原进度继续';
  }
  res.writeHead(200,{'Content-Type':'application/json'});
  res.end(JSON.stringify({choices:[{message:msg,finish_reason:msg.tool_calls?'tool_calls':'stop'}],usage:{prompt_tokens:8,completion_tokens:4}}));
}
async function shot(name){
  await nap(160);
  const metrics=await page.evaluate(()=>({
    viewport:innerWidth,total:document.documentElement.scrollWidth,
    overflowing:[...document.querySelectorAll('.stab-panel:not(.hidden),.approval-card,.recovery-dialog,.lz-card,.lz-panel')].filter(e=>e.clientWidth>0&&e.scrollWidth>e.clientWidth+3).map(e=>[e.className,e.scrollWidth,e.clientWidth])
  }));
  assert(metrics.total<=metrics.viewport+2 && metrics.overflowing.length===0,name+' '+JSON.stringify(metrics));
  if(shots)await page.screenshot({path:path.join(shots,name+'.png')});
}
async function api(endpoint,payload,method) {
  const options=payload===undefined?{}:{method:method||'POST',headers:{'content-type':'application/json',origin},body:JSON.stringify(payload)};
  const res=await fetch(origin+endpoint,options);
  return {status:res.status,data:await res.json()};
}
async function formSubmit(phrase) {
  await page.locator('#promptInput').fill(phrase);
  await page.locator('#btnSend').click();
}
async function respondYes(btn) {
  await btn.click();
  await page.locator('.confirm-dialog [data-confirm="ok"]').click();
  await page.locator('.confirm-dialog').waitFor({state:'hidden'});
}
async function run(){
  fs.mkdirSync(project);fs.mkdirSync(path.join(root,'.lizi'));fs.writeFileSync(a,original);fs.writeFileSync(b,'保留');
  fs.writeFileSync(path.join(project,'index.html'),'<!doctype html><meta charset="utf-8"><title>验收测试</title><button id="save" onclick="document.getElementById(\'result\').textContent=\'已保存\'">保存</button><p id="result">待处理</p>');
  model=http.createServer((req,res)=>fixture(req,res).catch(e=>{issues.push(String(e));res.writeHead(500);res.end('{}');}));
  const port=await startServer(model);
  fs.writeFileSync(path.join(root,'.lizi','config.json'),JSON.stringify({
    active_profile_id:'local-fixture',profiles:[{id:'local-fixture',label:'本机测试模型',provider:'openai',model:'fixture',api_base:'http://127.0.0.1:'+port+'/v1',api_key:'local-fixture-value'}],
    max_steps:12,execution_mode:'ask',sandbox_mode:'os_native',auto_verify_command:'exit 0',repo_map_enabled:false,
    projects:[{id:'fixture',name:'报价演示',path:project}],active_project_id:'fixture'
  }));
  const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>/^(Path|SystemRoot|SystemDrive|TEMP|TMP|HOME|UserProfile|ComSpec|WINDIR|ProgramFiles|ProgramFiles\(x86\)|ProgramW6432|PATHEXT|APPDATA|LOCALAPPDATA)$/i.test(k)));
  for(const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA'])env[key]=root;
  app=spawn(exe,['--workspace',root,'ui','--port','0'],{cwd:root,windowsHide:true,stdio:'ignore',env});
  for(let i=0;i<160;i++){
    try{
      const ep=JSON.parse(fs.readFileSync(path.join(root,'.lizi','studio-endpoint.json'),'utf8'));
      origin='http://127.0.0.1:'+ep.port;
      if((await api('/api/health')).data.ok)break;
    }catch{}
    await nap(80);
  }
  const health=(await api('/api/health')).data;
  assert(health.ok);assert.equal(health.version,'3.0.0');
  browser=await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER||undefined});
  page=await browser.newPage({viewport:{width:1310,height:865}});
  page.setDefaultTimeout(20000);
  page.on('pageerror',e=>issues.push(String(e)));
  await page.route('**/*',r=>r.request().url().startsWith(origin+'/')?r.continue():r.abort());
  await page.goto(origin);await page.locator('#btnProjectTools').waitFor();
  const open=()=>page.locator('#btnProjectTools').click();
  const close=()=>page.locator('#btnCloseSettings').click();
  const tab=async t=>{await page.locator('.modal-nav .mnav-btn[data-stab="'+t+'"]').click();await page.locator('#stab-'+t).waitFor();};
  const byText=(container,text)=>page.locator(container).getByRole('button',{name:text,exact:true});
  const activeApproval=page.locator('.approval-card:not(.resolved):not(.denied) [data-decision="allow_once"]').first();
  await open();
  // The simplified default path prepares reviewable drafts without calling a model.
  const beforeDraft=requests.length;
  await page.locator('#browserTask').fill('核对报价页面保存按钮');
  await page.locator('#browserDraft').click();
  await page.locator('#settingsModal').waitFor({state:'hidden'});
  assert((await page.locator('#promptInput').inputValue()).includes('核对报价页面保存按钮'));
  assert.equal(requests.length,beforeDraft);
  await page.locator('#promptInput').fill('');
  await open();
  await byText('#projectToolsRoot','并行开发').click();
  await page.locator('#parallelTask').fill('分析报价和订单的边界');
  await page.locator('#parallelDraft').click();
  await page.locator('#settingsModal').waitFor({state:'hidden'});
  assert((await page.locator('#promptInput').inputValue()).includes('分析报价和订单的边界'));
  assert.equal(requests.length,beforeDraft);
  await page.locator('#promptInput').fill('');
  await open();
  assert.equal(await page.locator('#browserAdvanced').evaluate(e=>e.open),false);
  await page.locator('#quickCheckEntry').selectOption('index.html');
  await page.locator('#quickBrowserCheck').click();
  const quick=page.locator('#projectToolsRoot .project-quick .lz-evidence');
  await quick.waitFor({timeout:120000});
  assert((await quick.innerText()).includes('页面主体可见'),await quick.innerText());
  await quick.locator('img').scrollIntoViewIfNeeded();
  await page.waitForFunction(()=>document.querySelector('#projectToolsRoot .project-quick .lz-evidence img')?.naturalWidth>0);
  assert.equal(requests.length,beforeDraft);
  assert(!(await api('/api/config')).data.config.browser_checks?.fixture);
  await shot('check-quick');
  console.log('PASS browser and parallel task drafts without model calls, quick page check with screenshot and no automatic check changes');
  await page.locator('#browserAdvanced > summary').click();
  const tips=page.locator('.lz-suggestions');
  await tips.locator('summary').click();
  assert.equal(await tips.locator('select').inputValue(),'index.html');
  await tips.getByRole('button',{name:/窄屏/}).click();
  assert.equal(await page.locator('#projectToolsRoot input[aria-label="宽度"]').inputValue(),'390');
  assert.equal(await page.locator('.lz-check-step select').inputValue(),'assert_visible');
  await tips.locator('summary').click();
  await tips.getByRole('button',{name:/桌面/}).click();
  assert.equal(await page.locator('.lz-check-step').count(),1);
  assert.equal(await page.locator('#projectToolsRoot input[aria-label="宽度"]').inputValue(),'1280');
  console.log('PASS project-specific desktop and narrow checks prefill without running or replacing existing steps');
  const addStep=async(action,locator,text)=>{
    await byText('#projectToolsRoot','添加步骤').click();
    const step=page.locator('.lz-check-step').last();
    await step.locator('select').selectOption(action);
    if(locator)await step.locator('[data-param=selector]').fill(locator);
    if(text)await step.locator('[data-param=text]').fill(text);
  };
  await addStep('click','#save');
  await addStep('assert_text','#result','已保存');
  await addStep('screenshot');
  await shot('check-desktop');
  await page.locator('#saveBrowserCheck').click();
  await page.locator('#projectToolsRoot .lz-ok').filter({hasText:'验收方案已保存'}).waitFor();
  await page.locator('#runBrowserCheck').click();
  const manual=page.locator('#browserAdvanced .lz-evidence');
  await manual.waitFor({timeout:120000});
  assert((await manual.innerText()).includes('检查通过'),await manual.innerText());
  await manual.locator('img').scrollIntoViewIfNeeded();
  await page.waitForFunction(()=>document.querySelector('#browserAdvanced .lz-evidence img')?.naturalWidth>0);
  await shot('check-result');
  await page.setViewportSize({width:390,height:800});
  await page.locator('#checkEntry').scrollIntoViewIfNeeded();
  await shot('check-compact');
  await byText('#projectToolsRoot','关闭自动验收').click();
  await page.locator('#projectToolsRoot .lz-ok').filter({hasText:'已关闭'}).waitFor();
  await page.setViewportSize({width:1310,height:865});
  const fillWorkers=async()=>{
    await byText('#projectToolsRoot','并行开发').click();
    assert.equal(await page.locator('#parallelAdvanced').evaluate(e=>e.open),false);
    await page.locator('#parallelAdvanced > summary').click();
    const workers=page.locator('.lz-workers .lz-list>.lz-panel');
    await workers.nth(0).locator('textarea').fill('分工测试甲 修改单价');
    await workers.nth(0).locator('input[aria-label="可写文件或目录"]').fill('甲.txt');
    await workers.nth(1).locator('textarea').fill('分工测试乙 修改备注');
    await workers.nth(1).locator('input[aria-label="可写文件或目录"]').fill('乙.txt');
  };
  await fillWorkers();
  assert.equal((await api('/api/config')).data.config.execution_mode,'ask');
  await shot('parallel-plan');
  await page.locator('#startParallel').click();
  const pendingCards=page.locator('.approval-card:not(.resolved):not(.denied)');
  const cardFor=(cards,file)=>cards.filter({has:page.locator('.approval-patch-path').filter({hasText:file})});
  const copyApprovals=pendingCards.filter({has:page.locator('.approval-patch-resolved').filter({hasText:'lizi_worker_batch_'})});
  for(const file of ['甲.txt','乙.txt']) {
    const copy=cardFor(copyApprovals,file);
    await copy.waitFor();
    assert.equal(barriers.size,2);
    assert.equal(fs.readFileSync(a,'utf8'),original);
    assert.equal(fs.readFileSync(b,'utf8'),'保留');
    await copy.locator('[data-decision="allow_once"]').click();
  }
  const mergeApprovals=pendingCards.filter({has:page.locator('.approval-patch-source').filter({hasText:'提交的合并内容'})});
  const firstMerge=cardFor(mergeApprovals,'甲.txt');
  await firstMerge.waitFor();
  assert.equal(fs.readFileSync(a,'utf8'),original);assert.equal(fs.readFileSync(b,'utf8'),'保留');
  await firstMerge.locator('.approval-full summary').click();
  assert((await firstMerge.locator('.approval-before').textContent()).includes('18'));
  assert((await firstMerge.locator('.approval-after').textContent()).includes('24'));
  assert.equal(await firstMerge.locator('[data-decision=allow_session]').count(),0);
  if(await page.locator('#btnExpandSidebar').isVisible())await page.locator('#btnExpandSidebar').click();
  await firstMerge.scrollIntoViewIfNeeded();
  await shot('merge-review');
  // A stale project picker cannot switch scope while the suspended user task awaits approval.
  assert.equal((await api('/api/projects/select',{project_id:null})).status,409);
  const pendingSession=page.locator('#sessionList .session-row.active');
  await pendingSession.waitFor();
  const pendingId=await pendingSession.getAttribute('data-sid');
  assert(pendingId);
  await page.locator('#btnNewChat').click();
  await page.locator('#timeline .welcome').waitFor();
  assert.equal(await activeApproval.count(),0);
  await page.locator(`#sessionList .session-row[data-sid="${pendingId}"] .session-title`).click();
  await firstMerge.locator('[data-decision="allow_once"]').click();
  const secondMerge=cardFor(mergeApprovals,'乙.txt');
  await secondMerge.waitFor();
  assert(fs.readFileSync(a,'utf8').includes('24'));
  assert.equal(fs.readFileSync(b,'utf8'),'保留');
  assert.equal(await secondMerge.locator('[data-decision=allow_session]').count(),0);
  await secondMerge.locator('[data-decision=deny]').click();
  await page.locator('.turn-status').filter({hasText:'有修改未合并'}).waitFor();
  await page.locator('#btnSend').waitFor();
  assert.equal(fs.readFileSync(b,'utf8'),'保留');assert.equal(fs.readFileSync(a,'utf8'),proposal);
  await page.locator('details.lz-evidence summary').last().click();
  await page.locator('details.lz-evidence pre').last().filter({hasText:'乙的新内容'}).waitFor();
  await shot('parallel-result');
  console.log('PASS page check saved, clicked, verified with PNG; independent copies overlapped, explicit merge and rejected alternate preserved');

  // One click selects a whole turn and shows its result before committing.
  await page.locator('#btnCheckpointsMenu').click();
  await page.locator('.recovery-open').click();
  const rd=page.locator('.recovery-dialog');
  await rd.locator('.recovery-confirm:enabled').waitFor();
  await rd.locator('.recovery-diff summary').first().click();
  await shot('restore');
  assert((await rd.innerText()).includes('单价 18'));
  await respondYes(rd.locator('.recovery-confirm'));await rd.waitFor({state:'hidden'});
  assert.equal(fs.readFileSync(a,'utf8'),original);
  assert.equal(fs.readFileSync(b,'utf8'),'保留');
  console.log('PASS complete change preview and selective restore from conversation');

  // In Auto the same isolated workers must merge with durable receipts, without
  // waiting for the per-file approval that is mandatory in Ask.
  await page.locator('#btnNewChat').click();
  await page.locator('#btnModeToggle').click();
  await respondYes(page.locator('.pop-mode-item[data-mode="auto"]'));
  await page.locator('#modeLabel').filter({hasText:'自动执行'}).waitFor();
  assert.equal((await api('/api/config')).data.config.execution_mode,'auto');
  barriers.clear();
  await open();
  await fillWorkers();
  await page.locator('#startParallel').click();
  await page.locator('.turn-status[data-outcome="verified"]').waitFor();
  await page.locator('#btnSend').waitFor();
  assert.equal(barriers.size,2);
  assert.equal(fs.readFileSync(a,'utf8'),proposal);
  assert.equal(fs.readFileSync(b,'utf8'),'乙的新内容');
  assert.equal(await page.locator('.approval-card').count(),0);
  const autoSession=page.locator('#sessionList .session-row.active');
  await autoSession.waitFor();
  const autoId=await autoSession.getAttribute('data-sid');
  assert(autoId && autoId!==pendingId);
  const autoEvents=(await api(`/api/sessions/${encodeURIComponent(autoId)}/events`)).data.events.map(e=>e.kind);
  assert(autoEvents.some(e=>e.type==='turn_policy'&&e.mode==='auto'));
  assert(!autoEvents.some(e=>e.type==='tool_approval_requested'));
  assert.deepEqual(autoEvents.filter(e=>e.type==='worker_merge_completed').flatMap(e=>e.merged_files).sort(),['乙.txt','甲.txt'].sort());
  await shot('parallel-auto');
  console.log('PASS Auto merges both isolated proposals without approval and records both merges');

  await page.locator('#btnOpenSettings').click();await tab('security');
  await page.locator('#toggleSandbox').waitFor();
  assert.equal((await api('/api/execution')).data.mode,'os_native');
  assert.equal((await api('/api/execution',{mode:'trusted_local',project_id:'fixture'})).status,400);
  await respondYes(page.locator('#toggleSandbox'));
  await page.locator('#toggleSandbox').filter({hasText:'恢复系统隔离'}).waitFor();
  await shot('guard');
  assert.equal((await api('/api/execution')).data.mode,'trusted_local');
  await page.locator('#toggleSandbox').click();
  await page.locator('#toggleSandbox').filter({hasText:'使用本机'}).waitFor();
  assert.equal((await api('/api/execution')).data.mode,'os_native');
  await tab('memories');
  await page.locator('#memContent').fill('演示项目金额保留两位小数');
  await page.locator('#memScope').selectOption('project');
  await page.locator('#btnAddMemory').click();
  await page.locator('#memoryList').getByText('演示项目金额保留两位小数',{exact:true}).waitFor();
  await shot('memory');
  const reuseText='先按商品编号核对合计，再逐个检查小数位。';
  await page.locator('#memContent').fill(reuseText);
  await page.locator('#memCategory').selectOption('skill');
  await page.locator('#memScope').selectOption('project');
  await page.locator('#btnAddMemory').click();
  const modelCalls=requests.length;
  await page.locator('.knowledge-card').filter({hasText:reuseText}).getByRole('button',{name:'用于当前任务'}).click();
  assert((await page.locator('#promptInput').inputValue()).includes(reuseText));
  assert.equal(requests.length,modelCalls);
  await page.locator('#promptInput').fill('');
  await page.locator('#btnOpenSettings').click();
  console.log('PASS reviewed skill reaches the composer and is not sent without instruction');
  await tab('extensions');
  await page.locator('#stab-extensions [data-stab=channels]').click();
  await page.locator('#stab-channels').waitFor();
  await byText('#channelRoot','添加渠道').click();
  await page.locator('#channelRoot').getByLabel('接入方向').count();
  await shot('channel-form');
  await close();
  await page.locator('#btnOpenJobs').click();
  await page.locator('#stab-jobs').waitFor();
  await page.locator('#jobRoot form input').first().fill('一次本机验收');
  await page.locator('#jobRoot textarea').first().fill('只读检查当前文件');
  await page.locator('#jobRoot form select').first().selectOption('once');
  await page.locator('#jobRoot form button[type="submit"]').click();
  const job=page.locator('#jobRoot article').filter({hasText:'一次本机验收'}).first();
  await job.waitFor();
  await job.getByRole('button',{name:'立即运行'}).click();
  await job.getByRole('button',{name:/详情与历史（1）/}).waitFor();
  await job.getByRole('button',{name:/详情与历史/}).click();
  await job.getByText('执行结束',{exact:true}).waitFor();
  await shot('job-history');
  await close();
  console.log('PASS permission opt-in, new personal/project memory UI and a disposable one-time job with visible result');

  await page.locator('#btnNewChat').click();
  await formSubmit('断点测试');
  await page.waitForTimeout(400);
  await page.locator('#btnAbort').click();
  await page.locator('#resumeInterrupted').waitFor();
  await shot('resume');
  await page.locator('#resumeInterrupted').click();
  await page.locator('.msg-assistant').filter({hasText:'已从原进度继续'}).last().waitFor();
  await page.locator('#btnSend').waitFor();
  assert.equal(await page.locator('.msg-user').count(),1);
  assert.equal(await page.locator('#resumeInterrupted').count(),0);
  console.log('PASS user interrupted a live model request and resumed without duplicating the original prompt');

  await page.locator('#btnNewChat').click();
  await page.locator('#btnModeToggle').click();
  await page.locator('.pop-mode-item[data-mode="ask"]').click();
  await page.locator('#modeLabel').filter({hasText:'每次确认'}).waitFor();
  const made=path.join(project,'command.txt'),removed=path.join(project,'remove-me.txt');
  fs.writeFileSync(removed,'ORIGINAL');
  await formSubmit('审查命令改动');
  await activeApproval.click();
  const pending=page.locator('.approval-command-changes');
  await pending.waitFor();
  assert(!fs.existsSync(made) && fs.existsSync(removed));
  assert.equal(await pending.locator(':scope>details').count(),2);
  assert((await pending.innerText()).includes('删除文件'));
  assert((await pending.textContent()).includes('ORIGINAL'));
  await pending.locator('.approval-full summary').first().click();
  await activeApproval.scrollIntoViewIfNeeded();
  await shot('command-preview');
  await page.setViewportSize({width:390,height:800});
  await activeApproval.scrollIntoViewIfNeeded();
  await shot('command-compact');
  await page.setViewportSize({width:1310,height:865});
  await activeApproval.click();await page.locator('#btnSend').waitFor();
  assert.equal(fs.readFileSync(made,'utf8').trim(),'PUBLISHED');
  assert(!fs.existsSync(removed));
  await page.locator('#btnCheckpointsMenu').click();
  await page.locator('.recovery-open').click();
  await rd.locator('.recovery-confirm:enabled').waitFor();
  await respondYes(rd.locator('.recovery-confirm'));await rd.waitFor({state:'hidden'});
  assert(!fs.existsSync(made));assert.equal(fs.readFileSync(removed,'utf8'),'ORIGINAL');
  console.log('PASS running and publishing required separate approvals; both filesystem changes rewound from the browser');

  const originalConfig=(await api('/api/config')).data.config;
  const other=path.join(root,'备选项目');fs.mkdirSync(other);
  assert.equal((await api('/api/projects',{path:other})).status,200);
  assert.equal((await api('/api/config',originalConfig)).status,409);
  assert.equal((await api('/api/projects/fixture/checks')).status,409);
  assert.equal((await api('/api/chat/stream',{project_id:'fixture',prompt:'stale'})).status,409);
  const staleJob=await api('/api/jobs',{expected_project_id:'fixture',name:'stale',prompt:'read',schedule:{type:'interval',seconds:60}});
  assert(staleJob.status>=400&&staleJob.status<500,JSON.stringify(staleJob));
  assert.equal((await api('/api/jobs')).data.jobs.length,1);
  assert.equal((await api('/api/execution')).data.mode,'os_native');
  assert.deepEqual(issues,[]);
  assert(requests.length>=7);
  console.log('PASS stale project, settings and schedule rejected. No page errors.');
}
run().catch(async e=>{
  console.error(e,issues);
  if(page && !page.isClosed()){
    console.error((await page.locator('body').innerText()).slice(-1300));
    if(shots)await page.screenshot({path:path.join(shots,'failed.png')}).catch(()=>{});
  }
  process.exitCode=1;
}).finally(async()=>{
  if(browser)await browser.close();
  if(app && app.exitCode===null){const finished=once(app,'exit');app.kill();await finished;}
  if(model){model.closeAllConnections();model.close();}
  if(path.dirname(root)===os.tmpdir()&&path.basename(root).startsWith('lizi-workbench-'))fs.rmSync(root,{recursive:true,force:true,maxRetries:8});
});
