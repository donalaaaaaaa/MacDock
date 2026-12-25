//! Native media session discovery and transport controls (Control Center Now Playing).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use windows::Media::{
    Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    },
    MediaPlaybackType,
};

#[derive(Clone)]
pub struct Media {
    pub buttons: u8,
    pub(crate) source: String,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub art: Option<Arc<Pixmap>>,
}

impl Media {
    pub fn can(&self, index: u8) -> bool {
        index < 3 && self.buttons & (1 << index) != 0
    }

    pub fn key_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut mix = |v: u64| {
            h ^= v;
            h = h.wrapping_mul(0x100000001b3);
        };
        mix(self.buttons as u64);
        mix(self.playing as u64);
        for b in self.title.as_bytes() {
            mix(*b as u64);
        }
        mix(0xFF);
        for b in self.artist.as_bytes() {
            mix(*b as u64);
        }
        mix(self.art.as_ref().map_or(0, |a| Arc::as_ptr(a) as u64));
        h.max(1)
    }
}

#[derive(Default)]
struct Choice {
    preferred: Option<String>,
    last: String,
}

static CHOICE: std::sync::LazyLock<Mutex<Choice>> = std::sync::LazyLock::new(Default::default);
static MANAGER: Mutex<Option<Manager>> = Mutex::new(None);

pub(crate) fn wait<T: windows::core::RuntimeType + 'static>(
    op: windows::Foundation::IAsyncOperation<T>,
    ms: u64,
) -> Option<T> {
    use windows::Foundation::AsyncStatus;
    let start = Instant::now();
    while op.Status().ok()? == AsyncStatus::Started {
        if start.elapsed() >= Duration::from_millis(ms) {
            let _ = op.Cancel();
            return None;
        }
        std::thread::sleep(Duration::from_millis(6));
    }
    op.GetResults().ok()
}

fn manager() -> Option<Manager> {
    if let Some(m) = MANAGER.lock().ok()?.clone() {
        return Some(m);
    }
    let m = wait(Manager::RequestAsync().ok()?, 1200)?;
    *MANAGER.lock().ok()? = Some(m.clone());
    Some(m)
}

fn browser(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    let s = lower.rsplit(['\\', '/']).next().unwrap_or("");
    s.is_empty()
        || [
            "chrome", "chromium", "msedge", "microsoftedge", "firefox", "mozilla", "brave", "opera", "vivaldi",
            "browser", "webview", "waterfox", "librewolf", "qqbrowser", "duckduckgo", "zen.exe", "arc.exe", "360se",
            "360chrome",
        ]
        .iter()
        .any(|k| s.contains(k))
}

pub(crate) fn known(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    let s = lower.rsplit(['\\', '/']).next().unwrap_or("");
    let name = s.strip_suffix(".exe").unwrap_or(s);
    matches!(
        name,
        "cloudmusic"
            | "netease.cloudmusic"
            | "qqmusic"
            | "tencent.qqmusic"
            | "kugou"
            | "kugoumusic"
            | "kuwomusic"
            | "kwmusic"
            | "spotify"
            | "applemusic"
            | "itunes"
            | "foobar2000"
            | "musicbee"
            | "aimp"
            | "aimp64"
            | "yesplaymusic"
            | "lx-music-desktop"
            | "tidal"
            | "sodamusic"
            | "qishui"
            | "qishui_music"
            | "listen1"
            | "汽水音乐"
            | "网易云音乐"
            | "酷狗音乐"
            | "酷我音乐"
            | "qq音乐"
    ) || [
        "spotifyab.spotifymusic_",
        "appleinc.applemusic_",
        "netease.cloudmusic_",
        "netease.163music_",
        "tencent.qqmusic_",
        "microsoft.zunemusic_",
        "cloudmusic!",
        "kugou.kugoumusic_",
        "bytedance.sodamusic_",
    ]
    .iter()
    .any(|k| s.starts_with(k))
}

fn score(id: &str, music: bool, playing: bool, choice: &Choice, bound: Option<&str>) -> Option<u8> {
    if browser(id) || bound.is_some_and(|s| s != id) {
        return None;
    }
    let preferred = choice.preferred.as_deref() == Some(id);
    if !music && !preferred && bound.is_none() {
        return None;
    }
    Some(8 * preferred as u8 + 4 * playing as u8 + 2 * (choice.last == id) as u8 + known(id) as u8)
}

fn ranked(bound: Option<&str>) -> Option<Vec<Session>> {
    let m = manager()?;
    let Ok(list) = m.GetSessions() else {
        *MANAGER.lock().ok()? = None;
        return None;
    };
    let mut candidates = Vec::new();
    for index in 0..list.Size().ok()?.min(128) {
        let Ok(s) = list.GetAt(index) else { continue };
        let Ok(id) = s.SourceAppUserModelId() else { continue };
        let id = id.to_string();
        if browser(&id) || bound.is_some_and(|b| b != id) {
            continue;
        }
        let Ok(info) = s.GetPlaybackInfo() else { continue };
        let Ok(status) = info.PlaybackStatus() else { continue };
        if status == Status::Closed {
            continue;
        }
        let kind = info.PlaybackType().and_then(|v| v.Value()).ok();
        if kind == Some(MediaPlaybackType::Video) {
            continue;
        }
        let music = known(&id) || kind == Some(MediaPlaybackType::Music);
        candidates.push((id, status == Status::Playing, music, s));
    }
    let choice = CHOICE.lock().ok()?;
    let mut ranked = Vec::new();
    for (id, on, music, s) in candidates {
        if let Some(v) = score(&id, music, on, &choice, bound) {
            ranked.push((v, s));
        }
    }
    ranked.sort_by_key(|(v, _)| std::cmp::Reverse(*v));
    Some(ranked.into_iter().map(|(_, s)| s).collect())
}

