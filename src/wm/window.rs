//! `WindowElement` wraps Smithay's `Window` and adds SSD geometry plus an IPC id.
//!
//! Wrapper na `Window` — dolicza wysokość paska SSD i trzyma
//! identyfikator okna używany przez IPC.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::{
        element::{
            memory::MemoryRenderBufferRenderElement,
            solid::SolidColorRenderElement,
            surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
            utils::RescaleRenderElement,
            AsRenderElements, Element, Id, Kind,
        },
        utils::CommitCounter,
        Color32F, ImportAll, ImportMem, Renderer, Texture,
    },
    desktop::{
        space::SpaceElement, utils::OutputPresentationFeedback, PopupManager, Window,
        WindowSurface, WindowSurfaceType,
    },
    input::{
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent,
            PointerTarget, RelativeMotionEvent,
        },
        touch::TouchTarget,
        Seat,
    },
    output::Output,
    reexports::{
        wayland_protocols::{
            wp::presentation_time::server::wp_presentation_feedback,
            xdg::shell::server::xdg_toplevel,
        },
        wayland_server::protocol::wl_surface::WlSurface,
    },
    render_elements,
    utils::{
        user_data::UserDataMap, IsAlive, Logical, Physical, Point, Rectangle, Scale, Serial, Size,
    },
    wayland::{
        compositor::{with_states, SurfaceData as WlSurfaceData},
        dmabuf::DmabufFeedback,
        seat::WaylandFocus,
        shell::xdg::XdgToplevelSurfaceData,
    },
};

use super::{
    rounded::{
        physical_radius, rounded_shaders, window_shadow_enabled, AsGlesRenderer, RoundedElement,
        RoundedSolidElement, WindowShadowElement,
    },
    ssd::HEADER_BAR_HEIGHT,
};

/// Slight darkening of windows without keyboard focus.
///
/// Delikatne przyciemnienie okien bez focusu klawiatury.
const INACTIVE_DIM: Color32F = Color32F::new(0.0, 0.0, 0.0, 0.16);
use crate::{
    state::{Backend, SeleneState},
    wm::focus::PointerFocusTarget,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub u64);

#[derive(Debug, Clone, PartialEq)]
pub struct WindowElement(pub Window);

#[derive(Debug, Clone)]
struct VeilCache {
    id: Id,
    commit: CommitCounter,
    size: Size<i32, Physical>,
    radius: i32,
}

#[derive(Debug, Clone)]
struct ShadowCache {
    id: Id,
    commit: CommitCounter,
    size: Size<i32, Physical>,
    radius: i32,
    active: bool,
}

#[derive(Debug, Default)]
struct OpenAnimState {
    armed: bool,
    started: Option<Instant>,
}

impl WindowElement {
    /// Arms the window open animation (`scale 0.94 -> 1.0`, `alpha 0 -> 1`, 140 ms).
    ///
    /// The clock starts on the first frame the window actually renders a non-empty
    /// surface so slow-starting apps still get the full smooth reveal.
    pub fn arm_open_animation(&self) {
        if !crate::wm::workspace::animations_enabled() {
            return;
        }
        self.user_data()
            .insert_if_missing(|| RefCell::new(OpenAnimState::default()));
        let mut st = self
            .user_data()
            .get::<RefCell<OpenAnimState>>()
            .unwrap()
            .borrow_mut();
        st.armed = true;
        st.started = None;
    }

    /// Starts the open animation immediately (used when restoring a minimized window).
    pub fn start_open_animation(&self) {
        if !crate::wm::workspace::animations_enabled() {
            return;
        }
        self.user_data()
            .insert_if_missing(|| RefCell::new(OpenAnimState::default()));
        let mut st = self
            .user_data()
            .get::<RefCell<OpenAnimState>>()
            .unwrap()
            .borrow_mut();
        st.armed = false;
        st.started = Some(Instant::now());
    }

