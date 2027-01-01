//! Input handling for libinput and winit: keyboard, pointer, touchpad, touch.
//!
//! Obsługa wejścia — klawiatura, mysz, touchpad i dotyk. Tutaj
//! też siedzi cała logika Super+LPM / Super+PPM i polityka focusu.

use std::{
    cell::RefCell,
    collections::HashMap,
    convert::TryInto,
    process::Command,
    time::{Duration, Instant},
};

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, Device, Event, InputBackend, InputEvent, KeyState,
        KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent, TouchEvent,
    },
    desktop::{layer_map_for_output, space::SpaceElement, WindowSurfaceType},
    input::{
        keyboard::{FilterResult, Keycode, Keysym},
        pointer::{AxisFrame, ButtonEvent, Focus, GrabStartData, MotionEvent},
        touch::{DownEvent, UpEvent},
    },
    output::Output,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{protocol::wl_pointer, DisplayHandle},
    },
    utils::{Logical, Physical, Point, Rectangle, Serial, Size, SERIAL_COUNTER as SCOUNTER},
    wayland::{
        compositor::with_states,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat,
        pointer_constraints::{with_pointer_constraint, PointerConstraint},
        seat::WaylandFocus,
        shell::wlr_layer::{KeyboardInteractivity, Layer as WlrLayer, LayerSurfaceCachedState},
    },
};
use tracing::{debug, error, info, warn};

use crate::{
    backends::udev::UdevData,
    state::{Backend, FocusPolicy, SeleneState},
    wm::{
        focus::PointerFocusTarget,
        grabs::{
            PointerMoveSurfaceGrab, PointerResizeSurfaceGrab, ResizeData, ResizeEdge, ResizeState,
        },
        keybinds::KeyAction,
        overview,
        ssd::HEADER_BAR_HEIGHT,
        window_manager::{
            active_output, close_window, cycle_focus, focus_window, maximize_window,
            restore_maximized_for_grab, restore_window, snap_window, toggle_fullscreen,
        },
        FullscreenSurface, SurfaceData,
    },
};

/// How close two `Pressed` reports of the same key must be to count as one
/// physical press duplicated by a second HID interface. Real auto-repeat is
/// slower than this (the control panel clamps it to at most 60 Hz).
///
/// Jak blisko siebie muszą być dwa `Pressed` tego samego klawisza, żeby uznać
/// je za jedno fizyczne wciśnięcie zdublowane przez drugi interfejs HID.
/// Prawdziwe auto-powtarzanie jest rzadsze (panel ogranicza je do 60 Hz).
const DUPLICATE_PRESS_WINDOW: Duration = Duration::from_millis(10);

fn duplicate_press_at(recent: &mut HashMap<u32, Instant>, keycode: Keycode, now: Instant) -> bool {
    let code = keycode.raw();
    if let Some(at) = recent.get(&code) {
        if now.duration_since(*at) < DUPLICATE_PRESS_WINDOW {
            return true;
        }
    }
    recent.retain(|_, at| now.duration_since(*at) < DUPLICATE_PRESS_WINDOW);
    recent.insert(code, now);
    false
}

impl<BackendData: Backend> SeleneState<BackendData> {
    /// Drops a `Pressed` for a keycode that was already pressed a moment ago.
    ///
    /// Some “PS/2+USB” combo keyboards expose two HID interfaces that both
    /// report every physical keystroke. libinput treats them as two keyboards,
    /// so without this guard the compositor forwards each key twice and every
    /// character ends up in the focused field twice. Genuine auto-repeat is
    /// much slower than the window below, so it is not affected.
    ///
    /// Odrzuca `Pressed` dla kodu, który został wciśnięty chwilę wcześniej.
    /// Niektóre klawiatury „PS/2+USB” wystawiają dwa interfejsy HID, które
    /// raportują każde fizyczne wciśnięcie podwójnie. libinput widzi wtedy dwie
    /// klawiatury, więc bez tej osłony kompozytor wysyła klawisz dwa razy i
    /// każdy znak trafia do pola podwójnie. Prawdziwe auto-powtarzanie jest
    /// znacznie rzadsze niż to okno, więc nie ucierpi.
    fn is_duplicate_press(&mut self, keycode: Keycode) -> bool {
        duplicate_press_at(&mut self.recent_key_presses, keycode, Instant::now())
    }

    fn release_key_press(&mut self, keycode: Keycode) {
        self.recent_key_presses.remove(&keycode.raw());
    }

    fn process_common_key_action(&mut self, action: KeyAction) {
        match action {
            KeyAction::None => {}
            KeyAction::Quit => {
                info!("wychodzę z kompozytora (skrót klawiszowy)");
                self.stop();
            }
            KeyAction::RunTerminal => {
                let command = self.config.terminal.clone();
                let mut words = command.split_whitespace();
                let program = words.next().unwrap_or("foot");
                let mut process = Command::new(program);
                process.args(words);
                if let Some(socket) = self.socket_name.clone() {
                    process.env("WAYLAND_DISPLAY", socket);
                }
                #[cfg(feature = "xwayland")]
                if let Some(display) = self.xdisplay {
                    process.env("DISPLAY", format!(":{display}"));
                }
                if let Err(err) = process.spawn() {
                    error!(command, %err, "nie można uruchomić terminala");
                } else {
                    info!(command, "uruchomiono terminal");
                }
            }
            KeyAction::Close => {
                if let Some(window) = self.focused_window() {
                    if close_window(&window) {
                        info!(window = ?window.id(), "zamknięto aktywne okno");
                    }
                }
            }
            KeyAction::ToggleFullscreen => {
                if let Some(window) = self.focused_window() {
                    toggle_fullscreen(self, &window);
                }
            }
            KeyAction::ToggleMaximized => {
                if let Some(window) = self.focused_window() {
                    maximize_window(self, &window);
                }
            }
            KeyAction::Restore => {
                if let Some(window) = self.focused_window() {
                    restore_window(self, &window);
                }
            }
            KeyAction::Minimize => {
                if let Some(window) = self.focused_window() {
                    crate::handlers::foreign_toplevel::minimize_window(self, &window);
                }
            }
            KeyAction::SnapLeft => {
                if let Some(window) = self.focused_window() {
                    snap_window(self, &window, true);
                }
            }
            KeyAction::SnapRight => {
                if let Some(window) = self.focused_window() {
                    snap_window(self, &window, false);
                }
            }
            KeyAction::CycleWindows { backward } => cycle_focus(self, backward),
            KeyAction::SwitchWorkspace(index) => {
                crate::wm::workspace::switch_workspace(self, index)
            }
            KeyAction::MoveToWorkspace(index) => {
                if let Some(window) = self.focused_window() {
                    crate::wm::workspace::move_window_to_workspace(self, &window, index);
                }
            }
            KeyAction::ToggleOverview => self.toggle_overview(),
            KeyAction::OpenOverviewBackward => {
                if self.overview.is_some() {
                    self.overview_cycle(true);
                } else {
                    self.open_overview(true);
                }
            }
            KeyAction::OverviewNext => self.overview_cycle(false),
            KeyAction::OverviewPrev => self.overview_cycle(true),
            KeyAction::OverviewActivate => self.overview_activate(),
            KeyAction::OverviewMove { dx, dy } => self.overview_move(dx, dy),
            KeyAction::Lock => self.lock_screen(),
            KeyAction::ToggleLauncher => self.request_launcher(),
            // The screenshot shortcut opens the shell's menu (active screen,
            // detected screens, all screens, region) instead of capturing
            // immediately.
            //
            // Skrót zrzutu otwiera menu powłoki (aktywny ekran, wykryte ekrany,
            // wszystkie ekrany, wycinek) zamiast robić zrzut od razu.
            KeyAction::Screenshot => self.shell_command("screenshot-menu"),
            // PrintScreen robi zrzut od razu — menu wymagałoby kliknięcia,
            // a to potrafi schować otwarte popupy/panelu pod kursorem.
            KeyAction::ScreenshotNow => self.request_screenshot(),
            // Recording is a toggle: one shortcut starts, the next stops.
            //
            // Nagrywanie jest przełącznikiem: skrót startuje, następny zatrzymuje.
            KeyAction::ToggleRecord => self.toggle_recording(false),
        }
    }

    /// Geometry of the switcher for the active output.
    ///
    /// Geometria przełącznika dla aktywnego wyjścia.
    fn overview_layout(&self) -> Option<overview::Layout> {
        let state = self.overview.as_ref()?;
        let area = self.space.output_geometry(&state.output)?;
        let windows: Vec<crate::wm::WindowElement> = self.space.elements().cloned().collect();
        Some(overview::layout(
            area,
            &windows,
            state.selected,
            crate::wm::switcher::preview_scale(),
        ))
    }

    fn update_overview_hover(&mut self, location: Point<f64, Logical>) {
        let Some(layout) = self.overview_layout() else {
            return;
        };
        let hovered =
            overview::row_at(&layout, location.to_i32_round()).and_then(|row| row.window.id());
        if let Some(state) = &mut self.overview {
            state.hovered = hovered;
            // Pointer selection is the same as keyboard selection: whatever is
            // highlighted is what a click activates.
            //
            // Zaznaczenie myszą to to samo co klawiaturą: podświetlony wiersz to
            // okno, które aktywuje klik.
            if hovered.is_some() {
                state.selected = hovered;
            }
        }
    }

    /// Opens or closes the overview/switcher.
    ///
    /// Otwiera albo zamyka podgląd/przełącznik.
    pub fn toggle_overview(&mut self) {
        if self.overview.is_some() {
            if let Some(state) = self.overview.take() {
                self.backend_data.reset_buffers(&state.output);
            }
            return;
        }
        self.open_overview(false);
    }

