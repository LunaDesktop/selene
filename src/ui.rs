//! LunaDesktop UI hook inside the render pass.
//!
//! Draws the snap preview for a window dragged to an edge or corner. Inactive
//! windows are dimmed by the window renderer itself, so they keep their z-order.
//! Both backends already call [`ui_elements`].
//!
//! Rysujemy podgląd przyciągania okna przeciąganego do krawędzi lub rogu.
//! Nieaktywne okna przyciemnia sam renderer okien, więc zachowują kolejność
//! warstw. Oba backendy wołają [`ui_elements`].

use smithay::{
    backend::renderer::{
        element::{
            solid::{SolidColorBuffer, SolidColorRenderElement},
            Kind,
        },
        Color32F, ImportAll, ImportMem, Renderer,
    },
    desktop::Space,
    output::Output,
    utils::{Logical, Rectangle, Size},
};

use crate::{
    render::CustomRenderElements,
    wm::{WindowElement, WindowId},
};

/// Border of the snap target.
///
/// Obramowanie celu przyciągania.
const SNAP_BORDER: Color32F = Color32F::new(0.55, 0.78, 1.0, 1.0);

/// Logical overlap test between two global rectangles.
///
/// Test przecięcia dwóch prostokątów w globalnych pikselach logicznych.
fn intersects(a: Rectangle<i32, Logical>, b: Rectangle<i32, Logical>) -> bool {
    a.loc.x < b.loc.x + b.size.w
        && a.loc.x + a.size.w > b.loc.x
        && a.loc.y < b.loc.y + b.size.h
        && a.loc.y + a.size.h > b.loc.y
}

/// Output-local physical position for a global logical point.
///
/// Pozycja fizyczna w układzie wyjścia dla globalnego punktu logicznego.
fn to_output_physical(
    loc: smithay::utils::Point<i32, Logical>,
    area: Rectangle<i32, Logical>,
    scale: f64,
) -> (i32, i32) {
    (
        (((loc.x - area.loc.x) as f64) * scale).round() as i32,
        (((loc.y - area.loc.y) as f64) * scale).round() as i32,
    )
}

/// Pushes a solid rectangle given in global logical coordinates.
///
/// Dodaje pełny prostokąt podany we globalnych pikselach logicznych.
fn push_rect<R>(
    out: &mut Vec<CustomRenderElements<R>>,
    rect: Rectangle<i32, Logical>,
    area: Rectangle<i32, Logical>,
    scale: f64,
    color: Color32F,
) where
    R: Renderer + ImportAll + ImportMem,
{
    if rect.size.w <= 0 || rect.size.h <= 0 {
        return;
    }
    let loc = to_output_physical(rect.loc, area, scale);
    let buffer = SolidColorBuffer::new(
        Size::<i32, Logical>::from((rect.size.w, rect.size.h)),
        color,
    );
    out.push(CustomRenderElements::Ui(
        SolidColorRenderElement::from_buffer(&buffer, loc, scale, 1.0, Kind::Unspecified),
    ));
}

/// Draws a `thickness`-logical-pixel ring just inside `rect` (global logical).
///
/// Rysuje obwódkę o grubości `thickness` pikseli logicznych tuż wewnątrz `rect`.
fn push_ring<R>(
    out: &mut Vec<CustomRenderElements<R>>,
    rect: Rectangle<i32, Logical>,
    area: Rectangle<i32, Logical>,
    scale: f64,
    color: Color32F,
    thickness: i32,
) where
    R: Renderer + ImportAll + ImportMem,
{
    let (w, h) = (rect.size.w, rect.size.h);
    if w <= 0 || h <= 0 {
        return;
    }
    let t = thickness.max(1).min(w.max(1)).min(h.max(1));
    let inner_h = (h - 2 * t).max(0);
    push_rect(
        out,
        Rectangle::new(rect.loc, Size::from((w, t))),
        area,
        scale,
        color,
    );
    push_rect(
        out,
        Rectangle::new((rect.loc.x, rect.loc.y + h - t).into(), Size::from((w, t))),
        area,
        scale,
        color,
    );
    if inner_h > 0 {
        push_rect(
            out,
            Rectangle::new(
                (rect.loc.x, rect.loc.y + t).into(),
                Size::from((t, inner_h)),
            ),
            area,
            scale,
            color,
        );
        push_rect(
            out,
            Rectangle::new(
                (rect.loc.x + w - t, rect.loc.y + t).into(),
                Size::from((t, inner_h)),
            ),
            area,
            scale,
            color,
        );
    }
}

/// Extra Luna UI elements for one output.
///
/// Dodatkowe elementy UI Luny dla wyjścia: obwódka aktywnego okna i podgląd
/// przyciągania (jeśli trwa przeciąganie do krawędzi lub rogu).
pub fn ui_elements<R>(
    space: &Space<WindowElement>,
    _focused: Option<WindowId>,
    output: &Output,
    snap_preview: Option<Rectangle<i32, Logical>>,
    _renderer: &mut R,
) -> Vec<CustomRenderElements<R>>
where
    R: Renderer + ImportAll + ImportMem,
{
    let Some(area) = space.output_geometry(output) else {
        return Vec::new();
    };
    let scale = output.current_scale().fractional_scale();
    let mut out = Vec::new();

    // Snap preview: a bright outline where the window will land. It is drawn
    // over the dragged window, so a fill would tint its content.
    //
    // Podgląd przyciągania: jasna obwódka w miejscu, gdzie trafi okno. Jest
    // rysowana nad przeciąganym oknem, więc wypełnienie zabarwiłoby jego treść.
    if let Some(preview) = snap_preview {
        if intersects(preview, area) {
            push_ring(&mut out, preview, area, scale, SNAP_BORDER, 2);
        }
    }

    out
}