    /// Evaluates `(scale, alpha)` for an active open animation (`None` when settled).
    pub fn open_animation_state(&self, now: Instant) -> Option<(f64, f32)> {
        let cell = self.user_data().get::<RefCell<OpenAnimState>>()?;
        let mut st = cell.borrow_mut();
        if st.armed {
            st.armed = false;
            st.started = Some(now);
        }
        let started = st.started?;
        let elapsed = now.saturating_duration_since(started);
        if elapsed >= crate::wm::workspace::WINDOW_ANIM_DURATION {
            st.started = None;
            return None;
        }
        let dur = crate::wm::workspace::WINDOW_ANIM_DURATION
            .as_secs_f64()
            .max(1e-6);
        let t = (elapsed.as_secs_f64() / dur).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - t).powi(3);
        let min_s = crate::wm::workspace::WINDOW_ANIM_MIN_SCALE;
        let scale = min_s + (1.0 - min_s) * eased;
        let alpha = eased.clamp(0.0, 1.0) as f32;
        Some((scale, alpha))
    }

    /// Whether this window currently has an armed or running open animation.
    pub fn is_open_animating(&self, now: Instant) -> bool {
        let Some(cell) = self.user_data().get::<RefCell<OpenAnimState>>() else {
            return false;
        };
        let st = cell.borrow();
        if st.armed {
            return !SpaceElement::bbox(&self.0).is_empty();
        }
        st.started
            .is_some_and(|s| now.saturating_duration_since(s) < crate::wm::workspace::WINDOW_ANIM_DURATION)
    }
    fn veil_id_and_commit(&self, size: Size<i32, Physical>, radius: i32) -> (Id, CommitCounter) {
        self.user_data().insert_if_missing(|| {
            RefCell::new(VeilCache {
                id: Id::new(),
                commit: CommitCounter::default(),
                size,
                radius,
            })
        });
        let mut cache = self
            .user_data()
            .get::<RefCell<VeilCache>>()
            .unwrap()
            .borrow_mut();
        if cache.size != size || cache.radius != radius {
            cache.size = size;
            cache.radius = radius;
            cache.commit.increment();
        }
        (cache.id.clone(), cache.commit)
    }

    fn shadow_id_and_commit(
        &self,
        size: Size<i32, Physical>,
        radius: i32,
        active: bool,
    ) -> (Id, CommitCounter) {
        self.user_data().insert_if_missing(|| {
            RefCell::new(ShadowCache {
                id: Id::new(),
                commit: CommitCounter::default(),
                size,
                radius,
                active,
            })
        });
        let mut cache = self
            .user_data()
            .get::<RefCell<ShadowCache>>()
            .unwrap()
            .borrow_mut();
        if cache.size != size || cache.radius != radius || cache.active != active {
            cache.size = size;
            cache.radius = radius;
            cache.active = active;
            cache.commit.increment();
        }
        (cache.id.clone(), cache.commit)
    }

    /// Stable window id used by IPC and focus handling.
    ///
    /// Stabilny identyfikator okna używany przez IPC i politykę focusu.
    pub fn id(&self) -> Option<WindowId> {
        self.user_data().get::<WindowId>().copied()
    }

    pub fn set_id(&self, id: WindowId) {
        self.user_data().insert_if_missing(|| id);
    }

    /// Whether this window currently has keyboard focus (drives the dim veil).
    ///
    /// Czy okno ma teraz focus klawiatury (steruje zasłoną przyciemniającą).
    pub fn is_active(&self) -> bool {
        self.user_data()
            .get::<Cell<bool>>()
            .map(Cell::get)
            .unwrap_or(false)
    }

    pub fn set_active(&self, active: bool) {
        self.user_data().insert_if_missing(|| Cell::new(false));
        if let Some(cell) = self.user_data().get::<Cell<bool>>() {
            cell.set(active);
        }
    }

    fn maximized_flag(&self) -> &Cell<u8> {
        self.user_data().insert_if_missing(|| Cell::new(0u8));
        self.user_data().get::<Cell<u8>>().unwrap()
    }

    /// Whether the compositor last asked this window to be maximized.
    ///
    /// Czy kompozytor ostatnio ustawił to okno jako zmaksymalizowane.
    pub fn is_maximized(&self) -> bool {
        self.maximized_flag().get() != 0
    }

    /// Whether this window is currently fullscreen (Wayland xdg-toplevel or X11/XWayland).
    ///
    /// Czy okno jest w trybie pełnego ekranu (zarówno Wayland, jak i X11/XWayland).
    pub fn is_fullscreen_surface(&self) -> bool {
        if let Some(toplevel) = self.0.toplevel() {
            if toplevel
                .current_state()
                .states
                .contains(xdg_toplevel::State::Fullscreen)
            {
                return true;
            }
        }
        #[cfg(feature = "xwayland")]
        if let Some(surface) = self.0.x11_surface() {
            if surface.is_fullscreen() {
                return true;
            }
        }
        false
    }

    /// Whether this window is maximized or fullscreen (Wayland or X11/XWayland).
    ///
    /// Czy okno jest zmaksymalizowane lub pełnoekranowe (Wayland oraz X11/XWayland).
    /// Bez sprawdzania `x11_surface()` gry przez XWayland (Steam/Proton/Wine)
    /// dostawały zaokrąglone rogi i cień shaderem, co całkowicie blokowało DRM Direct Scanout.
    pub fn is_maximized_or_fullscreen(&self) -> bool {
        if self.is_maximized() || self.is_fullscreen_surface() {
            return true;
        }
        if let Some(toplevel) = self.0.toplevel() {
            let states = toplevel.current_state().states;
            if states.contains(xdg_toplevel::State::Maximized)
                || states.contains(xdg_toplevel::State::Fullscreen)
            {
                return true;
            }
        }
        #[cfg(feature = "xwayland")]
        if let Some(surface) = self.0.x11_surface() {
            if surface.is_maximized() || surface.is_fullscreen() {
                return true;
            }
        }
        false
    }

    pub fn set_maximized(&self, maximized: bool) {
        self.maximized_flag().set(u8::from(maximized));
    }

    fn restore_geometry_cell(&self) -> &Cell<Option<Rectangle<i32, Logical>>> {
        self.user_data()
            .insert_if_missing(|| Cell::new(None::<Rectangle<i32, Logical>>));
        self.user_data()
            .get::<Cell<Option<Rectangle<i32, Logical>>>>()
            .unwrap()
    }

    /// Geometry to restore when the window leaves maximize/fullscreen.
    ///
    /// Geometria do przywrócenia po wyjściu z maksymalizacji lub pełnego ekranu.
    pub fn store_restore_geometry(&self, geometry: Rectangle<i32, Logical>) {
        self.restore_geometry_cell().set(Some(geometry));
    }

    pub fn restore_geometry(&self) -> Option<Rectangle<i32, Logical>> {
        self.restore_geometry_cell().get()
    }

    pub fn take_restore_geometry(&self) -> Option<Rectangle<i32, Logical>> {
        self.restore_geometry_cell().replace(None)
    }

    /// Window title from the last xdg-toplevel configure (for IPC/panels).
    ///
    /// Tytuł okna z ostatniej konfiguracji xdg-toplevel (dla IPC/paneli).
    pub fn title(&self) -> Option<String> {
        #[cfg(feature = "xwayland")]
        if let Some(surface) = self.0.x11_surface() {
            let title = surface.title();
            return (!title.is_empty()).then_some(title);
        }
        let surface = self.wl_surface()?;
        with_states(surface.as_ref(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().unwrap().title.clone())
        })
    }

    /// `app_id` from the last xdg-toplevel configure (for IPC/panels).
    ///
    /// `app_id` z ostatniej konfiguracji xdg-toplevel (dla IPC/paneli).
    pub fn app_id(&self) -> Option<String> {
        #[cfg(feature = "xwayland")]
        if let Some(surface) = self.0.x11_surface() {
            let class = surface.class();
            let instance = surface.instance();
            let id = if class.is_empty() { instance } else { class };
            return (!id.is_empty()).then_some(id);
        }
        let surface = self.wl_surface()?;
        with_states(surface.as_ref(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().unwrap().app_id.clone())
        })
    }
    pub fn surface_under(
        &self,
        location: Point<f64, Logical>,
        window_type: WindowSurfaceType,
    ) -> Option<(PointerFocusTarget, Point<i32, Logical>)> {
        let state = self.decoration_state();
        if state.is_ssd && location.y < HEADER_BAR_HEIGHT as f64 {
            return Some((PointerFocusTarget::SSD(SSD(self.clone())), Point::default()));
        }
        let offset = if state.is_ssd {
            Point::from((0, HEADER_BAR_HEIGHT))
        } else {
            Point::default()
        };

        let surface_under = self
            .0
            .surface_under(location - offset.to_f64(), window_type);
        let (under, loc) = match self.0.underlying_surface() {
            WindowSurface::Wayland(_) => {
                surface_under.map(|(surface, loc)| (PointerFocusTarget::WlSurface(surface), loc))
            }
            #[cfg(feature = "xwayland")]
            WindowSurface::X11(s) => {
                surface_under.map(|(_, loc)| (PointerFocusTarget::X11Surface(s.clone()), loc))
            }
        }?;
        Some((under, loc + offset))
    }

    pub fn with_surfaces<F>(&self, processor: F)
    where
        F: FnMut(&WlSurface, &WlSurfaceData),
    {
        self.0.with_surfaces(processor);
    }

    pub fn send_frame<T, F>(
        &self,
        output: &Output,
        time: T,
        throttle: Option<Duration>,
        primary_scan_out_output: F,
    ) where
        T: Into<Duration>,
        F: FnMut(&WlSurface, &WlSurfaceData) -> Option<Output> + Copy,
    {
        self.0
            .send_frame(output, time, throttle, primary_scan_out_output)
    }

    pub fn send_dmabuf_feedback<'a, P, F>(
        &self,
        output: &Output,
        primary_scan_out_output: P,
        select_dmabuf_feedback: F,
    ) where
        P: FnMut(&WlSurface, &WlSurfaceData) -> Option<Output> + Copy,
        F: Fn(&WlSurface, &WlSurfaceData) -> &'a DmabufFeedback + Copy,
    {
        self.0
            .send_dmabuf_feedback(output, primary_scan_out_output, select_dmabuf_feedback)
    }

    pub fn take_presentation_feedback<F1, F2>(
        &self,
        output_feedback: &mut OutputPresentationFeedback,
        primary_scan_out_output: F1,
        presentation_feedback_flags: F2,
    ) where
        F1: FnMut(&WlSurface, &WlSurfaceData) -> Option<Output> + Copy,
        F2: FnMut(&WlSurface, &WlSurfaceData) -> wp_presentation_feedback::Kind + Copy,
    {
        self.0.take_presentation_feedback(
            output_feedback,
            primary_scan_out_output,
            presentation_feedback_flags,
        )
    }

    #[cfg(feature = "xwayland")]
    #[inline]
    pub fn is_x11(&self) -> bool {
        self.0.is_x11()
    }

    #[inline]
    pub fn is_wayland(&self) -> bool {
        self.0.is_wayland()
    }

    #[inline]
    pub fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        self.0.wl_surface()
    }

    #[inline]
    pub fn user_data(&self) -> &UserDataMap {
        self.0.user_data()
    }
}

