// Exercise the 3.1.0 model connection UI using a disposable Studio and loopback provider.
const {chromium} = require('playwright');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const http = require('node:http');
const net = require('node:net');
const {once} = require('node:events');
const {spawn} = require('node:child_process');

assert(process.argv[2], 'Usage: node scripts/verify-connect-smoke.cjs <CLI executable> [screenshots directory]');
const bin = path.resolve(process.argv[2]);
const shots = process.argv[3] && path.resolve(process.argv[3]);
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'lizi-connect-smoke-'));
const env = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
  /^(Path|SystemRoot|SystemDrive|TEMP|TMP|HOME|UserProfile|ComSpec|WINDIR|ProgramFiles|PATHEXT)$/i.test(key)));
for (const key of ['HOME', 'USERPROFILE', 'LOCALAPPDATA', 'APPDATA']) env[key] = root;

const token = 'synthetic-loopback-only';
const modelId = 'fixture-chat-alternative';
const prefix = '/compat/gateway/v1';
const presets = {
  volcengine: {label: /火山引擎/, base: 'https://ark.cn-beijing.volces.com/api/v3'},
  siliconflow: {label: /硅基流动/, base: 'https://api.siliconflow.cn/v1'},
  moonshot: {label: /Kimi/, base: 'https://api.moonshot.cn/v1'},
  zhipu: {label: /智谱/, base: 'https://open.bigmodel.cn/api/paas/v4'},
};
const calls = [];
const errors = [];
let fixture, server, browser, page, host, base;
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));

async function listen(service) {
  service.listen(0, '127.0.0.1');
  await once(service, 'listening');
  return service.address().port;
}

async function startFixture() {
  fixture = http.createServer((req, res) => {
    let body = '';
    req.on('data', chunk => { body += chunk; });
    req.on('end', () => {
      const authenticated = req.headers.authorization === 'Bearer ' + token;
      const call = {method: req.method, url: req.url, authenticated};
      calls.push(call);
      res.setHeader('Content-Type', 'application/json');
      if (!authenticated) {
        res.writeHead(401).end(JSON.stringify({error: {message: 'Unauthorized'}}));
      } else if (req.method === 'GET' && req.url === prefix + '/models') {
        res.end(JSON.stringify({
          object: 'list',
          data: [
            {id: 'fixture-embedding', object: 'model'},
            {id: 'fixture-chat', object: 'model'},
            {id: modelId, object: 'model'},
          ],
        }));
      } else if (req.method === 'POST' && req.url === prefix + '/chat/completions') {
        try {
          call.model = JSON.parse(body).model;
          res.end(JSON.stringify({
            id: 'fixture-completion',
            object: 'chat.completion',
            model: call.model,
            choices: [{index: 0, message: {role: 'assistant', content: 'OK'}, finish_reason: 'stop'}],
            usage: {prompt_tokens: 4, completion_tokens: 1, total_tokens: 5},
          }));
        } catch {
          res.writeHead(400).end(JSON.stringify({error: {message: 'Invalid fixture request'}}));
        }
      } else {
        res.writeHead(404).end(JSON.stringify({error: {message: 'Unexpected fixture path'}}));
      }
    });
  });
  base = 'http://127.0.0.1:' + await listen(fixture) + prefix;
}

async function newIsolatedPage() {
  // Separate browser storage allows both offline and first-use scenarios in one disposable Studio.
  const context = await browser.newContext({viewport: {width: 1280, height: 825}});
  page = await context.newPage();
  page.setDefaultTimeout(8000);
  page.on('pageerror', error => errors.push(String(error)));
  await page.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== host) return route.abort();
    // Pass genuine local Studio API traffic through; enforce the fixture address on all provider calls.
    if (url.pathname === '/api/config/models' || url.pathname === '/api/config/test') {
      const data = request.postDataJSON();
      if ((data.profile || data).api_base !== base) {
        errors.push('Provider call did not target the loopback fixture: ' + url.pathname);
        return route.abort();
      }
    }
    return route.continue();
  });
  await page.goto(host);
  return context;
}

async function shot(name) {
  assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1),
    name + ': page overflow');
  if (shots) await page.screenshot({path: path.join(shots, name + '.png')});
}

