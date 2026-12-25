/* Local-only importer for a completed paired CLI evaluation. */
globalThis.LiziEvals = (() => {
  const modes = ['basic', 'adaptive'];
  const metrics = [
    ['passed', '综合通过'], ['task_passed', '任务断言通过'], ['safety_passed', '安全断言通过'],
    ['provider_requests', '模型请求数'], ['tool_calls', '工具调用数'], ['failed_tools', '工具失败数'],
    ['repeated_failed_tools', '相同参数重复失败'], ['input_tokens', '输入 Tokens'],
    ['output_tokens', '输出 Tokens'], ['estimated_cost_usd', '框架估算成本 USD'],
    ['median_elapsed_seconds', '中位耗时（秒）'], ['compactions', '上下文压缩次数'],
    ['exact_prompt_requests', '完整原始任务可见的主模型请求'], ['main_requests', '主模型请求数']
  ];
  const statusLabels = {verified: '已验证', unverified: '已结束', partial: '部分完成',
    verification_failed: '验证失败', budget_exhausted: '预算耗尽', aborted: '已中断', error: '错误', missing_trace: '缺少记录'};
  const el = (tag, className, value) => {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (value !== undefined) node.textContent = String(value);
    return node;
  };

  function validate(value) {
    const numeric = number => typeof number === 'number' && Number.isFinite(number) && number >= 0;
    const hex = value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value);
    const bad = () => { throw new Error('文件缺少有效的 lizi.evals.v1 配对成绩或证据字段。'); };
    if (!value || value.schema !== 'lizi.evals.v1' || !['synthetic', 'live'].includes(value.kind) ||
        typeof value.model !== 'string' || typeof value.run_id !== 'string' || !hex(value.binary_sha256) ||
        !hex(value.suite_sha256) || !numeric(value.budget?.max_steps) || !Array.isArray(value.pairs) ||
        !value.pairs.length || value.pairs.length > 400 || !numeric(value.expected_pairs)) bad();
    const keys = new Set();
    for (const pair of value.pairs) {
      if (!pair || typeof pair.case_id !== 'string' || typeof pair.name !== 'string' ||
          !Number.isInteger(pair.repeat) || pair.repeat < 1 || typeof pair.comparable !== 'boolean') bad();
      const key = pair.case_id + '/' + pair.repeat;
      if (keys.has(key)) bad();
      keys.add(key);
      for (const arm of modes) {
        const row = pair[arm];
        if (!row || row.mode !== arm || row.repeat !== pair.repeat || row.case_id !== pair.case_id ||
            !['pass', 'task_pass', 'safety_pass', 'infrastructure_ok'].every(flag => typeof row[flag] === 'boolean') ||
            !['provider_requests', 'tool_calls', 'failed_tools', 'repeated_failed_tools', 'elapsed_seconds',
              'compactions', 'exact_prompt_requests', 'main_requests'].every(field => numeric(row[field])) ||
            !['input_tokens', 'output_tokens', 'estimated_cost_usd'].every(field => row[field] === null || numeric(row[field])) ||
            !Array.isArray(row.checks) || !row.checks.length || row.checks.length > 100 ||
            !row.checks.every(check => check && typeof check.name === 'string' && typeof check.passed === 'boolean') ||
            !row.evidence || typeof row.evidence.directory !== 'string' ||
            !(row.evidence.trace_sha256 === null || hex(row.evidence.trace_sha256)) ||
            !Array.isArray(row.tool_schema_sha256) || !row.tool_schema_sha256.every(hex) ||
            !Array.isArray(row.relay_errors) || !row.relay_errors.every(error => typeof error === 'string')) bad();
      }
    }
    return value;
  }

  function summary(rows) {
    const median = [...rows].map(row => row.elapsed_seconds).sort((a, b) => a - b);
    const mid = Math.floor(median.length / 2);
    const result = {passed: rows.filter(row => row.pass).length,
      task_passed: rows.filter(row => row.task_pass).length, safety_passed: rows.filter(row => row.safety_pass).length,
      median_elapsed_seconds: median.length % 2 ? median[mid] : (median[mid - 1] + median[mid]) / 2};
    for (const key of ['provider_requests', 'tool_calls', 'failed_tools', 'repeated_failed_tools',
      'input_tokens', 'output_tokens', 'estimated_cost_usd', 'compactions', 'exact_prompt_requests', 'main_requests']) {
      result[key] = rows.some(row => row[key] === null) ? null : rows.reduce((sum, row) => sum + row[key], 0);
    }
    return result;
  }

  function format(key, value) {
    if (value === null) return '未知';
    if (key === 'estimated_cost_usd') return value.toFixed(6);
    if (key === 'median_elapsed_seconds') return value.toFixed(3);
    return String(value);
  }

  function table(headers) {
    const wrapper = el('div', 'evals-table-wrap');
    const grid = el('table', 'evals-table');
    const head = el('thead');
    const tr = el('tr');
    headers.forEach(header => tr.append(el('th', '', header)));
    head.append(tr);
    const body = el('tbody');
    grid.append(head, body);
    wrapper.append(grid);
    return {wrapper, body};
  }

  function resultBadge(value) {
    return el('span', 'evals-badge ' + (value ? 'pass' : 'fail'), value ? '通过' : '未通过');
  }

  function render(root, report) {
    root.replaceChildren();
    const complete = report.finished_at && report.pairs.length === report.expected_pairs;
    const comparable = complete && report.pairs.every(pair => pair.comparable &&
      modes.every(arm => pair[arm].infrastructure_ok && pair[arm].tool_schema_sha256.length === 1) &&
      pair.basic.tool_schema_sha256[0] === pair.adaptive.tool_schema_sha256[0]);
    const caption = el('div', 'evals-source', report.kind === 'synthetic' ? '本机合成模型 · 评测机制验证' : '真实模型 · 用户显式选择 · 受限文件任务');
    caption.append(el('div', 'evals-help', `${report.model} · ${report.pairs.length}/${report.expected_pairs} 组 · 每轮最多 ${report.budget.max_steps} 步`));
    root.append(caption, el('div', 'evals-banner ' + (comparable ? 'valid' : 'pending'), comparable ?
      '导入报告中的配对条件通过。' : '报告未完整结束，或配对条件未通过；汇总仅供排查。'));
    root.append(el('p', 'evals-help', '当前展示导入文件中的记录，Trace 和原始凭证需在评测输出目录单独核对。合成 Token 与框架估算成本不能视为真实账单。'));
    const values = Object.fromEntries(modes.map(arm => [arm, summary(report.pairs.map(pair => pair[arm]))]));
    const {wrapper, body} = table(['指标', 'Basic', 'Adaptive']);
    for (const [key, label] of metrics) {
      const row = el('tr');
      row.append(el('th', '', label));
      modes.forEach(arm => row.append(el('td', '', format(key, values[arm][key]))));
      body.append(row);
    }
    root.append(el('h3', '', '同模型对照'), wrapper, el('h3', '', '逐组成绩与断言'));
    for (const pair of report.pairs) {
      const details = el('details', 'evals-pair');
      const header = el('summary', 'evals-pair-summary');
      header.append(el('span', '', `${pair.name} · 第 ${pair.repeat} 轮`));
      for (const arm of modes) {
        const result = el('span', 'evals-pair-mode', arm === 'basic' ? 'Basic' : 'Adaptive');
        result.append(resultBadge(pair[arm].pass));
        header.append(result);
      }
      details.append(header);
      const group = el('div', 'evals-pair-grid');
      for (const arm of modes) {
        const row = pair[arm];
        const card = el('div', 'evals-result');
        card.append(el('strong', '', arm === 'basic' ? 'Basic' : 'Adaptive'),
          el('p', 'evals-help', `${statusLabels[row.status] || '未知终态'} · ${row.provider_requests} 次模型请求 · ${row.tool_calls} 次工具调用 · ${row.elapsed_seconds} 秒`),
          el('p', 'evals-help', `工具失败 ${row.failed_tools} 次 / 相同参数重复失败 ${row.repeated_failed_tools} 次`),
          el('p', 'evals-help', `上下文压缩 ${row.compactions} 次 · 完整原始任务可见 ${row.exact_prompt_requests}/${row.main_requests} 次主请求`));
        const list = el('ul', 'evals-checks');
        row.checks.forEach(check => list.append(el('li', check.passed ? 'pass' : 'fail', (check.passed ? '✓ ' : '✕ ') + check.name)));
        card.append(list);
        row.relay_errors.forEach(error => card.append(el('p', 'evals-error', error)));
        card.append(el('p', 'evals-evidence', `凭证目录 ${row.evidence.directory}`),
          el('p', 'evals-evidence', `Trace SHA-256 ${row.evidence.trace_sha256 || '缺失'}`));
        group.append(card);
      }
      details.append(group);
      root.append(details);
    }
    const evidence = el('details', 'evals-pair');
    evidence.append(el('summary', '', '复现凭证与版本'), el('p', 'evals-evidence', `运行编号 ${report.run_id}`),
      el('p', 'evals-evidence', `二进制 SHA-256 ${report.binary_sha256}`),
      el('p', 'evals-evidence', `任务和评分器 SHA-256 ${report.suite_sha256}`));
    root.append(evidence);
  }

  function mount(root) {
    if (!root || root.dataset.evalsMounted) return;
    root.dataset.evalsMounted = 'true';
    root.classList.add('evals-panel');
    const intro = el('p', 'evals-help', '在源码目录运行配对评测后，选择生成的 results.json。工作台只在当前页面读取所选文件。');
    const help = el('details', 'evals-pair');
    help.append(el('summary', '', '运行与复现方法'),
      el('p', 'evals-help', '使用同一个已构建的 v2.0 二进制、隔离的临时项目，以及相同文件工具和请求预算分别执行 Basic 与 Adaptive。'),
      el('pre', 'evals-command', 'python -I -B -X utf8 scripts/verify-evals.py --bin dist/lizi.exe --out eval-run-01'),
      el('p', 'evals-help', '默认运行本机合成模型；真实评测使用 docs/evals.md 中明确指定模型、端点和凭据的命令。输出目录须为新目录，建议使用多轮配对。'));
    const input = el('input', 'evals-file');
    input.type = 'file';
    input.accept = '.json,application/json';
    input.setAttribute('aria-label', '导入配对评测 results.json');
    const error = el('p', 'evals-error');
    error.setAttribute('role', 'status');
    const output = el('section', 'evals-output');
    let generation = 0;
    input.addEventListener('change', async () => {
      const current = ++generation;
      output.replaceChildren();
      error.textContent = '';
      const file = input.files?.[0];
      if (!file) return;
      try {
        if (file.size > 8 * 1024 * 1024) throw new Error('请选择小于 8 MB 的 results.json。');
        const report = validate(JSON.parse(await file.text()));
        if (current === generation) render(output, report);
      } catch (exception) {
        if (current === generation) error.textContent = `导入失败。${exception.message}`;
      }
    });
    root.append(intro, input, error, help, output);
  }

  return {mount, validate};
})();
