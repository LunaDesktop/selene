//! Rounded-corner rendering and soft drop shadows for floating windows.
//!
//! Uses a cached GLES 2.0 SDF fragment shader (compiled once per `EGLContext`)
//! for smooth 1 px anti-aliased rounded corners on window surfaces, SSD
//! headers, and inactive dim veils, plus an optional analytical soft drop
//! shadow behind floating windows.
//!
//! When a damage update stays strictly inside the window interior (never
//! touching the 4 `radius × radius` corner squares), drawing bypasses the
//! shader override completely for zero extra GPU/CPU overhead. If shader
//! compilation is disabled (`SELENE_ROUNDED_SHADER=0`) or unavailable,
//! `RoundedElement` falls back transparently to its 1 px damage-cutout path.
//!
//! Zaokrąglone narożniki okien i miękki cień w shaderze GLES 2.0 (SDF z
//! antyaliasingiem 1 px), kompilowanym raz na kontekst EGL. Aktualizacje
//! wyłącznie wnętrza okna omijają shader bez dodatkowego narzutu.

use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use smithay::{
    backend::{
        drm::DrmDeviceFd,
        renderer::{
            element::{Element, Id, Kind, RenderElement},
            gles::{
                GlesError, GlesFrame, GlesPixelProgram, GlesRenderer, GlesTexProgram, Uniform,
                UniformName, UniformType, UniformValue,
            },
            multigpu::{self, gbm::GbmGlesBackend, MultiRenderer},
            utils::{CommitCounter, DamageSet, OpaqueRegions},
            Color32F, Renderer,
        },
    },
    utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size, Transform},
};
use tracing::warn;

/// Default corner radius in logical pixels (matches the Luna theme).
///
/// Domyślny promień narożnika w pikselach logicznych (zgodny z motywem Luny).
const DEFAULT_RADIUS: f64 = 12.0;

/// Rounded-corner SDF texture shader for `GlesRenderer::compile_custom_texture_shader`.
const ROUNDED_TEX_SHADER: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif

#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
uniform mat3 frag_to_output;
uniform vec4 clip_rect;
uniform float corner_radius;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

float rounded_box_sdf(vec2 p, vec2 center, vec2 half_size, float radius) {
    vec2 q = abs(p - center) - (half_size - vec2(radius));
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}

