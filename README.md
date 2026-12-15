# Selene

Selene to kompozytor Wayland środowiska **LunaDesktop**. Aktualna wersja jest
zbudowana na **Smithayu 0.7** i obsługuje dwa backendy:

* **udev/DRM** — bezpośrednie DRM/KMS + GBM + EGL + libinput/libseat (TTY),
* **winit** — okno na istniejącej sesji Wayland/X11 (testy, praca zagnieżdżona).

## Architektura

| Katalog / plik | Odpowiedzialność |
| --- | --- |
| `src/main.rs` | logger `tracing`, wybór backendu, `calloop` |
| `src/state.rs` | `SeleneState`, `Space<Window>`, seat, focus, konfiguracja, IPC |
| `src/backends/udev.rs` | DRM/KMS, GBM, EGL, `GlesRenderer`, dmabuf, explicit sync |
| `src/backends/winit.rs` | zagnieżdżone wyjście + `OutputDamageTracker` |
| `src/handlers/compositor.rs` | `wl_compositor`, `wl_subcompositor`, `wl_shm`, `wl_output` |
| `src/handlers/xdg_shell.rs` | `xdg_toplevel`/`xdg_popup`, move/resize, fullscreen |
| `src/handlers/seat.rs` | `wl_seat`, `wl_data_device`, schowek, DnD, constraints |
| `src/handlers/layer_shell.rs` | `zwlr_layer_shell_v1` (panele, doki, tła, OSD) |
| `src/handlers/decoration.rs` | `zxdg_decoration_manager_v1` (domyślnie SSD) |
| `src/wm/window_manager.rs` | pozycjonowanie, focus, z-order, cykl okien |
| `src/wm/input.rs` | libinput/winit, klawiatura, mysz, touchpad, dotyk |
| `src/wm/keybinds.rs` | skróty pulpitu |
| `src/wm/grabs.rs` | `MoveSurfaceGrab`, `ResizeSurfaceGrab` |
| `src/render.rs` | składanie klatki i miejsce na elementy UI |
| `src/ui.rs` | pusty hook UI LunaDesktop — domyślnie bez ramki wokół okna |
| `src/ipc.rs` | gniazdo Unix do sterowania kompozytorem |

## Budowanie

```sh
cd selene
cargo build --release
```

Wymagane biblioteki systemowe: `libdrm`, `libgbm`, `libEGL`, `libinput`,
`libudev`, `libseat`, `libwayland-server`, `libxkbcommon`.

## Uruchomienie

```sh
# na terminalu (przejmuje DRM/KMS; wymaga sesji logind lub uprawnień)
SELENE_BACKEND=udev cargo run --release

# w oknie na obecnym pulpicie
SELENE_BACKEND=winit cargo run --release

# autodetekcja (TTY -> udev, sesja graficzna -> winit)
cargo run --release
```

## Konfiguracja

| Zmienna | Domyślnie | Znaczenie |
| --- | --- | --- |
| `SELENE_BACKEND` | `auto` | `udev`, `winit` lub `auto` |
| `SELENE_KEYBOARD_LAYOUT` | `pl` | układ XKB |
| `SELENE_KEYBOARD_VARIANT` | — | wariant XKB |
| `SELENE_KEYBOARD_OPTIONS` | — | opcje XKB |
| `SELENE_TERMINAL` | `foot`/`alacritty`/`kitty`/`wezterm` | terminal dla `Super+Enter` |
| `SELENE_FOCUS_POLICY` | `click` | `click` lub `hover` |
| `SELENE_SOCKET` | `$XDG_RUNTIME_DIR/selene.sock` | gniazdo IPC |
| `SELENE_MARKER_DIR` | `$XDG_RUNTIME_DIR` | katalog markerów `luna-wayland`/`luna-outputs` (testy zagnieżdżone) |
| `SELENE_DRM_DEVICE` | autodetekcja | np. `/dev/dri/card0` |
| `SELENE_DISABLE_10BIT` | — | tylko formaty 8-bitowe |
| `SELENE_DISABLE_DIRECT_SCANOUT` | — | wyłącza direct scanout |
| `RUST_LOG` | `info` | filtr `tracing` |

## Skróty

| Skrót | Akcja |
| --- | --- |
| `Super+Enter` | terminal |
| `Super+Q` | zamknij aktywne okno |
| `Super+F` | pełny ekran / powrót |
| `Super+Tab` | launcher Luny (zostaje otwarty do wyboru aplikacji lub kliknięcia poza) |
| `Alt+Tab` | przełącznik okien: karta z listą i podglądem na żywo (Enter/klik aktywuje, Esc zamyka) |
| `Alt+Shift+Tab` | to samo, ale zaznacza ostatnio używane okno zamiast poprzedniego |
| `Shift+Super+Tab` | poprzednie okno (szybkie przełączenie) |
| `Super+grave` | przełącznik okien (karta z listą i podglądem na żywo; Enter/klik aktywuje, Esc zamyka) |
| `Super+Shift+grave` | następne okno (szybkie przełączenie) |
| `Super+L` | blokada ekranu (`luna-lock`) |
| `Super+F12` | zrzut ekranu do `$XDG_PICTURES_DIR` / `~/Pictures` |
| `Super+Shift+R` | nagrywanie ekranu (start/stop, H.264/MKV) do `$XDG_VIDEOS_DIR` / `~/Videos` |
| `Super+Shift+E`, `Ctrl+Alt+Backspace` | wyjście z kompozytora |

Większość z nich jest edytowalna w **Ustawienia → Skróty klawiszowe**
(`~/.config/luna/shortcuts.conf`); zmiany działają bez restartu Selene.

Skróty są przechwytywane przed wysłaniem klawisza do klienta; aktywny inhibitor
`zwp_keyboard_shortcuts_inhibit_v1` (gry, zdalny pulpit) czasowo je wyłącza.

## IPC

Po starcie kompozytor tworzy gniazdo Unix (ścieżka w logu, domyślnie
`$XDG_RUNTIME_DIR/selene.sock`). Protokół jest tekstowy, jedno polecenie
na połączenie:

```sh
printf 'status\n'   | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
printf 'windows\n'  | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
printf 'focus 3\n'  | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
printf 'close 3\n'  | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
printf 'quit\n'     | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/selene.sock
```

## Język kodu

Komentarze są dwujęzyczne z założenia: angielskie przy kodzie niskopoziomowym
(API Smithaya, DRM/EGL, rzeczy przeniesione z Anvila) i polskie przy decyzjach
produktowych Luny (focus, skróty, IPC, UI). Moduły mają krótki nagłówek w obu
językach, żeby dało się wejść w kod z dowolnej strony.

## Uwagi prawne

Handlery i backendy zawierają kod zaadaptowany z przykładu **Anvil** projektu
Smithay (licencja MIT). Szczegóły w pliku [`NOTICE`](NOTICE).