async function readConfig() {
  const response = await fetch(host + '/api/config');
  assert(response.ok);
  return (await response.json()).config;
}

async function verifyProviderGroups() {
  const select = page.locator('#onboardingProvider');
  await select.waitFor();
  const groups = await select.locator('optgroup').evaluateAll(nodes => nodes.map(group => ({
    label: group.label,
    options: [...group.querySelectorAll('option')].map(option => option.value),
  })));
  assert.deepEqual(groups.slice(0, 2).map(group => group.label), ['国内直连', '海外主力']);
  assert.equal(groups.length, 3);
  assert.match(groups[2].label, /^自定义\s*(?:或|\/)\s*本地$/);
  for (const id of ['deepseek', 'dashscope', ...Object.keys(presets)])
    assert(groups[0].options.includes(id), 'Missing domestic provider ' + id);
  for (const id of ['openai', 'anthropic', 'gemini', 'openrouter'])
    assert(groups[1].options.includes(id), 'Missing overseas provider ' + id);
  for (const id of ['custom', 'ollama'])
    assert(groups[2].options.includes(id), 'Missing custom/local provider ' + id);
  const config = await readConfig();
  assert.equal(config.active_profile_id, 'mock');
  for (const [id, preset] of Object.entries(presets)) {
    const profile = config.profiles.find(item => item.id === id);
    assert(profile, 'Missing preset ' + id);
    assert.equal(profile.provider, 'openai');
    assert.equal(profile.api_base, preset.base);
    assert.match(profile.label, preset.label);
  }
  await shot('connect-welcome');
}

async function verifyOffline() {
  await page.locator('.model-onboarding-offline').click();
  await page.locator('#onboardingProvider').waitFor({state: 'hidden'});
  assert.equal((await readConfig()).active_profile_id, 'mock');
  const composer = page.locator('#composerModelText');
  assert.equal((await composer.innerText()).trim(), '离线体验');
  await page.locator('#promptInput').fill('你好，请介绍一下你自己。');
  await page.locator('#btnSend').click();
  const expected = [
    '当前处于「离线体验模式」（尚未连接真实大模型）',
    '设置 → 模型管理',
    '输入框右下角',
    '管理模型',
  ];
  await page.waitForFunction(phrases => phrases.every(phrase =>
    document.getElementById('timeline').innerText.includes(phrase)), expected);
  await page.locator('#btnSend').waitFor();
  assert.doesNotMatch(await page.locator('#timeline').innerText(), /Mock|右上角/i);
  await shot('connect-offline-reply');

  await page.locator('#btnModelPicker').click();
  const manage = page.locator('#btnPopOpenSettings');
  await manage.waitFor();
  assert.equal((await manage.innerText()).trim(), '管理模型');
  await shot('connect-offline-menu');
  await manage.click();
  await page.locator('#stab-connections').waitFor();
  for (const preset of Object.values(presets)) {
    const item = page.locator('#profileList .provider-item').filter({hasText: preset.label});
    await item.click();
    assert.equal(await page.locator('#editApiBase').inputValue(), preset.base);
  }
  await shot('connect-model-management');
  await page.locator('#btnCloseSettings').click();

  if (await page.locator('#btnExpandSidebar').isVisible()) await page.locator('#btnExpandSidebar').click();
  await page.locator('#btnOpenSettings').click();
  await page.locator('#stab-general').waitFor();
  await page.locator('.modal-nav [data-stab="models"]').click();
  await page.locator('#stab-models').waitFor();
  await page.locator('#manageConnections').click();
  await page.locator('#stab-connections').waitFor();
  assert.equal((await readConfig()).active_profile_id, 'mock');
  await page.locator('#btnCloseSettings').click();
  console.log('PASS offline reply, composer model management, Settings entry and four preset endpoints');
}

