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
    cell::RefCell,
    fs::Permissions,
    io::{self, Read},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    rc::Rc,
};

use smithay::{
    desktop::layer_map_for_output,
    output::{Mode as WlMode, Scale},
    reexports::{
        calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction},
        wayland_server::Resource,
    },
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

/// Górny limit jednego polecenia `luna-control`.
const MAX_CONTROL_COMMAND: usize = 8 * 1024;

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

    let accept_handle = handle.clone();
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            move |_, listener, _state| {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let trusted = crate::trust::trusted_unix_peer(
                                &stream,
                                crate::trust::CONTROL_CLIENTS,
                            );
                            if !trusted {
                                // Same-UID clients outside the allowlist may only
                                // minimize their own window (the CSD fallback).
                                //
                                // Klienci spoza listy zaufania (ten sam UID) mogą
                                // jedynie minimalizować własne okno.
                                tracing::debug!(
                                    "luna-control: klient spoza listy zaufania — tylko własna minimalizacja"
                                );
                            }
                            if let Err(err) = register_client(&accept_handle, stream, trusted) {
                                warn!(?err, "luna-control: nie można zarejestrować klienta");
                            }
                        }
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

fn register_client<BackendData: Backend + 'static>(
    handle: &LoopHandle<'static, SeleneState<BackendData>>,
    stream: UnixStream,
    trusted: bool,
) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let peer_pid = crate::trust::peer_pid(&stream);
    let buffer = Rc::new(RefCell::new(Vec::with_capacity(256)));
    handle
        .insert_source(
            Generic::new(stream, Interest::READ, Mode::Level),
            move |_, stream, state| {
                // `NoIoDrop` musi pozostać zarejestrowany; bierzemy &mut tylko
                // na czas odczytu i nie przenosimy obiektu.
                let stream = unsafe { stream.get_mut() };
                let mut buffer = buffer.borrow_mut();
                let mut chunk = [0u8; 1024];
                match stream.read(&mut chunk) {
                    Ok(0) => return Ok(PostAction::Remove),
                    Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(PostAction::Continue)
                    }
                    Err(_) => return Ok(PostAction::Remove),
                }

                if let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
                    let text = String::from_utf8_lossy(&buffer[..position]).into_owned();
                    for line in text.lines() {
                        let line = line.trim();
                        if trusted || guest_command_allowed(state, line, peer_pid) {
                            handle_line(state, line);
                        } else {
                            warn!("luna-control: odmowa dostępu niezaufanemu klientowi");
                        }
                    }
                    return Ok(PostAction::Remove);
                }

                if buffer.len() > MAX_CONTROL_COMMAND {
                    warn!("luna-control: polecenie przekracza limit");
                    return Ok(PostAction::Remove);
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| io::Error::other(format!("{err:?}")))?;
    Ok(())
}

/// Whether an untrusted (but same-UID) client may run `line`.
///
/// The only exception is the CSD minimize fallback: a client may minimize a
/// window only if it is the Wayland client that owns that window, which we
/// verify by comparing the Unix peer PID with the surface owner.
///
/// Czy klient spoza listy zaufania może wykonać `line`. Jedynym wyjątkiem jest
/// fallback minimalizacji z dekoracji klienta: wolno zminimalizować tylko okno,
/// którego powierzchnię posiada ten sam proces (porównanie PID).
fn guest_command_allowed<BackendData: Backend>(
    state: &SeleneState<BackendData>,
    line: &str,
    peer_pid: Option<i32>,
) -> bool {
    let Some(peer_pid) = peer_pid else {
        return false;
    };
    let Some((app_id, title)) = parse_guest_minimize(line) else {
        return false;
    };
    let Some(window) = state.window_by_preview(app_id, title) else {
        return false;
    };
    window
        .wl_surface()
        .and_then(|surface| surface.client())
        .and_then(|client| client.get_credentials(&state.display_handle).ok())
        .map(|credentials| credentials.pid == peer_pid)
        .unwrap_or(false)
}

