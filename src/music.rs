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
type ArtCacheEntry = ((String, String, String), Option<Arc<Pixmap>>);
static LAST_ART: std::sync::LazyLock<Mutex<Option<ArtCacheEntry>>> = std::sync::LazyLock::new(Default::default);

pub(crate) fn wait<T: windows::core::RuntimeType + 'static>(
    op: windows::Foundation::IAsyncOperation<T>,
    ms: u64,
) -> Option<T> {
    use std::sync::Condvar;
    use windows::Foundation::{AsyncOperationCompletedHandler, AsyncStatus};
    if op.Status().ok()? != AsyncStatus::Started {
        return op.GetResults().ok();
    }
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let p2 = pair.clone();
    let handler = AsyncOperationCompletedHandler::<T>::new(move |_, _| {
        if let Ok(mut done) = p2.0.lock() {
            *done = true;
            p2.1.notify_all();
        }
        Ok(())
    });
    if op.SetCompleted(&handler).is_ok() {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut done = pair.0.lock().ok()?;
        while !*done && op.Status().ok()? == AsyncStatus::Started {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                let _ = op.Cancel();
                return None;
            }
            let (guard, res) = pair.1.wait_timeout(done, rem).ok()?;
            done = guard;
            if res.timed_out() && !*done && op.Status().ok()? == AsyncStatus::Started {
                let _ = op.Cancel();
                return None;
            }
        }
        return op.GetResults().ok();
    }
    // Fallback if SetCompleted failed (already completed race)
    if op.Status().ok()? == AsyncStatus::Completed {
        return op.GetResults().ok();
    }
    None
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
    let art_key = (source.clone(), title.clone(), artist.clone());
    let cached_art = LAST_ART
        .lock()
        .ok()
        .and_then(|g| g.as_ref().filter(|(k, _)| *k == art_key).map(|(_, a)| a.clone()));
    let art = match cached_art {
        Some(a) => a,
        None => {
            let decoded = (|| -> Option<Arc<Pixmap>> {
                let stream = wait(p.Thumbnail().ok()?.OpenReadAsync().ok()?, 350)?;
                let size = u32::try_from(stream.Size().ok()?).ok()?;
                if size == 0 || size > 8 << 20 {
                    return None;
                }
                let r = DataReader::CreateDataReader(&stream).ok()?;
                let op: windows::Foundation::IAsyncOperation<u32> =
                    windows::core::Interface::cast(&r.LoadAsync(size).ok()?).ok()?;
                if wait(op, 450)? != size {
                    return None;
                }
                let mut buf = vec![0u8; size as usize];
                r.ReadBytes(&mut buf).ok()?;
                crate::gfx::image_bytes(&buf, 256).map(Arc::new)
            })();
            if let Ok(mut g) = LAST_ART.lock() {
                *g = Some((art_key, decoded.clone()));
            }
            decoded
        }
    };
    if let Ok(mut c) = CHOICE.lock() {
        c.last = source.clone();
    }
    Some(Media { source, title, artist, playing, art, buttons })
}

// ---------- Persistent event-driven SMTC watcher (zero 2.4s thread churn)

struct MediaWatch {
    signal: Arc<(Mutex<bool>, std::sync::Condvar)>,
    latest: Mutex<Option<Option<Media>>>,
    target: Mutex<(isize, u32)>,
}

static MEDIA_WATCH: std::sync::LazyLock<MediaWatch> = std::sync::LazyLock::new(|| MediaWatch {
    signal: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
    latest: Mutex::new(None),
    target: Mutex::new((0, 0)),
});

fn notify_media_worker() {
    if let Ok(mut dirty) = MEDIA_WATCH.signal.0.lock() {
        *dirty = true;
        MEDIA_WATCH.signal.1.notify_all();
    }
}