void main() {
    vec2 pos = (frag_to_output * vec3(gl_FragCoord.xy, 1.0)).xy;
    float dist = rounded_box_sdf(pos, clip_rect.xy, clip_rect.zw, corner_radius);
    float mask = 1.0 - smoothstep(-0.5, 0.5, dist);
    if (mask <= 0.0) {
        discard;
    }

    vec4 color = texture2D(tex, v_coords);

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * (alpha * mask);
#else
    color = color * (alpha * mask);
#endif

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

/// Rounded-corner SDF solid fill shader for `GlesRenderer::compile_custom_pixel_shader`.
/// Expects `fill_color` in premultiplied RGBA (matching Smithay's `Color32F`).
const ROUNDED_SOLID_SHADER: &str = r#"
#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif

uniform vec2 size;
uniform float alpha;
uniform mat3 frag_to_output;
uniform vec4 clip_rect;
uniform vec4 fill_color;
uniform float corner_radius;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

float rounded_box_sdf(vec2 p, vec2 center, vec2 half_size, float radius) {
    vec2 q = abs(p - center) - (half_size - vec2(radius));
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}

void main() {
    vec2 pos = (frag_to_output * vec3(gl_FragCoord.xy, 1.0)).xy;
    float dist = rounded_box_sdf(pos, clip_rect.xy, clip_rect.zw, corner_radius);
    float mask = 1.0 - smoothstep(-0.5, 0.5, dist);
    if (mask <= 0.0) {
        discard;
    }

    vec4 color = fill_color * (alpha * mask);

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

/// Analytical soft rounded-box drop shadow shader for floating windows.
const WINDOW_SHADOW_SHADER: &str = r#"
#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif

uniform vec2 size;
uniform float alpha;
uniform mat3 frag_to_output;
uniform vec4 window_rect;
uniform vec4 shadow_params;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

float rounded_box_sdf(vec2 p, vec2 center, vec2 half_size, float radius) {
    vec2 q = abs(p - center) - (half_size - vec2(radius));
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}

void main() {
    vec2 pos = (frag_to_output * vec3(gl_FragCoord.xy, 1.0)).xy;
    float radius = shadow_params.x;
    float blur = max(shadow_params.y, 1.0);
    float offset_y = shadow_params.z;
    float shadow_alpha = shadow_params.w;

    // Exclude the window interior so semi-transparent windows are not darkened.
    float w_dist = rounded_box_sdf(pos, window_rect.xy, window_rect.zw, radius);
    float outside = smoothstep(-1.0, 0.5, w_dist);
    if (outside <= 0.0) {
        discard;
    }

    // Smooth quartic falloff that reaches exact zero at `blur` distance.
    vec2 s_pos = vec2(pos.x, pos.y - offset_y);
    float s_dist = rounded_box_sdf(s_pos, window_rect.xy, window_rect.zw, radius);
    float t = clamp(s_dist / blur, 0.0, 1.0);
    float falloff = (1.0 - t) * (1.0 - t);
    falloff = falloff * falloff;

    // Subtle 1 px ambient rim so dark floating windows separate cleanly from dark backgrounds.
    float rim = (1.0 - smoothstep(0.0, 1.5, abs(w_dist))) * (shadow_alpha * 0.28);

    float a = clamp((shadow_alpha * falloff + rim) * outside * alpha, 0.0, 1.0);
    if (a <= 0.001) {
        discard;
    }
    vec4 color = vec4(0.0, 0.0, 0.0, a);

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

/// Access to the underlying `GlesRenderer` / `GlesFrame` shared by both the
/// nested `winit` backend (`GlesRenderer`) and the DRM/KMS `udev` backend
/// (`MultiRenderer<GbmGlesBackend<GlesRenderer, DrmDeviceFd>, ...>`).
pub trait AsGlesRenderer: Renderer {
    fn as_gles_renderer(&mut self) -> &mut GlesRenderer;
    fn as_gles_frame<'a, 'frame, 'buffer>(
        frame: &'a mut Self::Frame<'frame, 'buffer>,
    ) -> &'a mut GlesFrame<'frame, 'buffer>
    where
        'buffer: 'frame,
        Self: 'frame;
    fn from_gles_error(err: GlesError) -> Self::Error;
}

impl AsGlesRenderer for GlesRenderer {
    #[inline]
    fn as_gles_renderer(&mut self) -> &mut GlesRenderer {
        self
    }

    #[inline]
    fn as_gles_frame<'a, 'frame, 'buffer>(
        frame: &'a mut Self::Frame<'frame, 'buffer>,
    ) -> &'a mut GlesFrame<'frame, 'buffer>
    where
        'buffer: 'frame,
        Self: 'frame,
    {
        frame
    }

    #[inline]
    fn from_gles_error(err: GlesError) -> Self::Error {
        err
    }
}

impl<'a, 'b> AsGlesRenderer
    for MultiRenderer<
        'a,
        'b,
        GbmGlesBackend<GlesRenderer, DrmDeviceFd>,
        GbmGlesBackend<GlesRenderer, DrmDeviceFd>,
    >
{
    #[inline]
    fn as_gles_renderer(&mut self) -> &mut GlesRenderer {
        self.as_mut()
    }

    #[inline]
    fn as_gles_frame<'f, 'frame, 'buffer>(
        frame: &'f mut Self::Frame<'frame, 'buffer>,
    ) -> &'f mut GlesFrame<'frame, 'buffer>
    where
        'buffer: 'frame,
        Self: 'frame,
    {
        frame.as_mut()
    }

    #[inline]
    fn from_gles_error(err: GlesError) -> Self::Error {
        multigpu::Error::Render(err)
    }
}

/// Compiled GLES programs for rounded corners and floating window shadows.
#[derive(Debug, Clone)]
pub struct RoundedShaders {
    pub tex: GlesTexProgram,
    pub solid: GlesPixelProgram,
    pub shadow: GlesPixelProgram,
}

struct RoundedShadersCache(Option<RoundedShaders>);

fn rounded_shader_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SELENE_ROUNDED_SHADER")
            .ok()
            .map(|v| !matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"))
            .unwrap_or(true)
    })
}

/// Whether floating windows render a soft GPU drop shadow (`SELENE_WINDOW_SHADOW=0` disables).
pub fn window_shadow_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SELENE_WINDOW_SHADOW")
            .ok()
            .map(|v| !matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"))
            .unwrap_or(true)
    })
}

/// Returns the cached rounded-corner & shadow GLES programs for `renderer`,
/// compiling them lazily once per `EGLContext`.
pub fn rounded_shaders<R: AsGlesRenderer>(renderer: &mut R) -> Option<RoundedShaders> {
    if !rounded_shader_enabled() {
        return None;
    }
    let gles = renderer.as_gles_renderer();
    if let Some(cached) = gles.egl_context().user_data().get::<RoundedShadersCache>() {
        return cached.0.clone();
    }

    let compiled = compile_rounded_shaders(gles);
    if let Err(err) = &compiled {
        warn!(?err, "nie można skompilować shaderów zaokrąglonych rogów — fallback do wycinania");
    }
    let shaders = compiled.ok();
    gles.egl_context()
        .user_data()
        .insert_if_missing(|| RoundedShadersCache(shaders.clone()));
    shaders
}

