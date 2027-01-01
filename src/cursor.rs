//! XCursor loading with a built-in fallback arrow.
//!
//! Ładowanie motywu XCursor i wbudowana strzałka na wypadek,
//! gdy w systemie nie ma żadnego motywu.
//!
//! Theme and size come from `~/.config/luna/cursor.conf` (with the active theme
//! package's `assets.cursor_theme` as default) and can change without restart.

use std::{
    io::Read,
    time::{Duration, Instant, SystemTime},
};

use tracing::warn;
use xcursor::{
    parser::{parse_xcursor, Image},
    CursorTheme,
};

static FALLBACK_CURSOR_DATA: &[u8] = include_bytes!("../resources/cursor.rgba");

pub struct Cursor {
    icons: Vec<Image>,
    size: u32,
    cursor_stamp: Option<SystemTime>,
    theme_stamp: Option<SystemTime>,
    checked: Instant,
}

impl Cursor {
    pub fn load() -> Cursor {
        let settings = libluna_core::CursorSettings::load();
        let choice = settings.effective_current();
        libluna_core::cursor::apply_globally(&choice);
        let name = choice.name.clone();
        let size = choice.size;

        let theme = CursorTheme::load(&name);
        let icons = load_icon(&theme)
            .map_err(|err| warn!("Unable to load xcursor: {}, using fallback cursor", err))
            .unwrap_or_else(|_| {
                vec![Image {
                    size: 32,
                    width: 64,
                    height: 64,
                    xhot: 1,
                    yhot: 1,
                    delay: 1,
                    pixels_rgba: Vec::from(FALLBACK_CURSOR_DATA),
                    pixels_argb: vec![], //unused
                }]
            });

        Cursor {
            icons,
            size,
            cursor_stamp: file_stamp(libluna_core::CursorSettings::config_path().as_deref()),
            theme_stamp: file_stamp(libluna_core::ThemeSettings::config_path().as_deref()),
            checked: Instant::now(),
        }
    }

    /// Reloads when `cursor.conf` / `theme.conf` changed (checked max once per second).
    pub fn refresh(&mut self) -> bool {
        if self.checked.elapsed() < Duration::from_secs(1) {
            return false;
        }
        self.checked = Instant::now();
        let cursor_stamp = file_stamp(libluna_core::CursorSettings::config_path().as_deref());
        let theme_stamp = file_stamp(libluna_core::ThemeSettings::config_path().as_deref());
        if cursor_stamp == self.cursor_stamp && theme_stamp == self.theme_stamp {
            return false;
        }
        *self = Cursor::load();
        true
    }

    /// Returns `(frame_index, &Image)` without cloning the 16 KiB RGBA pixel buffer every frame.
    pub fn get_image_ref(&self, scale: u32, time: Duration) -> (usize, &Image) {
        let size = self.size * scale;
        frame_ref(time.as_millis() as u32, size, &self.icons)
    }

    #[allow(dead_code)]
    pub fn get_image(&self, scale: u32, time: Duration) -> Image {
        self.get_image_ref(scale, time).1.clone()
    }
}

fn file_stamp(path: Option<&std::path::Path>) -> Option<SystemTime> {
    path.and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
}

fn nearest_indexed(size: u32, images: &[Image]) -> impl Iterator<Item = (usize, &Image)> {
    // Follow the nominal size of the cursor to choose the nearest
    let nearest_image = images
        .iter()
        .min_by_key(|image| (size as i32 - image.size as i32).abs())
        .unwrap();

    images.iter().enumerate().filter(move |(_, image)| {
        image.width == nearest_image.width && image.height == nearest_image.height
    })
}

fn frame_ref(mut millis: u32, size: u32, images: &[Image]) -> (usize, &Image) {
    let total = nearest_indexed(size, images).fold(0, |acc, (_, image)| acc + image.delay);
    if total == 0 {
        return nearest_indexed(size, images).next().unwrap();
    }
    millis %= total;

    for (idx, img) in nearest_indexed(size, images) {
        if millis < img.delay {
            return (idx, img);
        }
        millis -= img.delay;
    }

    unreachable!()
}

#[derive(thiserror::Error, Debug)]
enum Error {
    #[error("Theme has no default cursor")]
    NoDefaultCursor,
    #[error("Error opening xcursor file: {0}")]
    File(#[from] std::io::Error),
    #[error("Failed to parse XCursor file")]
    Parse,
}

fn load_icon(theme: &CursorTheme) -> Result<Vec<Image>, Error> {
    let icon_path = theme.load_icon("default").ok_or(Error::NoDefaultCursor)?;
    let mut cursor_file = std::fs::File::open(icon_path)?;
    let mut cursor_data = Vec::new();
    cursor_file.read_to_end(&mut cursor_data)?;
    parse_xcursor(&cursor_data).ok_or(Error::Parse)
}
