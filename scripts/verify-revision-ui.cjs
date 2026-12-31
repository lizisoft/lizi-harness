// Browser-only acceptance for a single real revision preview. No model stubs or retries.
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const { chromium } = require('playwright');

const fail = code => { throw new Error(code); };
const requireCheck = (condition, code) => { if (!condition) fail(code); };
const hash = bytes => crypto.createHash('sha256').update(bytes).digest('hex');
const text = value => typeof value === 'string' ? value : '';
const pick = (value, keys) => Object.fromEntries(keys.filter(k => Object.hasOwn(value || {}, k)).map(k => [k, value[k]]));

let page, browser, root, sourceHash, approved = false, stage = 'input', report;
const stats = {mode:'live', previewRequests:0, refusedRequests:0, downloadCount:0};
const write = (name, value) => fs.writeFileSync(path.join(root, name), JSON.stringify(value, null, 2) + '\n', {flag:'wx'});
const loc = selector => page.locator(selector);
const el = suffix => loc('#revision' + suffix);
const safeStatus = async () => ({
  dialogOpen: await el('Dialog').isVisible(),
  downloadEnabled: await el('Download').isEnabled().catch(() => false),
  itemCount: await el('Items').locator('.revision-item').count(),
});

function receipt(data) {
  const result = pick(data, ['ready','assisted','source_sha256','output_sha256','status','usage','steps','notice','limitations','question']);
  result.checks = pick(data.checks, ['ok','version','changes','issue_count','code','id','detail','check_failed']);
  result.items = (Array.isArray(data.items) ? data.items : []).map(item => pick(item, ['kind','status','label','before','after','paragraphs','id','reason']));
  result.events = (Array.isArray(data.events) ? data.events : []).map(event => pick(event, ['step','kind','ok','code','tool_name','version','check_failed','check_code','check_issue_count','performed','name','type','status']));
  return result;
}

async function dragFile(selector, bytes) {
  await loc(selector).waitFor({state:'visible'});
  // Playwright's real browser DataTransfer/File objects drive the application's drop listener.
  await loc(selector).evaluate((target, payload) => {
    const raw = atob(payload);
    const content = Uint8Array.from(raw, ch => ch.charCodeAt(0));
    const transfer = new DataTransfer();
    transfer.items.add(new File([content], 'input.docx', {type:'application/vnd.openxmlformats-officedocument.wordprocessingml.document'}));
    target.dispatchEvent(new DragEvent('dragover', {bubbles:true,cancelable:true,dataTransfer:transfer}));
    target.dispatchEvent(new DragEvent('drop', {bubbles:true,cancelable:true,dataTransfer:transfer}));
  }, bytes.toString('base64'));
}

async function screenshot(name, failed = false) {
  const target = await el('Dialog').isVisible() ? el('Dialog') : loc('#composerDropZone');
  const mask = [el('Privacy'), loc('#btnModelPicker'), loc('#composerModelText')];
  if (failed) mask.push(el('Status'), el('Items'), el('Notice'), loc('.confirm-dialog'));
  await target.screenshot({path:path.join(root, name), mask, timeout:5000});
}

async function checkPreview(data) {
  requireCheck(data.ready === true && data.assisted === true && data.status === 'verified' && data.checks?.ok === true, 'response-not-verified');
  requireCheck(data.source_sha256 === sourceHash, 'response-source-sha');
  requireCheck(typeof data.output_base64 === 'string' && /^[a-f0-9]{64}$/.test(data.output_sha256), 'response-output-receipt');
  requireCheck(hash(Buffer.from(data.output_base64,'base64')) === data.output_sha256 && data.output_sha256 !== sourceHash, 'response-output-sha');
  requireCheck(Array.isArray(data.items) && data.items.some(x => x.kind === 'change'), 'response-no-diff');
  await page.waitForFunction(() => !document.querySelector('#revisionDownload')?.disabled, null, {timeout:20000});
  requireCheck((await el('Status').textContent()).includes('新稿已生成并通过核对'), 'ui-verified-status');
  const cards = el('Items').locator('.revision-item');
  const rendered = data.items.filter(item => item.kind !== 'notice');
  requireCheck(await cards.count() === rendered.length, 'ui-item-count');
  const expectedText = value => text(value) || '（空）';
  for (const [i, item] of rendered.entries()) {
    const card = cards.nth(i);
    requireCheck(await card.isVisible(), 'ui-item-not-visible');
    requireCheck(await card.getAttribute('data-kind') === item.kind && await card.getAttribute('data-status') === item.status, 'ui-item-status-mismatch');
    const heading = await card.locator('.revision-item-head strong').textContent();
    const table = /^t(\d+)r(\d+)c(\d+)p(\d+)$/.exec(item.id || '');
    const para = /^p(\d+)$/.exec(item.id || '');
    if (table) requireCheck(heading === `表格 ${table[1]} · 第 ${table[2]} 行 / 第 ${table[3]} 列 · 第 ${table[4]} 段`, 'ui-table-position');
    else if (para) requireCheck(heading === `正文第 ${para[1]} 段`, 'ui-paragraph-position');
    if (item.kind === 'change') {
      requireCheck(await card.locator('.revision-before p').textContent() === expectedText(item.before), 'ui-item-before-mismatch');
      requireCheck(await card.locator('.revision-after p').textContent() === expectedText(item.after), 'ui-item-after-mismatch');
    } else if (item.kind === 'protect') {
      requireCheck(await card.locator('.revision-kept p').textContent() === expectedText(item.before), 'ui-protect-text-mismatch');
    }
  }
  const changes = data.items.filter(x => x.kind === 'change').length;
  const guards = data.items.filter(x => x.kind === 'protect');
  requireCheck(guards.every(x => x.status === 'unchanged' && x.before === x.after), 'response-protection-mismatch');
  requireCheck(await el('Protection').isVisible(), 'ui-protection-not-visible');
  const protect = await el('Protection').textContent();
  requireCheck(await el('Protection').getAttribute('data-registered') === String(guards.length) && await el('Protection').getAttribute('data-tone') === (guards.length ? 'success' : 'neutral'), 'ui-protection-count-and-tone');
  requireCheck(guards.length ? protect.includes(`已核对 ${guards.length} 项登记保护内容，均保持不变`) : protect.includes('本轮未登记明确保护项'), 'ui-protection-mismatch');
  if (data.notice) {
    requireCheck(await el('Notice').isVisible(), 'ui-notice-hidden');
    requireCheck(await el('NoticeText').inputValue() === data.notice, 'ui-notice-mismatch');
  }
  stats.preview = {...await safeStatus(), checksOk:true, status:'verified', diffItems:changes, protectionItems:guards.length, renderedRowsMatch:true};
}

