//! Bottom Dock controls. Layout and hit testing share the same DIP rectangles.
use crate::gfx;
use tiny_skia::{Color,FillRule,FilterQuality,Paint,PathBuilder,Pattern,Pixmap,PixmapMut,PixmapPaint,Point,SpreadMode,Stroke,Transform};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum Button { Previous, PlayPause, Next, Desktop, Overview, Heart, Snip, Lock }
use Button::*;

impl Button {
    pub(super) fn run(self,media:Option<&crate::widget_data::Media>) {
        match self {
            Previous => crate::widget_data::music_cmd(0,media),
            PlayPause => crate::widget_data::music_cmd(1,media),
            Next => crate::widget_data::music_cmd(2,media),
            Heart => crate::widget_data::toggle_heart(media),
            Desktop => {
                use windows::Win32::UI::Input::KeyboardAndMouse::*;
                // Never turn Win+D into Win+Ctrl+D (new virtual desktop).
                if [VK_SHIFT,VK_MENU,VK_CONTROL,VK_LWIN,VK_RWIN].iter()
                    .all(|k| unsafe {GetAsyncKeyState(k.0 as i32)>=0}) {
                    crate::toggle_desktop();
                }
            }
            Overview => crate::overview::open(),
            Snip => crate::shell::launch("ms-screenclip:"),
            Lock => {
                // Keep the modal prompt out of the dock's input handler.
                let _=std::thread::Builder::new().name("confirm-lock".into()).spawn(||unsafe{
                    use windows::Win32::UI::WindowsAndMessaging::*;
                    use windows::core::w;
                    if MessageBoxW(windows::Win32::Foundation::HWND::default(),w!("现在锁定电脑吗？"),
                        w!("Dock"),MB_OKCANCEL|MB_DEFBUTTON2|MB_TOPMOST)==IDOK {
                        let _=windows::Win32::System::Shutdown::LockWorkStation();
                    }
                });
            }
        }
    }
}

#[derive(Clone,Copy)]
pub(super) struct Layout {
    left:f64, right:f64, cy:f64, pitch:f64, height:f64, free:f64, room:f64, extra:f64, expand_frac:f64, wing:f64, rise:f64, compact:bool,
}

impl Layout {
    pub(super) fn new(width:f64, cy:f64, plate_h:f64, free:f64) -> Option<Self> {
        let height=plate_h.clamp(34.,64.);
        let pitch=(height-4.).min(44.);
        let inset=((free-3.*pitch-12.)*0.32).clamp(12.,22.);
        if free<inset+3.*pitch+26. {return None;}
        let anchor=free-8.;
        Some(Self {left:anchor-3.*pitch-12.,right:width-anchor,cy,pitch,height,free,room:free-3.*pitch-36.,extra:0.,expand_frac:1.,wing:0.,rise:0.,compact:false})
    }

    pub fn wave_visible(self)->bool {self.extra>=118. && self.height>=43.}

    pub(super) fn can_expand(self)->bool {self.room>=48.}

    pub(super) fn expanded(mut self,available:bool)->Self {
        if !available {
            self.compact=true;
            self.expand_frac=0.;
            self.left+=self.pitch*0.54;
        }
        if available && self.can_expand() {
            self.expand_frac=1.;
            self.extra=self.room.min(172.);
            self.left-=self.extra;
        }
        self
    }

    /// Smoothly interpolate the left music capsule between compact (t=0) and full song card (t=1),
    /// keeping its right edge anchored to the dock margin throughout the transition.
    pub(super) fn expand_t(mut self,t:f32)->Self {
        let t=t.clamp(0.,1.) as f64;
        if !self.can_expand() || t<=0.001 {
            return self.expanded(false);
        }
        if t>=0.999 {
            return self.expanded(true);
        }
        self.compact=false;
        self.expand_frac=t;
        self.extra=self.room.min(172.)*t;
        self.left+=self.pitch*0.54*(1.-t)-self.extra;
        self
    }

    pub fn extend(mut self,t:f32)->Self {
        if self.free>=4.*self.pitch+36. {self.wing=t.clamp(0.,1.025) as f64;}
        self
    }

    pub fn lift(mut self,t:f32)->Self {
        let room=(self.cy-self.height*0.5-4.).min(94.);
        if room>=58. && self.extra>0. && self.height>=43. {
            self.rise=room*t.clamp(0.,1.) as f64;
        }
        self
    }

    fn spacing(self,idx:usize)->f64 {
        if idx==0 && self.compact {self.pitch*0.82}
        else if idx==0 && self.extra>0. {self.pitch.min(((self.pitch*3.+self.extra-2.*self.height)/3.).max(24.))}
        else {self.pitch}
    }

    fn width(self,idx:usize)->f64 {
        12.+if idx==0 {
            if self.compact {self.spacing(0)*3.}
            else {self.pitch*3.*(0.82+0.18*self.expand_frac)+self.extra}
        }else{self.pitch*(2.+2.*self.wing)}
    }

    pub fn over_heart(self,x:f64,y:f64)->bool {
        self.extra>0. && (x-self.left-self.width(0)+self.height*0.46).hypot(y-self.cy)<=self.height*0.37
    }

    pub fn over_song(self,x:f64,y:f64)->bool {
        self.extra>0. && (self.cy-self.height*0.5-self.rise..=self.cy+self.height*0.5).contains(&y)
            && (self.left..=self.free-8.).contains(&x)
    }

    pub fn light_at(self,x:f64,y:f64)->Option<(usize,f32,f32)> {
        if self.over_song(x,y) {
            return Some((0,(x-self.left) as f32,(y-self.cy+self.height*0.5+self.rise) as f32));
        }
        if (y-self.cy).abs()>self.height*0.5 {return None}
        for (idx,(start,_)) in self.groups().into_iter().enumerate(){
            let left=if idx==0 {self.left}else{start};
            let width=self.width(idx);
            if (left..=left+width).contains(&x) {
                return Some((idx,(x-left) as f32,(y-self.cy+self.height*0.5) as f32))
            }
        }
        None
    }

    fn transport(self)->f64 {
        if self.extra==0. {0.} else {(self.width(0)-12.-3.*self.spacing(0))*0.5}
    }

