'use strict';
// The real i18n owner, mirror and application wiring run against synthetic ports.
const assert=require('node:assert/strict'),fs=require('node:fs'),path=require('node:path'),Module=require('node:module');
if(!globalThis.__reworkGuard){console.log('SKIP: synthetic pre-import guard required');process.exit(0);}
const root=process.env.REWORK_FIXTURE_SOURCE || process.env.REWORK_SOURCE,ts=require(path.join(root,'node_modules/typescript'));
const manifest=JSON.parse(fs.readFileSync(path.join(root,'frontend/src/i18n/languages.json'),'utf8'));
const listeners=new Map(),actions=new Map(),notices=[];
let local='zh',server={ownerId:101,language:'fr',revision:4},writes=0,initializations=0;
global.window={location:{hash:'',pathname:'/',search:''},requestIdleCallback:()=>1,
 addEventListener:(type,cb)=>{const list=listeners.get(type)||[];list.push(cb);listeners.set(type,list);},
 dispatchEvent:event=>{for(const cb of listeners.get(event.type)||[])cb(event);return true;}};
global.document={cookie:'',documentElement:{},querySelectorAll:()=>[],getElementById:()=>null};
global.localStorage={getItem:()=>local,setItem:(_key,value)=>{local=value;}};
global.CustomEvent=class{constructor(type,opts={}){this.type=type;this.detail=opts.detail;}};
global.Event=class{constructor(type){this.type=type;}};
global.fetch=async()=>({ok:true,json:async()=>({'settings.language':'Language','modelCatalog.aa.statusUnavailable':'Sync failed','folder.settings.retry':'Retry'})});
const users={
 initializeUiLanguage:async()=>{initializations++;return {...server};},readUiLanguage:async()=>({...server}),
 setUiLanguage:async(owner,language,revision)=>{assert.equal(owner,101);assert.equal(revision,server.revision);writes++;server={ownerId:owner,language,revision:revision+1};return {...server};}
};
const loaded={},original=Module._load;
class ApiError extends Error {constructor(status){super();this.status=status;}}
Module._load=function(request,parent,main){
 if(request==='./languages.generated')return {DEFAULT_UI_LANGUAGE:manifest.default,UI_LANGUAGES:manifest.languages.map(x=>({...x,catalogUrl:'synthetic:'+x.code}))};
 if(request==='./i18n')return loaded.i18n;if(request==='./i18n/language-mirror')return loaded.mirror;
 if(request==='./runtime/app-runtime.js')return {runtimeReady:Promise.resolve(),getRuntimeService:name=>name==='Api'?{users}:name==='initCurrentUserId'?async()=>101:undefined,resolveRuntimeAction(){},setRuntimeService(){}};
 if(request==='./ui')return {toast:(text)=>{const h={el:{isConnected:true,appendChild(button){h.retry=button.onClick;}},dismiss(){h.el.isConnected=false;}};notices.push({text,handle:h});return h;},createButton:options=>options};
 if(request==='./action-registry')return {registerAction:(name,fn)=>actions.set(name,fn),installActionRegistry(){},resolveRegisteredAction(){}};
 if(request==='./feature-registry')return {connectFeatureRuntime(){},getFeatureBinding(){}};
 if(request==='./api/transport')return {ApiError,installLegacyApiBindings(){},request(){}};
 if(request==='./application-shell/page-host')return {goToWorkspace(){},installWorkspaceNavigation(){},showWorkspace(){},workspacePath(){}};
 if(request==='./core/feature-load-recovery')return {createFeatureLoadRecovery:()=>({attemptRecovery:()=>false,consumePendingFeature:()=>null}),installFeatureLoadRecovery(){}};
 if(request==='./core/feature-module-cache')return {createFeatureModuleCache:()=>async()=>({})};
 if(request==='./features/ui-nav')return {jumpToPage(){}};if(request==='./boot-splash')return {startBootSplash(){}};
 return original.call(this,request,parent,main);
};
function load(file){const source=fs.readFileSync(path.join(root,file),'utf8');const code=ts.transpileModule(source,{compilerOptions:{module:ts.ModuleKind.CommonJS,target:ts.ScriptTarget.ES2020}}).outputText;const m=new Module(path.join(root,file),module);m.filename=path.join(root,file);m.paths=module.paths;m._compile(code,m.filename);return m.exports;}
loaded.i18n=load('frontend/src/i18n/index.ts');loaded.mirror=load('frontend/src/i18n/language-mirror.ts');
const app=load('frontend/src/application.ts');
const flush=async()=>{for(let i=0;i<40;i++)await Promise.resolve();};
(async()=>{
 await loaded.i18n.ready();await app.startApplication();await flush();
 assert.equal(initializations,1);assert.equal(writes,0);assert.equal(server.language,'fr');assert.equal(notices.length,1);
 assert.equal(local,'zh');notices[0].handle.retry();await flush();
 assert.equal(initializations,1,'confirmed mismatch retry must not loop create-only');
 assert.equal(writes,1);assert.deepEqual(server,{ownerId:101,language:'zh',revision:5});assert.equal(local,'zh');
 assert.equal(notices[0].handle.el.isConnected,false);
 actions.get('_onLanguageChange')('en');await flush();assert.equal(local,'en');assert.equal(server.language,'en');
 console.log('synthetic actual UI wiring: mismatch retry + fresh selection passed');
})().catch(error=>{console.error(error);process.exitCode=1;});
