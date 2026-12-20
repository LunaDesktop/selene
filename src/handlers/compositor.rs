//! `wl_compositor`, `wl_subcompositor`, `wl_shm` and `wl_output`.
//!
//! Compositor/subcompositor, shm i wyjścia. Tutaj też siedzi
//! pierwsza konfiguracja okien, popupów i warstw.

use std::cell::RefCell;

#[cfg(feature = "udev")]
use smithay::wayland::drm_syncobj::DrmSyncobjCachedState;
use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    desktop::{layer_map_for_output, PopupKind, PopupManager, Space, WindowSurfaceType},
    reexports::{
        calloop::Interest,
        wayland_server::{
            protocol::{wl_buffer::WlBuffer, wl_output::WlOutput, wl_surface::WlSurface},
            Client, Resource,
        },
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{
            add_blocker, add_pre_commit_hook, get_parent, is_sync_subsurface, with_states,
            with_surface_tree_upward, BufferAssignment, CompositorClientState, CompositorHandler,
            CompositorState, SurfaceAttributes, TraversalAction,
        },
        dmabuf::get_dmabuf,
        output::OutputHandler,
        shell::{wlr_layer::LayerSurfaceData, xdg::XdgToplevelSurfaceData},
        shm::{ShmHandler, ShmState},
    },
};

use crate::{
    state::{Backend, ClientState, SeleneState},
    wm::{SurfaceData, WindowElement},
};

/// Zwraca stan kompozycji przypisany do klienta Waylanda.
///
/// Xwayland jest klientem wstawionym przez Smithaya z własnym `ClientData`
/// (`XWaylandClientData`), więc nie ma naszego `ClientState`. Jego stan
/// kompozycji jest przechowywany w `XWaylandClientData::compositor_state`.
pub fn client_compositor_state_for(client: &Client) -> &CompositorClientState {
    if let Some(state) = client.get_data::<ClientState>() {
        return &state.compositor_state;
    }
    #[cfg(feature = "xwayland")]
    if let Some(state) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
        return &state.compositor_state;
    }
    panic!("klient Waylanda bez ClientState")
}

impl<BackendData: Backend> BufferHandler for SeleneState<BackendData> {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl<BackendData: Backend> CompositorHandler for SeleneState<BackendData> {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        client_compositor_state_for(client)
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            #[cfg(feature = "udev")]
            let mut acquire_point = None;
            let maybe_dmabuf = with_states(surface, |surface_data| {
                #[cfg(feature = "udev")]
                acquire_point.clone_from(
                    &surface_data
                        .cached_state
                        .get::<DrmSyncobjCachedState>()
                        .pending()
                        .acquire_point,
                );
                surface_data
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .pending()
                    .buffer
                    .as_ref()
                    .and_then(|assignment| match assignment {
                        BufferAssignment::NewBuffer(buffer) => get_dmabuf(buffer).cloned().ok(),
                        _ => None,
                    })
            });

