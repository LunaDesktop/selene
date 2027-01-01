//! `zwlr_foreign_toplevel_manager_v1` — the taskbar protocol used by `luna-shell`.
//!
//! Each window gets one handle per connected manager. We push title/app_id,
//! state flags and `closed`, and accept activate/close/maximize/fullscreen
//! requests from the panel.
//!
//! Protokół listy okien dla paska Luny. Każde okno ma uchwyt na
//! każdego klienta (np. `luna-shell`); wysyłamy tytuł, `app_id`, stan i
//! zamknięcie, a przyjmujemy aktywację, zamknięcie, maximize i fullscreen.

use std::collections::HashMap;

use smithay::{
    desktop::Space,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_protocols_wlr::foreign_toplevel::v1::server::{
            zwlr_foreign_toplevel_handle_v1 as handle, zwlr_foreign_toplevel_manager_v1 as manager,
        },
        wayland_server::{
            backend::ObjectId, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New,
            Resource,
        },
    },
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER},
};

use crate::{
    state::{Backend, SeleneState},
    wm::{
        window_manager::{close_window, focus_window, toggle_fullscreen, toggle_maximized},
        WindowElement, WindowId,
    },
};

pub const STATE_MAXIMIZED: u32 = 0;
pub const STATE_MINIMIZED: u32 = 1;
pub const STATE_ACTIVATED: u32 = 2;
pub const STATE_FULLSCREEN: u32 = 3;

#[derive(Debug, Clone)]
pub struct HandleData {
    pub window_id: WindowId,
}

#[derive(Debug, Default)]
pub struct ForeignToplevelState {
    managers: Vec<manager::ZwlrForeignToplevelManagerV1>,
    windows: HashMap<WindowId, Entry>,
    minimized: HashMap<WindowId, MinimizedWindow>,
}

#[derive(Debug)]
struct MinimizedWindow {
    window: WindowElement,
    location: Point<i32, Logical>,
}

#[derive(Debug)]
struct Entry {
    /// The window this entry describes. Kept so the entry can outlive the
    /// window's presence in `Space` (other workspace, minimized) and still be
    /// removed only when the client really destroys it.
    ///
    /// Okno, którego dotyczy wpis. Trzymamy je, żeby wpis mógł przetrwać
    /// nieobecność okna w `Space` (inna przestrzeń, minimalizacja), a był
    /// usuwany dopiero wtedy, gdy klient naprawdę je zniszczy.
    window: WindowElement,
    handles: Vec<handle::ZwlrForeignToplevelHandleV1>,
    title: String,
    app_id: String,
    flags: Vec<u32>,
}

impl ForeignToplevelState {
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<manager::ZwlrForeignToplevelManagerV1, ()>
            + Dispatch<manager::ZwlrForeignToplevelManagerV1, ()>
            + Dispatch<handle::ZwlrForeignToplevelHandleV1, HandleData>
            + 'static,
    {
        dh.create_global::<D, manager::ZwlrForeignToplevelManagerV1, ()>(3, ());
        Self::default()
    }

    /// Whether the window is currently hidden by the taskbar minimize action.
    ///
    /// Czy okno jest ukryte przez akcję minimalizacji z paska.
    pub fn is_minimized(&self, id: WindowId) -> bool {
        self.minimized.contains_key(&id)
    }

    /// Announces a freshly registered window to every connected manager.
    pub fn announce_window<D>(&mut self, dh: &DisplayHandle, window: &WindowElement)
    where
        D: Dispatch<handle::ZwlrForeignToplevelHandleV1, HandleData> + 'static,
    {
        let Some(id) = window.id() else {
            return;
        };
        let title = window.title().unwrap_or_default();
        let app_id = window.app_id().unwrap_or_default();
        let flags = flags_for(window, None, false);
        let entry = self.windows.entry(id).or_insert_with(|| Entry {
            window: window.clone(),
            handles: Vec::new(),
            title: String::new(),
            app_id: String::new(),
            flags: Vec::new(),
        });
        // A re-announced window keeps its handles; refresh the stored window and
        // metadata in place.
        //
        // Ponownie ogłoszone okno zachowuje uchwyty; odświeżamy zapisane okno
        // i metadane w miejscu.
        entry.window = window.clone();
        entry.title = title;
        entry.app_id = app_id;
        entry.flags = flags;

        for mgr in &self.managers {
            let Some(handle) = create_handle::<D>(dh, mgr, id) else {
                continue;
            };
            let _ = mgr.send_event(manager::Event::Toplevel {
                toplevel: handle.clone(),
            });
            send_full(&handle, &entry.title, &entry.app_id, &entry.flags);
            entry.handles.push(handle);
        }
    }

