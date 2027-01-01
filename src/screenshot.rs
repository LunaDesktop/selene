//! One-shot screenshot capture for the compositor shortcut (`Super+F12`).
//!
//! The capture renders the current frame — cursor included — into an offscreen
//! GLES texture, reads it back and writes a PNG. Doing it in the compositor keeps
//! the feature independent of `wlr-screencopy` clients and works identically in
//! the DRM and nested `winit` backends.
//!
//! Jednorazowy zrzut ekranu dla skrótu kompozytora (`Super+F12`). Przechwycenie
//! renderuje bieżącą klatkę — razem z kursorem — do tekstury GLES poza ekranem,
//! odczytuje ją i zapisuje PNG. Dzięki temu funkcja nie zależy od klientów
//! `wlr-screencopy` i działa tak samo na DRM i w zagnieżdżonym `winit`.

use std::{
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            damage::OutputDamageTracker,
            element::{utils::RescaleRenderElement, AsRenderElements},
            gles::GlesTexture,
            Color32F, ExportMem, ImportAll, ImportMem, Offscreen, Renderer, TextureMapping,
        },
    },
    desktop::space::SpaceElement,
    output::Output,
    utils::{Buffer, Physical, Rectangle, Size},
};

use crate::{
    render::{CustomRenderElements, OutputRenderElements},
    wm::{rounded::AsGlesRenderer, WindowElement, WindowRenderElement},
};

/// Largest window-preview thumbnail sent to the shell (physical pixels).
///
/// Największa miniatura podglądu okna wysyłana do powłoki (piksele fizyczne).
const PREVIEW_MAX_W: f64 = 480.0;
const PREVIEW_MAX_H: f64 = 300.0;

/// Opaque backdrop behind a preview thumbnail.
///
/// Nieprzezroczyste tło pod miniaturą podglądu.
const PREVIEW_CLEAR: Color32F = Color32F::new(0.08, 0.09, 0.12, 1.0);

/// Where the current window preview is written (single, reused file).
///
/// Gdzie zapisywany jest bieżący podgląd okna (jeden, wielokrotnie używany plik).
pub fn preview_path() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime).join("luna-window-preview.png");
    }
    // Bez XDG_RUNTIME_DIR nie piszemy do współdzielonego /tmp pod stałą nazwą.
    let uid = std::fs::metadata("/proc/self")
        .map(|metadata| metadata.uid())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("luna-preview-{uid}"));
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    dir.join("luna-window-preview.png")
}

/// Where a new screenshot should be written.
///
/// Gdzie zapisać nowy zrzut ekranu.
pub fn next_path() -> PathBuf {
    let dir = std::env::var_os("XDG_PICTURES_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join("Pictures"))
        })
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&dir);

    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    // Several outputs can be queued in the same millisecond ("all screens"), so
    // a counter keeps every file distinct.
    //
    // Kilka wyjść może trafić do kolejki w tej samej milisekundzie („wszystkie
    // ekrany”), więc licznik zapewnia unikalną nazwę każdego pliku.
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("Screenshot_{millis}_{sequence}.png"))
}

/// Captures the given element list into an offscreen framebuffer and saves a PNG.
///
/// `output` provides the current mode, scale and transform, so the file matches
/// exactly what the screen shows. On failure the error is human-readable and the
/// compositor keeps running.
///
/// Przechwytuje podaną listę elementów do framebuffera poza ekranem i zapisuje
/// PNG. `output` daje bieżący tryb, skalę i obrót, więc plik wygląda dokładnie
/// jak ekran. Błąd jest czytelny dla człowieka, a kompozytor działa dalej.
pub fn capture<R>(
    renderer: &mut R,
    output: &Output,
    elements: &[OutputRenderElements<R, WindowRenderElement<R>>],
    clear_color: Color32F,
    path: &Path,
    flip_readback: bool,
    crop: Option<Rectangle<i32, Physical>>,
) -> Result<(), String>
where
    R: Renderer + ImportAll + ImportMem + ExportMem + Offscreen<GlesTexture> + AsGlesRenderer,
    R::TextureId: Clone + Send + 'static,
{
    render_to_file(
        renderer,
        output,
        elements,
        clear_color,
        path,
        flip_readback,
        crop,
        false,
    )?;

    // Ask the Luna shell to show the toast. We deliberately do not rely on the
    // external `notify-send`: it is missing on many minimal installs, and its
    // absence silently swallowed the notification. The shell already owns the
    // notification UI, so a single line on its socket is enough.
    //
    // Prosimy powłokę Luny o pokazanie powiadomienia. Nie zależymy od
    // zewnętrznego `notify-send`: brakuje go w wielu minimalnych instalacjach,
    // a jego brak po cichu gubił powiadomienie. Powłoka ma już UI powiadomień,
    // więc wystarczy jedna linia na jej gniazdku.
    let saved = path.to_path_buf();
    std::thread::spawn(move || notify_shell(&saved));
    Ok(())
}

