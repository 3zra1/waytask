# WayTask

A [TinyTask](https://www.tinytask.net/)-style macro recorder and player for Linux, built for
**Wayland** and written in **Rust**. Record your keyboard and mouse, then replay it once, N
times, or forever.

Wayland deliberately stops apps from seeing or injecting global input, so WayTask works one level
lower: it reads raw events from `/dev/input` (evdev) and replays them through a virtual device on
`/dev/uinput`. That makes it independent of the compositor (Sway, Hyprland, niri, GNOME, KDE...)
and it works on X11 too.

## Features

- Record and replay keyboard and mouse (buttons, movement, scroll wheel)
- Simple GUI (egui) with live status
- Loop a set number of times, or **infinite**
- Playback speed from 0.1x to 10x and a configurable gap between loops
- **Customizable global keybinds**, which keep working while the window is unfocused
- Macros saved as plain JSON; settings remembered between runs

Default keybinds (the same as the original TinyTask):

| Keys             | Action                 |
|------------------|------------------------|
| Ctrl+Shift+Alt+R | start / stop recording |
| Ctrl+Shift+Alt+P | start / stop playback  |

Change them any time with the **Change** buttons in the window.

## Requirements

- Linux with a Wayland (or X11) session
- Kernel with `CONFIG_INPUT_EVDEV` and `CONFIG_INPUT_UINPUT`
- Rust toolchain (stable) to build
- Wayland/xkbcommon/OpenGL libraries (normally already present on a desktop)

## Setup on Gentoo

1. **Kernel**: enable
   `Device Drivers -> Input device support -> Event interface` and
   `Input device support -> Miscellaneous devices -> User level driver support`, then rebuild.
   If uinput is a module, load it at boot:
   - OpenRC: add `modules="uinput"` to `/etc/conf.d/modules`
   - systemd: `echo uinput > /etc/modules-load.d/uinput.conf`
   - right now: `modprobe uinput`

2. **Packages**:
   ```sh
   emerge --ask dev-lang/rust dev-libs/wayland x11-libs/libxkbcommon media-libs/mesa
   ```

3. **Permissions** (as root):
   ```sh
   gpasswd -a YOURUSER input
   cp contrib/70-waytask.rules /etc/udev/rules.d/
   udevadm control --reload && udevadm trigger
   ```
   Then log out and back in so the group change applies.

Other distros: install the equivalents of the above (the `input` group and the uinput rule are
the important parts).

## Build and run

```sh
git clone https://github.com/3zra1/waytask
cd waytask
cargo build --release
./target/release/waytask
```

Optional: `cp target/release/waytask ~/.local/bin/` to run it as `waytask` from anywhere.

## Usage

1. Click **Record** (or press the record keybind), do your actions, then press the record keybind
   again to stop. Stopping with the hotkey avoids recording the click on the Stop button.
2. Click into the target window and press the play keybind, or click **Play**. The Play button
   waits a few seconds first (configurable) so you can click away from the WayTask window.
3. Tick **Infinite** to loop until you stop playback with the play keybind or the Stop button.

Settings and the default macro live in `~/.config/waytask/` (`config.json`, `macro.json`).
Use the **File** field with Save / Load to keep several macros.

## Known limits

- The mouse is recorded as **relative movement**, because Wayland exposes no global cursor
  position. Long mouse paths can drift on replay since pointer acceleration is applied again.
  Keyboard macros and clicks are the most reliable.
- Touchpads (absolute events) are not recorded yet; use a mouse.
- Keyboards and mice plugged in after WayTask starts are not picked up until you restart it.
- Keybinds are not "grabbed": the keys still reach the focused app. Prefer F-keys or modifier
  combos over plain letters.

## Security note

To record input WayTask reads **every** keyboard and mouse event system-wide, which is why it
needs the `input` group (the same access a keylogger would have). Macro files store the keys you
typed in plain text, so don't record passwords or other secrets. The source is a single file,
`src/main.rs`, if you want to audit it.

## License

GNU GPL v3 or later, see [LICENSE](LICENSE).
