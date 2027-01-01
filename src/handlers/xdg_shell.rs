//! `xdg_wm_base`: toplevels, popups, move/resize and fullscreen.
//!
//! XDG-shell — okna, popupy, przesuwanie/zmiana rozmiaru oraz
//! Pełny ekran. Nowe okna trafiają do `wm::window_manager`.

use std::cell::RefCell;

use smithay::{
    desktop::{
        find_popup_root_surface, get_popup_toplevel_coords, layer_map_for_output,
        space::SpaceElement, PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy,
        Space, Window, WindowSurfaceType,
    },
    input::{pointer::Focus, Seat},
    reexports::{
        wayland_protocols::xdg::{decoration as xdg_decoration, shell::server::xdg_toplevel},
        wayland_server::{
            protocol::{wl_output, wl_seat, wl_surface::WlSurface},
            Resource,
        },
    },
    utils::{Logical, Point, Serial},
    wayland::{
        compositor::{self, with_states},
        seat::WaylandFocus,
        shell::xdg::{
            Configure, PopupSurface, PositionerState, ShellClient, ToplevelSurface,
            XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
        },
    },
};
use tracing::{trace, warn};

use crate::{
    state::{Backend, SeleneState},
    wm::{
        focus::KeyboardFocusTarget,
        grabs::{
            PointerMoveSurfaceGrab, PointerResizeSurfaceGrab, ResizeData, ResizeEdge, ResizeState,
            TouchMoveSurfaceGrab, TouchResizeSurfaceGrab,
        },
        window::WindowElement,
        window_manager::{
            clamp_window_to_work_area, clear_fullscreen_marker, focus_window, fullscreen_target,
            output_work_area, place_new_window, remember_floating_geometry, restore_floating,
            restore_maximized_for_grab, settle_initial_placement, FullscreenSurface, SurfaceData,
        },
    },
};

impl<BackendData: Backend> XdgShellHandler for SeleneState<BackendData> {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_client(&mut self, client: ShellClient) {
        self.register_unresponsive_client(&client);
    }

    fn client_pong(&mut self, client: ShellClient) {
        self.on_unresponsive_pong(&client);
    }

    fn client_destroyed(&mut self, client: ShellClient) {
        self.on_unresponsive_client_destroyed(&client);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            self.record_closing_window(&window);
        }
        self.on_unresponsive_toplevel_destroyed(&surface);
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // Pierwszą konfigurację wysyła `commit` w handlerze kompozytora.
        let window = WindowElement(Window::new_wayland_window(surface.clone()));
        let id = self.register_window(&window);
        place_new_window(self, window.clone(), true);
        // Placement na razie używa rozmiaru zapasowego (przed pierwszym commitem
        // geometria to 0×0). Zapamiętujemy pozycję, żeby po commicie z prawdziwym
        // rozmiarem wycentrować okno ponownie.
        if let Some(location) = self.space.element_location(&window) {
            self.pending_initial_placement.insert(id, location);
        }
        focus_window(self, &window, smithay::utils::SERIAL_COUNTER.next_serial());

        compositor::add_post_commit_hook(surface.wl_surface(), |state: &mut Self, _, surface| {
            handle_toplevel_commit(&mut state.space, surface);
            settle_initial_placement(state, surface);
        });
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        // Do not send a configure here, the initial configure
        // of a xdg_surface has to be sent during the commit if
        // the surface is not already configured

        self.unconstrain_popup(&surface);

