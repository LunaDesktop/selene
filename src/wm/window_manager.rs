//! Floating window policy: placement, focus, stacking and window actions.
//!
//! New toplevels are centred in the active output's work area, with a small
//! cascade offset. The work area already excludes exclusive layer-shell zones,
//! so panels don't get covered by fresh windows.
//!
//! Centrowanie nowych okien, focus, z-order i akcje na oknie.
//! Strefa robocza uwzględnia panele z `wlr-layer-shell`.

use std::cell::RefCell;
use std::sync::Mutex;

use smithay::{
    desktop::{layer_map_for_output, space::SpaceElement},
    output::Output,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::{wl_output, wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Point, Rectangle, Serial, Size, SERIAL_COUNTER},
};
use tracing::debug;

use crate::{
    state::{Backend, SeleneState},
    wm::{WindowElement, WindowId},
};

/// Cached usable area of an output, so layer commits don't re-configure windows
/// on every frame.
///
/// Zapamiętana strefa robocza wyjścia — dzięki temu commity warstw nie wysyłają
/// konfiguracji do okien w każdej klatce.
#[derive(Default)]
struct LastWorkArea(Mutex<Option<Rectangle<i32, Logical>>>);

/// Usable area of an output: full geometry minus layer-shell exclusive zones.
///
/// `wlr-layer-shell` panels and docks reserve space with exclusive zones. The
/// work area is where maximized windows and fresh toplevels should land; it keeps
/// them clear of bars and docks.
///
/// Obszar roboczy wyjścia: pełna geometria minus strefy zarezerwowane przez
/// `wlr-layer-shell`. Panele i doki rezerwują miejsce przez strefy wyłączności;
/// zmaksymalizowane i nowe okna mają trafiać właśnie tutaj, żeby nie wchodziły
/// pod pasek.
pub fn output_work_area<B: Backend + 'static>(
    state: &SeleneState<B>,
    output: &Output,
) -> Option<Rectangle<i32, Logical>> {
    let geometry = state.space.output_geometry(output)?;
    let map = layer_map_for_output(output);
    let zone = map.non_exclusive_zone();
    let area = Rectangle::new(geometry.loc + zone.loc, zone.size);
    (!area.size.is_empty()).then_some(area)
}

/// The window drawn fullscreen instead of the whole space.
///
/// Okno rysowane pełnoekranowo zamiast całej przestrzeni.
#[derive(Default)]
pub struct FullscreenSurface(RefCell<Option<WindowElement>>);

impl FullscreenSurface {
    pub fn set(&self, window: WindowElement) {
        *self.0.borrow_mut() = Some(window);
    }

    pub fn get(&self) -> Option<WindowElement> {
        let mut window = self.0.borrow_mut();
        if window.as_ref().map(|w| !w.alive()).unwrap_or(false) {
            *window = None;
        }
        window.clone()
    }

    pub fn clear(&self) -> Option<WindowElement> {
        self.0.borrow_mut().take()
    }
}

/// Output and geometry a fullscreen request should land on.
///
/// A client may name an output, but that hint can be stale or missing. When it
/// is absent we follow the window itself, and only then fall back to the primary
/// output. Returning the output together with its geometry matters: the render
/// pass decides whether to draw fullscreen by looking at `FullscreenSurface` on
/// that same output. Picking the area from one screen and the surface from
/// another is exactly what makes a fullscreen window show up on two monitors.
///
/// Wyjście i geometria, na które ma trafić żądanie pełnego ekranu. Klient może
/// podać `wl_output`, ale ta wskazówka bywa nieaktualna albo jej brakuje. Gdy
/// jej nie ma, idziemy za oknem, a dopiero potem bierzemy główne wyjście. To, że
/// zwracamy wyjście razem z geometrią, ma znaczenie: renderowanie decyduje
/// o pełnym ekranie po `FullscreenSurface` na tym samym wyjściu. Branie obszaru
/// z jednego ekranu, a powierzchni z drugiego, to właśnie powód, dla którego okno
/// pełnoekranowe pojawia się na dwóch monitorach.
pub fn fullscreen_target(
    wl_surface: &WlSurface,
    wl_output: Option<&wl_output::WlOutput>,
    space: &mut smithay::desktop::Space<WindowElement>,
) -> Option<(Output, Rectangle<i32, Logical>)> {
    let window_output = space
        .elements()
        .find(|window| {
            window
                .wl_surface()
                .map(|s| &*s == wl_surface)
                .unwrap_or(false)
        })
        .and_then(|window| space.outputs_for_element(window).into_iter().next());

    // Prefer the screen the window already lives on. A client's `wl_output`
    // hint is often stale (the window may have been dragged since the request
    // was prepared), and honouring it would send the video to the wrong monitor.
    // The hint is only used for a window that has not been mapped yet.
    //
    // Wolimy ekran, na którym okno już jest. Wskazówka `wl_output` od klienta
    // często jest nieaktualna (okno mogło zostać przeciągnięte, zanim żądanie
    // powstało) i jej posłuchanie wysłałoby wideo na zły monitor. Wskazówkę
    // bierzemy tylko dla okna, które nie zostało jeszcze zmapowane.
    let output = window_output
        .or_else(|| wl_output.and_then(Output::from_resource))
        .or_else(|| space.outputs().next().cloned())?;
    let geometry = space.output_geometry(&output)?;
    Some((output, geometry))
}

/// Picks the output whose horizontal span contains `center_x`.
///
/// Wyjście, którego zakres w poziomie zawiera `center_x`.
fn area_under_x(
    areas: &[Rectangle<i32, Logical>],
    center_x: i32,
) -> Option<&Rectangle<i32, Logical>> {
    areas
        .iter()
        .find(|area| center_x >= area.loc.x && center_x < area.loc.x + area.size.w)
        .or_else(|| areas.first())
}

/// Pure clamp used by [`clamp_location_to_work_area`].
///
/// Separating the arithmetic from `SeleneState` keeps the screen-edge and panel
/// rules unit-testable. The inputs are just the window size and the union of the
/// outputs' work areas.
///
/// Czyste przycinanie używane przez [`clamp_location_to_work_area`]. Wydzielenie
/// arytmetyki z `SeleneState` pozwala testować reguły panelu i krawędzi ekranu
/// bez budowania całego stanu. Wejściem jest tylko rozmiar okna i suma stref
/// roboczych wyjść.
fn clamp_location_to_areas(
    location: Point<i32, Logical>,
    size: Size<i32, Logical>,
    areas: &[Rectangle<i32, Logical>],
) -> Point<i32, Logical> {
    let Some(first) = areas.first() else {
        return location;
    };

    let min_x = areas
        .iter()
        .map(|area| area.loc.x)
        .min()
        .unwrap_or(first.loc.x);
    let max_x = areas
        .iter()
        .map(|area| area.loc.x + area.size.w)
        .max()
        .unwrap_or(first.loc.x + first.size.w);
    let x = location.x.clamp(min_x, (max_x - size.w).max(min_x));

    // Panels on any overlapped output cap the top edge. This is the rule that
    // keeps a window from sliding under the top bar while it still straddles two
    // screens.
    //
    // Panele na każdym przykrytym wyjściu ograniczają górną krawędź. Ta reguła
    // nie pozwala oknu wjechać pod górny pasek, gdy wciąż leży na dwóch ekranach.
    let top = areas
        .iter()
        .filter(|area| x < area.loc.x + area.size.w && x + size.w > area.loc.x)
        .map(|area| area.loc.y)
        .max()
        .unwrap_or(first.loc.y);

    // The bottom edge follows the output under the window's centre; that keeps
    // a window on a short secondary screen from hanging below it.
    //
    // Dolna krawędź idzie za wyjściem pod środkiem okna — dzięki temu okno na
    // niższym dodatkowym ekranie nie zwisa pod nim.
    let bottom = area_under_x(areas, x + size.w / 2).unwrap_or(first);
    let bottom_edge = bottom.loc.y + bottom.size.h;

    let y = location.y.clamp(top, (bottom_edge - size.h).max(top));
    Point::from((x, y))
}

