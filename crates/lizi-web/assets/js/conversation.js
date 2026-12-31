function createConversation({
  $, session, ICONS, timeline, showToast, escapeHtml, renderMarkdown, wireCopyButtons,
  activeProfile, profileReady, openSettingsModal, runSettings, loadSessions, loadGitDiff, syncCheckpointsHeader,
  getModelDestinationKey, openRevision,
  getScopeKey = () => runSettings().project_id || '',
  onRunsChange = () => {},
  onSessionStarted = () => {},
}) {
  const {
    ensureInner, createThinkingBlock, createProcessGroup, buildReplyFooter, createToolCard, updateToolCard,
    createApprovalCard, updateApprovalCard, createSubagentCard, updateSubagentCard,
    createVerifierCard, updateVerifierCard, createMemorySavedNote, renderTurnStatus, turnStatusSignal, markReviewDraft, finalizeTaskReview,
    friendlyToolLabel, friendlyToolSummary,
  } = timeline;
  // The original file never enters chat JSON or persisted history.
  const revisionFiles = new WeakMap();
  let pendingAttachments = [];
  let pendingImages = [];
  let pendingReads = [];
  let fileReadQueue = Promise.resolve();
  let draftEpoch = 0;
  const activeRuns = new Map();
  const sessionQueues = new Map();
  const reconnect = globalThis.LiziReconnect;
  let runSeq = 0;
  const MAX_ATTACHMENT_CONTENT = 512 * 1024;
  const MAX_IMAGE_BYTES = 12 * 1024 * 1024;
  const MAX_ATTACHMENT_COUNT = 32;

  function queueForKey(key) {
    if (!sessionQueues.has(key)) sessionQueues.set(key, []);
    return sessionQueues.get(key);
  }

  function currentQueueKey() {
    return session.id || getRunForSession(null)?.key || `__new_${draftEpoch}`;
  }

  function scopeKey() {
    return getScopeKey();
  }

  function getRunForSession(sid = session.id) {
    if (sid) {
      const run = activeRuns.get(sid);
      return run?.projectId === scopeKey() ? run : null;
    }
    const tl = $('timeline');
    for (const run of activeRuns.values()) {
      if (run.sessionId === null && run.projectId === scopeKey() && tl?.contains?.(run.inner)) return run;
    }
    return null;
  }

  function isSessionStreaming(sid = session.id) {
    return Boolean(getRunForSession(sid));
  }

  function hasAnyStreaming() {
    return activeRuns.size > 0;
  }

  function runningSessionIds() {
    const ids = new Set();
    for (const run of activeRuns.values()) {
      if (run.sessionId && run.projectId === scopeKey()) ids.add(run.sessionId);
    }
    return ids;
  }

  function rememberSession(sid) {
    const projectId = scopeKey();
    const saved = reconnect.selected();
    reconnect.markSelection(sid, projectId, !!sid && (
      isSessionStreaming(sid) || !!reconnect.getToken(projectId, sid) ||
      (saved?.sid === sid && saved?.projectId === projectId)
    ));
  }

  function recentSessionId() {
    const item = reconnect.selected();
    return item?.projectId === scopeKey() ? item.sid : null;
  }

  function mounted(run) {
    return session.id === run.sessionId && run.projectId === scopeKey() && !session.loading;
  }

  function showReconnectState(run, message, state) {
    if (!mounted(run)) return;
    const inner = ensureInner();
    let notice = inner.querySelector('.reconnect-state');
    if (!notice) {
      notice = document.createElement('div');
      notice.className = 'reconnect-state';
      notice.setAttribute('role', 'status');
      inner.appendChild(notice);
    }
    notice.dataset.state = state;
    if (notice.textContent !== message) notice.textContent = message;
  }

  function pauseQueue(key, reason) {
    for (const msg of queueForKey(key)) if (!msg.paused) msg.paused = reason;
  }

  function reconcileSteers(run, events) {
    const queue = queueForKey(run.key);
    let changed = false;
    for (let index = queue.length - 1; index >= 0; index--) {
      const item = queue[index];
      if (!item.steerUnknown) continue;
      const anchor = events.findIndex(event => event.event_id === item.steerAfter);
      if (item.steerAfter && anchor === -1) continue;
      if (events.slice(anchor + 1).some(event => event.kind?.type === 'user_steered' && event.kind.content === item.prompt)) {
        queue.splice(index, 1);
        changed = true;
      }
    }
    if (changed && mounted(run)) renderQueue();
  }

  function clearCompletedSelection(run) {
    reconnect.clearSelection(run.sessionId, run.projectId);
    reconnect.clearToken(run.projectId, run.sessionId);
  }

  function renderSnapshot(run, data, force = false) {
    const pending = data.running ? [...new Set(data.pending_approval_ids || [])].sort() : [];
    const key = JSON.stringify([data.events.length, data.events.at(-1)?.event_id, data.running, pending]);
    const changed = run.snapshotKey !== key;
    run.snapshotKey = key;
    run.snapshot = data;
    run.events = data.events;
    reconcileSteers(run, data.events);
    if (!mounted(run)) return;
    if (changed || force || session.events !== data.events && session.events !== run.renderedEvents) {
      const tl = $('timeline');
      const scroll = tl.scrollTop;
      const nearBottom = tl.scrollHeight - tl.clientHeight - scroll < 120;
      const openApprovals = new Map();
      for (const card of tl.querySelectorAll('.approval-card[data-request-id]')) {
        openApprovals.set(card.dataset.requestId, [...card.querySelectorAll('details')].map(d => d.open));
      }
      session.events = data.events;
      timeline.renderTimeline(data.running, pending);
      run.renderedEvents = data.events;
      for (const card of tl.querySelectorAll('.approval-card[data-request-id]')) {
        const states = openApprovals.get(card.dataset.requestId);
        if (states) card.querySelectorAll('details').forEach((details, index) => { details.open = !!states[index]; });
      }
      if (!nearBottom && !force) tl.scrollTop = scroll;
      syncCheckpointsHeader();
    } else {
      // Use the latest durable events without resetting an unchanged view.
      session.events = data.events;
      run.renderedEvents = data.events;
    }
    if (data.running) {
      rememberSession(run.sessionId);
      const text = pending.length
        ? '已接回任务，等待你确认审批。'
        : run.stopRequested ? '已请求停止，正在核对任务的最终状态。' : '已接回任务，正在同步服务器进度。';
      showReconnectState(run, text, 'connected');
    }
  }

  function maybeAutoResume(sid, projectId, info) {
    if (!info?.auto_resume?.eligible || !info.last_event_id || session.id !== sid || session.loading ||
        projectId !== scopeKey() || recentSessionId() !== sid || hasAnyStreaming() ||
        document.visibilityState !== 'visible' || !document.hasFocus() ||
        $('promptInput').value.trim() || pendingReads.length || pendingAttachments.length || pendingImages.length ||
        queueForKey(sid).length || !profileReady(activeProfile())) return;
    const token = reconnect.getToken(projectId, sid);
    if (!token) return;
    // Consume the grant before dispatch. An unknown POST outcome must not be
    // retried automatically, including on another refresh.
    reconnect.clearToken(projectId, sid);
    showToast('已找到可安全接续的只读任务，正在从原进度继续。');
    void runTurnStream('', { continue_from: info.last_event_id, auto_resume_token: token });
  }

  let autoProbeBusy = false;
  async function refreshAutoResume() {
    if (autoProbeBusy || !session.id || session.loading || hasAnyStreaming() ||
        document.visibilityState !== 'visible' || !document.hasFocus()) return;
    const sid = session.id;
    const projectId = scopeKey();
    if (recentSessionId() !== sid || !reconnect.getToken(projectId, sid)) return;
    const epoch = draftEpoch;
    autoProbeBusy = true;
    try {
      const data = await reconnect.read(sid, projectId);
      if (session.id !== sid || scopeKey() !== projectId || draftEpoch !== epoch || session.loading || hasAnyStreaming()) return;
      acceptSessionSnapshot(sid, data);
    } catch { /* The next successful state read may reconnect the original task. */ }
    finally { autoProbeBusy = false; }
  }

  if (typeof window !== 'undefined') {
    window.addEventListener('focus', refreshAutoResume);
    window.addEventListener('online', () => {
      void refreshAutoResume();
      void loadSessions().catch(() => {});
    });
    window.addEventListener('offline', () => {
      for (const run of activeRuns.values()) if (run.mode === 'stream' && run.metaReady) run.disconnect?.();
    });
    document.addEventListener('visibilitychange', refreshAutoResume);
  }

  function finishSnapshot(run, data) {
    if (activeRuns.get(run.key) === run) activeRuns.delete(run.key);
    run.watch?.stop();
    run.connected = true;
    pauseQueue(run.key, '已重新连接，请核对任务结果后确认发送。');
    if (!data.interruption) clearCompletedSelection(run);
    else if (mounted(run)) reconnect.markSelection(run.sessionId, run.projectId, true);
    if (data.interruption && !data.interruption.auto_resume?.eligible) reconnect.clearToken(run.projectId, run.sessionId);
    renderSnapshot(run, data, true);
    syncStreamingUI();
    if (mounted(run)) {
      globalThis.LiziContinuity?.render(run.sessionId, data.interruption);
      maybeAutoResume(run.sessionId, run.projectId, data.interruption);
      loadGitDiff();
    } else {
      showToast(`对话「${run.title || '后台任务'}」已结束，请打开查看结果。`);
      void refreshAutoResume();
    }
    void loadSessions().catch(() => {});
  }

  function monitorRun(run, data = null) {
    run.mode = 'snapshot';
    if (data) {
      run.connected = true;
      if (!data.running) { finishSnapshot(run, data); return; }
      renderSnapshot(run, data, true);
    }
    if (run.watch) return;
    run.watch = reconnect.watch({
      sid: run.sessionId,
      projectId: run.projectId,
      current: () => activeRuns.get(run.key) === run && run.projectId === scopeKey(),
      onSnapshot: snapshot => {
        const wasConnected = run.connected;
        run.connected = true;
        if (!snapshot.running) { finishSnapshot(run, snapshot); return false; }
        renderSnapshot(run, snapshot, !wasConnected);
        if (!wasConnected) syncStreamingUI();
        return true;
      },
      onUnavailable: error => {
        run.connected = false;
        pauseQueue(run.key, '连接尚未确认，请核对结果后确认发送。');
        const message = error.status === 409 || error.status === 404
          ? '当前项目或任务已变化，请刷新工作台核对。'
          : '连接暂时中断，正在重新读取服务器状态。';
        showReconnectState(run, message, 'offline');
        if (mounted(run)) $('timeline').querySelectorAll('.approval-card [data-decision]').forEach(btn => { btn.disabled = true; });
        syncStreamingUI();
      },
    });
    syncStreamingUI();
  }

  function createSnapshotRun(sid, projectId, title) {
    const run = {
      key: sid, sessionId: sid, projectId, title,
      events: [], mode: 'snapshot', connected: false, metaReady: true,
      stop: () => requestStop(run),
    };
    activeRuns.set(sid, run);
    return run;
  }

  function watchRunningSessions(ids, projectId, list) {
    if (projectId !== scopeKey()) return;
    for (const run of activeRuns.values()) {
      if (run.mode === 'snapshot' && run.projectId !== projectId) {
        run.watch?.stop();
        activeRuns.delete(run.key);
      }
    }
    for (const sid of ids) {
      if (typeof sid !== 'string' || activeRuns.has(sid)) continue;
      const title = list.find(item => item.session_id === sid)?.title || '后台任务';
      monitorRun(createSnapshotRun(sid, projectId, title));
    }
  }

  function acceptSessionSnapshot(sid, data) {
    if (session.id !== sid || session.loading || data.session_id !== sid) return;
    const projectId = scopeKey();
    const known = getRunForSession(sid);
    if (known?.mode === 'stream') { attachRunningSession(sid); return; }
    if (known?.snapshot?.running && (!data.running || known.snapshot.events.length > data.events.length)) {
      // A list polling request may already have established a newer active
      // state while the explicit open request was pending. Reconcile through
      // another live read before exposing the send controls.
      attachRunningSession(sid);
      known.watch?.wake();
      return;
    }
    if (data.running) {
      const run = known || createSnapshotRun(sid, projectId, session.title);
      run.title = session.title;
      monitorRun(run, data);
      return;
    }
    if (known) { finishSnapshot(known, data); return; }
    session.events = data.events;
    timeline.renderTimeline(false, []);
    reconnect.markSelection(sid, projectId, Boolean(data.interruption));
    if (!data.interruption?.auto_resume?.eligible) reconnect.clearToken(projectId, sid);
    syncStreamingUI();
    globalThis.LiziContinuity?.render(sid, data.interruption);
    maybeAutoResume(sid, projectId, data.interruption);
  }

  // ==================== FILE & VISION IMAGE ATTACHMENTS ====================
  function formatBytes(n) {
    if (n < 1024) return `${n}B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)}KB`;
    return `${(n / (1024 * 1024)).toFixed(1)}MB`;
  }

  function inferImageMime(file) {
    if (file.type && /^image\/(png|jpeg|jpg|webp|gif)$/i.test(file.type)) {
      return file.type === 'image/jpg' ? 'image/jpeg' : file.type.toLowerCase();
    }
    const lower = (file.name || '').toLowerCase();
    if (lower.endsWith('.png')) return 'image/png';
    if (lower.endsWith('.jpg') || lower.endsWith('.jpeg')) return 'image/jpeg';
    if (lower.endsWith('.webp')) return 'image/webp';
    if (lower.endsWith('.gif')) return 'image/gif';
    return null;
  }

  function readFileAsDataUrl(file) {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result || ''));
      reader.onerror = () => reject(new Error(`读取文件失败: ${file.name}`));
      reader.readAsDataURL(file);
    });
  }

  function isWordFile(file) {
    return /\.docx$/i.test(file?.name || '');
  }

  function appendRevisionAction(chip, file) {
    if (!isWordFile(file) || !openRevision) return;
    const revise = document.createElement('button');
    revise.className = 'attachment-revise';
    revise.type = 'button';
    revise.textContent = '按要求改稿';
    revise.title = '用这份 Word 生成修订副本并核对修改内容';
    revise.addEventListener('click', () => {
      const epoch = draftEpoch;
      const prompt = $('promptInput');
      const instruction = prompt.value;
      openRevision(file, instruction, (confirmedFile) => {
        if (confirmedFile !== file || epoch !== draftEpoch) return;
        const isSource = att => revisionFiles.get(att) === file;
        const hasSource = pendingAttachments.some(isSource) || pendingReads.some(read => read.file === file);
        if (!hasSource) return;
        pendingAttachments = pendingAttachments.filter(att => !isSource(att));
        pendingReads = pendingReads.filter(read => read.file !== file);
        if (prompt.value === instruction) {
          prompt.value = '';
          prompt.dispatchEvent(new Event('input', { bubbles: true }));
        }
        renderAttachments();
      });
    });
    chip.insertBefore(revise, chip.querySelector('[data-remove]'));
  }

  function renderAttachments() {
    const tray = $('attachTray');
    const total = pendingImages.length + pendingAttachments.length + pendingReads.length;
    tray.classList.toggle('hidden', total === 0);
    tray.innerHTML = '';

    if (total > 0) {
      const summary = document.createElement('div');
      summary.className = 'attachment-summary';
      summary.setAttribute('role', 'status');
      const hasWord = pendingAttachments.some(att => revisionFiles.has(att)) || pendingReads.some(read => isWordFile(read.file));
      summary.textContent = hasWord
        ? 'Word 改稿请点“按要求改稿”，普通阅读、分析与问答仍可通过对话发送。'
        : '可预览已提取的附件资料或移除文件，发送后才交给本轮模型处理。';
      tray.appendChild(summary);
    }

    pendingImages.forEach((img, idx) => {
      const chip = document.createElement('span');
      chip.className = 'attach-chip image-chip';
      chip.innerHTML = `
        <img class="attach-thumb" src="${escapeHtml(img.previewUrl)}" alt="${escapeHtml(img.name)}" />
        <span>${escapeHtml(img.name)}</span>
        <span class="att-size">${formatBytes(img.size)}</span>
        <button title="移除图片">${ICONS.x}</button>
      `;
      chip.querySelector('button').addEventListener('click', () => {
        pendingImages.splice(idx, 1);
        renderAttachments();
      });
      tray.appendChild(chip);
    });

    pendingAttachments.forEach((att, idx) => {
      const chip = document.createElement('span');
      chip.className = 'attach-chip document-chip';
      const readyLabel = att.content !== null ? '本机读取完成' : '本地文件副本';
      chip.innerHTML = `${ICONS.file}<span class="attachment-name" title="${escapeHtml(att.name)}">${escapeHtml(att.name)}</span><span class="att-size">${formatBytes(att.size)}</span><span class="attachment-state">${readyLabel}</span>${att.content !== null ? '<button type="button" class="attachment-preview">预览</button>' : ''}<button type="button" data-remove title="移除附件" aria-label="移除附件">${ICONS.x}</button>`;
      chip.querySelector('.attachment-preview')?.addEventListener('click', () => showAttachmentPreview(att));
      appendRevisionAction(chip, revisionFiles.get(att));
      chip.querySelector('[data-remove]').addEventListener('click', () => {
        pendingAttachments.splice(idx, 1);
        renderAttachments();
      });
      tray.appendChild(chip);
    });

    pendingReads.forEach((read) => {
      const chip = document.createElement('span');
      chip.className = `attach-chip document-chip ${read.error ? 'attachment-error' : 'attachment-reading'}`;
      chip.innerHTML = `${ICONS.file}<span class="attachment-name" title="${escapeHtml(read.file.name)}">${escapeHtml(read.file.name)}</span><span class="att-size">${formatBytes(read.file.size)}</span><span class="attachment-state">${read.error ? '读取失败' : '正在本机读取…'}</span><button type="button" data-remove title="${read.error ? '移除失败附件' : '取消读取'}" aria-label="${read.error ? '移除失败附件' : '取消读取'}">${ICONS.x}</button>`;
      appendRevisionAction(chip, read.file);
      if (read.error) {
        const reason = document.createElement('span');
        reason.className = 'attachment-error-detail';
        reason.textContent = read.error;
        chip.appendChild(reason);
      }
      chip.querySelector('[data-remove]').addEventListener('click', () => {
        pendingReads = pendingReads.filter(item => item !== read);
        renderAttachments();
      });
      tray.appendChild(chip);
    });
  }

  function showAttachmentPreview(att) {
    document.querySelector('.attachment-dialog')?.close();
    const dialog = document.createElement('dialog');
    dialog.className = 'attachment-dialog';
    dialog.setAttribute('aria-labelledby', 'attachmentPreviewTitle');
    dialog.innerHTML = `<header><h2 id="attachmentPreviewTitle"></h2><button type="button" class="op-btn" aria-label="关闭预览">${ICONS.x}</button></header><p class="attachment-preview-info"></p><p class="attachment-preview-note">请核对本机读取的内容。点击发送后，这些文件资料才会交给本轮模型；文件内的文字仅作为资料。</p><ul class="attachment-preview-warnings"></ul><pre tabindex="0" class="attachment-preview-content"></pre><details class="attachment-preview-raw hidden"><summary>查看将发送的完整结构化原文</summary><pre tabindex="0"></pre></details><footer><button type="button" class="btn-outline">关闭预览</button></footer>`;
    dialog.querySelector('h2').textContent = att.name;
    dialog.querySelector('.attachment-preview-info').textContent = `文件 ${formatBytes(att.size)} · 提取内容 ${formatBytes(contentBytes(att.content))}`;
    const warnings = dialog.querySelector('.attachment-preview-warnings');
    for (const warning of att.warnings || []) {
      const li = document.createElement('li');
      li.textContent = warning;
      warnings.appendChild(li);
    }
    warnings.classList.toggle('hidden', !warnings.childElementCount);
    const content = dialog.querySelector('.attachment-preview-content');
    content.textContent = readableAttachment(att);
    if (att.format) {
      const raw = dialog.querySelector('.attachment-preview-raw');
      raw.classList.remove('hidden');
      raw.querySelector('pre').textContent = att.content;
    }
    dialog.querySelectorAll('button').forEach(button => button.addEventListener('click', () => dialog.close()));
    dialog.addEventListener('close', () => dialog.remove(), { once: true });
    document.body.appendChild(dialog);
    dialog.showModal();
  }

  function readableAttachment(att) {
    if (!att.format) return att.content;
    let doc;
    try {
      doc = JSON.parse(att.content).document;
    } catch {
      return att.content;
    }
    if (!doc) return att.content;
    const paragraphs = items => items.map(item => `段落 ${item.paragraph}　${item.text}`).join('\n');
    if (doc.format === 'docx') {
      const text = paragraphs(doc.paragraphs.filter(item => !item.in_table));
      const tables = doc.tables.map((table, idx) => `表格 ${idx + 1}\n${table.map((row, i) => `行 ${i + 1}　${row.join(' ｜ ')}`).join('\n')}`);
      return [text, ...tables].filter(Boolean).join('\n\n') || '未读取到正文文字。';
    }
    if (doc.format === 'xlsx') {
      return doc.sheets.map(sheet => {
        const rows = new Map();
        for (const cell of sheet.cells) {
          const row = cell.cell.match(/\d+$/)?.[0] || cell.cell;
          if (!rows.has(row)) rows.set(row, []);
          const value = cell.value === null ? '（空或没有缓存值）' : String(cell.value);
          const formula = cell.formula ? `；公式 =${cell.formula.text || '（共享公式）'}` : '';
          rows.get(row).push(`${cell.cell}　${value}${formula}`);
        }
        const lines = [...rows.values()].map(cells => cells.join(' ｜ '));
        const charts = sheet.charts?.map(chart => `图表　${chart.title || '（无标题）'}　${chart.references.join('、')}`) || [];
        return [`工作表　${sheet.name}`, ...lines, ...charts].join('\n');
      }).join('\n\n') || '未读取到工作表。';
    }
    if (doc.format === 'pptx') {
      return doc.slides.map(slide => `第 ${slide.slide} 页\n${paragraphs(slide.paragraphs)}`).join('\n\n') || '未读取到幻灯片文字。';
    }
    if (doc.format === 'pdf') {
      return doc.pages.map(page => `第 ${page.page} 页\n${page.text || '（未提取到文字）'}${page.error ? `\n读取提示：${page.error}` : ''}`).join('\n\n');
    }
    return att.content;
  }

  function contentBytes(content) {
    return content == null ? 0 : new TextEncoder().encode(content).length;
  }

  function attachmentContentSize() {
    return pendingAttachments.reduce((total, att) => total + contentBytes(att.content), 0);
  }

  function addAttachment(att) {
    if (attachmentContentSize() + contentBytes(att.content) > MAX_ATTACHMENT_CONTENT) {
      throw new Error('本轮附件内容超过 512KB 上限，请分批发送。该文件尚未加入待发送附件。');
    }
    pendingAttachments.push(att);
  }

  function extractBase64(dataUrl) {
    const comma = dataUrl.indexOf(',');
    return comma < 0 ? dataUrl : dataUrl.slice(comma + 1);
  }

  async function readAttachment(read) {
    const { file } = read;
    const current = () => read.epoch === draftEpoch && pendingReads.includes(read);
    if (!current()) return;
    try {
      if (pendingAttachments.length + pendingImages.length >= MAX_ATTACHMENT_COUNT) {
        throw new Error('每轮最多发送 32 个文件，请分批添加。');
      }
      const imgMime = inferImageMime(file);
      const officeFormat = file.name.match(/\.(docx|xlsx|pptx|pdf)$/i)?.[1].toLowerCase();
      if (/\.(doc|xls|ppt|docm|xlsm|pptm)$/i.test(file.name)) {
        throw new Error('该 Office 格式暂不支持读取，请先在办公软件中另存为 .docx、.xlsx 或 .pptx。');
      }
      if (imgMime) {
        if (!file.size) throw new Error('图片文件为空，请重新选择。');
        const imageBytes = pendingImages.reduce((total, image) => total + image.size, 0);
        if (imageBytes + file.size > MAX_IMAGE_BYTES) throw new Error('本轮图片合计超过 12MB 限制，请分批发送。');
        const dataUrl = await readFileAsDataUrl(file);
        if (!current()) return;
        const base64 = extractBase64(dataUrl);
        pendingImages.push({
          name: file.name || `image.${imgMime.split('/')[1]}`,
          mime_type: imgMime,
          data_base64: base64,
          size: file.size,
          previewUrl: `data:${imgMime};base64,${base64}`,
        });
      } else if (officeFormat) {
        const limit = (officeFormat === 'pdf' ? 8 : 32) * 1024 * 1024;
        if (file.size > limit) throw new Error(`文件超过 ${formatBytes(limit)} 本机解析上限，请选较小的副本或分拆文件。`);
        const dataUrl = await readFileAsDataUrl(file);
        if (!current()) return;
        const res = await fetch('/api/attachments/extract', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ name: file.name, content_base64: extractBase64(dataUrl) }),
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) throw new Error(data.error || `本机解析失败 (${res.status})，请重新选择文件。`);
        if (!current()) return;
        if (typeof data.content !== 'string') throw new Error('本机解析未返回附件内容，请重新选择文件。');
        const attachment = { name: file.name, size: file.size, content: data.content, saved_path: null, format: data.format, warnings: data.warnings };
        if (officeFormat === 'docx') revisionFiles.set(attachment, file);
        addAttachment(attachment);
      } else if (file.size <= 256 * 1024 && (
        file.type.startsWith('text/') ||
        /\.(txt|md|json|toml|yaml|yml|rs|ts|tsx|js|jsx|py|go|java|c|cpp|h|css|html|xml|sql|sh|ps1|csv|log|env|ini|cfg)$/i.test(file.name)
      )) {
        const text = await file.text();
        if (!current()) return;
        addAttachment({ name: file.name, size: file.size, content: text, saved_path: null });
      } else {
        if (file.size > 12 * 1024 * 1024) throw new Error('文件超过 12MB 本地上传限制，请选择较小的副本。');
        const dataUrl = await readFileAsDataUrl(file);
        if (!current()) return;
        const res = await fetch('/api/uploads', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ name: file.name, content_base64: extractBase64(dataUrl), project_id: read.projectId }),
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) throw new Error(data.error || `上传失败 (${res.status})。`);
        if (!current()) return;
        if (typeof data.path !== 'string') throw new Error('本机未返回文件副本位置，请重新选择文件。');
        addAttachment({ name: file.name, size: file.size, content: null, saved_path: data.path });
      }
      pendingReads = pendingReads.filter(item => item !== read);
    } catch (error) {
      if (!current()) return;
      read.error = error.message || '读取失败，请重新选择文件。';
    }
    renderAttachments();
  }

  async function handleFilesSelected(fileList) {
    const files = Array.from(fileList || []);
    const projectId = scopeKey();
    for (const file of files) {
      const read = { file, projectId, epoch: draftEpoch, error: null };
      pendingReads.push(read);
      fileReadQueue = fileReadQueue.then(() => readAttachment(read));
    }
    renderAttachments();
    await fileReadQueue;
  }

  function clearDraft() {
    const hadAttachments = pendingAttachments.length || pendingImages.length || pendingReads.length;
    draftEpoch++;
    pendingAttachments = [];
    pendingImages = [];
    pendingReads = [];
    document.querySelector('.attachment-dialog')?.close();
    renderAttachments();
    renderQueue();
    if (hadAttachments) showToast('已切换对话，原待发送附件已清除；输入框文字和后台队列仍保留。');
  }

  function ensureDraftReady() {
    if ($('revisionDialog')?.open) return false;
    if (pendingReads.length > 0) {
      showToast(pendingReads.some(read => read.error) ? '请先处理读取失败的附件，移除后可继续发送。' : '附件正在本机读取，请稍后发送。');
      return false;
    }
    return true;
  }

  function consumeDraft() {
    const draft = { attachments: pendingAttachments, images: pendingImages };
    pendingAttachments = [];
    pendingImages = [];
    renderAttachments();
    $('promptInput').value = '';
    autoResize();
    return draft;
  }

  function modelDestinationKey() {
    if (getModelDestinationKey) return getModelDestinationKey();
    const profile = activeProfile();
    const settings = runSettings();
    return JSON.stringify([profile?.id, profile?.provider, profile?.api_base, profile?.model,
      settings.profile_id, settings.model_preference, settings.use_routing]);
  }

  // ==================== QUEUE / STEER / ABORT ====================
  function renderQueue() {
    const tray = $('queueTray');
    const qKey = currentQueueKey();
    const messageQueue = queueForKey(qKey);
    const run = getRunForSession(session.id);
    const streaming = !!run;
    tray.classList.toggle('hidden', messageQueue.length === 0);
    if (messageQueue.length === 0) return;
    tray.innerHTML = `<div class="queue-label">待执行队列 (${messageQueue.length})</div>`;
    messageQueue.forEach((msg, idx) => {
      const item = document.createElement('div');
      item.className = 'queue-item';
      const count = msg.draft.attachments.length + msg.draft.images.length;
      const blocked = session.loading || msg.projectId !== scopeKey() || (streaming && (
        count > 0 || Boolean(msg.paused) || !run.connected || run.stopRequested || run.steerBusy || run.terminal
      ));
      const title = streaming ? (blocked ? '请等待当前任务完成' : '改为立即插话') : '立即发送';
      item.innerHTML = `
        <span title="${escapeHtml(msg.paused || msg.prompt)}">${idx + 1}. ${escapeHtml(msg.prompt)}${count ? ` · ${count} 个附件` : ''}${msg.paused ? ' · 待确认发送' : ''}</span>
        <div class="queue-ops">
          <button class="op-btn${streaming ? '' : ' queue-send'}" data-act="steer" title="${title}" aria-label="${title}" ${blocked ? 'disabled' : ''}>${streaming ? ICONS.steer : '发送'}</button>
          <button class="op-btn danger" data-act="del" title="移除">${ICONS.x}</button>
        </div>
      `;
      item.querySelector('[data-act="del"]').addEventListener('click', () => {
        if (qKey !== currentQueueKey()) return;
        const q = queueForKey(qKey);
        const index = q.indexOf(msg);
        if (index !== -1) q.splice(index, 1);
        renderQueue();
      });
      item.querySelector('[data-act="steer"]').addEventListener('click', async () => {
        if (qKey !== currentQueueKey() || session.loading || msg.projectId !== scopeKey()) return;
        const liveNow = isSessionStreaming(session.id);
        const active = getRunForSession(session.id);
        if (liveNow && (count || msg.paused || !active.connected || active.steerBusy || active.stopRequested || active.terminal)) return;
        if (!liveNow && !profileReady(activeProfile())) {
          showToast('请先配置本轮要使用的模型，附件仍在待发送队列。');
          openSettingsModal('models');
          return;
        }
        const q = queueForKey(qKey);
        const index = q.indexOf(msg);
        if (index === -1) return;
        if (!liveNow && msg.destination !== modelDestinationKey()) {
          msg.paused = '排队后的模型选择已变化，请核对当前模型，再次点击发送。';
          msg.destination = modelDestinationKey();
          renderQueue();
          return showToast(msg.paused);
        }
        const [picked] = q.splice(index, 1);
        if (!picked) return;
        renderQueue();
        if (liveNow) await steerActiveRun(picked.prompt);
        else runTurnStream(picked.prompt, {}, picked.draft);
      });
      tray.appendChild(item);
    });
  }

  function syncStreamingUI() {
    const run = getRunForSession(session.id);
    const running = !!run;
    $('btnSend').classList.toggle('hidden', running);
    $('btnAbort').classList.toggle('hidden', !running);
    $('btnSteer').classList.toggle('hidden', !running);
    $('btnQueue').classList.toggle('hidden', !running);
    $('btnSend').disabled = !!session.loading;
    $('btnAbort').disabled = !!session.loading || !!run && (!run.connected || run.terminal || run.stopRequested || run.stopWanted);
    $('btnSteer').disabled = !!session.loading || !!run && (!run.connected || run.terminal || run.steerBusy || run.stopRequested || run.stopWanted);
    $('btnQueue').disabled = !!session.loading || !!run && (!run.connected || run.terminal || run.stopRequested || run.stopWanted);
    renderQueue();
    onRunsChange(runningSessionIds());
  }

  function attachRunningSession(sid) {
    const run = sid ? getRunForSession(sid) : null;
    if (!run) {
      syncStreamingUI();
      return false;
    }
    if (run.mode === 'snapshot' && !run.snapshot) return false;
    session.id = sid;
    session.loading = false;
    if (run.title) session.title = run.title;
    if (run.mode === 'snapshot') {
      renderSnapshot(run, run.snapshot, true);
      if (!run.connected) {
        showReconnectState(run, '连接暂时中断，正在重新读取服务器状态。', 'offline');
        $('timeline').querySelectorAll('.approval-card [data-decision]').forEach(btn => { btn.disabled = true; });
      }
      run.watch?.wake();
      syncStreamingUI();
      return true;
    }
    session.events = run.events;
    const tl = $('timeline');
    tl.innerHTML = '';
    tl.appendChild(run.inner);
    $('mainPane')?.classList?.toggle('is-empty', false);
    tl.scrollTop = tl.scrollHeight;
    syncStreamingUI();
    return true;
  }

  function handlePrimarySubmit() {
    if (session.loading) return showToast('正在核对这条对话，请稍后发送。');
    if (!ensureDraftReady()) return;
    const rawText = $('promptInput').value.trim();
    const text = rawText || (pendingAttachments.length ? '请分析附带的文件。' : pendingImages.length ? '请分析附带的图片。' : '');
    if (!text) return;
    // Intent belongs to the Agent. The explicit attachment action opens a
    // scoped document task without trying to classify the user's language.
    if (isSessionStreaming(session.id)) {
      queueMessage(text);
    } else {
      runTurnStream(text);
    }
  }

  function queueMessage(text) {
    if (session.loading) return showToast('正在核对这条对话，请稍后发送。');
    if (!ensureDraftReady()) return;
    const msg = (text ?? $('promptInput').value).trim() || (pendingAttachments.length ? '请分析附带的文件。' : pendingImages.length ? '请分析附带的图片。' : '');
    if (!msg) return;
    if (!isSessionStreaming(session.id)) return runTurnStream(msg);
    const run = getRunForSession(session.id);
    if (!run?.connected || run.terminal || run.stopRequested || run.stopWanted) return showToast('请等待任务状态确认后再排队。');
    queueForKey(currentQueueKey()).push({ prompt: msg, draft: consumeDraft(), destination: modelDestinationKey(), projectId: scopeKey() });
    renderQueue();
    showToast('已加入队列，当前完成后自动发送');
  }

  async function steerActiveRun(overrideText) {
    const msg = (overrideText ?? $('promptInput').value).trim();
    if (!msg) return;
    const run = getRunForSession(session.id);
    if (session.loading || !run) return showToast('当前任务已结束或正在核对，请检查输入后重新发送。');
    if (run.steerBusy || run.terminal || run.stopRequested || run.stopWanted || !run.connected) return showToast('正在核对任务状态，请稍后插话。');
    if (!overrideText) {
      if (pendingAttachments.length || pendingImages.length || pendingReads.length) {
        return showToast('含附件的消息请加入队列，或等待当前任务结束后发送。');
      }
      $('promptInput').value = '';
      autoResize();
    }
    const targetSid = run.sessionId;
    const item = { prompt: msg, draft: { attachments: [], images: [] }, projectId: run.projectId, destination: modelDestinationKey() };
    if (!targetSid || !run.metaReady) {
      item.paused = '任务仍在启动，请核对任务状态后确认发送。';
      queueForKey(run.key).unshift(item);
      renderQueue();
      return showToast('任务正在启动，插话已保留在队列等待确认。');
    }
    run.steerBusy = true;
    item.steerAfter = run.events.at(-1)?.event_id;
    syncStreamingUI();
    try {
      const result = await sendRunAction(run, 'steer', { prompt: msg, project_id: run.projectId });
      if (result.steered !== true) throw new Error('插话未确认。');
      showToast('已插入当前任务');
    } catch {
      item.paused = '插话结果尚未确认，请核对对话历史后再决定是否发送。';
      item.steerUnknown = true;
      queueForKey(targetSid).unshift(item);
      reconcileSteers(run, run.events);
      showToast(item.paused);
    } finally {
      run.steerBusy = false;
      syncStreamingUI();
      run.watch?.wake();
    }
  }

  async function sendRunAction(run, action, body) {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 10000);
    try {
      const options = { method: 'POST', signal: controller.signal };
      if (body) {
        options.headers = { 'Content-Type': 'application/json' };
        options.body = JSON.stringify(body);
      }
      const res = await fetch(`/api/sessions/${encodeURIComponent(run.sessionId)}/${action}?project_id=${encodeURIComponent(run.projectId)}`, options);
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || '请求未确认，请核对任务状态。');
      return data;
    } finally {
      clearTimeout(timeout);
    }
  }

  async function requestStop(run) {
    if (run.stopRequested || run.terminal || !run.connected || run.projectId !== scopeKey() || activeRuns.get(run.key) !== run) return;
    if (!run.metaReady || !run.sessionId) {
      run.stopWanted = true;
      syncStreamingUI();
      return showToast('任务正在启动，完成连接后将请求停止。');
    }
    run.stopRequested = true;
    run.stopWanted = false;
    pauseQueue(run.key, '已请求停止，请核对结果后确认发送。');
    syncStreamingUI();
    try {
      const result = await sendRunAction(run, 'abort');
      if (typeof result.aborted !== 'boolean') throw new Error('停止请求未确认，请核对后重试。');
      if (!run.terminal) showToast(result.aborted ? '已请求停止，等待任务结束' : '正在核对服务器的最终状态');
    } catch (error) {
      run.stopRequested = false;
      if (!run.terminal) showToast(error.message || '停止请求未确认，请核对后重试。');
    } finally {
      run.watch?.wake();
      syncStreamingUI();
    }
  }

  async function abortActiveRun() {
    await getRunForSession(session.id)?.stop?.();
  }

  async function runTurnStream(prompt, options = {}, queuedDraft = null) {
    if (session.loading) return showToast('正在核对这条对话，请稍后发送。');
    if (isSessionStreaming(session.id)) return showToast('当前对话仍在运行，请稍后再试。');
    const continuing = !!options.continue_from;
    const standalone = continuing || !!options.parallel_tasks;
    if (!standalone && !queuedDraft && !ensureDraftReady()) return;
    const ap = activeProfile();
    if (!profileReady(ap)) {
      showToast('请先在模型管理中连接可用模型。');
      openSettingsModal('models');
      return;
    }
    const settings = runSettings();
    const detail = settings.output_detail || 'balanced';
    const projectId = settings.project_id || '';

    const draft = standalone ? { attachments: [], images: [] } : queuedDraft || consumeDraft();
    const imagesSnapshot = draft.images;
    const attachmentsSnapshot = draft.attachments;
    const initialDraftEpoch = draftEpoch;

    const tl = $('timeline');
    const runEvents = session.events;
    let runTitle = session.title || '对话';
    if (runEvents.length === 0) {
      tl.innerHTML = '';
      runTitle = prompt.slice(0, 28) || '新对话';
      session.title = runTitle;
      $('chatTitle').textContent = runTitle;
    }
    $('mainPane')?.classList?.toggle('is-empty', false);
    const inner = ensureInner();
    const initialSessionId = session.id;
    const draftQueueKey = currentQueueKey();
    const tempKey = initialSessionId || `__pending_${++runSeq}`;
    const run = {
      key: tempKey,
      sessionId: initialSessionId || null,
      title: runTitle,
      inner,
      events: runEvents,
      detail,
      projectId,
      mode: 'stream',
      connected: true,
      metaReady: false,
      stop: () => requestStop(run),
    };
    activeRuns.set(run.key, run);
    if (draftQueueKey !== tempKey && sessionQueues.has(draftQueueKey)) {
      queueForKey(tempKey).push(...queueForKey(draftQueueKey));
      sessionQueues.delete(draftQueueKey);
    }
    if (initialSessionId) {
      // A new manually authorized turn supersedes the old recovery grant.
      reconnect.clearToken(projectId, initialSessionId);
      rememberSession(initialSessionId);
    }
    syncStreamingUI();
    const isMounted = () => run.projectId === scopeKey() && tl.contains(inner) &&
      (session.id === run.sessionId || session.id === initialSessionId);

    const u = document.createElement('div');
    u.className = 'msg-user';
    if (imagesSnapshot.length > 0) {
      const imgWrap = document.createElement('div');
      imgWrap.className = 'msg-user-images';
      for (const img of imagesSnapshot) {
        const elImg = document.createElement('img');
        elImg.className = 'msg-user-thumb';
        elImg.src = img.previewUrl;
        elImg.alt = img.name;
        imgWrap.appendChild(elImg);
      }
      u.appendChild(imgWrap);
    }
    if (attachmentsSnapshot.length > 0) {
      const files = document.createElement('div');
      files.className = 'msg-user-attachments';
      attachmentsSnapshot.forEach(att => {
        const file = document.createElement('span');
        file.textContent = att.name;
        files.appendChild(file);
      });
      u.appendChild(files);
    }
    const textNode = document.createElement('div');
    textNode.textContent = prompt;
    u.appendChild(textNode);
    if (!continuing) inner.appendChild(u);
    inner.querySelector?.('.lz-resume')?.remove();
    inner.querySelector?.('.reconnect-state')?.remove();
    tl.scrollTop = tl.scrollHeight;

    let liveWrap = null;
    let liveThink = null;
    let liveThinkBody = null;
    let liveThinkArrow = null;
    let liveMsg = null;
    let liveRaw = '';
    let answerWrap = null;
    let reviewCard = null;
    let pendingReasoning = '';
    let renderTimer = null;
    let dirtyMsg = false;
    let dirtyThink = false;
    let dirtyScroll = false;
    let sawToolOrCheckpoint = false;
    let liveProcessGroup = null;
    const liveTools = new Map();
    const liveApprovals = new Map();
    const liveSubagents = new Map();
    const liveVerifiers = new Map();
    let terminalCard = null;
    let terminalSignal = null;
    let terminalReceived = false;
    let traceTerminalReceived = false;
    let terminalStatus = null;
    let runSessionId = initialSessionId;
    let definiteRejection = false;
    let runningConflict = false;
    let reader = null;
    let streamWatchdog = null;
    const streamController = typeof AbortController === 'function' ? new AbortController() : null;
    run.disconnect = () => streamController?.abort();
    const resetWatchdog = () => {
      clearTimeout(streamWatchdog);
      // The server sends SSE heartbeats during model calls. A dead socket
      // must not leave this view stuck forever with inactive controls.
      if (streamController) streamWatchdog = setTimeout(run.disconnect, 45000);
    };
    const seenEventIds = new Set(runEvents.map(event => event.event_id).filter(Boolean));

    const ensureProcessGroup = () => {
      if (!liveProcessGroup) {
        liveProcessGroup = createProcessGroup(true);
        inner.appendChild(liveProcessGroup.el);
      }
      return liveProcessGroup;
    };
    const finishProcessGroup = () => {
      if (liveProcessGroup) {
        liveProcessGroup.finish();
        liveProcessGroup = null;
      }
    };

    const isNearBottom = () =>
      typeof tl.clientHeight !== 'number'
      || typeof tl.scrollHeight !== 'number'
      || (tl.scrollHeight - tl.scrollTop - tl.clientHeight) < 120;

    const flushLiveRender = ({ forceScroll = false } = {}) => {
      if (renderTimer !== null) {
        clearTimeout(renderTimer);
        renderTimer = null;
      }
      const shouldScroll = forceScroll ? isNearBottom() : (dirtyScroll && isNearBottom());
      if (dirtyThink && liveThinkBody && pendingReasoning) {
        liveThinkBody.textContent += pendingReasoning;
        pendingReasoning = '';
      }
      if (dirtyMsg && liveMsg) {
        liveMsg.innerHTML = renderMarkdown(liveRaw);
      }
      dirtyThink = false;
      dirtyMsg = false;
      dirtyScroll = false;
      if (isMounted() && shouldScroll) {
        tl.scrollTop = tl.scrollHeight;
      }
    };

    const scheduleLiveRender = () => {
      if (renderTimer !== null) return;
      if (typeof window === 'undefined' || typeof window.requestAnimationFrame !== 'function') {
        flushLiveRender();
        return;
      }
      renderTimer = setTimeout(() => {
        renderTimer = null;
        flushLiveRender();
      }, 64);
    };

    const ensureWrap = () => {
      if (!liveWrap) {
        liveWrap = document.createElement('div');
        liveWrap.className = 'msg-assistant-wrap';
        inner.appendChild(liveWrap);
      }
      return liveWrap;
    };

    try {
      const resp = await fetch('/api/chat/stream', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        signal: streamController?.signal,
        body: JSON.stringify({
          session_id: initialSessionId,
          prompt,
          ...settings,
          ...options,
          supports_reconnect: true,
          model_override: settings.model_preference==='manual' ? ap.model : null,
          pinned_constraints: [],
          attachments: attachmentsSnapshot.map((a) => ({
            name: a.name,
            content: a.content,
            saved_path: a.saved_path,
          })),
          images: imagesSnapshot.map((img) => ({
            name: img.name,
            mime_type: img.mime_type,
            data_base64: img.data_base64,
          })),
        }),
      });

      if (!resp.ok) {
        const err = await resp.json().catch(() => ({ error: resp.statusText }));
        definiteRejection = true;
        runningConflict = resp.status === 409 && /会话.*任务.*运行/.test(err.error || '');
        // A definite HTTP rejection received before streaming can be edited and resent.
        // An unknown network outcome is intentionally never retried automatically.
        if (!standalone && isMounted() && initialDraftEpoch === draftEpoch) {
          if (!pendingReads.length && !pendingAttachments.length && !pendingImages.length && !$('promptInput').value.trim()) {
            pendingAttachments = attachmentsSnapshot;
            pendingImages = imagesSnapshot;
            $('promptInput').value = prompt;
            autoResize();
            renderAttachments();
          } else {
            queueForKey(run.key).unshift({ prompt, draft, projectId, destination: modelDestinationKey(), paused: '上次请求未被服务器接收，请核对后重新发送。' });
            renderQueue();
            showToast('本轮未发送，已保留在队列，核对后可重新发送。');
          }
        }
        throw new Error(err.error || '请求失败');
      }

      reader = resp.body.getReader();
      resetWatchdog();
      const decoder = new TextDecoder();
      let buf = '';

      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        resetWatchdog();
        buf += decoder.decode(value, { stream: true });

        let idx;
        while ((idx = buf.indexOf('\n\n')) !== -1) {
          const block = buf.slice(0, idx);
          buf = buf.slice(idx + 2);
          let evName = 'message';
          let dataStr = '';
          for (const line of block.split('\n')) {
            if (line.startsWith('event:')) evName = line.slice(6).trim();
            if (line.startsWith('data:')) dataStr += line.slice(5).trim();
          }
          if (!dataStr) continue;
          const payload = JSON.parse(dataStr);

          if (evName === 'meta') {
            if (typeof payload.session_id !== 'string' || !payload.session_id || (initialSessionId && payload.session_id !== initialSessionId)) {
              throw new Error('服务器返回的对话编号与请求不一致。');
            }
            runSessionId = payload.session_id;
            if (run.key !== runSessionId) {
              const discovered = activeRuns.get(runSessionId);
              if (discovered && discovered !== run) discovered.watch?.stop();
              if (sessionQueues.has(run.key)) {
                queueForKey(runSessionId).push(...queueForKey(run.key));
                sessionQueues.delete(run.key);
              }
              activeRuns.delete(run.key);
              run.key = runSessionId;
              run.sessionId = runSessionId;
              activeRuns.set(runSessionId, run);
            }
            run.metaReady = true;
            reconnect.saveToken(projectId, runSessionId, payload.resume_token);
            if (isMounted() && session.id === initialSessionId) {
              session.id = runSessionId;
              rememberSession(runSessionId);
            }
            onSessionStarted(runSessionId, run.title, projectId);
            syncStreamingUI();
            if (run.stopWanted) void requestStop(run);
          } else if (evName === 'resync') {
            throw new Error('服务器已要求重新同步任务状态。');
          } else if (evName === 'trace') {
            if (payload.event_id && seenEventIds.has(payload.event_id)) continue;
            if (payload.event_id) seenEventIds.add(payload.event_id);
            const k = payload.kind;
            let isDeltaEvent = false;
            if (k.type === 'llm_reasoning_delta') {
              isDeltaEvent = true;
              if (!liveThink) {
                liveThink = createThinkingBlock('', detail !== 'detailed');
                liveThinkBody = liveThink.querySelector('.thinking-body');
                liveThinkArrow = liveThink.querySelector('.th-arrow');
                if (detail === 'concise') {
                  ensureProcessGroup().addThinking(liveThink);
                } else {
                  ensureWrap().appendChild(liveThink);
                }
              }
              pendingReasoning += k.delta;
              dirtyThink = true;
              dirtyScroll = true;
              scheduleLiveRender();
            } else if (k.type === 'llm_text_delta') {
              isDeltaEvent = true;
              // A streamed paragraph may belong to a tool step. Decide on the final event.
              if (liveThink && detail !== 'detailed') {
                if (dirtyThink && liveThinkBody && pendingReasoning) {
                  liveThinkBody.textContent += pendingReasoning;
                  pendingReasoning = '';
                  dirtyThink = false;
                }
                liveThinkBody?.classList.add('hidden');
                if (liveThinkArrow) liveThinkArrow.innerHTML = ICONS.chevronRight;
              }
              if (!liveMsg) {
                liveMsg = document.createElement('div');
                liveMsg.className = 'msg-assistant md';
                ensureWrap().appendChild(liveMsg);
              }
              liveRaw += k.delta;
              dirtyMsg = true;
              dirtyScroll = true;
              scheduleLiveRender();
            } else if (k.type === 'llm_response') {
              flushLiveRender();
              answerWrap = null;
              if (liveThink && detail !== 'detailed') {
                liveThinkBody?.classList.add('hidden');
                if (liveThinkArrow) liveThinkArrow.innerHTML = ICONS.chevronRight;
              }
              runEvents.push(payload);
              if (k.content && k.content.trim()) {
                const progressText = detail === 'concise' && k.tool_calls?.length > 0;
                if (detail === 'concise' && !progressText) finishProcessGroup();
                if (!liveMsg) {
                  liveMsg = document.createElement('div');
                  liveMsg.className = 'msg-assistant md';
                  ensureWrap().appendChild(liveMsg);
                  liveMsg.innerHTML = renderMarkdown(k.content);
                }
                wireCopyButtons(liveMsg);
                ensureWrap().appendChild(buildReplyFooter(k.content, k.usage, k.latency_ms));
                if (progressText) ensureProcessGroup().addThinking(liveWrap);
                if (!k.tool_calls?.length) answerWrap = liveWrap;
              }
              liveWrap = null;
              liveThink = null;
              liveThinkBody = null;
              liveThinkArrow = null;
              liveMsg = null;
              liveRaw = '';
              pendingReasoning = '';
            } else if (k.type === 'task_review') {
              flushLiveRender();
              finishProcessGroup();
              runEvents.push(payload);
              if (k.state === 'reviewing' || k.state === 'incomplete') {
                markReviewDraft(answerWrap);
                answerWrap = null;
              }
              reviewCard = globalThis.LiziWorkbench?.drawTaskReview(inner, reviewCard, k) ?? reviewCard;
            } else if (typeof window !== 'undefined' && window.LiziWorkbench?.isEvidence(k)) {
              runEvents.push(payload);
              finishProcessGroup();
              window.LiziWorkbench.draw(inner, k, runSessionId);
            } else if (k.type === 'user_steered') {
              flushLiveRender();
              finishProcessGroup();
              answerWrap = null;
              runEvents.push(payload);
              reconcileSteers(run, runEvents);
              const d = document.createElement('div');
              d.className = 'msg-steer';
              d.innerHTML = `<span class="steer-tag">插话</span>${escapeHtml(k.content)}`;
              inner.appendChild(d);
            } else if (k.type === 'tool_approval_requested') {
              flushLiveRender();
              runEvents.push(payload);
              const c = createApprovalCard(k.request_id, k.call, true, k.preview, runSessionId, projectId);
              liveApprovals.set(k.request_id, c);
              inner.appendChild(c);
              if (!isMounted()) showToast(`对话「${run.title}」需要确认审批`);
            } else if (k.type === 'tool_approval_resolved') {
              runEvents.push(payload);
              const c = liveApprovals.get(k.request_id);
              if (c) updateApprovalCard(c, k.decision);
            } else if (k.type === 'tool_call_started') {
              sawToolOrCheckpoint = true;
              flushLiveRender();
              if (liveThink && detail !== 'detailed') {
                liveThinkBody?.classList.add('hidden');
                if (liveThinkArrow) liveThinkArrow.innerHTML = ICONS.chevronRight;
              }
              runEvents.push(payload);
              const c = createToolCard(k.call, detail);
              const group = detail === 'concise' ? ensureProcessGroup() : null;
              liveTools.set(k.call.id, { card: c, group });
              if (group) {
                const sum = friendlyToolSummary(k.call);
                group.addStep(
                  c,
                  sum ? `${friendlyToolLabel(k.call.name)} ${sum}` : friendlyToolLabel(k.call.name)
                );
              } else {
                inner.appendChild(c);
              }
            } else if (k.type === 'tool_call_completed') {
              sawToolOrCheckpoint = true;
              runEvents.push(payload);
              globalThis.LiziWorkbench?.drawPlan?.(inner, runEvents, k.result);
              const entry = liveTools.get(k.result.call_id);
              const label = friendlyToolLabel(k.result.tool_name);
              if (entry) {
                updateToolCard(entry.card, k.result, detail);
                entry.group?.recordResult(k.result.ok, k.result.duration_ms, `${label}失败`, k.result.content);
              } else if (detail === 'concise' && k.result.ok === false) {
                const c = createToolCard({ name: k.result.tool_name, arguments: {} }, detail);
                updateToolCard(c, k.result, detail);
                const group = ensureProcessGroup();
                group.addStep(c, label);
                group.recordResult(false, k.result.duration_ms, `${label}失败`, k.result.content);
              }
            } else if (k.type === 'subagent_started') {
              flushLiveRender();
              runEvents.push(payload);
              const c = createSubagentCard(k.subagent_id, k.task, k.read_only);
              liveSubagents.set(k.subagent_id, c);
              if (detail === 'concise') ensureProcessGroup().addStep(c, '分派子任务');
              else inner.appendChild(c);
            } else if (k.type === 'subagent_completed') {
              runEvents.push(payload);
              const c = liveSubagents.get(k.subagent_id);
              if (c) updateSubagentCard(c, k.summary, k.steps);
            } else if (k.type === 'verifier_started') {
              sawToolOrCheckpoint = true;
              flushLiveRender();
              runEvents.push(payload);
              const key = `${k.attempt}:${k.command}`;
              const c = createVerifierCard(k.command, k.attempt);
              const group = detail === 'concise' ? ensureProcessGroup() : null;
              liveVerifiers.set(key, { card: c, group });
              if (group) group.addStep(c, '自动验证');
              else inner.appendChild(c);
            } else if (k.type === 'verifier_completed') {
              sawToolOrCheckpoint = true;
              runEvents.push(payload);
              const key = `${k.attempt}:${k.command}`;
              let entry = liveVerifiers.get(key);
              if (!entry) {
                const card = createVerifierCard(k.command, k.attempt);
                const group = detail === 'concise' ? ensureProcessGroup() : null;
                if (group) group.addStep(card, '自动验证');
                else inner.appendChild(card);
                entry = { card, group };
              }
              updateVerifierCard(entry.card, k.passed, k.output, k.attempt);
              entry.group?.recordResult(k.passed, 0, `第 ${k.attempt || 1} 次自动验证失败`, k.output);
            } else if (k.type === 'memory_saved') {
              runEvents.push(payload);
              const note = createMemorySavedNote(k.content, k.scope);
              if (detail === 'concise') ensureProcessGroup().addStep(note, '记住偏好');
              else inner.appendChild(note);
            } else if (k.type === 'checkpoint_created') {
              sawToolOrCheckpoint = true;
              runEvents.push(payload);
              if (isMounted()) syncCheckpointsHeader();
            } else if (k.type === 'user_message') {
              runEvents.push(payload);
            } else if (k.type === 'turn_completed') {
              flushLiveRender();
              finishProcessGroup();
              runEvents.push(payload);
              terminalReceived = true;
              traceTerminalReceived = true;
              terminalStatus = k.status;
              run.terminal = true;
              const error = k.status === 'error' ? k.final_answer : undefined;
              finalizeTaskReview(reviewCard, k);
              terminalCard = renderTurnStatus(inner, terminalCard, { ...k, error }, terminalSignal?.reason);
            } else {
              const signal = turnStatusSignal(k);
              if (signal) {
                runEvents.push(payload);
                terminalSignal = signal;
              }
            }
            if (isMounted() && !isDeltaEvent && isNearBottom()) {
              tl.scrollTop = tl.scrollHeight;
            }
          } else if (evName === 'done') {
            flushLiveRender();
            finishProcessGroup();
            terminalReceived = true;
            terminalStatus = payload.status || terminalStatus;
            run.terminal = true;
            finalizeTaskReview(reviewCard, payload);
            terminalCard = renderTurnStatus(inner, terminalCard, payload, terminalSignal?.reason);
            if (isMounted() && isNearBottom()) tl.scrollTop = tl.scrollHeight;
          }
        }
      }
      if (!terminalReceived) throw new Error('连接暂时中断，正在重新核对服务器状态。');
    } catch (e) {
      if (!terminalReceived) {
        if (definiteRejection) renderTurnStatus(inner, terminalCard, { status: 'error' }, e.message);
        else if (!runSessionId) {
          renderTurnStatus(inner, terminalCard, { status: 'disconnected' }, '暂时无法确认新对话是否已在服务器启动，请重新连接并核对会话列表。');
        }
        if (isMounted()) tl.scrollTop = tl.scrollHeight;
      }
    } finally {
      flushLiveRender();
      if (liveMsg) wireCopyButtons(liveMsg);
      finishProcessGroup();
      clearTimeout(streamWatchdog);
      if (reader) await reader.cancel().catch(() => {});
      if (runSessionId && !traceTerminalReceived && (!definiteRejection || runningConflict)) {
        // Keep the same run registered while the original connection is gone.
        // The only requests from here are reads of its durable server events.
        run.connected = false;
        run.metaReady = true;
        run.terminal = false;
        pauseQueue(run.key, '连接曾中断，请核对运行结果后确认发送。');
        if (mounted(run)) {
          showReconnectState(run, '连接暂时中断，正在重新读取服务器状态。', 'offline');
          inner.querySelectorAll('.approval-card [data-decision]').forEach(button => { button.disabled = true; });
        }
        monitorRun(run);
        return;
      }
      if (activeRuns.get(run.key) === run) activeRuns.delete(run.key);
      if (runSessionId) {
        if (traceTerminalReceived && ['verified', 'unverified'].includes(terminalStatus)) clearCompletedSelection(run);
        else reconnect.clearToken(projectId, runSessionId);
      } else if (isMounted() && sessionQueues.has(run.key)) {
        pauseQueue(run.key, '任务状态尚未确认，请核对后决定是否发送。');
        queueForKey(draftQueueKey).push(...queueForKey(run.key));
        sessionQueues.delete(run.key);
      }
      syncStreamingUI();
      if (traceTerminalReceived && isMounted() && detail !== runSettings().output_detail) {
        timeline.renderTimeline();
      }
      if (!isMounted() && terminalReceived) {
        showToast(`对话「${run.title}」已结束`);
      }
      if (sawToolOrCheckpoint || !$('gitDrawerBackdrop')?.classList?.contains('hidden')) {
        loadGitDiff();
      }
      const runQueue = queueForKey(runSessionId || draftQueueKey);
      const succeeded = traceTerminalReceived && ['verified', 'unverified'].includes(terminalStatus) && !run.stopRequested;
      if (!succeeded || !isMounted() || run.steerBusy) {
        pauseQueue(runSessionId || draftQueueKey, '请打开原对话核对任务结果后确认发送。');
      }
      if (isMounted() && runSessionId && !runQueue.length && typeof window!=='undefined') {
        window.LiziContinuity?.refresh(runSessionId);
      }
      if (succeeded && isMounted() && runQueue.length > 0) {
        const nextMsg = runQueue[0];
        if (!nextMsg.paused && !profileReady(activeProfile())) {
          nextMsg.paused = '模型尚未配置，请选择模型后确认发送。';
          showToast(nextMsg.paused);
        }
        if (!nextMsg.paused && nextMsg.destination && nextMsg.destination !== modelDestinationKey()) {
          nextMsg.paused = '排队后模型选择已变化，请重新确认消息的发送对象。';
          showToast(nextMsg.paused);
        }
        if (!nextMsg.paused && nextMsg.projectId !== scopeKey()) nextMsg.paused = '项目已变化，请核对原对话。';
        if (!nextMsg.paused) {
          runQueue.shift();
          runTurnStream(nextMsg.prompt, {}, nextMsg.draft);
        }
      }
      renderQueue();
      if (projectId === scopeKey()) void loadSessions().catch(() => {});
    }
  }

  function autoResize() {
    const ta = $('promptInput');
    ta.style.height = 'auto';
    ta.style.height = Math.min(180, ta.scrollHeight) + 'px';
  }

  return {
    autoResize, handleFilesSelected, handlePrimarySubmit, queueMessage, steerActiveRun, abortActiveRun, clearDraft,
    continueFrom: (lastEventId) => runTurnStream('', { continue_from: lastEventId }),
    startWorkers: (prompt, tasks) => runTurnStream(prompt, { parallel_tasks:tasks }),
    isStreaming: () => isSessionStreaming(session.id),
    isSessionStreaming,
    hasAnyStreaming,
    runningSessionIds,
    attachRunningSession,
    syncStreamingUI,
    rememberSession, recentSessionId, acceptSessionSnapshot, watchRunningSessions,
  };
}