fn compile_rounded_shaders(gles: &mut GlesRenderer) -> Result<RoundedShaders, GlesError> {
    let tex = gles.compile_custom_texture_shader(
        ROUNDED_TEX_SHADER,
        &[
            UniformName::new("frag_to_output", UniformType::Matrix3x3),
            UniformName::new("clip_rect", UniformType::_4f),
            UniformName::new("corner_radius", UniformType::_1f),
        ],
    )?;
    let solid = gles.compile_custom_pixel_shader(
        ROUNDED_SOLID_SHADER,
        &[
            UniformName::new("frag_to_output", UniformType::Matrix3x3),
            UniformName::new("clip_rect", UniformType::_4f),
            UniformName::new("fill_color", UniformType::_4f),
            UniformName::new("corner_radius", UniformType::_1f),
        ],
    )?;
    let shadow = gles.compile_custom_pixel_shader(
        WINDOW_SHADOW_SHADER,
        &[
            UniformName::new("frag_to_output", UniformType::Matrix3x3),
            UniformName::new("window_rect", UniformType::_4f),
            UniformName::new("shadow_params", UniformType::_4f),
        ],
    )?;
    Ok(RoundedShaders { tex, solid, shadow })
}

/// Computes the column-major 3×3 matrix mapping `vec3(gl_FragCoord.xy, 1.0)`
/// back to Smithay's output physical coordinates `(x, y)` for any output
/// `Transform` (`Normal`, `_90`, `_180`, `_270`, `Flipped*`).
fn frag_to_output_matrix(proj: &[f32; 9]) -> [f32; 9] {
    // `proj` is column-major (`[c0r0, c0r1, c0r2, c1r0, c1r1, c1r2, c2r0, c2r1, c2r2]`).
    // Row 0 scales by `2 / vp_w`, row 1 scales by `2 / vp_h` (after any 90°/270° swap).
    let row0_scale = proj[0].abs() + proj[3].abs();
    let row1_scale = proj[1].abs() + proj[4].abs();
    if row0_scale <= 1e-12 || row1_scale <= 1e-12 {
        return [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    }
    let half_vp_w = 1.0 / row0_scale;
    let half_vp_h = 1.0 / row1_scale;

    // Compose `M = M_vp * proj`, which maps output physical `(x, y, 1)` to `gl_FragCoord`.
    let a = half_vp_w * proj[0];
    let b = half_vp_w * proj[3];
    let tx = half_vp_w * (proj[6] + 1.0);
    let c = half_vp_h * proj[1];
    let d = half_vp_h * proj[4];
    let ty = half_vp_h * (proj[7] + 1.0);

    let det = a * d - b * c;
    if det.abs() <= 1e-12 {
        return [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    }
    let inv_det = 1.0 / det;
    let ia = d * inv_det;
    let ib = -b * inv_det;
    let ic = -c * inv_det;
    let id = a * inv_det;
    let itx = -(ia * tx + ib * ty);
    let ity = -(ic * tx + id * ty);

    // Column-major 3×3 for GLES `glUniformMatrix3fv(..., transpose = GL_FALSE)`.
    [ia, ic, 0.0, ib, id, 0.0, itx, ity, 1.0]
}

#[inline]
fn rect_center_half(rect: Rectangle<f32, Physical>) -> (f32, f32, f32, f32) {
    let half_w = rect.size.w * 0.5;
    let half_h = rect.size.h * 0.5;
    (rect.loc.x + half_w, rect.loc.y + half_h, half_w, half_h)
}

/// Maps `clip` from `unscaled_geo` space into `dst` space (exact identity in
/// normal rendering, proportional scaling inside `RescaleRenderElement`).
fn map_rect_to_dst(
    clip: Rectangle<i32, Physical>,
    unscaled_geo: Rectangle<i32, Physical>,
    dst: Rectangle<i32, Physical>,
    radius: f32,
) -> (Rectangle<f32, Physical>, f32) {
    if dst == unscaled_geo || unscaled_geo.size.w <= 0 || unscaled_geo.size.h <= 0 {
        return (
            Rectangle::new(
                Point::from((clip.loc.x as f32, clip.loc.y as f32)),
                Size::from((clip.size.w as f32, clip.size.h as f32)),
            ),
            radius,
        );
    }
    let sx = dst.size.w as f32 / unscaled_geo.size.w as f32;
    let sy = dst.size.h as f32 / unscaled_geo.size.h as f32;
    let x = dst.loc.x as f32 + (clip.loc.x - unscaled_geo.loc.x) as f32 * sx;
    let y = dst.loc.y as f32 + (clip.loc.y - unscaled_geo.loc.y) as f32 * sy;
    let w = clip.size.w as f32 * sx;
    let h = clip.size.h as f32 * sy;
    let r = (radius * sx.min(sy)).min(w * 0.5).min(h * 0.5).max(0.0);
    (Rectangle::new(Point::from((x, y)), Size::from((w, h))), r)
}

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

/// Cached 1-D horizontal cutout widths (`dy = 0..radius`) per physical radius,
/// used by the non-shader fallback path.
fn corner_widths(radius: i32) -> Arc<[i32]> {
    static CACHE: OnceLock<Mutex<HashMap<i32, Arc<[i32]>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(widths) = guard.get(&radius) {
            return Arc::clone(widths);
        }
    }
    let radius_f = radius as f64;
    let mut widths = Vec::with_capacity(radius.max(0) as usize);
    for dy in 0..radius {
        let center_y = dy as f64 + 0.5;
        let vertical = radius_f - center_y;
        let horizontal = (radius_f * radius_f - vertical * vertical).max(0.0).sqrt();
        let cut = (radius_f - horizontal).floor() as i32;
        widths.push(cut.max(0));
    }
    let shared: Arc<[i32]> = widths.into();
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(radius, Arc::clone(&shared));
    }
    shared
}

