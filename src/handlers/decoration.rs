//! `zxdg_decoration_manager_v1` negotiation.
//!
//! Selene asks for server-side decorations (SSD) by default, so LunaDesktop
//! controls the title bar and the window frame. A client that really wants CSD
//! can still ask for it and we'll honour that.
//!
//! Domyślnie SSD, żeby wygląd okien był po naszej stronie. Klient,
//! który wymusza CSD, dostaje CSD.

use smithay::{
    reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
    wayland::shell::xdg::{decoration::XdgDecorationHandler, ToplevelSurface},
};

use crate::state::{Backend, SeleneState};

impl<BackendData: Backend> XdgDecorationHandler for SeleneState<BackendData> {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ServerSide);
        });
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: Mode) {
        let mode = match mode {
            Mode::ServerSide => Mode::ServerSide,
            _ => Mode::ClientSide,
        };
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }
}
