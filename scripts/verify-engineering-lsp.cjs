'use strict';

// Real TypeScript language-server requests, through the packaged extension's
// command handlers with a substitute VS Code API. No desktop/editor process.
// Run: node scripts/verify-engineering-lsp.cjs <temporary-npm-node_modules>
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const http = require('node:http');
const {spawn} = require('node:child_process');
const {once} = require('node:events');
const {pathToFileURL, fileURLToPath} = require('node:url');
const Module = require('node:module');

const modules=path.resolve(process.argv[2]||'node_modules');
const serverScript=path.join(modules,'typescript-language-server','lib','cli.mjs');
const tsserver=path.join(modules,'typescript','lib','tsserver.js');
assert(fs.existsSync(serverScript) && fs.existsSync(tsserver),'Install typescript-language-server and classic TypeScript 5.9 into a temporary npm directory.');

class Lsp {
  constructor(process) {
    this.process=process; this.pending=new Map(); this.notifications=[]; this.seq=0; this.buffer=Buffer.alloc(0); this.logs='';
    process.stdout.on('data',chunk=>{this.buffer=Buffer.concat([this.buffer,chunk]);this.consume();});
    process.stderr.on('data',chunk=>{this.logs=(this.logs+chunk.toString()).slice(-10000);});
    process.on('exit',()=>{for(const pending of this.pending.values()){clearTimeout(pending.timeout);pending.reject(new Error(`Language server exited: ${this.logs}`));}this.pending.clear();});
  }
  send(message) {
    const json=Buffer.from(JSON.stringify({jsonrpc:'2.0',...message}));
    this.process.stdin.write(Buffer.concat([Buffer.from(`Content-Length: ${json.length}\r\n\r\n`),json]));
  }
  consume() {
    while(true) {
      const split=this.buffer.indexOf('\r\n\r\n');
      if(split<0) return;
      const length=Number(/Content-Length:\s*(\d+)/i.exec(this.buffer.subarray(0,split).toString())[1]);
      if(this.buffer.length<split+4+length) return;
      const message=JSON.parse(this.buffer.subarray(split+4,split+4+length).toString());
      this.buffer=this.buffer.subarray(split+4+length);
      if(message.method && message.id!==undefined) {
        const response=message.method==='workspace/configuration' ? message.params.items.map(()=>null) : null;
        this.send({id:message.id,result:response});
      } else if(message.id!==undefined) {
        const entry=this.pending.get(message.id);
        if(!entry) continue;
        this.pending.delete(message.id); clearTimeout(entry.timeout);
        if(message.error) entry.reject(new Error(`${entry.method}: ${JSON.stringify(message.error)}`));
        else entry.resolve(message.result);
      } else if(message.method) this.notifications.push(message);
    }
  }
  request(method,params,ms=20000) {
    return new Promise((resolve,reject)=>{
      const id=++this.seq;
      const timeout=setTimeout(()=>{this.pending.delete(id);reject(new Error(`${method} timed out: ${this.logs}`));},ms);
      this.pending.set(id,{resolve,reject,timeout,method});
      this.send({id,method,params});
    });
  }
  notify(method,params) { this.send({method,params}); }
}

function uri(raw) {
  const u=new URL(raw);
  return {scheme:u.protocol.slice(0,-1),fsPath:u.protocol==='file:'?fileURLToPath(u):u.pathname,toString:()=>u.href};
}
const fileUri=filename=>uri(pathToFileURL(filename).href);
class Range {
  constructor(a,b,c,d) { this.start=typeof a==='number'?{line:a,character:b}:a;this.end=typeof a==='number'?{line:c,character:d}:b; }
}
const convertRange=r=>new Range(r.start,r.end);
function convertLocation(item) {
  if(item.targetUri) return {targetUri:uri(item.targetUri),targetSelectionRange:convertRange(item.targetSelectionRange)};
  return {uri:uri(item.uri),range:convertRange(item.range)};
}
function convertSymbol(item) {
  return {...item,range:item.range&&convertRange(item.range),selectionRange:item.selectionRange&&convertRange(item.selectionRange),
    location:item.location&&convertLocation(item.location),children:item.children?.map(convertSymbol)};
}
function documentFor(u,text) {
  const lines=text.split('\n');
  const offset=p=>lines.slice(0,p.line).reduce((total,line)=>total+line.length+1,0)+p.character;
  return {uri:u,version:1,lineCount:lines.length,lineAt:line=>({text:lines[line]}),getText:r=>r?text.slice(offset(r.start),offset(r.end)):text};
}