    fn groups(self)->[(f64,&'static [Button]);2] {
        [(self.left+self.transport(),&[Previous,PlayPause,Next]),(self.right,if self.wing>0. {&[Desktop,Overview,Snip,Lock]}else{&[Desktop,Overview]})]
    }

    pub(super) fn hit(self,x:f64,y:f64)->Option<Button> {
        if (y-self.cy).abs()>self.height*0.5-2. {return None;}
        for (idx,(start,buttons)) in self.groups().into_iter().enumerate() {
            let dx=x-start-6.;
            if dx>=0. {
                let i=(dx/self.spacing(idx)) as usize;
                if idx==1 && i>=2 && self.wing<0.99 {return None;}
                if let Some(&b)=buttons.get(i) {return Some(b);}
            }
        }
        None
    }
}

type Tint=Option<(u8,u8,u8,u8)>;

#[derive(PartialEq)]
struct Key {
    x:i32,y:i32,w:u32,h:u32,dpi:u32,extra:u32,scene:u64,track:u64,
    tint:Tint,
}

#[derive(Default)]
pub(super) struct Panels {
    layers:[Option<(Key,Pixmap,[bool;4],bool)>;2],
    caption:Option<Pixmap>,
    outgoing:Option<Pixmap>,
    detail:Option<(usize,Pixmap)>,
    pub inside:bool,
    pointer:Option<(usize,f32,f32)>,
    lights:[(f32,f32,f32);2],
    edge:[f32;2],target_edge:[f32;2],
    accent:[u8;3],
    old_accent:[u8;3],
    pending_skip:Option<(std::time::Instant,f32)>,
    caption_key:Option<(u64,u32,u32,u32,bool)>,
    mini:Option<((u64,u32,u32,bool,u64,u64),Pixmap)>,
    motion:Motion,
    pub revision:u64,
    last_composite:Option<u64>,
    pub beat_timer:bool,
    pub beat:u64,
    previous:Option<std::sync::Arc<Pixmap>>,
    pub listening:bool,
    pub track:u64,
    pub media:Option<crate::widget_data::Media>,
}

#[derive(Default)]
struct Motion {
    dwell:f32, lift:f32, speed:f32, direction:f32, expand:f32, expand_v:f32,
    hot:[f32;8], press:[f32;8], wing:f32, velocity:f32, hold:f32, love:f32, ambient:f32, tint:f32, play:f32, reveal:f32, controls:f32,
}

fn approach(v:&mut f32,on:bool,rate:f32)->bool {
    let goal=if on {1.} else {0.};
    if *v==goal {return false;}
    *v=goal+(*v-goal)*rate;
    if (*v-goal).abs()<0.004 {*v=goal;}
    true
}

// Sample a fixed grid once per cover. Prioritise saturated midtones over borders.
fn palette(art:Option<&Pixmap>)->[u8;3] {
    let mut rgb=[0u32;3];
    let mut weight=0;
    if let Some(p)=art {
        for y in 0..10 {
            for x in 0..10 {
                let i=(((2*y+1)*p.height()/20)*p.width()+(2*x+1)*p.width()/20) as usize*4;
                let c=&p.data()[i..i+4];
                if c[3]<180 {continue}
                let hi=*c[..3].iter().max().unwrap();
                let lo=*c[..3].iter().min().unwrap();
                let w=((hi-lo) as u32).pow(2)/64;
                for n in 0..3 {rgb[n]+=w*c[2-n] as u32;}
                weight+=w;
            }
        }
    }
    if weight<60 {return [118,177,249]}
    let peak=*rgb.iter().max().unwrap();
    rgb.map(|v|(24+(v as u64*220/peak as u64)) as u8)
}

// Work on the cached BGRA glass only. Leave the rim dense and let the
// compositor transmit a fraction of the live scene through the middle.
pub(super) fn transmit(p:&mut Pixmap) {
    let (w,h)=(p.width() as usize,p.height() as usize);
    if w==0 || h==0 {return;}
    let inv_h=6./h as f32;
    let h_edge: Vec<f32>=(0..w).map(|i|(i.min(w-1-i) as f32*inv_h).min(1.)).collect();
    for (j,row) in p.data_mut().chunks_exact_mut(w*4).enumerate() {
        let v=(j.min(h-1-j) as f32*inv_h).min(1.);
        let v_gain=246-(36.*v*v*(3.-2.*v)) as u16;
        for (i,px) in row.chunks_exact_mut(4).enumerate() {
            if px[3]==0 {continue;}
            let hx=h_edge[i];
            let gain=if hx>=v {v_gain} else {246-(36.*hx*hx*(3.-2.*hx)) as u16};
            for c in px {*c=((*c as u16*gain+128)>>8) as u8;}
        }
    }
}

// Refract the interior only. The capsule silhouette and its anti-aliased
// rim must remain aligned with the unwarped outline painted above it.
// Traversal starts outside, so interpolation never reads a displaced pixel.
pub(super) fn shoulder(pm:&mut PixmapMut,rect:(i32,i32,i32,i32),right:bool,power:f32,radius:f32) {
    let (x,y,w,h)=rect;
    if power<=0. || w<8 || h<8 {return;}
    let (sw,sh)=(pm.width() as i32,pm.height() as i32);
    let reach=(h*2/3).min(w/2);
    let sign=if right {-1}else{1};
    let origin=if right {x+w-1}else{x};
    let data=pm.data_mut();
    for j in y.max(0)..(y+h).min(sh) {
        // Intersect this scanline with a concentric inset rounded rectangle.
        let row=(j-y) as f32+0.5;
        let edge=row.min(h as f32-row);
        let pad=(h as f32*0.052).max(2.);
        if edge<=pad {continue;}
        let r=radius.min(h as f32*0.5).min(w as f32*0.5).max(pad);
        let dy=(r-edge).max(0.);
        let inset=r-((r-pad).powi(2)-dy*dy).max(0.).sqrt();
        let v=row/h as f32;
        let lobe=(1.-((v-0.5)*2.).powi(2)).max(0.);
        let bend=h as f32*0.23*lobe*(1.-lobe)*power.clamp(0.,1.);
        if bend<0.04 {continue;}
        for i in 0..reach {
            let dest=origin+sign*i;
            let u=((i as f32+0.5-inset)/(reach as f32-inset).max(1.)).clamp(0.,1.);
            if u<=0. {continue;}
            let shift=bend*(4.*u*(1.-u)).powi(2);
            let src=dest+sign*shift.floor() as i32;
            if !(0..sw).contains(&dest) || !(0..sw).contains(&src) || !(0..sw).contains(&(src+sign)) {continue;}
            let a=((j*sw+dest)*4) as usize;
            let b=((j*sw+src)*4) as usize;
            let c=((j*sw+src+sign)*4) as usize;
            let k=(shift.fract()*256.) as u32;
            for n in 0..3 {
                data[a+n]=(((data[b+n] as u32*(256-k)+data[c+n] as u32*k+128)>>8) as u8).min(data[a+3]);
            }
        }
    }
}

// Two reflected bands share the album hue. Recolour only covered pixels
// near the left end; no full-width gradients or extra render targets.
pub(super) fn spill(pm:&mut PixmapMut,rect:(i32,i32,i32,i32),light:[u8;4]) {
    let [red,green,blue,strength]=light;
    if strength==0 {return;}
    let (x,y,w,h)=rect;
    if h<1 || w<1 {return;}
    let (sw,sh)=(pm.width() as i32,pm.height() as i32);
    let reach=(h*5).min(w);
    let data=pm.data_mut();
    for j in y.max(0)..(y+h).min(sh) {
        let v=((j-y) as f32+0.5)/h as f32;
        let rim=(1.-v.min(1.-v)*6.).max(0.);
        let power=strength as f32*(0.35+0.24*v+0.95*rim*rim);
        for i in x.max(0)..(x+reach).min(sw) {
            let t=(i-x) as f32/reach as f32;
            let k=((power*(1.-t)*(1.-t)) as u32).min(256);
            let o=((j*sw+i)*4) as usize;
            let a=data[o+3] as u32;
            for (c,src) in [blue,green,red].into_iter().enumerate() {
                let dst=data[o+c] as u32;
                data[o+c]=((dst*(256-k)+src as u32*a/255*k+128)>>8) as u8;
            }
        }
    }
}

impl Panels {
    pub fn ambient(&self)->[u8;4] {
        let m=&self.motion;
        if m.ambient<=0. {return [0;4];}
        let t=m.tint*m.tint*(3.-2.*m.tint);
        let [r,g,b]=std::array::from_fn(|i|
            (self.accent[i] as f32*(1.-t)+self.old_accent[i] as f32*t).round() as u8);
        [r,g,b,((88.+32.*m.play)*m.ambient) as u8]
    }
    pub fn edge_light(&self)->[f32;2] {self.edge}
    pub fn proximity(&mut self,layout:Option<Layout>,x:f64,y:f64) {
        let mut next=[0.;2];
        if let Some(l)=layout {
            for (i,cx) in [l.free-8.,l.right].into_iter().enumerate() {
                let dist=((x-cx)/128.).hypot((y-l.cy)/(l.height*1.22));
                let t=(1.-dist).clamp(0.,1.) as f32;
                next[i]=t*t*(3.-2.*t);
            }
        }
        self.target_edge=next;
    }
    pub fn lift(&self)->f32 {self.motion.lift}
    pub fn expand(&self)->f32 {self.motion.expand}
    pub fn skip(&mut self,b:Button) {
        if matches!(b,Previous|Next) {
            self.pending_skip=Some((std::time::Instant::now(),if b==Previous {-1.}else{1.}));
        }
    }
    pub fn wing(&self)->f32 {self.motion.wing}
    pub fn point(&mut self,p:Option<(usize,f32,f32)>) {
        if self.pointer!=p {self.pointer=p;self.revision=self.revision.wrapping_add(1);}
    }

    // Finite transitions settle independently of playback cadence.
    pub fn advance(&mut self,dt:f32,hover:Option<Button>,press:Option<Button>,reduce:bool)->bool {
        let m=&mut self.motion;
        let playing=self.media.as_ref().is_some_and(|x|x.playing);
        let smooth=if reduce {0.} else {(-dt*18.).exp()};
        let mut changed=approach(&mut m.play,playing,smooth);
        let expand_goal=if self.media.is_some() {1.}else{0.};
        if m.expand!=expand_goal || m.expand_v!=0. {
            let delta=m.expand-expand_goal;
            let j=m.expand_v+22.*delta;
            let decay=(-22.*dt).exp();
            m.expand=(expand_goal+(delta+j*dt)*decay).clamp(0.,1.);
            m.expand_v=(m.expand_v-22.*j*dt)*decay;
            if reduce || ((m.expand-expand_goal).abs()<0.002 && m.expand_v.abs()<0.05) {
                m.expand=expand_goal;
                m.expand_v=0.;
            }
            changed=true;
        }
        let art=self.media.as_ref().is_some_and(|s|s.art.is_some());
        changed|=approach(&mut m.ambient,art,if reduce {0.}else{(-dt*7.).exp()});
        if m.tint>0. {
            m.tint=if reduce {0.}else{(m.tint-dt*1.55).max(0.)};
            changed=true;
        }
        changed|=approach(&mut m.controls,self.inside,smooth);
        let inside=self.inside && self.media.is_some();
        m.dwell=if inside {(m.dwell+dt).min(0.36)}else{0.};
        changed|=inside && m.dwell<0.36;
        let target=if inside && (reduce || m.dwell>=0.36) {1.}else{0.};
        if m.lift!=target || m.speed!=0. {
            let delta=m.lift-target;
            let j=m.speed+23.*delta;
            let decay=(-23.*dt).exp();
            m.lift=target+(delta+j*dt)*decay;
            m.speed=(m.speed-23.*j*dt)*decay;
            if reduce || ((m.lift-target).abs()<0.002 && m.speed.abs()<0.05) {
                m.lift=target;
                m.speed=0.;
            }
            changed=true;
        }
        // Analytic damped spring: preserve velocity through direction reversals.
        let goal=if self.pointer.is_some_and(|p|p.0==1) {1.}else{0.};
        if m.wing!=goal || m.velocity!=0. {
            let delta=m.wing-goal;
            let (s,c)=(dt*16.).sin_cos();
            let decay=(-dt*20.).exp();
            m.wing=goal+decay*(delta*c+(m.velocity+20.*delta)*s/16.);
            m.velocity=decay*(m.velocity*c-(20.*m.velocity+656.*delta)*s/16.);
            if reduce || ((m.wing-goal).abs()<0.002 && m.velocity.abs()<0.05) {
                m.wing=goal;
                m.velocity=0.;
            }
            changed=true;
        }
        let prev=m.hold;
        m.hold=if hover==Some(Lock) && press==Some(Lock) {
            if reduce {1.}else{(prev+dt*1.65).min(1.)}
        }else{0.};
        changed|=m.hold!=prev;
        if m.love>0. {m.love=if reduce {0.}else{(m.love-dt*2.3).max(0.)};changed=true;}
        for (i,(x,y,alpha)) in self.lights.iter_mut().enumerate() {
            let target=self.pointer.filter(|p|p.0==i);
            if let Some((_,tx,ty))=target {
                for (val,to) in [(x,tx),(y,ty)] {
                    if *val!=to {
                        *val=if *alpha==0. || (*val-to).abs()<0.08 {to}else{to+(*val-to)*smooth*smooth};
                        changed=true;
                    }
                }
            }
            changed|=approach(alpha,target.is_some(),if target.is_none() && !reduce {(-dt*10.).exp()}else{smooth});
        }
        for (v,goal) in self.edge.iter_mut().zip(self.target_edge) {
            if *v!=goal {
                *v=if reduce || (*v-goal).abs()<0.005 {goal}else{goal+(*v-goal)*smooth};
                changed=true;
            }
        }
        for i in 0..8 {
            let hot=hover.is_some_and(|b|b as usize==i);

            changed|=approach(&mut m.hot[i],hot,smooth);
            changed|=approach(&mut m.press[i],hot && press==hover,smooth*smooth);
        }
        if m.reveal>0. {
            let d=if reduce {2.}else{dt};
            m.reveal=(m.reveal-d*2.8).max(0.);

            changed=true;
        }
        if m.reveal==0. {self.previous=None;self.outgoing=None;}
        if changed {self.revision=self.revision.wrapping_add(1);}
        changed && !reduce
    }