    /// Sends title/app_id/state updates after a commit.
    pub fn sync_window(&mut self, window: &WindowElement, focused: Option<WindowId>) {
        let Some(id) = window.id() else {
            return;
        };
        let Some(entry) = self.windows.get_mut(&id) else {
            return;
        };
        let title = window.title().unwrap_or_default();
        let app_id = window.app_id().unwrap_or_default();
        let minimized = self.minimized.contains_key(&id);
        let flags = flags_for(window, focused, minimized);

        let mut changed = false;
        if entry.title != title {
            entry.title = title.clone();
            for handle in &entry.handles {
                let _ = handle.send_event(handle::Event::Title {
                    title: title.clone(),
                });
            }
            changed = true;
        }
        if entry.app_id != app_id {
            entry.app_id = app_id.clone();
            for handle in &entry.handles {
                let _ = handle.send_event(handle::Event::AppId {
                    app_id: app_id.clone(),
                });
            }
            changed = true;
        }
        if entry.flags != flags {
            entry.flags = flags.clone();
            let bytes = state_bytes(&flags);
            for handle in &entry.handles {
                let _ = handle.send_event(handle::Event::State {
                    state: bytes.clone(),
                });
            }
            changed = true;
        }
        if changed {
            for handle in &entry.handles {
                let _ = handle.send_event(handle::Event::Done);
            }
        }
    }

    /// Re-sends state flags for every registered window.
    ///
    /// This deliberately does not consult `Space`: a window on another
    /// workspace is unmapped from the space but still open, so the taskbar must
    /// keep showing it. `focused` and the minimized registry supply the rest.
    ///
    /// Wysyła ponownie flagi stanu dla każdego zarejestrowanego okna. Świadomie
    /// nie zagląda do `Space`: okno na innej przestrzeni jest z niego zdjęte, ale
    /// nadal otwarte, więc pasek zadań musi je pokazywać. Resztę dają `focused`
    /// i rejestr zminimalizowanych.
    pub fn broadcast_states(&mut self, _space: &Space<WindowElement>, focused: Option<WindowId>) {
        for (id, entry) in self.windows.iter_mut() {
            let minimized = self.minimized.contains_key(id);
            let flags = flags_for(&entry.window, focused, minimized);
            if entry.flags == flags {
                continue;
            }
            entry.flags = flags.clone();
            let bytes = state_bytes(&flags);
            for handle in &entry.handles {
                let _ = handle.send_event(handle::Event::State {
                    state: bytes.clone(),
                });
                let _ = handle.send_event(handle::Event::Done);
            }
        }
    }

    fn set_flags(&mut self, id: WindowId, flags: Vec<u32>) {
        let Some(entry) = self.windows.get_mut(&id) else {
            return;
        };
        if entry.flags == flags {
            return;
        }
        entry.flags = flags.clone();
        let bytes = state_bytes(&flags);
        for handle in &entry.handles {
            let _ = handle.send_event(handle::Event::State {
                state: bytes.clone(),
            });
            let _ = handle.send_event(handle::Event::Done);
        }
    }

