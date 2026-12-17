/** Executable specifications for the office game engine's pure modules:
 * the loop's frame-time stepping, sleep/keyframe/catch-up semantics and camera math. */
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs'),path=require('node:path'),ts=require('typescript');
function load(file){
 const js=ts.transpileModule(fs.readFileSync(path.resolve(__dirname,'..',file),'utf8'),{compilerOptions:{module:ts.ModuleKind.CommonJS,target:ts.ScriptTarget.ES2022}}).outputText;
 const exports={};new Function('require','exports',js)(()=>({}),exports);return exports;
}
const {createGameLoop,STEP_MS,MAX_FRAME_MS}=load('engine/loop.ts');
const camera=load('engine/camera.ts');
function scheduler(){
 const frames=new Map(),timers=new Map();let id=0;
 return {frames,timers,
  ports:{frames:{request:fn=>{frames.set(++id,fn);return id;},cancel:i=>frames.delete(i)},timers:{set:(fn,ms)=>{timers.set(++id,{fn,ms});return id;},clear:i=>timers.delete(i)}},
  frame(now){const fns=[...frames.values()];frames.clear();fns.forEach(fn=>fn(now));},
  fire(){const entries=[...timers.values()];timers.clear();entries.forEach(entry=>entry.fn());}};
}
const near=(a,b)=>assert.ok(Math.abs(a-b)<1e-6,`${a} != ${b}`);

const sum=list=>list.reduce((total,value)=>total+value,0);

test('every frame advances exactly its visible time in steps of at most STEP_MS and renders once',()=>{
 const s=scheduler(),steps=[],renders=[];let busy=true;
 const loop=createGameLoop({...s.ports,visible:()=>true,step:dt=>steps.push(dt),render:now=>renders.push(now),nextWake:()=>busy?0:Infinity});
 loop.wake();assert.equal(s.frames.size,1);
 s.frame(1000);assert.equal(steps.length,0,'the first frame after sleep only renders');
 s.frame(1000+STEP_MS*2.5);near(sum(steps),STEP_MS*2.5);assert.equal(steps.length,3);assert.ok(steps.every(dt=>dt<=STEP_MS));
 s.frame(1000+STEP_MS*3);near(sum(steps),STEP_MS*3);
 assert.equal(renders.length,3);
 // A stalled tab replays at most MAX_FRAME_MS of simulation in one burst.
 const before=sum(steps);s.frame(1000+STEP_MS*3+60_000);near(sum(steps)-before,MAX_FRAME_MS);assert.ok(steps.every(dt=>dt<=STEP_MS));
 busy=false;s.frame(70_000);assert.equal(s.frames.size,0);assert.equal(s.timers.size,0,'an idle world owns no callbacks');
 loop.dispose();
});

test('motion never judders: no frame drops or doubles a step when frame times do not divide into steps',()=>{
 // A 60 Hz display's frames with timestamps coarsened to 0.1 ms (16.7, 16.6, 16.7, ...), and a 144 Hz display.
 for(const period of [1000/60,1000/144]){
  const s=scheduler();let advanced=0;
  const loop=createGameLoop({...s.ports,visible:()=>true,step:dt=>{advanced+=dt;},render(){},nextWake:()=>0});
  loop.wake();
  let previous=Math.round(1000*10)/10;s.frame(previous);
  for(let index=1;index<=240;index++){
   const now=Math.round((1000+index*period)*10)/10;
   advanced=0;s.frame(now);
   near(advanced,now-previous);
   previous=now;
  }
  loop.dispose();
 }
});

test('a world with only keyframes sleeps on one timer and resumes without replaying slept time',()=>{
 const s=scheduler();let steps=0;const wake=[0,0,250,Infinity];let call=0;
 const loop=createGameLoop({...s.ports,visible:()=>true,step:()=>{steps++;},render(){},nextWake:()=>wake[Math.min(call++,wake.length-1)]});
 loop.wake();s.frame(0);s.frame(STEP_MS);assert.equal(steps,1);
 s.frame(STEP_MS*2);assert.equal(s.frames.size,0);assert.equal(s.timers.size,1);assert.equal([...s.timers.values()][0].ms,250);
 s.fire();assert.equal(s.frames.size,1);
 s.frame(5000);assert.equal(steps,2,'the keyframe render after a sleep does not step slept time');
 assert.equal(s.frames.size+s.timers.size,0);assert.deepEqual(loop.pending(),{frame:false,timer:false});
 loop.dispose();
});

