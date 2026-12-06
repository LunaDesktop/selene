//! LunaDesktop UI hook inside the render pass.
//!
//! Currently empty: the compositor does not draw any extra chrome around
//! windows. Panels, rounded corners and other Luna elements can go here; both
//! backends already call [`ui_elements`].
//!
//! Tu wpinamy UI Luny. Na razie nic nie rysujemy — żadnej ramki wokół okna.
//! Panele i zaokrąglenia można dodać tutaj, bez ruszania backendów.

use smithay::{
    backend::renderer::{ImportAll, ImportMem, Renderer},
    desktop::Space,
    output::Output,
};

use crate::{
    render::CustomRenderElements,
    wm::{WindowElement, WindowId},
};

/// Extra Luna UI elements for one output.
///
/// dodatkowe elementy UI Luny dla wyjścia. Pusto = brak ramki.
pub fn ui_elements<R>(
    _space: &Space<WindowElement>,
    _focused: Option<WindowId>,
    _output: &Output,
    _renderer: &mut R,
) -> Vec<CustomRenderElements<R>>
where
    R: Renderer + ImportAll + ImportMem,
{
    Vec::new()
}