    /// Opens the switcher, selecting the next (or previous) window first.
    ///
    /// Otwiera przełącznik, zaznaczając najpierw następne (albo poprzednie)
    /// okno.
    fn open_overview(&mut self, backward: bool) {
        // The unresponsive-app dialog is modal and owns the screen.
        //
        // Okno „aplikacja nie odpowiada” jest modalne i przejmuje ekran.
        if self.unresponsive.dialog.is_some() {
            return;
        }
        // A short cooldown on opening makes the switcher predictable: after it
        // was closed (or triggered), the next open has to wait a moment.
        //
        // Krótki cooldown przy otwieraniu czyni przełącznik przewidywalnym: po
        // zamknięciu (albo wywołaniu) następne otwarcie musi chwilę poczekać.
        let now = std::time::Instant::now();
        if self
            .switcher_cooldown_until
            .is_some_and(|until| now < until)
        {
            return;
        }

        let Some(output) = active_output(self) else {
            return;
        };

        // Like Alt+Tab: the first Tab selects the next window (the one used
        // before the current one), not the focused window itself. Shift reverses
        // the direction. The list is drawn most recent first, so the same order
        // is used here.
        //
        // Jak Alt+Tab: pierwszy Tab zaznacza następne okno (to używane przed
        // bieżącym), a nie samo okno z focusem. Shift odwraca kierunek. Lista jest
        // rysowana od najnowszego, więc tej samej kolejności używamy tutaj.
        let windows: Vec<crate::wm::WindowElement> = self.space.elements().cloned().collect();
        let ordered: Vec<&crate::wm::WindowElement> = windows.iter().rev().collect();
        let count = ordered.len();
        let focused = self
            .focused_window
            .and_then(|id| ordered.iter().position(|window| window.id() == Some(id)))
            .unwrap_or(0);
        let selected = if count == 0 {
            None
        } else if count == 1 {
            ordered[0].id()
        } else {
            let offset = if backward { count - 1 } else { 1 };
            ordered[(focused + offset) % count].id()
        };

        // Do not let the current pointer position override the initial keyboard
        // selection; the mouse takes over only when it actually moves.
        //
        // Nie pozwalamy obecnemu położeniu kursora nadpisać początkowego
        // zaznaczenia z klawiatury; mysz przejmuje wybór dopiero po ruchu.
        self.overview = Some(overview::OverviewState {
            output: output.clone(),
            hovered: None,
            selected,
        });
        // Overview replaces the normal frame; force the next render to notice.
        //
        // Podgląd zastępuje zwykłą klatkę; wymuszamy jej ponowne narysowanie.
        self.backend_data.reset_buffers(&output);
        self.switcher_cooldown_until = Some(now + crate::wm::switcher::cooldown());
        info!(windows = count, window = ?selected, "overview otwarty");
    }

    pub fn overview_activate(&mut self) {
        let chosen = self
            .overview
            .as_ref()
            .and_then(|state| state.selected.or(state.hovered));
        let window = chosen.and_then(|id| self.window_by_id(id));
        if let Some(state) = self.overview.take() {
            self.backend_data.reset_buffers(&state.output);
        }
        if let Some(window) = window {
            focus_window(self, &window, SCOUNTER.next_serial());
        }
    }

    /// Moves the switcher selection one window forward/backward.
    ///
    /// Przesuwa zaznaczenie przełącznika o jedno okno w przód/tył.
    pub fn overview_cycle(&mut self, backward: bool) {
        let Some(layout) = self.overview_layout() else {
            return;
        };
        let count = layout.rows.len();
        if count == 0 {
            return;
        }
        let current = self
            .overview
            .as_ref()
            .and_then(|state| state.selected.or(state.hovered))
            .and_then(|id| {
                layout
                    .rows
                    .iter()
                    .position(|row| row.window.id() == Some(id))
            })
            .unwrap_or(0);
        let delta = if backward { -1 } else { 1 };
        let next = overview::step(current, delta, count);
        let selected = layout.rows[next].window.id();
        if let Some(state) = &mut self.overview {
            state.selected = selected;
        }
    }

    fn overview_move(&mut self, dx: i32, dy: i32) {
        let Some(layout) = self.overview_layout() else {
            return;
        };
        let count = layout.rows.len();
        if count == 0 {
            return;
        }
        let current = self
            .overview
            .as_ref()
            .and_then(|state| state.selected.or(state.hovered))
            .and_then(|id| {
                layout
                    .rows
                    .iter()
                    .position(|row| row.window.id() == Some(id))
            })
            .unwrap_or(0);
        let delta = if dx < 0 || dy < 0 { -1 } else { 1 };
        let next = overview::step(current, delta, count);
        let selected = layout.rows[next].window.id();
        if let Some(state) = &mut self.overview {
            state.selected = selected;
        }
    }

    pub fn request_screenshot(&mut self) {
        let Some(output) = active_output(self) else {
            warn!("zrzut ekranu: brak aktywnego wyjścia");
            return;
        };
        self.queue_screenshot(&output, None);
    }

    /// Schedules a screenshot of every detected output (one file each).
    ///
    /// Kolejkuje zrzut każdego wykrytego wyjścia (osobny plik na każde).
    pub fn request_screenshot_all(&mut self) {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        if outputs.is_empty() {
            warn!("zrzut ekranu: brak wykrytych wyjść");
        }
        for output in outputs {
            self.queue_screenshot(&output, None);
        }
    }

    /// Schedules a screenshot of one named output.
    ///
    /// Kolejkuje zrzut jednego wskazanego wyjścia.
    pub fn request_screenshot_output(&mut self, name: &str) {
        let output = self.space.outputs().find(|o| o.name() == name).cloned();
        match output {
            Some(output) => self.queue_screenshot(&output, None),
            None => warn!(%name, "zrzut ekranu: nie ma takiego wyjścia"),
        }
    }

    fn queue_screenshot(&mut self, output: &Output, crop: Option<Rectangle<i32, Physical>>) {
        let path = crate::screenshot::next_path();
        info!(
            path = %path.display(),
            output = %output.name(),
            crop = ?crop,
            "zrzut ekranu"
        );
        self.screenshot_jobs.push(crate::state::ScreenshotJob {
            output: output.name().to_owned(),
            path,
            crop,
        });
        // A screenshot needs a frame; request a fresh buffer on that output and
        // make sure an idle output actually renders it.
        //
        // Zrzut potrzebuje klatki; prosimy o świeży bufor na tym wyjściu i
        // upewniamy się, że bezczynne wyjście faktycznie ją narysuje.
        self.backend_data.reset_buffers(output);
        self.backend_data.request_repaint(output);
    }

    /// Starts interactive region selection on the active output.
    ///
    /// Rozpoczyna interaktywne zaznaczanie obszaru na aktywnym wyjściu.
    pub fn request_screenshot_region(&mut self) {
        if self.unresponsive.dialog.is_some() {
            return;
        }
        let Some(output) = active_output(self) else {
            warn!("zrzut ekranu: brak aktywnego wyjścia");
            return;
        };
        self.region_select = Some(crate::state::RegionSelect {
            output: output.clone(),
            start: None,
            current: None,
            intent: crate::state::RegionIntent::Screenshot,
        });
        self.backend_data.reset_buffers(&output);
        self.backend_data.request_repaint(&output);
    }