/// Clamps a proposed location so the window stays visible and clear of panels.
///
/// Horizontally the bounds are the union of all work areas, so a window can
/// still be dragged across the seam between two monitors. Vertically it stays in
/// the work area under its centre, and its top can never rise above the reserved
/// zone of any output it overlaps. That last rule is what keeps floating windows
/// from sliding under the top panel.
///
/// Przycina proponowane położenie, żeby okno zostało widoczne i nie wchodziło
/// pod panele. W poziomie granice to suma stref roboczych, więc okno nadal można
/// przeciągnąć przez szew między monitorami. W pionie trzyma się strefy roboczej
/// pod środkiem okna, a jego góra nigdy nie wzniesie się nad strefę zarezerwowaną
/// na żadnym wyjściu, które okno przykrywa. Ta ostatnia reguła nie pozwala
/// pływającym oknom wjeżdżać pod górny pasek.
pub fn clamp_location_to_work_area<B: Backend + 'static>(
    state: &SeleneState<B>,
    window: &WindowElement,
    location: Point<i32, Logical>,
) -> Point<i32, Logical> {
    let areas: Vec<Rectangle<i32, Logical>> = state
        .space
        .outputs()
        .filter_map(|output| {
            output_work_area(state, output).or_else(|| state.space.output_geometry(output))
        })
        .collect();
    clamp_location_to_areas(location, window.geometry().size, &areas)
}

/// Pulls a dragged window to within a few pixels of another window's edges.
///
/// Alignment is per axis and only applies when the windows overlap on the other
/// axis, so a window does not jump toward an unrelated window across the screen.
///
/// Przyciąga przeciągane okno do krawędzi innego okna, gdy jest blisko.
/// Wyrównanie liczymy osobno dla każdej osi i tylko gdy okna nachodzą na siebie
/// w drugiej osi, żeby okno nie skakało do odległego okna po drugiej stronie.
pub fn magnetic_snap_location<B: Backend + 'static>(
    state: &SeleneState<B>,
    window: &WindowElement,
    desired: Point<i32, Logical>,
    size: Size<i32, Logical>,
) -> Point<i32, Logical> {
    const MAGNET: i32 = 10;
    if size.w <= 0 || size.h <= 0 {
        return desired;
    }
    let id = window.id();
    let mut best_x: Option<(i32, i32)> = None;
    let mut best_y: Option<(i32, i32)> = None;

    for other in state.space.elements() {
        if other.id() == id {
            continue;
        }
        let Some(other) = state.space.element_geometry(other) else {
            continue;
        };
        if other.size.w <= 0 || other.size.h <= 0 {
            continue;
        }
        let same_row = desired.y < other.loc.y + other.size.h && desired.y + size.h > other.loc.y;
        let same_column =
            desired.x < other.loc.x + other.size.w && desired.x + size.w > other.loc.x;

        if same_row {
            for target in [
                other.loc.x,
                other.loc.x - size.w,
                other.loc.x + other.size.w,
                other.loc.x + other.size.w - size.w,
            ] {
                let delta = (target - desired.x).abs();
                if delta <= MAGNET && best_x.map(|(best, _)| delta < best).unwrap_or(true) {
                    best_x = Some((delta, target));
                }
            }
        }
        if same_column {
            for target in [
                other.loc.y,
                other.loc.y - size.h,
                other.loc.y + other.size.h,
                other.loc.y + other.size.h - size.h,
            ] {
                let delta = (target - desired.y).abs();
                if delta <= MAGNET && best_y.map(|(best, _)| delta < best).unwrap_or(true) {
                    best_y = Some((delta, target));
                }
            }
        }
    }

    Point::from((
        best_x.map(|(_, x)| x).unwrap_or(desired.x),
        best_y.map(|(_, y)| y).unwrap_or(desired.y),
    ))
}

/// Moves a window back inside the work area if it escaped it.
///
/// Przesuwa okno z powrotem do strefy roboczej, jeśli z niej wyjechało.
pub fn clamp_window_to_work_area<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
) {
    let Some(location) = state.space.element_location(window) else {
        return;
    };
    let clamped = clamp_location_to_work_area(state, window, location);
    if clamped != location {
        state.space.map_element(window.clone(), clamped, false);
    }
}

/// Clears the fullscreen marker for a surface on every output.
///
/// A single window must never be marked fullscreen on two outputs. When a client
/// moves fullscreen from one screen to another, or a compositor request races a
/// stale marker, the old output would otherwise keep drawing a fullscreen frame.
///
/// Czyści znacznik pełnego ekranu dla powierzchni na wszystkich wyjściach. Jedno
/// okno nigdy nie może być pełnoekranowe na dwóch wyjściach naraz. Gdy klient
/// przenosi pełny ekran na inny monitor albo żądanie ściga się z nieaktualnym
/// znacznikiem, stare wyjście inaczej rysowałoby pełną klatkę.
pub fn clear_fullscreen_marker<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    wl_surface: &WlSurface,
) {
    let stale: Vec<Output> = state
        .space
        .outputs()
        .filter(|output| {
            output
                .user_data()
                .get::<FullscreenSurface>()
                .and_then(|fullscreen| fullscreen.get())
                .and_then(|window| window.wl_surface().map(|s| s.as_ref() == wl_surface))
                .unwrap_or(false)
        })
        .cloned()
        .collect();

    for output in stale {
        if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
            fullscreen.clear();
        }
        state.backend_data.reset_buffers(&output);
    }
}

/// Per-surface data kept in `wl_surface` (resize state).
///
/// Dane okna trzymane w `wl_surface` — na razie stan resize.
#[derive(Default)]
pub struct SurfaceData {
    pub resize_state: crate::wm::ResizeState,
}

/// Active output: the one under the pointer, or the first one we have.
///
/// Aktywne wyjście — to pod kursorem, a jak nie ma, to pierwsze.
pub fn active_output<B: Backend + 'static>(state: &SeleneState<B>) -> Option<Output> {
    if let Some(output) = state
        .space
        .output_under(state.pointer.current_location())
        .next()
    {
        return Some(output.clone());
    }
    state.primary_output()
}

