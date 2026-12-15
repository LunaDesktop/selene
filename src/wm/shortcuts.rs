//! User-configurable shortcuts from `~/.config/luna/shortcuts.conf`.
//!
//! The file is re-read when its mtime changes, so the Settings app applies a new
//! combination without restarting Selene. Unmatched keys fall through to the
//! built-in [`crate::wm::keybinds::Keybinds`] (Alt+Tab, terminal, hard logout).
//!
//! Skróty użytkownika z `~/.config/luna/shortcuts.conf`. Plik jest czytany
//! ponownie po zmianie mtime, więc Ustawienia działają bez restartu Selene.
//! Niepasujące klawisze przechodzą do wbudowanych skrótów.

use std::{
    sync::{Mutex, MutexGuard, OnceLock},
    time::SystemTime,
};

use libluna_core::shortcuts::{ShortcutAction, ShortcutSettings};
use smithay::input::keyboard::{Keysym, ModifiersState};

use crate::wm::keybinds::KeyAction;

struct Cache {
    stamp: Option<SystemTime>,
    settings: ShortcutSettings,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| {
        Mutex::new(Cache {
            stamp: None,
            settings: ShortcutSettings::default(),
        })
    })
}

fn lock(mutex: &Mutex<Cache>) -> MutexGuard<'_, Cache> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn config_stamp() -> Option<SystemTime> {
    ShortcutSettings::config_path()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
}

fn settings() -> ShortcutSettings {
    let stamp = config_stamp();
    {
        let cache = lock(cache());
        if cache.stamp == stamp {
            return cache.settings.clone();
        }
    }

    let settings = ShortcutSettings::load();
    let mut cache = lock(cache());
    cache.stamp = stamp;
    cache.settings = settings.clone();
    settings
}

/// Matches a key event against the configured shortcuts.
///
/// Dopasowuje zdarzenie klawisza do skonfigurowanych skrótów.
pub fn action(modifiers: &ModifiersState, keysym: Keysym) -> Option<KeyAction> {
    let keysym = normalized_keysym(keysym);
    let settings = settings();

    for action in ShortcutAction::ALL {
        let Some(binding) = settings.binding(action) else {
            continue;
        };
        if binding.matches(
            modifiers.logo,
            modifiers.ctrl,
            modifiers.alt,
            modifiers.shift,
            keysym,
        ) {
            return translate(action, false);
        }

        // Shift+Super+N moves the focused window instead of switching. The
        // modified keysym for Shift+1 is `!`, so compare the unshifted digit.
        //
        // Shift+Super+N przenosi aktywne okno zamiast przełączać przestrzeń.
        // Zmodyfikowany keysym dla Shift+1 to `!`, więc porównujemy cyfrę.
        if matches!(action, ShortcutAction::Workspace(_)) {
            let mut moved = binding;
            moved.shift = !moved.shift;
            if moved.matches(
                modifiers.logo,
                modifiers.ctrl,
                modifiers.alt,
                modifiers.shift,
                unshifted(keysym),
            ) {
                return translate(action, true);
            }
        }
    }

    // Super+Shift+R toggles screen recording. Hidden until the capture pipeline
    // is stable; `luna-control record` remains available for development.
    //
    // Super+Shift+R przełącza nagrywanie ekranu. Ukryte do czasu ustabilizowania
    // potoku; `luna-control record` zostaje do testów.
    //
    // Shift produces the shifted keysym (`R`), so accept both letter cases.
    //
    // Shift daje przesunięty keysym (`R`), więc akceptujemy obie wielkości litery.
    const RECORDING_SHORTCUT_ENABLED: bool = false;
    if RECORDING_SHORTCUT_ENABLED
        && modifiers.logo
        && modifiers.shift
        && !modifiers.ctrl
        && !modifiers.alt
        && (keysym == u32::from(Keysym::r) || keysym == u32::from(Keysym::R))
    {
        return Some(KeyAction::ToggleRecord);
    }

    // PrintScreen is the universal PC screenshot key. It works in addition to
    // the configurable shortcut (Super+F12 by default), so it is never hidden
    // from Settings — it is simply an extra alias.
    //
    // PrintScreen to uniwersalny klawisz zrzutu na klawiaturach PC. Działa
    // dodatkowo obok konfigurowalnego skrótu (domyślnie Super+F12).
    if let Some(action) = print_screenshot_action(modifiers, keysym) {
        return Some(action);
    }
    None
}

fn print_screenshot_action(modifiers: &ModifiersState, keysym: u32) -> Option<KeyAction> {
    is_print_screenshot(modifiers, keysym).then_some(KeyAction::ScreenshotNow)
}

/// Keysym `Print` (`XK_Print`).
const PRINT_KEYSYM: u32 = 0xff61;

