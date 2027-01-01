//! Frame assembly and the shared `render_output` entry point.
//!
//! Both backends build their cursor/DnD elements first, then Selene adds its UI
//! elements and the window space. Keeping this in one place makes it obvious
//! where custom LunaDesktop drawing belongs.
//!
//! Składanie klatki i wspólne wejście `render_output`. Kursor i DnD
//! idą z backendu, UI Selene dokłada się tutaj, a na końcu wchodzi przestrzeń
//! okien.

use smithay::{
    backend::renderer::gles::GlesTexture,
    backend::renderer::{
        damage::{Error as OutputDamageTrackerError, OutputDamageTracker, RenderOutputResult},
        element::{
            memory::MemoryRenderBufferRenderElement,
            solid::{SolidColorBuffer, SolidColorRenderElement},
            surface::WaylandSurfaceRenderElement,
            utils::{Relocate, RelocateRenderElement, RescaleRenderElement},
            AsRenderElements, Kind, RenderElement, Wrap,
        },
        Color32F, ExportMem, ImportAll, ImportMem, Offscreen, Renderer,
    },
    desktop::space::{Space, SpaceElement, SpaceRenderElements},
    output::Output,
    utils::{Logical, Physical, Rectangle, Size},
};

use crate::{
    drawing::{PointerRenderElement, CLEAR_COLOR, CLEAR_COLOR_FULLSCREEN},
    wm::{
        overview,
        rounded::{physical_radius, rounded_shaders, AsGlesRenderer, RoundedSolidElement},
        switcher, workspace::ClosingWindow, FullscreenSurface, OverviewState, WindowElement,
        WindowRenderElement,
    },
};

/// Backdrop behind the window overview.
///
/// Tło pod podglądem okien.
const OVERVIEW_CLEAR: Color32F = Color32F::new(0.047, 0.055, 0.075, 1.0);

/// Translucent dim laid over the wallpaper while the switcher is open.
///
/// Półprzezroczyste przygaszenie tapety na czas otwartego przełącznika.
const OVERVIEW_DIM: Color32F = Color32F::new(0.02, 0.025, 0.04, 0.50);

/// Dim around an interactive screenshot region (the selection stays clear).
///
/// Przygaszenie wokół zaznaczanego wycinka (zaznaczenie pozostaje czyste).
const REGION_DIM: Color32F = Color32F::new(0.02, 0.025, 0.04, 0.50);

/// Border drawn around the screenshot selection.
///
/// Obramowanie zaznaczonego wycinka.
const REGION_BORDER: Color32F = Color32F::new(0.40, 0.68, 1.0, 1.0);

smithay::backend::renderer::element::render_elements! {
    /// Extra frame elements: cursor, DnD, Luna UI and the wallpaper.
    ///
    /// Dodatkowe elementy klatki: kursor, DnD, UI Luny i tapeta.
    pub CustomRenderElements<R> where R: ImportAll + ImportMem + AsGlesRenderer;
    Pointer=PointerRenderElement<R>,
    Surface=WaylandSurfaceRenderElement<R>,
    Wallpaper=MemoryRenderBufferRenderElement<R>,
    Ui=SolidColorRenderElement,
    /// A live window thumbnail scaled down into the switcher's preview well.
    ///
    /// Miniatura żywego okna zmniejszona do wnęki podglądu przełącznika.
    ScaledWindow=RescaleRenderElement<WindowRenderElement<R>>,
    /// Soft rounded fade-out ghost left behind when a window closes or minimizes.
    ClosingGhost=RoundedSolidElement,
}

impl<R: Renderer> std::fmt::Debug for CustomRenderElements<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pointer(element) => f.debug_tuple("Pointer").field(element).finish(),
            Self::Surface(element) => f.debug_tuple("Surface").field(element).finish(),
            Self::Wallpaper(element) => f.debug_tuple("Wallpaper").field(element).finish(),
            Self::Ui(element) => f.debug_tuple("Ui").field(element).finish(),
            Self::ScaledWindow(element) => f.debug_tuple("ScaledWindow").field(element).finish(),
            Self::ClosingGhost(element) => f.debug_tuple("ClosingGhost").field(element).finish(),
            Self::_GenericCatcher(element) => {
                f.debug_tuple("_GenericCatcher").field(element).finish()
            }
        }
    }
}

