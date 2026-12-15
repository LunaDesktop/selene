//! Small control socket for LunaDesktop and `luna-control`.
//!
//! The server listens on a Unix socket in `XDG_RUNTIME_DIR`. One text command
//! per connection, newline-terminated:
//!
//! ```text
//! status
//! outputs
//! windows
//! focus <id>
//! close <id>
//! fullscreen <id>
//! maximize <id>
//! quit
//! ```
//!
//! Lekkie IPC dla LunaDesktop — jedno polecenie na połączenie,
//! odpowiedź tekstowa zakończona `\n`. Dzięki temu nic nie blokuje pętli
//! renderowania.

use std::{
    cell::RefCell,
    fs::Permissions,
    io::{self, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    rc::Rc,
};

use smithay::{
    reexports::calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction},
    utils::SERIAL_COUNTER,
};
use tracing::{info, warn};

use crate::{
    state::{Backend, SeleneState},
    wm::{
        window_manager::{
            close_window, focus_window, toggle_fullscreen, toggle_maximized, window_info,
        },
        WindowId,
    },
};

pub fn start<BackendData: Backend + 'static>(
    handle: &LoopHandle<'static, SeleneState<BackendData>>,
    path: &Path,
) -> io::Result<()> {
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    info!(path = %path.display(), "IPC Selene gotowe");

    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, data| {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if !crate::trust::trusted_unix_peer(&stream, crate::trust::IPC_CLIENTS)
                            {
                                warn!("IPC Selene: odmowa dostępu niezaufanemu klientowi");
                                continue;
                            }
                            if let Err(err) = register_client(&data.handle, stream) {
                                warn!(?err, "nie można zarejestrować klienta IPC");
                            }
                        }
                        Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) => {
                            warn!(?err, "błąd accept() IPC");
                            break;
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| io::Error::other(format!("{err:?}")))?;

    Ok(())
}

fn register_client<BackendData: Backend + 'static>(
    handle: &LoopHandle<'static, SeleneState<BackendData>>,
    stream: UnixStream,
) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let buffer = Rc::new(RefCell::new(Vec::with_capacity(256)));
    handle
        .insert_source(
            Generic::new(stream, Interest::READ, Mode::Level),
            move |_, stream, data| {
                // SAFETY: `NoIoDrop` nie może zostać przeniesiony ani zniszczony,
                // dopóki źródło jest zarejestrowane. Bierzemy `&mut` tylko na czas
                // odczytu i nie przechowujemy go poza tym wywołaniem.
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
                    let line = String::from_utf8_lossy(&buffer[..position]);
                    let response = dispatch(data, line.trim());
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                    return Ok(PostAction::Remove);
                }

                if buffer.len() > 8192 {
                    let _ = stream.write_all("error: polecenie za długie\n".as_bytes());
                    return Ok(PostAction::Remove);
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| io::Error::other(format!("{err:?}")))?;
    Ok(())
}

fn dispatch<BackendData: Backend + 'static>(
    state: &mut SeleneState<BackendData>,
    line: &str,
) -> String {
    let mut parts = line.split_whitespace();
    let command = parts.next().unwrap_or("");
    let argument = parts.next();

    match command {
        "" | "help" => {
            "commands: status | outputs | windows | focus <id> | close <id> | fullscreen <id> | maximize <id> | quit\n"
                .to_string()
        }
        "status" => {
            let focused = state
                .focused_window
                .map(|id| format!("{}", id.0))
                .unwrap_or_else(|| "none".into());
            let outputs = state.space.outputs().count();
            let windows = state.space.elements().count();
            let seat = &state.seat_name;
            format!("ok outputs={outputs} windows={windows} focused={focused} seat={seat}\n")
        }
        "outputs" => {
            let mut response = String::new();
            for output in state.space.outputs() {
                let geometry = state
                    .space
                    .output_geometry(output)
                    .map(|geometry| {
                        format!(
                            "{},{} {}x{}",
                            geometry.loc.x, geometry.loc.y, geometry.size.w, geometry.size.h
                        )
                    })
                    .unwrap_or_else(|| "?".into());
                response.push_str(&format!(
                    "{}\t{}\tscale={:.2}\n",
                    output.name(),
                    geometry,
                    output.current_scale().fractional_scale()
                ));
            }
            response
        }
        "windows" => {
            let mut response = String::new();
            for window in state.space.elements() {
                if let Some(info) = window_info(state, window) {
                    let geometry = info.geometry;
                    let title = info.title.replace(['\t', '\n'], " ");
                    response.push_str(&format!(
                        "{}\t{}\t{},{}\t{}\t{}\t{},{} {}x{}\n",
                        info.id.0,
                        if info.focused { "focused" } else { "idle" },
                        info.fullscreen,
                        info.maximized,
                        info.app_id,
                        title,
                        geometry.loc.x,
                        geometry.loc.y,
                        geometry.size.w,
                        geometry.size.h,
                    ));
                }
            }
            response
        }
        "focus" | "close" | "fullscreen" | "maximize" => {
            let Some(argument) = argument.and_then(|value| value.parse::<u64>().ok()) else {
                return "error: brak identyfikatora okna\n".into();
            };
            let Some(window) = state.window_by_id(WindowId(argument)) else {
                return "error: nie ma takiego okna\n".into();
            };
            match command {
                "focus" => {
                    focus_window(state, &window, SERIAL_COUNTER.next_serial());
                    "ok\n".into()
                }
                "close" => {
                    close_window(&window);
                    "ok\n".into()
                }
                "fullscreen" => {
                    toggle_fullscreen(state, &window);
                    "ok\n".into()
                }
                "maximize" => {
                    toggle_maximized(state, &window);
                    "ok\n".into()
                }
                _ => unreachable!(),
            }
        }
        "quit" => {
            state.stop();
            "ok\n".into()
        }
        _ => format!("error: nieznane polecenie '{command}'\n"),
    }
}
