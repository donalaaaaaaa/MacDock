//! Control Center (port of ControlCenter.cs): connectivity, appearance, power mode, display, sound and now playing.

use std::sync::{Arc, Mutex};

use crate::music::Media;

use crate::flyout::{white, Cmd, Content, Ui, ACCENT4};
use crate::menubar::net;
use crate::sysctl::{self, spawn};

const OFF: (u8, u8, u8, u8) = (255, 255, 255, 0x30);

const ID_WIFI_DOT: u32 = 1;
const ID_WIFI_TEXT: u32 = 2;
const ID_BT_DOT: u32 = 3;
const ID_BT_TEXT: u32 = 4;
const ID_DARK: u32 = 5;
const ID_POWER_DOT: u32 = 6;
const ID_POWER_TEXT: u32 = 7;
const ID_BRIGHT: u32 = 8;
const ID_VOL: u32 = 9;
const ID_PREV: u32 = 10;
const ID_PLAY: u32 = 11;
const ID_NEXT: u32 = 12;
const ID_DISPLAY_TEXT: u32 = 13;
const ID_SOUND_TEXT: u32 = 14;
const ID_SAVER_DOT: u32 = 15;
const ID_SAVER_TEXT: u32 = 16;
const ID_MIXER: u32 = 17;
const ID_NOTIFICATIONS: u32 = 18;
const ID_OVERVIEW: u32 = 19;
const ID_STAGE: u32 = 22;
const ID_BACK: u32 = 20;
const ID_FOOTER: u32 = 21;
/// detail pages: power modes, output devices, monitor sliders, paired Bluetooth devices
const ID_PM: u32 = 30;
const ID_OUT: u32 = 40;
const ID_MON: u32 = 60;
const ID_BT_DEV: u32 = 100;
const MAX_ROWS: usize = 16;

/// The panel shows one page at a time; a tile's text opens its page, the chevron comes back (macOS).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Main,
    Bluetooth,
    Power,
    Display,
    Sound,
}


/// what the slow reads said last time (Energy Saver ~90 ms, the Wi-Fi name ~30 ms), shown while they run again
static LAST_SAVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LAST_WIFI: Mutex<String> = Mutex::new(String::new());

#[cfg(test)]
use crate::music::known as player;
#[test]
fn dock_player_excludes_browser_sessions() {
    for id in ["chrome.exe","msedge.exe","firefox.exe","Chrome.123.Music","browser.cloudmusic.exe","", "Mozilla.Firefox_abc!spotify"] {
        assert!(!player(id));
    }
    for id in ["cloudmusic.exe",r"D:\Music\cloudmusic.exe","QQMusic.exe","SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"] {
        assert!(player(id));
    }
}

#[derive(Default)]
struct State {
    revisions: [u64;2],
    polling: [bool;2],
    wifi_on: Option<bool>,
    wifi_sub: String,
    bt: Option<bool>, // None = no radio
    bt_looked: bool,
    brightness: Option<f32>,
    volume: Option<f32>,
    media: Option<Media>,
    /// Energy Saver holding the power mode, once read on the worker
    saver: Option<bool>,
    /// Energy Saver's own on/off switch as Windows reports it; None on a machine without one (no tile)
    saver_tile: Option<bool>,
    /// external monitors with DDC/CI brightness (None: not read yet)
    monitors: Option<Vec<sysctl::Monitor>>,
    /// playback devices, read when the Sound page opens
    outputs: Option<Vec<sysctl::AudioOut>>,
    /// paired Bluetooth devices, read when the Bluetooth page opens
    bt_devs: Option<Vec<sysctl::BtDevice>>,
}

/// (pending value, worker running)
type Job<T> = Arc<Mutex<(Option<T>, bool)>>;

pub struct ControlCenter {
    hwnd: isize,
    st: Arc<Mutex<State>>,
    dark: bool,
    power: usize,
    /// Energy Saver holds the system at Efficiency over `power`
    saver: bool,
    /// slider values while dragging (the worker's reads must not fight the mouse)
    drag: Option<(u32, f32)>,
    lift: Option<(u32, std::time::Instant, f32, bool)>,
    hovered: Option<u32>,
    wheel_delta: i32,
    bright_job: Job<u8>,
    vol_job: Job<f32>,
    mon_job: Job<(usize, u8)>,
    page: Page,
}

fn wifi_sub(on: Option<bool>) -> String {
    if on.is_none() { return crate::i18n::t("Unavailable").into(); }
    if on == Some(false) {
        return crate::i18n::t("Off").into();
    }
    match net::current() {
        Some((ssid, _)) => ssid,
        None if net::wired() => crate::i18n::t("Not connected · Ethernet").into(),
        None => crate::i18n::t("Not connected").into(),
    }
}

fn read_media(st: &Mutex<State>) {
    let current = crate::music::control_song();
    st.lock().unwrap().media = current;
}

impl ControlCenter {
    pub fn new() -> ControlCenter {
        // only cheap reads here: the panel opens at once and the worker fills in the rest
        let st = State { wifi_on: None, wifi_sub: LAST_WIFI.lock().unwrap().clone(), bt: None, ..Default::default() };
        ControlCenter {
            hwnd: 0, st: Arc::new(Mutex::new(st)), dark: sysctl::dark(), power: sysctl::power_mode(),
            saver: LAST_SAVER.load(std::sync::atomic::Ordering::Relaxed), drag: None, lift: None,
            hovered: None, wheel_delta: 0,
            bright_job: Arc::new(Mutex::new((None, false))), vol_job: Arc::new(Mutex::new((None, false))),
            mon_job: Arc::new(Mutex::new((None, false))), page: Page::Main,
        }
    }

    fn work(&self, f: impl FnOnce(&Mutex<State>) + Send + 'static) {
        let st = self.st.clone();
        spawn(self.hwnd, move || f(&st));
    }