    fn update_region_select(&mut self, location: Point<f64, Logical>, serial: Serial, time: u32) {
        if let Some(sel) = &mut self.region_select {
            sel.current = Some(location);
        }
        let output = self.region_select.as_ref().map(|sel| sel.output.clone());
        let pointer = self.pointer.clone();
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location,
                serial,
                time,
            },
        );
        pointer.frame(self);
        if let Some(output) = output {
            self.backend_data.reset_buffers(&output);
            self.backend_data.request_repaint(&output);
        }
    }

    fn cancel_region_select(&mut self) {
        if let Some(sel) = self.region_select.take() {
            self.backend_data.reset_buffers(&sel.output);
            self.backend_data.request_repaint(&sel.output);
        }
    }

    fn finish_region_select(&mut self) {
        let Some(sel) = self.region_select.take() else {
            return;
        };
        let (Some(start), Some(current)) = (sel.start, sel.current) else {
            self.backend_data.reset_buffers(&sel.output);
            self.backend_data.request_repaint(&sel.output);
            return;
        };
        let Some(area) = self.space.output_geometry(&sel.output) else {
            return;
        };
        let scale = sel.output.current_scale().fractional_scale();
        let left = area.loc.x as f64;
        let top = area.loc.y as f64;
        let right = left + area.size.w as f64;
        let bottom = top + area.size.h as f64;
        let min_x = start.x.min(current.x).clamp(left, right);
        let min_y = start.y.min(current.y).clamp(top, bottom);
        let max_x = start.x.max(current.x).clamp(left, right);
        let max_y = start.y.max(current.y).clamp(top, bottom);
        // A click without a drag is a cancel, not a 0×0 capture.
        //
        // Klik bez przeciągnięcia to anulowanie, nie zrzut 0×0.
        if max_x - min_x < 8.0 || max_y - min_y < 8.0 {
            self.backend_data.reset_buffers(&sel.output);
            self.backend_data.request_repaint(&sel.output);
            return;
        }
        let crop = Rectangle::new(
            Point::from((
                (((min_x - left) * scale).round() as i32).max(0),
                (((min_y - top) * scale).round() as i32).max(0),
            )),
            Size::from((
                ((max_x - min_x) * scale).round().max(1.0) as i32,
                ((max_y - min_y) * scale).round().max(1.0) as i32,
            )),
        );
        match sel.intent {
            crate::state::RegionIntent::Screenshot => {
                self.queue_screenshot(&sel.output, Some(crop))
            }
            crate::state::RegionIntent::Record { audio } => {
                self.start_recording(sel.output.clone(), Some(crop), audio);
            }
        }
    }

    /// Sends a single line to the Luna shell (`luna-shell.sock`), best-effort.
    ///
    /// Wysyła jedną linię do powłoki Luny (`luna-shell.sock`), best-effort.
    pub fn shell_command(&self, line: &str) {
        use std::io::Write;
        let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") else {
            return;
        };
        let path = std::path::Path::new(&runtime).join("luna-shell.sock");
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&path) {
            let _ = stream.write_all(line.as_bytes());
            let _ = stream.write_all(b"\n");
        }
    }

    fn lock_screen(&self) {
        let mut process = Command::new("luna-lock");
        if let Some(socket) = self.socket_name.clone() {
            process.env("WAYLAND_DISPLAY", socket);
        }
        if let Err(err) = process.spawn() {
            error!(%err, "nie można uruchomić luna-lock");
        }
    }

    /// Asks `luna-shell` to open or close the launcher.
    ///
    /// The shell listens on `$XDG_RUNTIME_DIR/luna-shell.sock`; a single line is
    /// enough and survives shell restarts because the socket is recreated.
    ///
    /// Prosi `luna-shell` o otwarcie lub zamknięcie launchera. Powłoka nasłuchuje
    /// na `$XDG_RUNTIME_DIR/luna-shell.sock`; jedna linia wystarczy i działa też
    /// po restarcie powłoki, bo gniazdo jest tworzone od nowa.
    fn request_launcher(&mut self) {
        let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") else {
            warn!("launcher: brak XDG_RUNTIME_DIR");
            return;
        };
        let path = std::path::Path::new(&runtime).join("luna-shell.sock");
        match std::os::unix::net::UnixStream::connect(&path) {
            Ok(mut stream) => {
                use std::io::Write;
                let _ = stream.write_all(b"launcher-toggle\n");
            }
            Err(err) => warn!(
                %err,
                path = %path.display(),
                "launcher: brak połączenia z luna-shell"
            ),
        }
    }

    /// Gives keyboard focus to the `luna-shell` layer (the open launcher).
    ///
    /// The launcher is drawn by another process, so the compositor cannot guess
    /// which surface to focus from the shortcut alone. The shell announces the
    /// open launcher, and we focus its layer here so typing goes to the search
    /// box instead of the window underneath.
    ///
    /// Daje focus klawiatury warstwie `luna-shell` (otwartemu launcher-owi).
    /// Launcher rysuje inny proces, więc kompozytor nie zgadnie po samym skrócie,
    /// którą powierzchnię sfokusować. Powłoka zgłasza otwarcie, a my nadajemy
    /// focus jej warstwie, żeby pisanie trafiało do wyszukiwarki, a nie do okna
    /// pod spodem.
    pub fn focus_launcher_layer(&mut self) {
        let outputs: Vec<_> = self.space.outputs().cloned().collect();
        for output in outputs {
            let layer = layer_map_for_output(&output)
                .layers()
                .find(|layer| layer.namespace() == "luna-shell")
                .cloned();
            if let Some(layer) = layer {
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(self, Some(layer.into()), SCOUNTER.next_serial());
                }
                return;
            }
        }
    }

    fn keyboard_key_to_action<B: InputBackend>(&mut self, evt: B::KeyboardKeyEvent) -> KeyAction {
        let keycode = evt.key_code();
        let state = evt.state();
        debug!(?keycode, ?state, "key");
        let serial = SCOUNTER.next_serial();
        let time = Event::time_msec(&evt);
        let mut suppressed_keys = self.suppressed_keys.clone();
        let keybinds = self.config.keybinds.clone();
        let region_active = self.region_select.is_some();
        let keyboard = self.seat.get_keyboard().unwrap();

        // Skróty bezpieczeństwa (blokada sesji i awaryjne wyjście) działają
        // nawet gdy warstwa `exclusive` (np. ekran blokady) przechwyciła
        // klawiaturę. Dzięki temu nie da się „zablokować” użytkownika w
        // powierzchni, która nie obsługuje wyjścia.
        if state == KeyState::Pressed {
            let modifiers = keyboard.modifier_state();
            let keysym = keyboard.with_xkb_state(self, |context| {
                let xkb = context.xkb().lock().unwrap();
                // SAFETY: `xkb` jest zablokowany na czas odczytu, a wskaźnik
                // stanu należy do keymapy żyjącej tak długo jak klawiatura.
                // Odczytujemy tylko jeden keysym, bez mutacji.
                unsafe { xkb.state() }.key_get_one_sym(keycode)
            });
            if let Some(action) = crate::wm::shortcuts::action(&modifiers, keysym) {
                if matches!(action, KeyAction::Lock) {
                    return action;
                }
            }
            if keybinds.action(&modifiers, keysym) == Some(KeyAction::Quit) {
                return KeyAction::Quit;
            }
        }

        // Warstwy overlay/top z `exclusive` przejmują klawiaturę (ekran blokady).
        for layer_surface in self.layer_shell_state.layer_surfaces().rev() {
            let data = with_states(layer_surface.wl_surface(), |states| {
                *states
                    .cached_state
                    .get::<LayerSurfaceCachedState>()
                    .current()
            });
            if data.keyboard_interactivity == KeyboardInteractivity::Exclusive
                && (data.layer == WlrLayer::Top || data.layer == WlrLayer::Overlay)
            {
                let surface = self.space.outputs().find_map(|output| {
                    let map = layer_map_for_output(output);
                    let found = map
                        .layers()
                        .find(|candidate| candidate.layer_surface() == &layer_surface)
                        .cloned();
                    found
                });
                if let Some(surface) = surface {
                    keyboard.set_focus(self, Some(surface.into()), serial);
                    keyboard.input::<(), _>(self, keycode, state, serial, time, |st, _, _| {
                        if state == KeyState::Pressed {
                            if st.is_duplicate_press(keycode) {
                                return FilterResult::Intercept(());
                            }
                        } else {
                            st.release_key_press(keycode);
                        }
                        FilterResult::Forward
                    });
                    return KeyAction::None;
                }
            }
        }

        let inhibited = self
            .space
            .element_under(self.pointer.current_location())
            .and_then(|(window, _)| {
                let surface = window.wl_surface()?;
                self.seat.keyboard_shortcuts_inhibitor_for_surface(&surface)
            })
            .map(|inhibitor| inhibitor.is_active())
            .unwrap_or(false);

        let overview_active = self.overview.is_some();
        let action = keyboard
            .input(
                self,
                keycode,
                state,
                serial,
                time,
                |st, modifiers, handle| {
                    let keysym = handle.modified_sym();
                    debug!(
                        ?state,
                        mods = ?modifiers,
                        keysym = ::xkbcommon::xkb::keysym_get_name(keysym),
                        "keysym"
                    );

                    // The "application is not responding" dialog is modal:
                    // Escape = wait, Enter = force close, everything else is
                    // swallowed so no key leaks into the frozen window.
                    //
                    // Okno „aplikacja nie odpowiada” jest modalne: Escape =
                    // czekaj, Enter = wymuś zamknięcie, reszta jest połykana,
                    // żeby żaden klawisz nie wyciekł do zawieszonego okna.
                    if st.unresponsive.dialog.is_some() {
                        if state == KeyState::Released {
                            st.release_key_press(keycode);
                        }
                        suppressed_keys.push(keysym);
                        if state == KeyState::Pressed {
                            st.handle_unresponsive_key(keysym);
                        }
                        return FilterResult::Intercept(KeyAction::None);
                    }

                    // While selecting a screenshot region the keyboard is
                    // swallowed: Escape cancels, everything else is ignored.
                    //
                    // Podczas zaznaczania wycinka klawiatura jest połknięta:
                    // Escape anuluje, reszta jest ignorowana.
                    if region_active {
                        if state == KeyState::Pressed && keysym == Keysym::Escape {
                            st.cancel_region_select();
                        }
                        return FilterResult::Intercept(KeyAction::None);
                    }

                    if state == KeyState::Released {
                        st.release_key_press(keycode);
                    }

                    if state == KeyState::Pressed {
                        // Drop the second report of one physical key press from a
                        // keyboard that exposes two HID interfaces (see
                        // `is_duplicate_press`). This has to run before the
                        // overview/shortcut handling so a doubled key cannot act
                        // twice (e.g. cycle the switcher two rows).
                        //
                        // Odrzucamy drugi raport jednego fizycznego wciśnięcia od
                        // klawiatury z dwoma interfejsami HID (zob.
                        // `is_duplicate_press`). Musi to być przed obsługą podglądu
                        // i skrótów, żeby zdublowany klawisz nie zadziałał dwa razy
                        // (np. nie przeskoczył dwóch wierszy przełącznika).
                        if st.is_duplicate_press(keycode) {
                            return FilterResult::Intercept(KeyAction::None);
                        }
                        // While the overview is open it owns the keyboard: arrows
                        // move the selection, Enter activates it and Escape closes
                        // the grid. Everything else is swallowed so the hidden
                        // window does not receive random typing.
                        //
                        // Gdy podgląd jest otwarty, przejmuje klawiaturę: strzałki
                        // przesuwają zaznaczenie, Enter je aktywuje, Escape zamyka
                        // siatkę. Reszta klawiszy jest połykana, żeby ukryte okno
                        // nie dostawało przypadkowego tekstu.
                        if overview_active {
                            // Remember every key consumed by the overview so its
                            // release is swallowed too and does not leak into the
                            // window that regains focus.
                            //
                            // Zapamiętujemy każdy klawisz zużyty przez podgląd, żeby
                            // jego zwolnienie też było połknięte i nie wyciekło do
                            // okna, które odzyska focus.
                            suppressed_keys.push(keysym);
                            match keysym {
                                // Alt+Tab style: Tab moves the selection while Super
                                // is held; releasing Super activates it.
                                //
                                // Jak Alt+Tab: Tab przesuwa zaznaczenie, dopóki
                                // Super jest wciśnięty; puszczenie Super aktywuje.
                                Keysym::Tab | Keysym::ISO_Left_Tab => {
                                    return FilterResult::Intercept(if modifiers.shift {
                                        KeyAction::OverviewPrev
                                    } else {
                                        KeyAction::OverviewNext
                                    })
                                }
                                Keysym::Escape => {
                                    return FilterResult::Intercept(KeyAction::ToggleOverview)
                                }
                                Keysym::Return | Keysym::KP_Enter => {
                                    return FilterResult::Intercept(KeyAction::OverviewActivate)
                                }
                                Keysym::Left => {
                                    return FilterResult::Intercept(KeyAction::OverviewMove {
                                        dx: -1,
                                        dy: 0,
                                    })
                                }
                                Keysym::Right => {
                                    return FilterResult::Intercept(KeyAction::OverviewMove {
                                        dx: 1,
                                        dy: 0,
                                    })
                                }
                                Keysym::Up => {
                                    return FilterResult::Intercept(KeyAction::OverviewMove {
                                        dx: 0,
                                        dy: -1,
                                    })
                                }
                                Keysym::Down => {
                                    return FilterResult::Intercept(KeyAction::OverviewMove {
                                        dx: 0,
                                        dy: 1,
                                    })
                                }
                                _ => {}
                            }
                            // The configured overview key (default Super+grave)
                            // toggles the grid closed. Other shortcuts stay
                            // swallowed so they cannot act behind it.
                            //
                            // Skonfigurowany klawisz podglądu (domyślnie
                            // Super+grave) zamyka siatkę. Reszta skrótów jest
                            // połykana, żeby nie działała pod spodem.
                            if crate::wm::shortcuts::action(modifiers, keysym)
                                == Some(KeyAction::ToggleOverview)
                            {
                                return FilterResult::Intercept(KeyAction::ToggleOverview);
                            }
                            return FilterResult::Intercept(KeyAction::None);
                        }
                        if !inhibited {
                            // Auto-repeat must not fire the same action again (closing
                            // several windows while Super+Q is held).
                            //
                            // Auto-repeat nie może powtarzać tej samej akcji
                            // (zamykanie kolejnych okien przytrzymanym Super+Q).
                            if suppressed_keys.contains(&keysym) {
                                return FilterResult::Intercept(KeyAction::None);
                            }
                            // All desktop shortcuts come from the configured table
                            // (Settings → Keyboard Shortcuts), including Alt+Tab
                            // (window switcher) and Super+Tab (launcher). Nothing
                            // is hard-coded here, so rebinding them really works.
                            //
                            // Wszystkie skróty pulpitu pochodzą z konfigurowalnej
                            // tabeli (Ustawienia → Skróty klawiszowe), także Alt+Tab
                            // (przełącznik okien) i Super+Tab (launcher). Nic nie
                            // jest tu zaszyte, więc zmiana kombinacji naprawdę działa.
                            if let Some(action) = crate::wm::shortcuts::action(modifiers, keysym) {
                                suppressed_keys.push(keysym);
                                return FilterResult::Intercept(action);
                            }
                            if let Some(action) = keybinds.action(modifiers, keysym) {
                                suppressed_keys.push(keysym);
                                return FilterResult::Intercept(action);
                            }
                        }
                        FilterResult::Forward
                    } else if overview_active {
                        // A shortcut key that opened the overview still needs its
                        // release cleared, otherwise it would stay suppressed and
                        // block that key in the next normal window. The overview
                        // itself stays open until Enter, a click or Escape.
                        //
                        // Klawisz skrótu, który otworzył podgląd, nadal musi mieć
                        // wyczyszczone zwolnienie; inaczej zostałby zablokowany
                        // w następnym zwykłym oknie. Sam podgląd zostaje otwarty
                        // do Enter, kliknięcia albo Escape.
                        suppressed_keys.retain(|key| *key != keysym);
                        FilterResult::Intercept(KeyAction::None)
                    } else if suppressed_keys.contains(&keysym) {
                        suppressed_keys.retain(|key| *key != keysym);
                        FilterResult::Intercept(KeyAction::None)
                    } else {
                        FilterResult::Forward
                    }
                },
            )
            .unwrap_or(KeyAction::None);

        self.suppressed_keys = suppressed_keys;
        action
    }

    fn on_pointer_button<B: InputBackend>(&mut self, evt: B::PointerButtonEvent) {
        let serial = SCOUNTER.next_serial();
        let button = evt.button_code();
        let state = wl_pointer::ButtonState::from(evt.state());

        // The modal "not responding" dialog owns the pointer: only its buttons
        // react, and nothing reaches the frozen client underneath.
        //
        // Modalne okno „aplikacja nie odpowiada” przejmuje wskaźnik: reagują
        // tylko jego przyciski, a nic nie trafia do zawieszonego klienta.
        if self.unresponsive.dialog.is_some() {
            if state == wl_pointer::ButtonState::Pressed && button == BTN_LEFT {
                let location = self.pointer.current_location().to_i32_round();
                self.handle_unresponsive_click(location);
            }
            return;
        }

        // Region screenshot owns the pointer: left press starts the rectangle,
        // release captures it, any other button cancels. Nothing reaches clients.
        //
        // Wycinek przejmuje wskaźnik: LPM zaczyna prostokąt, puszczenie go
        // przechwytuje, inny przycisk anuluje. Nic nie trafia do klientów.
        if self.region_select.is_some() {
            let location = self.pointer.current_location();
            if state == wl_pointer::ButtonState::Pressed {
                if button == BTN_LEFT {
                    // Region selection starts where the user actually presses, so
                    // it works on any monitor, not only the one holding the pill.
                    //
                    // Zaznaczanie zaczyna się tam, gdzie użytkownik naprawdę
                    // wciska przycisk, więc działa na każdym monitorze, nie tylko
                    // na tym z pastylką.
                    let previous = self.region_select.as_ref().map(|sel| sel.output.clone());
                    let under = self.space.output_under(location).next().cloned();
                    if let Some(sel) = &mut self.region_select {
                        if sel.start.is_none() {
                            if let Some(output) = under {
                                sel.output = output;
                            }
                        }
                        sel.start = Some(location);
                        sel.current = Some(location);
                    }
                    let current = self.region_select.as_ref().map(|sel| sel.output.clone());
                    if let Some(previous) = previous {
                        if !current
                            .as_ref()
                            .is_some_and(|output| output.name() == previous.name())
                        {
                            self.backend_data.reset_buffers(&previous);
                            self.backend_data.request_repaint(&previous);
                        }
                    }
                    if let Some(output) = current {
                        self.backend_data.reset_buffers(&output);
                        self.backend_data.request_repaint(&output);
                    }
                } else {
                    self.cancel_region_select();
                }
            } else if button == BTN_LEFT
                && self
                    .region_select
                    .as_ref()
                    .is_some_and(|sel| sel.start.is_some())
            {
                // The click that opened "Region" also releases its button; that
                // release must not cancel the fresh selection. Finish only after
                // a real press started a rectangle.
                //
                // Klik otwierający „Wycinek” puszcza też swój przycisk; to
                // puszczenie nie może anulować świeżego zaznaczania. Kończymy
                // dopiero po rzeczywistym wciśnięciu, które zaczęło prostokąt.
                self.finish_region_select();
            }
            return;
        }

        // The overview owns the pointer: a click selects a thumbnail or simply
        // closes the overview. Nothing reaches a client in the meantime.
        //
        // Podgląd przejmuje wskaźnik: klik wybiera miniaturę albo po prostu
        // zamyka podgląd. W tym czasie nic nie trafia do klienta.
        if self.overview.is_some() {
            if state == wl_pointer::ButtonState::Pressed {
                let location = self.pointer.current_location().to_i32_round();
                let layout = self.overview_layout();
                let mut window = None;
                // A left click picks a row (or the preview); a click on the
                // card's padding keeps it open; anything else closes it.
                //
                // Lewy klik wybiera wiersz (albo podgląd), klik na marginesie
                // karty zostawia go otwartym, a wszystko inne go zamyka.
                let mut close = true;
                if button == BTN_LEFT {
                    if let Some(layout) = &layout {
                        if let Some(row) = overview::row_at(layout, location) {
                            window = row.window.id().and_then(|id| self.window_by_id(id));
                        } else if layout.preview.contains(location) {
                            window = self
                                .overview
                                .as_ref()
                                .and_then(|state| state.selected.or(state.hovered))
                                .and_then(|id| self.window_by_id(id));
                        } else if overview::contains(layout, location) {
                            close = false;
                        }
                    }
                }
                if close {
                    if let Some(state) = self.overview.take() {
                        self.backend_data.reset_buffers(&state.output);
                    }
                }
                if let Some(window) = window {
                    focus_window(self, &window, serial);
                }
            }
            return;
        }

        if state == wl_pointer::ButtonState::Pressed {
            self.update_keyboard_focus(self.pointer.current_location(), serial);

            let logo = self
                .seat
                .get_keyboard()
                .map(|keyboard| keyboard.modifier_state().logo)
                .unwrap_or(false);
            if logo && self.start_interactive_grab(button, serial) {
                let pointer = self.pointer.clone();
                pointer.button(
                    self,
                    &ButtonEvent {
                        button,
                        state: state.try_into().unwrap(),
                        serial,
                        time: evt.time_msec(),
                    },
                );
                pointer.frame(self);
                return;
            }

            // SSD windows have no client-side resize edges, so a thin strip of
            // the frame starts a compositor resize. Header clicks still move.
            //
            // Okna SSD nie mają własnych krawędzi resize, więc cienki pas ramki
            // zaczyna zmianę rozmiaru po stronie kompozytora. Pasek tytułu nadal
            // służy do przesuwania.
            if button == BTN_LEFT && !logo && self.start_ssd_resize_grab(serial) {
                let pointer = self.pointer.clone();
                pointer.button(
                    self,
                    &ButtonEvent {
                        button,
                        state: state.try_into().unwrap(),
                        serial,
                        time: evt.time_msec(),
                    },
                );
                pointer.frame(self);
                return;
            }
        }
        let pointer = self.pointer.clone();
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state: state.try_into().unwrap(),
                serial,
                time: evt.time_msec(),
            },
        );
        pointer.frame(self);
    }

    /// `Super + LPM` przesuwa okno, `Super + PPM` zmienia jego rozmiar.
    fn start_interactive_grab(&mut self, button: u32, serial: Serial) -> bool {
        if button != BTN_LEFT && button != BTN_RIGHT {
            return false;
        }
        if self.pointer.is_grabbed() {
            return false;
        }
        let location = self.pointer.current_location();
        if self.space.output_under(location).any(|output| {
            output
                .user_data()
                .get::<FullscreenSurface>()
                .and_then(|fullscreen| fullscreen.get())
                .is_some()
        }) {
            return false;
        }
        let window = self
            .space
            .element_under(location)
            .map(|(window, _)| window.clone());
        let Some(window) = window else {
            return false;
        };
        let Some(toplevel) = window.0.toplevel().cloned() else {
            return false;
        };
        let Some(mut initial_window_location) = self.space.element_location(&window) else {
            return false;
        };
        let geometry = window.geometry();

        // Przeciągnięcie zmaksymalizowanego okna najpierw je przywraca do
        // rozmiaru pływającego, z paskiem tytułu pod kursorem.
        let restored = restore_maximized_for_grab(self, &window, location);
        if let Some(location) = restored {
            initial_window_location = location;
        }

        let start_data = GrabStartData {
            focus: self.surface_under(location),
            button,
            location,
        };
        let pointer = self.pointer.clone();

        if button == BTN_LEFT {
            let grab = PointerMoveSurfaceGrab {
                start_data,
                window,
                initial_window_location,
                snap_zone: None,
                restore_from_maximized: restored.is_some(),
            };
            pointer.set_grab(self, grab, serial, Focus::Clear);
            return true;
        }

        let local = location - initial_window_location.to_f64();
        let edges = resize_edges(local, geometry.size);
        with_states(toplevel.wl_surface(), |states| {
            if let Some(data) = states.data_map.get::<RefCell<SurfaceData>>() {
                data.borrow_mut().resize_state = ResizeState::Resizing(ResizeData {
                    edges,
                    initial_window_location,
                    initial_window_size: geometry.size,
                });
            }
        });
        let grab = PointerResizeSurfaceGrab {
            start_data,
            window,
            edges,
            initial_window_location,
            initial_window_size: geometry.size,
            last_window_size: geometry.size,
        };
        pointer.set_grab(self, grab, serial, Focus::Clear);
        true
    }

    /// Starts resizing an SSD window when its frame border is grabbed with LMB.
    ///
    /// Header clicks are left alone so the window can still be moved. Maximized
    /// windows are skipped; restore them first with a title-bar drag.
    ///
    /// Rozpoczyna zmianę rozmiaru okna SSD, gdy złapany jest jego brzeg LPM.
    /// Kliknięcia w pasek tytułu zostają bez zmian, żeby nadal można było
    /// przesuwać okno. Zmaksymalizowane okna są pomijane — najpierw przywróć je
    /// przeciągnięciem paska tytułu.
    fn start_ssd_resize_grab(&mut self, serial: Serial) -> bool {
        let location = self.pointer.current_location();
        let window = self
            .space
            .elements()
            .rev()
            .find(|window| {
                // Najpierw zdejmij `RefMut` — `element_geometry` pyta o geometrię,
                // a ta znów sięga po `decoration_state()` (inaczej „RefCell already
                // borrowed” i panika całej sesji).
                let is_ssd = window.decoration_state().is_ssd;
                is_ssd
                    && self
                        .space
                        .element_geometry(window)
                        .map(|geometry| geometry.to_f64().contains(location))
                        .unwrap_or(false)
            })
            .cloned();
        let Some(window) = window else {
            return false;
        };
        let Some(toplevel) = window.0.toplevel().cloned() else {
            return false;
        };
        if toplevel
            .current_state()
            .states
            .contains(xdg_toplevel::State::Maximized)
        {
            return false;
        }
        let Some(geometry) = self.space.element_geometry(&window) else {
            return false;
        };
        let local = location - geometry.loc.to_f64();
        // The header is a move handle; only the content frame resizes.
        if local.y < HEADER_BAR_HEIGHT as f64 {
            return false;
        }
        let edges = ssd_resize_edges(local, geometry.size);
        if edges.is_empty() {
            return false;
        }
        let Some(initial_window_location) = self.space.element_location(&window) else {
            return false;
        };
        let content = window.geometry();
        with_states(toplevel.wl_surface(), |states| {
            if let Some(data) = states.data_map.get::<RefCell<SurfaceData>>() {
                data.borrow_mut().resize_state = ResizeState::Resizing(ResizeData {
                    edges,
                    initial_window_location,
                    initial_window_size: content.size,
                });
            }
        });
        let start_data = GrabStartData {
            focus: self.surface_under(location),
            button: BTN_LEFT,
            location,
        };
        let pointer = self.pointer.clone();
        let grab = PointerResizeSurfaceGrab {
            start_data,
            window,
            edges,
            initial_window_location,
            initial_window_size: content.size,
            last_window_size: content.size,
        };
        pointer.set_grab(self, grab, serial, Focus::Clear);
        true
    }

    /// True when the pointer is over the shell's input region (bar, launcher,
    /// popup or their popups/menus).
    ///
    /// Czy wskaźnik jest nad aktywnym obszarem powłoki (pasek, launcher, popup).
    fn pointer_over_shell(&self, location: Point<f64, Logical>) -> bool {
        let Some(output) = self.space.output_under(location).next().cloned() else {
            return false;
        };
        let Some(output_geo) = self.space.output_geometry(&output) else {
            return false;
        };
        let layers = layer_map_for_output(&output);
        let local = location - output_geo.loc.to_f64();
        for layer in layers
            .layers_on(WlrLayer::Overlay)
            .chain(layers.layers_on(WlrLayer::Top))
        {
            if layer.namespace() != "luna-shell" {
                continue;
            }
            let Some(geo) = layers.layer_geometry(layer) else {
                continue;
            };
            if layer
                .surface_under(local - geo.loc.to_f64(), WindowSurfaceType::ALL)
                .is_some()
            {
                return true;
            }
        }
        false
    }

    fn update_keyboard_focus(&mut self, location: Point<f64, Logical>, serial: Serial) {
        if self.overview.is_some() {
            return;
        }
        let keyboard = self.seat.get_keyboard().unwrap();
        let touch = self.seat.get_touch();
        if self.pointer.is_grabbed()
            || keyboard.is_grabbed()
            || touch.map(|touch| touch.is_grabbed()).unwrap_or(false)
        {
            return;
        }

        // A press outside the shell's surface dismisses the open popup without
        // stealing the click from the window underneath. This covers both the
        // launcher (pointer region: bar + card) and panel popups (Quick Panel,
        // Wi-Fi, calendar…), which may not cover the clicked area of the screen.
        //
        // Klik poza powierzchnią powłoki zamyka otwarty popup, nie zabierając
        // kliknięcia oknu poniżej. Obejmuje to launcher (pasek + karta) oraz
        // popupy panelu (Quick Panel, Wi-Fi, kalendarz…), które mogą nie
        // pokrywać klikniętego fragmentu ekranu.
        let over_shell = self.pointer_over_shell(location);
        let mut dismissed_launcher = false;
        if self.launcher_open && !over_shell {
            self.launcher_open = false;
            self.panel_popup_open = false;
            dismissed_launcher = true;
            self.shell_command("launcher-dismiss");
        } else if self.panel_popup_open && !over_shell {
            self.panel_popup_open = false;
            self.shell_command("panel-dismiss");
        }

        let output = self.space.output_under(location).next().cloned();
        if let Some(output) = output.as_ref() {
            let output_geo = self.space.output_geometry(output).unwrap();
            if let Some(window) = output
                .user_data()
                .get::<FullscreenSurface>()
                .and_then(|fullscreen| fullscreen.get())
            {
                if window
                    .surface_under(location - output_geo.loc.to_f64(), WindowSurfaceType::ALL)
                    .is_some()
                {
                    focus_window(self, &window, serial);
                    return;
                }
            }

            let layers = layer_map_for_output(output);
            if let Some(layer) = layers
                .layer_under(WlrLayer::Overlay, location - output_geo.loc.to_f64())
                .or_else(|| layers.layer_under(WlrLayer::Top, location - output_geo.loc.to_f64()))
            {
                if layer.can_receive_keyboard_focus()
                    && layer
                        .surface_under(
                            location
                                - output_geo.loc.to_f64()
                                - layers.layer_geometry(layer).unwrap().loc.to_f64(),
                            WindowSurfaceType::ALL,
                        )
                        .is_some()
                {
                    keyboard.set_focus(self, Some(layer.clone().into()), serial);
                    self.focused_window = None;
                    return;
                }
            }
        }

        if let Some((window, _)) = self.space.element_under(location) {
            let window = window.clone();
            focus_window(self, &window, serial);
            return;
        }

        if let Some(output) = output.as_ref() {
            let output_geo = self.space.output_geometry(output).unwrap();
            let layers = layer_map_for_output(output);
            if let Some(layer) = layers
                .layer_under(WlrLayer::Bottom, location - output_geo.loc.to_f64())
                .or_else(|| {
                    layers.layer_under(WlrLayer::Background, location - output_geo.loc.to_f64())
                })
            {
                if layer.can_receive_keyboard_focus()
                    && layer
                        .surface_under(
                            location
                                - output_geo.loc.to_f64()
                                - layers.layer_geometry(layer).unwrap().loc.to_f64(),
                            WindowSurfaceType::ALL,
                        )
                        .is_some()
                {
                    keyboard.set_focus(self, Some(layer.clone().into()), serial);
                    self.focused_window = None;
                    return;
                }
            }
        }

        // Klik na pustą tapetę poza launcherem: zdejmij focus klawiatury z warstwy
        // `luna-shell`, żeby Wayland wysłał też `wl_keyboard.leave` (podwójna gwarancja
        // zamknięcia launchera nawet przy wyścigu gniazda).
        if dismissed_launcher {
            keyboard.set_focus(self, None, serial);
        }
    }

    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(PointerFocusTarget, Point<f64, Logical>)> {
        if self.overview.is_some() {
            return None;
        }
        let output = self.space.outputs().find(|output| {
            self.space
                .output_geometry(output)
                .map(|geometry| geometry.contains(pos.to_i32_round()))
                .unwrap_or(false)
        })?;
        let output_geo = self.space.output_geometry(output).unwrap();
        let layers = layer_map_for_output(output);

        let mut under = None;
        if let Some((surface, loc)) = output
            .user_data()
            .get::<FullscreenSurface>()
            .and_then(|fullscreen| fullscreen.get())
            .and_then(|window| {
                window.surface_under(pos - output_geo.loc.to_f64(), WindowSurfaceType::ALL)
            })
        {
            under = Some((surface, loc + output_geo.loc));
        } else if let Some(focus) = layers
            .layer_under(WlrLayer::Overlay, pos - output_geo.loc.to_f64())
            .or_else(|| layers.layer_under(WlrLayer::Top, pos - output_geo.loc.to_f64()))
            .and_then(|layer| {
                let layer_loc = layers.layer_geometry(layer).unwrap().loc;
                layer
                    .surface_under(
                        pos - output_geo.loc.to_f64() - layer_loc.to_f64(),
                        WindowSurfaceType::ALL,
                    )
                    .map(|(surface, loc)| {
                        (
                            PointerFocusTarget::from(surface),
                            loc + layer_loc + output_geo.loc,
                        )
                    })
            })
        {
            under = Some(focus);
        } else if let Some(focus) = self.space.element_under(pos).and_then(|(window, loc)| {
            window
                .surface_under(pos - loc.to_f64(), WindowSurfaceType::ALL)
                .map(|(surface, surface_loc)| (surface, surface_loc + loc))
        }) {
            under = Some(focus);
        } else if let Some(focus) = layers
            .layer_under(WlrLayer::Bottom, pos - output_geo.loc.to_f64())
            .or_else(|| layers.layer_under(WlrLayer::Background, pos - output_geo.loc.to_f64()))
            .and_then(|layer| {
                let layer_loc = layers.layer_geometry(layer).unwrap().loc;
                layer
                    .surface_under(
                        pos - output_geo.loc.to_f64() - layer_loc.to_f64(),
                        WindowSurfaceType::ALL,
                    )
                    .map(|(surface, loc)| {
                        (
                            PointerFocusTarget::from(surface),
                            loc + layer_loc + output_geo.loc,
                        )
                    })
            })
        {
            under = Some(focus);
        }
        under.map(|(surface, location)| (surface, location.to_f64()))
    }

    fn on_pointer_axis<B: InputBackend>(&mut self, evt: B::PointerAxisEvent) {
        if self.overview.is_some() || self.unresponsive.dialog.is_some() {
            return;
        }
        let horizontal_amount = evt
            .amount(Axis::Horizontal)
            .unwrap_or_else(|| evt.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.);
        let vertical_amount = evt
            .amount(Axis::Vertical)
            .unwrap_or_else(|| evt.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.);
        let horizontal_amount_discrete = evt.amount_v120(Axis::Horizontal);
        let vertical_amount_discrete = evt.amount_v120(Axis::Vertical);

        let mut frame = AxisFrame::new(evt.time_msec()).source(evt.source());
        if horizontal_amount != 0.0 {
            frame = frame
                .relative_direction(Axis::Horizontal, evt.relative_direction(Axis::Horizontal));
            frame = frame.value(Axis::Horizontal, horizontal_amount);
            if let Some(discrete) = horizontal_amount_discrete {
                frame = frame.v120(Axis::Horizontal, discrete as i32);
            }
        }
        if vertical_amount != 0.0 {
            frame =
                frame.relative_direction(Axis::Vertical, evt.relative_direction(Axis::Vertical));
            frame = frame.value(Axis::Vertical, vertical_amount);
            if let Some(discrete) = vertical_amount_discrete {
                frame = frame.v120(Axis::Vertical, discrete as i32);
            }
        }
        if evt.source() == AxisSource::Finger {
            if evt.amount(Axis::Horizontal) == Some(0.0) {
                frame = frame.stop(Axis::Horizontal);
            }
            if evt.amount(Axis::Vertical) == Some(0.0) {
                frame = frame.stop(Axis::Vertical);
            }
        }
        let pointer = self.pointer.clone();
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    pub fn process_input_event_windowed<B: InputBackend>(
        &mut self,
        event: InputEvent<B>,
        output_name: &str,
    ) {
        match event {
            InputEvent::Keyboard { event } => {
                let action = self.keyboard_key_to_action::<B>(event);
                self.process_common_key_action(action);
            }
            InputEvent::PointerMotionAbsolute { event } => {
                let output = self
                    .space
                    .outputs()
                    .find(|output| output.name() == output_name)
                    .cloned();
                if let Some(output) = output {
                    self.on_pointer_move_absolute_windowed::<B>(event, &output);
                }
            }
            InputEvent::PointerButton { event } => self.on_pointer_button::<B>(event),
            InputEvent::PointerAxis { event } => self.on_pointer_axis::<B>(event),
            _ => {}
        }
        // Input changes the cursor or focused surface; ask the output for a
        // frame explicitly because idle outputs are damage-driven.
        //
        // Wejście zmienia kursor albo aktywną powierzchnię; prosimy wyjście o
        // klatkę, bo bezczynne wyjścia rysują tylko po uszkodzeniu.
        if let Some(output) = self
            .space
            .outputs()
            .find(|output| output.name() == output_name)
            .cloned()
        {
            self.backend_data.request_repaint(&output);
        }
    }

    fn on_pointer_move_absolute_windowed<B: InputBackend>(
        &mut self,
        evt: B::PointerMotionAbsoluteEvent,
        output: &Output,
    ) {
        let output_geo = self.space.output_geometry(output).unwrap();
        let pos = evt.position_transformed(output_geo.size) + output_geo.loc.to_f64();
        let serial = SCOUNTER.next_serial();

        if self.unresponsive.dialog.is_some() {
            self.update_unresponsive_hover(pos);
            let pointer = self.pointer.clone();
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location: pos,
                    serial,
                    time: evt.time_msec(),
                },
            );
            pointer.frame(self);
            return;
        }

        if self.region_select.is_some() {
            self.update_region_select(pos, serial, evt.time_msec());
            return;
        }

        if self.config.focus_policy == FocusPolicy::Hover {
            self.hover_focus(pos, serial);
        }

        let pointer = self.pointer.clone();
        let under = self.surface_under(pos);
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pos,
                serial,
                time: evt.time_msec(),
            },
        );
        pointer.frame(self);

        self.update_hot_corners(pos);
    }

    fn hover_focus(&mut self, location: Point<f64, Logical>, serial: Serial) {
        if self.overview.is_some() || self.unresponsive.dialog.is_some() {
            return;
        }
        if self.pointer.is_grabbed() {
            return;
        }
        if let Some((window, _)) = self.space.element_under(location) {
            if window.id() != self.focused_window {
                let window = window.clone();
                focus_window(self, &window, serial);
            }
        }
    }

    pub fn release_all_keys(&mut self) {
        // Forced releases must also forget the duplicate-press bookkeeping,
        // otherwise a key that was down when focus changed would stay marked
        // as recently pressed.
        //
        // Wymuszone zwolnienia muszą też wyczyścić rejestr zdublowanych
        // wciśnięć; inaczej klawisz trzymany w chwili zmiany focusu zostałby
        // oznaczony jako świeżo wciśnięty.
        self.recent_key_presses.clear();
        let keyboard = self.seat.get_keyboard().unwrap();
        for keycode in keyboard.pressed_keys() {
            keyboard.input(
                self,
                keycode,
                KeyState::Released,
                SCOUNTER.next_serial(),
                0,
                |_, _, _| FilterResult::Forward::<bool>,
            );
        }
    }

    /// Bounding box of every output in global logical coordinates.
    ///
    /// The hot corners belong to the whole desktop, not to a single monitor, so
    /// the physical seam between two screens never counts as a corner.
    ///
    /// Obrys wszystkich wyjść w globalnych współrzędnych logicznych. Gorące rogi
    /// należą do całego pulpitu, a nie do jednego monitora, więc szew między dwoma
    /// ekranami nigdy nie jest rogiem.
    fn output_bounding_box(&self) -> Option<Rectangle<i32, Logical>> {
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;
        let mut any = false;
        for geo in self
            .space
            .outputs()
            .filter_map(|output| self.space.output_geometry(output))
        {
            any = true;
            min_x = min_x.min(geo.loc.x);
            min_y = min_y.min(geo.loc.y);
            max_x = max_x.max(geo.loc.x + geo.size.w);
            max_y = max_y.max(geo.loc.y + geo.size.h);
        }
        if !any {
            return None;
        }
        Some(Rectangle::new(
            (min_x, min_y).into(),
            (max_x - min_x, max_y - min_y).into(),
        ))
    }

    /// Fires workspace/overview hot-corner actions once per entry, after a short
    /// dwell so merely passing through the corner does not trigger them.
    ///
    /// A small arm zone starts the dwell; the action fires only if the pointer
    /// stays inside it for [`CORNER_DELAY_MS`]. Leaving the arm zone cancels the
    /// pending action, and the same corner re-arms only after the pointer leaves
    /// the larger release zone.
    ///
    /// Odpala akcje gorących rogów (przestrzenie/podgląd) raz na wejście, po
    /// krótkim opóźnieniu — samo przejście przez róg nic nie robi. Mała strefa
    /// uzbraja opóźnienie; opuszczenie jej anuluje akcję, a ten sam róg znów
    /// zadziała dopiero po wyjściu z większej strefy zwalniania.
    fn update_hot_corners(&mut self, pointer_location: Point<f64, Logical>) {
        let Some(area) = self.output_bounding_box() else {
            return;
        };
        let pos = pointer_location.to_i32_round();
        self.pointer_location = Some(pos);

        // While the switcher is open it owns the pointer; never trigger corners.
        // Keep the latch as-is so closing it while the pointer still rests in the
        // corner does not immediately reopen it.
        //
        // Gdy przełącznik jest otwarty, przejmuje wskaźnik; nie odpalamy rogów.
        // Zostawiamy blokadę bez zmian, żeby zamknięcie przy kursorze w rogu nie
        // otwierało go od razu ponownie.
        if self.overview.is_some() {
            self.cancel_corner_timer();
            return;
        }

        // Leaving the release zone clears the latch and any pending dwell.
        if let Some(armed) = self.corner_armed {
            if crate::wm::workspace::hot_corner(area, pos, crate::wm::workspace::CORNER_RELEASE)
                != Some(armed)
            {
                self.corner_armed = None;
                self.cancel_corner_timer();
            }
        }

        let arm = crate::wm::workspace::hot_corner(area, pos, crate::wm::workspace::CORNER_ARM);

        // A pending timer survives only while the pointer stays in the same arm zone.
        let pending = self.corner_timer.as_ref().map(|(_, corner)| *corner);
        if let Some(pending) = pending {
            if arm != Some(pending) {
                self.cancel_corner_timer();
            } else {
                return;
            }
        }

        let Some(corner) = arm else {
            return;
        };
        // The action already fired for this entry; wait for the release zone.
        if self.corner_armed == Some(corner) {
            return;
        }
        self.schedule_corner(corner);
    }

    /// Starts the dwell timer for `corner`, cancelling an older one first.
    ///
    /// Uruchamia timer opóźnienia dla rogu, najpierw anulując poprzedni.
    fn schedule_corner(&mut self, corner: crate::wm::workspace::HotCorner) {
        self.cancel_corner_timer();
        let delay = Duration::from_millis(crate::wm::workspace::CORNER_DELAY_MS);
        let token = match self.handle.insert_source(
            Timer::from_duration(delay),
            move |_, _, data: &mut SeleneState<BackendData>| {
                data.fire_hot_corner(corner);
                TimeoutAction::Drop
            },
        ) {
            Ok(token) => token,
            Err(err) => {
                warn!("nie udało się zaplanować opóźnienia gorącego rogu: {err}");
                return;
            }
        };
        self.corner_timer = Some((token, corner));
    }

    /// Cancels a pending dwell timer, if any.
    ///
    /// Anuluje zaplanowany timer opóźnienia, jeśli istnieje.
    fn cancel_corner_timer(&mut self) {
        if let Some((token, _)) = self.corner_timer.take() {
            self.handle.remove(token);
        }
    }

    /// Fires the corner action if the pointer is still resting in that corner.
    ///
    /// Odpala akcję rogu, jeśli kursor nadal stoi w tym rogu.
    fn fire_hot_corner(&mut self, corner: crate::wm::workspace::HotCorner) {
        self.corner_timer = None;
        if self.overview.is_some()
            || self.corner_armed.is_some()
            || self.unresponsive.dialog.is_some()
        {
            return;
        }
        let Some(area) = self.output_bounding_box() else {
            return;
        };
        let Some(pos) = self.pointer_location else {
            return;
        };
        if crate::wm::workspace::hot_corner(area, pos, crate::wm::workspace::CORNER_ARM)
            != Some(corner)
        {
            return;
        }
        self.corner_armed = Some(corner);

        match corner {
            crate::wm::workspace::HotCorner::Overview => {
                if self.workspace_layout.overview_corner() {
                    // `open_overview` enforces the switcher cooldown itself.
                    //
                    // `open_overview` sam pilnuje cooldownu przełącznika.
                    self.toggle_overview();
                    info!("podgląd otwarty z lewego górnego rogu");
                }
            }
            crate::wm::workspace::HotCorner::PreviousWorkspace => {
                if self.workspace_layout.corner_switch() {
                    let target = self.current_workspace.saturating_sub(1);
                    crate::wm::workspace::switch_workspace(self, target);
                }
            }
            crate::wm::workspace::HotCorner::NextWorkspace => {
                if self.workspace_layout.corner_switch() {
                    let target = self.current_workspace + 1;
                    crate::wm::workspace::switch_workspace(self, target);
                }
            }
        }
    }

    fn clamp_coords(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        if self.space.outputs().next().is_none() {
            return pos;
        }
        let (pos_x, pos_y) = pos.into();
        let max_x = self.space.outputs().fold(0, |acc, output| {
            acc + self.space.output_geometry(output).unwrap().size.w
        });
        let clamped_x = pos_x.clamp(0.0, max_x as f64);
        let max_y = self
            .space
            .outputs()
            .find(|output| {
                self.space
                    .output_geometry(output)
                    .map(|geometry| geometry.contains((clamped_x as i32, 0)))
                    .unwrap_or(false)
            })
            .map(|output| self.space.output_geometry(output).unwrap().size.h);

        match max_y {
            Some(max_y) => (clamped_x, pos_y.clamp(0.0, max_y as f64)).into(),
            None => (clamped_x, pos_y).into(),
        }
    }
}

