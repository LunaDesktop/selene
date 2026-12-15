//! Pointer and touch grabs for moving and resizing windows.
//!
//! Graby przesuwania i zmiany rozmiaru dla myszy (i dotyku).
//! Uważamy na `min_size`/`max_size` z xdg-shell.

use std::cell::RefCell;

#[cfg(feature = "xwayland")]
use smithay::xwayland::xwm::ResizeEdge as X11ResizeEdge;
use smithay::{
    desktop::{space::SpaceElement, WindowSurface},
    input::{
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
            GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, PointerInnerHandle,
            RelativeMotionEvent,
        },
        touch::{GrabStartData as TouchGrabStartData, TouchGrab},
    },
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::{IsAlive, Logical, Point, Rectangle, Serial, Size},
    wayland::{compositor::with_states, shell::xdg::SurfaceCachedState},
};

use super::{
    window_manager::{
        clamp_location_to_work_area, magnetic_snap_location, output_work_area, snap_window_to_zone,
        tile_output, SnapZone, SurfaceData,
    },
    WindowElement,
};
use crate::{
    state::{Backend, SeleneState},
    wm::focus::PointerFocusTarget,
};

pub struct PointerMoveSurfaceGrab<BackendData: Backend + 'static> {
    pub start_data: PointerGrabStartData<SeleneState<BackendData>>,
    pub window: WindowElement,
    pub initial_window_location: Point<i32, Logical>,
    /// Snap target armed by the current pointer position, if any.
    ///
    /// Cel przyciągania uzbrojony przez aktualną pozycję kursora (jeśli jest).
    pub snap_zone: Option<SnapZone>,
    /// The drag started by detaching a maximized window. Top-edge maximize is
    /// suppressed until the pointer moves clearly down, otherwise the window
    /// would immediately re-maximize on release.
    ///
    /// Przeciąganie zaczęło się od oderwania zmaksymalizowanego okna. Górna
    /// krawędź nie maksymalizuje, dopóki kursor wyraźnie nie zjedzie niżej.
    pub restore_from_maximized: bool,
}

/// Returns the armed snap zone and its preview rectangle for `pointer`.
///
/// Zwraca uzbrojoną strefę przyciągania i jej prostokąt podglądu dla `pointer`.
fn snap_target<B: Backend + 'static>(
    data: &SeleneState<B>,
    pointer: Point<f64, Logical>,
) -> Option<(SnapZone, Rectangle<i32, Logical>)> {
    let output = data
        .space
        .output_under(pointer)
        .next()
        .cloned()
        .or_else(|| data.space.outputs().next().cloned())?;
    let area = output_work_area(data, &output).or_else(|| data.space.output_geometry(&output))?;
    // Edges are measured against the work area: a pointer over a panel still
    // counts as "at the edge", while the snapped window stays below the panel.
    //
    // Krawędzie mierzymy względem strefy roboczej: kursor nad panelem nadal
    // liczy się jako „przy krawędzi”, a przyciągnięte okno zostaje pod panelem.
    let zone = SnapZone::from_pointer(area, pointer)?;
    Some((zone, zone.rect(area)))
}

/// Updates the snap preview for `pointer` and returns the armed zone.
///
/// Aktualizuje podgląd przyciągania dla `pointer` i zwraca uzbrojoną strefę.
fn update_snap_preview<B: Backend + 'static>(
    data: &mut SeleneState<B>,
    pointer: Point<f64, Logical>,
) -> Option<SnapZone> {
    let target = snap_target(data, pointer);
    data.snap_preview = target.as_ref().map(|(_, rect)| *rect);
    target.map(|(zone, _)| zone)
}

/// Is Shift held? Shift turns a side drop into a tiling operation.
///
/// Czy Shift jest wciśnięty? Shift zamienia upuszczenie na boku w kafelkowanie.
fn shift_held<B: Backend + 'static>(data: &SeleneState<B>) -> bool {
    data.seat
        .get_keyboard()
        .map(|keyboard| keyboard.modifier_state().shift)
        .unwrap_or(false)
}