smithay::backend::renderer::element::render_elements! {
    /// Everything that goes into a single output frame.
    ///
    /// Wszystko, co trafia do jednej klatki wyjścia.
    pub OutputRenderElements<R, E> where R: ImportAll + ImportMem + AsGlesRenderer;
    Space=SpaceRenderElements<R, E>,
    ShiftedSpace=RelocateRenderElement<SpaceRenderElements<R, E>>,
    Window=Wrap<E>,
    Custom=CustomRenderElements<R>,
}

impl<
        R: Renderer + ImportAll + ImportMem + AsGlesRenderer,
        E: RenderElement<R> + std::fmt::Debug,
    > std::fmt::Debug for OutputRenderElements<R, E>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Space(element) => f.debug_tuple("Space").field(element).finish(),
            Self::ShiftedSpace(element) => f.debug_tuple("ShiftedSpace").field(element).finish(),
            Self::Window(element) => f.debug_tuple("Window").field(element).finish(),
            Self::Custom(element) => f.debug_tuple("Custom").field(element).finish(),
            Self::_GenericCatcher(element) => {
                f.debug_tuple("_GenericCatcher").field(element).finish()
            }
        }
    }
}

/// Zwraca okno zajmujące cały ekran wyjścia: jawny `FullscreenSurface` albo
/// aktywne okno „borderless fullscreen” (bez paska SSD, dokładnie na wymiar
/// wyjścia – częste w grach DX12/Proton/Steam). Dzięki temu zarówno prawdziwy
/// fullscreen, jak i borderless korzystają z Direct Scanout i VRR.
pub fn active_fullscreen_window(
    output: &Output,
    space: &Space<WindowElement>,
) -> Option<WindowElement> {
    if let Some(window) = output
        .user_data()
        .get::<FullscreenSurface>()
        .and_then(FullscreenSurface::get)
    {
        return Some(window);
    }

    let output_geo = space.output_geometry(output)?;
    // Nie zasłaniaj warstw nakładkowych (np. ekran blokady, launcher na Overlay).
    if smithay::desktop::layer_map_for_output(output)
        .layers_on(smithay::wayland::shell::wlr_layer::Layer::Overlay)
        .next()
        .is_some()
    {
        return None;
    }
    let now = std::time::Instant::now();
    // Najwyższe (ostatnie w `space.elements()`) okno przypięte do tego wyjścia.
    let top = space
        .elements()
        .rev()
        .find(|w| space.outputs_for_element(w).contains(output))?;
    if !top.is_active() || top.decoration_state().is_ssd || top.is_open_animating(now) {
        return None;
    }
    let bbox = space.element_bbox(top)?;
    if bbox == output_geo {
        Some(top.clone())
    } else {
        None
    }
}

