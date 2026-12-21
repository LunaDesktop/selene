//! Server-side title bar and window buttons.
//!
//! Pasek tytułu SSD i przyciski okna. Pasek jest rysowany tym samym widgetem
//! `libluna_widgets::HeaderBar`, którego używają aplikacje Luny, a gotowy obraz
//! trafia do kompozytora jako teksturę. Styl wynika z motywu i `window.conf`
//! (`DecorationsPreference`), więc zmiana działa bez wylogowania.
//!
//! The title bar is rendered with the same `libluna_widgets::HeaderBar` used by
//! Luna apps and uploaded as a texture. The style comes from the theme and
//! `window.conf`, so changing it applies without logging out.

use std::cell::{RefCell, RefMut};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use libluna_core::{DecorationsStyle, Rect as UiRect, Theme, ThemeSettings};
use libluna_render::{Scene, SoftwareRenderer};
use libluna_widgets::{
    ControlsSide, HeaderBar as WidgetHeaderBar, PaintCtx, TitleAlign, WindowControl,
};
use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    desktop::WindowSurface,
    input::Seat,
    utils::{Logical, Point, Serial, Transform},
    wayland::shell::xdg::XdgShellHandler,
};

use crate::state::{Backend, SeleneState};

use super::WindowElement;

pub const HEADER_BAR_HEIGHT: i32 = 40;
const BUTTON_WIDTH: u32 = 32;

pub struct WindowState {
    pub is_ssd: bool,
    pub header_bar: HeaderBar,
    /// Gotowa tekstura paska (unieważniana zmianą szerokości/tytułu/hoveru/stylu).
    pub title_cache: Option<TitleCache>,
}

pub struct TitleCache {
    key: u64,
    buffer: MemoryRenderBuffer,
}

#[derive(Debug, Clone)]
pub struct HeaderBar {
    pub pointer_loc: Option<Point<f64, Logical>>,
    pub width: u32,
}

impl HeaderBar {
    pub fn pointer_enter(&mut self, loc: Point<f64, Logical>) {
        self.pointer_loc = Some(loc);
    }

    pub fn pointer_leave(&mut self) {
        self.pointer_loc = None;
    }

    /// Przycisk pod kursorem (do podświetlenia i testów).
    pub fn hovered_control(&self) -> Option<WindowControl> {
        let loc = self.pointer_loc?;
        if loc.y < 0.0 || loc.y >= f64::from(HEADER_BAR_HEIGHT) {
            return None;
        }
        let right = f64::from(self.width);
        if loc.x >= right - f64::from(BUTTON_WIDTH) {
            Some(WindowControl::Close)
        } else if loc.x >= right - f64::from(BUTTON_WIDTH * 2) {
            Some(WindowControl::Maximize)
        } else if loc.x >= right - f64::from(BUTTON_WIDTH * 3) {
            Some(WindowControl::Minimize)
        } else {
            None
        }
    }