/// Captures one window, scaled down to fit the taskbar hover preview.
///
/// The window is rendered alone (no wallpaper, no other windows) at the
/// top-left corner of an offscreen buffer and cropped to its scaled size.
///
/// Przechwytuje jedno okno, pomniejszone tak, żeby pasowało do podglądu nad
/// paskiem zadań. Okno rysujemy samo (bez tapety i innych okien) w lewym górnym
/// rogu bufora poza ekranem i przycinamy do przeskalowanego rozmiaru.
pub fn capture_window<R>(
    renderer: &mut R,
    output: &Output,
    window: &WindowElement,
    path: &Path,
    flip_readback: bool,
) -> Result<(), String>
where
    R: Renderer + ImportAll + ImportMem + ExportMem + Offscreen<GlesTexture> + AsGlesRenderer,
    R::TextureId: Clone + Send + 'static,
{
    let scale = output.current_scale().fractional_scale();
    let geometry = window.geometry();
    let native_w = (geometry.size.w.max(1) as f64) * scale;
    let native_h = (geometry.size.h.max(1) as f64) * scale;
    let factor = (PREVIEW_MAX_W / native_w)
        .min(PREVIEW_MAX_H / native_h)
        .min(1.0);
    let width = (native_w * factor).round().max(1.0) as i32;
    let height = (native_h * factor).round().max(1.0) as i32;

    // Rescaling around the origin keeps the window in the top-left corner; the
    // crop below then covers exactly the scaled window.
    //
    // Przeskalowanie względem początku zostawia okno w lewym górnym rogu;
    // przycięcie poniżej obejmuje dokładnie przeskalowane okno.
    let rendered: Vec<WindowRenderElement<R>> =
        AsRenderElements::<R>::render_elements(window, renderer, (0, 0).into(), scale.into(), 1.0);
    let elements: Vec<OutputRenderElements<R, WindowRenderElement<R>>> = rendered
        .into_iter()
        .map(|element| {
            OutputRenderElements::from(CustomRenderElements::ScaledWindow(
                RescaleRenderElement::from_element(element, (0, 0).into(), factor),
            ))
        })
        .collect();

    render_to_file(
        renderer,
        output,
        &elements,
        PREVIEW_CLEAR,
        path,
        flip_readback,
        Some(Rectangle::from_size((width, height).into())),
        true,
    )
}

