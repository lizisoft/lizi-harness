// Endpoint-scoped model preferences. Changing a route cannot change the credential.
globalThis.LiziPolicy=(()=>{
  const el=(tag,cls='',text='')=>{const n=document.createElement(tag);n.className=cls;n.textContent=text;return n;};
  function button(text,fn,primary=false) {
    const n=el('button',primary?'btn-solid':'btn-outline',text);n.type='button';n.addEventListener('click',fn);return n;
  }
  function field(text,n) {
    const box=el('div','field'),label=el('label','',text);n.id ||= 'policy-'+crypto.randomUUID();
    label.htmlFor=n.id;box.append(label,n);return box;
  }
  function select(id,choices,val){
    const n=el('select');n.id=id;
    for(const [key,name] of choices)n.add(new Option(name,key));
    n.value=String(val??'');return n;
  }
  function number(id,value,min,max,step=1){
    const n=el('input');n.type='number';n.id=id;n.min=min;n.max=max;n.step=step;
    n.value=value??'';return n;
  }
  function flag(id,checked,text){
    const label=el('label','v2-flag'),box=el('input');box.type='checkbox';box.id=id;box.checked=checked;
    label.append(box,document.createTextNode(text));return label;
  }
  const row=(...children)=>{const n=el('div','lz-grid');n.append(...children);return n;};
  const detail=(text,open=false)=>{const n=el('details','v2-details');n.open=open;
    const content=el('div','lz-stack');n.append(el('summary','',text),content);return {n,content};};
  function remember(profile, discovered){
    if(!profile||!discovered)return;
    const prev=config.model_policies?.[profile.id]||{};
    config.model_policies={...(config.model_policies||{}),[profile.id]:{...prev,discovered}};
  }
  function effort(profile,model) {
    if(!profile||!model||!config)return null;
    const p=config.model_policies?.[profile.id],caps={...p?.discovered?.[model],...p?.overrides?.[model]};
    if (caps.reasoning_fixed_on===true && !caps.reasoning_levels?.length) return {levels:[],fixedOn:true,note:'此模型自动启用推理'};
    if(!Array.isArray(caps.reasoning_levels))return null;
    const levels=caps.reasoning_levels.filter(v=>Object.hasOwn(EFFORT_RANK,v));
    return {levels,fixedOn:!!caps.reasoning_fixed_on,note:levels.length?'':'当前模型不使用可调推理档位'};
  }
  function mount(root) {
    root.replaceChildren();
    const p=activeProfile();if(!p)return;
    const originalId=p.id, originalBase=p.api_base,originalApi=p.provider;
    const policy=structuredClone(config.model_policies?.[p.id]||{});
    const routing=policy.routing||{},a=config.autonomy||{};
    const panel=el('div','lz-stack'),title=el('div','lz-topline');
    title.append(el('strong','',p.label+'  /  '+(p.model||'尚未选择模型')),button('切换模型',()=>switchSettingsTab('models')));
    panel.append(title);
    const mode=select('policyMode',[['adaptive','自适应执行'],['direct','强模型直驱 · 减少框架干预'],['basic','基础执行 · 兼容 1.2']],a.mode||'adaptive');
    const cap=number('policySteps',config.max_steps??60,1,1000000),cost=number('policyCost',config.max_cost_usd??2,0.000001,1000000,'any');
    const base=el('div','lz-stack lz-panel');
    const blurb=el('p','lz-help');base.append(field('工作方式',mode),blurb,row(field('单次任务步数上限',cap),field('会话费用上限（美元，估算）',cost)),
      el('div','lz-help','达到上限后停止。费用基于模型报告或估算，单次请求可能超出余额，不能替代服务商账单限额。'));
    const tune=detail('调整自主规划、并行与验收');
    const controls=[
      ['initial_steps','首次分配步数',8,1,1000000],['step_extension','每次追加步数',4,1,1000000],
      ['max_repeated_failures','重复失败上限',4,2,8],['max_verification_attempts','验收尝试上限',5,1,10],
      ['max_parallel_workers','并行任务上限',8,1,8],['max_subagent_depth','子任务深度（嵌套限只读）',2,1,3]
    ];
    const grid=el('div','lz-grid');
    for(const [key,label,fallback,min,max] of controls)grid.append(field(label,number('tune-'+key,a[key]??fallback,min,max)));
    tune.content.append(grid,flag('tunePlan',a.planning_enabled!==false,'允许模型按需制订和修订计划'),flag('tuneSemantic',a.semantic_compaction!==false,'空间不足时允许当前模型概括旧消息'));
    const custom=flag('manualAutonomy',!!config.manual_autonomy,'固定以下执行参数');
    const toggle=custom.querySelector('input');
    const noteAuto=el('div','lz-help');
    const updateAuto=()=>{
      noteAuto.textContent=toggle.checked?'已固定使用下列参数。取消勾选可恢复自动调整。':'由栗子按任务自动分配。修改下面的参数后会切换为手动。';
    };
    tune.content.prepend(custom,noteAuto);
    tune.content.addEventListener('input',event=>{
      if(event.target!==toggle)toggle.checked=true;
      updateAuto();
    });
    updateAuto();
    const modeChanged=()=>{
      tune.n.hidden=mode.value==='basic';
      blurb.textContent=mode.value==='basic'
        ?'固定步数预算，最多验收两次。用于重现旧版行为和对照测试。'
        :mode.value==='direct'
          ?'减少提示和分窗干预，把规划与策略权交给强模型；仍保留硬预算、审批、命令隔离、自动文件检查和防死循环保护。'
          :'模型自行决定是否分工和规划。出现新进展时可追加步数，始终受你设置的上限约束。';
    };
    mode.onchange=modeChanged;modeChanged();base.append(tune.n);panel.append(base);
    const isMock=isMockProfile(p);
    const capabilities=detail('模型能力与上下文',!isMock);
    const routes=detail('同一服务商内分配模型',!!routing.enabled);
    const status=el('div','lz-help');status.setAttribute('role','status');
    const note=(text,error=false)=>{status.textContent=text;status.className=error?'lz-error':'lz-ok';};
    const names=[...new Set([p.model,...(p.available_models||[]),...Object.keys(policy.overrides||{})].filter(Boolean))];
    const pick=select('policyModel',names.map(m=>[m,m]),p.model);
    const list=el('datalist');list.id='policyModels';for(const m of names)list.append(new Option(m,m));
    const stamp=el('div','lz-help'), editor=el('div','lz-stack');
    const fetchButton=button('读取服务商声明',async()=>{
      const model=pick.value;if(!model)return;
      fetchButton.disabled=true;
      try{
        const r=await fetch('/api/config/capabilities',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({profile_id:p.id,model})});
        const d=await r.json();if(!r.ok)throw Error(d.error||'未能读取');
        if(!panel.isConnected||model!==pick.value)return;
        policy.discovered={...(policy.discovered||{}),[model]:d.capabilities};
        updateInfo();note(d.capabilities.provenance==='provider_metadata'?'已读取模型声明，保存策略后生效。':'服务商未提供能力详情，仍可手动设置。');
      }catch(e){note(e.message,true);}finally{fetchButton.disabled=false;}
    });
    const abilityTop=el('div','lz-actions');abilityTop.append(fetchButton,button('清除手动设置',()=>{
      if(policy.overrides)delete policy.overrides[pick.value];
      fillEditor();
    }));
    function updateInfo(){
      const d=policy.discovered?.[pick.value]||{};
      const yes=v=>v===true?'支持':v===false?'不支持':'未知';
      stamp.textContent='服务商声明 · 上下文 '+(d.context_window?.toLocaleString()||'未知')+' · 输出 '+(d.max_output_tokens?.toLocaleString()||'未知')+
        ' · 工具 '+yes(d.tools)+' · 并行 '+yes(d.parallel_tools)+' · 图片 '+yes(d.vision)+(d.reasoning_levels?.length?' · 推理 '+d.reasoning_levels.join(' / '):'');
    }
    function fillEditor(){
      updateInfo();editor.replaceChildren();
      const v=policy.overrides?.[pick.value]||{};
      const ctx=number('capsContext',v.context_window,1,1000000000),out=number('capsOutput',v.max_output_tokens,1,1000000000);
      ctx.placeholder='按模型声明或默认 64K';out.placeholder='跟随接口';
      const bool=(name)=>select('caps-'+name,[['','自动'],['true','支持'],['false','不支持']],v[name]);
      const features=el('div','v2-three');features.append(field('工具调用',bool('tools')),field('并行调用',bool('parallel_tools')),field('图片输入',bool('vision')));
      const reasoning=el('input');reasoning.id='capsEfforts';reasoning.value=v.reasoning_levels?.join(', ')??'';
      reasoning.placeholder='留空自动，例如 low, high, xhigh';
      editor.append(row(field('上下文窗口（Token）',ctx),field('最大输出（Token）',out)),features,
        field('推理档位，可选 off、low、medium、high、xhigh、max',reasoning));
    }
    function collect(model) {
      if(!model||isMock)return;
      const v={};
      for(const [key,id] of [['context_window','capsContext'],['max_output_tokens','capsOutput']]){
        const n=$(id);if(!n.checkValidity())throw Error('请填写有效的 Token 上限。');if(n.value)v[key]=Number(n.value);
      }
      for(const key of ['tools','parallel_tools','vision']){const value=$('caps-'+key).value;if(value)v[key]=value==='true';}
      const levels=[...new Set($('capsEfforts').value.trim().toLowerCase().split(/[\s,，]+/).filter(Boolean))];
      if(levels.some(x=>!Object.hasOwn(EFFORT_RANK,x)))throw Error('请检查推理档位拼写。');
      if(levels.length)v.reasoning_levels=levels.sort((x,y)=>EFFORT_RANK[x]-EFFORT_RANK[y]);
      policy.overrides||={};
      if(Object.keys(v).length)policy.overrides={...policy.overrides,[model]:v};else delete policy.overrides[model];
    }
    let selected=pick.value;pick.onchange=()=>{try{collect(selected);selected=pick.value;fillEditor();}catch(e){pick.value=selected;note(e.message,true);}};
    capabilities.content.append(field('设置以下模型',pick),stamp,abilityTop,editor,el('div','lz-help','手动设置只覆盖当前模型的相应字段。服务商仍决定真实的上限和可用功能。'));
    if(['openai_responses','responses'].includes(p.provider))capabilities.content.append(flag('fallbackChat',!!policy.chat_fallback,'仅当 Responses 端点不可用时尝试同地址 Chat'));
    const routeFields=[['image','有图片的对话'],['project','项目任务'],['long_context','长输入'],['short_chat','简短新对话（240 字以内）'],['worker','子任务模型']];
    const routeGrid=el('div','lz-grid');
    for(const [id,text] of routeFields){
      const n=el('input');n.id='route-'+id;n.setAttribute('list',list.id);n.value=routing[id]||'';n.placeholder='留空不切换';
      routeGrid.append(field(text,n));
    }
    routeGrid.append(field('长输入阈值（字符）',number('routeLength',routing.long_threshold??8000,1,100000000)));
    routes.content.append(flag('routeEnabled',!!routing.enabled,'允许按任务选择模型'),list,routeGrid,
      el('div','lz-help','启用后优先使用这里的规则。手动固定模型时暂停自动选择。分工使用单独设置的模型，费用可能不同。'));
    if(!isMock&&names.length){panel.append(capabilities.n,routes.n);fillEditor();}
    else panel.append(el('p','lz-help','连接模型后，可在这里读取上下文窗口、推理档位，并为不同任务选择同一服务商下的模型。'));
    const save=button('保存策略',async()=>{
      save.disabled=true;
      try{
        if(originalId!==activeProfile()?.id||originalBase!==activeProfile()?.api_base||originalApi!==activeProfile()?.provider)throw Error('模型设置已变化，请重新打开本页。');
        for(const n of panel.querySelectorAll('input[type=number]'))if(!n.checkValidity()||(!n.value&&!n.id.startsWith('caps'))){n.reportValidity();throw Error('请检查所有数值及范围。');}
        const a2={...a,mode:mode.value,planning_enabled:$('tunePlan').checked,semantic_compaction:$('tuneSemantic').checked};
        for(const [key] of controls)a2[key]=Number($('tune-'+key).value);
        const policies={...config.model_policies};
        if(!isMock&&names.length){
          collect(pick.value);const r={enabled:$('routeEnabled').checked,long_threshold:Number($('routeLength').value)};
          for(const [key] of routeFields)r[key]=$('route-'+key).value.trim();
          policy.routing=r;policy.chat_fallback=!!$('fallbackChat')?.checked;policies[p.id]=policy;
        }
        await saveConfigToServer({...config,manual_autonomy:toggle.checked,autonomy:a2,max_steps:Number(cap.value),max_cost_usd:Number(cost.value),model_policies:policies});
        note('已保存，下次任务生效。');showToast('模型策略已保存');
      }catch(e){note(e.message,true);}finally{save.disabled=false;}
    },true);save.id='savePolicy';
    const footer=el('div','lz-topline v2-save');footer.append(status,save);panel.append(footer);
    root.append(panel);
  }
  return {mount,remember,effort};
})();
