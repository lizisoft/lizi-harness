'use strict';

// Unit checks for the extension boundary without starting or installing VS Code.
const assert = require('node:assert/strict');
const test = require('node:test');
const http = require('node:http');
const Module = require('node:module');
const path = require('node:path');
const registered = new Map();
const fake = {
  commands:{registerCommand(name, callback){registered.set(name,callback); return {dispose(){}};}},
  workspace:{registerTextDocumentContentProvider(){return {dispose(){}};}}
};
const original = Module._load;
Module._load = function (name, ...args) { return name === 'vscode' ? fake : original.call(this,name,...args); };
const extension = require('../editors/vscode/extension.js');
Module._load = original;

test('all declared commands have handlers',()=>{
  extension.activate({subscriptions:[]});
  const manifest=require('../editors/vscode/package.json');
  assert.equal(manifest.version,'2.1.0');
  for(const {command} of manifest.contributes.commands) assert.equal(typeof registered.get(command),'function');
  assert.equal(registered.size,manifest.contributes.commands.length);
});

test('Studio URLs must be explicit HTTP loopback origins',()=>{
  assert.equal(extension.studioOrigin('http://127.0.0.1:7860'),'http://127.0.0.1:7860');
  assert.equal(extension.studioOrigin('http://[::1]:7860'),'http://[::1]:7860');
  for (const url of ['https://127.0.0.1','http://example.com','http://127.0.0.1@example.com','http://127.0.0.1/path','http://localhost?token=x']) {
    assert.throws(()=>extension.studioOrigin(url));
  }
});

test('relative path filtering blocks project escape and private control paths',()=>{
  const root=path.resolve('synthetic-root');
  assert.equal(extension.visibleRelative(root,path.join(root,'src','main.ts')),'src/main.ts');
  assert.equal(extension.visibleRelative(root,path.join(root,'..','escape.ts')),undefined);
  assert.equal(extension.visibleRelative(root,path.join(root,'.LIZI','hidden.ts')),undefined);
  assert.equal(extension.visibleRelative(root,path.join(root,'sub','.git','data.ts')),undefined);
});

test('source-index UTF-8 byte columns map to editor UTF-16 positions',()=>{
  const line='😀汉a';
  assert.equal(extension.byteColumn(line,0),0);
  assert.equal(extension.byteColumn(line,4),2);
  assert.equal(extension.byteColumn(line,7),3);
  assert.equal(extension.byteColumn(line,8),4);
});

test('loopback transport uses JSON, rejects redirects and oversize responses',async()=>{
  const server=http.createServer((req,res)=>{
    if(req.url==='/redirect') {res.writeHead(302,{Location:'http://example.com'});res.end('{}');return;}
    if(req.url==='/large') {res.end(JSON.stringify({payload:'x'.repeat(2*1024*1024)}));return;}
    const chunks=[];
    req.on('data',chunk=>chunks.push(chunk));
    req.on('end',()=>res.end(JSON.stringify({body:JSON.parse(Buffer.concat(chunks)),method:req.method})));
  });
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  const base=`http://127.0.0.1:${server.address().port}`;
  try {
    assert.deepEqual(await extension.request(base,'/check',{project_id:'fixture'}),{body:{project_id:'fixture'},method:'POST'});
    assert.deepEqual(await extension.request(`http://localhost:${server.address().port}`,'/check',{project_id:'fixture'}),{body:{project_id:'fixture'},method:'POST'});
    await assert.rejects(extension.request(base,'/redirect'));
    await assert.rejects(extension.request(base,'/large'));
    await assert.rejects(extension.request(base,'http://example.com'));
  } finally { await new Promise(resolve=>server.close(resolve)); }
});