            if let Some(dmabuf) = maybe_dmabuf {
                #[cfg(feature = "udev")]
                if let Some(acquire_point) = acquire_point {
                    if let Ok((blocker, source)) = acquire_point.generate_blocker() {
                        let client = surface.client().unwrap();
                        let res = state.handle.insert_source(source, move |_, _, data| {
                            let dh = data.display_handle.clone();
                            client_compositor_state_for(&client).blocker_cleared(data, &dh);
                            Ok(())
                        });
                        if res.is_ok() {
                            add_blocker(surface, blocker);
                            return;
                        }
                    }
                }
                if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
                    if let Some(client) = surface.client() {
                        let res = state.handle.insert_source(source, move |_, _, data| {
                            let dh = data.display_handle.clone();
                            client_compositor_state_for(&client).blocker_cleared(data, &dh);
                            Ok(())
                        });
                        if res.is_ok() {
                            add_blocker(surface, blocker);
                        }
                    }
                }
            }
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.backend_data.early_import(surface);

        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(window) = self.window_for_surface(&root) {
                window.0.on_commit();
                self.foreign_toplevel
                    .sync_window(&window, self.focused_window);

                if &root == surface {
                    let buffer_offset = with_states(surface, |states| {
                        states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .buffer_delta
                            .take()
                    });

                    if let Some(buffer_offset) = buffer_offset {
                        if let Some(current_loc) = self.space.element_location(&window) {
                            self.space
                                .map_element(window, current_loc + buffer_offset, false);
                        }
                    }
                }
            }
        }
        self.popups.commit(surface);

        if matches!(&self.cursor_status, smithay::input::pointer::CursorImageStatus::Surface(cursor_surface) if cursor_surface == surface)
        {
            with_states(surface, |states| {
                let cursor_image_attributes = states
                    .data_map
                    .get::<smithay::input::pointer::CursorImageSurfaceData>(
                );
                if let Some(mut attributes) =
                    cursor_image_attributes.map(|attrs| attrs.lock().unwrap())
                {
                    let buffer_delta = states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_delta
                        .take();
                    if let Some(buffer_delta) = buffer_delta {
                        attributes.hotspot -= buffer_delta;
                    }
                }
            });
        }

        if matches!(&self.dnd_icon, Some(icon) if &icon.surface == surface) {
            let dnd_icon = self.dnd_icon.as_mut().unwrap();
            with_states(&dnd_icon.surface, |states| {
                let buffer_delta = states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .buffer_delta
                    .take()
                    .unwrap_or_default();
                dnd_icon.offset += buffer_delta;
            });
        }

        ensure_initial_configure(surface, &self.space, &mut self.popups);

        // Layer commits can change explicit exclusive zones (a panel becomes taller,
        // a dock disappears). Re-fit maximized windows only when the work area moved.
        //
        // Commit warstwy może zmienić strefę wyłączności (panel rośnie, dok znika).
        // Dopasowujemy zmaksymalizowane okna tylko przy realnej zmianie strefy.
        let layer_output = self
            .space
            .outputs()
            .find(|output| {
                layer_map_for_output(output)
                    .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                    .is_some()
            })
            .cloned();
        if let Some(output) = layer_output {
            crate::wm::window_manager::refit_output(self, &output);
        }

        // A commit changes what is visible. The DRM backend no longer polls an
        // idle output, so explicitly request a frame for every output showing
        // this surface (including subsurfaces and popups via the root surface).
        //
        // Commit zmienia zawartość widoczną na ekranie. Backend DRM nie odpytuje
        // bezczynnego wyjścia, więc jawnie zamawiamy klatkę na wyjściach,
        // na których ta powierzchnia jest pokazywana.
        let root = {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            root
        };
        let mut outputs = if let Some(window) = self.window_for_surface(&root) {
            self.space.outputs_for_element(&window)
        } else {
            self.space
                .outputs()
                .filter(|output| {
                    layer_map_for_output(output)
                        .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                        .is_some()
                })
                .cloned()
                .collect()
        };
        if outputs.is_empty() {
            outputs = self.space.outputs().cloned().collect();
        }
        for output in outputs {
            self.backend_data.request_repaint(&output);
        }
    }
}

impl<BackendData: Backend> ShmHandler for SeleneState<BackendData> {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl<BackendData: Backend> OutputHandler for SeleneState<BackendData> {
    fn output_bound(&mut self, output: smithay::output::Output, wl_output: WlOutput) {
        // `zwlr_screencopy_v1` receives a client's `wl_output`; remember which
        // Selene output it points at so copy requests can find it.
        //
        // `zwlr_screencopy_v1` dostaje `wl_output` klienta; zapamiętujemy, na
        // które wyjście Selene wskazuje, żeby żądania kopiowania je znalazły.
        self.screencopy.track(output, &wl_output);
    }
}

/// Sends the first configure to a window, popup or layer after its first commit.
///
/// Wysyła pierwszą konfigurację oknu/popupowi/warstwie po commicie.
pub(crate) fn ensure_initial_configure(
    surface: &WlSurface,
    space: &Space<WindowElement>,
    popups: &mut PopupManager,
) {
    with_surface_tree_upward(
        surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_, states, _| {
            states
                .data_map
                .insert_if_missing(|| RefCell::new(SurfaceData::default()));
        },
        |_, _, _| true,
    );

    if let Some(window) = space
        .elements()
        .find(|window| window.wl_surface().map(|s| &*s == surface).unwrap_or(false))
        .cloned()
    {
        if let Some(toplevel) = window.0.toplevel() {
            let initial_configure_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .initial_configure_sent
            });
            if !initial_configure_sent {
                toplevel.send_configure();
            }
        }

        with_states(surface, |states| {
            let mut data = states
                .data_map
                .get::<RefCell<SurfaceData>>()
                .unwrap()
                .borrow_mut();
            if let crate::wm::ResizeState::WaitingForCommit(_) = data.resize_state {
                data.resize_state = crate::wm::ResizeState::NotResizing;
            }
        });

        return;
    }

    if let Some(popup) = popups.find_popup(surface) {
        let popup = match popup {
            PopupKind::Xdg(ref popup) => popup,
            PopupKind::InputMethod(ref _input_popup) => return,
        };
        if !popup.is_initial_configure_sent() {
            popup
                .send_configure()
                .expect("pierwsza konfiguracja popupu nie powiodła się");
        }
        return;
    }

    if let Some(output) = space.outputs().find(|output| {
        let map = layer_map_for_output(output);
        map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
            .is_some()
    }) {
        let initial_configure_sent = with_states(surface, |states| {
            states
                .data_map
                .get::<LayerSurfaceData>()
                .unwrap()
                .lock()
                .unwrap()
                .initial_configure_sent
        });

        let mut map = layer_map_for_output(output);
        map.arrange();
        if !initial_configure_sent {
            let layer = map
                .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                .unwrap();
            layer.layer_surface().send_configure();
        }
    }
}