/// The four `radius × radius` corner squares of `clip`: `[TL, TR, BL, BR]`.
#[inline]
fn corner_boxes(clip: Rectangle<i32, Physical>, radius: i32) -> [Rectangle<i32, Physical>; 4] {
    let left = clip.loc.x;
    let top = clip.loc.y;
    let right = left + clip.size.w;
    let bottom = top + clip.size.h;
    let sq = Size::from((radius, radius));
    [
        Rectangle::new(Point::from((left, top)), sq),
        Rectangle::new(Point::from((right - radius, top)), sq),
        Rectangle::new(Point::from((left, bottom - radius)), sq),
        Rectangle::new(Point::from((right - radius, bottom - radius)), sq),
    ]
}

#[inline]
fn rect_overlaps(a: Rectangle<i32, Physical>, b: Rectangle<i32, Physical>) -> bool {
    a.loc.x < b.loc.x + b.size.w
        && a.loc.x + a.size.w > b.loc.x
        && a.loc.y < b.loc.y + b.size.h
        && a.loc.y + a.size.h > b.loc.y
}

#[inline]
fn rect_contained_in(inner: Rectangle<i32, Physical>, outer: Rectangle<i32, Physical>) -> bool {
    inner.loc.x >= outer.loc.x
        && inner.loc.y >= outer.loc.y
        && inner.loc.x + inner.size.w <= outer.loc.x + outer.size.w
        && inner.loc.y + inner.size.h <= outer.loc.y + outer.size.h
}

#[inline]
fn corner_hit_mask(rect: Rectangle<i32, Physical>, corners: &[Rectangle<i32, Physical>; 4]) -> u8 {
    let mut mask = 0u8;
    for (idx, corner) in corners.iter().enumerate() {
        if rect_overlaps(rect, *corner) {
            mask |= 1u8 << idx;
        }
    }
    mask
}

/// Appends 1px cutout strips only for the corners present in `corner_mask`.
fn push_corner_cutouts(
    clip: Rectangle<i32, Physical>,
    widths: &[i32],
    corner_mask: u8,
    out: &mut Vec<Rectangle<i32, Physical>>,
) {
    if corner_mask == 0 || widths.is_empty() {
        return;
    }
    let left = clip.loc.x;
    let top = clip.loc.y;
    let right = left + clip.size.w;
    let bottom = top + clip.size.h;
    for (dy, &cut) in widths.iter().enumerate() {
        if cut <= 0 {
            continue;
        }
        let dy = dy as i32;
        let y = top + dy;
        let yb = bottom - 1 - dy;
        if corner_mask & 0b0001 != 0 {
            out.push(Rectangle::new(Point::from((left, y)), Size::from((cut, 1))));
        }
        if corner_mask & 0b0010 != 0 {
            out.push(Rectangle::new(
                Point::from((right - cut, y)),
                Size::from((cut, 1)),
            ));
        }
        if corner_mask & 0b0100 != 0 {
            out.push(Rectangle::new(
                Point::from((left, yb)),
                Size::from((cut, 1)),
            ));
        }
        if corner_mask & 0b1000 != 0 {
            out.push(Rectangle::new(
                Point::from((right - cut, yb)),
                Size::from((cut, 1)),
            ));
        }
    }
}

/// The corner radius in physical pixels for the given output scale.
///
/// Promień narożnika w pikselach fizycznych dla danej skali wyjścia.
pub fn physical_radius(scale: Scale<f64>) -> i32 {
    (corner_radius() * scale.x).round() as i32
}

/// Wraps any textured render element in a rounded clip (GLES SDF shader when
/// `program` is provided, 1 px damage-cutout fallback otherwise).
///
/// Opakowuje element rysowania w zaokrąglony clip (shader SDF GLES lub fallback).
#[derive(Debug)]
pub struct RoundedElement<E> {
    inner: E,
    /// Clip rectangle in absolute output coordinates.
    clip: Rectangle<i32, Physical>,
    /// Unscaled geometry of `inner` at construction time (for `RescaleRenderElement`).
    unscaled_geo: Rectangle<i32, Physical>,
    radius: i32,
    program: Option<GlesTexProgram>,
}

