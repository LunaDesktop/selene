//! XWayland: X11 window manager and protocol glue.
//!
//! Podłącza Xwayland do Selene: mapuje okna X11 do `Space`, obsługuje
//! przenoszenie/rozmiar, maksymalizację, pełny ekran oraz schowek X11 ↔ Wayland.

use std::{cell::RefCell, os::unix::io::OwnedFd, sync::Arc};

use smithay::{
    desktop::{space::SpaceElement, Window},
    input::pointer::Focus,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Rectangle, SERIAL_COUNTER},
    wayland::{
        compositor::with_states,
        selection::{
            data_device::{
                clear_data_device_selection, current_data_device_selection_userdata,
                request_data_device_client_selection, set_data_device_selection,
            },
            primary_selection::{
                clear_primary_selection, current_primary_selection_userdata,
                request_primary_client_selection, set_primary_selection,
            },
            SelectionTarget,
        },
        xwayland_keyboard_grab::XWaylandKeyboardGrabHandler,
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{
        xwm::{Reorder, ResizeEdge as X11ResizeEdge, XwmId},
        X11Surface, X11Wm, XwmHandler,
    },
};
use tracing::{trace, warn};

use crate::{
    state::{Backend, SeleneState},
    wm::{
        focus::KeyboardFocusTarget,
        grabs::{
            PointerMoveSurfaceGrab, PointerResizeSurfaceGrab, ResizeData, ResizeState,
            TouchMoveSurfaceGrab,
        },
        ssd::HEADER_BAR_HEIGHT,
        window::WindowElement,
        window_manager::{
            clear_fullscreen_marker, focus_window, output_work_area, place_new_window,
            FullscreenSurface, SurfaceData,
        },
    },
};

impl<BackendData: Backend + 'static> XWaylandShellHandler for SeleneState<BackendData> {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, _wl_surface: WlSurface, surface: X11Surface) {
        // The X11 window gets its Wayland surface only after the first commit.
        // Re-apply keyboard focus now that the surface exists, and repaint.
        //
        // Okno X11 dostaje powierzchnię Waylanda dopiero po pierwszym commicie;
        // ponawiamy focus i prosimy o przerysowanie.
        if let Some(element) = x11_element(self, &surface) {
            if self.focused_window == element.id() {
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(
                        self,
                        Some(KeyboardFocusTarget::Window(element.0.clone())),
                        SERIAL_COUNTER.next_serial(),
                    );
                }
            }
        }
        self.reset_all_outputs();
    }
}

impl<BackendData: Backend + 'static> XWaylandKeyboardGrabHandler for SeleneState<BackendData> {
    fn keyboard_focus_for_xsurface(&self, surface: &WlSurface) -> Option<Self::KeyboardFocus> {
        let window = self
            .space
            .elements()
            .find(|window| window.wl_surface().as_deref() == Some(surface))?;
        Some(KeyboardFocusTarget::Window(window.0.clone()))
    }
}

/// Finds the `WindowElement` backed by an X11 surface.
///
/// Szuka elementu okna opartego na powierzchni X11.
fn x11_element<B: Backend + 'static>(
    state: &SeleneState<B>,
    surface: &X11Surface,
) -> Option<WindowElement> {
    state
        .space
        .elements()
        .find(|element| matches!(element.0.x11_surface(), Some(w) if w == surface))
        .cloned()
        .or_else(|| {
            state
                .windows
                .values()
                .find(|element| matches!(element.0.x11_surface(), Some(w) if w == surface))
                .cloned()
        })
}

/// Size of the X11 content for a window living in an outer `WindowElement` box.
///
/// Our SSD header is drawn by Selene, so the X11 client must not include it in
/// its own geometry.
///
/// Rozmiar treści X11 dla zewnętrznego prostokąta `WindowElement`. Pasek SSD
/// rysuje Selene, więc klient X11 nie może go sobie doliczać.
fn content_size(
    window: &WindowElement,
    outer: smithay::utils::Size<i32, Logical>,
) -> smithay::utils::Size<i32, Logical> {
    if window.decoration_state().is_ssd {
        smithay::utils::Size::from((outer.w, (outer.h - HEADER_BAR_HEIGHT).max(1)))
    } else {
        outer
    }
}

fn content_rect(window: &WindowElement, outer: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    Rectangle::new(outer.loc, content_size(window, outer.size))
}

/// Registers and maps a managed X11 window using Luna's window policy.
fn map_managed_window<B: Backend + 'static>(state: &mut SeleneState<B>, surface: X11Surface) {
    if surface.set_mapped(true).is_err() {
        return;
    }

    let window = WindowElement(Window::new_x11_window(surface.clone()));
    state.register_window(&window);
    place_new_window(state, window.clone(), true);

    // First configure while the window is still undecorated: the X11 client's
    // geometry is the content rectangle, our header is added afterwards.
    if let Some(bbox) = state.space.element_bbox(&window) {
        let _ = surface.configure(bbox);
    }
    window.set_ssd(!surface.is_decorated());
    focus_window(state, &window, SERIAL_COUNTER.next_serial());
    state.reset_all_outputs();
}

