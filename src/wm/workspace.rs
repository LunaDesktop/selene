//! Workspace state: which windows are visible, switching and live renames.
//!
//! Selene keeps a single `Space`, but hides windows assigned to other
//! workspaces by unmapping them and remembering their last position. Switching
//! is therefore cheap and keeps the existing focus/input code unchanged.
//!
//! Stan przestrzeni roboczych: które okna są widoczne, przełączanie i zmiany
//! nazw. Selene trzyma jedną `Space`, a okna z innych przestrzeni po prostu
//! zdejmuje z mapy i pamięta ich pozycję.

use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::{element::Id, utils::CommitCounter},
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER},
};

use crate::{
    handlers::workspace as protocol,
    state::{Backend, SeleneState},
    wm::{window_manager, WindowElement, WindowId},
};

/// Duration of the window open/close scale + alpha transition.
pub const WINDOW_ANIM_DURATION: Duration = Duration::from_millis(140);

/// Minimum scale factor for window open/close transitions (`0.94 -> 1.0`).
pub const WINDOW_ANIM_MIN_SCALE: f64 = 0.94;

/// Short scale-down + fade-out ghost left behind when a window closes or minimizes.
#[derive(Debug, Clone)]
pub struct ClosingWindow {
    pub id: Id,
    pub commit: CommitCounter,
    pub output_name: String,
    /// Outer visual rectangle in logical space coordinates.
    pub rect: Rectangle<i32, Logical>,
    pub maximized: bool,
    pub started: Instant,
}

impl ClosingWindow {
    pub fn new(
        output_name: String,
        rect: Rectangle<i32, Logical>,
        maximized: bool,
        started: Instant,
    ) -> Self {
        Self {
            id: Id::new(),
            commit: CommitCounter::default(),
            output_name,
            rect,
            maximized,
            started,
        }
    }

    pub fn progress(&self, now: Instant) -> f64 {
        let dur = WINDOW_ANIM_DURATION.as_secs_f64().max(1e-6);
        (now.saturating_duration_since(self.started).as_secs_f64() / dur).clamp(0.0, 1.0)
    }

    pub fn is_finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= WINDOW_ANIM_DURATION
    }

    /// Returns `(scale, alpha)` going from `(1.0, 1.0)` down to `(0.94, 0.0)`.
    pub fn scale_and_alpha(&self, now: Instant) -> (f64, f32) {
        let t = self.progress(now);
        let eased = 1.0 - (1.0 - t).powi(3);
        let scale = 1.0 - (1.0 - WINDOW_ANIM_MIN_SCALE) * eased;
        let alpha = (1.0 - eased).clamp(0.0, 1.0) as f32;
        (scale, alpha)
    }
}

/// Drops finished closing-window ghosts and bumps commit counters on active ones.
pub fn prune_closing_windows(ghosts: &mut Vec<ClosingWindow>, now: Instant) {
    ghosts.retain_mut(|ghost| {
        if ghost.is_finished(now) {
            false
        } else {
            ghost.commit.increment();
            true
        }
    });
}

/// Duration of the smooth horizontal slide when switching workspaces.
const WORKSPACE_TRANSITION_DURATION: Duration = Duration::from_millis(180);

/// Whether compositor animations are enabled (`SELENE_ANIMATIONS=0` disables).
pub fn animations_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SELENE_ANIMATIONS")
            .ok()
            .map(|v| !matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"))
            .unwrap_or(true)
    })
}

/// Smooth ease-out cubic horizontal slide when switching workspaces.
#[derive(Debug, Clone, Copy)]
pub struct WorkspaceTransition {
    pub started: Instant,
    pub duration: Duration,
    /// `+1.0` = sliding in from the right (higher workspace index), `-1.0` = from the left.
    pub direction: f64,
}

impl WorkspaceTransition {
    pub fn new(started: Instant, direction: f64) -> Self {
        Self {
            started,
            duration: WORKSPACE_TRANSITION_DURATION,
            direction: if direction >= 0.0 { 1.0 } else { -1.0 },
        }
    }

    pub fn progress(&self, now: Instant) -> f64 {
        let dur = self.duration.as_secs_f64().max(1e-6);
        (now.saturating_duration_since(self.started).as_secs_f64() / dur).clamp(0.0, 1.0)
    }

    pub fn is_finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.duration
    }

    /// Horizontal offset in physical pixels for incoming windows (`0` once finished).
    pub fn offset_px(&self, now: Instant, output_width: i32) -> i32 {
        let t = self.progress(now);
        if t >= 1.0 {
            return 0;
        }
        let eased = 1.0 - (1.0 - t).powi(3);
        let travel = (f64::from(output_width.max(1)) * 0.14).clamp(64.0, 260.0);
        (self.direction * travel * (1.0 - eased)).round() as i32
    }
}

