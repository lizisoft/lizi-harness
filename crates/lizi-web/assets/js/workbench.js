// Active project tools share the same profile, approval channel and history as chat.
globalThis.LiziWorkbench = (() => {
  const actionLabels = {
    open: '打开页面', inspect: '查看页面', click: '点击元素', fill: '输入内容',
    wait_for: '等待出现', assert_text: '检查文字', assert_visible: '检查可见', screenshot: '保存截图',
  };
  const observed = new Set(['browser_checked','worker_workspace_prepared','worker_merge_preview','worker_merge_completed','turn_resumed','command_directory_changed','inference_configured','autonomy_budget_extended','automatic_check_completed','delivery_report']);
  const node = (tag, cls = '', text = '') => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text) e.textContent = text;
    return e;
  };
  function btn(text, fn, cls = 'btn-outline') {
    const e = node('button',cls,text); e.type = 'button';
    e.addEventListener('click', fn); return e;
  }
  function field(label, input) {
    const e = node('div','field'), l = node('label','',label);
    if (!input.id) input.id = 'lz-' + crypto.randomUUID();
    l.htmlFor = input.id; e.append(l,input); return e;
  }
  function input(value, placeholder, label) {
    const i = node('input'); i.type='text'; i.value=value??''; i.placeholder=placeholder;
    i.autocomplete='off'; i.setAttribute('aria-label',label || placeholder); return i;
  }
  function number(value,min,max,desc) {
    const i=input(value,desc);i.type='number'; i.min=min;i.max=max; i.required=true;return i;
  }
  function select(options, current, name) {
    const s = node('select'); s.setAttribute('aria-label',name);
    for (const [k,v] of Object.entries(options)) s.add(new Option(v,k));
    s.value = current; return s;
  }
  async function api(url, body) {
    const res = await fetch(url, body === undefined ? {cache:'no-store'} : {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
    const json = await res.json().catch(()=>null);
    if(!res.ok || !json) throw new Error(json?.error || '读取失败，请刷新后重试。');
    return json;
  }
  const resource = (sid, part, id) => '/api/sessions/'+encodeURIComponent(sid)+'/'+part+'/'+encodeURIComponent(id);
  const info = text=> node('div','lz-help',text);
  function note(target, text, bad=false) {
    target.className=bad?'lz-error':'lz-ok';
    target.textContent=text;target.hidden=!text;
  }

  // Always display the original recorded result, never infer success from a screenshot alone.
  function checkCard(report, sid, automatic, quick) {
    const box=node('div','lz-evidence lz-card browser-evidence');
    const title=node('div','lz-topline');
    const hasAssertions=report.steps?.some(s=>s.action==='assert_visible'||s.action==='assert_text');
    const state=report.ok?(quick?'页面主体可见':hasAssertions?'检查通过':'已完成操作'):'未通过';
    title.append(node('strong','', quick?'快速检查 · '+quick:automatic?'自动页面验收':'浏览器操作'),node('span','lz-status '+(report.ok?'ok':'bad'),state));
    box.append(title);
    if (report.error) box.append(node('div','lz-error',report.error));
    const preview=(id, parent, small=false)=>{
      if (!id||!sid) return;
      const url=resource(sid,'screenshots',id);
      const link=node('a',small?'':'lz-shot',small?'查看截图':'');
      link.target='_blank'; link.rel='noopener noreferrer';link.href=url;
      if (!small) {
        const img=node('img'); img.alt='浏览器实测截图，点击查看原图'; img.loading='lazy';img.src=url;
        img.addEventListener('error',()=>{link.textContent='截图暂时无法读取，请确认当前项目。';});
        link.append(img);
      }
      parent.append(link);
    };
    const steps=report.steps||[];
    if (steps.length) {
      const details=node('details');
      details.open=!report.ok;
      const list=node('ol');
      for (const s of steps) {
        const item=node('li',s.ok?'':'lz-error');
        item.append(node('strong','', (actionLabels[s.action]||s.action)+'  '),document.createTextNode((s.detail||'')+'  '));
        if (s.screenshot_id) preview(s.screenshot_id,item,true);
        list.append(item);
      }
      details.append(node('summary','',steps.length+' 个操作步骤'+(report.browser?'，'+report.browser:'')),list);
      box.append(details);
    }
    if (report.screenshot_id) preview(report.screenshot_id,box);
    return box;
  }

  function drawPlan(host,events,result) {
    if(result?.tool_name!=='update_task_plan'||!result.ok)return;
    const call=events.findLast(event=>event.kind?.type==='tool_call_started'&&event.kind.call?.id===result.call_id)?.kind?.call;
    if(!call || !Array.isArray(call.arguments?.steps))return;
    const plan=call.arguments,details=node('details','lz-card v2-plan');
    const done=plan.steps.filter(s=>s.status==='done').length;
    details.open=done!==plan.steps.length;
    details.append(node('summary','', '任务计划  '+done+'/'+plan.steps.length+'  '+(plan.goal||'')));
    if(plan.revision_reason)details.append(info(plan.revision_reason));
    for(const step of plan.steps){
      const row=node('div','v2-step'),labels={pending:'待处理',done:'已完成',in_progress:'进行中',blocked:'受阻'};
      row.append(node('span','lz-status '+(step.status==='done'?'ok':step.status==='blocked'?'bad':''),labels[step.status]||step.status),node('div','',step.task||''));
      details.append(row);if(step.evidence)details.append(info(step.evidence));
    }
    if(Array.isArray(plan.outputs)&&plan.outputs.length)details.append(info('计划交付 · '+plan.outputs.join('、')));
    details.append(info('进度由模型记录，验收结果以实际检查为准。'));
    // Keep the current plan for this turn. The original plan updates remain in the tool receipts.
    const previous=[...host.querySelectorAll(':scope > .msg-user, :scope > .v2-plan, :scope > .turn-status[data-outcome]')].at(-1);
    if(previous?.classList.contains('v2-plan'))previous.remove();
    host.append(details);
  }

  function drawTaskReview(host, card, review) {
    const labels={
      reviewing:'发现未完成事项，正在继续处理',
      resolved:'已处理自动复核发现的问题',
      incomplete:'自动复核仍有未完成事项',
    };
    if(!Object.hasOwn(labels,review.state))return card;
    const previousReasons=[...(card?.querySelectorAll('li')||[])].map(item=>item.textContent);
    const currentReasons=Array.isArray(review.reasons)?review.reasons.filter(reason=>typeof reason==='string'&&reason.trim()):[];
    const reasons=review.state==='resolved'?[...previousReasons,...currentReasons]:currentReasons;
    card ||= node('details','task-review');
    card.dataset.state=review.state;
    card.open=review.state!=='resolved'&&reasons.length>0;
    const title=node('summary','');
    const label=node('span','task-review-label',labels[review.state]);
    label.setAttribute('role','status');
    title.append(label);
    card.replaceChildren(title);
    if(reasons.length){
      const list=node('ul','task-review-reasons');
      for(const reason of new Set(reasons))list.append(node('li','',reason));
      card.append(list);
    }
    host.append(card);
    return card;
  }
  function drawDeliveryReport(host, report, sid) {
    const card=node('article','delivery-report');
    card.setAttribute('aria-label','交付与验收');
    const outcomes={verified:'验收通过',unverified:'尚未整体验收',partial:'部分完成',verification_failed:'验收失败',aborted:'执行已中断',budget_exhausted:'运行预算已用完',error:'执行出错'};
    const checkLabels={passed:'通过',failed:'未通过',incomplete:'未确认',stale:'已失效'};
    const fileLabels={write:'写入',delete:'删除',change:'变更'};
    const stateLabels={current:'当时版本已核实',stale:'当时发现版本变化',unknown:'版本未确认'};
    const validCount=n=>Number.isSafeInteger(n)&&n>0?n:0;
    const files=Array.isArray(report?.files)?report.files.filter(f=>typeof f?.path==='string'&&f.path):[];
    const checks=Array.isArray(report?.checks)?report.checks.filter(c=>typeof c?.label==='string'&&c.label):[];
    const remaining=Array.isArray(report?.remaining)?report.remaining.filter(s=>typeof s==='string'&&s.trim()):[];
    const omittedFiles=validCount(report?.omitted_files);
    const omittedChecks=validCount(report?.omitted_checks);
    const status=Object.hasOwn(outcomes,report?.status)?report.status:'unverified';
    const projectId=activeProjectId;
    const isCurrent=()=>session.id===sid&&activeProjectId===projectId&&card.isConnected;
    card.dataset.status=status;
    const header=node('header','delivery-header');
    header.append(node('h3','','交付与验收'),node('span','delivery-badge',outcomes[status]));
    card.append(header);
    if(report?.version!==1){
      card.append(node('p','delivery-note','此版本无法展示完整交付记录，请查看原始对话和操作过程。'));
      host.append(card);
      return;
    }

    const overview=node('p','delivery-overview');
    const totals=[`${files.length+omittedFiles} 个文件记录`,`${checks.length+omittedChecks} 项检查`];
    if(remaining.length)totals.push(`${remaining.length} 项待处理或待确认`);
    overview.textContent=totals.join(' · ');
    card.append(overview);
    const prior=[];
    for(const element of [...host.children].reverse()){
      if(element.matches('.msg-user,.turn-status[data-outcome]'))break;
      prior.unshift(element);
    }
    function revealEvidence(element) {
      if(!isCurrent()||!element.isConnected)return;
      if(element instanceof HTMLDetailsElement)element.open=true;
      element.scrollIntoView({block:'center'});
      element.querySelector('summary')?.focus({preventScroll:true});
    }
    if(remaining.length){
      const block=node('section','delivery-remaining');
      block.append(node('h4','','待处理或待确认'));
      const list=node('ul','delivery-list');
      for(const reason of remaining.slice(0,3))list.append(node('li','',reason));
      block.append(list);
      if(remaining.length>3){
        const more=node('details','delivery-more');
        const rest=node('ul','delivery-list');
        for(const reason of remaining.slice(3))rest.append(node('li','',reason));
        more.append(node('summary','',`展开剩余 ${remaining.length-3} 项`),rest);
        block.append(more);
      }
      const proposal=prior.find(element=>element.matches('.worker-proposal'));
      if(proposal)block.append(btn('查看原始子任务方案',()=>revealEvidence(proposal),'btn-outline btn-xs'));
      card.append(block);
    }

    if(files.length||omittedFiles){
      const section=node('details','delivery-section delivery-files');
      section.open=files.length>0&&files.length<=3&&files.every(f=>f.path.length<=160);
      section.append(node('summary','',`文件变更记录 · ${files.length+omittedFiles} 个`));
      section.append(node('p','delivery-note','以下为本轮执行时留存的文件变更。核对与恢复会重新读取当前版本。'));
      for(const file of files){
        const row=node('div','delivery-file');
        row.dataset.state=Object.hasOwn(stateLabels,file.state)?file.state:'unknown';
        const path=node('div','delivery-path',file.path);
        path.title=file.path;
        row.append(path,node('p','delivery-file-meta',`${fileLabels[file.operation]||'变更'} · ${stateLabels[row.dataset.state]}`));
        const actions=node('div','delivery-actions');
        actions.append(btn('复制路径',async()=>{
          try{await navigator.clipboard.writeText(file.path);showToast('文件路径已复制');}
          catch{showToast('无法访问剪贴板，可选择文件路径并手动复制。');}
        },'btn-outline btn-xs'));
        if(typeof file.checkpoint_id==='string'&&file.checkpoint_id&&globalThis.LiziRecovery?.open){
          actions.append(btn('核对与恢复',()=>{
            if(isCurrent())globalThis.LiziRecovery.open(file.checkpoint_id);
            else showToast('请回到对应项目和对话后核对文件版本。');
          },'btn-outline btn-xs'));
        }
        row.append(actions);
        section.append(row);
      }
      if(omittedFiles)section.append(node('p','delivery-note',`另有 ${omittedFiles} 个文件记录未列出，可从历史版本查看。`));
      card.append(section);
    }

    const section=node('details','delivery-section delivery-checks');
    const nonpassing=checks.filter(c=>c.status!=='passed').length;
    const passed=checks.length-nonpassing;
    section.open=nonpassing>0||!checks.length;
    const checkSummary=[`检查证据 · ${checks.length+omittedChecks} 项`];
    if(passed)checkSummary.push(`${passed} 项通过`);
    if(nonpassing)checkSummary.push(`${nonpassing} 项需要核对`);
    section.append(node('summary','',checkSummary.join(' · ')));
    if(!checks.length&&!omittedChecks)section.append(node('p','delivery-note','没有可展示的验收检查记录。'));
    for(const check of [...checks.filter(c=>c.status!=='passed'),...checks.filter(c=>c.status==='passed')]){
      const item=node('div','delivery-check');
      item.dataset.state=Object.hasOwn(checkLabels,check.status)?check.status:'incomplete';
      const title=node('div','delivery-check-head');
      title.append(node('strong','',check.label),node('span','delivery-check-state',checkLabels[item.dataset.state]));
      item.append(title);
      if(typeof check.detail==='string'&&check.detail.trim()){
        const detail=node('p','delivery-check-detail',check.detail);
        if(check.detail.length>200){
          const more=node('details','delivery-more');
          more.append(node('summary','','展开检查详情'),detail);
          item.append(more);
        }else item.append(detail);
      }
      section.append(item);
    }
    if(omittedChecks)section.append(node('p','delivery-note',`另有 ${omittedChecks} 项检查记录未列出，可查看原始操作过程。`));
    const evidence=prior.find(element=>element.matches('.file-evidence,.browser-evidence'));
    if(evidence)section.append(btn('查看原始检查记录',()=>revealEvidence(evidence),'btn-outline btn-xs'));
    card.append(section);
    host.append(card);
  }
  function draw(host,k,sid) {
    if(k.type==='delivery_report'){
      drawDeliveryReport(host,k.report,sid);
      return;
    }
    if(k.type==='automatic_check_completed'){
      const report=k.report||{}, check=node('details','v2-runtime file-evidence');
      const labels={passed:'通过',failed:'发现问题',incomplete:'部分未确认',stale:'结果失效'};
      const entries=report.checks||[];
      check.dataset.result=report.status||'';
      check.open=report.status==='failed'||report.status==='stale';
      check.append(node('summary','','文件检查 · '+(labels[report.status]||'未确认')+' · '+entries.length+' 项'));
      check.append(info('检查本次记录到的改动。完整运行和使用效果还需单独验证。'));
      for(const item of entries)check.append(info((labels[item.status]||'未确认')+' · '+item.path+'　'+item.detail));
      host.append(check);return;
    }
    if(k.type==='inference_configured'){
      const model=node('details','v2-runtime'),mode=k.mode==='Adaptive'?'自适应执行':'基础执行';
      const s=k.selection, method={auto:'自动',deep:'深入',fast:'快速',manual:'手动'};
      const offline=k.api==='Mock'||(!k.api&&k.model==='demo-mock');
      model.append(node('summary','',(method[s?.preference]||mode)+' · '+(offline?'离线体验':k.model)));
      if(offline){model.append(info('尚未连接真实模型'));host.append(model);return;}
      if(s){
        model.append(info([s.route,s.effort_reason,s.tuning_reason].filter(Boolean).join(' · ')));
        if(s.effort && s.effort!=='off')model.append(info('思考强度 · '+(EFFORT_DISPLAY[s.effort]||s.effort)));
      }
      model.append(info('接口 '+k.api+'　输入预算 '+Number(k.context_tokens).toLocaleString()+' Token　步数上限 '+k.step_limit+(k.worker_model?'　子任务 '+k.worker_model:'')));
      host.append(model);return;
    }
    if(k.type==='autonomy_budget_extended'){
      host.append(node('div','lz-note','已调整本轮可用步数  '+k.previous_limit+' → '+k.new_limit+'　'+k.reason));return;
    }
    if(k.type==='command_directory_changed') { host.append(node('div','lz-note',(k.created?'已创建目录  ':'已移除空目录  ')+k.path));return; }
    if(k.type==='browser_checked') { host.append(checkCard(k.report,sid,k.automatic));return; }
    if(k.type==='turn_resumed') {host.append(node('div','lz-note','继续执行  '+k.message));return;}
    if(k.type==='worker_workspace_prepared') {
      host.append(node('div','lz-note','已准备独立临时副本，包含 '+k.copied_files+' 个文件。修改需确认后合并。'));
      return;
    }
    if(k.type==='worker_merge_preview'){
      const open=node('details','lz-evidence lz-card worker-proposal'), count=(k.files||[]).length;
      const conflicts=k.conflicts||[];
      open.append(node('summary','', '查看子任务原始方案（'+count+' 个候选文件'+(conflicts.length?'，'+conflicts.length+' 项冲突':'')+'）'));
      const body=node('div','lz-stack');
      if(count)body.append(info(k.files.join('、')));
      for(const reason of conflicts) body.append(node('div','lz-error',reason));
      open.append(body);
      const content=node('pre','', '正在读取修改方案…'); body.append(content);
      let loading=false, loaded=false;
      open.addEventListener('toggle',async()=>{
        if (!open.open || loading || loaded) return;
        loading=true;
        try {
          const result=await api(resource(sid,'proposals',k.artifact_id));
          content.textContent=result.content; loaded=true;
        }catch(e){content.textContent=e.message;}finally{loading=false;}
      });
      host.append(open);return;
    }
    if(k.type==='worker_merge_completed'){
      const problems=k.conflicts||[],files=k.merged_files||[];
      const box=node('div','lz-evidence lz-panel');
      box.append(node('strong','',files.length?'已合并 '+files.length+' 个文件':'没有合并文件'));
      if(files.length)box.append(info(files.join('、')));
      if(problems.length){
        box.append(node('p','lz-error','以下内容未合并，请展开对应的子任务方案核对。'));
        problems.forEach(p=>box.append(node('div','lz-help',p.replace('merge approval denied','本次未接受合并').replace('merge cancelled','已取消合并').replace('another worker proposed changes to this file','有多个任务修改了同一文件'))));
      }
      host.append(box);
    }
  }

  function mount(root) {
    root.replaceChildren();
    const project=projects.find(p=>p.id===activeProjectId);
    if(!project) {
      root.append(info('先从左侧“工作空间”选择一个项目，即可验收页面或并行开发。'));
      root.append(btn('选择项目文件夹',()=>{$('settingsModal').classList.add('hidden');pickLocalProjectFolder();}));
      return;
    }
    const id=project.id;
    const actions=node('div','lz-topline project-tools-heading'), tabs=node('div','lz-tabs');
    const view=node('div','lz-stack'), browser=btn('页面验收',()=>tab(false),''), parallel=btn('并行开发',()=>tab(true),'');
    tabs.append(browser,parallel);
    const name=node('strong','project-tools-name',project.name);name.title=cleanPathDisplay(project.path);
    const links=node('div','lz-actions v2-jumps project-tools-links');
    for(const [label,tabName] of [['工程分析','engineering'],['办公文档','office'],['知识库','library'],['插件与角色','plugins']]){
      links.append(btn(label,()=>switchSettingsTab(tabName),'btn-outline btn-xs'));
    }
    actions.append(name,tabs);root.append(actions,view,links);
    const checks=node('div','lz-stack lz-checks'), workers=node('div','lz-stack lz-workers');
    buildBrowser(checks,id);buildWorkers(workers,id);view.append(checks,workers);
    function tab(showWorkers){
      browser.setAttribute('aria-pressed',String(!showWorkers));parallel.setAttribute('aria-pressed',String(showWorkers));
      checks.hidden=showWorkers;workers.hidden=!showWorkers;
    }
    tab(false);
  }

  function taskDraft(projectId, prefix, title, description, placeholder, label, buildPrompt) {
    const panel=node('div','lz-stack project-task');
    const text=node('textarea');text.id=prefix+'Task';text.rows=3;text.placeholder=placeholder;
    text.setAttribute('aria-label',title);
    const issue=node('div','lz-error');issue.hidden=true;issue.setAttribute('role','status');
    const submit=btn(label,()=>{
      note(issue,'');
      if(projectId!==activeProjectId){note(issue,'项目已切换，请重新打开面板。',true);return;}
      const task=text.value.trim();
      if(!task){note(issue,'请先填写你想完成的任务。',true);text.focus();return;}
      insertDraft(buildPrompt(task));
    },'btn-solid');submit.id=prefix+'Draft';
    const controls=node('div','lz-actions project-task-actions');
    controls.append(submit,info('填入对话，核对后发送。'));
    panel.append(field(title,text),info(description),controls,issue);
    return panel;
  }

  function buildBrowser(el,id) {
    const task=taskDraft(id,'browser','告诉栗子要验收什么','栗子会根据当前项目寻找入口、确定检查步骤，并记录实测结果。','例如：检查报价页面的搜索、保存和手机上的布局。','生成验收草稿',request=>
      '请验收当前项目。先根据现有项目查找实际可用的页面入口，再根据我的需求自主确定检查步骤和具体断言，使用可用的浏览器工具实测并记录结果和截图。根据当前项目权限，操作需要确认时请走正常确认流程。请区分实际通过、实际失败和未能验证的内容。\n\n我的验收需求：\n'+request);
    const saved=config.browser_checks?.[id];
    const entry=input(saved?.path||'index.html','项目相对路径或本机 HTTP 预览地址','入口页面');
    entry.id='checkEntry';
    const width=number(saved?.width||1280,320,1920,'宽度'),height=number(saved?.height||800,240,1440,'高度');
    const setup=node('div','lz-field-set');
    setup.append(field('入口页面',entry),field('宽度',width),field('高度',height));
    const list=node('div','lz-list');
    const tools=node('div','lz-topline');
    const status=node('p','lz-help'), issue=node('div','lz-error'), result=node('div');
    issue.hidden=true; issue.setAttribute('role','status');
    const quick=node('section','lz-stack project-quick');
    const quickPage=node('select');quickPage.id='quickCheckEntry';quickPage.setAttribute('aria-label','快速检查入口');
    quickPage.add(new Option('正在查找入口页面…',''));
    const quickIssue=node('div','lz-help','正在查找项目根目录中的 HTML 页面…');quickIssue.setAttribute('role','status');
    const quickResult=node('div');
    let quickPages=[],running=false;
    const rows=[];
    const header=node('div','lz-topline');
    header.append(node('strong','','操作步骤'),btn('添加步骤',()=>add({action:'assert_text'}),'btn-outline btn-xs'));
    const update = () => {
      list.replaceChildren(...rows.map((row,i)=>{
        row.up.disabled=!i;row.down.disabled=i===rows.length-1;
        row.node.setAttribute('aria-label','操作 '+(i+1));
        return row.node;
      }));
      if(!rows.length)list.append(info('直接运行可查看截图。添加点击、输入或检查步骤可验证操作结果。'));
    };
    function add(step){
      if(rows.length>=32)return showToast('一次最多运行 32 个步骤。');
      const wrapper=node('div','lz-check-step');
      const action=select(actionLabels,step.action,'操作类型');
      const locator=input(step.selector||'','例如 #submit','CSS 选择器');
      const text=input(step.text||step.path||'','要检查的文字','内容或路径');
      locator.dataset.param='selector'; text.dataset.param='text';
      const actions=node('div','lz-step-buttons lz-row');
      const move=dir=>{const idx=rows.indexOf(row);if(idx<0)return;rows.splice(idx,1);rows.splice(idx+dir,0,row);update();};
      const row={node:wrapper,up:btn('↑',()=>move(-1),''),down:btn('↓',()=>move(1),''),get:()=>{
        const a=action.value;
        const v={action:a};
        if(!locator.hidden&&locator.value.trim())v.selector=locator.value.trim();
        if(!text.hidden){
          const attr=a==='open'?'path':'text';
          if(text.value || a==='fill')v[attr]=text.value;
        }
        if(step.timeout_ms)v.timeout_ms=step.timeout_ms;
        if (['click','assert_visible','fill'].includes(a)&&!v.selector)throw new Error('请填写要操作的元素，例如 #submit。');
        if ((a==='assert_text'&&!v.text?.trim())||(a==='wait_for'&&!v.selector&&!v.text?.trim()))throw new Error('请填写要检查的文字或要等待的元素。');
        if(a==='open'&&!v.path?.trim())throw new Error('请填写要打开的相对路径。');
        return v;
      }};
      row.up.title='上移';row.down.title='下移';
      const remove=btn('×',()=>{rows.splice(rows.indexOf(row),1);update();},''); remove.title='删除步骤';
      actions.append(row.up,row.down,remove);
      function params(){
        const a=action.value;
        locator.hidden=!['click','fill','wait_for','assert_text','assert_visible','inspect'].includes(a);
        text.hidden=!['fill','wait_for','assert_text','open'].includes(a);
        locator.placeholder=['wait_for','assert_text','inspect'].includes(a)?'选择器，可留空':'选择器，如 #save';
        text.placeholder=({fill:'输入的内容',open:'项目内相对路径',wait_for:'等待的文字'})[a]||'页面应包含的文字';
      }
      action.onchange=()=>{params();text.value='';};params();
      wrapper.append(action,locator,text,actions);rows.push(row);update();
    }
    for(const step of saved?.steps||[])add(step);
    update();
    function request() {
      if(id!==activeProjectId)throw new Error('项目已切换，请重新打开面板。');
      const page=entry.value.trim();
      if(!page)throw new Error('请输入项目中的 HTML 文件或本地预览地址。');
      if(!width.checkValidity()||!height.checkValidity())throw new Error('宽度应为 320 至 1920，高度应为 240 至 1440。');
      const target=/^https?:\/\//i.test(page)?{url:page}:{path:page};
      return {...target,width:Number(width.value),height:Number(height.value),steps:rows.map(r=>r.get())};
    }
    const run=btn('立即运行',async()=>{
      note(issue,'');let req;
      try{req=request();}catch(e){note(issue,e.message,true);return;}
      if(req.url){
        const ok = globalThis.LiziAsk
          ? await globalThis.LiziAsk('将访问本机预览服务并执行列出的操作，表单可能改变服务数据。确认访问 '+req.url+' 吗？', { title: '访问本机预览服务' })
          : confirm('将访问本机预览服务并执行列出的操作，表单可能改变服务数据。确认访问 '+req.url+' 吗？');
        if(!ok)return;
      }
      await runCheck(req,issue,result);
    },'btn-solid');
    run.id='runBrowserCheck';
    const quickRun=btn('检查页面',async()=>{
      if(id!==activeProjectId){note(quickIssue,'项目已切换，请重新打开面板。',true);return;}
      const page=quickPage.value;
      if(!quickPages.includes(page))return;
      const req={path:page,width:1280,height:800,steps:[{action:'assert_visible',selector:'body'}]};
      await runCheck(req,quickIssue,quickResult,page);
    });quickRun.id='quickBrowserCheck';
    quickRun.disabled=true;quickPage.disabled=true;
    async function runCheck(req,feedback,output,quickPath){
      if(running)return;
      note(feedback,'');running=true;run.disabled=true;quickRun.disabled=true;quickPage.disabled=true;
      const button=quickPath?quickRun:run, original=button.textContent;
      button.textContent='正在检查…';output.replaceChildren();
      try {
        const data=await api('/api/browser/run',{request:req,confirmed_preview:!!req.url,project_id:id});
        if (id!==activeProjectId||!el.isConnected) return;
        const card=checkCard(data.report,data.session_id,false,quickPath);
        output.replaceChildren(card);card.scrollIntoView({block:'nearest'});
        await loadSessions();
      }catch(e){note(feedback,e.message,true);}finally{
        running=false;run.disabled=false;quickRun.disabled=!quickPages.length;quickPage.disabled=!quickPages.length;button.textContent=original;
      }
    }
    async function save(enabled) {
      try {
        if(id!==activeProjectId)throw new Error('项目已切换，请重新打开面板。');
        const checks={...(config.browser_checks||{})};
        if(enabled) {
          const req=request();
          if(req.url||!req.steps.some(s=>s.action==='assert_text'||s.action==='assert_visible'))throw new Error('自动验收只支持项目内 HTML 文件，至少添加一个“检查文字”或“检查可见”步骤。');
          checks[id]=req;
        }else delete checks[id];
        await saveConfigToServer({...config,browser_checks:checks});
        status.textContent=enabled?'已开启自动验收。修改项目文件后会运行已保存的步骤。':'自动验收已关闭。手动运行仍然可用。';
        advancedSummary.textContent='手动操作与自动验收设置'+(enabled?'（已开启自动验收）':'');
        disable.hidden=!enabled;note(issue,enabled?'验收方案已保存。':'已关闭自动验收。');
      } catch(e){note(issue,e.message,true);}
    }
    const saveButton=btn('保存并自动验收',()=>save(true));saveButton.id='saveBrowserCheck';
    const disable=btn('关闭自动验收',()=>save(false));disable.hidden=!saved;
    const controls=node('div','lz-actions');controls.append(saveButton,disable);
    status.textContent=saved?'已保存本项目的自动验收步骤。修改后需重新保存才会生效。':'仅手动运行。开启自动验收后，每次项目文件变更都会执行保存的步骤。';
    tools.append(run,controls);
    const tips=node('details','lz-suggestions');
    tips.hidden=true;
    const quickFields=node('div','project-quick-fields');
    quickFields.append(quickPage,quickRun);
    quick.append(node('strong','','一键检查页面'),info('打开本地 HTML，检查页面主体可见并记录截图（桌面尺寸）。'),quickFields,quickIssue,quickResult);
    const advanced=node('details','project-advanced');advanced.id='browserAdvanced';
    const advancedSummary=node('summary','','手动操作与自动验收设置'+(saved?'（已开启自动验收）':''));
    const advancedBody=node('div','lz-stack project-advanced-body');
    advancedBody.append(info('使用独立浏览器检查本地页面，保留操作结果和截图。请勿输入真实密码或敏感信息。'),setup,tips,header,list,tools,status,issue,result);
    advanced.append(advancedSummary,advancedBody);
    el.append(task,quick,advanced);
    api('/api/projects/'+encodeURIComponent(id)+'/checks').then(data=>{
      if(!el.isConnected||activeProjectId!==id)return;
      if(data.project_id!==id)throw new Error('项目已切换。');
      const pages=data.pages||[],commands=data.commands||[];
      quickPages=pages;
      quickPage.replaceChildren();
      for(const p of pages)quickPage.add(new Option(p,p));
      if(pages.includes(saved?.path))quickPage.value=saved.path;
      quickPage.disabled=quickRun.disabled=running||!pages.length;
      if(pages.length)quickIssue.hidden=true;
      else {
        quickPage.add(new Option('暂无 HTML 入口',''));
        quickIssue.textContent='项目根目录暂未找到 HTML 页面。可在上方交代需求，或展开下方设置手动填写入口。';
      }
      if(!pages.length&&!commands.length)return;
      tips.hidden=false;
      tips.append(node('summary','','本项目可选检查'));
      const content=node('div','lz-stack lz-panel');tips.append(content);
      if(pages.length){
        const page=node('select');
        for(const p of pages)page.add(new Option(p,p));
        if(pages.includes(entry.value))page.value=entry.value;
        const sizes=node('div','lz-actions');
        const use=async(w,h)=>{
          if(id!==activeProjectId)return;
          if(entry.value!==page.value&&rows.length){
            const ok = globalThis.LiziAsk
              ? await globalThis.LiziAsk('切换页面并保留现有步骤？请重新核对选择器。', { title: '切换验收页面' })
              : confirm('切换页面并保留现有步骤？请重新核对选择器。');
            if(!ok)return;
          }
          entry.value=page.value;width.value=w;height.value=h;
          if(!rows.length)add({action:'assert_visible',selector:'body'});
          note(issue,'已填入页面及尺寸。请核对实际要检查的内容，再点“立即运行”。');
          tips.open=false;
        };
        sizes.append(btn('桌面 1280 × 800',()=>use(1280,800)),btn('窄屏 390 × 844',()=>use(390,844)));
        content.append(field('项目根目录中的页面',page),sizes,info('已有操作会保留。空方案先检查页面主体可见，请再添加具体的业务断言。'));
      }
      if(commands.length) {
        content.append(node('strong','','按项目文件推测的测试命令'),node('code','',commands.join('  /  ')),
          info('这些命令尚未运行。先核对项目脚本和所需工具链，确认可信后再使用。'));
      }
    }).catch(()=>{
      if(el.isConnected&&activeProjectId===id){
        quickPages=[];quickPage.disabled=quickRun.disabled=true;
        quickPage.replaceChildren(new Option('无法读取入口页面',''));
        note(quickIssue,'暂时无法读取项目页面。可展开下方设置，手动填写入口页面。',true);
      }
    });
  }
  function buildWorkers(el,id) {
    const task=taskDraft(id,'parallel','告诉栗子要完成什么','栗子会评估任务能否独立分工，并自主安排。调用子任务可能增加模型费用，合并时按项目权限处理。','例如：增加批量报价、核对表单校验，并完成测试。','生成分工草稿',request=>
      '请在当前项目完成以下任务。先了解现有项目和约束，自主决定是直接处理还是并行分工；仅在子任务可独立推进且收益明确时分派，规划可写范围以避免互相覆盖。合理安排角色、推理强度和步数，遵守现有预算、审批和合并确认。最后整合实际改动、未合并的方案和验收结果。\n\n我的任务：\n'+request);
    const rows=[],list=node('div','lz-list'), controls=node('div','lz-topline'),error=node('div','lz-error');
    error.hidden=true;error.setAttribute('role','alert');
    const update=()=>{
      list.replaceChildren(...rows.map((r,i)=>{
        r.header.textContent='任务 '+(i+1);r.remove.hidden=rows.length<=2;
        return r.node;
      }));
      addBtn.disabled=rows.length>=8;
    };
    function add(){
      if(rows.length>=8)return;
      const box=node('div','lz-panel lz-stack'), header=node('strong'), title=node('div','lz-topline');
      const task=node('textarea');task.rows=2;task.placeholder=rows.length?'例如，补充表单校验用例':'例如，修改报价表单的保存逻辑';
      task.setAttribute('aria-label','独立任务内容');
      const scope=input('','例如 src/form.js 或 tests，多项用逗号隔开','可写文件或目录');
      const effort=select({off:'关闭',low:'低',medium:'中',high:'高',xhigh:'更高',max:'最高'},config.reasoning_effort||'off','推理强度');
      const role=input('','例如 前端开发','角色');
      const steps=number(Math.min(config.max_steps||20,8),1,config.max_steps||20,'步数');
      const limits=node('details'), limitBody=node('div','lz-grid');
      limitBody.append(field('角色，可选',role),field('推理强度',effort),field('最大步数',steps));
      limits.append(node('summary','','更多选项'),limitBody);
      const row={node:box,header,get:()=>{
        const paths=scope.value.split(/[\n,，]/).map(s=>s.trim()).filter(Boolean);
        if(!task.value.trim())throw new Error('请填写每个子任务要完成的工作。');
        if(!steps.checkValidity())throw new Error('子任务步数需在 1 至 '+(config.max_steps||20)+' 之间。');
        if(paths.some(s=>/^(?:[\\\/]|[a-z]:)|(?:^|[\\/])(?:\.\.?|\.lizi|\.git)(?:$|[\\/])/i.test(s)))throw new Error('可写范围应为当前项目内的相对路径。');
        return {task:task.value.trim(),writable_paths:paths,role:role.value.trim(),reasoning_effort:effort.value,max_steps:Number(steps.value)};
      }};
      row.remove=btn('移除',()=>{rows.splice(rows.indexOf(row),1);update();},'lz-worker-remove');
      title.append(header,row.remove); box.append(title,task,field('可写文件或目录，留空允许修改副本内的普通文件',scope),limits);
      rows.push(row);update();
    }
    const addBtn=btn('增加任务',add);
    const go=btn('开始并行开发',async()=>{
      note(error,'');
      try {
        if(activeProjectId!==id)throw new Error('项目已切换，请重新打开面板。');
        if(conversation.isStreaming())throw new Error('请先等待当前任务结束。');
        if(config.execution_mode==='plan')throw new Error('当前是只读计划模式，请先在输入框下方选择“每次确认”再开始。');
        const tasks=rows.map(r=>r.get());
        const ap=activeProfile();
        if(!profileReady(ap))throw new Error('请先在模型管理中连接可用模型。');
        if(isMockProfile(ap))throw new Error('离线体验只模拟对话。请配置支持工具调用的模型后开始并行开发。');
        const prompt='并行开发 '+tasks.length+' 项工作\n'+tasks.map((t,i)=>(i+1)+'. '+t.task+(t.writable_paths.length?'（限 '+t.writable_paths.join('、')+'）':'')).join('\n')+
          '\n子任务已分派，请汇总实际改动、未合并方案和验收结果。不要重复执行或覆盖未接受的方案。';
        $('settingsModal').classList.add('hidden');go.disabled=true;
        await conversation.startWorkers(prompt,tasks);
      }catch(e){note(error,e.message,true);}finally{go.disabled=false;}
    },'btn-solid');
    go.id='startParallel';
    add();add();controls.append(addBtn,go);
    const advanced=node('details','project-advanced');advanced.id='parallelAdvanced';
    const advancedBody=node('div','lz-stack project-advanced-body');
    advancedBody.append(info('每个任务使用独立临时副本，可读写文本，不运行命令。分工会分别调用当前模型，可能产生多次费用。合并到原项目时逐个文件确认。'),list,controls,error);
    advanced.append(node('summary','','手工分派任务与配置角色'),advancedBody);
    el.append(task,advanced);
  }

  async function guard(){
    const box=$('executionControls'), label=$('commandProtectionDesc');
    if (!box||!label)return;
    box.replaceChildren();
    label.textContent='正在读取当前命令环境…';
    try {
      const data=await api('/api/execution');
      if(data.project_id!==activeProjectId) { label.textContent='当前项目已切换，请重新打开设置。';return;}
      const trusted=data.mode==='trusted_local';
      if (config) config.sandbox_mode=data.mode;
      const name=node('span','lz-status lz-guard-label'+(trusted?' trusted':''),(trusted?'兼容模式  ':'系统隔离  ')+data.shell);
      $('btnProjectTools')?.classList.toggle('is-trusted',Boolean(activeProjectId&&trusted));
      label.textContent=trusted?'已全局启用本机兼容模式：新会话、切换项目和重启后都会持续保持，直到你手动切回系统隔离。命令和扩展使用本机账户权限，可访问其他目录和网络。':
        '命令和扩展在受限环境内运行，不能联网。只复制允许的项目文件，部分外部工具链不可用。隔离失败会停止，不自动放开权限。';
      box.append(name);
      const toggle=btn(trusted?'恢复系统隔离':'使用本机兼容模式',async()=>{
        if(!trusted){
          const ok = globalThis.LiziAsk
            ? await globalThis.LiziAsk('开启后将永久保存，新会话、切换项目和重启软件后都会保持，直到你手动恢复系统隔离。命令和外部工具将使用本机账户权限，可读取其他文件、修改系统可写内容并访问网络。', { title: '全局启用本机兼容模式', confirmText: '确认启用', danger: true })
            : confirm('全局启用本机兼容模式？\n开启后将永久保存，新会话、切换项目和重启软件后都会保持，直到你手动恢复系统隔离。命令和外部工具将使用本机账户权限，可读取其他文件、修改系统可写内容并访问网络。');
          if(!ok)return;
        }
        toggle.disabled=true;
        try{
          await api('/api/execution',{mode:trusted?'os_native':'trusted_local',project_id:data.project_id||'',confirm:true});
          await guard();showToast(trusted?'已恢复系统隔离（已保存）':'已全局启用本机兼容模式（已保存）');
        }catch(e){showToast(e.message);}finally{toggle.disabled=false;}
      });
      toggle.id='toggleSandbox';box.append(toggle);
    }catch(e){label.textContent=e.message;}
  }
  return {mount,guard,draw,drawPlan,drawTaskReview,isEvidence:k=>observed.has(k?.type)};
})();

