//! Keyboard hotkeys: background playback on/off and volume. Polled with GetAsyncKeyState on a thread of ours, only while
//! the game window is in front (a key typed into another window is not taken), like the controller in pad.rs.
//!
//! - background playback (default Ctrl+F9): while it is on, Spotify plays on the PC at its own level whenever the game is
//!   NOT playing our station (on foot, in a car on another station), and it is not paused for leaving the station. Tune
//!   to the station and it plays through the game as always. Off: back to what continuous_playback says (unheard, or paused).
//! - volume (default Ctrl+F10 down, Ctrl+F11 up): changes what you hear right now. While the station plays that is
//!   the station's gain (the same as `volume_db`, -20 to +10 dB); otherwise it is the background level (-40 to 0 dB of
//!   Spotify's own volume). Holding the key repeats.
//!
//! vi_radio.toml (all optional; a key is `F9`, `ctrl+f9`, `pageup`, `numpadadd`, `k` ...; `off` turns one off):
//!   key_background = ctrl+f9      key_volume_down = ctrl+f10      key_volume_up = ctrl+f11
//!   background_on_start = false   background_volume_db = -10      volume_step_db = 2      hotkey_beep = true

use crate::log;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Diagnostics::Debug::Beep;
use windows_sys::Win32::System::Threading::WaitForSingleObject;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

const POLL: Duration = Duration::from_millis(15);
const REPEAT_FIRST: Duration = Duration::from_millis(350);
const REPEAT_EVERY: Duration = Duration::from_millis(110);
/// The background level's range, in dB of Spotify's own session volume.
const BG_DB: (f32, f32) = (-40.0, 0.0);
/// The station gain's range (link.rs VOLUME_DB).
const STATION_DB_RANGE: (f32, f32) = (-20.0, 10.0);

static STOP: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
/// Background playback is on.
static BG: AtomicBool = AtomicBool::new(false);
/// The background level as a linear session volume (f32 bits), and in dB (f32 bits).
static BG_LEVEL: AtomicU32 = AtomicU32::new(0);
static BG_LEVEL_DB: AtomicU32 = AtomicU32::new(0);
/// The station gain in dB (f32 bits): what `volume_db` set, moved by the keys.
static STATION_LEVEL_DB: AtomicU32 = AtomicU32::new(0);
/// Something changed that link.rs should act on now (it ticks at once, then clears this).
static WAKE: AtomicBool = AtomicBool::new(false);

fn f(a: &AtomicU32) -> f32 { f32::from_bits(a.load(Ordering::Relaxed)) }
fn db_to_lin(db: f32) -> f32 { 10f32.powf(db / 20.0) }

/// Background playback is on (link.rs decides what that means for Spotify).
pub fn background() -> bool { BG.load(Ordering::Relaxed) }
/// Spotify's session volume (0..1) while it plays in the background.
pub fn bg_level() -> f32 { f(&BG_LEVEL).clamp(0.0, 1.0) }
/// A key changed something link.rs should look at now.
pub fn wake() -> bool { WAKE.load(Ordering::Relaxed) }
pub fn clear_wake() { WAKE.store(false, Ordering::Relaxed); }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key { vk: i32, ctrl: bool, shift: bool, alt: bool }

fn down(vk: i32) -> bool { unsafe { (GetAsyncKeyState(vk) as u16) & 0x8000 != 0 } }

impl Key {
    fn pressed(&self) -> bool {
        down(self.vk) && (!self.ctrl || down(0x11)) && (!self.shift || down(0x10)) && (!self.alt || down(0x12))
    }
}

/// `ctrl+f9`, `f9`, `shift+pageup` ... (already lowercase, no spaces: link.rs toml_value). None = not a key.
fn parse_key(spec: &str) -> Option<Key> {
    let mut k = Key { vk: 0, ctrl: false, shift: false, alt: false };
    for part in spec.split('+') {
        match part {
            "ctrl" | "control" | "strg" => k.ctrl = true,
            "shift" => k.shift = true,
            "alt" => k.alt = true,
            p => {
                if k.vk != 0 { return None; }
                k.vk = vk_of(p)?;
            }
        }
    }
    if k.vk == 0 { None } else { Some(k) }
}

