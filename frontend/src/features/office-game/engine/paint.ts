/** Canvas painter for in-world game UI: shadows, hotspot brackets, name
 * plates, speech bubbles, animated emotes, marquee selection, move targets,
 * the player marker and the blurred backdrop. World-space helpers draw under
 * the camera transform; plate/bubble/emote/marker/marquee draw in screen pixels
 * at a projected point so text stays crisp at every zoom.
 * Exact-key text measurement & binary-search clipping caches eliminate per-frame
 * linear measureText loops without introducing tuning knobs.
 * Pure drawing: no DOM ownership, timers or state beyond measurement caches.
 * Entry: createPainter, emoteFrameMs, makeBackdrop.
 */
/** Status marks a painter animates above a character; '' draws none. */
export type Emote =
  | '' | 'work' | 'think' | 'ask' | 'compute' | 'hourglass' | 'alert' | 'fail'
  | 'code' | 'test' | 'deliver' | 'report' | 'quota';

export const PALETTE = {
  ink:'#241a12', panel:'rgba(33,24,17,0.92)', panelEdge:'rgba(240,207,122,0.75)',
  gold:'#f0cf7a', goldDeep:'#c99a3b', cream:'#fbf1da', paper:'#fff8e8',
  good:'#7fd18b', warn:'#f2bf55', bad:'#ee7462', info:'#8ec2f2', shadow:'rgba(30,20,12,0.28)',
  quota:'#e39d5c',
};
type Ctx = CanvasRenderingContext2D;
/** Visual period of each emote's animation frame; the loop sleeps until the next one. */
const EMOTE_FRAME_MS:Record<Exclude<Emote,''>,number> = {
  work:320, think:420, ask:480, compute:160, hourglass:900, alert:420, fail:0,
  code:250, test:320, deliver:360, report:400, quota:600,
};
const EMOTE_FILL:Record<Exclude<Emote,''>,string> = {
  work:PALETTE.paper, think:PALETTE.paper, ask:PALETTE.gold, compute:'#cfe6fb',
  hourglass:'#fde7b0', alert:PALETTE.bad, fail:'#d9c7c0',
  code:'#dff6e5', test:'#dbeeff', deliver:'#fce4a8', report:PALETTE.paper, quota:'#f7dcc2',
};
export function emoteFrameMs(kind:Emote):number {return kind?EMOTE_FRAME_MS[kind]:0;}

function roundRect(ctx:Ctx,x:number,y:number,w:number,h:number,r:number){
  const radius=Math.max(0,Math.min(r,w/2,h/2));
  ctx.beginPath();ctx.moveTo(x+radius,y);ctx.arcTo(x+w,y,x+w,y+h,radius);ctx.arcTo(x+w,y+h,x,y+h,radius);
  ctx.arcTo(x,y+h,x,y,radius);ctx.arcTo(x,y,x+w,y,radius);ctx.closePath();
}

