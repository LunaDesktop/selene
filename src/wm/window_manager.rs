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
    state
        .space
        .output_under(state.pointer.current_location())
        .next()
        .or_else(|| state.space.outputs().next())
        .cloned()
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

    let cascade = (state.space.elements().count() % 8) as i32 * 32;
    let centered = work_area.loc
        + smithay::utils::Point::from((
            (work_area.size.w - size.w).max(0) / 2,
            (work_area.size.h - size.h).max(0) / 2,
        ));
    let mut location = centered + smithay::utils::Point::from((cascade, cascade));

    // Kaskada nie może wypchnąć okna poza prawą/dolną krawędź strefy.
    if location.x + size.w > work_area.loc.x + work_area.size.w {
        location.x = work_area.loc.x + (work_area.size.w - size.w).max(0) / 2;
    }
    if location.y + size.h > work_area.loc.y + work_area.size.h {
        location.y = work_area.loc.y + (work_area.size.h - size.h).max(0) / 2;
    }

    state.space.map_element(window, location, activate);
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
    state.focused_window = window.id();
    debug!(window = ?window.id(), "focus");
}

/// Asks the client to close the window over xdg-toplevel.
///
/// Prosi klienta o zamknięcie okna przez xdg-toplevel.
pub fn close_window(window: &WindowElement) -> bool {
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
    let Some(toplevel) = window.0.toplevel().cloned() else {
        return;
    };
    let is_fullscreen = toplevel
        .current_state()
        .states
        .contains(xdg_toplevel::State::Fullscreen);

    if is_fullscreen {
        toplevel.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Fullscreen);
            state.size = None;
            state.fullscreen_output.take();
        });
        // Clear the marker regardless of which screen the window happens to be
        // listed on; `outputs_for_element` can miss a window mid-transition.
        //
        // Czyścimy znacznik niezależnie od tego, na którym ekranie okno jest
        // aktualnie wypisane; `outputs_for_element` może je pominąć w trakcie
        // przejścia.
        clear_fullscreen_marker(state, toplevel.wl_surface());
        toplevel.send_pending_configure();
        // A window leaving fullscreen is still sitting at the output origin,
        // which is under the top panel. Pull it back into the work area before
        // handing focus back.
        //
        // Okno wychodzące z pełnego ekranu wciąż siedzi w rogu wyjścia, czyli
        // pod górnym panelem. Wciągamy je do strefy roboczej, zanim oddamy focus.
        clamp_window_to_work_area(state, window);
        focus_window(state, window, SERIAL_COUNTER.next_serial());
        return;
    }

    let Some(output) = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.space.outputs().next().cloned())
    else {
        return;
    };
    let Some(geometry) = state.space.output_geometry(&output) else {
        return;
    };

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
    let Some(toplevel) = window.0.toplevel().cloned() else {
        return;
    };
    let maximized = toplevel
        .current_state()
        .states
        .contains(xdg_toplevel::State::Maximized);

    if maximized {
        toplevel.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Maximized);
            state.size = None;
        });
        toplevel.send_pending_configure();
        return;
    }

    let Some(output) = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.space.outputs().next().cloned())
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
    let Some(toplevel) = window.0.toplevel().cloned() else {
        return;
    };
    let current = toplevel.current_state();
    if current.states.contains(xdg_toplevel::State::Fullscreen) {
        toggle_fullscreen(state, window);
    } else if current.states.contains(xdg_toplevel::State::Maximized) {
        toggle_maximized(state, window);
    }
}

/// Snaps a window to the left or right half of the output work area.
///
/// Przyciąga okno do lewej lub prawej połowy strefy roboczej.
pub fn snap_window<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    left: bool,
) {
    let Some(output) = state
        .space
        .outputs_for_element(window)
        .into_iter()
        .next()
        .or_else(|| state.space.outputs().next().cloned())
    else {
        return;
    };
    let Some(area) =
        output_work_area(state, &output).or_else(|| state.space.output_geometry(&output))
    else {
        return;
    };
    let half = Size::from((area.size.w / 2, area.size.h));
    let location = if left {
        area.loc
    } else {
        Point::from((area.loc.x + area.size.w - half.w, area.loc.y))
    };

    if let Some(toplevel) = window.0.toplevel().cloned() {
        toplevel.with_pending_state(|pending| {
            pending.states.unset(xdg_toplevel::State::Fullscreen);
            pending.states.unset(xdg_toplevel::State::Maximized);
            pending.size = Some(half);
        });
        toplevel.send_pending_configure();
    }
    state.space.map_element(window.clone(), location, true);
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

/// Re-lays the space after a mode/output change: moves orphaned windows to the
/// active output and arranges the layer maps.
///
/// Naprawia układ po zmianie trybu/wyjścia — przenosi osierocone
/// okna i porządkuje warstwy.
pub fn fixup_positions<B: Backend + 'static>(state: &mut SeleneState<B>) {
    let mut offset: smithay::utils::Point<i32, Logical> = (0, 0).into();
    for output in state.space.outputs().cloned().collect::<Vec<_>>() {
        let size = state
            .space
            .output_geometry(&output)
            .map(|geometry| geometry.size)
            .unwrap_or_else(|| Size::from((0, 0)));
        state.space.map_output(&output, offset);
        layer_map_for_output(&output).arrange();
        offset.x += size.w;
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
    use super::clamp_location_to_areas;
    use smithay::utils::{Logical, Point, Rectangle, Size};

    fn area(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), Size::from((w, h)))
    }

    /// Primary screen with a 40 px top panel, plus a shorter secondary screen.
    fn two_screens() -> Vec<Rectangle<i32, Logical>> {
        vec![area(0, 40, 1920, 1040), area(1920, 0, 1600, 900)]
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
}
