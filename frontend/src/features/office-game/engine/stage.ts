/** Game stage: one canvas, one fixed-step loop, one camera and one gesture
 * layer hosting the active scene. Owns device-pixel backing storage (including
 * live DPR change tracking), resize, hidden/offscreen sleep, inset transitions,
 * camera follow, held movement keys, spatial target focus, marquee selection,
 * accessible button layer mirrored over scene targets, and teardown.
 * Entry: mountStage. Scenes own world state; the stage owns no task state.
 */
import { createGameLoop } from './loop';
import {
  createCamera, resizeCamera, setInsets, worldToScreen, worldToScreenInto, screenToWorld,
  screenRectToWorld, zoomAt, panBy, resetCamera, cameraScale, clampCamera, overflows,
  type Camera, type Insets, type Vec,
} from './camera';
import { attachPointer, type ScreenRect } from './pointer';
import { createPainter, type Painter } from './paint';
import { nearestInDirection, type NavDirection } from './targets';

export type StageTarget = {
  id:string;label:string;x:number;y:number;width:number;height:number;
  pressed?:boolean;
  /** The target stands for the page the user is on (aria-current="page"). */
  current?:boolean;
  data?:Record<string,string>;
};
export interface SceneFrame {
  ctx:CanvasRenderingContext2D;camera:Camera;painter:Painter;now:number;
  /** World units per CSS pixel at the current zoom. */
  pixel:number;hover:string;focus:string;still:boolean;
  world():void;screen():void;project(point:Vec):Vec;
}
export interface Scene {
  readonly width:number;readonly height:number;
  /** True when the scene paints every pixel of the view at every camera position: the stage skips its backdrop and clearRect. */
  readonly opaque?:boolean;
  backdrop():CanvasImageSource|undefined;
  step(dtMs:number,input:{axis:Vec}):void;
  draw(frame:SceneFrame):void;
  /** 0 = continuous motion; >0 = ms to the next visual change; Infinity = nothing scheduled. */
  nextWake(now:number,still:boolean):number;
  hit(point:Vec):string;
  targets():StageTarget[];
  activate(id:string,source:'pointer'|'keyboard'):void;
  tapFloor?(point:Vec):void;
  doubleTapFloor?(point:Vec):void;
  selectRect?(worldRect:{x:number;y:number;width:number;height:number},commit:boolean):void;
  shortcut?(key:string):boolean;
  onViewChange?(zoom:number):void;
  interact?():void;
  follow?():Vec|undefined;
  setStill?(still:boolean):void;
}
const MOVE_KEYS:Record<string,Vec> = {
  ArrowLeft:{x:-1,y:0},ArrowRight:{x:1,y:0},ArrowUp:{x:0,y:-1},ArrowDown:{x:0,y:1},
  KeyA:{x:-1,y:0},KeyD:{x:1,y:0},KeyW:{x:0,y:-1},KeyS:{x:0,y:1},
};
const ARROWS:Record<string,NavDirection> = {ArrowLeft:'left',ArrowRight:'right',ArrowUp:'up',ArrowDown:'down'};
/** Inset and follow easing time constant (presentation). */
const EASE_MS = 140;

export interface StageOptions {
  label:string;fontFamily?:string;
  /** 'tap' keeps a fixed camera: no drag, wheel, pinch, movement or zoom keys,
   * so a stage inside a scrolling list leaves scrolling to the page. */
  gestures?:'camera'|'tap';
  /** 'move' (the default): arrows and WASD are held movement for the scene.
   * 'targets': arrows move keyboard focus to the nearest target in that direction
   * (the camera follows the scene's focus again); there is no held movement. */
  navigation?:'move'|'targets';
  /** True when the hosted scene paints every pixel; requests an opaque 2D backing store (`{ alpha: false }`). */
  opaque?:boolean;
}