impl SeleneState<UdevData> {
    pub fn process_input_event<B: InputBackend>(
        &mut self,
        dh: &DisplayHandle,
        event: InputEvent<B>,
    ) {
        let before = self
            .space
            .output_under(self.pointer.current_location())
            .next()
            .cloned();
        match event {
            InputEvent::Keyboard { event, .. } => {
                let action = self.keyboard_key_to_action::<B>(event);
                self.process_common_key_action(action);
            }
            InputEvent::PointerMotion { event, .. } => self.on_pointer_move::<B>(dh, event),
            InputEvent::PointerMotionAbsolute { event, .. } => {
                self.on_pointer_move_absolute::<B>(dh, event)
            }
            InputEvent::PointerButton { event, .. } => self.on_pointer_button::<B>(event),
            InputEvent::PointerAxis { event, .. } => self.on_pointer_axis::<B>(event),
            InputEvent::TouchDown { event } => self.on_touch_down::<B>(event),
            InputEvent::TouchUp { event } => self.on_touch_up::<B>(event),
            InputEvent::TouchMotion { event } => self.on_touch_motion::<B>(event),
            InputEvent::TouchFrame { event } => self.on_touch_frame::<B>(event),
            InputEvent::TouchCancel { event } => self.on_touch_cancel::<B>(event),
            InputEvent::DeviceAdded { device }
                if device.has_capability(smithay::backend::input::DeviceCapability::Touch)
                    && self.seat.get_touch().is_none() =>
            {
                self.seat.add_touch();
            }
            _ => {}
        }
        // The pointer may have crossed into another output: repaint both the
        // old and the new one so the cursor is cleared where it left.
        //
        // Kursor mógł przejść na inne wyjście: odświeżamy stare i nowe, żeby
        // zniknął z poprzedniego ekranu.
        let after = self
            .space
            .output_under(self.pointer.current_location())
            .next()
            .cloned();
        let mut outputs: Vec<Output> = Vec::new();
        for output in [before, after].into_iter().flatten() {
            if !outputs
                .iter()
                .any(|existing| existing.name() == output.name())
            {
                outputs.push(output);
            }
        }
        if outputs.is_empty() {
            if let Some(output) = active_output(self) {
                outputs.push(output);
            }
        }
        for output in outputs {
            self.backend_data.request_repaint(&output);
        }
    }

