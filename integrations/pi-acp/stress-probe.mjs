import assert from 'node:assert/strict';
import { mkdir, readFile, writeFile, readdir } from 'node:fs/promises';
import { resolve, join } from 'node:path';
import { spawn } from 'node:child_process';
import { parseArgs } from 'node:util';
const { values } = parseArgs({ options: { fixture: { type: 'string' }, binary: { type: 'string' } } });
const root=resolve(values.fixture), cwd=join(root,'project');
const summary=JSON.parse(await readFile(join(root,'summary.json'),'utf8'));
const home=join(root,'ruagent');
const storage=join(home,'projects',(await readdir(join(home,'projects')))[0]);
await mkdir(join(cwd,'.pi/extensions'),{recursive:true});
await writeFile(join(cwd,'.pi/extensions/flood.ts'), `
export default function(pi) { pi.registerCommand('flood', { handler: async (_,ctx) => {
 for(let i=0;i<2500;i++) { ctx.ui.notify('FLOOD-'+i+' '+ 'x'.repeat(4096)); await new Promise(resolve=>setTimeout(resolve,1)); }
 ctx.ui.notify('FLOOD_DONE');
}}); }
`);
const child=spawn(resolve(values.binary),['--worker-timeout','1','worker','command',summary.nextTask,'/flood'],{
 cwd,env:{...process.env,RUAGENT_HOME:home,XAI_API_KEY:'unused-local-probe'},stdio:['ignore','pipe','pipe']
});
let stdout='',stderr='';child.stdout.on('data',bytes=>stdout+=bytes);child.stderr.on('data',bytes=>stderr+=bytes);
const started=Date.now();
const completed=new Promise((resolve,reject)=>{child.once('error',reject);child.once('exit',code=>resolve(code));});
const timer=setTimeout(()=>child.kill('SIGKILL'),15000);
try {
 assert.equal(await completed,0,stderr);
 const value=JSON.parse(stdout);
 assert.equal(value.native.cleanup_confirmed,true);
 assert(value.native.events_truncated || value.native.outcome.truncated || value.native.outcome.termination==='timeout');
 assert.equal(value.native.outcome.termination,'timeout');
 // Since d9715f8 the CLI result replaces native.event_log with a reference; the path lives in the task record.
 assert.deepEqual(value.native.event_log,{original_ref:`t${value.worker.task_id}/delivery`,pointer:'/pi/event_log'});
 const record=JSON.parse(await readFile(join(storage,'tasks',`${value.worker.task_id}.json`),'utf8'));
 const logBytes=(await readFile(record.pi.event_log)).length;
 assert(logBytes<=8*1024*1024);
 const marker=JSON.parse(await readFile(join(storage,'direct-worker.json'),'utf8'));
 assert.equal(marker.active,false);
 const result={outcome:'passed',termination:value.native.outcome.termination,elapsedMs:Date.now()-started,
   boundedLogBytes:logBytes,eventsTruncated:value.native.events_truncated,deliveryTruncated:value.native.outcome.truncated,cleanup:true,taskId:value.worker.task_id};
 await writeFile(join(root,'stress-summary.json'),JSON.stringify(result,null,2));
 summary.nextTask=value.worker.task_id; await writeFile(join(root,'summary.json'),JSON.stringify(summary,null,2));
 console.log(JSON.stringify(result,null,2));
} finally { clearTimeout(timer); }