test('hidden worlds and disposed loops schedule nothing',()=>{
 const s=scheduler();let visible=false;
 const loop=createGameLoop({...s.ports,visible:()=>visible,step(){},render(){},nextWake:()=>0});
 loop.wake();assert.equal(s.frames.size,0);
 visible=true;loop.wake();assert.equal(s.frames.size,1);loop.stop();assert.equal(s.frames.size,0);
 loop.wake();loop.dispose();assert.equal(s.frames.size,0);loop.wake();assert.equal(s.frames.size,0);
});

test('zoom 1 fits the room height inside the HUD frame, centered between the insets',()=>{
 const c=camera.createCamera(960,720);camera.resizeCamera(c,1600,900);
 near(camera.cameraScale(c),1.25);
 const topLeft=camera.worldToScreen(c,{x:0,y:0});near(topLeft.x,200);near(topLeft.y,0);
 camera.setInsets(c,{top:60,bottom:90,left:100,right:0});
 near(camera.cameraScale(c),750/720);
 const center=camera.worldToScreen(c,{x:480,y:360});near(center.x,850);near(center.y,435);
 assert.equal(camera.overflows(c),false);
 const back=camera.screenToWorld(c,camera.worldToScreen(c,{x:123,y:456}));near(back.x,123);near(back.y,456);
});

test('portrait frames overflow horizontally, pan within bounds and keep zoom anchors fixed',()=>{
 const c=camera.createCamera(960,720);camera.resizeCamera(c,390,844);
 assert.equal(camera.overflows(c),true);
 const scale=camera.cameraScale(c),halfWidth=390/scale/2;
 camera.panBy(c,10_000,0);near(c.x,halfWidth);
 camera.panBy(c,-10_000,0);near(c.x,960-halfWidth);
 camera.centerOn(c,{x:100,y:100});near(c.x,halfWidth);near(c.y,360);
 const wide=camera.createCamera(960,720);camera.resizeCamera(wide,1600,900);
 const anchor={x:400,y:300},before=camera.screenToWorld(wide,anchor);
 camera.zoomAt(wide,2,anchor);const after=camera.screenToWorld(wide,anchor);near(after.x,before.x);near(after.y,before.y);
 camera.zoomAt(wide,100,anchor);assert.equal(wide.zoom,camera.MAX_ZOOM);
 camera.zoomAt(wide,.0001,anchor);assert.equal(wide.zoom,1);near(wide.x,480);near(wide.y,360);
 camera.zoomAt(wide,2,anchor);camera.resetCamera(wide);assert.equal(wide.zoom,1);near(wide.x,480);
});

