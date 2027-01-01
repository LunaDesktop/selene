//! Global Menu IPC broker (`$XDG_RUNTIME_DIR/luna-menu`).
//!
//! Native `libluna` applications connect to this Unix socket and publish their
//! [`libluna_core::GlobalMenu`] wire string (authenticated by `SO_PEERCRED` PID).
//! `selene` tracks the active window (Wayland client PID or XWayland PID/XID) and
//! pushes live updates to trusted shell subscribers (`luna-shell`). When the user
//! clicks a menu item in the top bar, `luna-shell` sends `activate\t<pid>\t<id>`
//! and `selene` routes `activate\t<id>` directly back to that application's socket.

use std::{
    cell::RefCell,
    collections::HashMap,
    fs::Permissions,
    io::{self, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    rc::Rc,
};

use smithay::{
    reexports::{
        calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction},
        wayland_server::Resource,
    },
    utils::IsAlive,
};
use tracing::{debug, info, warn};

use crate::{
    state::{Backend, SeleneState},
    wm::{focus::KeyboardFocusTarget, WindowElement, WindowId},
};

/// Maximum single line accepted on `luna-menu` (128 KiB covers huge menu trees safely).
const MAX_MENU_LINE: usize = 128 * 1024;

/// Snapshot of the currently active application window for Global Menu routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveWindowInfo {
    pub pid: i32,
    pub xid: u32,
    pub app_id: String,
    pub title: String,
}

#[derive(Debug)]
struct Publisher {
    wire: String,
    writer: UnixStream,
}

/// Compositor-side Global Menu state stored inside [`SeleneState`].
#[derive(Debug, Default)]
pub struct GlobalMenuBroker {
    publishers: HashMap<i32, Publisher>,
    subscribers: Vec<UnixStream>,
    active: Option<ActiveWindowInfo>,
    /// Last focused window kept alive while the user interacts with a layer surface (top bar).
    pinned_window: Option<WindowId>,
    last_broadcast: String,
}

impl GlobalMenuBroker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current wire payload to send to subscribers (always ends with `\n`).
    pub fn current_payload(&self) -> String {
        let Some(active) = &self.active else {
            return "none\n".to_owned();
        };
        let app_id = sanitize_field(&active.app_id);
        let title = sanitize_field(&active.title);
        if active.pid > 0 {
            if let Some(pub_entry) = self.publishers.get(&active.pid) {
                return format!(
                    "menu\t{}\t{}\t{}\t{}\t{}\n",
                    active.pid, active.xid, app_id, title, pub_entry.wire
                );
            }
        }
        format!(
            "active\t{}\t{}\t{}\t{}\n",
            active.pid, active.xid, app_id, title
        )
    }

    /// Publishes or updates a menu for `pid` and notifies subscribers if `pid` is active.
    pub fn publish(&mut self, pid: i32, wire: String, writer: UnixStream) {
        if pid <= 0 {
            return;
        }
        let changed = self
            .publishers
            .get(&pid)
            .map(|p| p.wire != wire)
            .unwrap_or(true);
        self.publishers.insert(pid, Publisher { wire, writer });
        if changed && self.active.as_ref().is_some_and(|a| a.pid == pid) {
            self.broadcast_if_changed();
        }
    }

    /// Removes a publisher on `clear` or disconnect and notifies subscribers if active.
    pub fn remove_publisher(&mut self, pid: i32) {
        if self.publishers.remove(&pid).is_some()
            && self.active.as_ref().is_some_and(|a| a.pid == pid)
        {
            self.broadcast_if_changed();
        }
    }

    /// Registers a shell subscriber and immediately sends the current state.
    pub fn add_subscriber(&mut self, mut stream: UnixStream) {
        let payload = self.current_payload();
        if write_nonblocking(&mut stream, payload.as_bytes()).is_ok() {
            self.subscribers.push(stream);
        }
    }

    /// Routes an `activate` command from the shell to the owning application's socket.
    pub fn activate(&mut self, pid: i32, action_id: &str) -> bool {
        let Some(entry) = self.publishers.get_mut(&pid) else {
            return false;
        };
        let line = format!("activate\t{}\n", sanitize_field(action_id));
        if write_nonblocking(&mut entry.writer, line.as_bytes()).is_err() {
            self.publishers.remove(&pid);
            self.broadcast_if_changed();
            return false;
        }
        true
    }

    /// Updates the active window snapshot and broadcasts only when the payload changed.
    pub fn set_active(&mut self, active: Option<ActiveWindowInfo>) {
        if self.active == active {
            return;
        }
        self.active = active;
        self.broadcast_if_changed();
    }

    fn broadcast_if_changed(&mut self) {
        let payload = self.current_payload();
        if payload == self.last_broadcast {
            return;
        }
        self.last_broadcast = payload.clone();
        self.subscribers
            .retain_mut(|stream| write_nonblocking(stream, payload.as_bytes()).is_ok());
    }
}

