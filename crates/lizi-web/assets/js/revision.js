// Word revision requests and generated documents are bound to this dialog.
globalThis.LiziRevision = (() => {
  const MAX = 16 * 1024 * 1024;
  const MAX_HISTORY = 3;
  const SAMPLE_NAME = '摄影工作坊.docx';
  const SAMPLE_PROMPT = '把工作坊改到6月21日，下午2点开始，限16人。学费和我刚改的简介别动。再给我一条发群里的通知，先别发。';
  const MIME = 'application/vnd.openxmlformats-officedocument.wordprocessingml.document';
  const str = v => typeof v === 'string' ? v : '';
  const id = v => String(v ?? '');
  const kinds = {change:'修改',protect:'保留',notice:'通知',question:'待确认'};
  let active = null;
  function close() { active?.dispose(); }
  function encode(bytes) {
    let s = '';
    for (let i = 0; i < bytes.length; i += 32768) s += String.fromCharCode(...bytes.subarray(i,i+32768));
    return btoa(s);
  }
  function decode(s) {
    if (typeof s !== 'string' || !s.length || s.length > Math.ceil(MAX/3)*4) throw Error('文件回执超限或缺失，请重新预览。');
    const v = atob(s);
    if (!v.length || v.length > MAX) throw Error('文件回执大小有误。');
    const bytes = new Uint8Array(v.length);
    for (let i=0;i<bytes.length;i++) bytes[i]=v.charCodeAt(i);
    return bytes;
  }
  async function hash(bytes) {
    if (!globalThis.crypto?.subtle) throw Error('当前环境无法校验文件，请从栗子重新打开。');
    return [...new Uint8Array(await crypto.subtle.digest('SHA-256',bytes))].map(n=>n.toString(16).padStart(2,'0')).join('');
  }
  async function reread(file) {
    try {
      const bytes = new Uint8Array(await file.arrayBuffer());
      if (!bytes.length || bytes.length > MAX) throw Error();
      return bytes;
    } catch { throw Error('原稿无法重新读取，可能已经改变或移走，请重新选择。'); }
  }
  function save(bytes,name,mime) {
    const url = URL.createObjectURL(new Blob([bytes],{type:mime}));
    const a = document.createElement('a'); a.href=url; a.download=name; a.hidden=true;
    document.body.append(a);
    try { a.click(); } finally { a.remove(); setTimeout(()=>URL.revokeObjectURL(url),30000); }
  }
  function stem(name) {
    return ([...name.replace(/\.docx$/i,'').replace(/[\\/:*?"<>|\u0000-\u001f]/g,'_')].slice(0,80).join('').trim() || '文档')+'-修订';
  }
  function position(item) {
    const table = /^t(\d+)r(\d+)c(\d+)p(\d+)$/.exec(str(item.id));
    if (table) return `表格 ${table[1]} · 第 ${table[2]} 行 / 第 ${table[3]} 列 · 第 ${table[4]} 段`;
    const para = /^p(\d+)$/.exec(str(item.id));
    if (para) return `正文第 ${para[1]} 段`;
    return item.paragraphs.length ? '段落 '+item.paragraphs.join('、') : '';
  }
  function report(p) {
    return ['Word 改稿 · 修改说明','原稿：'+p.name,'要求：'+p.instruction,'来源 SHA-256：'+p.sourceHash,'副本 SHA-256：'+p.outputHash,'',
      ...p.items.flatMap((v,i)=>[(i+1)+'. '+kinds[v.kind]+' · '+(position(v)||v.label),'原文：'+str(v.before),'候选：'+str(v.after),'依据：'+str(v.reason),'']),
      ...(p.notice?['通知草稿（未发送）',p.notice,'']:[]),...p.limitations,'本机已生成可下载副本，请在 Word 中核对最终版式。'].join('\r\n');
  }

  const TEMPLATE = `
    <div class="revision-shell">
      <header class="revision-header">
        <div><h2 id="revisionTitle">Word 改稿</h2><p>选择文档，用自己的话交代怎么改，核对后下载新稿。</p></div>
        <button id="revisionClose" type="button" class="revision-close" aria-label="关闭 Word 改稿">×</button>
      </header>
      <div class="revision-body">
        <section class="revision-inputs" aria-label="原稿与要求">
          <div class="revision-label-row"><label for="revisionFile">本次原稿</label><button id="revisionExample" type="button" class="revision-text-btn">试用示例</button></div>
          <input id="revisionFile" type="file" accept=".docx,application/vnd.openxmlformats-officedocument.wordprocessingml.document" class="revision-file-input">
          <button type="button" class="revision-file-card" aria-label="选择 Word 原稿">
            <span class="revision-doc-icon" aria-hidden="true">W</span>
            <span class="revision-file-copy"><strong id="revisionFileName">选择原稿或拖入文件</strong><span id="revisionFileInfo">Word 文档（.docx），最大 16 MiB</span></span>
            <span class="revision-file-action">选择文件</span>
          </button>
          <button type="button" id="revisionDownloadSample" class="revision-text-btn" hidden>下载示例原稿</button>
          <label for="revisionInstruction" class="revision-instruction-label">希望怎么改？</label>
          <textarea id="revisionInstruction" rows="6" maxlength="4000" placeholder="例如：把开课日期改到 6 月 21 日，学费和简介保留。再准备一条群通知，先别发。"></textarea>
          <p class="revision-hint" id="revisionPrivacy"></p>
          <div class="revision-actions">
            <button type="button" id="revisionPreview" class="btn-solid">预览修改</button>
            <button type="button" id="revisionCancel" class="revision-text-btn" hidden>取消预览</button>
          </div>
          <div class="revision-next" id="revisionNext" hidden>
            <p class="revision-hint">可基于当前新稿继续修改；如果已在 Word 中手改，直接拖入手改后的文件。</p>
            <div class="revision-actions">
              <button type="button" id="revisionContinue" class="btn-outline" hidden>继续改稿</button>
              <button type="button" id="revisionUndo" class="revision-text-btn" hidden>撤销本次修改</button>
            </div>
          </div>
        </section>
        <section id="revisionResult" class="revision-results" aria-labelledby="revisionResultTitle">
          <header class="revision-result-header"><h3 id="revisionResultTitle">修改预览</h3><span id="revisionCounts"></span></header>
          <p id="revisionStatus" class="revision-status" role="status" aria-live="polite">选择原稿、填写要求后即可预览。</p>
          <div id="revisionProtection" class="revision-protection" hidden></div>
          <div id="revisionItems" class="revision-result-list"></div>
          <div id="revisionNotice" class="revision-notice" hidden>
            <div class="revision-label-row"><h4>通知草稿 · 未发送</h4><button type="button" id="revisionCopyNotice" class="btn-outline">复制通知</button></div>
            <textarea readonly rows="3" id="revisionNoticeText" aria-label="通知草稿"></textarea>
          </div>
          <div class="revision-limitations" hidden><h4>核对范围</h4><ul></ul></div>
          <details class="revision-report" hidden><summary>修改说明</summary><textarea readonly rows="6" id="revisionSummary" aria-label="修改说明"></textarea><div class="revision-actions"><button type="button" id="revisionCopySummary" class="revision-text-btn">复制说明</button><button type="button" id="revisionDownloadDescription" class="revision-text-btn">下载说明</button></div></details>
        </section>
      </div>
      <footer class="revision-footer">
        <p id="revisionSaveHint">预览就绪后可下载新的 Word 文件。</p>
        <div class="revision-footer-actions">
          <button type="button" id="revisionDownload" class="btn-solid" disabled>下载修订副本</button>
        </div>
      </footer>
    </div>`;

  async function validate(data, snapshot) {
    if (!data || typeof data.ready !== 'boolean' || data.assisted !== true || !Array.isArray(data.limitations) ||
        data.limitations.some(x=>typeof x !== 'string') || !Array.isArray(data.items) ||
        !data.items.length || data.items.length > 8193) throw Error('预览回执不完整，请重新预览。');
    const expected = /^[a-f0-9]{64}$/i;
    if (!expected.test(str(data.source_sha256))) throw Error('原稿校验值缺失。');
    const sourceHash = data.source_sha256.toLowerCase();
    const sampleBytes = snapshot.sample ? decode(data.sample_base64) : null;
    if ((snapshot.sample ? await hash(sampleBytes) : snapshot.sourceHash) !== sourceHash) {
      throw Error('预览回执对应的原稿不同，请重新选择文件。');
    }
    const items = data.items.map(v=>{
      if (!v || !Object.hasOwn(kinds,v.kind) || !str(v.label).trim() ||
          !['ready','unchanged','blocked'].includes(v.status) || !Array.isArray(v.paragraphs) ||
          v.paragraphs.some(x=>!Number.isSafeInteger(x)||x<1)) throw Error('核对项目格式有误。');
      return v;
    });
    const notice = str(data.notice);
    let output = null, outputHash = '';
    if (data.ready) {
      if (data.status !== 'verified' || data.checks?.ok !== true || items.some(v=>v.status==='blocked'||v.kind==='protect'&&v.status!=='unchanged') ||
          !items.some(v=>v.kind==='change'&&v.status==='ready') || items.some(v=>v.kind==='notice') && !notice.trim()) {
        throw Error('修订副本尚未通过核对，暂不能下载。');
      }
      output = decode(data.output_base64);
      outputHash = await hash(output);
      if (!expected.test(str(data.output_sha256)) || outputHash!==data.output_sha256.toLowerCase() || outputHash===sourceHash) throw Error('修订副本校验值不同，请重新预览。');
    }
    return {...snapshot,ready:data.ready,sourceHash,originHash:snapshot.originHash||sourceHash,sampleBytes,items,notice,output,outputHash,limitations:data.limitations};
  }

  function open(options = {}) {
    close();
    const initial = {project:id(options.projectId),profile:id(options.profileId),binding:id(options.binding)};
    const getter = (key,fn) => typeof options[fn] === 'function' ? options[fn] : ()=>initial[key];
    const getProject = getter('project','getProjectId'), getProfile = getter('profile','getProfileId'), getBinding = getter('binding','getBinding');
    const modelLabel = str(options.modelLabel).trim(), canAssist = Boolean(modelLabel && initial.binding);
    const previousFocus = document.activeElement;
    const dialog = document.createElement('dialog');
    dialog.id = 'revisionDialog';
    dialog.className = 'revision-dialog';
    dialog.setAttribute('aria-labelledby','revisionTitle');
    dialog.innerHTML = TEMPLATE;
    const $ = name => dialog.querySelector('#revision'+name);
    const fileCard=dialog.querySelector('.revision-file-card');
    const limitations=dialog.querySelector('.revision-limitations'), reportBox=dialog.querySelector('.revision-report');
    let file=null, sample=false, base=null, result=null, generation=0, busy=false, stale=false, disposed=false, operation=null, timer=null;
    const history=[];
    const alive=()=>!disposed && dialog.isConnected && dialog.open && active?.dialog===dialog;
    const ready=()=>Boolean(result?.ready);
    function status(message,tone='') {
      $('Status').textContent=message;
      $('Status').dataset.tone=tone;
    }
    function sync() {
      const validPrompt=Boolean($('Instruction').value.trim()) && $('Instruction').value.length<=4000;
      const canPreview=!busy&&!stale&&canAssist&&(sample||file||base)&&validPrompt;
      const exportable=!stale&&!busy&&ready();
      fileCard.disabled=stale;
      $('File').disabled=stale;
      $('Instruction').disabled=stale;
      $('Example').disabled=stale;
      $('Preview').disabled=!canPreview;
      $('Cancel').hidden=!busy||!operation;
      $('DownloadSample').hidden=!(result?.ready&&result.sampleBytes);
      for (const key of ['Download','DownloadSample','CopySummary','DownloadDescription','CopyNotice','Continue']) $(key).disabled=!exportable;
      $('Continue').hidden=!result?.ready;
      $('Undo').hidden=!(result||history.length);
      $('Undo').disabled=stale||busy;
      $('Undo').textContent=result?'撤销本次修改':'返回上一次预览';
      $('Next').hidden=$('Continue').hidden&&$('Undo').hidden;
      $('SaveHint').textContent=result?.ready ? '已生成独立副本，原稿保留。' : '预览通过后可下载新的 Word 文件。';
      $('Privacy').textContent=canAssist ? '预览时需授权当前模型（'+modelLabel+'）处理文档正文与表格全文。' : '请先连接支持工具调用的模型，然后重新打开 Word 改稿。';
    }
    function clearResult() {
      result=null;
      $('Items').replaceChildren();
      $('Counts').textContent='';
      $('Protection').hidden=true;
      $('Protection').textContent='';
      delete $('Protection').dataset.tone;
      delete $('Protection').dataset.registered;
      $('Notice').hidden=true;
      $('NoticeText').value='';
      reportBox.hidden=true;
      reportBox.open=false;
      $('Summary').value='';
      limitations.hidden=true;
      limitations.querySelector('ul').replaceChildren();
    }
    function invalidate(message,tone='') {
      generation++;
      operation?.abort();
      operation=null;
      busy=false;
      clearResult();
      status(message,tone);
      sync();
    }
    function contextCurrent() {
      if (!alive()) return false;
      let same=false;
      try {
        same=id(getProject())===initial.project&&id(getProfile())===initial.profile&&id(getBinding())===initial.binding;
      } catch {}
      if (!same&&!stale) {
        stale=true;
        history.length=0;base=null;
        invalidate('项目或当前模型已切换，旧预览已失效。请关闭后重新打开 Word 改稿。','warning');
      }
      return !stale;
    }
    const current=token=>contextCurrent()&&token===generation;
    function fileDisplay(name,info,selected) {
      $('FileName').textContent=name;
      $('FileInfo').textContent=info;
      fileCard.classList.toggle('is-selected',selected);
      fileCard.querySelector('.revision-file-action').textContent=selected?'更换':'选择文件';
    }
    function displaySource() {
      if (base) fileDisplay(stem(base.name)+'.docx','第 '+base.round+' 轮已核对稿 · 继续修改',true);
      else if (sample) fileDisplay(SAMPLE_NAME,'试用原稿 · 本机生成',true);
      else if (file) fileDisplay(file.name,(file.size/1024).toFixed(1)+' KiB · 原稿仅供读取',true);
      else fileDisplay('选择原稿或拖入文件','Word 文档（.docx），最大 16 MiB',false);
      $('Example').setAttribute('aria-pressed',String(sample&&!base));
    }
    function selectFile(v) {
      file=null;sample=false;base=null;history.length=0;$('File').value='';
      if (!v || !/\.docx$/i.test(str(v.name)) || [...v.name].length>255 || /[\\/:*?"<>|\u0000-\u001f]/.test(v.name)) {
        displaySource();invalidate('请选择一个文件名有效的 .docx 文档。','warning');return;
      }
      if (!v.size||v.size>MAX||typeof v.arrayBuffer!=='function') {
        displaySource();invalidate('请选择非空且不超过 16 MiB 的 Word 文档。','warning');return;
      }
      file=v;displaySource();
      const tooLong=$('Instruction').value.length>4000;
      invalidate(tooLong?'原稿已选中。修改要求超过 4000 个字符，请精简后预览。':'原稿已选中。填写要求后即可预览。',tooLong?'warning':'');
    }
    function render(p) {
      const changes=p.items.filter(v=>v.kind==='change');
      const protectedItems=p.items.filter(v=>v.kind==='protect'&&v.status==='unchanged');
      const blocked=p.items.filter(v=>v.status==='blocked').length;
      $('Counts').textContent=p.ready?changes.length+' 处修改 · '+protectedItems.length+' 项保留':blocked+' 项待确认';
      $('Protection').hidden=false;
      $('Protection').dataset.tone=p.ready&&protectedItems.length?'success':'neutral';
      $('Protection').dataset.registered=String(protectedItems.length);
      $('Protection').textContent=p.ready
        ? protectedItems.length?'已核对 '+protectedItems.length+' 项登记保护内容，均保持不变。':'本轮未登记明确保护项，请核对需保留内容。'
        : '本轮尚未通过核对，保护状态未确认。';
      $('Items').replaceChildren();
      for (const item of p.items) {
        if (item.kind==='notice') continue;
        const card=document.createElement('div');
        card.className='revision-item';
        card.dataset.status=item.status;card.dataset.kind=item.kind;
        const head=document.createElement('div');head.className='revision-item-head';
        const title=document.createElement('strong');title.textContent=position(item)||item.label;
        const badge=document.createElement('span');badge.className='revision-item-status';
        badge.textContent=item.status==='blocked'?'待确认':item.kind==='protect'||item.status==='unchanged'?'已保留':'已修改';
        head.append(title,badge);card.append(head);
        function line(label,value,className) {
          const row=document.createElement('div');row.className=className;
          const key=document.createElement('span');key.className='revision-diff-label';key.textContent=label;
          const content=document.createElement('p');content.textContent=value||'（空）';
          row.append(key,content);card.append(row);
        }
        if (item.kind==='change') {
          line('修改前',str(item.before),'revision-diff revision-before');
          line('修改后',str(item.after),'revision-diff revision-after');
        } else if (item.kind==='protect') {
          line('保留内容',str(item.before),'revision-diff revision-kept');
        } else if (item.reason) {
          const reason=document.createElement('p');reason.className='revision-reason';reason.textContent=str(item.reason);card.append(reason);
        }
        $('Items').append(card);
      }
      $('Notice').hidden=!(p.ready&&p.notice);
      $('NoticeText').value=p.ready?p.notice:'';
      limitations.hidden=!p.limitations.length;
      const list=limitations.querySelector('ul');list.replaceChildren();
      for (const message of p.limitations) {
        const li=document.createElement('li');li.textContent=message;list.append(li);
      }
      reportBox.hidden=!p.ready;
      $('Summary').value=p.ready?report(p):'';
      status(p.ready?'新稿已生成并通过核对。请查看改动内容，确认后下载。':'这次还需要确认或补充要求，暂不能下载。',p.ready?'success':'warning');
      sync();
    }

    // Every continuation stays tied to the exact external file selected by the user.
    async function assertOrigin(expected) {
      if (file && await hash(await reread(file))!==expected) throw Error('原稿已有变化，旧预览已失效。请重新选择文件并预览。');
    }
    async function preview() {
      if (!contextCurrent()||busy||!(file||sample||base)||!canAssist) return;
      const instruction=$('Instruction').value.trim();
      if (!instruction||instruction.length>4000) {
        status('请填写修改要求，最多 4000 个字符。','warning');return;
      }
      invalidate('正在准备原稿…');
      const token=generation,controller=new AbortController();
      operation=controller;busy=true;sync();
      try {
        const message='是否允许当前模型（'+modelLabel+'）接收本轮要求、文档正文和表格全文，修改副本并对完整文档进行语义复核？本轮可能产生多次模型调用费用。';
        const approved=typeof globalThis.LiziConfirm==='function'
          ? await globalThis.LiziConfirm({title:'确认使用当前模型',message,confirmText:'同意并预览',cancelText:'取消'})
          : window.confirm(message);
        if (!current(token)) return;
        if (!approved) {status('已取消，本轮未向模型发送文档。');return;}
        const isSample=sample&&!base;
        const name=base?.name||(isSample?SAMPLE_NAME:file.name);
        const bytes=base?base.bytes:isSample?null:await reread(file);
        const sourceHash=isSample?null:await hash(bytes);
        if (base) {
          if (sourceHash!==base.hash) throw Error('上轮新稿校验失败，请重新选择文件。');
          await assertOrigin(base.originHash);
        }
        if (!current(token)) return;
        const snapshot={name,instruction,sample:isSample,sourceHash,originHash:base?.originHash,round:(base?.round||0)+1};
        status('正在修改文档并复核实际差异，请稍候…');
        options.onPreviewConfirmed?.(isSample?null:file);
        if (!current(token)) return;
        let response;
        try {
          response=await fetch('/api/revision/preview',{
            method:'POST',headers:{'Content-Type':'application/json'},cache:'no-store',signal:controller.signal,
            body:JSON.stringify({project_id:initial.project,name,content_base64:isSample?'':encode(bytes),instruction,sample:isSample,assist:true,binding:initial.binding}),
          });
        } catch {
          if (controller.signal.aborted) return;
          throw Error('连接中断，预览未完成，请重新点击预览。');
        }
        if (!current(token)) return;
        const data=await response.json().catch(()=>({}));
        if (!current(token)) return;
        if (!response.ok||data?.error) throw Error(str(data?.error)||'预览失败，请调整要求后重试。');
        const next=await validate(data,snapshot);
        if (!current(token)) return;
        await assertOrigin(next.originHash);
        if (!current(token)) return;
        result=next;render(next);
        $('Status').scrollIntoView({block:'nearest'});
      } catch (error) {
        if (current(token)) {clearResult();status(str(error?.message).slice(0,300)||'预览未完成，请重试。','warning');}
      } finally {
        if (current(token)) {busy=false;operation=null;sync();}
      }
    }

    async function verifyResult(p) {
      await assertOrigin(p.originHash);
      if (base && await hash(base.bytes)!==p.sourceHash || p.sample && await hash(p.sampleBytes)!==p.sourceHash) {
        throw Error('原稿校验失败，请重新预览。');
      }
      if (await hash(p.output)!==p.outputHash) throw Error('修订副本校验失败，请重新预览。');
    }
    async function useResult(action,message) {
      if (!contextCurrent()||busy||!ready()) return;
      const token=generation,p=result;
      busy=true;sync();
      try {
        await verifyResult(p);
        if (!current(token)||result!==p||!ready()) return;
        const custom=await action(p);
        if (current(token)) status(custom||message,custom?'warning':'success');
      } catch (error) {
        if (current(token)) invalidate(str(error?.message).slice(0,300)||'无法下载，请重新预览。','warning');
      } finally {
        if (current(token)) {busy=false;sync();}
      }
    }
    function continueDraft(p) {
      history.push({base,result:p});
      if (history.length>MAX_HISTORY) history.shift();
      base={name:p.name,bytes:p.output,hash:p.outputHash,originHash:p.originHash,round:p.round};
      $('Instruction').value='';displaySource();
      invalidate('已将上轮新稿作为本次原稿，请填写新的修改要求。');
      $('Instruction').focus();
    }
    async function undo() {
      if (!contextCurrent()||busy) return;
      if (result) {
        invalidate('已撤销本次候选稿。本次原稿和修改要求保留。');return;
      }
      const previous=history.pop();
      if (!previous) return;
      base=previous.base;$('Instruction').value=previous.result.instruction;displaySource();
      const token=generation;
      busy=true;sync();
      try {
        await verifyResult(previous.result);
        if (!current(token)) return;
        result=previous.result;render(result);
        status('已返回上一次通过核对的预览。','success');
      } catch (error) {
        if (current(token)) {history.length=0;base=null;displaySource();invalidate(str(error?.message)||'原稿已改变，请重新选择。','warning');}
      } finally {
        if (current(token)) {busy=false;sync();}
      }
    }
    async function copyText(value,area) {
      try {
        if (!navigator.clipboard?.writeText) throw Error();
        await navigator.clipboard.writeText(value);
      } catch {
        if (area===$('Summary')) reportBox.open=true;
        area.focus();area.select();
        try { if (document.execCommand('copy')) return; } catch {}
        return '浏览器限制了剪贴板访问，请手动复制选中的文本。';
      }
    }
    function dispose() {
      if (disposed) return;
      disposed=true;generation++;operation?.abort();clearInterval(timer);
      clearResult();$('Instruction').value='';$('File').value='';file=null;base=null;history.length=0;
      if (dialog.open) dialog.close();
      dialog.remove();
      if (active?.dialog===dialog) active=null;
      const restoreFocus=previousFocus?.isConnected?previousFocus:document.getElementById('promptInput');
      restoreFocus?.focus({preventScroll:true});
    }
    active={dialog,dispose};document.body.append(dialog);dialog.showModal();
    fileCard.addEventListener('click',()=>$('File').click());
    $('File').addEventListener('change',()=>{if (contextCurrent()) selectFile($('File').files?.[0]);});
    $('Example').addEventListener('click',()=>{
      if (!contextCurrent()) return;
      file=null;sample=true;base=null;history.length=0;$('File').value='';displaySource();
      $('Instruction').value=SAMPLE_PROMPT;
      invalidate('示例已选中。确认后由当前模型处理。');
    });
    $('Instruction').addEventListener('input',()=>{if (contextCurrent()) invalidate($('Instruction').value.length>4000?'修改要求超过 4000 个字符，请精简后预览。':'修改要求已改变，请预览。');});
    $('Preview').addEventListener('click',preview);
    $('Cancel').addEventListener('click',()=>invalidate('已取消预览，可以继续填写要求。'));
    $('Continue').addEventListener('click',()=>useResult(continueDraft,''));
    $('Undo').addEventListener('click',undo);
    $('Download').addEventListener('click',()=>useResult(p=>save(p.output,stem(p.name)+'.docx',MIME),'已发起修订副本下载。请在下载位置打开核对。'));
    $('DownloadSample').addEventListener('click',()=>useResult(p=>save(p.sampleBytes,SAMPLE_NAME,MIME),'已发起示例原稿下载。'));
    $('CopyNotice').addEventListener('click',()=>useResult(p=>copyText(p.notice,$('NoticeText')),'通知草稿已复制，未发送。'));
    $('CopySummary').addEventListener('click',()=>useResult(p=>copyText(report(p),$('Summary')),'修改说明已复制。'));
    $('DownloadDescription').addEventListener('click',()=>useResult(p=>save('\ufeff'+report(p),stem(p.name)+'-修改说明.txt','text/plain;charset=utf-8'),'已发起修改说明下载。'));
    $('Close').addEventListener('click',dispose);
    dialog.addEventListener('cancel',e=>{e.preventDefault();dispose();});
    dialog.addEventListener('close',dispose);
    dialog.addEventListener('dragover',e=>{
      if (!Array.from(e.dataTransfer?.types||[]).includes('Files')) return;
      e.preventDefault();e.stopPropagation();fileCard.classList.add('is-dragging');
    });
    dialog.addEventListener('dragleave',e=>{
      if (!(e.relatedTarget instanceof Node)||!dialog.contains(e.relatedTarget)) fileCard.classList.remove('is-dragging');
    });
    dialog.addEventListener('drop',e=>{
      e.preventDefault();e.stopPropagation();fileCard.classList.remove('is-dragging');
      if (!contextCurrent()) return;
      const files=e.dataTransfer?.files;
      if (files?.length!==1) {selectFile(null);status('一次只能选择一个 Word 原稿。','warning');return;}
      selectFile(files[0]);
    });
    $('Instruction').value=str(options.instruction);
    if (options.file) selectFile(options.file);else sync();
    if ($('Instruction').value.length>4000) status('修改要求超过 4000 个字符，请精简后预览。','warning');
    timer=setInterval(contextCurrent,300);contextCurrent();
    if (file) $('Instruction').focus();else fileCard.focus();
    return dialog;
  }
  return {open,close};
})();
