//! Software-rendered switcher shell.
//!
//! The compositor has no font/text stack of its own, so the switcher chrome is
//! drawn on the CPU with the same `libluna-render` pipeline Luna's shell uses.
//! One buffer holds both rounded panes — the list card on the left and the
//! preview well on the right — plus the row text. The live preview window is a
//! GPU element drawn on top of the well. The buffer is cached until the
//! selection, the titles or the geometry change.
//!
//! Obudowa przełącznika rysowana programowo. Kompozytor nie ma własnego stosu
//! tekstu, więc obudowa powstaje na CPU tym samym potokiem `libluna-render`,
//! którego używa powłoka Luny. Jeden bufor zawiera oba zaokrąglone panele —
//! kartę z listą po lewej i wnękę podglądu po prawej — oraz tekst wierszy.
//! Żywe okno podglądu jest elementem GPU rysowanym na wnęce. Bufor jest
//! cache'owany, dopóki nie zmieni się zaznaczenie, tytuły lub geometria.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::{Mutex, MutexGuard, OnceLock},
    time::SystemTime,
};

use libluna_core::{
    style::weight, Color, CompositorSettings, IconTheme, Point as UiPoint, Rect as UiRect, Theme,
};
use libluna_render::{Scene, SoftwareRenderer, TextRun};
use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    utils::{Logical, Rectangle, Transform},
};

/// One row of the card: the clickable rectangle plus the two text lines.
///
/// Jeden wiersz karty: klikalny prostokąt oraz dwie linie tekstu.
#[derive(Debug, Clone)]
pub struct CardRow {
    /// Global logical rectangle of the row.
    ///
    /// Globalny logiczny prostokąt wiersza.
    pub rect: Rectangle<i32, Logical>,
    pub title: String,
    pub subtitle: String,
}

struct Cache {
    key: u64,
    buffer: MemoryRenderBuffer,
    /// Logical rectangle the cached buffer covers.
    ///
    /// Logiczny prostokąt objęty buforem z cache.
    rect: Rectangle<i32, Logical>,
}

fn cache() -> &'static Mutex<Option<Cache>> {
    static CACHE: OnceLock<Mutex<Option<Cache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn lock(mutex: &Mutex<Option<Cache>>) -> MutexGuard<'_, Option<Cache>> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Cached `compositor.conf` reload, keyed by the file mtime.
///
/// Cache przeładowania `compositor.conf`, oparty o mtime pliku.
struct Tuning {
    stamp: Option<SystemTime>,
    settings: CompositorSettings,
}

fn tuning_cache() -> &'static Mutex<Tuning> {
    static CACHE: OnceLock<Mutex<Tuning>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(Tuning {
            stamp: None,
            settings: CompositorSettings::default(),
        })
    })
}

fn tuning_stamp() -> Option<SystemTime> {
    CompositorSettings::config_path()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
}

/// Current `compositor.conf`, reloaded when its mtime changes.
///
/// Bieżący `compositor.conf`, przeładowany po zmianie mtime.
pub fn tuning() -> CompositorSettings {
    let stamp = tuning_stamp();
    {
        let cache = tuning_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.stamp == stamp {
            return cache.settings;
        }
    }
    let settings = CompositorSettings::load();
    let mut cache = tuning_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.stamp = stamp;
    cache.settings = settings;
    settings
}

/// Switcher open cooldown from `compositor.conf`.
///
/// Cooldown otwarcia przełącznika z `compositor.conf`.
pub fn cooldown() -> std::time::Duration {
    std::time::Duration::from_millis(tuning().switcher_cooldown_ms())
}

/// Preview height relative to the card from `compositor.conf`.
///
/// Wysokość podglądu względem karty z `compositor.conf`.
pub fn preview_scale() -> f64 {
    tuning().switcher_preview_scale()
}

/// Bounding rectangle of the two panes.
///
/// Prostokąt obejmujący oba panele.
fn shell_rect(
    card: Rectangle<i32, Logical>,
    preview: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let left = card.loc.x.min(preview.loc.x);
    let top = card.loc.y.min(preview.loc.y);
    let right = (card.loc.x + card.size.w).max(preview.loc.x + preview.size.w);
    let bottom = (card.loc.y + card.size.h).max(preview.loc.y + preview.size.h);
    Rectangle::new((left, top).into(), (right - left, bottom - top).into())
}

