/** Pointer gestures on one element, in CSS pixels relative to its box:
 * mouse hover, tap, double-tap, drag-pan, Shift/mode marquee selection, wheel
 * zoom and two-finger pinch. The 'tap' gesture set reports hover and tap only,
 * and leaves wheel and touch scrolling to the page, for a stage that sits inside
 * a scrolling list.
 * Avoids forced layout reflow on hover/drag by caching the element's bounding
 * rect and invalidating on scroll, resize, pointerdown, and wheel.
 * Callbacks only; camera math and hit testing belong to the stage.
 * Entry: attachPointer.
 */
import type { Vec } from './camera';

/** Movement under which a press still counts as a tap (CSS px). */
export const TAP_SLOP_PX = 6;
/** Standard double-click interval (ms). */
const DOUBLE_TAP_MS = 320;
/** Maximum distance between two taps to count as a double-tap (CSS px). */
const DOUBLE_TAP_SLOP_PX = 14;
/** One standard 100px wheel notch zooms by 20%. */
const WHEEL_ZOOM_PER_PX = Math.log(1.2) / 100;

export interface ScreenRect { x:number; y:number; width:number; height:number }

export interface PointerHandlers {
  hover(point:Vec|null):void;
  tap(point:Vec,event:PointerEvent):void;
  doubleTap?(point:Vec,event:PointerEvent):void;
  pan(dx:number,dy:number):void;
  zoom(factor:number,point:Vec):void;
  dragging?(active:boolean):void;
  /** True when primary drag should draw a marquee box instead of panning. */
  marqueeActive?():boolean;
  /** Screen-space marquee rectangle during drag (`commit: false`) or on release (`commit: true`), or null when cancelled. */
  marquee?(rect:ScreenRect|null,commit:boolean):void;
}

export interface PointerOptions {gestures?:'camera'|'tap'}

function createRectReader(element:HTMLElement) {
  let rect:DOMRect|null=null;
  let dirty=true;
  const invalidate=()=>{dirty=true;};
  const resizeObserver=typeof ResizeObserver!=='undefined'?new ResizeObserver(invalidate):undefined;
  resizeObserver?.observe(element);
  window.addEventListener('resize',invalidate,{passive:true});
  window.addEventListener('scroll',invalidate,{passive:true,capture:true});
  return {
    invalidate,
    point(event:{clientX:number;clientY:number},refresh=false):Vec {
      if(refresh||dirty||!rect){rect=element.getBoundingClientRect();dirty=false;}
      return {x:event.clientX-rect.left,y:event.clientY-rect.top};
    },
    dispose(){
      resizeObserver?.disconnect();
      window.removeEventListener('resize',invalidate);
      window.removeEventListener('scroll',invalidate,true);
      rect=null;
    },
  };
}

function normalizeRect(a:Vec,b:Vec):ScreenRect {
  return {x:Math.min(a.x,b.x),y:Math.min(a.y,b.y),width:Math.abs(b.x-a.x),height:Math.abs(b.y-a.y)};
}

/** Hover and tap only: no capture, wheel, drag or pinch, so the page keeps scrolling. */
function attachTaps(element:HTMLElement,handlers:PointerHandlers):()=>void {
  const reader=createRectReader(element);
  let press:{id:number;start:Vec}|undefined;
  function down(event:PointerEvent){
    if(event.pointerType==='mouse'&&event.button!==0)return;
    press={id:event.pointerId,start:reader.point(event,true)};
  }
  function move(event:PointerEvent){
    const point=reader.point(event);
    if(press?.id===event.pointerId&&Math.hypot(point.x-press.start.x,point.y-press.start.y)>TAP_SLOP_PX)press=undefined;
    if(event.pointerType==='mouse')handlers.hover(point);
  }
  function up(event:PointerEvent){
    if(press?.id!==event.pointerId)return;
    press=undefined;handlers.tap(reader.point(event),event);
  }
  function cancel(){press=undefined;}
  function leave(event:PointerEvent){if(event.pointerType==='mouse')handlers.hover(null);}
  element.addEventListener('pointerdown',down);element.addEventListener('pointermove',move);
  element.addEventListener('pointerup',up);element.addEventListener('pointercancel',cancel);
  element.addEventListener('pointerleave',leave);
  return ()=>{
    element.removeEventListener('pointerdown',down);element.removeEventListener('pointermove',move);
    element.removeEventListener('pointerup',up);element.removeEventListener('pointercancel',cancel);
    element.removeEventListener('pointerleave',leave);press=undefined;reader.dispose();
  };
}

