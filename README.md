# WayTask

A [TinyTask](https://www.tinytask.net/)-style macro recorder and player for Linux, written in
Rust. Record your keyboard and mouse, then replay it once, N times, or forever.

Wayland deliberately stops apps from seeing or injecting global input, so WayTask works one level
lower: it reads raw events from `/dev/input` (evdev) and replays them through a virtual device on
`/dev/uinput`. That is independent of the compositor, so it should work on Sway, Hyprland, niri,
GNOME, KDE and on X11. **Tested so far on: Gentoo + niri.** Reports from other setups are welcome.

## Features

- Record and replay keyboard keys, media/function keys, mouse buttons, movement and scroll
- Optional small window, or a tiny headless mode driven by hotkeys and desktop notifications
- Loop a set number of times or **infinitely**, with speed (0.1x to 10x) and a gap between loops
- **Customizable global keybinds** that work while the window is unfocused
- Keyboards and mice plugged in later are picked up automatically
- Macros and settings are saved as private (owner-only) JSON files; saves are atomic
- Mouse paths start from a known point (top-left corner) so clicks land where they did when recorded
- Only one instance can run at a time

Default keybinds (the same as the original TinyTask): **Ctrl+Shift+Alt+R** record/stop and
**Ctrl+Shift+Alt+P** play/stop.

## Setup on Gentoo

1. **Kernel**: enable `Device Drivers -> Input device support -> Event interface` and
   `Input device support -> Miscellaneous devices -> User level driver support`, then rebuild.
   If uinput is a module, load it at boot:
   - OpenRC: add `modules="uinput"` to `/etc/conf.d/modules`
   - systemd: `echo uinput > /etc/modules-load.d/uinput.conf`
   - right now: `modprobe uinput`

2. **Packages**:
   ```sh
   emerge --ask dev-lang/rust
   # window build only:
   emerge --ask dev-libs/wayland x11-libs/libxkbcommon media-libs/mesa
   # optional popups in headless mode:
   emerge --ask x11-libs/libnotify
   ```

3. **Permissions** (as root):
   ```sh
   gpasswd -a YOURUSER input
   cp contrib/70-waytask.rules /etc/udev/rules.d/
   udevadm control --reload && udevadm trigger
   ```
   Then log out and back in so the group change applies.

Other distros need the same three things: the `input` group, the uinput rule and kernel support.

## Build and run

```sh
git clone https://github.com/3zra1/waytask
cd waytask

cargo build --release                         # with the window
cargo build --release --no-default-features   # tiny headless build, no GPU/GUI libraries
./target/release/waytask
```

Add `--features x11` to the first command if you also need the window on X11.

Options: `--file PATH`, `--loops N` (0 = forever), `--speed X`, `--no-gui`, `--help`.
Rebind keys in the window, or edit `~/.config/waytask/config.json`.

## Usage

1. Press the record keybind (or click **Record**), do your actions, press the record keybind
   again. Stopping with the hotkey avoids recording a click on the Stop button.
2. Click into the target window and press the play keybind. The **Play** button waits a few
   seconds first (configurable) so you can click away from the WayTask window.
3. **Infinite** loops until you stop with the play keybind. "Stop playback if I press a key" is a
   handy kill switch.

If replayed clicks land slightly off, adjust **Mouse scale** (a mouse with a non-default DPI is
the usual cause).

Settings and the default macro live in `~/.config/waytask/`.

## Known limits

- Wayland exposes no global cursor position. WayTask works around it by anchoring the cursor to
  the top-left corner before every record/play and replaying relative movement. This is accurate
  in practice but not pixel-perfect, and it makes the cursor jump to the corner. Turn it off with
  the checkbox if you prefer.
- Touchpads, touchscreens and taps on a Touch Bar surface are not recorded. Function/media keys
  exposed by a Touch Bar daemon are.
- Keybinds are not "grabbed": the keys still reach the focused app. Prefer F-keys or modifier
  combos over plain letters.
- Games with anti-cheat may flag virtual input devices.
- Deliberately left out to stay small (TinyTask doesn't have them either): macro editor, pause,
  tray icon, per-macro hotkeys.

## Security

To record input WayTask reads **every** keyboard and mouse event system-wide, which is why it needs
the `input` group (the same access a keylogger has), and `/dev/uinput` access lets it type into
any window. Macro files hold everything you typed, so don't record passwords. They are written
with owner-only permissions, and loaded files are validated (unsupported events are dropped,
pauses are capped), but a macro from someone else is still a script: read it before you run it.

## Development

```sh
cargo test
```

## License

GPL-3.0-or-later, see [LICENSE](LICENSE).