    pub fn clicked<BackendData: Backend>(
        &mut self,
        seat: &Seat<SeleneState<BackendData>>,
        state: &mut SeleneState<BackendData>,
        window: &WindowElement,
        serial: Serial,
    ) {
        match self.pointer_loc.as_ref() {
            Some(loc) if loc.x >= f64::from(self.width - BUTTON_WIDTH) => {
                match window.0.underlying_surface() {
                    WindowSurface::Wayland(w) => w.send_close(),
                    #[cfg(feature = "xwayland")]
                    WindowSurface::X11(w) => {
                        let _ = w.close();
                    }
                };
            }
            Some(loc) if loc.x >= f64::from(self.width - BUTTON_WIDTH * 2) => {
                match window.0.underlying_surface() {
                    WindowSurface::Wayland(w) => {
                        // Odroczone: `maximize_request` pyta o geometrię okna
                        // (`SpaceElement`), a to znów sięga po `decoration_state()`.
                        // Wywołanie wprost kończyło się paniką „RefCell already
                        // borrowed”, bo trzymaliśmy `RefMut` tego samego stanu.
                        let toplevel = w.clone();
                        state
                            .handle
                            .insert_idle(move |data| data.maximize_request(toplevel));
                    }
                    #[cfg(feature = "xwayland")]
                    WindowSurface::X11(w) => {
                        let surface = w.clone();
                        state
                            .handle
                            .insert_idle(move |data| data.maximize_request_x11(&surface));
                    }
                };
            }
            Some(loc) if loc.x >= f64::from(self.width - BUTTON_WIDTH * 3) => {
                // Jak wyżej: minimalizacja usuwa okno z `Space`, co pyta o geometrię.
                let window = window.clone();
                state.handle.insert_idle(move |data| {
                    crate::handlers::foreign_toplevel::minimize_window(data, &window)
                });
            }
            Some(_) => match window.0.underlying_surface() {
                WindowSurface::Wayland(w) => {
                    let seat = seat.clone();
                    let toplevel = w.clone();
                    state
                        .handle
                        .insert_idle(move |data| data.move_request_xdg(&toplevel, &seat, serial));
                }
                #[cfg(feature = "xwayland")]
                WindowSurface::X11(w) => {
                    let window = w.clone();
                    state
                        .handle
                        .insert_idle(move |data| data.move_request_x11(&window));
                }
            },
            _ => {}
        };
    }

    pub fn touch_down<BackendData: Backend>(
        &mut self,
        seat: &Seat<SeleneState<BackendData>>,
        state: &mut SeleneState<BackendData>,
        window: &WindowElement,
        serial: Serial,
    ) {
        match self.pointer_loc.as_ref() {
            Some(loc)
                if loc.x
                    >= f64::from(self.width.saturating_sub(BUTTON_WIDTH.saturating_mul(3))) => {}
            Some(_) => match window.0.underlying_surface() {
                WindowSurface::Wayland(w) => {
                    let seat = seat.clone();
                    let toplevel = w.clone();
                    state
                        .handle
                        .insert_idle(move |data| data.move_request_xdg(&toplevel, &seat, serial));
                }
                #[cfg(feature = "xwayland")]
                WindowSurface::X11(w) => {
                    let window = w.clone();
                    state
                        .handle
                        .insert_idle(move |data| data.move_request_x11(&window));
                }
            },
            _ => {}
        };
    }

    pub fn touch_up<BackendData: Backend>(
        &mut self,
        _seat: &Seat<SeleneState<BackendData>>,
        state: &mut SeleneState<BackendData>,
        window: &WindowElement,
        _serial: Serial,
    ) {
        match self.pointer_loc.as_ref() {
            Some(loc) if loc.x >= f64::from(self.width - BUTTON_WIDTH) => {
                match window.0.underlying_surface() {
                    WindowSurface::Wayland(w) => w.send_close(),
                    #[cfg(feature = "xwayland")]
                    WindowSurface::X11(w) => {
                        let _ = w.close();
                    }
                };
            }
            Some(loc) if loc.x >= f64::from(self.width - BUTTON_WIDTH * 2) => {
                match window.0.underlying_surface() {
                    WindowSurface::Wayland(w) => {
                        let toplevel = w.clone();
                        state
                            .handle
                            .insert_idle(move |data| data.maximize_request(toplevel));
                    }
                    #[cfg(feature = "xwayland")]
                    WindowSurface::X11(w) => {
                        let surface = w.clone();
                        state
                            .handle
                            .insert_idle(move |data| data.maximize_request_x11(&surface));
                    }
                };
            }
            Some(loc) if loc.x >= f64::from(self.width - BUTTON_WIDTH * 3) => {
                let window = window.clone();
                state.handle.insert_idle(move |data| {
                    crate::handlers::foreign_toplevel::minimize_window(data, &window)
                });
            }
            _ => {}
        };
    }

    pub fn redraw(&mut self, width: u32) {
        self.width = width;
    }
}

