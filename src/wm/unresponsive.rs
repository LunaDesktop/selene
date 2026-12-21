//! Unresponsive application detection and the "Application is not responding"
//! dialog.
//!
//! The compositor pings every visible xdg-toplevel client once a second with
//! `xdg_wm_base.ping`. A client that fails to answer a ping within
//! [`PING_TIMEOUT`] is considered frozen and a modal dialog is shown over its
//! output. The user can wait (the dialog hides and returns after
//! [`RENOTIFY_DELAY`] if the client is still frozen) or force-close the
//! application. If the client answers a ping in the meantime, the dialog
//! disappears on its own.
//!
//! Wykrywanie zawieszonych aplikacji i okno „Aplikacja nie odpowiada”.
//!
//! Kompozytor co sekundę wysyła `xdg_wm_base.ping` do każdego widocznego klienta
//! xdg-toplevel. Klient, który nie odpowie w ciągu [`PING_TIMEOUT`], jest
//! uznawany za zawieszonego i nad jego wyjściem pojawia się modalne okno. Można
//! poczekać (okno znika i wraca po [`RENOTIFY_DELAY`], jeśli klient nadal nie
//! odpowiada) albo wymusić zamknięcie aplikacji. Jeśli klient w międzyczasie
//! odpowie na ping, okno znika samo.

use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

use libluna_core::{style::weight, Color, IconTheme, Point as UiPoint, Rect as UiRect};
use libluna_render::{Scene, SoftwareRenderer, TextRun};
use libluna_widgets::IconName;
use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    input::keyboard::Keysym,
    output::Output,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::Resource,
    },
    utils::{Logical, Point, Rectangle, Transform, SERIAL_COUNTER},
    wayland::shell::{
        xdg::{ShellClient, ToplevelSurface},
        PingError,
    },
};
use tracing::{info, warn};

use crate::{
    state::{Backend, SeleneState},
    wm::{window::WindowElement, WindowId},
};

/// How often visible clients are pinged / checked.
///
/// Jak często widoczni klienci są pingowani i sprawdzani.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// How long a client may take to answer a ping before it is considered frozen.
///
/// Ile klient może zwlekać z odpowiedzią na ping, zanim zostanie uznany za
/// zawieszonego.
pub const PING_TIMEOUT: Duration = Duration::from_secs(4);

/// Delay before the dialog shows again after the user chose "Wait".
///
/// Opóźnienie ponownego pokazania okna po wybraniu „Czekaj”.
pub const RENOTIFY_DELAY: Duration = Duration::from_secs(10);

/// Dialog actions.
///
/// Akcje okna dialogowego.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogAction {
    /// Hide the dialog and try again later.
    ///
    /// Ukryj okno i sprawdź ponownie później.
    Wait,
    /// Force-close the application.
    ///
    /// Wymuś zamknięcie aplikacji.
    Close,
}

/// State of the modal dialog shown for one unresponsive client.
///
/// Stan modalnego okna dla jednego nieodpowiadającego klienta.
#[derive(Debug, Clone)]
pub struct UnresponsiveDialog {
    /// Window of the frozen client that is named in the dialog.
    ///
    /// Okno zawieszonego klienta, którego nazwa jest w oknie dialogowym.
    pub window: WindowId,
    /// Tracker key of the frozen shell client.
    ///
    /// Klucz śledzenia zawieszonego klienta powłoki.
    pub client: u64,
    /// Output that draws the dialog.
    ///
    /// Wyjście, na którym rysowane jest okno.
    pub output: Output,
    /// Window title (or app id) shown in the message.
    ///
    /// Tytuł okna (albo identyfikator aplikacji) pokazany w komunikacie.
    pub title: String,
    /// Button under the pointer, if any.
    ///
    /// Przycisk pod kursorem, jeśli jest.
    pub hovered: Option<DialogAction>,
}

/// Geometry of the dialog for one output area, in global logical pixels.
///
/// Geometria okna dla obszaru wyjścia w globalnych pikselach logicznych.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogLayout {
    pub panel: Rectangle<i32, Logical>,
    pub title: Rectangle<i32, Logical>,
    pub body: Rectangle<i32, Logical>,
    pub wait: Rectangle<i32, Logical>,
    pub close: Rectangle<i32, Logical>,
}