globalThis.LiziContinuity = (() => {
  const render=(sid,info)=>{
    if (!sid||sid!==session.id) return;
    const tl=$('timeline'), inner=tl.querySelector('.timeline-inner');
    if(!inner)return;
    inner.querySelector('.lz-resume')?.remove();
    if (!info || !info.last_event_id || conversation.isStreaming()) return;
    // Once the server supplied a recoverable checkpoint the generic missing
    // result notice is redundant. Keep actual errors, stops and budget limits.
    if (inner.lastElementChild?.matches('.turn-status[data-outcome="disconnected"]')) {
      inner.lastElementChild.remove();
    }
    const projectId=activeProjectId;
    const panel=document.createElement('div');panel.className='lz-resume lz-card';
    panel.setAttribute('role','status');
    const current=()=>sid===session.id && projectId===activeProjectId &&
      !session.loading && panel.isConnected && !conversation.isStreaming();
    const title=document.createElement('strong');title.textContent='可以从上次进度继续';
    const desc=document.createElement('span');desc.textContent=info.message;
    const resume=document.createElement('button');resume.type='button';resume.className='btn-solid';resume.id='resumeInterrupted';
    resume.textContent=info.read_only?'继续只读核对':'从断点继续';
    resume.onclick=async()=>{
      if(resume.disabled||!current())return;
      resume.disabled=true;
      try {
        if(info.uncertain){
          const message='上次操作缺少确认结果。继续时只会读取现状，不会重新执行那次写入或命令。';
          const ok = globalThis.LiziAsk
            ? await globalThis.LiziAsk(message, { title: '只读核查确认' }) : confirm(message);
          if(!ok)return;
        }
        if (current()) await conversation.continueFrom(info.last_event_id);
      } finally {
        if (panel.isConnected) resume.disabled=false;
      }
    };
    panel.append(title,desc,resume);inner.append(panel);
    tl.scrollTop=tl.scrollHeight;
  };
  async function refresh(sid) {
    if (sid!==session.id||conversation.isStreaming()) return;
    const last=session.events.findLast?.(e=>e.kind?.type==='turn_completed')?.kind;
    if(last && ['verified','unverified','verification_failed'].includes(last.status) &&
        session.events.at(-1)?.kind?.type==='turn_completed')return;
    const projectId=activeProjectId, events=session.events, latest=events.at(-1)?.event_id;
    try {
      const res=await fetch('/api/sessions/'+encodeURIComponent(sid)+'/events?project_id='+encodeURIComponent(projectId||''),{cache:'no-store'});
      if (!res.ok) return;
      const data=await res.json();
      if(data.session_id===sid && !data.running && sid===session.id && !session.loading &&
          activeProjectId===projectId && session.events===events && latest===events.at(-1)?.event_id) {
        render(sid,data.interruption);
      }
    }catch{ /* Reopening history shows the last durable record. */ }
  }
  return {render,refresh};
})();