/// Builds the element list for one output.
///
/// `custom_elements` are cursor/DnD (topmost), `ui_elements` are Luna UI drawn
/// over the windows, then the window space, and finally the wallpaper. This is
/// the one place to add custom UI elements.
///
/// Buduje listę elementów dla wyjścia. Kursor i DnD są najwyżej, potem UI Luny,
/// przestrzeń okien, a na samym końcu tapeta. Tutaj dopinamy własne elementy.
#[allow(clippy::too_many_arguments)]
pub fn output_elements<R>(
    output: &Output,
    space: &Space<WindowElement>,
    custom_elements: impl IntoIterator<Item = CustomRenderElements<R>>,
    ui_elements: impl IntoIterator<Item = CustomRenderElements<R>>,
    overview: Option<&OverviewState>,
    region: Option<&crate::state::RegionSelect>,
    workspace_slide_px: i32,
    closing_windows: &[ClosingWindow],
    renderer: &mut R,
) -> (
    Vec<OutputRenderElements<R, WindowRenderElement<R>>>,
    Color32F,
)
where
    R: Renderer + ImportAll + ImportMem + AsGlesRenderer,
    R::TextureId: Clone + Send + 'static,
{
    // Overview wins over fullscreen: Super+Tab must always show the grid.
    //
    // Podgląd wygrywa z pełnym ekranem: Super+Tab zawsze pokazuje siatkę.
    if let Some(overview) = overview {
        return (
            overview_elements(output, space, overview, custom_elements, renderer),
            OVERVIEW_CLEAR,
        );
    }

    // Interactive screenshot selection is drawn over the normal desktop.
    //
    // Interaktywne zaznaczanie wycinka rysujemy nad zwykłym pulpitem.
    let region_layers = region
        .filter(|region| region.output == *output)
        .map(|region| region_overlay(output, space, region))
        .unwrap_or_default();

    if let Some(window) = active_fullscreen_window(output, space) {
        let scale = output.current_scale().fractional_scale();
        // Dla okna borderless fullscreen upewnij się, że nie dostanie zaokrąglonych
        // rogów ani cienia shaderem, aby Direct Scanout mógł zadziałać.
        let was_maximized = window.is_maximized();
        if !window.is_maximized_or_fullscreen() {
            window.set_maximized(true);
        }
        let window_elements: Vec<WindowRenderElement<R>> = AsRenderElements::<R>::render_elements(
            &window,
            renderer,
            (0, 0).into(),
            scale.into(),
            1.0,
        );
        if !was_maximized && !window.is_fullscreen_surface() {
            window.set_maximized(false);
        }

        let mut elements = custom_elements
            .into_iter()
            .map(OutputRenderElements::from)
            .chain(
                window_elements
                    .into_iter()
                    .map(|element| OutputRenderElements::Window(Wrap::from(element))),
            )
            .collect::<Vec<_>>();
        elements.splice(0..0, region_layers);
        return (elements, CLEAR_COLOR_FULLSCREEN);
    }

    let mut elements = custom_elements
        .into_iter()
        .map(OutputRenderElements::from)
        .collect::<Vec<_>>();
    elements.extend(ui_elements.into_iter().map(OutputRenderElements::from));

    let space_elements = smithay::desktop::space::space_render_elements::<_, WindowElement, _>(
        renderer,
        [space],
        output,
        1.0,
    )
    .expect("wyjście bez trybu?");
    if workspace_slide_px != 0 {
        for elem in space_elements {
            match elem {
                SpaceRenderElements::Element(_) => {
                    elements.push(OutputRenderElements::ShiftedSpace(
                        RelocateRenderElement::from_element(
                            elem,
                            (workspace_slide_px, 0),
                            Relocate::Relative,
                        ),
                    ));
                }
                other => elements.push(OutputRenderElements::Space(other)),
            }
        }
    } else {
        elements.extend(space_elements.into_iter().map(OutputRenderElements::Space));
    }

    if !closing_windows.is_empty() {
        let now = std::time::Instant::now();
        let output_name = output.name();
        if let Some(output_geo) = space.output_geometry(output) {
            let scale = smithay::utils::Scale::from(output.current_scale().fractional_scale());
            let shaders = rounded_shaders(renderer);
            for ghost in closing_windows {
                if ghost.output_name != output_name || ghost.is_finished(now) {
                    continue;
                }
                let (win_scale, alpha) = ghost.scale_and_alpha(now);
                if alpha <= 0.01 {
                    continue;
                }
                let rel_loc = ghost.rect.loc - output_geo.loc;
                let base_phys: Rectangle<i32, Physical> = Rectangle::new(
                    rel_loc.to_physical_precise_round(scale),
                    ghost.rect.size.to_physical_precise_round(scale),
                );
                let new_w = ((base_phys.size.w as f64) * win_scale).round().max(1.0) as i32;
                let new_h = ((base_phys.size.h as f64) * win_scale).round().max(1.0) as i32;
                let scaled_rect = Rectangle::new(
                    smithay::utils::Point::from((
                        base_phys.loc.x + (base_phys.size.w - new_w) / 2,
                        base_phys.loc.y + (base_phys.size.h - new_h) / 2,
                    )),
                    Size::from((new_w, new_h)),
                );
                let radius = if ghost.maximized {
                    0
                } else {
                    physical_radius(scale)
                };
                let color = Color32F::new(0.16, 0.19, 0.25, 0.28 * alpha);
                if radius > 0 {
                    if let Some(ref shaders) = shaders {
                        elements.push(OutputRenderElements::from(
                            CustomRenderElements::ClosingGhost(RoundedSolidElement::new(
                                ghost.id.clone(),
                                ghost.commit,
                                scaled_rect,
                                color,
                                radius,
                                shaders.solid.clone(),
                            )),
                        ));
                        continue;
                    }
                }
                elements.push(OutputRenderElements::from(CustomRenderElements::Ui(
                    SolidColorRenderElement::new(
                        ghost.id.clone(),
                        scaled_rect,
                        ghost.commit,
                        color,
                        Kind::Unspecified,
                    ),
                )));
            }
        }
    }

    // The wallpaper goes last, i.e. at the very bottom of the frame.
    //
    // Tapeta ląduje na końcu listy, czyli najniżej w klatce.
    elements.extend(
        crate::wallpaper::render_elements(output, renderer)
            .into_iter()
            .map(OutputRenderElements::from),
    );

    // The screenshot selection sits on top of everything.
    //
    // Zaznaczanie wycinka leży nad wszystkim.
    elements.splice(0..0, region_layers);

    (elements, CLEAR_COLOR)
}