    /// Latest-value-wins setter: one worker drains the slot so a fast drag never queues a backlog.
    fn push_job<T: Send + 'static + Copy>(&self, slot: &Job<T>, v: T, apply: fn(T)) {
        let start = {
            let mut s = slot.lock().unwrap();
            s.0 = Some(v);
            !std::mem::replace(&mut s.1, true)
        };
        if start {
            let slot = slot.clone();
            std::thread::spawn(move || {
                let _com = sysctl::mta();
                loop {
                    let next = {
                        let mut s = slot.lock().unwrap();
                        let n = s.0.take();
                        if n.is_none() {
                            s.1 = false;
                        }
                        n
                    };
                    match next {
                        Some(v) => apply(v),
                        None => break,
                    }
                }
            });
        }
    }

    fn slider_value(&self, id: u32, fx: f32, w: f32) -> f32 {
        let _ = id;
        ((fx * w - TRACK_INSET - THUMB) / (w - TRACK_INSET - 2.*THUMB).max(1.)).clamp(0.,1.)
    }

    fn elevation(&self,id:u32)->f32 {
        let Some((active,start,from,down))=self.lift else{return 0.};
        if active!=id {return 0.}
        let t=if crate::flyout::motion(){start.elapsed().as_secs_f32()}else{1.};
        let target=if down {1.}else{0.};
        if t>=0.21 {return target}
        target+(from-target)*(-26.*t).exp()*(29.*t).cos()
    }

    fn set_slider(&mut self, id: u32, v: f32) {
        if self.drag==Some((id,v)) {return;}
        {
            let mut st=self.st.lock().unwrap();
            if id==ID_BRIGHT && st.brightness.is_none() && (st.polling[0] || st.monitors.as_ref().is_none_or(Vec::is_empty)) {return;}
            st.revisions[usize::from(id==ID_VOL)]+=1;
        }
        self.drag = Some((id, v));
        let pct = (v * 100.0).round() as u8;
        if id == ID_VOL {
            self.st.lock().unwrap().volume = Some(v);
            self.push_job(&self.vol_job.clone(), v, sysctl::set_volume);
        } else if id >= ID_MON && id < ID_MON + MAX_ROWS as u32 {
            let i = (id - ID_MON) as usize;
            if let Some(m) = self.st.lock().unwrap().monitors.as_mut().and_then(|m| m.get_mut(i)) {
                m.level = pct;
            }
            self.push_job(&self.mon_job.clone(), (i, pct), sysctl::set_monitor_brightness);
        } else {
            let mut st = self.st.lock().unwrap();
            if st.brightness.is_some() {
                st.brightness = Some(v);
                drop(st);
                self.push_job(&self.bright_job.clone(), pct, sysctl::set_brightness);
            } else {
                // a desktop: the Display tile drives every external monitor together
                for m in st.monitors.iter_mut().flatten() {
                    m.level = pct;
                }
                drop(st);
                self.push_job(&self.mon_job.clone(), (usize::MAX, pct), sysctl::set_monitor_brightness);
            }
        }
    }

    // Do not let a slow read block the renderer or overwrite a newer user gesture.
    fn sample_level(&self, volume:bool) {
        let i=usize::from(volume);
        if self.drag.is_some() || (if volume {self.vol_job.lock().unwrap().1} else {self.bright_job.lock().unwrap().1}) {return;}
        let rev={
            let mut s=self.st.lock().unwrap();
            if s.polling[i] || (!volume && s.brightness.is_none() && s.monitors.is_some()) {return;}
            s.polling[i]=true;
            s.revisions[i]
        };
        self.work(move |st| {
            let value=if volume {sysctl::volume()} else {sysctl::brightness().map(|v|v as f32/100.)};
            let mut s=st.lock().unwrap();
            s.polling[i]=false;
            if rev==s.revisions[i] && value.is_some() {
                if volume {s.volume=value;} else {s.brightness=value;}
            }
        });
    }

    fn refresh(&self) {
        self.sample_level(true);
        self.sample_level(false);
        read_media(&self.st);
    }

    fn is_slider(id: u32) -> bool {
        id == ID_BRIGHT || id == ID_VOL || (ID_MON..ID_MON + MAX_ROWS as u32).contains(&id)
    }

    fn open_page(&mut self, p: Page) {
        self.page = p;
        match p {
            Page::Sound => self.work(|st| {
                let outs = sysctl::audio_outputs();
                let mut s = st.lock().unwrap();
                s.outputs = Some(outs);
            }),
            Page::Bluetooth => self.work(|st| {
                let devs = sysctl::bt_paired();
                st.lock().unwrap().bt_devs = Some(devs);
            }),
            Page::Display => self.work(|st| {
                let mons = sysctl::monitors();
                st.lock().unwrap().monitors = Some(mons);
            }),
            Page::Power | Page::Main => {}
        }
    }

    fn media_cmd(&self, id: u32) {
        let state = self.st.lock().unwrap();
        crate::music::music_cmd(match id { ID_PREV => 0, ID_NEXT => 2, _ => 1 }, state.media.as_ref());
    }
}

const PANEL_W: f32 = 368.;
const PAD: f32 = 12.;
const SLIDER_W: f32 = PANEL_W - 2. * (crate::flyout::MARGIN + PAD + 10.);
const TRACK_INSET: f32 = 0.;
const THUMB: f32 = 13.;

