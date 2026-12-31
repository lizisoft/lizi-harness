  let config = null;
  let workspace = '';
  let projects = [];
  let generalSessions = [];
  let activeProjectId = null;
  const expandedWorkspaces = new Set(['__general__']);
  const session = { id: null, title: '新对话', events: [], showArchived: false, searchQuery: '' };
  let lastGitDiffData = { is_git_repo: false, files: [], diff: '' };
  let editingProfileId = null;
  let modelBinding;
  let isPickingProject = false;
  const ONBOARDING_DISMISS_KEY = 'lizi:model-onboarding:offline';
  let onboardingDismissed = false;
  let onboardingRequested = false;

  // Crisp monochrome Lucide-style SVGs (zero emojis anywhere!)
  const ICONS = {
    pin: `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M14 3.5 20.5 10l-1 1-2-1.5L14 13l.5 3-1.2 1.2-6.5-6.5L8 9.5l3 .5 3.5-3.5L13 4.5Z"/><path d="M10 14 4 20"/></svg>`,
    rename: `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 20h8"/><path d="M16.5 3.5a2.12 2.12 0 1 1 3 3L7.5 18.5 3.5 19.5l1-4Z"/></svg>`,
    archive: `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="4.5" rx="1.5"/><path d="M5 8.5v9.5a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8.5"/><path d="M10 13h4"/></svg>`,
    trash: `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 6.5h16"/><path d="M9.5 6.5V4.8A1.3 1.3 0 0 1 10.8 3.5h2.4a1.3 1.3 0 0 1 1.3 1.3v1.7"/><path d="M6.5 6.5 7.4 18.6a2 2 0 0 0 2 1.9h5.2a2 2 0 0 0 2-1.9l.9-12.1"/><path d="M10.2 11v5.5"/><path d="M13.8 11v5.5"/></svg>`,
    copy: `<svg width="13.5" height="13.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="11.5" height="11.5" rx="2.2"/><path d="M5.5 15H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2v.5"/></svg>`,
    fork: `<svg width="13.5" height="13.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="6.5" cy="5.5" r="2.5"/><circle cx="17.5" cy="5.5" r="2.5"/><circle cx="12" cy="18.5" r="2.5"/><path d="M6.5 8v1.5A3.5 3.5 0 0 0 10 13h4a3.5 3.5 0 0 0 3.5-3.5V8"/><path d="M12 13v3"/></svg>`,
    usage: `<svg width="13.5" height="13.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M5.5 19.5v-6"/><path d="M12 19.5V4.5"/><path d="M18.5 19.5v-10"/></svg>`,
    file: `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14.5 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7.5L14.5 2z"/><polyline points="14 2 14 8 20 8"/></svg>`,
    folder: `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>`,
    check: `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>`,
    x: `<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>`,
    plus: `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/></svg>`,
    sun: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="4"/><path d="M12 2v2"/><path d="M12 20v2"/><path d="m4.93 4.93 1.41 1.41"/><path d="m17.66 17.66 1.41 1.41"/><path d="M2 12h2"/><path d="M20 12h2"/><path d="m6.34 17.66-1.41 1.41"/><path d="m19.07 4.93-1.41 1.41"/></svg>`,
    moon: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z"/></svg>`,
    shield: `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg>`,
    zap: `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2"/></svg>`,
    eye: `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M2 12s3-7 10-7 10 7 10 7-3 7-10 7-10-7-10-7Z"/><circle cx="12" cy="12" r="3"/></svg>`,
    layers: `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>`,
    chevronDown: `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="6 9 12 15 18 9"/></svg>`,
    chevronRight: `<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="9 18 15 12 9 6"/></svg>`,
    steer: `<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="9 10 4 15 9 20"/><path d="M20 4v7a4 4 0 0 1-4 4H4"/></svg>`,
    verify: `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M22 11.08V12a10 10 0 1 1-5.93-9.14"/><polyline points="22 4 12 14.01 9 11.01"/></svg>`,
    bookmark: `<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m19 21-7-4-7 4V5a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2v16z"/></svg>`,
  };

  const MODE_META = {
    ask: { label: '每次确认', full: '每次确认', icon: ICONS.shield },
    auto: { label: '自动执行', full: '自动执行', icon: ICONS.zap },
    plan: { label: '只看不改', full: '只看不改', icon: ICONS.eye },
  };

  const EFFORT_LABELS = { off: '', low: '低思考', medium: '中思考', high: '高思考', xhigh: '超高思考', max: '极高思考' };
  const EFFORT_DISPLAY = { off: '关闭', low: '低思考', medium: '中思考', high: '高思考', xhigh: '超高思考', max: '极高思考' };
  const EFFORT_RANK = { off: 0, low: 1, medium: 2, high: 3, xhigh: 4, max: 5 };
  const DETAIL_LABELS = { concise: '简洁', balanced: '标准', detailed: '详细' };
  const $ = (id) => document.getElementById(id);

  function resolveModelEffortSpec(profile, modelOverride) {
    const meta = globalThis.LiziPolicy?.effort(profile,modelOverride ?? profile?.model);
    if(meta)return meta;
    const prov = String(profile?.provider || '').trim().toLowerCase();
    const base = String(profile?.api_base || '').trim().toLowerCase();
    const m = String(modelOverride ?? profile?.model ?? '').trim().toLowerCase();
    const tail = m.includes('/') ? m.slice(m.lastIndexOf('/') + 1) : m;

    if (prov === 'mock') {
      return { levels: ['off', 'low', 'medium', 'high'], fixedOn: false, note: '' };
    }

    if (base.includes('deepseek.com') || tail.startsWith('deepseek')) {
      if (tail.includes('reasoner') || tail.includes('-r1') || tail.startsWith('deepseek-r1')) {
        return { levels: [], fixedOn: true, note: '该模型内置深度思考（自动开启）' };
      }
      if (tail.includes('flash') || tail.includes('v4') || tail.includes('v3.2') || base.includes('deepseek.com')) {
        return { levels: ['off', 'low', 'high', 'max'], fixedOn: false, note: '' };
      }
      return { levels: [], fixedOn: false, note: '当前模型不支持思考强度调节' };
    }

    if (prov === 'anthropic' || prov === 'claude' || tail.startsWith('claude')) {
      if (
        tail.startsWith('claude-3-5') ||
        tail.startsWith('claude-3.5') ||
        tail.startsWith('claude-3-haiku') ||
        tail.startsWith('claude-3-opus') ||
        tail.startsWith('claude-3-sonnet') ||
        tail.startsWith('claude-2')
      ) {
        return { levels: [], fixedOn: false, note: '当前模型不支持思考强度调节' };
      }
      if (
        tail.includes('opus-4-6') ||
        tail.includes('opus-4.6') ||
        tail.includes('opus-4-5') ||
        tail.includes('opus-4.5') ||
        tail.includes('sonnet-4-6') ||
        tail.includes('sonnet-4.6') ||
        tail.includes('claude-4.6') ||
        tail.includes('claude-4-6') ||
        tail.includes('claude-4.5') ||
        tail.includes('claude-4-5') ||
        tail.includes('claude-5')
      ) {
        return { levels: ['off', 'low', 'medium', 'high', 'xhigh', 'max'], fixedOn: false, note: '' };
      }
      return { levels: ['off', 'low', 'medium', 'high'], fixedOn: false, note: '' };
    }

    if (tail.startsWith('o1') || tail.startsWith('o3') || tail.startsWith('o4')) {
      return { levels: ['low', 'medium', 'high'], fixedOn: false, note: '' };
    }
    if (
      tail.startsWith('gpt-4o') ||
      tail.startsWith('gpt-4.1') ||
      tail.startsWith('gpt-4-turbo') ||
      tail.startsWith('gpt-4-') ||
      tail === 'gpt-4' ||
      tail.startsWith('gpt-3.5')
    ) {
      return { levels: [], fixedOn: false, note: '当前模型不支持思考强度调节' };
    }
    if (tail.startsWith('gpt-6') || ((tail.startsWith('gpt-5') || tail.includes('codex')) && tail.includes('pro'))) {
      return { levels: ['off', 'low', 'medium', 'high', 'xhigh', 'max'], fixedOn: false, note: '' };
    }
    if (tail.startsWith('gpt-5.2') || tail.startsWith('gpt-5.3') || tail.startsWith('gpt-5.4') || tail.includes('codex')) {
      return { levels: ['off', 'low', 'medium', 'high', 'xhigh'], fixedOn: false, note: '' };
    }
    if (tail.startsWith('gpt-5')) {
      return { levels: ['off', 'low', 'medium', 'high'], fixedOn: false, note: '' };
    }

    if (tail.startsWith('gemini')) {
      if (tail.includes('2.0-flash-thinking')) {
        return { levels: [], fixedOn: true, note: '该模型内置深度思考（自动开启）' };
      }
      if (tail.includes('gemini-2.0') || tail.includes('gemini-1.5') || tail.includes('gemini-1.0')) {
        return { levels: [], fixedOn: false, note: '当前模型不支持思考强度调节' };
      }
      if (tail.includes('gemini-2.5-pro') || tail.includes('gemini-3-pro') || tail.includes('gemini-3.0-pro')) {
        return { levels: ['low', 'medium', 'high'], fixedOn: false, note: '' };
      }
      return { levels: ['off', 'low', 'medium', 'high'], fixedOn: false, note: '' };
    }

    if (tail.startsWith('qwq')) {
      return { levels: [], fixedOn: true, note: '该模型内置深度思考（自动开启）' };
    }
    if (tail.startsWith('qwen')) {
      if (tail.startsWith('qwen2') || tail.startsWith('qwen-2')) {
        return { levels: [], fixedOn: false, note: '当前模型不支持思考强度调节' };
      }
      return { levels: ['off', 'low', 'medium', 'high'], fixedOn: false, note: '' };
    }

    if (tail.startsWith('llama-3') || tail.startsWith('mistral') || tail.startsWith('gemma-2')) {
      return { levels: [], fixedOn: false, note: '当前模型不支持思考强度调节' };
    }

    return { levels: ['off', 'low', 'medium', 'high'], fixedOn: false, note: '' };
  }

  function clampEffortForSpec(requested, spec) {
    const levels = spec?.levels || [];
    if (levels.length === 0) return null;
    const target = Object.hasOwn(EFFORT_RANK, requested) ? EFFORT_RANK[requested] : 0;
    let best = levels[0];
    let bestDist = Math.abs((EFFORT_RANK[best] ?? 0) - target);
    for (const lvl of levels) {
      const rank = EFFORT_RANK[lvl] ?? 0;
      const dist = Math.abs(rank - target);
      if (dist < bestDist || (dist === bestDist && rank > (EFFORT_RANK[best] ?? 0))) {
        best = lvl;
        bestDist = dist;
      }
    }
    return best;
  }

  let lastEffortDotsKey = '';
  function syncEffortControl(requestedEffort) {
    const spec = resolveModelEffortSpec(activeProfile());
    const tag = $('composerEffortTag');
    const val = $('popEffortValue');
    const capsule = $('effortCapsule');
    const note = $('popEffortNote');
    const slider = $('popEffortSlider');
    const fill = $('effortSliderFill');
    const thumb = $('effortSliderThumb');
    const dots = $('effortSliderDots');

    if (spec.levels.length === 0) {
      capsule?.classList.add('hidden');
      if (note) {
        note.textContent = spec.note || '当前模型不支持思考强度调节';
        note.classList.remove('hidden');
      }
      const tier = spec.fixedOn ? 'high' : 'off';
      if (val) {
        val.textContent = spec.fixedOn ? '自动开启' : '不支持';
        val.dataset.tier = tier;
        val.setAttribute?.('data-tier', tier);
      }
      if (tag) tag.textContent = spec.fixedOn ? '深度思考' : '';
      return null;
    }

    const clamped = clampEffortForSpec(requestedEffort, spec);
    const idx = Math.max(0, spec.levels.indexOf(clamped));
    const maxIdx = Math.max(1, spec.levels.length - 1);
    const ratio = idx / maxIdx;

    capsule?.classList.remove('hidden');
    if (capsule) {
      capsule.dataset.tier = clamped;
      capsule.setAttribute?.('data-tier', clamped);
    }
    if (slider) {
      slider.min = '0';
      slider.max = String(spec.levels.length - 1);
      slider.value = String(idx);
    }
    if (fill) fill.style.width = `calc(30px + (100% - 30px) * ${ratio})`;
    if (thumb) thumb.style.left = `calc(3px + (100% - 30px) * ${ratio})`;
    if (dots) {
      const dotsKey = `${spec.levels.length}:${idx}`;
      if (dotsKey !== lastEffortDotsKey) {
        lastEffortDotsKey = dotsKey;
        dots.innerHTML = spec.levels
          .map((_, i) => `<span class="effort-capsule-dot${i <= idx ? ' passed' : ''}" style="left:calc(15px + (100% - 30px) * ${i / maxIdx})"></span>`)
          .join('');
      }
    }
    if (val) {
      val.textContent = EFFORT_DISPLAY[clamped] || '关闭';
      val.dataset.tier = clamped;
      val.setAttribute?.('data-tier', clamped);
    }
    if (tag) tag.textContent = EFFORT_LABELS[clamped] || '';
    if (note) {
      if (clamped === 'xhigh' || clamped === 'max') {
        note.textContent = '深度推理，耗时与用量会增加';
        note.classList.remove('hidden');
      } else {
        note.textContent = '';
        note.classList.add('hidden');
      }
    }
    return clamped;
  }

  function cleanPathDisplay(p) {
    return String(p || '').replace(/^\\\\\?\\UNC\\/i, '\\\\').replace(/^\\\\\?\\/, '');
  }

  function currentOutputDetail() {
    const v = config?.output_detail;
    return Object.hasOwn(DETAIL_LABELS, v) ? v : 'balanced';
  }

  function applyOutputDetail(detail) {
    const d = Object.hasOwn(DETAIL_LABELS, detail) ? detail : 'balanced';
    document.documentElement?.setAttribute('data-detail', d);
    document.querySelectorAll('[data-set-detail]').forEach((b) => {
      b.classList.toggle('active', b.dataset.setDetail === d);
    });
    document.querySelectorAll('#popDetailRow button').forEach((b) => {
      b.classList.toggle('active', b.dataset.detail === d);
    });
    const tag = $('composerDetailTag');
    if (tag) tag.textContent = d === 'balanced' ? '' : DETAIL_LABELS[d];
  }

  function showToast(msg) {
    const t = $('toast');
    t.textContent = msg;
    t.classList.remove('hidden');
    clearTimeout(showToast._t);
    showToast._t = setTimeout(() => t.classList.add('hidden'), 2600);
  }

  function confirmDialog({
    title = '请确认',
    message = '',
    confirmText = '确定',
    cancelText = '取消',
    danger = false,
  } = {}) {
    if (typeof document === 'undefined' || !document.body || typeof HTMLDialogElement === 'undefined') {
      return Promise.resolve(typeof confirm === 'function' ? confirm(message) : true);
    }
    document.querySelector('.confirm-dialog')?.close();
    return new Promise((resolve) => {
      let settled = false;
      const finish = (value) => {
        if (settled) return;
        settled = true;
        resolve(value);
      };
      const dialog = document.createElement('dialog');
      dialog.className = 'confirm-dialog';
      dialog.setAttribute('aria-labelledby', 'confirmDialogTitle');
      dialog.innerHTML = `
        <div class="confirm-head">
          <div class="confirm-icon${danger ? ' danger' : ''}" aria-hidden="true">${danger ? ICONS.trash : ICONS.shield}</div>
          <div class="confirm-copy">
            <h3 id="confirmDialogTitle"></h3>
            <p class="confirm-message"></p>
          </div>
        </div>
        <div class="confirm-actions">
          <button type="button" class="btn-outline" data-confirm="cancel"></button>
          <button type="button" class="${danger ? 'btn-danger-solid' : 'btn-solid'}" data-confirm="ok"></button>
        </div>
      `;
      dialog.querySelector('#confirmDialogTitle').textContent = title;
      dialog.querySelector('.confirm-message').textContent = message;
      const cancelBtn = dialog.querySelector('[data-confirm="cancel"]');
      const okBtn = dialog.querySelector('[data-confirm="ok"]');
      cancelBtn.textContent = cancelText;
      okBtn.textContent = confirmText;

      cancelBtn.addEventListener('click', () => {
        finish(false);
        dialog.close();
      });
      okBtn.addEventListener('click', () => {
        finish(true);
        dialog.close();
      });
      dialog.addEventListener('cancel', (e) => {
        e.preventDefault();
        finish(false);
        dialog.close();
      });
      dialog.addEventListener('click', (e) => {
        if (e.target === dialog) {
          finish(false);
          dialog.close();
        }
      });
      dialog.addEventListener('close', () => {
        dialog.remove();
        finish(false);
      }, { once: true });

      document.body.appendChild(dialog);
      dialog.showModal();
      (danger ? cancelBtn : okBtn).focus();
    });
  }
  globalThis.LiziConfirm = confirmDialog;
  globalThis.LiziAsk = (message, opts = {}) =>
    confirmDialog({
      title: opts.title || '请确认',
      message,
      confirmText: opts.confirmText || '确认',
      cancelText: opts.cancelText || '取消',
      danger: Boolean(opts.danger),
    });
  globalThis.LiziToast = showToast;

  // ==================== THEME & CONFIG ====================
  function applyTheme(theme) {
    const t = theme === 'dark' ? 'dark' : 'light';
    document.documentElement?.setAttribute('data-theme', t);
    $('themeIcon').innerHTML = t === 'dark' ? ICONS.sun : ICONS.moon;
    document.querySelectorAll('[data-set-theme]').forEach((b) => {
      b.classList.toggle('active', b.dataset.setTheme === t);
    });
  }

  function activeProfile() {
    if (!config) return null;
    return config.profiles.find((p) => p.id === config.active_profile_id) || config.profiles[0];
  }

  function isLocalModelEndpoint(value) {
    try {
      const url = new URL(String(value || '').trim());
      return ['http:', 'https:'].includes(url.protocol)
        && !url.username && !url.password
        && ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
    } catch {
      return false;
    }
  }

  function profileReady(profile) {
    if (!profile) return false;
    const provider = String(profile.provider || '').trim().toLowerCase();
    if (provider === 'mock') return true;
    if (!String(profile.model || '').trim()) return false;
    const local = isLocalModelEndpoint(profile.api_base);
    const ollama = profile.id === 'ollama' || provider === 'ollama';
    if (ollama) return local;
    if (local && !['anthropic', 'claude'].includes(provider)) return true;
    return Boolean(provider && String(profile.api_key || '').trim());
  }

  function isMockProfile(profile) {
    return String(profile?.provider || '').trim().toLowerCase() === 'mock';
  }

  function shouldShowModelOnboarding(profile, dismissed = false, profiles = []) {
    if (dismissed) return false;
    if (!isMockProfile(profile)) return !profileReady(profile);
    return !profiles.some((other) => !isMockProfile(other) && profileReady(other));
  }

  function rememberOnboardingDismissal(dismissed) {
    onboardingRequested = false;
    onboardingDismissed = dismissed;
    try {
      if (dismissed) localStorage.setItem(ONBOARDING_DISMISS_KEY, '1');
      else localStorage.removeItem(ONBOARDING_DISMISS_KEY);
    } catch {
      // Fallback to memory when the browser blocks local storage.
    }
  }

  const MODEL_ONBOARDING = Object.freeze({
    deepseek: {
      label: 'DeepSeek', provider: 'openai', group: 0,
      endpoint: 'https://api.deepseek.com/v1', preferred: ['deepseek-flash', 'deepseek-v4-pro', 'deepseek-chat'],
    },
    dashscope: {
      label: '阿里云百炼', provider: 'openai', group: 0,
      endpoint: 'https://dashscope.aliyuncs.com/compatible-mode/v1', preferred: ['qwen-plus', 'qwen-turbo'],
    },
    volcengine: {
      label: '火山引擎（豆包 / 方舟）', provider: 'openai', group: 0,
      endpoint: 'https://ark.cn-beijing.volces.com/api/v3', preferred: [],
    },
    siliconflow: {
      label: '硅基流动（SiliconFlow）', provider: 'openai', group: 0,
      endpoint: 'https://api.siliconflow.cn/v1', preferred: [],
    },
    moonshot: {
      label: '月之暗面（Kimi）', provider: 'openai', group: 0,
      endpoint: 'https://api.moonshot.cn/v1', preferred: [],
    },
    zhipu: {
      label: '智谱 AI（GLM）', provider: 'openai', group: 0,
      endpoint: 'https://open.bigmodel.cn/api/paas/v4', preferred: [],
    },
    openai: {
      label: 'OpenAI', provider: 'openai', group: 1,
      endpoint: 'https://api.openai.com/v1', preferred: ['gpt-5-mini', 'gpt-4.1-mini', 'gpt-4o-mini'],
    },
    anthropic: {
      label: 'Claude', provider: 'anthropic', group: 1,
      endpoint: 'https://api.anthropic.com', preferred: [],
    },
    gemini: {
      label: 'Gemini', provider: 'openai', group: 1,
      endpoint: 'https://generativelanguage.googleapis.com/v1beta/openai',
      preferred: ['gemini-2.5-flash', 'gemini-2.5-flash-lite'],
    },
    openrouter: {
      label: 'OpenRouter', provider: 'openai', group: 1,
      endpoint: 'https://openrouter.ai/api/v1', preferred: [],
    },
    ollama: {
      label: '本地 Ollama', provider: 'openai', group: 2,
      endpoint: 'http://127.0.0.1:11434/v1', preferred: [],
    },
    custom: {
      label: '自定义兼容接口', provider: 'openai', group: 2,
      endpoint: '', preferred: [],
    },
  });

  function onboardingService(id, customBase = '', stored = config.profiles.find((profile) => profile.id === id)) {
    const preset = MODEL_ONBOARDING[id];
    if (id === 'custom') {
      return { local: isLocalModelEndpoint(customBase), preset, stored: null,
        apiBase: customBase, canUse: true };
    }
    const local = id === 'ollama';
    const enteredBase = String(stored?.api_base || '').trim().replace(/\/+$/, '');
    const apiBase = enteredBase || preset.endpoint;
    const expectedProvider = !stored
      || [preset.provider, ...(local ? ['ollama', 'openai_compat'] : [])].includes(stored.provider);
    const matchesEndpoint = local ? isLocalModelEndpoint(apiBase) : apiBase === preset.endpoint;
    return {
      local, preset, stored, apiBase,
      canUse: expectedProvider && matchesEndpoint && (!stored?.api_key || Boolean(enteredBase)),
    };
  }

  function normalizeOnboardingBase(value) {
    try {
      const url = new URL(value.trim());
      if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password
          || url.search || url.hash) return '';
      return url.href.replace(/\/+$/, '');
    } catch {
      return '';
    }
  }

  function newCustomProfileId() {
    let id;
    do {
      id = 'custom_' + Date.now().toString(36) + '_' + Math.random().toString(36).slice(2, 10);
    } while (config.profiles.some((profile) => profile.id === id));
    return id;
  }

  function profileGroup(profile) {
    if (isMockProfile(profile)) return 3;
    const preset = MODEL_ONBOARDING[profile.id];
    if (!preset || profile.id === 'custom') return 2;
    const service = onboardingService(profile.id, '', profile);
    return service.canUse ? preset.group : 2;
  }

  function isOnboardingChatModel(model) {
    return !/(embed|moderation|rerank|whisper|dall[-_]?e|(^|[-_:])(?:image|imagen|audio|video|tts|speech|realtime|veo|sora|music)(?:[-_:]|$))/i.test(model);
  }

  function selectOnboardingModel(models, preferred, current) {
    const chatModels = models.filter(isOnboardingChatModel);
    if (chatModels.includes(current)) return current;
    return preferred.find((model) => chatModels.includes(model)) || chatModels[0];
  }

  async function onboardingRequest(path, body, failureNote) {
    const response = await fetch(path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(45000),
    });
    const data = await response.json();
    if (!response.ok || !data.ok) {
      const authError = /\b(?:401|403)\b|invalid[_ ]api[_ ]key|authentication/i.test(String(data.error || ''));
      throw new Error(authError ? '访问密钥未通过验证，请检查后重试。' : failureNote);
    }
    return data;
  }

  function syncWelcomeOnboarding() {
    const welcome = $('timeline')?.querySelector('.welcome');
    if (!welcome) return;
    const mounted = welcome.querySelector('.model-onboarding');
    const reopen = welcome.querySelector('.model-onboarding-reopen');
    const active = activeProfile();
    const activeIsMock = isMockProfile(active);
    const shouldShow = config && (onboardingRequested
      || shouldShowModelOnboarding(active, activeIsMock && onboardingDismissed, config.profiles));
    if (!shouldShow) {
      mounted?.remove();
      if (config && activeIsMock && !reopen) {
        const button = document.createElement('button');
        button.type = 'button';
        button.className = 'model-onboarding-reopen';
        button.textContent = '连接模型';
        button.addEventListener('click', () => {
          onboardingRequested = true;
          syncWelcomeOnboarding();
          $('onboardingProvider')?.focus();
        });
        welcome.appendChild(button);
      } else if (!activeIsMock) {
        reopen?.remove();
      }
      return;
    }
    reopen?.remove();
    if (mounted) return;

    const card = $('modelOnboardingTemplate').content.firstElementChild.cloneNode(true);
    const provider = card.querySelector('#onboardingProvider');
    const key = card.querySelector('#onboardingKey');
    const base = card.querySelector('#onboardingBaseUrl');
    const baseField = card.querySelector('[data-field="base"]');
    const hint = card.querySelector('#onboardingHint');
    const model = card.querySelector('#onboardingModel');
    const modelField = card.querySelector('[data-field="model"]');
    const manual = card.querySelector('#onboardingModelId');
    const manualField = card.querySelector('[data-field="manual-model"]');
    const manualToggle = card.querySelector('#onboardingManualToggle');
    const status = card.querySelector('#onboardingStatus');
    const submit = card.querySelector('.model-onboarding-submit');
    const offline = card.querySelector('.model-onboarding-offline');
    const settings = card.querySelector('.model-onboarding-settings');
    let available = [], discovered = null, customId = null, manualEntry = false;

    function setStatus(message = '', error = false) {
      status.textContent = message;
      status.classList.toggle('hidden', !message);
      status.classList.toggle('is-error', error);
    }

    function setBusy(busy) {
      [provider, key, base, model, manual, manualToggle, offline, settings, submit].forEach((control) => {
        control.disabled = busy;
      });
    }

    function resetModels() {
      available = []; discovered = null; customId = null; manualEntry = false;
      model.replaceChildren();
      manual.value = '';
      modelField.classList.add('hidden');
      manualField.classList.add('hidden');
      manualToggle.classList.add('hidden');
      setStatus();
    }

    function updateProvider() {
      key.value = '';
      base.value = '';
      resetModels();
      const custom = provider.value === 'custom';
      const service = onboardingService(provider.value);
      baseField.classList.toggle('hidden', !custom);
      card.querySelector('[data-field="key"]').classList.toggle('hidden', !custom && (service.local || !service.canUse));
      submit.classList.toggle('hidden', !service.canUse);
      settings.classList.toggle('hidden', service.canUse);
      if (!service.canUse) {
        hint.textContent = '这项服务使用自定义配置，可在模型管理中测试并启用。';
      } else if (custom) {
        hint.textContent = '填写兼容 OpenAI 的服务地址，可包含网关子路径。本机服务可留空密钥。';
      } else if (service.local) {
        hint.textContent = '请先启动本机 Ollama，并准备至少一个模型。连接本机无需填写密钥。';
      } else if (service.stored?.api_key) {
        hint.textContent = '留空可使用已保存的密钥，也可以粘贴一个新密钥。';
      } else {
        hint.textContent = '';
      }
      hint.classList.toggle('hidden', !hint.textContent);
    }

    provider.addEventListener('change', updateProvider);
    key.addEventListener('input', resetModels);
    base.addEventListener('input', () => {
      key.value = '';
      resetModels();
    });
    function showManualModel() {
      manualEntry = true;
      manualField.classList.remove('hidden');
      modelField.classList.add('hidden');
      manualToggle.classList.toggle('hidden', available.length === 0);
      manualToggle.textContent = '返回模型列表';
      manual.focus();
    }
    manualToggle.addEventListener('click', () => {
      if (!manualEntry) return showManualModel();
      manualEntry = false;
      manualField.classList.add('hidden');
      modelField.classList.remove('hidden');
      manualToggle.textContent = '手动填写模型 ID';
      model.focus();
    });
    settings.addEventListener('click', () => openSettingsModal('connections',provider.value));
    offline.addEventListener('click', async () => {
      setBusy(true);
      try {
        if (activeProfile()?.provider !== 'mock') {
          await saveConfigToServer({ ...config, active_profile_id: 'mock' });
        }
        rememberOnboardingDismissal(true);
        syncWelcomeOnboarding();
        showToast('已进入离线体验');
        $('promptInput').focus();
      } catch {
        setStatus('离线设置保存失败，请重试。', true);
      } finally {
        setBusy(false);
      }
    });

    card.querySelector('form').addEventListener('submit', async (event) => {
      event.preventDefault();
      if (submit.disabled) return;
      const serviceId = provider.value;
      const isCustom = serviceId === 'custom';
      const customBase = isCustom ? normalizeOnboardingBase(base.value) : '';
      if (isCustom && !customBase) {
        setStatus('请填入有效的 HTTP 或 HTTPS 服务地址。', true);
        base.focus();
        return;
      }
      const { local, preset, stored, apiBase, canUse } = onboardingService(serviceId, customBase);
      if (!canUse) return;
      const enteredKey = key.value.trim();
      const apiKey = enteredKey || stored?.api_key || '';
      if ((!local && !apiKey) || enteredKey.includes('••••')) {
        setStatus('请填入有效的访问密钥。', true);
        key.focus();
        return;
      }

      if (manualEntry && !manual.value.trim()) {
        setStatus('请填写服务商提供的模型 ID。', true);
        manual.focus();
        return;
      }
      if (isCustom && !customId) customId = newCustomProfileId();
      const id = isCustom ? customId : serviceId;
      setBusy(true);
      let failureNote = local
        ? '未找到本机模型。请确认 Ollama 已启动并下载了模型。'
        : '获取模型失败，请检查密钥、服务权限与网络后重试。';
      try {
        if (!manualEntry && available.length === 0) {
          setStatus('正在获取可用模型…');
          let discovery;
          try {
            discovery = await onboardingRequest('/api/config/models', {
              profile_id: id, provider: preset.provider, api_base: apiBase, api_key: apiKey,
            }, failureNote);
          } catch (error) {
            showManualModel();
            const authError = error.message === '访问密钥未通过验证，请检查后重试。';
            setStatus(authError ? error.message : '无法获取模型列表，请填写服务商提供的模型 ID 后测试。', authError);
            return;
          }
          discovered=discovery.capabilities||null;
          available = Array.isArray(discovery.models)
            ? [...new Set(discovery.models
              .filter((value) => typeof value === 'string')
              .map((value) => value.trim())
              .filter((value) => value && isOnboardingChatModel(value)))]
            : [];
          if (available.length === 0) {
            showManualModel();
            setStatus('没有找到可对话的模型，请填写服务商提供的模型 ID 后测试。');
            return;
          }
          for (const name of available) {
            const option = document.createElement('option');
            option.value = name;
            option.textContent = name;
            model.appendChild(option);
          }
          model.value = selectOnboardingModel(available, preset.preferred, stored?.model);
          manualToggle.textContent = '手动填写模型 ID';
          manualToggle.classList.remove('hidden');
          if (isCustom || serviceId === 'volcengine') {
            modelField.classList.remove('hidden');
            setStatus(`已找到 ${available.length} 个模型，选好后点击「测试并开始」。`);
            return;
          }
        }

        if (!card.isConnected) return;
        const selectedModel = manualEntry ? manual.value.trim() : model.value;
        const models = [...new Set([selectedModel, ...available])];
        const profile = {
          ...stored,
          id, label: stored?.label || (isCustom ? `${preset.label} · ${new URL(apiBase).host}` : preset.label),
          provider: preset.provider, api_base: apiBase, api_key: apiKey,
          model: selectedModel, available_models: available.includes(selectedModel) ? available : models,
        };
        setStatus(`正在测试 ${profile.model}…`);
        failureNote = local
          ? '本机模型未能响应，请确认 Ollama 正常运行，或换一个模型后重试。'
          : '模型未能响应，请检查服务权限与余额，或换一个模型后重试。';
        await onboardingRequest('/api/config/test', { profile }, failureNote);

        if (!card.isConnected) return;
        setStatus('连接成功，正在保存…');
        failureNote = '模型连接成功，但保存失败。请重试。';
        const current = config.profiles.find((item) => item.id === id);
        if (current && (isCustom || !stored || current.provider !== stored.provider
            || current.api_base !== stored.api_base || current.api_key !== stored.api_key)) {
          throw new Error(failureNote);
        }
        const profiles = current
          ? config.profiles.map((item) => item.id === id ? profile : item)
          : [...config.profiles, profile];
        try {
          if(discovered)globalThis.LiziPolicy?.remember(profile,discovered);
          await saveConfigToServer({ ...config, profiles, active_profile_id: id });
        } catch {
          throw new Error(failureNote);
        }
        key.value = '';
        rememberOnboardingDismissal(false);
        syncWelcomeOnboarding();
        showToast(`已启用 ${preset.label} · ${profile.model}`);
        $('promptInput').focus();
      } catch (error) {
        const known = error.message === failureNote || error.message === '访问密钥未通过验证，请检查后重试。';
        setStatus(known ? error.message : failureNote, true);
        modelField.classList.toggle('hidden', manualEntry || available.length === 0);
      } finally {
        setBusy(false);
      }
    });

    const readyPreset = config.profiles.find((item) => (
      Object.hasOwn(MODEL_ONBOARDING, item.id) && profileReady(item)
    ));
    provider.value = active && Object.hasOwn(MODEL_ONBOARDING, active.id)
      ? active.id
      : readyPreset?.id || 'deepseek';
    updateProvider();
    welcome.insertBefore(card, welcome.querySelector('.quick-prompts'));
  }

  async function loadConfig() {
    const res = await fetch('/api/config');
    const data = await res.json();
    workspace = cleanPathDisplay(data.workspace || '');
    config = data.config;
    modelBinding = data.model_binding;
    if (!config.mcp_servers) config.mcp_servers = [];
    if (!config.projects) config.projects = [];
    $('settingsWorkspacePath').textContent = workspace || '当前为通用对话（未打开本地文件夹）';
    applyTheme(config.theme || 'light');
    applyOutputDetail(config.output_detail || 'balanced');
    syncComposerHeader();
  }

  async function saveConfigToServer(nextConfig = config) {
    const res = await fetch('/api/config', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(nextConfig),
    });
    const data = await res.json();
    if (!res.ok) throw new Error(data.error || '保存失败');
    config = data.config;
    modelBinding = data.model_binding;
    if (!config.mcp_servers) config.mcp_servers = [];
    if (!config.projects) config.projects = [];
    applyTheme(config.theme || 'light');
    applyOutputDetail(config.output_detail || 'balanced');
    syncComposerHeader();
  }

  function syncComposerHeader() {
    if (!config) return;
    const ap = activeProfile();
    const modelName = isMockProfile(ap) ? '离线体验' : (ap?.model || ap?.label || '未配置模型');
    $('composerModelText').textContent = modelName;
    $('btnModelPicker').title=studioPreferences.usesRouting()?'按任务选用已授权的模型':'切换模型或思考方式';
    const eff = config.reasoning_effort || 'off';
    syncEffortControl(eff);
    studioPreferences.composer();
    applyOutputDetail(config.output_detail || 'balanced');

    const mode = Object.hasOwn(MODE_META, config.execution_mode) ? config.execution_mode : 'ask';
    $('modeLabel').textContent = MODE_META[mode].label;
    $('modeIcon').innerHTML = MODE_META[mode].icon;

    document.querySelectorAll('#modePopover .pop-mode-item').forEach((btn) => {
      const isCur = btn.dataset.mode === mode;
      btn.classList.toggle('active', isCur);
      btn.querySelector('.pmi-check').innerHTML = isCur ? ICONS.check : '';
    });

    $('settingsDot').classList.toggle('hidden', profileReady(ap));
    syncWelcomeOnboarding();
  }

  function visibleModelsForProfile(profile) {
    if (!profile) return [];
    const current = String(profile.model || '').trim();
    const available = Array.isArray(profile.available_models)
      ? [...new Set(profile.available_models.map((m) => String(m || '').trim()).filter(Boolean))]
      : [];
    const curated = Array.isArray(profile.visible_models)
      ? [...new Set(profile.visible_models.map((m) => String(m || '').trim()).filter(Boolean))]
      : [];
    if (curated.length > 0) {
      const out = [...curated];
      if (current && !out.includes(current)) out.unshift(current);
      return out;
    }
    if (available.length > 0) {
      if (current && !available.includes(current)) return [current, ...available];
      return available;
    }
    return current ? [current] : [];
  }

  function renderModelPopover() {
    studioPreferences.popover();
    const list = $('popModelList');
    const footer = $('popModelFooter');
    list.innerHTML = '';
    if (footer) {
      footer.innerHTML = '';
      footer.classList.add('hidden');
    }

    // Strictly show ONLY the active provider's models!
    const ap = activeProfile();
    $('popProviderTitle').textContent = isMockProfile(ap) ? '离线体验' : (ap ? `${ap.label} 模型` : '模型');
    $('btnPopOpenSettings').classList.toggle('is-connection-needed', isMockProfile(ap) || !profileReady(ap));

    if (!ap) {
      list.innerHTML = '<div style="padding:8px;font-size:12px;color:var(--text-3)">尚未配置模型，请点击「管理模型」连接服务商。</div>';
      return;
    }

    if (isMockProfile(ap)) {
      list.innerHTML = '<div style="padding:8px;font-size:12px;color:var(--text-3)">连接真实模型，开始日常对话。</div>';
      return;
    }

    const allModels = (ap.available_models && ap.available_models.length > 0)
      ? [...new Set(ap.available_models.map((m) => String(m || '').trim()).filter(Boolean))]
      : (ap.model ? [ap.model] : []);
    const rawModels = visibleModelsForProfile(ap);
    const currentModel = String(ap.model || '').trim();
    const models = currentModel
      ? [...rawModels].sort((a, b) => (a === currentModel ? -1 : b === currentModel ? 1 : 0))
      : rawModels;

    if (models.length === 0) {
      list.innerHTML = '<div style="padding:8px;font-size:12px;color:var(--text-3)">暂无模型，请点击「管理模型」同步模型列表。</div>';
      return;
    }

    for (const m of models) {
      const isCurrent = m === ap.model;
      const btn = document.createElement('button');
      btn.className = 'pop-model-item' + (isCurrent ? ' active' : '');
      btn.innerHTML = `
        <span>${escapeHtml(m)}</span>
        ${isCurrent ? `<span style="color:var(--blue);display:inline-flex">${ICONS.check}</span>` : ''}
      `;
      btn.addEventListener('click', async () => {
        // Explicit picks pause automatic switching without losing saved routes.
        const preference=studioPreferences.usesRouting()?'manual':studioPreferences.current();
        try {
          await saveConfigToServer({...config,model_preference:preference,
            profiles:config.profiles.map(p=>p.id===ap.id?{...p,model:m}:p)});
          $('modelPopover').classList.add('hidden');
          showToast('已切换模型 · '+m);
        } catch(e) {showToast(e.message);}
      });
      list.appendChild(btn);
    }

    const hiddenCount = Math.max(0, allModels.length - models.length);
    if (!isMockProfile(ap) && allModels.length > 1 && (hiddenCount > 0 || allModels.length > 3)) {
      const manageBtn = document.createElement('button');
      manageBtn.type = 'button';
      manageBtn.className = 'pop-model-manage';
      manageBtn.textContent = hiddenCount > 0
        ? `已隐藏 ${hiddenCount} 个模型 · 调整展示`
        : '筛选常用展示模型…';
      manageBtn.addEventListener('click', () => {
        $('modelPopover').classList.add('hidden');
        openSettingsModal('connections', ap.id);
        setTimeout(() => $('visibleModelSearch')?.focus?.(), 60);
      });
      if (footer) {
        footer.appendChild(manageBtn);
        footer.classList.remove('hidden');
      } else {
        list.appendChild(manageBtn);
      }
    }
  }

  // ==================== MULTI-PROJECT WORKSPACES ====================
  function formatProjectSubpath(rawPath) {
    const clean = cleanPathDisplay(rawPath).replace(/[\\/]+$/, '');
    const desktopMatch = clean.match(/[\\/]Desktop[\\/](.+)$/i);
    if (desktopMatch) return `Desktop\\${desktopMatch[1]}`;
    const sep = clean.includes('\\') ? '\\' : '/';
    const parts = clean.split(/[\\/]/).filter(Boolean);
    if (parts.length <= 2) return clean;
    return `…${sep}${parts[parts.length - 2]}${sep}${parts[parts.length - 1]}`;
  }

  async function loadProjects() {
    const res = await fetch('/api/projects');
    if (!res.ok) return;
    const data = await res.json();
    workspace = data.active_workspace || '';
    activeProjectId = data.active_project_id || null;
    projects = data.projects || [];
    generalSessions = data.general_sessions || [];
    expandedWorkspaces.add(activeProjectId || '__general__');
    if (config) {
      config.projects = projects;
      config.active_project_id = activeProjectId;
    }
    $('settingsWorkspacePath').textContent = workspace || '通用对话（未绑定项目目录）';
    renderProjectList();
  }

  function syncActiveProjectBadge() {
    const active = projects.find((p) => p.id === activeProjectId);
    const badge = $('activeProjectBadge');
    const gitBtn = $('btnGitDiff');
    const modeAnchor = document.querySelector('.mode-anchor');
    const generalBtn = $('btnGeneralMode');
    const promptInput = $('promptInput');
    $('btnProjectTools')?.classList.toggle('hidden', !active);
    $('btnProjectTools')?.classList.toggle('is-trusted', Boolean(active && config?.sandbox_mode === 'trusted_local'));

    if (generalBtn) generalBtn.classList.toggle('active', !active);

    if (active) {
      $('activeProjectName').textContent = active.name;
      badge.title = cleanPathDisplay(active.display_path || active.path);
      badge.classList.remove('hidden');
      if (gitBtn) gitBtn.classList.remove('hidden');
      if (modeAnchor) modeAnchor.classList.remove('hidden');
      if (promptInput) {
        promptInput.placeholder = `在「${active.name}」中工作… 可以拖入文档或图片`;
      }
    } else {
      badge.classList.add('hidden');
      if (gitBtn) gitBtn.classList.add('hidden');
      if (modeAnchor) modeAnchor.classList.add('hidden');
      if (promptInput) {
        promptInput.placeholder = '说说想做什么，也可以拖入文档或图片…';
      }
    }
  }

  async function switchAndOpenSession(projectOrNull, sid, title) {
    const targetId = projectOrNull?.id || null;
    if (targetId !== activeProjectId) {
      if (conversation.hasAnyStreaming()) {
        showToast('有任务正在运行，暂不支持切换工作空间（同工作空间内可自由切换对话）');
        return;
      }
      const res = await fetch('/api/projects/select', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ project_id: targetId }),
      });
      const data = await res.json();
      if (!res.ok) {
        showToast(data.error || '切换失败');
        return;
      }
      workspace = data.active_workspace || '';
      activeProjectId = data.active_project_id || null;
      projects = data.projects || [];
      generalSessions = data.general_sessions || [];
      expandedWorkspaces.add(activeProjectId || '__general__');
      if (config) {
        config.projects = projects;
        config.active_project_id = activeProjectId;
      }
      $('settingsWorkspacePath').textContent = workspace || '通用对话（未绑定项目目录）';
      session.showArchived = false;
      $('btnShowArchived').classList.remove('active');
      resetToNewChat();
      renderProjectList();
      await loadSessions();
      if(activeProjectId!==targetId)return;
      if (activeProjectId) loadGitDiff();
    }
    await sessions.openSession(sid, title);
  }

  function renderNestedSessions(container, projectOrNull, list, q) {
    const filtered = q
      ? list.filter((s) => String(s.title || '').toLowerCase().includes(q))
      : list;
    if (filtered.length === 0) {
      const empty = document.createElement('div');
      empty.className = 'ws-empty';
      empty.textContent = q ? '没有匹配的对话' : '暂无对话';
      container.appendChild(empty);
      return;
    }
    const runningIds = conversation.runningSessionIds();
    for (const s of filtered) {
      const item = document.createElement('button');
      item.type = 'button';
      item.dataset.sid = s.session_id;
      item.className = 'ws-child-row' + (runningIds.has(s.session_id) ? ' is-running' : '');
      item.title = s.title || '对话';
      item.innerHTML = `<span class="session-running-dot" aria-label="运行中" title="运行中"></span><span class="ws-child-title">${escapeHtml(s.title || '对话')}</span>`;
      item.addEventListener('click', () => switchAndOpenSession(projectOrNull, s.session_id, s.title));
      container.appendChild(item);
    }
  }

  function renderProjectList() {
    const el = $('projectList');
    const sessionListEl = $('sessionList');
    const genGroup = $('generalWsGroup');
    const genChildren = $('generalWsChildren');
    const genCount = $('generalWsCount');
    const q = (session.searchQuery || '').trim().toLowerCase();

    syncActiveProjectBadge();

    // Dock #sessionList safely before clearing containers so its DOM node is never discarded.
    if (sessionListEl && sessionListEl.parentNode) {
      sessionListEl.parentNode.removeChild(sessionListEl);
    }

    // Update General Chat group
    const genActive = !activeProjectId;
    const genMatches = q
      ? generalSessions.filter((s) => String(s.title || '').toLowerCase().includes(q))
      : generalSessions;
    const genExpanded = expandedWorkspaces.has('__general__') || (q.length > 0 && genMatches.length > 0);
    if (genCount) {
      genCount.textContent = String(generalSessions.length);
      genCount.classList.toggle('hidden', generalSessions.length === 0);
    }
    genGroup?.classList.toggle('expanded', genExpanded);
    if (genChildren) {
      genChildren.innerHTML = '';
      genChildren.classList.toggle('hidden', !genExpanded);
      if (genActive && sessionListEl) {
        genChildren.appendChild(sessionListEl);
      } else {
        renderNestedSessions(genChildren, null, generalSessions, q);
      }
    }

    // Rebuild project groups
    el.innerHTML = '';
    if (projects.length === 0) {
      const hint = document.createElement('div');
      hint.className = 'ws-empty';
      hint.style.padding = '8px 10px';
      hint.textContent = '点上方 + 打开本地文件夹';
      el.appendChild(hint);
    } else {
      for (const p of projects) {
        const isActive = p.id === activeProjectId;
        const pSessions = Array.isArray(p.sessions) ? p.sessions : [];
        const pMatches = q
          ? pSessions.filter((s) => String(s.title || '').toLowerCase().includes(q))
          : pSessions;
        const isExpanded = expandedWorkspaces.has(p.id) || (q.length > 0 && pMatches.length > 0);
        const fullPath = cleanPathDisplay(p.display_path || p.path);
        const subPath = formatProjectSubpath(fullPath);

        const group = document.createElement('div');
        group.className = 'ws-group' + (isExpanded ? ' expanded' : '');
        group.dataset.ws = p.id;

        const row = document.createElement('div');
        row.className = 'project-row' + (isActive ? ' active' : '');
        row.title = fullPath;
        row.innerHTML = `
          <button type="button" class="ws-chevron" data-op="toggle" aria-label="展开或收起对话" title="${isExpanded ? '收起' : '展开'}对话">${ICONS.chevronRight}</button>
          <div class="project-main">
            <span class="btn-svg">${ICONS.folder}</span>
            <div class="project-meta">
              <span class="project-name">${escapeHtml(p.name)}</span>
              <span class="project-path">${escapeHtml(subPath)}</span>
            </div>
          </div>
          <span class="ws-count${pSessions.length === 0 ? ' hidden' : ''}">${pSessions.length}</span>
          <div class="project-ops">
            <button type="button" class="op-btn" data-op="new-chat" title="在此项目新建对话">${ICONS.plus}</button>
            <button type="button" class="op-btn danger" data-op="del" title="移除工作空间（不删除本地文件）">${ICONS.x}</button>
          </div>
        `;

        const toggleExpand = (e) => {
          e?.stopPropagation?.();
          if (expandedWorkspaces.has(p.id)) expandedWorkspaces.delete(p.id);
          else expandedWorkspaces.add(p.id);
          renderProjectList();
        };
        row.querySelector('[data-op="toggle"]')?.addEventListener('click', toggleExpand);

        const onSelect = () => {
          if (!isActive) selectProject(p);
          else if (!expandedWorkspaces.has(p.id)) {
            expandedWorkspaces.add(p.id);
            renderProjectList();
          }
        };
        row.addEventListener('click', (e) => {
          if (e?.target?.closest?.('.project-ops, .ws-chevron')) return;
          onSelect();
        });
        row.querySelector('.project-main').addEventListener('click', (e) => {
          e?.stopPropagation?.();
          onSelect();
        });

        row.querySelector('[data-op="new-chat"]')?.addEventListener('click', async (e) => {
          e.stopPropagation();
          if (!isActive) {
            if (conversation.hasAnyStreaming()) {
              showToast('有任务正在运行，暂不支持切换工作空间（同工作空间内可自由新建对话）');
              return;
            }
            await selectProject(p);
          } else {
            expandedWorkspaces.add(p.id);
            renderProjectList();
            resetToNewChat();
          }
          $('promptInput')?.focus();
        });

        const delBtn = row.querySelector('[data-op="del"]');
        if (delBtn) {
          delBtn.addEventListener('click', async (e) => {
            e.stopPropagation();
            await removeProject(p);
          });
        }

        const children = document.createElement('div');
        children.className = 'ws-children' + (isExpanded ? '' : ' hidden');
        if (isActive && sessionListEl) {
          children.appendChild(sessionListEl);
        } else {
          renderNestedSessions(children, p, pSessions, q);
        }

        group.appendChild(row);
        group.appendChild(children);
        el.appendChild(group);
      }
    }

    // Safety net: guarantee #sessionList stays mounted in the document.
    if (sessionListEl && !sessionListEl.parentNode && genChildren) {
      genChildren.appendChild(sessionListEl);
    }
  }

  async function exitProjectMode() {
    expandedWorkspaces.add('__general__');
    if (!activeProjectId) {
      renderProjectList();
      resetToNewChat();
      return;
    }
    if (conversation.hasAnyStreaming()) {
      showToast('有任务正在运行，暂不支持切换工作空间');
      return;
    }
    const res = await fetch('/api/projects/select', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ project_id: null }),
    });
    const data = await res.json();
    if (!res.ok) {
      showToast(data.error || '切换失败');
      return;
    }
    workspace = '';
    activeProjectId = null;
    projects = data.projects || [];
    generalSessions = data.general_sessions || [];
    if (config) {
      config.projects = projects;
      config.active_project_id = null;
    }
    $('settingsWorkspacePath').textContent = '通用对话（未绑定项目目录）';
    renderProjectList();
    session.showArchived = false;
    $('btnShowArchived').classList.remove('active');
    resetToNewChat();
    await loadSessions();
    showToast('已切换到通用对话（无项目）');
  }

  async function selectProject(p) {
    if (conversation.hasAnyStreaming()) {
      showToast('有任务正在运行，暂不支持切换工作空间');
      return;
    }
    const res = await fetch('/api/projects/select', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ project_id: p.id }),
    });
    const data = await res.json();
    if (!res.ok) {
      showToast(data.error || '切换项目失败');
      return;
    }
    workspace = data.active_workspace || '';
    activeProjectId = data.active_project_id || null;
    projects = data.projects || [];
    generalSessions = data.general_sessions || [];
    expandedWorkspaces.add(p.id);
    if (config) {
      config.projects = projects;
      config.active_project_id = activeProjectId;
    }
    $('settingsWorkspacePath').textContent = workspace || '通用对话（未绑定项目目录）';
    renderProjectList();
    session.showArchived = false;
    $('btnShowArchived').classList.remove('active');
    resetToNewChat();
    await loadSessions();
    loadGitDiff();
    showToast(`已切换项目：${p.name}`);
  }

  async function pickLocalProjectFolder() {
    if (conversation.hasAnyStreaming()) {
      showToast('有任务正在运行，暂不支持切换工作空间');
      return;
    }
    if (isPickingProject) return;
    isPickingProject = true;
    const btn = $('btnAddProject');
    if (btn) btn.disabled = true;

    try {
      const res = await fetch('/api/projects/pick', { method: 'POST' });
      const data = await res.json();
      if (!res.ok) {
        if (data.fallback) {
          const form = $('addProjectForm');
          form.classList.remove('hidden');
          $('inputProjectPath').focus();
          return;
        }
        showToast(data.error || '打开文件夹选择器失败');
        return;
      }
      if (data.cancelled) return;

      projects = data.projects || [];
      generalSessions = data.general_sessions || [];
      activeProjectId = data.active_project_id || null;
      workspace = data.active_workspace || workspace;
      if (activeProjectId) expandedWorkspaces.add(activeProjectId);
      if (config) {
        config.projects = projects;
        config.active_project_id = activeProjectId;
      }
      $('addProjectForm').classList.add('hidden');
      $('settingsWorkspacePath').textContent = workspace;
      renderProjectList();
      session.showArchived = false;
      $('btnShowArchived').classList.remove('active');
      resetToNewChat();
      await loadSessions();
      loadGitDiff();
      showToast(`已打开项目：${data.project?.name || workspace}`);
    } catch (e) {
      showToast('无法调起系统文件夹选择器，请手动输入路径');
      $('addProjectForm').classList.remove('hidden');
      $('inputProjectPath').focus();
    } finally {
      isPickingProject = false;
      if (btn) btn.disabled = false;
    }
  }

  async function submitAddProject() {
    const pathVal = $('inputProjectPath').value.trim();
    const nameVal = $('inputProjectName').value.trim();
    if (!pathVal) {
      showToast('请输入本地项目目录路径');
      $('inputProjectPath').focus();
      return;
    }
    const res = await fetch('/api/projects', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ path: pathVal, name: nameVal || null }),
    });
    const data = await res.json();
    if (!res.ok) {
      showToast(data.error || '添加项目失败');
      return;
    }
    workspace = data.active_workspace;
    activeProjectId = data.active_project_id;
    projects = data.projects || [];
    generalSessions = data.general_sessions || [];
    if (activeProjectId) expandedWorkspaces.add(activeProjectId);
    if (config) {
      config.projects = projects;
      config.active_project_id = activeProjectId;
    }
    $('inputProjectPath').value = '';
    $('inputProjectName').value = '';
    $('addProjectForm').classList.add('hidden');
    $('settingsWorkspacePath').textContent = workspace;
    renderProjectList();
    resetToNewChat();
    await loadSessions();
    loadGitDiff();
    showToast(`已添加并切换到：${data.project?.name || pathVal}`);
  }

  async function removeProject(p) {
    if (conversation.hasAnyStreaming()) return showToast('请先完成或停止当前任务，再移除项目。');
    const loadedCount = p.id === activeProjectId && Array.isArray(p.sessions)
      ? p.sessions.length
      : 0;
    const totalCount = Math.max(
      Number(p.total_sessions) || 0,
      Array.isArray(p.sessions) ? p.sessions.length : 0,
      loadedCount,
    );
    const message = totalCount > 0
      ? `该工作空间下有 ${totalCount} 个对话。\n\n移除只会将此工作空间从侧边栏取消关联，不会删除本地文件，也不会把这些对话归入「通用对话」。\n\n之后重新添加同一文件夹，即可恢复这些历史对话。`
      : '移除只会将此工作空间从侧边栏取消关联，不会删除本地文件。';
    const ok = await confirmDialog({
      title: `移除工作空间「${p.name}」`,
      message,
      confirmText: '确认移除',
      cancelText: '取消',
      danger: true,
    });
    if (!ok) return;
    const res = await fetch(`/api/projects/${encodeURIComponent(p.id)}`, { method: 'DELETE' });
    const data = await res.json();
    if (!res.ok) {
      showToast(data.error || '移除项目失败');
      return;
    }
    const switched = activeProjectId === p.id;
    if(config?.browser_checks) delete config.browser_checks[p.id];
    workspace = data.active_workspace;
    activeProjectId = data.active_project_id;
    projects = data.projects || [];
    generalSessions = data.general_sessions || [];
    expandedWorkspaces.delete(p.id);
    if (switched) expandedWorkspaces.add(activeProjectId || '__general__');
    if (config) {
      config.projects = projects;
      config.active_project_id = activeProjectId;
    }
    $('settingsWorkspacePath').textContent = workspace || '通用对话（未绑定项目目录）';
    renderProjectList();
    if (switched) {
      resetToNewChat();
      await loadSessions();
      if (activeProjectId) loadGitDiff();
    }
    showToast(`已移除项目：${p.name}`);
  }

  // ==================== GIT DIFF REVIEW DRAWER ====================
  function statusBadgeClass(st) {
    const s = String(st || '').trim();
    if (s === '??') return 'st-u';
    if (s.includes('D')) return 'st-d';
    if (s.includes('A')) return 'st-a';
    return 'st-m';
  }

  async function loadGitDiff(showErrorToast = false) {
    if (!activeProjectId && !showErrorToast) {
      lastGitDiffData = { is_git_repo: false, files: [], diff: '' };
      $('gitChangeCount').textContent = '0';
      $('gitDrawerCount').textContent = '0';
      $('btnGitDiff').classList.remove('has-changes');
      return;
    }
    try {
      const res = await fetch('/api/git/diff');
      if (!res.ok) throw new Error('获取 Git 变更失败');
      const data = await res.json();
      lastGitDiffData = {
        is_git_repo: Boolean(data.is_git_repo),
        files: Array.isArray(data.files) ? data.files : [],
        diff: String(data.diff || ''),
      };
      const count = lastGitDiffData.is_git_repo ? lastGitDiffData.files.length : 0;
      $('gitChangeCount').textContent = String(count);
      $('gitDrawerCount').textContent = String(count);
      $('btnGitDiff').classList.toggle('has-changes', count > 0);
      if (!$('gitDrawerBackdrop').classList.contains('hidden')) {
        renderGitDrawer();
      }
    } catch (e) {
      if (showErrorToast) showToast(e.message);
    }
  }

  function renderGitDrawer() {
    const body = $('gitDrawerBody');
    const data = lastGitDiffData;
    if (!data.is_git_repo) {
      body.innerHTML = '<div class="git-empty">当前工作区不是 Git 仓库。</div>';
      return;
    }
    if (data.files.length === 0 && !data.diff.trim()) {
      body.innerHTML = '<div class="git-empty">当前工作区干净，没有未提交的变更。</div>';
      return;
    }

    let html = '';
    if (data.files.length > 0) {
      const rows = data.files
        .map((f) => {
          const st = String(f.status || 'M').trim() || 'M';
          return `<div class="git-file-row">
            <span class="git-status-badge ${statusBadgeClass(st)}">${escapeHtml(st)}</span>
            <span class="git-file-path" title="${escapeHtml(f.path)}">${escapeHtml(f.path)}</span>
          </div>`;
        })
        .join('');
      html += `<div>
        <div class="git-section-title">变更文件 (${data.files.length})</div>
        <div class="git-file-list">${rows}</div>
      </div>`;
    }

    if (data.diff.trim()) {
      html += `<div>
        <div class="git-section-title">Unified Diff</div>
        <pre class="git-diff-pre">${formatDiffHtml(data.diff)}</pre>
      </div>`;
    } else {
      html += '<div class="git-empty">仅有未跟踪的新文件，尚无已跟踪的 Unified Diff 内容。</div>';
    }
    body.innerHTML = html;
  }

  async function openGitDrawer() {
    $('gitDrawerBackdrop').classList.remove('hidden');
    renderGitDrawer();
    await loadGitDiff(true);
    renderGitDrawer();
  }

  function closeGitDrawer() {
    $('gitDrawerBackdrop').classList.add('hidden');
  }

  // ==================== UNIFIED SETTINGS MODAL ====================
  function syncGeneralFields() {
    if (!config) return;
    $('editMaxSteps').value = config.max_steps || 20;
    $('editAutoVerifyCmd').value = config.auto_verify_command || '';
    $('editRepoMap').checked = config.repo_map_enabled !== false;
  }

  const settingsTitles={
    general:'通用设置',models:'模型管理',memories:'个性化',extensions:'扩展中心',
    security:'安全与权限',advanced:'高级设置',connections:'模型连接',plugins:'插件与角色',
    mcp:'外部工具',channels:'消息渠道',remote:'远程任务与设备',runtime:'项目执行与检查',
    policy:'模型与任务策略',evals:'对照评测',project:'项目工具',engineering:'工程分析',
    library:'知识库',jobs:'定时任务',office:'办公文档',
  };
  const parentTab={connections:'models',plugins:'extensions',mcp:'extensions',channels:'extensions',
    remote:'security',policy:'advanced',runtime:'advanced',evals:'advanced'};
  let currentPanel=null, currentSection=null, settingsOpener=null;
  function closeSettings() {
    $('settingsModal').classList.add('hidden');
    $('remoteRoot')?._liziRemoteCleanup?.();
    $('jobRoot')?._liziJobsCleanup?.();
    currentPanel=currentSection=null;
    $('editApiKey').value='';
    settingsOpener?.focus?.({preventScroll:true});
    settingsOpener=null;
  }
  async function pickForTool() {
    const tab=currentPanel, section=currentSection;
    await pickLocalProjectFolder();
    if(currentPanel!==tab)return;
    if(activeProjectId) switchSettingsTab(tab,section);
    else if(!$('addProjectForm').classList.contains('hidden')){
      closeSettings();
      $('btnExpandSidebar').click();
      $('inputProjectPath').focus();
    }
  }
  function switchSettingsTab(tab,section=null) {
    const panel=$('stab-'+tab);
    if(!panel)return;
    const modal=$('settingsModal');
    const primary=parentTab[tab]||tab;
    const independent=['jobs','library','project','engineering','office'].includes(tab);
    modal.classList.toggle('tool-view',independent);
    const back=$('settingsBack');
    const fromProject=currentPanel==='project'&&['plugins','engineering','office','library'].includes(tab);
    const backTab=fromProject?'project':section==='skills'?'memories':parentTab[tab]||(tab==='project'&&currentPanel==='runtime'?'runtime':null);
    back.classList.toggle('hidden',!backTab);
    back.onclick=()=>backTab&&switchSettingsTab(backTab);
    currentPanel=tab;
    currentSection=section;
    $('settingsHeading').textContent=section==='skills'?'经验与技能':settingsTitles[tab];
    if(tab!=='jobs')$('jobRoot')?._liziJobsCleanup?.();
    if(tab!=='remote')$('remoteRoot')?._liziRemoteCleanup?.();
    document.querySelectorAll('.mnav-btn').forEach(b=>{
      const active=b.dataset.stab===primary;
      b.classList.toggle('active',active);
      if(active)b.setAttribute('aria-current','page');else b.removeAttribute('aria-current');
    });
    document.querySelectorAll('.stab-panel').forEach(p=>p.classList.toggle('hidden',p!==panel));
    panel.scrollTop=0;
    if(tab==='general'||tab==='security')studioPreferences.sync();
    if(tab==='security')window.LiziWorkbench?.guard();
    if(tab==='models'){
      studioPreferences.models();
      const needsModel = isMockProfile(activeProfile()) || !profileReady(activeProfile());
      $('manageConnections').textContent = needsModel ? '连接真实模型' : '管理模型';
      $('manageConnections').classList.toggle('btn-solid', needsModel);
      $('manageConnections').classList.toggle('btn-outline', !needsModel);
    }
    if(tab==='connections')renderProfileEditor();
    if(tab==='runtime')syncGeneralFields();
    if(tab==='mcp')renderMcpList();
    if(tab==='memories')loadMemories();
    if(tab==='jobs')window.LiziJobs.mount($('jobRoot'),showToast);
    if(tab==='channels')window.LiziChannels.mount($('channelRoot'),showToast);
    if(tab==='project')window.LiziWorkbench.mount($('projectToolsRoot'));
    if(tab==='policy')globalThis.LiziPolicy.mount($('policyRoot'));
    if(tab==='library')globalThis.LiziLibrary.mount($('libraryRoot'),{projectId:activeProjectId,section:section||'documents',onPickProject:pickForTool});
    if(tab==='plugins')globalThis.LiziExtensions.mount($('extensionsRoot'),{projectId:activeProjectId});
    if(tab==='engineering')globalThis.LiziEngineering.mount($('engineeringRoot'),{projectId:activeProjectId,onDraft:insertDraft});
    if(tab==='remote')globalThis.LiziRemote.mount($('remoteRoot'));
    if(tab==='evals')globalThis.LiziEvals.mount($('evalsRoot'));
    if(tab==='office')globalThis.LiziOffice.mount($('officeRoot'),{projectId:activeProjectId,onDraft:insertDraft,onPickProject:pickForTool,onClose:closeSettings});
  }

  function insertDraft(prompt) {
    if(conversation.isStreaming()){showToast('当前任务还在执行，请先等本轮结束。');return;}
    const input=$('promptInput');
    input.value=(input.value.trim()?input.value.trimEnd()+'\n\n':'')+prompt;
    input.dispatchEvent(new Event('input',{bubbles:true}));
    closeSettings();
    input.focus(); input.setSelectionRange(input.value.length,input.value.length);
    showToast('已填入草稿，核对后再发送。');
  }

  function openSettingsModal(tab='general',preferredProfileId=null) {
    settingsOpener=document.activeElement;
    currentPanel=null;
    editorProfiles=structuredClone(config.profiles);
    editorCapabilities=new Map();
    if (preferredProfileId && config.profiles.some((p) => p.id === preferredProfileId)) {
      editingProfileId = preferredProfileId;
    } else if (isMockProfile(activeProfile())) {
      const firstReal = config.profiles.find((p) => p.provider !== 'mock');
      editingProfileId = firstReal ? firstReal.id : config.active_profile_id;
    } else {
      editingProfileId = config.active_profile_id;
    }
    switchSettingsTab(tab);
    $('settingsModal').classList.remove('hidden');
    ($('settingsModal').querySelector('.modal') || $('btnCloseSettings')).focus({preventScroll:true});
  }

  function updateMockFields() {
    const isMock = $('editProvider').value === 'mock';
    $('mockNotice').classList.toggle('hidden', !isMock);
    $('realApiFields').classList.toggle('hidden', isMock);
  }

  let editorProfiles=[], editorCapabilities=new Map();
  function updateVisibleModelsCount(p, allCount) {
    const countEl = $('visibleModelsCount');
    if (!countEl) return;
    const curated = Array.isArray(p?.visible_models) ? p.visible_models.filter(Boolean) : [];
    countEl.textContent = curated.length > 0
      ? `已选 ${curated.length} / ${allCount}`
      : `全部展示（${allCount}）`;
  }

  function renderVisibleModelsEditor(p, query = '') {
    const field = $('visibleModelsField');
    const listEl = $('visibleModelsList');
    if (!field || !listEl) return;
    const available = p && Array.isArray(p.available_models)
      ? [...new Set(p.available_models.map((m) => String(m || '').trim()).filter(Boolean))]
      : [];
    if (!p || p.provider === 'mock' || available.length <= 1) {
      field.classList.add('hidden');
      listEl.innerHTML = '';
      return;
    }
    if (!Array.isArray(p.visible_models)) p.visible_models = [];
    const selectedSet = new Set(p.visible_models.filter((m) => available.includes(m)));
    p.visible_models = available.filter((m) => selectedSet.has(m));
    field.classList.remove('hidden');
    updateVisibleModelsCount(p, available.length);

    const q = String(query || '').trim().toLowerCase();
    const currentModel = String(p.model || '').trim();
    let ordered = q
      ? available.filter((m) => m.toLowerCase().includes(q))
      : [...available].sort((a, b) => {
          const rank = (m) => (m === currentModel ? 0 : selectedSet.has(m) ? 1 : 2);
          return rank(a) - rank(b);
        });

    listEl.replaceChildren();
    if (ordered.length === 0) {
      const empty = document.createElement('div');
      empty.className = 'vm-empty';
      empty.textContent = '没有匹配的模型';
      listEl.appendChild(empty);
      return;
    }

    for (const m of ordered) {
      const row = document.createElement('label');
      const isSelected = selectedSet.has(m);
      row.className = 'vm-row' + (isSelected ? ' is-selected' : '');
      const box = document.createElement('input');
      box.type = 'checkbox';
      box.value = m;
      box.checked = isSelected;
      box.addEventListener('change', () => {
        if (box.checked) {
          if (!p.visible_models.includes(m)) p.visible_models.push(m);
        } else {
          p.visible_models = p.visible_models.filter((x) => x !== m);
        }
        row.classList.toggle('is-selected', box.checked);
        updateVisibleModelsCount(p, available.length);
      });
      const name = document.createElement('span');
      name.className = 'vm-name';
      name.textContent = m;
      row.appendChild(box);
      row.appendChild(name);
      if (m === currentModel) {
        const tag = document.createElement('span');
        tag.className = 'vm-current-tag';
        tag.textContent = '当前';
        row.appendChild(tag);
      }
      listEl.appendChild(row);
    }
  }

  function renderProfileEditor() {
    const list = $('profileList');
    list.innerHTML = '';
    const presetOrder = Object.keys(MODEL_ONBOARDING);
    const groupNames = ['国内直连', '海外主力', '自定义 / 本地', '离线体验'];
    const rank = (profile) => {
      const index = presetOrder.indexOf(profile.id);
      return index < 0 ? presetOrder.length : index;
    };
    const ordered = [...editorProfiles].sort((a,b)=>profileGroup(a)-profileGroup(b)||rank(a)-rank(b));
    let lastGroup = -1;
    for (const p of ordered) {
      const group = profileGroup(p);
      if (group !== lastGroup) {
        const heading = document.createElement('div');
        heading.className = 'provider-group-heading';
        heading.textContent = groupNames[group];
        list.appendChild(heading);
        lastGroup = group;
      }
      const btn = document.createElement('button');
      btn.className = 'provider-item' + (p.id === editingProfileId ? ' active' : '');
      const ok = profileReady(p);
      const isMock = p.provider === 'mock';
      const isCurrent = p.id === config.active_profile_id;
      const statusText = isMock ? '离线体验' : (ok ? (p.model || '已就绪') : '未配置');
      btn.innerHTML = `
        <div class="pi-row">
          <span class="pi-dot ${ok && !isMock ? 'ready' : ''}"></span>
          <span class="pi-name">${escapeHtml(isMock ? '离线体验（免密钥）' : p.label)}</span>
          ${isCurrent ? '<span class="pi-current">使用中</span>' : ''}
        </div>
        <div class="pi-status ${ok && !isMock ? 'ready' : ''}">${escapeHtml(statusText)}</div>
      `;
      btn.addEventListener('click', () => {
        editingProfileId = p.id;
        renderProfileEditor();
      });
      list.appendChild(btn);
    }

    const p=editorProfiles.find(x=>x.id===editingProfileId)||editorProfiles[0];
    if (!p) return;
    $('connectionDetails').open=p.id.startsWith('custom_') || !Object.hasOwn(MODEL_ONBOARDING,p.id)&&p.provider!=='mock';
    $('editLabel').value=p.label;
    $('editProvider').value = p.provider;
    $('editApiBase').value = p.api_base;
    $('editApiKey').value = p.api_key;
    $('editApiKey').type = 'password';
    $('btnToggleKey').textContent = '显示';
    $('editModel').value = p.model;
    $('editMaxSteps').value = config.max_steps || 20;
    $('testResultBox').classList.add('hidden');
    $('fetchedModelPicker').classList.add('hidden');
    $('availModelsHint').textContent =
      p.available_models && p.available_models.length > 0
        ? `已同步 ${p.available_models.length} 个模型：${p.available_models.slice(0, 5).join(', ')}${p.available_models.length > 5 ? ' …' : ''}`
        : '填入密钥后可直接保存。未指定模型时，栗子会从服务商返回的列表中选择。';
    if ($('visibleModelSearch')) $('visibleModelSearch').value = '';
    renderVisibleModelsEditor(p, '');
    $('btnDeleteProfile').classList.toggle('hidden', p.id === 'mock');
    updateMockFields();
  }

  function readEditorIntoProfile() {
    const p=editorProfiles.find(x=>x.id===editingProfileId);
    if (!p) return null;
    if(p.api_base!==$('editApiBase').value.trim() || p.provider!==$('editProvider').value ||
       p.api_key!==$('editApiKey').value.trim()){
      p.available_models=[];
      p.visible_models=[];
      editorCapabilities.delete(p.id);
    }
    p.label=$('editLabel').value.trim()||p.id;
    p.provider = $('editProvider').value;
    p.api_base = $('editApiBase').value.trim();
    p.api_key = $('editApiKey').value.trim();
    p.model = $('editModel').value.trim();
    if (!p.available_models) p.available_models = [];
    if (!Array.isArray(p.visible_models)) p.visible_models = [];
    if (p.model && !p.available_models.includes(p.model)) {
      p.available_models.unshift(p.model);
    }
    return p;
  }

  // ==================== MCP SERVERS TAB ====================
  function parseCommandArgs(raw) {
    const out = [];
    const re = /"([^"]*)"|'([^']*)'|(\S+)/g;
    let m;
    while ((m = re.exec(raw || '')) !== null) {
      out.push(m[1] ?? m[2] ?? m[3]);
    }
    return out;
  }

  function renderMcpList() {
    const list = $('mcpServerList');
    if (!list || !config) return;
    const servers = config.mcp_servers || [];
    list.innerHTML = '';

    if (servers.length === 0) {
      list.innerHTML = '<div class="mcp-empty">尚未配置 MCP 服务器。在下方添加 stdio 服务即可扩展工具能力。</div>';
      return;
    }

    servers.forEach((srv, idx) => {
      const item = document.createElement('div');
      item.className = 'mcp-item' + (srv.enabled === false ? ' disabled' : '');
      const cmdLine = [srv.command, ...(srv.args || [])].join(' ');
      item.innerHTML = `
        <div class="mcp-info">
          <div class="mcp-name">${escapeHtml(srv.name)}</div>
          <div class="mcp-cmd" title="${escapeHtml(cmdLine)}">${escapeHtml(cmdLine)}</div>
        </div>
        <div class="mcp-controls">
          <label class="toggle-switch" title="${srv.enabled === false ? '启用' : '停用'}">
            <input type="checkbox" ${srv.enabled !== false ? 'checked' : ''} />
            <span class="toggle-slider"></span>
          </label>
          <button type="button" class="op-btn danger" title="删除">${ICONS.trash}</button>
        </div>
      `;

      item.querySelector('input[type="checkbox"]').addEventListener('change', (e) => {
        srv.enabled = e.target.checked;
        item.classList.toggle('disabled', !srv.enabled);
      });

      item.querySelector('.op-btn.danger').addEventListener('click', () => {
        config.mcp_servers.splice(idx, 1);
        renderMcpList();
      });

      list.appendChild(item);
    });
  }

  function addMcpServerDraft() {
    const name = $('mcpName').value.trim();
    const command = $('mcpCommand').value.trim();
    const args = parseCommandArgs($('mcpArgs').value.trim());

    if (!name || !command) {
      showToast('请填写 MCP 服务器名称和启动命令');
      return;
    }
    if (!config.mcp_servers) config.mcp_servers = [];
    const existing = config.mcp_servers.find((s) => s.name === name);
    if (existing) {
      existing.command = command;
      existing.args = args;
      existing.enabled = true;
    } else {
      config.mcp_servers.push({
        name,
        command,
        args,
        env: {},
        enabled: true,
      });
    }
    $('mcpName').value = '';
    $('mcpCommand').value = '';
    $('mcpArgs').value = '';
    renderMcpList();
    showToast(`已添加 ${name}，点击「保存 MCP 配置」生效`);
  }

  // ==================== LONG-TERM MEMORIES TAB ====================
  async function loadMemories() {
    const listEl = $('memoryList');
    if (!listEl) return;
    try {
      const res = await fetch('/api/memories');
      const data = await res.json();
      if (!res.ok) throw new Error(data.error || '加载记忆失败');
      window.LiziKnowledge.updateScope(data.project_available);
      window.LiziKnowledge.render(listEl, data.memories || [], loadMemories, showToast);
      window.LiziKnowledge.mount($('knowledgeDerive'), loadMemories, showToast);
    } catch (e) {
      listEl.innerHTML = `<div class="mcp-empty">${escapeHtml(e.message)}</div>`;
    }
  }

  function renderMemoryList(memories) {
    const listEl = $('memoryList');
    listEl.innerHTML = '';
    if (!memories || memories.length === 0) {
      listEl.innerHTML = '<div class="mcp-empty">还没有长期记忆。在上方添加项目约定或偏好，Lizi 将在所有对话中自动记住。</div>';
      return;
    }

    for (const m of memories.slice().reverse()) {
      const item = document.createElement('div');
      item.className = 'mem-item';
      const isGlobal = m.scope === 'global';
      const tagsHtml = (m.tags || [])
        .map((t) => `<span class="mem-tag">#${escapeHtml(t)}</span>`)
        .join('');
      item.innerHTML = `
        <div class="mem-main">
          <div class="mem-badges">
            <span class="mem-badge ${isGlobal ? 'scope-global' : 'scope-project'}">${isGlobal ? '全局' : '项目'}</span>
            <span class="mem-badge">${escapeHtml(m.category || 'fact')}</span>
            ${tagsHtml}
          </div>
          <div class="mem-content">${escapeHtml(m.content)}</div>
        </div>
        <button type="button" class="op-btn danger" title="删除记忆">${ICONS.trash}</button>
      `;
      item.querySelector('.op-btn.danger').addEventListener('click', async () => {
        const res = await fetch(`/api/memories/${encodeURIComponent(m.id)}`, { method: 'DELETE' });
        if (!res.ok) {
          const err = await res.json().catch(() => ({ error: '删除失败' }));
          showToast(err.error || '删除失败');
          return;
        }
        showToast('已删除记忆');
        loadMemories();
      });
      listEl.appendChild(item);
    }
  }

  async function submitNewMemory() {
    const scope = $('memScope').value || 'project';
    const category = $('memCategory').value || 'preference';
    const content = $('memContent').value.trim();
    const tags = $('memTags').value
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    if (!content) {
      showToast('请输入记忆内容');
      $('memContent').focus();
      return;
    }
    const res = await fetch('/api/memories', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ scope, category, content, tags,expected_project_id:activeProjectId||'' }),
    });
    const data = await res.json();
    if (!res.ok) {
      showToast(data.error || '保存记忆失败');
      return;
    }
    $('memContent').value = '';
    $('memTags').value = '';
    showToast('已添加长期记忆');
    loadMemories();
  }

  // ==================== WIRING ====================
  function openRevision(file, instruction = '', onPreviewConfirmed) {
    const profile = activeProfile();
    const useModel = profileReady(profile) && !isMockProfile(profile);
    return globalThis.LiziRevision.open({
      file, instruction, onPreviewConfirmed,
      projectId: activeProjectId || '', getProjectId: () => activeProjectId || '',
      modelLabel: useModel ? [profile.label, profile.model].filter(Boolean).join(' · ') : '',
      profileId: profile?.id, getProfileId: () => activeProfile()?.id,
      binding: modelBinding || '', getBinding: () => modelBinding || '',
    });
  }

  function bindEvents() {
    $('btnOpenRevision')?.addEventListener('click', () => openRevision());
    $('btnCollapseSidebar').addEventListener('click', () => {
      $('sidebar').classList.add('collapsed');
      $('btnExpandSidebar').classList.remove('hidden');
    });
    $('btnExpandSidebar').addEventListener('click', () => {
      $('sidebar').classList.remove('collapsed');
      $('btnExpandSidebar').classList.add('hidden');
    });

    $('btnNewChat').addEventListener('click', () => {
      session.showArchived = false;
      $('btnShowArchived').classList.remove('active');
      resetToNewChat();
      loadSessions();
      $('promptInput')?.focus();
    });

    $('btnGeneralMode').addEventListener('click', () => {
      exitProjectMode();
    });
    const toggleGeneralExpand = (e) => {
      e?.stopPropagation?.();
      if (expandedWorkspaces.has('__general__')) expandedWorkspaces.delete('__general__');
      else expandedWorkspaces.add('__general__');
      renderProjectList();
    };
    $('generalWsChevron')?.addEventListener('click', toggleGeneralExpand);
    $('generalWsChevron')?.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        toggleGeneralExpand(e);
      }
    });

    $('btnExitProject')?.addEventListener('click', (e) => {
      e.stopPropagation();
      exitProjectMode();
    });

    $('btnShowArchived').addEventListener('click', () => {
      session.showArchived = !session.showArchived;
      $('btnShowArchived').classList.toggle('active', session.showArchived);
      loadSessions();
    });

    // Global Conversation Search
    $('inputSessionSearch').addEventListener('input', (e) => {
      session.searchQuery = e.target.value || '';
      $('btnClearSessionSearch').classList.toggle('hidden', session.searchQuery.length === 0);
      renderSessionList();
      renderProjectList();
    });
    $('btnClearSessionSearch').addEventListener('click', () => {
      session.searchQuery = '';
      $('inputSessionSearch').value = '';
      $('btnClearSessionSearch').classList.add('hidden');
      renderSessionList();
      renderProjectList();
      $('inputSessionSearch').focus();
    });
    $('inputSessionSearch').addEventListener('keydown', (e) => {
      if (e.key === 'Escape') {
        if (session.searchQuery) {
          e.stopPropagation();
          session.searchQuery = '';
          $('inputSessionSearch').value = '';
          $('btnClearSessionSearch').classList.add('hidden');
          renderSessionList();
          renderProjectList();
        }
        $('inputSessionSearch').blur();
      }
    });

    // Global keyboard polish: Ctrl/Cmd+K focuses search, Esc dismisses popovers/forms
    document.addEventListener('keydown', (e) => {
      if ((e.ctrlKey || e.metaKey) && String(e.key || '').toLowerCase() === 'k') {
        if (!$('settingsModal').classList.contains('hidden')) return;
        e.preventDefault();
        if ($('sidebar').classList.contains('collapsed')) {
          $('sidebar').classList.remove('collapsed');
          $('btnExpandSidebar').classList.add('hidden');
        }
        const search = $('inputSessionSearch');
        search.focus();
        search.select?.();
        return;
      }
      if (e.key === 'Escape') {
        $('modelPopover')?.classList?.add('hidden');
        $('modePopover')?.classList?.add('hidden');
        $('cpPopover')?.classList?.add('hidden');
        if (!$('addProjectForm')?.classList?.contains('hidden')) {
          $('addProjectForm').classList.add('hidden');
        }
      }
    });

    // Floating scroll-to-bottom button
    const syncScrollBottomBtn = () => {
      const tl = $('timeline');
      const btn = $('btnScrollBottom');
      if (!tl || !btn) return;
      const isEmpty = $('mainPane')?.classList?.contains('is-empty');
      const gap = tl.scrollHeight - tl.scrollTop - tl.clientHeight;
      btn.classList.toggle('hidden', Boolean(isEmpty) || gap < 180);
    };
    $('timeline')?.addEventListener('scroll', syncScrollBottomBtn, { passive: true });
    $('btnScrollBottom')?.addEventListener('click', () => {
      const tl = $('timeline');
      tl?.scrollTo?.({ top: tl.scrollHeight, behavior: 'smooth' });
    });

    // Git Diff Drawer
    $('btnGitDiff').addEventListener('click', openGitDrawer);
    $('btnCloseGitDrawer').addEventListener('click', closeGitDrawer);
    $('btnRefreshGitDiff').addEventListener('click', async () => {
      await loadGitDiff(true);
      renderGitDrawer();
      showToast('已刷新 Git 变更');
    });
    $('gitDrawerBackdrop').addEventListener('click', (e) => {
      if (e.target === $('gitDrawerBackdrop')) closeGitDrawer();
    });
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && !$('gitDrawerBackdrop').classList.contains('hidden')) {
        closeGitDrawer();
      }
    });

    // Multi-Project sidebar controls (native OS folder picker first, manual input fallback)
    $('btnAddProject').addEventListener('click', () => {
      pickLocalProjectFolder();
    });
    $('btnCancelAddProject').addEventListener('click', () => {
      $('addProjectForm').classList.add('hidden');
    });
    $('btnConfirmAddProject').addEventListener('click', submitAddProject);
    $('inputProjectPath').addEventListener('keydown', (e) => {
      if (e.key === 'Enter') { e.preventDefault(); submitAddProject(); }
      if (e.key === 'Escape') { $('addProjectForm').classList.add('hidden'); }
    });
    $('inputProjectName').addEventListener('keydown', (e) => {
      if (e.key === 'Enter') { e.preventDefault(); submitAddProject(); }
      if (e.key === 'Escape') { $('addProjectForm').classList.add('hidden'); }
    });

    $('btnToggleTheme').addEventListener('click', async () => {
      config.theme = config.theme === 'dark' ? 'light' : 'dark';
      applyTheme(config.theme);
      await saveConfigToServer();
    });

    document.querySelectorAll('[data-set-theme]').forEach((b) => {
      b.addEventListener('click', async () => {
        config.theme = b.dataset.setTheme;
        applyTheme(config.theme);
        await saveConfigToServer();
      });
    });

    studioPreferences.bind();
    $('btnOpenSettings').addEventListener('click',()=>openSettingsModal());
    for(const tab of ['library','office','jobs','extensions']){
      $('btnOpen'+tab[0].toUpperCase()+tab.slice(1)).addEventListener('click',()=>openSettingsModal(tab));
    }
    $('openSkills').addEventListener('click',()=>switchSettingsTab('library','skills'));
    $('btnProjectTools')?.addEventListener('click',()=>openSettingsModal('project'));
    $('openBrowserChecks')?.addEventListener('click',()=>switchSettingsTab('project'));
    $('btnCloseSettings').addEventListener('click', closeSettings);
    $('settingsModal').addEventListener('click', (e) => {
      if (e.target === $('settingsModal')) closeSettings();
    });
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && !$('settingsModal').classList.contains('hidden')) {
        closeSettings();
      }
    });
    $('btnPopOpenSettings').addEventListener('click', () => {
      $('modelPopover').classList.add('hidden');
      openSettingsModal('connections');
    });

    document.querySelectorAll('#settingsModal [data-stab]').forEach(b=>{
      b.addEventListener('click',()=>switchSettingsTab(b.dataset.stab));
    });

    // 3-Way Execution Mode Popover
    $('btnModeToggle').addEventListener('click', (e) => {
      e.stopPropagation();
      $('modePopover').classList.toggle('hidden');
      $('modelPopover').classList.add('hidden');
      $('cpPopover').classList.add('hidden');
    });

    document.querySelectorAll('#modePopover .pop-mode-item').forEach((btn) => {
      btn.addEventListener('click', async () => {
        const nextMode = btn.dataset.mode;
        if (nextMode === 'auto' && config.execution_mode !== 'auto') {
          const ok = await confirmDialog({
            title: '开启自动执行',
            message: '开启后，栗子将直接执行文件修改、子任务合并、命令、办公文档与浏览器操作，不再逐次弹窗确认。确认开启自动执行？',
            confirmText: '确认开启',
            cancelText: '取消',
            danger: false,
          });
          if (!ok) return;
        }
        try{await saveConfigToServer({...config,execution_mode:nextMode});}catch(e){return showToast(e.message);}
        $('modePopover').classList.add('hidden');
        showToast(`已切换：${MODE_META[nextMode]?.full || nextMode}`);
      });
    });

    // Composer Model & Thinking Popover
    $('btnModelPicker').addEventListener('click', (e) => {
      e.stopPropagation();
      renderModelPopover();
      $('modelPopover').classList.toggle('hidden');
      $('modePopover').classList.add('hidden');
      $('cpPopover').classList.add('hidden');
    });

    $('btnCheckpointsMenu').addEventListener('click', (e) => {
      e.stopPropagation();
      $('cpPopover').classList.toggle('hidden');
      $('modelPopover').classList.add('hidden');
      $('modePopover').classList.add('hidden');
    });

    document.addEventListener('click', (e) => {
      if (!e.target.closest('.model-anchor')) $('modelPopover').classList.add('hidden');
      if (!e.target.closest('.mode-anchor')) $('modePopover').classList.add('hidden');
      if (!e.target.closest('#cpPopover') && !e.target.closest('#btnCheckpointsMenu')) {
        $('cpPopover').classList.add('hidden');
      }
    });

    const effortSlider = $('popEffortSlider');
    if (effortSlider) {
      effortSlider.addEventListener('input', (e) => {
        const spec = resolveModelEffortSpec(activeProfile());
        if (spec.levels.length === 0) return;
        const idx = Math.min(spec.levels.length - 1, Math.max(0, Number(e.target.value) || 0));
        syncEffortControl(spec.levels[idx]);
      });
      effortSlider.addEventListener('change', async (e) => {
        const spec = resolveModelEffortSpec(activeProfile());
        if (spec.levels.length === 0) return;
        const idx = Math.min(spec.levels.length - 1, Math.max(0, Number(e.target.value) || 0));
        const nextEffort = spec.levels[idx];
        try{await saveConfigToServer({...config,reasoning_effort:nextEffort,model_preference:'manual'});}
        catch(e){syncComposerHeader();return showToast(e.message);}
        showToast(`思考强度：${EFFORT_DISPLAY[nextEffort] || nextEffort}`);
      });
    }

    const handleDetailChange = async (nextDetail) => {
      try {
        await saveConfigToServer({ ...config, output_detail: nextDetail });
        const running = isStreaming();
        if (!running) renderTimeline();
        showToast(running
          ? '已保存详细度，本轮结束后刷新显示'
          : `输出详细度：${DETAIL_LABELS[nextDetail] || nextDetail}`);
      } catch {
        showToast('详细度保存失败，请重试。');
      }
    };

    document.querySelectorAll('#popDetailRow button').forEach((b) => {
      b.addEventListener('click', () => handleDetailChange(b.dataset.detail));
    });

    document.querySelectorAll('[data-set-detail]').forEach((b) => {
      b.addEventListener('click', () => handleDetailChange(b.dataset.setDetail));
    });

    $('btnAttachFile').addEventListener('click', () => $('fileInput').click());
    $('fileInput').addEventListener('change', async (e) => {
      await handleFilesSelected(e.target.files);
      e.target.value = '';
    });

    // Support pasting screenshots / images directly into composer
    $('promptInput').addEventListener('paste', async (e) => {
      const items = Array.from(e.clipboardData?.items || []);
      const imgFiles = items
        .filter((it) => it.kind === 'file' && it.type.startsWith('image/'))
        .map((it) => it.getAsFile())
        .filter(Boolean);
      if (imgFiles.length > 0) {
        e.preventDefault();
        await handleFilesSelected(imgFiles);
      }
    });

    const dz = $('composerDropZone');
    dz.addEventListener('dragover', (e) => {
      e.preventDefault();
      if (!$('revisionDialog')?.open) dz.classList.add('drag-over');
    });
    dz.addEventListener('dragleave', () => dz.classList.remove('drag-over'));
    dz.addEventListener('drop', async (e) => {
      e.preventDefault();
      dz.classList.remove('drag-over');
      if (!$('revisionDialog')?.open && e.dataTransfer?.files?.length) await handleFilesSelected(e.dataTransfer.files);
    });

    const syncSendDraftState = () => {
      const hasDraft = Boolean($('promptInput')?.value?.trim());
      $('btnSend')?.classList?.toggle('has-draft', hasDraft);
    };
    $('promptInput').addEventListener('input', () => {
      autoResize();
      syncSendDraftState();
    });
    syncSendDraftState();
    $('promptInput').addEventListener('keydown', (e) => {
      if (e.key === 'Enter' && !e.shiftKey) {
        e.preventDefault();
        handlePrimarySubmit();
      }
    });

    $('btnSend').addEventListener('click', handlePrimarySubmit);
    $('btnQueue').addEventListener('click', () => queueMessage());
    $('btnSteer').addEventListener('click', () => steerActiveRun());
    $('btnAbort').addEventListener('click', abortActiveRun);

    // Settings Model Editor
    $('editProvider').addEventListener('change', updateMockFields);
    $('btnToggleKey').addEventListener('click', () => {
      const inp = $('editApiKey');
      const hidden = inp.type === 'password';
      inp.type = hidden ? 'text' : 'password';
      $('btnToggleKey').textContent = hidden ? '隐藏' : '显示';
    });

    $('btnAddCustomProfile').addEventListener('click', () => {
      const id = 'custom_' + Date.now().toString(36);
      editorProfiles.push({
        id,
        label: '自定义接口',
        provider: 'openai',
        api_base: '',
        api_key: '',
        model: '',
        available_models: [],
        visible_models: [],
      });
      editingProfileId = id;
      renderProfileEditor();
    });

    $('visibleModelSearch')?.addEventListener('input', (e) => {
      const p = editorProfiles.find((x) => x.id === editingProfileId);
      if (p) renderVisibleModelsEditor(p, e.target.value || '');
    });
    $('btnVisibleOnlyCurrent')?.addEventListener('click', () => {
      const p = editorProfiles.find((x) => x.id === editingProfileId);
      if (!p) return;
      const cur = $('editModel').value.trim() || p.model;
      p.model = cur;
      p.visible_models = cur ? [cur] : [];
      renderVisibleModelsEditor(p, $('visibleModelSearch')?.value || '');
    });
    $('btnVisibleShowAll')?.addEventListener('click', () => {
      const p = editorProfiles.find((x) => x.id === editingProfileId);
      if (!p) return;
      p.visible_models = [];
      renderVisibleModelsEditor(p, $('visibleModelSearch')?.value || '');
    });

    $('btnDeleteProfile').addEventListener('click', async () => {
      const deleted=editingProfileId;
      const ok = await confirmDialog({
        title: '移除模型连接',
        message: '移除此连接和它的模型配置？',
        confirmText: '移除',
        cancelText: '取消',
        danger: true,
      });
      if (!ok) return;
      if(config.profiles.some(p=>p.id===deleted)){
        const profiles=config.profiles.filter(p=>p.id!==deleted);
        const model_policies={...config.model_policies};
        delete model_policies[deleted];
        try {await saveConfigToServer({...config,profiles,model_policies,
          active_profile_id:config.active_profile_id===deleted?'mock':config.active_profile_id});}
        catch(e){return showToast(e.message);}
      }
      editorProfiles=editorProfiles.filter(p=>p.id!==deleted);
      editingProfileId=config.active_profile_id;
      renderProfileEditor();
      showToast('已移除连接');
    });

    async function discoverModels(p){
      const data=await onboardingRequest('/api/config/models',{
        profile_id:p.id,provider:p.provider,api_base:p.api_base,api_key:p.api_key,
      },'无法获取模型列表，请检查连接或直接填写模型名称。');
      const list=[...new Set((data.models||[]).filter(m=>typeof m==='string'&&m.trim()))];
      const chosen=selectOnboardingModel(list,MODEL_ONBOARDING[p.id]?.preferred||[],p.model);
      if(!chosen)throw Error('未找到可对话的模型，请手动填写模型名称。');
      p.available_models=list;
      if (Array.isArray(p.visible_models) && p.visible_models.length > 0) {
        p.visible_models = p.visible_models.filter((m) => list.includes(m));
      }
      if(data.capabilities)editorCapabilities.set(p.id,data.capabilities);
      p.model=chosen;
      return list;
    }

    $('btnFetchModels').addEventListener('click', async () => {
      const p = readEditorIntoProfile();
      if (!p) return;
      const btn = $('btnFetchModels');
      btn.textContent = '同步中…';
      try {
        btn.disabled=true;
        const list=await discoverModels(p);
        if(editingProfileId!==p.id||currentPanel!=='connections')return;
        $('editModel').value = p.model;
        const picker = $('fetchedModelPicker');
        picker.innerHTML = '';
        for (const m of list) {
          const opt = document.createElement('option');
          opt.value = m;
          opt.textContent = m;
          if (m === p.model) opt.selected = true;
          picker.appendChild(opt);
        }
        picker.classList.remove('hidden');
        picker.onchange = () => { $('editModel').value = picker.value; };
        $('availModelsHint').textContent = `已同步 ${list.length} 个最新模型，可在下方勾选常用展示模型。`;
        renderVisibleModelsEditor(p, $('visibleModelSearch')?.value || '');
        showToast(`已同步 ${list.length} 个最新模型`);
      } catch (e) {
        showToast(e.message);
      } finally {
        btn.disabled=false;
        btn.textContent='自动获取模型列表';
      }
    });

    $('btnTestConn').addEventListener('click', async () => {
      const p = readEditorIntoProfile();
      if (!p) return;
      const box = $('testResultBox');
      box.className = 'test-box';
      box.textContent = '正在测试连接…';
      box.classList.remove('hidden');
      try {
        const res = await fetch('/api/config/test', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ profile: p }),
        });
        const data = await res.json();
        if (!res.ok) throw new Error(data.error || '连接失败');
        box.className = 'test-box ok';
        box.textContent = `连接成功（${data.model} · ${data.latency_ms}ms）`;
      } catch (e) {
        box.className = 'test-box err';
        box.textContent = `连接失败：${e.message}`;
      }
    });

    $('btnSaveConfig').addEventListener('click',async()=>{
      const p=readEditorIntoProfile();
      if(!p)return;
      const btn=$('btnSaveConfig'), view=$('stab-connections');
      try {
        btn.disabled=true;
        view.inert=true;
        if(p.provider!=='mock'&&!p.model){
          btn.textContent='正在选择…';
          await discoverModels(p);
          if(currentPanel!=='connections'||!editorProfiles.includes(p)||editingProfileId!==p.id)return;
          $('editModel').value=p.model;
        }
        const profiles=config.profiles.some(item=>item.id===p.id)
          ?config.profiles.map(item=>item.id===p.id?p:item):[...config.profiles,p];
        const next={...config,profiles,active_profile_id:p.id};
        const discovered=editorCapabilities.get(p.id);
        if(discovered)next.model_policies={...config.model_policies,[p.id]:{...config.model_policies?.[p.id],discovered}};
        await saveConfigToServer(next);
        rememberOnboardingDismissal(isMockProfile(p));
        syncWelcomeOnboarding();
        closeSettings();
        showToast('已启用 '+p.label+' · '+p.model);
      }catch(e){
        $('testResultBox').className='test-box err';
        $('testResultBox').textContent=e.message;
      }finally{
        btn.disabled=false;view.inert=false;btn.textContent='保存并使用';
      }
    });

    // MCP Servers Tab Actions
    $('btnAddMcp').addEventListener('click', addMcpServerDraft);
    $('btnSaveMcp').addEventListener('click', async () => {
      try {
        if ($('mcpName').value.trim() && $('mcpCommand').value.trim()) {
          addMcpServerDraft();
        }
        await saveConfigToServer();
        showToast('MCP 服务器配置已保存');
      } catch (e) {
        showToast(e.message);
      }
    });

    // Long-Term Memories Tab Actions
    $('btnAddMemory').addEventListener('click', submitNewMemory);
    $('memContent').addEventListener('keydown', (e) => {
      if (e.key === 'Enter') { e.preventDefault(); submitNewMemory(); }
    });

    // General Settings
    $('btnSaveGeneral').addEventListener('click', async () => {
      try {
        await saveConfigToServer({
          ...config,
          max_steps: Math.max(1, Number($('editMaxSteps').value) || 20),
          auto_verify_command: $('editAutoVerifyCmd').value.trim(),
          repo_map_enabled: $('editRepoMap').checked,
        });
        showToast('设置已保存');
      } catch {
        showToast('设置保存失败，请重试。');
      }
    });
  }

  const { escapeHtml, renderMarkdown, wireCopyButtons, formatDiffHtml } = rendering;
  const { formatUsage } = usageFormatting;
  const timeline = createTimeline({
    $, session, ICONS, showToast, escapeHtml, renderMarkdown, wireCopyButtons, formatDiffHtml, formatUsage,
    getActiveProject: () => projects.find((p) => p.id === activeProjectId),
    getOutputDetail: currentOutputDetail,
    onRenderWelcome: syncWelcomeOnboarding, cleanPathDisplay,
    onSubmit: () => conversation.handlePrimarySubmit(),
    onFork: () => sessions.forkCurrentSession(),
  });
  const { renderTimeline } = timeline;
  const sessions = createSessions({
    $, session, ICONS, escapeHtml, showToast, renderTimeline, loadGitDiff,
    isStreaming:()=>conversation.isStreaming(),
    attachRunningSession:(sid)=>conversation.attachRunningSession(sid),
    onViewChanged:()=>conversation.syncStreamingUI(),
    getRunningSessionIds:()=>conversation.runningSessionIds(),
    onScopeChange:()=>conversation.clearDraft(),
    getScopeKey:()=>activeProjectId||'',
    onSnapshot:(sid,data)=>conversation.acceptSessionSnapshot(sid,data),
    onSessionSelected:sid=>conversation.rememberSession(sid),
    onRunningSessions:(ids,projectId,list)=>conversation.watchRunningSessions(ids,projectId,list),
    onSessionsChange: (list, archived) => {
      if (archived) return;
      const compact = list.map((s) => ({
        session_id: s.session_id,
        title: s.title,
        pinned: s.pinned,
        updated_at: s.updated_at,
      }));
      if (!activeProjectId) {
        generalSessions = compact;
        const gc = $('generalWsCount');
        if (gc) {
          gc.textContent = String(compact.length);
          gc.classList.toggle('hidden', compact.length === 0);
        }
      } else {
        const active = projects.find((p) => p.id === activeProjectId);
        if (active) {
          active.sessions = compact;
          const rowCount = document.querySelector(`.ws-group[data-ws="${activeProjectId}"] .ws-count`);
          if (rowCount) {
            rowCount.textContent = String(compact.length);
            rowCount.classList.toggle('hidden', compact.length === 0);
          }
        }
      }
    },
    confirmDialog,
  });
  const { loadSessions, renderSessionList, resetToNewChat, syncCheckpointsHeader } = sessions;
  globalThis.LiziRecovery = {open:sessions.openRecovery};
  const conversation = createConversation({
    $, session, ICONS, timeline, showToast, escapeHtml, renderMarkdown, wireCopyButtons,
    activeProfile, profileReady, openSettingsModal, loadSessions, loadGitDiff, syncCheckpointsHeader,
    openRevision,
    getModelDestinationKey:studioPreferences.destination,
    getScopeKey:()=>activeProjectId||'',
    onRunsChange: (ids) => {
      sessions.syncRunningDots(ids);
      document.querySelectorAll('.ws-child-row[data-sid]').forEach((el) => {
        el.classList.toggle('is-running', ids.has(el.dataset.sid));
      });
    },
    onSessionStarted: (sid,title,projectId) => {
      if((activeProjectId||'')===(projectId||'')) sessions.upsertRunningSession(sid,title);
    },
    runSettings: () => ({
      project_id:activeProjectId||'',
      use_routing:studioPreferences.usesRouting(),
      profile_id:config.active_profile_id,
      model_preference:studioPreferences.current(),
      model_binding:modelBinding,
      reasoning_effort:studioPreferences.current()==='manual' ? config.reasoning_effort||'off' : undefined,
      execution_mode: Object.hasOwn(MODE_META, config.execution_mode) ? config.execution_mode : 'ask',
      output_detail: currentOutputDetail(),
    }),
  });
  const {
    autoResize, handleFilesSelected, handlePrimarySubmit, queueMessage, steerActiveRun, abortActiveRun, isStreaming,
  } = conversation;
  // Boot
  (async () => {
    try {
      onboardingDismissed = localStorage.getItem(ONBOARDING_DISMISS_KEY) === '1';
    } catch {
      // Local storage is optional; the welcome flow remains usable without it.
    }
    bindEvents();
    const compact = window.matchMedia('(max-width: 560px)');
    const minimizeSidebar = () => {
      if (compact.matches) $('btnCollapseSidebar').click();
    };
    minimizeSidebar();
    compact.addEventListener('change', minimizeSidebar);
    await loadConfig();
    await loadProjects();
    const recent=await loadSessions();
    if (activeProjectId) loadGitDiff();
    renderTimeline();
    syncCheckpointsHeader();
    if(typeof location!=='undefined'&&location.search?.includes('liziDraft=')){
      await globalThis.LiziEngineering?.takeDraft({projectId:activeProjectId,onDraft:insertDraft,onError:showToast});
    } else if(!session.id && !$('promptInput').value && !isStreaming()) {
      const active = conversation.recentSessionId();
      if(active) await sessions.openSession(active,recent?.session_id===active?recent.title:'对话');
      else if(config.reopen_recent && recent) await sessions.openSession(recent.session_id,recent.title);
    }
  })();