fn is_print_screenshot(modifiers: &ModifiersState, keysym: u32) -> bool {
    keysym == PRINT_KEYSYM && !modifiers.logo && !modifiers.ctrl && !modifiers.alt
}

fn normalized_keysym(keysym: Keysym) -> u32 {
    let raw = u32::from(keysym);
    // xkb reports Shift+Tab as ISO_Left_Tab; shortcuts are written as `Tab`.
    //
    // xkb zgłasza Shift+Tab jako ISO_Left_Tab; skróty zapisujemy jako `Tab`.
    if raw == u32::from(Keysym::ISO_Left_Tab) {
        u32::from(Keysym::Tab)
    } else {
        raw
    }
}

/// Maps the shifted digit row back to its base digit.
///
/// Zamienia przesunięty rząd cyfr z powrotem na cyfry bazowe.
fn unshifted(keysym: u32) -> u32 {
    match keysym {
        0x21 => 0x31, // ! -> 1
        0x40 => 0x32, // @ -> 2
        0x23 => 0x33, // # -> 3
        0x24 => 0x34, // $ -> 4
        0x25 => 0x35, // % -> 5
        0x5e => 0x36, // ^ -> 6
        0x26 => 0x37, // & -> 7
        0x2a => 0x38, // * -> 8
        0x28 => 0x39, // ( -> 9
        0x29 => 0x30, // ) -> 0
        other => other,
    }
}

fn translate(action: ShortcutAction, moved: bool) -> Option<KeyAction> {
    Some(match action {
        ShortcutAction::Terminal => KeyAction::RunTerminal,
        ShortcutAction::CloseWindow => KeyAction::Close,
        ShortcutAction::Minimize => KeyAction::Minimize,
        ShortcutAction::Maximize => KeyAction::ToggleMaximized,
        ShortcutAction::RestoreWindow => KeyAction::Restore,
        ShortcutAction::Fullscreen => KeyAction::ToggleFullscreen,
        ShortcutAction::SnapLeft => KeyAction::SnapLeft,
        ShortcutAction::SnapRight => KeyAction::SnapRight,
        // The visual overview is a real compositor mode now.
        //
        // Podgląd okien jest teraz prawdziwym trybem kompozytora.
        ShortcutAction::Overview => KeyAction::ToggleOverview,
        ShortcutAction::OverviewBackward => KeyAction::OpenOverviewBackward,
        ShortcutAction::CycleWindows => KeyAction::CycleWindows { backward: false },
        ShortcutAction::PreviousWindow => KeyAction::CycleWindows { backward: true },
        ShortcutAction::Workspace(index) if moved => KeyAction::MoveToWorkspace(index),
        ShortcutAction::Workspace(index) => KeyAction::SwitchWorkspace(index),
        ShortcutAction::Launcher => KeyAction::ToggleLauncher,
        ShortcutAction::LockScreen => KeyAction::Lock,
        ShortcutAction::Screenshot => KeyAction::Screenshot,
        ShortcutAction::Logout => KeyAction::Quit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_shift_moves_window() {
        assert_eq!(
            translate(ShortcutAction::Workspace(2), false),
            Some(KeyAction::SwitchWorkspace(2))
        );
        assert_eq!(
            translate(ShortcutAction::Workspace(2), true),
            Some(KeyAction::MoveToWorkspace(2))
        );
    }

    #[test]
    fn print_screen_is_an_extra_screenshot_key() {
        let plain = ModifiersState::default();
        assert!(is_print_screenshot(&plain, PRINT_KEYSYM));
        assert_eq!(
            print_screenshot_action(&plain, PRINT_KEYSYM),
            Some(KeyAction::ScreenshotNow)
        );
        // Shift is fine (some layouts report Shift+Print).
        let shift = ModifiersState {
            shift: true,
            ..ModifiersState::default()
        };
        assert!(is_print_screenshot(&shift, PRINT_KEYSYM));
        // Modifier chords belong to the user's own shortcuts.
        let logo = ModifiersState {
            logo: true,
            ..ModifiersState::default()
        };
        assert!(!is_print_screenshot(&logo, PRINT_KEYSYM));
        assert!(!is_print_screenshot(&plain, 0x61));
    }

    #[test]
    fn shift_tab_is_normalised() {
        assert_eq!(
            normalized_keysym(Keysym::ISO_Left_Tab),
            u32::from(Keysym::Tab)
        );
    }

    #[test]
    fn shifted_digits_map_back_to_the_digit_row() {
        assert_eq!(unshifted(0x21), 0x31); // ! -> 1
        assert_eq!(unshifted(0x29), 0x30); // ) -> 0
        assert_eq!(unshifted(0x6d), 0x6d); // m -> m
    }
}