        if let Err(err) = self.popups.track_popup(PopupKind::from(surface)) {
            warn!("Failed to track popup: {}", err);
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            let geometry = positioner.get_geometry();
            state.geometry = geometry;
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let seat: Seat<SeleneState<BackendData>> = Seat::from_resource(&seat).unwrap();
        self.move_request_xdg(&surface, &seat, serial)
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        let seat: Seat<SeleneState<BackendData>> = Seat::from_resource(&seat).unwrap();

        if let Some(touch) = seat.get_touch() {
            if touch.has_grab(serial) {
                let start_data = touch.grab_start_data().unwrap();
                tracing::info!(?start_data);

                // If the client disconnects after requesting a move
                // we can just ignore the request
                let Some(window) = self.window_for_surface(surface.wl_surface()) else {
                    tracing::info!("no window");
                    return;
                };

                // If the focus was for a different surface, ignore the request.
                if start_data.focus.is_none()
                    || !start_data
                        .focus
                        .as_ref()
                        .unwrap()
                        .0
                        .same_client_as(&surface.wl_surface().id())
                {
                    tracing::info!("different surface");
                    return;
                }
                let geometry = window.geometry();
                let loc = self.space.element_location(&window).unwrap();
                let (initial_window_location, initial_window_size) = (loc, geometry.size);

                with_states(surface.wl_surface(), move |states| {
                    states
                        .data_map
                        .get::<RefCell<SurfaceData>>()
                        .unwrap()
                        .borrow_mut()
                        .resize_state = ResizeState::Resizing(ResizeData {
                        edges: edges.into(),
                        initial_window_location,
                        initial_window_size,
                    });
                });

                let grab = TouchResizeSurfaceGrab {
                    start_data,
                    window,
                    edges: edges.into(),
                    initial_window_location,
                    initial_window_size,
                    last_window_size: initial_window_size,
                };

                touch.set_grab(self, grab, serial);
                return;
            }
        }

        let pointer = seat.get_pointer().unwrap();

        // Check that this surface has a click grab.
        if !pointer.has_grab(serial) {
            return;
        }

        let start_data = pointer.grab_start_data().unwrap();

        let window = self.window_for_surface(surface.wl_surface()).unwrap();

        // If the focus was for a different surface, ignore the request.
        if start_data.focus.is_none()
            || !start_data
                .focus
                .as_ref()
                .unwrap()
                .0
                .same_client_as(&surface.wl_surface().id())
        {
            return;
        }

        let geometry = window.geometry();
        let loc = self.space.element_location(&window).unwrap();
        let (initial_window_location, initial_window_size) = (loc, geometry.size);

        with_states(surface.wl_surface(), move |states| {
            states
                .data_map
                .get::<RefCell<SurfaceData>>()
                .unwrap()
                .borrow_mut()
                .resize_state = ResizeState::Resizing(ResizeData {
                edges: edges.into(),
                initial_window_location,
                initial_window_size,
            });
        });

        let grab = PointerResizeSurfaceGrab {
            start_data,
            window,
            edges: edges.into(),
            initial_window_location,
            initial_window_size,
            last_window_size: initial_window_size,
        };

        pointer.set_grab(self, grab, serial, Focus::Clear);
    }