/// Restores a maximized/fullscreened X11 window to its saved floating box.
fn restore_x11<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    surface: &X11Surface,
) {
    let outer = window
        .take_restore_geometry()
        .or_else(|| state.space.element_bbox(window))
        .unwrap_or_else(|| window.geometry());

    let _ = surface.set_maximized(false);
    let _ = surface.set_fullscreen(false);
    window.set_maximized(false);
    window.set_ssd(!surface.is_decorated());

    let content = content_rect(window, outer);
    let _ = surface.configure(content);
    state.space.map_element(window.clone(), outer.loc, true);
    focus_window(state, window, SERIAL_COUNTER.next_serial());
    state.reset_all_outputs();
}

fn maximize_x11<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    surface: &X11Surface,
) {
    if surface.is_fullscreen() {
        restore_x11(state, window, surface);
    }
    if surface.is_maximized() {
        return;
    }

    let outer = state
        .space
        .element_bbox(window)
        .unwrap_or_else(|| window.geometry());
    window.store_restore_geometry(outer);

    let Some(output) = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.space.outputs().next().cloned())
    else {
        return;
    };
    let Some(area) =
        output_work_area(state, &output).or_else(|| state.space.output_geometry(&output))
    else {
        return;
    };

    let _ = surface.set_maximized(true);
    window.set_maximized(true);
    let _ = surface.configure(content_rect(window, area));
    state.space.map_element(window.clone(), area.loc, true);
    focus_window(state, window, SERIAL_COUNTER.next_serial());
    state.reset_all_outputs();
}

fn fullscreen_x11<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    surface: &X11Surface,
) {
    if surface.is_fullscreen() {
        return;
    }
    if surface.is_maximized() {
        restore_x11(state, window, surface);
    }

    let outer = state
        .space
        .element_bbox(window)
        .unwrap_or_else(|| window.geometry());
    window.store_restore_geometry(outer);

    let Some(output) = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.space.outputs().next().cloned())
    else {
        return;
    };
    let Some(geometry) = state.space.output_geometry(&output) else {
        return;
    };

    let _ = surface.set_fullscreen(true);
    window.set_maximized(false);
    window.set_ssd(false);
    let _ = surface.configure(geometry);
    state.space.map_element(window.clone(), geometry.loc, true);

    output
        .user_data()
        .insert_if_missing(FullscreenSurface::default);
    if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
        fullscreen.set(window.clone());
    }
    state.backend_data.reset_buffers(&output);
    focus_window(state, window, SERIAL_COUNTER.next_serial());
}

fn unfullscreen_x11<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    surface: &X11Surface,
) {
    let _ = surface.set_fullscreen(false);
    window.set_ssd(!surface.is_decorated());
    if let Some(wl_surface) = window.wl_surface() {
        clear_fullscreen_marker(state, wl_surface.as_ref());
    }
    restore_x11(state, window, surface);
}