impl IsAlive for WindowElement {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SSD(WindowElement);

impl IsAlive for SSD {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

impl WaylandFocus for SSD {
    #[inline]
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        self.0.wl_surface()
    }
}

impl<BackendData: Backend> PointerTarget<SeleneState<BackendData>> for SSD {
    fn enter(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        event: &MotionEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_enter(event.location);
        }
    }
    fn motion(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        event: &MotionEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_enter(event.location);
        }
    }
    fn relative_motion(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &RelativeMotionEvent,
    ) {
    }
    fn button(
        &self,
        seat: &Seat<SeleneState<BackendData>>,
        data: &mut SeleneState<BackendData>,
        event: &ButtonEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.clicked(seat, data, &self.0, event.serial);
        }
    }
    fn axis(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _frame: AxisFrame,
    ) {
    }
    fn frame(&self, _seat: &Seat<SeleneState<BackendData>>, _data: &mut SeleneState<BackendData>) {}
    fn leave(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _serial: Serial,
        _time: u32,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_leave();
        }
    }
    fn gesture_swipe_begin(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &GestureSwipeBeginEvent,
    ) {
    }
    fn gesture_swipe_update(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &GestureSwipeUpdateEvent,
    ) {
    }
    fn gesture_swipe_end(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &GestureSwipeEndEvent,
    ) {
    }
    fn gesture_pinch_begin(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &GesturePinchBeginEvent,
    ) {
    }
    fn gesture_pinch_update(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &GesturePinchUpdateEvent,
    ) {
    }
    fn gesture_pinch_end(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &GesturePinchEndEvent,
    ) {
    }
    fn gesture_hold_begin(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &GestureHoldBeginEvent,
    ) {
    }
    fn gesture_hold_end(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &GestureHoldEndEvent,
    ) {
    }
}

