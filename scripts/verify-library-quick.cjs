// Verify the ordinary-user library picker using only disposable local fixtures.
// node scripts/verify-library-quick.cjs dist/lizi.exe <existing fixture directory>
'use strict';
const {chromium} = require('playwright');
const fs = require('node:fs');
const path = require('node:path');
const {spawn} = require('node:child_process');
const {once} = require('node:events');
const assert = require('node:assert/strict');

const binary = fs.realpathSync(process.argv[2]);
const fixtureDirectory = fs.realpathSync(process.argv[3]);
const fixture = fs.mkdtempSync(path.join(fixtureDirectory, 'library-quick-'));
const project = path.join(fixture, 'project');
const second = path.join(fixture, 'second-project');
const outside = path.join(fixture, 'outside');
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
let app, browser, origin, page;

function makeFixture() {
  for (const directory of [project, second, outside, path.join(project, '资料'), path.join(project, 'many'), path.join(fixture, '.lizi')]) {
    fs.mkdirSync(directory, {recursive: true});
  }
  fs.writeFileSync(path.join(project, '资料', '退货规则.md'), '合成资料 RETURN_RULE_FIXTURE：退款前复核订单。');
  fs.writeFileSync(path.join(project, '资料', '折扣说明.txt'), '合成资料 DISCOUNT_FIXTURE：统一折扣。');
  fs.writeFileSync(path.join(project, '资料', '.hidden.md'), 'HIDDEN');
  fs.writeFileSync(path.join(project, '资料', 'credentials.txt'), 'password=synthetic-never-index');
  fs.writeFileSync(path.join(project, '资料', 'unavailable.exe'), 'UNSUPPORTED');
  fs.writeFileSync(path.join(outside, 'outside.txt'), 'OUTSIDE');
  fs.linkSync(path.join(outside, 'outside.txt'), path.join(project, '资料', 'hardlink.txt'));
  fs.symlinkSync(outside, path.join(project, '资料', 'link'), process.platform === 'win32' ? 'junction' : 'dir');
  for (let i = 0; i < 260; i++) fs.writeFileSync(path.join(project, 'many', `document-${i}.md`), 'Bounded listing fixture');
  fs.writeFileSync(path.join(fixture, '.lizi', 'config.json'), JSON.stringify({
    profiles: [{id:'mock',provider:'mock',label:'离线体验',api_base:'',api_key:'',model:'mock-v1'}], active_profile_id: 'mock',
    active_project_id: 'quick', projects: [
      {id: 'quick', name: '合成知识项目', path: project},
      {id: 'other', name: '第二项目', path: second},
    ],
  }));
}

async function api(route, data, status = 200) {
  const response = await fetch(origin + '/api/' + route, data === undefined ? {} : {
    method: 'POST', headers: {'Content-Type': 'application/json', Origin: origin}, body: JSON.stringify(data),
  });
  const body = await response.json();
  assert.equal(response.status, status, route + ' ' + JSON.stringify(body));
  return body;
}

function browse(directory, status = 200, projectId = 'quick') {
  return api('library/browse?' + new URLSearchParams({project_id: projectId, path: directory}), undefined, status);
}

