//! Desktop wallpaper: decoding, `cover` scaling and a small per-output cache.
//!
//! The compositor owns the background. Luna's `luna-desktop` surface is a
//! transparent layer, so if Selene draws nothing the desktop stays black. We decode
//! the configured PNG once, scale it to the output's pixel size and then blit it
//! 1:1 every frame. The decoded source and the scaled buffer are both cached and
//! only rebuilt when the file (or the output size) actually changes.
//!
//! Tapeta pulpitu: dekodowanie, skalowanie „cover" i niewielki cache na wyjście.
//! Tło należy do kompozytora — `luna-desktop` jest przezroczystą warstwą, więc bez
//! rysowania tapety pulpit zostałby czarny. Dekodujemy PNG raz, skalujemy do
//! rozmiaru pikseli wyjścia i co klatkę robimy tani blit 1:1. Cache unieważnia
//! się dopiero przy zmianie pliku albo rozmiaru wyjścia.

use std::{
    hash::{Hash, Hasher},
    path::Path,
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

use libluna_render::{wallpaper, ImageData};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                Kind,
            },
            ImportMem, Renderer,
        },
    },
    output::Output,
    utils::{Buffer, Logical, Physical, Rectangle, Size, Transform},
};
use tracing::warn;

use crate::render::CustomRenderElements;

/// How often the config file is re-checked while the compositor runs.
///
/// Jak często sprawdzamy plik konfiguracji w trakcie działania kompozytora.
const STAMP_INTERVAL: Duration = Duration::from_millis(500);

/// The PNG embedded in the binary as a last-resort background.
///
/// Wbudowany PNG używany, gdy użytkownik nie wybrał własnej tapety.
const FALLBACK_PNG: &[u8] = include_bytes!("../../assets/branding/paganlinux.png");

/// Decoded source image, keyed by the config stamp.
///
/// Zdekodowany obraz źródłowy, powiązany z sygnaturą konfiguracji.
struct Source {
    stamp: u64,
    image: Option<std::sync::Arc<ImageData>>,
}

/// Wallpaper scaled for one output size.
///
/// Tapeta przeskalowana pod konkretny rozmiar wyjścia.
struct Scaled {
    stamp: u64,
    size: Size<i32, Physical>,
    buffer: MemoryRenderBuffer,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic inside a render thread must not poison the cache forever.
    //
    // Panika w wątku rysowania nie może zatruć cache na stałe.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn source_cache() -> &'static Mutex<Option<Source>> {
    static CACHE: OnceLock<Mutex<Option<Source>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn scaled_cache() -> &'static Mutex<Vec<Scaled>> {
    static CACHE: OnceLock<Mutex<Vec<Scaled>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn stamp_cache() -> &'static Mutex<Option<(Instant, u64)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, u64)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// A wallpaper buffer together with the sizes it should occupy on screen.
///
/// Bufor tapety wraz z rozmiarami, jakie ma zajmować na ekranie.
type WallpaperBuffer = (MemoryRenderBuffer, Size<i32, Logical>, Size<i32, Physical>);

/// Builds the wallpaper element list for one output frame.
///
/// Returns an empty list when wallpaper is disabled (`SELENE_NO_WALLPAPER`), when
/// the output has no mode yet, or when the texture upload fails. The caller puts
/// these elements at the very end of the frame, so they stay below windows and
/// layer-shell surfaces.
///
/// Buduje elementy tapety dla klatki jednego wyjścia. Pusta lista oznacza brak
/// tapety (wyłączona, brak trybu albo błąd uploadu). Elementy trafiają na sam
/// koniec klatki, czyli pod okna i powierzchnie `wlr-layer-shell`.
pub fn render_elements<R>(output: &Output, renderer: &mut R) -> Vec<CustomRenderElements<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Send + Clone + 'static,
{
    let Some((buffer, logical_size, physical_size)) = wallpaper_buffer(output) else {
        return Vec::new();
    };

    // The buffer is stored at native pixel size with scale 1, so the source rect
    // is the whole buffer while `size` is the logical size on screen.
    //
    // Bufor trzymamy w natywnych pikselach ze skalą 1, więc źródłem jest cały
    // bufor, a `size` to rozmiar logiczny na ekranie.
    let src = Rectangle::<f64, Logical>::from_size(
        (physical_size.w as f64, physical_size.h as f64).into(),
    );

    match MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        (0.0, 0.0),
        &buffer,
        Some(1.0),
        Some(src),
        Some(logical_size),
        Kind::Unspecified,
    ) {
        Ok(element) => vec![CustomRenderElements::Wallpaper(element)],
        Err(err) => {
            warn!(?err, "nie można wgrać tapety do pamięci GPU");
            Vec::new()
        }
    }
}