impl<BackendData: Backend> TouchTarget<SeleneState<BackendData>> for SSD {
    fn down(
        &self,
        seat: &Seat<SeleneState<BackendData>>,
        data: &mut SeleneState<BackendData>,
        event: &smithay::input::touch::DownEvent,
        _seq: Serial,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_enter(event.location);
            state
                .header_bar
                .touch_down(seat, data, &self.0, event.serial);
        }
    }

    fn up(
        &self,
        seat: &Seat<SeleneState<BackendData>>,
        data: &mut SeleneState<BackendData>,
        event: &smithay::input::touch::UpEvent,
        _seq: Serial,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.touch_up(seat, data, &self.0, event.serial);
        }
    }

    fn motion(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        event: &smithay::input::touch::MotionEvent,
        _seq: Serial,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_enter(event.location);
        }
    }

    fn frame(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _seq: Serial,
    ) {
    }

    fn cancel(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _seq: Serial,
    ) {
    }

    fn shape(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &smithay::input::touch::ShapeEvent,
        _seq: Serial,
    ) {
    }

    fn orientation(
        &self,
        _seat: &Seat<SeleneState<BackendData>>,
        _data: &mut SeleneState<BackendData>,
        _event: &smithay::input::touch::OrientationEvent,
        _seq: Serial,
    ) {
    }
}