const {JSDOM}=require('jsdom');
function loadTree(name,parent=path.resolve(__dirname,'..','index.ts'),cache=new Map()){
 const full=path.resolve(path.dirname(parent),name.endsWith('.ts')?name:name+'.ts');
 if(cache.has(full))return cache.get(full);
 const exports={};cache.set(full,exports);
 const js=ts.transpileModule(fs.readFileSync(full,'utf8'),{compilerOptions:{module:ts.ModuleKind.CommonJS,target:ts.ScriptTarget.ES2022}}).outputText;
 new Function('require','exports',js)(dep=>loadTree(dep,full,cache),exports);return exports;
}
test('the accessible target layer follows the world while HUD insets ease, not only on the first frame',async()=>{
 const d=new JSDOM('<div id="host"></div>',{pretendToBeVisual:true});
 Object.assign(global,{window:d.window,document:d.window.document});
 d.window.HTMLCanvasElement.prototype.getContext=()=>null;
 const stage=loadTree('engine/stage').mountStage(document.getElementById('host'),{label:'Stage',fontFamily:'sans-serif'});
 stage.setScene({width:960,height:720,backdrop:()=>undefined,step(){},draw(){},nextWake:()=>Infinity,hit:()=>'',activate(){},
  targets:()=>[{id:'desk',label:'Desk',x:400,y:300,width:40,height:20}]});
 const button=()=>document.querySelector('.evo-target[data-target=desk]');
 const layer=()=>document.querySelector('.evo-stage-targets');
 const screenPos=()=>{
  const m=/translate3d\(([^,]+)px,\s*([^,]+)px,\s*0(?:px)?\)\s*scale\(([^)]+)\)/.exec(layer().style.transform||'');
  assert.ok(m,`expected composited transform on layer, got ${layer().style.transform}`);
  const ox=parseFloat(m[1]),oy=parseFloat(m[2]),s=parseFloat(m[3]);
  return {x:ox+parseFloat(button().style.left)*s,y:oy+parseFloat(button().style.top)*s};
 };
 const settled=async check=>{
  const deadline=Date.now()+20000;
  while(Date.now()<deadline&&!(check()&&!stage.metrics().pending.frame))await new Promise(resolve=>setTimeout(resolve,16));
  assert.ok(check(),'stage settled');
 };
 const expected=()=>camera.worldToScreen(stage.camera,{x:400,y:300});
 await settled(()=>!!button());
 near(parseFloat(button().style.left),400);
 near(screenPos().x,expected().x);
 // Live motion eases the inset over many frames; only the layer transform moves while target buttons stay in world space.
 stage.setInsets({top:0,right:400,bottom:0,left:0});
 await settled(()=>stage.camera.insets.right===400);
 near(parseFloat(button().style.left),400);
 near(screenPos().x,expected().x);near(screenPos().y,expected().y);
 assert.ok(Math.abs(screenPos().x-400)>100,'the docked window moved the world');
 stage.dispose();d.window.close();
});

test('spatial navigation picks the nearest target inside the pressed direction, else the nearest on that side',()=>{
 const {nearestInDirection}=load('engine/targets.ts');
 const targets=[{x:0,y:0,id:'a'},{x:100,y:4,id:'b'},{x:60,y:200,id:'c'},{x:-90,y:0,id:'d'}];
 assert.equal(nearestInDirection(targets[0],targets.slice(1),'right')?.id,'b');
 assert.equal(nearestInDirection(targets[0],targets.slice(1),'down')?.id,'c');
 assert.equal(nearestInDirection(targets[0],targets.slice(1),'left')?.id,'d');
 assert.equal(nearestInDirection(targets[0],targets.slice(1),'up'),null);
});

test('a camera that fits the view keeps its scale under a docked panel and pans within what stays visible',()=>{
 const c=camera.createCamera(1600,900);c.fit='contain';c.fitTo='view';camera.resizeCamera(c,1600,900);
 near(camera.cameraScale(c),1);assert.equal(camera.overflows(c),false);
 camera.setInsets(c,{top:0,right:600,bottom:0,left:0});
 near(camera.cameraScale(c),1);assert.equal(camera.overflows(c),true,'the panel crops the floor');
 camera.panBy(c,-10_000,0);near(c.x,1600-500);
 const framed=camera.createCamera(1600,900);framed.fit='contain';camera.resizeCamera(framed,1600,900);
 camera.setInsets(framed,{top:0,right:600,bottom:0,left:0});near(camera.cameraScale(framed),1000/1600);
});

test('arrow keys move focus between targets on a targets stage and the camera follows it again',async()=>{
 const d=new JSDOM('<div id="host"></div>',{pretendToBeVisual:true});
 Object.assign(global,{window:d.window,document:d.window.document});
 d.window.HTMLCanvasElement.prototype.getContext=()=>null;
 const stage=loadTree('engine/stage').mountStage(document.getElementById('host'),{label:'Stage',fontFamily:'sans-serif',gestures:'camera',navigation:'targets'});
 const targets=[{id:'left',label:'Left',x:100,y:300,width:40,height:20},{id:'right',label:'Right',x:700,y:310,width:40,height:20},
  {id:'below',label:'Below',x:120,y:600,width:40,height:20}];
 let steps=0;
 stage.setScene({width:960,height:720,backdrop:()=>undefined,step(_dt,input){if(input.axis.x||input.axis.y)steps++;},draw(){},nextWake:()=>Infinity,
  hit:()=>'',activate(){},targets:()=>targets});
 const deadline=Date.now()+20000;
 while(Date.now()<deadline&&!document.querySelector('.evo-target[data-target=below]'))await new Promise(resolve=>setTimeout(resolve,16));
 const press=key=>document.activeElement.dispatchEvent(new d.window.KeyboardEvent('keydown',{key,code:key,bubbles:true}));
 document.querySelector('.evo-target[data-target=left]').focus();
 press('ArrowRight');assert.equal(document.activeElement.dataset.target,'right');
 press('ArrowLeft');assert.equal(document.activeElement.dataset.target,'left');
 press('ArrowDown');assert.equal(document.activeElement.dataset.target,'below');
 press('KeyD');assert.equal(steps,0,'a targets stage has no held movement');
 stage.dispose();d.window.close();
});