impl<E> RoundedElement<E> {
    pub fn new(inner: E, clip: Rectangle<i32, Physical>, radius: i32) -> Self {
        let radius = radius.max(0).min(clip.size.w / 2).min(clip.size.h / 2);
        Self {
            inner,
            clip,
            unscaled_geo: clip,
            radius,
            program: None,
        }
    }

    pub fn with_shader(
        inner: E,
        clip: Rectangle<i32, Physical>,
        unscaled_geo: Rectangle<i32, Physical>,
        radius: i32,
        program: Option<GlesTexProgram>,
    ) -> Self {
        let radius = radius.max(0).min(clip.size.w / 2).min(clip.size.h / 2);
        Self {
            inner,
            clip,
            unscaled_geo,
            radius,
            program,
        }
    }

    fn local_clip(&self, element_location: Point<i32, Physical>) -> Rectangle<i32, Physical> {
        Rectangle::new(self.clip.loc - element_location, self.clip.size)
    }

    /// Rectangles outside the rounded shape within each corner square (fallback path).
    #[cfg_attr(not(test), allow(dead_code))]
    fn cutouts(&self) -> Vec<Rectangle<i32, Physical>> {
        if self.radius <= 0 {
            return Vec::new();
        }
        let widths = corner_widths(self.radius);
        let mut out = Vec::with_capacity(4 * self.radius as usize);
        push_corner_cutouts(self.clip, &widths, 0b1111, &mut out);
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
        let regions = self.inner.opaque_regions(scale);
        if self.radius <= 0 {
            return regions
                .into_iter()
                .filter_map(|region| region.intersection(clip))
                .collect();
        }
        let corners = corner_boxes(clip, self.radius);
        if self.program.is_some() {
            // In shader mode the 4 corner squares contain anti-aliased translucent
            // pixels and must blend with the background. Subtracting just the 4
            // corner squares yields at most 3 opaque bands (instead of 4*radius slices).
            let mut out = Vec::with_capacity(3);
            for region in regions {
                let Some(rect) = region.intersection(clip) else {
                    continue;
                };
                let mask = corner_hit_mask(rect, &corners);
                if mask == 0 {
                    out.push(rect);
                } else {
                    let hit = (0..4)
                        .filter(|&i| mask & (1u8 << i) != 0)
                        .map(|i| corners[i]);
                    out.extend(rect.subtract_rects(hit));
                }
            }
            return OpaqueRegions::from_slice(&out);
        }

        let widths = corner_widths(self.radius);
        let mut cutouts = Vec::new();
        let mut out = Vec::new();
        for region in regions {
            let Some(rect) = region.intersection(clip) else {
                continue;
            };
            let mask = corner_hit_mask(rect, &corners);
            if mask == 0 {
                out.push(rect);
            } else {
                cutouts.clear();
                push_corner_cutouts(clip, &widths, mask, &mut cutouts);
                out.extend(rect.subtract_rects(cutouts.iter().copied()));
            }
        }
        OpaqueRegions::from_slice(&out)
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
    R: AsGlesRenderer,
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
        if damage.is_empty() {
            return Ok(());
        }

        let (draw_clip_f, draw_radius) =
            map_rect_to_dst(self.clip, self.unscaled_geo, dst, self.radius as f32);
        let draw_clip_i = Rectangle::new(
            Point::from((
                draw_clip_f.loc.x.floor() as i32,
                draw_clip_f.loc.y.floor() as i32,
            )),
            Size::from((
                (draw_clip_f.loc.x + draw_clip_f.size.w).ceil() as i32
                    - draw_clip_f.loc.x.floor() as i32,
                (draw_clip_f.loc.y + draw_clip_f.size.h).ceil() as i32
                    - draw_clip_f.loc.y.floor() as i32,
            )),
        );
        let local_clip = Rectangle::new(draw_clip_i.loc - dst.loc, draw_clip_i.size);
        let radius_i = draw_radius.ceil() as i32;

        if radius_i <= 0 {
            if damage.iter().all(|rect| rect_contained_in(*rect, local_clip)) {
                return self.inner.draw(frame, src, dst, damage, opaque_regions);
            }
            let clipped: Vec<_> = damage
                .iter()
                .filter_map(|rect| rect.intersection(local_clip))
                .collect();
            return self.inner.draw(frame, src, dst, &clipped, opaque_regions);
        }

        let corners = corner_boxes(local_clip, radius_i);
        let mut all_inside_and_clear = true;
        for rect in damage {
            if !rect_contained_in(*rect, local_clip) || corner_hit_mask(*rect, &corners) != 0 {
                all_inside_and_clear = false;
                break;
            }
        }
        // Fast path: incremental interior damage (typing, video, scroll, cursor blink)
        // never touches any corner square — zero shader switch and zero allocations.
        if all_inside_and_clear {
            return self.inner.draw(frame, src, dst, damage, opaque_regions);
        }

        if let Some(program) = &self.program {
            let clipped_storage: Vec<Rectangle<i32, Physical>>;
            let draw_damage: &[Rectangle<i32, Physical>] =
                if damage.iter().all(|rect| rect_contained_in(*rect, local_clip)) {
                    damage
                } else {
                    clipped_storage = damage
                        .iter()
                        .filter_map(|rect| rect.intersection(local_clip))
                        .collect();
                    if clipped_storage.is_empty() {
                        return Ok(());
                    }
                    &clipped_storage
                };

            let safe_opaque_storage: Vec<Rectangle<i32, Physical>>;
            let safe_opaque: &[Rectangle<i32, Physical>] = if opaque_regions
                .iter()
                .all(|rect| rect_contained_in(*rect, local_clip) && corner_hit_mask(*rect, &corners) == 0)
            {
                opaque_regions
            } else {
                let mut out = Vec::with_capacity(opaque_regions.len() + 3);
                for region in opaque_regions {
                    let Some(rect) = region.intersection(local_clip) else {
                        continue;
                    };
                    let mask = corner_hit_mask(rect, &corners);
                    if mask == 0 {
                        out.push(rect);
                    } else {
                        let hit = (0..4)
                            .filter(|&i| mask & (1u8 << i) != 0)
                            .map(|i| corners[i]);
                        out.extend(rect.subtract_rects(hit));
                    }
                }
                safe_opaque_storage = out;
                &safe_opaque_storage
            };

            let gles_frame = R::as_gles_frame(frame);
            let inv = frag_to_output_matrix(gles_frame.projection());
            let (cx, cy, hw, hh) = rect_center_half(draw_clip_f);
            let uniforms = vec![
                Uniform::new(
                    Cow::Borrowed("frag_to_output"),
                    UniformValue::Matrix3x3 {
                        matrices: vec![inv],
                        transpose: false,
                    },
                ),
                Uniform::new(Cow::Borrowed("clip_rect"), (cx, cy, hw, hh)),
                Uniform::new(Cow::Borrowed("corner_radius"), draw_radius),
            ];
            gles_frame.override_default_tex_program(program.clone(), uniforms);
            let result = self.inner.draw(frame, src, dst, draw_damage, safe_opaque);
            R::as_gles_frame(frame).clear_tex_program_override();
            return result;
        }

        // Non-shader fallback: 1 px corner damage cutouts.
        let widths = corner_widths(radius_i);
        let mut cutouts = Vec::new();
        let mut clipped = Vec::with_capacity(damage.len());
        for rect in damage {
            let Some(rect) = rect.intersection(local_clip) else {
                continue;
            };
            let mask = corner_hit_mask(rect, &corners);
            if mask == 0 {
                clipped.push(rect);
            } else {
                cutouts.clear();
                push_corner_cutouts(local_clip, &widths, mask, &mut cutouts);
                clipped.extend(rect.subtract_rects(cutouts.iter().copied()));
            }
        }
        self.inner.draw(frame, src, dst, &clipped, opaque_regions)
    }
}