impl SpaceElement for WindowElement {
    fn geometry(&self) -> Rectangle<i32, Logical> {
        let mut geo = SpaceElement::geometry(&self.0);
        let is_ssd = self.decoration_state().is_ssd;
        if is_ssd {
            geo.size.h += HEADER_BAR_HEIGHT;
        }
        geo
    }
    fn bbox(&self) -> Rectangle<i32, Logical> {
        let mut bbox = SpaceElement::bbox(&self.0);
        let is_ssd = self.decoration_state().is_ssd;
        if is_ssd {
            bbox.size.h += HEADER_BAR_HEIGHT;
        }
        bbox
    }
    fn is_in_input_region(&self, point: &Point<f64, Logical>) -> bool {
        let is_ssd = self.decoration_state().is_ssd;
        if is_ssd {
            point.y < HEADER_BAR_HEIGHT as f64
                || SpaceElement::is_in_input_region(
                    &self.0,
                    &(*point - Point::from((0.0, HEADER_BAR_HEIGHT as f64))),
                )
        } else {
            SpaceElement::is_in_input_region(&self.0, point)
        }
    }
    fn z_index(&self) -> u8 {
        SpaceElement::z_index(&self.0)
    }

    fn set_activate(&self, activated: bool) {
        SpaceElement::set_activate(&self.0, activated);
    }
    fn output_enter(&self, output: &Output, overlap: Rectangle<i32, Logical>) {
        SpaceElement::output_enter(&self.0, output, overlap);
    }
    fn output_leave(&self, output: &Output) {
        SpaceElement::output_leave(&self.0, output);
    }
    #[profiling::function]
    fn refresh(&self) {
        SpaceElement::refresh(&self.0);
    }
}