    /// Drops handles for windows the client has actually destroyed.
    ///
    /// Windows hidden by a workspace switch or the minimize action are still
    /// open and must stay in the taskbar — only a dead surface means "closed".
    ///
    /// Usuwa uchwyty tylko dla okien naprawdę zniszczonych przez klienta. Okna
    /// ukryte przez zmianę przestrzeni albo minimalizację wciąż są otwarte i mają
    /// zostać na pasku zadań — dopiero martwa powierzchnia oznacza „zamknięte”.
    pub fn cleanup(&mut self, _space: &Space<WindowElement>) {
        let gone: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, entry)| !entry.window.alive())
            .map(|(id, _)| *id)
            .collect();

        for id in gone {
            if let Some(entry) = self.windows.remove(&id) {
                for handle in entry.handles {
                    let _ = handle.send_event(handle::Event::Closed);
                }
            }
        }

        self.minimized
            .retain(|_, minimized| minimized.window.alive());
    }

    fn add_manager<D>(
        &mut self,
        dh: &DisplayHandle,
        mgr: manager::ZwlrForeignToplevelManagerV1,
        _space: &Space<WindowElement>,
        focused: Option<WindowId>,
    ) where
        D: Dispatch<handle::ZwlrForeignToplevelHandleV1, HandleData> + 'static,
    {
        self.managers.retain(|existing| existing.id() != mgr.id());
        self.managers.push(mgr.clone());

        // Advertise every registered window, not just those currently in the
        // space: a panel that starts after the session already has windows on
        // other workspaces must still see them in its taskbar.
        //
        // Ogłaszamy każde zarejestrowane okno, nie tylko te obecne w przestrzeni:
        // panel uruchomiony później, gdy okna są już na innych przestrzeniach,
        // nadal musi je widzieć na pasku zadań.
        let minimized: std::collections::HashSet<WindowId> =
            self.minimized.keys().copied().collect();
        for (id, entry) in self.windows.iter_mut() {
            entry.flags = flags_for(&entry.window, focused, minimized.contains(id));

            let Some(handle) = create_handle::<D>(dh, &mgr, *id) else {
                continue;
            };
            let _ = mgr.send_event(manager::Event::Toplevel {
                toplevel: handle.clone(),
            });
            send_full(&handle, &entry.title, &entry.app_id, &entry.flags);
            entry.handles.push(handle);
        }
    }

    fn remove_manager(&mut self, mgr: &manager::ZwlrForeignToplevelManagerV1) {
        let client = mgr.client().map(|client| client.id());
        self.managers.retain(|existing| existing.id() != mgr.id());
        if let Some(client) = client {
            for entry in self.windows.values_mut() {
                entry
                    .handles
                    .retain(|handle| handle.client().map(|c| c.id()) != Some(client.clone()));
            }
        }
    }

    fn forget_handle(&mut self, window_id: WindowId, object_id: ObjectId) {
        if let Some(entry) = self.windows.get_mut(&window_id) {
            entry
                .handles
                .retain(|handle| handle.id() != object_id.clone());
        }
    }
}

fn create_handle<D>(
    dh: &DisplayHandle,
    mgr: &manager::ZwlrForeignToplevelManagerV1,
    window_id: WindowId,
) -> Option<handle::ZwlrForeignToplevelHandleV1>
where
    D: Dispatch<handle::ZwlrForeignToplevelHandleV1, HandleData> + 'static,
{
    let client = mgr.client()?;
    let version = mgr.version().min(3);
    client
        .create_resource::<handle::ZwlrForeignToplevelHandleV1, HandleData, D>(
            dh,
            version,
            HandleData { window_id },
        )
        .ok()
}

fn flags_for(window: &WindowElement, focused: Option<WindowId>, minimized: bool) -> Vec<u32> {
    let mut flags = Vec::new();
    if minimized {
        flags.push(STATE_MINIMIZED);
    }
    if let Some(toplevel) = window.0.toplevel() {
        let current = toplevel.current_state();
        if current.states.contains(xdg_toplevel::State::Maximized) {
            flags.push(STATE_MAXIMIZED);
        }
        if current.states.contains(xdg_toplevel::State::Fullscreen) {
            flags.push(STATE_FULLSCREEN);
        }
    }
    #[cfg(feature = "xwayland")]
    if let Some(surface) = window.0.x11_surface() {
        if surface.is_maximized() {
            flags.push(STATE_MAXIMIZED);
        }
        if surface.is_fullscreen() {
            flags.push(STATE_FULLSCREEN);
        }
    }
    if !minimized && focused == window.id() {
        flags.push(STATE_ACTIVATED);
    }
    flags
}

fn state_bytes(flags: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(flags.len() * 4);
    for flag in flags {
        bytes.extend_from_slice(&flag.to_ne_bytes());
    }
    bytes
}

