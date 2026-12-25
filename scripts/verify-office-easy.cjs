// Browser acceptance for the independent Office entry. Only loopback services
// and synthetic test files are used; Python libraries provide independent readback.
'use strict';
const {chromium} = require('playwright');
const {spawn, execFileSync} = require('node:child_process');
const {once} = require('node:events');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');

const bin = path.resolve(process.argv[2]), shots = process.argv[3];
const root = fs.mkdtempSync(path.join(os.tmpdir(),'lizi-office-easy-'));
const project = path.join(root,'project'), docs = path.join(project,'项目资料');
const requests = [], issues = [];
let app, browser, page, model, origin;
const delay = ms => new Promise(resolve => setTimeout(resolve,ms));
const loc = selector => page.locator(selector);
const btn = name => loc('#officeRoot').getByRole('button',{name,exact:true});
const hash = file => crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const normalized = value => value.replace(/\\/g,'/');
const localFile = basename => path.join(docs,basename);
const relativeFile = basename => '项目资料/'+basename;

function fixtures() {
  fs.mkdirSync(docs,{recursive:true});
  fs.mkdirSync(path.join(root,'.lizi'));
  if(shots)fs.mkdirSync(shots,{recursive:true});
  execFileSync('python',['-I','-B','-X','utf8','-c',`
from pathlib import Path
import sys
from docx import Document
from openpyxl import Workbook
from pptx import Presentation
from pptx.util import Inches
base = Path(sys.argv[1])
doc = Document()
doc.add_heading('询价说明', 0)
doc.add_paragraph('单价 18 元，数量 50 件。')
doc.save(base / '报价.docx')
book = Workbook()
sheet = book.active
sheet.title = '金额明细'
sheet.append(['门店', '金额'])
sheet.append(['甲店', 18])
sheet.append(['合计','=SUM(B2:B2)'])
book.save(base / '数据.xlsx')
ppt = Presentation()
slide = ppt.slides.add_slide(ppt.slide_layouts[6])
slide.shapes.add_textbox(Inches(1), Inches(1), Inches(5), Inches(1)).text = '预计下周一交付'
ppt.save(base / '进度.pptx')
`,docs]);
  fs.writeFileSync(localFile('背景说明.md'),'这篇资料不属于办公文件选择范围。');
  fs.writeFileSync(path.join(root,'outside.docx'),'项目范围外的文件');
}

async function openOffice() {
  if(await loc('#settingsModal').isVisible())await loc('#btnCloseSettings').click();
  if(!await loc('#btnOpenOffice').isVisible())await loc('#btnExpandSidebar').click();
  await loc('#btnOpenOffice').click();
  await loc('#officeRoot').waitFor();
}

async function screenshot(name) {
  const overflow = await page.evaluate(()=>({
    width:innerWidth, documentWidth:document.documentElement.scrollWidth,
    panels:[...document.querySelectorAll('#officeRoot .lz-panel, #officeRoot .lz-stack, #officeRoot .office-picker')]
      .filter(e=>e.clientWidth&&e.scrollWidth>e.clientWidth+3).map(e=>[e.className,e.clientWidth,e.scrollWidth])
  }));
  assert(overflow.documentWidth<=overflow.width+2&&!overflow.panels.length,JSON.stringify(overflow));
  if(shots)await page.screenshot({path:path.join(shots,name+'.png')});
}

async function enterFolder() {
  await loc('#officeRoot .office-picker > summary').click();
  await btn('文件夹 · 项目资料').click();
  await loc('#officeRoot .office-file-list').getByRole('button',{name:/^(已选 · )?报价\.docx$/}).waitFor();
  assert.equal(await btn('背景说明.md').count(),0);
  assert.equal(await btn('outside.docx').count(),0);
}

async function chooseAndRead(name,kind,marker) {
  await loc('#officeAction').selectOption('read');
  await enterFolder();
  await loc('#officeBrowseFilter').fill(name);
  await btn(name).click();
  assert.equal(normalized(await loc('#officeInput').inputValue()),relativeFile(name));
  assert((await loc('#officeRoot').textContent()).includes('已识别为 '+kind));
  await btn('查看文档').click();
  const row=loc('#officeRoot tr').filter({hasText:marker});
  await row.waitFor();
  return row;
}

