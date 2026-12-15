//! Small protocol handlers that don't need their own file.
//!
//! Drobne protokoły — fractional-scale.

use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    wayland::{
        compositor::with_states,
        fractional_scale::{with_fractional_scale, FractionalScaleHandler},
    },
};

use crate::state::{Backend, SeleneState};

impl<BackendData: Backend> FractionalScaleHandler for SeleneState<BackendData> {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let output = self.space.outputs().next().cloned();
        let Some(output) = output else {
            return;
        };
        with_states(&surface, |states| {
            with_fractional_scale(states, |fractional_scale| {
                fractional_scale.set_preferred_scale(output.current_scale().fractional_scale());
            });
        });
    }
}
