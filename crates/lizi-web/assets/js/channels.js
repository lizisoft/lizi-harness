(() => {
  const mounted = new WeakMap();
  const testRequests = new Map();
  const channelNames = { dingtalk: '钉钉群机器人', wecom: '企业微信群机器人', webhook: '通用 Webhook' };
  const receiptNames = { test: '测试通知', notification: '任务通知', verify: '入站验证', trigger: '任务触发' };
  const statusNames = { pending: '等待结果', delivered: '已接收', accepted: '已接受', failed: '失败', unknown: '结果未知' };
  const errorNames = {
    interrupted: '上次服务中断，结果无法确认', network_error: '网络异常，接收方可能已收到',
    invalid_provider_response: '机器人未返回有效结果', endpoint_unreachable_or_blocked: '地址无法连接或不符合安全规则',
    invalid_endpoint: '地址无效', task_rejected: '任务当前不可触发',
    receipt_write_failed: '无法保存本次结果，请核实接收方'
  };

  function node(tag, className = '', text = '') {
    const el = document.createElement(tag);
    if (className) el.className = className;
    if (text) el.textContent = text;
    return el;
  }

  function button(text, action, primary = false) {
    const el = node('button', primary ? 'btn-solid' : 'btn-outline', text);
    el.type = 'button';
    el.addEventListener('click', action);
    return el;
  }

  function field(label, control, hint) {
    const wrapper = node('div', 'field');
    const caption = node('label', '', label);
    control.id = `channel-field-${crypto.randomUUID()}`;
    caption.htmlFor = control.id;
    wrapper.append(caption, control);
    if (hint) wrapper.append(node('small', 'lz-help', hint));
    return wrapper;
  }

  function input(type = 'text', placeholder = '') {
    const el = node('input');
    el.type = type;
    el.placeholder = placeholder;
    if (type === 'password') el.autocomplete = 'off';
    return el;
  }

  function select(options) {
    const el = node('select');
    for (const [value, label] of options) {
      const option = node('option', '', label);
      option.value = value;
      el.append(option);
    }
    return el;
  }

  async function api(path, method = 'GET', body, headers = {}) {
    let res;
    try {
      res = await fetch(path, {
        method,
        headers: body == null ? headers : { 'Content-Type': 'application/json', ...headers },
        body: body == null ? undefined : typeof body === 'string' ? body : JSON.stringify(body)
      });
    } catch (_) {
      throw new Error('无法连接本机工作台，请查询回执后再试');
    }
    const result = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(result.error || `操作失败（HTTP ${res.status}）`);
    return result;
  }

  function url(id, action = '') {
    return `/api/channels/${encodeURIComponent(id)}${action ? `/${action}` : ''}`;
  }

  function timeLabel(timestamp) {
    return timestamp ? new Date(timestamp).toLocaleString('zh-CN', { hour12: false }) : '尚未测试';
  }

  function payload(channel) {
    return { name: channel.name, kind: channel.kind, enabled: channel.enabled, trigger_job_id: channel.trigger_job_id || null };
  }

  function status(channel) {
    if (channel.enabled) return '已启用';
    return channel.verified ? '已验证 · 已停用' : '待验证';
  }

  function receiptLine(receipt) {
    const card = node('div', 'lz-card lz-stack');
    const head = node('div', 'lz-topline');
    head.append(node('strong', '', receiptNames[receipt.kind] || receipt.kind), node('span', 'lz-status', statusNames[receipt.status] || receipt.status));
    card.append(head, node('div', 'lz-help', timeLabel(receipt.updated_at)));
    if (receipt.code) card.append(node('p', 'lz-help', errorNames[receipt.code] || `接收方返回 ${receipt.code}`));
    const meta = node('div', 'lz-help', `回执 ${receipt.id} · 事件 ${receipt.event_id}${receipt.run_id ? ` · 运行 ${receipt.run_id}` : ''}`);
    meta.style.overflowWrap = 'anywhere';
    card.append(meta);
    return card;
  }

  function mount(root, showToast = () => {}) {
    const ctx = {};
    const latest = new Map();
    mounted.set(root, ctx);
    const active = () => mounted.get(root) === ctx;
    const renderError = (target, error) => { target.textContent = error.message || '操作失败'; };

    root.replaceChildren();
    const shell = node('div', 'lz-stack');
    const introduction = node('div', 'lz-panel lz-stack');
    introduction.append(node('strong', '', '任务通知与本机触发'),
      node('p', 'lz-help', '钉钉、企业微信向群聊发送任务状态。通用 Webhook 支持签名通知，也可由本机集成触发已绑定任务。消息只包含任务编号、运行编号、状态与时间。'));
    const toolbar = node('div', 'lz-actions');
    const editor = node('div', 'lz-stack');
    const listing = node('div', 'lz-stack');
    toolbar.append(button('添加渠道', () => edit(null), true), button('刷新', () => refresh()));
    introduction.append(toolbar);
    shell.append(introduction, editor, listing);
    root.append(shell);

    async function refresh() {
      listing.replaceChildren(node('div', 'lz-help', '正在读取消息渠道…'));
      try {
        const { channels } = await api('/api/channels');
        if (!active()) return;
        listing.replaceChildren();
        if (!channels.length) listing.append(node('div', 'lz-panel lz-help', '尚未添加消息渠道。'));
        for (const channel of channels) listing.append(channelCard(channel));
      } catch (error) {
        if (active()) listing.replaceChildren(node('div', 'lz-error', error.message));
      }
    }

    function channelCard(channel) {
      const card = node('section', 'lz-card lz-stack');
      const head = node('div', 'lz-topline');
      const title = node('strong', '', channel.name);
      title.style.overflowWrap = 'anywhere';
      head.append(title, node('span', 'lz-status', status(channel)));
      const details = [`${channelNames[channel.kind] || channel.kind}`];
      if (channel.has_webhook) details.push(channel.outbound_verified ? '出站已验证' : '出站待验证');
      if (channel.trigger_job_id) details.push(channel.inbound_verified ? '入站已验证' : '入站待验证');
      card.append(head, node('div', 'lz-help', details.join(' · ')));
      const channelId = node('small', 'lz-help', `渠道编号 ${channel.id}`);
      channelId.style.overflowWrap = 'anywhere';
      card.append(channelId);
      if (channel.trigger_job_id) {
        const endpoint = node('div', 'lz-stack');
        const path = input('text');
        path.readOnly = true;
        path.value = `${location.origin}${url(channel.id, 'trigger')}`;
        endpoint.append(field('本机入站地址', path, '请求需使用已保存密钥签名，并且只能触发绑定的任务。'),
          node('small', 'lz-help', `已绑定任务 ${channel.trigger_job_id}`));
        card.append(endpoint);
      }
      const actions = node('div', 'lz-actions');
      const message = node('div', 'lz-error');
      const resultArea = node('div', 'lz-stack');
      card.append(actions, message, resultArea);
      if (latest.has(channel.id)) resultArea.append(receiptLine(latest.get(channel.id)));
      actions.append(button('编辑', () => edit(channel)));
      if (channel.has_webhook) {
        const testButton = button('发送测试通知', async () => {
          const explanation = channel.last_test_at && !channel.outbound_verified
            ? '上次出站测试未验证成功。若结果未知，接收方可能已经收到。确认发送测试通知？'
            : '确认向已配置的接收方发送一条固定测试通知？';
          const ok = globalThis.LiziAsk
            ? await globalThis.LiziAsk(explanation, { title: '发送测试通知', confirmText: '发送' })
            : window.confirm(explanation);
          if (!ok) return;
          testButton.disabled = true;
          message.textContent = '';
          // Keep the request id after a local response failure; repeating this
          // operation queries the original receipt instead of sending again.
          const request_id = testRequests.get(channel.id) || crypto.randomUUID();
          testRequests.set(channel.id, request_id);
          try {
            const { receipt } = await api(url(channel.id, 'test'), 'POST', { request_id });
            if (receipt.status !== 'pending') testRequests.delete(channel.id);
            if (!active()) return;
            latest.set(channel.id, receipt);
            showToast(statusNames[receipt.status] || '已查询回执');
            await refresh();
          } catch (error) { renderError(message, error); }
          finally { testButton.disabled = false; }
        });
        actions.append(testButton);
      }
      if (channel.trigger_job_id) actions.append(button('验证入站签名', () => verifyForm(channel, resultArea)));
      const toggle = button(channel.enabled ? '停用' : '启用', async () => {
        toggle.disabled = true;
        try {
          await api(url(channel.id), 'PUT', { ...payload(channel), enabled: !channel.enabled });
          showToast(channel.enabled ? '渠道已停用' : '渠道已启用');
          await refresh();
        } catch (error) { renderError(message, error); }
        finally { toggle.disabled = false; }
      });
      toggle.disabled = !channel.enabled && !channel.verified;
      actions.append(toggle, button('回执', () => showReceipts(channel, resultArea)), button('删除', async () => {
        const ok = globalThis.LiziConfirm
          ? await globalThis.LiziConfirm({
              title: '删除消息渠道',
              message: '确认删除此消息渠道？历史回执仍会保留。',
              confirmText: '删除',
              cancelText: '取消',
              danger: true,
            })
          : window.confirm('确认删除此消息渠道？历史回执仍会保留。');
        if (!ok) return;
        try {
          await api(url(channel.id), 'DELETE');
          showToast('渠道已删除');
          await refresh();
        } catch (error) { renderError(message, error); }
      }));
      return card;
    }

    async function showReceipts(channel, target) {
      target.replaceChildren(node('div', 'lz-help', '正在查询回执…'));
      try {
        const { receipts } = await api(url(channel.id, 'receipts'));
        if (!active()) return;
        const request = testRequests.get(channel.id);
        const known = receipts.find(item => item.event_id === request && item.kind === 'test');
        if (known && known.status !== 'pending') testRequests.delete(channel.id);
        target.replaceChildren();
        if (!receipts.length) { target.append(node('div', 'lz-help', '暂无回执')); return; }
        const search = input('search', '按回执、事件或运行编号查询');
        const items = node('div', 'lz-list lz-stack');
        let limit = 15;
        function show() {
          const term = search.value.trim().toLowerCase();
          const matched = receipts.filter(item => !term || [item.id, item.event_id, item.run_id].some(value => (value || '').toLowerCase().includes(term)));
          items.replaceChildren(...matched.slice(0, limit).map(receiptLine));
          if (!matched.length) items.append(node('div', 'lz-help', '没有匹配的回执'));
          if (matched.length > limit) items.append(button('查看更多', () => { limit += 15; show(); }));
        }
        search.addEventListener('input', () => { limit = 15; show(); });
        target.append(search, items);
        show();
      } catch (error) { target.replaceChildren(node('div', 'lz-error', error.message)); }
    }

    function verifyForm(channel, target) {
      const secret = input('password', '重新输入入站密钥');
      const error = node('div', 'lz-error');
      const form = node('div', 'lz-panel lz-stack');
      const verify = button('验证本机签名', async () => {
        verify.disabled = true;
        error.textContent = '';
        try {
          const raw = JSON.stringify({ event_id: crypto.randomUUID(), timestamp_ms: Date.now(), action: 'verify' });
          const encoder = new TextEncoder();
          const key = await crypto.subtle.importKey('raw', encoder.encode(secret.value), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
          const bytes = await crypto.subtle.sign('HMAC', key, encoder.encode(`${channel.id}\n${raw}`));
          const signature = Array.from(new Uint8Array(bytes), byte => byte.toString(16).padStart(2, '0')).join('');
          secret.value = '';
          const { receipt } = await api(url(channel.id, 'trigger'), 'POST', raw, { 'X-Lizi-Signature': `sha256=${signature}` });
          latest.set(channel.id, receipt);
          showToast('本机入站签名已验证');
          if (active()) await refresh();
        } catch (failure) { renderError(error, failure); }
        finally { secret.value = ''; verify.disabled = false; }
      }, true);
      form.append(field('入站签名密钥', secret, '此验证通过本机签名接口完成，不会启动任务。'), verify, error);
      target.replaceChildren(form);
    }

    async function edit(channel) {
      const form = node('form', 'lz-panel lz-form lz-stack');
      const heading = node('strong', '', channel ? '编辑消息渠道' : '添加消息渠道');
      const name = input('text', '例如 工作通知');
      name.required = true;
      name.maxLength = 80;
      const kind = select(Object.entries(channelNames));
      const direction = select([['outbound', '出站通知'], ['inbound', '入站触发'], ['both', '双向']]);
      const webhook = input('password', '请输入 Webhook 地址');
      webhook.maxLength = 2048;
      const secret = input('password', '请输入签名密钥');
      secret.maxLength = 1024;
      const job = select([['', '请选择已启用任务']]);
      const secretField = field('签名密钥', secret);
      const clearSecret = input('checkbox');
      clearSecret.style.width = 'auto';
      clearSecret.style.height = 'auto';
      const clearSecretField = field('清空原签名密钥', clearSecret);
      const generate = button('生成随机密钥', () => {
        secret.value = Array.from(crypto.getRandomValues(new Uint8Array(32)), byte => byte.toString(16).padStart(2, '0')).join('');
        clearSecret.checked = false;
      });
      const copy = button('复制输入的密钥', async () => {
        if (!secret.value) { showToast('请先输入或生成密钥'); return; }
        try { await navigator.clipboard.writeText(secret.value); showToast('密钥已复制，请妥善保存'); }
        catch (_) { showToast('复制失败，请手动记录密钥'); }
      });
      const secretActions = node('div', 'lz-actions');
      secretActions.append(generate, copy);
      const directionField = field('接入方向', direction);
      const webhookField = field('Webhook 地址', webhook, '地址中的访问凭据加密或按本机文件权限保存，保存后不会返回原值。');
      const jobField = field('绑定任务', job, '入站请求只触发所选任务，仍使用任务的审批规则。');
      const info = node('div', 'lz-help');
      const error = node('div', 'lz-error');
      if (channel) {
        name.value = channel.name;
        kind.value = channel.kind;
        direction.value = channel.has_webhook ? (channel.trigger_job_id ? 'both' : 'outbound') : 'inbound';
      }

      function updateFields() {
        const generic = kind.value === 'webhook';
        const same = channel && channel.kind === kind.value;
        directionField.style.display = generic ? '' : 'none';
        webhookField.style.display = generic && direction.value === 'inbound' ? 'none' : '';
        jobField.style.display = !generic || direction.value === 'outbound' ? 'none' : '';
        secretField.style.display = kind.value === 'wecom' ? 'none' : '';
        secretActions.style.display = generic ? '' : 'none';
        clearSecretField.style.display = kind.value !== 'dingtalk' || !same || !channel.has_secret ? 'none' : '';
        webhook.placeholder = same && channel.has_webhook ? '已保存，留空保留原地址' : '请输入 Webhook 地址';
        secret.placeholder = same && channel.has_secret ? '已保存，留空保留原密钥' : generic ? '至少 32 字节的随机密钥' : '加签密钥（可选）';
        info.textContent = generic ? '通用 Webhook 支持公网 HTTPS 或明确的本机回环地址，入站签名绑定固定任务。'
          : kind.value === 'dingtalk' ? '从钉钉群机器人复制 Webhook 地址和加签密钥。若使用关键词验证，请在机器人中加入“栗子”。' : '从企业微信群机器人的设置中复制 Webhook 地址。';
      }
      updateFields();
      kind.addEventListener('change', () => { direction.value = 'outbound'; clearSecret.checked = false; webhook.value = ''; secret.value = ''; updateFields(); });
      direction.addEventListener('change', updateFields);
      const controls = node('div', 'lz-actions');
      const submit = node('button', 'btn-solid', '保存渠道');
      submit.type = 'submit';
      submit.disabled = true;
      form.addEventListener('submit', event => event.preventDefault());
      controls.append(submit, button('取消', () => editor.replaceChildren()));
      form.append(heading, field('渠道名称', name), field('渠道类型', kind), directionField,
        info, webhookField, secretField, clearSecretField, secretActions, jobField,
        node('p', 'lz-help', '修改接入地址、密钥或绑定任务后，需要重新验证再启用。'), error, controls);
      editor.replaceChildren(form);
      try {
        const { jobs } = await api('/api/jobs');
        for (const task of jobs.filter(j => j.status === 'enabled' || j.id === channel?.trigger_job_id)) {
          const option = node('option', '', `${task.name}${task.status === 'enabled' ? '' : '（当前停用）'}`);
          option.value = task.id;
          job.append(option);
        }
        if (channel?.trigger_job_id && !Array.from(job.options).some(option => option.value === channel.trigger_job_id)) {
          const option = node('option', '', `原绑定任务（${channel.trigger_job_id}）`);
          option.value = channel.trigger_job_id;
          job.append(option);
        }
        job.value = channel?.trigger_job_id || '';
      } catch (_) { error.textContent = '无法读取任务，请刷新后重新绑定入站任务'; }
      submit.disabled = false;
      form.addEventListener('submit', async event => {
        event.preventDefault();
        const generic = kind.value === 'webhook';
        const outbound = !generic || direction.value !== 'inbound';
        const inbound = generic && direction.value !== 'outbound';
        if (inbound && !job.value) { error.textContent = '请选择绑定任务'; return; }
        const same = channel && channel.kind === kind.value;
        const changed = !same || (!outbound && channel.has_webhook) || !!webhook.value || !!secret.value || clearSecret.checked || (inbound ? job.value : null) !== (channel?.trigger_job_id || null);
        const body = { name: name.value, kind: kind.value, enabled: !!(same && channel.enabled && !changed), trigger_job_id: inbound ? job.value : null };
        if (!outbound) body.webhook_url = '';
        else if (webhook.value || !same) body.webhook_url = webhook.value;
        if (kind.value === 'wecom' || clearSecret.checked) body.secret = '';
        else if (secret.value || !same) body.secret = secret.value;
        submit.disabled = true;
        error.textContent = '';
        try {
          await api(channel ? url(channel.id) : '/api/channels', channel ? 'PUT' : 'POST', body);
          secret.value = ''; webhook.value = '';
          editor.replaceChildren();
          showToast('消息渠道已保存');
          await refresh();
        } catch (failure) { renderError(error, failure); }
        finally { submit.disabled = false; }
      });
    }

    refresh();
  }

  globalThis.LiziChannels = { mount };
})();
