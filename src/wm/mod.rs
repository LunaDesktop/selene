//! Window-management layer: floating policy, focus, grabs and keybindings.
//!
//! Polityka pływająca, focus, graby i skróty.

pub mod focus;
pub mod grabs;
pub mod input;
pub mod keybinds;
pub mod overview;
pub mod recording;
pub mod rounded;
pub mod shortcuts;
pub mod ssd;
pub mod switcher;
pub mod unresponsive;
pub mod window;
pub mod window_manager;
pub mod workspace;

pub use grabs::ResizeState;
pub use overview::OverviewState;
pub use window::{WindowElement, WindowId, WindowRenderElement, SSD};
pub use window_manager::{compact_outputs, fixup_positions, FullscreenSurface, SurfaceData};