/// Clamps a client-reported size to the usable work area.
///
/// Returns `(fitted, needs_resize)`. The size is only ever reduced: a window
/// that already fits keeps its own dimensions.
///
/// Przycina rozmiar zgłoszony przez klienta do strefy roboczej. Zwraca
/// `(przycięty, czy_trzeba_zmniejszyć)`; nigdy nie powiększa okna.
fn fit_size_to_area(
    size: Size<i32, Logical>,
    area: Rectangle<i32, Logical>,
) -> (Size<i32, Logical>, bool) {
    let fitted = Size::from((size.w.min(area.size.w), size.h.min(area.size.h)));
    (fitted, fitted != size)
}

/// Centres `size` in `work_area`, adding a cascade offset.
///
/// The cascade is shifted back when it would push the window past the right or
/// bottom edge, so a fresh window never starts partially off-screen.
///
/// Centruje okno w strefie roboczej z lekką kaskadą; kaskada nie wypycha okna
/// poza prawą/dolną krawędź.
fn centered_location(
    work_area: Rectangle<i32, Logical>,
    size: Size<i32, Logical>,
    cascade: i32,
) -> Point<i32, Logical> {
    let centered = work_area.loc
        + Point::from((
            (work_area.size.w - size.w).max(0) / 2,
            (work_area.size.h - size.h).max(0) / 2,
        ));
    let mut location = centered + Point::from((cascade, cascade));

    if location.x + size.w > work_area.loc.x + work_area.size.w {
        location.x = work_area.loc.x + (work_area.size.w - size.w).max(0) / 2;
    }
    if location.y + size.h > work_area.loc.y + work_area.size.h {
        location.y = work_area.loc.y + (work_area.size.h - size.h).max(0) / 2;
    }
    location
}

/// Cascade step for the next window, ignoring `exclude` (the window itself).
///
/// Krok kaskady dla kolejnego okna; `exclude` to samo okno, gdy jest już
/// zmapowane (przy ponownym centrowaniu).
fn cascade_offset<B: Backend + 'static>(state: &SeleneState<B>, exclude: Option<WindowId>) -> i32 {
    let others = state
        .space
        .elements()
        .filter(|window| window.id() != exclude)
        .count();
    (others % 8) as i32 * 32
}

/// Puts a new window in the middle of the active work area.
///
/// Each next window gets a small cascade offset so they don't sit exactly on
/// top of each other. The work area already excludes exclusive layer-shell
/// zones, so panels stay visible.
///
/// Nowe okno ląduje na środku strefy roboczej aktywnego wyjścia,
/// kolejne dostają lekką kaskadę. Panele z `wlr-layer-shell` są już wyłączone
/// z tej strefy.
pub fn place_new_window<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: WindowElement,
    activate: bool,
) {
    let output = active_output(state);
    let work_area = output
        .as_ref()
        .and_then(|output| output_work_area(state, output))
        .unwrap_or_else(|| Rectangle::from_size((1280, 800).into()));

    let mut size = window.geometry().size;
    if size.w <= 0 || size.h <= 0 {
        size = Size::from((960, 640));
    }
    // Nie pozwól, by pierwsze okno wystawało poza strefę roboczą.
    size.w = size.w.min(work_area.size.w);
    size.h = size.h.min(work_area.size.h);

    if let Some(toplevel) = window.0.toplevel() {
        toplevel.with_pending_state(|state| {
            state.bounds = Some(work_area.size);
        });
    }

    let location = centered_location(work_area, size, cascade_offset(state, None));
    window.arm_open_animation();
    state.space.map_element(window, location, activate);
}

/// Re-centres a fresh toplevel once the client reports its real size.
///
/// `new_toplevel` runs before the client's first commit, when the window
/// geometry is still 0×0. Placement therefore uses a fallback size and a
/// larger client would extend past the bottom of the screen. The first commit
/// with the real geometry arrives through the post-commit hook; if the window
/// is still at its fallback position (the user hasn't dragged it and it isn't
/// maximized/fullscreen), centre it again with the real size.
///
/// Po pierwszym commicie znamy prawdziwy rozmiar okna. `new_toplevel` centruje
/// je wcześniej z rozmiarem zapasowym, więc większe okno wystawało dołem poza
/// ekran. Tutaj centrujemy je ponownie — o ile użytkownik go nie przeciągnął
/// i klient nie prosi o maksymalizację/pełny ekran.
pub fn settle_initial_placement<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    surface: &WlSurface,
) {
    let Some(window) = state
        .space
        .elements()
        .find(|window| window.wl_surface().as_deref() == Some(surface))
        .cloned()
    else {
        return;
    };
    let Some(id) = window.id() else {
        return;
    };
    let Some(fallback) = state.pending_initial_placement.get(&id).copied() else {
        return;
    };

    let size = window.geometry().size;
    if size.w <= 0 || size.h <= 0 {
        // Initial commit without a buffer: geometry is not known yet.
        //
        // Pierwszy commit bez bufora: geometria jeszcze nieznana.
        return;
    }
    state.pending_initial_placement.remove(&id);

    // A user drag (or an immediate maximize) wins over our placement.
    //
    // Przeciągnięcie przez użytkownika (albo natychmiastowa maksymalizacja)
    // ma pierwszeństwo przed naszym centrowaniem.
    if state.space.element_location(&window) != Some(fallback) {
        return;
    }
    if let Some(toplevel) = window.0.toplevel() {
        let states = toplevel.current_state().states;
        if states.contains(xdg_toplevel::State::Maximized)
            || states.contains(xdg_toplevel::State::Fullscreen)
        {
            return;
        }
    }

    let output = state
        .space
        .outputs_for_element(&window)
        .into_iter()
        .next()
        .or_else(|| active_output(state));
    let Some(output) = output else {
        return;
    };
    let Some(work_area) = output_work_area(state, &output) else {
        return;
    };

    // The size that matters for centring is capped to the work area; a client
    // that ignored `xdg_toplevel.bounds` (e.g. a toolkit without support) still
    // gets an explicit configure with the clamped size here, so nothing is
    // created larger than a 1024×768 work area.
    //
    // Do centrowania przycinamy rozmiar do strefy roboczej; klient, który
    // zignorował `xdg_toplevel.bounds`, dostaje tutaj jawny configure z
    // przyciętym rozmiarem — nic nie powstaje większe niż strefa 1024×768.
    let (clamped, needs_resize) = fit_size_to_area(size, work_area);
    if needs_resize {
        if let Some(toplevel) = window.0.toplevel() {
            toplevel.with_pending_state(|pending| {
                pending.bounds = Some(work_area.size);
                pending.size = Some(clamped);
            });
            toplevel.send_pending_configure();
        }
    }
    let location = centered_location(work_area, clamped, cascade_offset(state, Some(id)));
    state.space.map_element(window, location, false);
}