/// Builds the switcher frame: cursor, the LibLuna list card and the live
/// preview of the selected window.
///
/// Buduje klatkę przełącznika: kursor, kartę z listą w stylu libLuny oraz żywy
/// podgląd wybranego okna.
fn overview_elements<R>(
    output: &Output,
    space: &Space<WindowElement>,
    overview: &OverviewState,
    custom_elements: impl IntoIterator<Item = CustomRenderElements<R>>,
    renderer: &mut R,
) -> Vec<OutputRenderElements<R, WindowRenderElement<R>>>
where
    R: Renderer + ImportAll + ImportMem + AsGlesRenderer,
    R::TextureId: Clone + Send + 'static,
{
    let mut elements = custom_elements
        .into_iter()
        .map(OutputRenderElements::from)
        .collect::<Vec<_>>();

    let Some(area) = space.output_geometry(output) else {
        return elements;
    };
    let output_scale = output.current_scale().fractional_scale();
    let windows: Vec<WindowElement> = space.elements().cloned().collect();
    let layout = overview::layout(area, &windows, overview.selected, switcher::preview_scale());

    // The card is drawn from plain strings, so titles are resolved here.
    //
    // Karta jest rysowana ze zwykłych napisów, więc tytuły rozwiązujemy tutaj.
    let card_rows: Vec<switcher::CardRow> = layout
        .rows
        .iter()
        .map(|row| switcher::CardRow {
            rect: row.rect,
            title: row
                .window
                .title()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| "Window".to_owned()),
            subtitle: row.window.app_id().unwrap_or_default(),
        })
        .collect();

    let selected_index = overview
        .selected
        .and_then(|id| {
            layout
                .rows
                .iter()
                .position(|row| row.window.id() == Some(id))
        })
        .unwrap_or(0);

    // The live preview goes above the shell so it draws over the preview well.
    //
    // Żywy podgląd jest nad obudową, żeby rysował się na wnęce podglądu.
    if let Some(row) = layout.rows.get(selected_index) {
        let geometry = row.window.geometry();
        let (thumb_rect, thumb_scale) =
            overview::fit_preview(layout.preview, geometry.size, output_scale);
        let physical = (thumb_rect.loc - area.loc).to_physical_precise_round(output_scale);
        // `render_elements` lays the window out at the output scale; the size only
        // reacts to the draw-time scale, not the argument. Wrap every element in a
        // rescale so the *whole* window (toplevel, decorations, popups) is drawn
        // shrunk into the preview instead of overflowing at native size.
        //
        // `render_elements` układa okno w skali wyjścia; rozmiar zależy tylko od
        // skali rysowania, nie od argumentu. Opakowujemy więc każdy element w
        // przeskalowanie, żeby *całe* okno (toplevel, dekoracje, popupy) zostało
        // narysowane pomniejszone we wnęce podglądu, a nie w naturalnym rozmiarze.
        let factor = (thumb_scale / output_scale).clamp(0.0, 1.0);
        let rendered: Vec<WindowRenderElement<R>> = AsRenderElements::<R>::render_elements(
            &row.window,
            renderer,
            physical,
            output_scale.into(),
            1.0,
        );
        elements.extend(rendered.into_iter().map(|element| {
            OutputRenderElements::from(CustomRenderElements::ScaledWindow(
                RescaleRenderElement::from_element(element, physical, factor),
            ))
        }));
    }

    // One rounded shell holds the list card and the preview well.
    //
    // Jedna zaokrąglona obudowa zawiera kartę z listą i wnękę podglądu.
    if let Some((buffer, shell)) = switcher::shell_buffer(
        layout.card,
        layout.preview,
        &card_rows,
        selected_index,
        output_scale,
    ) {
        let physical = (shell.loc - area.loc).to_physical_precise_round(output_scale);
        let src = Rectangle::<f64, Logical>::from_size(
            (
                (shell.size.w as f64 * output_scale).round(),
                (shell.size.h as f64 * output_scale).round(),
            )
                .into(),
        );
        match MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            physical,
            &buffer,
            Some(1.0),
            Some(src),
            Some(shell.size),
            Kind::Unspecified,
        ) {
            Ok(element) => elements.push(OutputRenderElements::from(
                CustomRenderElements::Wallpaper(element),
            )),
            Err(err) => tracing::warn!(?err, "nie można wgrać obudowy przełącznika"),
        }
    }

    // Dim the wallpaper so it stays visible but the switcher reads clearly. The
    // overlay is below the shell and the preview, so those stay bright.
    //
    // Przygaszamy tapetę, żeby była widoczna, ale przełącznik czytał się dobrze.
    // Nakładka jest pod obudową i podglądem, więc one pozostają jasne.
    let dim = SolidColorBuffer::new(area.size, OVERVIEW_DIM);
    elements.push(OutputRenderElements::from(CustomRenderElements::Ui(
        SolidColorRenderElement::from_buffer(&dim, (0, 0), output_scale, 1.0, Kind::Unspecified),
    )));

    // The wallpaper is the bottom layer, so it stays visible behind everything.
    //
    // Tapeta jest najniższą warstwą, więc pozostaje widoczna pod wszystkim.
    elements.extend(
        crate::wallpaper::render_elements(output, renderer)
            .into_iter()
            .map(OutputRenderElements::from),
    );

    elements
}

