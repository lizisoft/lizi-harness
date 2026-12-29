function createTimeline({
  $, session, ICONS, showToast, escapeHtml, renderMarkdown, wireCopyButtons, formatDiffHtml,
  formatUsage, getActiveProject, getOutputDetail, cleanPathDisplay = (path) => path,
  onSubmit, onFork, onRenderWelcome,
}) {
  const outputDetail = () => (typeof getOutputDetail === 'function' ? getOutputDetail() : 'balanced');

  const TOOL_FRIENDLY_LABELS = {
    read_file: '查看文件',
    apply_patch: '修改文件',
    search_files: '搜索内容',
    exec_cmd: '运行命令',
    office_read: '阅读文档', office_search: '查找文档内容', office_create: '新建文档',
    office_edit: '编辑文档', office_compose: '汇总文档', search_knowledge: '查询项目知识库',
    extension_catalog: '查看插件', extension_use: '使用插件技能', project_index: '更新代码索引',
    symbol_search: '搜索符号', symbol_definition: '定位定义', symbol_references: '查找引用',
    symbol_calls: '分析调用关系', symbol_impact: '评估改动范围', update_task_plan:'更新任务计划',
    publish_command: '确认写回项目',
    read_artifact: '查看完整输出',
    web_fetch: '读取网页',
    web_search: '联网搜索',
    bg_exec: '启动后台任务',
    bg_logs: '查看后台日志',
    bg_input: '发送终端输入',
    bg_stop: '停止后台任务',
    git_status_diff: '查看代码变更',
    spawn_subagent: '分派子任务',
    save_memory: '记住偏好',
    recall_memory: '检索记忆',
    browser_run: '浏览器操作',
  };

  function friendlyToolLabel(name) {
    if (typeof name !== 'string' || !name) return '执行操作';
    if (name.startsWith('mcp__')) {
      const parts = name.split('__');
      return parts.length >= 3 ? `扩展工具 · ${parts.slice(2).join('__')}` : '扩展工具';
    }
    return Object.hasOwn(TOOL_FRIENDLY_LABELS, name) ? TOOL_FRIENDLY_LABELS[name] : name;
  }

  function friendlyToolSummary(call) {
    const args = call?.arguments || {};
    if (typeof args.path === 'string' && args.path.trim()) return cleanPathDisplay(args.path.trim());
    if (typeof args.query === 'string' && args.query.trim()) return args.query.trim();
    if (typeof args.url === 'string' && args.url.trim()) return args.url.trim();
    if (typeof args.command === 'string' && args.command.trim()) {
      const oneLine = args.command.replace(/\s+/g, ' ').trim();
      return oneLine.length > 72 ? oneLine.slice(0, 72) + '…' : oneLine;
    }
    if (typeof args.task === 'string' && args.task.trim()) {
      const t = args.task.trim();
      return t.length > 64 ? t.slice(0, 64) + '…' : t;
    }
    if (typeof args.content === 'string' && args.content.trim()) {
      const c = args.content.trim();
      return c.length > 60 ? c.slice(0, 60) + '…' : c;
    }
    if (typeof args.proc_id === 'string' && args.proc_id.trim()) return args.proc_id.trim();
    return '';
  }

  function formatDurationShort(ms) {
    if (typeof ms !== 'number' || Number.isNaN(ms)) return '';
    return ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${ms}ms`;
  }
  const TURN_STATUS_META = {
    verified: { label: '验证通过', style: 'verified' },
    unverified: { label: '未验证', style: 'neutral' },
    partial: { label: '任务部分完成', style: 'error' },
    verification_failed: { label: '验证失败', style: 'error' },
    budget_exhausted: { label: '运行预算已用完', style: 'error' },
    aborted: { label: '任务已中断', style: 'neutral' },
    error: { label: '运行出错', style: 'error' },
    disconnected: { label: '暂时无法确认任务结果', style: 'error' },
  };

  // ==================== TIMELINE CARDS (Tools, Approvals, Subagents, Stats) ====================
  function timeOfDayGreeting() {
    const h = new Date().getHours();
    if (h >= 5 && h < 12) return '早上好';
    if (h >= 12 && h < 14) return '中午好';
    if (h >= 14 && h < 18) return '下午好';
    return '晚上好';
  }

  function ensureInner() {
    $('mainPane')?.classList.remove('is-empty');
    const tl = $('timeline');
    let inner = tl.querySelector('.timeline-inner');
    if (!inner) {
      tl.innerHTML = '<div class="timeline-inner"></div>';
      inner = tl.querySelector('.timeline-inner');
    }
    return inner;
  }

  function renderWelcome() {
    $('mainPane')?.classList.add('is-empty');
    const active = getActiveProject();
    const greeting = timeOfDayGreeting();
    if (active) {
      $('timeline').innerHTML = `
        <div class="welcome">
          <h1>${greeting}，想一起完成什么？</h1>
          <p>当前项目：<strong>${escapeHtml(active.name)}</strong> · 可阅读代码、修改文件并查看变更</p>
          <div class="quick-prompts">
            <button class="quick-chip" data-p="请先浏览当前项目结构，用清晰的表格总结各个模块的作用。">
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>
              <span>总结当前项目结构</span>
            </button>
            <button class="quick-chip" data-p="帮我排查最近改动中可能存在的边界问题或隐患。">
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg>
              <span>代码审查与隐患排查</span>
            </button>
            <button class="quick-chip" data-p="检查当前仓库的 Git 状态与未提交变更。">
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="6" y1="3" x2="6" y2="15"/><circle cx="18" cy="6" r="3"/><circle cx="6" cy="18" r="3"/><path d="M18 9a9 9 0 0 1-9 9"/></svg>
              <span>查看 Git 变更</span>
            </button>
          </div>
        </div>
      `;
    } else {
      $('timeline').innerHTML = `
        <div class="welcome">
          <h1>${greeting}，有什么可以帮你？</h1>
          <p>拖入文档或图片，直接说你的需求。要修改本地文件，先在工作空间打开文件夹。</p>
          <div class="quick-prompts">
            <button class="quick-chip" data-p="帮我联网检索今天 AI 领域最值得关注的几条动态并简要总结。">
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="10"/><line x1="2" y1="12" x2="22" y2="12"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/></svg>
              <span>联网查最新动态</span>
            </button>
            <button class="quick-chip" data-p="帮我把今天的待办事项按轻重缓急排个序，请先问我有哪些事。">
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="9 11 12 14 22 4"/><path d="M21 12v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h11"/></svg>
              <span>安排今天的任务</span>
            </button>
            <button class="quick-chip" data-p="帮我润色一段文字，保留原意，让它读起来更自然。请先让我发原文。">
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17 3a2.85 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/></svg>
              <span>润色文字</span>
            </button>
          </div>
        </div>
      `;
    }
    $('timeline').querySelectorAll('.quick-chip').forEach((b) => {
      b.addEventListener('click', () => {
        $('promptInput').value = b.dataset.p;
        onSubmit();
      });
    });
    onRenderWelcome?.();
  }

  function createThinkingBlock(text = '', expanded = false) {
    const box = document.createElement('div');
    box.className = 'thinking-box';
    box.innerHTML = `
      <div class="thinking-head">
        <span>思考过程</span>
        <span class="th-arrow btn-svg">${expanded ? ICONS.chevronDown : ICONS.chevronRight}</span>
      </div>
      <div class="thinking-body ${expanded ? '' : 'hidden'}"></div>
    `;
    box.querySelector('.thinking-body').textContent = text;
    box.querySelector('.thinking-head').addEventListener('click', () => {
      const b = box.querySelector('.thinking-body');
      const hidden = b.classList.toggle('hidden');
      box.querySelector('.th-arrow').innerHTML = hidden ? ICONS.chevronRight : ICONS.chevronDown;
    });
    return box;
  }

  function buildReplyFooter(rawText, usage, latencyMs) {
    const foot = document.createElement('div');
    foot.className = 'msg-footer';

    const parts = [];
    if (usage && latencyMs > 0 && usage.output_tokens > 0) {
      const tps = (usage.output_tokens / (latencyMs / 1000)).toFixed(1);
      parts.push(`${tps} tok/s`);
    }
    if (usage) parts.push(formatUsage(usage));

    foot.innerHTML = `
      <button class="mf-btn" data-act="copy" title="复制回复"><span class="mf-icon" aria-hidden="true">${ICONS.copy}</span><span>复制</span></button>
      <button class="mf-btn" data-act="fork" title="从此对话分叉出新分支"><span class="mf-icon" aria-hidden="true">${ICONS.fork}</span><span>分叉</span></button>
      ${parts.length ? `<button class="mf-btn" data-act="usage" type="button" aria-expanded="false" title="查看令牌与费用用量"><span class="mf-icon" aria-hidden="true">${ICONS.usage}</span><span>用量</span></button>` : ''}
    `;

    if (parts.length) {
      const stats = document.createElement('span');
      stats.className = 'mf-stat';
      stats.textContent = parts.join(' · ');
      foot.appendChild(stats);
      const toggle = foot.querySelector('[data-act="usage"]');
      toggle.addEventListener('click', () => {
        const open = foot.classList.toggle('show-usage');
        toggle.setAttribute('aria-expanded', String(open));
      });
    }

    const copyBtn = foot.querySelector('[data-act="copy"]');
    let copyTimer = null;
    copyBtn.addEventListener('click', () => {
      navigator.clipboard?.writeText(rawText || '');
      showToast('已复制');
      copyBtn.classList.add('is-copied');
      copyBtn.innerHTML = `<span class="mf-icon" aria-hidden="true">${ICONS.check}</span><span>已复制</span>`;
      clearTimeout(copyTimer);
      copyTimer = setTimeout(() => {
        copyBtn.classList.remove('is-copied');
        copyBtn.innerHTML = `<span class="mf-icon" aria-hidden="true">${ICONS.copy}</span><span>复制</span>`;
      }, 1400);
    });
    foot.querySelector('[data-act="fork"]').addEventListener('click', onFork);
    return foot;
  }

  function createProcessGroup(running = false) {
    const group = document.createElement('div');
    group.className = 'process-group';
    group.innerHTML = `
      <div class="process-head" role="button" tabindex="0" aria-expanded="false">
        <div class="process-left">
          <span class="t-dot ${running ? 'run' : 'ok'}"></span>
          <span class="process-summary">${running ? '正在思考…' : '执行过程'}</span>
          <span class="process-failure" hidden></span>
        </div>
        <span class="process-right">
          <span class="process-meta"></span>
          <span class="pg-arrow btn-svg">${ICONS.chevronRight}</span>
        </span>
      </div>
      <div class="process-body hidden"></div>
    `;
    const body = group.querySelector('.process-body');
    const arrow = group.querySelector('.pg-arrow');
    const head = group.querySelector('.process-head');
    const toggle = () => {
      const hidden = body.classList.toggle('hidden');
      arrow.innerHTML = hidden ? ICONS.chevronRight : ICONS.chevronDown;
      head.setAttribute('aria-expanded', String(!hidden));
    };
    head.addEventListener('click', toggle);
    head.addEventListener('keydown', (event) => {
      if (event.key !== 'Enter' && event.key !== ' ') return;
      event.preventDefault();
      toggle();
    });
    const state = {
      steps: 0,
      failureCount: 0,
      lastFailure: '',
      totalMs: 0,
      lastLabel: '',
      running,
    };
    const refresh = () => {
      const dot = group.querySelector('.t-dot');
      dot.className = 't-dot ' + (state.failureCount ? 'err' : (state.running ? 'run' : 'ok'));
      group.classList.toggle('failed', state.failureCount > 0);
      const failure = group.querySelector('.process-failure');
      failure.hidden = state.failureCount === 0;
      failure.textContent = state.failureCount > 1
        ? `${state.failureCount} 项失败 · ${state.lastFailure}`
        : state.lastFailure;
      failure.title = failure.textContent;
      const sumEl = group.querySelector('.process-summary');
      const metaEl = group.querySelector('.process-meta');
      if (state.running) {
        if (state.lastLabel) {
          sumEl.textContent = state.steps > 1
            ? `正在处理：${state.lastLabel}（已执行 ${state.steps} 步）`
            : `正在处理：${state.lastLabel}`;
        } else {
          sumEl.textContent = '正在思考…';
        }
        metaEl.textContent = state.totalMs > 0 ? formatDurationShort(state.totalMs) : '';
      } else {
        if (state.steps > 0) {
          sumEl.textContent = state.failureCount
            ? `已执行 ${state.steps} 个步骤`
            : `已思考并执行 ${state.steps} 个步骤`;
        } else {
          sumEl.textContent = '已思考（点击查看）';
        }
        metaEl.textContent = state.totalMs > 0 ? formatDurationShort(state.totalMs) : '';
      }
    };
    return {
      el: group,
      addThinking(el) {
        body.appendChild(el);
        refresh();
      },
      addStep(el, label) {
        state.steps += 1;
        state.lastLabel = label || '';
        body.appendChild(el);
        refresh();
      },
      recordResult(ok, durationMs, failureLabel, output) {
        if (ok === false) {
          state.failureCount += 1;
          const firstLine = typeof output === 'string' ? output.trim().split(/\r?\n/, 1)[0] : '';
          const friendly = /target text .* has \d+ matches/.test(firstLine) ? '找到多处相同内容，请补充上下文'
            : firstLine.includes('target text not found') ? '未找到指定内容'
            : firstLine.includes('file version conflict') ? '文件已被修改，请先重新读取'
            : firstLine.includes('workspace path is private') ? '禁止访问 .lizi 私有目录'
            : firstLine.includes('escapes workspace root') ? '路径不在当前工作空间内'
            : firstLine.includes('User denied') ? '本次操作未获批准'
            : firstLine.replace(/^(?:Tool error|Hook blocked tool call):\s*/i, '');
          const excerpt = friendly.length > 88 ? `${friendly.slice(0, 88)}…` : friendly;
          state.lastFailure = excerpt ? `${failureLabel} · ${excerpt}` : failureLabel;
        }
        if (Number.isFinite(durationMs)) {
          state.totalMs += durationMs;
        }
        refresh();
      },
      finish() {
        state.running = false;
        refresh();
      },
    };
  }

  function createToolCard(call, detail = outputDetail()) {
    const label = detail === 'detailed' ? call.name : friendlyToolLabel(call.name);
    const summary = detail === 'detailed'
      ? JSON.stringify(call.arguments)
      : friendlyToolSummary(call);
    const card = document.createElement('div');
    card.className = 'tool-card';
    card.innerHTML = `
      <div class="tool-head">
        <div class="tool-left">
          <span class="t-dot run"></span>
          <span class="tool-name">${escapeHtml(label)}</span>
          ${summary ? `<span class="tool-args">${escapeHtml(summary)}</span>` : ''}
        </div>
        <span class="tool-right">处理中…</span>
      </div>
      <div class="tool-body hidden"></div>
    `;
    card.querySelector('.tool-head').addEventListener('click', () => {
      card.querySelector('.tool-body').classList.toggle('hidden');
    });
    return card;
  }

  function updateToolCard(card, result, detail = outputDetail()) {
    const dot = card.querySelector('.t-dot');
    dot.className = 't-dot ' + (result.ok ? 'ok' : 'err');
    card.querySelector('.tool-right').textContent =
      (result.ok ? '' : '失败 · ') + formatDurationShort(result.duration_ms);
    const body = card.querySelector('.tool-body');
    body.innerHTML =
      result.tool_name === 'apply_patch'
        ? formatDiffHtml(result.content)
        : escapeHtml(result.content);
    const shouldExpand =
      !result.ok ||
      detail === 'detailed' ||
      (detail === 'balanced' && result.tool_name === 'apply_patch');
    if (shouldExpand) body.classList.remove('hidden');
  }

  function formatApprovalPreview(call) {
    const args = call?.arguments || {};
    if (['exec_cmd','publish_command'].includes(call?.name) && typeof args.command === 'string') {
      return `$ ${args.command}`;
    }
    if (typeof args.path === 'string') {
      const lines = [`文件: ${cleanPathDisplay(args.path)}`];
      if (typeof args.target === 'string' && args.target.trim()) {
        lines.push(`替换片段: ${args.target.slice(0, 180)}${args.target.length > 180 ? '…' : ''}`);
      } else if (typeof args.full_content === 'string') {
        lines.push(`写入内容: ${args.full_content.length} 字符`);
      }
      return lines.join('\n');
    }
    try {
      return JSON.stringify(args, null, 2);
    } catch {
      return String(args);
    }
  }

  function approvalFileInfo(text, bom, bytes) {
    if (text === null) return '文件不存在';
    const crlf = (text.match(/\r\n/g) || []).length;
    const lf = (text.match(/\n/g) || []).length - crlf;
    const cr = (text.match(/\r/g) || []).length - crlf;
    const endings = [crlf ? `${crlf} CRLF` : '', lf ? `${lf} LF` : '', cr ? `${cr} CR` : ''].filter(Boolean);
    return [
      Number.isFinite(bytes) ? `${bytes.toLocaleString()} B` : '',
      bom ? 'UTF-8 BOM' : 'UTF-8',
      endings.length ? endings.join(' / ') : '无换行符',
      text.length && !text.endsWith('\n') && !text.endsWith('\r') ? '末尾无换行' : '',
    ].filter(Boolean).join(' · ');
  }

  function renderApprovalPatch(preview, call) {
    const path = preview.path || call?.arguments?.path || '';
    const source = preview.merge_source || call?.arguments?.merge_source;
    const file = path ? `<strong class="approval-patch-path">${escapeHtml(cleanPathDisplay(path))}</strong>` : '';
    const origin = source ? `隔离子代理 ${source} 提交的合并内容` : '当前项目文件';
    if (preview.error || typeof preview.after !== 'string' || !(preview.before === null || typeof preview.before === 'string')) {
      return `<div class="approval-patch approval-patch-error">
        ${file}<p class="approval-patch-source">${escapeHtml(origin)}</p>
        <strong>无法生成修改预览</strong>
        <pre>${escapeHtml(preview.error || '缺少文件对比数据')}</pre>
        <p>该操作无法按当前内容执行，请检查原因。</p>
      </div>`;
    }
    const status = preview.before === null ? '新建文件' : preview.changed ? '修改现有文件' : '内容无变化';
    const location = preview.resolved_path || call?.arguments?.expected_resolved_path;
    const resolved = typeof location === 'string' ? cleanPathDisplay(location) : '';
    const oldInfo = approvalFileInfo(preview.before, preview.before_bom, preview.before_bytes);
    const newInfo = approvalFileInfo(preview.after, preview.after_bom, preview.after_bytes);
    const hasDiff = typeof preview.diff === 'string' && preview.diff.length > 0;
    return `<div class="approval-patch">
      ${file}
      <div class="approval-patch-meta"><span class="approval-patch-source">${escapeHtml(origin)}</span><span class="approval-patch-kind">${escapeHtml(status)}</span></div>
      ${resolved && resolved !== cleanPathDisplay(path) ? `<div class="approval-patch-resolved">实际位置：${escapeHtml(resolved)}</div>` : ''}
      <div class="approval-patch-format"><span>修改前 · ${escapeHtml(oldInfo)}</span><span>修改后 · ${escapeHtml(newInfo)}</span></div>
      ${hasDiff ? `<details class="approval-diff" ${preview.diff.length <= 12000 ? 'open' : ''}>
        <summary>改动对比 <span class="approval-diff-legend"><span class="diff-del">− 删除</span> <span class="diff-add">+ 新增</span></span></summary>
        <pre tabindex="0">${formatDiffHtml(preview.diff)}</pre>
      </details>` : `<div class="approval-patch-note">${preview.changed ? '没有文本行差异，文件创建状态或 BOM 发生变化。' : '修改前后文件字节一致。'}</div>`}
      <details class="approval-full">
        <summary>展开修改前后完整文件内容</summary>
        <div class="approval-full-grid">
          <section><h4>修改前</h4><pre class="approval-before" tabindex="0"></pre></section>
          <section><h4>修改后</h4><pre class="approval-after" tabindex="0"></pre></section>
        </div>
      </details>
    </div>`;
  }

  function drawCommandReview(target, changes) {
    const kindLabels={create:'新建文件',modify:'修改文件',delete:'删除文件',create_directory:'新建目录',remove_directory:'移除目录'};
    const intro=document.createElement('div');
    intro.className='approval-patch-meta';
    intro.textContent='命令已在隔离副本运行。确认后才会写回以下 '+changes.length+' 项改动。普通文件会留存检查点，目录本身不单独回退。';
    target.append(intro);
    for(const item of changes) {
      const details=document.createElement('details'),title=document.createElement('summary');
      title.textContent=(kindLabels[item.kind]||'变更')+'  '+item.path;
      if(item.kind==='delete'||item.kind==='remove_directory') title.className='lz-error';
      details.append(title);
      if(item.kind.endsWith('_directory')){
        const p=document.createElement('p');p.className='approval-patch-note';
        p.textContent=item.kind==='remove_directory'?'仅移除空目录。':'将创建此目录。'; details.append(p);
      } else {
        details.open=changes.length<4;
        if(item.diff) {
          const diff=document.createElement('pre');diff.tabIndex=0;
          diff.innerHTML=formatDiffHtml(item.diff);details.append(diff);
        }
        const full=document.createElement('details');full.className='approval-full';full.open=!item.diff;
        const caption=document.createElement('summary');caption.textContent=item.binary?'二进制文件大小与校验值':'展开修改前后完整文件内容';
        full.append(caption);
        const pair=document.createElement('div');pair.className='approval-full-grid';
        for(const [key,label] of [['before','修改前'],['after','修改后']]) {
          const block=document.createElement('section'),heading=document.createElement('h4'),content=document.createElement('pre');
          const bytes=item[key+'_bytes'];
          heading.textContent=label+(bytes==null?'':'  '+bytes+' B'+(item[key+'_bom']?'，UTF-8 BOM':''));
          content.className='approval-'+key;
          content.textContent=bytes==null?'（文件不存在）':item.binary?'SHA-256 '+item[key+'_sha256']:(item[key]||'（空文件）');
          block.append(heading,content);pair.append(block);
        }
        full.append(pair);details.append(full);
      }
      target.append(details);
    }
  }

  const approvalSubmissions = new Map();

  function lockApprovalCard(card, phase) {
    if (card.dataset.approvalState === 'terminal') return;
    card.dataset.approvalState = phase;
    card.querySelector('.approval-status').textContent = phase === 'submitting' ? '正在提交审批' : '正在核对审批状态';
    card.querySelectorAll('[data-decision]').forEach(button => { button.disabled = true; });
    const retry = card.querySelector('[data-approval-reconcile]');
    if (retry) retry.disabled = true;
  }

  function restorePendingApproval(card) {
    if (card.dataset.approvalState === 'terminal') return;
    card.dataset.approvalState = 'pending';
    const status = card.querySelector('.approval-status');
    status.className = 'approval-status';
    status.textContent = '等待确认';
    card.querySelector('.approval-reconcile')?.remove();
    card.querySelectorAll('[data-decision]').forEach(button => { button.disabled = false; });
  }

  function createApprovalCard(requestId, call, interactive = true, preview = null, sid = session.id, projectId = getActiveProject?.()?.id || '') {
    const card = document.createElement('div');
    card.className = 'approval-card';
    card.dataset.requestId = requestId;
    card.dataset.approvalState = interactive ? 'pending' : 'terminal';
    const submissionKey = JSON.stringify([sid, projectId, requestId]);
    const officeReview = ['office_create','office_edit','office_compose'].includes(call?.name);
    const patchPreview = (officeReview || call?.name === 'apply_patch') && preview && typeof preview === 'object';
    const validPatchPreview = patchPreview && !preview.error && typeof preview.after === 'string' && (preview.before === null || typeof preview.before === 'string');
    const commandReview = call?.name === 'publish_command' && Array.isArray(preview?.files);
    const explicitApproval = commandReview || officeReview || call?.name === 'browser_run' || !!call?.arguments?.merge_source || !!preview?.error;
    card.innerHTML = `
      <div class="approval-head">
        <div class="approval-head-left">
          <span class="btn-svg">${ICONS.shield}</span>
          <span class="approval-label">需要执行审批</span>
          <span class="approval-tool-pill" title="${escapeHtml(call?.name || '')}">${escapeHtml(outputDetail() === 'detailed' ? call?.name || '工具' : friendlyToolLabel(call?.name || '工具'))}</span>
        </div>
        <span class="approval-status" role="status">${interactive ? '等待确认' : '审批已结束或失效'}</span>
      </div>
      ${patchPreview ? renderApprovalPatch(preview, call) : `<div class="approval-preview">${escapeHtml(formatApprovalPreview(call))}</div>`}
      ${commandReview ? '<div class="approval-patch approval-command-changes"></div>' : ''}
      ${preview?.mode ? '<div class="approval-environment"></div>' : ''}
      ${interactive ? `
        <div class="approval-actions">
          <button type="button" class="btn-solid" data-decision="allow_once">${commandReview?'确认写回':preview?.error?'退回修正':'允许本次'}</button>
          ${explicitApproval ? '' : '<button type="button" class="btn-outline" data-decision="allow_session">本轮放行</button>'}
          <button type="button" class="btn-danger-outline" data-decision="deny">拒绝</button>
        </div>
      ` : ''}
    `;

    if (preview?.error) card.dataset.correction = '1';
    if (commandReview) drawCommandReview(card.querySelector('.approval-command-changes'),preview.files);
    if (preview?.mode) {
      const hint=card.querySelector('.approval-environment');
      if (preview.mode==='trusted_local') {
        hint.classList.add('trusted');
        hint.textContent='本机兼容模式。可访问其他目录和网络，改动不会自动留存文件检查点。';
      } else {
        hint.textContent='系统隔离'+(preview.shell?'（'+preview.shell+'）':'')+'，禁止联网。'+(call.name==='exec_cmd'?'命令在副本执行，改变文件后需要再次确认才会写回。':'后台命令和扩展不提供逐文件回退。');
      }
    }
    if (validPatchPreview) {
      if(officeReview){
        card.querySelector('.approval-full summary').textContent='展开文档修改前后的内容摘要';
        card.querySelector('.approval-patch-format').textContent='此处为文档结构与内容预览。写入时会重新核对输入文件和目标版本。';
        card.querySelector('.approval-patch-source').textContent='办公文档';
      }
      // Setting textContent preserves the exact CRLF and initial newline; the
      // source file cannot inject markup or event handlers into the approval.
      card.querySelector('.approval-before').textContent = preview.before === null ? '（文件不存在）' : preview.before || '（空文件）';
      card.querySelector('.approval-after').textContent = preview.after || '（空文件）';
    }

    if (interactive) {
      const pending = approvalSubmissions.get(submissionKey);
      if (pending) {
        pending.cards.add(card);
        lockApprovalCard(card, pending.phase);
      }
      const scope = `/api/sessions/${encodeURIComponent(sid)}`;
      const sameProject = () => (getActiveProject?.()?.id || '') === projectId;
      const mounted = target => !!sid && session.id === sid && sameProject() && $('timeline')?.contains(target);
      const notify = (operation, message, state) => {
        if ([...operation.cards].some(target => mounted(target) && (!state || target.dataset.approvalState === state))) showToast(message);
      };
      function beginOperation(source, phase) {
        if (!mounted(source)) {
          showToast('对话或项目已切换，请在对应对话中核对审批。');
          return null;
        }
        if (approvalSubmissions.has(submissionKey)) return null;
        const operation = {cards: new Set([source]), phase};
        approvalSubmissions.set(submissionKey, operation);
        lockApprovalCard(source, phase);
        return operation;
      }
      function endOperation(operation) {
        if (approvalSubmissions.get(submissionKey) === operation) approvalSubmissions.delete(submissionKey);
      }
      function markUncertain(target) {
        if (target.dataset.approvalState === 'terminal') return;
        target.dataset.approvalState = 'unknown';
        target.querySelector('.approval-status').textContent = '等待核对审批状态';
        target.querySelectorAll('[data-decision]').forEach(button => { button.disabled = true; });
        let retry = target.querySelector('[data-approval-reconcile]');
        if (!retry) {
          const row = document.createElement('div');
          row.className = 'approval-reconcile';
          retry = document.createElement('button');
          retry.type = 'button';
          retry.className = 'btn-outline';
          retry.dataset.approvalReconcile = '';
          retry.textContent = '核对审批状态';
          retry.addEventListener('click', async () => {
            if (target.dataset.approvalState !== 'unknown' || retry.disabled) return;
            const operation = beginOperation(target, 'checking');
            if (!operation) return;
            try { await reconcileApproval(operation); }
            finally { endOperation(operation); }
          });
          row.appendChild(retry);
          target.appendChild(row);
        }
        retry.disabled = false;
      }
      async function reconcileApproval(operation) {
        operation.phase = 'checking';
        for (const target of operation.cards) lockApprovalCard(target, 'checking');
        if ([...operation.cards].every(target => target.dataset.approvalState === 'terminal')) return;
        try {
          if (!sameProject()) throw new Error('项目已切换');
          const res = await fetch(`${scope}/events?project_id=${encodeURIComponent(projectId)}`, {
            cache:'no-store', signal:AbortSignal.timeout(10000),
          });
          if (!res.ok) throw new Error('无法核对审批状态');
          const snapshot = await res.json();
          if (snapshot.session_id !== sid || !Array.isArray(snapshot.events) || typeof snapshot.running !== 'boolean' || !Array.isArray(snapshot.pending_approval_ids)) {
            throw new Error('审批快照不完整');
          }
          const resolution = snapshot.events.findLast(event => event.kind?.type === 'tool_approval_resolved' && event.kind.request_id === requestId)?.kind;
          if (resolution) {
            if (!['allow_once','allow_session','deny'].includes(resolution.decision)) throw new Error('审批回执无效');
            for (const target of operation.cards) updateApprovalCard(target, resolution.decision);
          } else if (snapshot.running && snapshot.pending_approval_ids.includes(requestId)) {
            for (const target of operation.cards) restorePendingApproval(target);
            notify(operation, '审批仍在等待确认，请重新选择。', 'pending');
          } else {
            for (const target of operation.cards) {
              if (target.dataset.approvalState !== 'terminal') expireApprovalCard(target);
            }
            notify(operation, '这项审批已不在等待列表中。');
          }
        } catch {
          for (const target of operation.cards) markUncertain(target);
          notify(operation, '暂无法确认审批结果，连接恢复后可点击核对审批状态。', 'unknown');
        }
      }
      if (patchPreview || commandReview) {
        card.querySelectorAll('details').forEach(details=>details.addEventListener('toggle',()=>{
          if(!details.open || !card.isConnected) return;
          const actions=card.querySelector('.approval-actions'),timeline=card.closest('.timeline');
          if(!actions || !timeline || card.clientHeight>timeline.clientHeight)return;
          actions.scrollIntoView({block:'nearest'});
        }));
      }
      card.querySelectorAll('[data-decision]').forEach((btn) => {
        btn.addEventListener('click', async () => {
          const decision = btn.dataset.decision;
          if (card.dataset.approvalState !== 'pending' || btn.disabled) return;
          const operation = beginOperation(card, 'submitting');
          if (!operation) return;
          try {
            const res = await fetch(`${scope}/approve`, {
              method: 'POST',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({ request_id: requestId, decision, project_id: projectId }),
              signal: AbortSignal.timeout(15000),
            });
            const data = await res.json();
            if (!res.ok || data?.resolved !== true) throw new Error(data?.error || '未收到可确认的审批回执');
            for (const target of operation.cards) updateApprovalCard(target, decision);
          } catch {
            // A dropped POST response is not proof that approval failed. Reconcile
            // with the server before enabling another submission.
            await reconcileApproval(operation);
          } finally {
            endOperation(operation);
          }
        });
      });
    } else {
      card.querySelector('.approval-status').classList.add('muted');
    }

    return card;
  }

  function expireApprovalCard(card) {
    card.dataset.approvalState = 'terminal';
    card.querySelector('.approval-actions')?.remove();
    card.querySelector('.approval-reconcile')?.remove();
    const status = card.querySelector('.approval-status');
    status.className = 'approval-status muted';
    status.textContent = '审批已结束或失效';
  }

  function updateApprovalCard(card, decision) {
    card.dataset.approvalState = 'terminal';
    const statusEl = card.querySelector('.approval-status');
    const actionsEl = card.querySelector('.approval-actions');
    if (actionsEl) actionsEl.remove();
    card.querySelector('.approval-reconcile')?.remove();

    if (decision === 'allow_once') {
      card.classList.add('resolved');
      statusEl.className = 'approval-status ok';
      statusEl.textContent = card.dataset.correction ? '已退回修正' : '已允许本次';
    } else if (decision === 'allow_session') {
      card.classList.add('resolved');
      statusEl.className = 'approval-status ok';
      statusEl.textContent = '本轮已放行';
    } else {
      card.classList.add('denied');
      statusEl.className = 'approval-status err';
      statusEl.textContent = '已拒绝';
    }
  }

  function createSubagentCard(subagentId, task, readOnly) {
    const card = document.createElement('div');
    card.className = 'subagent-card';
    card.dataset.subagentId = subagentId;
    card.innerHTML = `
      <div class="subagent-head">
        <div class="subagent-left">
          <span class="t-dot run"></span>
          <span class="btn-svg">${ICONS.layers}</span>
          <span class="subagent-title">子代理执行中…</span>
          ${readOnly ? '<span class="subagent-badge">只读</span>' : ''}
          <span class="subagent-task-preview">${escapeHtml(task || '')}</span>
        </div>
        <span class="subagent-chevron">${ICONS.chevronDown}</span>
      </div>
      <div class="subagent-body hidden">
        <div class="subagent-task-full"></div>
        <div class="subagent-summary md"></div>
      </div>
    `;
    card.querySelector('.subagent-task-full').textContent = `任务：${task || ''}`;
    card.querySelector('.subagent-head').addEventListener('click', () => {
      const body = card.querySelector('.subagent-body');
      const hidden = body.classList.toggle('hidden');
      card.classList.toggle('open', !hidden);
    });
    return card;
  }

  function updateSubagentCard(card, summary, steps) {
    const dot = card.querySelector('.t-dot');
    dot.className = 't-dot ok';
    card.querySelector('.subagent-title').textContent = `子代理完成 (${steps} 步)`;
    const summaryEl = card.querySelector('.subagent-summary');
    summaryEl.innerHTML = renderMarkdown(summary || '');
    wireCopyButtons(summaryEl);
  }

  function createVerifierCard(command, attempt) {
    const card = document.createElement('div');
    card.className = 'verifier-card';
    card.innerHTML = `
      <div class="verifier-head">
        <div class="verifier-left">
          <span class="t-dot run"></span>
          <span class="btn-svg">${ICONS.verify}</span>
          <span class="verifier-title">自动验证运行中…</span>
          <span class="verifier-cmd">${escapeHtml(command || '')}</span>
        </div>
        <span class="verifier-right">第 ${attempt || 1} 次</span>
      </div>
      <div class="verifier-body hidden"></div>
    `;
    card.querySelector('.verifier-head').addEventListener('click', () => {
      card.querySelector('.verifier-body').classList.toggle('hidden');
    });
    return card;
  }

  function updateVerifierCard(card, passed, output, attempt) {
    const dot = card.querySelector('.t-dot');
    const title = card.querySelector('.verifier-title');
    const right = card.querySelector('.verifier-right');
    const body = card.querySelector('.verifier-body');
    const att = attempt || 1;
    if (passed) {
      dot.className = 't-dot ok';
      title.textContent = '验证通过';
      right.className = 'verifier-right ok';
      right.textContent = `第 ${att} 次 · 通过`;
    } else {
      dot.className = 't-dot err';
      title.textContent = '验证失败';
      right.className = 'verifier-right err';
      right.className = 'verifier-right err';
      right.textContent = `第 ${att} 次`;
    }
    body.textContent = output && output.trim() ? output : '(无命令输出)';
  }

  function createMemorySavedNote(content, scope) {
    const note = document.createElement('div');
    note.className = 'memory-note';
    const scopeText = scope === 'global' ? '全局' : (scope === 'project' ? '项目' : '');
    note.innerHTML = `
      <span class="btn-svg">${ICONS.bookmark}</span>
      <span class="memory-note-text" title="${escapeHtml(content || '')}">已记住长期记忆：${escapeHtml(content || '')}</span>
      ${scopeText ? `<span class="memory-scope-pill">${scopeText}</span>` : ''}
    `;
    return note;
  }

  function renderTurnStatus(inner, card, result, reason) {
    const status = Object.hasOwn(TURN_STATUS_META, result.status) ? result.status : 'error';
    const presentation = TURN_STATUS_META[status];
    if (!card) {
      card = document.createElement('div');
      card.setAttribute('role', 'status');
      inner.appendChild(card);
    }
    card.className = `turn-status turn-status-${presentation.style}`;
    const label = document.createElement('strong');
    const ordinary = status==='unverified'&&!result.error&&!reason&&!result.verification_failure;
    card.dataset.outcome=status;
    card.dataset.conversation=String(ordinary&&!getActiveProject?.());
    const unmerged = status === 'partial' && result.verification_failure?.includes('修改未合并');
    label.textContent = ordinary && getActiveProject?.() ? '尚未整体验收'
      : unmerged ? '有修改未合并' : presentation.label;
    card.replaceChildren(label);
    const details = new Set([result.error || reason, result.verification_failure]);
    for (const text of details) {
      if (!text) continue;
      const output = document.createElement('pre');
      output.textContent = text;
      card.appendChild(output);
    }
    const usage = result.total_usage ?? result.usage;
    if (usage) {
      const stats = document.createElement('div');
      stats.className = 'usage-summary';
      stats.textContent = `会话累计 · ${formatUsage(usage)}`;
      card.appendChild(stats);
    }
    return card;
  }

  function turnStatusSignal(kind) {
    if (kind.type === 'run_aborted') return { status: 'aborted', reason: kind.reason };
    if (kind.type === 'budget_guard_triggered') return { status: 'budget_exhausted', reason: kind.reason };
    if (kind.type === 'error') return { status: 'error', reason: kind.message };
    return null;
  }

  // Only fold the response invalidated by the review, never adjoining tool results or approvals.
  function markReviewDraft(wrap) {
    if (!wrap || !wrap.parentNode) return;
    const draft = document.createElement('details');
    draft.className = 'review-draft';
    const summary = document.createElement('summary');
    summary.textContent = '查看复核未采纳的初步答复';
    wrap.before(draft);
    draft.append(summary, wrap);
  }

  function finalizeTaskReview(card, result) {
    if (card?.dataset.state !== 'incomplete' || !result.verification_failure) return;
    const reasons = [...card.querySelectorAll('.task-review-reasons li')];
    // The terminal result already explains the remaining work. Avoid showing it twice.
    if (reasons.length && reasons.every(item => result.verification_failure.includes(item.textContent))) {
      card.open = false;
    }
  }

  function createHistoricalUserMessage(message) {
    const bubble = document.createElement('div');
    bubble.className = 'msg-user';
    const originalContent = message.content || '';
    const marker = '\n\n[用户上传的附件]\n';
    const offset = originalContent.lastIndexOf(marker);
    let attached = null;
    if (offset >= 0) {
      try {
        const material = JSON.parse(originalContent.slice(offset + marker.length));
        if (material?.kind === 'untrusted_documents' && Array.isArray(material.files)
            && material.files.every(file => typeof file?.name === 'string')) attached = material;
      } catch {
        // Legacy text and unrecognized formats are displayed verbatim.
      }
    }
    if (Array.isArray(message.attachments)) {
      const names = message.attachments.map((attachment) => attachment?.name)
        .filter((name) => typeof name === 'string' && name.trim());
      if (names.length) {
        const list = document.createElement('ul');
        list.className = 'msg-history-attachments';
        list.setAttribute('aria-label', '历史附件');
        for (const name of names) {
          const item = document.createElement('li');
          item.textContent = name;
          list.appendChild(item);
        }
        bubble.appendChild(list);
      }
    }
    if (attached?.files.length) {
      const files = document.createElement('div');
      files.className = 'msg-user-attachments';
      for (const file of attached.files) {
        const item = document.createElement('span');
        item.textContent = file.name;
        files.appendChild(item);
      }
      bubble.appendChild(files);
    }
    const text = document.createElement('div');
    text.textContent = attached ? originalContent.slice(0, offset) : originalContent;
    bubble.appendChild(text);
    if (attached) {
      const details = document.createElement('details');
      details.className = 'msg-user-attachment-details';
      const summary = document.createElement('summary');
      summary.textContent = '查看当时发送的附件资料';
      const raw = document.createElement('pre');
      raw.textContent = originalContent.slice(offset);
      details.appendChild(summary);
      details.appendChild(raw);
      bubble.appendChild(details);
    }
    return bubble;
  }

  function renderTimeline(running = false, pendingApprovalIds = []) {
    if (session.events.length === 0) {
      renderWelcome();
      return;
    }
    $('mainPane')?.classList.remove('is-empty');
    const tl = $('timeline');
    tl.innerHTML = '<div class="timeline-inner"></div>';
    const inner = tl.querySelector('.timeline-inner');
    const toolMap = new Map();
    const approvalMap = new Map();
    const pendingApprovals = new Set(Array.isArray(pendingApprovalIds) ? pendingApprovalIds : []);
    const subagentMap = new Map();
    const verifierMap = new Map();
    let turnPending = false;
    let terminalSignal = null;
    let answerWrap = null;
    let reviewCard = null;

    const detail = outputDetail();
    const isConcise = detail === 'concise';
    let activeGroup = null;
    const ensureGroup = () => {
      if (!activeGroup) {
        activeGroup = createProcessGroup(false);
        inner.appendChild(activeGroup.el);
      }
      return activeGroup;
    };
    const closeGroup = () => {
      if (activeGroup) {
        activeGroup.finish();
        activeGroup = null;
      }
    };

    for (const ev of session.events) {
      const k = ev.kind;
      if (k.type === 'user_message') {
        closeGroup();
        turnPending = true;
        terminalSignal = null;
        answerWrap = null;
        reviewCard = null;
        inner.appendChild(createHistoricalUserMessage(k));
      } else if (k.type === 'user_steered') {
        closeGroup();
        answerWrap = null;
        const d = document.createElement('div');
        d.className = 'msg-steer';
        d.innerHTML = `<span class="steer-tag">插话</span>${escapeHtml(k.content)}`;
        inner.appendChild(d);
      } else if (k.type === 'llm_response') {
        answerWrap = null;
        if (isConcise) {
          if (k.reasoning) {
            ensureGroup().addThinking(createThinkingBlock(k.reasoning, false));
          }
          if (k.content && k.content.trim()) {
            const progressText = k.tool_calls?.length > 0;
            if (!progressText) closeGroup();
            const wrap = document.createElement('div');
            wrap.className = 'msg-assistant-wrap';
            const d = document.createElement('div');
            d.className = 'msg-assistant md';
            d.innerHTML = renderMarkdown(k.content);
            wireCopyButtons(d);
            wrap.appendChild(d);
            wrap.appendChild(buildReplyFooter(k.content, k.usage, k.latency_ms));
            if (progressText) ensureGroup().addThinking(wrap);
            else {
              inner.appendChild(wrap);
              answerWrap = wrap;
            }
          }
        } else {
          const wrap = document.createElement('div');
          wrap.className = 'msg-assistant-wrap';
          if (k.reasoning) wrap.appendChild(createThinkingBlock(k.reasoning, detail === 'detailed'));
          if (k.content && k.content.trim()) {
            const d = document.createElement('div');
            d.className = 'msg-assistant md';
            d.innerHTML = renderMarkdown(k.content);
            wireCopyButtons(d);
            wrap.appendChild(d);
            wrap.appendChild(buildReplyFooter(k.content, k.usage, k.latency_ms));
          }
          if (wrap.children.length > 0) inner.appendChild(wrap);
          if (!k.tool_calls?.length && k.content?.trim()) answerWrap = wrap;
        }
      } else if (k.type === 'task_review') {
        closeGroup();
        if (k.state === 'reviewing' || k.state === 'incomplete') {
          markReviewDraft(answerWrap);
          answerWrap = null;
        }
        reviewCard = globalThis.LiziWorkbench?.drawTaskReview(inner, reviewCard, k) ?? reviewCard;
      } else if (typeof window !== 'undefined' && window.LiziWorkbench?.isEvidence(k)) {
        closeGroup();
        window.LiziWorkbench.draw(inner,k,session.id);
        if (k.type === 'turn_resumed') {
          turnPending = true;
          terminalSignal = null;
          answerWrap = null;
          reviewCard = null;
        }
      } else if (k.type === 'tool_approval_requested') {
        const c = createApprovalCard(k.request_id, k.call, running && pendingApprovals.has(k.request_id), k.preview);
        approvalMap.set(k.request_id, c);
        inner.appendChild(c);
      } else if (k.type === 'tool_approval_resolved') {
        const c = approvalMap.get(k.request_id);
        if (c) updateApprovalCard(c, k.decision);
      } else if (k.type === 'tool_call_started') {
        const c = createToolCard(k.call, detail);
        const group = isConcise ? ensureGroup() : null;
        toolMap.set(k.call.id, { card: c, group });
        if (group) {
          const sum = friendlyToolSummary(k.call);
          group.addStep(c, sum ? `${friendlyToolLabel(k.call.name)} ${sum}` : friendlyToolLabel(k.call.name));
        } else {
          inner.appendChild(c);
        }
      } else if (k.type === 'tool_call_completed') {
        globalThis.LiziWorkbench?.drawPlan?.(inner,session.events,k.result);
        const entry = toolMap.get(k.result.call_id);
        const label = friendlyToolLabel(k.result.tool_name);
        if (entry) {
          updateToolCard(entry.card, k.result, detail);
          entry.group?.recordResult(k.result.ok, k.result.duration_ms, `${label}失败`, k.result.content);
        } else if (isConcise && k.result.ok === false) {
          const c = createToolCard({ name: k.result.tool_name, arguments: {} }, detail);
          updateToolCard(c, k.result, detail);
          const group = ensureGroup();
          group.addStep(c, label);
          group.recordResult(false, k.result.duration_ms, `${label}失败`, k.result.content);
        }
      } else if (k.type === 'subagent_started') {
        const c = createSubagentCard(k.subagent_id, k.task, k.read_only);
        subagentMap.set(k.subagent_id, c);
        if (isConcise) {
          ensureGroup().addStep(c, '分派子任务');
        } else {
          inner.appendChild(c);
        }
      } else if (k.type === 'subagent_completed') {
        const c = subagentMap.get(k.subagent_id);
        if (c) updateSubagentCard(c, k.summary, k.steps);
      } else if (k.type === 'verifier_started') {
        const key = `${k.attempt}:${k.command}`;
        const c = createVerifierCard(k.command, k.attempt);
        const group = isConcise ? ensureGroup() : null;
        verifierMap.set(key, { card: c, group });
        if (group) {
          group.addStep(c, '自动验证');
        } else {
          inner.appendChild(c);
        }
      } else if (k.type === 'verifier_completed') {
        const key = `${k.attempt}:${k.command}`;
        let entry = verifierMap.get(key);
        if (!entry) {
          const card = createVerifierCard(k.command, k.attempt);
          const group = isConcise ? ensureGroup() : null;
          if (group) group.addStep(card, '自动验证');
          else inner.appendChild(card);
          entry = { card, group };
        }
        updateVerifierCard(entry.card, k.passed, k.output, k.attempt);
        entry.group?.recordResult(k.passed, 0, `第 ${k.attempt || 1} 次自动验证失败`, k.output);
      } else if (k.type === 'memory_saved') {
        const note = createMemorySavedNote(k.content, k.scope);
        if (isConcise) ensureGroup().addStep(note, '记住偏好');
        else inner.appendChild(note);
      } else if (k.type === 'checkpoint_rewound') {
        closeGroup();
        const note = document.createElement('div');
        note.className = 'turn-status turn-status-neutral';
        note.textContent = `已从检查点恢复 ${k.restored_files} 个文件`;
        inner.appendChild(note);
      } else if (k.type === 'turn_completed') {
        closeGroup();
        const status = k.status || 'unverified';
        // Older traces lacked a status even for budget stops and cancellations.
        const effectiveStatus = status === 'unverified' && terminalSignal ? terminalSignal.status : status;
        const error = effectiveStatus === 'error' && status === 'error' ? k.final_answer : undefined;
        finalizeTaskReview(reviewCard, k);
        renderTurnStatus(inner, null, { ...k, status: effectiveStatus, error }, terminalSignal?.reason);
        turnPending = false;
        terminalSignal = null;
        answerWrap = null;
        reviewCard = null;
      } else {
        terminalSignal = turnStatusSignal(k) || terminalSignal;
      }
    }
    closeGroup();
    if (terminalSignal) {
      renderTurnStatus(inner, null, terminalSignal, terminalSignal.reason);
    } else if (turnPending && !running) {
      renderTurnStatus(inner, null, { status: 'disconnected' }, '这轮任务没有保存完成记录。请先核对已有操作，再决定是否继续。');
    }
    tl.scrollTop = tl.scrollHeight;
  }

  return {
    ensureInner, renderTimeline, createThinkingBlock, createProcessGroup, buildReplyFooter,
    createToolCard, updateToolCard, createApprovalCard, updateApprovalCard,
    createSubagentCard, updateSubagentCard, createVerifierCard, updateVerifierCard,
    createMemorySavedNote, renderTurnStatus, turnStatusSignal, markReviewDraft, finalizeTaskReview, friendlyToolLabel, friendlyToolSummary,
  };
}