    fn on_pointer_move<B: InputBackend>(
        &mut self,
        _dh: &DisplayHandle,
        evt: B::PointerMotionEvent,
    ) {
        let mut pointer_location = self.pointer.current_location();
        let serial = SCOUNTER.next_serial();

        if self.unresponsive.dialog.is_some() {
            let location = self.clamp_coords(pointer_location + evt.delta());
            self.update_unresponsive_hover(location);
            let pointer = self.pointer.clone();
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location,
                    serial,
                    time: evt.time_msec(),
                },
            );
            pointer.frame(self);
            return;
        }

        if self.region_select.is_some() {
            let location = self.clamp_coords(pointer_location + evt.delta());
            self.update_region_select(location, serial, evt.time_msec());
            return;
        }

        if self.overview.is_some() {
            pointer_location += evt.delta();
            pointer_location = self.clamp_coords(pointer_location);
            self.update_overview_hover(pointer_location);
            let pointer = self.pointer.clone();
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location: pointer_location,
                    serial,
                    time: evt.time_msec(),
                },
            );
            pointer.frame(self);
            return;
        }

        let pointer = self.pointer.clone();
        let under = self.surface_under(pointer_location);

        let mut pointer_locked = false;
        let mut pointer_confined = false;
        let mut confine_region = None;
        if let Some((surface, surface_loc)) = under
            .as_ref()
            .and_then(|(target, location)| Some((target.wl_surface()?, location)))
        {
            with_pointer_constraint(&surface, &pointer, |constraint| {
                if let Some(constraint) = constraint {
                    if constraint.is_active()
                        && constraint.region().map_or(true, |region| {
                            region.contains((pointer_location - *surface_loc).to_i32_round())
                        })
                    {
                        match &*constraint {
                            PointerConstraint::Locked(_) => pointer_locked = true,
                            PointerConstraint::Confined(confined) => {
                                pointer_confined = true;
                                confine_region = confined.region().cloned();
                            }
                        }
                    }
                }
            });
        }

        pointer.relative_motion(
            self,
            under.clone(),
            &smithay::input::pointer::RelativeMotionEvent {
                delta: evt.delta(),
                delta_unaccel: evt.delta_unaccel(),
                utime: evt.time(),
            },
        );

        if pointer_locked {
            pointer.frame(self);
            return;
        }

        pointer_location += evt.delta();
        pointer_location = self.clamp_coords(pointer_location);

        let new_under = self.surface_under(pointer_location);
        if pointer_confined {
            if let Some((surface, surface_loc)) = &under {
                if new_under.as_ref().and_then(|(under, _)| under.wl_surface())
                    != surface.wl_surface()
                {
                    pointer.frame(self);
                    return;
                }
                if let Some(region) = confine_region {
                    if !region.contains((pointer_location - *surface_loc).to_i32_round()) {
                        pointer.frame(self);
                        return;
                    }
                }
            }
        }

        if self.config.focus_policy == FocusPolicy::Hover {
            self.hover_focus(pointer_location, serial);
        }

        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pointer_location,
                serial,
                time: evt.time_msec(),
            },
        );
        pointer.frame(self);

        if let Some((under, surface_location)) = new_under
            .and_then(|(target, location)| Some((target.wl_surface()?.into_owned(), location)))
        {
            with_pointer_constraint(&under, &pointer, |constraint| {
                if let Some(constraint) = constraint {
                    if !constraint.is_active() {
                        let point = (pointer_location - surface_location).to_i32_round();
                        if constraint
                            .region()
                            .map_or(true, |region| region.contains(point))
                        {
                            constraint.activate();
                        }
                    }
                }
            });
        }

        self.update_hot_corners(pointer_location);
    }

    fn on_pointer_move_absolute<B: InputBackend>(
        &mut self,
        _dh: &DisplayHandle,
        evt: B::PointerMotionAbsoluteEvent,
    ) {
        let serial = SCOUNTER.next_serial();
        let max_x = self.space.outputs().fold(0, |acc, output| {
            acc + self.space.output_geometry(output).unwrap().size.w
        });
        let max_h_output = self
            .space
            .outputs()
            .max_by_key(|output| self.space.output_geometry(output).unwrap().size.h)
            .unwrap();
        let max_y = self.space.output_geometry(max_h_output).unwrap().size.h;
        let mut pointer_location = (evt.x_transformed(max_x), evt.y_transformed(max_y)).into();
        pointer_location = self.clamp_coords(pointer_location);

        if self.unresponsive.dialog.is_some() {
            self.update_unresponsive_hover(pointer_location);
            let pointer = self.pointer.clone();
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location: pointer_location,
                    serial,
                    time: evt.time_msec(),
                },
            );
            pointer.frame(self);
            return;
        }

        if self.region_select.is_some() {
            self.update_region_select(pointer_location, serial, evt.time_msec());
            return;
        }

        if self.overview.is_some() {
            self.update_overview_hover(pointer_location);
            let pointer = self.pointer.clone();
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location: pointer_location,
                    serial,
                    time: evt.time_msec(),
                },
            );
            pointer.frame(self);
            return;
        }

        if self.config.focus_policy == FocusPolicy::Hover {
            self.hover_focus(pointer_location, serial);
        }

        let pointer = self.pointer.clone();
        let under = self.surface_under(pointer_location);
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pointer_location,
                serial,
                time: evt.time_msec(),
            },
        );
        pointer.frame(self);

        self.update_hot_corners(pointer_location);
    }

    fn touch_location_transformed<B: InputBackend, E: AbsolutePositionEvent<B>>(
        &self,
        evt: &E,
    ) -> Option<Point<f64, Logical>> {
        let output = self
            .space
            .outputs()
            .find(|output| output.name().starts_with("eDP"))
            .or_else(|| self.space.outputs().next())?;
        let output_geometry = self.space.output_geometry(output)?;
        let transform = output.current_transform();
        let size = transform.invert().transform_size(output_geometry.size);
        Some(
            transform.transform_point_in(evt.position_transformed(size), &size.to_f64())
                + output_geometry.loc.to_f64(),
        )
    }

    fn on_touch_down<B: InputBackend>(&mut self, evt: B::TouchDownEvent) {
        if self.unresponsive.dialog.is_some() {
            return;
        }
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        let Some(location) = self.touch_location_transformed(&evt) else {
            return;
        };
        let serial = SCOUNTER.next_serial();
        self.update_keyboard_focus(location, serial);
        let under = self.surface_under(location);
        handle.down(
            self,
            under,
            &DownEvent {
                slot: evt.slot(),
                location,
                serial,
                time: evt.time_msec(),
            },
        );
    }

    fn on_touch_up<B: InputBackend>(&mut self, evt: B::TouchUpEvent) {
        if self.unresponsive.dialog.is_some() {
            return;
        }
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        handle.up(
            self,
            &UpEvent {
                slot: evt.slot(),
                serial: SCOUNTER.next_serial(),
                time: evt.time_msec(),
            },
        );
    }

    fn on_touch_motion<B: InputBackend>(&mut self, evt: B::TouchMotionEvent) {
        if self.unresponsive.dialog.is_some() {
            return;
        }
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        let Some(location) = self.touch_location_transformed(&evt) else {
            return;
        };
        let under = self.surface_under(location);
        handle.motion(
            self,
            under,
            &smithay::input::touch::MotionEvent {
                slot: evt.slot(),
                location,
                time: evt.time_msec(),
            },
        );
    }

    fn on_touch_frame<B: InputBackend>(&mut self, _evt: B::TouchFrameEvent) {
        if let Some(handle) = self.seat.get_touch() {
            handle.frame(self);
        }
    }

    fn on_touch_cancel<B: InputBackend>(&mut self, _evt: B::TouchCancelEvent) {
        if let Some(handle) = self.seat.get_touch() {
            handle.cancel(self);
        }
    }
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

