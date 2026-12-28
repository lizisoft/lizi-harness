// Studio preference controls. Model selection is enforced at the server.
const studioPreferences = (() => {
  const methods = {
    auto: ['自动', '按任务难度调整思考强度。日常问题尽快回答，复杂任务多做推敲。'],
    fast: ['快速', '优先使用较低的思考强度，适合短问答和简单改写。'],
    deep: ['深入', '尽量使用较高的思考强度，可能耗时更长、费用更高。'],
    manual: ['手动', '固定当前模型和你选定的思考强度。']
  };
  const modes = {
    plan: '可以查看和分析。需要改文件或执行操作时先停下。',
    ask: '执行需要许可的操作前，请你逐项确认。',
    auto: '自动执行所有操作（含文件修改、子任务合并、命令、办公文档与浏览器），不再逐次弹窗打断。'
  };
  const current = () => Object.hasOwn(methods,config.model_preference) ? config.model_preference : 'auto';
  function usesRouting() {
    const policy = config.model_policies?.[config.active_profile_id];
    return current() !== 'manual' && Boolean(policy?.routing?.enabled || policy?.auto_models?.length);
  }
  function destination() {
    const p=activeProfile(), policy=config.model_policies?.[p?.id];
    return JSON.stringify([p?.id,p?.provider,p?.api_base,p?.model,policy?.routing,policy?.auto_models,current()]);
  }
  function segment(host, value, choose) {
    const buttons=Object.entries(methods).map(([key,[name,note]])=>{
      const btn=document.createElement('button');
      btn.type='button';
      btn.textContent=name;
      btn.title=note;
      btn.dataset.preference=key;
      btn.setAttribute('aria-pressed',String(key===value));
      btn.onclick=()=>choose(key);
      return btn;
    });
    host.replaceChildren(...buttons);
  }
  function composer() {
    const pref=current();
    $('popEffortSection').classList.toggle('hidden',pref!=='manual');
    if(pref!=='manual') $('composerEffortTag').textContent=isMockProfile(activeProfile())?'':methods[pref][0];
  }
  async function quick(key) {
    if(key===current())return;
    const host=$('popMethod');
    host.inert=true;
    try {
      await saveConfigToServer({...config,model_preference:key});
      showToast('思考方式已切换为'+methods[key][0]);
    } catch(err) {
      showToast(err.message);
    } finally {
      host.inert=false;
      popover();
    }
  }
  function popover() {
    segment($('popMethod'),current(),quick);
    composer();
  }
  function models() {
    const profile=activeProfile();
    if(!profile)return;
    const mock=isMockProfile(profile);
    const policy=config.model_policies?.[profile.id]||{};
    const spec=resolveModelEffortSpec(profile);
    const saved=new Set(policy.auto_models||[]);
    const names=[...new Set([...visibleModelsForProfile(profile),...saved])]
      .filter(m=>m && (saved.has(m)||m!==profile.model && isOnboardingChatModel(m)));
    $('easyProfile').textContent=mock?'当前使用离线体验':profile.label;
    $('easyModel').textContent=mock?'连接模型后即可开始工作':profile.model||'尚未选择模型';
    $('manageConnections').textContent=mock?'连接模型':'管理连接';
    $('easyCost').value=config.max_cost_usd??2;
    $('modelResult').textContent='';
    $('autoModels').open=false;
    $('autoModels').classList.toggle('hidden',mock||(!names.length&&!policy.routing?.enabled));
    const list=$('candidateList');
    list.replaceChildren();
    for(const name of names) {
      const row=document.createElement('label'), box=document.createElement('input');
      box.type='checkbox';
      box.value=name;
      box.checked=saved.has(name);
      row.append(box,document.createTextNode(name));
      list.append(row);
    }
    $('manualEffort').replaceChildren(...spec.levels.map(key=>new Option(EFFORT_DISPLAY[key]||key,key)));
    $('manualEffort').value=clampEffortForSpec(config.reasoning_effort||'off',spec)||'';
    let preference=current();
    const render=key=>{
      preference=key;
      segment($('modelPreference'),key,render);
      const fixed=key==='manual';
      const advanced=policy.routing?.enabled&&!fixed;
      list.classList.toggle('is-locked',fixed);
      list.querySelectorAll('input[type="checkbox"]').forEach(box=>{box.disabled=fixed;});
      $('manualEffortLabel').classList.toggle('hidden',!fixed||!spec.levels.length||mock);
      $('methodHint').textContent=mock?'离线体验只演示界面。偏好将在连接真实模型后使用。':
        !spec.levels.length ? (spec.note||'这个模型无法调整思考强度。')+(fixed?' 已固定当前模型。':'') : methods[key][1];
      $('candidateHint').textContent=fixed?'手动模式只使用当前模型，候选清单会保留。':advanced?
        '优先使用高级设置中的分配规则。规则未匹配时，可使用你在下方勾选的模型，费用可能不同。':
        '不勾选时只用当前模型。勾选后，栗子可按需将本次对话发给同一服务商下的候选模型，不同模型的价格可能不同。';
      $('modelResult').textContent=advanced?'已启用高级分配规则':'';
    };
    render(preference);
    const save=$('saveModelSettings');
    save.onclick=async()=>{
      if(!$('easyCost').reportValidity())return;
      save.disabled=true;
      try {
        if(activeProfile()?.id!==profile.id)throw Error('连接已更换，请重新打开模型管理。');
        const next={...config,model_preference:preference,max_cost_usd:Number($('easyCost').value)};
        if(preference==='manual'&&!mock&&$('manualEffort').value)next.reasoning_effort=$('manualEffort').value;
        if(!mock&&preference!=='manual') {
          const auto_models=Array.from(list.querySelectorAll('input:checked'),e=>e.value);
          next.model_policies={...config.model_policies,[profile.id]:{...policy,auto_models}};
        }
        await saveConfigToServer(next);
        $('modelResult').textContent='已保存，下次提问生效。';
      } catch(err) {
        $('modelResult').textContent=err.message;
      } finally {save.disabled=false;}
    };
  }
  function sync() {
    $('replyLanguage').value=config.reply_language||'auto';
    $('startupPage').value=config.reopen_recent?'recent':'new';
    const mode=Object.hasOwn(modes,config.execution_mode)?config.execution_mode:'ask';
    $('easyMode').value=mode;
    $('easyModeHint').textContent=modes[mode];
  }
  function bind() {
    for (const [id,key] of [['replyLanguage','reply_language'],['startupPage','reopen_recent'],['easyMode','execution_mode']]) {
      const element=$(id);
      element.addEventListener('change',async()=>{
        const value=id==='startupPage'?element.value==='recent':element.value;
        if(id==='easyMode'&&value==='auto'){
          const ok = globalThis.LiziConfirm
            ? await globalThis.LiziConfirm({
                title: '开启自动执行',
                message: '开启后，栗子将直接执行文件修改、子任务合并、命令、办公文档与浏览器操作，不再逐次弹窗确认。确认开启自动执行？',
                confirmText: '确认开启',
                cancelText: '取消',
                danger: false,
              })
            : confirm('开启后，栗子将直接执行文件修改、子任务合并、命令、办公文档与浏览器操作，不再逐次弹窗确认。确认开启自动执行？');
          if(!ok)return sync();
        }
        element.disabled=true;
        try {
          await saveConfigToServer({...config,[key]:value});
          showToast('已保存');
        } catch(error) {
          showToast('未能保存。'+error.message);
        } finally {
          element.disabled=false;
          sync();
        }
      });
    }
  }
  return {sync,bind,models,composer,popover,usesRouting,destination,current};
})();