fn send_full(
    handle: &handle::ZwlrForeignToplevelHandleV1,
    title: &str,
    app_id: &str,
    flags: &[u32],
) {
    let _ = handle.send_event(handle::Event::Title {
        title: title.to_owned(),
    });
    let _ = handle.send_event(handle::Event::AppId {
        app_id: app_id.to_owned(),
    });
    if !flags.is_empty() {
        let _ = handle.send_event(handle::Event::State {
            state: state_bytes(flags),
        });
    }
    let _ = handle.send_event(handle::Event::Done);
}

impl<BackendData: Backend> GlobalDispatch<manager::ZwlrForeignToplevelManagerV1, ()>
    for SeleneState<BackendData>
{
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<manager::ZwlrForeignToplevelManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        // Lista okien jest wrażliwa (tytuły, app_id, stan fokusa). Widzi ją
        // wyłącznie powłoka i inne zaufane komponenty Luny.
        if !crate::trust::trusted_client(client, dh) {
            tracing::warn!(client = ?client.id(), "odmowa dostępu do foreign-toplevel");
            let mgr = data_init.init(resource, ());
            let _ = mgr.send_event(manager::Event::Finished);
            return;
        }
        let mgr = data_init.init(resource, ());
        state
            .foreign_toplevel
            .add_manager::<Self>(dh, mgr, &state.space, state.focused_window);
    }
}

impl<BackendData: Backend> Dispatch<manager::ZwlrForeignToplevelManagerV1, ()>
    for SeleneState<BackendData>
{
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &manager::ZwlrForeignToplevelManagerV1,
        request: manager::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        if let manager::Request::Stop = request {
            state.foreign_toplevel.remove_manager(resource);
        }
    }
}

impl<BackendData: Backend> Dispatch<handle::ZwlrForeignToplevelHandleV1, HandleData>
    for SeleneState<BackendData>
{
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &handle::ZwlrForeignToplevelHandleV1,
        request: handle::Request,
        data: &HandleData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            handle::Request::Activate { .. } => {
                let window = restore_minimized(state, data.window_id)
                    .or_else(|| state.window_by_id(data.window_id));
                if let Some(window) = window {
                    focus_window(state, &window, SERIAL_COUNTER.next_serial());
                }
            }
            handle::Request::Close => {
                let window = state.window_by_id(data.window_id).or_else(|| {
                    state
                        .foreign_toplevel
                        .minimized
                        .get(&data.window_id)
                        .map(|minimized| minimized.window.clone())
                });
                if let Some(window) = window {
                    close_window(&window);
                }
            }
            handle::Request::SetMaximized => {
                if let Some(window) = state.window_by_id(data.window_id) {
                    let maximized = window
                        .0
                        .toplevel()
                        .map(|toplevel| {
                            toplevel
                                .current_state()
                                .states
                                .contains(xdg_toplevel::State::Maximized)
                        })
                        .unwrap_or(false);
                    if !maximized {
                        toggle_maximized(state, &window);
                    }
                }
            }
            handle::Request::UnsetMaximized => {
                if let Some(window) = state.window_by_id(data.window_id) {
                    let maximized = window
                        .0
                        .toplevel()
                        .map(|toplevel| {
                            toplevel
                                .current_state()
                                .states
                                .contains(xdg_toplevel::State::Maximized)
                        })
                        .unwrap_or(false);
                    if maximized {
                        toggle_maximized(state, &window);
                    }
                }
            }
            handle::Request::SetFullscreen { .. } => {
                if let Some(window) = state.window_by_id(data.window_id) {
                    let fullscreen = window
                        .0
                        .toplevel()
                        .map(|toplevel| {
                            toplevel
                                .current_state()
                                .states
                                .contains(xdg_toplevel::State::Fullscreen)
                        })
                        .unwrap_or(false);
                    if !fullscreen {
                        toggle_fullscreen(state, &window);
                    }
                }
            }
            handle::Request::UnsetFullscreen => {
                if let Some(window) = state.window_by_id(data.window_id) {
                    let fullscreen = window
                        .0
                        .toplevel()
                        .map(|toplevel| {
                            toplevel
                                .current_state()
                                .states
                                .contains(xdg_toplevel::State::Fullscreen)
                        })
                        .unwrap_or(false);
                    if fullscreen {
                        toggle_fullscreen(state, &window);
                    }
                }
            }
            // Panel hide/show: unmap the window and remember where it was.
            handle::Request::SetMinimized => {
                if let Some(window) = state.window_by_id(data.window_id) {
                    minimize_window(state, &window);
                }
            }
            handle::Request::UnsetMinimized => {
                if let Some(window) = restore_window(state, data.window_id) {
                    focus_window(state, &window, SERIAL_COUNTER.next_serial());
                }
            }
            handle::Request::Destroy => {
                state
                    .foreign_toplevel
                    .forget_handle(data.window_id, resource.id());
            }
            _ => {}
        }
        state
            .foreign_toplevel
            .broadcast_states(&state.space, state.focused_window);
    }
}

