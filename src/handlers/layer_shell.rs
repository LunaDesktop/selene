//! `zwlr_layer_shell_v1`: panels, docks, wallpapers and OSD surfaces.
//!
//! Panele, doki, tła i powiadomienia na warstwach background,
//! bottom, top i overlay.

use smithay::{
    desktop::{layer_map_for_output, LayerSurface},
    output::Output,
    reexports::wayland_server::protocol::wl_output,
    wayland::shell::wlr_layer::{
        Layer, LayerSurface as WlrLayerSurface, WlrLayerShellHandler, WlrLayerShellState,
    },
};

use crate::{
    state::{Backend, SeleneState},
    wm::window_manager::refit_output,
};

impl<BackendData: Backend> WlrLayerShellHandler for SeleneState<BackendData> {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<wl_output::WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let Some(output) = wl_output
            .as_ref()
            .and_then(Output::from_resource)
            .or_else(|| self.space.outputs().next().cloned())
        else {
            tracing::warn!(namespace, "powierzchnia warstwy bez wyjścia — ignoruję");
            return;
        };
        let mut map = layer_map_for_output(&output);
        if let Err(err) = map.map_layer(&LayerSurface::new(surface, namespace)) {
            tracing::warn!(?err, "nie można zmapować powierzchni warstwy");
        }
        drop(map);

        // A panel may have reserved space just now; maximized windows must move.
        //
        // Panel mógł właśnie zarezerwować miejsce — maksymalizowane okna muszą się przesunąć.
        refit_output(self, &output);
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let Some((output, layer)) = self.space.outputs().find_map(|output| {
            let map = layer_map_for_output(output);
            let layer = map
                .layers()
                .find(|layer| layer.layer_surface() == &surface)
                .cloned();
            layer.map(|layer| (output.clone(), layer))
        }) else {
            return;
        };

        let mut map = layer_map_for_output(&output);
        map.unmap_layer(&layer);
        drop(map);

        // The reserved space may have shrunk; maximized windows grow back.
        //
        // Zarezerwowane miejsce mogło się zmniejszyć — maksymalizowane okna rosną.
        refit_output(self, &output);
    }
}