/// A screen hot corner that performs an action when the pointer enters it.
///
/// Róg ekranu, który po najechaniu kursorem wykonuje akcję.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotCorner {
    /// Bottom-left corner — switch to the previous workspace.
    ///
    /// Lewy dolny róg — poprzednia przestrzeń robocza.
    PreviousWorkspace,
    /// Bottom-right corner — switch to the next workspace.
    ///
    /// Prawy dolny róg — następna przestrzeń robocza.
    NextWorkspace,
    /// Top-left corner — open the window switcher/overview.
    ///
    /// Lewy górny róg — otwiera przełącznik/podgląd okien.
    Overview,
}

/// Logical size of the zone that arms a hot corner.
///
/// Logiczny rozmiar strefy uzbrajającej róg ekranu.
pub const CORNER_ARM: i32 = 8;

/// How long the pointer must rest in a hot corner before the action fires.
///
/// A short dwell stops the overview from opening when the pointer only passes
/// through the corner on its way to the launcher/menu button.
///
/// Jak długo kursor musi stać w gorącym rogu, zanim zadziała akcja. Krótkie
/// opóźnienie nie pozwala przeglądowi otworzyć się, gdy kursor tylko przechodzi
/// przez róg w drodze do przycisku menu.
pub const CORNER_DELAY_MS: u64 = 350;

/// Larger zone the pointer must leave before the same corner can fire again.
///
/// Większa strefa, którą kursor musi opuścić, zanim ten sam róg zadziała ponownie.
pub const CORNER_RELEASE: i32 = 40;

/// Returns which hot corner `point` lies in, using `zone` as its size.
///
/// The zone is measured from the edges of `area`, so the caller can pass a small
/// `CORNER_ARM` to trigger and a larger `CORNER_RELEASE` for hysteresis.
///
/// Zwraca róg, w którym leży `point`, traktując `zone` jako rozmiar strefy.
/// Strefę mierzymy od krawędzi `area`, więc wywołujący może podać mały
/// `CORNER_ARM` do uzbrojenia i większy `CORNER_RELEASE` dla histerezy.
pub fn hot_corner(
    area: Rectangle<i32, Logical>,
    point: Point<i32, Logical>,
    zone: i32,
) -> Option<HotCorner> {
    let in_left = point.x < area.loc.x + zone;
    let in_right = point.x >= area.loc.x + area.size.w - zone;
    let in_top = point.y < area.loc.y + zone;
    let in_bottom = point.y >= area.loc.y + area.size.h - zone;

    if in_top && in_left {
        Some(HotCorner::Overview)
    } else if in_bottom && in_left {
        Some(HotCorner::PreviousWorkspace)
    } else if in_bottom && in_right {
        Some(HotCorner::NextWorkspace)
    } else {
        None
    }
}

/// Workspace assigned to a window, defaulting to the current one.
///
/// Przestrzeń przypisana do okna; domyślnie bieżąca.
pub fn window_workspace<B: Backend + 'static>(
    state: &SeleneState<B>,
    window: &WindowElement,
) -> usize {
    window
        .id()
        .and_then(|id| state.window_workspaces.get(&id).copied())
        .unwrap_or(state.current_workspace)
}

/// Shows only the windows assigned to the current workspace.
///
/// Pokazuje wyłącznie okna przypisane do bieżącej przestrzeni.
pub fn apply_current<B: Backend + 'static>(state: &mut SeleneState<B>) {
    let current = state.current_workspace;

    let visible: Vec<WindowElement> = state.space.elements().cloned().collect();
    for window in visible {
        let Some(id) = window.id() else {
            continue;
        };
        if window_workspace(state, &window) == current {
            continue;
        }
        if state.foreign_toplevel.is_minimized(id) {
            continue;
        }
        if let Some(location) = state.space.element_location(&window) {
            state.offscreen_locations.insert(id, location);
        }
        state.space.unmap_elem(&window);
        if state.focused_window == Some(id) {
            state.focused_window = None;
        }
    }

    let ids: Vec<WindowId> = state
        .window_workspaces
        .iter()
        .filter(|(_, workspace)| **workspace == current)
        .map(|(id, _)| *id)
        .collect();
    for id in ids {
        if state.foreign_toplevel.is_minimized(id) {
            continue;
        }
        let Some(window) = state.window_by_id(id) else {
            continue;
        };
        if state.space.element_location(&window).is_some() {
            continue;
        }
        match state.offscreen_locations.remove(&id) {
            Some(location) => state.space.map_element(window, location, false),
            None => window_manager::place_new_window(state, window, false),
        }
    }

    if state
        .focused_window
        .and_then(|id| state.window_by_id(id))
        .is_none()
    {
        if let Some(top) = state.space.elements().last().cloned() {
            window_manager::focus_window(state, &top, SERIAL_COUNTER.next_serial());
        } else if let Some(keyboard) = state.seat.get_keyboard() {
            keyboard.set_focus(state, None, SERIAL_COUNTER.next_serial());
        }
    }
    // Windows were mapped/unmapped without a client commit: repaint now.
    //
    // Okna zostały zmapowane/odmapowane bez commita klienta — przerysowujemy.
    state.reset_all_outputs();
}