test('loop rounds fractional positive wake intervals up to >= 1ms to avoid beat-boundary double wakes',()=>{
 const s=scheduler();
 let wakes=[0.2,124.3,Infinity],idx=0;
 const loop=createGameLoop({...s.ports,visible:()=>true,step(){},render(){},nextWake:()=>wakes[Math.min(idx++,wakes.length-1)]});
 loop.wake();s.frame(100);
 assert.equal(s.timers.size,1);
 assert.equal([...s.timers.values()][0].ms,1,'0.2ms wake rounds up to 1ms');
 s.fire();s.frame(101);
 assert.equal([...s.timers.values()][0].ms,125,'124.3ms wake rounds up to 125ms');
 loop.dispose();
});

test('worldToScreenInto and screenRectToWorld match worldToScreen/screenToWorld at zoomed pan positions',()=>{
 const c=camera.createCamera(1600,900);camera.resizeCamera(c,1200,720);
 camera.zoomAt(c,2,{x:600,y:360});camera.panBy(c,-120,80);
 const out={x:0,y:0};
 const expected=camera.worldToScreen(c,{x:420,y:310});
 camera.worldToScreenInto(c,420,310,out);
 near(out.x,expected.x);near(out.y,expected.y);
 const rect=camera.screenRectToWorld(c,{x:100,y:80,width:240,height:160});
 const tl=camera.screenToWorld(c,{x:100,y:80}),br=camera.screenToWorld(c,{x:340,y:240});
 near(rect.x,tl.x);near(rect.y,tl.y);near(rect.width,br.x-tl.x);near(rect.height,br.y-tl.y);
});

test('opaque stages skip clearRect/backdrop, prune removed target dataset keys, and route shortcuts',async()=>{
 const d=new JSDOM('<div id="host"></div>',{pretendToBeVisual:true});
 Object.assign(global,{window:d.window,document:d.window.document});
 let clears=0,backdrops=0,contextCalls=[];
 const fakeCtx={
  canvas:{width:960,height:720},
  setTransform(){},clearRect(){clears++;},fillRect(){},strokeRect(){},beginPath(){},moveTo(){},lineTo(){},
  arc(){},ellipse(){},quadraticCurveTo(){},closePath(){},fill(){},stroke(){},save(){},restore(){},
  setLineDash(){},measureText:t=>({width:t.length*7}),fillText(){},drawImage(){},
  createRadialGradient:()=>({addColorStop(){}}),
 };
 d.window.HTMLCanvasElement.prototype.getContext=(type,opts)=>{contextCalls.push([type,opts]);return fakeCtx;};
 const stage=loadTree('engine/stage').mountStage(document.getElementById('host'),{label:'Stage',fontFamily:'sans-serif',gestures:'camera',navigation:'targets'});
 let targets=[{id:'p1',label:'Worker',x:100,y:100,width:40,height:40,data:{person:'p1',emphasis:'decision'}}];
 const shortcuts=[],zooms=[];
 stage.setScene({
  width:960,height:720,opaque:true,
  backdrop(){backdrops++;return undefined;},
  step(){},draw(){},nextWake:()=>Infinity,hit:()=>'',activate(){},
  targets:()=>targets,
  shortcut(key){shortcuts.push(key);return key==='m';},
  onViewChange(z){zooms.push(z);},
 });
 const waitFrame=()=>new Promise(r=>setTimeout(r,40));
 await waitFrame();
 assert.equal(clears,0,'opaque scene skips clearRect');
 assert.equal(backdrops,0,'opaque scene skips backdrop');
 assert.deepEqual(contextCalls,[['2d',{alpha:false}]],'opaque scene requests { alpha: false } 2D context');
 const btn=document.querySelector('.evo-target[data-target=p1]');
 assert.equal(btn.dataset.emphasis,'decision');
 targets=[{id:'p1',label:'Worker',x:100,y:100,width:40,height:40,data:{person:'p1'}}];
 stage.wake();await waitFrame();
 assert.equal('emphasis' in btn.dataset,false,'stale dataset key is deleted when omitted');
 document.getElementById('host').focus();
 const press=key=>document.getElementById('host').dispatchEvent(new d.window.KeyboardEvent('keydown',{key,code:key,bubbles:true}));
 press('+');assert.ok(stage.camera.zoom>1);
 press('r');assert.equal(stage.camera.zoom,1);
 press('m');assert.deepEqual(shortcuts,['m']);
 assert.ok(zooms.length>=2);
 stage.dispose();d.window.close();
});