render_elements!(
    pub WindowInnerRenderElement<R> where R: ImportAll + ImportMem + AsGlesRenderer;
    Window=WaylandSurfaceRenderElement<R>,
    Rounded=RoundedElement<WaylandSurfaceRenderElement<R>>,
    Decoration=SolidColorRenderElement,
    RoundedDecoration=RoundedElement<SolidColorRenderElement>,
    RoundedSolid=RoundedSolidElement,
    Shadow=WindowShadowElement,
    Header=MemoryRenderBufferRenderElement<R>,
    RoundedHeader=RoundedElement<MemoryRenderBufferRenderElement<R>>,
);

impl<R: Renderer> std::fmt::Debug for WindowInnerRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window(arg0) => f.debug_tuple("Window").field(arg0).finish(),
            Self::Rounded(arg0) => f.debug_tuple("Rounded").field(arg0).finish(),
            Self::Decoration(arg0) => f.debug_tuple("Decoration").field(arg0).finish(),
            Self::RoundedDecoration(arg0) => {
                f.debug_tuple("RoundedDecoration").field(arg0).finish()
            }
            Self::RoundedSolid(arg0) => f.debug_tuple("RoundedSolid").field(arg0).finish(),
            Self::Shadow(arg0) => f.debug_tuple("Shadow").field(arg0).finish(),
            Self::Header(arg0) => f.debug_tuple("Header").field(arg0).finish(),
            Self::RoundedHeader(arg0) => f.debug_tuple("RoundedHeader").field(arg0).finish(),
            Self::_GenericCatcher(arg0) => f.debug_tuple("_GenericCatcher").field(arg0).finish(),
        }
    }
}

render_elements!(
    pub WindowRenderElement<R> where R: ImportAll + ImportMem + AsGlesRenderer;
    Inner=WindowInnerRenderElement<R>,
    Scaled=RescaleRenderElement<WindowInnerRenderElement<R>>,
);

impl<R: Renderer> std::fmt::Debug for WindowRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inner(arg0) => f.debug_tuple("Inner").field(arg0).finish(),
            Self::Scaled(arg0) => f.debug_tuple("Scaled").field(arg0).finish(),
            Self::_GenericCatcher(arg0) => f.debug_tuple("_GenericCatcher").field(arg0).finish(),
        }
    }
}

