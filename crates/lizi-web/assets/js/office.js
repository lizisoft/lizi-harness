/* The panel never sends a document to a model. The optional draft stays in the composer. */
globalThis.LiziOffice=(()=>{
  const node=(tag,cls='',text='')=>{const n=document.createElement(tag);n.className=cls;n.textContent=text;return n;};
  function input(id,placeholder,lines=0){
    const n=node(lines?'textarea':'input');n.id=id;n.placeholder=placeholder;n.autocomplete='off';
    if(lines)n.rows=lines;return n;
  }
  function field(label,n){const wrap=node('div','field'),title=node('label','',label);title.htmlFor=n.id;wrap.append(title,n);return wrap;}
  function button(label,fn,primary=false){const n=node('button',primary?'btn-solid':'btn-outline',label);n.type='button';n.onclick=fn;return n;}
  function pick(id,choices){const n=node('select');n.id=id;for(const [key,label] of choices)n.add(new Option(label,key));return n;}
  const grid=(...children)=>{const n=node('div','lz-grid');n.append(...children);return n;};
  const ext=path=>(path.split('.').pop()||'').toLowerCase();
  const help=text=>node('p','lz-help',text);
  function table(contents){
    const n=node('div','v2-table'),t=node('table');n.append(t);
    for(const [i,row] of contents.entries()){
      const r=node('tr');t.append(r);
      for(const v of row)r.append(node(i?'td':'th','',v==null?'':String(v)));
    }
    return n;
  }
  function documentText(doc){
    const rows=[];let header=[];
    if(doc.format==='xlsx'){
      header=['工作表','位置','内容或缓存值','公式'];
      for(const sheet of doc.sheets||[])for(const c of sheet.cells||[])rows.push([sheet.name,c.cell,c.value,c.formula?.text]);
    }else if(doc.format==='pptx'){
      header=['幻灯片','段落','内容'];
      for(const sheet of doc.slides||[])for(const p of sheet.paragraphs||[])rows.push([sheet.slide,p.paragraph,p.text]);
    }else if(doc.format==='docx'){
      header=['段落','类型','内容'];for(const p of doc.paragraphs||[])rows.push([p.paragraph,p.in_table?'表格':({Title:'标题',Heading1:'一级标题',Heading2:'二级标题',Heading3:'三级标题',Normal:'正文',Caption:'图注'}[p.style]||p.style||'正文'),p.text]);
    }else if(doc.format==='pdf'){
      header=['页码','文字'];for(const p of doc.pages||[])rows.push([p.page,p.text]);
    }
    const n=node('div','lz-stack');
    if(rows.length){
      const filter=input('docFind','筛选内容、页码、工作表或单元格位置');
      filter.setAttribute('aria-label','筛选文档内容');filter.type='search';
      const view=node('div','lz-stack');let start=0;
      const draw=()=>{
        const term=filter.value.trim().toLowerCase(),found=term?rows.filter(r=>r.join(' ').toLowerCase().includes(term)):rows;
        const pager=node('div','lz-actions');
        const prev=button('上一页',()=>{start-=100;draw();}),next=button('下一页',()=>{start+=100;draw();});
        prev.disabled=!start;next.disabled=start+100>=found.length;
        pager.append(help('共 '+found.length+' 条'+(found.length?'，显示第 '+(start+1)+' 至 '+Math.min(start+100,found.length)+' 条':'')));
        if(found.length>100)pager.append(prev,next);
        view.replaceChildren(pager,table([header,...found.slice(start,start+100)]));
      };filter.oninput=()=>{start=0;draw();};draw();n.append(filter,view);
    }else n.append(help('没有可显示的文本或单元格。'));
    if(doc.format==='xlsx')n.append(help('显示公式和文档保存时的缓存值，不在本机执行公式。'));
    return n;
  }
  function bodyFor(format,title,body){
    const lines=body.replace(/\r\n?/g,'\n').split('\n');
    if(format==='docx')return {blocks:[...(title?[{type:'title',text:title}]:[]),...lines.map(s=>s.startsWith('# ')?{type:'heading1',text:s.slice(2)}:{type:'paragraph',text:s})]};
    if(format==='pptx')return {slides:lines.join('\n').split(/\n---\n/).map((s,i)=>{const parts=s.trim().split('\n');return {title:i===0&&title?title:parts.shift(),body:parts};})};
    if(format==='xlsx')return {sheets:[{name:title||'数据',header:true,rows:lines.map(r=>r.split('\t').map(v=>/^-?(0|[1-9]\d{0,12})(\.\d+)?$/.test(v)?Number(v):v))}]};
    throw Error('请选择 .docx、.xlsx 或 .pptx 输出文件。');
  }
  function mount(root,{projectId:id,onDraft}={}){
    root.replaceChildren();
    if(!id){root.append(help('请先打开一个项目文件夹，再处理其中的文档。'),button('选择项目文件夹',()=>{$('settingsModal').classList.add('hidden');pickLocalProjectFolder();}));return;}
    const operation=pick('officeAction',[['read','查看与筛选'],['create','新建文档'],['edit','修改副本'],['compose','跨文档汇总']]);
    const source=input('officeInput','例如 资料/报价.xlsx'),sources=input('officeSources','每行一个项目内文件，支持 Word、Excel、PowerPoint 和文字版 PDF',4);
    const dest=input('officeOutput','例如 汇总.docx'),title=input('officeTitle','可选');
    const format=pick('officeFormat',[['docx','Word  文档'],['xlsx','Excel  表格'],['pptx','PowerPoint  演示文稿']]);
    const content=input('officeBody','',7);
    const sheet=input('officeSheet','例如 明细'),cell=input('officeCell','例如 B2'),page=input('officeSlide','例如 1'),para=input('officeParagraph','例如 3');
    page.type=para.type='number';page.min=para.min=1;
    const find=input('officeFind','要替换的原文'),replace=input('officeReplace','新内容');
    const type=pick('officeCellType',[['text','文本'],['number','数值']]);
    const area=node('div','lz-stack'),output=node('div','lz-stack'),status=node('p','lz-help');status.setAttribute('role','status');
    const keys=node('div','lz-actions'),panel=node('div','lz-stack'),revision={id:0};
    const form=node('div','lz-stack lz-panel');
    const act=button('查看文档',()=>run(),true),draft=button('放入对话草稿',()=>{
      if(activeProjectId!==id)return showToast('项目已切换，请重新打开面板。');
      const s=operation.value==='compose'?sources.value.trim():source.value.trim();
      if(!s)return showToast('请先填写文档路径。');
      onDraft('请用办公文档工具读取以下项目文件，保留原件并核对结果。\n'+s+'\n\n需要完成的工作：');
    });
    keys.append(act,draft);
    const sourceBox=field('项目内的文件路径',source), outBox=field('另存为（新文件路径）',dest);
    const notice=(msg,error=false)=>{status.textContent=msg;status.className=error?'lz-error':'lz-ok';};
    const editFields=node('div','lz-stack');
    const sync=()=>{
      const op=operation.value;
      act.textContent=op==='read'?'查看文档':'预览修改';
      draft.hidden=op==='create';area.replaceChildren();status.textContent='';output.replaceChildren();
      if(op==='read'||op==='edit')area.append(sourceBox);
      if(op==='compose')area.append(field('来源文档',sources),field('汇总标题',title));
      if(op==='create'){
        content.placeholder=format.value==='xlsx'?'直接粘贴表格，列之间用制表符分隔，第一行作为表头。':
          format.value==='pptx'?'每行一段。单独一行 --- 开始下一页，下一行作为标题。':'每行一段。使用 # 加空格标记一级标题。';
        area.append(grid(field('文档格式',format),field(format.value==='xlsx'?'工作表名称':'标题',title)),field('正文或表格',content));
      }
      if(op==='edit'){area.append(editFields);showFields();}
      if(op!=='read')area.append(outBox,help('只写入新文件。审批前后会核对来源版本，原件保持不变。'));
    };
    function showFields(){
      const kind=ext(source.value.trim());
      if(kind==='xlsx')editFields.replaceChildren(grid(field('工作表',sheet),field('单元格',cell)),grid(field('值类型',type),field('写入值',replace)));
      else editFields.replaceChildren(kind==='pptx'?grid(field('幻灯片序号',page),field('段落序号',para)):field('段落序号',para),grid(field('原文',find),field('替换成',replace)),help('可以先在“查看与筛选”中确认段落位置。PDF 仅支持查看和提取文字。'));
    }
    function build(){
      const op=operation.value,src=source.value.trim(),path=dest.value.trim();
      if(op==='read'){if(!src)throw Error('请填写文档路径。');return {path:src};}
      if(!path||!['docx','xlsx','pptx'].includes(ext(path)))throw Error('请填写新的 .docx、.xlsx 或 .pptx 路径。');
      if(op==='create'){
        if(ext(path)!==format.value)throw Error('输出文件后缀与所选格式不一致。');
        if(!content.value.trim())throw Error('请填写正文或表格。');
        return {path,content:bodyFor(format.value,title.value.trim(),content.value)};
      }
      if(op==='compose'){
        const paths=sources.value.split(/\r?\n/).map(s=>s.trim()).filter(Boolean);
        if(!paths.length)throw Error('请填写来源文件。');
        return {path,sources:paths,title:title.value.trim()||'文档汇总'};
      }
      if(!src||ext(src)!==ext(path))throw Error('来源和副本需使用相同文档格式。');
      const edit={};
      if(ext(src)==='xlsx'){
        if(!sheet.value.trim()||!cell.value.trim())throw Error('请填写工作表和单元格。');
        if(type.value==='number'&&(!replace.value.trim()||!Number.isFinite(Number(replace.value))))throw Error('请填写有效数值。');
        Object.assign(edit,{sheet:sheet.value.trim(),cell:cell.value.trim().toUpperCase(),value:type.value==='number'?Number(replace.value):replace.value});
      }else{
        if(!find.value||!Number.isInteger(+para.value)||+para.value<1)throw Error('请填写段落序号及原文。');
        Object.assign(edit,{paragraph:+para.value,target:find.value,replacement:replace.value});
        if(ext(src)==='pptx'){
          if(!Number.isInteger(+page.value)||+page.value<1)throw Error('请填写幻灯片序号。');
          edit.slide=+page.value;
        }
      }
      return {source:src,path,edits:[edit]};
    }
    async function post(action,body){
      const res=await fetch('/api/office/'+action,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({project_id:id,...body})});
      const data=await res.json().catch(()=>null);
      if(!res.ok||!data)throw Error(data?.error||'处理失败，请检查文件路径和格式。');
      return data;
    }
    const changed=()=>{revision.id++;output.replaceChildren();status.textContent='';};
    operation.onchange=sync;format.onchange=sync;source.oninput=()=>{if(operation.value==='edit')showFields();};
    form.addEventListener('input',changed);form.addEventListener('change',changed);
    async function run(){
      changed();const rev=revision.id;
      try{
        if(id!==activeProjectId)throw Error('项目已切换，请重新打开面板。');
        const args=build(),op=operation.value;act.disabled=true;notice('正在处理…');
        const data=await post(op==='read'?'read':'preview',op==='read'?args:{operation:'office_'+op,arguments:args});
        if(!panel.isConnected||rev!==revision.id||id!==activeProjectId)return;
        if(op==='read'){notice('已读取 '+data.path);output.append(documentText(data.document));return;}
        const p=data.preview;
        notice('已生成预览，尚未写入。');
        const footer=node('div','lz-actions'),review=node('div','lz-stack lz-panel');
        const raw=node('details','v2-details');raw.append(node('summary','','核对结构与内容'),node('pre','v2-raw',p.diff||p.after));
        let doc;try{doc=JSON.parse(p.after);}catch{}
        const save=button('确认写入新文件',()=>finish(true),true),cancel=button('取消',()=>finish(false));save.id='officeConfirm';
        async function finish(confirm){
          if(rev!==revision.id||id!==activeProjectId)return notice('内容或项目已变化，请重新预览。',true);
          save.disabled=cancel.disabled=act.disabled=true;
          try{
            const receipt=await post('commit',{confirm,review_id:data.review_id});
            if(!panel.isConnected||rev!==revision.id||id!==activeProjectId)return;
            output.replaceChildren();
            if(!confirm){notice('已取消，文件未写入。');return;}
            notice(receipt.message);await loadSessions();
            output.append(button('查看记录与恢复',async()=>{
              if(id!==activeProjectId)return;
              $('settingsModal').classList.add('hidden');await sessions.openSession(receipt.session_id,'办公文档  '+receipt.path);
            }));
          }catch(e){output.replaceChildren();notice(e.message,true);}finally{act.disabled=false;}
        }
        footer.append(save,cancel);
        review.append(node('strong','',p.path+' · 新文件 · '+p.after_bytes.toLocaleString()+' 字节'));
        if(doc)review.append(documentText(doc));
        review.append(raw,footer);output.append(review);footer.scrollIntoView({block:'nearest'});
      }catch(e){notice(e.message,true);}finally{act.disabled=false;}
    }
    form.append(field('操作',operation),area,keys);
    panel.append(help('在本机处理项目文档。查看、预览和写入都无需模型。放入草稿后由你决定是否交给模型处理。'),form,status,output);
    root.append(panel);sync();
  }
  return {mount};
})();