/// One frame read back from an offscreen render (top-down RGBA).
///
/// Jedna klatka odczytana z renderu poza ekranem (RGBA od góry).
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Renders `elements` offscreen and reads the pixels back as RGBA.
///
/// Renderuje `elements` poza ekranem i odczytuje piksele jako RGBA. Wspólna
/// ścieżka dla zrzutów (PNG) i nagrywania (strumień klatek do `ffmpeg`).
#[allow(clippy::too_many_arguments)]
pub fn capture_rgba<R>(
    renderer: &mut R,
    output: &Output,
    elements: &[OutputRenderElements<R, WindowRenderElement<R>>],
    clear_color: Color32F,
    flip_readback: bool,
    crop: Option<Rectangle<i32, Physical>>,
) -> Result<CapturedFrame, String>
where
    R: Renderer + ImportAll + ImportMem + ExportMem + Offscreen<GlesTexture> + AsGlesRenderer,
    R::TextureId: Clone + Send + 'static,
{
    let mode = output
        .current_mode()
        .ok_or_else(|| "wyjście nie ma bieżącego trybu".to_owned())?;
    let size: Size<i32, Buffer> = Size::from((mode.size.w, mode.size.h));
    let mut target = renderer
        .create_buffer(Fourcc::Abgr8888, size)
        .map_err(|err| format!("nie można utworzyć bufora zrzutu: {err}"))?;
    capture_rgba_into(
        renderer,
        &mut target,
        output,
        elements,
        clear_color,
        flip_readback,
        crop,
    )
}

/// Reads a frame back from an existing offscreen buffer.
///
/// Odczytuje klatkę z istniejącego bufora poza ekranem. Rekorder trzyma ten
/// bufor między klatkami, żeby nie alokować tekstury 30 razy na sekundę.
#[allow(clippy::too_many_arguments)]
pub fn capture_rgba_into<R>(
    renderer: &mut R,
    target: &mut GlesTexture,
    output: &Output,
    elements: &[OutputRenderElements<R, WindowRenderElement<R>>],
    clear_color: Color32F,
    flip_readback: bool,
    crop: Option<Rectangle<i32, Physical>>,
) -> Result<CapturedFrame, String>
where
    R: Renderer + ImportAll + ImportMem + ExportMem + Offscreen<GlesTexture> + AsGlesRenderer,
    R::TextureId: Clone + Send + 'static,
{
    let mode = output
        .current_mode()
        .ok_or_else(|| "wyjście nie ma bieżącego trybu".to_owned())?;
    let size: Size<i32, Buffer> = Size::from((mode.size.w, mode.size.h));
    let format = Fourcc::Abgr8888;

    let mut framebuffer = renderer
        .bind(target)
        .map_err(|err| format!("nie można związać bufora zrzutu: {err}"))?;

    // A fresh tracker has no accumulated damage, so the first frame is drawn in
    // full, including the wallpaper and every window.
    //
    // Świeży tracker nie ma nagromadzonych uszkodzeń, więc pierwsza klatka jest
    // rysowana w całości — z tapetą i wszystkimi oknami.
    let mut tracker = OutputDamageTracker::from_output(output);
    tracker
        .render_output(renderer, &mut framebuffer, 0, elements, clear_color)
        .map_err(|err| match err {
            smithay::backend::renderer::damage::Error::Rendering(err) => {
                format!("renderowanie zrzutu nie powiodło się: {err}")
            }
            other => format!("renderowanie zrzutu nie powiodło się: {other:?}"),
        })?;

    let region = Rectangle::from_size(size);
    let mapping = renderer
        .copy_framebuffer(&framebuffer, region, format)
        .map_err(|err| format!("odczyt klatki nie powiódł się: {err}"))?;
    let flipped = mapping.flipped();
    let data = renderer
        .map_texture(&mapping)
        .map_err(|err| format!("mapowanie klatki nie powiodło się: {err}"))?;

    let width = size.w as usize;
    let height = size.h as usize;
    let mut rgba = data.to_vec();
    // The GLES readback is bottom-up, but the multi-GPU path used by the DRM
    // backend returns rows top-down already. Callers say which one they get;
    // flipping only the bottom-up case keeps both backends upright.
    //
    // Odczyt GLES jest od dołu, ale ścieżka multi-GPU w backendzie DRM zwraca
    // wiersze już od góry. Wywołujący mówi, który wariant dostaje; odwracamy
    // tylko wariant „od dołu”, więc oba backendy są poprawnie zorientowane.
    if flipped && flip_readback {
        flip_rows(&mut rgba, width * 4, height);
    }

    // Crop to the selected region when capturing a screenshot of an area.
    //
    // Przycinamy do zaznaczonego obszaru przy zrzucie wycinka.
    let (out_w, out_h, rgba) = if let Some(c) = crop {
        let x = c.loc.x.clamp(0, size.w.max(0)) as usize;
        let y = c.loc.y.clamp(0, size.h.max(0)) as usize;
        let cw = c.size.w.max(1).min(size.w - x as i32).max(1) as usize;
        let ch = c.size.h.max(1).min(size.h - y as i32).max(1) as usize;
        let mut out = Vec::with_capacity(cw * ch * 4);
        for row in 0..ch {
            let start = ((y + row) * width + x) * 4;
            out.extend_from_slice(&rgba[start..start + cw * 4]);
        }
        (cw as u32, ch as u32, out)
    } else {
        (size.w as u32, size.h as u32, rgba)
    };
    Ok(CapturedFrame {
        width: out_w,
        height: out_h,
        rgba,
    })
}