export function mountStage(host:HTMLElement,options:StageOptions) {
  host.classList.add('evo-stage');host.tabIndex=0;host.setAttribute('aria-label',options.label);
  const canvas=document.createElement('canvas');canvas.className='evo-stage-canvas';canvas.setAttribute('aria-hidden','true');
  const layer=document.createElement('div');layer.className='evo-stage-targets';layer.style.transformOrigin='0 0';
  host.replaceChildren(canvas,layer);
  let ctx:CanvasRenderingContext2D|null=options.opaque!==undefined?canvas.getContext('2d',options.opaque?{alpha:false}:undefined):null;
  let ctxInitialized=options.opaque!==undefined;
  const painter=createPainter(options.fontFamily||window.getComputedStyle(host).fontFamily||'sans-serif');
  const reduced=window.matchMedia?.('(prefers-reduced-motion: reduce)');
  const camera=createCamera(960,720);
  let scene:Scene|undefined,disposed=false,intersecting=true,motionPaused=false,dpr=1;
  let hover='',focus='',dragging=false,userCamera=false,signature='';
  let marqueeMode=false,marqueeRect:ScreenRect|null=null;
  let lastNotifiedZoom=NaN;
  // A scene that returns the same targets array under the same mapping skips DOM diffing entirely.
  let lastTargets:StageTarget[]|undefined,lastOriginX=NaN,lastOriginY=NaN,lastScale=NaN;
  let lastSnapshot:StageTarget[]|undefined;
  let lastById=new Map<string,StageTarget>();
  let insets:Insets={top:0,right:0,bottom:0,left:0},targetInsets:Insets={...insets};
  const held=new Map<string,Vec>();
  const buttons=new Map<string,HTMLButtonElement>();
  const buttonDataKeys=new Map<string,string[]>();
  const metrics={paints:0,resizes:0};
  // Cached backdrop radial vignette keyed by viewport size (zero per-frame gradient allocation).
  let vignetteCache:{w:number;h:number;grad:CanvasGradient}|null=null;
  let dprQuery:MediaQueryList|null=null;
  const still=()=>motionPaused||!!reduced?.matches;
  const visible=()=>!disposed&&!host.hidden&&!document.hidden&&intersecting;

  // Pre-allocated SceneFrame reused across frames to eliminate per-frame object & closure churn.
  let frameScale=1;
  const frameOrigin:Vec={x:0,y:0};
  const reusableFrame:SceneFrame={
    ctx:ctx!,
    camera,
    painter,
    now:0,
    pixel:1,
    hover:'',
    focus:'',
    still:false,
    world(){ctx!.setTransform(dpr*frameScale,0,0,dpr*frameScale,dpr*frameOrigin.x,dpr*frameOrigin.y);},
    screen(){ctx!.setTransform(dpr,0,0,dpr,0,0);},
    project:point=>worldToScreen(camera,point),
  };

  function notifyZoom(){
    if(camera.zoom!==lastNotifiedZoom){
      lastNotifiedZoom=camera.zoom;
      scene?.onViewChange?.(camera.zoom);
    }
  }

  const loop=createGameLoop({
    visible,
    step(dt){
      if(!scene)return;
      easeInsets(dt);
      scene.step(dt,{axis:axis()});
      const goal=followGoal();
      if(goal){const k=still()?1:1-Math.exp(-dt/EASE_MS);camera.x+=(goal.x-camera.x)*k;camera.y+=(goal.y-camera.y)*k;clampCamera(camera);}
    },
    render(now){render(now);},
    nextWake(now){
      if(!scene)return Infinity;
      if(insetsMoving()||held.size||followGoal())return 0;
      return scene.nextWake(now,still());
    },
  });
  /** A world larger than its frame keeps the scene's focus in view until the
   * human pans; the goal is clamped, so an unreachable focus never spins. */
  function followGoal():Vec|undefined {
    if(!scene||dragging||userCamera||!overflows(camera))return undefined;
    const target=scene.follow?.();if(!target)return undefined;
    const probe=clampCamera({...camera,x:target.x,y:target.y});
    return Math.abs(probe.x-camera.x)+Math.abs(probe.y-camera.y)>.5?{x:probe.x,y:probe.y}:undefined;
  }
  function axis():Vec {
    let x=0,y=0;held.forEach(value=>{x+=value.x;y+=value.y;});
    const length=Math.hypot(x,y);return length?{x:x/length,y:y/length}:{x:0,y:0};
  }
  function insetsMoving(){return (Object.keys(insets) as Array<keyof Insets>).some(key=>Math.abs(insets[key]-targetInsets[key])>.5);}
  function easeInsets(dt:number){
    if(!insetsMoving())return;
    const k=still()?1:1-Math.exp(-dt/EASE_MS);
    for(const key of Object.keys(insets) as Array<keyof Insets>)insets[key]+=(targetInsets[key]-insets[key])*k;
    if(!insetsMoving())insets={...targetInsets};
    setInsets(camera,insets);
  }
  function watchDpr(){
    dprQuery?.removeEventListener('change',onDprChange);
    dprQuery=null;
    if(disposed||typeof window.matchMedia!=='function')return;
    dprQuery=window.matchMedia(`(resolution: ${dpr}dppx)`);
    dprQuery.addEventListener('change',onDprChange,{once:true});
  }
  function onDprChange(){resize();watchDpr();}
  function resize(entries?: ResizeObserverEntry[]){
    if(disposed)return;
    const rect=entries&&entries.length>0?entries[0]?.contentRect:undefined;
    if(rect&&(rect.width<=0||rect.height<=0))return;
    const width=(rect&&rect.width)||(host.isConnected?host.clientWidth:0)||960;
    const height=(rect&&rect.height)||(host.isConnected?host.clientHeight:0)||720;
    const nextDpr=window.devicePixelRatio||1;
    const dprChanged=nextDpr!==dpr;
    dpr=nextDpr;
    const w=Math.round(width*dpr),h=Math.round(height*dpr);
    if(canvas.width!==w||canvas.height!==h){canvas.width=w;canvas.height=h;metrics.resizes++;}
    if(dprChanged)watchDpr();
    resizeCamera(camera,width,height);notifyZoom();loop.wake();
  }
  function prepareFrame(now:number):SceneFrame {
    frameScale=cameraScale(camera);
    worldToScreenInto(camera,0,0,frameOrigin);
    reusableFrame.now=now;
    reusableFrame.pixel=1/frameScale;
    reusableFrame.hover=hover;
    reusableFrame.focus=focus;
    reusableFrame.still=still();
    return reusableFrame;
  }
  function render(now:number){
    if(!scene)return;
    syncTargets();
    if(!ctx)return;
    metrics.paints++;
    if(!scene.opaque){
      ctx.setTransform(1,0,0,1,0,0);ctx.clearRect(0,0,canvas.width,canvas.height);
      ctx.setTransform(dpr,0,0,dpr,0,0);
      drawBackdrop(scene);
    } else {
      ctx.setTransform(dpr,0,0,dpr,0,0);
    }
    scene.draw(prepareFrame(now));
    if(marqueeRect){
      ctx.setTransform(dpr,0,0,dpr,0,0);
      painter.marquee(ctx,marqueeRect);
    }
    ctx.setTransform(1,0,0,1,0,0);
  }
  function drawBackdrop(scene:Scene){
    const backdrop=scene.backdrop(),w=camera.viewWidth,h=camera.viewHeight;
    ctx!.fillStyle='#1c140e';ctx!.fillRect(0,0,w,h);
    if(backdrop){
      const bw=(backdrop as HTMLCanvasElement).width||1,bh=(backdrop as HTMLCanvasElement).height||1;
      const cover=Math.max(w/bw,h/bh);
      ctx!.imageSmoothingEnabled=true;ctx!.globalAlpha=.55;
      ctx!.drawImage(backdrop,(w-bw*cover)/2,(h-bh*cover)/2,bw*cover,bh*cover);ctx!.globalAlpha=1;
    }
    if(!vignetteCache||vignetteCache.w!==w||vignetteCache.h!==h){
      const grad=ctx!.createRadialGradient(w/2,h/2,Math.min(w,h)*.2,w/2,h/2,Math.max(w,h)*.75);
      grad.addColorStop(0,'rgba(20,13,8,0.25)');grad.addColorStop(1,'rgba(20,13,8,0.8)');
      vignetteCache={w,h,grad};
    }
    ctx!.fillStyle=vignetteCache.grad;ctx!.fillRect(0,0,w,h);
  }
  function sameData(a?:Record<string,string>,b?:Record<string,string>):boolean {
    if(a===b)return true;
    if(!a||!b)return false;
    const ak=Object.keys(a),bk=Object.keys(b);
    if(ak.length!==bk.length)return false;
    for(const k of ak)if(a[k]!==b[k])return false;
    return true;
  }
  function sameTargets(a:StageTarget[]|undefined,b:StageTarget[]):boolean {
    if(!a||a.length!==b.length)return false;
    for(let i=0;i<a.length;i++){
      const x=a[i],y=b[i];
      if(x===y)continue;
      if(x.id!==y.id||x.label!==y.label||x.x!==y.x||x.y!==y.y||x.width!==y.width||x.height!==y.height
        ||x.pressed!==y.pressed||x.current!==y.current||!sameData(x.data,y.data))return false;
    }
    return true;
  }
  function syncTargets(){
    if(!scene)return;
    const scale=cameraScale(camera);
    worldToScreenInto(camera,0,0,frameOrigin);
    if(frameOrigin.x!==lastOriginX||frameOrigin.y!==lastOriginY||scale!==lastScale){
      lastOriginX=frameOrigin.x;lastOriginY=frameOrigin.y;lastScale=scale;
      layer.style.transform=`translate3d(${frameOrigin.x}px, ${frameOrigin.y}px, 0) scale(${scale})`;
    }
    const targets=scene.targets();
    if(signature&&(targets===lastTargets||sameTargets(lastSnapshot,targets)))return;
    const nextSnapshot=targets.map(t=>({...t,data:t.data?{...t.data}:undefined}));
    const nextById=new Map<string,StageTarget>();
    for(const item of nextSnapshot)nextById.set(item.id,item);
    const prevById=lastById;
    lastTargets=targets;
    lastSnapshot=nextSnapshot;
    lastById=nextById;
    signature='synced';
    const keep=new Set<string>();
    const ordered:HTMLButtonElement[]=new Array(targets.length);
    for(let index=0;index<targets.length;index++){
      const target=targets[index];
      keep.add(target.id);
      const prev=prevById.get(target.id);
      let button=buttons.get(target.id);
      const created=!button;
      if(!button){
        button=document.createElement('button');button.type='button';button.className='evo-target';button.dataset.target=target.id;
        button.addEventListener('click',()=>{if(!disposed&&button!.dataset.target)scene?.activate(button!.dataset.target,'keyboard');});
        button.addEventListener('focus',()=>{focus=target.id;loop.wake();});
        button.addEventListener('blur',()=>{if(focus===target.id){focus='';loop.wake();}});
        buttons.set(target.id,button);
        buttonDataKeys.set(target.id,[]);
      }
      if(created||!prev||prev.x!==target.x||prev.y!==target.y||prev.width!==target.width||prev.height!==target.height){
        button.style.cssText=`left:${target.x}px;top:${target.y}px;width:${target.width}px;height:${target.height}px;`;
      }
      if(created||!prev||prev.label!==target.label)button.setAttribute('aria-label',target.label);
      if(created||!prev||prev.pressed!==target.pressed){
        if(target.pressed===undefined)button.removeAttribute('aria-pressed');
        else button.setAttribute('aria-pressed',String(target.pressed));
      }
      if(created||!prev||prev.current!==target.current){
        if(target.current)button.setAttribute('aria-current','page');
        else button.removeAttribute('aria-current');
      }
      if(created||!prev||!sameData(prev.data,target.data)){
        const prevKeys=buttonDataKeys.get(target.id)||[];
        const nextData=target.data;
        if(prevKeys.length){
          for(const oldKey of prevKeys)if(!nextData||!(oldKey in nextData))delete button.dataset[oldKey];
        }
        if(nextData){
          const nextKeys=Object.keys(nextData);
          for(const key of nextKeys)if(button.dataset[key]!==nextData[key])button.dataset[key]=nextData[key];
          buttonDataKeys.set(target.id,nextKeys);
        } else if(prevKeys.length){
          buttonDataKeys.set(target.id,[]);
        }
      }
      ordered[index]=button;
    }
    for(const [id,button] of buttons)if(!keep.has(id)){button.remove();buttons.delete(id);buttonDataKeys.delete(id);}
    let fragment:DocumentFragment|null=null;
    let pendingCount=0;
    for(let index=0;index<ordered.length;index++){
      const button=ordered[index];
      if(!button.parentNode){
        if(!fragment)fragment=document.createDocumentFragment();
        fragment.appendChild(button);
        pendingCount++;
        continue;
      }
      if(fragment){
        layer.insertBefore(fragment,layer.children[index-pendingCount]||null);
        fragment=null;
        pendingCount=0;
      }
      const current=layer.children[index]||null;
      if(current!==button)layer.insertBefore(button,current);
    }
    if(fragment)layer.appendChild(fragment);
  }
  const detachPointer=attachPointer(canvas,{
    hover(point){
      const id=point&&scene?scene.hit(screenToWorld(camera,point)):'';
      const nextCursor=marqueeMode?'crosshair':id?'pointer':camera.zoom>1?'grab':'default';
      if(canvas.style.cursor!==nextCursor)canvas.style.cursor=nextCursor;
      if(id!==hover){hover=id;loop.wake();}
    },
    tap(point){
      if(!scene)return;
      host.focus({preventScroll:true});
      const world=screenToWorld(camera,point),id=scene.hit(world);
      if(id)scene.activate(id,'pointer');else scene.tapFloor?.(world);
      loop.wake();
    },
    doubleTap(point){
      if(!scene)return;
      host.focus({preventScroll:true});
      const world=screenToWorld(camera,point),id=scene.hit(world);
      if(id){
        // Keep person double-tap activation flow intact.
        scene.activate(id,'pointer');
      } else if(scene.doubleTapFloor){
        scene.doubleTapFloor(world);
      } else if(options.gestures!=='tap'){
        if(camera.zoom>1.15){resetCamera(camera);userCamera=false;}
        else {userCamera=true;zoomAt(camera,1.65,point);}
        notifyZoom();
      }
      loop.wake();
    },
    pan(dx,dy){userCamera=true;panBy(camera,dx,dy);loop.wake();},
    zoom(factor,point){userCamera=!(factor<1&&camera.zoom*factor<=1);zoomAt(camera,factor,point);notifyZoom();loop.wake();},
    dragging(active){
      dragging=active;
      canvas.dataset.dragging=String(active);
      layer.style.willChange=active?'transform':'';
    },
    marqueeActive:()=>marqueeMode,
    marquee(rect,commit){
      marqueeRect=commit?null:rect;
      if(rect&&scene?.selectRect)scene.selectRect(screenRectToWorld(camera,rect),commit);
      else if(!rect&&scene?.selectRect)scene.selectRect({x:0,y:0,width:0,height:0},false);
      loop.wake();
    },
  },{gestures:options.gestures});
  function movementTarget(event:KeyboardEvent){
    const target=event.target as Element|null;
    if(target?.closest?.('input, textarea, select, [contenteditable="true"]'))return false;
    return target===host||target===document.body||!!target?.closest?.('.evo-stage-targets');
  }
  /** Focus the target nearest to the focused one (or to the frame centre) in a direction. */
  function moveFocus(direction:NavDirection){
    if(!scene)return;
    const centers=scene.targets().map(target=>({id:target.id,x:target.x+target.width/2,y:target.y+target.height/2}));
    const current=centers.find(item=>item.id===focus);
    const from=current||screenToWorld(camera,center());
    const distance=(item:Vec)=>Math.hypot(item.x-from.x,item.y-from.y);
    const next=nearestInDirection(from,centers.filter(item=>item!==current),direction)
      ||(current?null:centers.reduce<typeof centers[number]|null>((best,item)=>!best||distance(item)<distance(best)?item:best,null));
    if(!next)return;
    userCamera=false;
    buttons.get(next.id)?.focus({preventScroll:true});
    loop.wake();
  }
  function keydown(event:KeyboardEvent){
    if(options.gestures==='tap'||event.altKey||event.ctrlKey||event.metaKey||!movementTarget(event))return;
    if(options.navigation==='targets'){
      const direction=ARROWS[event.key];
      if(direction){event.preventDefault();moveFocus(direction);return;}
    }
    const move=options.navigation==='targets'?undefined:MOVE_KEYS[event.code];
    if(move){event.preventDefault();if(!held.has(event.code)){held.set(event.code,move);userCamera=false;loop.wake();}return;}
    if(event.target===host&&(event.code==='KeyE'||event.code==='Enter'||event.code==='Space')){event.preventDefault();scene?.interact?.();loop.wake();return;}
    if(event.key==='+'||event.key==='='){zoomAt(camera,1.25,center());notifyZoom();loop.wake();return;}
    if(event.key==='-'){zoomAt(camera,.8,center());notifyZoom();loop.wake();return;}
    if(event.key==='0'||event.key==='r'||event.key==='R'){resetCamera(camera);userCamera=false;notifyZoom();loop.wake();return;}
    if(scene?.shortcut?.(event.key)){event.preventDefault();loop.wake();}
  }
  function keyup(event:KeyboardEvent){if(held.delete(event.code))loop.wake();}
  function center():Vec{return {x:camera.insets.left+(camera.viewWidth-camera.insets.left-camera.insets.right)/2,y:camera.insets.top+(camera.viewHeight-camera.insets.top-camera.insets.bottom)/2};}
  function blurWindow(){if(held.size){held.clear();loop.wake();}if(marqueeRect){marqueeRect=null;loop.wake();}}
  function visibility(){if(visible()){signature='';loop.wake();}else{held.clear();marqueeRect=null;loop.stop();}}
  function motionPreference(){scene?.setStill?.(still());loop.wake();}
  const resizeObserver=typeof ResizeObserver!=='undefined'?new ResizeObserver(resize):undefined;
  resizeObserver?.observe(host);
  const intersection=typeof IntersectionObserver!=='undefined'?new IntersectionObserver(entries=>{intersecting=entries[0]?.isIntersecting??false;visibility();}):undefined;
  intersection?.observe(host);
  document.addEventListener('visibilitychange',visibility);document.addEventListener('keydown',keydown);document.addEventListener('keyup',keyup);
  window.addEventListener('blur',blurWindow);reduced?.addEventListener('change',motionPreference);
  resize();watchDpr();
  return {
    camera,
    setScene(next:Scene){
      if(disposed)return;
      if(!ctxInitialized){
        ctxInitialized=true;
        ctx=canvas.getContext('2d',next.opaque?{alpha:false}:undefined);
        reusableFrame.ctx=ctx!;
      }
      scene=next;camera.worldWidth=next.width;camera.worldHeight=next.height;resetCamera(camera);
      userCamera=false;hover='';focus='';signature='';marqueeRect=null;lastTargets=undefined;lastSnapshot=undefined;lastById=new Map();lastOriginX=NaN;lastOriginY=NaN;lastScale=NaN;lastNotifiedZoom=NaN;
      buttons.forEach(button=>button.remove());buttons.clear();buttonDataKeys.clear();
      next.setStill?.(still());notifyZoom();loop.wake();
    },
    setInsets(next:Insets){
      if(next.top===targetInsets.top&&next.right===targetInsets.right&&next.bottom===targetInsets.bottom&&next.left===targetInsets.left)return;
      targetInsets={...next};
      if(still()||!scene){insets={...next};setInsets(camera,insets);}
      loop.wake();
    },
    setMotionPaused(paused:boolean){motionPaused=paused;host.dataset.motion=paused?'paused':'live';scene?.setStill?.(still());loop.wake();},
    setMarqueeMode(active:boolean){
      marqueeMode=active;
      host.dataset.marquee=active?'on':'off';
      if(!active&&marqueeRect){marqueeRect=null;loop.wake();}
      canvas.style.cursor=active?'crosshair':hover?'pointer':camera.zoom>1?'grab':'default';
    },
    isMarqueeMode:()=>marqueeMode,
    still,
    wake(){loop.wake();},
    resetView(){resetCamera(camera);userCamera=false;notifyZoom();loop.wake();},
    /** The camera follows the scene's focus again after the human panned or zoomed. */
    resumeFollow(){userCamera=false;loop.wake();},
    focusTarget(id:string){buttons.get(id)?.focus({preventScroll:true});},
    metrics(){return {...loop.metrics(),...metrics,pending:loop.pending(),backingPixels:canvas.width*canvas.height};},
    dispose(){
      if(disposed)return;disposed=true;loop.dispose();detachPointer();
      dprQuery?.removeEventListener('change',onDprChange);dprQuery=null;
      resizeObserver?.disconnect();intersection?.disconnect();
      document.removeEventListener('visibilitychange',visibility);document.removeEventListener('keydown',keydown);document.removeEventListener('keyup',keyup);
      window.removeEventListener('blur',blurWindow);reduced?.removeEventListener('change',motionPreference);
      buttons.clear();buttonDataKeys.clear();lastById.clear();held.clear();vignetteCache=null;canvas.width=canvas.height=0;host.replaceChildren();host.classList.remove('evo-stage');
    },
  };
}
export type Stage = ReturnType<typeof mountStage>;
