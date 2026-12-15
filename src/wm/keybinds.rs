//! Emergency keybind handled by the compositor itself.
//!
//! Every normal desktop shortcut — terminal, close, full screen, snapping,
//! workspaces, launcher, window switcher, lock, screenshot, logout and so on —
//! lives in `~/.config/luna/shortcuts.conf` and is edited in **Settings →
//! Keyboard Shortcuts**. Keeping them out of the compositor means rebinding one
//! in Settings actually stops the old combination; nothing is hidden. The single
//! exception is an emergency quit that also works with a broken/missing config.
//!
//! Awaryjny skrót obsługiwany przez sam kompozytor. Wszystkie zwykłe skróty
//! (terminal, zamknij, pełny ekran, przyciąganie, przestrzenie, launcher,
//! przełącznik okien, blokada, zrzut, wylogowanie itd.) są w
//! `~/.config/luna/shortcuts.conf` i edytowane w **Ustawienia → Skróty
//! klawiszowe**. Trzymanie ich poza kompozytorem sprawia, że zmiana kombinacji
//! w Ustawieniach naprawdę wyłącza starą — nic nie jest ukryte. Jedyny wyjątek
//! to awaryjne wyjście, działające także przy zepsutej/brakującej konfiguracji.

use smithay::input::keyboard::{Keysym, ModifiersState};

/// One key combination: required modifiers plus a keysym.
///
/// Jedna kombinacja: wymagane modyfikatory i keysym.
#[derive(Debug, Clone)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
    pub keysym: Keysym,
}

impl Chord {
    pub const fn new(ctrl: bool, alt: bool, shift: bool, logo: bool, keysym: Keysym) -> Self {
        Self {
            ctrl,
            alt,
            shift,
            logo,
            keysym,
        }
    }

    pub fn matches(&self, modifiers: &ModifiersState, keysym: Keysym) -> bool {
        self.keysym == keysym
            && self.ctrl == modifiers.ctrl
            && self.alt == modifiers.alt
            && self.shift == modifiers.shift
            && self.logo == modifiers.logo
    }
}

/// Compositor-level bindings. Only the emergency escape remains here.
///
/// Skróty poziomu kompozytora. Zostaje tu wyłącznie awaryjne wyjście.
#[derive(Debug, Clone)]
pub struct Keybinds {
    pub emergency_quit: Chord,
}

impl Default for Keybinds {
    fn default() -> Self {
        Self {
            // Works even when `shortcuts.conf` is broken and no normal shortcut
            // fires, so the user can always leave the session.
            //
            // Działa nawet przy zepsutym `shortcuts.conf`, gdy zwykłe skróty nie
            // działają, więc zawsze można wyjść z sesji.
            emergency_quit: Chord::new(true, true, false, false, Keysym::BackSpace),
        }
    }
}

/// What to do after a shortcut is intercepted.
///
/// Co zrobić po przechwyceniu skrótu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    /// Let the key go through to the focused window.
    /// Zdarzenie przechodzi do aktywnego okna.
    None,
    /// Shut the compositor down cleanly.
    /// Bezpieczne wyjście z kompozytora.
    Quit,
    /// Run `SELENE_TERMINAL`.
    /// Uruchomienie terminala z `SELENE_TERMINAL`.
    RunTerminal,
    /// Close the focused window.
    /// Zamknięcie aktywnego okna.
    Close,
    /// Toggle fullscreen on the focused window.
    /// Przełączenie pełnego ekranu.
    ToggleFullscreen,
    /// Toggle maximize on the focused window.
    /// Przełączenie maksymalizacji aktywnego okna.
    ToggleMaximized,
    /// Restore a fullscreen or maximized window.
    /// Przywrócenie okna z pełnego ekranu lub maksymalizacji.
    Restore,
    /// Hide the focused window in the taskbar.
    /// Ukrycie aktywnego okna w pasku zadań.
    Minimize,
    /// Snap the focused window to the left half.
    /// Przyciągnięcie okna do lewej połowy.
    SnapLeft,
    /// Snap the focused window to the right half.
    /// Przyciągnięcie okna do prawej połowy.
    SnapRight,
    /// Cycle focus to the next/previous window on this output.
    /// Przełączenie focusu na następne/poprzednie okno.
    CycleWindows {
        backward: bool,
    },
    /// Switch to another workspace.
    /// Przełączenie na inną przestrzeń roboczą.
    SwitchWorkspace(usize),
    /// Move the focused window to another workspace.
    /// Przeniesienie aktywnego okna na inną przestrzeń.
    MoveToWorkspace(usize),
    /// Open or close the window overview.
    /// Otwiera albo zamyka podgląd okien.
    ToggleOverview,
    /// Open the switcher already pointing at the previous window.
    /// Otwiera przełącznik od razu wskazując poprzednie okno.
    OpenOverviewBackward,
    /// Select the next/previous window in the switcher.
    /// Zaznacza następne/poprzednie okno w przełączniku.
    OverviewNext,
    OverviewPrev,
    /// Activate the window currently highlighted in the overview.
    /// Aktywuje okno podświetlone w podglądzie.
    OverviewActivate,
    /// Move the overview selection by (−1/0/1) in each axis.
    /// Przesuwa zaznaczenie w podglądzie o (−1/0/1) w każdej osi.
    OverviewMove {
        dx: i32,
        dy: i32,
    },
    /// Lock the session with `luna-lock`.
    /// Blokuje sesję ekranem `luna-lock`.
    Lock,
    /// Ask `luna-shell` to open or close the launcher.
    /// Prosi `luna-shell` o otwarcie lub zamknięcie launchera.
    ToggleLauncher,
    /// Take a screenshot.
    /// Zrzut ekranu.
    Screenshot,
    /// Take a screenshot immediately (no menu) — the PrintScreen key.
    /// Natychmiastowy zrzut aktywnego ekranu (bez menu) — klawisz PrintScreen.
    ScreenshotNow,
    /// Start or stop screen recording (`Super+Shift+R`).
    /// Rozpoczyna albo zatrzymuje nagrywanie ekranu (`Super+Shift+R`).
    ToggleRecord,
}

impl Keybinds {
    pub fn action(&self, modifiers: &ModifiersState, keysym: Keysym) -> Option<KeyAction> {
        if self.emergency_quit.matches(modifiers, keysym) {
            return Some(KeyAction::Quit);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, alt: bool, shift: bool, logo: bool) -> ModifiersState {
        ModifiersState {
            ctrl,
            alt,
            shift,
            logo,
            ..ModifiersState::default()
        }
    }

    #[test]
    fn only_the_emergency_quit_is_hard_coded() {
        let binds = Keybinds::default();
        // Emergency escape still works...
        //
        // Awaryjne wyjście nadal działa...
        assert_eq!(
            binds.action(&mods(true, true, false, false), Keysym::BackSpace),
            Some(KeyAction::Quit)
        );
        // ...but nothing else is hidden from Settings.
        //
        // ...ale nic innego nie jest ukryte przed Ustawieniami.
        assert_eq!(
            binds.action(&mods(false, false, false, true), Keysym::Return),
            None
        );
        assert_eq!(
            binds.action(&mods(false, true, false, false), Keysym::Tab),
            None
        );
        assert_eq!(
            binds.action(&mods(false, false, false, true), Keysym::q),
            None
        );
        assert_eq!(
            binds.action(&mods(false, false, false, true), Keysym::f),
            None
        );
    }
}
