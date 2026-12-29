// End-to-end checks against a new local instance. Dependencies: Node 20+, Playwright and Chromium.
// Run with node scripts/verify-ui.cjs <lizi-binary> [screenshot-directory].
const { chromium } = require('playwright');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs'), os = require('node:os'), path = require('node:path');
const net = require('node:net'), assert = require('node:assert/strict');
const bin = path.resolve(process.argv[2]);
const shots = process.argv[3];
async function main() {
  assert(fs.existsSync(bin));
  const root=fs.mkdtempSync(path.join(os.tmpdir(),'lizi-studio-check-'));
  const dir=path.join(root,'离线 工程');
  let srv,browser,page;
  const errors=[];
  try {
    fs.mkdirSync(path.join(root,'.lizi'));
    fs.mkdirSync(dir, {recursive:true});
    const bug=path.join(dir,'bug.txt');
    const before='SERVICE=A\r\nSTATUS=BROKEN\r\n';
    fs.writeFileSync(bug,before);
    fs.writeFileSync(path.join(root,'.lizi','config.json'),JSON.stringify({
      active_profile_id:'mock',max_steps:12,profiles:[{id:'mock',model:'demo-mock',api_key:'',provider:'mock',api_base:'',label:'本地模拟'}],
      projects:[{id:'fixture',name:'临时项目',path:dir}],active_project_id:'fixture',sandbox_mode:'local_guarded',auto_verify_command:'exit 0'
    }));
    const n=net.createServer();n.listen(0,'127.0.0.1');await once(n,'listening');
    const port=n.address().port; await new Promise(r=>n.close(r));
    const host='http://127.0.0.1:'+port;
    const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>/^(Path|SYSTEMROOT|SystemDrive|TEMP|TMP|HOME|UserProfile|ComSpec|WINDIR|ProgramFiles|PATHEXT)$/i.test(k)));
    for(const key of ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA'])env[key]=root;
    srv=spawn(bin,['--workspace',root,'ui','--port',String(port)],{cwd:root,windowsHide:true,stdio:'ignore',env});
    let ready=false;
    for(let i=0;i<100;i++){
      try{if((await fetch(host)).ok){ready=true;break;}}catch(_){}
      await new Promise(r=>setTimeout(r,100));
    }
    assert(ready,'local test server did not start');
    assert.equal((await (await fetch(host+'/api/health')).json()).version,'3.0.0');
    browser=await chromium.launch({headless:true,executablePath:process.env.LIZI_TEST_BROWSER||undefined});
    page=await browser.newPage({viewport:{width:1366,height:850}});
    page.setDefaultTimeout(12000);
    page.on('pageerror',e=>errors.push(String(e)));
    await page.route('**/*',route=>route.request().url().startsWith(host+'/') ? route.continue():route.abort());
    await page.goto(host);
    await page.locator('#promptInput').waitFor();
    await page.locator('#promptInput').fill('Inspect bug.txt and fix the status defect.');
    await page.locator('#btnSend').click();
    await page.locator('[data-decision="allow_once"]').waitFor();
    assert.equal(fs.readFileSync(bug,'utf8'),before);
    await page.locator('[data-decision="allow_once"]').click();
    await page.locator('.turn-status-verified').last().waitFor();
    assert.equal(fs.readFileSync(bug,'utf8'),before.replace('BROKEN','FIXED'));
    console.log('PASS approval before write, verification, CRLF');
    if(shots)await page.screenshot({path:path.join(shots,'turn.png')});
    await page.reload();
    await page.locator('.session-row').first().click();
    await page.locator('.turn-status-verified').last().waitFor();
    await page.locator('#btnCheckpointsMenu').click();
    await page.locator('.cp-pop-row button').first().click();
    const review=page.locator('.recovery-dialog');
    await review.waitFor();
    assert.equal(fs.readFileSync(bug,'utf8'),before.replace('BROKEN','FIXED'));
    const undo=page.waitForResponse(r=>r.url().endsWith('/recovery')&&r.request().method()==='POST');
    await review.locator('.recovery-confirm').click();
    await page.locator('.confirm-dialog [data-confirm="ok"]').click();
    assert((await undo).ok());
    await review.waitFor({state:'hidden'});
    assert.equal(fs.readFileSync(bug,'utf8'),before);
    console.log('PASS session replay and checkpoint rewind');
    await page.locator('#btnOpenSettings').click();
    await page.locator('#stab-general').waitFor();
    assert.deepEqual(await page.locator('.modal-nav .mnav-btn[data-stab]').evaluateAll(e=>e.map(b=>b.dataset.stab)),['general','models','memories','extensions','security','advanced']);
    await page.locator('.modal-nav .mnav-btn[data-stab=models]').click();
    await page.locator('#stab-models [data-stab=connections]').click();
    await page.locator('#stab-connections').waitFor();
    await page.locator('#btnCloseSettings').click();
    await page.locator('#btnExitProject').click();
    await page.locator('#btnExitProject').waitFor({state:'hidden'});
    await page.locator('#btnToggleTheme').click();
    assert.deepEqual(errors,[]);
    console.log('PASS settings, leave project, theme and JS errors');
  } catch (e) {
    if(page){
      if(shots)await page.screenshot({path:path.join(shots,'failed-ui.png')}).catch(()=>{});
      console.error((await page.locator('body').innerText()).slice(-480),errors);
    }
    throw e;
  } finally {
    if(browser)await browser.close();
    if(srv && srv.exitCode === null){const wait=once(srv,'exit');srv.kill();await wait;}
    if(path.dirname(root)===os.tmpdir() && path.basename(root).startsWith('lizi-studio-check-'))
      fs.rmSync(root,{recursive:true,force:true,maxRetries:5});
  }
}
main().catch(e=>{console.error(e);process.exitCode=1});
