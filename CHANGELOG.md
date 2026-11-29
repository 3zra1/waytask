# Changelog

All notable changes to WayTask are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.2.0] - 2026-11-29

### Changed
- **License:** relicensed from MIT to **GPL-3.0-or-later**.
- The window is now an optional cargo feature (`gui`, on by default). Build with
  `--no-default-features` for a small headless program controlled by hotkeys, with desktop
  notifications through `notify-send` if it is installed.
- The window build uses a trimmed `eframe` (no X11 or accessibility support by default; add
  `--features x11` for X11) and the release profile is tuned for size.
- Code split into `src/main.rs` (core) and `src/gui.rs` (window).
- Command-line parsing no longer depends on `clap`.
- Recording uses the kernel's event timestamps instead of the time events were read.
- Macro files are now written atomically with owner-only permissions (`0600`, config folder `0700`).

### Added
- Hotplug: new keyboards and mice are picked up automatically (rescan every 2 seconds).
- Function and media key devices (such as the ones Touch Bar daemons expose) are watched, and the
  virtual device supports the extended key range (media and special keys, up to the eight mouse
  buttons).
- **Mouse anchoring:** the cursor is moved to the top-left corner before recording and before every
  playback loop, so mouse paths start from a known point. Can be turned off.
- **Mouse scale** setting to correct for DPI differences on replay.
- **Stop playback if I press a key** option.
- Single-instance lock, so two copies can't both react to the hotkeys.
- Command-line options: `--file`, `--loops` (0 = forever), `--speed`, `--no-gui`, `--help`,
  `--version`.
- Unit tests for macro validation, keybind matching and hotkey trimming (`cargo test`).
- This changelog.

### Fixed
- Stopping a recording with the hotkey no longer discards everything when a modifier key was held
  on purpose; only modifiers pressed in the last two seconds are trimmed.
- Playback no longer waits forever when a modifier key is stuck; it gives up after 5 seconds and
  says why.
- Playback errors are reported in the status line instead of looking like a normal finish.
- Macro files are validated on load: unsupported events are dropped, timestamps are kept in order,
  pauses are capped at 10 minutes and files over 64 MB are refused.
- Load, Save and Clear are disabled while recording or playing, so a recording can't be overwritten
  by a loaded macro.
- A corrupt `config.json` is kept as `config.json.bad` and you are told, instead of silently
  resetting.
- README no longer claims compatibility that hasn't been tested.

### Known limits
- Keybinds are not grabbed, so the keys still reach the focused app.
- Touchpads, touchscreens and taps on a Touch Bar surface are not recorded.
- Mouse replay is relative and not pixel-perfect.
- Games with anti-cheat may flag the virtual input device.

## [0.1.0] - 2026-11-28

### Added
- First version: a TinyTask-style macro recorder and player for Gentoo on Wayland, written in Rust,
  using evdev for recording and uinput for playback, so it is independent of the compositor.
- Global hotkeys: Ctrl+Shift+Alt+R to record or stop, Ctrl+Shift+Alt+P to play or stop.
- Window with Record and Play buttons and a status line.
- Loops with an infinite option, playback speed and a gap between loops.
- Customizable keybinds, saved with the other settings.
- Macros saved as JSON.
- Renamed from "tinytask" to **WayTask**.