    fn ack_configure(&mut self, surface: WlSurface, configure: Configure) {
        if let Configure::Toplevel(configure) = configure {
            if let Some(serial) = with_states(&surface, |states| {
                if let Some(data) = states.data_map.get::<RefCell<SurfaceData>>() {
                    if let ResizeState::WaitingForFinalAck(_, serial) = data.borrow().resize_state {
                        return Some(serial);
                    }
                }

                None
            }) {
                // When the resize grab is released the surface
                // resize state will be set to WaitingForFinalAck
                // and the client will receive a configure request
                // without the resize state to inform the client
                // resizing has finished. Here we will wait for
                // the client to acknowledge the end of the
                // resizing. To check if the surface was resizing
                // before sending the configure we need to use
                // the current state as the received acknowledge
                // will no longer have the resize state set
                let is_resizing = with_states(&surface, |states| {
                    states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .current
                        .states
                        .contains(xdg_toplevel::State::Resizing)
                });

                if configure.serial >= serial && is_resizing {
                    with_states(&surface, |states| {
                        let mut data = states
                            .data_map
                            .get::<RefCell<SurfaceData>>()
                            .unwrap()
                            .borrow_mut();
                        if let ResizeState::WaitingForFinalAck(resize_data, _) = data.resize_state {
                            data.resize_state = ResizeState::WaitingForCommit(resize_data);
                        } else {
                            unreachable!()
                        }
                    });
                }
            }

            let window = self
                .space
                .elements()
                .find(|element| element.wl_surface().as_deref() == Some(&surface));
            if let Some(window) = window {
                use xdg_decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
                let is_ssd = configure
                    .state
                    .decoration_mode
                    .map(|mode| mode == Mode::ServerSide)
                    .unwrap_or(false);
                window.set_ssd(is_ssd);
            }
        }
    }

    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        wl_output: Option<wl_output::WlOutput>,
    ) {
        if surface
            .current_state()
            .capabilities
            .contains(xdg_toplevel::WmCapabilities::Fullscreen)
        {
            // NOTE: This is only one part of the solution. We can set the
            // location and configure size here, but the surface should be rendered fullscreen
            // independently from its buffer size
            let wl_surface = surface.wl_surface();

            // Resolve the output once and use it both for the target geometry and
            // for the fullscreen marker. If the client's `wl_output` hint is
            // stale, following the window keeps the two in sync.
            //
            // Wyjście ustalamy raz i używamy go zarówno dla docelowej geometrii,
            // jak i dla znacznika pełnego ekranu. Gdy `wl_output` od klienta jest
            // nieaktualny, pójście za oknem utrzymuje oba w zgodzie.
            if let Some((output, geometry)) =
                fullscreen_target(wl_surface, wl_output.as_ref(), &mut self.space)
            {
                let Some(window) = self.window_for_surface(wl_surface) else {
                    return;
                };

                // Remember the floating geometry so leaving fullscreen can restore
                // a normal window instead of keeping the fullscreen size.
                //
                // Zapamiętujemy geometrię pływającą, żeby wyjście z pełnego ekranu
                // przywróciło normalne okno zamiast rozmiaru pełnoekranowego.
                if !window.is_maximized() {
                    remember_floating_geometry(self, &window);
                }
                window.set_maximized(false);

                // The client may not have bound this output yet; the compositor
                // can still decide which output hosts the fullscreen surface.
                //
                // Klient mógł jeszcze nie związać tego wyjścia; kompozytor i tak
                // decyduje, na którym wyjściu ląduje powierzchnia pełnoekranowa.
                let client_output = self
                    .display_handle
                    .get_client(wl_surface.id())
                    .ok()
                    .and_then(|client| output.client_outputs(&client).next());

                // A window can only be fullscreen on one screen: drop any marker
                // left on another output before claiming this one.
                //
                // Okno może być pełnoekranowe tylko na jednym ekranie: usuwamy
                // znacznik z innego wyjścia, zanim zajmiemy to.
                clear_fullscreen_marker(self, wl_surface);
                output
                    .user_data()
                    .insert_if_missing(FullscreenSurface::default);
                if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
                    fullscreen.set(window.clone());
                }

                surface.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Fullscreen);
                    state.states.unset(xdg_toplevel::State::Maximized);
                    state.size = Some(geometry.size);
                    state.fullscreen_output = client_output;
                });

                // Pin the window to its own output as well. The render pass then
                // draws it only here, and the space of the other monitors never
                // includes it in their frames.
                //
                // Przypinamy okno do jego wyjścia. Renderowanie rysuje je wtedy
                // tylko tutaj, a przestrzeń pozostałych monitorów w ogóle go nie
                // zawiera w swoich klatkach.
                self.space.map_element(window, geometry.loc, true);
                trace!(?output, "fullscreen");
            }
        }

        // The protocol demands us to always reply with a configure,
        // regardless of we fulfilled the request or not
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        } else {
            // Will be sent during initial configure
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if !surface
            .current_state()
            .states
            .contains(xdg_toplevel::State::Fullscreen)
        {
            return;
        }

        // Restore the floating geometry remembered when entering fullscreen.
        //
        // Przywracamy geometrię pływającą zapamiętaną przy wejściu w pełny ekran.
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            if restore_floating(self, &window) {
                focus_window(self, &window, smithay::utils::SERIAL_COUNTER.next_serial());
                return;
            }
        }

        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Fullscreen);
            state.size = None;
            state.fullscreen_output.take();
        });

        // `fullscreen_output` is only a hint and can be empty when the
        // compositor itself entered fullscreen. Clear the marker on every output
        // that still points at this window.
        //
        // `fullscreen_output` to tylko wskazówka i może być puste, gdy w pełny
        // ekran wchodził sam kompozytor. Czyścimy znacznik na każdym wyjściu,
        // które nadal wskazuje na to okno.
        let wl_surface = surface.wl_surface().clone();
        clear_fullscreen_marker(self, &wl_surface);

        // The window is still parked at the output origin, i.e. under the top
        // panel. Nudge it back into the work area.
        //
        // Okno wciąż stoi w rogu wyjścia, czyli pod górnym panelem. Wsuwamy je
        // z powrotem do strefy roboczej.
        if let Some(window) = self.window_for_surface(&wl_surface) {
            clamp_window_to_work_area(self, &window);
        }

        surface.send_pending_configure();
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        // Client-side decorations (e.g. Luna Settings' "—" button) ask the
        // compositor to minimize. xdg-shell has no state for this, so we hide the
        // window ourselves; without this handler the request was silently ignored.
        //
        // Dekoracje po stronie klienta (np. przycisk „—” w Ustawieniach Luny) proszą
        // kompozytor o minimalizację. xdg-shell nie ma na to stanu, więc sami
        // ukrywamy okno; bez tego handlera żądanie było po cichu ignorowane.
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            crate::handlers::foreign_toplevel::minimize_window(self, &window);
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        // The client asks for maximize, typically from a CSD double-click. Use the
        // same work area as the WM so the top panel is not covered.
        //
        // Klient prosi o maksymalizację (np. dwuklik w CSD). Korzystamy z tej
        // samej strefy roboczej co WM, żeby nie zasłonić górnego panelu.
        if surface
            .current_state()
            .capabilities
            .contains(xdg_toplevel::WmCapabilities::Maximize)
        {
            let window = self.window_for_surface(surface.wl_surface()).unwrap();
            let output = self
                .space
                .outputs_for_element(&window)
                .first()
                // The window hasn't been mapped yet, use the primary output instead
                // Okno nie było jeszcze zmapowane — bierzemy pierwsze wyjście.
                .or_else(|| self.space.outputs().next())
                .cloned()
                // Assumes that at least one output exists
                // Zakładamy, że istnieje co najmniej jedno wyjście.
                .expect("No outputs found");

            let area = output_work_area(self, &output)
                .or_else(|| self.space.output_geometry(&output))
                .expect("No output geometry");

            surface.with_pending_state(|state| {
                state.states.set(xdg_toplevel::State::Maximized);
                state.size = Some(area.size);
            });
            // Remember the floating size only on the first maximize. A second
            // `set_maximized` must not overwrite it with the maximized geometry.
            //
            // Zapamiętujemy rozmiar pływający tylko przy pierwszej maksymalizacji.
            // Kolejne `set_maximized` nie może nadpisać go geometrią maksymalną.
            let already_maximized = window.is_maximized()
                || surface
                    .current_state()
                    .states
                    .contains(xdg_toplevel::State::Maximized);
            if !already_maximized {
                remember_floating_geometry(self, &window);
            }
            window.set_maximized(true);
            self.space.map_element(window, area.loc, true);
        }

        // The protocol demands us to always reply with a configure,
        // regardless of we fulfilled the request or not
        // Protokół wymaga odpowiedzi konfiguracją, także gdy nie spełnimy prośby.
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        } else {
            // Will be sent during initial configure
            // Zostanie wysłana przy pierwszej konfiguracji.
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        // Restore the floating geometry saved before maximizing. Sending
        // `size = None` left most Luna clients at their maximized size, so the
        // window never appeared to shrink.
        //
        // Przywracamy geometrię pływającą zapamiętaną przed maksymalizacją.
        // Wysyłanie `size = None` zostawiało klientów Luny w rozmiarze
        // zmaksymalizowanym, więc okno wizualnie się nie zmniejszało.
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            if restore_floating(self, &window) {
                return;
            }
        }

        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Maximized);
            state.size = None;
        });
        surface.send_pending_configure();
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let seat: Seat<SeleneState<BackendData>> = Seat::from_resource(&seat).unwrap();
        let kind = PopupKind::Xdg(surface);
        if let Some(root) = find_popup_root_surface(&kind).ok().and_then(|root| {
            self.space
                .elements()
                .find(|w| w.wl_surface().map(|s| *s == root).unwrap_or(false))
                .cloned()
                .map(KeyboardFocusTarget::from)
                .or_else(|| {
                    self.space
                        .outputs()
                        .find_map(|o| {
                            let map = layer_map_for_output(o);
                            map.layer_for_surface(&root, WindowSurfaceType::TOPLEVEL)
                                .cloned()
                        })
                        .map(KeyboardFocusTarget::LayerSurface)
                })
        }) {
            let ret = self.popups.grab_popup(root, kind, &seat, serial);

            if let Ok(mut grab) = ret {
                if let Some(keyboard) = seat.get_keyboard() {
                    if keyboard.is_grabbed()
                        && !(keyboard.has_grab(serial)
                            || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
                    {
                        grab.ungrab(PopupUngrabStrategy::All);
                        return;
                    }
                    keyboard.set_focus(self, grab.current_grab(), serial);
                    keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
                }
                if let Some(pointer) = seat.get_pointer() {
                    if pointer.is_grabbed()
                        && !(pointer.has_grab(serial)
                            || pointer
                                .has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
                    {
                        grab.ungrab(PopupUngrabStrategy::All);
                        return;
                    }
                    pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
                }
            }
        }
    }
}