async function main() {
  const root=fs.mkdtempSync(path.join(os.tmpdir(),'lizi-real-lsp-'));
  const filename=path.join(root,'app.ts');
  const source=[
    'export function add(n: number): number { return n + 1; }',
    'export const value = add(1);',
    'export const more = add(2);',
    'const invalid: number = "not a number";',
    'const obj = { alpha: 1, beta: 2 };',
    'obj.al',
  ].join('\n')+'\n';
  fs.writeFileSync(filename,source);
  fs.writeFileSync(path.join(root,'tsconfig.json'),JSON.stringify({compilerOptions:{strict:true,noEmit:true,types:[],skipLibCheck:true},include:['app.ts']}));
  const isolated=path.join(root,'home'); fs.mkdirSync(isolated);
  const env=Object.fromEntries(Object.entries(process.env).filter(([key])=>/^(Path|SystemRoot|SystemDrive|ComSpec|WINDIR|PATHEXT)$/i.test(key)));
  for(const key of ['HOME','USERPROFILE','APPDATA','LOCALAPPDATA','TEMP','TMP','TMPDIR','XDG_CONFIG_HOME','XDG_DATA_HOME']) env[key]=isolated;
  const child=spawn(process.execPath,[serverScript,'--stdio'],{cwd:root,windowsHide:true,env,stdio:['pipe','pipe','pipe']});
  const lsp=new Lsp(child);
  let studio;
  try {
    const workspaceUri=fileUri(root).toString(), activeUri=fileUri(filename);
    const init=await lsp.request('initialize',{processId:process.pid,rootUri:workspaceUri,workspaceFolders:[{uri:workspaceUri,name:'fixture'}],
      capabilities:{workspace:{configuration:true,workspaceFolders:true,workspaceEdit:{documentChanges:true}},textDocument:{publishDiagnostics:{},documentSymbol:{hierarchicalDocumentSymbolSupport:true},completion:{completionItem:{snippetSupport:false}},definition:{linkSupport:true}}},
      initializationOptions:{tsserver:{path:tsserver},disableAutomaticTypingAcquisition:true,plugins:[]}});
    assert(init.capabilities.definitionProvider && init.capabilities.referencesProvider && init.capabilities.completionProvider && init.capabilities.renameProvider);
    lsp.notify('initialized',{});
    lsp.notify('textDocument/didOpen',{textDocument:{uri:activeUri.toString(),languageId:'typescript',version:1,text:source}});

    studio=http.createServer(async(req,res)=>{
      const chunks=[];for await(const chunk of req)chunks.push(chunk);
      res.setHeader('Content-Type','application/json');
      if(req.url==='/api/health') return res.end(JSON.stringify({service:'lizi-studio',ok:true,instance_id:'fixture-instance'}));
      if(req.url==='/api/engineering/project') return res.end(JSON.stringify({project_id:'fixture-project',instance_id:'fixture-instance',workspace:root}));
      if(req.url==='/api/engineering/check-paths') {
        const body=JSON.parse(Buffer.concat(chunks).toString());
        assert.equal(body.project_id,'fixture-project');
        return res.end(JSON.stringify({project_id:'fixture-project',paths:body.paths.filter(p=>p==='app.ts')}));
      }
      res.statusCode=404;return res.end('{}');
    });
    studio.listen(0,'127.0.0.1');await once(studio,'listening');
    const origin=`http://127.0.0.1:${studio.address().port}`;

    const handlers=new Map(), providerCalls=[], shown=[], errors=[], notices=[];
    let currentSelection, chosenItems=[], contentProvider, previewText='', triggered=false, renameEditCount=0;
    const doc=documentFor(activeUri,source);
    const editor={document:doc,selection:{active:{line:1,character:21}},revealRange:range=>shown.push(range)};
    function select(line,character) { editor.selection={active:{line,character}};currentSelection=editor; }
    select(1,21);
    const mock={
      env:{remoteName:undefined},
      Uri:{file:fileUri,from:o=>uri(`${o.scheme}:${encodeURI(o.path)}`)},
      Range,Selection:class Selection{constructor(start,end){this.start=start;this.end=end;this.active=end;}},
      TextEditorRevealType:{InCenterIfOutsideViewport:1},ViewColumn:{Beside:2},
      SymbolKind:{11:'Function',12:'Variable'},DiagnosticSeverity:{0:'Error',1:'Warning'},
      workspace:{workspaceFolders:[{uri:fileUri(root)}],isTrusted:true,
        getConfiguration:()=>({get:()=>origin}),registerTextDocumentContentProvider:(_scheme,p)=>{contentProvider=p;return {dispose(){}};},
        openTextDocument:async u=>u.scheme==='file'?doc:documentFor(u,contentProvider.provideTextDocumentContent(u))},
      window:{get activeTextEditor(){return currentSelection;},
        showErrorMessage:message=>errors.push(message),showInformationMessage:message=>notices.push(message),
        showQuickPick:async items=>{chosenItems=items;return items[0];},showInputBox:async()=> 'increment',
        showTextDocument:async d=>{if(d.uri.scheme==='file'){currentSelection=editor;return editor;}previewText=d.getText();return {document:d};}},
      languages:{getDiagnostics:()=>{
        const latest=lsp.notifications.filter(n=>n.method==='textDocument/publishDiagnostics' && path.resolve(fileURLToPath(n.params.uri)).toLowerCase()===path.resolve(filename).toLowerCase()).at(-1);
        return (latest?.params.diagnostics||[]).map(d=>({...d,severity:d.severity-1,range:convertRange(d.range)}));},
        setTextDocumentLanguage:async d=>d},
      commands:{registerCommand:(name,callback)=>{handlers.set(name,callback);return {dispose(){}};},
        executeCommand:async(name,u,positionOrName,newName)=>{
          providerCalls.push(name);
          if(name==='editor.action.triggerSuggest') { triggered=true;return; }
          const textDocument={uri:u.toString()},position=positionOrName;
          switch(name) {
            case 'vscode.executeDefinitionProvider': return (await lsp.request('textDocument/definition',{textDocument,position})||[]).map(convertLocation);
            case 'vscode.executeReferenceProvider': return (await lsp.request('textDocument/references',{textDocument,position,context:{includeDeclaration:false}})||[]).map(convertLocation);
            case 'vscode.executeDocumentSymbolProvider': return (await lsp.request('textDocument/documentSymbol',{textDocument})||[]).map(convertSymbol);
            case 'vscode.executeCompletionItemProvider': {
              const result=await lsp.request('textDocument/completion',{textDocument,position});
              const items=Array.isArray(result)?result:result?.items||[];
              assert(items.some(item=>item.label==='alpha'),'Actual TS completion must return alpha');
              return {items};
            }
            case 'vscode.executeDocumentRenameProvider': {
              const edit=await lsp.request('textDocument/rename',{textDocument,position,newName});
              const entries=edit.documentChanges?edit.documentChanges.filter(c=>c.textDocument).map(c=>[c.textDocument.uri,c.edits]):Object.entries(edit.changes||{});
              renameEditCount=entries.reduce((sum,[,values])=>sum+values.length,0);
              return {entries:()=>entries.map(([key,values])=>[uri(key),values.map(e=>({...e,range:convertRange(e.range)}))])};
            }
            default:throw new Error(`Unexpected VS Code command: ${name}`);
          }
        }}
    };
    const original=Module._load;
    let extension;
    Module._load=function(name,...args){return name==='vscode'?mock:original.call(this,name,...args);};
    try { extension=require('../editors/vscode/extension.js'); } finally { Module._load=original; }
    extension.activate({subscriptions:[]});
    async function run(name) { await handlers.get(`lizi.${name}`)();assert.deepEqual(errors,[],`Extension ${name} reported an error`); }

    const callColumn=source.split('\n')[1].indexOf('add')+1;
    select(1,callColumn);await run('definition');
    assert.equal(shown.at(-1).start.line,0,'Definition navigation must use actual TS definition');
    select(1,callColumn);await run('references');
    const referenceLines=new Set(chosenItems.map(item=>item.location.range.start.line));
    assert(referenceLines.has(1)&&referenceLines.has(2)&&[...referenceLines].every(line=>[0,1,2].includes(line)));
    select(1,callColumn);await run('symbols');
    assert(chosenItems.some(item=>item.label==='add'));
    // Diagnostics are pushed by the real language server asynchronously.
    const deadline=Date.now()+20000;
    while(!mock.languages.getDiagnostics().some(d=>Number(d.code)===2322)) {
      if(Date.now()>deadline) throw new Error(`Expected actual TypeScript diagnostic TS2322: ${lsp.logs}\n${JSON.stringify(lsp.notifications.filter(n=>n.method==='textDocument/publishDiagnostics')).slice(-5000)}`);
      await new Promise(resolve=>setTimeout(resolve,100));
    }
    select(3,0);await run('diagnostics');
    assert(chosenItems.some(item=>item.description.endsWith('4 行') && item.label.includes('not assignable')));
    select(5,source.split('\n')[5].length);await run('completion');assert(triggered);
    select(1,callColumn);await run('renamePreview');
    assert(renameEditCount>=3,`Expected actual declaration and reference edits, got ${renameEditCount}`);
    assert(previewText.includes('- add')&&previewText.includes('+ increment'),'Read-only preview should show real Rename edits');
    assert.equal(fs.readFileSync(filename,'utf8'),source,'Preview must not change actual file');
    assert.deepEqual(providerCalls,['vscode.executeDefinitionProvider','vscode.executeReferenceProvider','vscode.executeDocumentSymbolProvider','vscode.executeCompletionItemProvider','editor.action.triggerSuggest','vscode.executeDocumentRenameProvider']);
    console.log('PASS real TypeScript language service: definition, references, symbols, diagnostic TS2322, completion alpha, read-only rename preview');
    console.log(`TypeScript ${require(path.join(modules,'typescript/package.json')).version}, language server ${require(path.join(modules,'typescript-language-server/package.json')).version}; actual TS LSP responses, substitute VS Code API and local fixture Studio endpoint.`);
    extension.deactivate();
  } finally {
    try { await lsp.request('shutdown',null,3000); lsp.notify('exit'); } catch (_) {}
    // Wait for the LSP's own shutdown sequence to release its tsserver
    // children and their working-directory handles before removing the fixture.
    if(child.exitCode===null && child.signalCode===null) {
      const closed=once(child,'close').catch(()=>{});
      const deadline=setTimeout(()=>child.kill(),4000);
      try { await closed; } finally { clearTimeout(deadline); }
    }
    if(studio) await new Promise(resolve=>studio.close(resolve));
    assert(path.basename(root).startsWith('lizi-real-lsp-')&&path.dirname(root)===path.resolve(os.tmpdir()));
    await fs.promises.rm(root,{recursive:true,force:true,maxRetries:8,retryDelay:125});
  }
}

main().catch(error=>{console.error(error);process.exitCode=1;});