export function attachPointer(element:HTMLElement,handlers:PointerHandlers,options:PointerOptions={}):()=>void {
  if(options.gestures==='tap')return attachTaps(element,handlers);
  const reader=createRectReader(element);
  const pointers=new Map<number,Vec>();
  let start:Vec|undefined,dragging=false,marqueeing=false,pinch=0;
  let lastTapAt=0,lastTapPoint:Vec|undefined;
  const local=(event:{clientX:number;clientY:number},refresh=false):Vec=>reader.point(event,refresh);
  const spread=()=>{const [a,b]=[...pointers.values()];return a&&b?Math.hypot(a.x-b.x,a.y-b.y):0;};
  const middle=():Vec=>{const [a,b]=[...pointers.values()];return {x:(a.x+b.x)/2,y:(a.y+b.y)/2};};
  function setDragging(next:boolean){if(dragging!==next){dragging=next;handlers.dragging?.(next);}}
  function down(event:PointerEvent){
    if(event.pointerType==='mouse'&&event.button!==0)return;
    element.setPointerCapture?.(event.pointerId);
    const pt=local(event,true);
    pointers.set(event.pointerId,pt);
    if(pointers.size===1){
      start=pt;
      marqueeing=Boolean(handlers.marquee&&(event.shiftKey||handlers.marqueeActive?.()));
      setDragging(false);
    } else {
      if(marqueeing){marqueeing=false;handlers.marquee?.(null,false);}
      start=undefined;setDragging(true);pinch=spread();
    }
  }
  function move(event:PointerEvent){
    const point=local(event),previous=pointers.get(event.pointerId);
    if(!previous){if(event.pointerType==='mouse')handlers.hover(point);return;}
    pointers.set(event.pointerId,point);
    if(pointers.size>=2){
      const distance=spread();
      if(pinch>0&&distance>0)handlers.zoom(distance/pinch,middle());
      pinch=distance;return;
    }
    if(!dragging&&start&&Math.hypot(point.x-start.x,point.y-start.y)>TAP_SLOP_PX)setDragging(true);
    if(dragging){
      if(marqueeing&&start)handlers.marquee?.(normalizeRect(start,point),false);
      else handlers.pan(point.x-previous.x,point.y-previous.y);
    }
  }
  function up(event:PointerEvent){
    if(!pointers.delete(event.pointerId))return;
    if(pointers.size){pinch=spread();return;}
    const pt=local(event);
    if(marqueeing&&dragging&&start){
      handlers.marquee?.(normalizeRect(start,pt),true);
    } else if(!dragging&&start){
      const now=performance.now();
      const isDouble=Boolean(handlers.doubleTap&&lastTapPoint&&now-lastTapAt<=DOUBLE_TAP_MS
        &&Math.hypot(pt.x-lastTapPoint.x,pt.y-lastTapPoint.y)<=DOUBLE_TAP_SLOP_PX);
      if(isDouble){
        lastTapAt=0;lastTapPoint=undefined;
        handlers.doubleTap?.(pt,event);
      } else {
        lastTapAt=now;lastTapPoint=pt;
        handlers.tap(pt,event);
      }
    }
    marqueeing=false;setDragging(false);start=undefined;pinch=0;
  }
  function cancel(event:PointerEvent){
    pointers.delete(event.pointerId);
    if(!pointers.size){
      if(marqueeing){marqueeing=false;handlers.marquee?.(null,false);}
      setDragging(false);start=undefined;pinch=0;
    }
  }
  function leave(event:PointerEvent){if(event.pointerType==='mouse'&&!pointers.size)handlers.hover(null);}
  function wheel(event:WheelEvent){
    event.preventDefault();
    const pixels=event.deltaY*(event.deltaMode===1?16:event.deltaMode===2?element.clientHeight:1);
    handlers.zoom(Math.exp(-pixels*WHEEL_ZOOM_PER_PX),local(event,true));
  }
  element.addEventListener('pointerdown',down);element.addEventListener('pointermove',move);
  element.addEventListener('pointerup',up);element.addEventListener('pointercancel',cancel);
  element.addEventListener('pointerleave',leave);element.addEventListener('wheel',wheel,{passive:false});
  return ()=>{
    element.removeEventListener('pointerdown',down);element.removeEventListener('pointermove',move);
    element.removeEventListener('pointerup',up);element.removeEventListener('pointercancel',cancel);
    element.removeEventListener('pointerleave',leave);element.removeEventListener('wheel',wheel);
    pointers.clear();reader.dispose();
  };
}