    pub fn sync(&mut self, hwnd:windows::Win32::Foundation::HWND, want:bool) {
        if self.listening!=want {
            crate::widget_data::dock_listen(hwnd,want);
            self.listening=want;
            if !want {self.track=0;self.media=None;self.clear();}
        }
        if want {
            let last=self.track;
            let liked=self.media.as_ref().and_then(|s|s.liked);
            let old_art=self.media.as_ref().and_then(|s|s.art.clone());
            if !crate::widget_data::song_changed(last) {return}
            let old=self.media.clone();
            crate::widget_data::dock_song(&mut self.track,&mut self.media);
            if last!=self.track {
                if old.as_ref().zip(self.media.as_ref()).is_some_and(|(a,b)|a.source!=b.source || a.title!=b.title || a.artist!=b.artist) {
                    self.motion.direction=self.pending_skip.take()
                        .filter(|(t,_)|t.elapsed().as_secs_f32()<2.).map_or(1.,|v|v.1);
                    self.outgoing=self.caption.take();
                    self.motion.reveal=1.;
                    self.previous=old_art.clone();
                }
                let art=self.media.as_ref().and_then(|s|s.art.as_ref());
                if liked==Some(false) && self.media.as_ref().is_some_and(|s|s.liked==Some(true))
                    && old.as_ref().zip(self.media.as_ref()).is_some_and(|(a,b)|a.source==b.source && a.title==b.title && a.artist==b.artist) {
                    self.motion.love=1.;
                }
                if art.is_some() && old_art.as_ref().map(std::sync::Arc::as_ptr)!=art.map(std::sync::Arc::as_ptr) {
                    let next=palette(art.map(|a|a.as_ref()));
                    let [r,g,b,_]=self.ambient();
                    self.old_accent=if self.motion.ambient>0. {[r,g,b]}else{next};
                    self.accent=next;
                    self.motion.tint=1.;
                    self.previous=old_art;
                    self.motion.reveal=1.;
                }

            }
        }
    }

    pub fn ready(&self)->bool { self.motion.controls>0.48 }

    pub fn clear(&mut self) {self.caption_key=None;self.mini=None;self.layers=[None,None];self.caption=None;self.outgoing=None;self.previous=None;self.detail=None;}

    pub fn draw(&mut self, layout:Layout, pm:&mut PixmapMut, base:Transform, dpi:f32,
                scene:Option<(&Pixmap,f32,f32)>, generation:u64,tint:Tint) {
        self.prepare(layout,base,dpi,scene,generation,tint);
        self.composite(layout,pm,dpi,2);
        self.last_composite=Some(self.revision);
    }

    fn prepare(&mut self,layout:Layout,base:Transform,dpi:f32,scene:Option<(&Pixmap,f32,f32)>,generation:u64,tint:Tint) {
        let h=layout.height as f32;
        for (idx,(start,_)) in layout.groups().into_iter().enumerate() {
            let pitch=layout.spacing(idx) as f32;
            let extra=if idx==0 {layout.extra as f32}else{0.};
            let offset=if idx==0 {layout.transport() as f32}else{0.};
            let rise=if idx==0 {layout.rise as f32}else{0.};
            let mut at=Point::from_xy(start as f32-offset,layout.cy as f32-h*0.5-rise);
            let h=h+rise;
            base.map_point(&mut at);
            let w=layout.width(idx) as f32;
            let key=Key{x:at.x.round() as i32,y:at.y.round() as i32,w:(w*dpi).round() as u32,
                h:(h*dpi).round() as u32,dpi:dpi.to_bits(),extra:extra.to_bits(),scene:generation,
                track:if idx==0 {self.track}else{0},tint};
            if self.layers[idx].as_ref().is_none_or(|(old,_,_,_)| *old!=key) {
                let radius=(h*0.48).min(30.);
                let mut panel=scene.and_then(|(bg,ox,oy)| {
                    gfx::dock_glass(bg,0.,0.,key.w as f32,key.h as f32,radius*dpi,gfx::dock_band(h)*dpi,
                        (at.x.round()+ox,at.y.round()+oy),(0.,0.)).map(|(p,_,_)|p)
                });
                let tf=Transform::from_scale(dpi,dpi);
                let Some(shape)=gfx::rrect(0.,0.,w,h,radius) else{continue};
                let mut ink=Paint{anti_alias:true,..Default::default()};
                if panel.is_none() {
                    panel=Pixmap::new(key.w,key.h);
                    if let Some(p)=panel.as_mut(){
                        ink.set_color(Color::from_rgba8(60,48,36,165));
                        p.fill_path(&shape,&ink,FillRule::Winding,tf,None);
                    }
                }
                let Some(mut p)=panel else{continue};
                gfx::finish_dock(&mut p,0.,key.h as f32);
                if scene.is_some() {transmit(&mut p);}
                if let Some((r,g,b,a))=tint {
                    ink.set_color(Color::from_rgba8(b,g,r,a));
                    p.fill_path(&shape,&ink,FillRule::Winding,tf,None);
                }

                gfx::plate_edge(&mut p.as_mut(),tf,(0.,0.,w,h),radius,dpi,0.31);
                // A narrow secondary caustic inside the lower rim.
                gfx::glass_light(&mut p.as_mut(),tf,(2.,2.,w-4.,h-4.),radius-2.,
                    (w*0.72,h),h*1.35,(203,232,255,6),41);
                let dark=|pos:f32|super::dot_dark_on(p.data(),key.w as i32,key.h as i32,
                    (pos*dpi) as i32,(h*0.5*dpi) as i32,(8.*dpi) as i32,false).unwrap_or(false);
                let label_dark=dark(w*0.5);
                let colors:[bool;4]=std::array::from_fn(|i|dark(offset+6.+(i as f32+0.5)*pitch));
                if idx==0 {
                    let h=layout.height as f32;
                    let tag=(key.track,key.w,key.dpi,h.to_bits(),label_dark);
                    if self.caption_key!=Some(tag) || self.media.as_ref().is_some_and(|m|m.art.is_none()) {
                        self.caption_key=Some(tag);
                        self.detail=None;
                        self.caption=self.media.as_ref().filter(|_|extra>0.).and_then(|song|{
                            let mut text=Pixmap::new(key.w,(h*dpi).round() as u32)?;
                            metadata(&mut text,&mut p,song,w-if crate::widget_data::netease(&song.source){h*0.84}else{12.},h,dpi,label_dark);
                            Some(text)
                        });
                    }
                }
                self.layers[idx]=Some((key,p,colors,label_dark));
            }
        }
    }