/// Fixed panel width and height in logical pixels.
///
/// Stała szerokość i wysokość panelu w pikselach logicznych.
const PANEL_W: i32 = 460;
const PANEL_H: i32 = 196;
/// Margin kept between the panel and the output edges.
///
/// Margines między panelem a krawędziami wyjścia.
const MARGIN: i32 = 32;
/// Inner padding of the panel.
///
/// Wewnętrzny margines panelu.
const PAD: i32 = 24;
/// Gap between the two buttons.
///
/// Odstęp między przyciskami.
const GAP: i32 = 12;
const BUTTON_H: i32 = 40;
const MAX_BUTTON_W: i32 = 132;
const TITLE_H: i32 = 28;
const ICON_SIZE: i32 = 24;

/// Computes the dialog geometry for one output area.
///
/// Oblicza geometrię okna dla obszaru wyjścia.
pub fn layout(area: Rectangle<i32, Logical>) -> DialogLayout {
    let w = PANEL_W.min((area.size.w - 2 * MARGIN).max(240));
    let h = PANEL_H.min((area.size.h - 2 * MARGIN).max(140));
    let panel = Rectangle::new(
        (
            area.loc.x + (area.size.w - w) / 2,
            area.loc.y + (area.size.h - h) / 2,
        )
            .into(),
        (w, h).into(),
    );
    let inner_x = panel.loc.x + PAD;
    let inner_w = (panel.size.w - 2 * PAD).max(0);
    let title = Rectangle::new(
        (inner_x, panel.loc.y + PAD).into(),
        (inner_w, TITLE_H).into(),
    );
    let body_y = title.loc.y + title.size.h + 8;
    let buttons_y = panel.loc.y + panel.size.h - PAD - BUTTON_H;
    let body_h = (buttons_y - 16 - body_y).max(0);
    let body = Rectangle::new((inner_x, body_y).into(), (inner_w, body_h).into());
    let button_w = ((inner_w - GAP) / 2).clamp(64, MAX_BUTTON_W);
    let close = Rectangle::new(
        (panel.loc.x + panel.size.w - PAD - button_w, buttons_y).into(),
        (button_w, BUTTON_H).into(),
    );
    let wait = Rectangle::new(
        (close.loc.x - GAP - button_w, buttons_y).into(),
        (button_w, BUTTON_H).into(),
    );
    DialogLayout {
        panel,
        title,
        body,
        wait,
        close,
    }
}

/// Returns the button under a global logical point.
///
/// Zwraca przycisk pod globalnym punktem logicznym.
pub fn hit(layout: &DialogLayout, point: Point<i32, Logical>) -> Option<DialogAction> {
    if layout.wait.contains(point) {
        Some(DialogAction::Wait)
    } else if layout.close.contains(point) {
        Some(DialogAction::Close)
    } else {
        None
    }
}

/// Per-client ping bookkeeping.
///
/// Księgowość pingów dla jednego klienta.
#[derive(Debug, Default)]
pub struct ClientWatch {
    /// When the currently pending ping was sent.
    ///
    /// Kiedy wysłano bieżący oczekujący ping.
    pending_since: Option<Instant>,
    /// Whether the client has already been flagged as unresponsive.
    ///
    /// Czy klient został już oznaczony jako nieodpowiadający.
    flagged: bool,
    /// Do when the dialog stays hidden after the user chose "Wait".
    ///
    /// Do kiedy okno pozostaje ukryte po wybraniu „Czekaj”.
    snooze_until: Option<Instant>,
}

impl ClientWatch {
    /// A fresh client needs an initial ping.
    ///
    /// Świeży klient wymaga pierwszego pingu.
    fn needs_ping(&self) -> bool {
        self.pending_since.is_none()
    }

    /// Records that a ping was sent (keeps the first send time).
    ///
    /// Odnotowuje wysłanie pingu (zachowuje czas pierwszego wysłania).
    fn ping_sent(&mut self, now: Instant) {
        if self.pending_since.is_none() {
            self.pending_since = Some(now);
        }
    }

    /// The client answered: clear the pending ping and any flag.
    ///
    /// Klient odpowiedział: czyścimy oczekujący ping i oznaczenie.
    fn pong(&mut self) {
        self.pending_since = None;
        self.flagged = false;
        self.snooze_until = None;
    }

    /// Returns whether the pending ping timed out and the dialog may be shown.
    ///
    /// Zwraca, czy oczekujący ping przekroczył czas i okno można pokazać.
    fn should_notify(&mut self, now: Instant, timeout: Duration) -> bool {
        let Some(sent_at) = self.pending_since else {
            return false;
        };
        if now.duration_since(sent_at) < timeout {
            return false;
        }
        self.flagged = true;
        self.snooze_until.is_none_or(|until| now >= until)
    }

