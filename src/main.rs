// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 3zra1

//! waytask - TinyTask-style macro recorder/player for Linux (Wayland and X11).
//!
//! Recording reads raw events from /dev/input/event* (evdev); playback injects them through
//! /dev/uinput. Hotkeys are read from the same raw stream, so they work without window focus.
//! The window (src/gui.rs) is an optional cargo feature; without it this is a tiny headless
//! program controlled by hotkeys.

use anyhow::{bail, Context, Result};
use evdev::{
    uinput::{VirtualDevice, VirtualDeviceBuilder},
    AttributeSet, Device, EventType, InputEvent, Key, RelativeAxisType,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(feature = "gui")]
mod gui;

// ---- linux input constants -------------------------------------------------
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const SYN_REPORT: u16 = 0;
const KEY_ESC: u16 = 1;
const KEY_R: u16 = 19;
const KEY_P: u16 = 25;
const BTN_LEFT: u16 = 0x110;
const CTRL: [u16; 2] = [29, 97];
const SHIFT: [u16; 2] = [42, 54];
const ALT: [u16; 2] = [56, 100];
const META: [u16; 2] = [125, 126];
// REL_X, REL_Y, REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES
const REL_CODES: [u16; 6] = [0, 1, 6, 8, 11, 12];
const VDEV_NAME: &str = "waytask virtual input";
const MAX_GAP_US: u64 = 600_000_000; // longest pause kept inside a macro (10 min)
const MAX_MACRO_BYTES: u64 = 64 * 1024 * 1024;

type Ev = (u16, u16, i32); // (type, code, value)
type Wake = Arc<dyn Fn() + Send + Sync>;

const HELP: &str = "\
waytask - macro recorder/player for Linux (Wayland and X11)

USAGE: waytask [OPTIONS]

  -f, --file PATH   macro file to use (default: ~/.config/waytask/macro.json)
  -l, --loops N     play N times (0 = forever)
  -s, --speed X     playback speed multiplier (default 1.0)
      --no-gui      run without a window (hotkeys + desktop notifications)
  -h, --help        show this help
  -V, --version     show the version

Default hotkeys: Ctrl+Shift+Alt+R record/stop, Ctrl+Shift+Alt+P play/stop.
Change them in the window or in ~/.config/waytask/config.json.
";

// ---- data ------------------------------------------------------------------
#[derive(Serialize, Deserialize, Clone)]
struct Frame {
    t: u64,     // microseconds since the start of the macro
    e: Vec<Ev>, // events sharing one SYN_REPORT
}

#[derive(Deserialize)]
struct Macro {
    #[allow(dead_code)]
    version: u32,
    frames: Vec<Frame>,
}

