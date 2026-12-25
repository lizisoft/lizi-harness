// Real local browser checks with an isolated project and a synthetic model endpoint.
'use strict';
const {chromium}=require('playwright');
const assert=require('node:assert/strict');
const fs=require('node:fs'),path=require('node:path'),os=require('node:os'),http=require('node:http');
const {once}=require('node:events'),{spawn}=require('node:child_process');

const bin=path.resolve(process.argv[2]),shots=process.argv[3];
if(shots)fs.mkdirSync(shots,{recursive:true});
const parent=fs.realpathSync(process.env.LIZI_TEST_ROOT||os.tmpdir());
const root=fs.mkdtempSync(path.join(parent,'lizi-project-easy-'));
const project=path.join(root,'演示项目'),emptyProject=path.join(root,'无静态页面');
const savedCheck={path:'index.html',width:390,height:844,steps:[{action:'assert_text',text:'页面测试'}]};
const browserRequests=[],modelRequests=[],otherWrites=[],errors=[];
let app,browser,page,origin,model;
const wait=ms=>new Promise(resolve=>setTimeout(resolve,ms));
const loc=selector=>page.locator(selector);
const openTools=async()=>{await loc('#btnProjectTools').click();await loc('#projectToolsRoot').waitFor();};
const closeTools=()=>loc('#btnCloseSettings').click();