test('syncTargets batches newly created evo-target buttons via DocumentFragment and preserves order on updates',async()=>{
 const d=new JSDOM('<div id="host"></div>',{pretendToBeVisual:true});
 Object.assign(global,{window:d.window,document:d.window.document});
 d.window.HTMLCanvasElement.prototype.getContext=()=>null;
 const stage=loadTree('engine/stage').mountStage(document.getElementById('host'),{label:'Stage',fontFamily:'sans-serif'});
 const layer=document.querySelector('.evo-stage-targets');
 let liveInserts=0;
 const origAppend=layer.appendChild.bind(layer);
 const origInsert=layer.insertBefore.bind(layer);
 layer.appendChild=node=>{liveInserts++;return origAppend(node);};
 layer.insertBefore=(node,ref)=>{liveInserts++;return origInsert(node,ref);};
 let targets=['a','b','c','d'].map((id,i)=>({id,label:id,x:i*20,y:0,width:10,height:10}));
 stage.setScene({width:960,height:720,backdrop:()=>undefined,step(){},draw(){},nextWake:()=>Infinity,hit:()=>'',activate(){},targets:()=>targets});
 const waitFrame=()=>new Promise(r=>setTimeout(r,40));
 await waitFrame();
 assert.deepEqual([...layer.children].map(el=>el.dataset.target),['a','b','c','d']);
 assert.equal(liveInserts,1,'initial batch inserts all new buttons via one DocumentFragment');
 targets=['n1','b','n2','n3','a','n4'].map((id,i)=>({id,label:id,x:i*20,y:0,width:10,height:10}));
 stage.wake();await waitFrame();
 assert.deepEqual([...layer.children].map(el=>el.dataset.target),['n1','b','n2','n3','a','n4']);
 stage.dispose();d.window.close();
});

test('painter caches binary-search text clips and renders all semantic emotes and marquee frames',()=>{
 const {createPainter}=load('engine/paint.ts');
 let measureCalls=0;
 const texts=[];
 const ctx={
  font:'',fillStyle:'',strokeStyle:'',lineWidth:1,lineCap:'',lineJoin:'',textAlign:'',textBaseline:'',globalAlpha:1,
  setLineDash(){},save(){},restore(){},beginPath(){},moveTo(){},lineTo(){},arc(){},arcTo(){},ellipse(){},quadraticCurveTo(){},
  closePath(){},fill(){},stroke(){},fillRect(){},strokeRect(){},fillText(t){texts.push(t);},
  measureText(s){measureCalls++;return {width:s.length*8};},
 };
 const p=createPainter('sans-serif');
 p.plate(ctx,'A very long engineering task title for caching',100,100,'default');
 const afterFirst=measureCalls;
 p.plate(ctx,'A very long engineering task title for caching',100,100,'default');
 assert.equal(measureCalls,afterFirst,'cached plate clip makes zero measureText calls on repeat');
 assert.ok(texts[0].endsWith('…'));
 for(const kind of ['work','think','ask','compute','hourglass','alert','fail','code','test','deliver','report','quota']){
  p.emote(ctx,100,100,kind,0);
 }
 p.marquee(ctx,{x:10,y:20,width:120,height:80});
});