/// Renders `elements` offscreen, reads the pixels back and writes a PNG.
///
/// Renderuje `elements` poza ekranem, odczytuje piksele i zapisuje PNG.
#[allow(clippy::too_many_arguments)]
fn render_to_file<R>(
    renderer: &mut R,
    output: &Output,
    elements: &[OutputRenderElements<R, WindowRenderElement<R>>],
    clear_color: Color32F,
    path: &Path,
    flip_readback: bool,
    crop: Option<Rectangle<i32, Physical>>,
    overwrite: bool,
) -> Result<(), String>
where
    R: Renderer + ImportAll + ImportMem + ExportMem + Offscreen<GlesTexture> + AsGlesRenderer,
    R::TextureId: Clone + Send + 'static,
{
    let frame = capture_rgba(renderer, output, elements, clear_color, flip_readback, crop)?;
    let png = libluna_render::wallpaper::encode_png_rgba(&frame.rgba, frame.width, frame.height)
        .ok_or_else(|| "nie można zakodować PNG".to_owned())?;
    write_screenshot(path, &png, overwrite)
        .map_err(|err| format!("nie można zapisać {}: {err}", path.display()))?;
    Ok(())
}

/// Zapisuje plik bez podążania za symlinkiem; zrzuty nie nadpisują istniejących.
fn write_screenshot(path: &Path, data: &[u8], overwrite: bool) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).mode(0o600);
    if overwrite {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    // Linux: O_NOFOLLOW — atakujący nie podstawi dowiązania do /etc/shadow.
    #[cfg(target_os = "linux")]
    options.custom_flags(0o400000);
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.flush()
}

/// Tells `luna-shell` that a screenshot was written so it can show a toast.
///
/// Informuje `luna-shell`, że zrzut został zapisany, żeby pokazał powiadomienie.
fn notify_shell(path: &Path) {
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return;
    };
    let socket = Path::new(&runtime).join("luna-shell.sock");
    if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&socket) {
        use std::io::Write;
        let _ = writeln!(stream, "screenshot\t{}", path.display());
    }
}

/// Tells `luna-shell` that a window preview is ready for request `nonce`.
///
/// Informuje `luna-shell`, że podgląd okna dla żądania `nonce` jest gotowy.
pub fn notify_preview(nonce: u64, path: &Path) {
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return;
    };
    let socket = Path::new(&runtime).join("luna-shell.sock");
    if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&socket) {
        use std::io::Write;
        let _ = writeln!(stream, "preview\t{nonce}\t{}", path.display());
    }
}

/// Reverses the row order in place (GL readback is bottom-up).
///
/// Odwraca kolejność wierszy w miejscu (odczyt GL jest od dołu).
fn flip_rows(data: &mut [u8], row_bytes: usize, height: usize) {
    if row_bytes == 0 || height < 2 {
        return;
    }
    // Swapping row slices moves only the slice headers, not millions of pixels.
    //
    // Zamiana wierszy przesuwa tylko nagłówki slice'ów, a nie miliony pikseli.
    let mut rows: Vec<&mut [u8]> = data.chunks_exact_mut(row_bytes).collect();
    let count = rows.len();
    for row in 0..count / 2 {
        rows.swap(row, count - 1 - row);
    }
}
