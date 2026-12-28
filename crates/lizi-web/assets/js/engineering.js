(() => {
  const operations = [['search','符号搜索'],['definition','定义'],['references','引用'],['calls','调用关系'],['impact','影响分析']];
  const node = (tag, text, className) => {
    const element = document.createElement(tag);
    if (text) element.textContent = text;
    if (className) element.className = className;
    return element;
  };
  async function post(path, body) {
    const response = await fetch(`/api/engineering/${path}`, {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
    const data = await response.json();
    if (!response.ok) throw new Error(data.error || `请求失败 (${response.status})`);
    return data;
  }
  function locationText(location) {
    return location ? `${location.path}:${location.line}:${location.column}` : '';
  }
  function mount(root, options = {}) {
    const projectId = options.projectId;
    root.replaceChildren();
    const panel = node('section', '', 'engineering-panel');
    root.append(panel);
    if (!projectId) {
      panel.append(node('p','请先打开一个项目文件夹。','engineering-status'));
      return;
    }
    const header = node('div','','engineering-header');
    const title = node('h2','工程索引');
    const refresh = node('button','刷新索引','engineering-button');
    header.append(title,refresh);
    const coverage = node('div','加载项目索引…','engineering-coverage');
    const form = node('form','','engineering-form');
    const mode = node('select');
    mode.setAttribute('aria-label','查询类型');
    for (const [value,label] of operations) { const option = node('option',label); option.value=value; mode.append(option); }
    const input = node('input'); input.placeholder='输入函数、类型或符号名称'; input.setAttribute('aria-label','符号名称'); input.maxLength = 256;
    const search = node('button','查询','engineering-button primary'); search.type='submit';
    form.append(mode,input,search);
    const status = node('p','','engineering-status'); status.setAttribute('role','status');
    const results = node('div','','engineering-results');
    panel.append(header,coverage,form,status,results);
    let generation = 0;
    function row(item, label) {
      const article = node('article','','engineering-result');
      article.append(node('div', label, 'engineering-result-title'));
      const loc = locationText(item.location);
      if (loc) {
        const footer = node('div','','engineering-result-footer');
        footer.append(node('code', loc));
        const copy = node('button','复制位置','engineering-link');
        copy.addEventListener('click', async () => {
          try { await navigator.clipboard.writeText(loc); status.textContent = '已复制位置。'; }
          catch (_) { status.textContent = loc; }
        });
        footer.append(copy);
        if (typeof options.onDraft === 'function') {
          const ask = node('button','在聊天中分析','engineering-link');
          ask.addEventListener('click', () => options.onDraft(`请结合项目分析 ${label}（${loc}），核对实现及相关调用。`));
          footer.append(ask);
        }
        article.append(footer);
      }
      return article;
    }
    function group(label, entries, total, render) {
      const section = node('section','','engineering-group');
      section.append(node('h3',`${label}（${total ?? entries.length}）`));
      if (!entries.length) section.append(node('p','没有找到相关候选。','engineering-empty'));
      entries.forEach(item => section.append(render(item)));
      if (total > entries.length) section.append(node('p',`已展示前 ${entries.length} 项。`,'engineering-empty'));
      results.append(section);
    }
    function display(result) {
      const c=result.coverage, d=result.data;
      coverage.replaceChildren();
      coverage.append(node('strong',`${c.files} 个文件 · ${c.symbols} 个符号 · ${c.calls} 个调用`));
      coverage.append(node('span',`本次解析 ${c.refresh.parsed} · 复用 ${c.refresh.reused} · 移除 ${c.refresh.removed} · ${c.refresh.elapsed_ms} ms`));
      if(c.refresh.limited || c.truncated_files || c.syntax_error_files || c.refresh.skipped || c.refresh.access_errors) {
        coverage.append(node('span',`覆盖状态：${c.refresh.limited?'达到资源上限；':''}语法错误 ${c.syntax_error_files}，部分索引 ${c.truncated_files}，跳过 ${c.refresh.skipped}，访问错误 ${c.refresh.access_errors}`));
      }
      results.replaceChildren();
      if(result.operation==='index') { status.textContent='索引已刷新。'; return; }
      status.textContent=result.note;
      if(d.symbols || d.definitions) group(d.definitions?'定义候选':'符号声明',d.symbols||d.definitions,d.total,s=>row(s,`${s.qualified_name} · ${s.kind} · ${s.language}`));
      if(d.references) group('引用候选',d.references,d.total,r=>row(r,`${r.name}${r.enclosing_symbol?` · ${r.enclosing_symbol}`:''}`));
      if(d.incoming) {
        const call = c=>row(c,`${c.caller||'文件级调用'} → ${c.callee}`);
        group('传入调用',d.incoming,d.incoming_total,call); group('传出调用',d.outgoing,d.outgoing_total,call);
      }
      if(d.call_paths) {
        group('潜在受影响文件',d.affected_files,d.affected_files.length,p=>node('code',p,'engineering-file'));
        group('潜在调用链',d.call_paths,d.call_paths.length,p=>row(p.call,`第 ${p.depth} 层 · ${p.call.caller||'文件级调用'} → ${p.call.callee}`));
        if(d.limited) results.append(node('p','达到显示上限。','engineering-empty'));
      }
    }
    async function run(operation, value = '', force = false) {
      const current = ++generation;
      refresh.disabled = true; search.disabled = true;
      status.textContent = '正在查询当前项目…';
      try {
        const data = await post('query',{project_id:projectId,request:{operation,query:value,force,limit:80}});
        if(current!==generation || !panel.isConnected || data.project_id!==projectId) return;
        display(data.result);
      } catch (error) {
        if(current===generation && panel.isConnected) status.textContent=error.message;
      } finally {
        if(current===generation) { refresh.disabled=false; search.disabled=false; }
      }
    }
    form.addEventListener('submit',event=>{event.preventDefault(); const q=input.value.trim(); if(q) run(mode.value,q); else status.textContent='请输入符号名称。';});
    refresh.addEventListener('click',()=>run('index','',true));
    run('index');
  }
  async function takeDraft({projectId,onDraft,onError}={}) {
    const url=new URL(location.href), id=url.searchParams.get('liziDraft'), expected=url.searchParams.get('projectId');
    if (!id) return;
    const fail = message => { if(typeof onError==='function') onError(message); else (globalThis.LiziToast || console.warn)(message); };
    if(!projectId || expected !== projectId || typeof onDraft !== 'function') { fail('编辑器草稿属于其他项目，请切换到对应项目后重新打开链接。'); return; }
    try {
      const data=await post('drafts/take',{project_id:projectId,draft_id:id});
      if(data.project_id !== projectId) throw new Error('项目已变化，请重新创建草稿。');
      url.searchParams.delete('liziDraft'); url.searchParams.delete('projectId'); history.replaceState(history.state,'',url);
      onDraft(data.prompt);
    } catch (error) { fail(error.message); }
  }
  globalThis.LiziEngineering={mount,takeDraft};
})();