/// Raises the window, gives it keyboard focus and sends `Activated`.
///
/// Podnosi okno, daje focus klawiatury i wysyła `Activated`.
pub fn focus_window<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    serial: Serial,
) {
    if !window.alive() {
        return;
    }

    // A window can live on another workspace or be minimized; bring it back
    // before raising it, otherwise keyboard focus would point at an unmapped
    // surface.
    //
    // Okno może być na innej przestrzeni albo zminimalizowane — przywracamy je
    // przed podniesieniem, żeby focus nie wskazywał na niezmapowaną powierzchnię.
    if let Some(id) = window.id() {
        if state.space.element_location(window).is_none() {
            if let Some(workspace) = state.window_workspaces.get(&id).copied() {
                if workspace != state.current_workspace {
                    crate::wm::workspace::switch_workspace(state, workspace);
                }
            }
        }
        if state.space.element_location(window).is_none() && state.foreign_toplevel.is_minimized(id)
        {
            crate::handlers::foreign_toplevel::restore_window(state, id);
        }
        if state.space.element_location(window).is_none() {
            match state.offscreen_locations.remove(&id) {
                Some(location) => state.space.map_element(window.clone(), location, false),
                None => place_new_window(state, window.clone(), false),
            }
        }
    }

    state.space.raise_element(window, true);
    if let Some(keyboard) = state.seat.get_keyboard() {
        keyboard.set_focus(state, Some(window.clone().into()), serial);
    }
    let previous = state.focused_window;
    state.focused_window = window.id();
    // The active-window ring lives in `ui_elements`, so a damage-driven output
    // must be told to repaint when focus moves without a client commit.
    //
    // Obwódka aktywnego okna jest rysowana w `ui_elements`, więc wyjście
    // sterowane uszkodzeniami trzeba poprosić o przerysowanie, gdy focus się
    // zmienia bez commita klienta.
    let mut outputs = state.space.outputs_for_element(window);
    if let Some(previous) = previous.and_then(|id| state.window_by_id(id)) {
        for output in state.space.outputs_for_element(&previous) {
            if !outputs.iter().any(|candidate| candidate == &output) {
                outputs.push(output);
            }
        }
    }
    for output in &outputs {
        state.backend_data.request_repaint(output);
    }
    state.sync_global_menu();
    debug!(window = ?window.id(), "focus");
}

/// Asks the client to close the window over xdg-toplevel.
///
/// Prosi klienta o zamknięcie okna przez xdg-toplevel.
pub fn close_window(window: &WindowElement) -> bool {
    #[cfg(feature = "xwayland")]
    if let Some(surface) = window.0.x11_surface() {
        return surface.close().is_ok();
    }
    if let Some(toplevel) = window.0.toplevel() {
        toplevel.send_close();
        true
    } else {
        false
    }
}

/// Toggles fullscreen on the focused window.
///
/// Przełącza pełny ekran aktywnego okna.
pub fn toggle_fullscreen<B: Backend + 'static>(state: &mut SeleneState<B>, window: &WindowElement) {
    #[cfg(feature = "xwayland")]
    if window.0.is_x11() {
        state.toggle_fullscreen_x11(window);
        return;
    }
    let Some(toplevel) = window.0.toplevel().cloned() else {
        return;
    };
    let is_fullscreen = toplevel
        .current_state()
        .states
        .contains(xdg_toplevel::State::Fullscreen);

    if is_fullscreen {
        // Restore the floating geometry remembered when entering fullscreen.
        //
        // Przywracamy geometrię pływającą zapamiętaną przy wejściu w pełny ekran.
        restore_floating(state, window);
        focus_window(state, window, SERIAL_COUNTER.next_serial());
        return;
    }

    let Some(output) = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.primary_output())
    else {
        return;
    };
    let Some(geometry) = state.space.output_geometry(&output) else {
        return;
    };

    if !window.is_maximized() {
        remember_floating_geometry(state, window);
    }
    window.set_maximized(false);
    toplevel.with_pending_state(|state| {
        state.states.set(xdg_toplevel::State::Fullscreen);
        // Fullscreen i maximize wykluczają się w praktyce; klient nie powinien
        // dostawać obu naraz.
        state.states.unset(xdg_toplevel::State::Maximized);
        state.size = Some(geometry.size);
        state.fullscreen_output = None;
    });
    // Ensure no stale marker on another screen keeps drawing a fullscreen frame.
    //
    // Upewniamy się, że żaden nieaktualny znacznik na innym ekranie nie rysuje
    // dalej pełnej klatki.
    clear_fullscreen_marker(state, toplevel.wl_surface());
    output
        .user_data()
        .insert_if_missing(FullscreenSurface::default);
    if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
        fullscreen.set(window.clone());
    }
    state.space.map_element(window.clone(), geometry.loc, true);
    toplevel.send_pending_configure();
    state.backend_data.reset_buffers(&output);
}

/// Toggles maximize; used by IPC and the SSD button.
///
/// Przełącza maksymalizację (IPC i przycisk SSD).
pub fn toggle_maximized<B: Backend + 'static>(state: &mut SeleneState<B>, window: &WindowElement) {
    #[cfg(feature = "xwayland")]
    if window.0.is_x11() {
        state.toggle_maximized_x11(window);
        return;
    }
    let Some(toplevel) = window.0.toplevel().cloned() else {
        return;
    };
    let maximized = window.is_maximized()
        || toplevel
            .current_state()
            .states
            .contains(xdg_toplevel::State::Maximized);

    if maximized {
        restore_floating(state, window);
        return;
    }

    let Some(output) = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.primary_output())
    else {
        return;
    };
    // Maximize into the work area so the top panel stays visible.
    //
    // Maksymalizujemy do strefy roboczej, żeby górny panel pozostał widoczny.
    let Some(area) =
        output_work_area(state, &output).or_else(|| state.space.output_geometry(&output))
    else {
        return;
    };

    remember_floating_geometry(state, window);
    window.set_maximized(true);
    toplevel.with_pending_state(|state| {
        state.states.set(xdg_toplevel::State::Maximized);
        state.size = Some(area.size);
    });
    state.space.map_element(window.clone(), area.loc, true);
    toplevel.send_pending_configure();
}

/// Maximizes a window (leaving fullscreen first when needed).
///
/// Maksymalizuje okno (najpierw wychodząc z pełnego ekranu, jeśli trzeba).
pub fn maximize_window<B: Backend + 'static>(state: &mut SeleneState<B>, window: &WindowElement) {
    #[cfg(feature = "xwayland")]
    if window.0.is_x11() {
        state.maximize_window_x11(window);
        return;
    }
    let toplevel = window.0.toplevel().cloned();
    let states = toplevel
        .as_ref()
        .map(|toplevel| toplevel.current_state().states);
    if states
        .map(|states| states.contains(xdg_toplevel::State::Fullscreen))
        .unwrap_or(false)
    {
        toggle_fullscreen(state, window);
    }
    let maximized = toplevel
        .as_ref()
        .map(|toplevel| {
            toplevel
                .current_state()
                .states
                .contains(xdg_toplevel::State::Maximized)
        })
        .unwrap_or(false);
    if !maximized {
        toggle_maximized(state, window);
    }
}

/// Restores a window from fullscreen or maximize.
///
/// Przywraca okno z pełnego ekranu lub maksymalizacji.
pub fn restore_window<B: Backend + 'static>(state: &mut SeleneState<B>, window: &WindowElement) {
    #[cfg(feature = "xwayland")]
    if window.0.is_x11() {
        state.restore_window_x11(window);
        return;
    }
    let Some(toplevel) = window.0.toplevel().cloned() else {
        return;
    };
    let current = toplevel.current_state();
    if current.states.contains(xdg_toplevel::State::Fullscreen)
        || current.states.contains(xdg_toplevel::State::Maximized)
        || window.is_maximized()
    {
        restore_floating(state, window);
    }
}