async function api(endpoint,body){
  const res=await fetch(origin+endpoint,body===undefined?{}:{method:'POST',headers:{Origin:origin,'Content-Type':'application/json'},body:JSON.stringify(body)});
  const json=await res.json();assert(res.ok,endpoint+' '+JSON.stringify(json));return json;
}
async function checkLayout(name){
  const sizes=await loc('#projectToolsRoot').evaluate(root=>({
    viewport:innerWidth,documentWidth:document.documentElement.scrollWidth,
    overflowing:[root,...root.querySelectorAll('.project-task,.project-quick,.project-advanced,.lz-panel')]
      .filter(e=>e.clientWidth&&e.scrollWidth>e.clientWidth+3)
      .map(e=>[e.className,e.scrollWidth,e.clientWidth])
  }));
  assert(sizes.documentWidth<=sizes.viewport+2&&!sizes.overflowing.length,name+' '+JSON.stringify(sizes));
  if(shots)await page.screenshot({path:path.join(shots,name+'.png')});
}
async function start(){
  fs.mkdirSync(project);fs.mkdirSync(emptyProject);fs.mkdirSync(path.join(root,'.lizi'));
  fs.writeFileSync(path.join(project,'index.html'),'<!doctype html><meta charset="utf-8"><h1>页面测试</h1><p>这是一个本机的合成验收页面。</p>');
  fs.writeFileSync(path.join(project,'hidden.html'),'<!doctype html><meta charset="utf-8"><style>body{display:none}</style><p>不可见</p>');
  fs.writeFileSync(path.join(emptyProject,'package.json'),JSON.stringify({scripts:{test:'node -e "require(\'fs\').writeFileSync(\'unexpected-run.txt\',\'1\')"'}}));
  model=http.createServer((req,res)=>{modelRequests.push(req.url);res.writeHead(500,{'Content-Type':'application/json'});res.end('{}');});
  model.listen(0,'127.0.0.1');await once(model,'listening');
  const profile={id:'synthetic',label:'本机验收',provider:'openai',model:'fixture',api_key:'synthetic-test-key',api_base:'http://127.0.0.1:'+model.address().port+'/v1'};
  fs.writeFileSync(path.join(root,'.lizi','config.json'),JSON.stringify({
    profiles:[profile],active_profile_id:profile.id,max_steps:12,execution_mode:'ask',sandbox_mode:'os_native',
    active_project_id:'fixture',projects:[{id:'fixture',name:'演示项目',path:project},{id:'empty',name:'无静态页面',path:emptyProject}],
    browser_checks:{fixture:savedCheck}
  }));
  const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>/^(Path|SystemRoot|SystemDrive|TMP|TEMP|ComSpec|WINDIR|PATHEXT|ProgramFiles|ProgramFiles\(x86\))$/i.test(k)));
  for(const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA'])env[key]=root;
  app=spawn(bin,['--workspace',root,'ui','--port','0'],{cwd:root,env,stdio:'ignore',windowsHide:true});
  for(let i=0;i<180;i++){
    try{
      const ep=JSON.parse(fs.readFileSync(path.join(root,'.lizi','studio-endpoint.json'),'utf8'));
      origin='http://127.0.0.1:'+ep.port;if((await api('/api/health')).ok)break;
    }catch{}
    await wait(80);
  }
  assert((await api('/api/health')).ok);
  browser=await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER||undefined});
  page=await browser.newPage({viewport:{width:1320,height:860}});
  page.setDefaultTimeout(15000);page.on('pageerror',e=>errors.push(String(e)));
  await page.route('**/*',route=>{
    const req=route.request(),url=req.url();
    if(!url.startsWith(origin+'/'))return route.abort();
    if(req.method()==='POST'){
      if(url===origin+'/api/browser/run')browserRequests.push(req.postDataJSON());
      else if(url===origin+'/api/engineering/query') otherWrites.push(req.postDataJSON());
      else otherWrites.push(new URL(url).pathname);
    }
    return route.continue();
  });
  await page.goto(origin);await loc('#btnProjectTools').waitFor();await openTools();
  assert(await loc('#browserTask').isVisible());assert(!await loc('#checkEntry').isVisible());
  assert(!await loc('#browserAdvanced').evaluate(e=>e.open));
  await loc('#quickBrowserCheck:enabled').waitFor();assert.equal(await loc('#quickCheckEntry').inputValue(),'index.html');
  assert.equal(browserRequests.length,0);assert.deepEqual(modelRequests,[]);assert.deepEqual(otherWrites,[]);
  await checkLayout('project-easy-browser');

  await loc('#browserDraft').click();await loc('#projectToolsRoot .lz-error').filter({hasText:'请先填写'}).waitFor();
  await loc('#browserTask').fill('验证报价页能否搜索和保存');
  await loc('#browserDraft').click();await loc('#settingsModal').waitFor({state:'hidden'});
  const draft=await loc('#promptInput').inputValue();assert(draft.includes('验证报价页能否搜索和保存')&&draft.includes('自主确定检查步骤'));
  assert.deepEqual(otherWrites,[]);assert.deepEqual(modelRequests,[]);assert.equal(browserRequests.length,0);
  await loc('#promptInput').fill('已有草稿');await openTools();
  await loc('#quickBrowserCheck:enabled').click();
  const result=loc('#projectToolsRoot .project-quick .lz-evidence');
  await result.waitFor({timeout:120000});
  assert((await result.innerText()).includes('页面主体可见'),await result.innerText());
  await page.waitForFunction(()=>document.querySelector('#projectToolsRoot .project-quick .lz-evidence img')?.naturalWidth>0);
  assert.deepEqual(browserRequests,[{project_id:'fixture',confirmed_preview:false,request:{path:'index.html',width:1280,height:800,steps:[{action:'assert_visible',selector:'body'}]}}]);
  assert.equal(await loc('#promptInput').inputValue(),'已有草稿');
  await checkLayout('project-easy-quick-pass');

  await loc('#quickCheckEntry').selectOption('hidden.html');await loc('#quickBrowserCheck').click();
  await result.locator('.lz-status.bad').waitFor({timeout:120000});
  assert((await result.innerText()).includes('未通过'));assert.equal(browserRequests.length,2);
  assert.equal(browserRequests[1].request.path,'hidden.html');await checkLayout('project-easy-quick-fail');
  await loc('#browserAdvanced > summary').click();
  assert(await loc('#checkEntry').isVisible());assert.equal(await loc('#checkEntry').inputValue(),'index.html');
  assert.equal(await loc('#projectToolsRoot input[aria-label="宽度"]').inputValue(),'390');
  assert.equal(await loc('.lz-check-step select').inputValue(),'assert_text');
  assert.equal(await loc('.lz-check-step [data-param="text"]').inputValue(),'页面测试');
  assert(await loc('#saveBrowserCheck').isVisible());assert(await loc('#runBrowserCheck').isVisible());
  const persisted=(await api('/api/config')).config.browser_checks.fixture;
  assert.equal(persisted.path,savedCheck.path);assert.equal(persisted.width,savedCheck.width);
  assert.equal(persisted.steps[0].text,savedCheck.steps[0].text);assert.equal(browserRequests.length,2);

  await loc('#projectToolsRoot').getByRole('button',{name:'并行开发',exact:true}).click();
  assert(await loc('#parallelTask').isVisible());assert(!await loc('#startParallel').isVisible());
  await loc('#parallelTask').fill('完成批量报价和表单校验');await loc('#parallelDraft').click();
  await loc('#settingsModal').waitFor({state:'hidden'});
  const parallelDraft=await loc('#promptInput').inputValue();
  assert(parallelDraft.startsWith('已有草稿')&&parallelDraft.includes('完成批量报价和表单校验')&&parallelDraft.includes('直接处理还是并行分工'));
  assert.deepEqual(modelRequests,[]);assert.deepEqual(otherWrites,[]);assert.equal(browserRequests.length,2);
  await openTools();await loc('#projectToolsRoot').getByRole('button',{name:'并行开发',exact:true}).click();
  await loc('#parallelAdvanced > summary').click();assert(await loc('#startParallel').isVisible());
  assert.equal(await loc('.lz-workers .lz-list > .lz-panel').count(),2);
  assert(!await loc('.lz-workers input[aria-label="角色"]').first().isVisible());
  await loc('.lz-workers .lz-panel summary').first().click();assert(await loc('.lz-workers input[aria-label="角色"]').first().isVisible());
  await checkLayout('project-easy-parallel-advanced');

  assert.deepEqual(otherWrites,[]);
  for(const [label,tab] of [['工程分析','engineering'],['办公文档','office'],['知识库','library'],['插件与角色','plugins']]){
    await loc('#projectToolsRoot').getByRole('button',{name:label,exact:true}).click();
    await loc('#stab-'+tab).waitFor();
    await closeTools();await openTools();
  }
  for(const theme of ['light','dark']){
    await page.setViewportSize({width:390,height:780});await page.evaluate(t=>document.documentElement.dataset.theme=t,theme);
    await checkLayout('project-easy-browser-narrow-'+theme);
    await loc('#projectToolsRoot').getByRole('button',{name:'并行开发',exact:true}).click();
    await checkLayout('project-easy-parallel-narrow-'+theme);
    await loc('#projectToolsRoot').getByRole('button',{name:'页面验收',exact:true}).click();
  }
  await closeTools();await api('/api/projects/select',{project_id:'empty'});await page.reload();
  await loc('#btnProjectTools').waitFor();await openTools();
  await loc('#projectToolsRoot .project-quick').getByText(/暂未找到 HTML/).waitFor();
  assert(await loc('#quickBrowserCheck').isDisabled());assert(await loc('#browserTask').isVisible());
  assert(!fs.existsSync(path.join(emptyProject,'unexpected-run.txt')));
  assert.deepEqual(modelRequests,[]);assert.deepEqual(otherWrites,[{project_id:'fixture',request:{operation:'index',query:'',force:false,limit:80}}]);assert.deepEqual(errors,[]);
  console.log('PASS project defaults, draft-only handoff, local quick-check success/failure, preserved manual settings and links, empty-project handling and narrow themes');
}
start().catch(async e=>{
  console.error(e,errors);
  if(page&&!page.isClosed()&&shots)await page.screenshot({path:path.join(shots,'project-easy-failed.png')}).catch(()=>{});
  process.exitCode=1;
}).finally(async()=>{
  if(browser)await browser.close();
  if(app&&app.exitCode===null){const ended=once(app,'exit');app.kill();await ended;}
  if(model){model.closeAllConnections();model.close();}
  if(path.dirname(fs.realpathSync(root))===parent&&path.basename(root).startsWith('lizi-project-easy-'))fs.rmSync(root,{recursive:true,force:true,maxRetries:8});
});