#[derive(Serialize)]
struct MacroRef<'a> {
    version: u32,
    frames: &'a [Frame],
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Record,
    Play,
}
impl Action {
    fn other(self) -> Action {
        match self {
            Action::Record => Action::Play,
            Action::Play => Action::Record,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Action::Record => "Record / stop",
            Action::Play => "Play / stop",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
struct Bind {
    ctrl: bool,
    shift: bool,
    alt: bool,
    meta: bool,
    key: u16,
}

fn any_held(held: &HashSet<u16>, group: &[u16; 2]) -> bool {
    group.iter().any(|c| held.contains(c))
}

fn key_name(c: u16) -> String {
    format!("{:?}", Key::new(c)).trim_start_matches("KEY_").to_string()
}

impl Bind {
    fn from_held(held: &HashSet<u16>, key: u16) -> Self {
        Bind {
            ctrl: any_held(held, &CTRL),
            shift: any_held(held, &SHIFT),
            alt: any_held(held, &ALT),
            meta: any_held(held, &META),
            key,
        }
    }
    /// exact match: the key plus exactly these modifiers
    fn hit(&self, held: &HashSet<u16>, key: u16) -> bool {
        *self == Bind::from_held(held, key)
    }
    fn label(&self) -> String {
        let mut p: Vec<String> = Vec::new();
        if self.ctrl { p.push("Ctrl".into()); }
        if self.shift { p.push("Shift".into()); }
        if self.alt { p.push("Alt".into()); }
        if self.meta { p.push("Super".into()); }
        p.push(key_name(self.key));
        p.join("+")
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
struct Binds {
    record: Bind,
    play: Bind,
}
impl Default for Binds {
    fn default() -> Self {
        let b = |key| Bind { ctrl: true, shift: true, alt: true, meta: false, key };
        Binds { record: b(KEY_R), play: b(KEY_P) }
    }
}
impl Binds {
    fn get(&self, a: Action) -> Bind {
        match a {
            Action::Record => self.record,
            Action::Play => self.play,
        }
    }
    fn set(&mut self, a: Action, b: Bind) {
        match a {
            Action::Record => self.record = b,
            Action::Play => self.play = b,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Config {
    binds: Binds,
    loops: u32, // used when `infinite` is off
    infinite: bool,
    speed: f64,
    gap_ms: u64,        // pause between loops
    gui_delay_s: u64,   // countdown when Play is started from the window
    anchor: bool,       // start every record/play with the cursor slammed to the top-left corner
    mouse_scale: f64,   // multiplier for relative mouse movement on playback
    stop_on_input: bool, // stop playback when you press a key yourself
    macro_file: String,
}
impl Default for Config {
    fn default() -> Self {
        Config {
            binds: Binds::default(),
            loops: 1,
            infinite: false,
            speed: 1.0,
            gap_ms: 50,
            gui_delay_s: 3,
            anchor: true,
            mouse_scale: 1.0,
            stop_on_input: false,
            macro_file: cfg_dir().join("macro.json").to_string_lossy().into_owned(),
        }
    }
}
impl Config {
    fn clamp(&mut self) {
        self.loops = self.loops.clamp(1, 1_000_000);
        self.speed = if self.speed.is_finite() { self.speed.clamp(0.1, 10.0) } else { 1.0 };
        self.mouse_scale =
            if self.mouse_scale.is_finite() { self.mouse_scale.clamp(0.1, 5.0) } else { 1.0 };
        self.gap_ms = self.gap_ms.min(600_000);
        self.gui_delay_s = self.gui_delay_s.min(60);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Idle,
    Recording,
    Playing,
}

struct Shared {
    cfg: Config,
    frames: Arc<Vec<Frame>>,
    status: Status,
    iter: u32,
    capture: Option<Action>,
    msg: String,
}

enum Cmd {
    ToggleRecord,
    TogglePlay,
}
enum Msg {
    Input(u64, Vec<Ev>), // (kernel timestamp in microseconds, events of one SYN frame)
    Cmd(Cmd),
}

// ---- files -----------------------------------------------------------------
fn cfg_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("waytask")
}

/// Atomic, owner-only write (macros contain everything you typed).
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// Returns the config and, if the file was corrupt, a note explaining what happened.
fn load_config() -> (Config, Option<String>) {
    let p = cfg_dir().join("config.json");
    match fs::read(&p) {
        Err(_) => (Config::default(), None),
        Ok(b) => match serde_json::from_slice::<Config>(&b) {
            Ok(mut c) => {
                c.clamp();
                (c, None)
            }
            Err(e) => {
                let _ = fs::rename(&p, p.with_extension("json.bad"));
                (
                    Config::default(),
                    Some(format!("config.json was invalid ({e}); kept as config.json.bad")),
                )
            }
        },
    }
}

fn save_config(c: &Config) -> Result<()> {
    write_private(&cfg_dir().join("config.json"), &serde_json::to_vec_pretty(c)?)?;
    Ok(())
}

fn save_macro(frames: &[Frame], path: &str) -> Result<()> {
    let bytes = serde_json::to_vec(&MacroRef { version: 2, frames })?;
    write_private(Path::new(path), &bytes)?;
    Ok(())
}

/// Drop anything the virtual device can't safely replay, keep time monotonic,
/// cap pauses, and start the clock at 0. Returns (frames, number of dropped events).
fn sanitize(frames: Vec<Frame>) -> (Vec<Frame>, usize) {
    let mut out = Vec::with_capacity(frames.len());
    let mut dropped = 0usize;
    let mut prev: Option<u64> = None;
    let mut t_new = 0u64;
    for f in frames {
        let mut e = Vec::with_capacity(f.e.len());
        for (ty, code, val) in f.e {
            match ty {
                EV_KEY if key_ok(code) && (val == 0 || val == 1) => e.push((ty, code, val)),
                EV_REL if REL_CODES.contains(&code) => e.push((ty, code, val.clamp(-20_000, 20_000))),
                _ => dropped += 1,
            }
        }
        if e.is_empty() {
            continue;
        }
        if let Some(p) = prev {
            t_new += f.t.saturating_sub(p).min(MAX_GAP_US);
        }
        prev = Some(prev.map_or(f.t, |p| p.max(f.t)));
        out.push(Frame { t: t_new, e });
    }
    (out, dropped)
}

fn load_macro(path: &str) -> Result<(Vec<Frame>, usize)> {
    if fs::metadata(path)?.len() > MAX_MACRO_BYTES {
        bail!("macro file is larger than 64 MB");
    }
    let m: Macro = serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("bad macro file {path}"))?;
    Ok(sanitize(m.frames))
}

// ---- helpers ---------------------------------------------------------------
fn is_mod(c: u16) -> bool {
    CTRL.contains(&c) || SHIFT.contains(&c) || ALT.contains(&c) || META.contains(&c)
}

/// keyboard keys, media/special keys and the eight mouse buttons
fn key_ok(c: u16) -> bool {
    (1..=248).contains(&c) || (0x110..=0x117).contains(&c) || (0x160..=0x2ff).contains(&c)
}

fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64)
}

/// The ONE place that builds an InputEvent. evdev 0.12 takes an `EventType`.
/// If the compiler says it wants a plain u16 instead, use `InputEvent::new(ty, code, val)`.
fn mk_event(ty: u16, code: u16, val: i32) -> InputEvent {
    InputEvent::new(EventType(ty), code, val)
}

fn wait_until(deadline: Instant, stop: &AtomicBool) -> bool {
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
}

fn notify(msg: &str) {
    let msg = msg.to_string();
    thread::spawn(move || {
        let _ = Command::new("notify-send")
            .args(["-a", "waytask", "-t", "1500", "WayTask", &msg])
            .status();
    });
}

/// Update the status line everywhere: shared state, stderr, desktop popup (headless), window.
fn announce(shared: &Mutex<Shared>, wake: &Wake, headless: bool, m: &str) {
    shared.lock().unwrap().msg = m.to_string();
    eprintln!("[waytask] {m}");
    if headless {
        notify(m);
    }
    wake();
}

/// Slam the cursor into the top-left corner so mouse paths always start from a known point.
fn slam_to_corner(vdev: &Mutex<VirtualDevice>) {
    for _ in 0..40 {
        let _ = vdev
            .lock()
            .unwrap()
            .emit(&[mk_event(EV_REL, 0, -1000), mk_event(EV_REL, 1, -1000)]);
        thread::sleep(Duration::from_millis(2));
    }
}

// ---- recording -------------------------------------------------------------
struct Recording {
    min_ts: u64, // ignore events older than this (e.g. while the cursor was being anchored)
    frames: Vec<Frame>,
    pressed: HashSet<u16>,
    press_idx: HashMap<u16, (usize, u64)>, // latest press of modifiers / left button: (frame, ts)
}

impl Recording {
    fn new(min_ts: u64) -> Self {
        Self { min_ts, frames: vec![], pressed: HashSet::new(), press_idx: HashMap::new() }
    }

    fn push(&mut self, ts: u64, evs: &[Ev]) {
        if ts < self.min_ts {
            return;
        }
        let mut keep = Vec::with_capacity(evs.len());
        for &(ty, code, val) in evs {
            if ty == EV_KEY {
                match val {
                    1 => {
                        self.pressed.insert(code);
                        if is_mod(code) || code == BTN_LEFT {
                            self.press_idx.insert(code, (self.frames.len(), ts));
                        }
                    }
                    // drop releases of keys that were already down when recording began
                    0 => {
                        if !self.pressed.remove(&code) {
                            continue;
                        }
                    }
                    _ => continue,
                }
            }
            keep.push((ty, code, val));
        }
        if !keep.is_empty() {
            self.frames.push(Frame { t: ts, e: keep });
        }
    }

    /// Cut off the stop gesture, release anything still held, start the clock at 0.
    /// `via_gui`: stopped with the Stop button, so cut the click on that button.
    /// Otherwise cut the modifiers of the stop hotkey, but only ones pressed in the last
    /// two seconds, so a modifier you held on purpose doesn't wipe the whole recording.
    fn finish(mut self, held: &HashSet<u16>, stop_ts: u64, via_gui: bool) -> Vec<Frame> {
        let len = self.frames.len();
        let cut = if via_gui {
            self.press_idx.get(&BTN_LEFT).map_or(len, |p| p.0)
        } else {
            held.iter()
                .filter(|c| is_mod(**c))
                .filter_map(|c| self.press_idx.get(c))
                .filter(|p| stop_ts.saturating_sub(p.1) <= 2_000_000)
                .map(|p| p.0)
                .min()
                .unwrap_or(len)
        };
        self.frames.truncate(cut);

        let mut down: HashSet<u16> = HashSet::new();
        for f in &self.frames {
            for &(ty, c, v) in &f.e {
                if ty == EV_KEY {
                    if v == 1 {
                        down.insert(c);
                    } else if v == 0 {
                        down.remove(&c);
                    }
                }
            }
        }
        if !down.is_empty() {
            let t = self.frames.last().map_or(0, |f| f.t) + 1000;
            self.frames.push(Frame { t, e: down.iter().map(|&c| (EV_KEY, c, 0)).collect() });
        }

        let base = self.frames.first().map_or(0, |f| f.t);
        for f in &mut self.frames {
            f.t -= base;
        }
        self.frames
    }
}

// ---- devices (with hotplug) ------------------------------------------------
/// keyboards (incl. function-key rows like Touch Bar daemons expose) and mice
fn wants(dev: &Device) -> bool {
    let kb = dev.supported_keys().map_or(false, |k| {
        k.contains(Key::KEY_A) || k.contains(Key::KEY_F1) || k.contains(Key::KEY_VOLUMEUP)
    });
    let mouse = dev
        .supported_relative_axes()
        .map_or(false, |r| r.contains(RelativeAxisType::REL_X));
    kb || mouse
}

fn spawn_reader(
    mut dev: Device,
    path: PathBuf,
    tx: mpsc::Sender<Msg>,
    known: Arc<Mutex<HashSet<PathBuf>>>,
) {
    thread::spawn(move || {
        let mut cur: Vec<Ev> = Vec::new();
        'outer: loop {
            let events = match dev.fetch_events() {
                Ok(it) => it,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break, // device unplugged
            };
            for ev in events {
                let (ty, code, val) = (ev.event_type().0, ev.code(), ev.value());
                match ty {
                    EV_SYN if code == SYN_REPORT => {
                        if !cur.is_empty() {
                            // use the kernel's timestamp, not the time we got around to reading
                            let ts = ev
                                .timestamp()
                                .duration_since(UNIX_EPOCH)
                                .map_or_else(|_| now_us(), |d| d.as_micros() as u64);
                            if tx.send(Msg::Input(ts, std::mem::take(&mut cur))).is_err() {
                                break 'outer;
                            }
                        }
                    }
                    EV_KEY if val != 2 && key_ok(code) => cur.push((ty, code, val)),
                    EV_REL if REL_CODES.contains(&code) => cur.push((ty, code, val)),
                    _ => {}
                }
            }
        }
        known.lock().unwrap().remove(&path); // let the scanner pick it up again if it returns
    });
}

/// Open any new keyboard/mouse. Returns how many were added.
fn scan(tx: &mpsc::Sender<Msg>, known: &Arc<Mutex<HashSet<PathBuf>>>) -> usize {
    let Ok(rd) = fs::read_dir("/dev/input") else { return 0 };
    let present: HashSet<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("event"))
        })
        .collect();
    let mut k = known.lock().unwrap();
    k.retain(|p| present.contains(p)); // node numbers get reused by other devices
    let mut added = 0;
    for p in present {
        if k.contains(&p) {
            continue;
        }
        match Device::open(&p) {
            Err(_) => {} // not readable (yet): try again on the next scan
            Ok(dev) => {
                k.insert(p.clone());
                let name = dev.name().unwrap_or("?").to_string();
                if name.starts_with(VDEV_NAME) || !wants(&dev) {
                    continue;
                }
                eprintln!("watching {}  ({name})", p.display());
                spawn_reader(dev, p, tx.clone(), known.clone());
                added += 1;
            }
        }
    }
    added
}

// ---- playback --------------------------------------------------------------
fn make_vdev() -> Result<VirtualDevice> {
    let mut keys = AttributeSet::<Key>::new();
    for c in (1u16..=248).chain(0x110..=0x117).chain(0x160..=0x2ff) {
        keys.insert(Key::new(c));
    }
    let mut rel = AttributeSet::<RelativeAxisType>::new();
    for c in REL_CODES {
        rel.insert(RelativeAxisType(c));
    }
    VirtualDeviceBuilder::new()
        .context("cannot open /dev/uinput (kernel option / udev rule missing? see README)")?
        .name(VDEV_NAME)
        .with_keys(&keys)?
        .with_relative_axes(&rel)?
        .build()
        .context("cannot create the virtual input device")
}

struct PlayArgs {
    shared: Arc<Mutex<Shared>>,
    vdev: Arc<Mutex<VirtualDevice>>,
    frames: Arc<Vec<Frame>>,
    loops: u32, // 0 = infinite
    speed: f64,
    gap_ms: u64,
    delay: Duration,
    scale: f64,
    anchor: bool,
    stop: Arc<AtomicBool>,
    wake: Wake,
    headless: bool,
}

fn play(a: PlayArgs) {
    let mut down: HashSet<u16> = HashSet::new();
    let mut done = 0u32;
    let mut err: Option<String> = None;

    if wait_until(Instant::now() + a.delay + Duration::from_millis(150), &a.stop) {
        'run: loop {
            a.shared.lock().unwrap().iter = done + 1;
            (a.wake)();
            if a.anchor {
                slam_to_corner(&a.vdev);
                if !wait_until(Instant::now() + Duration::from_millis(30), &a.stop) {
                    break;
                }
            }
            let t0 = Instant::now();
            let mut acc = [0.0f64; 2];
            for f in a.frames.iter() {
                let due = t0 + Duration::from_micros((f.t as f64 / a.speed) as u64);
                if !wait_until(due, &a.stop) {
                    break 'run;
                }
                let mut batch = Vec::with_capacity(f.e.len());
                for &(ty, code, val) in &f.e {
                    if ty == EV_KEY {
                        if val == 1 {
                            down.insert(code);
                        } else if val == 0 {
                            down.remove(&code);
                        }
                    }
                    if ty == EV_REL && code < 2 && a.scale != 1.0 {
                        // scale mouse movement, carrying the fraction so nothing is lost
                        let i = code as usize;
                        acc[i] += val as f64 * a.scale;
                        let v = acc[i].trunc();
                        acc[i] -= v;
                        if v != 0.0 {
                            batch.push(mk_event(ty, code, v as i32));
                        }
                    } else {
                        batch.push(mk_event(ty, code, val));
                    }
                }
                if batch.is_empty() {
                    continue;
                }
                // emit() appends the SYN_REPORT for us
                if let Err(e) = a.vdev.lock().unwrap().emit(&batch) {
                    err = Some(e.to_string());
                    break 'run;
                }
            }
            done += 1;
            if a.loops != 0 && done >= a.loops {
                break;
            }
            if !wait_until(Instant::now() + Duration::from_millis(a.gap_ms), &a.stop) {
                break;
            }
        }
    }