/// Switches to `target` and updates the panel protocol.
///
/// Przełącza na `target` i odświeża protokół paska.
pub fn switch_workspace<B: Backend + 'static>(state: &mut SeleneState<B>, target: usize) {
    if target >= state.workspace_layout.count() || target == state.current_workspace {
        return;
    }
    let prev = state.current_workspace;
    state.current_workspace = target;
    if animations_enabled() {
        let dir = if target > prev { 1.0 } else { -1.0 };
        state.workspace_transition = Some(WorkspaceTransition::new(Instant::now(), dir));
    }
    apply_current(state);
    protocol::broadcast_states(state);
    state
        .foreign_toplevel
        .broadcast_states(&state.space, state.focused_window);
}

/// Moves a window to another workspace, hiding it when needed.
///
/// Przenosi okno na inną przestrzeń; w razie potrzeby je ukrywa.
pub fn move_window_to_workspace<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    window: &WindowElement,
    target: usize,
) {
    if target >= state.workspace_layout.count() {
        return;
    }
    let Some(id) = window.id() else {
        return;
    };
    state.window_workspaces.insert(id, target);
    if target == state.current_workspace {
        if state.space.element_location(window).is_none()
            && !state.foreign_toplevel.is_minimized(id)
        {
            let window = window.clone();
            match state.offscreen_locations.remove(&id) {
                Some(location) => state.space.map_element(window, location, false),
                None => window_manager::place_new_window(state, window, false),
            }
        }
    } else if state.space.element_location(window).is_some() {
        if let Some(location) = state.space.element_location(window) {
            state.offscreen_locations.insert(id, location);
        }
        state.space.unmap_elem(window);
        if state.focused_window == Some(id) {
            state.focused_window = None;
            if let Some(top) = state.space.elements().last().cloned() {
                window_manager::focus_window(state, &top, SERIAL_COUNTER.next_serial());
            } else if let Some(keyboard) = state.seat.get_keyboard() {
                keyboard.set_focus(state, None, SERIAL_COUNTER.next_serial());
            }
        }
    }
    state
        .foreign_toplevel
        .broadcast_states(&state.space, state.focused_window);
    // The window may have been mapped/unmapped locally; force a repaint.
    //
    // Okno mogło zostać lokalnie zmapowane/odmapowane; wymuszamy przerysowanie.
    state.reset_all_outputs();
}

/// Finds a window by an exact (case-insensitive) title and moves it.
///
/// Znajduje okno po tytule (bez rozróżniania wielkości liter) i je przenosi.
pub fn move_window_by_title<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    title: &str,
    target: usize,
) -> bool {
    let needle = title.trim().to_lowercase();
    let window = state
        .windows
        .values()
        .find(|window| {
            window
                .title()
                .map(|candidate| candidate.to_lowercase() == needle)
                .unwrap_or(false)
        })
        .cloned()
        .or_else(|| {
            if needle.is_empty() {
                state.focused_window()
            } else {
                None
            }
        });
    match window {
        Some(window) => {
            move_window_to_workspace(state, &window, target);
            true
        }
        None => false,
    }
}

/// Applies a live workspace count from Settings.
///
/// Stosuje nową liczbę przestrzeni z Ustawień bez restartu sesji.
pub fn set_workspace_count<B: Backend + 'static>(state: &mut SeleneState<B>, count: usize) {
    state.workspace_layout.set_count(count);
    let count = state.workspace_layout.count();
    for workspace in state.window_workspaces.values_mut() {
        if *workspace >= count {
            *workspace = count - 1;
        }
    }
    if state.current_workspace >= count {
        state.current_workspace = count - 1;
    }
    apply_current(state);
    protocol::sync_handles(state);
    state
        .foreign_toplevel
        .broadcast_states(&state.space, state.focused_window);
}

