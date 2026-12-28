(() => {
  const jobLabels = { enabled: '已启用', paused: '已暂停', completed: '单次计划已结束', cancelled: '已取消' };
  const runLabels = { queued: '待运行', running: '运行中', succeeded: '执行结束', failed: '失败', interrupted: '已中断 · 待继续', cancelled: '已取消' };
  const pending = run => ['queued', 'running', 'interrupted'].includes(run.status);
  const date = value => value == null ? '—' : new Date(value * 1000).toLocaleString();
  const localDate = timestamp => {
    const value = new Date(timestamp);
    return new Date(value.getTime() - value.getTimezoneOffset() * 60000).toISOString().slice(0, 16);
  };
  const displayPath = value => value ? value.replace(/^\\\\\?\\/, '') : '通用对话（无项目）';
  const make = (tag, text, className) => {
    const node = document.createElement(tag);
    if (text != null) node.textContent = text;
    if (className) node.className = className;
    return node;
  };
  const button = (label, action, solid = false) => {
    const node = make('button', label, solid ? 'btn-solid' : 'btn-outline');
    node.type = 'button';
    node.addEventListener('click', action);
    return node;
  };
  const api = async (path, options = {}) => {
    const response = await fetch(path, options);
    const data = await response.json();
    if (!response.ok) throw new Error(data.error || `请求失败（${response.status}）`);
    return data;
  };
  const post = (path, body) => api(path, { method: 'POST', ...(body ? { headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) } : {}) });
  const scheduleText = schedule => {
    if (schedule.type === 'once') return `单次 · ${date(schedule.at)}`;
    if (schedule.type === 'interval') {
      const [divisor, unit] = schedule.seconds % 86400 === 0 ? [86400, '天'] : schedule.seconds % 3600 === 0 ? [3600, '小时'] : schedule.seconds % 60 === 0 ? [60, '分钟'] : [1, '秒'];
      return `每 ${schedule.seconds / divisor} ${unit}`;
    }
    const offset = schedule.utc_offset_minutes;
    const zone = `UTC${offset < 0 ? '−' : '+'}${String(Math.floor(Math.abs(offset) / 60)).padStart(2, '0')}:${String(Math.abs(offset) % 60).padStart(2, '0')}`;
    return `每天 ${String(schedule.hour).padStart(2, '0')}:${String(schedule.minute).padStart(2, '0')} · ${zone}`;
  };
  const sourceText = origin => ({ schedule: '定时触发', manual: '手动触发', channel: '消息渠道触发', remote: '远程触发' })[origin?.type] || '—';
  const summarizeEvent = event => {
    const e = event.kind;
    switch (e.type) {
      case 'user_message': return `任务内容：${e.content}`;
      case 'llm_response': return e.content ? `模型：${e.content}` : null;
      case 'tool_call_started': return `开始工具：${e.call.name}`;
      case 'tool_call_completed': return `${e.result.ok ? '工具完成' : '工具失败'} ${e.result.tool_name}\n${e.result.content}`;
      case 'tool_approval_requested': return `待确认：${e.call.name}`;
      case 'checkpoint_created': return `检查点：${e.path}（${e.reason}）`;
      case 'turn_completed': return `回合结束：${e.final_answer}`;
      case 'run_aborted': return e.reason;
      case 'error': return `错误：${e.message}`;
      case 'budget_guard_triggered': return `达到预算：${e.reason}`;
      default: return null;
    }
  };

  function mount(el, showToast = () => {}) {
    if (!el) return;
    el._liziJobsCleanup?.();
    el.replaceChildren();
    let alive = true;
    let refreshing = false;
    let submitting = false;
    let configured = false;
    let expectedProjectId = '';
    let jobs = [];
    let channels = [];
    let activeTrace = null;
    const expanded = new Set();
    const traceCache = new Map();
    const inflight = new Set();
    const panel = make('div', null, 'lz-stack');
    panel.append(make('p', '任务由本机栗子服务触发，服务需要保持运行。定时遗漏的次数在下次运行时合并为一次。任务绑定创建时的项目和模型，默认只读，不跟随聊天的自动执行权限。', 'lz-help'));
    const form = make('form', null, 'lz-panel lz-form lz-stack');
    form.append(make('strong', '创建定时任务'));
    const scope = make('p', '正在读取当前项目…', 'lz-help');
    form.append(scope);
    const field = (label, element) => {
      const wrapper = make('label', null, 'field');
      wrapper.append(make('span', label), element);
      return wrapper;
    };
    const name = make('input'); name.required = true; name.maxLength = 160; name.placeholder = '例如 每日项目进展';
    const prompt = make('textarea'); prompt.required = true; prompt.rows = 2; prompt.placeholder = '例如 汇总项目最近的变化，并列出需要人工确认的问题';
    const type = make('select');
    [['interval', '按间隔'], ['daily', '每天'], ['once', '单次']].forEach(([value, label]) => { const option = new Option(label, value); type.add(option); });
    const interval = make('input'); interval.type = 'number'; interval.min = 1; interval.max = 365 * 86400; interval.step = 1; interval.value = 60;
    const unit = make('select');
    [['60', '分钟'], ['3600', '小时'], ['86400', '天'], ['1', '秒']].forEach(([value, label]) => unit.add(new Option(label, value)));
    const intervalRow = make('div', null, 'lz-grid'); intervalRow.append(field('间隔', interval), field('单位', unit));
    const once = make('input'); once.type = 'datetime-local'; once.value = localDate(Date.now() + 10 * 60000);
    const onceField = field('执行时间（本地时间）', once);
    const daily = make('input'); daily.type = 'time'; daily.value = '09:00';
    const dailyField = field('每日执行时间（当前时区）', daily);
    const model = make('select');
    const channelBox = make('div', null, 'lz-stack');
    channelBox.append(make('span', '完成/失败通知（可选）'));
    const channelOptions = make('div', null, 'lz-stack'); channelBox.append(channelOptions);
    const formError = make('p', null, 'lz-error'); formError.hidden = true;
    const create = make('button', '创建任务', 'btn-solid'); create.type = 'submit'; create.disabled = true;
    const createRow = make('div', null, 'lz-actions'); createRow.append(create);
    form.append(field('任务名称', name), field('执行内容', prompt), field('执行模式', type), intervalRow, onceField, dailyField, field('模型', model), channelBox, formError, createRow);
    const updateScheduleInputs = () => { intervalRow.hidden = type.value !== 'interval'; onceField.hidden = type.value !== 'once'; dailyField.hidden = type.value !== 'daily'; };
    type.addEventListener('change', updateScheduleInputs); updateScheduleInputs();
    form.addEventListener('submit', async event => {
      event.preventDefault();
      if (submitting || !configured) return;
      formError.hidden = true;
      let schedule;
      if (type.value === 'interval') schedule = { type: 'interval', seconds: Number(interval.value) * Number(unit.value) };
      else if (type.value === 'once') schedule = { type: 'once', at: Math.floor(new Date(once.value).getTime() / 1000) };
      else {
        const [hour, minute] = daily.value.split(':').map(Number);
        schedule = { type: 'daily', hour, minute, utc_offset_minutes: -new Date().getTimezoneOffset() };
      }
      if (!name.value.trim() || !prompt.value.trim() || (schedule.type === 'interval' && (!Number.isSafeInteger(schedule.seconds) || schedule.seconds < 1 || schedule.seconds > 31536000)) || (schedule.type === 'once' && !Number.isFinite(schedule.at)) || (schedule.type === 'daily' && !daily.value)) {
        formError.textContent = '请填写有效的任务名称、执行内容及时间。'; formError.hidden = false; return;
      }
      const profile = model.selectedOptions[0];
      if (!profile?.value) return;
      submitting = true; create.disabled = true;
      try {
        await post('/api/jobs', { expected_project_id:expectedProjectId, name: name.value, prompt: prompt.value, schedule, profile_id: profile.value, model: profile.dataset.model, notification_channel_ids: [...channelOptions.querySelectorAll('input:checked')].map(input => input.value) });
        if (!alive) return;
        name.value = ''; prompt.value = '';
        showToast('任务已创建');
        await refresh();
      } catch (error) { if (alive) { formError.textContent = error.message; formError.hidden = false; } }
      finally { if (alive) { submitting = false; create.disabled = !configured; } }
    });

    const head = make('div', null, 'lz-topline');
    head.append(make('strong', '我的任务'), button('刷新', () => refresh()));
    const messages = make('p', null, 'lz-error'); messages.hidden = true;
    const list = make('div', null, 'lz-list');
    panel.append(form, head, messages, list); el.append(panel);

    const runAction = async (key, path, confirmation) => {
      if (inflight.has(key)) return;
      if (confirmation) {
        const ok = globalThis.LiziAsk
          ? await globalThis.LiziAsk(confirmation, { title: '确认任务操作', danger: /删除/.test(confirmation) })
          : window.confirm(confirmation);
        if (!ok) return;
      }
      inflight.add(key); render();
      try { await post(path); showToast('操作成功'); await refresh(); }
      catch (error) { if (alive) { messages.textContent = error.message; messages.hidden = false; } }
      finally { inflight.delete(key); if (alive) render(); }
    };
    const loadTrace = async (jobId, runId) => {
      const key = `${jobId}/${runId}`;
      try {
        const data = await api(`/api/jobs/${encodeURIComponent(jobId)}/runs/${encodeURIComponent(runId)}/events`);
        if (alive && activeTrace === key) { traceCache.set(key, data); render(); }
      } catch (error) { if (alive && activeTrace === key) { traceCache.set(key, { error: error.message }); render(); } }
    };
    const renderTrace = key => {
      const detail = make('div', null, 'lz-card lz-stack');
      const data = traceCache.get(key);
      if (!data) { detail.append(make('p', '正在读取记录…', 'lz-help')); return detail; }
      if (data.error) { detail.append(make('p', data.error, 'lz-error')); return detail; }
      const events = (data.events || []).map(event => ({ text: summarizeEvent(event), timestamp: event.timestamp })).filter(e => e.text);
      if (!events.length) detail.append(make('p', '暂无执行步骤。', 'lz-help'));
      for (const event of events) { const row = make('div', null, 'lz-stack'); row.append(make('small', new Date(event.timestamp).toLocaleString(), 'lz-help'), make('div', event.text, 'lz-job-text')); detail.append(row); }
      return detail;
    };
    function render() {
      if (!alive) return;
      list.replaceChildren();
      if (!jobs.length) { list.append(make('p', '还没有定时任务。', 'lz-help')); return; }
      for (const job of [...jobs].reverse()) {
        const card = make('article', null, 'lz-card lz-stack');
        const heading = make('div', null, 'lz-topline');
        heading.append(make('strong', job.name), make('span', jobLabels[job.status] || job.status, 'lz-status'));
        card.append(heading, make('div', scheduleText(job.schedule)), make('div', `项目：${displayPath(job.workspace)}`, 'lz-help lz-job-text'), make('div', `模型：${job.model} · 下次计划：${job.status === 'enabled' ? date(job.next_run_at) : '—'}`, 'lz-help'));
        if (job.notification_channel_ids?.length) card.append(make('div', `通知：${job.notification_channel_ids.map(id => channels.find(channel => channel.id === id)?.name || id).join('、')}`, 'lz-help'));
        const key = job.id;
        const path = `/api/jobs/${encodeURIComponent(job.id)}`;
        const actions = make('div', null, 'lz-actions');
        const busy = inflight.has(key); const hasPending = job.runs.some(pending);
        const action = (label, value, disabled = false, confirmation) => {
          const b = button(label, () => runAction(key, `${path}/${value}`, confirmation)); b.disabled = busy || disabled; actions.append(b);
        };
        if (job.status !== 'cancelled') {
          action(job.status === 'completed' ? '再次运行' : '立即运行', 'run', hasPending);
          if (job.status === 'enabled') action('暂停', 'pause');
          if (job.status === 'paused') action('启用', 'enable');
          action('取消任务', 'cancel', false, '取消后此任务将永久停止，已有运行记录仍会保留。确定取消？');
        }
        const detailButton = button(expanded.has(job.id) ? '收起详情' : `详情与历史（${job.runs.length}）`, () => {
          if (expanded.has(job.id)) { expanded.delete(job.id); if (activeTrace?.startsWith(`${job.id}/`)) activeTrace = null; }
          else expanded.add(job.id);
          render();
        });
        actions.append(detailButton); card.append(actions);
        if (expanded.has(job.id)) {
          card.append(make('div', job.prompt, 'lz-job-text'));
          if (!job.runs.length) card.append(make('p', '暂无历史运行。', 'lz-help'));
          for (const run of [...job.runs].reverse()) {
            const runCard = make('div', null, 'lz-panel lz-stack');
            const runHeading = make('div', null, 'lz-topline');
            runHeading.append(make('strong', sourceText(run.origin)), make('span', runLabels[run.status] || run.status, 'lz-status'));
            runCard.append(runHeading, make('small', `计划 ${date(run.due_at)} · 开始 ${date(run.started_at)} · 结束 ${date(run.finished_at)}`, 'lz-help'), make('small', `模型步骤 ${run.steps} · 已记录工具 ${run.completed_tools}${run.remaining_calls ? ` · 未完成工具 ${run.remaining_calls}` : ''}`, 'lz-help'));
            if (run.status === 'succeeded' && run.turn_status === 'unverified') runCard.append(make('p', '回合已完成，未进行自动验收。', 'lz-help'));
            if (run.uncertain) runCard.append(make('p', '上次操作的结果不明确。请核实已有结果，再决定是否继续。恢复不会重复执行状态不明的旧操作。', 'lz-error'));
            if (run.result) runCard.append(make('div', run.result, 'lz-job-text'));
            if (run.error) runCard.append(make('div', run.error, 'lz-error lz-job-text'));
            if (run.notifications?.length) {
              const awaiting = run.notifications.some(attempt => attempt.attempted_at == null);
              const failed = run.notifications.some(attempt => attempt.recorded === false);
              runCard.append(make('small', awaiting ? '待发送通知。' : failed ? '部分通知未能生成回执，请检查消息渠道。' : '通知尝试已记录。发送结果请在消息渠道中查看回执。', 'lz-help'));
            }
            const runActions = make('div', null, 'lz-actions');
            const runPath = `${path}/runs/${encodeURIComponent(run.id)}`;
            const runKey = `${job.id}/${run.id}`;
            const addRunAction = (label, endpoint, confirmation) => {
              const b = button(label, () => runAction(runKey, `${runPath}/${endpoint}`, confirmation)); b.disabled = inflight.has(runKey); runActions.append(b);
            };
            if (['interrupted', 'failed'].includes(run.status) && job.status !== 'cancelled') addRunAction('从断点继续', 'resume', run.uncertain ? '请先核实此前执行效果。确认继续本次任务？' : null);
            if (['running','queued'].includes(run.status)) addRunAction('中断', 'abort');
            if (run.status === 'interrupted') addRunAction('放弃本次', 'abort', '确认放弃本次未结束的执行？');
            const traceButton = button(activeTrace === runKey ? '收起步骤' : '查看步骤', () => {
              if (activeTrace === runKey) { activeTrace = null; render(); }
              else { activeTrace = runKey; render(); loadTrace(job.id, run.id); }
            });
            runActions.append(traceButton); runCard.append(runActions);
            if (activeTrace === runKey) runCard.append(renderTrace(runKey));
            card.append(runCard);
          }
        }
        list.append(card);
      }
    }
    async function refresh() {
      if (refreshing || !alive) return;
      refreshing = true;
      try {
        const data = await api('/api/jobs');
        if (!alive) return;
        jobs = data.jobs || []; messages.hidden = true; render();
        if (activeTrace) {
          const [jobId, runId] = activeTrace.split('/');
          await loadTrace(jobId, runId);
        }
      } catch (error) { if (alive) { messages.textContent = error.message; messages.hidden = false; } }
      finally { refreshing = false; }
    }
    async function initialize() {
      try {
        const data = await api('/api/config');
        if (!alive) return;
        expectedProjectId = data.config.active_project_id || '';
        scope.textContent = `绑定项目：${displayPath(data.workspace)}。`;
        for (const profile of data.config.profiles.filter(profile => profile.model?.trim())) {
          const option = new Option(`${profile.label} · ${profile.model}`, profile.id); option.dataset.model = profile.model; model.add(option);
        }
        model.value = data.config.active_profile_id;
        if (model.selectedIndex < 0 && model.options.length) model.selectedIndex = 0;
        configured = !!model.value; create.disabled = !configured;
        if (!configured) { formError.textContent = '请先在模型管理中连接可用模型。'; formError.hidden = false; }
      } catch (error) { if (alive) { formError.textContent = error.message; formError.hidden = false; } }
      try {
        const data = await api('/api/channels');
        if (!alive) return;
        channels = data.channels || [];
        for (const channel of channels.filter(c => c.enabled && c.verified && c.outbound_verified && c.has_webhook)) {
          const input = make('input'); input.type = 'checkbox'; input.value = channel.id;
          const label = make('label', null, 'lz-row'); label.append(input, make('span', channel.name)); channelOptions.append(label);
        }
        if (!channelOptions.childNodes.length) channelOptions.append(make('small', '暂无已验证、已启用的通知渠道。', 'lz-help'));
        render();
      } catch (error) { if (alive) channelOptions.append(make('small', `读取通知渠道失败：${error.message}`, 'lz-error')); }
    }
    initialize(); refresh();
    const timer = setInterval(() => {
      if (!el.isConnected) cleanup();
      else if (!document.hidden && el.getClientRects().length) refresh();
    }, 4000);
    const onVisibility = () => {
      if (!document.hidden && alive && el.isConnected && el.getClientRects().length) refresh();
    };
    document.addEventListener('visibilitychange', onVisibility);
    function cleanup() {
      alive = false;
      clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisibility);
    }
    el._liziJobsCleanup = cleanup;
  }
  globalThis.LiziJobs = { mount };
})();