pub(crate) fn select(bound: Option<&str>) -> Option<Session> {
    ranked(bound)?.into_iter().next()
}

pub fn control_song() -> Option<Media> {
    use windows::Storage::Streams::DataReader;
    let s = select(None)?;
    let source = s.SourceAppUserModelId().ok()?.to_string();
    let p = wait(s.TryGetMediaPropertiesAsync().ok()?, 600)?;
    let title = p.Title().ok()?.to_string();
    if title.trim().is_empty() {
        return None;
    }
    let mut artist = p.Artist().map(|a| a.to_string()).unwrap_or_default();
    if artist.trim().is_empty() {
        artist = crate::shell::friendly_name(None, Some(&source), &source);
    }
    let info = s.GetPlaybackInfo().ok()?;
    let playing = info.PlaybackStatus().ok()? == Status::Playing;
    let buttons = info
        .Controls()
        .map(|c| {
            let prev = c.IsPreviousEnabled().unwrap_or(false);
            let toggle = c.IsPlayPauseToggleEnabled().unwrap_or(false)
                || if playing { c.IsPauseEnabled().unwrap_or(false) } else { c.IsPlayEnabled().unwrap_or(false) };
            let next = c.IsNextEnabled().unwrap_or(false);
            (prev as u8) | ((toggle as u8) << 1) | ((next as u8) << 2)
        })
        .unwrap_or(7);
    let art = (|| -> Option<Arc<Pixmap>> {
        let stream = wait(p.Thumbnail().ok()?.OpenReadAsync().ok()?, 350)?;
        let size = u32::try_from(stream.Size().ok()?).ok()?;
        if size == 0 || size > 8 << 20 {
            return None;
        }
        let r = DataReader::CreateDataReader(&stream).ok()?;
        let op: windows::Foundation::IAsyncOperation<u32> = windows::core::Interface::cast(&r.LoadAsync(size).ok()?).ok()?;
        if wait(op, 450)? != size {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        r.ReadBytes(&mut buf).ok()?;
        crate::gfx::image_bytes(&buf, 256).map(Arc::new)
    })();
    if let Ok(mut c) = CHOICE.lock() {
        c.last = source.clone();
    }
    Some(Media { source, title, artist, playing, art, buttons })
}

pub fn music_cmd_or_key(which: u8, media: Option<&Media>) {
    if let Some(m) = media.filter(|m| m.can(which)) {
        music_cmd(which, Some(m));
        return;
    }
    let vk = match which {
        0 => 0xB1, // VK_MEDIA_PREV_TRACK
        2 => 0xB0, // VK_MEDIA_NEXT_TRACK
        _ => 0xB3, // VK_MEDIA_PLAY_PAUSE
    };
    crate::menubar::key(&[vk]);
}

pub fn music_cmd(which: u8, media: Option<&Media>) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    let Some(m) = media.filter(|m| m.can(which)) else { return };
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let id = m.source.clone();
    if std::thread::Builder::new()
        .name("music-control".into())
        .spawn(move || {
            let _com = crate::sysctl::mta();
            if let Some(s) = select(Some(&id)) {
                let op = match which {
                    0 => s.TrySkipPreviousAsync(),
                    2 => s.TrySkipNextAsync(),
                    _ => match s.GetPlaybackInfo() {
                        Ok(info) if info.Controls().and_then(|c| c.IsPlayPauseToggleEnabled()).ok() == Some(false) => {
                            if info.PlaybackStatus().ok() == Some(Status::Playing) {
                                s.TryPauseAsync()
                            } else {
                                s.TryPlayAsync()
                            }
                        }
                        _ => s.TryTogglePlayPauseAsync(),
                    },
                };
                if let Ok(op) = op {
                    let _ = wait(op, 900);
                }
            }
            BUSY.store(false, Ordering::Release);
        })
        .is_err()
    {
        BUSY.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_players_and_unknown_music() {
        for id in [
            "cloudmusic.exe",
            "QQMusic.exe",
            "Kugou.exe",
            "kwmusic.exe",
            "SodaMusic.exe",
            "SpotifyAB.SpotifyMusic_123!Spotify",
            "AppleInc.AppleMusic_123!App",
            "MusicBee.exe",
            "foobar2000.exe",
        ] {
            assert!(known(id), "{id}");
        }
        let c = Choice::default();
        assert!(score("NewPlayer", true, true, &c, None).is_some());
        assert!(score("Unknown", false, true, &c, None).is_none());
        for id in ["Chrome.123.Music", "msedge.exe", "Mozilla.Firefox_abc!spotify", "Brave.exe"] {
            assert!(score(id, true, true, &c, None).is_none());
        }
    }
}