impl Content for ControlCenter {
    fn width(&self) -> f32 {
        PANEL_W
    }
    fn padding(&self) -> (f32, f32) {
        (PAD, PAD)
    }
    fn period_ms(&self) -> u32 {
        2000
    }
    fn opened(&mut self, hwnd: isize) {
        self.hwnd = hwnd;
        self.refresh();
        self.work(|st| {
            let on = sysctl::wifi_on();
            let sub = wifi_sub(on);
            *LAST_WIFI.lock().unwrap() = sub.clone();
            {
                let mut s = st.lock().unwrap();
                s.wifi_on = on;
                s.wifi_sub = sub;
            }
            let saver = sysctl::power_saver();
            LAST_SAVER.store(saver, std::sync::atomic::Ordering::Relaxed);
            let tile = sysctl::energy_saver_on();
            {
                let mut s = st.lock().unwrap();
                s.saver = Some(saver);
                s.saver_tile = tile;
            }
            let bt = sysctl::bluetooth().map(|r| r.State().is_ok_and(|x| x == windows::Devices::Radios::RadioState::On));
            {
                let mut s = st.lock().unwrap();
                s.bt = bt;
                s.bt_looked = true;
            }
        });
        self.work(|st| {
            let mons = sysctl::monitors();
            st.lock().unwrap().monitors = Some(mons);
        });
    }
    fn tick(&mut self) {
        match self.page {
            // a device connecting or dropping shows within a couple of seconds
            Page::Bluetooth => self.work(|st| {
                let devs = sysctl::bt_paired();
                st.lock().unwrap().bt_devs = Some(devs);
            }),
            _ => self.refresh(),
        }
    }
    fn escape(&mut self)->Cmd {
        if self.page==Page::Main {return Cmd::Close;}
        self.page=Page::Main;
        self.hover(None);
        Cmd::None
    }

    fn hover(&mut self,id:Option<u32>) {
        if id!=self.hovered {self.wheel_delta=0;}
        self.hovered=id;
    }

    fn wheel(&mut self,delta:i32) {
        let Some(id)=self.hovered.filter(|&id|Self::is_slider(id)) else{return};
        if self.drag.is_some() {return;}
        let value={
            let s=self.st.lock().unwrap();
            let monitor=|i:usize|s.monitors.as_ref()?.get(i).map(|m|m.level as f32/100.);
            match id {
                ID_VOL=>s.volume,
                ID_BRIGHT=>s.brightness.or_else(||monitor(0)),
                _=>monitor((id-ID_MON) as usize),
            }
        };
        let Some(v)=value else{return};
        self.wheel_delta=self.wheel_delta.saturating_add(delta);
        let steps=self.wheel_delta/120;
        self.wheel_delta%=120;
        if steps!=0 {
            let next=(v+steps as f32*0.02).clamp(0.,1.);
            if next!=v {
                self.set_slider(id,next);
                self.drag=None;
                self.lift=Some((id,std::time::Instant::now(),0.65,false));
            }
        }
    }

    fn animating(&self)->bool {
        crate::flyout::motion() && self.lift.is_some_and(|(_,start,_,_)|start.elapsed().as_millis()<210)
    }

    fn press(&mut self, id: u32, fx: f32) {
        if Self::is_slider(id) {
            self.lift=Some((id,std::time::Instant::now(),self.elevation(id),true));
        }
        if Self::is_slider(id) {
            let v = self.slider_value(id, fx, SLIDER_W);
            self.set_slider(id, v);
        }
    }
    fn drag(&mut self, id: u32, fx: f32) {
        if Self::is_slider(id) {
            let v = self.slider_value(id, fx, SLIDER_W);
            self.set_slider(id, v);
        }
    }
    fn release(&mut self, id: u32, fx: f32) {
        if Self::is_slider(id) {
            let v=self.slider_value(id,fx,SLIDER_W);
            if self.drag!=Some((id,v)) {self.set_slider(id,v);}
            self.lift=Some((id,std::time::Instant::now(),self.elevation(id),false));
        }
        self.drag = None;
    }