    pub fn refresh_controls(&mut self,layout:Layout,surface:&mut gfx::Surface,
                            hwnd:windows::Win32::Foundation::HWND,dpi:f32,
                            scene:Option<(&Pixmap,f32,f32)>,generation:u64,tint:Tint)->bool {
        use windows::Win32::Foundation::RECT;
        let want_w0=(layout.width(0) as f32*dpi).round() as u32;
        let want_h0=((layout.height+layout.rise) as f32*dpi).round() as u32;
        if self.layers[0].as_ref().is_none_or(|v|v.0.h!=want_h0 || v.0.w!=want_w0) {return false;}
        let mut dirty=[RECT::default();2];
        // Resize just the right glass. Clear the union so retracting never leaves a tail.
        let Some((old,_,_,_))=&self.layers[1] else{return false;};
        let old_width=old.w;
        let new_width=(layout.width(1) as f32*dpi).round() as u32;
        if old_width!=new_width {
            if scene.is_none() {return false;}
            self.prepare(layout,Transform::from_scale(dpi,dpi),dpi,scene,generation,tint);
            if !self.layers[1].as_ref().is_some_and(|l|l.0.w==new_width) {return false;}
        }
        let stride=surface.w as usize*4;
        // Only the left group breathes. Pointer, press and reveal changes still
        // invalidate both groups, even when they fall on the same tick as a beat.
        let count=if old_width==new_width && self.last_composite==Some(self.revision) {1}else{2};
        for (idx,slot) in self.layers.iter().take(count).enumerate(){
            let Some((k,_,_,_))=slot else{return false};
            let width=if idx==1 {old_width.max(k.w)}else{k.w};
            let r=RECT{left:k.x,top:k.y,right:k.x+width as i32,bottom:k.y+k.h as i32};
            if r.left<0 || r.top<0 || r.right>surface.w as i32 || r.bottom>surface.h as i32 || k.dpi!=dpi.to_bits(){return false;}
            dirty[idx]=r;
            let bytes=surface.bytes();
            for row in r.top..r.bottom {
                let start=row as usize*stride+r.left as usize*4;
                bytes[start..start+width as usize*4].fill(0);
            }
        }
        self.composite(layout,&mut surface.pixmap(),dpi,count);
        let ok=dirty.into_iter().take(count).all(|r|surface.present_dirty(hwnd,r));
        self.last_composite=ok.then_some(self.revision);
        ok
    }