/// Anti-aliased rounded solid-color rectangle (used for the inactive window dim veil).
#[derive(Debug, Clone)]
pub struct RoundedSolidElement {
    id: Id,
    commit: CommitCounter,
    geometry: Rectangle<i32, Physical>,
    color: Color32F,
    radius: i32,
    program: GlesPixelProgram,
}

impl RoundedSolidElement {
    pub fn new(
        id: Id,
        commit: CommitCounter,
        geometry: Rectangle<i32, Physical>,
        color: Color32F,
        radius: i32,
        program: GlesPixelProgram,
    ) -> Self {
        let radius = radius
            .max(0)
            .min(geometry.size.w / 2)
            .min(geometry.size.h / 2);
        Self {
            id,
            commit,
            geometry,
            color,
            radius,
            program,
        }
    }
}

impl Element for RoundedSolidElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        Rectangle::from_size(Size::from((
            self.geometry.size.w.max(1) as f64,
            self.geometry.size.h.max(1) as f64,
        )))
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        if !self.color.is_opaque() {
            return OpaqueRegions::default();
        }
        let local = Rectangle::from_size(self.geometry.size);
        if self.radius <= 0 {
            return OpaqueRegions::from_slice(&[local]);
        }
        let corners = corner_boxes(local, self.radius);
        let bands: Vec<_> = local.subtract_rects(corners);
        OpaqueRegions::from_slice(&bands)
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl<R: AsGlesRenderer> RenderElement<R> for RoundedSolidElement {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        if damage.is_empty() || dst.size.w <= 0 || dst.size.h <= 0 {
            return Ok(());
        }
        let (draw_clip_f, draw_radius) =
            map_rect_to_dst(self.geometry, self.geometry, dst, self.radius as f32);
        let (cx, cy, hw, hh) = rect_center_half(draw_clip_f);
        let gles_frame = R::as_gles_frame(frame);
        let inv = frag_to_output_matrix(gles_frame.projection());
        let uniforms = [
            Uniform::new(
                Cow::Borrowed("frag_to_output"),
                UniformValue::Matrix3x3 {
                    matrices: vec![inv],
                    transpose: false,
                },
            ),
            Uniform::new(Cow::Borrowed("clip_rect"), (cx, cy, hw, hh)),
            Uniform::new(
                Cow::Borrowed("fill_color"),
                (
                    self.color.r(),
                    self.color.g(),
                    self.color.b(),
                    self.color.a(),
                ),
            ),
            Uniform::new(Cow::Borrowed("corner_radius"), draw_radius),
        ];
        let buf_size = Size::from((dst.size.w.max(1), dst.size.h.max(1)));
        gles_frame
            .render_pixel_shader_to(
                &self.program,
                src,
                dst,
                buf_size,
                Some(damage),
                1.0,
                &uniforms,
            )
            .map_err(R::from_gles_error)
    }
}

