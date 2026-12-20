# Selene

Selene is the Wayland compositor for the **LunaDesktop** environment. The current version is
built on **Smithay 0.7** and supports two backends:

* **udev/DRM** — direct DRM/KMS + GBM + EGL + libinput/libseat (TTY),
* **winit** — a window on an existing Wayland/X11 session (testing, nested operation).

## Architecture

| Directory / file | Responsibility |
| --- | --- |
| `src/main.rs` | `tracing` logger, backend selection, `calloop` |
| `src/state.rs` | `SeleneState`, `Space<Window>`, seat, focus, configuration, IPC |
| `src/backends/udev.rs` | DRM/KMS, GBM, EGL, `GlesRenderer`, dmabuf, explicit sync |
| `src/backends/winit.rs` | nested output + `OutputDamageTracker` |
| `src/handlers/compositor.rs` | `wl_compositor`, `wl_subcompositor`, `wl_shm`, `wl_output` |
| `src/handlers/xdg_shell.rs` | `xdg_toplevel`/`xdg_popup`, move/resize, fullscreen |
| `src/handlers/seat.rs` | `wl_seat`, `wl_data_device`, clipboard, DnD, constraints |
| `src/handlers/layer_shell.rs` | `zwlr_layer_shell_v1` (panels, docks, backgrounds, OSD) |
| `src/handlers/decoration.rs` | `zxdg_decoration_manager_v1` (SSD by default) |
| `src/wm/window_manager.rs` | positioning, focus, z-order, window cycling |
| `src/wm/input.rs` | libinput/winit, keyboard, mouse, touchpad, touch |
| `src/wm/keybinds.rs` | desktop shortcuts |
| `src/wm/grabs.rs` | `MoveSurfaceGrab`, `ResizeSurfaceGrab` |
| `src/render.rs` | frame composition and a place for UI elements |
| `src/ui.rs` | empty LunaDesktop UI hook — no window frame by default |
| `src/ipc.rs` | Unix socket for controlling the compositor |

## Building

```sh
cd selene
cargo build --release
```

Required system libraries: `libdrm`, `libgbm`, `libEGL`, `libinput`,
`libudev`, `libseat`, `libwayland-server`, `libxkbcommon`.

## Running

```sh
# on a terminal (takes over DRM/KMS; requires a logind session or permissions)
SELENE_BACKEND=udev cargo run --release

# in a window on the current desktop
SELENE_BACKEND=winit cargo run --release

# autodetection (TTY -> udev, graphical session -> winit)
cargo run --release
```

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `SELENE_BACKEND` | `auto` | `udev`, `winit` or `auto` |
| `SELENE_KEYBOARD_LAYOUT` | `pl` | XKB layout |
| `SELENE_KEYBOARD_VARIANT` | — | XKB variant |
| `SELENE_KEYBOARD_OPTIONS` | — | XKB options |
| `SELENE_TERMINAL` | `foot`/`alacritty`/`kitty`/`wezterm` | terminal for `Super+Enter` |
| `SELENE_FOCUS_POLICY` | `click` | `click` or `hover` |
| `SELENE_SOCKET` | `$XDG_RUNTIME_DIR/selene.sock` | IPC socket |
| `SELENE_MARKER_DIR` | `$XDG_RUNTIME_DIR` | directory for `luna-wayland`/`luna-outputs` markers (nested tests) |
| `SELENE_DRM_DEVICE` | autodetection | e.g. `/dev/dri/card0` |
| `SELENE_DISABLE_10BIT` | — | 8-bit formats only |
| `SELENE_DISABLE_DIRECT_SCANOUT` | — | disables direct scanout |
| `RUST_LOG` | `info` | `tracing` filter |

## Shortcuts

| Shortcut | Action |
| --- | --- |
| `Super+Enter` | terminal |
| `Super+Q` | close the active window |
| `Super+F` | fullscreen / back |
| `Super+Tab` | Luna launcher (stays open until you pick an application or click outside) |
| `Alt+Tab` | window switcher: a card with a list and live previews (Enter/click activates, Esc closes) |
| `Alt+Shift+Tab` | same, but selects the most recently used window instead of the previous one |
| `Shift+Super+Tab` | previous window (quick switch) |
| `Super+grave` | window switcher (a card with a list and live previews; Enter/click activates, Esc closes) |
| `Super+Shift+grave` | next window (quick switch) |
| `Super+L` | lock the screen (`luna-lock`) |
| `Super+F12` | screenshot to `$XDG_PICTURES_DIR` / `~/Pictures` |
| `Super+Shift+R` | screen recording (start/stop, H.264/MKV) to `$XDG_VIDEOS_DIR` / `~/Videos` |
| `Super+Shift+E`, `Ctrl+Alt+Backspace` | exit the compositor |

Most of them can be edited in **Settings → Keyboard shortcuts**
(`~/.config/luna/shortcuts.conf`); changes take effect without restarting Selene.

Shortcuts are captured before the key is sent to the client; an active
`zwp_keyboard_shortcuts_inhibit_v1` inhibitor (games, remote desktop) temporarily disables them.

## IPC

On startup, the compositor creates a Unix socket (the path is in the log, by default
`$XDG_RUNTIME_DIR/selene.sock`). The protocol is text-based, one command
per connection:

```sh
printf 'status\n'   | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
printf 'windows\n'  | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
printf 'focus 3\n'  | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
printf 'close 3\n'  | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
printf 'quit\n'     | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
```

## Code language

Comments are bilingual by design: English next to low-level code
(Smithay API, DRM/EGL, things ported from Anvil) and Polish next to Luna
product decisions (focus, shortcuts, IPC, UI). Modules have a short header in both
languages so you can get into the code from either side.

## Legal notes

Handlers and backends contain code adapted from the **Anvil** example of the
Smithay project (MIT license). Details in the [`NOTICE`](NOTICE) file.

## Screenshots

![Luna desktop running on Selene](docs/images/luna-desktop.png)

![Luna OSD overlay](docs/images/luna-osd.png)