/// Screen edge or corner a dragged window snaps to.
///
/// Krawędź lub róg ekranu, do którego przyciągane jest przeciągane okno.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapZone {
    Left,
    Right,
    /// Bottom edge: bottom half of the work area.
    ///
    /// Dolna krawędź: dolna połowa strefy roboczej.
    Bottom,
    /// Top edge: maximize to the work area.
    Maximize,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl SnapZone {
    /// How close (logical px) the pointer must be to an edge to arm a zone.
    ///
    /// Jak blisko (px logiczne) musi być kursor od krawędzi, żeby uzbroić strefę.
    const EDGE: f64 = 24.0;

    /// Picks the snap zone for a pointer position inside `area`.
    ///
    /// Wybiera strefę przyciągania dla pozycji kursora w `area`.
    pub fn from_pointer(
        area: Rectangle<i32, Logical>,
        pointer: Point<f64, Logical>,
    ) -> Option<Self> {
        let left = area.loc.x as f64;
        let top = area.loc.y as f64;
        let right = left + area.size.w as f64;
        let bottom = top + area.size.h as f64;
        let near_left = pointer.x - left <= Self::EDGE;
        let near_right = right - pointer.x <= Self::EDGE;
        let near_top = pointer.y - top <= Self::EDGE;
        let near_bottom = bottom - pointer.y <= Self::EDGE;
        match (near_left, near_right, near_top, near_bottom) {
            (true, _, true, _) => Some(Self::TopLeft),
            (_, true, true, _) => Some(Self::TopRight),
            (true, _, _, true) => Some(Self::BottomLeft),
            (_, true, _, true) => Some(Self::BottomRight),
            (true, _, _, _) => Some(Self::Left),
            (_, true, _, _) => Some(Self::Right),
            (_, _, true, _) => Some(Self::Maximize),
            (_, _, _, true) => Some(Self::Bottom),
            _ => None,
        }
    }

    /// Geometry this zone occupies inside `area`.
    ///
    /// Geometria zajmowana przez strefę w `area`.
    pub fn rect(self, area: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
        let half_w = area.size.w / 2;
        let half_h = area.size.h / 2;
        let right_w = area.size.w - half_w;
        let bottom_h = area.size.h - half_h;
        let right_x = area.loc.x + half_w;
        let bottom_y = area.loc.y + half_h;
        match self {
            Self::Maximize => area,
            Self::Left => Rectangle::new(area.loc, Size::from((half_w, area.size.h))),
            Self::Right => Rectangle::new(
                Point::from((right_x, area.loc.y)),
                Size::from((right_w, area.size.h)),
            ),
            Self::TopLeft => Rectangle::new(area.loc, Size::from((half_w, half_h))),
            Self::TopRight => Rectangle::new(
                Point::from((right_x, area.loc.y)),
                Size::from((right_w, half_h)),
            ),
            Self::BottomLeft => Rectangle::new(
                Point::from((area.loc.x, bottom_y)),
                Size::from((half_w, bottom_h)),
            ),
            Self::BottomRight => Rectangle::new(
                Point::from((right_x, bottom_y)),
                Size::from((right_w, bottom_h)),
            ),
            Self::Bottom => Rectangle::new(
                Point::from((area.loc.x, bottom_y)),
                Size::from((area.size.w, bottom_h)),
            ),
        }
    }
}

/// Snaps a window to a work-area edge or corner.
///
/// Przyciąga okno do krawędzi lub rogu strefy roboczej.
pub fn snap_window_to_zone<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    zone: SnapZone,
) {
    if zone == SnapZone::Maximize {
        maximize_window(state, window);
        return;
    }
    let Some(output) = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.primary_output())
    else {
        return;
    };
    let Some(area) =
        output_work_area(state, &output).or_else(|| state.space.output_geometry(&output))
    else {
        return;
    };
    let target = zone.rect(area);
    apply_geometry(state, window, target);
}

/// Floating size used when a maximized window is pulled off the title bar.
///
/// Match the sizes Luna applications request (roughly 1120 × 760), but never
/// larger than the work area.
///
/// Pływający rozmiar używany przy odrywaniu zmaksymalizowanego okna z paska.
/// Odpowiada rozmiarom, o które proszą aplikacje Luny (około 1120 × 760), ale
/// nigdy nie przekracza strefy roboczej.
pub fn floating_restore_size(area: Rectangle<i32, Logical>) -> Size<i32, Logical> {
    const MAX_W: i32 = 1120;
    const MAX_H: i32 = 760;
    const MIN_W: i32 = 640;
    const MIN_H: i32 = 480;
    let width = ((area.size.w as f64 * 0.7).round() as i32)
        .min(MAX_W)
        .max(MIN_W.min(area.size.w))
        .min(area.size.w)
        .max(1);
    let height = ((area.size.h as f64 * 0.7).round() as i32)
        .min(MAX_H)
        .max(MIN_H.min(area.size.h))
        .min(area.size.h)
        .max(1);
    Size::from((width, height))
}

/// Places a restored window so the title bar stays under the pointer.
///
/// Keeps the grab point at the same horizontal fraction and the same distance
/// from the top edge.
///
/// Ustawia przywrócone okno tak, żeby pasek tytułu został pod kursorem.
/// Punkt chwytu zachowuje tę samą część szerokości i ten sam odstęp od góry.
pub fn floating_restore_location(
    geometry: Rectangle<i32, Logical>,
    size: Size<i32, Logical>,
    pointer: Point<f64, Logical>,
) -> Point<i32, Logical> {
    let rel_x = if geometry.size.w > 0 {
        ((pointer.x - geometry.loc.x as f64) / geometry.size.w as f64).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let top_offset = (pointer.y - geometry.loc.y as f64).max(0.0);
    Point::from((
        (pointer.x - rel_x * size.w as f64).round() as i32,
        (pointer.y - top_offset).round() as i32,
    ))
}

/// Pulls a maximized window off the title bar into a floating size.
///
/// Returns the new location, or `None` when the window was not maximized.
///
/// Odrywa zmaksymalizowane okno z paska tytułu do rozmiaru pływającego.
/// Zwraca nowe położenie albo `None`, gdy okno nie było zmaksymalizowane.
pub fn restore_maximized_for_grab<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    pointer: Point<f64, Logical>,
) -> Option<Point<i32, Logical>> {
    let toplevel = window.0.toplevel()?.clone();
    if !window.is_maximized()
        && !toplevel
            .current_state()
            .states
            .contains(xdg_toplevel::State::Maximized)
    {
        return None;
    }
    let output = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.primary_output())?;
    let area = output_work_area(state, &output).or_else(|| state.space.output_geometry(&output))?;
    let size = window
        .restore_geometry()
        .map(|geometry| geometry.size)
        .unwrap_or_else(|| floating_restore_size(area));
    let geometry = state
        .space
        .element_geometry(window)
        .unwrap_or_else(|| Rectangle::new(area.loc, area.size));
    let location = floating_restore_location(geometry, size, pointer);
    window.take_restore_geometry();
    apply_geometry(state, window, Rectangle::new(location, size));
    window.set_maximized(false);
    Some(location)
}