/// Picks the edge/corner from the cursor position inside the window.
///
/// Wybiera krawędź/narożnik na podstawie pozycji kursora w oknie.
/// Resize edges for the thin frame strip of an SSD window.
///
/// Krawędzie zmiany rozmiaru dla cienkiego pasa ramki okna SSD.
fn ssd_resize_edges(local: Point<f64, Logical>, size: Size<i32, Logical>) -> ResizeEdge {
    const BORDER: f64 = 6.0;
    let mut edges = ResizeEdge::NONE;
    if local.x <= BORDER {
        edges |= ResizeEdge::LEFT;
    } else if local.x >= size.w as f64 - BORDER {
        edges |= ResizeEdge::RIGHT;
    }
    if local.y >= size.h as f64 - BORDER {
        edges |= ResizeEdge::BOTTOM;
    }
    edges
}

fn resize_edges(local: Point<f64, Logical>, size: Size<i32, Logical>) -> ResizeEdge {
    const MARGIN: f64 = 10.0;
    let mut edges = ResizeEdge::NONE;
    if local.x <= MARGIN {
        edges |= ResizeEdge::LEFT;
    } else if local.x >= size.w as f64 - MARGIN {
        edges |= ResizeEdge::RIGHT;
    }
    if local.y <= MARGIN {
        edges |= ResizeEdge::TOP;
    } else if local.y >= size.h as f64 - MARGIN {
        edges |= ResizeEdge::BOTTOM;
    }
    if edges.is_empty() {
        edges = ResizeEdge::BOTTOM_RIGHT;
    }
    edges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_presses_are_dropped_but_repeat_and_retype_survive() {
        let mut recent = HashMap::new();
        let t0 = Instant::now();
        let key = Keycode::new(38); // KEY_A

        // First press goes through.
        assert!(!duplicate_press_at(&mut recent, key, t0));
        // The same key reported again a couple of milliseconds later (second
        // HID interface of one physical keyboard) is dropped.
        assert!(duplicate_press_at(
            &mut recent,
            key,
            t0 + Duration::from_millis(2)
        ));
        // Auto-repeat arrives well after the window and must still work.
        assert!(!duplicate_press_at(
            &mut recent,
            key,
            t0 + Duration::from_millis(60)
        ));
        // A release clears the key, so retyping it works.
        recent.remove(&key.raw());
        assert!(!duplicate_press_at(
            &mut recent,
            key,
            t0 + Duration::from_millis(62)
        ));
        // A different key pressed at the same moment is never affected.
        assert!(!duplicate_press_at(
            &mut recent,
            Keycode::new(39),
            t0 + Duration::from_millis(63)
        ));
    }

    #[test]
    fn resize_edges_pick_corners_and_edges() {
        let size = Size::from((100, 50));

        assert_eq!(
            resize_edges(Point::from((1.0, 1.0)), size),
            ResizeEdge::TOP_LEFT
        );
        assert_eq!(
            resize_edges(Point::from((99.0, 49.0)), size),
            ResizeEdge::BOTTOM_RIGHT
        );
        assert_eq!(
            resize_edges(Point::from((50.0, 1.0)), size),
            ResizeEdge::TOP
        );
        assert_eq!(
            resize_edges(Point::from((1.0, 25.0)), size),
            ResizeEdge::LEFT
        );
        // Środek okna nie jest krawędzią — bierzemy prawy dolny róg.
        assert_eq!(
            resize_edges(Point::from((50.0, 25.0)), size),
            ResizeEdge::BOTTOM_RIGHT
        );
    }

    #[test]
    fn ssd_resize_edges_use_side_and_bottom_strips() {
        let size = Size::from((100, 100));
        assert_eq!(
            ssd_resize_edges(Point::from((4.0, 50.0)), size),
            ResizeEdge::LEFT
        );
        assert_eq!(
            ssd_resize_edges(Point::from((96.0, 50.0)), size),
            ResizeEdge::RIGHT
        );
        assert_eq!(
            ssd_resize_edges(Point::from((50.0, 97.0)), size),
            ResizeEdge::BOTTOM
        );
        assert_eq!(
            ssd_resize_edges(Point::from((4.0, 97.0)), size),
            ResizeEdge::BOTTOM_LEFT
        );
        // The middle, and the title-bar strip along the top, do not resize.
        assert!(ssd_resize_edges(Point::from((50.0, 50.0)), size).is_empty());
        assert!(ssd_resize_edges(Point::from((50.0, 2.0)), size).is_empty());
    }
}
