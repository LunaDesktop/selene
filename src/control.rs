//! Compatibility control socket `$XDG_RUNTIME_DIR/luna-control`.
//!
//! Luna Settings and `luna-shell` talk to the compositor with short text lines.
//! The new Selene keeps that protocol so workspaces, live renames, input repeat
//! and output layout changes work without restarting the session.
//!
//! Zgodnościowe gniazdo sterowania `luna-control`. Ustawienia i pasek wysyłają
//! krótkie linie tekstu; nowy Selene obsługuje ten protokół, żeby przestrzenie,
//! zmiany nazw, powtarzanie klawiszy i układ wyjść działały bez restartu sesji.

use std::{
    fs::Permissions,
    io::{self, Read},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    time::Duration,
};

use smithay::{
    reexports::calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction},
    utils::SERIAL_COUNTER,
};
use tracing::{info, warn};

use crate::{
    state::{Backend, PreviewJob, SeleneState},
    wm::{
        window_manager::{active_output, focus_window},
        workspace,
    },
};

/// Binds the socket and registers its listener with calloop.
///
/// Wiąże gniazdo i rejestruje nasłuch w calloop.
pub fn start<BackendData: Backend + 'static>(
    handle: &LoopHandle<'static, SeleneState<BackendData>>,
) -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = std::env::var_os("SELENE_CONTROL_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(runtime).join("luna-control"));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).ok()?;
    listener.set_nonblocking(true).ok()?;
    let _ = std::fs::set_permissions(&path, Permissions::from_mode(0o600));
    info!(path = %path.display(), "gniazdo sterowania luna-control gotowe");

    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, state| {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => handle_client(state, stream),
                        Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) => {
                            warn!(?err, "luna-control: błąd accept()");
                            break;
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .ok()?;

    Some(path)
}

fn handle_client<BackendData: Backend>(
    state: &mut SeleneState<BackendData>,
    mut stream: UnixStream,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let mut buffer = [0u8; 4096];
    let mut text = String::new();
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                text.push_str(&String::from_utf8_lossy(&buffer[..read]));
                if text.contains('\n') {
                    break;
                }
            }
            Err(ref err)
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(_) => break,
        }
    }

    for line in text.lines() {
        handle_line(state, line.trim());
    }
}

