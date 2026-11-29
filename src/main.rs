// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 3zra1
//! waytask — WayTask-style macro recorder/player with a GUI, for Linux (Gentoo / Wayland).
//!
//! Recording reads raw events from /dev/input/event* (evdev), playback injects them through
//! /dev/uinput, so it works on any Wayland compositor. Hotkeys are read from the same raw
//! stream, so they work even when the window is not focused.

use anyhow::{anyhow, bail, Context, Result};
use eframe::egui;
use evdev::{
    uinput::{VirtualDevice, VirtualDeviceBuilder},
    AttributeSet, Device, EventType, InputEvent, Key, RelativeAxisType,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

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

type Ev = (u16, u16, i32); // (type, code, value)

// ---- data ------------------------------------------------------------------
#[derive(Serialize, Deserialize, Clone)]
struct Frame {
    t: u64,       // microseconds since start of macro
    e: Vec<Ev>,   // events sharing one SYN_REPORT
}

#[derive(Serialize, Deserialize, Default)]
struct Macro {
    version: u32,
    frames: Vec<Frame>,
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
    loops: u32,        // used when `infinite` is off
    infinite: bool,
    speed: f64,
    gap_ms: u64,       // pause between loops
    gui_delay_s: u64,  // countdown when Play is started from the button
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
            macro_file: cfg_dir().join("macro.json").to_string_lossy().into_owned(),
        }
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
    Input(Instant, Vec<Ev>),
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

fn load_config() -> Config {
    fs::read(cfg_dir().join("config.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_config(c: &Config) -> Result<()> {
    fs::create_dir_all(cfg_dir())?;
    fs::write(cfg_dir().join("config.json"), serde_json::to_vec_pretty(c)?)?;
    Ok(())
}

fn save_macro(frames: &[Frame], path: &str) -> Result<()> {
    if let Some(dir) = std::path::Path::new(path).parent() {
        fs::create_dir_all(dir)?;
    }
    let m = Macro { version: 1, frames: frames.to_vec() };
    fs::write(path, serde_json::to_vec(&m)?)?;
    Ok(())
}

fn load_macro(path: &str) -> Result<Vec<Frame>> {
    let m: Macro = serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("bad macro file {path}"))?;
    Ok(m.frames)
}

// ---- helpers ---------------------------------------------------------------
fn is_mod(c: u16) -> bool {
    CTRL.contains(&c) || SHIFT.contains(&c) || ALT.contains(&c) || META.contains(&c)
}

fn key_ok(c: u16) -> bool {
    (1..=248).contains(&c) || (0x110..=0x117).contains(&c) // keyboard keys + mouse buttons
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

// ---- recording -------------------------------------------------------------
struct Recording {
    start: Instant,
    frames: Vec<Frame>,
    pressed: HashSet<u16>,
    press_idx: HashMap<u16, usize>, // frame index of the latest press of modifiers / left button
}

impl Recording {
    fn new(start: Instant) -> Self {
        Self { start, frames: vec![], pressed: HashSet::new(), press_idx: HashMap::new() }
    }

    fn push(&mut self, at: Instant, evs: &[Ev]) {
        let mut keep = Vec::with_capacity(evs.len());
        for &(ty, code, val) in evs {
            if ty == EV_KEY {
                match val {
                    1 => {
                        self.pressed.insert(code);
                        if is_mod(code) || code == BTN_LEFT {
                            self.press_idx.insert(code, self.frames.len());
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
            let t = at.duration_since(self.start).as_micros() as u64;
            self.frames.push(Frame { t, e: keep });
        }
    }

    /// Cut off the stop gesture, release anything still held, start the clock at 0.
    /// `via_gui`: stopped with the Stop button, so cut the click on that button.
    /// Otherwise: cut the modifiers of the stop hotkey.
    fn finish(mut self, held: &HashSet<u16>, via_gui: bool) -> Vec<Frame> {
        let cut = if via_gui {
            self.press_idx.get(&BTN_LEFT).copied().unwrap_or(self.frames.len())
        } else {
            held.iter()
                .filter(|c| is_mod(**c))
                .filter_map(|c| self.press_idx.get(c))
                .min()
                .copied()
                .unwrap_or(self.frames.len())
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

fn spawn_reader(mut dev: Device, tx: mpsc::Sender<Msg>) {
    thread::spawn(move || {
        let mut cur: Vec<Ev> = Vec::new();
        loop {
            let events = match dev.fetch_events() {
                Ok(it) => it,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => return, // device unplugged
            };
            for ev in events {
                let (ty, code, val) = (ev.event_type().0, ev.code(), ev.value());
                match ty {
                    EV_SYN if code == SYN_REPORT => {
                        if !cur.is_empty()
                            && tx.send(Msg::Input(Instant::now(), std::mem::take(&mut cur))).is_err()
                        {
                            return;
                        }
                    }
                    EV_KEY if val != 2 && key_ok(code) => cur.push((ty, code, val)),
                    EV_REL if REL_CODES.contains(&code) => cur.push((ty, code, val)),
                    _ => {}
                }
            }
        }
    });
}

// ---- playback --------------------------------------------------------------
fn make_vdev() -> Result<VirtualDevice> {
    let mut keys = AttributeSet::<Key>::new();
    for c in (1u16..=248).chain(0x110..=0x117) {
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

#[allow(clippy::too_many_arguments)]
fn play(
    shared: Arc<Mutex<Shared>>,
    vdev: Arc<Mutex<VirtualDevice>>,
    frames: Arc<Vec<Frame>>,
    loops: u32, // 0 = infinite
    speed: f64,
    gap_ms: u64,
    start_delay: Duration,
    stop: Arc<AtomicBool>,
    ctx: egui::Context,
) {
    let mut down: HashSet<u16> = HashSet::new();
    let mut done = 0u32;
    if wait_until(Instant::now() + start_delay + Duration::from_millis(150), &stop) {
        'run: loop {
            shared.lock().unwrap().iter = done + 1;
            ctx.request_repaint();
            let t0 = Instant::now();
            for f in frames.iter() {
                let due = t0 + Duration::from_micros((f.t as f64 / speed) as u64);
                if !wait_until(due, &stop) {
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
                    batch.push(mk_event(ty, code, val));
                }
                // emit() appends the SYN_REPORT for us
                if vdev.lock().unwrap().emit(&batch).is_err() {
                    break 'run;
                }
            }
            done += 1;
            if loops != 0 && done >= loops {
                break;
            }
            if !wait_until(Instant::now() + Duration::from_millis(gap_ms), &stop) {
                break;
            }
        }
    }
    // never leave a key stuck down
    if !down.is_empty() {
        let ups: Vec<InputEvent> = down.iter().map(|&c| mk_event(EV_KEY, c, 0)).collect();
        let _ = vdev.lock().unwrap().emit(&ups);
    }
    let stopped = stop.load(Ordering::SeqCst);
    let mut s = shared.lock().unwrap();
    s.status = Status::Idle;
    s.msg = if stopped { "Playback stopped".into() } else { "Playback finished".into() };
    drop(s);
    ctx.request_repaint();
}

// ---- engine (input thread) -------------------------------------------------
struct Engine {
    shared: Arc<Mutex<Shared>>,
    vdev: Arc<Mutex<VirtualDevice>>,
    ctx: egui::Context,
    held: HashSet<u16>,
    rec: Option<Recording>,
    pending_play: Option<Duration>, // Some(start delay) until the modifiers are released
    stop: Arc<AtomicBool>,
}

impl Engine {
    fn run(mut self, rx: mpsc::Receiver<Msg>) {
        while let Ok(msg) = rx.recv() {
            match msg {
                Msg::Input(at, evs) => self.on_input(at, evs),
                Msg::Cmd(Cmd::ToggleRecord) => self.toggle_record(Instant::now(), true),
                Msg::Cmd(Cmd::TogglePlay) => self.toggle_play(true),
            }
            self.maybe_start_play();
        }
    }

    fn say(&self, m: &str) {
        self.shared.lock().unwrap().msg = m.to_string();
        self.ctx.request_repaint();
    }

    fn on_input(&mut self, at: Instant, evs: Vec<Ev>) {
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

        let mut action = None;
        {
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
                    drop(s);
                    self.ctx.request_repaint();
                }
                return;
            }
            for &k in &downs {
                if s.cfg.binds.record.hit(&self.held, k) {
                    action = Some(Action::Record);
                } else if s.cfg.binds.play.hit(&self.held, k) {
                    action = Some(Action::Play);
                }
            }
        }

        match action {
            Some(Action::Record) => self.toggle_record(at, false),
            Some(Action::Play) => self.toggle_play(false),
            None => {
                if let Some(r) = self.rec.as_mut() {
                    r.push(at, &evs);
                }
            }
        }
    }

    fn toggle_record(&mut self, at: Instant, via_gui: bool) {
        let status = self.shared.lock().unwrap().status;
        match status {
            Status::Playing => self.say("Stop playback first"),
            Status::Idle => {
                self.rec = Some(Recording::new(at));
                let mut s = self.shared.lock().unwrap();
                s.status = Status::Recording;
                s.msg = "Recording...".into();
                drop(s);
                self.ctx.request_repaint();
            }
            Status::Recording => {
                let frames = self
                    .rec
                    .take()
                    .map(|r| r.finish(&self.held, via_gui))
                    .unwrap_or_default();
                let mut s = self.shared.lock().unwrap();
                s.status = Status::Idle;
                if frames.is_empty() {
                    s.msg = "Nothing recorded".into();
                } else {
                    let n = frames.len();
                    s.frames = Arc::new(frames);
                    let msg = match save_macro(&s.frames, &s.cfg.macro_file) {
                        Ok(()) => format!("Recorded {n} frames, saved to {}", s.cfg.macro_file),
                        Err(e) => format!("Recorded {n} frames (save failed: {e})"),
                    };
                    s.msg = msg;
                }
                drop(s);
                self.ctx.request_repaint();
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
                    // wait for the hotkey's modifiers to be released (maybe_start_play)
                    self.pending_play =
                        Some(if from_gui { Duration::from_secs(delay) } else { Duration::ZERO });
                }
            }
        }
    }

    fn maybe_start_play(&mut self) {
        if self.pending_play.is_none() || self.held.iter().any(|&c| is_mod(c)) {
            return;
        }
        let delay = self.pending_play.take().unwrap_or_default();
        let (frames, loops, speed, gap) = {
            let mut s = self.shared.lock().unwrap();
            s.status = Status::Playing;
            s.iter = 0;
            s.msg = "Playing...".into();
            (
                s.frames.clone(),
                if s.cfg.infinite { 0 } else { s.cfg.loops.max(1) },
                s.cfg.speed.max(0.01),
                s.cfg.gap_ms,
            )
        };
        self.stop.store(false, Ordering::SeqCst);
        self.ctx.request_repaint();
        let (shared, vdev, stop, ctx) =
            (self.shared.clone(), self.vdev.clone(), self.stop.clone(), self.ctx.clone());
        thread::spawn(move || play(shared, vdev, frames, loops, speed, gap, delay, stop, ctx));
    }
}

// ---- gui -------------------------------------------------------------------
struct App {
    shared: Arc<Mutex<Shared>>,
    tx: mpsc::Sender<Msg>,
    last_cfg: String,
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut guard = self.shared.lock().unwrap();
        let s = &mut *guard;

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("WayTask");

            let (txt, col) = match s.status {
                Status::Idle => ("Idle".to_string(), egui::Color32::GRAY),
                Status::Recording => ("Recording".to_string(), egui::Color32::from_rgb(230, 70, 70)),
                Status::Playing => {
                    let t = if s.iter == 0 {
                        "Playing - starting...".to_string()
                    } else if s.cfg.infinite {
                        format!("Playing - loop {} (infinite)", s.iter)
                    } else {
                        format!("Playing - loop {} of {}", s.iter, s.cfg.loops)
                    };
                    (t, egui::Color32::from_rgb(70, 190, 100))
                }
            };
            ui.label(egui::RichText::new(txt).color(col).strong());
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                let rec_label = if s.status == Status::Recording { "Stop recording" } else { "Record" };
                if ui
                    .add_enabled(s.status != Status::Playing, egui::Button::new(rec_label))
                    .clicked()
                {
                    let _ = self.tx.send(Msg::Cmd(Cmd::ToggleRecord));
                }
                let play_label = if s.status == Status::Playing { "Stop playback" } else { "Play" };
                if ui
                    .add_enabled(s.status != Status::Recording, egui::Button::new(play_label))
                    .clicked()
                {
                    let _ = self.tx.send(Msg::Cmd(Cmd::TogglePlay));
                }
            });

            ui.separator();
            ui.strong("Playback");
            egui::Grid::new("opts").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Loops");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut s.cfg.infinite, "Infinite");
                    ui.add_enabled(
                        !s.cfg.infinite,
                        egui::DragValue::new(&mut s.cfg.loops).range(1..=1_000_000),
                    );
                });
                ui.end_row();

                ui.label("Speed");
                ui.add(egui::Slider::new(&mut s.cfg.speed, 0.1..=10.0).logarithmic(true).suffix("x"));
                ui.end_row();

                ui.label("Gap between loops");
                ui.add(egui::DragValue::new(&mut s.cfg.gap_ms).range(0..=60_000).suffix(" ms"));
                ui.end_row();

                ui.label("Start delay (Play button)");
                ui.add(egui::DragValue::new(&mut s.cfg.gui_delay_s).range(0..=60).suffix(" s"));
                ui.end_row();
            });

            ui.separator();
            ui.strong("Keybinds (work even when this window is not focused)");
            for act in [Action::Record, Action::Play] {
                ui.horizontal(|ui| {
                    ui.label(format!("{}:", act.name()));
                    if s.capture == Some(act) {
                        ui.label("press the new combo... (Esc cancels)");
                    } else {
                        ui.monospace(s.cfg.binds.get(act).label());
                        if ui
                            .add_enabled(s.status == Status::Idle, egui::Button::new("Change"))
                            .clicked()
                        {
                            s.capture = Some(act);
                            s.msg = "Press the new key combo".into();
                        }
                    }
                });
            }
            if ui.button("Reset keybinds").clicked() {
                s.cfg.binds = Binds::default();
            }

            ui.separator();
            ui.strong("Macro");
            let secs = s.frames.last().map_or(0, |f| f.t) as f64 / 1e6;
            ui.label(format!("{} frames, {:.1} s long", s.frames.len(), secs));
            ui.horizontal(|ui| {
                ui.label("File:");
                ui.text_edit_singleline(&mut s.cfg.macro_file);
            });
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    s.msg = match save_macro(&s.frames, &s.cfg.macro_file) {
                        Ok(()) => "Saved".to_string(),
                        Err(e) => format!("Save failed: {e}"),
                    };
                }
                if ui.button("Load").clicked() {
                    match load_macro(&s.cfg.macro_file) {
                        Ok(f) => {
                            s.msg = format!("Loaded {} frames", f.len());
                            s.frames = Arc::new(f);
                        }
                        Err(e) => s.msg = format!("Load failed: {e}"),
                    }
                }
                if ui.button("Clear").clicked() && s.status == Status::Idle {
                    s.frames = Arc::new(Vec::new());
                    s.msg = "Cleared".into();
                }
            });

            ui.separator();
            ui.label(s.msg.as_str());
            ui.weak("Tip: stop a recording with its hotkey so no mouse click is recorded.");
        });

        // persist settings whenever they change
        let json = serde_json::to_string(&s.cfg).unwrap_or_default();
        if json != self.last_cfg {
            let _ = save_config(&s.cfg);
            self.last_cfg = json;
        }
    }
}

