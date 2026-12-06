//! Window switcher: a centered list card plus a live preview of the selection.
//!
//! The switcher is an Alt+Tab-style overlay owned by the compositor, not a
//! separate window. While it is open the desktop is dimmed, a LibLuna-styled
//! card lists the windows of the current workspace (icon badge, title and app)
//! and the selected window is shown live in a preview pane on the right. The
//! same [`layout`] drives drawing and hit-testing, so a click always lands on
//! the row the user sees.
//!
//! Przełącznik okien: wyśrodkowana karta z listą i podgląd wybranego okna.
//! Jest to nakładka kompozytora, a nie osobne okno. Gdy jest otwarta, pulpit
//! jest przygaszony, karta w stylu libLuny wypisuje okna bieżącej przestrzeni
//! (ikona, tytuł i aplikacja), a wybrane okno widać na żywo w panelu podglądu
//! po prawej. Ta sama funkcja [`layout`] służy do rysowania i do trafień myszą,
//! więc kliknięcie zawsze trafia w widoczny wiersz.

use smithay::{
    desktop::space::SpaceElement,
    output::Output,
    utils::{Logical, Point, Rectangle, Size},
};

use crate::wm::{WindowElement, WindowId};

/// State of the open switcher.
///
/// Stan otwartego przełącznika.
#[derive(Debug, Clone)]
pub struct OverviewState {
    /// Output that draws the switcher.
    ///
    /// Wyjście, na którym rysowany jest przełącznik.
    pub output: Output,
    /// Row under the pointer, highlighted while the switcher is open.
    ///
    /// Wiersz pod kursorem, podświetlany w trakcie przełącznika.
    pub hovered: Option<WindowId>,
    /// Window that will be activated when the switcher closes.
    ///
    /// Okno, które zostanie aktywowane po zamknięciu przełącznika.
    pub selected: Option<WindowId>,
}

/// One row of the switcher list.
///
/// Jeden wiersz listy przełącznika.
#[derive(Debug, Clone)]
pub struct Row {
    pub window: WindowElement,
    /// Global logical rectangle of the whole row (the click target).
    ///
    /// Globalny logiczny prostokąt całego wiersza (obszar kliknięcia).
    pub rect: Rectangle<i32, Logical>,
}

/// Geometry of the switcher for one output.
///
/// Geometria przełącznika dla jednego wyjścia.
#[derive(Debug, Clone)]
pub struct Layout {
    /// Left card that lists the windows.
    ///
    /// Lewa karta z listą okien.
    pub card: Rectangle<i32, Logical>,
    /// Rows in top-to-bottom order (most recent window first).
    ///
    /// Wiersze od góry do dołu (najnowsze okno pierwsze).
    pub rows: Vec<Row>,
    /// Right pane that shows the selected window live.
    ///
    /// Prawy panel z podglądem wybranego okna.
    pub preview: Rectangle<i32, Logical>,
}

/// Outer margin around the whole switcher, in logical pixels.
///
/// Zewnętrzny margines całego przełącznika w pikselach logicznych.
const MARGIN: i32 = 64;
/// Gap between the card and the preview pane.
///
/// Odstęp między kartą a panelem podglądu.
const GAP: i32 = 20;
/// Inner padding of the card.
///
/// Wewnętrzny margines karty.
pub const PAD: i32 = 12;
/// Gap between two list rows.
///
/// Odstęp między dwoma wierszami listy.
const ROW_GAP: i32 = 6;
/// Minimum and maximum height of a single row.
///
/// Minimalna i maksymalna wysokość jednego wiersza.
const MIN_ROW_H: i32 = 36;
const MAX_ROW_H: i32 = 60;
/// Fixed width of the card, clamped against the screen width.
///
/// Stała szerokość karty, ograniczona szerokością ekranu.
const CARD_W: i32 = 360;
/// Uniform inset of the preview thumbnail, so the pane keeps a thin rounded frame.
///
/// Jednolity margines miniatury podglądu, żeby panel zachował cienką ramkę.
const PREVIEW_PAD: i32 = 6;

fn centered(area: Rectangle<i32, Logical>, size: Size<i32, Logical>) -> Rectangle<i32, Logical> {
    Rectangle::new(
        area.loc
            + Point::from((
                (area.size.w - size.w).max(0) / 2,
                (area.size.h - size.h).max(0) / 2,
            )),
        size,
    )
}