/// Dim around the region selection (with a clear hole) plus a bright border.
///
/// Przygaszenie wokół zaznaczenia (z dziurą na wybrany obszar) i jasne obramowanie.
fn region_overlay<R>(
    output: &Output,
    space: &Space<WindowElement>,
    region: &crate::state::RegionSelect,
) -> Vec<OutputRenderElements<R, WindowRenderElement<R>>>
where
    R: Renderer + ImportAll + ImportMem + AsGlesRenderer,
    R::TextureId: Clone + Send + 'static,
{
    let Some(area) = space.output_geometry(output) else {
        return Vec::new();
    };
    let scale = output.current_scale().fractional_scale();
    let mut out = Vec::new();
    let mut push_rect = |rect: Rectangle<f64, Logical>| {
        if rect.size.w < 1.0 || rect.size.h < 1.0 {
            return;
        }
        let size = (
            rect.size.w.round().max(1.0) as i32,
            rect.size.h.round().max(1.0) as i32,
        );
        let buffer = SolidColorBuffer::new(Size::<i32, Logical>::from(size), REGION_DIM);
        let loc = (rect.loc - area.loc.to_f64()).to_physical_precise_round(scale);
        out.push(OutputRenderElements::from(CustomRenderElements::Ui(
            SolidColorRenderElement::from_buffer(&buffer, loc, scale, 1.0, Kind::Unspecified),
        )));
    };

    let area_f = Rectangle::new(area.loc.to_f64(), area.size.to_f64());
    let selection = match (region.start, region.current) {
        (Some(start), Some(current)) => {
            let left = start
                .x
                .min(current.x)
                .clamp(area_f.loc.x, area_f.loc.x + area_f.size.w);
            let top = start
                .y
                .min(current.y)
                .clamp(area_f.loc.y, area_f.loc.y + area_f.size.h);
            let right = start
                .x
                .max(current.x)
                .clamp(area_f.loc.x, area_f.loc.x + area_f.size.w);
            let bottom = start
                .y
                .max(current.y)
                .clamp(area_f.loc.y, area_f.loc.y + area_f.size.h);
            Some(Rectangle::new(
                (left, top).into(),
                (right - left, bottom - top).into(),
            ))
        }
        _ => None,
    };

    if let Some(sel) = selection {
        // Dim the four bands around the clear selection.
        push_rect(Rectangle::new(
            area_f.loc,
            (area_f.size.w, sel.loc.y - area_f.loc.y).into(),
        ));
        let sel_bottom = sel.loc.y + sel.size.h;
        push_rect(Rectangle::new(
            (area_f.loc.x, sel_bottom).into(),
            (area_f.size.w, area_f.loc.y + area_f.size.h - sel_bottom).into(),
        ));
        push_rect(Rectangle::new(
            (area_f.loc.x, sel.loc.y).into(),
            (sel.loc.x - area_f.loc.x, sel.size.h).into(),
        ));
        let sel_right = sel.loc.x + sel.size.w;
        push_rect(Rectangle::new(
            (sel_right, sel.loc.y).into(),
            (area_f.loc.x + area_f.size.w - sel_right, sel.size.h).into(),
        ));

        // Bright border (2 px) so the captured area is obvious.
        let b = 2.0;
        for band in [
            Rectangle::new(sel.loc, (sel.size.w, b).into()),
            Rectangle::new((sel.loc.x, sel_bottom - b).into(), (sel.size.w, b).into()),
            Rectangle::new(sel.loc, (b, sel.size.h).into()),
            Rectangle::new((sel_right - b, sel.loc.y).into(), (b, sel.size.h).into()),
        ] {
            let size = (
                band.size.w.round().max(1.0) as i32,
                band.size.h.round().max(1.0) as i32,
            );
            let buffer = SolidColorBuffer::new(Size::<i32, Logical>::from(size), REGION_BORDER);
            let loc = (band.loc - area.loc.to_f64()).to_physical_precise_round(scale);
            out.push(OutputRenderElements::from(CustomRenderElements::Ui(
                SolidColorRenderElement::from_buffer(&buffer, loc, scale, 1.0, Kind::Unspecified),
            )));
        }
    } else {
        // No drag yet: dim the whole output so the mode is obvious.
        push_rect(area_f);
    }

    out
}