/// Applies a floating geometry: unmaximizes, configures the client and maps.
///
/// Ustawia geometrię pływającą: zdejmuje maksymalizację, konfiguruje klienta
/// i mapuje okno.
fn apply_geometry<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    rect: Rectangle<i32, Logical>,
) {
    if let Some(toplevel) = window.0.toplevel().cloned() {
        toplevel.with_pending_state(|pending| {
            pending.states.unset(xdg_toplevel::State::Fullscreen);
            pending.states.unset(xdg_toplevel::State::Maximized);
            pending.size = Some(rect.size);
        });
        toplevel.send_pending_configure();
    }
    state.space.map_element(window.clone(), rect.loc, true);
}

/// Remembers the current floating geometry before maximizing/fullscreening.
///
/// Zapamiętuje bieżącą geometrię pływającą przed maksymalizacją/pełnym ekranem.
pub fn remember_floating_geometry<B: Backend + 'static>(
    state: &SeleneState<B>,
    window: &WindowElement,
) {
    if let Some(location) = state.space.element_location(window) {
        window.store_restore_geometry(Rectangle::new(location, window.geometry().size));
    }
}

/// Restores a window to its remembered floating geometry and clears maximize.
///
/// Uses the geometry saved before maximizing; when there is none (e.g. the
/// window started maximized) it falls back to a Luna-sized window centred in
/// the work area. Always sends an explicit size, because many clients do not
/// remember their pre-maximize size on their own.
///
/// Przywraca okno do zapamiętanej geometrii pływającej i zdejmuje maksymalizację.
/// Gdy geometrii brak (np. okno wystartowało zmaksymalizowane), używa rozmiaru
/// w stylu Luny wyśrodkowanego w strefie roboczej. Zawsze wysyła konkretny
/// rozmiar, bo wiele klientów nie pamięta go samo.
pub fn restore_floating<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
) -> bool {
    let Some(toplevel) = window.0.toplevel().cloned() else {
        return false;
    };
    let Some(output) = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.primary_output())
    else {
        return false;
    };
    let Some(area) =
        output_work_area(state, &output).or_else(|| state.space.output_geometry(&output))
    else {
        return false;
    };
    let rect = window.take_restore_geometry().unwrap_or_else(|| {
        let size = floating_restore_size(area);
        Rectangle::new(
            Point::from((
                area.loc.x + (area.size.w - size.w).max(0) / 2,
                area.loc.y + (area.size.h - size.h).max(0) / 2,
            )),
            size,
        )
    });

    toplevel.with_pending_state(|pending| {
        pending.states.unset(xdg_toplevel::State::Maximized);
        pending.states.unset(xdg_toplevel::State::Fullscreen);
        pending.size = Some(rect.size);
        pending.fullscreen_output.take();
    });
    clear_fullscreen_marker(state, toplevel.wl_surface());
    toplevel.send_pending_configure();
    state.space.map_element(window.clone(), rect.loc, true);
    window.set_maximized(false);
    true
}

/// Tiles every visible window on `output` into an even grid.
///
/// `drop` names the dragged window and the edge it was dropped on: it is moved
/// to the start of the grid (left edges) or the end (right/bottom edges), so it
/// lands on the side the user aimed at. Returns `false` when fewer than two
/// windows are available, in which case the caller should snap normally.
///
/// Kafelkuje wszystkie widoczne okna na `output` w równą siatkę. `drop` wskazuje
/// przeciągane okno i krawędź upuszczenia: trafia na początek siatki (lewe
/// krawędzie) albo na koniec (prawe/dolna), czyli po stronie, w którą celował
/// użytkownik. Zwraca `false`, gdy są mniej niż dwa okna — wtedy wołający powinien
/// użyć zwykłego przyciągania.
pub fn tile_output<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    output: &Output,
    drop: Option<(WindowId, SnapZone)>,
) -> bool {
    let Some(area) =
        output_work_area(state, output).or_else(|| state.space.output_geometry(output))
    else {
        return false;
    };
    let mut windows: Vec<WindowElement> = state
        .space
        .elements_for_output(output)
        .filter(|window| !is_fullscreen(window))
        .cloned()
        .collect();
    windows.retain(WindowElement::alive);
    let count = windows.len();
    if count < 2 {
        return false;
    }

    if let Some((id, zone)) = drop {
        if let Some(index) = windows.iter().position(|window| window.id() == Some(id)) {
            let window = windows.remove(index);
            let insert = if matches!(
                zone,
                SnapZone::Left | SnapZone::TopLeft | SnapZone::BottomLeft
            ) {
                0
            } else {
                windows.len()
            };
            windows.insert(insert, window);
        }
    }

    let cols = (count as f64).sqrt().ceil() as i32;
    let cols = cols.max(1);
    let rows = ((count as i32) + cols - 1) / cols;
    let cell_w = area.size.w / cols;
    let cell_h = area.size.h / rows;

    for (index, window) in windows.iter().enumerate() {
        let col = index as i32 % cols;
        let row = index as i32 / cols;
        let x = area.loc.x + col * cell_w;
        let y = area.loc.y + row * cell_h;
        let width = if col == cols - 1 {
            area.loc.x + area.size.w - x
        } else {
            cell_w
        };
        let height = if row == rows - 1 {
            area.loc.y + area.size.h - y
        } else {
            cell_h
        };
        apply_geometry(
            state,
            window,
            Rectangle::new(Point::from((x, y)), Size::from((width, height))),
        );
    }
    true
}

/// Snaps a window to the left or right half of the output work area.
///
/// Przyciąga okno do lewej lub prawej połowy strefy roboczej.
pub fn snap_window<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    left: bool,
) {
    let zone = if left {
        SnapZone::Left
    } else {
        SnapZone::Right
    };
    snap_window_to_zone(state, window, zone);
}

/// Cycles focus within the active output (Super+Tab / Alt+Tab).
///
/// Przełącza focus po oknach aktywnego wyjścia.
pub fn cycle_focus<B: Backend + 'static>(state: &mut SeleneState<B>, backward: bool) {
    let output = active_output(state);
    let mut windows: Vec<WindowElement> = match output.as_ref() {
        Some(output) => state.space.elements_for_output(output).cloned().collect(),
        None => state.space.elements().cloned().collect(),
    };
    windows.retain(WindowElement::alive);
    if windows.is_empty() {
        return;
    }

    let current_index = state
        .focused_window
        .and_then(|id| windows.iter().position(|w| w.id() == Some(id)))
        .unwrap_or(if backward { 0 } else { windows.len() - 1 });

    let next_index = if backward {
        (current_index + windows.len() - 1) % windows.len()
    } else {
        (current_index + 1) % windows.len()
    };
    let next = windows[next_index].clone();
    focus_window(state, &next, SERIAL_COUNTER.next_serial());
}

