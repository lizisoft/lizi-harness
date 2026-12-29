// Only loopback and newly created local test files. No actual user configuration or model.
'use strict';
const {chromium}=require('playwright'),fs=require('node:fs'),os=require('node:os'),http=require('node:http'),path=require('node:path');
const {once}=require('node:events'),{spawn}=require('node:child_process'),assert=require('node:assert/strict');
const bin=path.resolve(process.argv[2]),shots=process.argv[3],results=process.argv[4];
const root=fs.mkdtempSync(path.join(os.tmpdir(),'lizi-studio-v2-')),project=path.join(root,'报价模块');
const delay=t=>new Promise(r=>setTimeout(r,t));
const requests=[],issues=[];
let app,browser,page,origin,model;
const loc=selector=>page.locator(selector);
const btn=(container,name)=>loc(container).getByRole('button',{name,exact:true});
const openEntry=async id=>{
  if(await loc('#settingsModal').isVisible())await loc('#btnCloseSettings').click();
  if(!await loc(id).isVisible())await loc('#btnExpandSidebar').click();
  await loc(id).click();
};
const tab=async name=>{
  const section={policy:'advanced',plugins:'extensions',remote:'security',evals:'advanced'}[name];
  const entry={engineering:'#btnProjectTools',library:'#btnOpenLibrary',office:'#btnOpenOffice'}[name];
  if(section){
    await openEntry('#btnOpenSettings');
    await loc('#stab-general').waitFor();
    await loc('.modal-nav .mnav-btn[data-stab="'+section+'"]').click();
    await loc('#stab-'+section+' [data-stab="'+name+'"]').click();
  }else{
    assert(entry,name+' needs an entry point');
    await openEntry(entry);
    if(name==='engineering')await btn('#stab-project','工程分析').click();
  }
  await loc('#stab-'+name).waitFor();
};
const api=async (route,data,status=200)=>{
  const r=await fetch(origin+'/api/'+route,data===undefined?{}:{method:'POST',headers:{'Content-Type':'application/json',Origin:origin},body:JSON.stringify(data)});
  const payload=await r.json();assert.equal(r.status,status,route+'  '+JSON.stringify(payload).slice(0,260));return payload;
};
async function shot(name){
  await delay(135);
  const m=await page.evaluate(()=>({width:innerWidth,all:document.documentElement.scrollWidth,
    overflow:[...document.querySelectorAll('.stab-panel:not(.hidden),.v2-panel .lz-panel,.v2-panel .lz-stack,.modal-nav')].filter(e=>e.clientWidth&&e.scrollWidth>e.clientWidth+3).map(e=>[e.className,e.scrollWidth,e.clientWidth])}));
  assert(m.all<=m.width+2&&!m.overflow.length,name+' '+JSON.stringify(m));
  if(shots)await page.screenshot({path:path.join(shots,name+'.png')});
}
async function start(){
  fs.mkdirSync(project);fs.mkdirSync(path.join(root,'.lizi'));
  fs.writeFileSync(path.join(project,'quote.ts'),'export function quote(price:number) { return price * 2; }\nexport function sale(){return quote(12)}\n');
  fs.writeFileSync(path.join(project,'业务规则.md'),'批量采购报价保留两位小数。订单以确认日期为准。');
  const profile={id:'test',provider:'openai',label:'本机验收',model:'standard',available_models:['standard','engineer','fast','vision'],api_key:'mock-local-for-testing'};
  model=http.createServer(async (req,res)=>{
    try{
      res.setHeader('Content-Type','application/json');
      if(req.method==='GET'){
        assert.equal(req.url,'/v1/models/standard');
        return res.end(JSON.stringify({id:'standard',context_window:256000,max_output_tokens:32000,capabilities:{tools:true,parallel_tools:true,reasoning_levels:['low','high','max']}}));
      }
      assert.equal(req.url,'/v1/chat/completions');let raw='';for await(const chunk of req)raw+=chunk;
      const body=JSON.parse(raw);requests.push(body);
      const prior=body.messages.some(m=>m.role==='tool'&&m.tool_call_id==='plan-one');
      const tool={id:'plan-one',type:'function',function:{name:'update_task_plan',arguments:JSON.stringify({goal:'核对单价',steps:[{id:'1',task:'核对报价单的金额与精度',status:'in_progress'}]})}};
      const msg=prior?{role:'assistant',content:'已登记本机测试计划'}:{role:'assistant',content:'',tool_calls:[tool]};
      res.end(JSON.stringify({choices:[{message:msg,finish_reason:prior?'stop':'tool_calls'}],usage:{prompt_tokens:15,completion_tokens:6}}));
    }catch(e){issues.push(String(e));res.writeHead(500);res.end('{}');}
  });
  model.listen(0,'127.0.0.1');await once(model,'listening');
  profile.api_base='http://127.0.0.1:'+model.address().port+'/v1';
  fs.writeFileSync(path.join(root,'.lizi','config.json'),JSON.stringify({
    active_profile_id:'test',max_steps:20,profiles:[profile],execution_mode:'ask',active_project_id:'demo',projects:[{id:'demo',name:'报价单演示',path:project}]
  }));
  const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>/^(Path|SystemRoot|SystemDrive|TMP|TEMP|ComSpec|WINDIR|PATHEXT|ProgramFiles|ProgramFiles\(x86\))$/i.test(k)));
  for(const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA'])env[key]=root;
  app=spawn(bin,['--workspace',root,'ui','--port','0'],{env,cwd:root,stdio:'ignore',windowsHide:true});
  for(let i=0;i<140;i++){
    try{const ep=JSON.parse(fs.readFileSync(path.join(root,'.lizi','studio-endpoint.json'),'utf8'));origin='http://127.0.0.1:'+ep.port;if((await api('health')).version==='3.0.0')break;}catch{}await delay(100);
  }
  assert.equal((await api('health')).version,'3.0.0');
  browser=await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER||undefined});
  page=await browser.newPage({viewport:{width:1360,height:900}});
  await page.route('**/*',r=>r.request().url().startsWith(origin+'/')?r.continue():r.abort());
  page.on('pageerror',err=>issues.push(String(err)));page.setDefaultTimeout(12000);
  await page.goto(origin);await loc('#btnProjectTools').waitFor();
  await tab('policy');
  await btn('#policyRoot','读取服务商声明').click();
  await loc('#policyRoot .lz-help').filter({hasText:'256,000'}).waitFor();
  await loc('#capsContext').fill('360000');
  await loc('#policySteps').fill('36');
  await loc('#policyRoot summary').filter({hasText:'同一服务商'}).click();
  await loc('#routeEnabled').check();await loc('#route-project').fill('engineer');await loc('#route-worker').fill('fast');
  await loc('#savePolicy').click();await loc('#policyRoot .lz-ok').filter({hasText:'已保存'}).waitFor();
  const config=(await api('config')).config;
  assert.equal(config.max_steps,36);assert.equal(config.model_policies.test.discovered.standard.context_window,256000);
  assert.equal(config.model_policies.test.overrides.standard.context_window,360000);
  assert.equal(config.model_policies.test.routing.worker,'fast');assert(!JSON.stringify(config).includes(profile.api_key));
  await shot('policy');await loc('#btnCloseSettings').click();await loc('#promptInput').fill('建立核对计划');
  await loc('#btnSend').click();await loc('.v2-plan').waitFor();await loc('#btnSend').waitFor();
  assert.equal(requests.length,2);assert(requests.every(r=>r.model==='engineer'));assert((await loc('.v2-runtime').textContent()).includes('fast'));
  assert((await loc('.v2-plan').textContent()).includes('核对单价'));await shot('plan');
  console.log('PASS model metadata, override, opt-in model routing, real execution settings, durable plan');
  await tab('engineering');
  await loc('.engineering-form input').fill('quote');await btn('#engineeringRoot','查询').click();
  await loc('.engineering-result').first().waitFor();assert((await loc('#engineeringRoot').innerText()).includes('quote.ts'));
  await shot('engineering');
  await tab('library');
  await loc('#libraryRoot input[placeholder*="合同"]').fill('业务规则.md');await btn('#libraryRoot','导入或刷新索引').click();
  await loc('#libraryRoot .lib-notice').filter({hasText:'已更新 1'}).waitFor();
  await loc('#libraryRoot input[placeholder*="关键词"]').fill('批量采购报价');await btn('#libraryRoot','检索').click();
  await loc('.lib-cite').first().waitFor();assert((await loc('#libraryRoot').innerText()).includes('两位小数'));
  await shot('library');
  await tab('plugins');await btn('#extensionsRoot','加载 SDK 示例').click();
  await btn('#extensionsRoot','确认安装').click();await btn('#extensionsRoot','启用').first().waitFor();
  await shot('extensions');
  await tab('remote');await loc('#remoteRoot h3').filter({hasText:'新建配对'}).waitFor();await shot('remote');
  if(results){
    await tab('evals');await loc('#evalsRoot input[type=file]').setInputFiles(results);
    await loc('#evalsRoot .evals-pair-summary').first().click();
    await loc('#evalsRoot .evals-result').first().waitFor();await shot('evals');
  }
  console.log('PASS code query, document import and citation, SDK import, unpaired remote view'+(results?', real paired report import':''));
  await tab('office');await loc('#officeAction').selectOption('create');
  await loc('#officeTitle').fill('样品报价单');await loc('#officeBody').fill('# 采购说明\n单价 18 元，数量 50 件。');
  await loc('#officeOutput').fill('报价单.docx');await btn('#officeRoot','预览修改').click();
  const file=path.join(project,'报价单.docx');await loc('#officeConfirm').waitFor();assert(!fs.existsSync(file));await shot('office-preview');
  await btn('#officeRoot','取消').click();await loc('#officeRoot .lz-ok').filter({hasText:'已取消'}).waitFor();
  assert(!fs.existsSync(file));await btn('#officeRoot','预览修改').click();await loc('#officeConfirm').click();
  await btn('#officeRoot','查看记录与恢复').waitFor();assert(fs.existsSync(file));const original=fs.readFileSync(file);
  await loc('#officeAction').selectOption('read');await loc('#officeInput').fill('报价单.docx');
  await btn('#officeRoot','查看文档').click();await loc('#officeRoot td').filter({hasText:'单价 18'}).waitFor();
  await loc('#officeAction').selectOption('edit');await loc('#officeParagraph').fill('3');await loc('#officeFind').fill('18');await loc('#officeReplace').fill('24');
  await loc('#officeOutput').fill('报价单修订.docx');await btn('#officeRoot','预览修改').click();await loc('#officeConfirm').click();
  await btn('#officeRoot','查看记录与恢复').waitFor();assert.deepEqual(fs.readFileSync(file),original);
  const revised=path.join(project,'报价单修订.docx');assert(fs.existsSync(revised));
  const receipt=await api('office/read',{project_id:'demo',path:'报价单修订.docx'});
  assert(receipt.document.paragraphs[2].text.includes('24'));
  await btn('#officeRoot','查看记录与恢复').click();await loc('#btnCheckpointsMenu').click();await loc('.recovery-open').click();
  await loc('.recovery-confirm:enabled').click();
  await loc('.confirm-dialog [data-confirm="ok"]').click();
  await loc('.recovery-dialog').waitFor({state:'hidden'});
  assert(!fs.existsSync(revised));assert.deepEqual(fs.readFileSync(file),original);
  const preview=await api('office/preview',{project_id:'demo',operation:'office_compose',arguments:{sources:['报价单.docx'],path:'汇总.xlsx'}});
  const confirm={project_id:'demo',confirm:true,review_id:preview.review_id};
  await api('office/commit',confirm);await api('office/commit',confirm,409);
  const stale=await api('office/preview',{project_id:'demo',operation:'office_compose',arguments:{sources:['报价单.docx'],path:'汇总过期.xlsx'}});
  fs.writeFileSync(file,'manual');await api('office/commit',{...confirm,review_id:stale.review_id},409);
  assert(!fs.existsSync(path.join(project,'汇总过期.xlsx')));fs.writeFileSync(file,original);
  assert.equal(requests.length,2);
  console.log('PASS local Office preview, denial, create, inspect, copy edit, rollback, composition, duplicate and manual-change protection');
  await page.setViewportSize({width:390,height:800});
  await loc('#btnExpandSidebar').waitFor();
  for(const id of ['policy','plugins','office','library','engineering','remote','evals']){
    await tab(id);await shot(id+'-narrow');
  }
  await page.setViewportSize({width:1360,height:900});
  const resp=await api('engineering/drafts',{project_id:'demo',path:'quote.ts',start_line:1,end_line:1,selection:'export function quote(price:number) { return price * 2; }',task:'核对报价函数'});
  await page.goto(origin+'/?liziDraft='+encodeURIComponent(resp.draft_id)+'&projectId=demo');
  await page.waitForFunction(()=>document.querySelector('#promptInput')?.value.includes('核对报价函数'));
  assert.equal(requests.length,2);assert(!page.url().includes('liziDraft='));
  assert.deepEqual(issues,[]);console.log('PASS 390px project panels and one-time IDE draft, no implicit model calls or JS errors');
}
start().catch(async error=>{
  console.error(error,issues);
  if(page&&!page.isClosed()){console.error((await page.locator('body').innerText()).slice(-1250));if(shots)await page.screenshot({path:path.join(shots,'failed.png')}).catch(()=>{});}
  process.exitCode=1;
}).finally(async()=>{
  if(browser)await browser.close();
  if(app && app.exitCode===null){const end=once(app,'exit');app.kill();await end;}
  if(model){model.closeAllConnections();model.close();}
  if(path.dirname(root)===os.tmpdir()&&path.basename(root).startsWith('lizi-studio-v2-'))fs.rmSync(root,{recursive:true,force:true,maxRetries:5});
});