    fn click(&mut self, id: u32, _fx: f32) -> Cmd {
        match id {
            ID_WIFI_DOT => {
                let on = {
                    let mut s = self.st.lock().unwrap();
                    let Some(current) = s.wifi_on.take() else { return Cmd::None };
                    s.wifi_sub = crate::i18n::t("Checking Wi-Fi…").into();
                    !current
                };
                self.work(move |st| {
                    if sysctl::set_wifi(on) {
                        std::thread::sleep(std::time::Duration::from_millis(if on { 1500 } else { 200 }));
                    }
                    let actual = sysctl::wifi_on();
                    let sub = if actual.is_some() && actual != Some(on) {
                        crate::i18n::t("Windows could not change Wi-Fi state").into()
                    } else { wifi_sub(actual) };
                    let mut s = st.lock().unwrap();
                    s.wifi_on = actual;
                    s.wifi_sub = sub;
                });
            }
            ID_WIFI_TEXT => return Cmd::OpenWifi,
            ID_BT_DOT => {
                let on = {
                    let mut s = self.st.lock().unwrap();
                    let Some(b) = s.bt else { return Cmd::None };
                    s.bt = Some(!b);
                    !b
                };
                let page = self.page == Page::Bluetooth;
                self.work(move |st| {
                    if let Some(r) = sysctl::bluetooth() {
                        sysctl::set_radio(&r, on);
                    }
                    if page && on {
                        // paired devices reconnect a moment after the radio comes up
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                        let devs = sysctl::bt_paired();
                        st.lock().unwrap().bt_devs = Some(devs);
                    }
                });
            }
            ID_BT_TEXT => self.open_page(Page::Bluetooth),
            ID_POWER_TEXT => self.open_page(Page::Power),
            ID_DISPLAY_TEXT => self.open_page(Page::Display),
            ID_SOUND_TEXT => self.open_page(Page::Sound),
            ID_OVERVIEW => return Cmd::Overview,
            ID_STAGE => return Cmd::Stage,
            ID_MIXER => return Cmd::Launch("ms-settings:apps-volume".into()),
            ID_NOTIFICATIONS => return Cmd::Launch("ms-settings:notifications".into()),
            ID_BACK => self.page = Page::Main,
            ID_FOOTER => {
                return Cmd::Launch(
                    match self.page {
                        Page::Bluetooth => "ms-settings:bluetooth",
                        Page::Power => "ms-settings:powersleep",
                        Page::Display => "ms-settings:display",
                        _ => "ms-settings:sound",
                    }
                    .into(),
                )
            }
            id if (ID_PM..ID_PM + 3).contains(&id) => {
                sysctl::set_power_mode((id - ID_PM) as usize);
                self.power = sysctl::power_mode();
                self.work(|st| {
                    let saver = sysctl::power_saver();
                    LAST_SAVER.store(saver, std::sync::atomic::Ordering::Relaxed);
                    st.lock().unwrap().saver = Some(saver);
                });
            }
            id if (ID_OUT..ID_OUT + MAX_ROWS as u32).contains(&id) => {
                let i = (id - ID_OUT) as usize;
                let target = {
                    let mut s = self.st.lock().unwrap();
                    let Some(outs) = s.outputs.as_mut() else { return Cmd::None };
                    let Some(t) = outs.get(i).map(|o| o.id.clone()) else { return Cmd::None };
                    // tick it at once; the worker reads back what Windows actually did
                    for (j, o) in outs.iter_mut().enumerate() {
                        o.default = j == i;
                    }
                    t
                };
                self.work(move |st| {
                    sysctl::set_audio_output(&target);
                    let outs = sysctl::audio_outputs();
                    let vol = sysctl::volume();
                    let mut s = st.lock().unwrap();
                    s.outputs = Some(outs);
                    s.volume = vol;
                });
            }
            // connecting goes through Windows for now: the row opens the Bluetooth page of Settings
            id if (ID_BT_DEV..ID_BT_DEV + MAX_ROWS as u32).contains(&id) => return Cmd::Launch("ms-settings:bluetooth".into()),
            ID_DARK => {
                self.dark = !self.dark;
                let d = self.dark;
                std::thread::spawn(move || sysctl::set_dark(d));
            }
            ID_POWER_DOT => {
                self.power = (sysctl::power_mode() + 1) % 3;
                sysctl::set_power_mode(self.power);
                self.power = sysctl::power_mode();
                self.work(|st| {
                    let saver = sysctl::power_saver();
                    LAST_SAVER.store(saver, std::sync::atomic::Ordering::Relaxed);
                    st.lock().unwrap().saver = Some(saver);
                });
            }
            // Windows has no supported call that switches Energy Saver on or off, so the tile opens its page
            ID_SAVER_DOT | ID_SAVER_TEXT => return Cmd::Launch("ms-settings:batterysaver".into()),
            ID_PREV | ID_PLAY | ID_NEXT => self.media_cmd(id),
            _ => {}
        }
        Cmd::None
    }

    fn draw(&mut self, ui: &mut Ui) -> f32 {
        let arc = self.st.clone();
        let st = arc.lock().unwrap();
        match self.page {
            Page::Main => self.draw_main(ui, &st),
            Page::Power => self.draw_power(ui, &st),
            Page::Sound => self.draw_sound(ui, &st),
            Page::Display => self.draw_display(ui, &st),
            Page::Bluetooth => self.draw_bluetooth(ui, &st),
        }
    }
}