impl<R> AsRenderElements<R> for WindowElement
where
    R: Renderer + ImportAll + ImportMem + AsGlesRenderer,
    R::TextureId: Send + Clone + Texture + 'static,
{
    type RenderElement = WindowRenderElement<R>;

    fn render_elements<C: From<Self::RenderElement>>(
        &self,
        renderer: &mut R,
        mut location: Point<i32, Physical>,
        scale: Scale<f64>,
        alpha: f32,
    ) -> Vec<C> {
        let window_bbox = SpaceElement::bbox(&self.0);
        if window_bbox.is_empty() {
            return Vec::new();
        }
        let window_geo = SpaceElement::geometry(&self.0);
        let mut decoration = self.decoration_state();
        let is_ssd = decoration.is_ssd;

        let is_fullscreen = self.is_fullscreen_surface();
        let maximized = self.is_maximized_or_fullscreen();
        // A CSD window with shadow margins already defines its own shape; our
        // clip would shave the client's corners and shadow.
        //
        // Okno CSD z marginesem cienia samo definiuje kształt; nasz clip obciąłby
        // zaokrąglenia i cień klienta.
        let shadowed = !is_ssd && window_bbox != Rectangle::new(window_geo.loc, window_geo.size);

        let outer = if is_ssd {
            Rectangle::new(
                location,
                Size::<i32, Logical>::from((
                    window_geo.size.w,
                    window_geo.size.h + HEADER_BAR_HEIGHT,
                ))
                .to_physical_precise_round(scale),
            )
        } else {
            Rectangle::new(
                location + window_bbox.loc.to_physical_precise_round(scale),
                window_bbox.size.to_physical_precise_round(scale),
            )
        };
        let radius = if maximized || shadowed {
            0
        } else {
            physical_radius(scale)
        };

        let active = self.is_active();
        let shaders = if radius > 0 || !active {
            rounded_shaders(renderer)
        } else {
            None
        };
        let tex_program = shaders.as_ref().map(|s| s.tex.clone());

        let open_anim = self.open_animation_state(Instant::now());
        let (anim_scale, eff_alpha) = match open_anim {
            Some((s, a)) => (Some(s), (alpha * a).clamp(0.0, 1.0)),
            None => (None, alpha),
        };

        let Some(root) = self.0.wl_surface() else {
            return Vec::new();
        };
        let root = root.as_ref();
        let mut elements: Vec<WindowInnerRenderElement<R>> = Vec::new();

        // Popups (context menus) keep their square shape and are never clipped.
        //
        // Popupy (menu kontekstowe) zachowują prostokątny kształt i nie są cięte.
        for (popup, popup_offset) in PopupManager::popups_for_surface(root) {
            let offset = (self.0.geometry().loc + popup_offset - popup.geometry().loc)
                .to_physical_precise_round(scale);
            elements.extend(
                render_elements_from_surface_tree::<R, WaylandSurfaceRenderElement<R>>(
                    renderer,
                    popup.wl_surface(),
                    location + offset,
                    scale,
                    eff_alpha,
                    Kind::Unspecified,
                )
                .into_iter()
                .map(WindowInnerRenderElement::Window),
            );
        }

        if is_ssd {
            let width = window_geo.size.w;
            decoration.header_bar.redraw(width as u32);
            let title = self.title().unwrap_or_default();
            if let Some(buffer) = decoration.header_buffer(&title, scale.x) {
                if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    location.to_f64(),
                    &buffer,
                    Some(eff_alpha),
                    None,
                    Some(Size::from((width, HEADER_BAR_HEIGHT))),
                    Kind::Unspecified,
                ) {
                    elements.push(if radius > 0 {
                        let geo = element.geometry(scale);
                        WindowInnerRenderElement::RoundedHeader(RoundedElement::with_shader(
                            element,
                            outer,
                            geo,
                            radius,
                            tex_program.clone(),
                        ))
                    } else {
                        WindowInnerRenderElement::Header(element)
                    });
                }
            }
            location.y += (scale.y * f64::from(HEADER_BAR_HEIGHT)) as i32;
        }

        // Dla okien pełnoekranowych oznaczamy powierzchnię jako `ScanoutCandidate`,
        // żeby `DrmCompositor` mógł użyć Direct Scanout (0 dodatkowych kopii GPU).
        let surface_kind = if is_fullscreen && radius == 0 && anim_scale.is_none() {
            Kind::ScanoutCandidate
        } else {
            Kind::Unspecified
        };
        let content = render_elements_from_surface_tree::<R, WaylandSurfaceRenderElement<R>>(
            renderer,
            root,
            location,
            scale,
            eff_alpha,
            surface_kind,
        );
        elements.extend(content.into_iter().map(|element| {
            if radius > 0 {
                let geo = element.geometry(scale);
                WindowInnerRenderElement::Rounded(RoundedElement::with_shader(
                    element,
                    outer,
                    geo,
                    radius,
                    tex_program.clone(),
                ))
            } else {
                WindowInnerRenderElement::Window(element)
            }
        }));

        // Soft analytical drop shadow sits at the very end (behind the window
        // content and SSD header, above windows beneath and the wallpaper).
        if radius > 0 && window_shadow_enabled() {
            if let Some(ref shaders) = shaders {
                let (shadow_id, shadow_commit) =
                    self.shadow_id_and_commit(outer.size, radius, active);
                elements.push(WindowInnerRenderElement::Shadow(
                    WindowShadowElement::new(
                        shadow_id,
                        shadow_commit,
                        outer,
                        radius,
                        scale,
                        active,
                        shaders.shadow.clone(),
                    )
                    .with_alpha(eff_alpha),
                ));
            }
        }

        // Inactive windows get a translucent veil. It goes first in this window's
        // list, so it sits above the window itself but below windows above it.
        //
        // Nieaktywne okna dostają półprzezroczystą zasłonę. Trafia na początek
        // listy tego okna, więc leży nad samym oknem, ale pod oknami wyżej.
        if !active {
            // CSD windows carry shadow margins in their bbox; dim only the
            // visible window geometry so inactive windows don't get a dark halo.
            //
            // Okna CSD mają w bbox marginesy cienia; przyciemniamy tylko
            // widoczną geometrię, żeby nieaktywne okna nie dostały ciemnej aureoli.
            let veil_outer = if is_ssd {
                outer
            } else {
                Rectangle::new(
                    location + window_geo.loc.to_physical_precise_round(scale),
                    window_geo.size.to_physical_precise_round(scale),
                )
            };
            let veil_radius = if maximized { 0 } else { physical_radius(scale) };
            let (veil_id, veil_commit) = self.veil_id_and_commit(veil_outer.size, veil_radius);
            let dim = Color32F::new(
                INACTIVE_DIM.r(),
                INACTIVE_DIM.g(),
                INACTIVE_DIM.b(),
                INACTIVE_DIM.a() * eff_alpha,
            );
            let veil = if veil_radius > 0 {
                if let Some(ref shaders) = shaders {
                    WindowInnerRenderElement::RoundedSolid(RoundedSolidElement::new(
                        veil_id,
                        veil_commit,
                        veil_outer,
                        dim,
                        veil_radius,
                        shaders.solid.clone(),
                    ))
                } else {
                    let solid = SolidColorRenderElement::new(
                        veil_id,
                        veil_outer,
                        veil_commit,
                        dim,
                        Kind::Unspecified,
                    );
                    WindowInnerRenderElement::RoundedDecoration(RoundedElement::new(
                        solid,
                        veil_outer,
                        veil_radius,
                    ))
                }
            } else {
                WindowInnerRenderElement::Decoration(SolidColorRenderElement::new(
                    veil_id,
                    veil_outer,
                    veil_commit,
                    dim,
                    Kind::Unspecified,
                ))
            };
            elements.insert(0, veil);
        }

        if let Some(win_scale) = anim_scale {
            let origin = Point::from((
                outer.loc.x + outer.size.w / 2,
                outer.loc.y + outer.size.h / 2,
            ));
            elements
                .into_iter()
                .map(|el| {
                    C::from(WindowRenderElement::Scaled(
                        RescaleRenderElement::from_element(el, origin, win_scale),
                    ))
                })
                .collect()
        } else {
            elements
                .into_iter()
                .map(|el| C::from(WindowRenderElement::Inner(el)))
                .collect()
        }
    }
}