fn restore_minimized<BackendData: Backend>(
    state: &mut SeleneState<BackendData>,
    id: WindowId,
) -> Option<WindowElement> {
    let minimized = state.foreign_toplevel.minimized.remove(&id)?;
    if !minimized.window.alive() {
        return None;
    }

    let workspace = state
        .window_workspaces
        .get(&id)
        .copied()
        .unwrap_or(state.current_workspace);
    if workspace != state.current_workspace {
        // Remember where the window was, switch to its workspace, and let the
        // normal workspace apply pass map it back.
        //
        // Pamiętamy pozycję, przełączamy przestrzeń i pozwalamy normalnemu
        // przebiegowi przywrócić okno na mapę.
        state.offscreen_locations.insert(id, minimized.location);
        crate::wm::workspace::switch_workspace(state, workspace);
        if state.space.element_location(&minimized.window).is_none() {
            state
                .space
                .map_element(minimized.window.clone(), minimized.location, true);
        }
    } else {
        minimized.window.start_open_animation();
        state
            .space
            .map_element(minimized.window.clone(), minimized.location, true);
    }
    // Mapping a window does not by itself schedule a DRM repaint.
    //
    // Zmapowanie okna samo w sobie nie zamawia przerysowania DRM.
    state.reset_all_outputs();
    Some(minimized.window)
}

/// Hides a window and remembers its position (taskbar minimize / shortcut).
///
/// Ukrywa okno i pamięta jego pozycję (minimalizacja z paska lub skrótem).
pub fn minimize_window<BackendData: Backend>(
    state: &mut SeleneState<BackendData>,
    window: &WindowElement,
) {
    let Some(id) = window.id() else {
        return;
    };
    if state.foreign_toplevel.minimized.contains_key(&id) {
        return;
    }
    // A window on another workspace is already off-screen; remember its last
    // position so restoring it later still works.
    //
    // Okno na innej przestrzeni jest już poza ekranem; pamiętamy ostatnią
    // pozycję, żeby późniejsze przywrócenie nadal działało.
    let location = state
        .space
        .element_location(window)
        .or_else(|| state.offscreen_locations.get(&id).copied());
    let Some(location) = location else {
        return;
    };
    state.record_closing_window(window);
    state.space.unmap_elem(window);
    // A hidden window sends no new frame. Clear any fullscreen marker and ask
    // every output to repaint so the desktop reappears immediately (DRM only
    // renders on demand).
    //
    // Ukryte okno nie wysyła nowej klatki. Czyścimy znacznik pełnego ekranu
    // i prosimy wszystkie wyjścia o przerysowanie, żeby pulpit wrócił od razu
    // (DRM rysuje tylko na żądanie).
    if let Some(surface) = window.wl_surface() {
        crate::wm::window_manager::clear_fullscreen_marker(state, &surface);
    }
    state.reset_all_outputs();
    let flags = flags_for(window, None, true);
    state.foreign_toplevel.minimized.insert(
        id,
        MinimizedWindow {
            window: window.clone(),
            location,
        },
    );
    state.foreign_toplevel.set_flags(id, flags);
    if state.focused_window == Some(id) {
        if let Some(keyboard) = state.seat.get_keyboard() {
            keyboard.set_focus(state, None, SERIAL_COUNTER.next_serial());
        }
    }
    state
        .foreign_toplevel
        .broadcast_states(&state.space, state.focused_window);
}

/// Restores a minimized window and returns it.
///
/// Przywraca zminimalizowane okno i je zwraca.
pub fn restore_window<BackendData: Backend>(
    state: &mut SeleneState<BackendData>,
    id: WindowId,
) -> Option<WindowElement> {
    restore_minimized(state, id)
}