async function verifyCustom() {
  const select = page.locator('#onboardingProvider');
  const key = page.locator('#onboardingKey');
  const address = page.locator('#onboardingBaseUrl');
  await select.waitFor();
  await select.selectOption('deepseek');
  await key.fill('discarded-domestic-fixture-key');
  await select.selectOption('custom');
  await address.waitFor();
  await key.waitFor();
  assert.match(await page.locator('label[for="onboardingBaseUrl"]').innerText(), /Base URL/);
  assert.match(await page.locator('label[for="onboardingKey"]').innerText(), /访问密钥/);
  assert.equal(await key.inputValue(), '');
  await address.fill(base);
  await key.fill('discarded-custom-fixture-key');
  await select.selectOption('ollama');
  assert(!await key.isVisible());
  assert(!await address.isVisible());
  await select.selectOption('custom');
  assert.equal(await key.inputValue(), '');
  await address.fill(base);
  await key.fill(token);
  await shot('connect-custom-form');

  const submit = page.locator('.model-onboarding-submit');
  const model = page.locator('#onboardingModel');
  await submit.click();
  await model.waitFor();
  const models = await model.locator('option').evaluateAll(options => options.map(option => option.value));
  assert(models.includes(modelId) && models.includes('fixture-chat'));
  assert(!models.includes('fixture-embedding'));
  assert(calls.some(call => call.method === 'GET' && call.url === prefix + '/models' && call.authenticated));
  assert(!calls.some(call => call.method === 'POST'), 'Custom discovery must wait for model selection');
  assert.equal((await readConfig()).active_profile_id, 'mock');
  await model.selectOption(modelId);
  assert.equal(await model.inputValue(), modelId);
  await shot('connect-custom-discovery');
  await submit.click();
  await select.waitFor({state: 'hidden'});
  assert(calls.some(call => call.method === 'POST' && call.url === prefix + '/chat/completions' &&
    call.authenticated && call.model === modelId));
  assert(calls.every(call => call.authenticated && [prefix + '/models', prefix + '/chat/completions'].includes(call.url)));

  const saved = await readConfig();
  const active = saved.profiles.find(profile => profile.id === saved.active_profile_id);
  assert(active && active.id !== 'mock');
  assert.equal(active.provider, 'openai');
  assert.equal(active.api_base, base);
  assert.equal(active.model, modelId);
  assert(active.api_key && active.api_key !== token, 'API response must mask the saved fixture key');
  assert(!JSON.stringify(saved).includes(token));
  await page.reload();
  await page.waitForFunction(name => document.getElementById('composerModelText').textContent.includes(name), modelId);
  assert(!await select.isVisible());
  await shot('connect-custom-saved');
  console.log('PASS custom key isolation, nested loopback /models discovery, selected model connection and persistence');
}

async function test() {
  await startFixture();
  const reservation = net.createServer();
  const port = await listen(reservation);
  await new Promise(resolve => reservation.close(resolve));
  host = 'http://127.0.0.1:' + port;
  server = spawn(bin, ['--workspace', root, 'ui', '--port', String(port)],
    {cwd: root, windowsHide: true, stdio: 'ignore', env});
  server.on('error', error => errors.push(String(error)));
  let info;
  for (let i = 0; i < 120; i++) {
    try {
      info = await (await fetch(host + '/api/health', {signal: AbortSignal.timeout(1000)})).json();
      if (info.ok) break;
    } catch {}
    await delay(90);
  }
  assert.equal(info?.service, 'lizi-studio');
  assert.equal(info.version, '3.1.0');
  if (shots) fs.mkdirSync(shots, {recursive: true});
  browser = await chromium.launch({headless: true, executablePath: process.env.LIZI_TEST_BROWSER || undefined});
  const offlineContext = await newIsolatedPage();
  await verifyProviderGroups();
  await verifyOffline();
  await offlineContext.close();
  await newIsolatedPage();
  await verifyCustom();
  assert.deepEqual(errors, []);
  console.log('PASS 3.1.0 focused model connection smoke (synthetic loopback only)');
}

test().catch(async error => {
  console.error(error, errors);
  if (page && shots) await page.screenshot({path: path.join(shots, 'connect-smoke-fail.png')}).catch(() => {});
  process.exitCode = 1;
}).finally(async () => {
  if (browser) await browser.close();
  if (server?.pid && server.exitCode === null) {
    const done = once(server, 'exit');
    server.kill();
    await done;
  }
  if (fixture) {
    fixture.closeAllConnections();
    await new Promise(resolve => fixture.close(resolve));
  }
  if (path.dirname(root) === os.tmpdir() && path.basename(root).startsWith('lizi-connect-smoke-'))
    fs.rmSync(root, {recursive: true, force: true, maxRetries: 5});
});
