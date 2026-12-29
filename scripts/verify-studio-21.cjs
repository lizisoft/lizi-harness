// Exercise Studio preferences through the real UI with a local model fixture.
'use strict';
const assert=require('node:assert/strict');
const {chromium}=require('playwright');
const {spawn}=require('node:child_process');
const {once}=require('node:events');
const fs=require('node:fs'),os=require('node:os'),path=require('node:path'),http=require('node:http');
const bin=fs.realpathSync(process.argv[2]);
const shots=process.argv[3];
const root=fs.mkdtempSync(path.join(os.tmpdir(),'lizi-preferences-'));
const dir=path.join(root,'.lizi'), configFile=path.join(dir,'config.json');
const calls=[], errors=[];
let app, browser, page, model, url;
const delay=ms=>new Promise(resolve=>setTimeout(resolve,ms));
const loc=s=>page.locator(s);
const saved=()=>JSON.parse(fs.readFileSync(configFile,'utf8'));
const shot=async name=>{if(shots)await page.screenshot({path:path.join(shots,name+'.png')});};
const click=s=>loc(s).click();
const tab=t=>click('.modal-nav [data-stab="'+t+'"]');
const close=()=>click('#btnCloseSettings');
const method=m=>click('#modelPreference [data-preference="'+m+'"]');
async function panel(t) {
  await click('#btnOpenSettings');
  if(t!=='general')await tab(t);
  await loc('#stab-'+t).waitFor();
}
async function persist(fn) {
  const response=page.waitForResponse(r=>r.url()===url+'/api/config'&&r.request().method()==='POST');
  await fn();
  const res=await response;
  assert(res.ok(),await res.text());
  await res.finished();
  await page.waitForFunction(()=>!document.querySelector('#replyLanguage:disabled,#startupPage:disabled,#easyMode:disabled,#popMethod[inert],#btnSaveConfig:disabled,#saveModelSettings:disabled,#savePolicy:disabled'));
}
async function chat(text,expectedEffort,expectedModel='everyday') {
  const n=calls.length;
  await loc('#promptInput').fill(text);
  await click('#btnSend');
  await loc('#timeline').getByText('LOCAL-RESPONSE-'+(n+1),{exact:true}).last().waitFor();
  await loc('#btnAbort').waitFor({state:'hidden'});
  assert.equal(calls.length,n+1);
  const call=calls.at(-1);
  assert.equal(call.model,expectedModel);
  assert.equal(call.reasoning_effort,expectedEffort);
  const received=call.messages.filter(m=>m.role==='user').at(-1).content;
  assert(received===text,'latest user message differs, got '+received.length+' of '+text.length+' characters');
  assert(call.messages.some(m=>m.role==='system'&&m.content.includes('Use English for replies by default')));
}
async function serve(req,res) {
  res.setHeader('Content-Type','application/json');
  if(req.method==='GET') {
    assert.equal(req.url,'/v1/models');
    return res.end(JSON.stringify({data:[{id:'text-embedding-fixture'},{id:'everyday'},{id:'wide'}]}));
  }
  assert.equal(req.url,'/v1/chat/completions');
  req.setEncoding('utf8');
  let body='';
  for await(const chunk of req)body+=chunk;
  calls.push(JSON.parse(body));
  res.end(JSON.stringify({choices:[{message:{role:'assistant',content:'LOCAL-RESPONSE-'+calls.length},finish_reason:'stop'}],
    usage:{prompt_tokens:36,completion_tokens:8}}));
}
async function run() {
  if(shots)fs.mkdirSync(shots,{recursive:true});
  model=http.createServer((req,res)=>serve(req,res).catch(e=>{errors.push(String(e));res.writeHead(500);res.end('{}');}));
  model.listen(0,'127.0.0.1');await once(model,'listening');
  fs.mkdirSync(dir);
  const profile={id:'local',label:'演示连接',api_base:'http://127.0.0.1:'+model.address().port+'/v1',
    api_key:'synthetic-credential-only',provider:'openai',model:'everyday',available_models:['everyday','wide','other']};
  const levels=['off','low','medium','high','max'];
  const config={profiles:[profile],active_profile_id:'local',max_cost_usd:1.1,max_steps:35,execution_mode:'ask',
    model_policies:{local:{discovered:{everyday:{reasoning_levels:levels,context_window:12000},
      wide:{reasoning_levels:levels,context_window:120000},other:{reasoning_levels:levels,context_window:180000}}}},
    autonomy:{initial_steps:5,max_parallel_workers:2},reasoning_effort:'high',extra_setting:'preserve-on-upgrade'};
  fs.writeFileSync(configFile,JSON.stringify(config));
  const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>/^(Path|SystemRoot|SystemDrive|TMP|TEMP|ComSpec|WINDIR|PATHEXT|ProgramFiles|ProgramFiles\(x86\))$/i.test(k)));
  for(const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA'])env[key]=root;
  app=spawn(bin,['--workspace',root,'ui','--port','0'],{cwd:root,env,stdio:'ignore',windowsHide:true});
  for(let i=0;i<240;i++){
    try{
      const ep=JSON.parse(fs.readFileSync(path.join(dir,'studio-endpoint.json'),'utf8'));
      url='http://127.0.0.1:'+ep.port;
      if((await fetch(url+'/api/health')).ok)break;
    }catch{}
    await delay(100);
  }
  assert.equal((await(await fetch(url+'/api/health')).json()).version,'3.0.0');
  browser=await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER||undefined});
  page=await browser.newPage({viewport:{width:1280,height:825}});
  page.setDefaultTimeout(12000);
  page.on('pageerror',e=>errors.push(String(e)));
  await page.route('**/*',r=>r.request().url().startsWith(url+'/')?r.continue():r.abort());
  await page.goto(url);
  await page.waitForFunction(()=>document.getElementById('composerModelText').textContent.includes('everyday'));
  await panel('models');
  assert.equal(await loc('#modelPreference [aria-pressed=true]').textContent(),'手动');
  assert.equal(await loc('#manualEffort').inputValue(),'high');
  assert.equal(await loc('#easyCost').inputValue(),'1.1');
  assert.deepEqual(saved(),config);
  await method('auto');
  await loc('#easyCost').fill('0.95');
  await click('#autoModels summary');
  assert.equal(await loc('#candidateList input:checked').count(),0);
  await loc('#candidateList input[value=wide]').check();
  await persist(()=>click('#saveModelSettings'));
  await loc('#modelResult').getByText('已保存，下次提问生效。').waitFor();
  await shot('model-management');
  assert.deepEqual(saved().model_policies.local.auto_models,['wide']);
  assert.equal(saved().model_preference,'auto');
  assert.equal(saved().manual_autonomy,true);
  assert.equal(saved().max_cost_usd,0.95);
  assert.equal(saved().max_steps,35);
  assert.equal(saved().extra_setting,'preserve-on-upgrade');
  assert.equal(saved().profiles.find(p=>p.id==='local').api_key,profile.api_key);
  assert.equal(saved().execution_mode,'ask');
  assert.equal(calls.length,0);
  console.log('PASS 2.0 migration, authorized candidates, saved credentials, manual scheduling and budgets');
  await tab('advanced');
  await click('#stab-advanced [data-stab=policy]');
  await loc('#policyRoot summary').filter({hasText:'调整自主规划'}).click();
  assert(await loc('#manualAutonomy').isChecked());
  await loc('#manualAutonomy').uncheck();
  await persist(()=>click('#savePolicy'));
  await loc('#policyRoot .lz-ok').filter({hasText:'已保存'}).waitFor();
  assert(!saved().manual_autonomy);
  assert.equal(saved().autonomy.max_parallel_workers,2);
  await tab('security');
  await loc('#easyMode').selectOption('auto');
  await loc('.confirm-dialog').getByRole('heading',{name:'开启自动执行'}).waitFor();
  assert.equal(saved().execution_mode,'ask');
  await click('.confirm-dialog [data-confirm="cancel"]');
  await loc('.confirm-dialog').waitFor({state:'hidden'});
  await page.waitForFunction(()=>document.getElementById('easyMode').value==='ask');
  assert.equal(await loc('#easyMode').inputValue(),'ask');
  assert.equal(saved().execution_mode,'ask');
  await loc('#easyMode').selectOption('auto');
  await loc('.confirm-dialog').getByRole('heading',{name:'开启自动执行'}).waitFor();
  assert.equal(saved().execution_mode,'ask');
  await persist(()=>click('.confirm-dialog [data-confirm="ok"]'));
  assert.equal(saved().execution_mode,'auto');
  assert.equal(await loc('#easyMode').inputValue(),'auto');
  await persist(()=>loc('#easyMode').selectOption('ask'));
  assert.equal(saved().execution_mode,'ask');
  assert.equal(await loc('#easyMode').inputValue(),'ask');
  assert.equal(calls.length,0);
  console.log('PASS automatic execution requires explicit confirmation, cancellation preserves Ask, and confirmed choices persist');
  await tab('general');
  await persist(()=>loc('#replyLanguage').selectOption('english'));
  await persist(()=>loc('#startupPage').selectOption('recent'));
  await close();
  assert.equal(saved().reply_language,'english');
  assert.equal(saved().reopen_recent,true);
  await chat('你好','none');
  assert(!await loc('#timeline .turn-status').last().isVisible());
  assert(!await loc('#timeline .mf-stat').last().isVisible());
  await click('#timeline [data-act=usage]');
  assert(await loc('#timeline .mf-stat').last().isVisible());
  assert(await loc('#timeline .usage-summary').last().isVisible());
  await click('#timeline [data-act=usage]');
  await chat('分析问题并设计验证步骤','high');
  await loc('.v2-runtime').last().locator('summary').click();
  await loc('.v2-runtime').last().getByText(/较高推理/).waitFor();
  await shot('model-choice-evidence');
  await page.reload();
  await loc('#timeline').getByText('LOCAL-RESPONSE-2',{exact:true}).last().waitFor();
  assert.equal(calls.length,2,'restoring a session must not replay it');
  assert.equal(await loc('#timeline .v2-runtime').count(),2);
  await click('#btnModelPicker');
  await persist(()=>click('#popMethod [data-preference=deep]'));
  await click('#promptInput');
  await chat('继续','max');
  await panel('models');
  await method('manual');
  await loc('#manualEffort').selectOption('low');
  await persist(()=>click('#saveModelSettings'));
  await loc('#modelResult').getByText('已保存，下次提问生效。').waitFor();
  await close();
  await chat('分析项目','low');
  await click('#btnNewChat');
  await click('#btnModelPicker');
  await persist(()=>click('#popMethod [data-preference=auto]'));
  await click('#promptInput');
  const long='请比较这些材料。'+'测试资料。'.repeat(5000);
  await chat(long,'high','wide');
  assert.equal(saved().model_preference,'auto');
  assert.equal(saved().profiles.find(p=>p.id==='local').model,'everyday');
  console.log('PASS actual UI automatic/deep/manual choices, approved long input routing, English, evidence and session restore');
  const before=calls.length;
  await panel('models');
  await click('#manageConnections');
  await loc('#editModel').fill('unsaved');
  await close();
  await panel('general');
  await persist(()=>loc('#startupPage').selectOption('new'));
  await close();
  assert.equal(saved().profiles.find(p=>p.id==='local').model,'everyday');
  await page.reload();
  await loc('#timeline .welcome').waitFor();
  await panel('models');
  await click('#manageConnections');
  await loc('#editModel').fill('');
  await persist(()=>click('#btnSaveConfig'));
  await loc('#settingsModal').waitFor({state:'hidden'});
  assert.equal(saved().profiles.find(p=>p.id==='local').model,'everyday');
  assert.equal(calls.length,before);
  const live=(await(await fetch(url+'/api/config')).json()).config;
  live.profiles.find(p=>p.id==='local').api_key='second-synthetic-key';
  const rotate=await fetch(url+'/api/config',{method:'POST',headers:{'Content-Type':'application/json',Origin:url},body:JSON.stringify(live)});
  assert.equal(rotate.status,200);
  assert.deepEqual(saved().model_policies.local.auto_models,[]);
  const stale=page.waitForResponse(r=>r.url()===url+'/api/chat/stream');
  await loc('#promptInput').fill('不要发给新连接');
  await click('#btnSend');
  assert.equal((await stale).status(),409);
  await loc('#btnAbort').waitFor({state:'hidden'});
  assert.equal(calls.length,before);
  assert.deepEqual(errors,[]);
  console.log('PASS cancelled connection edit, automatic discovery, credential rotation and stale-tab protection');
}
run().catch(async err=>{
  console.error(err,errors);
  if(page && !page.isClosed())await shot('preferences-failure').catch(()=>{});
  process.exitCode=1;
}).finally(async()=>{
  await browser?.close();
  if(app&&app.exitCode===null){const exit=once(app,'exit');app.kill();await exit;}
  if(model){model.closeAllConnections(); model.close();}
  if(path.dirname(root)===os.tmpdir()&&path.basename(root).startsWith('lizi-preferences-')){
    fs.rmSync(root,{recursive:true,force:true,maxRetries:5});
  }
});