    /// Hides the dialog for `delay` without stopping the timeout tracking.
    ///
    /// Ukrywa okno na `delay`, nie zatrzymując śledzenia przekroczenia czasu.
    fn snooze(&mut self, now: Instant, delay: Duration) {
        self.snooze_until = Some(now + delay);
    }
}

/// All unresponsive-client tracking for the compositor.
///
/// Cały stan śledzenia nieodpowiadających klientów kompozytora.
#[derive(Debug, Default)]
pub struct UnresponsiveState {
    /// Per-shell-client ping state, keyed by our synthetic client key.
    ///
    /// Stan pingów poszczególnych klientów powłoki, kluczowany naszym kluczem.
    pub clients: HashMap<u64, ClientWatch>,
    next_client: u64,
    /// Currently shown dialog, if any.
    ///
    /// Aktualnie pokazane okno, jeśli jest.
    pub dialog: Option<UnresponsiveDialog>,
}

impl UnresponsiveState {
    fn allocate_client_key(&mut self) -> u64 {
        if self.next_client == 0 {
            self.next_client = 1;
        }
        let key = self.next_client;
        self.next_client = self.next_client.wrapping_add(1).max(1);
        key
    }
}

/// Key stored in the shell client's `UserDataMap` so pong/destroy callbacks can
/// find the same tracking entry as the toplevel.
///
/// Klucz trzymany w `UserDataMap` klienta powłoki, żeby callbacki pong/destroy
/// trafiały w ten sam wpis co toplevel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShellClientKey(u64);

fn client_key(client: &ShellClient) -> Option<u64> {
    client
        .with_data(|data| data.get::<ShellClientKey>().map(|key| key.0))
        .ok()
        .flatten()
}

fn ensure_client_key(state: &mut UnresponsiveState, client: &ShellClient) -> Option<u64> {
    if let Some(key) = client_key(client) {
        return Some(key);
    }
    let key = state.allocate_client_key();
    client
        .with_data(|data| {
            data.get_or_insert::<ShellClientKey, _>(|| ShellClientKey(key))
                .0
        })
        .ok()
}

fn display_title(window: &WindowElement) -> String {
    window
        .title()
        .filter(|title| !title.trim().is_empty())
        .or_else(|| window.app_id().filter(|app| !app.trim().is_empty()))
        .unwrap_or_else(|| "Okno".to_owned())
}

