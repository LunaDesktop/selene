//! Rounded-corner clipping for window render elements.
//!
//! Luna used to clip every floating window to a rounded rectangle. Smithay has
//! no built-in rounded clip, so this wrapper removes the corner pixels from the
//! element's damage set before delegating to the real draw call. Pixels behind
//! the window (wallpaper or another window) are still drawn normally, which is
//! exactly what a rounded corner needs.
//!
//! Zaokrąglone narożniki okien. Smithay nie ma wbudowanego clipu w kształcie
//! prostokąta z promieniem, więc opakowanie usuwa piksele narożników z listy
//! uszkodzeń przed właściwym rysowaniem. To, co jest za oknem (tapeta lub inne
//! okno), rysuje się normalnie — dokładnie tego potrzebuje zaokrąglony róg.

use std::sync::OnceLock;

use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
        Renderer,
    },
    utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size, Transform},
};

/// Default corner radius in logical pixels (matches the Luna theme).
///
/// Domyślny promień narożnika w pikselach logicznych (zgodny z motywem Luny).
const DEFAULT_RADIUS: f64 = 12.0;

fn corner_radius() -> f64 {
    static RADIUS: OnceLock<f64> = OnceLock::new();
    *RADIUS.get_or_init(|| {
        std::env::var("SELENE_CORNER_RADIUS")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| *value >= 0.0)
            .unwrap_or(DEFAULT_RADIUS)
    })
}

/// The corner radius in physical pixels for the given output scale.
///
/// Promień narożnika w pikselach fizycznych dla danej skali wyjścia.
pub fn physical_radius(scale: Scale<f64>) -> i32 {
    (corner_radius() * scale.x).round() as i32
}

/// Wraps any render element in a rounded clip.
///
/// Opakowuje dowolny element rysowania w zaokrąglony clip.
#[derive(Debug)]
pub struct RoundedElement<E> {
    inner: E,
    /// Clip rectangle in absolute output coordinates.
    ///
    /// Prostokąt przycięcia we współrzędnych bezwzględnych wyjścia.
    clip: Rectangle<i32, Physical>,
    radius: i32,
}

impl<E> RoundedElement<E> {
    pub fn new(inner: E, clip: Rectangle<i32, Physical>, radius: i32) -> Self {
        let radius = radius.max(0).min(clip.size.w / 2).min(clip.size.h / 2);
        Self {
            inner,
            clip,
            radius,
        }
    }

    fn local_clip(&self, element_location: Point<i32, Physical>) -> Rectangle<i32, Physical> {
        Rectangle::new(self.clip.loc - element_location, self.clip.size)
    }

    fn local_cutouts(
        &self,
        element_location: Point<i32, Physical>,
    ) -> Vec<Rectangle<i32, Physical>> {
        self.cutouts()
            .into_iter()
            .map(|rect| Rectangle::new(rect.loc - element_location, rect.size))
            .collect()
    }

    /// Rectangles outside the rounded shape within each corner square.
    ///
    /// Prostokąty poza zaokrąglonym kształtem w kwadratach narożników.
    fn cutouts(&self) -> Vec<Rectangle<i32, Physical>> {
        let radius = self.radius;
        if radius <= 0 {
            return Vec::new();
        }
        let left = self.clip.loc.x;
        let top = self.clip.loc.y;
        let right = left + self.clip.size.w;
        let bottom = top + self.clip.size.h;
        let mut out = Vec::with_capacity(4 * radius as usize);
        let radius_f = radius as f64;

        for dy in 0..radius {
            let center_y = dy as f64 + 0.5;
            let vertical = radius_f - center_y;
            let horizontal = (radius_f * radius_f - vertical * vertical).max(0.0).sqrt();
            let cut = (radius_f - horizontal).floor() as i32;
            if cut <= 0 {
                continue;
            }
            let y = top + dy;
            let yb = bottom - 1 - dy;
            out.push(Rectangle::new(Point::from((left, y)), Size::from((cut, 1))));
            out.push(Rectangle::new(
                Point::from((right - cut, y)),
                Size::from((cut, 1)),
            ));
            out.push(Rectangle::new(
                Point::from((left, yb)),
                Size::from((cut, 1)),
            ));
            out.push(Rectangle::new(
                Point::from((right - cut, yb)),
                Size::from((cut, 1)),
            ));
        }
        out
    }
}

impl<E: Element> Element for RoundedElement<E> {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.inner.src()
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let location = self.inner.geometry(scale).loc;
        let clip = self.local_clip(location);
        let cutouts = self.local_cutouts(location);
        self.inner
            .opaque_regions(scale)
            .into_iter()
            .filter_map(|region| region.intersection(clip))
            .flat_map(|region| region.subtract_rects(cutouts.iter().copied()))
            .collect()
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl<R, E> RenderElement<R> for RoundedElement<E>
where
    R: Renderer,
    E: RenderElement<R>,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        let clip = self.local_clip(dst.loc);
        let cutouts = self.local_cutouts(dst.loc);
        let clipped = damage
            .iter()
            .filter_map(|rect| rect.intersection(clip))
            .flat_map(|rect| rect.subtract_rects(cutouts.iter().copied()))
            .collect::<Vec<_>>();
        self.inner.draw(frame, src, dst, &clipped, opaque_regions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutouts_stay_within_the_corner_squares() {
        let clip = Rectangle::new(Point::from((10, 20)), Size::from((40, 30)));
        let element = RoundedElement::new((), clip, 6);
        let cutouts = element.cutouts();
        assert!(!cutouts.is_empty());
        for rect in cutouts {
            assert_eq!(rect.size.h, 1);
            assert!(rect.size.w > 0 && rect.size.w <= 6);
            assert!(rect.loc.x >= 10 && rect.loc.x + rect.size.w <= 50);
            assert!(rect.loc.y >= 20 && rect.loc.y < 50);
        }
    }

    #[test]
    fn radius_is_clamped_to_half_size() {
        let clip = Rectangle::new(Point::from((0, 0)), Size::from((10, 8)));
        let element = RoundedElement::new((), clip, 100);
        assert_eq!(element.radius, 4);
    }

    #[test]
    fn zero_radius_has_no_cutouts() {
        let clip = Rectangle::new(Point::from((0, 0)), Size::from((10, 10)));
        let element = RoundedElement::new((), clip, 0);
        assert!(element.cutouts().is_empty());
    }
}