/// Suppresses top-edge maximize right after detaching a maximized window.
///
/// Without this the pointer starts inside the top snap band, so simply
/// releasing the window would immediately maximize it again.
///
/// Tłumi maksymalizację górną krawędzią tuż po oderwaniu zmaksymalizowanego
/// okna. Bez tego kursor startuje w górnym pasie i samo puszczenie okna
/// maksymalizowałoby je ponownie.
fn apply_restore_guard<B: Backend + 'static>(
    restore_from_maximized: &mut bool,
    start: Point<f64, Logical>,
    current: Point<f64, Logical>,
    data: &mut SeleneState<B>,
    zone: Option<SnapZone>,
) -> Option<SnapZone> {
    let guarded = restore_guard_zone(restore_from_maximized, current.y - start.y, zone);
    if guarded != zone {
        data.snap_preview = None;
    }
    guarded
}

/// Pure part of the restore guard, kept unit-testable.
///
/// Czysta część strażnika przywracania, łatwa do testowania.
fn restore_guard_zone(
    restore_from_maximized: &mut bool,
    delta_y: f64,
    zone: Option<SnapZone>,
) -> Option<SnapZone> {
    if *restore_from_maximized && delta_y > 32.0 {
        *restore_from_maximized = false;
    }
    if *restore_from_maximized
        && matches!(
            zone,
            Some(SnapZone::Maximize | SnapZone::TopLeft | SnapZone::TopRight)
        )
    {
        return None;
    }
    zone
}

/// Finishes a drag: tiles with Shift, otherwise snaps to the zone.
///
/// Kończy przeciąganie: z Shiftem kafelkuje, w przeciwnym razie przyciąga.
fn finish_snap<B: Backend + 'static>(
    data: &mut SeleneState<B>,
    window: &WindowElement,
    zone: SnapZone,
) {
    data.snap_preview = None;
    if shift_held(data) && zone != SnapZone::Maximize {
        if let (Some(id), Some(output)) = (
            window.id(),
            data.space.outputs_for_element(window).into_iter().next(),
        ) {
            if tile_output(data, &output, Some((id, zone))) {
                return;
            }
        }
    }
    snap_window_to_zone(data, window, zone);
}

impl<BackendData: Backend> PointerGrab<SeleneState<BackendData>>
    for PointerMoveSurfaceGrab<BackendData>
{
    fn motion(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        // While the grab is active, no client has pointer focus
        handle.motion(data, None, event);

        let delta = event.location - self.start_data.location;
        let desired = (self.initial_window_location.to_f64() + delta).to_i32_round();
        // Keep the window inside the work area while dragging, so it cannot be
        // parked under the top panel or pushed off the edge of a screen.
        //
        // Trzymamy okno w strefie roboczej podczas przeciągania, żeby nie dało
        // się go zostawić pod górnym panelem ani wypchnąć za krawędź ekranu.
        let location = clamp_location_to_work_area(data, &self.window, desired);
        // Magnet edges of other windows unless a screen snap zone is armed; the
        // zone preview should stay flush with the screen edge.
        //
        // Magnesujemy krawędzie innych okien, chyba że uzbrojona jest strefa
        // ekranu — wtedy podgląd ma zostać przy krawędzi ekranu.
        let zone = update_snap_preview(data, event.location);
        let zone = apply_restore_guard(
            &mut self.restore_from_maximized,
            self.start_data.location,
            event.location,
            data,
            zone,
        );
        let location = if zone.is_some() {
            location
        } else {
            let size = data
                .space
                .element_geometry(&self.window)
                .map(|geometry| geometry.size)
                .unwrap_or_else(|| self.window.geometry().size);
            magnetic_snap_location(data, &self.window, location, size)
        };
        data.space.map_element(self.window.clone(), location, true);
        self.snap_zone = zone;
    }

    fn relative_motion(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            // Snap to the armed zone (if the pointer ended near an edge or a
            // corner) before releasing the grab.
            //
            // Przyciągamy do uzbrojonej strefy (jeśli kursor skończył blisko
            // krawędzi lub rogu), zanim zwolnimy grab.
            if let Some(zone) = self.snap_zone {
                finish_snap(data, &self.window, zone);
            }
            data.snap_preview = None;
            self.snap_zone = None;
            // No more buttons are pressed, release the grab.
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        details: AxisFrame,
    ) {
        handle.axis(data, details)
    }

    fn frame(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
    ) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &PointerGrabStartData<SeleneState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut SeleneState<BackendData>) {
        data.snap_preview = None;
    }
}