impl ControlCenter {
    fn draw_main(&mut self, ui: &mut Ui, st: &State) -> f32 {
        let w = ui.w;
        let zh=crate::i18n::lang()==crate::i18n::Lang::ZhCn;
        let col=w*0.5;
        let state=|on| crate::i18n::t(if on {"On"} else {"Off"});
        let wifi=if st.wifi_sub==crate::i18n::t("Not connected · Ethernet") {
            if zh {"有线网络"} else {"Ethernet"}
        } else {&st.wifi_sub};
        let bt=st.bt.map(state).unwrap_or(if st.bt_looked {crate::i18n::t("Unavailable")} else {"…"});
        toggle(ui,0.,0.,col-4.,'\u{E701}',"Wi-Fi",wifi,st.wifi_on==Some(true),ID_WIFI_DOT,ID_WIFI_TEXT);
        toggle(ui,col+4.,0.,col-4.,'\u{E702}',crate::i18n::t("Bluetooth"),bt,st.bt==Some(true),ID_BT_DOT,ID_BT_TEXT);
        toggle(ui,0.,65.,col-4.,'\u{E708}',crate::i18n::t("Dark Mode"),state(self.dark),self.dark,ID_DARK,ID_DARK);
        let saver=st.saver.unwrap_or(self.saver);
        let mode=crate::i18n::t(if saver {"Saver"} else {sysctl::POWER_MODES[self.power].0});
        toggle(ui,col+4.,65.,col-4.,'\u{E945}',crate::i18n::t("Power Mode"),mode,self.power!=1||saver,ID_POWER_DOT,ID_POWER_TEXT);
        let mut y=130.;
        // display and sound
        let title_h = ui.line_h(12.5, 600);
        // a desktop has no panel brightness: the tile then drives the external monitors (DDC/CI)
        let ext = st.monitors.as_ref().and_then(|m| m.first()).map(|m| m.level as f32 / 100.0);
        for (id, text_id, title, v) in [(ID_BRIGHT, ID_DISPLAY_TEXT, "Display", st.brightness.or(ext)), (ID_VOL, ID_SOUND_TEXT, "Sound", st.volume)] {
            if id == ID_BRIGHT && v.is_none() && !st.polling[0] && st.monitors.is_some() {
                continue; // nothing adjustable (a monitor without DDC/CI)
            }
            let h = 10.0 + title_h + 8.0 + 26.0 + 10.0;
            tile(ui,0.,y,w,h);
            // One material for the title and slider. Keep their actions separate.
            ui.hit(text_id, 4.0, y + 4.0, w - 8.0, title_h + 12.0);
            ui.heading(14.,y+10.+title_h/2.,crate::i18n::t(title),14.,None);
            chevron(ui,w-16.,y+10.+title_h/2.);
            let sy = y + 10.0 + title_h + 8.0;
            let ready=v.is_some();
            let v = self.drag.filter(|d| d.0 == id).map(|d| d.1).or(v).unwrap_or(0.0);
            let g = if id == ID_BRIGHT {
                '\u{E706}'
            } else if v <= 0.001 {
                '\u{E74F}'
            } else if v < 0.34 {
                '\u{E993}'
            } else if v < 0.67 {
                '\u{E994}'
            } else {
                '\u{E995}'
            };
            let percent=if ready {format!("{:.0}%",v*100.)} else {"–".to_string()};
            let tw=ui.smooth_label_width(&percent,12.);
            ui.smooth_label_mid(w-31.-tw,y+10.+title_h/2.,&percent,12.,white(188),None);
            slider(ui, id, 10.0, sy, SLIDER_W, v, g, self.elevation(id));
            y += h+8.;
        }


        // now playing
        if let Some(m) = &st.media {
            let h = 60.0;
            tile(ui, 0.0, y, w, h);
            let (ax, ay) = (10.0, y + 10.0);
            ui.fill(ax, ay, 40.0, 40.0, 7.0, OFF);
            if let Some(a) = &m.art {
                // square-crop the art into the rounded box
                let side = a.width().min(a.height()) as f32;
                let (sw, sh) = (40.0 * a.width() as f32 / side, 40.0 * a.height() as f32 / side);
                ui.image_rounded(a, ax - (sw - 40.0) / 2.0, ay - (sh - 40.0) / 2.0, sw, sh, (ax, ay, 40.0, 40.0), 7.0);
            } else {
                ui.fill(ax,ay,40.,40.,8.,(54,115,229,215));
                ui.glyph(ax+20.,ay+20.,'\u{E8D6}',20.,white(245));
            }
            let ctrl_w = 3.0 * 28.0;
            let tx = ax + 40.0 + 10.0;
            let tw = w - tx - ctrl_w - 10.0 - 6.0;
            ui.heading(tx,y+21.,&m.title,13.5,Some(tw));
            ui.smooth_label_mid(tx,y+40.,&m.artist,12.,white(194),Some(tw));
            let mut bx = w - 10.0 - ctrl_w;
            for (index,id) in [ID_PREV,ID_PLAY,ID_NEXT].into_iter().enumerate() {
                if !m.can(index as u8) { bx+=28.;continue; }
                let by = y + (h - 28.0) / 2.0;
                ui.hit(id,bx,by,28.,28.);
                let (x,y)=(bx+14.,by+14.);
                if id==ID_PLAY && m.playing {
                    for dx in [-6.,1.5] {ui.fill(x+dx,y-7.,4.5,14.,1.3,white(255));}
                }else{
                    let dir=if id==ID_PREV {-1.}else{1.};
                    let size=if id==ID_PLAY {7.5}else{5.4};
                    let mut p=tiny_skia::PathBuilder::new();
                    p.move_to(x-dir*size*0.72,y-size);
                    p.line_to(x+dir*size*0.93,y);
                    p.line_to(x-dir*size*0.72,y+size);
                    p.close();
                    ui.mark(p,white(249),0.);
                    if id!=ID_PLAY {ui.line(x+dir*5.6,y-4.8,x+dir*5.6,y+4.8,2.,white(246));}
                }
                bx += 28.0;
            }
            y += h + 8.0;
        }
        y+=1.;
        let actions = [
            (ID_NOTIFICATIONS, '\u{EA8F}', if zh { "通知设置" } else { "Notifications" }),
            (ID_MIXER, '\u{E9E9}', if zh { "混音器" } else { "Mixer" }),
            (ID_SAVER_DOT, '\u{EC0A}', if zh { "节能模式" } else { "Saver" }),
        ];
        let count = if st.saver_tile.is_some() { 3 } else { 2 };
        let step = w / count as f32;
        for (i, &(id, g, label)) in actions[..count].iter().enumerate() {
            let x = (i as f32 + 0.5) * step;
            let cy = y + 27.;
            let hot = ui.hit(id, x - step / 2., y, step, 70.);
            let on = id == ID_SAVER_DOT && st.saver_tile == Some(true);
            if on {
                ui.circle(x, cy, 22., (50, 191, 107, 255));
            } else {
                ui.inset(x - 22., cy - 22., 44., 44., false, hot);
            }
            symbol(ui, id, x, cy, g);
            let tw = ui.smooth_label_width(label, 11.5).min(step - 2.);
            ui.smooth_label_mid(x - tw / 2., cy + 36., label, 11.5, white(226), Some(step - 2.));
        }
        y + 73.
    }

    fn draw_power(&mut self, ui: &mut Ui, st: &State) -> f32 {
        let w = ui.w;
        let mut y = header(ui, crate::i18n::t("Power Mode"));
        for (i, (name, _)) in sysctl::POWER_MODES.iter().enumerate() {
            let g = ['\u{EC0A}', '\u{E83F}', '\u{E945}'][i];
            y += choice_row(ui, ID_PM + i as u32, y, w, g, crate::i18n::t(name), None, self.power == i);
        }
        if st.saver.unwrap_or(self.saver) {
            y += 6.0;
            y += ui.text_wrap(10.0, y, crate::i18n::t("Energy Saver is on, so Windows runs at Efficiency until it turns off."), 11.5, 400, white(0x99), w - 20.0);
        }
        footer(ui, y, w, crate::i18n::t("Power Settings…"))
    }

