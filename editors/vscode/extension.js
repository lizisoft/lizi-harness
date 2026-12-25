'use strict';

const vscode = require('vscode');
const http = require('node:http');
const fs = require('node:fs/promises');
const path = require('node:path');
const crypto = require('node:crypto');

const MAX_RESPONSE = 2 * 1024 * 1024;
const previews = new Map();
const previewScheme = 'lizi-preview';

function studioOrigin(raw) {
  const url = new URL(raw);
  if (url.protocol !== 'http:' || !['127.0.0.1','localhost','[::1]'].includes(url.hostname)
      || url.username || url.password || url.pathname !== '/' || url.search || url.hash) {
    throw new Error('工作台地址必须是本机 HTTP 回环地址，例如 http://127.0.0.1:7860。');
  }
  return url.origin;
}

function request(origin, endpoint, body) {
  return new Promise((resolve,reject) => {
    origin = studioOrigin(origin);
    const url = new URL(endpoint, origin);
    if (url.origin !== origin) return reject(new Error('非法工作台 API 地址。'));
    const content = body === undefined ? undefined : JSON.stringify(body);
    // Avoid resolving even the special localhost name through a user-modified hosts file.
    const headers=content===undefined?{}:{'Content-Type':'application/json','Content-Length':Buffer.byteLength(content)};
    const options={method:content===undefined?'GET':'POST',headers};
    if(url.hostname==='localhost') { options.hostname='127.0.0.1'; headers.Host=url.host; }
    const req = http.request(url, options, response => {
      const chunks=[]; let size=0;
      response.on('data', chunk => {
        size+=chunk.length;
        if(size>MAX_RESPONSE) response.destroy(new Error('工作台响应过大。'));
        else chunks.push(chunk);
      });
      response.on('error',reject);
      response.on('end',()=>{
        let data;
        try { data=JSON.parse(Buffer.concat(chunks).toString('utf8')); }
        catch (_) { reject(new Error('工作台返回无效响应。')); return; }
        if(response.statusCode<200 || response.statusCode>=300) reject(new Error(data.error || `工作台请求失败 (${response.statusCode})`));
        else resolve(data);
      });
    });
    req.setTimeout(120000,()=>req.destroy(new Error('工作台响应超时。')));
    req.on('error',reject);
    req.end(content);
  });
}

function samePath(a,b) {
  return process.platform==='win32' ? path.resolve(a).toLowerCase()===path.resolve(b).toLowerCase() : path.resolve(a)===path.resolve(b);
}

function visibleRelative(root, candidate) {
  const rel=path.relative(root,candidate);
  if(!rel || path.isAbsolute(rel)) return undefined;
  const parts=rel.split(path.sep);
  if(parts.some(part=>part==='..' || part==='.' || part.startsWith('.') || part.includes(':'))) return undefined;
  return parts.join('/');
}

async function safeFile(binding, uri) {
  if(!uri || uri.scheme!=='file') throw new Error('请选择当前本机项目中的文件。');
  const rel=visibleRelative(binding.root,uri.fsPath);
  if(!rel) throw new Error('文件不在当前项目或属于私有目录。');
  const physical=await fs.realpath(uri.fsPath);
  const stat=await fs.stat(physical);
  if(!samePath(physical,uri.fsPath) || !visibleRelative(binding.root,physical) || !stat.isFile() || stat.nlink>1) {
    throw new Error('文件为链接、私有路径或已不存在。');
  }
  return rel;
}

async function scoped(binding, endpoint, body={}) {
  const data=await request(binding.origin,`/api/engineering/${endpoint}`,{project_id:binding.id,...body});
  if(data.project_id!==binding.id) throw new Error('工作台已经切换项目。');
  return data;
}

