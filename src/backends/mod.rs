//! Output and input backends.
//!
//! * [`udev`] — DRM/KMS + GBM + EGL + libinput/libseat on a TTY,
//! * [`winit`] — nested window on an existing session.
//!
//! Backendy wyjścia i wejścia — bezpośredni DRM oraz okno winit.

#[allow(dead_code)]
pub mod drm_scanner;
pub mod udev;
pub mod winit;