export function createPainter(fontFamily:string) {
  const fontCache=new Map<string,string>();
  const widthCache=new Map<string,Map<string,number>>();
  const clipCache=new Map<string,{label:string;width:number}>();

  const font=(size:number,weight=600)=>{
    const key=`${weight}:${size}`;
    let cached=fontCache.get(key);
    if(!cached){cached=`${weight} ${size}px ${fontFamily}`;fontCache.set(key,cached);}
    return cached;
  };
  function measure(ctx:Ctx,f:string,text:string):number {
    let perFont=widthCache.get(f);
    if(!perFont){perFont=new Map();widthCache.set(f,perFont);}
    let width=perFont.get(text);
    if(width===undefined){
      ctx.font=f;
      width=ctx.measureText(text).width;
      perFont.set(text,width);
    }
    return width;
  }
  function clipMeasured(ctx:Ctx,f:string,text:string,maxWidth:number):{label:string;width:number} {
    const key=`${f}\0${maxWidth}\0${text}`;
    const known=clipCache.get(key);
    if(known)return known;
    const fullWidth=measure(ctx,f,text);
    if(fullWidth<=maxWidth){
      const entry={label:text,width:fullWidth};
      clipCache.set(key,entry);
      return entry;
    }
    // Binary search on code points instead of O(n) character-by-character measureText.
    const chars=Array.from(text);
    let lo=1,hi=chars.length-1,bestLabel=`${chars[0]??''}…`,bestWidth=measure(ctx,f,bestLabel);
    while(lo<=hi){
      const mid=(lo+hi)>>1;
      const candidate=`${chars.slice(0,mid).join('')}…`;
      const w=measure(ctx,f,candidate);
      if(w<=maxWidth){bestLabel=candidate;bestWidth=w;lo=mid+1;}
      else hi=mid-1;
    }
    const entry={label:bestLabel,width:bestWidth};
    clipCache.set(key,entry);
    return entry;
  }

  return {
    shadow(ctx:Ctx,x:number,y:number,rx:number,ry:number,alpha=1){
      ctx.save();ctx.globalAlpha*=alpha;ctx.fillStyle=PALETTE.shadow;
      ctx.beginPath();ctx.ellipse(x,y,rx,ry,0,0,Math.PI*2);ctx.fill();ctx.restore();
    },
    /** Selection brackets and a soft wash over a background-baked furniture rect (world units). */
    hotspot(ctx:Ctx,rect:readonly number[],pixel:number,now:number,tone:'hover'|'attention'|'focus'){
      const [x,y,w,h]=rect,pulse=tone==='attention'?.55+.45*Math.sin(now/260):1;
      const color=tone==='attention'?PALETTE.warn:PALETTE.gold;
      ctx.save();
      ctx.globalAlpha=(tone==='hover'?.16:.12)*pulse;ctx.fillStyle=color;roundRect(ctx,x,y,w,h,8*pixel);ctx.fill();
      ctx.globalAlpha=.95*pulse;ctx.strokeStyle=color;ctx.lineWidth=2.5*pixel;ctx.lineCap='round';
      const arm=Math.min(w,h)*.28;
      ctx.beginPath();
      ctx.moveTo(x+arm,y);ctx.lineTo(x,y);ctx.lineTo(x,y+arm);
      ctx.moveTo(x+w-arm,y);ctx.lineTo(x+w,y);ctx.lineTo(x+w,y+arm);
      ctx.moveTo(x+arm,y+h);ctx.lineTo(x,y+h);ctx.lineTo(x,y+h-arm);
      ctx.moveTo(x+w-arm,y+h);ctx.lineTo(x+w,y+h);ctx.lineTo(x+w,y+h-arm);
      ctx.stroke();
      ctx.restore();
    },
    /** Marquee selection rectangle in screen pixels. */
    marquee(ctx:Ctx,rect:{x:number;y:number;width:number;height:number}){
      const x=Math.round(rect.x)+.5,y=Math.round(rect.y)+.5,w=Math.round(rect.width),h=Math.round(rect.height);
      if(w<2&&h<2)return;
      ctx.save();
      ctx.fillStyle='rgba(240,207,122,0.14)';
      roundRect(ctx,x,y,w,h,6);ctx.fill();
      ctx.strokeStyle=PALETTE.gold;ctx.lineWidth=1.5;ctx.setLineDash([5,4]);ctx.stroke();
      ctx.setLineDash([]);
      ctx.restore();
    },
    /** Pulsing ring where a walk was requested (world units). */
    moveTarget(ctx:Ctx,x:number,y:number,pixel:number,age:number){
      const t=Math.min(1,age/700);
      ctx.save();ctx.globalAlpha=1-t;ctx.strokeStyle=PALETTE.gold;ctx.lineWidth=2*pixel;
      ctx.beginPath();ctx.ellipse(x,y,(10+10*t)*pixel*2,(4+4*t)*pixel*2,0,0,Math.PI*2);ctx.stroke();ctx.restore();
    },
    /** Name plate centered on x with its bottom edge at y (screen px). */
    plate(ctx:Ctx,text:string,x:number,y:number,tone:'default'|'self'|'muted'='default'){
      const f=font(12);
      const {label,width}=clipMeasured(ctx,f,text,150);
      const w=Math.ceil(width)+16,h=20;
      ctx.save();ctx.font=f;ctx.textBaseline='middle';ctx.textAlign='center';
      roundRect(ctx,Math.round(x-w/2)+.5,Math.round(y-h)+.5,w,h,6);
      ctx.fillStyle=tone==='self'?'rgba(122,74,24,0.94)':PALETTE.panel;ctx.fill();
      ctx.strokeStyle=tone==='muted'?'rgba(251,241,218,0.25)':PALETTE.panelEdge;ctx.lineWidth=1;ctx.stroke();
      ctx.fillStyle=tone==='muted'?'rgba(251,241,218,0.7)':PALETTE.cream;ctx.fillText(label,Math.round(x),Math.round(y-h/2)+1);
      ctx.restore();
    },
    /** Speech bubble whose tail tip is at (x, y) (screen px). */
    speech(ctx:Ctx,text:string,x:number,y:number){
      const f=font(12,600);
      const {label,width}=clipMeasured(ctx,f,text,180);
      const w=Math.ceil(width)+30,h=24,left=Math.round(x-w/2),top=Math.round(y-h-7);
      ctx.save();ctx.font=f;ctx.textBaseline='middle';ctx.textAlign='left';
      roundRect(ctx,left+.5,top+.5,w,h,8);
      ctx.fillStyle=PALETTE.paper;ctx.fill();ctx.strokeStyle=PALETTE.ink;ctx.lineWidth=1.5;ctx.stroke();
      ctx.beginPath();ctx.moveTo(x-5,top+h);ctx.lineTo(x,y);ctx.lineTo(x+5,top+h);ctx.closePath();ctx.fill();
      ctx.beginPath();ctx.moveTo(x-5,top+h+.5);ctx.lineTo(x,y);ctx.lineTo(x+5,top+h+.5);ctx.stroke();
      // Tool glyph: a small wrench made of two strokes.
      ctx.strokeStyle=PALETTE.goldDeep;ctx.lineWidth=2;ctx.lineCap='round';
      ctx.beginPath();ctx.moveTo(left+9,top+h-7);ctx.lineTo(left+15,top+7);ctx.stroke();
      ctx.beginPath();ctx.arc(left+16,top+7,3,0,Math.PI*2);ctx.stroke();
      ctx.fillStyle=PALETTE.ink;ctx.fillText(label,left+22,top+h/2+1);
      ctx.restore();
    },
    /** Animated status emote above a head; (x, y) is the badge's bottom tip (screen px). */
    emote(ctx:Ctx,kind:Emote,x:number,y:number,now:number,still:boolean){
      if(!kind)return;
      const period=EMOTE_FRAME_MS[kind],frame=still||!period?0:Math.floor(now/period);
      const bob=kind==='ask'||kind==='alert'||kind==='deliver'?(frame%2?-2:0):0;
      const r=11,cx=Math.round(x),cy=Math.round(y-r-6+bob);
      ctx.save();
      ctx.fillStyle=EMOTE_FILL[kind];ctx.strokeStyle=PALETTE.ink;ctx.lineWidth=1.5;
      if(kind==='think'){
        ctx.beginPath();ctx.arc(cx-5,cy+r+3,2.4,0,Math.PI*2);ctx.fill();ctx.stroke();
      }else{
        ctx.beginPath();ctx.moveTo(cx-4,cy+r-2);ctx.lineTo(cx,cy+r+5);ctx.lineTo(cx+4,cy+r-2);ctx.closePath();ctx.fill();ctx.stroke();
      }
      ctx.beginPath();ctx.arc(cx,cy,r,0,Math.PI*2);ctx.fill();ctx.stroke();
      ctx.fillStyle=PALETTE.ink;ctx.strokeStyle=PALETTE.ink;ctx.lineCap='round';ctx.lineJoin='round';
      if(kind==='work'||kind==='think'){
        for(let i=0;i<3;i++){ctx.globalAlpha=still||frame%3===i?1:.32;ctx.beginPath();ctx.arc(cx-5+i*5,cy,1.8,0,Math.PI*2);ctx.fill();}
      }else if(kind==='ask'||kind==='alert'){
        ctx.fillStyle=kind==='alert'?'#fff':PALETTE.ink;ctx.font=font(15,800);ctx.textAlign='center';ctx.textBaseline='middle';
        ctx.fillText(kind==='ask'?'?':'!',cx,cy+1);
      }else if(kind==='fail'){
        ctx.lineWidth=2.4;ctx.beginPath();ctx.moveTo(cx-4,cy-4);ctx.lineTo(cx+4,cy+4);ctx.moveTo(cx+4,cy-4);ctx.lineTo(cx-4,cy+4);ctx.stroke();
      }else if(kind==='hourglass'){
        const flip=frame%2?-1:1;ctx.lineWidth=1.6;
        ctx.beginPath();ctx.moveTo(cx-4,cy-5*flip);ctx.lineTo(cx+4,cy-5*flip);ctx.lineTo(cx-4,cy+5*flip);ctx.lineTo(cx+4,cy+5*flip);ctx.closePath();ctx.stroke();
        ctx.beginPath();ctx.moveTo(cx-2,cy+4*flip);ctx.lineTo(cx+2,cy+4*flip);ctx.lineTo(cx,cy+1*flip);ctx.closePath();ctx.fill();
      }else if(kind==='code'){
        // Animated </> chevrons with pulsing cursor bar.
        ctx.lineWidth=1.8;ctx.strokeStyle='#1d6b42';
        ctx.beginPath();ctx.moveTo(cx-2,cy-4);ctx.lineTo(cx-6,cy);ctx.lineTo(cx-2,cy+4);
        ctx.moveTo(cx+2,cy-4);ctx.lineTo(cx+6,cy);ctx.lineTo(cx+2,cy+4);ctx.stroke();
        ctx.globalAlpha=still||frame%2===0?1:.3;
        ctx.fillStyle='#1d6b42';ctx.fillRect(cx-.9,cy-4.5,1.8,9);
      }else if(kind==='test'){
        // Checkmark inside shield/ring.
        ctx.lineWidth=2.2;ctx.strokeStyle='#2265a8';
        ctx.beginPath();ctx.moveTo(cx-4.5,cy+.2);ctx.lineTo(cx-1.2,cy+3.5);ctx.lineTo(cx+5,cy-3.5);ctx.stroke();
      }else if(kind==='deliver'){
        // Gleaming four-point star / package seal.
        ctx.fillStyle='#b37218';
        const s=frame%2?5.2:4.2;
        ctx.beginPath();ctx.moveTo(cx,cy-s);ctx.lineTo(cx+s*.35,cy-s*.35);ctx.lineTo(cx+s,cy);
        ctx.lineTo(cx+s*.35,cy+s*.35);ctx.lineTo(cx,cy+s);ctx.lineTo(cx-s*.35,cy+s*.35);
        ctx.lineTo(cx-s,cy);ctx.lineTo(cx-s*.35,cy-s*.35);ctx.closePath();ctx.fill();
      }else if(kind==='report'){
        // Compact document lines glyph.
        ctx.lineWidth=1.5;ctx.strokeStyle=PALETTE.ink;
        ctx.strokeRect(cx-4,cy-5,8,10);
        ctx.beginPath();ctx.moveTo(cx-2,cy-2);ctx.lineTo(cx+2,cy-2);ctx.moveTo(cx-2,cy+1);ctx.lineTo(cx+2,cy+1);ctx.stroke();
      }else if(kind==='quota'){
        // Pause bars for rate-limit / quota hold.
        ctx.fillStyle='#9e4d12';
        ctx.globalAlpha=still||frame%2===0?1:.55;
        ctx.fillRect(cx-3.8,cy-4.5,2.6,9);ctx.fillRect(cx+1.2,cy-4.5,2.6,9);
      }else if(kind==='compute'){
        // Server glyph with a turning activity arc.
        ctx.lineWidth=1.4;ctx.strokeRect(cx-4.5,cy-5,9,4);ctx.strokeRect(cx-4.5,cy+1,9,4);
        ctx.beginPath();ctx.arc(cx+2.5,cy-3,.9,0,Math.PI*2);ctx.arc(cx+2.5,cy+3,.9,0,Math.PI*2);ctx.fill();
        const a=still?0:(frame%8)*Math.PI/4;ctx.strokeStyle='#2f78c4';ctx.lineWidth=2;
        ctx.beginPath();ctx.arc(cx,cy,r+3,a,a+Math.PI*.55);ctx.stroke();
      }
      ctx.restore();
    },
    /** The player's marker above the head (screen px). Static: an idle world sleeps. */
    marker(ctx:Ctx,x:number,y:number){
      ctx.save();ctx.translate(Math.round(x),Math.round(y-6));
      ctx.fillStyle=PALETTE.gold;ctx.strokeStyle=PALETTE.ink;ctx.lineWidth=1.5;
      ctx.beginPath();ctx.moveTo(0,0);ctx.lineTo(-6,-8);ctx.lineTo(0,-12);ctx.lineTo(6,-8);ctx.closePath();ctx.fill();ctx.stroke();
      ctx.restore();
    },
    /** Interaction prompt key cap (screen px). */
    keycap(ctx:Ctx,label:string,x:number,y:number){
      ctx.save();ctx.font=font(11,800);ctx.textAlign='center';ctx.textBaseline='middle';
      roundRect(ctx,Math.round(x-10)+.5,Math.round(y-20)+.5,20,18,4);
      ctx.fillStyle=PALETTE.cream;ctx.fill();ctx.strokeStyle=PALETTE.ink;ctx.lineWidth=1.5;ctx.stroke();
      ctx.fillStyle=PALETTE.ink;ctx.fillText(label,Math.round(x),Math.round(y-11)+1);ctx.restore();
    },
  };
}
export type Painter = ReturnType<typeof createPainter>;

/** A tiny downsample of the room; drawn cover-sized with smoothing it reads as
 * a soft blur of the same scene behind the HUD. */
export function makeBackdrop(image:CanvasImageSource,width:number,height:number):HTMLCanvasElement|undefined {
  const canvas=document.createElement('canvas');canvas.width=48;canvas.height=Math.max(1,Math.round(48*height/width));
  const ctx=canvas.getContext('2d');if(!ctx)return undefined;
  ctx.imageSmoothingEnabled=true;ctx.drawImage(image,0,0,canvas.width,canvas.height);
  return canvas;
}
