'use strict';
// Synthetic-only executable specification; callers provide an isolated guard.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const Module = require('node:module');
if (!globalThis.__reworkGuard) { console.log('SKIP: synthetic pre-import guard required'); process.exit(0); }
const root = process.env.REWORK_SOURCE;
const ts = require(path.join(root, 'node_modules/typescript'));
const filename = path.join(root, 'frontend/src/i18n/language-mirror.ts');
const source = fs.readFileSync(filename, 'utf8');
const code = ts.transpileModule(source, {compilerOptions:{module:ts.ModuleKind.CommonJS,target:ts.ScriptTarget.ES2020}}).outputText;
const mod = new Module(filename + '.synthetic', module);
mod.filename=filename; mod.paths=module.paths; mod._compile(code, filename);
const {createLanguageMirror} = mod.exports;
const flush = async () => {for (let i=0;i<40;i++) await Promise.resolve();};
const deferred = () => {let resolve,reject;const promise=new Promise((a,b)=>{resolve=a;reject=b;});return {promise,resolve,reject};};
const clash=()=>Object.assign(new Error('synthetic conflict'),{status:409});
function store(language='fr'){
 let row={ownerId:101,language,revision:1};
 return {read:()=>({...row}),init:()=>({...row}),put:(owner,language,version)=>{
   if(version!==row.revision)throw clash();
   row={ownerId:owner,language,revision:version+1};return {...row};
 }};
}
function ports(db, overrides={}){
 const statuses=[];let puts=0;
 return {statuses,get puts(){return puts;},owner:async()=>101,
 read:async()=>db.read(),initialize:async()=>db.init(),
 write:async(owner,language,version)=>{puts++;return db.put(owner,language,version);},
 isConflict:error=>error?.status===409,isLanguage:lang=>['en','fr','zh','ja'].includes(lang),
 status:status=>statuses.push(status),...overrides};
}
async function mismatchIsRecoverable(){
 const db=store('fr'), p=ports(db), m=createLanguageMirror(p);
 m.initialize('en');await flush();
 assert.equal(db.read().language,'fr','boot must not silently overwrite another device');
 assert.equal(p.puts,0);
 assert.equal(p.statuses.at(-1),'mismatch','UI must distinguish mismatch from failed create-only init');
 m.choose('en');await flush();
 assert.deepEqual(db.read(),{ownerId:101,language:'en',revision:2});assert.equal(p.statuses.at(-1),'synced');
 m.dispose();
}
async function equalValueStillFencesLostAck(){
 const db=store('zh'), entered=deferred();let finishOld;
 const p=ports(db,{write:(owner,language,version,signal)=>{
   if(language!=='en')return Promise.resolve(db.put(owner,language,version));
   return new Promise((resolve,reject)=>{
     finishOld=()=>{try{resolve(db.put(owner,language,version));}catch(e){reject(e);}};
     signal.addEventListener('abort',()=>reject(Error('synthetic lost ack')),{once:true});entered.resolve();
   });
 }});
 const m=createLanguageMirror(p);m.choose('en');await entered.promise;m.choose('zh');await flush();finishOld();await flush();
 assert.deepEqual(db.read(),{ownerId:101,language:'zh',revision:2});assert.equal(p.statuses.at(-1),'synced');m.dispose();
}
async function twoDevicesRebase(){
 const db=store('zh'), waiting=[],ready=deferred();
 function write(owner,language,version){
   if(version!==1)return Promise.resolve(db.put(owner,language,version));
   return new Promise((resolve,reject)=>{waiting.push(()=>{try{resolve(db.put(owner,language,version));}catch(e){reject(e);}});if(waiting.length===2)ready.resolve();});
 }
 const a=ports(db,{write}),b=ports(db,{write}),ma=createLanguageMirror(a),mb=createLanguageMirror(b);
 ma.choose('en');mb.choose('ja');await ready.promise;waiting[0]();await flush();waiting[1]();await flush();
 assert.deepEqual(db.read(),{ownerId:101,language:'ja',revision:3});assert.equal(b.statuses.at(-1),'synced');ma.dispose();mb.dispose();
}
(async()=>{await mismatchIsRecoverable();await equalValueStillFencesLostAck();await twoDevicesRebase();console.log('3 synthetic recovery/race cases passed');})().catch(error=>{console.error(error);process.exitCode=1;});