impl<BackendData: Backend> SeleneState<BackendData> {
    pub fn move_request_xdg(
        &mut self,
        surface: &ToplevelSurface,
        seat: &Seat<Self>,
        serial: Serial,
    ) {
        if let Some(touch) = seat.get_touch() {
            if touch.has_grab(serial) {
                let start_data = touch.grab_start_data().unwrap();

                // If the client disconnects after requesting a move
                // we can just ignore the request
                let Some(window) = self.window_for_surface(surface.wl_surface()) else {
                    return;
                };

                // If the focus was for a different surface, ignore the request.
                if start_data.focus.is_none()
                    || !start_data
                        .focus
                        .as_ref()
                        .unwrap()
                        .0
                        .same_client_as(&surface.wl_surface().id())
                {
                    return;
                }

                let mut initial_window_location = self.space.element_location(&window).unwrap();

                // Pulling a maximized window off its title bar restores a
                // sensible floating size (like applications launched from Luna).
                //
                // Odrywanie zmaksymalizowanego okna z paska tytułu przywraca
                // rozsądny pływający rozmiar (jak aplikacje uruchamiane z Luny).
                let restored = restore_maximized_for_grab(self, &window, start_data.location);
                if let Some(location) = restored {
                    initial_window_location = location;
                }

                let grab = TouchMoveSurfaceGrab {
                    start_data,
                    window,
                    initial_window_location,
                    snap_zone: None,
                    restore_from_maximized: restored.is_some(),
                };

                touch.set_grab(self, grab, serial);
                return;
            }
        }

        let pointer = seat.get_pointer().unwrap();

        // Check that this surface has a click grab.
        if !pointer.has_grab(serial) {
            return;
        }

        let start_data = pointer.grab_start_data().unwrap();

        // If the client disconnects after requesting a move
        // we can just ignore the request
        let Some(window) = self.window_for_surface(surface.wl_surface()) else {
            return;
        };

        // If the focus was for a different surface, ignore the request.
        if start_data.focus.is_none()
            || !start_data
                .focus
                .as_ref()
                .unwrap()
                .0
                .same_client_as(&surface.wl_surface().id())
        {
            return;
        }

        let mut initial_window_location = self.space.element_location(&window).unwrap();

        // Pulling a maximized window off its title bar restores a sensible
        // floating size (like applications launched from Luna).
        //
        // Odrywanie zmaksymalizowanego okna z paska tytułu przywraca rozsądny
        // pływający rozmiar (jak aplikacje uruchamiane z Luny).
        let restored = restore_maximized_for_grab(self, &window, pointer.current_location());
        if let Some(location) = restored {
            initial_window_location = location;
        }

        let grab = PointerMoveSurfaceGrab {
            start_data,
            window,
            initial_window_location,
            snap_zone: None,
            restore_from_maximized: restored.is_some(),
        };

        pointer.set_grab(self, grab, serial, Focus::Clear);
    }

    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };

        // Okno xdg albo powierzchnia warstwy (panele Luny) mogą być rodzicem menu.
        let (outputs_geo, root_geo) = if let Some(window) = self.window_for_surface(&root) {
            let mut outputs_for_window = self.space.outputs_for_element(&window);
            if outputs_for_window.is_empty() {
                return;
            }
            let mut outputs_geo = self
                .space
                .output_geometry(&outputs_for_window.pop().unwrap())
                .unwrap();
            for output in outputs_for_window {
                outputs_geo = outputs_geo.merge(self.space.output_geometry(&output).unwrap());
            }
            let window_geo = self.space.element_geometry(&window).unwrap();
            (outputs_geo, window_geo.loc)
        } else {
            let Some((output, layer_geo)) = self.space.outputs().find_map(|output| {
                let map = layer_map_for_output(output);
                let layer_geo = map
                    .layer_for_surface(&root, WindowSurfaceType::TOPLEVEL)
                    .and_then(|layer| map.layer_geometry(layer))?;
                Some((output.clone(), layer_geo))
            }) else {
                return;
            };
            let Some(output_geo) = self.space.output_geometry(&output) else {
                return;
            };
            (output_geo, output_geo.loc + layer_geo.loc)
        };

        // Pozycjoner liczy współrzędne względem rodzica, więc przesuwamy cel
        // o pozycję globalną okna/warstwy i pozycję samego popupu.
        let mut target = outputs_geo;
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= root_geo;

        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }
}

