//! Compositor-side clipboard cache.
//!
//! Wayland selections live only as long as the source client. When a client
//! copies plain text and then exits (or stops responding), a normal
//! `wl_data_device` clipboard is lost. Selene reads plain-text selections once
//! and then serves them itself as a compositor-provided selection.
//!
//! Rich selections (HTML, images, URI lists…) stay with their original owner,
//! so no offered format is lost. Password-manager hints are never cached.

use std::{
    io::{Read, Write},
    os::unix::io::OwnedFd,
    sync::Arc,
    time::{Duration, Instant},
};

use smithay::{
    input::Seat,
    reexports::calloop::{
        channel::{channel, Event as ChannelEvent, Sender},
        ping::{make_ping, Ping},
        LoopHandle,
    },
    wayland::selection::{
        data_device::{request_data_device_client_selection, set_data_device_selection},
        SelectionTarget,
    },
};
use tracing::warn;

use crate::state::{Backend, SeleneState};

/// How long a source client gets to deliver clipboard bytes.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum cached clipboard size (same limit as libLuna clients).
const READ_LIMIT: usize = 4 * 1024 * 1024;

/// Data attached to compositor-provided selections (`SelectionHandler::SelectionUserData`).
#[derive(Debug, Clone)]
pub enum SelectionContent {
    /// Cached plain text written into the selection by Selene itself.
    Text(Arc<str>),
    /// Selection owned by an X11 client and proxied through XWM.
    #[cfg(feature = "xwayland")]
    X11,
}

/// Result of reading a selection on a worker thread.
#[derive(Debug)]
pub(crate) struct Capture {
    seq: u64,
    mime_types: Vec<String>,
    text: Option<String>,
}

/// Clipboard text cache owned by [`SeleneState`].
#[derive(Debug)]
pub struct ClipboardCache {
    /// Last cached text (for diagnostics / future history integration).
    pub text: Option<Arc<str>>,
    /// Selection generation — stale worker results are ignored.
    seq: u64,
    tx: Option<Sender<Capture>>,
    ping: Option<Ping>,
    /// MIME types waiting for the compositor to finish installing the new selection.
    pending_capture: Option<Vec<String>>,
}

impl ClipboardCache {
    pub fn new<BackendData: Backend + 'static>(
        handle: &LoopHandle<'static, SeleneState<BackendData>>,
    ) -> Self {
        let (tx, channel) = channel::<Capture>();
        let tx =
            match handle.insert_source(channel, |event, _, state: &mut SeleneState<BackendData>| {
                if let ChannelEvent::Msg(capture) = event {
                    state.on_clipboard_capture(capture);
                }
            }) {
                Ok(_) => Some(tx),
                Err(err) => {
                    warn!(?err, "nie można zarejestrować kanału pamięci schowka");
                    None
                }
            };
        let ping = match make_ping() {
            Ok((ping, source)) => {
                let inserted =
                    handle.insert_source(source, |_, _, state: &mut SeleneState<BackendData>| {
                        state.flush_clipboard_capture();
                    });
                match inserted {
                    Ok(_) => Some(ping),
                    Err(err) => {
                        warn!(?err, "nie można zarejestrować wybudzania pamięci schowka");
                        None
                    }
                }
            }
            Err(err) => {
                warn!(?err, "nie można utworzyć wybudzania pamięci schowka");
                None
            }
        };
        Self {
            text: None,
            seq: 0,
            tx,
            ping,
            pending_capture: None,
        }
    }

    /// Invalidates pending reads and drops any deferred capture.
    pub fn invalidate(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.pending_capture = None;
    }

    /// Schedules capture after the current client request round finishes (smithay
    /// installs the new selection only after `SelectionHandler::new_selection`).
    pub(crate) fn queue_capture(&mut self, mime_types: Vec<String>) {
        self.seq = self.seq.wrapping_add(1);
        self.pending_capture = Some(mime_types);
        if let Some(ping) = &self.ping {
            ping.ping();
        }
    }

    fn take_pending_capture(&mut self) -> Option<Vec<String>> {
        self.pending_capture.take()
    }
}

impl<BackendData: Backend + 'static> SeleneState<BackendData> {
    /// Runs on the main loop after a client changed the selection: starts the
    /// background read while the selection is already installed in Smithay.
    pub(crate) fn flush_clipboard_capture(&mut self) {
        let Some(mime_types) = self.clipboard_cache.take_pending_capture() else {
            return;
        };
        let seat = self.seat.clone();
        capture_wayland_selection(self, &seat, &mime_types);
    }
}

/// Starts reading a Wayland client selection and, if it is plain text, takes
/// ownership of it once the bytes arrive.
fn capture_wayland_selection<BackendData: Backend + 'static>(
    state: &mut SeleneState<BackendData>,
    seat: &Seat<SeleneState<BackendData>>,
    mime_types: &[String],
) {
    let Some(mime) = cacheable_text_mime(mime_types) else {
        return;
    };
    let Some(tx) = state.clipboard_cache.tx.clone() else {
        return;
    };
    let seq = state.clipboard_cache.seq;
    let (read_fd, write_fd) = match rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) {
        Ok(pair) => pair,
        Err(err) => {
            warn!(?err, "nie można utworzyć potoku schowka");
            return;
        }
    };
    if let Err(err) = request_data_device_client_selection(seat, mime, write_fd) {
        warn!(?err, "nie można odczytać schowka klienta");
        return;
    }
    let mime_types = mime_types.to_vec();
    let _ = std::thread::Builder::new()
        .name("selene-clipboard".into())
        .spawn(move || {
            let text = read_pipe_text(read_fd);
            let _ = tx.send(Capture {
                seq,
                mime_types,
                text,
            });
        });
}