    fn draw_sound(&mut self, ui: &mut Ui, st: &State) -> f32 {
        let w = ui.w;
        let mut y = header(ui, crate::i18n::t("Sound"));
        let v = self.drag.filter(|d| d.0 == ID_VOL).map(|d| d.1).or(st.volume).unwrap_or(0.0);
        slider(ui, ID_VOL, 10.0, y, SLIDER_W, v, vol_glyph(v), self.elevation(ID_VOL));
        y += 26.0 + 12.0;
        y = section(ui, y, crate::i18n::t("Output"));
        match &st.outputs {
            None => y += note(ui, y, w, crate::i18n::t("Loading…")),
            Some(o) if o.is_empty() => y += note(ui, y, w, crate::i18n::t("No output devices")),
            Some(outs) => {
                for (i, o) in outs.iter().take(MAX_ROWS).enumerate() {
                    let n = o.name.to_lowercase();
                    let g = if ["headphone", "headset", "earbud", "buds", "airpods"].iter().any(|k| n.contains(k)) { '\u{E7F6}' } else { '\u{E767}' };
                    y += choice_row(ui, ID_OUT + i as u32, y, w, g, &o.name, None, o.default);
                }
            }
        }
        footer(ui, y, w, crate::i18n::t("Sound Settings…"))
    }

    fn draw_display(&mut self, ui: &mut Ui, st: &State) -> f32 {
        let w = ui.w;
        let mut y = header(ui, crate::i18n::t("Display"));
        let lh = ui.line_h(11.5, 600);
        let mut any = false;
        if let Some(b) = st.brightness {
            any = true;
            ui.text(10.0, y, crate::i18n::t("Built-in Display"), 11.5, 600, white(0x99), w - 20.0);
            y += lh + 4.0;
            let v = self.drag.filter(|d| d.0 == ID_BRIGHT).map(|d| d.1).unwrap_or(b);
            slider(ui, ID_BRIGHT, 10.0, y, SLIDER_W, v, '\u{E706}', self.elevation(ID_BRIGHT));
            y += 26.0 + 10.0;
        }
        for (i, m) in st.monitors.iter().flatten().take(MAX_ROWS).enumerate() {
            any = true;
            let id = ID_MON + i as u32;
            ui.text(10.0, y, &m.name, 11.5, 600, white(0x99), w - 20.0);
            y += lh + 4.0;
            let v = self.drag.filter(|d| d.0 == id).map(|d| d.1).unwrap_or(m.level as f32 / 100.0);
            slider(ui, id, 10.0, y, SLIDER_W, v, '\u{E706}', self.elevation(id));
            y += 26.0 + 10.0;
        }
        if !any {
            let msg = if st.monitors.is_none() { "Looking for displays…" } else { "This display's brightness can't be changed from Windows (DDC/CI is off or unsupported)." };
            y += note(ui, y, w, crate::i18n::t(msg));
        }
        y += 2.0;
        let rh = 32.0;
        ui.row(ID_DARK, 0.0, y, w, rh);
        ui.glyph(22.0, y + rh / 2.0, '\u{E708}', 13.0, white(0xF2));
        ui.text_mid(42.0, y + rh / 2.0, crate::i18n::t("Dark Mode"), 12.5, 500, white(0xF2), w - 42.0 - 52.0);
        ui.switch(ID_DARK, w - 10.0 - 36.0, y + (rh - 20.0) / 2.0, self.dark);
        y += rh;
        footer(ui, y, w, crate::i18n::t("Display Settings…"))
    }

    fn draw_bluetooth(&mut self, ui: &mut Ui, st: &State) -> f32 {
        let w = ui.w;
        let mut y = header(ui, crate::i18n::t("Bluetooth"));
        if let Some(on) = st.bt {
            ui.switch(ID_BT_DOT, w - 10.0 - 36.0, 4.0, on);
        }
        match st.bt {
            None if st.bt_looked => y += note(ui, y, w, crate::i18n::t("No Bluetooth adapter found.")),
            None => y += note(ui, y, w, crate::i18n::t("Loading…")),
            Some(false) => y += note(ui, y, w, crate::i18n::t("Bluetooth is off.")),
            Some(true) => {
                y = section(ui, y, crate::i18n::t("My Devices"));
                match &st.bt_devs {
                    None => y += note(ui, y, w, crate::i18n::t("Looking for devices…")),
                    Some(d) if d.is_empty() => y += note(ui, y, w, crate::i18n::t("No paired devices")),
                    Some(devs) => {
                        for (i, d) in devs.iter().take(MAX_ROWS).enumerate() {
                            let sub = crate::i18n::t(if d.connected { "Connected" } else { "Not Connected" }).to_string();
                            let n = d.name.to_lowercase();
                            let g = if ["headphone", "headset", "earbud", "buds", "airpods"].iter().any(|k| n.contains(k)) {
                                '\u{E7F6}'
                            } else if n.contains("mouse") || n.contains("mx ") {
                                '\u{E962}'
                            } else if n.contains("keyboard") || n.contains("keys") {
                                '\u{E765}'
                            } else if n.contains("controller") || n.contains("gamepad") {
                                '\u{E7FC}'
                            } else {
                                '\u{E702}'
                            };
                            y += choice_row(ui, ID_BT_DEV + i as u32, y, w, g, &d.name, Some(&sub), d.connected);
                        }
                    }
                }
            }
        }
        footer(ui, y, w, crate::i18n::t("Bluetooth Settings…"))
    }
}

fn vol_glyph(v: f32) -> char {
    if v <= 0.001 {
        '\u{E74F}'
    } else if v < 0.34 {
        '\u{E993}'
    } else if v < 0.67 {
        '\u{E994}'
    } else {
        '\u{E995}'
    }
}

/// Back chevron and the page title; returns where the page's content starts.
fn header(ui: &mut Ui, title: &str) -> f32 {
    if ui.hit(ID_BACK, 0.0, 0.0, 28.0, 28.0) {
        ui.circle(14.0, 14.0, 14.0, white(0x1C));
    }
    ui.glyph(14.0, 14.0, '\u{E76B}', 11.0, white(0xF2));
    ui.text_mid(32.0, 14.0, title, 13.5, 600, white(0xF2), 0.0);
    36.0
}