/// Computes the switcher geometry for the given output area.
///
/// `area` is the output geometry in global logical coordinates, `windows` is the
/// current workspace in z-order (bottom first) and `selected` is the highlighted
/// window. The list is drawn most recent first, so it is reversed here. The
/// preview pane takes the selected window's proportions so the app is not
/// letterboxed with wide side rims.
///
/// Wylicza geometrię przełącznika dla danego obszaru wyjścia. `area` to geometria
/// wyjścia w globalnych współrzędnych logicznych, `windows` to bieżąca przestrzeń
/// w kolejności `z` (od dołu), a `selected` to podświetlone okno. Panel podglądu
/// przyjmuje proporcje wybranego okna, żeby aplikacja nie pływała w szerokich
/// bocznych marginesach.
pub fn layout(
    area: Rectangle<i32, Logical>,
    windows: &[WindowElement],
    selected: Option<WindowId>,
    preview_scale: f64,
) -> Layout {
    let count = windows.len();

    let max_w = (area.size.w - 2 * MARGIN).clamp(320, 1080);
    let max_h = (area.size.h - 2 * MARGIN).clamp(320, 680);

    let card_w = CARD_W.min(max_w - 160).max(240);
    // Size the card to its content so a short list does not leave a huge empty
    // panel; long lists shrink the rows to stay inside a sane maximum height.
    //
    // Karta ma rozmiar treści, żeby krótka lista nie zostawiała pustego panelu;
    // długie listy zmniejszają wiersze, aby zmieścić się w rozsądnej wysokości.
    let desired_h = 2 * PAD + count as i32 * MAX_ROW_H + (count as i32 - 1).max(0) * ROW_GAP;
    let card_h = desired_h.clamp(320, max_h);

    // Match the preview pane to the selected window's aspect ratio so it hugs
    // the app instead of leaving wide side rims. A tiny uniform inset keeps the
    // pane's rounded frame visible.
    //
    // Dopasowuje panel podglądu do proporcji wybranego okna, żeby przylegał do
    // aplikacji zamiast zostawiać szerokie boczne marginesy. Drobny jednolity
    // margines zachowuje widoczną zaokrągloną ramkę panelu.
    let aspect = selected
        .and_then(|id| windows.iter().find(|window| window.id() == Some(id)))
        .map(|window| window.geometry().size)
        .map(|size| size.w.max(1) as f64 / size.h.max(1) as f64)
        .filter(|aspect| aspect.is_finite() && *aspect > 0.2 && *aspect < 5.0)
        .unwrap_or(16.0 / 9.0);

    // A smaller thumbnail than the card: the app keeps its proportions but the
    // preview reads as a compact companion, not a huge panel.
    //
    // Mniejsza miniatura niż karta: aplikacja zachowuje proporcje, ale podgląd
    // czyta się jako kompaktowy towarzysz, a nie wielki panel.
    let max_preview_w = (max_w - card_w - GAP).max(120);
    let preview_scale = preview_scale.clamp(0.4, 1.0);
    let mut preview_h = ((card_h as f64) * preview_scale).round() as i32;
    preview_h = preview_h.max(160).min(card_h);
    let mut preview_w = (preview_h as f64 * aspect).round() as i32;
    if preview_w > max_preview_w {
        preview_w = max_preview_w;
        preview_h = (preview_w as f64 / aspect).round() as i32;
    }
    preview_w = preview_w.max(100);
    preview_h = preview_h.max(80);

    let total_w = card_w + GAP + preview_w;
    let container = centered(area, Size::from((total_w, card_h)));

    let card = Rectangle::new(container.loc, Size::from((card_w, card_h)));
    let preview = Rectangle::new(
        container.loc + Point::from((card_w + GAP, (card_h - preview_h) / 2)),
        Size::from((preview_w, preview_h)),
    );

    // Fit the rows into the card, shrinking them for long lists.
    //
    // Dopasowuje wiersze do karty, zmniejszając je przy długich listach.
    let avail_h = (card_h - 2 * PAD).max(1);
    let row_h = if count == 0 {
        MIN_ROW_H
    } else {
        ((avail_h - (count as i32 - 1) * ROW_GAP) / count as i32).clamp(MIN_ROW_H, MAX_ROW_H)
    };
    let start_y = card.loc.y + PAD;

    let rows = windows
        .iter()
        .rev()
        .enumerate()
        .map(|(index, window)| Row {
            window: window.clone(),
            rect: Rectangle::new(
                Point::from((card.loc.x + PAD, start_y + index as i32 * (row_h + ROW_GAP))),
                Size::from((card_w - 2 * PAD, row_h)),
            ),
        })
        .collect();

    Layout {
        card,
        rows,
        preview,
    }
}