/// Should be called on `WlSurface::commit` of xdg toplevel
fn handle_toplevel_commit(space: &mut Space<WindowElement>, surface: &WlSurface) -> Option<()> {
    let window = space
        .elements()
        .find(|w| w.wl_surface().as_deref() == Some(surface))
        .cloned()?;

    let mut window_loc = space.element_location(&window)?;
    let geometry = window.geometry();

    let new_loc: Point<Option<i32>, Logical> =
        with_states(window.wl_surface().as_deref()?, |states| {
            let data = states.data_map.get::<RefCell<SurfaceData>>()?.borrow_mut();

            if let ResizeState::Resizing(resize_data) = data.resize_state {
                let edges = resize_data.edges;
                let loc = resize_data.initial_window_location;
                let size = resize_data.initial_window_size;

                // If the window is being resized by top or left, its location must be adjusted
                // accordingly.
                edges.intersects(ResizeEdge::TOP_LEFT).then(|| {
                    let new_x = edges
                        .intersects(ResizeEdge::LEFT)
                        .then_some(loc.x + (size.w - geometry.size.w));

                    let new_y = edges
                        .intersects(ResizeEdge::TOP)
                        .then_some(loc.y + (size.h - geometry.size.h));

                    (new_x, new_y).into()
                })
            } else {
                None
            }
        })?;

    if let Some(new_x) = new_loc.x {
        window_loc.x = new_x;
    }
    if let Some(new_y) = new_loc.y {
        window_loc.y = new_y;
    }

    if new_loc.x.is_some() || new_loc.y.is_some() {
        // If TOP or LEFT side of the window got resized, we have to move it
        space.map_element(window, window_loc, false);
    }

    Some(())
}