fn section(ui: &mut Ui, y: f32, label: &str) -> f32 {
    ui.text(10.0, y, label, 11.5, 600, white(0x80), 0.0);
    y + ui.line_h(11.5, 600) + 4.0
}

fn note(ui: &mut Ui, y: f32, w: f32, msg: &str) -> f32 {
    ui.text_wrap(10.0, y, msg, 11.5, 400, white(0x99), w - 20.0) + 6.0
}

/// A row with a round icon (blue when chosen or connected), a name, an optional status line and a check.
#[allow(clippy::too_many_arguments)]
fn choice_row(ui: &mut Ui, id: u32, y: f32, w: f32, g: char, title: &str, sub: Option<&str>, on: bool) -> f32 {
    let h = if sub.is_some() { 42.0 } else { 36.0 };
    ui.row(id, 0.0, y, w, h);
    let cy = y + h / 2.0;
    ui.circle(24.0, cy, 13.0, if on { ACCENT4 } else { OFF });
    ui.glyph(24.0, cy, g, 12.0, white(0xFF));
    let tx = 46.0;
    let tw = w - tx - 30.0;
    match sub {
        Some(s) => {
            let (h1, h2) = (ui.line_h(13.0, 500), ui.line_h(11.5, 400));
            let ty = cy - (h1 + h2) / 2.0;
            ui.text(tx, ty, title, 13.0, 500, white(0xF2), tw);
            ui.text(tx, ty + h1, s, 11.5, 400, white(0xBB), tw);
        }
        None => {
            ui.text_mid(tx, cy, title, 12.5, 500, white(0xF2), tw);
        }
    }
    if on && sub.is_none() {
        ui.glyph(w - 16.0, cy, '\u{E73E}', 11.0, white(0xF2));
    }
    h
}

/// Divider and the "X Settings…" link at the bottom of a page; returns the content height.
fn footer(ui: &mut Ui, y: f32, w: f32, label: &str) -> f32 {
    ui.fill(6.0, y + 5.0, w - 12.0, 1.0, 0.0, white(0x1A));
    let ry = y + 10.0;
    ui.row(ID_FOOTER, 0.0, ry, w, 28.0);
    ui.text_mid(10.0, ry + 14.0, label, 12.5, 400, white(0xE6), w - 20.0);
    ry + 28.0
}

fn tile(ui: &mut Ui, x: f32, y: f32, w: f32, h: f32) {
    let r = (h*0.5).min(19.);
    ui.fill(x,y,w,h,r,(7,16,37,48));
    ui.inset(x,y,w,h,false,false);
}

fn chevron(ui:&mut Ui,x:f32,y:f32) {
    let mut p=tiny_skia::PathBuilder::new();
    p.move_to(x-1.6,y-3.5);p.line_to(x+1.6,y);p.line_to(x-1.6,y+3.5);
    ui.mark(p,white(169),1.45);
}

fn symbol(ui:&mut Ui,id:u32,x:f32,y:f32,fallback:char){
    let ink=white(252);
    let mut p=tiny_skia::PathBuilder::new();
    match id {
        ID_WIFI_DOT=>ui.wifi(x-10.,y-7.,20.,15.,3,false),
        ID_BT_DOT=>{
            p.move_to(x-5.,y-5.);p.line_to(x+5.,y+4.);p.line_to(x,y+9.);
            p.line_to(x,y-9.);p.line_to(x+5.,y-4.);p.line_to(x-5.,y+5.);
            ui.mark(p,ink,1.85);
        }
        ID_DARK=>{
            p.move_to(x+8.,y+2.);
            p.cubic_to(x+5.,y+12.,x-9.,y+9.,x-8.,y-1.);
            p.quad_to(x-7.,y-8.,x-1.,y-8.);
            p.cubic_to(x-4.,y-1.,x+2.,y+4.,x+8.,y+2.);
            p.close();ui.mark(p,ink,0.);
        }
        ID_POWER_DOT=>{
            p.move_to(x+3.,y-10.);p.line_to(x-7.,y+1.);p.line_to(x-1.,y+1.);
            p.line_to(x-3.,y+10.);p.line_to(x+7.,y-2.);p.line_to(x+1.,y-2.);
            p.close();ui.mark(p,ink,0.);
        }
        ID_STAGE=>{
            for dy in [-8.,-2.,4.] {ui.fill(x-10.,y+dy,4.,4.,1.,ink);}
            ui.fill(x-4.,y-8.,14.,16.,2.5,ink);
        }
        ID_OVERVIEW=>{
            for (a,b,w,h) in [(-10.,-8.,11.,9.),(3.,-8.,7.,9.),(-10.,3.,7.,5.),(-1.,3.,11.,5.)] {
                ui.fill(x+a,y+b,w,h,1.6,ink);
            }
        }
        ID_NOTIFICATIONS=>{
            p.move_to(x-8.,y+5.);p.cubic_to(x-4.,y+1.,x-8.,y-8.,x,y-8.);
            p.cubic_to(x+8.,y-8.,x+4.,y+1.,x+8.,y+5.);p.close();
            ui.mark(p,ink,0.);ui.line(x-1.,y+7.5,x+1.,y+7.5,2.4,ink);
        }
        ID_MIXER=>for (a,b) in [(-7.,2.),(0.,-4.),(7.,3.)] {
            ui.line(x+a,y-8.,x+a,y+8.,1.6,ink);ui.circle(x+a,y+b,2.7,ink);
        },
        ID_SAVER_DOT=>{
            p.move_to(x-6.,y+5.);p.quad_to(x-9.,y-5.,x+9.,y-9.);
            p.quad_to(x+9.,y+10.,x-4.,y+6.);p.line_to(x+4.,y-4.);
            p.close();ui.mark(p,ink,0.);ui.line(x-9.,y+9.,x-4.,y+3.,1.8,ink);
        }
        _=>ui.glyph(x,y,fallback,18.,ink),
    }
}