/// Returns the cached buffer and the size the element should occupy in logical
/// pixels.
///
/// Zwraca bufor z cache oraz rozmiar logiczny, jaki element ma zajmować.
fn wallpaper_buffer(output: &Output) -> Option<WallpaperBuffer> {
    let mode = output.current_mode()?;
    let physical_size = mode.size;
    if physical_size.w <= 0 || physical_size.h <= 0 {
        return None;
    }

    let scale = output.current_scale().fractional_scale();
    let logical_size = physical_size.to_f64().to_logical(scale).to_i32_round();

    let stamp = wallpaper_stamp();
    {
        let mut guard = lock(scaled_cache());
        // Drop buffers from an older wallpaper file before looking for a size.
        //
        // Usuwamy bufory starej tapety, zanim szukamy rozmiaru.
        guard.retain(|scaled| scaled.stamp == stamp);
        if let Some(scaled) = guard.iter().find(|scaled| scaled.size == physical_size) {
            return Some((scaled.buffer.clone(), logical_size, physical_size));
        }
    }

    let source = wallpaper_source(stamp)?;
    let image = wallpaper::cover(&source, physical_size.w as u32, physical_size.h as u32);
    let buffer = MemoryRenderBuffer::from_slice(
        &image.rgba,
        Fourcc::Abgr8888,
        (physical_size.w, physical_size.h),
        1,
        Transform::Normal,
        Some(vec![Rectangle::<i32, Buffer>::from_size(
            (physical_size.w, physical_size.h).into(),
        )]),
    );

    let mut guard = lock(scaled_cache());
    guard.retain(|scaled| scaled.stamp == stamp);
    guard.push(Scaled {
        stamp,
        size: physical_size,
        buffer: buffer.clone(),
    });
    Some((buffer, logical_size, physical_size))
}

/// Loads (or reuses) the decoded source image for the given stamp.
///
/// Wczytuje (albo bierze z cache) zdekodowany obraz dla podanej sygnatury.
fn wallpaper_source(stamp: u64) -> Option<std::sync::Arc<ImageData>> {
    {
        let guard = lock(source_cache());
        if let Some(source) = guard.as_ref() {
            if source.stamp == stamp {
                return source.image.clone();
            }
        }
    }

    let image = if std::env::var_os("SELENE_NO_WALLPAPER").is_some() {
        None
    } else {
        configured_image()
            .or_else(fallback_image)
            .map(std::sync::Arc::new)
    };

    let mut guard = lock(source_cache());
    *guard = Some(Source {
        stamp,
        image: image.clone(),
    });
    image
}

/// User-selected wallpaper from `LUNA_WALLPAPER`, `SELENE_WALLPAPER` or
/// `~/.config/luna/wallpaper.conf`.
///
/// Tapeta wybrana przez użytkownika — zmienne środowiskowe albo plik konfiguracji.
fn configured_image() -> Option<ImageData> {
    let path = wallpaper::configured_path()?;
    match wallpaper::load_path(&path) {
        Some(image) => Some(image),
        None => {
            warn!(path = %path.display(), "nie można wczytać tapety, używam wbudowanej");
            None
        }
    }
}

/// The built-in background shipped with Selene.
///
/// Wbudowane tło dostarczane razem z Selene.
fn fallback_image() -> Option<ImageData> {
    wallpaper::decode_png(FALLBACK_PNG)
}

/// Cheap change detector for the wallpaper config and file.
///
/// Sygnatura zmienia się przy podmianie pliku tapety albo zapisie konfiguracji.
/// Sprawdzanie jest ograniczone do jednego razu na `STAMP_INTERVAL`, żeby nie
/// wykonywać `stat` w każdej klatce.
fn wallpaper_stamp() -> u64 {
    {
        let guard = lock(stamp_cache());
        if let Some((checked_at, stamp)) = *guard {
            if checked_at.elapsed() < STAMP_INTERVAL {
                return stamp;
            }
        }
    }

    let stamp = compute_stamp();
    *lock(stamp_cache()) = Some((Instant::now(), stamp));
    stamp
}

fn compute_stamp() -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for var in ["LUNA_WALLPAPER", "SELENE_WALLPAPER", "SELENE_NO_WALLPAPER"] {
        std::env::var_os(var).hash(&mut hasher);
    }
    if let Some(config) = wallpaper::config_path() {
        hash_metadata(&config, &mut hasher);
    }
    if let Some(path) = wallpaper::configured_path() {
        path.hash(&mut hasher);
        hash_metadata(&path, &mut hasher);
    }
    hasher.finish()
}

fn hash_metadata(path: &Path, hasher: &mut impl Hasher) {
    if let Ok(meta) = std::fs::metadata(path) {
        meta.modified().ok().hash(hasher);
        meta.len().hash(hasher);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_wallpaper_decodes_and_covers() {
        let image = fallback_image().expect("wbudowana tapeta powinna się zdekodować");
        assert!(image.width > 0 && image.height > 0);

        let scaled = wallpaper::cover(&image, 64, 48);
        assert_eq!((scaled.width, scaled.height), (64, 48));
        assert_eq!(scaled.rgba.len(), 64 * 48 * 4);
        // Tapeta musi być nieprzezroczysta, inaczej pulpit prześwituje na czarno.
        assert!(scaled.rgba.chunks_exact(4).all(|pixel| pixel[3] == 0xff));
    }
}