pub struct TouchMoveSurfaceGrab<BackendData: Backend + 'static> {
    pub start_data: TouchGrabStartData<SeleneState<BackendData>>,
    pub window: WindowElement,
    pub initial_window_location: Point<i32, Logical>,
    /// Snap target armed by the current touch position, if any.
    ///
    /// Cel przyciągania uzbrojony przez aktualną pozycję dotyku (jeśli jest).
    pub snap_zone: Option<SnapZone>,
    pub restore_from_maximized: bool,
}

impl<BackendData: Backend> TouchGrab<SeleneState<BackendData>>
    for TouchMoveSurfaceGrab<BackendData>
{
    fn down(
        &mut self,
        _data: &mut SeleneState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        _focus: Option<(
            <SeleneState<BackendData> as smithay::input::SeatHandler>::TouchFocus,
            Point<f64, Logical>,
        )>,
        _event: &smithay::input::touch::DownEvent,
        _seq: Serial,
    ) {
    }

    fn up(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        event: &smithay::input::touch::UpEvent,
        seq: Serial,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }

        if let Some(zone) = self.snap_zone {
            finish_snap(data, &self.window, zone);
        }
        data.snap_preview = None;
        self.snap_zone = None;
        handle.up(data, event, seq);
        handle.unset_grab(self, data);
    }

    fn motion(
        &mut self,
        data: &mut SeleneState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        _focus: Option<(
            <SeleneState<BackendData> as smithay::input::SeatHandler>::TouchFocus,
            Point<f64, Logical>,
        )>,
        event: &smithay::input::touch::MotionEvent,
        _seq: Serial,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }

        let delta = event.location - self.start_data.location;
        let desired = (self.initial_window_location.to_f64() + delta).to_i32_round();
        let location = clamp_location_to_work_area(data, &self.window, desired);
        let zone = update_snap_preview(data, event.location);
        let zone = apply_restore_guard(
            &mut self.restore_from_maximized,
            self.start_data.location,
            event.location,
            data,
            zone,
        );
        let location = if zone.is_some() {
            location
        } else {
            let size = data
                .space
                .element_geometry(&self.window)
                .map(|geometry| geometry.size)
                .unwrap_or_else(|| self.window.geometry().size);
            magnetic_snap_location(data, &self.window, location, size)
        };
        data.space.map_element(self.window.clone(), location, true);
        self.snap_zone = zone;
    }

    fn frame(
        &mut self,
        _data: &mut SeleneState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        _seq: Serial,
    ) {
    }

    fn cancel(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        seq: Serial,
    ) {
        data.snap_preview = None;
        self.snap_zone = None;
        handle.cancel(data, seq);
        handle.unset_grab(self, data);
    }

    fn shape(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        event: &smithay::input::touch::ShapeEvent,
        seq: Serial,
    ) {
        handle.shape(data, event, seq);
    }

    fn orientation(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        event: &smithay::input::touch::OrientationEvent,
        seq: Serial,
    ) {
        handle.orientation(data, event, seq);
    }

    fn start_data(&self) -> &smithay::input::touch::GrabStartData<SeleneState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut SeleneState<BackendData>) {
        data.snap_preview = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detaching_from_maximize_ignores_the_top_band_until_the_pointer_moves_down() {
        let mut restore = true;
        assert_eq!(
            restore_guard_zone(&mut restore, 4.0, Some(SnapZone::Maximize)),
            None
        );
        assert!(restore, "a small drag keeps the guard armed");

        assert_eq!(
            restore_guard_zone(&mut restore, 40.0, Some(SnapZone::Left)),
            Some(SnapZone::Left)
        );
        assert!(!restore, "moving clearly down disarms the guard");

        assert_eq!(
            restore_guard_zone(&mut restore, 0.0, Some(SnapZone::Maximize)),
            Some(SnapZone::Maximize)
        );
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct ResizeEdge: u32 {
        const NONE = 0;
        const TOP = 1;
        const BOTTOM = 2;
        const LEFT = 4;
        const TOP_LEFT = 5;
        const BOTTOM_LEFT = 6;
        const RIGHT = 8;
        const TOP_RIGHT = 9;
        const BOTTOM_RIGHT = 10;
    }
}

impl From<xdg_toplevel::ResizeEdge> for ResizeEdge {
    #[inline]
    fn from(x: xdg_toplevel::ResizeEdge) -> Self {
        Self::from_bits(x as u32).unwrap()
    }
}

impl From<ResizeEdge> for xdg_toplevel::ResizeEdge {
    #[inline]
    fn from(x: ResizeEdge) -> Self {
        Self::try_from(x.bits()).unwrap()
    }
}

#[cfg(feature = "xwayland")]
impl From<X11ResizeEdge> for ResizeEdge {
    #[inline]
    fn from(edge: X11ResizeEdge) -> Self {
        match edge {
            X11ResizeEdge::Bottom => ResizeEdge::BOTTOM,
            X11ResizeEdge::BottomLeft => ResizeEdge::BOTTOM_LEFT,
            X11ResizeEdge::BottomRight => ResizeEdge::BOTTOM_RIGHT,
            X11ResizeEdge::Left => ResizeEdge::LEFT,
            X11ResizeEdge::Right => ResizeEdge::RIGHT,
            X11ResizeEdge::Top => ResizeEdge::TOP,
            X11ResizeEdge::TopLeft => ResizeEdge::TOP_LEFT,
            X11ResizeEdge::TopRight => ResizeEdge::TOP_RIGHT,
        }
    }
}

/// Information about the resize operation.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct ResizeData {
    /// The edges the surface is being resized with.
    pub edges: ResizeEdge,
    /// The initial window location.
    pub initial_window_location: Point<i32, Logical>,
    /// The initial window size (geometry width and height).
    pub initial_window_size: Size<i32, Logical>,
}