impl<BackendData: Backend + 'static> SeleneState<BackendData> {
    /// Registers the repeating ping/check timer. Called once during init.
    ///
    /// Rejestruje powtarzający się timer pingowania/sprawdzania. Wołane raz
    /// podczas inicjalizacji.
    pub fn schedule_unresponsive_poll(&self) {
        let handle = self.handle.clone();
        if let Err(err) = handle.insert_source(
            Timer::from_duration(POLL_INTERVAL),
            |_, _, data: &mut SeleneState<BackendData>| {
                data.poll_unresponsive();
                data.schedule_unresponsive_poll();
                TimeoutAction::Drop
            },
        ) {
            warn!(
                ?err,
                "nie udało się zaplanować sprawdzania zawieszonych aplikacji"
            );
        }
    }

    /// Assigns a tracking key to a new xdg shell client.
    ///
    /// Nadaje klucz śledzenia nowemu klientowi powłoki xdg.
    pub fn register_unresponsive_client(&mut self, client: &ShellClient) {
        let _ = ensure_client_key(&mut self.unresponsive, client);
    }

    /// Called when a client answers a ping: it recovered.
    ///
    /// Wołane, gdy klient odpowie na ping: odzyskał sprawność.
    pub fn on_unresponsive_pong(&mut self, client: &ShellClient) {
        let Some(key) = client_key(client) else {
            return;
        };
        if let Some(watch) = self.unresponsive.clients.get_mut(&key) {
            watch.pong();
        }
        let hit = self
            .unresponsive
            .dialog
            .as_ref()
            .filter(|dialog| dialog.client == key)
            .map(|dialog| dialog.output.clone());
        if let Some(output) = hit {
            self.unresponsive.dialog = None;
            self.repaint_output(&output);
        }
    }

    /// Called when an xdg shell client disconnects.
    ///
    /// Wołane, gdy klient powłoki xdg się rozłącza.
    pub fn on_unresponsive_client_destroyed(&mut self, client: &ShellClient) {
        let Some(key) = client_key(client) else {
            return;
        };
        self.unresponsive.clients.remove(&key);
        let hit = self
            .unresponsive
            .dialog
            .as_ref()
            .filter(|dialog| dialog.client == key)
            .map(|dialog| dialog.output.clone());
        if let Some(output) = hit {
            self.unresponsive.dialog = None;
            self.repaint_output(&output);
        }
    }

    /// Called when a toplevel disappears while the dialog names it.
    ///
    /// Wołane, gdy toplevel znika, a okno dialogowe go wskazuje.
    pub fn on_unresponsive_toplevel_destroyed(&mut self, surface: &ToplevelSurface) {
        let Some(window) = self.window_for_surface(surface.wl_surface()) else {
            return;
        };
        let Some(id) = window.id() else {
            return;
        };
        let hit = self
            .unresponsive
            .dialog
            .as_ref()
            .filter(|dialog| dialog.window == id)
            .map(|dialog| dialog.output.clone());
        if let Some(output) = hit {
            self.unresponsive.dialog = None;
            self.repaint_output(&output);
        }
    }

    /// Pings visible xdg clients and raises/shows the dialog as needed.
    ///
    /// Pinguje widocznych klientów xdg i w razie potrzeby pokazuje okno.
    pub fn poll_unresponsive(&mut self) {
        let now = Instant::now();

        // Snapshot visible toplevels with their shell client and key. The
        // snapshot ends all borrows of `space` before we touch tracking state.
        //
        // Migawka widocznych topleveli z ich klientem powłoki i kluczem. Migawka
        // kończy pożyczenia `space`, zanim ruszamy stan śledzenia.
        let mut visible: Vec<(u64, WindowId, WindowElement, ShellClient)> = Vec::new();
        {
            let unresponsive = &mut self.unresponsive;
            for window in self.space.elements() {
                let Some(id) = window.id() else {
                    continue;
                };
                let Some(toplevel) = window.0.toplevel() else {
                    continue;
                };
                let client = toplevel.client();
                let Some(key) = ensure_client_key(unresponsive, &client) else {
                    continue;
                };
                visible.push((key, id, window.clone(), client));
            }
        }

        let mut groups: HashMap<u64, Vec<(WindowId, WindowElement, ShellClient)>> = HashMap::new();
        for (key, id, window, client) in visible {
            groups.entry(key).or_default().push((id, window, client));
        }

        let mut to_notify: Vec<u64> = Vec::new();
        let mut dead_keys: Vec<u64> = Vec::new();
        for (key, windows) in &groups {
            let watch = self.unresponsive.clients.entry(*key).or_default();
            if watch.needs_ping() {
                let serial = SERIAL_COUNTER.next_serial();
                match windows[0].2.send_ping(serial) {
                    Ok(()) | Err(PingError::PingAlreadyPending(_)) => watch.ping_sent(now),
                    Err(PingError::DeadSurface) => {
                        dead_keys.push(*key);
                        continue;
                    }
                }
            }
            if watch.should_notify(now, PING_TIMEOUT) {
                to_notify.push(*key);
            }
        }
        for key in dead_keys {
            self.unresponsive.clients.remove(&key);
        }

        // Close the dialog if its window is gone or its client stopped being
        // visible (closed, moved away, or disconnected).
        //
        // Zamykamy okno, jeśli jego okno zniknęło albo klient przestał być
        // widoczny (zamknięty, przeniesiony na inną przestrzeń lub rozłączony).
        if let Some(dialog) = self.unresponsive.dialog.clone() {
            let still_visible =
                groups.contains_key(&dialog.client) && self.window_by_id(dialog.window).is_some();
            if !still_visible {
                self.unresponsive.dialog = None;
                self.repaint_output(&dialog.output);
            }
        }

        if self.unresponsive.dialog.is_some()
            || self.overview.is_some()
            || self.region_select.is_some()
        {
            return;
        }

        // Show one dialog at a time; remaining frozen clients are picked up on
        // the next tick after the current one is dismissed or closed.
        //
        // Pokazujemy jedno okno naraz; pozostali zawieszeni klienci zostaną
        // wybrani w kolejnym takcie po zamknięciu albo odłożeniu okna.
        for key in to_notify {
            let Some(windows) = groups.get(&key) else {
                continue;
            };
            let chosen = windows
                .iter()
                .find(|(id, _, _)| Some(*id) == self.focused_window)
                .or_else(|| windows.first());
            let Some((id, window, _)) = chosen else {
                continue;
            };
            let Some(output) = self
                .space
                .outputs_for_element(window)
                .into_iter()
                .next()
                .or_else(|| self.space.outputs().next().cloned())
            else {
                continue;
            };
            info!(window = ?id, title = %display_title(window), "aplikacja nie odpowiada");
            self.unresponsive.dialog = Some(UnresponsiveDialog {
                window: *id,
                client: key,
                output: output.clone(),
                title: display_title(window),
                hovered: None,
            });
            self.repaint_output(&output);
            break;
        }
    }

    /// Geometry of the current dialog on the output it belongs to.
    ///
    /// Geometria bieżącego okna na należącym do niego wyjściu.
    pub fn unresponsive_layout(&self) -> Option<DialogLayout> {
        let dialog = self.unresponsive.dialog.as_ref()?;
        let area = self.space.output_geometry(&dialog.output)?;
        Some(layout(area))
    }

    /// Updates the hovered button as the pointer moves over the dialog.
    ///
    /// Aktualizuje przycisk pod kursorem, gdy wskaźnik porusza się po oknie.
    pub fn update_unresponsive_hover(&mut self, location: Point<f64, Logical>) {
        let Some(layout) = self.unresponsive_layout() else {
            return;
        };
        let hovered = hit(&layout, location.to_i32_round());
        let changed = if let Some(dialog) = self.unresponsive.dialog.as_mut() {
            if dialog.hovered != hovered {
                dialog.hovered = hovered;
                Some(dialog.output.clone())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(output) = changed {
            self.repaint_output(&output);
        }
    }

    /// Handles a left click while the dialog is open. Returns `true` when the
    /// click was consumed.
    ///
    /// Obsługuje lewy klik przy otwartym oknie. Zwraca `true`, gdy klik został
    /// zużyty.
    pub fn handle_unresponsive_click(&mut self, location: Point<i32, Logical>) -> bool {
        let Some(layout) = self.unresponsive_layout() else {
            return false;
        };
        match hit(&layout, location) {
            Some(DialogAction::Wait) => self.unresponsive_wait(),
            Some(DialogAction::Close) => self.unresponsive_close(),
            None => {}
        }
        true
    }

    /// Handles a pressed key while the dialog is open. Returns `true` when the
    /// key was consumed (Escape = wait, Enter = force close).
    ///
    /// Obsługuje wciśnięty klawisz przy otwartym oknie. Zwraca `true`, gdy
    /// klawisz został zużyty (Escape = czekaj, Enter = wymuś zamknięcie).
    pub fn handle_unresponsive_key(&mut self, keysym: Keysym) -> bool {
        if self.unresponsive.dialog.is_none() {
            return false;
        }
        match keysym {
            Keysym::Escape => self.unresponsive_wait(),
            Keysym::Return | Keysym::KP_Enter => self.unresponsive_close(),
            _ => {}
        }
        true
    }

    /// "Wait": hide the dialog and re-check later.
    ///
    /// „Czekaj”: ukrywa okno i sprawdzi ponownie później.
    pub fn unresponsive_wait(&mut self) {
        let Some(dialog) = self.unresponsive.dialog.take() else {
            return;
        };
        if let Some(watch) = self.unresponsive.clients.get_mut(&dialog.client) {
            watch.snooze(Instant::now(), RENOTIFY_DELAY);
        }
        self.repaint_output(&dialog.output);
    }

    /// "Close": force-close the frozen application.
    ///
    /// „Zamknij”: wymusza zamknięcie zawieszonej aplikacji.
    pub fn unresponsive_close(&mut self) {
        let Some(dialog) = self.unresponsive.dialog.take() else {
            return;
        };
        self.repaint_output(&dialog.output);
        self.unresponsive.clients.remove(&dialog.client);
        if let Some(window) = self.window_by_id(dialog.window) {
            force_close_window(self, &window);
        }
    }

    fn repaint_output(&mut self, output: &Output) {
        self.backend_data.reset_buffers(output);
        self.backend_data.request_repaint(output);
    }
}

/// Terminates the client behind an unresponsive window.
///
/// Zamyka klienta stojącego za nieodpowiadającym oknem.
fn force_close_window<B: Backend + 'static>(state: &SeleneState<B>, window: &WindowElement) {
    #[cfg(feature = "xwayland")]
    if let Some(surface) = window.0.x11_surface() {
        let pid = surface
            .pid()
            .map(|pid| pid as i32)
            .or_else(|| surface.get_client_pid().ok().map(|pid| pid as i32));
        let _ = surface.close();
        if let Some(pid) = pid {
            kill_pid(pid);
        }
        return;
    }

    if let Some(toplevel) = window.0.toplevel() {
        let client = toplevel.client();
        // The client is frozen, so a polite close request would never be read.
        // Post the xdg-shell unresponsive protocol error (disconnects the
        // client) and terminate its process as a fallback.
        //
        // Klient jest zawieszony, więc uprzejma prośba o zamknięcie nigdy nie
        // zostanie odczytana. Wysyłamy błąd protokołu xdg-shell o braku
        // odpowiedzi (rozłącza klienta) i dodatkowo kończymy jego proces.
        let pid = window
            .wl_surface()
            .and_then(|surface| surface.client())
            .and_then(|client| client.get_credentials(&state.display_handle).ok())
            .map(|credentials| credentials.pid);
        let _ = client.unresponsive();
        if let Some(pid) = pid {
            kill_pid(pid);
        }
    }
}