impl<BackendData: Backend + 'static> SeleneState<BackendData> {
    /// SSD maximize button for an X11 window.
    ///
    /// Przycisk maksymalizacji w pasku SSD dla okna X11.
    pub fn maximize_request_x11(&mut self, surface: &X11Surface) {
        if let Some(element) = x11_element(self, surface) {
            maximize_x11(self, &element, surface);
        }
    }

    /// SSD drag / X11 `_NET_WM_MOVERESIZE` move request.
    ///
    /// Przeciąganie za pasek SSD albo żądanie przesunięcia z X11.
    pub fn move_request_x11(&mut self, surface: &X11Surface) {
        let Some(element) = x11_element(self, surface) else {
            return;
        };
        if surface.is_maximized() || surface.is_fullscreen() {
            restore_x11(self, &element, surface);
        }

        if let Some(touch) = self.seat.get_touch() {
            if let Some(start_data) = touch.grab_start_data() {
                let initial_window_location = self
                    .space
                    .element_location(&element)
                    .unwrap_or_else(|| surface.geometry().loc);
                let grab = TouchMoveSurfaceGrab {
                    start_data,
                    window: element,
                    initial_window_location,
                    snap_zone: None,
                    restore_from_maximized: false,
                };
                touch.set_grab(self, grab, SERIAL_COUNTER.next_serial());
                return;
            }
        }

        let Some(start_data) = self.pointer.grab_start_data() else {
            return;
        };
        let initial_window_location = self
            .space
            .element_location(&element)
            .unwrap_or_else(|| surface.geometry().loc);
        let grab = PointerMoveSurfaceGrab {
            start_data,
            window: element,
            initial_window_location,
            snap_zone: None,
            restore_from_maximized: false,
        };
        let pointer = self.pointer.clone();
        pointer.set_grab(self, grab, SERIAL_COUNTER.next_serial(), Focus::Clear);
    }

    /// Toggles fullscreen for an X11 window (keyboard shortcut / IPC).
    ///
    /// Przełącza pełny ekran okna X11 (skrót / IPC).
    pub fn toggle_fullscreen_x11(&mut self, window: &WindowElement) {
        let Some(surface) = window.0.x11_surface().cloned() else {
            return;
        };
        if surface.is_fullscreen() {
            unfullscreen_x11(self, window, &surface);
        } else {
            fullscreen_x11(self, window, &surface);
        }
    }

    /// Toggles maximize for an X11 window (taskbar / IPC).
    ///
    /// Przełącza maksymalizację okna X11 (pasek zadań / IPC).
    pub fn toggle_maximized_x11(&mut self, window: &WindowElement) {
        let Some(surface) = window.0.x11_surface().cloned() else {
            return;
        };
        if surface.is_maximized() || surface.is_fullscreen() {
            restore_x11(self, window, &surface);
        } else {
            maximize_x11(self, window, &surface);
        }
    }

    /// Maximizes an X11 window (leaving fullscreen first when needed).
    ///
    /// Maksymalizuje okno X11 (wychodząc wcześniej z pełnego ekranu).
    pub fn maximize_window_x11(&mut self, window: &WindowElement) {
        let Some(surface) = window.0.x11_surface().cloned() else {
            return;
        };
        if surface.is_fullscreen() {
            restore_x11(self, window, &surface);
        }
        if !surface.is_maximized() {
            maximize_x11(self, window, &surface);
        }
    }

    /// Restores an X11 window from maximize/fullscreen.
    ///
    /// Przywraca okno X11 z maksymalizacji lub pełnego ekranu.
    pub fn restore_window_x11(&mut self, window: &WindowElement) {
        let Some(surface) = window.0.x11_surface().cloned() else {
            return;
        };
        if surface.is_maximized() || surface.is_fullscreen() {
            if surface.is_fullscreen() {
                unfullscreen_x11(self, window, &surface);
            } else {
                restore_x11(self, window, &surface);
            }
        }
    }
}

