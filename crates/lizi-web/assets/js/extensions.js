// The extension manager is project-scoped. Manifests are data, never executable code.
globalThis.LiziExtensions = (() => {
  const mounted = new WeakMap();
  const node = (tag, cls = '', text = '') => {
    const el = document.createElement(tag);
    if (cls) el.className = cls;
    if (text) el.textContent = text;
    return el;
  };
  const button = (label, action, cls = 'btn-outline btn-xs') => {
    const el = node('button', cls, label); el.type = 'button';
    el.addEventListener('click', action); return el;
  };
  const sourceName = source => source === 'bundled_example' ? '随应用提供的 SDK 示例' : '本地 JSON（发布者自行声明）';
  const describe = (tag, label, body) => {
    const el = node(tag, 'lx-field');
    el.append(node('strong', '', label), node('div', '', body)); return el;
  };
  async function api(url, data) {
    const res = await fetch(url, data === undefined ? {cache:'no-store'} : {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(data)});
    const result = await res.json().catch(() => null);
    if (!res.ok || !result) throw new Error(result?.error || '读取扩展失败，请刷新后重试。');
    return result;
  }
  function manifestDetails(manifest, source) {
    const el = node('div', 'lx-details');
    el.append(describe('div','来源',sourceName(source)), describe('div','发布者',manifest.publisher), describe('div','说明',manifest.description));
    for (const skill of manifest.skills) {
      const item = node('details', 'lx-entry');
      item.open = true;
      item.append(node('summary','',`技能 ${skill.name} (${skill.id})`), node('p','',skill.description));
      if (skill.parameters.length) item.append(describe('div','输入参数',skill.parameters.map(p => p.name + ' — ' + p.description).join('\n')));
      item.append(describe('div','工具引用',skill.tool_refs.join('、') || '无'), node('pre','lx-template',skill.template));
      el.append(item);
    }
    for (const preset of manifest.agent_presets) {
      const item = node('details', 'lx-entry');
      item.open = true;
      item.append(node('summary','',`Agent 预设 ${preset.name} (${preset.id})`), describe('div','角色',preset.role), describe('div','运行限制',preset.read_only ? '固定只读规划' : '沿用当前执行权限'), node('pre','lx-template',preset.instructions));
      el.append(item);
    }
    return el;
  }

  async function mount(root,{projectId}={}) {
    const token = Symbol(); mounted.set(root,token);
    root.replaceChildren();
    const current = () => mounted.get(root) === token;
    if (!projectId) {
      root.append(node('p','lx-help','打开本地项目后，可以安装、管理扩展和使用 Agent 预设。'));
      return;
    }
    const url = '/api/projects/'+encodeURIComponent(projectId)+'/extensions';
    const section=node('section','lx-manager');
    const heading=node('div','lx-row');
    heading.append(node('h3','','项目扩展'), button('刷新',load));
    const msg=node('p','lx-help','正在读取…'); msg.setAttribute('role','status');
    const selected=node('div','lx-selected');
    const catalogue=node('div','lx-stack');
    const importBox=node('div','lx-card lx-stack');
    section.append(heading,msg,selected,catalogue,importBox); root.append(section);
    let snapshot=null, example='', pending=false;
    function status(text, error=false) { if(current()) { msg.className=error?'lx-error':'lx-help';msg.textContent=text; } }
    function setPending(value) {
      pending=value;
      section.querySelectorAll('button, input, select, textarea').forEach(el=>{el.disabled=value;});
    }
    async function load() {
      if (pending) return;
      status('正在读取…'); setPending(true);
      try {
        const result=await api(url);
        if (!current()) return;
        snapshot=result.state;example=result.example;render();status('');
      } catch(e) { status(e.message,true); }
      finally { if(current())setPending(false); }
    }
    async function manage(action, revision, confirmation) {
      if(pending || !snapshot || !current())return false;
      if (confirmation) {
        const ok = globalThis.LiziAsk
          ? await globalThis.LiziAsk(confirmation, { title: '确认操作', danger: /删除|卸载|移除/.test(confirmation) })
          : window.confirm(confirmation);
        if (!ok) return false;
      }
      setPending(true);status('正在保存…');
      try {
        const result=await api(url+'/manage',{revision,confirmed:true,action});
        if(!current())return false;
        snapshot=result.state; render();status('已保存。'); return true;
      } catch(e) { status(e.message,true);return false; }
      finally { if(current())setPending(false); }
    }
    const act = (action, confirmation) => manage(action,snapshot.revision,confirmation);
    function render() {
      selected.replaceChildren();catalogue.replaceChildren();
      const selection=snapshot.selected_preset;
      const selectionPlugin=selection&&snapshot.plugins[selection.plugin_id];
      const selectionManifest=selectionPlugin?.versions.find(v=>v.manifest.version===selection.version)?.manifest;
      const selectionPreset=selectionManifest?.agent_presets.find(p=>p.id===selection.preset_id);
      selected.append(node('strong','','当前 Agent 预设'),node('div','',selectionPreset?`${selectionPreset.name} · ${selectionManifest.name} ${selection.version}${selectionPreset.read_only?' · 只读规划':''}`:'默认栗子 Agent'));
      if(selection)selected.append(button('恢复默认',()=>act({action:'select_preset',selection:null},'恢复当前项目默认 Agent？')));
      const plugins=Object.entries(snapshot.plugins);
      if(!plugins.length) catalogue.append(node('p','lx-help','当前项目尚未安装扩展。可以导入 SDK 示例或已审查的 JSON 清单。'));
      for(const [id,plugin] of plugins) {
        const item=plugin.versions.find(v=>v.manifest.version===plugin.active_version);
        if(!item) continue;
        const m=item.manifest;
        const card=node('article','lx-card lx-stack');
        const title=node('div','lx-row');
        title.append(node('strong','',`${m.name}  v${m.version}`),node('span','lx-status '+(plugin.enabled?'lx-active':''),plugin.enabled?'已启用':'已停用'));
        card.append(title,node('div','lx-help',`${id} · ${sourceName(item.source)}`));
        const details=node('details','lx-manifest');
        details.append(node('summary','','查看完整清单'),manifestDetails(m,item.source));card.append(details);
        const actions=node('div','lx-actions');
        actions.append(button(plugin.enabled?'停用':'启用',()=>act({action:plugin.enabled?'disable':'enable',plugin_id:id}, plugin.enabled?`停用 ${m.name}？其技能与预设将不再使用。`:`确认启用 ${m.name} ${m.version}？内容可能发送给当前模型；工具调用仍遵循项目权限。`)));
        actions.append(button('卸载',()=>act({action:'uninstall',plugin_id:id},`卸载 ${m.name} 及全部保留版本？`)));
        card.append(actions);
        const oldVersions=plugin.versions.filter(v=>v.manifest.version!==m.version);
        if(oldVersions.length) {
          const row=node('div','lx-actions'),select=node('select'); select.setAttribute('aria-label',`${m.name} 历史版本`);
          oldVersions.forEach(v=>select.add(new Option(v.manifest.version,v.manifest.version)));
          const showOld=()=>{ historyDetails.replaceChildren(manifestDetails(oldVersions.find(v=>v.manifest.version===select.value).manifest,oldVersions.find(v=>v.manifest.version===select.value).source)); };
          const historyDetails=node('div','lx-history');select.addEventListener('change',showOld);showOld();
          const history=node('details','lx-manifest');history.append(node('summary','','历史版本与回滚'),row,historyDetails);
          row.append(select,button('切换版本',()=>act({action:'rollback',plugin_id:id,version:select.value},`切换 ${m.name} 至 ${select.value}？切换后须重新启用。`)));
          card.append(history);
        }
        if(plugin.enabled&&m.agent_presets.length) {
          const row=node('div','lx-stack');row.append(node('strong','','Agent 预设'));
          m.agent_presets.forEach(p=>{
            const choice=node('div','lx-row'),isSelected=selection?.plugin_id===id&&selection?.version===m.version&&selection?.preset_id===p.id;
            choice.append(node('span','',p.name+(p.read_only?' · 只读':'')),isSelected?node('span','lx-status lx-active','正在使用'):button('选择',()=>act({action:'select_preset',selection:{plugin_id:id,version:m.version,preset_id:p.id}},`在当前项目使用 ${p.name}？${p.read_only?'后续对话固定使用只读规划。':'后续对话沿用当前执行权限。'}`)));
            row.append(choice);
          });card.append(row);
        }
        catalogue.append(card);
      }
      renderImport();
    }
    function renderImport() {
      importBox.replaceChildren();
      importBox.append(node('strong','','导入扩展清单'),node('div','lx-help','粘贴 SDK JSON，可使用同一 ID 的更高版本更新。请先检查发布者、技能模板、预设和工具引用。'));
      const editor=node('textarea','lx-editor'); editor.rows=8;editor.placeholder='粘贴 lizi-extension.json 内容';editor.setAttribute('aria-label','扩展 JSON 清单');editor.spellcheck=false;
      const tools=node('div','lx-actions'),preview=node('div','lx-stack');
      const input=node('input');input.type='file';input.accept='.json,application/json';input.setAttribute('aria-label','选择扩展 JSON 文件');
      const show=async(source)=>{
        if(pending||!current())return;
        preview.replaceChildren();setPending(true);status('正在验证清单…');
        try {
          const result=await api(url+'/preview',{manifest:editor.value,source});
          if(!current())return;
          const review=node('div','lx-card lx-stack');
          review.append(node('strong','',`${result.update?'更新':'安装'}预览 · ${result.manifest.name} ${result.manifest.version}`),manifestDetails(result.manifest,result.source),node('p','lx-help','确认后清单保存到当前项目，扩展初始为停用状态。'));
          review.append(button(result.update?'确认更新':'确认安装',()=>manage({action:'install',manifest:result.manifest,source:result.source},result.revision),'btn-primary'));
          preview.replaceChildren(review);status('清单验证通过，请检查后确认。');
        } catch(e) { status(e.message,true); }
        finally { if(current())setPending(false); }
      };
      editor.addEventListener('input',()=>preview.replaceChildren());
      input.addEventListener('change',async()=>{
        const file=input.files?.[0];if(!file)return;
        preview.replaceChildren();
        if(file.size>64*1024 || !file.name.endsWith('.json')) {status('请选择不大于 64 KiB 的 JSON 清单。',true);return;}
        try {const raw=await file.text();if(current())editor.value=raw;} catch(e){status(e.message,true);}
      });
      tools.append(button('加载 SDK 示例',()=>{editor.value=example;show('bundled_example');}),button('验证本地清单',()=>show('local_manifest')));
      importBox.append(editor,input,tools,preview);
    }
    await load();
  }
  return {mount};
})();