    // never leave a key stuck down
    if !down.is_empty() {
        let ups: Vec<InputEvent> = down.iter().map(|&c| mk_event(EV_KEY, c, 0)).collect();
        let _ = a.vdev.lock().unwrap().emit(&ups);
    }
    let stopped = a.stop.load(Ordering::SeqCst);
    let m = match err {
        Some(e) => format!("Playback failed: {e}"),
        None if stopped => "Playback stopped".to_string(),
        None => "Playback finished".to_string(),
    };
    a.shared.lock().unwrap().status = Status::Idle;
    announce(&a.shared, &a.wake, a.headless, &m);
}

// ---- engine (input thread) -------------------------------------------------
struct Engine {
    shared: Arc<Mutex<Shared>>,
    vdev: Arc<Mutex<VirtualDevice>>,
    wake: Wake,
    headless: bool,
    held: HashSet<u16>,
    rec: Option<Recording>,
    pending_play: Option<(Duration, Instant)>, // (start delay, give-up deadline)
    stop: Arc<AtomicBool>,
}

impl Engine {
    fn new(shared: Arc<Mutex<Shared>>, vdev: Arc<Mutex<VirtualDevice>>, wake: Wake, headless: bool) -> Self {
        Engine {
            shared,
            vdev,
            wake,
            headless,
            held: HashSet::new(),
            rec: None,
            pending_play: None,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    fn run(mut self, rx: mpsc::Receiver<Msg>) {
        loop {
            // only wake up on a timer while a playback start is waiting on modifier keys
            let msg = if self.pending_play.is_some() {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(m) => Some(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(_) => break,
                }
            } else {
                match rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => break,
                }
            };
            match msg {
                Some(Msg::Input(ts, evs)) => self.on_input(ts, evs),
                Some(Msg::Cmd(Cmd::ToggleRecord)) => self.toggle_record(0, true),
                Some(Msg::Cmd(Cmd::TogglePlay)) => self.toggle_play(true),
                None => {}
            }
            self.maybe_start_play();
        }
    }

    fn say(&self, m: &str) {
        announce(&self.shared, &self.wake, self.headless, m);
    }

    fn on_input(&mut self, ts: u64, evs: Vec<Ev>) {
        let mut downs: Vec<u16> = Vec::new();
        for &(ty, code, val) in &evs {
            if ty != EV_KEY {
                continue;
            }
            match val {
                1 => {
                    self.held.insert(code);
                    downs.push(code);
                }
                0 => {
                    self.held.remove(&code);
                }
                _ => {}
            }
        }

        let (action, status, stop_on_input) = {
            let mut s = self.shared.lock().unwrap();
            // keybind capture: the next non-modifier keyboard key becomes the new bind
            if let Some(act) = s.capture {
                if let Some(&k) = downs.iter().find(|&&c| !is_mod(c) && c < 0x100) {
                    s.capture = None;
                    if k == KEY_ESC {
                        s.msg = "Cancelled".into();
                    } else {
                        let b = Bind::from_held(&self.held, k);
                        if b == s.cfg.binds.get(act.other()) {
                            s.msg = "That combo is already used by the other action".into();
                        } else {
                            s.cfg.binds.set(act, b);
                            s.msg = format!("{} set to {}", act.name(), b.label());
                        }
                    }
                    (self.wake)();
                }
                return;
            }
            let mut action = None;
            for &k in &downs {
                if s.cfg.binds.record.hit(&self.held, k) {
                    action = Some(Action::Record);
                } else if s.cfg.binds.play.hit(&self.held, k) {
                    action = Some(Action::Play);
                }
            }
            (action, s.status, s.cfg.stop_on_input)
        };

        match action {
            Some(Action::Record) => self.toggle_record(ts, false),
            Some(Action::Play) => self.toggle_play(false),
            None => {
                if status == Status::Playing && stop_on_input && !downs.is_empty() {
                    self.stop.store(true, Ordering::SeqCst);
                    self.say("Stopping: you pressed a key");
                } else if let Some(r) = self.rec.as_mut() {
                    r.push(ts, &evs);
                }
            }
        }
    }

    fn toggle_record(&mut self, ts: u64, via_gui: bool) {
        let status = self.shared.lock().unwrap().status;
        match status {
            Status::Playing => self.say("Stop playback first"),
            Status::Idle => {
                let anchor = self.shared.lock().unwrap().cfg.anchor;
                let mut min_ts = 0;
                if anchor {
                    slam_to_corner(&self.vdev);
                    thread::sleep(Duration::from_millis(100));
                    min_ts = now_us();
                }
                self.rec = Some(Recording::new(min_ts));
                self.shared.lock().unwrap().status = Status::Recording;
                self.say("Recording...");
            }
            Status::Recording => {
                let frames = self
                    .rec
                    .take()
                    .map(|r| r.finish(&self.held, ts, via_gui))
                    .unwrap_or_default();
                let msg = {
                    let mut s = self.shared.lock().unwrap();
                    s.status = Status::Idle;
                    if frames.is_empty() {
                        "Nothing recorded".to_string()
                    } else {
                        let n = frames.len();
                        s.frames = Arc::new(frames);
                        match save_macro(&s.frames, &s.cfg.macro_file) {
                            Ok(()) => format!("Recorded {n} frames, saved to {}", s.cfg.macro_file),
                            Err(e) => format!("Recorded {n} frames (save failed: {e})"),
                        }
                    }
                };
                self.say(&msg);
            }
        }
    }

    fn toggle_play(&mut self, from_gui: bool) {
        let (status, empty, delay) = {
            let s = self.shared.lock().unwrap();
            (s.status, s.frames.is_empty(), s.cfg.gui_delay_s)
        };
        match status {
            Status::Playing => {
                self.stop.store(true, Ordering::SeqCst);
                self.pending_play = None;
                self.say("Stopping...");
            }
            Status::Recording => self.say("Stop recording first"),
            Status::Idle => {
                if empty {
                    self.say("No macro yet - record one first");
                } else {
                    let d = if from_gui { Duration::from_secs(delay) } else { Duration::ZERO };
                    self.pending_play = Some((d, Instant::now() + Duration::from_secs(5)));
                }
            }
        }
    }

    /// Start a queued playback once the hotkey's modifiers have been released, so they
    /// don't mix into the macro. Gives up after 5 s if a modifier stays held.
    fn maybe_start_play(&mut self) {
        let Some((delay, deadline)) = self.pending_play else { return };
        if self.held.iter().any(|&c| is_mod(c)) {
            if Instant::now() > deadline {
                self.pending_play = None;
                self.say("Release Ctrl/Shift/Alt/Super to start playback");
            }
            return;
        }
        self.pending_play = None;
        let args = {
            let mut s = self.shared.lock().unwrap();
            s.status = Status::Playing;
            s.iter = 0;
            self.stop.store(false, Ordering::SeqCst);
            PlayArgs {
                shared: self.shared.clone(),
                vdev: self.vdev.clone(),
                frames: s.frames.clone(),
                loops: if s.cfg.infinite { 0 } else { s.cfg.loops.max(1) },
                speed: s.cfg.speed.max(0.01),
                gap_ms: s.cfg.gap_ms,
                delay,
                scale: s.cfg.mouse_scale,
                anchor: s.cfg.anchor,
                stop: self.stop.clone(),
                wake: self.wake.clone(),
                headless: self.headless,
            }
        };
        self.say("Playing...");
        thread::spawn(move || play(args));
    }
}

// ---- startup ---------------------------------------------------------------
struct Opts {
    no_gui: bool,
    file: Option<String>,
    loops: Option<u32>,
    speed: Option<f64>,
}

fn parse_args() -> Result<Opts> {
    let mut o = Opts { no_gui: false, file: None, loops: None, speed: None };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("waytask {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--no-gui" => o.no_gui = true,
            "-f" | "--file" => o.file = Some(it.next().context("--file needs a path")?),
            "-l" | "--loops" => {
                o.loops = Some(it.next().context("--loops needs a number (0 = forever)")?.parse()?)
            }
            "-s" | "--speed" => {
                o.speed = Some(it.next().context("--speed needs a number")?.parse()?)
            }
            other => bail!("unknown option {other} (try --help)"),
        }
    }
    Ok(o)
}

