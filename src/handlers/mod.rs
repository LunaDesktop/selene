//! Wayland protocol handlers and Smithay delegate macros.
//!
//! Implementacje handlerów protokołów i delegacje Smithaya.

pub mod compositor;
pub mod decoration;
pub mod foreign_toplevel;
pub mod layer_shell;
pub mod protocols;
pub mod screencopy;
pub mod seat;
pub mod workspace;
pub mod xdg_shell;
#[cfg(feature = "xwayland")]
pub mod xwayland;

use smithay::{
    delegate_commit_timing, delegate_compositor, delegate_data_control, delegate_data_device,
    delegate_fifo, delegate_fractional_scale, delegate_keyboard_shortcuts_inhibit,
    delegate_layer_shell, delegate_output, delegate_pointer_constraints, delegate_presentation,
    delegate_primary_selection, delegate_relative_pointer, delegate_seat, delegate_shm,
    delegate_single_pixel_buffer, delegate_viewporter, delegate_xdg_activation,
    delegate_xdg_decoration, delegate_xdg_shell,
};
#[cfg(feature = "xwayland")]
use smithay::{delegate_xwayland_keyboard_grab, delegate_xwayland_shell};

use crate::state::{Backend, SeleneState};

delegate_compositor!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_data_device!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_primary_selection!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_data_control!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_output!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_shm!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_seat!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_keyboard_shortcuts_inhibit!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_pointer_constraints!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_relative_pointer!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_xdg_activation!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_xdg_decoration!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_xdg_shell!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_layer_shell!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_presentation!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_fractional_scale!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_viewporter!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_single_pixel_buffer!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_fifo!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
delegate_commit_timing!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
#[cfg(feature = "xwayland")]
delegate_xwayland_keyboard_grab!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
#[cfg(feature = "xwayland")]
delegate_xwayland_shell!(@<BackendData: Backend + 'static> SeleneState<BackendData>);