impl WindowState {
    /// Zwraca (i cache'uje) teksturę paska dla bieżącego tytułu i hoveru.
    pub fn header_buffer(&mut self, title: &str, scale: f64) -> Option<MemoryRenderBuffer> {
        if !self.is_ssd || self.header_bar.width == 0 {
            return None;
        }
        let hovered = self.header_bar.hovered_control();
        let theme = current_theme();
        let style = libluna_core::effective_decorations(theme.decorations);
        let key = header_key(
            self.header_bar.width,
            title,
            hovered,
            style,
            scale,
            theme_key(&theme),
        );
        if let Some(cache) = &self.title_cache {
            if cache.key == key {
                return Some(cache.buffer.clone());
            }
        }
        let (rgba, width, height) =
            render_header_image(self.header_bar.width, title, hovered, style, scale, &theme)?;
        let buffer = MemoryRenderBuffer::from_slice(
            &rgba,
            Fourcc::Abgr8888,
            (width, height),
            1,
            Transform::Normal,
            None,
        );
        self.title_cache = Some(TitleCache {
            key,
            buffer: buffer.clone(),
        });
        Some(buffer)
    }
}

impl WindowElement {
    pub fn decoration_state(&self) -> RefMut<'_, WindowState> {
        self.user_data().insert_if_missing(|| {
            RefCell::new(WindowState {
                is_ssd: false,
                header_bar: HeaderBar {
                    pointer_loc: None,
                    width: 0,
                },
                title_cache: None,
            })
        });

        self.user_data()
            .get::<RefCell<WindowState>>()
            .unwrap()
            .borrow_mut()
    }

    pub fn set_ssd(&self, ssd: bool) {
        let mut state = self.decoration_state();
        if state.is_ssd != ssd {
            state.is_ssd = ssd;
            state.title_cache = None;
        }
    }
}

fn header_key(
    width: u32,
    title: &str,
    hovered: Option<WindowControl>,
    style: DecorationsStyle,
    scale: f64,
    theme: u64,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    width.hash(&mut hasher);
    title.hash(&mut hasher);
    hovered.map(control_key).hash(&mut hasher);
    style.key().hash(&mut hasher);
    scale.to_bits().hash(&mut hasher);
    theme.hash(&mut hasher);
    hasher.finish()
}

/// Odciski palca kolorów i typografii motywu — zmiana motywu unieważnia cache.
fn theme_key(theme: &Theme) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    theme.colors.headerbar_bg.to_rgba8().hash(&mut hasher);
    theme.colors.text.to_rgba8().hash(&mut hasher);
    theme.colors.accent.to_rgba8().hash(&mut hasher);
    theme.typography.body.size.to_bits().hash(&mut hasher);
    hasher.finish()
}

fn control_key(control: WindowControl) -> u8 {
    match control {
        WindowControl::Minimize => 0,
        WindowControl::Maximize => 1,
        WindowControl::Close => 2,
    }
}

fn render_header_image(
    width: u32,
    title: &str,
    hovered: Option<WindowControl>,
    style: DecorationsStyle,
    scale: f64,
    theme: &Theme,
) -> Option<(Vec<u8>, i32, i32)> {
    let phys_w = (f64::from(width) * scale).round().max(1.0) as u32;
    let phys_h = (f64::from(HEADER_BAR_HEIGHT) * scale).round().max(1.0) as u32;
    let rect = UiRect::from_xywh(0.0, 0.0, f64::from(width), f64::from(HEADER_BAR_HEIGHT));
    let mut renderer = SoftwareRenderer::new(phys_w, phys_h);
    let mut scene = Scene::new();
    // Jeden widget dla CSD i SSD: `HeaderBar` sam rysuje kolorowe przyciski,
    // gdy motyw/preferencja wskazuje styl „Colorful”.
    let mut theme = *theme;
    theme.decorations = style;
    let mut ctx = PaintCtx::new(&mut scene, &theme, renderer.text_layout());
    let header = WidgetHeaderBar::new()
        .title(title.to_owned())
        .title_align(TitleAlign::Start)
        .controls(ControlsSide::Right)
        .decorations(style);
    header.paint(&mut ctx, rect, hovered);
    renderer.draw(&scene, scale, theme.colors.headerbar_bg);
    Some((renderer.data().to_vec(), phys_w as i32, phys_h as i32))
}