    fn composite(&mut self,layout:Layout,pm:&mut PixmapMut,dpi:f32,count:usize){
        let h=layout.height as f32;
        for (idx,(_,buttons)) in layout.groups().into_iter().take(count).enumerate() {
            let pitch=layout.spacing(idx) as f32;
            let extra=if idx==0 {layout.extra as f32}else{0.};
            let offset=if idx==0 {layout.transport() as f32}else{0.};
            let Some((k,p,colors,label_dark))=&self.layers[idx] else{continue};

            gfx::blit_over(pm,p,k.x,k.y);
            let tf=Transform::from_row(dpi,0.,0.,dpi,k.x as f32,k.y as f32);
            let mut ink=Paint{anti_alias:true,..Default::default()};
            let m=&self.motion;
            let w=k.w as f32/dpi;
            let rise=if idx==0 {layout.rise as f32}else{0.};
            let open=(rise/58.).min(1.);
            let rect=(0.8,0.8,w-1.6,h+rise-1.6);
            let radius=(h*0.48).min(30.)-0.8;
            let pull=self.edge[idx];

            let (x,y,intensity)=self.lights[idx];
            if intensity>0. {
                let (ox,oy)=(k.x as f32,k.y as f32);
                gfx::moving_lens(pm,p,(k.x,k.y),(ox+x*dpi,oy+y*dpi),
                    (ox,oy,k.w as f32,k.h as f32),dpi,intensity);
                gfx::glass_light(pm,tf,rect,radius,(x,y),88.,(213,235,255,(24.*intensity) as u8),(118.*intensity) as u8);
            }
            if pull>0. {
                let x=if idx==0 {w-1.}else{1.};
                gfx::glass_light(pm,tf,rect,radius,(x,h*0.44),h*1.64,(186,227,255,(46.*pull) as u8),(145.*pull) as u8);
            }
            if extra>0. && m.ambient>0. {
                let [r,g,b,amount]=self.ambient();
                let pulse=if layout.wave_visible() && self.beat>0 {
                    (self.beat as f32*0.092).sin()*m.play
                }else{0.};
                let a=amount as f32;
                gfx::glass_light(pm,tf,rect,radius,(h*0.63+8.*pulse,h*0.84),
                    h*3.20,(r,g,b,(a*(1.42+0.12*pulse)) as u8),amount);
                gfx::glass_light(pm,tf,rect,radius,(w-h*0.22,h*0.92),
                    h*3.75,(r,g,b,(a*0.72) as u8),amount);
            }
            shoulder(pm,(k.x,k.y,k.w as i32,k.h as i32),idx==0,pull,radius*dpi+0.8*dpi);
            if extra>0. {
                if let Some(song)=&self.media {
                    let glow=m.controls;
                    let visible=(1.-glow*1.35).max(0.)*(1.-open);
                    let dir=if m.direction<0. {-1.}else{1.};
                    let fade=self.outgoing.as_ref().filter(|old|old.width()==k.w && old.height()==(h*dpi).round() as u32)
                        .map_or(0.,|_|m.reveal*m.reveal*(3.-2.*m.reveal));
                    if let Some(text)=self.outgoing.as_ref().filter(|_|fade*visible>0.) {
                        pm.draw_pixmap(k.x-(dir*10.*dpi*(1.-fade)) as i32,k.y-(glow*13.*dpi).round() as i32,text.as_ref(),
                            &PixmapPaint{opacity:visible*fade,..Default::default()},Transform::identity(),None);
                    }
                    if let Some(text)=self.caption.as_ref().filter(|_|visible>0.) {
                        let paint=PixmapPaint{opacity:visible*(1.-fade),..Default::default()};
                        pm.draw_pixmap(k.x+(dir*10.*dpi*fade) as i32,k.y-(glow*13.*dpi).round() as i32,text.as_ref(),&paint,Transform::identity(),None);
                    }
                    if glow>0.08 && h>=43. && open<1. {
                        let progress=crate::widget_data::dock_progress(song);
                        let line=progress.as_ref().map_or(0,|v|v.2);
                        let reveal=((glow-0.08)/0.92).clamp(0.,1.)*(1.-open);
                        let x=h+6.;
                        let width=w-x-if crate::widget_data::netease(&song.source){h*0.86}else{16.};
                        if self.detail.as_ref().is_none_or(|v|v.0!=line) {
                            let text=progress.as_ref().and_then(|v|v.1.get(line.checked_sub(1)?))
                                .map(|v|v.1.as_str()).filter(|s|!s.is_empty()).unwrap_or(&song.title);
                            if let Some(mut p)=Pixmap::new(k.w,k.h) {
                                label(&mut p,text,x*dpi,width*dpi,h*0.225*dpi,11.5*dpi,600,*label_dark,true);
                                self.detail=Some((line,p));
                            }
                        }
                        if let Some((_,p))=&self.detail {
                            pm.draw_pixmap(k.x,k.y,p.as_ref(),&PixmapPaint{opacity:reveal,..Default::default()},Transform::identity(),None);
                        }
                        if let Some((pos,_,_))=progress {
                            let c=if *label_dark {16}else{255};
                            for (n,alpha) in [(1.,48.),(pos,228.)] {
                                if let Some(bar)=gfx::rrect(x,h-7.,(width*n).max(2.),2.4,1.2) {
                                    ink.set_color(Color::from_rgba8(c,c,c,(alpha*reveal) as u8));
                                    pm.fill_path(&bar,&ink,FillRule::Winding,tf,None);
                                }
                            }
                        }
                    }
                    let (x,size)=art_box(h,m.play,glow);
                    let side=size+(58.+3.*m.play-size)*open;
                    let art_x=x+(46.-x)*open-2.*glow*(1.-open);
                    let center=h*0.5+(44.-h*0.5)*open;
                    let r=m.reveal;
                    let mix=r*r*(3.-2.*r);
                    if rise>0. {
                        let (pos,end)=crate::widget_data::dock_times(song).unwrap_or_default();
                        let key=(self.track,k.w,k.dpi,*label_dark,pos/1000,end/1000);
                        if self.mini.as_ref().is_none_or(|v|v.0!=key) {
                            if let Some(mut text)=Pixmap::new(k.w,(84.*dpi).ceil() as u32) {
                                let x=if song.art.is_some(){89.}else{h+6.};
                                let width=w-x-16.;
                                let dark=*label_dark;
                                label(&mut text,&song.title,x*dpi,width*dpi,30.*dpi,15.*dpi,650,dark,false);
                                label(&mut text,&song.artist,x*dpi,width*dpi,51.*dpi,12.*dpi,400,dark,false);
                                if end>0 {
                                    let time=|t:u64|format!("{}:{:02}",t/60000,t/1000%60);
                                    label(&mut text,&format!("{}   /   {}",time(pos),time(end)),x*dpi,width*dpi,69.*dpi,10.*dpi,500,dark,false);
                                }
                                self.mini=Some((key,text));
                            }
                        }
                        if let Some((_,text))=&self.mini {
                            let t=(1.-r*1.16).clamp(0.,1.);
                            pm.draw_pixmap(k.x+(dir*12.*dpi*(1.-t)) as i32,k.y,text.as_ref(),
                                &PixmapPaint{opacity:t*open*open,..Default::default()},Transform::identity(),None);
                        }
                        if end==0 && rise+h>113. {
                            // Playback indicator only. Never invent duration or position.
                            let c=if *label_dark {20}else{255};
                            let alpha=((rise+h-113.)/16.).clamp(0.,1.);
                            ink.set_color(Color::from_rgba8(c,c,c,(alpha*149.) as u8));
                            let phase=(self.beat%10000) as f32*0.29;
                            for i in 0..9 {
                                let a=i as f32-4.;
                                let v=(phase+a*1.2).sin()*0.5+0.5;
                                let len=2.+m.play*(2.+v*12.)*(1.-a.abs()*0.15);
                                if let Some(bar)=gfx::rrect(44.+a*4.,rise+h*0.5-len*0.5,2.3,len,1.15) {
                                    pm.fill_path(&bar,&ink,FillRule::Winding,tf,None);
                                }
                            }
                        }
                        if end>0 && rise+h>114. {
                            let c=if *label_dark {20}else{255};
                            for (n,a) in [(1.,60.),(pos as f32/end as f32,224.)] {
                                if let Some(bar)=gfx::rrect(19.,rise+h-46.,((w-38.)*n).max(2.),3.,1.5) {
                                    ink.set_color(Color::from_rgba8(c,c,c,(a*open) as u8));
                                    pm.fill_path(&bar,&ink,FillRule::Winding,tf,None);
                                }
                            }
                        }
                    }
                    if let Some(old)=&self.previous {
                        cover(pm,tf.pre_translate(art_x-dir*side*0.22*(1.-mix),center).pre_rotate(-dir*9.*(1.-mix)),old,side*(0.66+0.34*mix),mix);
                    }
                    if let Some(art)=&song.art {
                        let bounce=(r*std::f32::consts::TAU).sin()*0.034;
                        cover(pm,tf.pre_translate(art_x+dir*side*0.24*mix,center).pre_rotate(dir*8.*mix),art,side*(1.-0.29*mix+bounce),1.-mix);
                    }
                    let center=h*0.5+rise;
                    if crate::widget_data::netease(&song.source) {
                        let hot=m.hot[Heart as usize];
                        let press=m.press[Heart as usize];
                        let badge=1.-glow;
                        let heart_x=w-h*0.46;
                        let at=tf.pre_translate(heart_x,center-1.6*hot);
                        if let Some(path)=PathBuilder::from_circle(0.,0.,h*(0.255+0.024*hot)) {
                            let shade=if *label_dark {255}else{0};
                            ink.set_color(Color::from_rgba8(shade,shade,shade,(31.+36.*hot) as u8));
                            pm.fill_path(&path,&ink,FillRule::Winding,at,None);
                        }
                        if m.love>0. {
                            let pop=(m.love*std::f32::consts::PI).sin();
                            if let Some(ring)=PathBuilder::from_circle(0.,0.,h*(0.13+0.25*(1.-m.love))) {
                                ink.set_color(Color::from_rgba8(133,93,255,(174.*pop*m.love) as u8));
                                pm.stroke_path(&ring,&ink,&Stroke{width:1.5,..Default::default()},at,None);
                            }
                            gfx::glass_light(pm,tf,rect,radius,(heart_x,center),side*0.85,(255,42,91,(100.*pop) as u8),70);
                        }
                        let z=(h/61.)*(0.76+0.08*glow)*(1.+0.10*hot-0.19*press+0.30*(m.love*std::f32::consts::PI).sin());
                        let mut p=PathBuilder::new();
                        p.move_to(0.,9.);
                        p.cubic_to(-3.,6.,-10.,2.,-10.,-3.);
                        p.cubic_to(-10.,-9.,-3.,-11.,0.,-6.);
                        p.cubic_to(3.,-11.,10.,-9.,10.,-3.);
                        p.cubic_to(10.,2.,3.,6.,0.,9.);
                        p.close();
                        if let Some(path)=p.finish(){
                            let tf=at.pre_scale(z,z);
                            if song.liked==Some(true) {
                                ink.set_color(Color::from_rgba8(83,48,255,255));
                                let fill=((1.-m.love)*4.).min(1.);
                                pm.fill_path(&path,&ink,FillRule::Winding,tf.pre_scale(fill,fill),None);
                            }
                            ink.set_color(match song.liked {
                                Some(true)=>Color::from_rgba8(97,70,255,255),
                                Some(false) if *label_dark=>Color::from_rgba8(37,29,23,242),
                                Some(false)=>Color::from_rgba8(255,255,255,250),
                                None=>Color::from_rgba8(220,220,220,142),
                            });
                            pm.stroke_path(&path,&ink,&Stroke{width:1.85+badge*0.65,..Default::default()},tf,None);
                        }
                    }
                    if m.play>0. && layout.wave_visible() && visible>0. {
                        let at=tf.pre_translate(h+5.,h*0.68-glow*13.);
                        let v=if *label_dark {20}else{255};
                        ink.set_color(Color::from_rgba8(v,v,v,(218.*visible*m.play) as u8));
                        for i in 0..5 {
                            let phase=(self.beat%1_000_000) as f32*0.0625;
                            let x=i as f32;
                            let env=1.-0.19*(x-2.).abs();
                            let wave=(phase*(8.+x*0.87)+x*1.37).sin()*0.34
                                +(phase*5.1-x*0.89).cos()*0.16+0.5;
                            let swell=0.84+0.16*(phase*2.8-x*0.32).cos();
                            let len=2.+env*(3.+wave*13.)*m.play*swell;
                            if let Some(bar)=gfx::rrect(x*3.25,-len*0.5,2.,len,1.) {
                                pm.fill_path(&bar,&ink,FillRule::Winding,at,None);
                            }
                        }
                    }
                }
            }
            let show=if extra>0. {((m.controls-0.26)/0.74).max(0.)}else{1.};
            if show==0. {continue;}
            for (j,&b) in buttons.iter().enumerate() {
                let show=if idx==1 && j>=2 {
                    (layout.wing as f32*2.-(j-2) as f32).clamp(0.,1.)
                }else if extra>0. {
                    let lag=j as f32*0.1;
                    ((show-lag)/(1.-lag)).max(0.)
                }else{show};
                if show<=0. {continue;}
                if idx==0 && self.media.as_ref().is_some_and(|s|!s.can(j as u8)){continue;}
                let hot=m.hot[b as usize];
                let down=m.press[b as usize];
                let cx=offset+6.+(j as f32+0.5)*pitch;
                let cy=rise+if extra>0. && h>=43. {h*(0.60-0.10*open)}else{h*0.5};
                let cx=if idx==1 && j>=2 {cx-pitch*0.5*(1.-show)}else{cx};
                let local=tf.pre_translate(cx,cy-1.7*hot+2.*down+4.*(1.-show));
                let v=if colors[j]{23}else{255};
                if b==Lock && m.hold>0. {
                    let mut arc=PathBuilder::new();
                    for n in 0..=32 {
                        let a=std::f32::consts::TAU*(n as f32/32.*m.hold-0.25);
                        let (x,y)=(a.cos()*pitch*0.39,a.sin()*pitch*0.39);
                        if n==0 {arc.move_to(x,y);}else{arc.line_to(x,y);}
                    }
                    if let Some(path)=arc.finish() {
                        ink.set_color(Color::from_rgba8(v,v,v,192));
                        pm.stroke_path(&path,&ink,&Stroke{width:1.5,line_cap:tiny_skia::LineCap::Round,..Default::default()},local,None);
                    }
                }
                let alpha=if extra>0. && h>=46. {0.}else{22.*hot*show};
                if alpha>0. {
                    if let Some(circle)=PathBuilder::from_circle(0.,0.,(pitch-6.)*(0.5+0.06*hot-0.08*down)) {
                        ink.set_color(Color::from_rgba8(v,v,v,((alpha+36.*down)*show) as u8));
                        pm.fill_path(&circle,&ink,FillRule::Winding,local,None);
                    }
                }
                if b==PlayPause && extra>0. && h>=46. {
                    let rad=h*0.262;
                    if let Some(circle)=PathBuilder::from_circle(0.,0.,rad) {
                        ink.set_color(Color::from_rgba8(255,255,255,((64.+46.*hot)*show) as u8));
                        pm.fill_path(&circle,&ink,FillRule::Winding,local,None);
                        ink.set_color(Color::from_rgba8(255,255,255,(110.*show) as u8));
                        pm.stroke_path(&circle,&ink,&Stroke{width:0.7,..Default::default()},local,None);
                    }
                }
                let s=pitch/44.*(if b==PlayPause {1.04}else{0.92})*(1.+0.14*hot-0.20*down)
                    *if idx==1 {show}else if extra>0. && h>=46. {(h/65.).min(1.)}else{1.};
                ink.set_color(Color::from_rgba8(v,v,v,(246.*show) as u8));
                if b==PlayPause {
                    let t=m.play;
                    for (x0,x1,y0,y1) in [(-5.8,-1.6*t,7.5,4.+3.5*t),(1.6*t,7.-1.2*t,4.+3.5*t,0.3+7.2*t)] {
                        let mut bar=PathBuilder::new();
                        bar.move_to(x0,-y0);
                        bar.line_to(x1,-y1);
                        bar.line_to(x1,y1);
                        bar.line_to(x0,y0);
                        bar.close();
                        if let Some(path)=bar.finish() {
                            let at=local.pre_scale(s,s);
                            pm.fill_path(&path,&ink,FillRule::Winding,at,None);
                            pm.stroke_path(&path,&ink,&Stroke{width:0.95,line_join:tiny_skia::LineJoin::Round,..Default::default()},at,None);
                        }
                    }
                }else{
                    let shift=match b {Previous=> -2.2,Next=>2.2,_=>0.}*hot;
                    glyph(pm,local.pre_translate(shift,0.).pre_scale(s,s),b,&ink,hot);
                }
            }
        }
    }
}

// Leave the capsule's curved end clear, including both crossfade frames.
fn art_box(h:f32,playing:f32,hover:f32)->(f32,f32) {
    (h*0.64,h*(0.68+0.02*playing+0.012*hover))
}

#[test]
fn cover_stays_inside_capsule_during_track_change() {
    for h in [34.,43.,46.,61.,64.] {
        let (x,s)=art_box(h,1.,1.);
        for i in 0..=20 {
            let t=i as f32/20.;
            for (cx,dy,side) in [(x-h*0.07*t,h*0.04*t,s*(1.-0.27*t)),
                                  (x+h*0.07*t,h*0.04*t,s*(1.-0.22*t))] {
                assert!((h*0.5-cx+side*0.5).hypot(dy+side*0.5)<h*0.46);
                assert!(cx+side*0.5<=h);
            }
        }
    }
}

fn cover(pm:&mut PixmapMut,tf:Transform,art:&Pixmap,side:f32,opacity:f32) {
    let (w,h)=(art.width() as f32,art.height() as f32);
    let k=side/w.max(h);
    let pattern=Transform::from_row(k,0.,0.,k,-w*k*0.5,-h*k*0.5);
    let mut paint=Paint{anti_alias:true,..Default::default()};
    if let Some(path)=gfx::rrect(-w*k*0.5,-h*k*0.5,w*k,h*k,w.min(h)*k*0.13) {
        paint.set_color(Color::from_rgba8(0,0,0,(65.*opacity) as u8));
        pm.fill_path(&path,&paint,FillRule::Winding,tf.pre_translate(0.,1.3),None);
        paint.shader=Pattern::new(art.as_ref(),SpreadMode::Pad,FilterQuality::Bicubic,opacity,pattern);
        pm.fill_path(&path,&paint,FillRule::Winding,tf,None);
        paint.set_color(Color::from_rgba8(255,255,255,(55.*opacity) as u8));
        pm.stroke_path(&path,&paint,&Stroke{width:0.72,..Default::default()},tf,None);
    }
}

fn metadata(dst:&mut Pixmap,plate:&mut Pixmap,m:&crate::widget_data::Media,extra:f32,h:f32,d:f32,dark:bool) {
    let (cx,art_side)=art_box(h,0.,0.);
    let side=(art_side*d).round();
    let pad=((h*d-side)*0.5).round();
    let left=(cx*d-side*0.5).round();
    if m.art.is_none() {
        if let Some(path)=gfx::rrect(left,pad,side,side,side*0.13) {
            let mut paint=Paint{anti_alias:true,..Default::default()};
            paint.set_color(Color::from_rgba8(146,67,225,235));
            plate.fill_path(&path,&paint,FillRule::Winding,Transform::identity(),None);
            label(plate,"♪",left,side,pad+side*0.5,side*0.54,600,false,true);
        }
    }
    let x=((h+5.)*d).round();
    let limit=(extra*d-x-3.*d).max(1.);
    let two=h>=43. && !m.artist.trim().is_empty();
    let title_size=if m.title.chars().count()>27 && limit>210.*d {12.5}else{13.5};
    label(dst,&m.title,x,limit,h*d*if two{0.345}else{0.5},title_size*d,600,dark,false);
    if two {
        let gap=if m.playing && extra>=118. {20.*d}else{0.};
        label(dst,&m.artist,x+gap,limit-gap,h*d*0.68,11.5*d,400,dark,false);
    }
}

fn label(dst:&mut Pixmap,text:&str,x:f32,max:f32,cy:f32,size:f32,weight:i32,dark:bool,center:bool) {
    let f=gfx::Font{face:gfx::ui_face(),px:(size*2.).round() as i32,weight};
    let value=if dark {18}else{255};
    let mut s:String=text.chars().filter(|c|!c.is_control()).take(80).collect();
    if s.is_empty(){return;}
    let Some(img)=gfx::panel_text(&s,f,(value,value,value)) else{return};
    let mut img=img;
    if img.width() as f32>max {
        let mut hi=s.chars().count();
        let mut lo=0;
        let original=std::mem::take(&mut s);
        while lo<hi {
            let mid=(lo+hi).div_ceil(2);
            let test:String=original.chars().take(mid).chain(['…']).collect();
            if gfx::measure(&test,f).0 as f32<=max*2.-4. {lo=mid;}else{hi=mid-1;}
        }
        s=original.chars().take(lo).chain(['…']).collect();
        let Some(short)=gfx::panel_text(&s,f,(value,value,value)) else{return};
        img=short;
    }
    let xx=if center{x+0.5*(max-img.width() as f32)}else{x};
    let paint=PixmapPaint{opacity:if weight<500{0.78}else{1.},..Default::default()};
    dst.draw_pixmap(xx.round() as i32,(cy-img.height() as f32/2.).round() as i32,img.as_ref(),&paint,Transform::identity(),None);
}

fn glyph(pm:&mut PixmapMut,tf:Transform,b:Button,ink:&Paint,t:f32) {
    let rect=|pm:&mut PixmapMut,x,y,w,h,r,stroke| {
        if let Some(path)=gfx::rrect(x,y,w,h,r) {
            if stroke {pm.stroke_path(&path,ink,&Stroke{width:1.65,..Default::default()},tf,None);}
            else {pm.fill_path(&path,ink,FillRule::Winding,tf,None);}
        }
    };
    match b {
        Desktop=>{
            rect(pm,-9.,-7.,18.,12.,2.6,true);
            for sign in [-1.,1.] {
                let x=sign*(3.4+t*6.);
                rect(pm,x-2.65,-3.3+sign*(1.+3.*t),5.3,4.6,1.2,false);
            }
            rect(pm,-4.6,7.,9.2,1.7,0.85,false);
        }
        Overview=>{
            let split=1.8-3.5*t;
            rect(pm,-9.-t,-7.5-t,8.9-2.*t,6.6+split,1.7,true);
            rect(pm,2.9-2.*t,-7.5+t,6.1+3.*t,15.-2.*t,1.7,true);
            rect(pm,-9.-t,2.1+split-t,8.9-2.*t,5.4-split+2.*t,1.4,false);
        }
        Snip=>{
            for sx in [-1.,1.] { for sy in [-1.,1.] {
                let x=sx*(9.-1.7*t);
                let y=sy*(8.-1.7*t);
                let mut path=PathBuilder::new();
                path.move_to(x-4.5*sx,y);
                path.quad_to(x,y,x,y-4.5*sy);
                if let Some(p)=path.finish() {
                    pm.stroke_path(&p,ink,&Stroke{width:1.95,line_cap:tiny_skia::LineCap::Round,..Default::default()},tf,None);
                }
            }}
            rect(pm,-2.5,-2.5,5.,5.,2.5,true);
        }
        Lock=>{
            let mut hook=PathBuilder::new();
            hook.move_to(-4.,-1.);
            hook.line_to(-4.,-4.-t);
            hook.cubic_to(-4.,-10.-t,4.,-10.-t,4.,-4.-t);
            hook.line_to(4.,-1.-3.5*t);
            if let Some(p)=hook.finish() {
                pm.stroke_path(&p,ink,&Stroke{width:1.9,line_cap:tiny_skia::LineCap::Round,..Default::default()},tf,None);
            }
            rect(pm,-6.5,-1.5,13.,10.,2.5,true);
            rect(pm,-1.,1.5,2.,4.,1.,false);
        }
        _=>{
            let dir=if b==Previous {-1.}else{1.};
            let x=if b==PlayPause {-6.}else{-4.6};
            let tip=if b==PlayPause {8.}else{4.2};
            let h=if b==PlayPause {8.}else{6.5};
            let mut p=PathBuilder::new();
            p.move_to(x*dir,-h+1.5);
            p.quad_to(x*dir,-h-0.4,(x+1.7)*dir,-h+0.6);
            p.line_to(tip*dir,-1.25);
            p.quad_to((tip+2.)*dir,0.,tip*dir,1.25);
            p.line_to((x+1.7)*dir,h-0.6);
            p.quad_to(x*dir,h+0.4,x*dir,h-1.5);
            p.close();
            if let Some(path)=p.finish(){
                let spread=if b==PlayPause {0.}else{4.5};
                pm.fill_path(&path,ink,FillRule::Winding,tf.pre_translate(-spread,0.),None);
                if spread>0. {pm.fill_path(&path,ink,FillRule::Winding,tf.pre_translate(spread,0.),None);}
            }
        }
    }
}



#[test]
fn motion_settles_and_respects_reduced_motion() {
    let mut p=Panels::default();
    p.media=Some(crate::widget_data::Media{buttons:7,source:String::new(),title:"Test".into(),artist:String::new(),playing:true,art:None,liked:None});
    assert!(p.advance(0.016,Some(Next),None,false));
    assert!(p.motion.hot[2]>0. && p.motion.hot[2]<1.);
    for _ in 0..90 {p.advance(0.016,Some(Next),None,false);}
    assert!(!p.advance(0.016,Some(Next),None,false));
    assert_eq!(p.motion.play,1.);
    assert!(!p.advance(0.016,None,None,true));
    assert_eq!(p.motion.hot,[0.;8]);
}

#[test]
fn expanded_track_keeps_hit_boxes_aligned() {
    let panel=Layout::new(1920.,80.,61.,350.).unwrap().expanded(true);
    assert!(panel.extra>150.);
    for free in 216..=350 {
        let l=Layout::new(1920.,80.,61.,free as f64).unwrap().expanded(true);
        assert!(l.extra>0. && l.left>=0.);
        assert!(l.left+l.width(0)<=free as f64);
        for (j,btn) in [Previous,PlayPause,Next].into_iter().enumerate(){
            let x=l.left+l.transport()+6.+l.spacing(0)*(j as f64+0.5);
            assert_eq!(l.hit(x,80.),Some(btn));
            assert!(!l.over_heart(x,80.));
        }
    }
    assert!(panel.over_heart(panel.left+panel.width(0)-panel.height*0.46,80.));
    assert!(!panel.over_heart(panel.left+panel.transport()+6.,80.));
    assert!(panel.over_song(panel.left+16.,80.));
    assert!(!panel.over_song(960.,80.));
    assert_eq!(panel.left+panel.extra+12.+3.*panel.pitch,1920.-panel.right);
    assert_eq!(panel.hit(panel.left+panel.transport()+6.+2.5*panel.pitch,80.),Some(Next));
    assert_eq!(panel.hit(panel.left+16.,80.),None);
    assert_eq!(panel.hit(panel.left+panel.transport()+6.+1.5*panel.pitch,80.),Some(PlayPause));
    assert!(panel.left+panel.extra+12.+3.*panel.pitch<350.);
    assert_eq!(Layout::new(1280.,80.,61.,200.).unwrap().expanded(true).extra,0.);
}

#[test]
fn beat_only_matches_full_controls() {
    let mut panels=Panels::default();
    let mut bg=Pixmap::new(840,192).unwrap();
    bg.fill(Color::from_rgba8(40,48,60,255));
    let mut layout=Layout::new(560.,32.,61.,330.).unwrap().expanded(true);
    layout.right=420.;
    panels.media=Some(crate::widget_data::Media{buttons:7,source:String::new(),title:"Test".into(),
        artist:"Artist".into(),playing:true,art:Some(std::sync::Arc::new(bg.clone())),liked:None});
    panels.motion.play=1.;
    let mut partial=Pixmap::new(840,192).unwrap();
    panels.draw(layout,&mut partial.as_mut(),Transform::from_scale(1.5,1.5),1.5,Some((&bg,0.,0.)),0,None);
    let before=partial.clone();
    panels.beat=17;
    let mut full=Pixmap::new(840,192).unwrap();
    panels.composite(layout,&mut full.as_mut(),1.5,2);
    let (k,_,_,_)=panels.layers[0].as_ref().unwrap();
    for y in k.y..k.y+k.h as i32 {
        let offset=((y*840+k.x)*4) as usize;
        partial.data_mut()[offset..offset+k.w as usize*4].fill(0);
    }
    panels.composite(layout,&mut partial.as_mut(),1.5,1);
    assert!(before.data()!=partial.data());
    assert!(partial.data()==full.data());
}

#[test]
#[ignore]
fn music_panel_snapshot() {
    use windows::Win32::System::Com::*;
    unsafe {let _=CoInitializeEx(None,COINIT_MULTITHREADED);}
    let mut panels=Panels::default();
    panels.media=crate::widget_data::test_song();
    if let Some(m)=&panels.media {
        println!("native=true, playing={}, cover={}, netease={}",m.playing,m.art.is_some(),crate::widget_data::netease(&m.source));
    } else {
        panels.media=Some(crate::widget_data::Media{buttons:7,source:String::new(),title:"晚风与远山 · Live".into(),
            artist:"Studio".into(),playing:false,art:None,liked:None});
    }
    let mut image=Pixmap::new(840,192).unwrap();
    for pass in 0..2 {
        let mut bg=Pixmap::new(840,192).unwrap();
        let shade=if pass==0 {44}else{211};
        bg.fill(Color::from_rgba8(shade+24,shade+6,shade,255));
        let start=pass*840*96*4;
        image.data_mut()[start..start+840*96*4].copy_from_slice(&bg.data()[..840*96*4]);
        let mut l=Layout::new(560.,32.+64.*pass as f64,61.,330.).unwrap().expanded(true);
        l.right=350.;
        if pass==1 {l=l.extend(1.);}
        panels.inside=pass==1;
        if pass==1 {panels.proximity(Some(l),l.right,l.cy);}
        panels.accent=palette(panels.media.as_ref().and_then(|m|m.art.as_deref()));
        panels.point(if pass==1 {l.light_at(l.left+l.transport()+6.+1.5*l.pitch,l.cy)}else{None});
        panels.media.as_mut().unwrap().playing=pass==1;
        if pass==1 {println!("timeline={}",crate::widget_data::dock_progress(panels.media.as_ref().unwrap()).is_some());}
        panels.media.as_mut().unwrap().liked=Some(pass==1);
        for _ in 0..14 {panels.advance(0.016,if pass==1 {Some(Heart)}else{None},None,false);}
        panels.draw(l,&mut image.as_mut(),Transform::from_scale(1.5,1.5),1.5,Some((&bg,0.,0.)),pass as u64,None);
    }
    assert!(gfx::save_png("target/music_panel.png",840,192,image.data()));
}

#[test]
fn reversing_wing_settles_and_cancels_press() {
    let mut p=Panels::default();
    for frames in [2,5,12,30] {
        p.point(Some((1,40.,22.)));
        for _ in 0..frames {p.advance(0.016,Some(Desktop),None,false);}
        let w=p.wing();
        p.point(None);
        p.advance(0.016,None,None,false);
        assert!((w-p.wing()).abs()<0.25);
        for _ in 0..65 {p.advance(0.016,None,None,false);}
        assert_eq!(p.wing(),0.);
        assert!(!p.advance(0.016,None,None,false));
    }
    for _ in 0..50 {p.advance(0.016,Some(Lock),Some(Lock),false);}
    assert_eq!(p.motion.hold,1.);
    p.advance(0.016,None,None,true);
    assert_eq!(p.motion.hold,0.);
}

#[test]
fn glass_pull_keeps_original_rim() {
    for scale in [1,2,3] {
        let (w,h)=(120*scale,61*scale);
        for radius in [20.,29.] {
            let mut p=Pixmap::new(w,h).unwrap();
            let r=radius*scale as f32;
            let path=gfx::rrect(0.,0.,w as f32,h as f32,r).unwrap();
            let mut ink=Paint{anti_alias:true,..Default::default()};
            ink.set_color(Color::from_rgba8(70,50,118,219));
            p.fill_path(&path,&ink,FillRule::Winding,Transform::identity(),None);
            ink.set_color(Color::from_rgba8(220,221,255,200));
            p.stroke_path(&path,&ink,&Stroke{width:1.1*scale as f32,..Default::default()},Transform::identity(),None);
            for (i,px) in p.data_mut().chunks_exact_mut(4).enumerate() {
                if px[3]==219 {px[0]=(i%w as usize%110) as u8;}
            }
            let old=p.clone();
            for right in [true,false] {
                shoulder(&mut p.as_mut(),(0,0,w as i32,h as i32),right,1.,r);
            }
            for (a,b) in old.data().chunks_exact(4).zip(p.data().chunks_exact(4)) {
                assert_eq!(a[3],b[3]);
                if a[3]!=219 {assert_eq!(a,b);}
            }
            assert!(p.data()!=old.data());
        }
    }
}

#[test]
fn optical_layers_preserve_alpha_and_clip_offscreen() {
    let mut scene=Pixmap::new(400,60).unwrap();
    scene.fill(Color::from_rgba8(120,84,69,255));
    transmit(&mut scene);
    let base=scene.clone();
    spill(&mut scene.as_mut(),(0,0,400,60),[24,128,255,120]);
    assert!(scene.data()[0]>base.data()[0]);
    assert_eq!(&scene.data()[1200..1600],&base.data()[1200..1600]);
    for (a,b) in scene.data().chunks_exact(4).zip(base.data().chunks_exact(4)) {
        assert_eq!(a[3],b[3]);
    }
    for x in [-500,-25,0,370,460] {
        let rect=(x,-10,160,80);
        spill(&mut scene.as_mut(),rect,[210,154,83,150]);
        for right in [false,true] {shoulder(&mut scene.as_mut(),rect,right,1.,30.);}
    }
    assert!(scene.data().chunks_exact(4).all(|p|p[..3].iter().all(|c|*c<=p[3])));
}

#[test]
fn rapid_transfers_settle_without_idle_repaint() {
    let mut p=Panels::default();
    let layout=Layout::new(1920.,80.,61.,330.).unwrap();
    p.media=Some(crate::widget_data::Media{buttons:7,source:String::new(),title:"Test".into(),
        artist:String::new(),playing:true,art:Some(std::sync::Arc::new(Pixmap::new(4,4).unwrap())),liked:None});
    p.old_accent=[250,128,36];p.accent=[35,100,244];
    p.motion.tint=1.;
    for n in 0..1200 {
        let x=if n%40<20 {layout.free-8.}else{layout.right};
        p.proximity(Some(layout),x,80.);
        p.point(layout.light_at(x,80.));
        p.advance(0.008,None,None,false);
        assert!(p.edge.iter().all(|v|(0.0..=1.0).contains(v)));
    }
    assert_eq!(p.ambient(),[35,100,244,120]);
    p.proximity(None,0.,0.);
    p.point(None);
    p.media=None;
    for _ in 0..180 {p.advance(0.016,None,None,false);}
    let rev=p.revision;
    assert_eq!(p.ambient(),[0;4]);
    assert_eq!(p.edge,[0.,0.]);
    assert!(!p.advance(0.016,None,None,false));
    assert_eq!(rev,p.revision);
}

#[test]
fn wing_retraction_matches_full_pixels() {
    let mut p=Panels::default();
    let mut bg=Pixmap::new(1000,90).unwrap();
    bg.fill(Color::from_rgba8(71,51,32,255));
    let scene=Some((&bg,0.,0.));
    let mut sf=gfx::Surface::new(1000,90).unwrap();
    sf.bytes().fill(0);
    let layout=Layout::new(1000.,45.,61.,270.).unwrap();
    p.draw(layout,&mut sf.pixmap(),Transform::identity(),1.,scene,1,None);
    for t in [0.26,0.76,1.014,1.,0.35,0.72,0.] {
        let l=layout.extend(t);
        p.revision+=1;
        // A null window has no compositor. Compare the DIB before presentation.
        let _=p.refresh_controls(l,&mut sf,windows::Win32::Foundation::HWND::default(),1.,scene,1,None);
        let mut full=Pixmap::new(1000,90).unwrap();
        Panels::default().draw(l,&mut full.as_mut(),Transform::identity(),1.,scene,1,None);
        assert!(sf.bytes()==full.data(),"partial mismatch at {t}");
    }
}

#[test]
fn extra_actions_follow_visible_glass() {
    let p=Layout::new(1920.,80.,61.,320.).unwrap();
    for (i,btn) in [Desktop,Overview,Snip,Lock].into_iter().enumerate() {
        let x=p.right+6.+(i as f64+0.5)*p.pitch;
        assert_eq!(p.extend(1.).hit(x,80.),Some(btn));
        assert_eq!(p.extend(0.7).hit(x,80.),(i<2).then_some(btn));
        assert!(p.extend(1.).light_at(x,80.).is_some());
    }
    assert_eq!(Layout::new(1280.,80.,61.,200.).unwrap().extend(1.).wing,0.);
    let q=p.expanded(false);
    assert!(q.width(0)<p.width(0));
    assert_eq!(q.hit(q.left+q.width(0)/2.,80.),Some(PlayPause));
}

#[test]
fn buttons_match_drawn_positions_and_fold_on_narrow_screens() {
    assert!(Layout::new(1280.,80.,61.,110.).is_none());
    let p=Layout::new(1920.,80.,61.,320.).unwrap();
    for (start,buttons) in p.groups() {
        for (i,&button) in buttons.iter().enumerate() {
            let x=start+6.+(i as f64+0.5)*p.pitch;
            assert_eq!(p.hit(x,80.),Some(button));
            assert_eq!(p.hit(x,51.),None);
        }
    }
    assert_eq!(p.hit(960.,80.),None);
}

#[test]
fn media_hover_never_collapses_at_old_threshold(){
    for height in [44.,50.,61.,64.]{
        let mut p=Panels::default();
        p.media=Some(crate::widget_data::Media{source:"cloudmusic.exe".into(),title:"Test".into(),
            artist:"Artist".into(),buttons:7,art:None,playing:true,liked:Some(false)});
        let mut buf=Pixmap::new(1200,96).unwrap();
        for n in 0..72 {
            p.inside=n%24<12;
            p.advance(0.016,None,None,false);
            let free=276.+(n as f64*0.2).sin()*32.;
            let l=Layout::new(1200.,48.,height,free).unwrap().expanded(true);
            assert!(l.extra>0.);
            p.draw(l,&mut buf.as_mut(),Transform::identity(),1.,None,0,None);
            assert!(p.caption.is_some());
        }
    }
}

#[cfg(test)]
fn preview_player()->Panels {
    let mut art=Pixmap::new(96,96).unwrap();
    for (i,c) in art.data_mut().chunks_exact_mut(4).enumerate() {
        let x=(i%96) as f32;
        let y=(i/96) as f32;
        let mut color=[195,(106.+y) as u8,248,255];
        if (x-62.).hypot(y-34.)<17. {color=[184,242,255,255];}
        for j in 0..4 {
            if y>47.+11.*j as f32+9.*(x*0.057+j as f32*2.).sin() {
                color=[180-j*22,108-j*23,167-j*41,255];
            }
        }
        c.copy_from_slice(&color);
    }
    let mut p=Panels::default();
    p.media=Some(crate::widget_data::Media{buttons:7,source:"cloudmusic.exe".into(),
        title:"晚风与远山".into(),artist:"Yunine Studio".into(),playing:true,art:Some(std::sync::Arc::new(art)),liked:Some(true)});
    p.accent=palette(p.media.as_ref().and_then(|m|m.art.as_deref()));
    p
}

#[test]
fn dwell_reverses_and_rests() {
    let mut p=preview_player();
    p.inside=true;
    for _ in 0..20 {p.advance(0.016,None,None,false);}
    assert_eq!(p.lift(),0.);
    for _ in 0..7 {p.advance(0.016,None,None,false);}
    let t=p.lift();
    assert!(t>0. && t<1.);
    p.inside=false;
    p.advance(0.016,None,None,false);
    assert!((t-p.lift()).abs()<0.16);
    for _ in 0..80 {p.advance(0.016,None,None,false);}
    assert_eq!(p.lift(),0.);
    assert!(!p.advance(0.016,None,None,false));
    p.inside=true;
    assert!(!p.advance(0.016,None,None,true));
    assert_eq!(p.lift(),1.);
    p.media=None;
    p.advance(0.016,None,None,true);
    assert_eq!(p.lift(),0.);
}

#[test]
fn player_lift_preserves_transport_and_heart() {
    let l=Layout::new(1200.,122.,61.,330.).unwrap().expanded(true);
    let x=l.left+l.width(0)*0.5;
    for i in 0..=20 {
        let a=l.lift(i as f32/20.);
        assert_eq!(a.hit(x,l.cy),Some(PlayPause));
        assert!(a.over_heart(l.left+l.width(0)-28.,l.cy));
        assert!(a.over_song(x,l.cy-a.rise));
        assert!(a.cy-a.rise-l.height*0.5>=4.);
        assert_eq!(a.hit(x,l.cy-42.),None);
    }
}

#[test]
#[ignore]
fn player_stages_snapshot() {
    let mut p=preview_player();
    let mut bg=Pixmap::new(690,640).unwrap();
    for (i,c) in bg.data_mut().chunks_exact_mut(4).enumerate() {
        let a=1.-((i%690) as f32-130.).hypot((i/690) as f32-340.)/640.;
        c.copy_from_slice(&[(70.+83.*a) as u8,(37.+33.*a) as u8,(23.+47.*a) as u8,255]);
    }
    let mut out=bg.clone();
    for (n,(cy,frames)) in [(39.,50),(113.,16),(271.,60)].into_iter().enumerate() {
        p.inside=n>0;
        for _ in 0..frames {p.advance(0.016,None,None,false);}
        let l=Layout::new(1200.,115.5,61.,330.).unwrap().expanded(true).lift(p.lift());
        p.draw(l,&mut out.as_mut(),Transform::from_scale(2.,2.).post_translate(0.,(cy-115.5)*2.),2.,Some((&bg,0.,0.)),1,None);
    }
    assert!(gfx::save_png("target/player-stages.png",690,640,out.data()));
}

#[test]
fn music_capsule_expand_keeps_right_anchor_and_settles() {
    let base=Layout::new(1920.,80.,61.,350.).unwrap();
    let compact=base.expanded(false);
    let full=base.expanded(true);
    let anchor=350.-8.;
    assert!((base.expand_t(0.).left-compact.left).abs()<1e-6);
    assert!((base.expand_t(1.).left-full.left).abs()<1e-6);
    for i in 0..=20 {
        let l=base.expand_t(i as f32/20.);
        assert!(((l.left+l.width(0))-anchor).abs()<1e-6, "right edge drifted at step {i}");
    }
    let mut p=preview_player();
    for _ in 0..45 {p.advance(0.016,None,None,false);}
    assert_eq!(p.expand(),1.);
    p.media=None;
    for _ in 0..45 {p.advance(0.016,None,None,false);}
    assert_eq!(p.expand(),0.);
}