fn kill_pid(pid: i32) {
    if pid <= 0 || pid as u32 == std::process::id() {
        return;
    }
    let Some(pid) = rustix::process::Pid::from_raw(pid) else {
        return;
    };
    match rustix::process::kill_process(pid, rustix::process::Signal::Kill) {
        Ok(()) => info!(
            pid = pid.as_raw_nonzero().get(),
            "wymuszono zamknięcie aplikacji"
        ),
        Err(err) => warn!(
            pid = pid.as_raw_nonzero().get(),
            ?err,
            "nie udało się zakończyć zawieszonej aplikacji"
        ),
    }
}

struct Cache {
    key: u64,
    buffer: MemoryRenderBuffer,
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

fn signature(
    panel: Rectangle<i32, Logical>,
    title: &str,
    hovered: Option<DialogAction>,
    scale: f64,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    panel.size.w.hash(&mut hasher);
    panel.size.h.hash(&mut hasher);
    title.hash(&mut hasher);
    hovered.map(|action| action as u8).hash(&mut hasher);
    scale.to_bits().hash(&mut hasher);
    hasher.finish()
}

/// Returns a cached GPU buffer for the dialog panel, rendering on a miss.
///
/// Zwraca bufor GPU panelu okna z cache, rysując go przy chybieniu.
pub fn dialog_buffer(
    dialog: &UnresponsiveDialog,
    area: Rectangle<i32, Logical>,
    scale: f64,
) -> Option<(MemoryRenderBuffer, Rectangle<i32, Logical>)> {
    let layout = layout(area);
    let key = signature(layout.panel, &dialog.title, dialog.hovered, scale);
    {
        let guard = lock(cache());
        if let Some(cached) = guard.as_ref() {
            if cached.key == key {
                return Some((cached.buffer.clone(), cached.rect));
            }
        }
    }

    let phys_w = (layout.panel.size.w as f64 * scale).round() as i32;
    let phys_h = (layout.panel.size.h as f64 * scale).round() as i32;
    if phys_w <= 0 || phys_h <= 0 {
        return None;
    }

    let rgba = render(
        &layout,
        &dialog.title,
        dialog.hovered,
        scale,
        phys_w as u32,
        phys_h as u32,
    );
    // `None` opaque regions: the panel has rounded corners, so the renderer
    // must blend it instead of treating the buffer as a solid rectangle.
    //
    // Brak regionów nieprzezroczystych: panel ma zaokrąglone rogi, więc
    // renderer musi go mieszać, a nie traktować jak pełny prostokąt.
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
        rect: layout.panel,
    });
    Some((buffer, layout.panel))
}