async function previewCancelAndSave(name,replacement,marker) {
  const dest=normalized(await loc('#officeOutput').inputValue());
  assert.notEqual(dest,relativeFile(name));
  assert(dest.startsWith('项目资料/'));
  assert.equal(path.extname(dest),path.extname(name));
  const file=path.resolve(project,dest);
  assert(file.startsWith(project+path.sep));
  assert(!fs.existsSync(file));
  await loc('#officeReplace').fill(replacement);
  await btn('预览修改').click();
  await loc('#officeConfirm').waitFor();
  assert(!fs.existsSync(file),'preview wrote a file');
  assert((await loc('#officeRoot .v2-table').innerText()).includes(marker));
  await screenshot('preview-'+path.extname(name).slice(1));
  await btn('取消').click();
  await loc('#officeRoot .lz-ok').filter({hasText:'已取消'}).waitFor();
  assert(!fs.existsSync(file),'cancelled preview wrote a file');
  await btn('预览修改').click();
  await loc('#officeConfirm').click();
  await btn('查看记录与恢复').waitFor();
  assert(fs.existsSync(file),'confirmed file not found');
  return file;
}

async function run() {
  fixtures();
  const names=['报价.docx','数据.xlsx','进度.pptx'];
  const originals=Object.fromEntries(names.map(name=>[name,hash(localFile(name))]));
  model=http.createServer(async(req,res)=>{
    res.setHeader('Content-Type','application/json');
    if(req.method==='GET')return res.end(JSON.stringify({id:'fixture',capabilities:{tools:true}}));
    let raw='';for await(const chunk of req)raw+=chunk;
    requests.push(raw);res.end(JSON.stringify({choices:[{message:{role:'assistant',content:'unexpected model call'},finish_reason:'stop'}]}));
  });
  model.listen(0,'127.0.0.1');await once(model,'listening');
  fs.writeFileSync(path.join(root,'.lizi','config.json'),JSON.stringify({
    active_profile_id:'fixture',execution_mode:'ask',repo_map_enabled:false,
    profiles:[{id:'fixture',provider:'openai',label:'本机测试',model:'fixture',api_base:'http://127.0.0.1:'+model.address().port+'/v1',api_key:'fixture'}],
    active_project_id:null,projects:[{id:'fixture',name:'办公验收项目',path:project}]
  }));
  const env=Object.fromEntries(Object.entries(process.env).filter(([key])=>/^(Path|SystemRoot|SystemDrive|TMP|TEMP|ComSpec|WINDIR|PATHEXT|ProgramFiles|ProgramFiles\(x86\))$/i.test(key)));
  for(const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA'])env[key]=root;
  app=spawn(bin,['--workspace',root,'ui','--port','0'],{env,cwd:root,stdio:'ignore',windowsHide:true});
  for(let i=0;i<160;i++){
    try{
      const ep=JSON.parse(fs.readFileSync(path.join(root,'.lizi','studio-endpoint.json'),'utf8'));
      origin='http://127.0.0.1:'+ep.port;
      if((await(await fetch(origin+'/api/health')).json()).ok)break;
    }catch{}
    await delay(100);
  }
  assert(origin);
  assert.equal((await(await fetch(origin+'/api/health')).json()).version,'2.1.0');
  browser=await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER||undefined});
  page=await browser.newPage({viewport:{width:1320,height:890}});
  page.on('pageerror',error=>issues.push(String(error)));
  page.setDefaultTimeout(12000);
  await page.route('**/*',route=>route.request().url().startsWith(origin+'/')?route.continue():route.abort());
  await page.goto(origin);
  await loc('.project-main').filter({hasText:'办公验收项目'}).waitFor();
  await openOffice();
  await btn('选择项目文件夹').waitFor();
  assert((await loc('#officeRoot').innerText()).includes('将文档直接拖入输入框'));
  assert.equal(await loc('#officeAction').count(),0);
  await screenshot('no-project');
  await btn('返回对话').click();
  await loc('#settingsModal').waitFor({state:'hidden'});
  await loc('.project-main').filter({hasText:'办公验收项目'}).click();
  await loc('#btnProjectTools').waitFor();
  await openOffice();

  const word=await chooseAndRead('报价.docx','Word','单价 18');
  await screenshot('word-read');
  await word.getByRole('button',{name:'改这一处',exact:true}).click();
  assert.equal(await loc('#officeAction').inputValue(),'edit');
  assert.equal(await loc('#officeParagraph').inputValue(),'2');
  assert.equal(await loc('#officeFind').inputValue(),'单价 18 元，数量 50 件。');
  assert.equal(await loc('#officeReplace').inputValue(),'单价 18 元，数量 50 件。');
  const wordCopy=await previewCancelAndSave('报价.docx','单价 24 元，数量 50 件。','单价 24');

  const excel=await chooseAndRead('数据.xlsx','Excel','甲店');
  assert((await excel.innerText()).includes('A2'));
  assert.equal(await loc('#officeRoot tr').filter({hasText:'SUM('}).getByRole('button',{name:'改这一处'}).count(),0);
  await loc('#officeRoot tr').filter({hasText:'B2'}).filter({hasText:'18'}).getByRole('button',{name:'改这一处',exact:true}).click();
  assert.equal(await loc('#officeSheet').inputValue(),'金额明细');
  assert.equal(await loc('#officeCell').inputValue(),'B2');
  assert.equal(await loc('#officeCellType').inputValue(),'number');
  assert.equal(await loc('#officeReplace').inputValue(),'18');
  const excelCopy=await previewCancelAndSave('数据.xlsx','32','32');

  const ppt=await chooseAndRead('进度.pptx','PowerPoint','预计下周一交付');
  await ppt.getByRole('button',{name:'改这一处',exact:true}).click();
  assert.equal(await loc('#officeSlide').inputValue(),'1');
  assert.equal(await loc('#officeParagraph').inputValue(),'1');
  assert.equal(await loc('#officeFind').inputValue(),'预计下周一交付');
  const pptCopy=await previewCancelAndSave('进度.pptx','预计下周三交付','预计下周三交付');
  execFileSync('python',['-I','-B','-X','utf8','-c',`
import sys
from docx import Document
from openpyxl import load_workbook
from pptx import Presentation
assert [p.text for p in Document(sys.argv[1]).paragraphs] == ['询价说明','单价 24 元，数量 50 件。']
book = load_workbook(sys.argv[2])
assert book['金额明细']['B2'].value == 32
assert book['金额明细']['B3'].value == '=SUM(B2:B2)'
book.close()
slides = Presentation(sys.argv[3]).slides
assert len(slides) == 1
assert slides[0].shapes[0].text == '预计下周三交付'
`,wordCopy,excelCopy,pptCopy]);
  for(const name of names)assert.equal(hash(localFile(name)),originals[name]);
  console.log('PASS Word/Excel/PowerPoint folder picker and autodetection, editable-row coordinates, auto-named preview/cancel/write, original hashes and independent readback.');

  await loc('#officeAction').selectOption('compose');
  await enterFolder();
  await btn('报价.docx').click();
  await btn('数据.xlsx').click();
  assert.deepEqual(normalized(await loc('#officeSources').inputValue()).split('\n'),['项目资料/报价.docx','项目资料/数据.xlsx']);
  assert.equal(path.extname(await loc('#officeOutput').inputValue()),'.docx');
  await loc('#officeFormat').selectOption('xlsx');
  assert.equal(path.extname(await loc('#officeOutput').inputValue()),'.xlsx');
  const request='比较两个文档的单价与金额，整理为表格。';
  await loc('#officeRequest').fill(request);
  await screenshot('compose');
  await page.setViewportSize({width:390,height:800});
  await screenshot('compose-narrow');
  await btn('放入对话草稿').click();
  await loc('#settingsModal').waitFor({state:'hidden'});
  const draft=normalized(await loc('#promptInput').inputValue());
  assert(draft.includes(relativeFile('报价.docx'))&&draft.includes(relativeFile('数据.xlsx'))&&draft.includes(request));
  assert.equal(requests.length,0,'office draft unexpectedly called the model');
  assert.deepEqual(issues,[]);
  console.log('PASS no-project drag guidance, multi-document picker and unsent natural-language draft, narrow layout, zero model calls or JavaScript errors.');
}

run().catch(async error=>{
  console.error(error,issues);
  if(page&&!page.isClosed()){
    console.error((await page.locator('body').innerText()).slice(-1600));
    if(shots)await page.screenshot({path:path.join(shots,'office-easy-failed.png')}).catch(()=>{});
  }
  process.exitCode=1;
}).finally(async()=>{
  if(browser)await browser.close();
  if(app&&app.exitCode===null){const exit=once(app,'exit');app.kill();await exit;}
  if(model){model.closeAllConnections();model.close();}
  if(path.dirname(root)===os.tmpdir()&&path.basename(root).startsWith('lizi-office-easy-'))fs.rmSync(root,{recursive:true,force:true,maxRetries:5});
});
