// Use only a disposable Studio and synthetic provider responses.
const {chromium}=require('playwright');
const assert=require('node:assert/strict'), fs=require('node:fs'), os=require('node:os');
const path=require('node:path'), net=require('node:net'), {once}=require('node:events');
const {spawn}=require('node:child_process');
const bin=path.resolve(process.argv[2]), shots=process.argv[3];
const root=fs.mkdtempSync(path.join(os.tmpdir(),'lizi-first-use-'));
const project=path.join(root,'中文目录 '+ '项目'.repeat(16));
const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>/^(Path|SystemRoot|SystemDrive|TEMP|TMP|HOME|UserProfile|ComSpec|WINDIR|ProgramFiles|PATHEXT)$/i.test(k)));
for(const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA'])env[key]=root;
let server,browser,page;
const errors=[];
const delay=t=>new Promise(r=>setTimeout(r,t));
async function shot(name){
  await delay(180);
  const sizes=await page.evaluate(()=>[document.documentElement.scrollWidth,innerWidth]);
  assert(sizes[0]<=sizes[1]+1,name+' page overflow '+sizes);
  if(shots)await page.screenshot({path:path.join(shots,name+'.png')});
}
async function switchTheme(theme){
  if(await page.evaluate(()=>document.documentElement.dataset.theme)===theme)return;
  const wasCollapsed=await page.locator('#btnExpandSidebar').isVisible();
  if(wasCollapsed)await page.locator('#btnExpandSidebar').click();
  const saved=page.waitForResponse(r=>r.url().endsWith('/api/config')&&r.request().method()==='POST');
  await page.locator('#btnToggleTheme').click();
  assert((await saved).ok());
  await page.waitForFunction(t=>document.documentElement.dataset.theme===t,theme);
  if(wasCollapsed)await page.locator('#btnCollapseSidebar').click();
}
const groups={general:[],models:['connections'],memories:[],extensions:['plugins','mcp','channels'],security:['remote'],advanced:['policy','runtime','evals']};
async function panelShot(t,w,theme){
  const panel=page.locator('#stab-'+t);
  await panel.waitFor();
  assert.deepEqual(await page.locator('.stab-panel:visible').evaluateAll(p=>p.map(e=>e.id)),['stab-'+t]);
  await shot(t+'-'+w+'-'+theme);
  const d=await panel.evaluate(e=>e.scrollWidth-e.clientWidth);
  assert(d<=2,t+' panel overflow '+w+' '+d);
  const overflow=await page.locator('.modal-nav:visible').evaluateAll(nodes=>nodes.map(e=>e.scrollWidth-e.clientWidth));
  assert(overflow.every(n=>n<=2),t+' navigation overflow '+w+' '+overflow);
}
async function test(){
  fs.mkdirSync(project);
  fs.writeFileSync(path.join(project,'bug.txt'),'STATUS=BROKEN\nSTATUS=BROKEN\n');
  const n=net.createServer();n.listen(0,'127.0.0.1');await once(n,'listening');
  const port=n.address().port;await new Promise(r=>n.close(r));
  const host='http://127.0.0.1:'+port;
  server=spawn(bin,['--workspace',root,'ui','--port',String(port)],{cwd:root,windowsHide:true,stdio:'ignore',env});
  let info;
  for(let i=0;i<120;i++){
    try{info=await (await fetch(host+'/api/health')).json(); if(info.ok)break;}catch(_){}
    await delay(90);
  }
  assert.equal(info.service,'lizi-studio');assert.equal(info.version,'2.1.0');
  browser=await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER||undefined});
  page=await browser.newPage({viewport:{width:1280,height:825}});
  page.setDefaultTimeout(6500);
  page.on('pageerror',e=>errors.push(String(e)));
  let attempts=0, discoveries=0,verified=false;
  await page.route('**/*',async route=>{
    const u=new URL(route.request().url());
    if(u.origin!==host)return route.abort();
    if(u.pathname==='/api/config/models'){
      discoveries++;
      return route.fulfill({json:{ok:true,models:['embedding-001','deepseek-flash','deepseek-v4-pro']}});
    }
    if(u.pathname==='/api/config/test'){
      attempts++;
      assert.equal(route.request().postDataJSON().profile.model,'deepseek-flash');
      if(attempts===1)return route.fulfill({status:401,json:{error:'Unauthorized 401'}});
      verified=true;
      return route.fulfill({json:{ok:true,model:'deepseek-flash',reply:'OK',latency_ms:20}});
    }
    if(verified && u.pathname.includes('chat/stream'))return route.abort();
    return route.continue();
  });
  const select=page.locator('#onboardingProvider');
  await page.goto(host);
  await select.waitFor();
  const choices = await select.locator('option').evaluateAll(opts => opts.map(o=>o.value));
  for(const id of ['deepseek','openai','anthropic','gemini','dashscope','openrouter','ollama'])assert(choices.includes(id),id);
  await shot('welcome');
  await select.selectOption('ollama');
  assert(!await page.locator('#onboardingKey').isVisible());
  await select.selectOption('deepseek');
  for(const [w,theme] of [[390,'dark'],[390,'light'],[1280,'dark'],[1280,'light']]){
    await page.setViewportSize({width:w,height:w<600?780:825});
    if(w<600)await page.locator('#btnExpandSidebar').waitFor();
    await switchTheme(theme);
    await shot('welcome-'+w+'-'+theme);
    if(!await page.locator('#btnOpenSettings').isVisible()) await page.locator('#btnExpandSidebar').click();
    await page.locator('#btnOpenSettings').click();
    await page.locator('#stab-general').waitFor();
    const nav=page.locator('.modal-nav .mnav-btn[data-stab]');
    assert.deepEqual(await nav.evaluateAll(nodes=>nodes.map(e=>e.dataset.stab)),Object.keys(groups));
    assert.equal(await page.locator('.modal-nav .mnav-btn.active').getAttribute('data-stab'),'general');
    for(const [category,children] of Object.entries(groups)){
      const item=page.locator('.modal-nav .mnav-btn[data-stab="'+category+'"]');
      await item.click();
      await panelShot(category,w,theme);
      for(const child of children){
        await item.click();
        await page.locator('#stab-'+category+' [data-stab="'+child+'"]').click();
        await panelShot(child,w,theme);
        await page.locator('#settingsBack').click();
        await page.locator('#stab-'+category).waitFor();
        assert.equal(await page.locator('.modal-nav .mnav-btn.active').getAttribute('data-stab'),category);
      }
    }
    await page.locator('.modal-nav .mnav-btn[data-stab="general"]').click();
    assert.equal(await page.locator('#stab-general .theme-card.active').getAttribute('data-set-theme'),theme);
    await page.locator('#stab-general #settingsDetailCards').waitFor();
    await page.locator('#btnCloseSettings').click();
    if(w<600)await page.locator('#btnCollapseSidebar').click();
  }
  console.log('PASS welcome provider choices + 56 light/dark narrow/desktop settings views through six top-level categories and eight subpages');
  await page.locator('.model-onboarding-offline').click();
  await select.waitFor({state:'hidden'});
  await page.reload();await page.locator('.model-onboarding-reopen').waitFor();
  assert(!await select.isVisible());
  const cfg=await (await fetch(host+'/api/config')).json();
  const post=async (url,data)=>{
    const response=await fetch(host+url,{method:'POST',body:JSON.stringify(data),headers:{Origin:host,'Content-Type':'application/json'}});
    assert(response.ok,url+' '+response.status);
    return response.json();
  };
  await post('/api/config',{...cfg.config,output_detail:'concise',reasoning_effort:'medium'});
  await page.reload();
  // Simulate the OS selection only. Registration and switching use the real local service.
  let picked = false;
  await page.route('**/api/projects/pick',async route=>{
    assert.equal(route.request().method(),'POST');
    if(!picked){picked=true;return route.fulfill({json:{cancelled:true}});}
    return route.fulfill({json:await post('/api/projects',{name:'临时演示',path:project})});
  });
  if(await page.locator('#btnExpandSidebar').isVisible())await page.locator('#btnExpandSidebar').click();
  await page.locator('#btnAddProject').click();
  await page.waitForFunction(()=>!document.getElementById('btnAddProject').disabled);
  assert(picked && !await page.locator('#btnExitProject').isVisible());
  await page.locator('#btnAddProject').click();
  await page.locator('#btnExitProject').waitFor();
  console.log('PASS project button, simulated picker cancellation and selection, real project registration');
  // Navigate standalone workspaces through their own entry points, never through settings.
  for(const [w,theme] of [[390,'dark'],[390,'light'],[1280,'dark'],[1280,'light']]){
    await page.setViewportSize({width:w,height:w<600?780:825});
    if(w<600)await page.locator('#btnExpandSidebar').waitFor();
    await switchTheme(theme);
    for(const [id,entry] of [['jobs','#btnOpenJobs'],['library','#btnOpenLibrary'],['office','#btnOpenOffice'],['project','#btnProjectTools']]){
      if(!await page.locator(entry).isVisible())await page.locator('#btnExpandSidebar').click();
      await page.locator(entry).click();
      await panelShot(id,w,theme);
      if(id==='project'){
        await page.locator('#stab-project').getByRole('button',{name:'工程分析',exact:true}).click();
        await panelShot('engineering',w,theme);
        await page.locator('#settingsBack').click();
        await page.locator('#stab-project').waitFor();
      }
      await page.locator('#btnCloseSettings').click();
    }
    if(!await page.locator('#btnOpenSettings').isVisible())await page.locator('#btnExpandSidebar').click();
    await page.locator('#btnOpenSettings').click();
    await page.locator('#stab-general').waitFor();
    await page.locator('#btnCloseSettings').click();
    if(w<600 && await page.locator('#btnCollapseSidebar').isVisible())await page.locator('#btnCollapseSidebar').click();
  }
  console.log('PASS 20 light/dark narrow/desktop standalone views and settings reopens to General');
  await page.locator('#btnModeToggle').waitFor();
  await page.locator('#promptInput').fill('Inspect bug.txt and fix the status defect.');
  await page.locator('#btnSend').click();
  await page.locator('[data-decision="allow_once"]').waitFor();
  assert.equal(await page.locator('.process-group .approval-card').count(),0);
  await shot('approval');
  await page.locator('[data-decision="allow_once"]').click();
  await page.locator('.process-group.failed .process-failure').first().waitFor();
  await page.locator('.turn-status').last().waitFor({state:'attached'});
  assert.equal(await page.locator('.process-group').count(),1);
  for (const [w,theme] of [[390,'dark'],[1280,'light']]){
    await page.setViewportSize({width:w,height:810});
    if(w<600)await page.locator('#btnExpandSidebar').waitFor();
    await switchTheme(theme);
    await shot('failure-'+theme);
    await page.locator('#btnGitDiff').click();await page.locator('#gitDrawer').waitFor();
    await shot('git-'+theme);
    await page.locator('#btnCloseGitDrawer').click();
  }
  console.log('PASS offline, real approval outside group, visible failure and Git drawer');
  await page.locator('#btnExitProject').click();
  await page.locator('#btnExitProject').waitFor({state:'hidden'});
  await page.locator('.model-onboarding-reopen').click();
  await select.selectOption('deepseek');
  await page.locator('#onboardingKey').fill('synthetic-fixture-only');
  await page.locator('.model-onboarding-submit').click();
  await page.locator('#onboardingStatus.is-error').waitFor();
  assert.equal((await (await fetch(host+'/api/config')).json()).config.active_profile_id,'mock');
  await page.locator('.model-onboarding-submit').click();
  await select.waitFor({state:'hidden'});
  const saved=(await (await fetch(host+'/api/config')).json()).config;
  assert.equal(saved.active_profile_id,'deepseek');
  assert.equal(saved.profiles.find(p=>p.id==='deepseek').model,'deepseek-flash');
  assert(!JSON.stringify(saved).includes('synthetic-fixture-only'));
  await page.reload();await page.waitForFunction(()=>document.getElementById('composerModelText').textContent.includes('deepseek-flash'));
  assert(!await select.isVisible());assert(verified && discoveries>0);
  assert.deepEqual(errors,[]);
  console.log('PASS simulated rejection then successful onboarding, masked persistence and no re-prompt');
}
test().catch(async e=>{
  console.error(e,errors);
  if(page&&shots)await page.screenshot({path:path.join(shots,'first-use-fail.png')}).catch(()=>{});
  process.exitCode=1;
}).finally(async()=>{
  if(browser)await browser.close();
  if(server&&server.exitCode===null){const done=once(server,'exit');server.kill();await done;}
  if(path.dirname(root)===os.tmpdir()&&path.basename(root).startsWith('lizi-first-use-'))
    fs.rmSync(root,{recursive:true,force:true,maxRetries:5});
});