/// Motyw z krótkim cache — zmiana w Ustawieniach działa bez restartu sesji.
pub(crate) fn current_theme() -> Theme {
    static CACHE: OnceLock<Mutex<(Instant, Theme)>> = OnceLock::new();
    let system_dark = libluna_core::system_dark();
    let cache = CACHE.get_or_init(|| {
        Mutex::new((
            Instant::now() - Duration::from_secs(5),
            ThemeSettings::load().resolve_themed(system_dark),
        ))
    });
    let mut guard = cache.lock().unwrap_or_else(|err| err.into_inner());
    if guard.0.elapsed() >= Duration::from_secs(1) {
        *guard = (
            Instant::now(),
            ThemeSettings::load().resolve_themed(system_dark),
        );
    }
    guard.1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_maps_to_the_right_window_button() {
        let mut bar = HeaderBar {
            pointer_loc: None,
            width: 300,
        };
        assert_eq!(bar.hovered_control(), None);
        bar.pointer_enter(Point::from((290.0, 10.0)));
        assert_eq!(bar.hovered_control(), Some(WindowControl::Close));
        bar.pointer_enter(Point::from((250.0, 10.0)));
        assert_eq!(bar.hovered_control(), Some(WindowControl::Maximize));
        bar.pointer_enter(Point::from((220.0, 10.0)));
        assert_eq!(bar.hovered_control(), Some(WindowControl::Minimize));
        bar.pointer_enter(Point::from((100.0, 10.0)));
        assert_eq!(bar.hovered_control(), None);
        // Poza wysokością paska nie ma podświetlenia.
        bar.pointer_enter(Point::from((290.0, 40.0)));
        assert_eq!(bar.hovered_control(), None);
        bar.pointer_leave();
        assert_eq!(bar.hovered_control(), None);
    }

    #[test]
    fn header_key_tracks_every_visual_input() {
        let theme = theme_key(&Theme::dark());
        let base = header_key(300, "Heroic", None, DecorationsStyle::Luna, 1.0, theme);
        assert_eq!(
            base,
            header_key(300, "Heroic", None, DecorationsStyle::Luna, 1.0, theme)
        );
        assert_ne!(
            base,
            header_key(320, "Heroic", None, DecorationsStyle::Luna, 1.0, theme)
        );
        assert_ne!(
            base,
            header_key(300, "Inny", None, DecorationsStyle::Luna, 1.0, theme)
        );
        assert_ne!(
            base,
            header_key(
                300,
                "Heroic",
                Some(WindowControl::Close),
                DecorationsStyle::Luna,
                1.0,
                theme
            )
        );
        assert_ne!(
            base,
            header_key(300, "Heroic", None, DecorationsStyle::Colorful, 1.0, theme)
        );
        assert_ne!(
            base,
            header_key(300, "Heroic", None, DecorationsStyle::Luna, 2.0, theme)
        );
        assert_ne!(
            base,
            header_key(300, "Heroic", None, DecorationsStyle::Luna, 1.0, theme ^ 1)
        );
    }

    #[test]
    fn header_image_covers_the_requested_size_for_both_styles() {
        let theme = Theme::dark();
        for style in DecorationsStyle::ALL {
            let (rgba, width, height) = render_header_image(
                200,
                "Heroic",
                Some(WindowControl::Maximize),
                style,
                2.0,
                &theme,
            )
            .expect("obraz paska");
            assert_eq!((width, height), (400, HEADER_BAR_HEIGHT * 2));
            assert_eq!(rgba.len(), 400 * HEADER_BAR_HEIGHT as usize * 2 * 4);
            assert!(rgba.iter().any(|byte| *byte != 0));
        }
    }

    #[test]
    fn colorful_header_differs_from_the_default_one() {
        let theme = Theme::dark();
        let (luna, _, _) =
            render_header_image(200, "X", None, DecorationsStyle::Luna, 1.0, &theme).unwrap();
        let (colorful, _, _) =
            render_header_image(200, "X", None, DecorationsStyle::Colorful, 1.0, &theme).unwrap();
        assert_ne!(luna, colorful);
    }
}