/// Binds `$XDG_RUNTIME_DIR/luna-menu` and registers its listener on `calloop`.
pub fn start<BackendData: Backend + 'static>(
    handle: &LoopHandle<'static, SeleneState<BackendData>>,
) -> Option<PathBuf> {
    let path = libluna_core::global_menu::socket_path()?;
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).ok()?;
    listener.set_nonblocking(true).ok()?;
    let _ = std::fs::set_permissions(&path, Permissions::from_mode(0o600));
    info!(path = %path.display(), "gniazdo Global Menu (luna-menu) gotowe");

    let accept_handle = handle.clone();
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            move |_, listener, _state| {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let trusted_shell = crate::trust::trusted_unix_peer(
                                &stream,
                                crate::trust::CONTROL_CLIENTS,
                            );
                            if let Err(err) =
                                register_client(&accept_handle, stream, trusted_shell)
                            {
                                warn!(?err, "luna-menu: nie można zarejestrować klienta");
                            }
                        }
                        Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) => {
                            warn!(?err, "luna-menu: błąd accept()");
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
    trusted_shell: bool,
) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let peer_pid = crate::trust::peer_pid(&stream).unwrap_or(0);
    let writer = stream.try_clone()?;
    let buffer = Rc::new(RefCell::new(Vec::with_capacity(512)));
    let published = Rc::new(RefCell::new(false));
    handle
        .insert_source(
            Generic::new(stream, Interest::READ, Mode::Level),
            move |_, stream, state| {
                let stream = unsafe { stream.get_mut() };
                let mut buffer = buffer.borrow_mut();
                let mut chunk = [0u8; 4096];
                match stream.read(&mut chunk) {
                    Ok(0) => {
                        if *published.borrow() && peer_pid > 0 {
                            state.global_menu.remove_publisher(peer_pid);
                        }
                        return Ok(PostAction::Remove);
                    }
                    Ok(n) => {
                        buffer.extend_from_slice(&chunk[..n]);
                        if buffer.len() > MAX_MENU_LINE {
                            warn!(pid = peer_pid, "luna-menu: przekroczony limit linii");
                            if *published.borrow() && peer_pid > 0 {
                                state.global_menu.remove_publisher(peer_pid);
                            }
                            return Ok(PostAction::Remove);
                        }
                        while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = buffer.drain(..=pos).collect();
                            if let Ok(text) = std::str::from_utf8(&line) {
                                handle_line(
                                    state,
                                    text.trim_end_matches(['\r', '\n']),
                                    peer_pid,
                                    trusted_shell,
                                    &writer,
                                    &published,
                                );
                            }
                        }
                    }
                    Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(err) => {
                        debug!(?err, pid = peer_pid, "luna-menu: zamknięcie klienta");
                        if *published.borrow() && peer_pid > 0 {
                            state.global_menu.remove_publisher(peer_pid);
                        }
                        return Ok(PostAction::Remove);
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(io::Error::other)?;
    Ok(())
}

fn handle_line<BackendData: Backend + 'static>(
    state: &mut SeleneState<BackendData>,
    line: &str,
    peer_pid: i32,
    trusted_shell: bool,
    writer: &UnixStream,
    published: &RefCell<bool>,
) {
    if line.is_empty() {
        return;
    }
    let mut parts = line.splitn(3, '\t');
    let cmd = parts.next().unwrap_or("");
    match cmd {
        "publish" => {
            if let Some(wire) = parts.next() {
                if peer_pid > 0 && libluna_core::GlobalMenu::decode_wire(wire).is_some() {
                    if let Ok(clone) = writer.try_clone() {
                        *published.borrow_mut() = true;
                        state
                            .global_menu
                            .publish(peer_pid, wire.to_owned(), clone);
                    }
                }
            }
        }
        "clear" => {
            if peer_pid > 0 {
                *published.borrow_mut() = false;
                state.global_menu.remove_publisher(peer_pid);
            }
        }
        "subscribe" => {
            if trusted_shell {
                if let Ok(clone) = writer.try_clone() {
                    state.global_menu.add_subscriber(clone);
                }
            } else {
                debug!(pid = peer_pid, "luna-menu: odrzucono subscribe spoza allowlisty");
            }
        }
        "activate" => {
            if trusted_shell {
                if let (Some(pid_str), Some(action_id)) = (parts.next(), parts.next()) {
                    if let Ok(target_pid) = pid_str.parse::<i32>() {
                        state.global_menu.activate(target_pid, action_id);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Synchronizes [`GlobalMenuBroker`] with the currently focused application window.
///
/// Clicking a `wlr-layer-shell` surface (such as the top menu bar itself) preserves
/// the previously focused application window so clicking a Global Menu item still
/// routes to that application.
pub fn sync_active<BackendData: Backend + 'static>(state: &mut SeleneState<BackendData>) {
    let target_window = if let Some(win) = state.focused_window() {
        state.global_menu.pinned_window = win.id();
        Some(win)
    } else {
        let on_layer = state
            .seat
            .get_keyboard()
            .and_then(|kbd| kbd.current_focus())
            .is_some_and(|focus| matches!(focus, KeyboardFocusTarget::LayerSurface(_)));
        if on_layer {
            state
                .global_menu
                .pinned_window
                .and_then(|id| state.window_by_id(id))
                .filter(|w| w.alive() && state.space.element_location(w).is_some())
        } else {
            state.global_menu.pinned_window = None;
            None
        }
    };

    let info = target_window.map(|w| extract_window_info(state, &w));
    state.global_menu.set_active(info);
}

fn extract_window_info<BackendData: Backend + 'static>(
    state: &SeleneState<BackendData>,
    window: &WindowElement,
) -> ActiveWindowInfo {
    let mut pid = 0i32;
    let mut xid = 0u32;

    #[cfg(feature = "xwayland")]
    if let Some(surface) = window.0.x11_surface() {
        xid = surface.window_id();
        if let Some(p) = surface.pid() {
            pid = p as i32;
        }
    }

    if pid == 0 {
        if let Some(surface) = window.wl_surface() {
            if let Ok(client) = state.display_handle.get_client(surface.id()) {
                if let Ok(creds) = client.get_credentials(&state.display_handle) {
                    pid = creds.pid;
                }
            }
        }
    }

    ActiveWindowInfo {
        pid,
        xid,
        app_id: window.app_id().unwrap_or_default(),
        title: window.title().unwrap_or_default(),
    }
}

fn sanitize_field(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

fn write_nonblocking(stream: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    match stream.write_all(bytes) {
        Ok(()) => Ok(()),
        Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libluna_core::{GlobalMenu, GlobalMenuItem};
    use std::io::Read;

    #[test]
    fn broker_routes_publish_active_and_activate() {
        let (mut app_read, app_write) = UnixStream::pair().unwrap();
        let (mut shell_read, shell_write) = UnixStream::pair().unwrap();
        app_read.set_nonblocking(true).unwrap();
        shell_read.set_nonblocking(true).unwrap();

        let mut broker = GlobalMenuBroker::new();
        broker.add_subscriber(shell_write);

        let mut buf = [0u8; 4096];
        let n = shell_read.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"none\n");

        let menu = GlobalMenu::new("Pliki")
            .menu("Plik", vec![GlobalMenuItem::action("new_tab", "Nowa karta")]);
        let wire = menu.encode_wire();
        broker.publish(4242, wire.clone(), app_write);

        // App not focused yet → still no broadcast.
        assert!(shell_read.read(&mut buf).is_err());

        // Focus moves to PID 4242 → shell receives full menu line.
        broker.set_active(Some(ActiveWindowInfo {
            pid: 4242,
            xid: 0,
            app_id: "luna-files".into(),
            title: "Katalog domowy".into(),
        }));
        let n = shell_read.read(&mut buf).unwrap();
        let msg = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(msg.starts_with("menu\t4242\t0\tluna-files\tKatalog domowy\t"));
        assert!(msg.trim_end().ends_with(&wire));

        // Shell activates item → app socket receives `activate\tnew_tab\n`.
        assert!(broker.activate(4242, "new_tab"));
        let n = app_read.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"activate\tnew_tab\n");

        // Publisher disconnects → shell falls back to `active\t...`.
        broker.remove_publisher(4242);
        let n = shell_read.read(&mut buf).unwrap();
        assert_eq!(
            std::str::from_utf8(&buf[..n]).unwrap(),
            "active\t4242\t0\tluna-files\tKatalog domowy\n"
        );
    }
}