/// Re-lays the space after a mode/output change: arranges the layer maps and
/// moves orphaned windows to the active output. Output positions are kept — by
/// the saved layout from Settings — so dragging screens is not undone here.
///
/// Naprawia układ po zmianie trybu/wyjścia — porządkuje warstwy i przenosi
/// osierocone okna, ale nie zmienia pozycji ekranów (te zapisują Ustawienia).
pub fn fixup_positions<B: Backend + 'static>(state: &mut SeleneState<B>) {
    for output in state.space.outputs().cloned().collect::<Vec<_>>() {
        layer_map_for_output(&output).arrange();
    }

    // Maximized windows follow the work area instead of being treated as orphans.
    //
    // Zmaksymalizowane okna idą za strefą roboczą, a nie do ponownego wycentrowania.
    for output in state.space.outputs().cloned().collect::<Vec<_>>() {
        refit_output(state, &output);
    }

    // Pull every floating window back inside the work area before looking for
    // orphans. A window that was dragged under the panel now gets nudged down
    // instead of being teleported to the centre of the screen.
    //
    // Wciągamy każde pływające okno do strefy roboczej, zanim szukamy osieroconych.
    // Okno wciągnięte pod panel zostaje lekko zsunięte w dół, a nie przeniesione
    // na środek ekranu.
    let floating: Vec<_> = state
        .space
        .elements()
        .filter(|window| !is_maximized(window) && !is_fullscreen(window))
        .cloned()
        .collect();
    for window in floating {
        clamp_window_to_work_area(state, &window);
    }

    let work_areas = state
        .space
        .outputs()
        .filter_map(|output| output_work_area(state, output))
        .collect::<Vec<_>>();

    let orphans: Vec<_> = state
        .space
        .elements()
        .filter_map(|window| {
            if is_maximized(window) {
                return None;
            }
            let location = state.space.element_location(window)?;
            let bbox = window.bbox().loc + location;
            (!work_areas.iter().any(|area| area.contains(bbox))).then(|| window.clone())
        })
        .collect();

    for window in orphans {
        place_new_window(state, window, false);
    }
}

/// Packs outputs into a horizontal row starting at the origin. Used after a
/// connector disappears so the remaining screen is visible at (0,0); the saved
/// layout is restored when the connector comes back.
///
/// Układa pozostałe wyjścia poziomo od (0,0) — po odłączeniu ekranu;
/// zapisany układ wraca po ponownym podłączeniu.
pub fn compact_outputs<B: Backend + 'static>(state: &mut SeleneState<B>) {
    let mut offset: smithay::utils::Point<i32, Logical> = (0, 0).into();
    for output in state.space.outputs().cloned().collect::<Vec<_>>() {
        let size = state
            .space
            .output_geometry(&output)
            .map(|geometry| geometry.size)
            .unwrap_or_else(|| Size::from((0, 0)));
        state.space.map_output(&output, offset);
        offset.x += size.w;
    }
}

/// True when the toplevel is maximized according to the client's current state.
///
/// Prawda, gdy toplevel jest zmaksymalizowany według bieżącego stanu klienta.
fn is_maximized(window: &WindowElement) -> bool {
    window
        .0
        .toplevel()
        .map(|toplevel| {
            toplevel
                .current_state()
                .states
                .contains(xdg_toplevel::State::Maximized)
        })
        .unwrap_or(false)
}

/// True when the toplevel is fullscreen according to the client's current state.
///
/// Prawda, gdy toplevel jest pełnoekranowy według bieżącego stanu klienta.
fn is_fullscreen(window: &WindowElement) -> bool {
    window
        .0
        .toplevel()
        .map(|toplevel| {
            toplevel
                .current_state()
                .states
                .contains(xdg_toplevel::State::Fullscreen)
        })
        .unwrap_or(false)
}

/// Re-fits maximized windows after a panel appears, moves or disappears.
///
/// Layer maps are already arranged by the caller (`map_layer`, `unmap_layer` or
/// the commit path). This only reacts when the usable area actually changed, so
/// normal panel redraws don't cause configure storms.
///
/// Dopasowuje zmaksymalizowane okna po pojawieniu się, przesunięciu albo
/// zniknięciu panelu. Mapa warstw jest już ułożona przez wywołującego; tutaj
/// reagujemy tylko na realną zmianę strefy roboczej, żeby zwykłe odświeżanie
/// panelu nie zalewało klientów konfiguracjami.
pub fn refit_output<B: Backend + 'static>(state: &mut SeleneState<B>, output: &Output) {
    let Some(area) =
        output_work_area(state, output).or_else(|| state.space.output_geometry(output))
    else {
        return;
    };

    output.user_data().insert_if_missing(LastWorkArea::default);
    let Some(cache) = output.user_data().get::<LastWorkArea>() else {
        return;
    };
    {
        let mut last = cache
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *last == Some(area) {
            return;
        }
        *last = Some(area);
    }

    let maximized = state
        .space
        .elements_for_output(output)
        .filter(|window| is_maximized(window))
        .cloned()
        .collect::<Vec<_>>();

    for window in maximized {
        let Some(toplevel) = window.0.toplevel().cloned() else {
            continue;
        };
        toplevel.with_pending_state(|pending| {
            pending.states.set(xdg_toplevel::State::Maximized);
            pending.size = Some(area.size);
        });
        state.space.map_element(window, area.loc, false);
        toplevel.send_pending_configure();
    }

    // A panel that just reserved space can also cover floating windows. Nudge
    // them out from under it while leaving their horizontal position alone.
    //
    // Panel, który właśnie zarezerwował miejsce, może też zasłonić pływające
    // okna. Wysuwamy je spod niego, nie ruszając ich położenia w poziomie.
    let floating = state
        .space
        .elements_for_output(output)
        .filter(|window| !is_maximized(window) && !is_fullscreen(window))
        .cloned()
        .collect::<Vec<_>>();
    for window in floating {
        if let Some(toplevel) = window.0.toplevel() {
            let (clamped, needs_resize) = fit_size_to_area(window.geometry().size, area);
            toplevel.with_pending_state(|pending| {
                pending.bounds = Some(area.size);
                if needs_resize {
                    pending.size = Some(clamped);
                }
            });
            toplevel.send_pending_configure();
        }
        clamp_window_to_work_area(state, &window);
    }
}

/// Marks a window as active without changing keyboard focus (e.g. xdg_activation).
///
/// Oznacza okno jako aktywne bez zmiany focusu (np. xdg_activation).
pub fn activate_window<B: Backend + 'static>(state: &mut SeleneState<B>, window: &WindowElement) {
    state.space.raise_element(window, true);
}

/// Window info for panels and IPC.
///
/// Informacje o oknie dla paneli i IPC.
#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub id: WindowId,
    pub title: String,
    pub app_id: String,
    pub geometry: Rectangle<i32, Logical>,
    pub focused: bool,
    pub fullscreen: bool,
    pub maximized: bool,
}