/// State of the resize operation.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
pub enum ResizeState {
    /// The surface is not being resized.
    #[default]
    NotResizing,
    /// The surface is currently being resized.
    Resizing(ResizeData),
    /// The resize has finished, and the surface needs to ack the final configure.
    WaitingForFinalAck(ResizeData, Serial),
    /// The resize has finished, and the surface needs to commit its final state.
    WaitingForCommit(ResizeData),
}

pub struct PointerResizeSurfaceGrab<BackendData: Backend + 'static> {
    pub start_data: PointerGrabStartData<SeleneState<BackendData>>,
    pub window: WindowElement,
    pub edges: ResizeEdge,
    pub initial_window_location: Point<i32, Logical>,
    pub initial_window_size: Size<i32, Logical>,
    pub last_window_size: Size<i32, Logical>,
}

impl<BackendData: Backend> PointerGrab<SeleneState<BackendData>>
    for PointerResizeSurfaceGrab<BackendData>
{
    fn motion(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        // While the grab is active, no client has pointer focus
        handle.motion(data, None, event);

        // It is impossible to get `min_size` and `max_size` of dead toplevel, so we return early.
        if !self.window.alive() {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }

        let (mut dx, mut dy) = (event.location - self.start_data.location).into();

        let mut new_window_width = self.initial_window_size.w;
        let mut new_window_height = self.initial_window_size.h;

        let left_right = ResizeEdge::LEFT | ResizeEdge::RIGHT;
        let top_bottom = ResizeEdge::TOP | ResizeEdge::BOTTOM;

        if self.edges.intersects(left_right) {
            if self.edges.intersects(ResizeEdge::LEFT) {
                dx = -dx;
            }

            new_window_width = (self.initial_window_size.w as f64 + dx) as i32;
        }

        if self.edges.intersects(top_bottom) {
            if self.edges.intersects(ResizeEdge::TOP) {
                dy = -dy;
            }

            new_window_height = (self.initial_window_size.h as f64 + dy) as i32;
        }

        let (min_size, max_size) = if let Some(surface) = self.window.wl_surface() {
            with_states(&surface, |states| {
                let mut guard = states.cached_state.get::<SurfaceCachedState>();
                let data = guard.current();
                (data.min_size, data.max_size)
            })
        } else {
            ((0, 0).into(), (0, 0).into())
        };

        let min_width = min_size.w.max(1);
        let min_height = min_size.h.max(1);
        let max_width = if max_size.w == 0 {
            i32::MAX
        } else {
            max_size.w
        };
        let max_height = if max_size.h == 0 {
            i32::MAX
        } else {
            max_size.h
        };

        new_window_width = new_window_width.max(min_width).min(max_width);
        new_window_height = new_window_height.max(min_height).min(max_height);

        self.last_window_size = (new_window_width, new_window_height).into();

        match &self.window.0.underlying_surface() {
            WindowSurface::Wayland(xdg) => {
                xdg.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Resizing);
                    state.size = Some(self.last_window_size);
                });
                xdg.send_pending_configure();
            }
            #[cfg(feature = "xwayland")]
            WindowSurface::X11(x11) => {
                let location = data.space.element_location(&self.window).unwrap();
                x11.configure(Rectangle::new(location, self.last_window_size))
                    .unwrap();
            }
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            // No more buttons are pressed, release the grab.
            handle.unset_grab(self, data, event.serial, event.time, true);

            // If toplevel is dead, we can't resize it, so we return early.
            if !self.window.alive() {
                return;
            }

            match &self.window.0.underlying_surface() {
                WindowSurface::Wayland(xdg) => {
                    xdg.with_pending_state(|state| {
                        state.states.unset(xdg_toplevel::State::Resizing);
                        state.size = Some(self.last_window_size);
                    });
                    xdg.send_pending_configure();
                    if self.edges.intersects(ResizeEdge::TOP_LEFT) {
                        let geometry = self.window.geometry();
                        let mut location = data.space.element_location(&self.window).unwrap();

                        if self.edges.intersects(ResizeEdge::LEFT) {
                            location.x = self.initial_window_location.x
                                + (self.initial_window_size.w - geometry.size.w);
                        }
                        if self.edges.intersects(ResizeEdge::TOP) {
                            location.y = self.initial_window_location.y
                                + (self.initial_window_size.h - geometry.size.h);
                        }

                        data.space.map_element(self.window.clone(), location, true);
                    }

                    with_states(&self.window.wl_surface().unwrap(), |states| {
                        let mut data = states
                            .data_map
                            .get::<RefCell<SurfaceData>>()
                            .unwrap()
                            .borrow_mut();
                        if let ResizeState::Resizing(resize_data) = data.resize_state {
                            data.resize_state =
                                ResizeState::WaitingForFinalAck(resize_data, event.serial);
                        } else {
                            panic!("invalid resize state: {:?}", data.resize_state);
                        }
                    });
                }
                #[cfg(feature = "xwayland")]
                WindowSurface::X11(x11) => {
                    let mut location = data.space.element_location(&self.window).unwrap();
                    if self.edges.intersects(ResizeEdge::TOP_LEFT) {
                        // X11 geometry is the content, without our SSD header.
                        let content = x11.geometry().size;

                        if self.edges.intersects(ResizeEdge::LEFT) {
                            location.x = self.initial_window_location.x
                                + (self.initial_window_size.w - content.w);
                        }
                        if self.edges.intersects(ResizeEdge::TOP) {
                            location.y = self.initial_window_location.y
                                + (self.initial_window_size.h - content.h);
                        }

                        data.space.map_element(self.window.clone(), location, true);
                    }
                    x11.configure(Rectangle::new(location, self.last_window_size))
                        .unwrap();

                    let Some(surface) = self.window.wl_surface() else {
                        // X11 Window got unmapped, abort
                        return;
                    };
                    with_states(&surface, |states| {
                        let mut data = states
                            .data_map
                            .get::<RefCell<SurfaceData>>()
                            .unwrap()
                            .borrow_mut();
                        if let ResizeState::Resizing(resize_data) = data.resize_state {
                            data.resize_state = ResizeState::WaitingForCommit(resize_data);
                        } else {
                            panic!("invalid resize state: {:?}", data.resize_state);
                        }
                    });
                }
            }
        }
    }

    fn axis(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        details: AxisFrame,
    ) {
        handle.axis(data, details)
    }

    fn frame(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
    ) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut PointerInnerHandle<'_, SeleneState<BackendData>>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &PointerGrabStartData<SeleneState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut SeleneState<BackendData>) {}
}

