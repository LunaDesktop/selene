//! `wl_seat`, `wl_data_device`, clipboard, selections and input devices.
//!
//! Seat, schowek, selekcje i urządzenia wejścia. Skróty klawiszowe
//! są przechwytywane w `wm::input`, zanim klawisz poleci do klienta.

use std::os::unix::io::OwnedFd;

use smithay::{
    desktop::space::SpaceElement,
    input::{
        keyboard::LedState,
        pointer::{CursorImageStatus, CursorImageSurfaceData},
        Seat, SeatHandler, SeatState,
    },
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Point, SERIAL_COUNTER},
    wayland::{
        compositor::with_states,
        keyboard_shortcuts_inhibit::{
            KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState,
            KeyboardShortcutsInhibitor,
        },
        pointer_constraints::{with_pointer_constraint, PointerConstraintsHandler},
        seat::WaylandFocus,
        selection::{
            data_device::{
                set_data_device_focus, ClientDndGrabHandler, DataDeviceHandler, DataDeviceState,
                ServerDndGrabHandler,
            },
            primary_selection::{
                set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
            },
            wlr_data_control::{DataControlHandler, DataControlState},
            SelectionHandler,
        },
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
        },
    },
};

use crate::{
    state::{Backend, DndIcon, SeleneState},
    wm::{
        focus::{KeyboardFocusTarget, PointerFocusTarget},
        window_manager::{activate_window, focus_window},
    },
};

impl<BackendData: Backend> DataDeviceHandler for SeleneState<BackendData> {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl<BackendData: Backend> ClientDndGrabHandler for SeleneState<BackendData> {
    fn started(
        &mut self,
        _source: Option<smithay::reexports::wayland_server::protocol::wl_data_source::WlDataSource>,
        icon: Option<WlSurface>,
        _seat: Seat<Self>,
    ) {
        let offset = if let CursorImageStatus::Surface(ref surface) = self.cursor_status {
            with_states(surface, |states| {
                let hotspot = states
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .hotspot;
                Point::from((-hotspot.x, -hotspot.y))
            })
        } else {
            (0, 0).into()
        };
        self.dnd_icon = icon.map(|surface| DndIcon { surface, offset });
    }

    fn dropped(&mut self, _target: Option<WlSurface>, _validated: bool, _seat: Seat<Self>) {
        self.dnd_icon = None;
    }
}

impl<BackendData: Backend> ServerDndGrabHandler for SeleneState<BackendData> {
    fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {
        // Selene nie prowadzi serwerowych źródeł DnD; klienci obsługują transfer.
    }
}

impl<BackendData: Backend> SelectionHandler for SeleneState<BackendData> {
    type SelectionUserData = crate::clipboard::SelectionContent;

    fn new_selection(
        &mut self,
        ty: smithay::wayland::selection::SelectionTarget,
        source: Option<smithay::wayland::selection::SelectionSource>,
        _seat: Seat<Self>,
    ) {
        let mime_types = source.map(|source| source.mime_types());
        #[cfg(feature = "xwayland")]
        if let Some(xwm) = self.xwm.as_mut() {
            if let Err(err) = xwm.new_selection(ty, mime_types.clone()) {
                tracing::warn!(?err, ?ty, "nie można ustawić schowka X11 z Waylanda");
            }
        }
        // Plain-text clipboard selections are cached in the compositor so they
        // survive the source client exiting. Defer the read until Smithay has
        // installed the new selection (it happens right after this callback).
        if ty == smithay::wayland::selection::SelectionTarget::Clipboard {
            match mime_types {
                Some(mime_types) => self.clipboard_cache.queue_capture(mime_types),
                None => self.clipboard_cache.invalidate(),
            }
        }
    }