fn signature(
    shell: Rectangle<i32, Logical>,
    card: Rectangle<i32, Logical>,
    preview: Rectangle<i32, Logical>,
    rows: &[CardRow],
    selected: usize,
    scale: f64,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    shell.size.w.hash(&mut hasher);
    shell.size.h.hash(&mut hasher);
    card.size.w.hash(&mut hasher);
    card.size.h.hash(&mut hasher);
    (preview.loc.x - shell.loc.x).hash(&mut hasher);
    preview.size.w.hash(&mut hasher);
    preview.size.h.hash(&mut hasher);
    selected.hash(&mut hasher);
    scale.to_bits().hash(&mut hasher);
    for row in rows {
        row.rect.loc.x.hash(&mut hasher);
        row.rect.loc.y.hash(&mut hasher);
        row.rect.size.w.hash(&mut hasher);
        row.rect.size.h.hash(&mut hasher);
        row.title.hash(&mut hasher);
        row.subtitle.hash(&mut hasher);
    }
    hasher.finish()
}

/// Returns a cached GPU buffer for the switcher shell, rendering on a miss.
///
/// Zwraca bufor GPU obudowy przełącznika z cache, rysując go przy chybieniu.
pub fn shell_buffer(
    card: Rectangle<i32, Logical>,
    preview: Rectangle<i32, Logical>,
    rows: &[CardRow],
    selected: usize,
    scale: f64,
) -> Option<(MemoryRenderBuffer, Rectangle<i32, Logical>)> {
    let shell = shell_rect(card, preview);
    let key = signature(shell, card, preview, rows, selected, scale);
    {
        let guard = lock(cache());
        if let Some(cached) = guard.as_ref() {
            if cached.key == key {
                return Some((cached.buffer.clone(), cached.rect));
            }
        }
    }

    let phys_w = (shell.size.w as f64 * scale).round() as i32;
    let phys_h = (shell.size.h as f64 * scale).round() as i32;
    if phys_w <= 0 || phys_h <= 0 {
        return None;
    }

    let rgba = render(
        shell,
        card,
        preview,
        rows,
        selected,
        scale,
        phys_w as u32,
        phys_h as u32,
    );
    // `None` opaque regions: the shell has transparent gaps and rounded corners,
    // so the renderer must blend it instead of treating the buffer as opaque.
    //
    // Brak regionów nieprzezroczystych: obudowa ma przezroczyste przerwy i
    // zaokrąglone rogi, więc renderer musi ją mieszać, a nie traktować jak kryjącą.
    let buffer = MemoryRenderBuffer::from_slice(
        &rgba,
        Fourcc::Abgr8888,
        (phys_w, phys_h),
        1,
        Transform::Normal,
        None,
    );

    *lock(cache()) = Some(Cache {
        key,
        buffer: buffer.clone(),
        rect: shell,
    });
    Some((buffer, shell))
}

