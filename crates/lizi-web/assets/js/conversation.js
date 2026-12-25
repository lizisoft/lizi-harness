function createConversation({
  $, session, ICONS, timeline, showToast, escapeHtml, renderMarkdown, wireCopyButtons,
  activeProfile, profileReady, openSettingsModal, runSettings, loadSessions, loadGitDiff, syncCheckpointsHeader,
}) {
  const {
    ensureInner, createThinkingBlock, createProcessGroup, buildReplyFooter, createToolCard, updateToolCard,
    createApprovalCard, updateApprovalCard, createSubagentCard, updateSubagentCard,
    createVerifierCard, updateVerifierCard, createMemorySavedNote, renderTurnStatus, turnStatusSignal,
    friendlyToolLabel, friendlyToolSummary,
  } = timeline;
  let pendingAttachments = [];
  let pendingImages = [];
  let messageQueue = [];
  let isStreaming = false;
  let stopActiveTurn = null;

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

  function renderAttachments() {
    const tray = $('attachTray');
    const total = pendingImages.length + pendingAttachments.length;
    tray.classList.toggle('hidden', total === 0);
    tray.innerHTML = '';

    pendingImages.forEach((img, idx) => {
      const chip = document.createElement('span');
      chip.className = 'attach-chip image-chip';
      chip.innerHTML = `
        <img class="attach-thumb" src="${img.previewUrl}" alt="${escapeHtml(img.name)}" />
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
      chip.className = 'attach-chip';
      chip.innerHTML = `${ICONS.file}<span>${escapeHtml(att.name)}</span><span class="att-size">${formatBytes(att.size)}</span><button title="移除">${ICONS.x}</button>`;
      chip.querySelector('button').addEventListener('click', () => {
        pendingAttachments.splice(idx, 1);
        renderAttachments();
      });
      tray.appendChild(chip);
    });
  }

  async function handleFilesSelected(fileList) {
    for (const file of Array.from(fileList || [])) {
      const imgMime = inferImageMime(file);
      if (imgMime) {
        if (file.size > 12 * 1024 * 1024) {
          showToast(`图片 ${file.name} 超过 12MB 限制`);
          continue;
        }
        try {
          const dataUrl = await readFileAsDataUrl(file);
          const commaIdx = dataUrl.indexOf(',');
          const b64 = commaIdx >= 0 ? dataUrl.slice(commaIdx + 1) : dataUrl;
          pendingImages.push({
            name: file.name || `image.${imgMime.split('/')[1]}`,
            mime_type: imgMime,
            data_base64: b64,
            size: file.size,
            previewUrl: dataUrl,
          });
        } catch (e) {
          showToast(e.message);
        }
        continue;
      }

      const isLikelyText =
        file.type.startsWith('text/') ||
        /\.(txt|md|json|toml|yaml|yml|rs|ts|tsx|js|jsx|py|go|java|c|cpp|h|css|html|xml|sql|sh|ps1|csv|log|env|ini|cfg)$/i.test(
          file.name
        );

      if (isLikelyText && file.size <= 256 * 1024) {
        const text = await file.text();
        pendingAttachments.push({ name: file.name, size: file.size, content: text, saved_path: null });
      } else {
        const dataUrl = await readFileAsDataUrl(file);
        const commaIdx = dataUrl.indexOf(',');
        const b64 = commaIdx >= 0 ? dataUrl.slice(commaIdx + 1) : dataUrl;
        const res = await fetch('/api/uploads', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ name: file.name, content_base64: b64 }),
        });
        const data = await res.json();
        if (!res.ok) {
          showToast(`上传 ${file.name} 失败: ${data.error}`);
          continue;
        }
        pendingAttachments.push({ name: file.name, size: file.size, content: null, saved_path: data.path });
      }
    }
    renderAttachments();
  }

  // ==================== QUEUE / STEER / ABORT ====================
  function renderQueue() {
    const tray = $('queueTray');
    tray.classList.toggle('hidden', messageQueue.length === 0);
    if (messageQueue.length === 0) return;
    tray.innerHTML = `<div class="queue-label">待执行队列 (${messageQueue.length})</div>`;
    messageQueue.forEach((msg, idx) => {
      const item = document.createElement('div');
      item.className = 'queue-item';
      item.innerHTML = `
        <span>${idx + 1}. ${escapeHtml(msg)}</span>
        <div class="queue-ops">
          <button class="op-btn" data-act="steer" title="改为立即插话">${ICONS.steer}</button>
          <button class="op-btn danger" data-act="del" title="移除">${ICONS.x}</button>
        </div>
      `;
      item.querySelector('[data-act="del"]').addEventListener('click', () => {
        messageQueue.splice(idx, 1);
        renderQueue();
      });
      item.querySelector('[data-act="steer"]').addEventListener('click', async () => {
        const [picked] = messageQueue.splice(idx, 1);
        renderQueue();
        await steerActiveRun(picked);
      });
      tray.appendChild(item);
    });
  }

  function setStreaming(running) {
    isStreaming = running;
    $('btnSend').classList.toggle('hidden', running);
    $('btnAbort').classList.toggle('hidden', !running);
    $('btnSteer').classList.toggle('hidden', !running);
    $('btnQueue').classList.toggle('hidden', !running);
  }

  function handlePrimarySubmit() {
    const rawText = $('promptInput').value.trim();
    if (!rawText && pendingImages.length === 0) return;
    const text = rawText || '请分析附带的图片。';
    if (isStreaming) {
      queueMessage(text);
    } else {
      $('promptInput').value = '';
      autoResize();
      runTurnStream(text);
    }
  }

  function queueMessage(text) {
    const msg = (text ?? $('promptInput').value).trim();
    if (!msg) return;
    $('promptInput').value = '';
    autoResize();
    messageQueue.push(msg);
    renderQueue();
    showToast('已加入队列，当前完成后自动发送');
  }

  async function steerActiveRun(overrideText) {
    const msg = (overrideText ?? $('promptInput').value).trim();
    if (!msg) return;
    if (!overrideText) {
      $('promptInput').value = '';
      autoResize();
    }
    if (!isStreaming || !session.id) return runTurnStream(msg);

    const res = await fetch(`/api/sessions/${encodeURIComponent(session.id)}/steer`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ prompt: msg }),
    });
    if (res.ok) {
      showToast('已插入当前任务');
    } else {
      messageQueue.unshift(msg);
      renderQueue();
    }
  }

  async function abortActiveRun() {
    await stopActiveTurn?.();
  }

  async function runTurnStream(prompt, options = {}) {
    if (isStreaming) return showToast('当前任务仍在运行，请稍后再试。');
    const continuing = !!options.continue_from;
    const ap = activeProfile();
    if (!profileReady(ap)) {
      showToast('请先在「设置 → 模型与 API」配置你的 API Key 和模型');
      openSettingsModal('models');
      return;
    }
    const settings = runSettings();
    const detail = settings.output_detail || 'balanced';

    const standalone = continuing || !!options.parallel_tasks;
    const imagesSnapshot = standalone ? [] : pendingImages.slice();
    const attachmentsSnapshot = standalone ? [] : pendingAttachments.slice();
    if (!standalone) { pendingImages = []; pendingAttachments = []; }
    renderAttachments();

    setStreaming(true);
    const tl = $('timeline');
    if (session.events.length === 0) {
      tl.innerHTML = '';
      session.title = prompt.slice(0, 28);
      $('chatTitle').textContent = session.title;
    }
    const inner = ensureInner();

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
    const textNode = document.createElement('div');
    textNode.textContent = prompt;
    u.appendChild(textNode);
    if (!continuing) inner.appendChild(u);
    inner.querySelector?.('.lz-resume')?.remove();
    tl.scrollTop = tl.scrollHeight;

    let liveWrap = null;
    let liveThink = null;
    let liveThinkBody = null;
    let liveThinkArrow = null;
    let liveMsg = null;
    let liveRaw = '';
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
    let runSessionId = null;
    let stopRequested = false;
    let reader = null;
    const initialSessionId = session.id;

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
      if (shouldScroll) {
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

    const requestStop = async () => {
      if (!runSessionId || terminalReceived) return;
      try {
        const res = await fetch(`/api/sessions/${encodeURIComponent(runSessionId)}/abort`, { method: 'POST' });
        if (!res.ok) throw new Error('停止请求未送达，请重试');
        const result = await res.json();
        if (!terminalReceived) {
          showToast(result.aborted ? '已请求停止，等待任务结束' : '等待服务器返回最终状态');
        }
      } catch (e) {
        stopRequested = false;
        if (!terminalReceived) showToast(e.message);
      }
    };

    stopActiveTurn = async () => {
      if (stopRequested || terminalReceived) return;
      stopRequested = true;
      await requestStop();
    };

    try {
      const resp = await fetch('/api/chat/stream', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          session_id: initialSessionId,
          prompt,
          ...settings,
          ...options,
          model_override: settings.use_routing ? null : ap.model,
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
        throw new Error(err.error || '请求失败');
      }

      reader = resp.body.getReader();
      const decoder = new TextDecoder();
      let buf = '';

      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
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
            runSessionId = payload.session_id;
            if (tl.contains(inner) && session.id === initialSessionId) session.id = runSessionId;
            if (stopRequested) void requestStop();
          } else if (evName === 'trace') {
            const k = payload.kind;
            if (!tl.contains(inner)) {
              if (k.type === 'tool_approval_requested') {
                await reader.cancel().catch(() => {});
                break;
              }
              continue;
            }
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
              if (liveThink && detail !== 'detailed') {
                liveThinkBody?.classList.add('hidden');
                if (liveThinkArrow) liveThinkArrow.innerHTML = ICONS.chevronRight;
              }
              session.events.push(payload);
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
              }
              liveWrap = null;
              liveThink = null;
              liveThinkBody = null;
              liveThinkArrow = null;
              liveMsg = null;
              liveRaw = '';
              pendingReasoning = '';
            } else if (typeof window !== 'undefined' && window.LiziWorkbench?.isEvidence(k)) {
              session.events.push(payload);
              finishProcessGroup();
              window.LiziWorkbench.draw(inner, k, runSessionId);
            } else if (k.type === 'user_steered') {
              flushLiveRender();
              finishProcessGroup();
              session.events.push(payload);
              const d = document.createElement('div');
              d.className = 'msg-steer';
              d.innerHTML = `<span class="steer-tag">插话</span>${escapeHtml(k.content)}`;
              inner.appendChild(d);
            } else if (k.type === 'tool_approval_requested') {
              flushLiveRender();
              session.events.push(payload);
              const c = createApprovalCard(k.request_id, k.call, true, k.preview);
              liveApprovals.set(k.request_id, c);
              inner.appendChild(c);
            } else if (k.type === 'tool_approval_resolved') {
              session.events.push(payload);
              const c = liveApprovals.get(k.request_id);
              if (c) updateApprovalCard(c, k.decision);
            } else if (k.type === 'tool_call_started') {
              sawToolOrCheckpoint = true;
              flushLiveRender();
              if (liveThink && detail !== 'detailed') {
                liveThinkBody?.classList.add('hidden');
                if (liveThinkArrow) liveThinkArrow.innerHTML = ICONS.chevronRight;
              }
              session.events.push(payload);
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
              session.events.push(payload);
              globalThis.LiziWorkbench?.drawPlan?.(inner,session.events,k.result);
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
              session.events.push(payload);
              const c = createSubagentCard(k.subagent_id, k.task, k.read_only);
              liveSubagents.set(k.subagent_id, c);
              if (detail === 'concise') ensureProcessGroup().addStep(c, '分派子任务');
              else inner.appendChild(c);
            } else if (k.type === 'subagent_completed') {
              session.events.push(payload);
              const c = liveSubagents.get(k.subagent_id);
              if (c) updateSubagentCard(c, k.summary, k.steps);
            } else if (k.type === 'verifier_started') {
              sawToolOrCheckpoint = true;
              flushLiveRender();
              session.events.push(payload);
              const key = `${k.attempt}:${k.command}`;
              const c = createVerifierCard(k.command, k.attempt);
              const group = detail === 'concise' ? ensureProcessGroup() : null;
              liveVerifiers.set(key, { card: c, group });
              if (group) group.addStep(c, '自动验证');
              else inner.appendChild(c);
            } else if (k.type === 'verifier_completed') {
              sawToolOrCheckpoint = true;
              session.events.push(payload);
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
              session.events.push(payload);
              const note = createMemorySavedNote(k.content, k.scope);
              if (detail === 'concise') ensureProcessGroup().addStep(note, '记住偏好');
              else inner.appendChild(note);
            } else if (k.type === 'checkpoint_created') {
              sawToolOrCheckpoint = true;
              session.events.push(payload);
              syncCheckpointsHeader();
            } else if (k.type === 'user_message') {
              session.events.push(payload);
            } else if (k.type === 'turn_completed') {
              flushLiveRender();
              finishProcessGroup();
              session.events.push(payload);
              terminalReceived = true;
              traceTerminalReceived = true;
              const error = k.status === 'error' ? k.final_answer : undefined;
              terminalCard = renderTurnStatus(inner, terminalCard, { ...k, error }, terminalSignal?.reason);
            } else {
              const signal = turnStatusSignal(k);
              if (signal) {
                session.events.push(payload);
                terminalSignal = signal;
              }
            }
            if (!isDeltaEvent && isNearBottom()) {
              tl.scrollTop = tl.scrollHeight;
            }
          } else if (evName === 'done') {
            flushLiveRender();
            finishProcessGroup();
            terminalReceived = true;
            if (tl.contains(inner)) {
              terminalCard = renderTurnStatus(inner, terminalCard, payload, terminalSignal?.reason);
              if (isNearBottom()) tl.scrollTop = tl.scrollHeight;
            }
          }
        }
      }
      if (!terminalReceived) throw new Error('连接已结束。请打开会话历史查看本轮的最新状态。');
      await loadSessions();
    } catch (e) {
      if (!terminalReceived && tl.contains(inner)) {
        const status = runSessionId ? 'disconnected' : 'error';
        const reason = runSessionId
          ? '未能确认服务器的最终状态。请打开会话历史查看运行结果。'
          : e.message;
        renderTurnStatus(inner, terminalCard, { status }, reason);
        tl.scrollTop = tl.scrollHeight;
      }
    } finally {
      flushLiveRender();
      if (liveMsg) wireCopyButtons(liveMsg);
      finishProcessGroup();
      if (reader) await reader.cancel().catch(() => {});
      stopActiveTurn = null;
      setStreaming(false);
      if (traceTerminalReceived && tl.contains(inner) && detail !== runSettings().output_detail) {
        timeline.renderTimeline();
      }
      if (sawToolOrCheckpoint || !$('gitDrawerBackdrop')?.classList?.contains('hidden')) {
        loadGitDiff();
      }
      if (tl.contains(inner) && session.id && !messageQueue.length && typeof window!=='undefined') {
        window.LiziContinuity?.refresh(session.id);
      }
      if (messageQueue.length > 0) {
        const nextMsg = messageQueue.shift();
        renderQueue();
        runTurnStream(nextMsg);
      }
    }
  }

  function autoResize() {
    const ta = $('promptInput');
    ta.style.height = 'auto';
    ta.style.height = Math.min(180, ta.scrollHeight) + 'px';
  }

  return {
    autoResize, handleFilesSelected, handlePrimarySubmit, queueMessage, steerActiveRun, abortActiveRun,
    continueFrom: (lastEventId) => runTurnStream('', { continue_from: lastEventId }),
    startWorkers: (prompt, tasks) => runTurnStream(prompt, { parallel_tasks:tasks }),
    isStreaming: () => isStreaming,
  };
}
