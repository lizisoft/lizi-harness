(() => {
  const labels = {
    received: '已接收', queued: '待运行', running: '运行中', succeeded: '已执行',
    failed: '失败', interrupted: '已中断', cancelled: '已取消',
    unknown: '状态未知', expired: '已过期', task_rejected: '任务未接受',
    awaiting_approval: '待本机审核', user_rejected: '本机已拒绝', requests_disabled: '补充要求权限关闭', pair_revoked: '配对已撤销',
  };
  const el = (tag, text, className) => {
    const node = document.createElement(tag);
    if (text) node.textContent = text;
    if (className) node.className = className;
    return node;
  };
  const btn = (text, listener, primary = false) => {
    const node = el('button', text, primary ? 'btn-solid' : 'btn-outline');
    node.type = 'button';
    node.addEventListener('click', listener);
    return node;
  };
  const field = (name, control) => {
    const label = el('label', null, 'remote-field');
    label.append(el('span', name), control);
    return label;
  };
  const input = (type, placeholder) => {
    const node = el('input');
    node.type = type;
    node.placeholder = placeholder || '';
    if (type === 'password') node.autocomplete = 'new-password';
    return node;
  };
  const api = async (path, body) => {
    const response = await fetch(path, body === undefined ? {} : {
      method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify(body),
    });
    const data = await response.json();
    if (!response.ok) throw new Error(data.error || `请求失败（${response.status}）`);
    return data;
  };

  function mount(root) {
    if (!root) return;
    root._liziRemoteCleanup?.();
    let timer = null, stopped = false, current = null;
    const drafts = new Map();
    const page = el('div', null, 'remote-page');
    const heading = el('div', null, 'remote-head');
    heading.append(el('h2', '远程任务与消息'), el('p', '通过自托管中继接收预设任务、查询运行和交换消息。栗子始终主动连接，需在本机授权。'));
    const banner = el('div', '正在读取配对…', 'remote-banner');
    const error = el('p', null, 'remote-error');
    const editor = el('section', null, 'remote-panel');
    const records = el('section', null, 'remote-panel remote-records');
    page.append(heading, banner, error, editor, records);
    root.replaceChildren(page);

    const report = err => { if (!stopped) error.textContent = err.message || String(err); };
    const renderForm = async () => {
      const binding = current.binding;
      const [jobData, configData] = await Promise.all([api('/api/jobs'), api('/api/config')]);
      if (stopped) return;
      editor.replaceChildren(el('h3', binding ? '已授权的配对' : '新建配对'));
      const form = el('div', null, 'remote-form');
      const id = input('text', '由中继生成的配对编号');
      const url = input('url', 'https://您的中继/v1/sync');
      const secret = input('password', '至少 32 字节配对密钥');
      const job = el('select');
      const enabled = input('checkbox');
      const share = input('checkbox');
      const requests = input('checkbox');
      const project = configData.config.active_project_id || null;
      job.append(new Option('选择已启用的本机任务', ''));
      for (const item of jobData.jobs) {
        if ((item.project_id || null) === project && item.status === 'enabled') job.append(new Option(item.name, item.id));
      }
      if (binding) {
        id.value = binding.id; url.value = binding.url; id.disabled = url.disabled = true;
        if (!Array.from(job.options).some(option => option.value === binding.job_id)) {
          job.append(new Option('已绑定任务（当前不可重新授权）', binding.job_id));
        }
        job.value = binding.job_id; job.disabled = true; secret.disabled = true;
        enabled.checked = binding.enabled; share.checked = binding.share_results; requests.checked = binding.allow_requests;
      }
      form.append(field('配对编号', id), field('中继地址', url), field('配对密钥', secret), field('固定任务', job),
        field('启用远程连接', enabled), field('接收远程补充要求，待本机确认再执行', requests),
        field('允许中继接收任务结果正文（可包含项目数据）', share));
      const help = el('p', '远端只能触发所选任务。补充要求需单独开启权限，并经本机审核后才会执行。任务使用只读权限，结果正文默认仅本机可见。启用正文回传前，请确认中继可信及任务适合共享。', 'remote-help');
      const actions = el('div', null, 'remote-actions');
      const save = btn('保存授权', async () => {
        save.disabled = true; error.textContent = '';
        try {
          await api('/api/remote', {id: id.value.trim(), url: url.value.trim(), secret: secret.value || null,
            job_id: job.value, enabled: enabled.checked, share_results: share.checked, allow_requests: requests.checked});
          secret.value = ''; await refresh(); await renderForm();
        } catch (err) { report(err); } finally { save.disabled = false; }
      }, true);
      actions.append(save);
      if (binding) {
        actions.append(btn('暂停连接', async () => {
          try { await api('/api/remote/pause', {}); await refresh(); await renderForm(); } catch (err) { report(err); }
        }), btn('撤销配对', async () => {
          const ok = globalThis.LiziAsk
            ? await globalThis.LiziAsk('撤销后旧编号不可再绑定。已经登记的任务仍由定时任务管理，是否继续？', { title: '撤销配对', confirmText: '撤销', danger: true })
            : confirm('撤销后旧编号不可再绑定。已经登记的任务仍由定时任务管理，是否继续？');
          if (!ok) return;
          try { await api('/api/remote/revoke', {}); await refresh(); await renderForm(); } catch (err) { report(err); }
        }));
      }
      editor.append(form, help, actions);
    };

    const renderRecords = () => {
      const heading = el('h3', '收件与运行记录');
      const list = el('div', null, 'remote-list');
      records.replaceChildren(heading, list);
      if (!current.records.length) list.append(el('div', '暂无远程请求或消息。', 'remote-empty'));
      for (const record of current.records) {
        const card = el('article', null, 'remote-record');
        const title = el('div', null, 'remote-record-title');
        title.append(el('strong', record.event.kind === 'task' ? '远程任务' : record.event.kind === 'request' ? '远程补充要求' : '远程消息'),
          el('span', labels[record.status.status] || record.status.status, 'remote-badge'));
        card.append(title, el('small', `${new Date(record.received_at).toLocaleString()} · ${record.event.id}`));
        if (record.event.text) card.append(el('p', record.event.text, 'remote-content'));
        if (record.status.uncertain) card.append(el('p', '执行结果需在本机核实，未自动重试未知操作。', 'remote-error'));
        if (record.status.run_id) card.append(el('small', `运行编号 ${record.status.run_id}`));
        if (record.status.result) card.append(el('pre', record.status.result, 'remote-result'));
        if (record.event.kind === 'request' && record.status.status === 'awaiting_approval' &&
            current.binding?.id === record.binding_id) {
          const actions = el('div', null, 'remote-actions');
          const review = async approve => {
            try {
              await api('/api/remote/review', {event_id: record.event.id, approve});
              await refresh(true);
            } catch (err) { report(err); }
          };
          if (current.binding.enabled && current.binding.allow_requests) actions.append(btn('确认执行只读任务', async () => {
            const ok = globalThis.LiziAsk
              ? await globalThis.LiziAsk('确认将上述补充要求交给已绑定的只读任务执行？', { title: '确认执行任务' })
              : confirm('确认将上述补充要求交给已绑定的只读任务执行？');
            if (ok) review(true);
          }, true));
          actions.append(btn('拒绝要求', () => review(false)));
          card.append(actions);
        }
        if (record.status.reply) {
          card.append(el('p', `本机回复 · ${record.reply_delivered ? '中继已确认' : '待同步'}`),
            el('p', record.status.reply, 'remote-content'));
        } else if (record.event.kind === 'message' && record.status.status === 'received' &&
                   current.binding?.enabled && current.binding.id === record.binding_id) {
          const textarea = el('textarea');
          textarea.placeholder = '输入回复，发送后中继可见';
          textarea.maxLength = 2000;
          textarea.value = drafts.get(record.event.id) || '';
          textarea.addEventListener('input', () => drafts.set(record.event.id, textarea.value));
          card.append(textarea, btn('提交回复', async () => {
            try {
              await api('/api/remote/reply', {event_id: record.event.id, text: textarea.value});
              drafts.delete(record.event.id); await refresh(true);
            } catch (err) { report(err); }
          }));
        }
        list.append(card);
      }
    };

    let recordSnapshot = '';
    const refresh = async (force = false) => {
      current = await api('/api/remote');
      if (stopped) return;
      const b = current.binding;
      banner.textContent = !b ? '默认关闭 · 未配对' : !b.enabled ? '已暂停 · 本机配置保留' :
        current.sync_error ? `连接异常 · ${current.sync_error}` : current.last_sync_at ?
          `已连接 · 最近同步 ${new Date(current.last_sync_at).toLocaleString()}` : '已授权 · 等待首次签名同步';
      const next = JSON.stringify([b?.id, b?.enabled, b?.allow_requests, current.records]);
      if (next !== recordSnapshot && (force || !records.contains(document.activeElement))) {
        renderRecords(); recordSnapshot = next;
      }
    };
    (async () => {
      try { await refresh(); await renderForm(); } catch (err) { report(err); }
      if (!stopped) timer = setInterval(() => {
        if (!root.isConnected) { root._liziRemoteCleanup?.(); return; }
        refresh().catch(report);
      }, 5000);
    })();
    root._liziRemoteCleanup = () => { stopped = true; clearInterval(timer); };
  }
  globalThis.LiziRemote = { mount };
})();
