//! `WindowElement` wraps Smithay's `Window` and adds SSD geometry plus an IPC id.
//!
//! Wrapper na `Window` — dolicza wysokość paska SSD i trzyma
//! identyfikator okna używany przez IPC.

use std::{borrow::Cow, time::Duration};

use smithay::{
    backend::renderer::{
        element::{
            solid::SolidColorRenderElement,
            surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
            AsRenderElements, Kind,
        },
        ImportAll, ImportMem, Renderer, Texture,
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
    rounded::{physical_radius, RoundedElement},
    ssd::HEADER_BAR_HEIGHT,
};
use crate::{
    state::{Backend, SeleneState},
    wm::focus::PointerFocusTarget,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub u64);

#[derive(Debug, Clone, PartialEq)]
pub struct WindowElement(pub Window);

impl WindowElement {
    /// Stable window id used by IPC and focus handling.
    ///
    /// Stabilny identyfikator okna używany przez IPC i politykę focusu.
    pub fn id(&self) -> Option<WindowId> {
        self.user_data().get::<WindowId>().copied()
    }

    pub fn set_id(&self, id: WindowId) {
        self.user_data().insert_if_missing(|| id);
    }

    /// Window title from the last xdg-toplevel configure (for IPC/panels).
    ///
    /// Tytuł okna z ostatniej konfiguracji xdg-toplevel (dla IPC/paneli).
    pub fn title(&self) -> Option<String> {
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
        if self.decoration_state().is_ssd {
            geo.size.h += HEADER_BAR_HEIGHT;
        }
        geo
    }
    fn bbox(&self) -> Rectangle<i32, Logical> {
        let mut bbox = SpaceElement::bbox(&self.0);
        if self.decoration_state().is_ssd {
            bbox.size.h += HEADER_BAR_HEIGHT;
        }
        bbox
    }
    fn is_in_input_region(&self, point: &Point<f64, Logical>) -> bool {
        if self.decoration_state().is_ssd {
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
    pub WindowRenderElement<R> where R: ImportAll + ImportMem;
    Window=WaylandSurfaceRenderElement<R>,
    Rounded=RoundedElement<WaylandSurfaceRenderElement<R>>,
    Decoration=SolidColorRenderElement,
    RoundedDecoration=RoundedElement<SolidColorRenderElement>,
);

impl<R: Renderer> std::fmt::Debug for WindowRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window(arg0) => f.debug_tuple("Window").field(arg0).finish(),
            Self::Rounded(arg0) => f.debug_tuple("Rounded").field(arg0).finish(),
            Self::Decoration(arg0) => f.debug_tuple("Decoration").field(arg0).finish(),
            Self::RoundedDecoration(arg0) => {
                f.debug_tuple("RoundedDecoration").field(arg0).finish()
            }
            Self::_GenericCatcher(arg0) => f.debug_tuple("_GenericCatcher").field(arg0).finish(),
        }
    }
}

impl<R> AsRenderElements<R> for WindowElement
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + 'static,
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

        let maximized = self
            .0
            .toplevel()
            .map(|toplevel| {
                let states = toplevel.current_state().states;
                states.contains(xdg_toplevel::State::Maximized)
                    || states.contains(xdg_toplevel::State::Fullscreen)
            })
            .unwrap_or(false);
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

        let Some(root) = self.0.wl_surface() else {
            return Vec::new();
        };
        let root = root.as_ref();
        let mut elements: Vec<WindowRenderElement<R>> = Vec::new();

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
                    alpha,
                    Kind::Unspecified,
                )
                .into_iter()
                .map(WindowRenderElement::Window),
            );
        }

        if is_ssd {
            let width = window_geo.size.w;
            decoration.header_bar.redraw(width as u32);
            let header_elements = AsRenderElements::<R>::render_elements::<SolidColorRenderElement>(
                &decoration.header_bar,
                renderer,
                location,
                scale,
                alpha,
            );
            elements.extend(header_elements.into_iter().map(|element| {
                if radius > 0 {
                    WindowRenderElement::RoundedDecoration(RoundedElement::new(
                        element, outer, radius,
                    ))
                } else {
                    WindowRenderElement::Decoration(element)
                }
            }));
            location.y += (scale.y * HEADER_BAR_HEIGHT as f64) as i32;
        }

        let content = render_elements_from_surface_tree::<R, WaylandSurfaceRenderElement<R>>(
            renderer,
            root,
            location,
            scale,
            alpha,
            Kind::Unspecified,
        );
        elements.extend(content.into_iter().map(|element| {
            if radius > 0 {
                WindowRenderElement::Rounded(RoundedElement::new(element, outer, radius))
            } else {
                WindowRenderElement::Window(element)
            }
        }));

        elements.into_iter().map(C::from).collect()
    }
}