/// Only take over selections made of text MIME types only. Returning `None`
/// keeps the original owner (and every format it offers) untouched.
fn cacheable_text_mime(types: &[String]) -> Option<String> {
    if types.is_empty() || types.iter().any(|mime| is_password_manager_hint(mime)) {
        return None;
    }
    if types.iter().any(|mime| mime_rank(mime).is_none()) {
        return None;
    }
    types
        .iter()
        .filter_map(|mime| mime_rank(mime).map(|rank| (rank, mime.clone())))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, mime)| mime)
}

fn is_password_manager_hint(mime: &str) -> bool {
    mime.trim().split(';').next().is_some_and(|name| {
        name.trim()
            .eq_ignore_ascii_case("application/x-kde-passwordmanagerhint")
    })
}

/// Text MIME ranking — mirrors `libluna-platform` so clients and compositor
/// prefer the same encoding.
fn mime_rank(mime: &str) -> Option<u8> {
    let lower = mime.trim().to_ascii_lowercase();
    let base = lower.split(';').next().unwrap_or("").trim();
    match base {
        "text/plain" => {
            if lower.contains("charset=utf-8") || lower.contains("charset=utf8") {
                Some(0)
            } else {
                Some(1)
            }
        }
        "utf8_string" => Some(2),
        "string" | "text" | "compound_text" => Some(3),
        _ => None,
    }
}

fn read_pipe_text(read_fd: OwnedFd) -> Option<String> {
    use rustix::event::{poll, PollFd, PollFlags};

    let mut file = std::fs::File::from(read_fd);
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    let mut complete = false;
    let deadline = Instant::now() + READ_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut fds = [PollFd::new(&file, PollFlags::IN)];
        let timeout = left.as_millis().min(i32::MAX as u128) as i32;
        match poll(&mut fds, timeout) {
            Ok(0) => break,
            Ok(_) => {
                if fds[0]
                    .revents()
                    .intersects(PollFlags::ERR | PollFlags::NVAL)
                {
                    break;
                }
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        }
        // `POLLHUP` may arrive together with unread bytes — keep draining
        // until `read` reports EOF; a timeout leaves the capture incomplete.
        match file.read(&mut buf) {
            Ok(0) => {
                complete = true;
                break;
            }
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() >= READ_LIMIT {
                    out.truncate(READ_LIMIT);
                    complete = true;
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if complete && !out.is_empty() {
        Some(String::from_utf8_lossy(&out).into_owned())
    } else {
        None
    }
}

/// Writes cached selection bytes into a client's pipe without blocking the
/// compositor loop (some receivers, e.g. X11 transfers, use non-blocking fds).
pub(crate) fn write_selection_fd(fd: OwnedFd, body: Vec<u8>) {
    let _ = std::thread::Builder::new()
        .name("selene-clipboard-send".into())
        .spawn(move || {
            if let Ok(flags) = rustix::fs::fcntl_getfl(&fd) {
                let _ = rustix::fs::fcntl_setfl(&fd, flags & !rustix::fs::OFlags::NONBLOCK);
            }
            let mut file = std::fs::File::from(fd);
            let _ = file.write_all(&body);
            let _ = file.flush();
        });
}

impl<BackendData: Backend + 'static> SeleneState<BackendData> {
    /// Handles a finished clipboard capture on the main loop thread.
    pub(crate) fn on_clipboard_capture(&mut self, capture: Capture) {
        if capture.seq != self.clipboard_cache.seq {
            return;
        }
        let Some(text) = capture.text.filter(|text| !text.is_empty()) else {
            return;
        };
        let text: Arc<str> = Arc::from(text);
        self.clipboard_cache.text = Some(Arc::clone(&text));
        let display_handle = self.display_handle.clone();
        let seat = self.seat.clone();
        set_data_device_selection(
            &display_handle,
            &seat,
            capture.mime_types,
            SelectionContent::Text(text),
        );
    }
}

/// Whether the current selection is backed by X11 (used when an X11 app clears
/// its selection — a cached text selection must not be dropped).
pub(crate) fn selection_is_x11<BackendData: Backend + 'static>(
    state: &SeleneState<BackendData>,
    ty: SelectionTarget,
) -> bool {
    use smithay::wayland::selection::{
        data_device::current_data_device_selection_userdata,
        primary_selection::current_primary_selection_userdata,
    };
    let is_x11 = |content: &SelectionContent| {
        #[cfg(feature = "xwayland")]
        {
            matches!(content, SelectionContent::X11)
        }
        #[cfg(not(feature = "xwayland"))]
        {
            let _ = content;
            false
        }
    };
    match ty {
        SelectionTarget::Clipboard => {
            current_data_device_selection_userdata(&state.seat).is_some_and(|c| is_x11(&c))
        }
        SelectionTarget::Primary => {
            current_primary_selection_userdata(&state.seat).is_some_and(|c| is_x11(&c))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_plain_text_selections_only() {
        let plain = vec![
            "text/plain;charset=utf-8".to_owned(),
            "text/plain".to_owned(),
            "UTF8_STRING".to_owned(),
            "STRING".to_owned(),
        ];
        assert_eq!(
            cacheable_text_mime(&plain).as_deref(),
            Some("text/plain;charset=utf-8")
        );

        let rich = vec!["text/plain".to_owned(), "text/html".to_owned()];
        assert_eq!(cacheable_text_mime(&rich), None);
        assert_eq!(cacheable_text_mime(&[]), None);
    }

    #[test]
    fn skips_password_manager_hints() {
        let secret = vec![
            "text/plain".to_owned(),
            "application/x-kde-passwordManagerHint".to_owned(),
        ];
        assert_eq!(cacheable_text_mime(&secret), None);
    }
}
