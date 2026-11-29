// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 3zra1

//! The optional window. Build without it (`--no-default-features`) for the tiny headless program.

use super::*;
use anyhow::anyhow;
use eframe::egui;

struct App {
    shared: Arc<Mutex<Shared>>,
    tx: mpsc::Sender<Msg>,
    last_cfg: String,
}

pub fn run(
    shared: Arc<Mutex<Shared>>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    vdev: Arc<Mutex<VirtualDevice>>,
) -> Result<()> {
    let last_cfg = serde_json::to_string(&shared.lock().unwrap().cfg).unwrap_or_default();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("WayTask")
            .with_app_id("waytask")
            .with_inner_size([460.0, 660.0]),
        ..Default::default()
    };

    eframe::run_native(
        "WayTask",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let wake: Wake = Arc::new(move || ctx.request_repaint());
            let engine = Engine::new(shared.clone(), vdev, wake, false);
            thread::spawn(move || engine.run(rx));
            Ok(Box::new(App { shared, tx, last_cfg }))
        }),
    )
    .map_err(|e| anyhow!("{e}"))
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut guard = self.shared.lock().unwrap();
        let s = &mut *guard;
        let idle = s.status == Status::Idle;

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

                ui.label("Mouse scale");
                ui.add(egui::DragValue::new(&mut s.cfg.mouse_scale).range(0.1..=5.0).speed(0.01));
                ui.end_row();
            });
            ui.checkbox(
                &mut s.cfg.anchor,
                "Start the mouse from the top-left corner (accurate clicks; cursor jumps)",
            );
            ui.checkbox(&mut s.cfg.stop_on_input, "Stop playback if I press a key");

            ui.separator();
            ui.strong("Keybinds (work even when this window is not focused)");
            for act in [Action::Record, Action::Play] {
                ui.horizontal(|ui| {
                    ui.label(format!("{}:", act.name()));
                    if s.capture == Some(act) {
                        ui.label("press the new combo... (Esc cancels)");
                    } else {
                        ui.monospace(s.cfg.binds.get(act).label());
                        if ui.add_enabled(idle, egui::Button::new("Change")).clicked() {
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
                if ui.add_enabled(idle, egui::Button::new("Save")).clicked() {
                    s.msg = match save_macro(&s.frames, &s.cfg.macro_file) {
                        Ok(()) => "Saved".to_string(),
                        Err(e) => format!("Save failed: {e}"),
                    };
                }
                if ui.add_enabled(idle, egui::Button::new("Load")).clicked() {
                    match load_macro(&s.cfg.macro_file) {
                        Ok((f, dropped)) => {
                            s.msg = if dropped > 0 {
                                format!("Loaded {} frames ({dropped} unsupported events ignored)", f.len())
                            } else {
                                format!("Loaded {} frames", f.len())
                            };
                            s.frames = Arc::new(f);
                        }
                        Err(e) => s.msg = format!("Load failed: {e}"),
                    }
                }
                if ui.add_enabled(idle, egui::Button::new("Clear")).clicked() {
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