/// Only one WayTask at a time, otherwise both would react to every hotkey.
fn single_instance() -> Result<fs::File> {
    use std::os::fd::AsRawFd;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let f = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join("waytask.lock"))
        .context("cannot create the lock file")?;
    // SAFETY: plain flock(2) call on a file descriptor we own
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("WayTask is already running");
    }
    Ok(f)
}

fn main() -> Result<()> {
    let opts = parse_args()?;
    let _lock = single_instance()?;

    let (mut cfg, note) = load_config();
    if let Some(f) = opts.file.clone() {
        cfg.macro_file = f;
    }
    if let Some(l) = opts.loops {
        cfg.infinite = l == 0;
        cfg.loops = l;
    }
    if let Some(s) = opts.speed {
        cfg.speed = s;
    }
    cfg.clamp();

    let (tx, rx) = mpsc::channel::<Msg>();
    let known: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    if scan(&tx, &known) == 0 {
        bail!("no readable keyboard/mouse in /dev/input - are you in the `input` group? (see README)");
    }
    {
        // hotplug: look for new keyboards/mice every two seconds
        let (tx, known) = (tx.clone(), known.clone());
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(2));
            scan(&tx, &known);
        });
    }

    let vdev = Arc::new(Mutex::new(make_vdev()?));
    thread::sleep(Duration::from_millis(500)); // let the compositor notice the new device

    let mut msg = note.unwrap_or_else(|| "Ready".to_string());
    let frames = match load_macro(&cfg.macro_file) {
        Ok((f, dropped)) => {
            if dropped > 0 {
                msg = format!("Loaded macro; ignored {dropped} unsupported events");
            }
            f
        }
        Err(_) => Vec::new(),
    };
    let banner = format!(
        "WayTask: record = {}, play = {}",
        cfg.binds.record.label(),
        cfg.binds.play.label()
    );
    let shared = Arc::new(Mutex::new(Shared {
        cfg,
        frames: Arc::new(frames),
        status: Status::Idle,
        iter: 0,
        capture: None,
        msg,
    }));

    #[cfg(feature = "gui")]
    {
        if !opts.no_gui {
            return gui::run(shared, tx, rx, vdev);
        }
    }

    eprintln!("{banner}  (no window; Ctrl+C to quit)");
    let _keep_alive = tx; // keep the channel open
    Engine::new(shared, vdev, Arc::new(|| {}), true).run(rx);
    Ok(())
}