fn vk_of(name: &str) -> Option<i32> {
    let b = name.as_bytes();
    if b.len() == 1 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) { return Some(b[0].to_ascii_uppercase() as i32); }
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<i32>().ok()) {
        return if (1..=24).contains(&n) { Some(0x6F + n) } else { None };
    }
    if let Some(n) = name.strip_prefix("numpad").and_then(|n| n.parse::<i32>().ok()) {
        return if (0..=9).contains(&n) { Some(0x60 + n) } else { None };
    }
    Some(match name {
        "numpadmultiply" => 0x6A, "numpadadd" => 0x6B, "numpadsubtract" => 0x6D, "numpaddivide" => 0x6F,
        "pageup" => 0x21, "pagedown" => 0x22, "end" => 0x23, "home" => 0x24,
        "left" => 0x25, "up" => 0x26, "right" => 0x27, "down" => 0x28,
        "insert" => 0x2D, "delete" => 0x2E, "pause" => 0x13, "scrolllock" => 0x91,
        "minus" => 0xBD, "plus" => 0xBB, "comma" => 0xBC, "period" => 0xBE,
        _ => return None,
    })
}

/// One key setting: Some(Some(key)) a key, Some(None) turned off, None = not set or not understood (the default).
fn key_setting(toml: &str, name: &str, default: &str) -> Option<Key> {
    match crate::link::toml_value(toml, name) {
        Some(v) if v == "off" || v == "none" || v == "false" => { log(&format!("keys: {name} = off")); None }
        Some(v) => match parse_key(&v) {
            Some(k) => Some(k),
            None => { log(&format!("keys: {name} = {v} is not a key I know; the default {default} is used")); parse_key(default) }
        },
        None => parse_key(default),
    }
}

struct Cfg {
    toggle: Option<Key>,
    vol_down: Option<Key>,
    vol_up: Option<Key>,
    step: f32,
    beep: bool,
}

/// Starts the key thread (link.rs, at its start). `station_db` = what volume_db set (0 = none).
pub fn start(toml: &str, station_db: f32) {
    let toggle = key_setting(toml, "key_background", "ctrl+f9");
    let vol_down = key_setting(toml, "key_volume_down", "ctrl+f10");
    let vol_up = key_setting(toml, "key_volume_up", "ctrl+f11");
    let step = crate::link::toml_num(toml, "volume_step_db").map(|v| v as f32).filter(|v| (0.5..=10.0).contains(v)).unwrap_or(2.0);
    let beep = crate::link::toml_value(toml, "hotkey_beep").map_or(true, |v| v != "false" && v != "off");
    let bg_db = crate::link::toml_num(toml, "background_volume_db").map(|v| v as f32).unwrap_or(-10.0).clamp(BG_DB.0, BG_DB.1);
    BG_LEVEL_DB.store(bg_db.to_bits(), Ordering::Relaxed);
    BG_LEVEL.store(db_to_lin(bg_db).to_bits(), Ordering::Relaxed);
    STATION_LEVEL_DB.store(station_db.to_bits(), Ordering::Relaxed);
    let on = crate::link::toml_value(toml, "background_on_start").map_or(false, |v| v == "true" || v == "on");
    BG.store(on, Ordering::Relaxed);
    if toggle.is_none() && vol_down.is_none() && vol_up.is_none() && !on { return; } // nothing to poll for
    let name = |k: Option<Key>| k.map_or("off".to_string(), |k| format!("vk {:#x}{}{}{}", k.vk, if k.ctrl { " +ctrl" } else { "" },
        if k.shift { " +shift" } else { "" }, if k.alt { " +alt" } else { "" }));
    log(&format!("keys: background playback {} ({}), volume down ({}), up ({}), step {step} dB; background level {bg_db:+.0} dB; beep {}",
        if on { "on at start" } else { "off at start" }, name(toggle), name(vol_down), name(vol_up), if beep { "on" } else { "off" }));
    let mut t = match THREAD.lock() { Ok(t) => t, Err(_) => return };
    // an unload has begun (vi_link_stop): nothing new starts (checked under the lock stop() takes)
    if t.is_some() || crate::QUIT.load(Ordering::SeqCst) { return; }
    STOP.store(false, Ordering::SeqCst);
    let cfg = Cfg { toggle, vol_down, vol_up, step, beep };
    match std::thread::Builder::new().name("vi_radio keys".into()).spawn(move || run(cfg)) {
        Ok(h) => { *t = Some(h); }
        Err(e) => log(&format!("keys: thread spawn failed: {e}")),
    }
}

/// Stop the thread and wait for it (up to 5 s). true = gone.
pub fn stop() -> bool {
    STOP.store(true, Ordering::SeqCst);
    let h = match THREAD.lock() { Ok(mut t) => t.take(), Err(_) => return false };
    let Some(h) = h else { return true };
    use std::os::windows::io::AsRawHandle;
    if unsafe { WaitForSingleObject(h.as_raw_handle() as _, 5000) } != WAIT_OBJECT_0 {
        log("keys: thread did not stop within 5 s");
        if let Ok(mut t) = THREAD.lock() { *t = Some(h); }
        return false;
    }
    let _ = h.join();
    true
}