/// Finds the row under a global logical point.
///
/// Znajduje wiersz pod globalnym punktem logicznym.
pub fn row_at(layout: &Layout, point: Point<i32, Logical>) -> Option<&Row> {
    layout.rows.iter().find(|row| row.rect.contains(point))
}

/// Whether the point is inside the switcher (card or preview pane).
///
/// A click inside this region keeps the switcher open; a click outside closes it.
///
/// Czy punkt leży wewnątrz przełącznika (karta albo panel podglądu). Kliknięcie
/// wewnątrz zostawia go otwartym, a kliknięcie poza nim zamyka.
pub fn contains(layout: &Layout, point: Point<i32, Logical>) -> bool {
    layout.card.contains(point) || layout.preview.contains(point)
}

/// Fits a window of `size` into the preview pane and returns its rectangle and
/// render scale.
///
/// Dopasowuje okno o rozmiarze `size` do panelu podglądu i zwraca jego prostokąt
/// oraz skalę rysowania.
pub fn fit_preview(
    preview: Rectangle<i32, Logical>,
    size: Size<i32, Logical>,
    output_scale: f64,
) -> (Rectangle<i32, Logical>, f64) {
    let inner = Rectangle::new(
        preview.loc + Point::from((PREVIEW_PAD, PREVIEW_PAD)),
        Size::from((
            (preview.size.w - 2 * PREVIEW_PAD).max(1),
            (preview.size.h - 2 * PREVIEW_PAD).max(1),
        )),
    );
    // Never enlarge a window beyond 1:1; a small dialog should stay crisp.
    //
    // Nigdy nie powiększamy okna ponad 1:1; mały dialog ma pozostać ostry.
    let factor = (inner.size.w as f64 / size.w.max(1) as f64)
        .min(inner.size.h as f64 / size.h.max(1) as f64)
        .min(1.0);
    let thumb = Size::from((
        ((size.w as f64 * factor).round() as i32).max(1),
        ((size.h as f64 * factor).round() as i32).max(1),
    ));
    let loc = inner.loc
        + Point::from((
            ((inner.size.w - thumb.w).max(0) / 2),
            ((inner.size.h - thumb.h).max(0) / 2),
        ));
    (Rectangle::new(loc, thumb), output_scale * factor)
}

/// Linear selection step in a `count`-row list.
///
/// Liniowy krok zaznaczenia w liście o `count` wierszach.
pub fn step(index: usize, delta: i32, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    (index as i64 + delta as i64).rem_euclid(count as i64) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 0).into(), Size::from((1920, 1080)))
    }

    #[test]
    fn empty_list_has_a_card_and_no_rows() {
        let layout = layout(area(), &[], None, 0.8);
        assert!(layout.rows.is_empty());
        assert!(layout.card.size.w > 0 && layout.card.size.h > 0);
        // Card sits left of the preview, both inside the screen.
        assert!(layout.card.loc.x >= 0 && layout.card.loc.y >= 0);
        assert!(layout.preview.loc.x > layout.card.loc.x);
        assert!(layout.card.loc.x + layout.card.size.w <= 1920);
    }

    #[test]
    fn centered_rectangle_sits_in_the_middle() {
        let rect = centered(area(), Size::from((400, 200)));
        assert_eq!(rect.loc, Point::from((760, 440)));
    }

    #[test]
    fn hit_testing_covers_card_and_preview() {
        let layout = layout(area(), &[], None, 0.8);
        assert!(contains(&layout, layout.card.loc));
        assert!(contains(&layout, layout.preview.loc));
        assert!(!contains(&layout, (0, 0).into()));
        assert!(row_at(&layout, layout.card.loc).is_none());
    }

    #[test]
    fn selection_wraps_in_both_directions() {
        assert_eq!(step(0, 1, 3), 1);
        assert_eq!(step(2, 1, 3), 0);
        assert_eq!(step(0, -1, 3), 2);
        assert_eq!(step(0, 1, 0), 0);
    }

    #[test]
    fn preview_is_letterboxed_and_not_enlarged() {
        let preview = Rectangle::new((0, 0).into(), Size::from((400, 300)));
        let (rect, scale) = fit_preview(preview, Size::from((200, 150)), 1.0);
        assert_eq!(scale, 1.0);
        assert!(rect.size.w <= 400 && rect.size.h <= 300);

        let (rect, scale) = fit_preview(preview, Size::from((1600, 1200)), 1.0);
        assert!(rect.size.w <= 400 && rect.size.h <= 300);
        assert!(scale < 1.0);
    }
}
