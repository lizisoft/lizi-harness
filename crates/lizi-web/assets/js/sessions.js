function createSessions({
  $, session, ICONS, escapeHtml, showToast, renderTimeline, loadGitDiff,
  isStreaming = () => false,
  attachRunningSession = () => false,
  onViewChanged = () => {},
  getRunningSessionIds = () => new Set(),
  onScopeChange = () => {},
  onSessionsChange = () => {},
  getScopeKey = () => '',
  onSnapshot = null,
  onRunningSessions = () => {},
  onSessionSelected = () => {},
  confirmDialog = ({ message }) => Promise.resolve(typeof confirm === 'function' ? confirm(message) : true),
}) {
  let allSessions = [];
  let openSeq = 0;
  let openAbort = null;
  let listSeq = 0;
  let retryOpen = null;
  let retryTimer = null;

  let closeMenu = null;
  const changing = new Set();

  function toggleMenu(trigger, menu) {
    const wasOpen = trigger.getAttribute('aria-expanded') === 'true';
    closeMenu?.();
    if (wasOpen) return;
    const controller = new AbortController();
    const options = { signal: controller.signal, capture: true };
    const anchor = trigger.getBoundingClientRect();
    // Keep the popover out of a scrolling or transformed sidebar.
    document.body.appendChild(menu);
    menu.hidden = false;
    trigger.setAttribute('aria-expanded', 'true');
    const left = Math.max(6, Math.min(innerWidth - menu.offsetWidth - 6, anchor.right - menu.offsetWidth));
    const top = anchor.bottom + menu.offsetHeight + 10 <= innerHeight
      ? anchor.bottom + 4 : Math.max(6, anchor.top - menu.offsetHeight - 4);
    Object.assign(menu.style, {left: left + 'px', top: top + 'px'});
    closeMenu = (focus = false) => {
      controller.abort();
      trigger.setAttribute('aria-expanded', 'false');
      menu.hidden = true;
      trigger.parentElement?.appendChild(menu);
      closeMenu = null;
      if (focus) trigger.focus({preventScroll:true});
    };
    const dismiss = e => {
      if (!menu.contains(e.target) && !trigger.contains(e.target)) closeMenu?.();
    };
    document.addEventListener('pointerdown', dismiss, options);
    document.addEventListener('focusin', dismiss, options);
    document.addEventListener('scroll', e => { if (e.target !== menu) closeMenu?.(); }, options);
    window.addEventListener('resize', () => closeMenu?.(), options);
    document.addEventListener('keydown', e => {
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        closeMenu?.(true);
      }
    }, options);
    menu.querySelector('button').focus({preventScroll:true});
  }

  function syncActiveSessionRow(activeId, loading = false) {
    const el = $('sessionList');
    const rows = el?.querySelectorAll?.('.session-row');
    if (!rows) return;
    for (const r of rows) {
      const match = r.dataset?.sid === activeId;
      r.classList.toggle('active', match);
      r.classList.toggle('is-loading', loading && match);
    }
  }

  // ==================== CLEAN SESSIONS SIDEBAR (Pinned / Recent / Archived) ====================
  async function loadSessions() {
    const seq = ++listSeq;
    const projectId = getScopeKey();
    const archived = session.showArchived;
    const res = await fetch(`/api/sessions?archived=${archived}&project_id=${encodeURIComponent(projectId)}`, { cache: 'no-store' });
    const data = await res.json();
    if (seq !== listSeq || projectId !== getScopeKey() || archived !== session.showArchived) return null;
    if (!res.ok) throw new Error(data.error || '读取会话列表失败');
    allSessions = data.sessions || [];
    onRunningSessions(data.running_session_ids || [], projectId, allSessions);
    renderSessionList();
    onSessionsChange(allSessions, session.showArchived);
    return allSessions.reduce((latest,item)=>!latest||Date.parse(item.updated_at)>Date.parse(latest.updated_at)?item:latest,null);
  }

  function renderSessionList() {
    closeMenu?.();
    const scope = getScopeKey();
    const el = $('sessionList');
    el.innerHTML = '';

    const q = session.searchQuery.trim().toLowerCase();
    const sessions = q
      ? allSessions.filter((s) => String(s.title || '').toLowerCase().includes(q))
      : allSessions;

    if (sessions.length === 0) {
      el.innerHTML = `<div class="ws-empty">${
        q ? '没有匹配的对话' : (session.showArchived ? '没有已归档对话' : '暂无对话')
      }</div>`;
      return;
    }

    const pinned = sessions.filter((s) => s.pinned);
    const regular = sessions.filter((s) => !s.pinned);

    const appendGroup = (label, items) => {
      if (items.length === 0) return;
      const h = document.createElement('div');
      h.className = 'sb-group-label';
      h.textContent = label;
      el.appendChild(h);

      const runningIds = getRunningSessionIds();
      for (const s of items) {
        const row = document.createElement('div');
        row.className = 'session-row'
          + (s.session_id === session.id ? ' active' : '')
          + (runningIds.has(s.session_id) ? ' is-running' : '');
        row.dataset.sid = s.session_id;
        row.innerHTML = `
          <span class="session-running-dot" aria-label="运行中" title="运行中"></span>
          <button type="button" class="session-title" title="${escapeHtml(s.title)}">${escapeHtml(s.title)}</button>
          <div class="session-ops">
            <button type="button" class="op-btn session-more" aria-label="对话操作" aria-expanded="false" title="对话操作">···</button>
            <div class="session-menu" hidden>
            <button class="op-btn${s.pinned ? ' is-pinned' : ''}" data-op="pin" title="${s.pinned ? '取消置顶' : '置顶'}">${ICONS.pin}</button>
            <button class="op-btn" data-op="rename" title="重命名">${ICONS.rename}</button>
            <button class="op-btn" data-op="archive" title="${s.archived ? '移出归档' : '归档'}">${ICONS.archive}</button>
            <button class="op-btn danger" data-op="delete" title="删除">${ICONS.trash}</button>
            </div>
          </div>
        `;
        const trigger = row.querySelector('.session-more');
        const menu = row.querySelector('.session-menu');
        trigger.addEventListener('click', e => {
          e.stopPropagation();
          if (scope === getScopeKey()) toggleMenu(trigger, menu);
        });
        for (const item of menu.querySelectorAll('button')) {
          item.type = 'button';
          item.append(item.title);
        }
        row.addEventListener('click', (e) => {
          if (e?.target?.closest?.('.session-ops, .session-rename-input')) return;
          return openSession(s.session_id, s.title);
        });
        row.querySelector('.session-title').addEventListener('click', (e) => {
          e?.stopPropagation?.();
          return openSession(s.session_id, s.title);
        });
        row.querySelector('[data-op="pin"]').addEventListener('click', async (e) => {
          e.stopPropagation();
          closeMenu?.(true);
          await changeSession(s.session_id, scope, { pinned: !s.pinned });
        });
        row.querySelector('[data-op="rename"]').addEventListener('click', (e) => {
          e.stopPropagation();
          closeMenu?.();
          if (scope !== getScopeKey()) return;
          const titleEl = row.querySelector('.session-title');
          row.classList.add('is-renaming');
          const inp = document.createElement('input');
          inp.type = 'text';
          inp.className = 'session-rename-input';
          inp.value = s.title;
          inp.setAttribute('aria-label', '对话名称');
          titleEl.replaceWith(inp);
          inp.focus();
          inp.select();
          const restore = () => {
            inp.replaceWith(titleEl);
            row.classList.remove('is-renaming');
          };
          const commit = async () => {
            const val = inp.value.trim();
            restore();
            if (!val || val === s.title || scope !== getScopeKey()) return;
            if (await changeSession(s.session_id, scope, {title:val}) && session.id === s.session_id && scope === getScopeKey()) {
              session.title = val;
              $('chatTitle').textContent = val;
            }
          };
          inp.addEventListener('blur', commit, {once:true});
          inp.addEventListener('keydown', (ev) => {
            if (ev.isComposing || ev.keyCode === 229) return;
            if (ev.key === 'Enter') { ev.preventDefault(); inp.blur(); }
            if (ev.key === 'Escape') {
              ev.preventDefault();
              ev.stopPropagation();
              inp.removeEventListener('blur', commit);
              restore();
              titleEl.focus({preventScroll:true});
            }
          });
        });
        row.querySelector('[data-op="archive"]').addEventListener('click', async (e) => {
          e.stopPropagation();
          closeMenu?.(true);
          if (await changeSession(s.session_id, scope, { archived: !s.archived })) {
            showToast(s.archived ? '已恢复到最近对话' : '已归档');
          }
        });
        row.querySelector('[data-op="delete"]').addEventListener('click', async (e) => {
          e.stopPropagation();
          closeMenu?.(true);
          if (getRunningSessionIds().has(s.session_id)) return showToast('请先停止该对话的运行任务。');
          const ok = await confirmDialog({
            title: '删除对话',
            message: `确定要删除「${s.title}」吗？删除后将无法恢复。`,
            confirmText: '删除',
            cancelText: '取消',
            danger: true,
          });
          if (!ok || scope !== getScopeKey()) return;
          if (getRunningSessionIds().has(s.session_id)) return showToast('请先停止该对话的运行任务。');
          if (await changeSession(s.session_id, scope, null)) {
            if (session.id === s.session_id) resetToNewChat();
            showToast('已删除');
          }
        });
        el.appendChild(row);
      }
    };

    if (session.showArchived) {
      appendGroup('已归档', sessions);
    } else {
      appendGroup('置顶', pinned);
      appendGroup('最近', regular);
    }
  }

  async function changeSession(sid, scope, body) {
    if (scope !== getScopeKey() || changing.has(sid)) return false;
    changing.add(sid);
    try {
      const url = `/api/sessions/${encodeURIComponent(sid)}?project_id=${encodeURIComponent(scope)}`;
      const r = await fetch(url, body === null ? { method:'DELETE' } : {
        method:'PATCH', headers:{'Content-Type':'application/json'}, body:JSON.stringify(body),
      });
      if (scope !== getScopeKey()) return false;
      if (!r.ok) {
        const data = await r.json().catch(() => ({}));
        showToast(data.error || '未能修改对话，请稍后重试。');
        return false;
      }
      await loadSessions().catch(() => showToast('已更新对话，列表暂未刷新。'));
      return scope === getScopeKey();
    } catch {
      if (scope === getScopeKey()) showToast('连接中断，请刷新列表核对操作结果。');
      return false;
    } finally {
      changing.delete(sid);
    }
  }

  function upsertRunningSession(sid, title) {
    if (!sid || session.showArchived) return;
    if (!allSessions.some((s) => s.session_id === sid)) {
      allSessions.unshift({
        session_id: sid,
        title: title || '新对话',
        pinned: false,
        archived: false,
        updated_at: new Date().toISOString(),
      });
      renderSessionList();
      onSessionsChange(allSessions, false);
    }
  }

  function syncRunningDots(runningIds) {
    const el = $('sessionList');
    const rows = el?.querySelectorAll?.('.session-row');
    if (!rows) return;
    for (const r of rows) {
      r.classList.toggle('is-running', runningIds.has(r.dataset?.sid));
    }
  }

  function resetToNewChat() {
    invalidateOpen();
    onScopeChange();
    session.id = null;
    session.title = '新对话';
    session.events = [];
    session.loading = false;
    onSessionSelected(null);
    $('chatTitle').textContent = '新对话';
    renderTimeline();
    syncCheckpointsHeader();
    onViewChanged();
  }

  function invalidateOpen() {
    closeMenu?.();
    ++openSeq;
    openAbort?.abort();
    openAbort = null;
    clearTimeout(retryTimer);
    retryOpen = null;
  }

  function showLoading(message, retry) {
    const tl = $('timeline');
    $('mainPane')?.classList.remove('is-empty');
    tl.replaceChildren();
    const inner = document.createElement('div');
    inner.className = 'timeline-inner';
    const notice = document.createElement('div');
    notice.className = 'reconnect-state';
    notice.dataset.state = retry ? 'offline' : 'loading';
    notice.setAttribute('role', 'status');
    notice.textContent = message;
    if (retry) {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'btn-outline';
      button.textContent = '重新连接';
      button.addEventListener('click', retry);
      notice.appendChild(button);
    }
    inner.appendChild(notice);
    tl.appendChild(inner);
  }

  if (typeof window !== 'undefined') window.addEventListener('online', () => retryOpen?.());

  async function openSession(sid, title) {
    if (sid === session.id && !session.loading && isStreaming()) return;
    title = allSessions.find(item => item.session_id === sid)?.title || title;
    invalidateOpen();
    const reqSeq = openSeq;
    const projectId = getScopeKey();
    const current = () => reqSeq === openSeq && projectId === getScopeKey() && sid === session.id;
    if (session.id !== sid) onScopeChange();
    $('cpPopover')?.classList?.add('hidden');
    $('modelPopover')?.classList?.add('hidden');
    $('modePopover')?.classList?.add('hidden');
    if (attachRunningSession(sid)) {
      session.loading = false;
      onSessionSelected(sid);
      $('chatTitle').textContent = session.title || title || '对话';
      syncActiveSessionRow(sid, false);
      syncCheckpointsHeader();
      onViewChanged();
      return;
    }
    session.id = sid;
    session.title = title || '对话';
    session.events = [];
    session.loading = true;
    onSessionSelected(sid);
    $('chatTitle').textContent = session.title;
    syncActiveSessionRow(sid, true);
    // The previous conversation must not stay actionable under the new ID
    // while its history is being loaded.
    showLoading('正在读取对话与任务状态…');
    syncCheckpointsHeader();
    onViewChanged();
    const ctrl = typeof AbortController === 'function' ? new AbortController() : null;
    openAbort = ctrl;
    const timer = ctrl ? setTimeout(() => ctrl.abort(), 15000) : null;
    try {
      const data = await globalThis.LiziReconnect.read(sid, projectId, ctrl?.signal);
      if (!current()) return;
      session.loading = false;
      onSessionSelected(sid);
      if (onSnapshot) onSnapshot(sid, data);
      else {
        session.events = data.events;
        renderTimeline(data.running, data.pending_approval_ids || []);
        globalThis.LiziContinuity?.render(sid, data.interruption);
      }
      syncCheckpointsHeader();
      syncActiveSessionRow(sid, false);
      onViewChanged();
    } catch (err) {
      if (!current()) return;
      session.loading = true;
      retryOpen = () => { if (current()) void openSession(sid, title); };
      const retry = () => retryOpen?.();
      const message = err?.status
        ? `${err.message} 请核对当前项目或重新打开对话。`
        : '暂时无法连接，正在重新读取这条对话。';
      showLoading(message, retry);
      syncActiveSessionRow(sid, true);
      onViewChanged();
      if (!err?.status || err.status >= 500) retryTimer = setTimeout(retry, 1800);
    } finally {
      if (timer !== null) clearTimeout(timer);
      if (openAbort === ctrl) openAbort = null;
    }
  }

  function syncCheckpointsHeader() {
    const cps = [];
    let turn = 0;
    for(const event of session.events) {
      if(event.kind.type==='user_message')turn++;
      if(event.kind.type==='checkpoint_created')cps.push({id:event.kind.checkpoint_id,path:event.kind.path,
        turn,serial:cps.length+1,time:event.timestamp});
    }

    const hasTurns = session.events.some((e) => e.kind.type === 'user_message');
    $('btnCheckpointsMenu').classList.toggle('hidden', cps.length === 0 && !hasTurns);
    $('cpCount').textContent = String(cps.length);

    const list = $('cpPopoverList');
    list.innerHTML = '';
    const all = document.createElement('button');
    all.className = 'btn-outline recovery-open';
    all.textContent = '恢复历史版本 / 回合';
    all.addEventListener('click', () => openRecovery());
    list.appendChild(all);
    if (cps.length === 0) {
      const empty = document.createElement('div');
      empty.className = 'cp-pop-empty';
      empty.textContent = '当前对话暂无文件修改检查点，可直接按回合恢复对话分支。';
      list.appendChild(empty);
    }
    for (const cp of cps.slice().reverse()) {
      const row = document.createElement('div');
      row.className = 'cp-pop-row';
      row.innerHTML = `
        <span class="cp-pop-version" title="${escapeHtml(cp.path)}"><strong>${escapeHtml(cp.path)}</strong>
          <small>${cp.turn?'第 '+cp.turn+' 轮　':''}第 ${cp.serial} 次变更　${cp.time?new Date(cp.time).toLocaleTimeString('zh-CN',{hour12:false}):''}</small></span>
        <button class="btn-outline" style="padding:3px 9px;font-size:11.5px">回滚</button>
      `;
      row.querySelector('button').addEventListener('click', () => openRecovery(cp.id));
      list.appendChild(row);
    }
  }

  async function openRecovery(initialCheckpoint) {
    if (!session.id) return;
    if(isStreaming())return showToast('本轮任务还在运行，结束后可以恢复。');
    const sid = session.id;
    const title = session.title;
    const base = `/api/sessions/${encodeURIComponent(sid)}/recovery`;
    $('cpPopover').classList.add('hidden');
    document.querySelector('.recovery-dialog')?.close();
    const dialog = document.createElement('dialog');
    dialog.className = 'recovery-dialog';
    dialog.setAttribute('aria-labelledby', 'recoveryTitle');
    dialog.innerHTML = `
      <header class="recovery-header">
        <div><h2 id="recoveryTitle">恢复历史版本</h2><p>选择历史回合或具体文件操作，确认文件变更后恢复。</p></div>
        <button class="op-btn recovery-close" aria-label="关闭">×</button>
      </header>
      <div class="recovery-controls">
        <label>历史回合<select class="recovery-turn" disabled></select></label>
        <label>恢复范围<select class="recovery-scope" disabled>
          <option value="turn">回到所选回合开始前（含后续改动）</option>
          <option value="action">具体文件操作之前</option>
        </select></label>
        <label class="recovery-action-label hidden">文件操作<select class="recovery-action"></select></label>
        <label>恢复方式<select class="recovery-mode" disabled>
          <option value="files">仅恢复文件</option>
          <option value="conversation">仅恢复对话</option>
          <option value="both">恢复文件和对话</option>
        </select></label>
      </div>
      <div class="recovery-description" aria-live="polite"></div>
      <div class="recovery-body" aria-live="polite"><p class="recovery-empty">正在读取历史回合…</p></div>
      <footer class="recovery-footer">
        <span class="recovery-summary"></span>
        <div><button class="btn-outline recovery-cancel">取消</button><button class="recovery-confirm" disabled>确认恢复</button></div>
      </footer>
    `;
    document.body.appendChild(dialog);
    dialog.addEventListener('close', () => dialog.remove(), { once: true });
    dialog.querySelector('.recovery-close').addEventListener('click', () => dialog.close());
    dialog.querySelector('.recovery-cancel').addEventListener('click', () => dialog.close());
    dialog.showModal();

    const turnSelect = dialog.querySelector('.recovery-turn');
    const scope = dialog.querySelector('.recovery-scope');
    const actionSelect = dialog.querySelector('.recovery-action');
    const mode = dialog.querySelector('.recovery-mode');
    const body = dialog.querySelector('.recovery-body');
    const description = dialog.querySelector('.recovery-description');
    const summary = dialog.querySelector('.recovery-summary');
    const submit = dialog.querySelector('.recovery-confirm');
    let catalog, files = [], checked = new Set(), head, previewNumber = 0, loading = false, committing = false;
    const formatTime = (time) => new Date(time).toLocaleString('zh-CN', { hour12: false });
    const currentTurn = () => catalog?.turns.find((turn) => turn.event_id === turnSelect.value);
    const available = (file) => ['restore', 'delete', 'unchanged'].includes(file.status);
    const selected = () => files.filter((file) => checked.has(file.checkpoint_id));
    const shortHash = (hash) => hash ? hash.slice(0, 10) : '不存在';
    const versionLabel = (hash, bytes) => hash ? `${shortHash(hash)} · ${bytes} 字节` : '不存在';
    const labels = { restore: '恢复', delete: '删除', conflict: '冲突', expired: '已过期', unchanged: '无需修改' };

    async function request(url, data) {
      const response = await fetch(url, data === undefined ? undefined : {
        method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(data),
      });
      const result = await response.json();
      if (!response.ok) throw new Error(result.error || '读取恢复记录失败');
      return result;
    }

    function renderSummary() {
      const selection = selected();
      const changed = selection.filter((file) => file.status !== 'unchanged').length;
      const deletes = selection.filter((file) => file.status === 'delete').length;
      summary.textContent = loading ? '正在核对版本…' : (mode.value === 'conversation'
        ? '将创建历史对话分支'
        : `已选择 ${selection.length} 个文件，实际改动 ${changed} 个${deletes ? `（删除 ${deletes} 个）` : ''}`);
      submit.disabled = loading || committing || !head || mode.selectedOptions[0]?.disabled || (mode.value !== 'conversation' && selection.length === 0);
    }

    function renderFiles(error) {
      body.replaceChildren();
      if (error || !files.length) {
        const empty = document.createElement('p');
        empty.className = 'recovery-empty' + (error ? ' recovery-error' : '');
        empty.textContent = error || (mode.value === 'conversation' ? '从本轮用户消息之前建立对话分支。原对话和后续消息保留。' : '此范围内没有文件快照。');
        body.appendChild(empty);
        renderSummary();
        return;
      }
      const opts = files.filter(available);
      const controls = document.createElement('div');
      controls.className = 'recovery-select-all';
      controls.innerHTML = `<label><input type="checkbox" ${opts.length ? '' : 'disabled'}> 选择全部可恢复文件 (${opts.length}/${files.length})</label>`;
      const toggle = controls.querySelector('input');
      toggle.checked = opts.length > 0 && opts.every((f) => checked.has(f.checkpoint_id));
      toggle.indeterminate = !toggle.checked && opts.some((f) => checked.has(f.checkpoint_id));
      toggle.addEventListener('change', () => {
        checked = new Set(toggle.checked ? opts.map((file) => file.checkpoint_id) : []);
        renderFiles();
      });
      body.appendChild(controls);
      for (const file of files) {
        const row = document.createElement('article');
        row.className = `recovery-file status-${file.status}`;
        row.innerHTML = `
          <div class="recovery-file-head">
            <input type="checkbox" aria-label="选择 ${escapeHtml(file.path)}" ${checked.has(file.checkpoint_id) ? 'checked' : ''} ${available(file) ? '' : 'disabled'}>
            <div class="recovery-file-info"><strong title="${escapeHtml(file.path)}">${escapeHtml(file.path)}</strong><small>${escapeHtml(formatTime(file.time))} · ${escapeHtml(file.reason)}</small></div>
            <span class="recovery-badge">${labels[file.status] || '异常'}</span>
          </div>
          <p class="recovery-file-message">${escapeHtml(file.message)}${file.versions > 1 ? ` · 核对 ${file.versions} 次版本操作` : ''}</p>
          <details class="recovery-diff">
            <summary>查看前后差异与版本</summary>
            <div class="recovery-version-pair">
              <div><b>当前版本</b><code title="${escapeHtml(file.current_sha256 || '')}">${escapeHtml(file.version_known ? versionLabel(file.current_sha256, file.current_bytes) : '未核实')}</code></div>
              <div><b>目标版本</b><code title="${escapeHtml(file.target_sha256 || '')}">${escapeHtml(file.version_known ? versionLabel(file.target_sha256, file.target_bytes) : '未核实')}</code></div>
            </div>
          </details>`;
        const details = row.querySelector('details');
        if (file.before !== null && file.after !== null) {
          const captions = document.createElement('p');
          captions.className = 'recovery-diff-note';
          captions.textContent = `内容对比 · 第 ${file.first_line || 1} 行起${file.preview_truncated ? '（预览已截断）' : ''}`;
          details.appendChild(captions);
          const diff = document.createElement('div');
          diff.className = 'recovery-diff-pair';
          for (const [caption, value] of [['当前', file.before], ['恢复后', file.after]]) {
            const column = document.createElement('div');
            const label = document.createElement('b');
            label.textContent = caption;
            const pre = document.createElement('pre');
            pre.textContent = value || '（空 / 不存在）';
            column.append(label, pre);
            diff.appendChild(column);
          }
          details.appendChild(diff);
        } else {
          const note = document.createElement('p');
          note.className = 'recovery-diff-note';
          note.textContent = '此版本的文本预览不可用，请核对版本标识和恢复状态。';
          details.appendChild(note);
        }
        row.querySelector('input').addEventListener('change', (event) => {
          if (event.target.checked) checked.add(file.checkpoint_id);
          else checked.delete(file.checkpoint_id);
          toggle.checked = opts.length > 0 && opts.every((f) => checked.has(f.checkpoint_id));
          toggle.indeterminate = !toggle.checked && opts.some((f) => checked.has(f.checkpoint_id));
          renderSummary();
        });
        body.appendChild(row);
      }
      renderSummary();
    }

    function updateControls() {
      const turn = currentTurn();
      const actionsAvailable = catalog.file_recovery_available && !!turn?.actions.length;
      scope.options[1].disabled = !actionsAvailable;
      if (!actionsAvailable) scope.value = 'turn';
      dialog.querySelector('.recovery-action-label').classList.toggle('hidden', scope.value !== 'action');
      const conversationAllowed = scope.value === 'turn' && turn?.can_fork;
      mode.options[0].disabled = !catalog.file_recovery_available;
      mode.options[1].disabled = !conversationAllowed;
      mode.options[2].disabled = !conversationAllowed || !catalog.file_recovery_available;
      if (mode.selectedOptions[0]?.disabled) mode.value = catalog.file_recovery_available ? 'files' : 'conversation';
      mode.disabled = !catalog.file_recovery_available || !conversationAllowed;
      description.textContent = mode.value === 'conversation'
        ? '将从所选回合之前创建对话分支，历史记录保留。'
        : scope.value === 'turn'
          ? `将列出所选回合起至今的文件，每个文件以该范围内最早一次改动前的版本为目标。${mode.value === 'both' ? ' 同时创建历史对话分支。' : ''}`
          : '恢复所选文件操作之前的版本，核对该文件此后的连续改动。';
    }

    async function refreshPreview() {
      const number = ++previewNumber;
      files = [];
      checked.clear();
      head = null;
      loading = true;
      updateControls();
      renderSummary();
      body.innerHTML = '<p class="recovery-empty">正在核对可恢复文件和当前磁盘版本…</p>';
      try {
        if (mode.value === 'conversation') {
          head = catalog.head_event_id;
        } else {
          const data = await request(`${base}/preview`, scope.value === 'turn'
            ? { turn_event_id: turnSelect.value }
            : { checkpoint_ids: [actionSelect.value] });
          if (number !== previewNumber || !dialog.open) return;
          files = data.files || [];
          head = data.head_event_id;
          checked = new Set(files.filter(available).map((file) => file.checkpoint_id));
        }
        loading = false;
        renderFiles();
      } catch (error) {
        if (number !== previewNumber || !dialog.open) return;
        loading = false;
        renderFiles(error.message);
      }
    }

    function fillActions(preselected) {
      actionSelect.replaceChildren();
      for (const action of currentTurn()?.actions.slice().reverse() || []) {
        const option = new Option(`${action.path} · ${formatTime(action.time)} · ${action.reason}`, action.checkpoint_id);
        actionSelect.add(option);
      }
      if (preselected) actionSelect.value = preselected;
    }
    turnSelect.addEventListener('change', () => { fillActions(); refreshPreview(); });
    scope.addEventListener('change', refreshPreview);
    actionSelect.addEventListener('change', refreshPreview);
    mode.addEventListener('change', refreshPreview);
    submit.addEventListener('click', async () => {
      if (submit.disabled || session.id !== sid) return;
      const selection = selected();
      const parts = [];
      if (mode.value !== 'conversation') {
        const changed = selection.filter((file) => file.status !== 'unchanged').length;
        const deleted = selection.filter((file) => file.status === 'delete').length;
        parts.push(`恢复所选 ${changed} 个文件${deleted ? `（包含删除 ${deleted} 个文件）` : ''}。`);
      }
      if (mode.value !== 'files') parts.push('创建所选回合之前的对话分支，原对话记录保留。');
      const ok = await confirmDialog({
        title: '确认恢复历史版本',
        message: parts.join('\n'),
        confirmText: '确认恢复',
        cancelText: '取消',
        danger: true,
      });
      if (!ok) return;
      committing = true;
      submit.textContent = '正在恢复…';
      renderSummary();
      for (const input of dialog.querySelectorAll('select,input,button')) input.disabled = true;
      try {
        const result = await request(base, {
          head_event_id: head, turn_event_id: turnSelect.value, mode: mode.value,
          selections: selection.map((file) => ({ checkpoint_id: file.checkpoint_id, token: file.token })),
        });
        dialog.close();
        await openSession(result.session_id, result.session_id === sid ? title : `分支 · ${title}`);
        if (result.session_id !== sid) loadSessions();
        loadGitDiff();
        showToast(result.warning || `${result.session_id !== sid ? '已创建历史对话分支，' : ''}已恢复 ${result.restored_files} 个文件`);
      } catch (error) {
        committing = false;
        submit.textContent = '确认恢复';
        dialog.querySelectorAll('select,button').forEach((button) => { button.disabled = false; });
        await refreshPreview();
        const notice = document.createElement('p');
        notice.className = 'recovery-error';
        notice.textContent = `恢复未完成：${error.message}`;
        body.prepend(notice);
      }
    });
    dialog.addEventListener('cancel', (event) => { if (committing) event.preventDefault(); });
    try {
      catalog = await request(base);
      if (!dialog.open || session.id !== sid) { dialog.close(); return; }
      for (const [index, turn] of catalog.turns.entries()) {
        const content = turn.label.trim().replace(/\s+/g, ' ') || '（空消息）';
        turnSelect.add(new Option(`第 ${index + 1} 轮  ${formatTime(turn.time)}　${content.slice(0,46)}`, turn.event_id));
      }
      if (!catalog.turns.length) {
        body.innerHTML = '<p class="recovery-empty">没有可恢复的历史回合。</p>';
        return;
      }
      const initialTurn = initialCheckpoint && catalog.turns.find((turn) => turn.actions.some((action) => action.checkpoint_id === initialCheckpoint));
      turnSelect.value = (initialTurn || catalog.turns.at(-1)).event_id;
      turnSelect.disabled = false;
      scope.disabled = !catalog.file_recovery_available;
      mode.value = catalog.file_recovery_available ? 'files' : 'conversation';
      fillActions(initialCheckpoint);
      if (initialTurn) scope.value = 'action';
      await refreshPreview();
    } catch (error) {
      body.textContent = `无法读取恢复记录：${error.message}`;
    }
  }

  async function forkCurrentSession() {
    if(isStreaming())return showToast('请等待本轮结束后再创建分支。');
    if (!session.id) return;
    const res = await fetch(`/api/sessions/${encodeURIComponent(session.id)}/fork`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ from_event_id: null }),
    });
    const data = await res.json();
    if (!res.ok) return showToast(`分叉失败: ${data.error}`);
    showToast('已创建对话分支');
    await openSession(data.session_id, `分支 · ${session.title}`);
    loadSessions();
  }

  return { loadSessions, openSession, renderSessionList, resetToNewChat, syncCheckpointsHeader, forkCurrentSession, upsertRunningSession, syncRunningDots, openRecovery };
}