impl<BackendData: Backend + 'static> XwmHandler for SeleneState<BackendData> {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("XWM nie został uruchomiony")
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        map_managed_window(self, window);
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, surface: X11Surface) {
        let element = WindowElement(Window::new_x11_window(surface.clone()));
        self.register_window(&element);
        element.set_ssd(false);
        self.space
            .map_element(element, surface.geometry().loc, true);
        self.reset_all_outputs();
    }

    fn unmapped_window(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(element) = x11_element(self, &surface) {
            if !surface.is_override_redirect() {
                self.record_closing_window(&element);
            }
            self.space.unmap_elem(&element);
            if self.focused_window == element.id() {
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(
                        self,
                        Option::<KeyboardFocusTarget>::None,
                        SERIAL_COUNTER.next_serial(),
                    );
                }
                self.focused_window = None;
            }
        }
        if !surface.is_override_redirect() {
            let _ = surface.set_mapped(false);
        }
        self.reset_all_outputs();
    }

    fn destroyed_window(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(element) = x11_element(self, &surface) {
            if !surface.is_override_redirect() {
                self.record_closing_window(&element);
            }
            if let Some(id) = element.id() {
                if self.focused_window == Some(id) {
                    if let Some(keyboard) = self.seat.get_keyboard() {
                        keyboard.set_focus(
                            self,
                            Option::<KeyboardFocusTarget>::None,
                            SERIAL_COUNTER.next_serial(),
                        );
                    }
                    self.focused_window = None;
                }
                self.windows.remove(&id);
                self.window_workspaces.remove(&id);
                self.offscreen_locations.remove(&id);
            }
            self.space.unmap_elem(&element);
        }
        self.reset_all_outputs();
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        surface: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        let Some(element) = x11_element(self, &surface) else {
            return;
        };
        let mut geometry = surface.geometry();
        if let Some(w) = w {
            geometry.size.w = w as i32;
        }
        if let Some(h) = h {
            geometry.size.h = h as i32;
        }
        let location = self
            .space
            .element_location(&element)
            .unwrap_or(geometry.loc);
        let _ = surface.configure(Rectangle::new(location, geometry.size));
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        surface: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        let Some(element) = x11_element(self, &surface) else {
            return;
        };
        self.space.map_element(element, geometry.loc, false);
        self.reset_all_outputs();
    }

    fn maximize_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(element) = x11_element(self, &surface) {
            maximize_x11(self, &element, &surface);
        }
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(element) = x11_element(self, &surface) {
            restore_x11(self, &element, &surface);
        }
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(element) = x11_element(self, &surface) {
            fullscreen_x11(self, &element, &surface);
        }
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(element) = x11_element(self, &surface) {
            unfullscreen_x11(self, &element, &surface);
        }
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        surface: X11Surface,
        _button: u32,
        edges: X11ResizeEdge,
    ) {
        let Some(element) = x11_element(self, &surface) else {
            return;
        };
        let Some(start_data) = self.pointer.grab_start_data() else {
            return;
        };
        let location = self
            .space
            .element_location(&element)
            .unwrap_or_else(|| surface.geometry().loc);
        let size = surface.geometry().size;

        if let Some(wl_surface) = element.wl_surface() {
            with_states(wl_surface.as_ref(), move |states| {
                if let Some(data) = states.data_map.get::<RefCell<SurfaceData>>() {
                    data.borrow_mut().resize_state = ResizeState::Resizing(ResizeData {
                        edges: edges.into(),
                        initial_window_location: location,
                        initial_window_size: size,
                    });
                }
            });
        }

        let grab = PointerResizeSurfaceGrab {
            start_data,
            window: element,
            edges: edges.into(),
            initial_window_location: location,
            initial_window_size: size,
            last_window_size: size,
        };
        let pointer = self.pointer.clone();
        pointer.set_grab(self, grab, SERIAL_COUNTER.next_serial(), Focus::Clear);
    }

    fn move_request(&mut self, _xwm: XwmId, surface: X11Surface, _button: u32) {
        self.move_request_x11(&surface);
    }

    fn allow_selection_access(&mut self, xwm: XwmId, _selection: SelectionTarget) -> bool {
        if let Some(keyboard) = self.seat.get_keyboard() {
            if let Some(KeyboardFocusTarget::Window(window)) = keyboard.current_focus() {
                if let Some(surface) = window.x11_surface() {
                    return surface.xwm_id() == Some(xwm);
                }
            }
        }
        false
    }

    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) {
        // When the active selection is Selene's cached text, serve it directly.
        let cached = match selection {
            SelectionTarget::Clipboard => current_data_device_selection_userdata(&self.seat)
                .and_then(|content| match &*content {
                    crate::clipboard::SelectionContent::Text(text) => Some(Arc::clone(text)),
                    crate::clipboard::SelectionContent::X11 => None,
                }),
            SelectionTarget::Primary => {
                current_primary_selection_userdata(&self.seat).and_then(|content| match &*content {
                    crate::clipboard::SelectionContent::Text(text) => Some(Arc::clone(text)),
                    crate::clipboard::SelectionContent::X11 => None,
                })
            }
        };
        if let Some(text) = cached {
            crate::clipboard::write_selection_fd(fd, text.as_bytes().to_vec());
            return;
        }
        match selection {
            SelectionTarget::Clipboard => {
                if let Err(err) = request_data_device_client_selection(&self.seat, mime_type, fd) {
                    warn!(?err, "nie można przekazać schowka z Waylanda do X11");
                }
            }
            SelectionTarget::Primary => {
                if let Err(err) = request_primary_client_selection(&self.seat, mime_type, fd) {
                    warn!(?err, "nie można przekazać primary z Waylanda do X11");
                }
            }
        }
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        trace!(?selection, ?mime_types, "schowek z X11");
        if selection == SelectionTarget::Clipboard {
            // X11 selection replaced anything cached from a Wayland client.
            self.clipboard_cache.invalidate();
        }
        match selection {
            SelectionTarget::Clipboard => set_data_device_selection(
                &self.display_handle,
                &self.seat,
                mime_types,
                crate::clipboard::SelectionContent::X11,
            ),
            SelectionTarget::Primary => set_primary_selection(
                &self.display_handle,
                &self.seat,
                mime_types,
                crate::clipboard::SelectionContent::X11,
            ),
        }
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        // Only clear selections that actually came from X11 — cached text owned
        // by the compositor must survive the original X11 owner going away.
        if !crate::clipboard::selection_is_x11(self, selection) {
            return;
        }
        match selection {
            SelectionTarget::Clipboard => {
                clear_data_device_selection(&self.display_handle, &self.seat)
            }
            SelectionTarget::Primary => clear_primary_selection(&self.display_handle, &self.seat),
        }
    }

    fn disconnected(&mut self, _xwm: XwmId) {
        self.xwm = None;
        self.xdisplay = None;
        if let Some(runtime) = crate::state::marker_dir() {
            let _ = std::fs::remove_file(runtime.join("luna-display"));
        }
    }
}