async function bindingFor(editor) {
  if(vscode.env.remoteName || !vscode.workspace.isTrusted) throw new Error('请在可信任的本机 VS Code 工作区运行。');
  const origin=studioOrigin(vscode.workspace.getConfiguration('lizi').get('studioUrl'));
  const health=await request(origin,'/api/health');
  if(health.service!=='lizi-studio' || !health.ok || !health.instance_id) throw new Error('该地址未运行栗子工作台。');
  const project=await request(origin,'/api/engineering/project');
  if(project.instance_id!==health.instance_id || !project.project_id || !project.workspace) throw new Error('工作台实例已变化，请重新核对连接。');
  const root=await fs.realpath(project.workspace);
  const folders=(vscode.workspace.workspaceFolders||[]).filter(f=>f.uri.scheme==='file');
  let matched=false;
  for(const folder of folders) {
    if(samePath(await fs.realpath(folder.uri.fsPath),root)) { matched=true; break; }
  }
  if(!matched) throw new Error('请在栗子工作台和 VS Code 打开同一个本机项目。');
  const binding={root,id:project.project_id,origin,instance:project.instance_id};
  if(editor) await authorizeFiles(binding,[editor.document.uri],true);
  return binding;
}

async function authorizeFiles(binding, uris, strict=false) {
  const candidates=new Map();
  for(const uri of uris.slice(0,200)) {
    try { candidates.set(uri.toString(),await safeFile(binding,uri)); }
    catch(error) { if(strict) throw error; }
  }
  const result=await scoped(binding,'check-paths',{paths:[...new Set(candidates.values())]});
  const allowed=new Set(result.paths);
  const keys=new Set([...candidates].filter(([,p])=>allowed.has(p)).map(([key])=>key));
  if(strict && (uris.length>200 || uris.some(uri=>!keys.has(uri.toString())))) throw new Error('语言服务结果包含无法确认的项目文件。');
  return keys;
}

function activeEditor() {
  const editor=vscode.window.activeTextEditor;
  if(!editor) throw new Error('请先打开一个源代码文件。');
  return editor;
}

async function showPreview(title, content, language='plaintext') {
  const key=crypto.randomUUID();
  if(previews.size>=8) previews.delete(previews.keys().next().value);
  const uri=vscode.Uri.from({scheme:previewScheme,path:`/${title}-${key}`});
  previews.set(uri.toString(),content);
  const document=await vscode.workspace.openTextDocument(uri);
  await vscode.languages.setTextDocumentLanguage(document,language);
  await vscode.window.showTextDocument(document,{preview:true,viewColumn:vscode.ViewColumn.Beside});
}

async function openLocation(location) {
  const document=await vscode.workspace.openTextDocument(location.uri);
  const editor=await vscode.window.showTextDocument(document);
  editor.selection=new vscode.Selection(location.range.start,location.range.start);
  editor.revealRange(location.range,vscode.TextEditorRevealType.InCenterIfOutsideViewport);
}

async function chooseLocations(binding, locations, title) {
  const candidates=locations.slice(0,200).map(item=>({uri:item.targetUri||item.uri,range:item.targetSelectionRange||item.range})).filter(item=>item.uri && item.range);
  const allowed=await authorizeFiles(binding,candidates.map(x=>x.uri));
  const items=candidates.filter(x=>allowed.has(x.uri.toString())).map(item=>({label:path.relative(binding.root,item.uri.fsPath),description:`第 ${item.range.start.line+1} 行`,location:item}));
  if(!items.length) { vscode.window.showInformationMessage('当前项目中未找到语言服务候选。'); return; }
  const chosen=items.length===1?items[0]:await vscode.window.showQuickPick(items,{placeHolder:title});
  if(chosen) { await authorizeFiles(binding,[chosen.location.uri],true); await openLocation(chosen.location); }
}

async function definitions(command,title) {
  const editor=activeEditor(), binding=await bindingFor(editor);
  const result=await vscode.commands.executeCommand(command,editor.document.uri,editor.selection.active);
  await chooseLocations(binding,result||[],title);
}

function flattenSymbols(symbols, uri, result=[]) {
  for(const symbol of symbols) {
    const location=symbol.location||{uri,range:symbol.selectionRange||symbol.range};
    result.push({label:symbol.name,description:vscode.SymbolKind[symbol.kind],location});
    if(symbol.children) flattenSymbols(symbol.children,uri,result);
  }
  return result;
}