/// A short tone on the default output (not through the game), so a key press is heard even without a screen cue.
/// Blocks for `ms`: this thread only polls keys, nothing waits on it.
fn tone(cfg: &Cfg, hz: u32, ms: u32) {
    if cfg.beep { unsafe { Beep(hz, ms); } }
}

/// Pitch for a level inside its range: 500 Hz (lowest) to 1300 Hz (highest).
fn pitch(v: f32, range: (f32, f32)) -> u32 { (500.0 + 800.0 * ((v - range.0) / (range.1 - range.0)).clamp(0.0, 1.0)) as u32 }

fn toggle_background(cfg: &Cfg) {
    let on = !BG.load(Ordering::SeqCst);
    BG.store(on, Ordering::SeqCst);
    WAKE.store(true, Ordering::SeqCst);
    log(&format!("keys: background playback {}", if on { "on: Spotify plays on the PC while the station is not playing" } else { "off" }));
    if on { tone(cfg, 880, 70); tone(cfg, 1320, 90); } else { tone(cfg, 880, 70); tone(cfg, 440, 90); }
}

fn change_volume(cfg: &Cfg, up: bool) {
    let step = if up { cfg.step } else { -cfg.step };
    if crate::link::want_now() {
        // the station plays: its gain, the same as volume_db
        let db = (f(&STATION_LEVEL_DB) + step).clamp(STATION_DB_RANGE.0, STATION_DB_RANGE.1);
        STATION_LEVEL_DB.store(db.to_bits(), Ordering::Relaxed);
        crate::inject::set_volume_db(db);
        log(&format!("keys: station volume {db:+.1} dB"));
        tone(cfg, pitch(db, STATION_DB_RANGE), 40);
    } else {
        let db = (f(&BG_LEVEL_DB) + step).clamp(BG_DB.0, BG_DB.1);
        BG_LEVEL_DB.store(db.to_bits(), Ordering::Relaxed);
        BG_LEVEL.store(db_to_lin(db).to_bits(), Ordering::Relaxed);
        WAKE.store(true, Ordering::SeqCst);
        log(&format!("keys: background volume {db:+.1} dB"));
        tone(cfg, pitch(db, BG_DB), 40);
    }
}

fn run(cfg: Cfg) {
    let now = |k: Option<Key>| k.map_or(false, |k| k.pressed());
    // the first reading is the baseline: a key already held at start is not a press
    let mut prev = [now(cfg.toggle), now(cfg.vol_down), now(cfg.vol_up)];
    let mut repeat: [Option<Instant>; 2] = [None, None];
    while !STOP.load(Ordering::SeqCst) {
        let cur = [now(cfg.toggle), now(cfg.vol_down), now(cfg.vol_up)];
        let front = crate::pad::game_in_front();
        if front {
            if cur[0] && !prev[0] { toggle_background(&cfg); }
            for i in 0..2 {
                if cur[i + 1] {
                    if !prev[i + 1] {
                        change_volume(&cfg, i == 1);
                        repeat[i] = Some(Instant::now() + REPEAT_FIRST);
                    } else if repeat[i].map_or(false, |t| Instant::now() >= t) {
                        change_volume(&cfg, i == 1);
                        repeat[i] = Some(Instant::now() + REPEAT_EVERY);
                    }
                } else {
                    repeat[i] = None;
                }
            }
        }
        // after the actions (a tone takes a moment): the keys as they are now, so a key held through one is no new press
        prev = [now(cfg.toggle), now(cfg.vol_down), now(cfg.vol_up)];
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_parse() {
        assert_eq!(parse_key("f9"), Some(Key { vk: 0x78, ctrl: false, shift: false, alt: false }));
        assert_eq!(parse_key("ctrl+f10"), Some(Key { vk: 0x79, ctrl: true, shift: false, alt: false }));
        assert_eq!(parse_key("ctrl+shift+k"), Some(Key { vk: 0x4B, ctrl: true, shift: true, alt: false }));
        assert_eq!(parse_key("numpadadd").map(|k| k.vk), Some(0x6B));
        assert_eq!(parse_key("pageup").map(|k| k.vk), Some(0x21));
        assert_eq!(parse_key("ctrl"), None);
        assert_eq!(parse_key("f25"), None);
        assert_eq!(parse_key("a+b"), None);
        assert_eq!(parse_key("banana"), None);
    }
}