#[allow(clippy::too_many_arguments)]
fn render(
    shell: Rectangle<i32, Logical>,
    card: Rectangle<i32, Logical>,
    preview: Rectangle<i32, Logical>,
    rows: &[CardRow],
    selected: usize,
    scale: f64,
    phys_w: u32,
    phys_h: u32,
) -> Vec<u8> {
    let theme = Theme::dark();
    let mut renderer = SoftwareRenderer::new(phys_w, phys_h);
    let mut scene = Scene::new();

    let radius = 18.0;

    // The two panes are drawn into one buffer so their rounded corners match and
    // the gap between them stays transparent for the dimmed wallpaper.
    //
    // Oba panele trafiają do jednego bufora, żeby ich zaokrąglenia były spójne,
    // a przerwa między nimi pozostała przezroczysta dla przygaszonej tapety.
    let card_x = (card.loc.x - shell.loc.x) as f64;
    let card_y = (card.loc.y - shell.loc.y) as f64;
    scene.fill_rounded_rect(
        UiRect::from_xywh(card_x, card_y, card.size.w as f64, card.size.h as f64),
        radius,
        theme.colors.card_bg,
    );

    let preview_x = (preview.loc.x - shell.loc.x) as f64;
    let preview_y = (preview.loc.y - shell.loc.y) as f64;
    scene.fill_rounded_rect(
        UiRect::from_xywh(
            preview_x,
            preview_y,
            preview.size.w as f64,
            preview.size.h as f64,
        ),
        radius,
        theme.colors.view_bg,
    );

    let title_size = theme.typography.body.size;
    let subtitle_size = theme.typography.caption.size;

    for (index, row) in rows.iter().enumerate() {
        let lx = (row.rect.loc.x - shell.loc.x) as f64;
        let ly = (row.rect.loc.y - shell.loc.y) as f64;
        let rw = row.rect.size.w as f64;
        let rh = row.rect.size.h as f64;
        let is_selected = index == selected;

        if is_selected {
            // Miękka poświata wokół zaznaczonego wiersza — ten sam znacznik
            // co przy aktywnym oknie w panelu (czytelny przy Alt+Tab/Overview).
            for step in 0..3 {
                let grow = 5.0 - step as f64 * 1.5;
                let alpha = 0.05 + step as f32 * 0.03;
                scene.fill_rounded_rect(
                    UiRect::from_xywh(lx - grow, ly - grow, rw + 2.0 * grow, rh + 2.0 * grow),
                    13.0,
                    theme.colors.accent.with_alpha(alpha),
                );
            }
            scene.fill_rounded_rect(UiRect::from_xywh(lx, ly, rw, rh), 10.0, theme.colors.accent);
        }

        let fg = if is_selected {
            theme.colors.accent_fg
        } else {
            theme.colors.text
        };

        // Rounded badge with the same vector icon the taskbar/launcher use, so
        // the switcher matches the rest of Luna without an external icon theme.
        //
        // Zaokrąglona plakietka z tą samą ikoną wektorową co taskbar/launcher,
        // dzięki czemu przełącznik pasuje do resztę Luny bez zewnętrznego motywu.
        let badge = (rh - 16.0).clamp(24.0, 40.0);
        let bx = lx + 8.0;
        let by = ly + (rh - badge) / 2.0;
        let badge_color = if is_selected {
            theme.colors.accent_fg.with_alpha(0.22)
        } else {
            theme.colors.shade
        };
        scene.fill_rounded_rect(
            UiRect::from_xywh(bx, by, badge, badge),
            badge * 0.28,
            badge_color,
        );
        let icon = libluna_widgets::icon_for_hint(&row.subtitle, &row.title, None, &[], "");
        let icon_size = badge * 0.64;
        let icon_rect = UiRect::from_xywh(
            bx + (badge - icon_size) / 2.0,
            by + (badge - icon_size) / 2.0,
            icon_size,
            icon_size,
        );
        {
            let text_engine = renderer.text_layout();
            let mut paint = libluna_widgets::PaintCtx::new(&mut scene, &theme, text_engine);
            libluna_widgets::paint_icon_themed(
                &mut paint,
                icon,
                icon_rect,
                fg,
                IconTheme::Monochrome,
            );
        }

        let text_x = bx + badge + 12.0;
        let avail = (lx + rw - 10.0 - text_x).max(12.0);
        let title = fit(&renderer, &row.title, avail, title_size, weight::MEDIUM);
        let subtitle = fit(
            &renderer,
            &row.subtitle,
            avail,
            subtitle_size,
            weight::NORMAL,
        );

        let block = title_size + 4.0 + subtitle_size;
        let top = ly + (rh - block) / 2.0;
        scene.text(
            TextRun::new(
                UiPoint::new(text_x, top + title_size * 0.9),
                title,
                title_size,
            )
            .with_weight(weight::MEDIUM)
            .with_color(fg),
        );
        let subtitle_color = if is_selected {
            theme.colors.accent_fg.with_alpha(0.85)
        } else {
            theme.colors.dim_text
        };
        scene.text(
            TextRun::new(
                UiPoint::new(text_x, top + title_size + 4.0 + subtitle_size * 0.9),
                subtitle,
                subtitle_size,
            )
            .with_color(subtitle_color),
        );
    }

    renderer.draw(&scene, scale, Color::TRANSPARENT);
    renderer.data().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    #[test]
    fn panes_are_opaque_but_the_gap_and_corners_are_transparent() {
        let card = Rectangle::new((0, 0).into(), Size::from((120, 80)));
        let preview = Rectangle::new((140, 0).into(), Size::from((200, 80)));
        let shell = shell_rect(card, preview);
        assert_eq!(shell.size.w, 340);
        let rgba = render(shell, card, preview, &[], 0, 1.0, 340, 80);
        assert_eq!(rgba.len(), 340 * 80 * 4);

        let alpha_at = |x: usize, y: usize| rgba[(y * 340 + x) * 4 + 3];
        // Rounded corner and the gap between the panes stay transparent.
        //
        // Zaokrąglony róg i przerwa między panelami pozostają przezroczyste.
        assert_eq!(alpha_at(0, 0), 0, "corner should be transparent");
        assert_eq!(alpha_at(130, 40), 0, "gap should be transparent");
        // Both pane centres are opaque.
        assert_eq!(alpha_at(60, 40), 255, "card centre should be opaque");
        assert_eq!(alpha_at(240, 40), 255, "preview centre should be opaque");
    }
}

/// Truncates `text` with an ellipsis so it fits in `max_w` logical pixels.
///
/// Skraca `text` wielokropkiem, żeby zmieścił się w `max_w` pikselach logicznych.
pub(super) fn fit(
    renderer: &SoftwareRenderer,
    text: &str,
    max_w: f64,
    size: f64,
    weight: u16,
) -> String {
    if renderer.measure_text(text, size, weight).width <= max_w {
        return text.to_owned();
    }
    let ellipsis = "…";
    let ellipsis_w = renderer.measure_text(ellipsis, size, weight).width;
    let mut out = String::new();
    for ch in text.chars() {
        out.push(ch);
        if renderer.measure_text(&out, size, weight).width + ellipsis_w > max_w {
            out.pop();
            break;
        }
    }
    out.push('…');
    out
}