function byteColumn(line, byte) {
  let size=0, offset=0;
  for(const character of line) {
    const n=Buffer.byteLength(character);
    if(size+n>byte) break;
    size+=n; offset+=character.length;
  }
  return offset;
}

function activate(context) {
  context.subscriptions.push(vscode.workspace.registerTextDocumentContentProvider(previewScheme,{provideTextDocumentContent:uri=>previews.get(uri.toString())||'预览已过期。'}));
  const register=(name,handler)=>context.subscriptions.push(vscode.commands.registerCommand(`lizi.${name}`,async()=>{
    try { await handler(); }
    catch(error) { vscode.window.showErrorMessage(`栗子：${error.message||String(error)}`); }
  }));

  register('connect',async()=>{
    const binding=await bindingFor();
    vscode.window.showInformationMessage(`已连接栗子工作台 · ${binding.root}`);
  });
  register('symbolSearch',async()=>{
    const binding=await bindingFor();
    const query=await vscode.window.showInputBox({prompt:'搜索项目中的符号名称',validateInput:v=>v.trim()&&Buffer.byteLength(v)<=256?undefined:'请输入符号名称（最多 256 字节）'});
    if(!query) return;
    const result=await vscode.window.withProgress({location:vscode.ProgressLocation.Notification,title:'查询栗子项目索引'},()=>scoped(binding,'query',{request:{operation:'search',query,limit:100}}));
    const symbols=result.result.data.symbols||[];
    const choice=await vscode.window.showQuickPick(symbols.map(symbol=>({label:symbol.qualified_name,description:symbol.kind,detail:`${symbol.location.path}:${symbol.location.line}`,symbol})),{placeHolder:'选择符号声明'});
    if(!choice) return;
    const l=choice.symbol.location,uri=vscode.Uri.file(path.join(binding.root,l.path));
    await authorizeFiles(binding,[uri],true);
    const doc=await vscode.workspace.openTextDocument(uri);
    const line=Math.min(l.line-1,doc.lineCount-1);
    const col=byteColumn(doc.lineAt(line).text,l.column-1);
    await openLocation({uri,range:new vscode.Range(line,col,line,col)});
  });
  register('definition',()=>definitions('vscode.executeDefinitionProvider','选择定义'));
  register('references',()=>definitions('vscode.executeReferenceProvider','选择引用'));
  register('symbols',async()=>{
    const editor=activeEditor(),binding=await bindingFor(editor);
    const symbols=await vscode.commands.executeCommand('vscode.executeDocumentSymbolProvider',editor.document.uri);
    const items=flattenSymbols(symbols||[],editor.document.uri).slice(0,200);
    const keys=await authorizeFiles(binding,items.map(item=>item.location.uri));
    const selected=await vscode.window.showQuickPick(items.filter(item=>keys.has(item.location.uri.toString())),{placeHolder:'语言服务文档符号'});
    if(selected) { await authorizeFiles(binding,[selected.location.uri],true); await openLocation(selected.location); }
  });
  register('diagnostics',async()=>{
    const editor=activeEditor(),binding=await bindingFor(editor);
    const diagnostics=vscode.languages.getDiagnostics(editor.document.uri);
    if(!diagnostics.length) { vscode.window.showInformationMessage('语言服务当前未报告诊断。'); return; }
    const chosen=await vscode.window.showQuickPick(diagnostics.slice(0,200).map(d=>({label:d.message,description:`${vscode.DiagnosticSeverity[d.severity]} · ${d.range.start.line+1} 行`,range:d.range})),{placeHolder:'选择诊断跳转'});
    if(chosen) { await authorizeFiles(binding,[editor.document.uri],true); await openLocation({uri:editor.document.uri,range:chosen.range}); }
  });
  register('completion',async()=>{
    const editor=activeEditor(); await bindingFor(editor);
    const completions=await vscode.commands.executeCommand('vscode.executeCompletionItemProvider',editor.document.uri,editor.selection.active);
    if(!completions?.items?.length) { vscode.window.showInformationMessage('当前位置没有可用的语言服务补全。'); return; }
    // Let the native editor surface the provider's completion items and normal user acceptance.
    if(vscode.window.activeTextEditor===editor) await vscode.commands.executeCommand('editor.action.triggerSuggest');
  });
  register('renamePreview',async()=>{
    const editor=activeEditor(),binding=await bindingFor(editor);
    const name=await vscode.window.showInputBox({prompt:'请输入新符号名称（仅预览）',validateInput:v=>v.trim()&&v.length<=200?undefined:'请输入 1–200 字符'});
    if(!name) return;
    const version=editor.document.version;
    const edit=await vscode.commands.executeCommand('vscode.executeDocumentRenameProvider',editor.document.uri,editor.selection.active,name);
    if(!edit) { vscode.window.showInformationMessage('当前位置未提供重命名。'); return; }
    if(editor.document.version!==version) throw new Error('源文件已变化，请重新生成预览。');
    const entries=edit.entries();
    if(entries.length>200 || entries.reduce((total,[,edits])=>total+edits.length,0)>500) throw new Error('重命名范围超过预览上限，请在 VS Code 原生重构预览中查看。');
    await authorizeFiles(binding,entries.map(([uri])=>uri),true);
    const parts=['# 重命名文本编辑预览','本预览仅展示语言服务返回的文本编辑，未应用。文件级操作未在此预览展示。',''];
    for(const [uri,edits] of entries) {
      const doc=await vscode.workspace.openTextDocument(uri);
      parts.push(`## ${path.relative(binding.root,uri.fsPath)}`);
      for(const change of edits) {
        parts.push(`@@ ${change.range.start.line+1}:${change.range.start.character+1} @@`,...doc.getText(change.range).split('\n').map(line=>`- ${line}`),...change.newText.split('\n').map(line=>`+ ${line}`),'');
      }
    }
    const text=parts.join('\n');
    if(Buffer.byteLength(text)>512*1024) throw new Error('重命名预览超过 512 KB，请使用 VS Code 原生重构预览。');
    await showPreview('重命名预览',text,'diff');
  });
  register('selectionDraft',async()=>{
    const editor=activeEditor(),binding=await bindingFor(editor);
    if(editor.selection.isEmpty) throw new Error('请先选择要交给栗子的代码。');
    const selection=editor.document.getText(editor.selection);
    if(Buffer.byteLength(selection)>16000) throw new Error('选区超过 16 KB，请缩小选区。');
    const relative=await safeFile(binding,editor.document.uri);
    const start=editor.selection.start.line+1,end=editor.selection.end.line+1;
    const task=await vscode.window.showInputBox({prompt:'希望栗子完成什么任务？',validateInput:v=>v.trim()&&Buffer.byteLength(v)<=2000?undefined:'请输入任务（最多 2 KB）'});
    if(!task) return;
    const confirm=await vscode.window.showInformationMessage('在本机栗子工作台打开所选代码和任务草稿？请在聊天输入框核对后自行发送。',{modal:true},'打开草稿');
    if(confirm!=='打开草稿') return;
    const result=await scoped(binding,'drafts',{path:relative,start_line:start,end_line:end,selection,task});
    const url=new URL(binding.origin); url.searchParams.set('liziDraft',result.draft_id); url.searchParams.set('projectId',binding.id);
    await vscode.env.openExternal(vscode.Uri.parse(url.href));
  });
  register('gitReview',async()=>{
    const binding=await bindingFor();
    const chosen=await vscode.window.showQuickPick([{label:'工作区差异',staged:false},{label:'暂存区差异',staged:true}],{placeHolder:'选择要核对的差异'});
    if(!chosen) return;
    const data=await scoped(binding,'diff',{staged:chosen.staged});
    await showPreview('栗子 Git 差异',`${data.status}\n\n${data.diff}${data.truncated?'\n\n…（达到服务器显示上限）':''}`,'diff');
  });
  register('terminal',async()=>{
    const binding=await bindingFor();
    vscode.window.createTerminal({name:'栗子项目终端',cwd:binding.root}).show();
  });
}

function deactivate() { previews.clear(); }

module.exports={activate,deactivate,studioOrigin,visibleRelative,byteColumn,request};