/// Parses the only command an untrusted client may send: `minimize<TAB>id<TAB>title`.
///
/// Parsuje jedyne polecenie klienta spoza listy zaufania.
fn parse_guest_minimize(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("minimize")?;
    let rest = rest.strip_prefix('\t').or_else(|| rest.strip_prefix(' '))?;
    let (app_id, title) = rest.split_once('\t')?;
    let title = title.trim();
    if title.is_empty() {
        None
    } else {
        Some((app_id.trim(), title))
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
            if let Ok(percent) = rest.trim().parse::<u8>() {
                let percent = percent.min(100);
                state.night_light = percent;
                let applied = state.backend_data.set_night_light(percent);
                info!(percent, applied, "luna-control: night-light");
            } else {
                warn!(
                    value = rest.trim(),
                    "luna-control: night-light: nieprawidłowa wartość"
                );
            }
        }
        "output-position" => handle_output_position(state, rest.trim()),
        "output-primary" => handle_output_primary(state, rest.trim()),
        "output-scale" => handle_output_scale(state, rest.trim()),
        "overview" => state.toggle_overview(),
        "overview-next" => state.overview_cycle(false),
        "overview-prev" => state.overview_cycle(true),
        "overview-activate" => state.overview_activate(),
        // Native screen recording: `record [toggle|start|stop|region|output <name>] [audio]`.
        //
        // Natywne nagrywanie ekranu.
        "record" => handle_record(state, rest.trim()),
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
            state.launcher_open = true;
            state.focus_launcher_layer();
            info!("luna-control: launcher-opened");
        }
        "panel-popup-opened" => {
            state.panel_popup_open = true;
            info!("luna-control: panel-popup-opened");
        }
        "panel-popup-closed" => {
            state.panel_popup_open = false;
            info!("luna-control: panel-popup-closed");
        }
        "launcher-closed" => {
            state.launcher_open = false;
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
        "output-mode" => handle_output_mode(state, rest.trim()),
        "outputs" | "windows" | "dmabuf" | "cursor" | "clipboard" => {
            tracing::debug!(command, "luna-control: diagnostyka");
        }
        other => warn!(other, "luna-control: nieznane polecenie"),
    }
}