test('stage ignores zero-sized ResizeObserver entries without reading host layout, resizing, or waking the loop',()=>{
 const prevResizeObserver=global.ResizeObserver;
 const prevWindow=global.window,prevDocument=global.document;
 const d=new JSDOM('<div id="host"></div>',{pretendToBeVisual:true});
 const frames=new Map();let nextFrameId=1,rafCalls=0;
 d.window.requestAnimationFrame=fn=>{rafCalls++;const id=nextFrameId++;frames.set(id,fn);return id;};
 d.window.cancelAnimationFrame=id=>frames.delete(id);
 const flushFrames=now=>{const batch=[...frames.values()];frames.clear();batch.forEach(fn=>fn(now));};
 d.window.HTMLCanvasElement.prototype.getContext=()=>null;
 const observers=[];
 class FakeResizeObserver{
  constructor(cb){this.cb=cb;this.targets=new Set();observers.push(this);}
  observe(target){this.targets.add(target);}
  unobserve(target){this.targets.delete(target);}
  disconnect(){this.targets.clear();}
 }
 global.ResizeObserver=FakeResizeObserver;
 d.window.ResizeObserver=FakeResizeObserver;
 Object.assign(global,{window:d.window,document:d.window.document});
 const host=document.getElementById('host');
 let clientWidthReads=0,clientHeightReads=0,hostWidth=640,hostHeight=480;
 Object.defineProperty(host,'clientWidth',{configurable:true,get:()=>{clientWidthReads++;return hostWidth;}});
 Object.defineProperty(host,'clientHeight',{configurable:true,get:()=>{clientHeightReads++;return hostHeight;}});
 let stage;
 try{
  stage=loadTree('engine/stage').mountStage(host,{label:'Stage',fontFamily:'sans-serif'});
  const zooms=[];
  stage.setScene({width:960,height:720,backdrop:()=>undefined,step(){},draw(){},nextWake:()=>Infinity,hit:()=>'',activate(){},
   targets:()=>[],onViewChange(z){zooms.push(z);}});
  const hostObserver=observers.find(o=>o.targets.has(host));
  assert.ok(hostObserver,'stage observes host with ResizeObserver');
  const canvas=host.querySelector('canvas');
  hostObserver.cb([{target:host,contentRect:{width:1280,height:720}}],hostObserver);
  flushFrames(16);
  assert.equal(canvas.width,1280);assert.equal(canvas.height,720);
  assert.equal(stage.metrics().pending.frame,false);

  const resizesBefore=stage.metrics().resizes;
  const zoomsBefore=zooms.length;
  clientWidthReads=0;clientHeightReads=0;rafCalls=0;
  for(const [width,height] of [[0,0],[100,0],[0,100]]){
   hostObserver.cb([{target:host,contentRect:{width,height}}],hostObserver);
  }
  assert.equal(clientWidthReads,0,'zero-sized RO entries do not read host.clientWidth');
  assert.equal(clientHeightReads,0,'zero-sized RO entries do not read host.clientHeight');
  assert.equal(canvas.width,1280);assert.equal(canvas.height,720);
  assert.equal(stage.metrics().resizes,resizesBefore);
  assert.equal(stage.metrics().pending.frame,false);
  assert.equal(rafCalls,0,'zero-sized RO entries do not wake the loop');
  assert.equal(zooms.length,zoomsBefore);

  // Positive entries and empty-entry calls still resize and wake the loop.
  hostObserver.cb([{target:host,contentRect:{width:800,height:600}}],hostObserver);
  assert.equal(clientWidthReads,0);assert.equal(clientHeightReads,0);
  assert.equal(canvas.width,800);assert.equal(canvas.height,600);
  assert.equal(stage.metrics().resizes,resizesBefore+1);
  assert.equal(rafCalls,1);
  flushFrames(32);

  hostWidth=720;hostHeight=540;
  hostObserver.cb([],hostObserver);
  assert.equal(clientWidthReads,1);assert.equal(clientHeightReads,1);
  assert.equal(canvas.width,720);assert.equal(canvas.height,540);
  assert.equal(stage.metrics().resizes,resizesBefore+2);
  assert.equal(rafCalls,2);
 }finally{
  stage?.dispose();
  if(prevResizeObserver===undefined)delete global.ResizeObserver;else global.ResizeObserver=prevResizeObserver;
  if(prevWindow===undefined)delete global.window;else global.window=prevWindow;
  if(prevDocument===undefined)delete global.document;else global.document=prevDocument;
  d.window.close();
 }
});