/// Soft analytical GPU drop shadow rendered behind floating windows.
#[derive(Debug, Clone)]
pub struct WindowShadowElement {
    id: Id,
    commit: CommitCounter,
    /// Outer padded shadow rectangle in output physical coordinates.
    geometry: Rectangle<i32, Physical>,
    /// Unpadded window rectangle in output physical coordinates.
    window_rect: Rectangle<i32, Physical>,
    radius: f32,
    blur: f32,
    offset_y: f32,
    shadow_alpha: f32,
    program: GlesPixelProgram,
}

impl WindowShadowElement {
    pub fn new(
        id: Id,
        commit: CommitCounter,
        window_rect: Rectangle<i32, Physical>,
        radius: i32,
        scale: Scale<f64>,
        active: bool,
        program: GlesPixelProgram,
    ) -> Self {
        let s = scale.x.max(0.5) as f32;
        let (blur, offset_y, shadow_alpha) = if active {
            (22.0 * s, 6.0 * s, 0.36)
        } else {
            (14.0 * s, 4.0 * s, 0.22)
        };
        let pad_x = blur.ceil() as i32 + 2;
        let pad_top = (blur - offset_y).ceil().max(2.0) as i32 + 2;
        let pad_bottom = (blur + offset_y).ceil() as i32 + 2;
        let geometry = Rectangle::new(
            Point::from((window_rect.loc.x - pad_x, window_rect.loc.y - pad_top)),
            Size::from((
                window_rect.size.w + pad_x * 2,
                window_rect.size.h + pad_top + pad_bottom,
            )),
        );
        let clamped_radius = (radius.max(0) as f32)
            .min(window_rect.size.w as f32 * 0.5)
            .min(window_rect.size.h as f32 * 0.5);
        Self {
            id,
            commit,
            geometry,
            window_rect,
            radius: clamped_radius,
            blur,
            offset_y,
            shadow_alpha,
            program,
        }
    }

    /// Scales the shadow opacity (used during window open/close transitions).
    pub fn with_alpha(mut self, alpha: f32) -> Self {
        self.shadow_alpha *= alpha.clamp(0.0, 1.0);
        self
    }
}