    fn send_selection(
        &mut self,
        ty: smithay::wayland::selection::SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        user_data: &Self::SelectionUserData,
    ) {
        match user_data {
            crate::clipboard::SelectionContent::Text(text) => {
                crate::clipboard::write_selection_fd(fd, text.as_bytes().to_vec());
            }
            #[cfg(feature = "xwayland")]
            crate::clipboard::SelectionContent::X11 => {
                if let Some(xwm) = self.xwm.as_mut() {
                    if let Err(err) = xwm.send_selection(ty, mime_type, fd, self.handle.clone()) {
                        tracing::warn!(?err, "nie można przekazać schowka do X11");
                    }
                }
            }
        }
    }
}

impl<BackendData: Backend> PrimarySelectionHandler for SeleneState<BackendData> {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}

impl<BackendData: Backend> DataControlHandler for SeleneState<BackendData> {
    fn data_control_state(&self) -> &DataControlState {
        &self.data_control_state
    }
}

impl<BackendData: Backend> SeatHandler for SeleneState<BackendData> {
    type KeyboardFocus = KeyboardFocusTarget;
    type PointerFocus = PointerFocusTarget;
    type TouchFocus = PointerFocusTarget;

    fn seat_state(&mut self) -> &mut SeatState<SeleneState<BackendData>> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, target: Option<&KeyboardFocusTarget>) {
        let dh = &self.display_handle;
        let wl_surface = target.and_then(WaylandFocus::wl_surface);
        let focus = wl_surface.and_then(|surface| dh.get_client(surface.id()).ok());
        set_data_device_focus(dh, seat, focus.clone());
        set_primary_focus(dh, seat, focus);
        self.focused_window = target.and_then(|target| match target {
            KeyboardFocusTarget::Window(window) => self
                .space
                .elements()
                .find(|w| w.0 == *window)
                .and_then(|w| w.id()),
            _ => None,
        });
        if self.focused_window.is_some() {
            self.last_window_focus = self.focused_window;
        }
        // Keep the inactive-window dimming in sync with keyboard focus. Doing it
        // here covers every focus path (clicks, shortcuts, layers taking focus).
        //
        // Utrzymujemy przyciemnienie nieaktywnych okien zgodnie z focusem.
        // Tutaj obejmuje to każdą ścieżkę (kliknięcia, skróty, warstwy).
        for window in self.windows.values() {
            window.set_active(window.id() == self.focused_window);
            #[cfg(feature = "xwayland")]
            if let Some(surface) = window.0.x11_surface() {
                let _ = surface.set_activated(window.id() == self.focused_window);
            }
        }
        tracing::debug!(focused = ?self.focused_window, "focus bookkeeping");
        self.foreign_toplevel
            .broadcast_states(&self.space, self.focused_window);
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.cursor_status = image;
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, led_state: LedState) {
        self.backend_data.update_led_state(led_state);
    }
}

impl<BackendData: Backend> KeyboardShortcutsInhibitHandler for SeleneState<BackendData> {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.keyboard_shortcuts_inhibit_state
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        // Gry i zdalne pulpity mogą przejąć Super/Alt+Tab.
        inhibitor.activate();
    }
}

impl<BackendData: Backend> PointerConstraintsHandler for SeleneState<BackendData> {
    fn new_constraint(
        &mut self,
        surface: &WlSurface,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
    ) {
        let Some(current_focus) = pointer.current_focus() else {
            return;
        };
        if current_focus.wl_surface().as_deref() == Some(surface) {
            with_pointer_constraint(surface, pointer, |constraint| {
                if let Some(constraint) = constraint {
                    constraint.activate();
                }
            });
        }
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        if with_pointer_constraint(surface, pointer, |constraint| {
            constraint.is_some_and(|constraint| constraint.is_active())
        }) {
            let origin = self
                .window_for_surface(surface)
                .map(|window| window.geometry().loc.to_f64())
                .unwrap_or_default();
            pointer.set_location(origin + location);
        }
    }
}

impl<BackendData: Backend> XdgActivationHandler for SeleneState<BackendData> {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        if let Some((serial, seat)) = data.serial {
            let keyboard = self.seat.get_keyboard().unwrap();
            Seat::from_resource(&seat) == Some(self.seat.clone())
                && keyboard
                    .last_enter()
                    .map(|last_enter| serial.is_no_older_than(&last_enter))
                    .unwrap_or(false)
        } else {
            false
        }
    }

    fn request_activation(
        &mut self,
        _token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if token_data.timestamp.elapsed().as_secs() >= 10 {
            return;
        }
        let window = self.window_for_surface(&surface);
        if let Some(window) = window {
            activate_window(self, &window);
            focus_window(self, &window, SERIAL_COUNTER.next_serial());
        }
    }
}
