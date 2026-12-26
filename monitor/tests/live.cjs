// Real stdio MCP, sandboxed card and scoped view. No model/API access.
const {chromium}=require('playwright-core');
const fs=require('node:fs'),path=require('node:path'), assert=require('node:assert/strict');
const {spawn}=require('node:child_process');
const dir=fs.mkdtempSync('/tmp/ems-monitor-');
const cli=path.join(dir,'claude');
const frames=[
 {type:'system',subtype:'init',session_id:'session-abc'},
 {type:'assistant',message:{content:[{type:'tool_use',name:'Agent',id:'child',input:{prompt:'NO_PROMPT'}}]}},
 {type:'user',tool_use_result:{status:'async_launched'},message:{content:[{type:'tool_result',tool_use_id:'child',content:'Async agent launched NO_RECEIPT'}]}},
 {type:'assistant',parent_tool_use_id:'child',message:{content:[{type:'tool_use',name:'Task',id:'leaf'}]}},
 {type:'assistant',parent_tool_use_id:'leaf',message:{content:[
  {type:'thinking',thinking:'NO_THINKING'},{type:'tool_use',name:'Bash',id:'step',input:{command:'NO_COMMAND'}}]}},
 {type:'user',parent_tool_use_id:'leaf',message:{content:[{type:'tool_result',tool_use_id:'step',content:'完成检查'}]}},
 {type:'assistant',parent_tool_use_id:'leaf',message:{content:[{type:'text',text:'<b>检查记录</b>'}]}},
];
const end=[
 {type:'user',parent_tool_use_id:'child',message:{content:[{type:'tool_result',tool_use_id:'leaf',content:'ok'}]}},
 {type:'system',subtype:'task_notification',tool_use_id:'child',status:'completed'},
 {type:'result',result:'final report',session_id:'session-abc'}
];
const output=list=>list.map(f=>"echo '"+JSON.stringify(f)+"'").join('\n');
fs.writeFileSync(cli,'#!/bin/sh\nIFS= read -r request\n'+output(frames)+'\nwhile [ ! -f release ]; do sleep 0.1; done\n'+output(end)+'\n',{mode:0o700});
const proc=spawn(path.resolve('target/debug/ext-models-mcp'),['mcp'],{cwd:dir,env:{...process.env,HOME:dir,TMPDIR:dir,EXT_MODELS_MONITOR:'link',CLAUDE_BIN:cli,EXT_MODELS_ADAPTIVE:'off',EXT_MODELS_MAX_JOBS:'5',EXT_MODELS_MAX_DEPTH:'2',EXT_MODELS_TREE_NODES:'7',EXT_MODELS_MAX_BATCHES:'2',EXT_MODELS_MCP_UI:'on'}});
let counter=0,logs='',acks=0,browser;
const pending=new Map();
proc.stderr.on('data',s=>logs+=s);
require('node:readline').createInterface({input:proc.stdout}).on('line',s=>{
 const m=JSON.parse(s);pending.get(m.id)?.(m.result);pending.delete(m.id)
});
const rpc=(method,params)=>new Promise(resolve=>{
 const id=++counter;pending.set(id,resolve);
 proc.stdin.write(JSON.stringify({jsonrpc:'2.0',id,method,params})+'\n')
});
const call=(name,args)=>rpc('tools/call',{name,arguments:args});
const wait=ms=>new Promise(r=>setTimeout(r,ms));
async function until(fn){for(let i=0;i<100;i++){if(await fn())return;await wait(80)}throw Error('Timed out: '+fn)}
const args={harness:'claude',prompt:'NO_PROMPT',cwd:dir,timeout_ms:20000};
const deadline=setTimeout(()=>{proc.kill();process.exit(1)},30000);
(async()=>{
 browser=await chromium.launch({executablePath:process.env.CHROME_BIN});
 const page=await browser.newPage();
 await rpc('initialize',{clientInfo:{name:'test'},capabilities:{experimental:{subagentMonitor:{tracksToCompletion:true,collectsResults:true}}}});
 await page.exposeFunction('tool',async p=>{
   if(p.arguments.presented)acks++;
   const result=await rpc('tools/call',p);
   return result;
 });
 await page.evaluate(html=>{
   const frame=document.createElement('iframe');frame.width=800;frame.height=600;frame.sandbox='allow-scripts';
   window.send=m=>frame.contentWindow.postMessage({jsonrpc:'2.0',...m},'*');
   window.onmessage=async({data:m,source})=>{
    if(source!==frame.contentWindow)return;
    if(m.method==='ui/initialize')send({id:m.id,result:{protocolVersion:m.params.protocolVersion,hostContext:{displayMode:'inline'}}});
    if(m.method==='ui/notifications/initialized')window.ready=true;
    if(m.method==='tools/call')send({id:m.id,result:await tool(m.params)});
   };
   frame.srcdoc=html;document.body.append(frame)
 },fs.readFileSync('ui/run.html','utf8'));
 await page.waitForFunction(()=>window.ready);
 const result=await call('dispatch',args);
 assert.ok(result.structuredContent?.group_id,JSON.stringify(result).slice(0,280));
 await page.evaluate(result=>send({method:'ui/notifications/tool-result',params:result}),result);
 await until(()=>acks>=1);
 await wait(1950);
 assert.ok(!logs.includes('monitor link'));
 const second=(await call('dispatch',args)).structuredContent;
 assert.notEqual(second.group_id,result.structuredContent.group_id);
 const third=(await call('dispatch',args)).structuredContent;
 const legacy=await call('run_attach',{arguments:{...args,background:true}});
 assert.ok(legacy.isError || !legacy.structuredContent.runs.length);
 const exact=await call('run_attach',{arguments:{...args,background:true},turn_id:second.turn_id});
 assert.equal(exact.structuredContent.runs[0].call_id,second.call_id);
 await until(()=>logs.includes('monitor link'));
 const url=logs.match(/monitor link (http:\/\/[^\s]+)/)[1];
 const panel=await browser.newPage();await panel.goto(url);
 const snap=async id=>(await (await fetch(url+'/data/'+id)).json()).batch;
 await until(async()=> (await snap(second.group_id)).nodes.length===3);
 const b=await snap(second.group_id);
 assert.deepEqual(b.nodes.map(x=>x.depth),[0,1,2]);
 assert.equal(b.nodes[1].status,'running');
 assert.equal(b.nodes[0].session_id,'session-abc');
 assert.equal(b.nodes[2].tools[0].summary,'完成检查');
 assert.ok(!JSON.stringify(b).includes('NO_'));
 assert.equal((await fetch(new URL('/api/runs',url))).status,404);
 assert.equal((await fetch(url,{method:'POST'})).status,403);
 await panel.locator('#groups').selectOption(third.group_id);
 await panel.locator('nav button').nth(2).click({timeout:4000});
 await panel.getByText('<b>检查记录</b>',{exact:true}).waitFor({timeout:3500});
 assert.equal(await panel.locator('article pre b').count(),0);
 fs.writeFileSync(dir+'/release','');
 await until(async()=> (await snap(second.group_id)).running===0 && (await snap(third.group_id)).running===0);
 const final=await snap(second.group_id);
 assert.ok(final.nodes.every(x=>x.status==='completed'));
 assert.ok(final.nodes[0].report_received);
 assert.equal((await call('manage_run',{action:'result',call_id:third.call_id})).structuredContent.text.includes('final report'),true);
 assert.equal((logs.match(/monitor link/g)||[]).length,1);
 let parent=second.call_id;
 for (const depth of [1,2]) {
   const nested=await rpc('tools/call',{name:'dispatch',arguments:args,_meta:{parentCallId:parent}});
   const child=nested.structuredContent.call_id;
   const row=(await snap(second.group_id)).nodes.find(n=>n.call_id===child && n.id===child);
   assert.equal(row.parent,parent);
   assert.equal(row.depth,depth);
   parent=child;
 }
 // The fake harness calls the real process bridge. Only the root comes from this client.
 fs.writeFileSync(cli,`#!/bin/sh
IFS= read -r request
if [ -n "$EXT_MODELS_CHILD_CHANNEL" ]; then
  case "$request" in
    *FORK_BATCH*) "$EXT_MODELS_CHILD_BIN" delegate --batch left right >/dev/null || exit 11 ;;
    *) "$EXT_MODELS_CHILD_BIN" delegate "read marker" > /dev/null || exit 11 ;;
  esac
  case "$request" in
    *FORK_BATCH*)
      "$EXT_MODELS_CHILD_BIN" delegate followup > /dev/null || exit 12
      "$EXT_MODELS_CHILD_BIN" delegate refused > /dev/null 2>&1 && exit 13 ;;
  esac
fi
echo '{"type":"result","result":"marker"}'
`,{mode:0o700});
 const auto=(await call('dispatch',{...args,mode:'plan',capabilities:'code',delegate_to:['claude','claude']})).structuredContent;
 await until(async()=> (await snap(auto.group_id)).running===0);
 const tree=(await snap(auto.group_id)).nodes;
 assert.deepEqual(tree.map(n=>n.depth),[0,1,2]);
 const pageData=(await call('run_events',{call_id:auto.call_id,after:0})).structuredContent;
 assert.deepEqual(pageData.descendants.map(n=>n.depth),[1,2]);
 assert.ok(tree.every(n=>n.status==='completed'),JSON.stringify(tree));
 for(let i=1;i<3;i++)assert.equal(tree[i].parent,tree[i-1].id);
 const fork=(await call('dispatch',{...args,prompt:'FORK_BATCH',mode:'plan',capabilities:'code',delegate_to:['claude','claude']})).structuredContent;
 await until(async()=> (await snap(fork.group_id)).running===0);
 const branches=(await snap(fork.group_id)).nodes;
 assert.deepEqual(branches.map(n=>n.depth),[0,1,2,1,2,1,2]);
 assert.ok(branches.every(n=>n.status==='completed'));
 for(const i of [1,3,5]){
   assert.equal(branches[i].parent,branches[0].id);
   assert.equal(branches[i+1].parent,branches[i].id);
 }
 const sync={...args,background:false,keep_session:false};
 const syncResult=await rpc('tools/call',{name:'dispatch',arguments:sync});
 assert.ok(syncResult.content[0].text.includes('marker'));
 const attached=(await call('run_attach',{arguments:sync})).structuredContent;
 assert.equal(attached.runs.length,1);

 const temp=await snap(attached.group_id);
 assert.equal(temp.nodes[0].session_id,null);
 console.log('MCP, card ACK, scoped fallback, three-level tree, parallel receipts, session, privacy and results passed');
})().catch(e=>{console.error(e,logs.replace(/http:\/\/\S+/g,'[local]'));process.exitCode=1}).finally(async()=>{
 fs.writeFileSync(dir+'/release','');proc.stdin.end();await browser?.close();
 await wait(250);proc.kill();fs.rmSync(dir,{recursive:true,force:true});clearTimeout(deadline)
});