fn render(
    layout: &DialogLayout,
    title: &str,
    hovered: Option<DialogAction>,
    scale: f64,
    phys_w: u32,
    phys_h: u32,
) -> Vec<u8> {
    let theme = crate::wm::ssd::current_theme();
    let mut renderer = SoftwareRenderer::new(phys_w, phys_h);
    let mut scene = Scene::new();

    let ox = layout.panel.loc.x as f64;
    let oy = layout.panel.loc.y as f64;
    let local = |rect: Rectangle<i32, Logical>| {
        UiRect::from_xywh(
            rect.loc.x as f64 - ox,
            rect.loc.y as f64 - oy,
            rect.size.w as f64,
            rect.size.h as f64,
        )
    };

    let panel = UiRect::from_xywh(
        0.0,
        0.0,
        layout.panel.size.w as f64,
        layout.panel.size.h as f64,
    );
    scene.fill_rounded_rect(panel, 18.0, theme.colors.card_bg);
    scene.stroke_rounded_rect(panel, 18.0, 1.0, theme.colors.border);

    let title_rect = local(layout.title);
    let icon = UiRect::from_xywh(
        title_rect.x(),
        title_rect.y() + (title_rect.height() - ICON_SIZE as f64) / 2.0,
        ICON_SIZE as f64,
        ICON_SIZE as f64,
    );
    {
        let text_engine = renderer.text_layout();
        let mut paint = libluna_widgets::PaintCtx::new(&mut scene, &theme, text_engine);
        libluna_widgets::paint_icon_themed(
            &mut paint,
            IconName::Info,
            icon,
            theme.colors.warning,
            IconTheme::Monochrome,
        );
    }

    let heading = theme.typography.heading;
    let icon_gap = 12.0;
    let title_x = title_rect.x() + ICON_SIZE as f64 + icon_gap;
    let title_max = (title_rect.width() - ICON_SIZE as f64 - icon_gap).max(0.0);
    let title_text = super::switcher::fit(
        &renderer,
        "Aplikacja nie odpowiada",
        title_max,
        heading.size,
        heading.weight,
    );
    let title_baseline =
        title_rect.y() + (title_rect.height() - heading.size) / 2.0 + heading.size * 0.9;
    scene.text(
        TextRun::new(
            UiPoint::new(title_x, title_baseline),
            title_text,
            heading.size,
        )
        .with_weight(heading.weight)
        .with_color(theme.colors.text),
    );

    let body = theme.typography.body;
    let body_rect = local(layout.body);
    let message = format!(
        "„{title}” nie reaguje. Możesz poczekać, aż wróci, albo wymusić zamknięcie aplikacji."
    );
    let lines = wrap(
        &renderer,
        &message,
        body_rect.width(),
        body.size,
        body.weight,
    );
    for (index, line) in lines.iter().take(2).enumerate() {
        let baseline = body_rect.y() + (index as f64) * body.line_height + body.size * 0.9;
        scene.text(
            TextRun::new(
                UiPoint::new(body_rect.x(), baseline),
                line.clone(),
                body.size,
            )
            .with_weight(body.weight)
            .with_color(theme.colors.dim_text),
        );
    }

    draw_button(
        &mut scene,
        &renderer,
        &theme,
        local(layout.wait),
        "Czekaj",
        false,
        hovered == Some(DialogAction::Wait),
    );
    draw_button(
        &mut scene,
        &renderer,
        &theme,
        local(layout.close),
        "Zamknij",
        true,
        hovered == Some(DialogAction::Close),
    );

    renderer.draw(&scene, scale, Color::TRANSPARENT);
    renderer.data().to_vec()
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    scene: &mut Scene,
    renderer: &SoftwareRenderer,
    theme: &libluna_core::Theme,
    rect: UiRect,
    label: &str,
    primary: bool,
    hovered: bool,
) {
    let bg = if primary {
        if hovered {
            theme.colors.accent.with_alpha(0.88)
        } else {
            theme.colors.accent
        }
    } else if hovered {
        theme.colors.text.with_alpha(0.14)
    } else {
        theme.colors.shade
    };
    scene.fill_rounded_rect(rect, 10.0, bg);
    let fg = if primary {
        theme.colors.accent_fg
    } else {
        theme.colors.text
    };
    let size = theme.typography.body.size;
    let weight = weight::MEDIUM;
    let text_w = renderer.measure_text(label, size, weight).width;
    let x = rect.x() + (rect.width() - text_w) / 2.0;
    let baseline = rect.y() + (rect.height() - size) / 2.0 + size * 0.9;
    scene.text(
        TextRun::new(UiPoint::new(x, baseline), label, size)
            .with_weight(weight)
            .with_color(fg),
    );
}