pub struct TouchResizeSurfaceGrab<BackendData: Backend + 'static> {
    pub start_data: TouchGrabStartData<SeleneState<BackendData>>,
    pub window: WindowElement,
    pub edges: ResizeEdge,
    pub initial_window_location: Point<i32, Logical>,
    pub initial_window_size: Size<i32, Logical>,
    pub last_window_size: Size<i32, Logical>,
}

impl<BackendData: Backend> TouchGrab<SeleneState<BackendData>>
    for TouchResizeSurfaceGrab<BackendData>
{
    fn down(
        &mut self,
        _data: &mut SeleneState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        _focus: Option<(
            <SeleneState<BackendData> as smithay::input::SeatHandler>::TouchFocus,
            Point<f64, Logical>,
        )>,
        _event: &smithay::input::touch::DownEvent,
        _seq: Serial,
    ) {
    }

    fn up(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        event: &smithay::input::touch::UpEvent,
        _seq: Serial,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }
        handle.unset_grab(self, data);

        // If toplevel is dead, we can't resize it, so we return early.
        if !self.window.alive() {
            return;
        }

        match self.window.0.underlying_surface() {
            WindowSurface::Wayland(xdg) => {
                xdg.with_pending_state(|state| {
                    state.states.unset(xdg_toplevel::State::Resizing);
                    state.size = Some(self.last_window_size);
                });
                xdg.send_pending_configure();
                if self.edges.intersects(ResizeEdge::TOP_LEFT) {
                    let geometry = self.window.geometry();
                    let mut location = data.space.element_location(&self.window).unwrap();

                    if self.edges.intersects(ResizeEdge::LEFT) {
                        location.x = self.initial_window_location.x
                            + (self.initial_window_size.w - geometry.size.w);
                    }
                    if self.edges.intersects(ResizeEdge::TOP) {
                        location.y = self.initial_window_location.y
                            + (self.initial_window_size.h - geometry.size.h);
                    }

                    data.space.map_element(self.window.clone(), location, true);
                }

                with_states(&self.window.wl_surface().unwrap(), |states| {
                    let mut data = states
                        .data_map
                        .get::<RefCell<SurfaceData>>()
                        .unwrap()
                        .borrow_mut();
                    if let ResizeState::Resizing(resize_data) = data.resize_state {
                        data.resize_state =
                            ResizeState::WaitingForFinalAck(resize_data, event.serial);
                    } else {
                        panic!("invalid resize state: {:?}", data.resize_state);
                    }
                });
            }
            #[cfg(feature = "xwayland")]
            WindowSurface::X11(x11) => {
                let mut location = data.space.element_location(&self.window).unwrap();
                if self.edges.intersects(ResizeEdge::TOP_LEFT) {
                    // X11 geometry is the content, without our SSD header.
                    let content = x11.geometry().size;

                    if self.edges.intersects(ResizeEdge::LEFT) {
                        location.x = self.initial_window_location.x
                            + (self.initial_window_size.w - content.w);
                    }
                    if self.edges.intersects(ResizeEdge::TOP) {
                        location.y = self.initial_window_location.y
                            + (self.initial_window_size.h - content.h);
                    }

                    data.space.map_element(self.window.clone(), location, true);
                }
                x11.configure(Rectangle::new(location, self.last_window_size))
                    .unwrap();

                let Some(surface) = self.window.wl_surface() else {
                    // X11 Window got unmapped, abort
                    return;
                };
                with_states(&surface, |states| {
                    let mut data = states
                        .data_map
                        .get::<RefCell<SurfaceData>>()
                        .unwrap()
                        .borrow_mut();
                    if let ResizeState::Resizing(resize_data) = data.resize_state {
                        data.resize_state = ResizeState::WaitingForCommit(resize_data);
                    } else {
                        panic!("invalid resize state: {:?}", data.resize_state);
                    }
                });
            }
        }
    }

    fn motion(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        _focus: Option<(
            <SeleneState<BackendData> as smithay::input::SeatHandler>::TouchFocus,
            Point<f64, Logical>,
        )>,
        event: &smithay::input::touch::MotionEvent,
        _seq: Serial,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }

        // It is impossible to get `min_size` and `max_size` of dead toplevel, so we return early.
        if !self.window.alive() {
            handle.unset_grab(self, data);
            return;
        }

        let (mut dx, mut dy) = (event.location - self.start_data.location).into();

        let mut new_window_width = self.initial_window_size.w;
        let mut new_window_height = self.initial_window_size.h;

        let left_right = ResizeEdge::LEFT | ResizeEdge::RIGHT;
        let top_bottom = ResizeEdge::TOP | ResizeEdge::BOTTOM;

        if self.edges.intersects(left_right) {
            if self.edges.intersects(ResizeEdge::LEFT) {
                dx = -dx;
            }

            new_window_width = (self.initial_window_size.w as f64 + dx) as i32;
        }

        if self.edges.intersects(top_bottom) {
            if self.edges.intersects(ResizeEdge::TOP) {
                dy = -dy;
            }

            new_window_height = (self.initial_window_size.h as f64 + dy) as i32;
        }

        let (min_size, max_size) = if let Some(surface) = self.window.wl_surface() {
            with_states(&surface, |states| {
                let mut guard = states.cached_state.get::<SurfaceCachedState>();
                let data = guard.current();
                (data.min_size, data.max_size)
            })
        } else {
            ((0, 0).into(), (0, 0).into())
        };

        let min_width = min_size.w.max(1);
        let min_height = min_size.h.max(1);
        let max_width = if max_size.w == 0 {
            i32::MAX
        } else {
            max_size.w
        };
        let max_height = if max_size.h == 0 {
            i32::MAX
        } else {
            max_size.h
        };

        new_window_width = new_window_width.max(min_width).min(max_width);
        new_window_height = new_window_height.max(min_height).min(max_height);

        self.last_window_size = (new_window_width, new_window_height).into();

        match self.window.0.underlying_surface() {
            WindowSurface::Wayland(xdg) => {
                xdg.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Resizing);
                    state.size = Some(self.last_window_size);
                });
                xdg.send_pending_configure();
            }
            #[cfg(feature = "xwayland")]
            WindowSurface::X11(x11) => {
                let location = data.space.element_location(&self.window).unwrap();
                x11.configure(Rectangle::new(location, self.last_window_size))
                    .unwrap();
            }
        }
    }

    fn frame(
        &mut self,
        _data: &mut SeleneState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        _seq: Serial,
    ) {
    }

    fn cancel(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        seq: Serial,
    ) {
        handle.cancel(data, seq);
        handle.unset_grab(self, data);
    }

    fn shape(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        event: &smithay::input::touch::ShapeEvent,
        seq: Serial,
    ) {
        handle.shape(data, event, seq);
    }

    fn orientation(
        &mut self,
        data: &mut SeleneState<BackendData>,
        handle: &mut smithay::input::touch::TouchInnerHandle<'_, SeleneState<BackendData>>,
        event: &smithay::input::touch::OrientationEvent,
        seq: Serial,
    ) {
        handle.orientation(data, event, seq);
    }

    fn start_data(&self) -> &smithay::input::touch::GrabStartData<SeleneState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut SeleneState<BackendData>) {}
}