// ---- main ------------------------------------------------------------------
fn main() -> Result<()> {
    let cfg = load_config();
    let (tx, rx) = mpsc::channel::<Msg>();

    // Open the physical devices BEFORE creating the virtual one so we never read ourselves.
    let mut watching = 0;
    for (path, dev) in evdev::enumerate() {
        let name = dev.name().unwrap_or("?").to_string();
        if name.starts_with(VDEV_NAME) {
            continue;
        }
        let kb = dev.supported_keys().map_or(false, |k| k.contains(Key::KEY_A));
        let mouse = dev
            .supported_relative_axes()
            .map_or(false, |r| r.contains(RelativeAxisType::REL_X));
        if kb || mouse {
            eprintln!("watching {}  ({name})", path.display());
            spawn_reader(dev, tx.clone());
            watching += 1;
        }
    }
    if watching == 0 {
        bail!("no readable keyboard/mouse in /dev/input - are you in the `input` group? (see README)");
    }

    let vdev = Arc::new(Mutex::new(make_vdev()?));
    thread::sleep(Duration::from_millis(500)); // let the compositor notice the new device

    let frames = load_macro(&cfg.macro_file).unwrap_or_default();
    let last_cfg = serde_json::to_string(&cfg).unwrap_or_default();
    let shared = Arc::new(Mutex::new(Shared {
        cfg,
        frames: Arc::new(frames),
        status: Status::Idle,
        iter: 0,
        capture: None,
        msg: "Ready".into(),
    }));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("WayTask")
            .with_app_id("waytask")
            .with_inner_size([440.0, 540.0]),
        ..Default::default()
    };

    eframe::run_native(
        "WayTask",
        options,
        Box::new(move |cc| {
            let engine = Engine {
                shared: shared.clone(),
                vdev,
                ctx: cc.egui_ctx.clone(),
                held: HashSet::new(),
                rec: None,
                pending_play: None,
                stop: Arc::new(AtomicBool::new(false)),
            };
            thread::spawn(move || engine.run(rx));
            Ok(Box::new(App { shared, tx, last_cfg }))
        }),
    )
    .map_err(|e| anyhow!("{e}"))
}