impl Element for WindowShadowElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        Rectangle::from_size(Size::from((
            self.geometry.size.w.max(1) as f64,
            self.geometry.size.h.max(1) as f64,
        )))
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl<R: AsGlesRenderer> RenderElement<R> for WindowShadowElement {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        if damage.is_empty() || dst.size.w <= 0 || dst.size.h <= 0 {
            return Ok(());
        }
        let scale_factor = if dst == self.geometry || self.geometry.size.w <= 0 || self.geometry.size.h <= 0 {
            1.0
        } else {
            (dst.size.w as f32 / self.geometry.size.w as f32)
                .min(dst.size.h as f32 / self.geometry.size.h as f32)
        };
        let (win_rect_f, draw_radius) =
            map_rect_to_dst(self.window_rect, self.geometry, dst, self.radius);
        let (cx, cy, hw, hh) = rect_center_half(win_rect_f);
        let gles_frame = R::as_gles_frame(frame);
        let inv = frag_to_output_matrix(gles_frame.projection());
        let uniforms = [
            Uniform::new(
                Cow::Borrowed("frag_to_output"),
                UniformValue::Matrix3x3 {
                    matrices: vec![inv],
                    transpose: false,
                },
            ),
            Uniform::new(Cow::Borrowed("window_rect"), (cx, cy, hw, hh)),
            Uniform::new(
                Cow::Borrowed("shadow_params"),
                (
                    draw_radius,
                    (self.blur * scale_factor).max(1.0),
                    self.offset_y * scale_factor,
                    self.shadow_alpha,
                ),
            ),
        ];
        let buf_size = Size::from((dst.size.w.max(1), dst.size.h.max(1)));
        gles_frame
            .render_pixel_shader_to(
                &self.program,
                src,
                dst,
                buf_size,
                Some(damage),
                1.0,
                &uniforms,
            )
            .map_err(R::from_gles_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mul_mat3_vec3(m: &[f32; 9], v: [f32; 3]) -> [f32; 3] {
        [
            m[0] * v[0] + m[3] * v[1] + m[6] * v[2],
            m[1] * v[0] + m[4] * v[1] + m[7] * v[2],
            m[2] * v[0] + m[5] * v[1] + m[8] * v[2],
        ]
    }

    fn mul_mat3(a: &[f32; 9], b: &[f32; 9]) -> [f32; 9] {
        let mut out = [0.0f32; 9];
        for col in 0..3 {
            let v = mul_mat3_vec3(a, [b[col * 3], b[col * 3 + 1], b[col * 3 + 2]]);
            out[col * 3] = v[0];
            out[col * 3 + 1] = v[1];
            out[col * 3 + 2] = v[2];
        }
        out
    }

    /// Reconstructs Smithay's `GlesFrame::current_projection` for any `Transform`.
    fn smithay_projection(vp_w: i32, vp_h: i32, transform: Transform) -> [f32; 9] {
        let (out_w, out_h) = match transform {
            Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270 => {
                (vp_h, vp_w)
            }
            _ => (vp_w, vp_h),
        };
        let x = 2.0 / out_w as f32;
        let y = 2.0 / out_h as f32;
        // Column-major: col0=(x,0,0), col1=(0,-y,0), col2=(-1,1,1)
        let renderer = [x, 0.0, 0.0, 0.0, -y, 0.0, -1.0, 1.0, 1.0];
        let flip180 = [1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0];
        let t_mat = match transform {
            Transform::Normal => [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            Transform::_90 => [0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            Transform::_180 => [-1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0],
            Transform::_270 => [0.0, 1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            Transform::Flipped => [-1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            Transform::Flipped90 => [0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            Transform::Flipped180 => [1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0],
            Transform::Flipped270 => [0.0, -1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
        };
        mul_mat3(&flip180, &mul_mat3(&t_mat, &renderer))
    }

    #[test]
    fn frag_to_output_inverts_all_eight_transforms() {
        let vp_w = 1920;
        let vp_h = 1080;
        let transforms = [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ];
        let samples = [(0.5f32, 0.5f32), (123.5, 456.5), (950.5, 1020.5)];
        for transform in transforms {
            let proj = smithay_projection(vp_w, vp_h, transform);
            let inv = frag_to_output_matrix(&proj);
            for (ox, oy) in samples {
                let ndc = mul_mat3_vec3(&proj, [ox, oy, 1.0]);
                let frag_x = (ndc[0] * 0.5 + 0.5) * vp_w as f32;
                let frag_y = (ndc[1] * 0.5 + 0.5) * vp_h as f32;
                let back = mul_mat3_vec3(&inv, [frag_x, frag_y, 1.0]);
                assert!(
                    (back[0] - ox).abs() < 1e-3 && (back[1] - oy).abs() < 1e-3,
                    "transform={transform:?} ({ox},{oy}) -> frag=({frag_x},{frag_y}) -> ({},{})",
                    back[0],
                    back[1]
                );
            }
        }
    }

    #[test]
    fn rescaled_clip_maps_proportionally() {
        let clip = Rectangle::new(Point::from((100, 200)), Size::from((800, 600)));
        let unscaled_geo = Rectangle::new(Point::from((100, 240)), Size::from((800, 560)));
        let dst = Rectangle::new(Point::from((50, 120)), Size::from((400, 280)));
        let (mapped, radius) = map_rect_to_dst(clip, unscaled_geo, dst, 12.0);
        assert!((mapped.loc.x - 50.0).abs() < 1e-4);
        assert!((mapped.loc.y - 100.0).abs() < 1e-4);
        assert!((mapped.size.w - 400.0).abs() < 1e-4);
        assert!((mapped.size.h - 300.0).abs() < 1e-4);
        assert!((radius - 6.0).abs() < 1e-4);
    }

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

    #[test]
    fn interior_rect_misses_all_corners() {
        let clip = Rectangle::new(Point::from((0, 0)), Size::from((200, 120)));
        let corners = corner_boxes(clip, 12);
        let interior = Rectangle::new(Point::from((20, 20)), Size::from((160, 80)));
        assert!(rect_contained_in(interior, clip));
        assert_eq!(corner_hit_mask(interior, &corners), 0);

        let top_left = Rectangle::new(Point::from((0, 0)), Size::from((10, 10)));
        assert_eq!(corner_hit_mask(top_left, &corners), 0b0001);
    }
}