fn handle_line<BackendData: Backend>(state: &mut SeleneState<BackendData>, line: &str) {
    if line.is_empty() {
        return;
    }
    // Commands may use a space or a tab after the verb (`preview` and
    // `minimize` send tab-separated fields). Split at the earliest separator.
    //
    // Polecenia mogą mieć po nazwie spację albo tabulator („preview” i
    // „minimize” wysyłają pola rozdzielone tabulatorami). Dzielimy na pierwszym
    // separatorze.
    let (command, rest) = match line.find([' ', '\t']) {
        Some(index) => (&line[..index], &line[index + 1..]),
        None => (line, ""),
    };
    match command {
        "workspace-count" => {
            if let Ok(count) = rest.trim().parse::<usize>() {
                workspace::set_workspace_count(state, count);
                info!(
                    count = state.workspace_layout.count(),
                    "luna-control: workspace-count"
                );
            }
        }
        "workspace-switch" => {
            if let Ok(index) = rest.trim().parse::<usize>() {
                workspace::switch_workspace(state, index);
                info!(index = index + 1, "luna-control: workspace-switch");
            }
        }
        "workspace-name" => {
            let (index, name) = rest.split_once(' ').unwrap_or((rest, ""));
            if let Ok(index) = index.parse::<usize>() {
                workspace::set_workspace_name(state, index, name);
                info!(index = index + 1, "luna-control: workspace-name");
            }
        }
        "workspace-corner" => {
            workspace::set_corner_switch(state, matches!(rest.trim(), "1" | "true" | "on"));
        }
        "workspace-overview-corner" => {
            workspace::set_overview_corner(state, matches!(rest.trim(), "1" | "true" | "on"));
        }
        "move-to-workspace" => {
            let (index, title) = rest.split_once(' ').unwrap_or((rest, ""));
            if let Ok(index) = index.parse::<usize>() {
                if !workspace::move_window_by_title(state, title, index) {
                    warn!(title, "luna-control: nie znaleziono okna do przeniesienia");
                }
            }
        }
        "input" => handle_input(state, rest.trim()),
        "idle-reload" => {
            // Idle timers are not migrated yet; accepting the command keeps the
            // Settings switch functional for future work.
            //
            // Timery bezczynności nie są jeszcze przeniesione; przyjęcie polecenia
            // pozwala zachować działanie przełącznika w Ustawieniach.
            info!("luna-control: idle-reload (bez aktywnego idle w tej wersji)");
        }
        "power-saver" => {
            info!(value = rest.trim(), "luna-control: power-saver");
        }
        "night-light" => {
            info!(value = rest.trim(), "luna-control: night-light");
        }
        "output-position" => handle_output_position(state, rest.trim()),
        "overview" => state.toggle_overview(),
        "overview-next" => state.overview_cycle(false),
        "overview-prev" => state.overview_cycle(true),
        "overview-activate" => state.overview_activate(),
        "screenshot" => match rest.trim() {
            "" => state.request_screenshot(),
            "all" => state.request_screenshot_all(),
            "region" => state.request_screenshot_region(),
            other => {
                if let Some(name) = other.strip_prefix("output ") {
                    state.request_screenshot_output(name.trim());
                } else {
                    warn!(mode = other, "luna-control: nieznany tryb zrzutu");
                }
            }
        },
        // Taskbar hover asks for a static window preview. The line is
        // `preview<TAB><nonce><TAB><app-id><TAB><title>`; the title is the rest
        // of the line (the app id may be empty).
        //
        // Najechanie na taskbar prosi o statyczny podgląd okna. Linia ma postać
        // `preview<TAB><nonce><TAB><app-id><TAB><tytuł>`; tytuł to reszta linii
        // (identyfikator aplikacji może być pusty).
        "preview" => {
            let (nonce, remainder) = rest.split_once('\t').unwrap_or((rest, ""));
            let Ok(nonce) = nonce.trim().parse::<u64>() else {
                warn!("luna-control: preview bez tokenu");
                return;
            };
            let (app_id, title) = remainder.split_once('\t').unwrap_or(("", remainder));
            let title = title.trim();
            if title.is_empty() {
                warn!("luna-control: preview bez tytułu");
                return;
            }
            let app_id = app_id.trim();
            let Some(output) = active_output(state) else {
                warn!("luna-control: preview bez wyjścia");
                return;
            };
            state.preview_jobs.clear();
            state.preview_jobs.push(PreviewJob {
                output: output.name().to_owned(),
                nonce,
                app_id: app_id.to_owned(),
                title: title.to_owned(),
                path: crate::screenshot::preview_path(),
            });
            state.backend_data.reset_buffers(&output);
            info!(nonce, app_id, title, "luna-control: preview");
        }
        // A CSD app (e.g. Luna Settings) asks to hide its own window. xdg-shell 6
        // has no `set_minimized`, so the client sends this command instead.
        //
        // Aplikacja z własnymi dekoracjami (np. Ustawienia) prosi o ukrycie
        // swojego okna. xdg-shell 6 nie ma `set_minimized`, więc klient wysyła
        // to polecenie.
        "minimize" => {
            let (app_id, title) = rest.split_once('\t').unwrap_or(("", rest));
            let title = title.trim();
            let app_id = app_id.trim();
            if title.is_empty() {
                warn!("luna-control: minimize bez tytułu");
                return;
            }
            match state.window_by_preview(app_id, title) {
                Some(window) => {
                    crate::handlers::foreign_toplevel::minimize_window(state, &window);
                    info!(app_id, title, "luna-control: minimize");
                }
                None => {
                    warn!(
                        app_id,
                        title, "luna-control: nie znaleziono okna do minimalizacji"
                    )
                }
            }
        }
        "launcher-opened" => {
            if state.launcher_prev_focus.is_none() {
                state.launcher_prev_focus = state.last_window_focus;
            }
            state.focus_launcher_layer();
            info!("luna-control: launcher-opened");
        }
        "launcher-closed" => {
            if let Some(id) = state.launcher_prev_focus.take() {
                // Only take focus back if no new window grabbed it in the
                // meantime (e.g. the app the user launched from the grid).
                //
                // Oddajemy focus tylko wtedy, gdy żadne nowe okno go nie
                // przejęło (np. aplikacja uruchomiona z siatki).
                if state.focused_window.is_none() || state.focused_window == Some(id) {
                    if let Some(window) = state.window_by_id(id) {
                        focus_window(state, &window, SERIAL_COUNTER.next_serial());
                    } else if let Some(keyboard) = state.seat.get_keyboard() {
                        keyboard.set_focus(state, None, SERIAL_COUNTER.next_serial());
                    }
                }
            }
            info!("luna-control: launcher-closed");
        }
        "output-mode" => {
            info!(
                value = rest.trim(),
                "luna-control: output-mode (zmiana trybu wymaga backendu DRM)"
            );
        }
        "outputs" | "windows" | "dmabuf" | "cursor" | "clipboard" => {
            tracing::debug!(command, "luna-control: diagnostyka");
        }
        other => warn!(other, "luna-control: nieznane polecenie"),
    }
}

fn handle_input<BackendData: Backend>(state: &mut SeleneState<BackendData>, rest: &str) {
    let (what, values) = rest.split_once(' ').unwrap_or((rest, ""));
    match what.trim() {
        "repeat" => {
            let mut parts = values.split_whitespace();
            if let (Some(delay), Some(rate)) = (parts.next(), parts.next()) {
                if let (Ok(delay), Ok(rate)) = (delay.parse::<u32>(), rate.parse::<u32>()) {
                    let delay = delay.clamp(100, 2000) as i32;
                    let rate = rate.clamp(5, 60) as i32;
                    if let Some(keyboard) = state.seat.get_keyboard() {
                        keyboard.change_repeat_info(rate, delay);
                    }
                    info!(delay, rate, "luna-control: input repeat");
                }
            }
        }
        "natural-scroll" => {
            info!(value = values.trim(), "luna-control: natural-scroll");
        }
        _ => {}
    }
}

fn handle_output_position<BackendData: Backend>(state: &mut SeleneState<BackendData>, rest: &str) {
    let mut parts = rest.split_whitespace();
    let (Some(name), Some(x), Some(y)) = (parts.next(), parts.next(), parts.next()) else {
        return;
    };
    let (Ok(x), Ok(y)) = (x.parse::<i32>(), y.parse::<i32>()) else {
        return;
    };
    let Some(output) = state
        .space
        .outputs()
        .find(|output| output.name() == name)
        .cloned()
    else {
        warn!(name, "luna-control: nie znam wyjścia");
        return;
    };
    state.space.map_output(&output, (x, y));
    crate::wm::fixup_positions(state);
    state.write_monitors_snapshot();
    info!(name, x, y, "luna-control: output-position");
}