pub fn window_info<B: Backend + 'static>(
    state: &SeleneState<B>,
    window: &WindowElement,
) -> Option<WindowInfo> {
    let id = window.id()?;
    let geometry = state.space.element_geometry(window)?;
    let toplevel = window.0.toplevel()?;
    let current = toplevel.current_state();
    let title = window.title().unwrap_or_default();
    let app_id = window.app_id().unwrap_or_default();
    Some(WindowInfo {
        id,
        title,
        app_id,
        geometry,
        focused: state.focused_window == Some(id),
        fullscreen: current.states.contains(xdg_toplevel::State::Fullscreen),
        maximized: current.states.contains(xdg_toplevel::State::Maximized),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        centered_location, clamp_location_to_areas, fit_size_to_area, floating_restore_location,
        floating_restore_size, SnapZone,
    };
    use smithay::utils::{Logical, Point, Rectangle, Size};

    fn area(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), Size::from((w, h)))
    }

    /// Primary screen with a 40 px top panel, plus a shorter secondary screen.
    fn two_screens() -> Vec<Rectangle<i32, Logical>> {
        vec![area(0, 40, 1920, 1040), area(1920, 0, 1600, 900)]
    }

    #[test]
    fn larger_window_is_centred_with_its_bottom_inside_the_work_area() {
        // Regression test for windows placed before the first commit: the
        // fallback size was small, but with the real size the window must still
        // fit wholly in the work area.
        //
        // Test regresyjny dla okien centrowanych przed pierwszym commitem:
        // po ustaleniu prawdziwego rozmiaru okno nadal mieści się w strefie.
        let work = area(0, 40, 1920, 1040);
        let location = centered_location(work, Size::from((1200, 900)), 0);
        assert_eq!(location, Point::from((360, 110)));
        assert!(location.y + 900 <= work.loc.y + work.size.h);
    }

    #[test]
    fn oversized_window_is_fitted_to_a_small_work_area() {
        // 1024×768 with a 40 px panel: a 1200×820 client must be clamped so it
        // fits instead of hanging off the screen.
        let work = area(0, 40, 1024, 728);
        let (fitted, resized) = fit_size_to_area(Size::from((1200, 820)), work);
        assert!(resized);
        assert_eq!(fitted, Size::from((1024, 728)));
        let (same, untouched) = fit_size_to_area(Size::from((800, 600)), work);
        assert!(!untouched);
        assert_eq!(same, Size::from((800, 600)));
        let location = centered_location(work, fitted, 0);
        assert_eq!(location, Point::from((0, 40)));
        assert!(location.x + fitted.w <= work.loc.x + work.size.w);
        assert!(location.y + fitted.h <= work.loc.y + work.size.h);
    }

    #[test]
    fn cascade_does_not_push_a_window_off_screen() {
        let work = area(0, 40, 1920, 1040);
        let location = centered_location(work, Size::from((1200, 900)), 7 * 32);
        assert!(location.x + 1200 <= work.loc.x + work.size.w);
        assert!(location.y + 900 <= work.loc.y + work.size.h);
    }

    #[test]
    fn window_cannot_slide_under_the_top_panel() {
        let clamped = clamp_location_to_areas(
            Point::from((300, -120)),
            Size::from((900, 600)),
            &two_screens(),
        );
        assert_eq!(clamped.y, 40);
        assert_eq!(clamped.x, 300);
    }

    #[test]
    fn window_can_cross_the_seam_between_outputs() {
        // Centre of this window is already on the second output, so the x clamp
        // must not pull it back to the first screen.
        let clamped = clamp_location_to_areas(
            Point::from((2100, 100)),
            Size::from((900, 600)),
            &two_screens(),
        );
        assert_eq!(clamped.x, 2100);
        assert_eq!(clamped.y, 100);
    }

    #[test]
    fn window_fully_on_secondary_may_reach_the_top() {
        let clamped = clamp_location_to_areas(
            Point::from((3000, -50)),
            Size::from((600, 400)),
            &two_screens(),
        );
        assert_eq!(clamped.y, 0);
    }

    #[test]
    fn window_is_kept_inside_the_right_edge() {
        let clamped = clamp_location_to_areas(
            Point::from((5000, 200)),
            Size::from((900, 600)),
            &two_screens(),
        );
        // Union ends at 3520, so the window's left edge cannot exceed 2620.
        assert_eq!(clamped.x, 2620);
    }

    #[test]
    fn oversized_window_is_pinned_to_the_top_left() {
        let clamped = clamp_location_to_areas(
            Point::from((700, 900)),
            Size::from((4000, 3000)),
            &two_screens(),
        );
        assert_eq!(clamped, Point::from((0, 40)));
    }

    #[test]
    fn no_outputs_leaves_the_location_alone() {
        let location = Point::from((123, 456));
        let clamped = clamp_location_to_areas(location, Size::from((10, 10)), &[]);
        assert_eq!(clamped, location);
    }

    #[test]
    fn pointer_picks_sides_corners_and_maximize() {
        let screen = area(0, 40, 1920, 1040);
        assert_eq!(
            SnapZone::from_pointer(screen, Point::from((800.0, 600.0))),
            None
        );
        assert_eq!(
            SnapZone::from_pointer(screen, Point::from((5.0, 600.0))),
            Some(SnapZone::Left)
        );
        assert_eq!(
            SnapZone::from_pointer(screen, Point::from((1910.0, 600.0))),
            Some(SnapZone::Right)
        );
        assert_eq!(
            SnapZone::from_pointer(screen, Point::from((800.0, 45.0))),
            Some(SnapZone::Maximize)
        );
        assert_eq!(
            SnapZone::from_pointer(screen, Point::from((5.0, 50.0))),
            Some(SnapZone::TopLeft)
        );
        assert_eq!(
            SnapZone::from_pointer(screen, Point::from((1910.0, 50.0))),
            Some(SnapZone::TopRight)
        );
        assert_eq!(
            SnapZone::from_pointer(screen, Point::from((5.0, 1070.0))),
            Some(SnapZone::BottomLeft)
        );
        assert_eq!(
            SnapZone::from_pointer(screen, Point::from((1910.0, 1070.0))),
            Some(SnapZone::BottomRight)
        );
        assert_eq!(
            SnapZone::from_pointer(screen, Point::from((800.0, 1070.0))),
            Some(SnapZone::Bottom)
        );
    }

    #[test]
    fn snap_rects_split_the_work_area() {
        let screen = area(0, 0, 1000, 800);
        assert_eq!(SnapZone::Left.rect(screen), area(0, 0, 500, 800));
        assert_eq!(SnapZone::Right.rect(screen), area(500, 0, 500, 800));
        assert_eq!(SnapZone::TopLeft.rect(screen), area(0, 0, 500, 400));
        assert_eq!(SnapZone::BottomRight.rect(screen), area(500, 400, 500, 400));
        assert_eq!(SnapZone::Bottom.rect(screen), area(0, 400, 1000, 400));
        assert_eq!(SnapZone::Maximize.rect(screen), screen);
    }

    #[test]
    fn floating_restore_matches_luna_apps_and_fits_small_screens() {
        let size = floating_restore_size(area(0, 40, 1920, 1040));
        assert_eq!(size, Size::from((1120, 728)));
        let small = floating_restore_size(area(0, 0, 800, 600));
        assert!(small.w <= 800 && small.h <= 600);
    }

    #[test]
    fn floating_restore_keeps_the_grab_point_under_the_pointer() {
        let geometry = area(0, 40, 1920, 1040);
        let size = Size::from((1120, 728));
        let location = floating_restore_location(geometry, size, Point::from((960.0, 60.0)));
        // Centre of the old title bar maps to the centre of the new one.
        assert_eq!(location.x, 400);
        // The same 20 px below the top edge stays under the pointer.
        assert_eq!(location.y, 40);
    }
}