async function check() {
  makeFixture();
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => /^(Path|SystemRoot|SystemDrive|TMP|TEMP|ComSpec|WINDIR|PATHEXT|ProgramFiles|ProgramFiles\(x86\))$/i.test(key)));
  for (const key of ['HOME', 'USERPROFILE', 'LOCALAPPDATA', 'APPDATA', 'TMP', 'TEMP']) env[key] = fixture;
  app = spawn(binary, ['--workspace', fixture, 'ui', '--port', '0'], {env, cwd: fixture, stdio: 'ignore', windowsHide: true});
  for (let i = 0; i < 150; i++) {
    try {
      const endpoint = JSON.parse(fs.readFileSync(path.join(fixture, '.lizi', 'studio-endpoint.json'), 'utf8'));
      origin = 'http://127.0.0.1:' + endpoint.port;
      await api('health');
      break;
    } catch (_) { await delay(100); }
  }
  await api('health');
  const root = await browse('.');
  assert.equal(root.path, '.');
  assert.equal(root.parent, null);
  assert(root.entries.some(entry => entry.name === '资料' && entry.kind === 'directory'));
  assert(root.entries.every(entry => !entry.name.startsWith('.')));
  const docs = await browse('资料');
  assert.equal(docs.parent, '.');
  assert.deepEqual(docs.entries.map(entry => entry.name).sort(), ['折扣说明.txt', '退货规则.md'].sort());
  for (const invalid of ['../outside', '资料/link', '.lizi', '资料/credentials.txt', '资料/退货规则.md', outside]) await browse(invalid, 400);
  const many = await browse('many');
  assert(many.limit_reached && many.entries.length === 250);
  assert.deepEqual((await api('library?project_id=quick')).documents, []);
  console.log('PASS bounded scoped browsing, supported extension filter, hidden/private/link/path isolation');

  browser = await chromium.launch({headless: true, executablePath: process.env.LIZI_TEST_BROWSER || undefined});
  const context = await browser.newContext({viewport: {width: 390, height: 800}, permissions: ['clipboard-read', 'clipboard-write']});
  page = await context.newPage();
  await page.route('**/*', route => route.request().url().startsWith(origin + '/') ? route.continue() : route.abort());
  const errors = [];
  page.on('pageerror', error => errors.push(String(error)));
  await page.goto(origin);
  await page.waitForFunction(() => Boolean(globalThis.LiziLibrary));
  await page.evaluate(async () => {
    const root = document.createElement('div');
    root.id = 'quickLibraryTest';
    root.style.cssText = 'position:fixed;inset:0;z-index:99999;background:var(--bg);padding:12px;overflow:auto';
    document.body.append(root);
    await globalThis.LiziLibrary.mount(root, {projectId: 'quick'});
  });
  const panel = page.locator('#quickLibraryTest');
  const button = (name, base = panel) => base.getByRole('button', {name, exact: true});
  await panel.getByText('当前项目知识库', {exact: true}).waitFor();
  assert.equal(await panel.locator('.lib-checkbox input').isChecked(), false);
  assert.equal(await panel.locator('details.lib-section').getAttribute('open'), null);
  await button('选择项目资料').click();
  await button('打开', panel.locator('.lib-picker-entry').filter({hasText: '资料'})).click();
  await button('选择', panel.locator('.lib-picker-entry').filter({hasText: '退货规则.md'})).click();
  assert.equal(await panel.locator('input[placeholder*="合同"]').inputValue(), '资料/退货规则.md');
  await button('导入或刷新索引').click();
  await panel.locator('.lib-notice').filter({hasText: '已更新 1'}).waitFor();
  let documents = (await api('library?project_id=quick')).documents;
  assert.equal(documents.length, 1);
  assert.equal(documents[0].source, '资料/退货规则.md');
  assert.equal(documents[0].model_access, false);
  await panel.locator('input[placeholder*="关键词"]').fill('RETURN_RULE_FIXTURE');
  await button('检索').click();
  const hit = panel.locator('.lib-card').filter({hasText: 'RETURN_RULE_FIXTURE'});
  await hit.waitFor();
  const citation = await hit.locator('.lib-cite').textContent();
  await button('复制带来源的片段', hit).click();
  const copied = await page.evaluate(() => navigator.clipboard.readText());
  assert(copied.includes(citation) && copied.includes('资料/退货规则.md'));
  await panel.locator('input[placeholder*="引用标识"]').fill(citation);
  await button('定位引用').click();
  await panel.locator('.lib-notice').filter({hasText: '已定位引用'}).waitFor();
  await button('移除索引').click();
  await page.locator('.confirm-dialog [data-confirm="ok"]').click();
  await panel.locator('.lib-notice').filter({hasText: '已移除文档索引'}).waitFor();
  assert(fs.existsSync(path.join(project, '资料', '退货规则.md')));
  assert.deepEqual((await api('library?project_id=quick')).documents, []);

  await button('选择项目资料').click();
  await button('打开', panel.locator('.lib-picker-entry').filter({hasText: '资料'})).click();
  await button('选择当前文件夹').click();
  await button('导入或刷新索引').click();
  await panel.locator('.lib-notice').filter({hasText: '已更新'}).waitFor();
  documents = (await api('library?project_id=quick')).documents;
  assert.deepEqual(documents.map(doc => doc.source).sort(), ['资料/折扣说明.txt', '资料/退货规则.md'].sort());
  assert(documents.every(doc => !doc.model_access));
  await page.evaluate(() => globalThis.LiziLibrary.mount(document.getElementById('quickLibraryTest'), {projectId: 'quick', section: 'skills'}));
  await panel.getByRole('heading', {name: '经验与技能进化'}).waitFor();
  assert.equal(await panel.locator('.lib-pane').isVisible(), false);
  await button('文档知识库').click();
  await panel.getByRole('heading', {name: '导入项目资料'}).waitFor();
  assert(await panel.evaluate(node => node.scrollWidth <= node.clientWidth + 2));
  console.log('PASS file and directory pick, default local-only access, copy marked source, citation, delete, skill anchor and narrow width');

  await api('projects/select', {project_id: 'other'});
  await browse('.', 409);
  assert.deepEqual((await api('library?project_id=other')).documents, []);
  await api('projects/select', {project_id: null});
  await page.evaluate(() => globalThis.LiziLibrary.mount(document.getElementById('quickLibraryTest'), {onPickProject: async () => {globalThis.quickPickClicked = true;}}));
  await button('选择项目文件夹').click();
  await page.waitForFunction(() => globalThis.quickPickClicked === true);
  assert.deepEqual(errors, []);
  console.log('PASS stale-project and no-project callback');
}

check().catch(error => {
  console.error(error);
  process.exitCode = 1;
}).finally(async () => {
  if (browser) await browser.close();
  if (app && app.exitCode === null) {
    const exit = once(app, 'exit');
    app.kill();
    await exit;
  }
  if (path.dirname(fixture) === fixtureDirectory && path.basename(fixture).startsWith('library-quick-')) {
    fs.rmSync(fixture, {recursive: true, force: true, maxRetries: 5});
  }
});
