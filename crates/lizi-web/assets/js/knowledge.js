/* Long-term memory lifecycle, review and verified-task derivation. */
const liziKnowledge = (() => {
  const categories = {
    preference: '个人偏好', architecture: '项目规范', pitfall: '注意事项',
    fact: '常用信息', experience: '经验', skill: '技能'
  };
  const sourceLabels = {
    manual: '手工添加', user_chat: '用户对话', assistant_proposal: '助手建议',
    verified_turn: '已验证任务', legacy: '早期记录'
  };
  let filterText = '';
  let filterState = 'all';

  function el(tag, className, text = '') {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text) node.textContent = text;
    return node;
  }

  function button(label, className, handler) {
    const node = el('button', className, label);
    node.type = 'button';
    node.addEventListener('click', handler);
    return node;
  }

  function option(value, label) {
    const node = el('option', '', label);
    node.value = value;
    return node;
  }

  function field(label, input) {
    const wrapper = el('div', 'knowledge-field');
    const caption = el('label', '', label);
    caption.append(input);
    wrapper.append(caption);
    return wrapper;
  }

  function prettyDate(value) {
    if (!value) return '未知';
    const date = new Date(value);
    return Number.isNaN(date.getTime()) ? '未知' : date.toLocaleString();
  }

  function localDate(value) {
    if (!value) return '';
    const date = new Date(value);
    if (Number.isNaN(date.getTime())) return '';
    date.setMinutes(date.getMinutes() - date.getTimezoneOffset());
    return date.toISOString().slice(0, 16);
  }

  function status(entry) {
    if (entry.draft) return ['draft', '待确认'];
    if (entry.expires_at && new Date(entry.expires_at).getTime() <= Date.now()) return ['expired', '已过期'];
    if (entry.enabled === false) return ['disabled', '已停用'];
    return ['active', '已启用'];
  }

  async function request(url, method = 'GET', payload) {
    const response = await fetch(url, {
      method, ...(payload === undefined ? {} : {
        headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(payload)
      })
    });
    const data = await response.json();
    if (!response.ok) throw new Error(data.error || '操作失败');
    return data;
  }

  function editCard(item, entry, reload, notify) {
    if (item.querySelector('.knowledge-editor')) return;
    const panel = el('div', 'knowledge-editor');
    const content = el('textarea', 'knowledge-input');
    content.rows = 5;
    content.maxLength = 6000;
    content.value = entry.content || '';
    const type = el('select', 'knowledge-input');
    Object.entries(categories).forEach(([key, label]) => type.append(option(key, label)));
    if (!categories[entry.category]) type.append(option(entry.category, entry.category));
    type.value = entry.category;
    const tags = el('input', 'knowledge-input');
    tags.value = (entry.tags || []).join(', ');
    tags.placeholder = '搜索关键词，逗号分隔';
    const expiry = el('input', 'knowledge-input');
    expiry.type = 'datetime-local';
    expiry.value = localDate(entry.expires_at);
    const grid = el('div', 'knowledge-field-grid');
    grid.append(field('类型', type), field('有效期（可留空）', expiry));
    panel.append(field('内容', content), grid, field('标签', tags));
    const footer = el('div', 'knowledge-actions');
    const save = async (confirmDraft, control) => {
      if (!content.value.trim()) {
        notify('请输入内容');
        content.focus();
        return;
      }
      control.disabled = true;
      try {
        const updated = {
          content: content.value.trim(), category: type.value,
          tags: tags.value.split(/[,，]/).map(tag => tag.trim()).filter(Boolean),
          expected_updated_at: entry.updated_at,
          // Preserve a precise stored date unless this control was edited.
          ...(expiry.value === localDate(entry.expires_at) ? {} : {
            clear_expiry: !expiry.value,
            expires_at: expiry.value ? new Date(expiry.value).toISOString() : null
          }),
          ...(confirmDraft ? { confirm: true, enabled: true } : {})
        };
        await request('/api/memories/' + encodeURIComponent(entry.id), 'PATCH', updated);
        notify(confirmDraft ? '已确认并启用' : '已保存修改');
        await reload();
      } catch (error) {
        notify(error.message);
        control.disabled = false;
      }
    };
    const saveButton = button('保存修改', 'btn-outline', () => save(false, saveButton));
    footer.append(saveButton);
    if (entry.draft) {
      const confirmButton = button('确认并启用', 'btn-solid', () => save(true, confirmButton));
      footer.append(confirmButton);
    }
    footer.append(button('取消', 'btn-outline', () => panel.remove()));
    panel.append(footer);
    item.append(panel);
    content.focus();
  }

  function memoryCard(entry, reload, notify) {
    const item = el('article', 'mem-item knowledge-card');
    const main = el('div', 'mem-main');
    const badges = el('div', 'mem-badges');
    const legacy = entry.local_legacy;
    badges.append(
      el('span', 'mem-badge ' + (entry.scope === 'global' && !legacy ? 'scope-global' : 'scope-project'),
        legacy ? '项目内旧全局记录' : entry.scope === 'global' ? '个人通用' : '项目'),
      el('span', 'mem-badge', categories[entry.category] || entry.category || '常用信息')
    );
    const [state, label] = status(entry);
    badges.append(el('span', 'mem-badge knowledge-status ' + state, label));
    for (const tag of entry.tags || []) badges.append(el('span', 'mem-tag', '#' + tag));
    const origin = sourceLabels[entry.source || 'legacy'] || '早期记录';
    main.append(badges, el('div', 'mem-content', entry.content || ''));
    const meta = el('div', 'knowledge-meta',
      origin + ' · 来源时间 ' + prettyDate(entry.source_at || entry.created_at)
      + ' · 更新 ' + prettyDate(entry.updated_at));
    if (entry.expires_at) {
      meta.append(el('span', '', ' · 有效期至 ' + prettyDate(entry.expires_at)));
    }
    main.append(meta);
    if (entry.source_session_id || entry.source_event_id) {
      const details = el('details', 'knowledge-source-details');
      details.append(el('summary', '', '来源记录'));
      if (entry.source_session_id) details.append(el('div', '', '会话 ' + entry.source_session_id));
      if (entry.source_event_id) details.append(el('div', '', '事件 ' + entry.source_event_id));
      main.append(details);
    }
    const actions = el('div', 'knowledge-actions');
    actions.append(button(entry.draft ? '审阅草稿' : '编辑', 'btn-outline', () => editCard(item, entry, reload, notify)));
    if (!entry.draft) {
      const enabled = entry.enabled !== false;
      const toggle = button(enabled ? '停用' : '启用', 'btn-outline', async () => {
        toggle.disabled = true;
        try {
          await request('/api/memories/' + encodeURIComponent(entry.id), 'PATCH', {
            enabled: !enabled, expected_updated_at: entry.updated_at
          });
          notify(enabled ? '已停用' : '已启用');
          await reload();
        } catch (error) {
          notify(error.message);
          toggle.disabled = false;
        }
      });
      actions.append(toggle);
      if(state==='active' && ['experience','skill'].includes(entry.category)) {
        actions.append(button('用于当前任务','btn-outline',()=>{
          if (conversation.isStreaming()) return notify('请等当前任务结束后再引用。');
          const input=document.getElementById('promptInput');
          const block='【参考'+(categories[entry.category]||'经验')+'】\n'+entry.content;
          if(!input.value.includes(block)){
            input.value=(input.value.trimEnd()?input.value.trimEnd()+'\n\n':'')+block+'\n\n本次任务：';
            input.dispatchEvent(new Event('input',{bubbles:true}));
          }
          document.getElementById('settingsModal').classList.add('hidden');
          input.focus();input.setSelectionRange(input.value.length,input.value.length);
          notify('已放入输入框，可修改后再发送。');
        }));
      }
    }
    const remove = button('删除', 'knowledge-delete btn-outline', async () => {
      const ok = globalThis.LiziConfirm
        ? await globalThis.LiziConfirm({
            title: '删除记忆',
            message: '确定永久删除这条记忆吗？删除后无法恢复。',
            confirmText: '删除',
            cancelText: '取消',
            danger: true,
          })
        : window.confirm('永久删除这条记忆？');
      if (!ok) return;
      remove.disabled = true;
      try {
        await request('/api/memories/' + encodeURIComponent(entry.id), 'DELETE');
        notify('已删除记忆');
        await reload();
      } catch (error) {
        notify(error.message);
        remove.disabled = false;
      }
    });
    actions.append(remove);
    main.append(actions);
    item.append(main);
    return item;
  }

  function render(container, memories, reload, notify) {
    container.replaceChildren();
    const tools = el('div', 'knowledge-toolbar');
    const search = el('input', 'knowledge-input');
    search.type = 'search';
    search.placeholder = '搜索内容、标签、来源';
    search.setAttribute('aria-label', '搜索长期记忆');
    search.value = filterText;
    const select = el('select', 'knowledge-input');
    select.setAttribute('aria-label', '按状态筛选');
    [['all', '全部状态'], ['draft', '待确认'], ['active', '已启用'], ['disabled', '已停用'], ['expired', '已过期']]
      .forEach(([key, label]) => select.append(option(key, label)));
    select.value = filterState;
    const cards = el('div', 'knowledge-cards');
    const count = el('span', 'knowledge-count');
    function repaint() {
      filterText = search.value;
      filterState = select.value;
      const query = filterText.trim().toLowerCase();
      const filtered = memories.filter(entry => {
        const text = [entry.content, entry.category, categories[entry.category],
          (entry.tags || []).join(' '), sourceLabels[entry.source], entry.source_session_id]
          .filter(Boolean).join(' ').toLowerCase();
        return (filterState === 'all' || status(entry)[0] === filterState)
          && (!query || text.includes(query));
      });
      filtered.sort((left, right) => {
        const drafts = Number(Boolean(right.draft)) - Number(Boolean(left.draft));
        return drafts || String(right.updated_at || '').localeCompare(String(left.updated_at || ''));
      });
      count.textContent = filtered.length + ' / ' + memories.length + ' 条';
      cards.replaceChildren();
      if (!filtered.length) {
        cards.append(el('div', 'mcp-empty', memories.length ? '没有符合条件的记录' : '还没有长期记忆。可在上方添加，或从已验证任务提炼草稿。'));
        return;
      }
      filtered.forEach(entry => cards.append(memoryCard(entry, reload, notify)));
    }
    search.addEventListener('input', repaint);
    select.addEventListener('change', repaint);
    tools.append(search, select, count);
    container.append(tools, cards);
    repaint();
  }

  function updateScope(projectAvailable) {
    const scope = document.getElementById('memScope');
    if (!scope) return;
    const project = Array.from(scope.options).find(item => item.value === 'project');
    if (project) project.disabled = !projectAvailable;
    if (!projectAvailable) scope.value = 'global';
  }

  function mount(container, reload, notify) {
    if (!container) return;
    if (container.dataset.knowledgeMounted) return;
    container.dataset.knowledgeMounted = 'true';
    const details = el('details', 'knowledge-derive');
    const summary = el('summary', '', '从已验证任务提炼经验或技能');
    const body = el('div', 'knowledge-derive-body');
    const session = el('select', 'knowledge-input');
    const turn = el('select', 'knowledge-input');
    const kind = el('select', 'knowledge-input');
    kind.append(option('experience', '经验草稿'), option('skill', '技能草稿'));
    const description = el('div', 'knowledge-meta', '可选取当前会话范围内已通过验证的任务。生成的草稿需要审阅，确认后才用于后续对话。');
    const grid = el('div', 'knowledge-field-grid');
    grid.append(field('来源任务', session), field('已通过验证的回合', turn));
    const submit = button('生成待确认草稿', 'btn-solid', async () => {
      if (!session.value || !turn.value) return;
      submit.disabled = true;
      try {
        await request('/api/memories/derive', 'POST', {
          session_id: session.value, turn_event_id: turn.value, category: kind.value
        });
        notify('已生成草稿，请在记忆列表审阅');
        filterState = 'draft';
        filterText = '';
        await reload();
      } catch (error) {
        notify(error.message);
      } finally {
        submit.disabled = !turn.value;
      }
    });
    submit.disabled = true;
    const actions = el('div', 'knowledge-actions');
    actions.append(kind, submit);
    let refreshNumber = 0;
    async function refreshTurns() {
      const generation = ++refreshNumber;
      submit.disabled = true;
      turn.replaceChildren(option('', '正在读取…'));
      if (!session.value) {
        turn.replaceChildren(option('', '请选择来源任务'));
        return;
      }
      try {
        const result = await request('/api/memories/sources?session_id=' + encodeURIComponent(session.value));
        if (generation !== refreshNumber) return;
        const sources = result.sources || [];
        turn.replaceChildren();
        if (!sources.length) {
          turn.append(option('', '该会话没有通过验证的回合'));
        } else {
          sources.forEach(source => turn.append(option(source.event_id, prettyDate(source.timestamp))));
        }
        submit.disabled = !turn.value;
      } catch (error) {
        if (generation === refreshNumber) turn.replaceChildren(option('', error.message));
      }
    }
    async function refreshSessions() {
      ++refreshNumber;
      session.replaceChildren(option('', '正在读取…'));
      turn.replaceChildren(option('', '请选择来源任务'));
      submit.disabled = true;
      const generation = refreshNumber;
      try {
        const groups = await Promise.all([
          request('/api/sessions'), request('/api/sessions?archived=true')
        ]);
        if (generation !== refreshNumber) return;
        const sessions = groups.flatMap(group => group.sessions || []);
        session.replaceChildren(option('', sessions.length ? '请选择会话' : '暂无可用会话'));
        sessions.forEach(item => session.append(option(item.session_id,
          (item.archived ? '归档 · ' : '') + (item.title || item.session_id))));
      } catch (error) {
        if (generation === refreshNumber) session.replaceChildren(option('', error.message));
      }
    }
    session.addEventListener('change', refreshTurns);
    turn.addEventListener('change', () => { submit.disabled = !turn.value; });
    details.addEventListener('toggle', () => { if (details.open) refreshSessions(); });
    body.append(description, grid, actions);
    details.append(summary, body);
    container.append(details);
  }

  return { render, mount, updateScope };
})();
globalThis.LiziKnowledge = liziKnowledge;
