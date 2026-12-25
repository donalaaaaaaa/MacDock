//! Control Center (port of ControlCenter.cs): connectivity, appearance, power mode, display, sound and now playing.

use std::sync::{Arc, Mutex};

use crate::music::Media;

use crate::flyout::{white, Cmd, Content, Ui, ACCENT4};
use crate::menubar::net;
use crate::sysctl::{self, spawn};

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
const ID_LOCK: u32 = 23;
const ID_BACK: u32 = 20;
const ID_FOOTER: u32 = 21;
/// detail pages: power modes, output devices, monitor sliders, paired Bluetooth devices
const ID_PM: u32 = 30;
const ID_OUT: u32 = 40;
const ID_MON: u32 = 60;
const ID_BT_DEV: u32 = 100;
const ID_WIFI_NET: u32 = 120;
const MAX_ROWS: usize = 16;

/// The panel shows one page at a time; a tile's text opens its page, the chevron comes back (macOS).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Main,
    Wifi,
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
    media_polling: bool,
    wifi_on: Option<bool>,
    wifi_looked: bool,
    wifi_toggling: bool,
    wifi_polling: bool,
    wifi_sub: String,
    wifi_nets: Option<Vec<sysctl::WifiNetwork>>,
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

fn wifi_sub_from_nets(on: Option<bool>, nets: &[sysctl::WifiNetwork]) -> String {
    if on.is_none() {
        return crate::i18n::t("Unavailable").into();
    }
    if on == Some(false) {
        return crate::i18n::t("Off").into();
    }
    if let Some(conn) = nets.iter().find(|n| n.connected) {
        return conn.ssid.clone();
    }
    wifi_sub(on)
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
        if cfg!(test) && self.hwnd == 0 {
            let _ = f;
            return;
        }
        let st = self.st.clone();
        spawn(self.hwnd, move || f(&st));
    }

    #[allow(dead_code)]
    pub(crate) fn seed_wifi_preview(&mut self) {
        self.page = Page::Wifi;
        let mut s = self.st.lock().unwrap();
        s.wifi_on = Some(true);
        s.wifi_looked = true;
        s.wifi_sub = "DLUT-LingShui".into();
        s.wifi_nets = Some(vec![
            sysctl::WifiNetwork {
                ssid: "DLUT-LingShui".into(),
                profile_name: Some("DLUT-LingShui".into()),
                signal: 92,
                bars: sysctl::wifi_bars(92),
                secured: true,
                connected: true,
                saved: true,
                in_range: true,
            },
            sysctl::WifiNetwork {
                ssid: "Home-5G".into(),
                profile_name: Some("Home-5G".into()),
                signal: 78,
                bars: sysctl::wifi_bars(78),
                secured: true,
                connected: false,
                saved: true,
                in_range: true,
            },
            sysctl::WifiNetwork {
                ssid: "Studio-WiFi".into(),
                profile_name: None,
                signal: 62,
                bars: sysctl::wifi_bars(62),
                secured: true,
                connected: false,
                saved: false,
                in_range: true,
            },
            sysctl::WifiNetwork {
                ssid: "CafeGuest".into(),
                profile_name: None,
                signal: 46,
                bars: sysctl::wifi_bars(46),
                secured: false,
                connected: false,
                saved: false,
                in_range: true,
            },
        ]);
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
        self.sample_media();
    }

    /// Poll SMTC media session strictly on a background MTA worker so the STA UI thread never blocks or mixes COM apartments.
    fn sample_media(&self) {
        {
            let mut s = self.st.lock().unwrap();
            if s.media_polling {
                return;
            }
            s.media_polling = true;
        }
        self.work(|st| {
            let current = crate::music::control_song();
            let mut s = st.lock().unwrap();
            s.media = current;
            s.media_polling = false;
        });
    }

    fn is_slider(id: u32) -> bool {
        id == ID_BRIGHT || id == ID_VOL || (ID_MON..ID_MON + MAX_ROWS as u32).contains(&id)
    }

    fn open_page(&mut self, p: Page) {
        self.page = p;
        match p {
            Page::Wifi => {
                let mut s = self.st.lock().unwrap();
                if !s.wifi_polling && !s.wifi_toggling {
                    s.wifi_polling = true;
                    drop(s);
                    self.work(|st| {
                        let (on, nets) = sysctl::wifi_networks(true);
                        let sub = wifi_sub_from_nets(on, &nets);
                        *LAST_WIFI.lock().unwrap() = sub.clone();
                        let mut s = st.lock().unwrap();
                        if !s.wifi_toggling {
                            s.wifi_on = on;
                            s.wifi_looked = true;
                            s.wifi_sub = sub;
                            s.wifi_nets = (on == Some(true)).then_some(nets);
                        }
                        s.wifi_polling = false;
                    });
                }
            }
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
        crate::music::music_cmd_or_key(match id { ID_PREV => 0, ID_NEXT => 2, _ => 1 }, state.media.as_ref());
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
    fn clear_glass(&self) -> bool {
        true
    }
    fn floating_cards(&self) -> bool {
        self.page == Page::Main
    }
    fn blur_dip(&self) -> f32 {
        15.0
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
                s.wifi_looked = true;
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
            Page::Wifi => {
                let skip = {
                    let mut s = self.st.lock().unwrap();
                    if s.wifi_polling || s.wifi_toggling {
                        true
                    } else {
                        s.wifi_polling = true;
                        false
                    }
                };
                if !skip {
                    self.work(|st| {
                        let (on, nets) = sysctl::wifi_networks(false);
                        let sub = wifi_sub_from_nets(on, &nets);
                        *LAST_WIFI.lock().unwrap() = sub.clone();
                        let mut s = st.lock().unwrap();
                        if !s.wifi_toggling {
                            s.wifi_on = on;
                            s.wifi_looked = true;
                            s.wifi_sub = sub;
                            s.wifi_nets = (on == Some(true)).then_some(nets);
                        }
                        s.wifi_polling = false;
                    });
                }
            }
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
    fn drag(&mut self, id: u32, fx: f32) -> Cmd {
        if Self::is_slider(id) {
            let v = self.slider_value(id, fx, SLIDER_W);
            self.set_slider(id, v);
        }
        Cmd::None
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
                    if s.wifi_toggling {
                        return Cmd::None;
                    }
                    let Some(current) = s.wifi_on else { return Cmd::None };
                    let next = !current;
                    s.wifi_toggling = true;
                    s.wifi_on = Some(next);
                    if !next {
                        s.wifi_nets = None;
                    }
                    let sub = crate::i18n::t(if next { "Checking Wi-Fi…" } else { "Off" }).to_string();
                    s.wifi_sub = sub.clone();
                    *LAST_WIFI.lock().unwrap() = sub;
                    next
                };
                let on_wifi_page = self.page == Page::Wifi;
                self.work(move |st| {
                    if sysctl::set_wifi(on) {
                        std::thread::sleep(std::time::Duration::from_millis(if on { 1500 } else { 200 }));
                    }
                    let (actual, nets) = if on_wifi_page || on {
                        sysctl::wifi_networks(on)
                    } else {
                        (sysctl::wifi_on(), Vec::new())
                    };
                    let sub = if actual.is_some() && actual != Some(on) {
                        crate::i18n::t("Windows could not change Wi-Fi state").into()
                    } else {
                        wifi_sub_from_nets(actual, &nets)
                    };
                    *LAST_WIFI.lock().unwrap() = sub.clone();
                    let mut s = st.lock().unwrap();
                    s.wifi_on = actual;
                    s.wifi_looked = true;
                    s.wifi_sub = sub;
                    s.wifi_nets = if actual == Some(true) && (on_wifi_page || !nets.is_empty()) {
                        Some(nets)
                    } else {
                        None
                    };
                    s.wifi_toggling = false;
                });
            }
            ID_WIFI_TEXT => self.open_page(Page::Wifi),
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
            ID_LOCK => {
                crate::dock_wings::confirm_lock();
                return Cmd::Close;
            }
            ID_BACK => self.page = Page::Main,
            ID_FOOTER => {
                return Cmd::Launch(
                    match self.page {
                        Page::Wifi => "ms-settings:network-wifi",
                        Page::Bluetooth => "ms-settings:bluetooth",
                        Page::Power => "ms-settings:powersleep",
                        Page::Display => "ms-settings:display",
                        _ => "ms-settings:sound",
                    }
                    .into(),
                )
            }
            id if (ID_WIFI_NET..ID_WIFI_NET + MAX_ROWS as u32).contains(&id) => {
                let i = (id - ID_WIFI_NET) as usize;
                let action = {
                    let mut s = self.st.lock().unwrap();
                    let Some(nets) = s.wifi_nets.as_mut() else { return Cmd::None };
                    let target = {
                        let (known, other) = partition_wifi_rows(nets);
                        known.into_iter().chain(other).nth(i).cloned()
                    };
                    let Some(net) = target else { return Cmd::None };
                    if net.connected {
                        if let Some(item) = nets.iter_mut().find(|n| n.ssid == net.ssid) {
                            item.connected = false;
                        }
                        let sub = crate::i18n::t("Not connected").to_string();
                        s.wifi_sub = sub.clone();
                        *LAST_WIFI.lock().unwrap() = sub;
                        Some((true, net))
                    } else if net.saved || !net.secured {
                        Some((false, net))
                    } else {
                        None
                    }
                };
                let Some((disconnect, net)) = action else {
                    return Cmd::Launch("ms-availablenetworks:".into());
                };
                self.work(move |st| {
                    if disconnect {
                        let _ = sysctl::wifi_disconnect();
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    } else {
                        let res = sysctl::wifi_connect(&net.ssid, net.profile_name.as_deref(), net.secured);
                        if res == sysctl::WifiConnectResult::Connected {
                            std::thread::sleep(std::time::Duration::from_millis(900));
                        }
                    }
                    let (on, nets) = sysctl::wifi_networks(false);
                    let sub = wifi_sub_from_nets(on, &nets);
                    let mut s = st.lock().unwrap();
                    if !s.wifi_toggling {
                        *LAST_WIFI.lock().unwrap() = sub.clone();
                        s.wifi_on = on;
                        s.wifi_looked = true;
                        s.wifi_sub = sub;
                        s.wifi_nets = (on == Some(true)).then_some(nets);
                    }
                });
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
            Page::Wifi => self.draw_wifi(ui, &st),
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
        let wifi = if st.wifi_sub.is_empty() {
            if st.wifi_looked { crate::i18n::t("Unavailable") } else { "…" }
        } else if st.wifi_sub == crate::i18n::t("Not connected · Ethernet") {
            if zh { "有线网络" } else { "Ethernet" }
        } else {
            &st.wifi_sub
        };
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
            let pct_col = ui.muted(205);
            ui.smooth_label_mid(w-31.-tw,y+10.+title_h/2.,&percent,12.,pct_col,None);
            slider(ui, id, 10.0, sy, SLIDER_W, v, g, self.elevation(id));
            y += h+8.;
        }


        // now playing
        if let Some(m) = &st.media {
            let h = 62.0;
            tile(ui, 0.0, y, w, h);
            let (ax, ay) = (10.0, y + 11.0);
            ui.fill(ax, ay, 40.0, 40.0, 8.0, ui.subtle_fill(34));
            if let Some(a) = &m.art {
                // square-crop the art into the rounded box
                let side = a.width().min(a.height()) as f32;
                let (sw, sh) = (40.0 * a.width() as f32 / side, 40.0 * a.height() as f32 / side);
                ui.image_rounded(a, ax - (sw - 40.0) / 2.0, ay - (sh - 40.0) / 2.0, sw, sh, (ax, ay, 40.0, 40.0), 8.0);
            } else {
                ui.fill(ax,ay,40.,40.,8.,(54,115,229,225));
                ui.glyph(ax+20.,ay+20.,'\u{E8D6}',20.,white(245));
            }
            let ctrl_w = 3.0 * 28.0;
            let tx = ax + 40.0 + 10.0;
            let tw = w - tx - ctrl_w - 10.0 - 6.0;
            ui.heading(tx,y+22.,&m.title,13.5,Some(tw));
            let art_col = ui.muted(205);
            ui.smooth_label_mid(tx,y+41.,&m.artist,12.,art_col,Some(tw));
            let ctrl_ink = ui.ink(248);
            let mut bx = w - 10.0 - ctrl_w;
            for (index,id) in [ID_PREV,ID_PLAY,ID_NEXT].into_iter().enumerate() {
                if !m.can(index as u8) { bx+=28.;continue; }
                let by = y + (h - 28.0) / 2.0;
                if ui.hit(id,bx,by,28.,28.) {
                    ui.circle(bx + 14.0, by + 14.0, 13.0, ui.subtle_fill(if ui.light_glass { 22 } else { 32 }));
                }
                let (x,y)=(bx+14.,by+14.);
                if id==ID_PLAY && m.playing {
                    for dx in [-6.,1.5] {ui.fill(x+dx,y-7.,4.5,14.,1.3,ctrl_ink);}
                }else{
                    let dir=if id==ID_PREV {-1.}else{1.};
                    let size=if id==ID_PLAY {7.5}else{5.4};
                    let mut p=tiny_skia::PathBuilder::new();
                    p.move_to(x-dir*size*0.72,y-size);
                    p.line_to(x+dir*size*0.93,y);
                    p.line_to(x-dir*size*0.72,y+size);
                    p.close();
                    ui.mark(p,ctrl_ink,0.);
                    if id!=ID_PLAY {ui.line(x+dir*5.6,y-4.8,x+dir*5.6,y+4.8,2.,ctrl_ink);}
                }
                bx += 28.0;
            }
            y += h + 8.0;
        }
        // Bottom quick actions inside a sleek floating Clear Liquid Glass capsule so labels stay crisp on any backdrop
        let bar_h = 74.0;
        tile(ui, 0.0, y, w, bar_h);
        let mut actions: Vec<(u32, char, &str)> = vec![
            (ID_NOTIFICATIONS, '\u{EA8F}', if zh { "通知设置" } else { "Notifications" }),
            (ID_MIXER, '\u{E9E9}', if zh { "混音器" } else { "Mixer" }),
        ];
        if st.saver_tile.is_some() {
            actions.push((ID_SAVER_DOT, '\u{EC0A}', if zh { "节能模式" } else { "Saver" }));
        }
        actions.push((ID_LOCK, '\u{E72E}', if zh { "锁屏" } else { "Lock" }));
        let count = actions.len();
        let step = w / count as f32;
        for (i, &(id, g, label)) in actions.iter().enumerate() {
            let x = (i as f32 + 0.5) * step;
            let cy = y + 29.0;
            let hot = ui.hit(id, x - step / 2.0, y, step, bar_h);
            let on = id == ID_SAVER_DOT && st.saver_tile == Some(true);
            if on {
                ui.circle(x, cy, 19.0, (50, 191, 107, 255));
                symbol(ui, id, x, cy, g, white(252));
            } else {
                ui.circle(x, cy, 19.0, ui.subtle_fill(if hot { 44 } else { 24 }));
                ui.outline(x - 19.0, cy - 19.0, 38.0, 38.0, 19.0, 0.9, ui.subtle_fill(if hot { 74 } else { 42 }));
                symbol(ui, id, x, cy, g, ui.ink(242));
            }
            let tw = ui.smooth_label_width(label, 11.5).min(step - 4.0);
            let lbl_col = ui.ink(230);
            ui.smooth_label_mid(x - tw / 2.0, cy + 30.0, label, 11.5, lbl_col, Some(step - 4.0));
        }
        y + bar_h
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
            let col = ui.muted(200);
            y += ui.text_wrap(10.0, y, crate::i18n::t("Energy Saver is on, so Windows runs at Efficiency until it turns off."), 11.5, 400, col, w - 20.0);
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
        let sub_col = ui.muted(205);
        if let Some(b) = st.brightness {
            any = true;
            ui.text(10.0, y, crate::i18n::t("Built-in Display"), 11.5, 600, sub_col, w - 20.0);
            y += lh + 4.0;
            let v = self.drag.filter(|d| d.0 == ID_BRIGHT).map(|d| d.1).unwrap_or(b);
            slider(ui, ID_BRIGHT, 10.0, y, SLIDER_W, v, '\u{E706}', self.elevation(ID_BRIGHT));
            y += 26.0 + 10.0;
        }
        for (i, m) in st.monitors.iter().flatten().take(MAX_ROWS).enumerate() {
            any = true;
            let id = ID_MON + i as u32;
            ui.text(10.0, y, &m.name, 11.5, 600, sub_col, w - 20.0);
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
        let pri = ui.ink(242);
        ui.row(ID_DARK, 0.0, y, w, rh);
        ui.glyph(22.0, y + rh / 2.0, '\u{E708}', 13.0, pri);
        ui.text_mid(42.0, y + rh / 2.0, crate::i18n::t("Dark Mode"), 12.5, 500, pri, w - 42.0 - 52.0);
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

    fn draw_wifi(&mut self, ui: &mut Ui, st: &State) -> f32 {
        let w = ui.w;
        let mut y = header(ui, "Wi-Fi");
        if st.wifi_on.is_some() {
            ui.switch(ID_WIFI_DOT, w - 10.0 - 36.0, 4.0, st.wifi_on == Some(true));
        }
        ui.fill(6.0, 34.0, w - 12.0, 1.0, 0.0, ui.subtle_fill(0x22));
        y += 4.0;
        match st.wifi_on {
            None if st.wifi_looked => y += note(ui, y, w, crate::i18n::t("No Wi-Fi adapter found.")),
            None => y += note(ui, y, w, crate::i18n::t("Loading…")),
            Some(false) => y += note(ui, y, w, crate::i18n::t("Wi-Fi is off.")),
            Some(true) => match &st.wifi_nets {
                None => y += note(ui, y, w, crate::i18n::t("Looking for networks…")),
                Some(nets) if nets.is_empty() => y += note(ui, y, w, crate::i18n::t("No networks found")),
                Some(nets) => {
                    let (known, other) = partition_wifi_rows(nets);
                    let mut idx = 0u32;
                    if !known.is_empty() {
                        y = section(ui, y, crate::i18n::t("Known Networks"));
                        for net in &known {
                            y += wifi_row(ui, ID_WIFI_NET + idx, y, w, net);
                            idx += 1;
                        }
                    }
                    if !other.is_empty() {
                        if !known.is_empty() {
                            y += 6.0;
                        }
                        y = section(ui, y, crate::i18n::t("Other Networks"));
                        for net in &other {
                            y += wifi_row(ui, ID_WIFI_NET + idx, y, w, net);
                            idx += 1;
                        }
                    }
                }
            },
        }
        footer(ui, y, w, crate::i18n::t("Wi-Fi Settings…"))
    }
}

fn partition_wifi_rows(nets: &[sysctl::WifiNetwork]) -> (Vec<&sysctl::WifiNetwork>, Vec<&sysctl::WifiNetwork>) {
    let known_all: Vec<&sysctl::WifiNetwork> = nets.iter().filter(|n| n.connected || n.saved).collect();
    let other_all: Vec<&sysctl::WifiNetwork> = nets.iter().filter(|n| !n.connected && !n.saved).collect();
    if known_all.len() + other_all.len() <= MAX_ROWS {
        return (known_all, other_all);
    }
    let known_active: Vec<&sysctl::WifiNetwork> = known_all.iter().copied().filter(|n| n.connected || n.in_range).collect();
    let known_stale: Vec<&sysctl::WifiNetwork> = known_all.iter().copied().filter(|n| !n.connected && !n.in_range).collect();

    let other_reserve = other_all.len().min(6);
    let known_active_cap = MAX_ROWS.saturating_sub(other_reserve).max(known_active.len().min(MAX_ROWS));
    let mut known: Vec<&sysctl::WifiNetwork> = known_active.into_iter().take(known_active_cap.min(MAX_ROWS)).collect();
    let other_cap = MAX_ROWS.saturating_sub(known.len());
    let other: Vec<&sysctl::WifiNetwork> = other_all.into_iter().take(other_cap).collect();
    let stale_cap = MAX_ROWS.saturating_sub(known.len() + other.len());
    known.extend(known_stale.into_iter().take(stale_cap));
    (known, other)
}

fn wifi_row_sub(net: &sysctl::WifiNetwork) -> String {
    if net.connected {
        crate::i18n::t("Connected").to_string()
    } else if net.saved && !net.in_range {
        crate::i18n::t("Saved").to_string()
    } else if net.saved {
        format!("{} · {}%", crate::i18n::t("Saved"), net.signal)
    } else {
        let sec = if net.secured {
            crate::i18n::t("Encrypted")
        } else if crate::i18n::lang() == crate::i18n::Lang::En {
            "Open"
        } else {
            crate::i18n::t("Open network")
        };
        format!("{sec} · {}%", net.signal)
    }
}

fn wifi_dark_icon(ui: &mut Ui, x: f32, y: f32, w: f32, h: f32, bars: u8) {
    let (cx, cy) = (x + w / 2.0, y + h * 0.95);
    let width = (h * 0.14).max(1.2);
    let s45 = std::f32::consts::FRAC_1_SQRT_2;
    let lit_col = ui.ink(235);
    let dim_col = ui.ink(75);
    for i in 1..=2u8 {
        let r = h * (0.08 + 0.40 * i as f32);
        let (x0, y0, x1) = (cx - r * s45, cy - r * s45, cx + r * s45);
        let k = 0.5523 * r;
        let mut pb = tiny_skia::PathBuilder::new();
        pb.move_to(x0, y0);
        pb.cubic_to(x0 + k * s45, y0 - k * s45, x1 - k * s45, y0 - k * s45, x1, y0);
        ui.mark(pb, if bars > i { lit_col } else { dim_col }, width);
    }
    let dot = (h * 0.12).max(1.2);
    ui.circle(cx, cy - dot, dot, if bars >= 1 { lit_col } else { dim_col });
}

fn wifi_row(ui: &mut Ui, id: u32, y: f32, w: f32, net: &sysctl::WifiNetwork) -> f32 {
    let h = 42.0;
    ui.row(id, 0.0, y, w, h);
    let cy = y + h / 2.0;
    let disc = if net.connected {
        ACCENT4
    } else {
        ui.subtle_fill(if ui.light_glass { 28 } else { 48 })
    };
    ui.circle(24.0, cy, 13.0, disc);
    if net.connected || !ui.light_glass {
        ui.wifi(24.0 - 7.5, cy - 5.5, 15.0, 11.5, net.bars, false);
    } else {
        wifi_dark_icon(ui, 24.0 - 7.5, cy - 5.5, 15.0, 11.5, net.bars);
    }
    let tx = 46.0;
    let lock_pad = if net.secured && !net.connected { 34.0 } else { 18.0 };
    let tw = w - tx - lock_pad;
    let pri = ui.ink(0xF6);
    let sec = ui.muted(0xE0);
    let (h1, h2) = (ui.line_h(13.0, 500), ui.line_h(11.5, 400));
    let ty = cy - (h1 + h2) / 2.0;
    ui.text(tx, ty, &net.ssid, 13.0, 500, pri, tw);
    let sub = wifi_row_sub(net);
    ui.text(tx, ty + h1, &sub, 11.5, 400, sec, tw);
    if net.secured && !net.connected {
        ui.glyph(w - 18.0, cy, '\u{E72E}', 10.5, ui.muted(180));
    }
    h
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
        ui.circle(14.0, 14.0, 14.0, ui.subtle_fill(0x1C));
    }
    let pri = ui.ink(0xF2);
    ui.glyph(14.0, 14.0, '\u{E76B}', 11.0, pri);
    ui.text_mid(32.0, 14.0, title, 13.5, 600, pri, 0.0);
    36.0
}

fn section(ui: &mut Ui, y: f32, label: &str) -> f32 {
    let col = ui.muted(0xE4);
    ui.text(10.0, y, label, 11.5, 600, col, 0.0);
    y + ui.line_h(11.5, 600) + 4.0
}

fn note(ui: &mut Ui, y: f32, w: f32, msg: &str) -> f32 {
    let col = ui.muted(0xDC);
    ui.text_wrap(10.0, y, msg, 11.5, 400, col, w - 20.0) + 6.0
}

/// A row with a round icon (blue when chosen or connected), a name, an optional status line and a check.
#[allow(clippy::too_many_arguments)]
fn choice_row(ui: &mut Ui, id: u32, y: f32, w: f32, g: char, title: &str, sub: Option<&str>, on: bool) -> f32 {
    let h = if sub.is_some() { 42.0 } else { 36.0 };
    ui.row(id, 0.0, y, w, h);
    let cy = y + h / 2.0;
    let disc = if on { ACCENT4 } else { ui.subtle_fill(if ui.light_glass { 28 } else { 48 }) };
    ui.circle(24.0, cy, 13.0, disc);
    ui.glyph(24.0, cy, g, 12.0, if on { white(0xFF) } else { ui.ink(235) });
    let tx = 46.0;
    let tw = w - tx - 30.0;
    let pri = ui.ink(0xF6);
    let sec = ui.muted(0xE0);
    match sub {
        Some(s) => {
            let (h1, h2) = (ui.line_h(13.0, 500), ui.line_h(11.5, 400));
            let ty = cy - (h1 + h2) / 2.0;
            ui.text(tx, ty, title, 13.0, 500, pri, tw);
            ui.text(tx, ty + h1, s, 11.5, 400, sec, tw);
        }
        None => {
            ui.text_mid(tx, cy, title, 12.5, 500, pri, tw);
        }
    }
    if on && sub.is_none() {
        ui.glyph(w - 16.0, cy, '\u{E73E}', 11.0, pri);
    }
    h
}

/// Divider and the "X Settings…" link at the bottom of a page; returns the content height.
fn footer(ui: &mut Ui, y: f32, w: f32, label: &str) -> f32 {
    ui.fill(6.0, y + 5.0, w - 12.0, 1.0, 0.0, ui.subtle_fill(0x22));
    let ry = y + 10.0;
    ui.row(ID_FOOTER, 0.0, ry, w, 28.0);
    let pri = ui.ink(0xE6);
    ui.text_mid(10.0, ry + 14.0, label, 12.5, 400, pri, w - 20.0);
    ry + 28.0
}

fn tile(ui: &mut Ui, x: f32, y: f32, w: f32, h: f32) {
    let r = (h * 0.5).min(20.0);
    ui.glass_card(x, y, w, h, r, false);
}

fn chevron(ui: &mut Ui, x: f32, y: f32) {
    let mut p = tiny_skia::PathBuilder::new();
    p.move_to(x - 1.6, y - 3.5);
    p.line_to(x + 1.6, y);
    p.line_to(x - 1.6, y + 3.5);
    ui.mark(p, ui.muted(182), 1.45);
}

fn symbol(ui: &mut Ui, id: u32, x: f32, y: f32, fallback: char, ink: (u8, u8, u8, u8)) {
    let mut p = tiny_skia::PathBuilder::new();
    match id {
        ID_WIFI_DOT => {
            if ink.0 > 180 {
                ui.wifi(x - 10.0, y - 7.0, 20.0, 15.0, 3, false);
            } else {
                ui.glyph(x, y, '\u{E701}', 16.0, ink);
            }
        }
        ID_BT_DOT => {
            p.move_to(x - 5.0, y - 5.0);
            p.line_to(x + 5.0, y + 4.0);
            p.line_to(x, y + 9.0);
            p.line_to(x, y - 9.0);
            p.line_to(x + 5.0, y - 4.0);
            p.line_to(x - 5.0, y + 5.0);
            ui.mark(p, ink, 1.85);
        }
        ID_DARK => {
            p.move_to(x + 8.0, y + 2.0);
            p.cubic_to(x + 5.0, y + 12.0, x - 9.0, y + 9.0, x - 8.0, y - 1.0);
            p.quad_to(x - 7.0, y - 8.0, x - 1.0, y - 8.0);
            p.cubic_to(x - 4.0, y - 1.0, x + 2.0, y + 4.0, x + 8.0, y + 2.0);
            p.close();
            ui.mark(p, ink, 0.0);
        }
        ID_POWER_DOT => {
            p.move_to(x + 3.0, y - 10.0);
            p.line_to(x - 7.0, y + 1.0);
            p.line_to(x - 1.0, y + 1.0);
            p.line_to(x - 3.0, y + 10.0);
            p.line_to(x + 7.0, y - 2.0);
            p.line_to(x + 1.0, y - 2.0);
            p.close();
            ui.mark(p, ink, 0.0);
        }
        ID_STAGE => {
            for dy in [-8.0, -2.0, 4.0] {
                ui.fill(x - 10.0, y + dy, 4.0, 4.0, 1.0, ink);
            }
            ui.fill(x - 4.0, y - 8.0, 14.0, 16.0, 2.5, ink);
        }
        ID_OVERVIEW => {
            for (a, b, w, h) in [(-10.0, -8.0, 11.0, 9.0), (3.0, -8.0, 7.0, 9.0), (-10.0, 3.0, 7.0, 5.0), (-1.0, 3.0, 11.0, 5.0)] {
                ui.fill(x + a, y + b, w, h, 1.6, ink);
            }
        }
        ID_NOTIFICATIONS => {
            p.move_to(x - 7.0, y + 4.5);
            p.cubic_to(x - 3.5, y + 1.0, x - 7.0, y - 7.0, x, y - 7.0);
            p.cubic_to(x + 7.0, y - 7.0, x + 3.5, y + 1.0, x + 7.0, y + 4.5);
            p.close();
            ui.mark(p, ink, 0.0);
            ui.line(x - 1.0, y + 6.8, x + 1.0, y + 6.8, 2.2, ink);
        }
        ID_MIXER => {
            for (a, b) in [(-6.0, 2.0), (0.0, -3.5), (6.0, 2.5)] {
                ui.line(x + a, y - 7.0, x + a, y + 7.0, 1.55, ink);
                ui.circle(x + a, y + b, 2.4, ink);
            }
        }
        ID_SAVER_DOT => {
            p.move_to(x - 5.5, y + 4.5);
            p.quad_to(x - 8.0, y - 4.5, x + 8.0, y - 8.0);
            p.quad_to(x + 8.0, y + 8.8, x - 3.5, y + 5.5);
            p.line_to(x + 3.5, y - 3.5);
            p.close();
            ui.mark(p, ink, 0.0);
            ui.line(x - 8.0, y + 8.0, x - 3.5, y + 2.8, 1.7, ink);
        }
        ID_LOCK => {
            p.move_to(x - 3.6, y - 0.8);
            p.line_to(x - 3.6, y - 3.6);
            p.cubic_to(x - 3.6, y - 8.2, x + 3.6, y - 8.2, x + 3.6, y - 3.6);
            p.line_to(x + 3.6, y - 0.8);
            ui.mark(p, ink, 1.75);
            ui.outline(x - 5.6, y - 1.0, 11.2, 8.6, 2.2, 1.7, ink);
            ui.fill(x - 1.0, y + 1.5, 2.0, 3.4, 1.0, ink);
        }
        _ => ui.glyph(x, y, fallback, 17.0, ink),
    }
}

/// Round icon button (toggles) and title/subtitle beside it (opens more).
#[allow(clippy::too_many_arguments)]
fn toggle(ui: &mut Ui, x: f32, y: f32, w: f32, g: char, title: &str, sub: &str, on: bool, dot_id: u32, text_id: u32) {
    let cy = y + 28.5;
    let over_text = ui.hit(text_id, x, y, w, 57.0);
    let over_dot = ui.hit(dot_id, x + 4.0, y + 6.0, 44.0, 45.0);
    ui.glass_card(x, y, w, 57.0, 20.0, over_text || over_dot);
    let cx = x + 26.0;
    let active = match dot_id {
        ID_DARK => (125, 91, 235, 255),
        ID_POWER_DOT => (48, 177, 105, 255),
        _ => ACCENT4,
    };
    let off_disc = ui.subtle_fill(if ui.light_glass { 28 } else { 44 });
    ui.circle(cx, cy, 18.0, if on { active } else { off_disc });
    let sym_ink = if on { white(252) } else { ui.ink(236) };
    symbol(ui, dot_id, cx, cy, g, sym_ink);
    if text_id != dot_id {
        chevron(ui, x + w - 12.0, cy);
    }
    ui.heading(x + 51.0, cy - 9.0, title, 13.5, Some(w - 70.0));
    let sub_col = ui.muted(210);
    ui.smooth_label_mid(x + 51.0, cy + 10.0, sub, 12.0, sub_col, Some(w - 70.0));
}

/// Keep the whole 26 DIP row interactive, including the glyph and the track ends.
fn slider(ui: &mut Ui, id: u32, x: f32, y: f32, w: f32, v: f32, g: char, lift: f32) {
    ui.hit(id, x, y - 3.0, w, 32.0);
    let v = v.clamp(0.0, 1.0);
    let sun = g == '\u{E706}';
    let cy = y + 13.0;
    let left = x + TRACK_INSET;
    let span = w - TRACK_INSET;
    let cx = left + THUMB + (span - 2.0 * THUMB) * v;
    let r = THUMB + 2.8 * lift;
    let track = (left + THUMB - r, cy - r, span + 2.0 * (r - THUMB), 2.0 * r);
    let (tx, ty, tw, th) = track;
    let width = cx + r - tx;
    let (a, b, c) = if sun { (255, 193, 69) } else { (90, 186, 255) };
    let energy = lift.max(0.0);
    let track_bg = if ui.light_glass { (15, 23, 42, 48) } else { (6, 12, 24, 92) };
    let track_rim = if ui.light_glass { (15, 23, 42, 56) } else { white(58) };
    ui.fill(tx, ty, tw, th, r, track_bg);
    ui.outline(tx, ty, tw, th, r, 0.9, track_rim);
    if ui.light_glass {
        ui.fill(tx, ty + 0.9, width, th, r, (15, 23, 42, 34));
    }
    ui.fill(tx, ty, width, th, r, (254, 255, 255, 252));
    if ui.light_glass {
        ui.outline(tx, ty, width, th, r, 0.95, (15, 23, 42, 50));
    }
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
    let x = left + THUMB + if sun { 0.0 } else { 1.0 };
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
    fn wifi_subpanel_state_transitions_and_settings_footer() {
        let mut cc = ControlCenter::new();
        // Clicking Wi-Fi tile text opens inline Page::Wifi instead of jumping to Windows Settings.
        assert!(matches!(cc.click(ID_WIFI_TEXT, 0.0), Cmd::None));
        assert_eq!(cc.page, Page::Wifi);
        {
            let mut s = cc.st.lock().unwrap();
            assert!(s.wifi_polling);
            // Simulate worker scan completion.
            s.wifi_polling = false;
        }

        // Footer on Page::Wifi opens ms-settings:network-wifi.
        match cc.click(ID_FOOTER, 0.0) {
            Cmd::Launch(target) => assert_eq!(target, "ms-settings:network-wifi"),
            _ => panic!("expected Cmd::Launch for Wi-Fi Settings footer"),
        }

        // Toggle off/on never clears wifi_on to None (no switch flicker) and clears networks on off.
        let sample_nets = || {
            vec![
                sysctl::WifiNetwork {
                    ssid: "Home5G".into(),
                    profile_name: Some("Home5G".into()),
                    signal: 90,
                    bars: 3,
                    secured: true,
                    connected: true,
                    saved: true,
                    in_range: true,
                },
                sysctl::WifiNetwork {
                    ssid: "GuestOpen".into(),
                    profile_name: None,
                    signal: 60,
                    bars: 2,
                    secured: false,
                    connected: false,
                    saved: false,
                    in_range: true,
                },
                sysctl::WifiNetwork {
                    ssid: "Neighbor5G".into(),
                    profile_name: None,
                    signal: 48,
                    bars: 2,
                    secured: true,
                    connected: false,
                    saved: false,
                    in_range: true,
                },
            ]
        };
        {
            let mut s = cc.st.lock().unwrap();
            s.wifi_on = Some(true);
            s.wifi_looked = true;
            s.wifi_nets = Some(sample_nets());
        }
        assert!(matches!(cc.click(ID_WIFI_DOT, 0.0), Cmd::None));
        {
            let s = cc.st.lock().unwrap();
            assert_eq!(s.wifi_on, Some(false));
            assert!(s.wifi_toggling);
            assert!(s.wifi_nets.is_none());
            // tick while toggling must not override or start a poll
            drop(s);
            cc.tick();
            let mut s = cc.st.lock().unwrap();
            assert!(!s.wifi_polling);
            s.wifi_toggling = false;
        }
        assert!(matches!(cc.click(ID_WIFI_DOT, 0.0), Cmd::None));
        {
            let mut s = cc.st.lock().unwrap();
            assert_eq!(s.wifi_on, Some(true));
            assert!(s.wifi_toggling);
            s.wifi_toggling = false;
            s.wifi_nets = Some(sample_nets());
        }

        // Clicking connected row disconnects optimistically.
        assert!(matches!(cc.click(ID_WIFI_NET, 0.0), Cmd::None));
        assert!(!cc.st.lock().unwrap().wifi_nets.as_ref().unwrap()[0].connected);

        // Clicking open row connects via worker (Cmd::None).
        assert!(matches!(cc.click(ID_WIFI_NET + 1, 0.0), Cmd::None));

        // Clicking unsaved secured row opens ms-availablenetworks:.
        match cc.click(ID_WIFI_NET + 2, 0.0) {
            Cmd::Launch(target) => assert_eq!(target, "ms-availablenetworks:"),
            _ => panic!("expected ms-availablenetworks: for unsaved secured network"),
        }

        // Escape returns from Page::Wifi to Page::Main.
        assert!(matches!(cc.escape(), Cmd::None));
        assert_eq!(cc.page, Page::Main);
    }

    #[test]
    fn wifi_partition_respects_max_rows_and_preserves_order() {
        let mut nets = Vec::new();
        for i in 0..10 {
            nets.push(sysctl::WifiNetwork {
                ssid: format!("SavedStale{i}"),
                profile_name: Some(format!("SavedStale{i}")),
                signal: 0,
                bars: 0,
                secured: true,
                connected: false,
                saved: true,
                in_range: false,
            });
        }
        for i in 0..10 {
            nets.push(sysctl::WifiNetwork {
                ssid: format!("Nearby{i}"),
                profile_name: None,
                signal: 70 - i as u8,
                bars: 2,
                secured: true,
                connected: false,
                saved: false,
                in_range: true,
            });
        }
        let (known, other) = partition_wifi_rows(&nets);
        assert_eq!(known.len() + other.len(), MAX_ROWS);
        assert!(!other.is_empty());
    }

    #[test]
    fn wifi_row_sub_formats_status_and_security() {
        let mk = |signal: u8, secured: bool, connected: bool, saved: bool, in_range: bool| sysctl::WifiNetwork {
            ssid: "TestNet".into(),
            profile_name: saved.then(|| "TestNet".into()),
            signal,
            bars: sysctl::wifi_bars(signal),
            secured,
            connected,
            saved,
            in_range,
        };
        assert_eq!(wifi_row_sub(&mk(88, true, true, true, true)), crate::i18n::t("Connected"));
        assert_eq!(
            wifi_row_sub(&mk(75, true, false, true, true)),
            format!("{} · 75%", crate::i18n::t("Saved"))
        );
        assert_eq!(wifi_row_sub(&mk(0, true, false, true, false)), crate::i18n::t("Saved"));
        assert_eq!(
            wifi_row_sub(&mk(64, true, false, false, true)),
            format!("{} · 64%", crate::i18n::t("Encrypted"))
        );
        assert!(!wifi_row_sub(&mk(52, false, false, false, true)).is_empty());
    }

    #[test]
    fn seed_wifi_preview_populates_page_and_four_representative_rows() {
        let mut cc = ControlCenter::new();
        cc.seed_wifi_preview();
        assert_eq!(cc.page, Page::Wifi);
        let s = cc.st.lock().unwrap();
        assert_eq!(s.wifi_on, Some(true));
        assert!(s.wifi_looked);
        let nets = s.wifi_nets.as_ref().unwrap();
        assert_eq!(nets.len(), 4);
        assert!(nets[0].connected && nets[0].saved);
        assert!(!nets[1].connected && nets[1].saved && nets[1].in_range);
        assert!(!nets[2].saved && nets[2].secured && nets[2].in_range);
        assert!(!nets[3].saved && !nets[3].secured && nets[3].in_range);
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