// ---- tests -----------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_drops_bad_events_and_caps_gaps() {
        let f = vec![
            Frame { t: 5_000_000, e: vec![(EV_KEY, 30, 1), (EV_KEY, 30, 5), (0x03, 0, 1)] },
            Frame { t: 9_999_000_000_000, e: vec![(EV_KEY, 30, 0)] },
        ];
        let (out, dropped) = sanitize(f);
        assert_eq!(dropped, 2);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].t, 0);
        assert_eq!(out[1].t, MAX_GAP_US);
    }

    #[test]
    fn bind_matching_is_exact() {
        let b = Bind { ctrl: true, shift: false, alt: false, meta: false, key: KEY_R };
        let mut held: HashSet<u16> = [29u16].into_iter().collect();
        assert!(b.hit(&held, KEY_R));
        held.insert(42); // extra Shift
        assert!(!b.hit(&held, KEY_R));
    }

    #[test]
    fn finish_trims_stop_chord() {
        let mut r = Recording::new(0);
        r.push(1_000_000, &[(EV_KEY, 30, 1)]); // A down
        r.push(1_050_000, &[(EV_KEY, 30, 0)]); // A up
        r.push(3_000_000, &[(EV_KEY, 29, 1)]); // Ctrl down: start of the stop chord
        let held: HashSet<u16> = [29u16].into_iter().collect();
        let out = r.finish(&held, 3_100_000, false);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].t, 0);
    }

    #[test]
    fn finish_keeps_a_long_held_modifier() {
        let mut r = Recording::new(0);
        r.push(1_000_000, &[(EV_KEY, 29, 1)]); // Ctrl held on purpose
        r.push(1_100_000, &[(EV_KEY, 46, 1)]); // C down
        r.push(1_150_000, &[(EV_KEY, 46, 0)]);
        let held: HashSet<u16> = [29u16].into_iter().collect();
        let out = r.finish(&held, 9_000_000, false); // stop chord 8 s later
        assert_eq!(out.len(), 4); // 3 frames + the Ctrl release added at the end
    }
}