fn handle_record<BackendData: Backend>(state: &mut SeleneState<BackendData>, rest: &str) {
    let mut parts = rest.split_whitespace();
    let action = parts.next().unwrap_or("");
    let mut audio = false;
    let mut output: Option<String> = None;
    for token in parts {
        match token {
            "audio" | "mic" => audio = true,
            other => output = Some(other.to_owned()),
        }
    }
    match action {
        "" | "toggle" => state.toggle_recording(audio),
        "start" => match output.as_deref() {
            Some(name) => state.start_recording_output(name, audio),
            None => state.start_recording_active(audio),
        },
        "stop" => state.stop_recording(),
        "region" => state.request_record_region(audio),
        "output" => match output.as_deref() {
            Some(name) => state.start_recording_output(name, audio),
            None => warn!("luna-control: record output bez nazwy"),
        },
        other => warn!(other, "luna-control: nieznane polecenie record"),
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
    // Keep the saved layout — only re-arrange layers and clamp windows.
    crate::wm::fixup_positions(state);
    state.write_monitors_snapshot();
    info!(name, x, y, "luna-control: output-position");
}

/// Marks an output as the primary screen (panel, launcher, new windows).
///
/// `auto` clears the saved choice so the first output is used again.
fn handle_output_primary<BackendData: Backend>(state: &mut SeleneState<BackendData>, name: &str) {
    let mut settings = libluna_core::display::DisplaySettings::load();
    if name.eq_ignore_ascii_case("auto") || name.is_empty() {
        settings.set_primary(None);
    } else {
        let Some(output) = state
            .space
            .outputs()
            .find(|output| output.name() == name)
            .cloned()
        else {
            warn!(name, "luna-control: nie znam wyjścia");
            return;
        };
        settings.set_primary(Some(output.name().as_str()));
    }
    if let Err(err) = settings.save() {
        warn!(?err, "luna-control: nie udało się zapisać primary");
    }
    state.write_monitors_snapshot();
    info!(name, "luna-control: output-primary");
}

/// Zmienia tryb fizyczny wyjścia na żywo (Ustawienia → Ekran → Rozdzielczość).
///
/// `auto` wybiera największy tryb złącza; `1920x1080@60` dopasowuje rozmiar
/// i odświeżanie (z tolerancją 1 Hz). Po zmianie odświeżamy warstwy i okna,
/// bo zmienił się rozmiar logiczny wyjścia.
///
/// Changes an output's physical mode live; `auto` picks the largest mode.
fn handle_output_mode<BackendData: Backend>(state: &mut SeleneState<BackendData>, rest: &str) {
    let mut parts = rest.split_whitespace();
    let (Some(name), Some(value)) = (parts.next(), parts.next()) else {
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
    let wanted = if value == "auto" {
        None
    } else {
        let Some(mode) = libluna_core::OutputMode::parse(value) else {
            warn!(value, "luna-control: nieprawidłowy tryb");
            return;
        };
        Some(WlMode {
            size: (i32::from(mode.width), i32::from(mode.height)).into(),
            // `OutputMode` trzyma Hz; Smithay używa mHz.
            //
            // `OutputMode` stores Hz; Smithay modes use millihertz.
            refresh: i32::from(mode.refresh) * 1000,
        })
    };
    let Some(applied) = state.backend_data.set_output_mode(&output, wanted) else {
        warn!(name, value, "luna-control: zmiana trybu nie powiodła się");
        return;
    };

    output.set_preferred(applied);
    output.change_current_state(Some(applied), None, None, None);

    // Rozmiar logiczny się zmienił — warstwy i zmaksymalizowane okna muszą
    // dostać nowy configure.
    //
    // The logical size changed; layers and maximized windows need a fresh configure.
    {
        let mut map = layer_map_for_output(&output);
        if map.arrange() {
            for layer in map.layers() {
                layer.layer_surface().send_configure();
            }
        }
    }
    crate::wm::window_manager::refit_output(state, &output);
    state.space.refresh();
    state.write_monitors_snapshot();
    // Zmiana trybu może zresetować LUT gamma — nakładamy nocną korektę ponownie.
    let night = state.night_light;
    state.backend_data.set_night_light(night);
    state.backend_data.reset_buffers(&output);
    state.backend_data.request_repaint(&output);
    info!(name, value, "luna-control: output-mode");
}

/// Zmienia skalę interfejsu jednego wyjścia na żywo (Ustawienia → Ekran → Skala).
///
/// Po zmianie trzeba rozdać nową `preferred_scale` klientom (robi to
/// `post_repaint`), dopasować zmaksymalizowane okna i wysłać panelom configure
/// z nowym rozmiarem logicznym.
///
/// Changes one output's UI scale live: re-arrange layers, refit maximized
/// windows and request a fresh frame so clients learn the new preferred scale.
fn handle_output_scale<BackendData: Backend>(state: &mut SeleneState<BackendData>, rest: &str) {
    let mut parts = rest.split_whitespace();
    let (Some(name), Some(value)) = (parts.next(), parts.next()) else {
        return;
    };
    let Ok(value) = value.parse::<f64>() else {
        warn!(value, "luna-control: nieprawidłowa skala");
        return;
    };
    if !value.is_finite() || !(0.5..=4.0).contains(&value) {
        warn!(value, "luna-control: skala poza zakresem 0.5–4.0");
        return;
    }
    let Some(output) = state
        .space
        .outputs()
        .find(|output| output.name() == name)
        .cloned()
    else {
        warn!(name, "luna-control: nie znam wyjścia");
        return;
    };

    output.change_current_state(None, None, Some(Scale::Fractional(value)), None);

    // Warstwy (panel, dok) kotwiczą do rozmiaru logicznego wyjścia — muszą dostać
    // nowy configure, inaczej rysują w starym rozmiarze.
    //
    // Layers are anchored to the output's logical size; without a fresh configure
    // the panel keeps drawing at the old size.
    {
        let mut map = layer_map_for_output(&output);
        if map.arrange() {
            for layer in map.layers() {
                layer.layer_surface().send_configure();
            }
        }
    }
    crate::wm::window_manager::refit_output(state, &output);
    state.space.refresh();
    state.write_monitors_snapshot();
    state.backend_data.reset_buffers(&output);
    state.backend_data.request_repaint(&output);
    info!(name, value, "luna-control: output-scale");
}

#[cfg(test)]
mod tests {
    use super::parse_guest_minimize;

    #[test]
    fn guest_may_only_minimize() {
        assert_eq!(
            parse_guest_minimize("minimize\teu.luna.Iso\tOkno ISO"),
            Some(("eu.luna.Iso", "Okno ISO"))
        );
        assert_eq!(
            parse_guest_minimize("minimize  eu.luna.Iso\tOkno ISO"),
            Some(("eu.luna.Iso", "Okno ISO"))
        );
        assert_eq!(parse_guest_minimize("minimized\tid\ttitle"), None);
        assert_eq!(parse_guest_minimize("screenshot"), None);
        assert_eq!(parse_guest_minimize("minimize\tid"), None);
        assert_eq!(parse_guest_minimize("minimize\tid\t   "), None);
    }
}