#[allow(clippy::too_many_arguments)]
pub fn render_output<'a, 'd, 'p, R>(
    output: &'a Output,
    space: &'a Space<WindowElement>,
    custom_elements: impl IntoIterator<Item = CustomRenderElements<R>>,
    ui_elements: impl IntoIterator<Item = CustomRenderElements<R>>,
    overview: Option<&OverviewState>,
    screenshot: Option<(&std::path::Path, Option<Rectangle<i32, Physical>>)>,
    region: Option<&crate::state::RegionSelect>,
    preview: Option<(u64, &'p std::path::Path, &'p WindowElement)>,
    record: Option<&mut crate::record::Recorder>,
    screencopy: Option<crate::handlers::screencopy::ScreencopyJob>,
    workspace_slide_px: i32,
    closing_windows: &[ClosingWindow],
    renderer: &'a mut R,
    framebuffer: &'a mut R::Framebuffer<'_>,
    damage_tracker: &'d mut OutputDamageTracker,
    age: usize,
) -> Result<RenderOutputResult<'d>, OutputDamageTrackerError<R::Error>>
where
    R: Renderer + ImportAll + ImportMem + ExportMem + Offscreen<GlesTexture> + AsGlesRenderer,
    R::TextureId: Clone + Send + 'static,
{
    let (elements, clear_color) = output_elements(
        output,
        space,
        custom_elements,
        ui_elements,
        overview,
        region,
        workspace_slide_px,
        closing_windows,
        renderer,
    );
    if let Some((path, crop)) = screenshot {
        // winit uses the plain GLES renderer, whose readback is bottom-up.
        //
        // winit używa zwykłego renderera GLES, którego odczyt jest od dołu.
        if let Err(err) =
            crate::screenshot::capture(renderer, output, &elements, clear_color, path, true, crop)
        {
            tracing::warn!(%err, path = %path.display(), "zrzut ekranu nie powiódł się");
        }
    }
    if let Some(recorder) = record {
        // winit's GLES readback is bottom-up; `capture_rgba` flips it for us.
        //
        // Odczyt GLES w winit jest od dołu; `capture_rgba` odwraca go za nas.
        recorder.capture_frame(renderer, output, &elements, clear_color, true);
    }
    if let Some(job) = screencopy {
        // winit's GLES readback is bottom-up; `capture_rgba` flips it for us.
        //
        // Odczyt GLES w winit jest od dołu; `capture_rgba` odwraca go za nas.
        job.render(renderer, output, &elements, clear_color, true);
    }
    if let Some((nonce, path, window)) = preview {
        // winit uses the plain GLES renderer, whose readback is bottom-up.
        //
        // winit używa zwykłego renderera GLES, którego odczyt jest od dołu.
        match crate::screenshot::capture_window(renderer, output, window, path, true) {
            Ok(()) => crate::screenshot::notify_preview(nonce, path),
            Err(err) => tracing::warn!(%err, "podgląd okna nie powiódł się"),
        }
    }
    damage_tracker.render_output(renderer, framebuffer, age, &elements, clear_color)
}
