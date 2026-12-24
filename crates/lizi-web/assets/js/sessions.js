function createSessions({ $, session, ICONS, escapeHtml, showToast, renderTimeline, loadGitDiff }) {
  let allSessions = [];

  // ==================== CLEAN SESSIONS SIDEBAR (Pinned / Recent / Archived) ====================
  async function loadSessions() {
    const res = await fetch(`/api/sessions?archived=${session.showArchived}`);
    const data = await res.json();
    allSessions = data.sessions || [];
    renderSessionList();
  }

  function renderSessionList() {
    const el = $('sessionList');
    el.innerHTML = '';

    const q = session.searchQuery.trim().toLowerCase();
    const sessions = q
      ? allSessions.filter((s) => String(s.title || '').toLowerCase().includes(q))
      : allSessions;

    if (sessions.length === 0) {
      el.innerHTML = `<div style="padding:18px 12px;font-size:12.5px;color:var(--text-3)">${
        q ? '没有匹配的对话' : (session.showArchived ? '没有已归档对话' : '还没有历史对话')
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

      for (const s of items) {
        const row = document.createElement('div');
        row.className = 'session-row' + (s.session_id === session.id ? ' active' : '');
        row.innerHTML = `
          <div class="session-title" title="${escapeHtml(s.title)}">${escapeHtml(s.title)}</div>
          <div class="session-ops">
            <button class="op-btn" data-op="pin" title="${s.pinned ? '取消置顶' : '置顶'}">${ICONS.pin}</button>
            <button class="op-btn" data-op="rename" title="重命名">${ICONS.rename}</button>
            <button class="op-btn" data-op="archive" title="${s.archived ? '移出归档' : '归档'}">${ICONS.archive}</button>
            <button class="op-btn danger" data-op="delete" title="删除">${ICONS.trash}</button>
          </div>
        `;
        row.querySelector('.session-title').addEventListener('click', () => openSession(s.session_id, s.title));
        row.querySelector('[data-op="pin"]').addEventListener('click', async (e) => {
          e.stopPropagation();
          await patchSession(s.session_id, { pinned: !s.pinned });
        });
        row.querySelector('[data-op="rename"]').addEventListener('click', (e) => {
          e.stopPropagation();
          const titleEl = row.querySelector('.session-title');
          const inp = document.createElement('input');
          inp.type = 'text';
          inp.className = 'session-rename-input';
          inp.value = s.title;
          titleEl.replaceWith(inp);
          inp.focus();
          inp.select();
          const commit = async () => {
            const val = inp.value.trim();
            if (val && val !== s.title) {
              await patchSession(s.session_id, { title: val });
              if (session.id === s.session_id) {
                session.title = val;
                $('chatTitle').textContent = val;
              }
            } else {
              loadSessions();
            }
          };
          inp.addEventListener('blur', commit);
          inp.addEventListener('keydown', (ev) => {
            if (ev.key === 'Enter') { ev.preventDefault(); inp.blur(); }
            if (ev.key === 'Escape') { inp.removeEventListener('blur', commit); loadSessions(); }
          });
        });
        row.querySelector('[data-op="archive"]').addEventListener('click', async (e) => {
          e.stopPropagation();
          await patchSession(s.session_id, { archived: !s.archived });
          showToast(s.archived ? '已恢复到最近对话' : '已归档');
        });
        row.querySelector('[data-op="delete"]').addEventListener('click', async (e) => {
          e.stopPropagation();
          if (!confirm(`确定删除对话「${s.title}」？`)) return;
          const r = await fetch(`/api/sessions/${encodeURIComponent(s.session_id)}`, { method: 'DELETE' });
          if (r.ok) {
            if (session.id === s.session_id) resetToNewChat();
            showToast('已删除');
            loadSessions();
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

  async function patchSession(sid, body) {
    const r = await fetch(`/api/sessions/${encodeURIComponent(sid)}`, {
      method: 'PATCH',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
    if (r.ok) loadSessions();
  }

  function resetToNewChat() {
    session.id = null;
    session.title = '新聊天';
    session.events = [];
    $('chatTitle').textContent = '新聊天';
    renderTimeline();
    syncCheckpointsHeader();
  }

  async function openSession(sid, title) {
    session.id = sid;
    session.title = title || '对话';
    $('chatTitle').textContent = session.title;
    const res = await fetch(`/api/sessions/${encodeURIComponent(sid)}/events`);
    const data = await res.json();
    if (session.id !== sid) return;
    if (!res.ok) return showToast(data.error || '读取会话失败');
    session.events = data.events || [];
    renderTimeline(data.running);
    syncCheckpointsHeader();
    loadSessions();
  }

  function syncCheckpointsHeader() {
    const cps = session.events
      .filter((e) => e.kind.type === 'checkpoint_created')
      .map((e) => ({ id: e.kind.checkpoint_id, path: e.kind.path }));

    $('btnCheckpointsMenu').classList.toggle('hidden', cps.length === 0);
    $('cpCount').textContent = String(cps.length);

    const list = $('cpPopoverList');
    list.innerHTML = '';
    for (const cp of cps.slice().reverse()) {
      const row = document.createElement('div');
      row.className = 'cp-pop-row';
      row.innerHTML = `
        <span style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${escapeHtml(cp.path)}</span>
        <button class="btn-outline" style="padding:3px 9px;font-size:11.5px">回滚</button>
      `;
      row.querySelector('button').addEventListener('click', () => rewindCheckpoint(cp.id));
      list.appendChild(row);
    }
  }

  async function rewindCheckpoint(cpId) {
    if (!session.id) return;
    const res = await fetch(`/api/sessions/${encodeURIComponent(session.id)}/rewind`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ checkpoint_id: cpId }),
    });
    const data = await res.json();
    if (!res.ok) return showToast(`回滚失败: ${data.error}`);
    $('cpPopover').classList.add('hidden');
    loadGitDiff();
    showToast(`已恢复 ${data.restored_files} 个文件`);
  }

  async function forkCurrentSession() {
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
  }

  return { loadSessions, renderSessionList, resetToNewChat, syncCheckpointsHeader, forkCurrentSession };
}