/// Applies a live workspace name from Settings.
///
/// Stosuje nową nazwę przestrzeni z Ustawień.
pub fn set_workspace_name<B: Backend + 'static>(
    state: &mut SeleneState<B>,
    index: usize,
    name: &str,
) {
    state.workspace_layout.set_name(index, Some(name));
    protocol::broadcast_names(state);
}

pub fn set_corner_switch<B: Backend + 'static>(state: &mut SeleneState<B>, enabled: bool) {
    state.workspace_layout.set_corner_switch(enabled);
}

pub fn set_overview_corner<B: Backend + 'static>(state: &mut SeleneState<B>, enabled: bool) {
    state.workspace_layout.set_overview_corner(enabled);
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    fn area() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 0).into(), Size::from((1920, 1080)))
    }

    #[test]
    fn corners_are_detected() {
        assert_eq!(
            hot_corner(area(), (1, 1).into(), CORNER_ARM),
            Some(HotCorner::Overview)
        );
        assert_eq!(
            hot_corner(area(), (1, 1079).into(), CORNER_ARM),
            Some(HotCorner::PreviousWorkspace)
        );
        assert_eq!(
            hot_corner(area(), (1919, 1079).into(), CORNER_ARM),
            Some(HotCorner::NextWorkspace)
        );
    }

    #[test]
    fn centre_and_middle_edges_are_not_corners() {
        assert_eq!(hot_corner(area(), (960, 540).into(), CORNER_ARM), None);
        // Bottom edge but away from either corner.
        assert_eq!(hot_corner(area(), (960, 1079).into(), CORNER_ARM), None);
        // Top-right corner is unused.
        assert_eq!(hot_corner(area(), (1919, 1).into(), CORNER_ARM), None);
    }

    #[test]
    fn hysteresis_keeps_the_corner_armed_longer() {
        // Just outside the arm zone but inside the release zone: still the same corner.
        let point = (20, 20).into();
        assert_eq!(hot_corner(area(), point, CORNER_ARM), None);
        assert_eq!(
            hot_corner(area(), point, CORNER_RELEASE),
            Some(HotCorner::Overview)
        );
    }

    #[test]
    fn offsets_are_respected_for_a_second_output() {
        let shifted = Rectangle::new((1920, 0).into(), Size::from((1600, 900)));
        assert_eq!(
            hot_corner(shifted, (1921, 899).into(), CORNER_ARM),
            Some(HotCorner::PreviousWorkspace)
        );
        assert_eq!(
            hot_corner(shifted, (3519, 899).into(), CORNER_ARM),
            Some(HotCorner::NextWorkspace)
        );
        assert_eq!(
            hot_corner(shifted, (1921, 1).into(), CORNER_ARM),
            Some(HotCorner::Overview)
        );
    }

    #[test]
    fn workspace_transition_eases_smoothly_to_zero() {
        let t0 = Instant::now();
        let tr = WorkspaceTransition::new(t0, 1.0);
        let start = tr.offset_px(t0, 1920);
        let mid = tr.offset_px(t0 + Duration::from_millis(90), 1920);
        let end = tr.offset_px(t0 + Duration::from_millis(200), 1920);
        assert!(start > 100);
        assert!(mid > 0 && mid < start / 2);
        assert_eq!(end, 0);
        assert!(tr.is_finished(t0 + Duration::from_millis(200)));
    }

    #[test]
    fn closing_window_scales_down_and_fades_out() {
        let t0 = Instant::now();
        let ghost = ClosingWindow::new(
            "HDMI-A-1".into(),
            Rectangle::new((100, 80).into(), Size::from((800, 600))),
            false,
            t0,
        );
        let (s0, a0) = ghost.scale_and_alpha(t0);
        assert!((s0 - 1.0).abs() < 1e-6);
        assert!((a0 - 1.0).abs() < 1e-6);
        let (sm, am) = ghost.scale_and_alpha(t0 + Duration::from_millis(70));
        assert!(sm > WINDOW_ANIM_MIN_SCALE && sm < 1.0);
        assert!(am > 0.0 && am < 1.0);
        let (s1, a1) = ghost.scale_and_alpha(t0 + Duration::from_millis(160));
        assert!((s1 - WINDOW_ANIM_MIN_SCALE).abs() < 1e-6);
        assert!(a1 <= 1e-6);
        assert!(ghost.is_finished(t0 + Duration::from_millis(160)));
    }
}