/// Greedy word wrap into at most two lines, ellipsizing overflow.
///
/// Zawijanie po słowach do maksymalnie dwóch linii, z wielokropkiem przy
/// przepełnieniu.
fn wrap(
    renderer: &SoftwareRenderer,
    text: &str,
    max_w: f64,
    size: f64,
    weight: u16,
) -> Vec<String> {
    if max_w <= 0.0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_owned()
        } else {
            format!("{current} {word}")
        };
        if current.is_empty() || renderer.measure_text(&candidate, size, weight).width <= max_w {
            current = candidate;
        } else {
            lines.push(std::mem::take(&mut current));
            current = word.to_owned();
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.len() > 2 {
        let rest = lines.split_off(2).join(" ");
        let second = format!("{} {}", lines.pop().unwrap_or_default(), rest);
        lines.push(super::switcher::fit(renderer, &second, max_w, size, weight));
    } else if let Some(last) = lines.last_mut() {
        if renderer.measure_text(last, size, weight).width > max_w {
            *last = super::switcher::fit(renderer, last, max_w, size, weight);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    fn area() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 0).into(), Size::from((1920, 1080)))
    }

    #[test]
    fn layout_is_centered_and_buttons_are_inside_the_panel() {
        let layout = layout(area());
        assert_eq!(layout.panel.size.w, PANEL_W);
        assert_eq!(layout.panel.size.h, PANEL_H);
        assert_eq!(layout.panel.loc.x, (1920 - PANEL_W) / 2);
        assert_eq!(layout.panel.loc.y, (1080 - PANEL_H) / 2);
        let wait = layout.wait;
        let close = layout.close;
        assert!(wait.loc.x >= layout.panel.loc.x + PAD);
        assert!(wait.loc.x + wait.size.w <= close.loc.x);
        assert_eq!(
            close.loc.x + close.size.w,
            layout.panel.loc.x + layout.panel.size.w - PAD
        );
        assert!(wait.loc.y + wait.size.h <= layout.panel.loc.y + layout.panel.size.h);
    }

    #[test]
    fn layout_offsets_with_a_non_zero_output_origin() {
        let shifted = Rectangle::new((1920, 200).into(), Size::from((1280, 720)));
        let layout = layout(shifted);
        assert!(layout.panel.loc.x >= 1920);
        assert!(layout.panel.loc.y >= 200);
        assert!(layout.panel.loc.x + layout.panel.size.w <= 1920 + 1280);
        assert!(layout.panel.loc.y + layout.panel.size.h <= 200 + 720);
    }

    #[test]
    fn hit_test_maps_points_to_the_right_button() {
        let layout = layout(area());
        let center = |rect: Rectangle<i32, Logical>| {
            Point::from((rect.loc.x + rect.size.w / 2, rect.loc.y + rect.size.h / 2))
        };
        assert_eq!(hit(&layout, center(layout.wait)), Some(DialogAction::Wait));
        assert_eq!(
            hit(&layout, center(layout.close)),
            Some(DialogAction::Close)
        );
        // Empty area of the panel is not a button.
        //
        // Pusty obszar panelu to nie przycisk.
        assert_eq!(hit(&layout, layout.panel.loc + Point::from((4, 4))), None);
        assert_eq!(hit(&layout, Point::from((5, 5))), None);
    }

    #[test]
    fn watch_flags_a_client_only_after_the_timeout_and_recovers_on_pong() {
        let start = Instant::now();
        let mut watch = ClientWatch::default();

        assert!(watch.needs_ping());
        assert!(!watch.should_notify(start, PING_TIMEOUT));

        watch.ping_sent(start);
        assert!(!watch.needs_ping());
        assert!(!watch.should_notify(start + Duration::from_secs(2), PING_TIMEOUT));
        assert!(watch.should_notify(start + PING_TIMEOUT, PING_TIMEOUT));

        watch.snooze(start + PING_TIMEOUT, RENOTIFY_DELAY);
        assert!(!watch.should_notify(start + PING_TIMEOUT + Duration::from_secs(1), PING_TIMEOUT));
        assert!(watch.should_notify(start + PING_TIMEOUT + RENOTIFY_DELAY, PING_TIMEOUT));

        watch.pong();
        assert!(watch.needs_ping());
        assert!(!watch.should_notify(start + Duration::from_secs(60), PING_TIMEOUT));

        watch.ping_sent(start + Duration::from_secs(60));
        assert!(!watch.should_notify(start + Duration::from_secs(61), PING_TIMEOUT));
    }

    #[test]
    fn panel_has_opaque_centre_and_transparent_rounded_corners() {
        let layout = layout(area());
        let phys_w = layout.panel.size.w as u32;
        let phys_h = layout.panel.size.h as u32;
        let rgba = render(&layout, "Test", None, 1.0, phys_w, phys_h);
        assert_eq!(rgba.len(), (phys_w * phys_h * 4) as usize);
        let alpha_at = |x: usize, y: usize| rgba[(y * phys_w as usize + x) * 4 + 3];
        assert_eq!(alpha_at(0, 0), 0, "corner should be transparent");
        assert_eq!(
            alpha_at(phys_w as usize / 2, phys_h as usize / 2),
            255,
            "panel centre should be opaque"
        );
    }
}