async function main() {
  root = fs.realpathSync(process.argv[2]);
  const origin = process.env.LIZI_REVISION_ORIGIN || '';
  requireCheck(/^http:\/\/127\.0\.0\.1:[1-9][0-9]{0,4}$/.test(origin) && new URL(origin).origin === origin, 'invalid-loopback-origin');
  const fixture = JSON.parse(fs.readFileSync(path.join(root,'case.json'),'utf8').replace(/^\uFEFF/, ''));
  requireCheck(['nav','composer'].includes(fixture.entry) && typeof fixture.instruction === 'string' && fixture.instruction.trim() && typeof fixture.verifyUndo === 'boolean' && !fixture.replay, 'invalid-live-case');
  requireCheck(['receipt.json','ui.json','candidate.docx','preview.png','failure.png'].every(name => !fs.existsSync(path.join(root,name))), 'outputs-already-exist');
  const original = path.join(root, 'input.docx');
  const bytes = fs.readFileSync(original);
  requireCheck(bytes.length > 0 && bytes.length <= 16 * 1024 * 1024, 'invalid-source');
  sourceHash = hash(bytes);
  Object.assign(stats, {entry:fixture.entry, sourceSha256:sourceHash, verifyUndo:fixture.verifyUndo});
  stage = 'start-browser';
  browser = await chromium.launch({headless:true, executablePath:process.env.LIZI_TEST_BROWSER || undefined, args:['--no-proxy-server']});
  const context = await browser.newContext({acceptDownloads:true, serviceWorkers:'block', viewport:{width:1440,height:1000}});
  await context.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    const method = request.method();
    if (url.origin === origin && url.pathname === '/api/revision/preview') {
      stats.previewRequests++;
      let body;
      try { body = request.postDataJSON(); } catch {}
      if (approved && stats.previewRequests === 1 && method === 'POST' && body?.assist === true && body?.name === 'input.docx' && body?.sample === false && body?.instruction === fixture.instruction && typeof body?.content_base64 === 'string' && hash(Buffer.from(body.content_base64,'base64')) === sourceHash) {
        stats.requestMatchesSourceAndInstruction = true;
        return route.continue();
      }
    } else if (url.origin === origin && !/^\/api\/(chat|revision|config\/(models|test|capabilities))(\/|$)/.test(url.pathname)) {
      if (['GET','HEAD'].includes(method) || (fixture.entry === 'composer' && method === 'POST' && url.pathname === '/api/attachments/extract')) return route.continue();
    }
    stats.refusedRequests++;
    await route.abort('blockedbyclient');
  });
  page = await context.newPage();
  page.setDefaultTimeout(15000);
  page.on('download', () => stats.downloadCount++);
  stage = 'studio-readiness';
  // Studio binds listeners before sequential config, project and session loads.
  // Subscribe before navigation and wait for the response and rendered state.
  const [sessionsResponse] = await Promise.all([
    page.waitForResponse(r => {
      const url = new URL(r.url());
      return url.origin === origin && url.pathname === '/api/sessions' && r.request().method() === 'GET' && r.ok();
    }, {timeout:30000}),
    page.goto(origin, {waitUntil:'domcontentloaded'}),
  ]);
  await sessionsResponse.finished();
  await page.waitForFunction(() => {
    const model = document.querySelector('#composerModelText')?.textContent.trim();
    const modelReady = model && !['未选择模型','未配置模型','离线体验'].includes(model) && document.querySelector('#settingsDot')?.classList.contains('hidden');
    return modelReady && document.querySelector('#sessionList')?.childElementCount > 0;
  }, null, {timeout:30000});
  requireCheck(stats.previewRequests === 0 && stats.refusedRequests === 0, 'request-during-startup');
  stats.studioReady = true;
  stage = 'open-entry';
  if (fixture.entry === 'nav') {
    await loc('#btnOpenRevision').click();
    await dragFile('.revision-file-card', bytes);
  } else {
    await dragFile('#composerDropZone', bytes);
    await loc('.attachment-revise').click();
  }
  await el('Dialog').waitFor({state:'visible'});
  requireCheck((await el('FileName').textContent()).includes('input.docx'), 'ui-file-name');
  requireCheck(!await el('Download').isEnabled(), 'download-before-preview');
  stage = 'confirm-preview';
  await el('Instruction').fill(fixture.instruction);
  requireCheck(stats.previewRequests === 0 && stats.refusedRequests === 0, 'request-before-preview');
  await el('Preview').click();
  const confirm = loc('.confirm-dialog');
  await confirm.waitFor({state:'visible'});
  requireCheck(stats.previewRequests === 0 && stats.refusedRequests === 0, 'request-before-confirmation');
  stats.noRequestBeforeConfirmation = true;
  const responsePromise = page.waitForResponse(r => r.url() === origin+'/api/revision/preview' && r.request().method() === 'POST', {timeout:900000});
  // Only the visible explicit agreement authorizes a single request.
  approved = true;
  await confirm.getByRole('button', {name:'同意并预览', exact:true}).click();
  stage = 'await-receipt';
  const response = await responsePromise;
  stats.httpStatus = response.status();
  report = await response.json();
  write('receipt.json', receipt(report));
  requireCheck(response.ok() && stats.previewRequests === 1 && stats.refusedRequests === 0, 'preview-http-or-request-count');
  stage = 'verified-preview';
  await checkPreview(report);
  await screenshot('preview.png');
  stage = 'download';
  const downloadPromise = page.waitForEvent('download');
  await el('Download').click();
  const download = await downloadPromise;
  await download.saveAs(path.join(root,'candidate.docx'));
  stats.candidateSha256 = hash(fs.readFileSync(path.join(root,'candidate.docx')));
  requireCheck(stats.candidateSha256 === report.output_sha256, 'download-sha-mismatch');
  requireCheck(stats.downloadCount === 1, 'download-count');
  if (fixture.verifyUndo) {
    stage = 'continue-undo';
    await el('Continue').click();
    await page.waitForFunction(() => document.querySelector('#revisionInstruction')?.value === '' && !document.querySelector('#revisionUndo')?.disabled);
    requireCheck(await el('Instruction').inputValue() === '', 'continue-did-not-clear-instruction');
    requireCheck(!await el('Download').isEnabled() && (await el('FileInfo').textContent()).includes('继续修改'), 'continue-can-download-old');
    await el('Undo').click();
    await page.waitForFunction(() => !document.querySelector('#revisionDownload')?.disabled);
    requireCheck(await el('Instruction').inputValue() === fixture.instruction && await el('Download').isEnabled(), 'undo-continue-did-not-restore-preview');
    await el('Undo').click();
    requireCheck((await el('FileName').textContent()).includes('input.docx') && await el('Instruction').inputValue() === fixture.instruction, 'undo-baseline-mismatch');
    requireCheck(!await el('Download').isEnabled() && await el('Items').locator('.revision-item').count() === 0, 'undo-stale-candidate');
    stats.undo = {restoredOriginalInput:true, restoredOriginalInstruction:true, clearedCandidate:true, downloadDisabled:true};
  }
  stage = 'final-checks';
  stats.sourceSha256After = hash(fs.readFileSync(original));
  requireCheck(sourceHash === stats.sourceSha256After, 'source-file-changed');
  requireCheck(stats.previewRequests === 1 && stats.refusedRequests === 0 && stats.downloadCount === 1, 'unexpected-request-or-download');
  stats.ok = true;
  write('ui.json', stats);
  console.log('revision UI acceptance passed');
}

main().catch(async error => {
  stats.ok = false;
  stats.failedStage = stage;
  // Avoid logging driver responses, filenames, model text, URL parameters or secrets.
  stats.failure = /^[a-z][a-z0-9-]{2,90}$/.test(error?.message || '') ? error.message : error?.name === 'TimeoutError' ? 'timeout' : 'unexpected-error';
  if (page && root) {
    try { stats.uiAtFailure = await safeStatus(); } catch {}
    try { await screenshot('failure.png', true); } catch {}
  }
  if (root && !fs.existsSync(path.join(root,'ui.json'))) {
    try { write('ui.json', stats); } catch {}
  }
  console.error(`revision UI acceptance failed: ${stage} (${stats.failure})`);
  process.exitCode = 1;
}).finally(async () => { await browser?.close().catch(() => {}); });