/// Round icon button (toggles) and title/subtitle beside it (opens more).
#[allow(clippy::too_many_arguments)]
fn toggle(ui: &mut Ui, x: f32, y: f32, w: f32, g: char, title: &str, sub: &str, on: bool, dot_id: u32, text_id: u32) {
    let cy=y+28.5;
    ui.hit(text_id,x,y,w,57.);
    ui.hit(dot_id,x+4.,y+6.,44.,45.);
    ui.inset(x,y,w,57.,false,false);
    let cx=x+26.;
    let active=match dot_id {ID_DARK=>(125,91,235,255),ID_POWER_DOT=>(48,177,105,255),_=>ACCENT4};
    ui.circle(cx,cy,18.,if on {active}else{(14,26,47,90)});
    // The icon is part of the card. Only the outer glass carries a rim.
    symbol(ui,dot_id,cx,cy,g);
    if text_id!=dot_id {chevron(ui,x+w-12.,cy);}
    ui.heading(x+51.,cy-9.,title,13.5,Some(w-70.));
    ui.smooth_label_mid(x+51.,cy+10.,sub,12.,white(204),Some(w-70.));
}

/// Keep the whole 26 DIP row interactive, including the glyph and the track ends.
fn slider(ui: &mut Ui, id: u32, x: f32, y: f32, w: f32, v: f32, g: char, lift:f32) {
    ui.hit(id,x,y-3.,w,32.);
    let v=v.clamp(0.,1.);
    let sun=g=='\u{E706}';
    let cy=y+13.;
    let left=x+TRACK_INSET;
    let span=w-TRACK_INSET;
    let cx=left+THUMB+(span-2.*THUMB)*v;
    let r=THUMB+2.8*lift;
    let track=(left+THUMB-r,cy-r,span+2.*(r-THUMB),2.*r);
    let (tx,ty,tw,th)=track;
    let width=cx+r-tx;
    let (a,b,c)=if sun {(255,193,69)} else {(90,186,255)};
    let energy=lift.max(0.);
    ui.fill(tx,ty,tw,th,r,(3,8,20,119));
    ui.outline(tx,ty,tw,th,r,0.9,white(52));
    ui.fill(tx,ty,width,th,r,(247,249,255,243));
    ui.light((tx,ty,width,th),r,(cx,cy),94.,(a,b,c,(19.+energy*100.) as u8),0);
    if energy>0. {
        ui.light(track,r,(cx,cy),58.,(a,b,c,(energy*76.) as u8),205);
        // A convex highlight stays centred at the actual input point even at 0 and 100%.
        let lens=r-1.6;
        ui.circle(cx,cy,lens,white((90.*energy) as u8));
        ui.outline(cx-lens,cy-lens,2.*lens,2.*lens,lens,1.2,white((235.*energy) as u8));
        ui.light((cx-lens,cy-lens,2.*lens,2.*lens),lens,(cx-3.,cy-lens),lens*1.5,
            white((187.*energy) as u8),0);
    }
    let x=left+THUMB;
    let ink=(38,49,67,255);
    if sun {
        let core=2.45+1.5*v+0.45*lift;
        ui.circle(x,cy,core,ink);
        for i in 0..8 {
            let (dy,dx)=(i as f32*std::f32::consts::FRAC_PI_4+v*0.68).sin_cos();
            let start=core+1.7;
            let end=start+1.05+1.65*v+lift;
            ui.line(x+start*dx,cy+start*dy,x+end*dx,cy+end*dy,1.35,ink);
        }
    } else {
        let k=1.+0.12*lift;
        let mut p=tiny_skia::PathBuilder::new();
        p.move_to(x-7.*k,cy-2.5*k);p.line_to(x-4.*k,cy-2.5*k);p.line_to(x,cy-6.*k);
        p.line_to(x,cy+6.*k);p.line_to(x-4.*k,cy+2.5*k);p.line_to(x-7.*k,cy+2.5*k);p.close();
        ui.mark(p,ink,0.);
        if v<=0.001 {
            ui.line(x+3.,cy-2.,x+7.,cy+2.,1.4,ink);ui.line(x+3.,cy+2.,x+7.,cy-2.,1.4,ink);
        }else{
            for i in 0..3 {
                let strength=(3.*v-i as f32).clamp(0.,1.);
                if i>0 && strength==0. {break}
                let r=(1.7+i as f32*2.1+0.65*strength)*k;
                let mut p=tiny_skia::PathBuilder::new();
                p.move_to(x+1.+r*0.79,cy-r);
                p.quad_to(x+1.+r*1.48,cy,x+1.+r*0.79,cy+r);
                ui.mark(p,(38,49,67,if i==0 {255}else{(strength*255.) as u8}),1.36);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_and_escape_do_not_leak_between_controls() {
        let mut cc=ControlCenter::new();
        cc.page=Page::Display;
        cc.st.lock().unwrap().volume=Some(0.5);
        cc.hover(Some(ID_VOL));
        cc.wheel(60);
        assert_eq!(cc.wheel_delta,60);
        cc.hover(Some(ID_BRIGHT));
        assert_eq!(cc.wheel_delta,0);
        cc.set_slider(ID_BRIGHT,0.2);
        assert!(cc.drag.is_none());
        assert!(matches!(cc.escape(),Cmd::None));
        assert!(cc.hovered.is_none());
        assert!(matches!(cc.escape(),Cmd::Close));
    }

    #[test]
    fn slider_thumb_and_pointer_agree() {
        let cc = ControlCenter::new();
        for v in [0.,0.02,0.25,0.5,0.9,1.] {
            let fx=(TRACK_INSET+THUMB+(SLIDER_W-TRACK_INSET-2.*THUMB)*v)/SLIDER_W;
            assert!((cc.slider_value(ID_VOL,fx,SLIDER_W)-v).abs()<0.0001);
        }
    }
}