/// Start the single persistent SMTC media watcher thread (event-driven + 15s safety fallback).
pub fn watch_media(notify_hwnd: isize, msg: u32) {
    if let Ok(mut t) = MEDIA_WATCH.target.lock() {
        *t = (notify_hwnd, msg);
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("dock-wing-media".into()).spawn(|| {
            use windows::Foundation::TypedEventHandler;
            use windows::Media::Control::{
                MediaPropertiesChangedEventArgs, PlaybackInfoChangedEventArgs, SessionsChangedEventArgs,
            };
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

            let _com = crate::sysctl::mta();
            let mut mgr_hooked = false;
            let mut hooked_session: Option<(String, Session, i64, i64)> = None;
            let mut last_hash = u64::MAX;

            loop {
                if !mgr_hooked {
                    if let Some(m) = manager() {
                        let handler = TypedEventHandler::<Manager, SessionsChangedEventArgs>::new(|_, _| {
                            notify_media_worker();
                            Ok(())
                        });
                        if m.SessionsChanged(&handler).is_ok() {
                            mgr_hooked = true;
                        }
                    }
                }

                // Hook property/playback events on the currently selected session
                let cur_sess = select(None);
                let cur_id = cur_sess
                    .as_ref()
                    .and_then(|s| s.SourceAppUserModelId().ok().map(|v| v.to_string()));
                let need_rehook = match (&hooked_session, &cur_id) {
                    (Some((old, ..)), Some(new_id)) => old != new_id,
                    (None, Some(_)) | (Some(_), None) => true,
                    (None, None) => false,
                };
                if need_rehook {
                    if let Some((_, old_s, t1, t2)) = hooked_session.take() {
                        let _ = old_s.RemoveMediaPropertiesChanged(windows::Foundation::EventRegistrationToken { Value: t1 });
                        let _ = old_s.RemovePlaybackInfoChanged(windows::Foundation::EventRegistrationToken { Value: t2 });
                    }
                    if let (Some(s), Some(id)) = (cur_sess, cur_id) {
                        let h1 = TypedEventHandler::<Session, MediaPropertiesChangedEventArgs>::new(|_, _| {
                            notify_media_worker();
                            Ok(())
                        });
                        let h2 = TypedEventHandler::<Session, PlaybackInfoChangedEventArgs>::new(|_, _| {
                            notify_media_worker();
                            Ok(())
                        });
                        if let (Ok(tok1), Ok(tok2)) = (s.MediaPropertiesChanged(&h1), s.PlaybackInfoChanged(&h2)) {
                            hooked_session = Some((id, s, tok1.Value, tok2.Value));
                        }
                    }
                }

                let media = control_song();
                let new_hash = media.as_ref().map_or(0, Media::key_hash);
                if new_hash != last_hash {
                    last_hash = new_hash;
                    if let Ok(mut slot) = MEDIA_WATCH.latest.lock() {
                        *slot = Some(media);
                    }
                    let (hwnd, msg_id) = MEDIA_WATCH.target.lock().map(|g| *g).unwrap_or((0, 0));
                    if hwnd != 0 && msg_id != 0 {
                        unsafe {
                            let _ = PostMessageW(HWND(hwnd as *mut _), msg_id, WPARAM(0), LPARAM(0));
                        }
                    }
                }

                // Wait for SMTC event / button wake, with 15s fallback for players with delayed SMTC events
                if let Ok(mut dirty) = MEDIA_WATCH.signal.0.lock() {
                    if !*dirty {
                        let (g, _) = MEDIA_WATCH.signal.1.wait_timeout(dirty, Duration::from_secs(15)).unwrap();
                        dirty = g;
                    }
                    *dirty = false;
                }
            }
        });
    });
    notify_media_worker();
}

/// Immediately poke the persistent SMTC media watcher (e.g. after clicking Play/Next on the Dock wing).
pub fn wake_media() {
    notify_media_worker();
}

/// Drain the latest media update published by `watch_media`.
pub fn take_watched_media() -> Option<Option<Media>> {
    MEDIA_WATCH.latest.lock().ok()?.take()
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
