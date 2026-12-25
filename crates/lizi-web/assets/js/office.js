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
  const formats={docx:'Word',xlsx:'Excel',pptx:'PowerPoint',pdf:'PDF'};
  function table(header,contents,onEdit){
    const n=node('div','v2-table'),t=node('table');n.append(t);
    const head=node('tr');
    for(const v of header)head.append(node('th','',v));
    if(onEdit)head.append(node('th','','修改'));
    t.append(head);
    for(const row of contents){
      const r=node('tr');t.append(r);
      for(const v of row.values)r.append(node('td','',v==null?'':String(v)));
      if(onEdit){
        const action=node('td','office-row-action');
        if(row.edit)action.append(button('改这一处',()=>onEdit(row.edit)));
        r.append(action);
      }
    }
    return n;
  }
  function documentText(doc,onEdit){
    const rows=[];let header=[];
    if(doc.format==='xlsx'){
      header=['工作表','位置','内容或缓存值','公式'];
      for(const sheet of doc.sheets||[])for(const c of sheet.cells||[])rows.push({
        values:[sheet.name,c.cell,c.value,c.formula?.text],
        edit:!c.formula&&typeof c.value!=='boolean'?{sheet:sheet.name,cell:c.cell,value:c.value}:null
      });
    }else if(doc.format==='pptx'){
      header=['幻灯片','段落','内容'];
      for(const sheet of doc.slides||[])for(const p of sheet.paragraphs||[])rows.push({
        values:[sheet.slide,p.paragraph,p.text],
        edit:p.text&&!/[\t\r\n]/.test(p.text)?{slide:sheet.slide,paragraph:p.paragraph,text:p.text}:null
      });
    }else if(doc.format==='docx'){
      header=['段落','类型','内容'];for(const p of doc.paragraphs||[])rows.push({
        values:[p.paragraph,p.in_table?'表格':({Title:'标题',Heading1:'一级标题',Heading2:'二级标题',Heading3:'三级标题',Normal:'正文',Caption:'图注'}[p.style]||p.style||'正文'),p.text],
        edit:p.text&&!/[\t\r\n]/.test(p.text)?{paragraph:p.paragraph,text:p.text}:null
      });
    }else if(doc.format==='pdf'){
      header=['页码','文字'];for(const p of doc.pages||[])rows.push({values:[p.page,p.text]});
      onEdit=null;
    }
    const n=node('div','lz-stack');
    if(rows.length){
      const filter=input('docFind','筛选内容、页码、工作表或单元格位置');
      filter.setAttribute('aria-label','筛选文档内容');filter.type='search';
      const view=node('div','lz-stack');let start=0;
      const draw=()=>{
        const term=filter.value.trim().toLowerCase(),found=term?rows.filter(r=>r.values.join(' ').toLowerCase().includes(term)):rows;
        const pager=node('div','lz-actions');
        const prev=button('上一页',()=>{start-=100;draw();}),next=button('下一页',()=>{start+=100;draw();});
        prev.disabled=!start;next.disabled=start+100>=found.length;
        pager.append(help('共 '+found.length+' 条'+(found.length?'，显示第 '+(start+1)+' 至 '+Math.min(start+100,found.length)+' 条':'')));
        if(found.length>100)pager.append(prev,next);
        view.replaceChildren(pager,table(header,found.slice(start,start+100),onEdit));
      };filter.oninput=()=>{start=0;draw();};draw();n.append(filter,view);
    }else n.append(help('没有可显示的文本或单元格。'));
    if(doc.format==='xlsx')n.append(help('显示公式和文档保存时的缓存值，不在本机执行公式。公式单元格请通过对话提出修改需求。'));
    if(doc.format==='pdf')n.append(help('PDF 支持文字查看，可以提取内容或跨文档汇总为新的办公文档。'));
    return n;
  }
  function bodyFor(format,title,body){
    const lines=body.replace(/\r\n?/g,'\n').split('\n');
    if(format==='docx')return {blocks:[...(title?[{type:'title',text:title}]:[]),...lines.map(s=>s.startsWith('# ')?{type:'heading1',text:s.slice(2)}:{type:'paragraph',text:s})]};
    if(format==='pptx')return {slides:lines.join('\n').split(/\n---\n/).map((s,i)=>{const parts=s.trim().split('\n');return {title:i===0&&title?title:parts.shift(),body:parts};})};
    if(format==='xlsx')return {sheets:[{name:title||'数据',header:true,rows:lines.map(r=>r.split('\t').map(v=>/^-?(0|[1-9]\d{0,12})(\.\d+)?$/.test(v)?Number(v):v))}]};
    throw Error('请选择 .docx、.xlsx 或 .pptx 输出文件。');
  }
  function mount(root,{projectId:id,onDraft,onPickProject,onClose}={}){
    root.replaceChildren();
    if(!id){
      const actions=node('div','lz-actions');
      actions.append(button('选择项目文件夹',onPickProject||(()=>{$('settingsModal').classList.add('hidden');pickLocalProjectFolder();}),true));
      if(onClose)actions.append(button('返回对话',onClose));
      root.append(node('h3','','处理本地办公文档'),help('打开项目文件夹后，可以查看、修改副本、新建或汇总其中的 Word、Excel、PowerPoint、PDF 文档。'),help('只想请栗子阅读或总结某份文档？可以返回对话，将文档直接拖入输入框。'),actions);
      return;
    }
    const operation=pick('officeAction',[['read','查看与筛选'],['create','新建文档'],['edit','修改副本'],['compose','跨文档汇总']]);
    const source=input('officeInput','例如 资料/报价.xlsx'),sources=input('officeSources','每行一个项目内文件，支持 Word、Excel、PowerPoint 和文字版 PDF',4);
    const dest=input('officeOutput','例如 汇总.docx'),title=input('officeTitle','可选');
    const format=pick('officeFormat',[['docx','Word  文档'],['xlsx','Excel  表格'],['pptx','PowerPoint  演示文稿']]);
    const content=input('officeBody','',7);
    const request=input('officeRequest','例如：对比报价中的价格和交付时间，整理成一张对比表，并保留原件。',3);
    const sheet=input('officeSheet','例如 明细'),cell=input('officeCell','例如 B2'),page=input('officeSlide','例如 1'),para=input('officeParagraph','例如 3');
    page.type=para.type='number';page.min=para.min=1;
    const find=input('officeFind','要替换的原文'),replace=input('officeReplace','新内容');
    const type=pick('officeCellType',[['text','文本'],['number','数值']]);
    const area=node('div','lz-stack'),output=node('div','lz-stack'),status=node('p','lz-help');status.setAttribute('role','status');
    const keys=node('div','lz-actions'),panel=node('div','lz-stack'),revision={id:0};
    const form=node('div','lz-stack lz-panel office-form');
    const act=button('查看文档',()=>run(),true),draft=button('放入对话草稿',()=>{
      if(activeProjectId!==id)return showToast('项目已切换，请重新打开面板。');
      const s=operation.value==='compose'?sources.value.trim():source.value.trim();
      if(!s)return showToast('请先选择文档。');
      onDraft?.('请用办公文档工具读取以下项目文件，保留原件并核对结果。\n'+s+'\n\n需要完成的工作：'+(operation.value==='compose'?'\n'+request.value.trim():''));
    });
    keys.append(act,draft);
    const sourceBox=field('已选文档（也可直接输入相对路径）',source), outBox=field('另存为（新文件路径）',dest);
    const sourceKind=help('请选择文档。');
    const knownFiles=new Set();
    let autoPath='';
    function normalized(path){return path.replace(/\\/g,'/').replace(/^\.\//,'').toLowerCase();}
    function outputName(){
      const op=operation.value,src=source.value.trim().replace(/\\/g,'/');
      const kind=op==='edit'?ext(src):format.value;
      if(!kind||!['docx','xlsx','pptx'].includes(kind))return '';
      const slash=src.lastIndexOf('/'),folder=op==='edit'?src.slice(0,slash+1):'';
      const stem=op==='edit'?src.slice(slash+1,-(kind.length+1))+'-修订':op==='compose'?'文档汇总':'新建文档';
      const stamp=new Date().toISOString().replace(/[-:]/g,'').replace('T','-').replace('.','-').slice(0,-1);
      const base=folder+stem+'-'+stamp;
      let path=base+'.'+kind,index=1;
      while(knownFiles.has(normalized(path))||normalized(path)===normalized(src))path=base+'-'+(index++)+'.'+kind;
      return path;
    }
    function suggestOutput(force=false){
      if(force||!dest.value.trim()||dest.value===autoPath){
        autoPath=outputName();dest.value=autoPath;
      }
    }
    outBox.append(button('换个文件名',()=>{suggestOutput(true);changed();}));
    function sourceChanged(){
      sourceKind.textContent=formats[ext(source.value.trim())]?'已识别为 '+formats[ext(source.value.trim())]+' 文档':'请选择 Word、Excel、PowerPoint 或 PDF 文档。';
      if(operation.value==='edit'){showFields();suggestOutput();}
    }
    function browserFor(multiple){
      const box=node('details','office-picker'),summary=node('summary','','从项目中选择文件');
      const main=node('div','lz-stack office-picker-body'),nav=node('div','lz-actions'),folder=node('span','office-folder'),list=node('div','office-file-list');
      const filter=input('officeBrowseFilter','搜索当前文件夹'),up=button('上一级',()=>browse(parent));
      filter.type='search';filter.setAttribute('aria-label','搜索当前文件夹');
      let parent=null,current='.',entries=[],seq=0;
      nav.append(up,folder);main.append(nav,filter,list);box.append(summary,main);
      function draw(){
        list.replaceChildren();
        const selected=sources.value.split(/\r?\n/).map(s=>s.trim()).filter(Boolean);
        const term=filter.value.trim().toLowerCase();
        const visible=entries.filter(e=>(e.kind==='directory'||Object.hasOwn(formats,ext(e.path)))&&e.name.toLowerCase().includes(term));
        for(const entry of visible){
          const dir=entry.kind==='directory',picked=multiple?selected.includes(entry.path):source.value===entry.path;
          const row=button(dir?'文件夹 · '+entry.name:(picked?'已选 · ':'')+entry.name,()=>{
            if(id!==activeProjectId)return;
            if(dir){browse(entry.path);return;}
            if(multiple){
              const paths=sources.value.split(/\r?\n/).map(s=>s.trim()).filter(Boolean);
              const index=paths.indexOf(entry.path);
              if(index>=0)paths.splice(index,1);else paths.push(entry.path);
              sources.value=paths.join('\n');changed();draw();
            }else{
              if(source.value!==entry.path)clearEdit();
              source.value=entry.path;sourceChanged();changed();box.open=false;draw();
            }
          });
          row.classList.add('office-file');if(!dir)row.setAttribute('aria-pressed',String(picked));
          list.append(row);
        }
        if(!visible.length)list.append(help('当前文件夹没有匹配的办公文档或子文件夹。'));
      }
      async function browse(path){
        if(path==null)return;
        const rev=++seq;
        list.replaceChildren(help('正在查看项目文件…'));up.disabled=true;
        try{
          const query=new URLSearchParams({project_id:id,path});
          const res=await fetch('/api/library/browse?'+query);
          const data=await res.json();
          if(!res.ok)throw Error(data.error||'无法查看文件夹。');
          if(rev!==seq||id!==activeProjectId||!box.isConnected)return;
          parent=data.parent;current=data.path;folder.textContent=current==='.'?'项目文件夹':current;up.disabled=parent==null;
          entries=data.entries||[];for(const e of entries)if(e.kind==='document')knownFiles.add(normalized(e.path));
          filter.value='';draw();
          if(data.limit_reached)list.append(help('此文件夹仅显示部分文件，可直接填写相对路径。'));
        }catch(e){if(rev===seq&&box.isConnected){list.replaceChildren(help(e.message),button('重试',()=>browse(current)));up.disabled=parent==null;}}
      }
      box.addEventListener('toggle',()=>{if(box.open)browse(current);});
      filter.oninput=event=>{event.stopPropagation();draw();};
      filter.onchange=event=>event.stopPropagation();
      return box;
    }
    const notice=(msg,error=false)=>{status.textContent=msg;status.className=error?'lz-error':'lz-ok';};
    const editFields=node('div','lz-stack');
    const sync=()=>{
      const op=operation.value;
      act.disabled=false;
      act.textContent=op==='read'?'查看文档':'预览修改';
      draft.hidden=op==='create';area.replaceChildren();status.textContent='';output.replaceChildren();
      if(op==='read'||op==='edit'){
        area.append(browserFor(false),sourceBox,sourceKind);
        sourceChanged();
      }
      if(op==='compose')area.append(browserFor(true),field('已选来源文档（每行一个，也可直接输入）',sources),grid(field('汇总格式',format),field('汇总标题',title)),help('可直接预览文字汇总。需要对比、分析或按要求整理时，在下方填写需求并放入对话草稿。'),field('需要栗子怎样整理（选填）',request),help('对话草稿由你核对并发送。'));
      if(op==='create'){
        content.placeholder=format.value==='xlsx'?'直接粘贴表格，列之间用制表符分隔，第一行作为表头。':
          format.value==='pptx'?'每行一段。单独一行 --- 开始下一页，下一行作为标题。':'每行一段。使用 # 加空格标记一级标题。';
        area.append(grid(field('文档格式',format),field(format.value==='xlsx'?'工作表名称':'标题',title)),field('正文或表格',content));
      }
      if(op==='edit'){
        area.append(button('查看内容并选择修改位置',()=>{operation.value='read';sync();run();}),editFields);
        showFields();
      }
      if(op!=='read')area.append(outBox,help('只写入新文件。审批前后会核对来源版本，原件保持不变。'));
      if(op!=='read')suggestOutput();
    };
    function clearEdit(){
      for(const f of [sheet,cell,page,para,find,replace])f.value='';
      type.value='text';
    }
    function showFields(){
      const kind=ext(source.value.trim());
      if(kind==='xlsx')editFields.replaceChildren(grid(field('工作表',sheet),field('单元格',cell)),grid(field('值类型',type),field('写入值',replace)));
      else if(kind==='docx'||kind==='pptx')editFields.replaceChildren(kind==='pptx'?grid(field('幻灯片序号',page),field('段落序号',para)):field('段落序号',para),field('原文',find),field('替换成',replace));
      else editFields.replaceChildren(help(kind==='pdf'?'PDF 支持查看及文字提取。可使用跨文档汇总或对话草稿创建新的办公文档。':'请先选择可修改的 Word、Excel 或 PowerPoint 文档。'));
      act.disabled=!['docx','xlsx','pptx'].includes(kind);
    }
    function editRow(info){
      if(id!==activeProjectId)return;
      operation.value='edit';clearEdit();
      if(info.cell){
        sheet.value=info.sheet;cell.value=info.cell;type.value=typeof info.value==='number'?'number':'text';
        replace.value=info.value??'';
      }else{
        para.value=info.paragraph;page.value=info.slide??'';find.value=info.text;replace.value=info.text;
      }
      sync();suggestOutput(true);changed();replace.focus();replace.select();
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
      if(normalized(src)===normalized(path))throw Error('请为副本选择与原件不同的路径。');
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
    operation.onchange=()=>{dest.value='';autoPath='';sync();};
    format.onchange=sync;
    source.oninput=()=>{clearEdit();sourceChanged();};
    form.addEventListener('input',changed);form.addEventListener('change',changed);
    async function run(){
      changed();const rev=revision.id;
      try{
        if(id!==activeProjectId)throw Error('项目已切换，请重新打开面板。');
        const args=build(),op=operation.value;act.disabled=true;notice('正在处理…');
        const data=await post(op==='read'?'read':'preview',op==='read'?args:{operation:'office_'+op,arguments:args});
        if(!panel.isConnected||rev!==revision.id||id!==activeProjectId)return;
        if(op==='read'){
          notice('已读取 '+data.path);
          output.append(documentText(data.document,editRow));
          output.scrollIntoView({block:'nearest'});
          return;
        }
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
              if(onClose)onClose();else $('settingsModal').classList.add('hidden');
              await sessions.openSession(receipt.session_id,'办公文档  '+receipt.path);
            }));
          }catch(e){output.replaceChildren();notice(e.message,true);}finally{act.disabled=false;}
        }
        footer.append(save,cancel);
        review.append(node('strong','',p.path+' · 新文件 · '+p.after_bytes.toLocaleString()+' 字节'));
        if(doc)review.append(documentText(doc));
        review.append(raw,footer);output.append(review);footer.scrollIntoView({block:'nearest'});
      }catch(e){notice(e.message,true);}finally{act.disabled=false;}
    }
    form.append(field('想做什么',operation),area,keys);
    panel.append(help('查看、预览和写入均在本机完成。需要栗子分析、比较或润色文档时，可以放入对话草稿。'),form,status,output);
    root.append(panel);sync();
  }
  return {mount};
})();
