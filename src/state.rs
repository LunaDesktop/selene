//! Shared compositor state.
//!
//! `SeleneState` owns the Smithay protocol state, the window `Space`, and the
//! runtime config. Backends get `&mut SeleneState`; they don't keep their own
//! copy of the window policy.
//!
//! `SeleneState` trzyma stan protokołów Smithaya, przestrzeń okien
//! (`Space`) i konfigurację. Backendy dostają `&mut SeleneState` i nie
//! duplikują polityki okien.

use std::{
    collections::HashMap,
    env,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::element::{
        default_primary_scanout_output_compare, utils::select_dmabuf_feedback, RenderElementStates,
    },
    desktop::{
        utils::{
            surface_presentation_feedback_flags_from_states, surface_primary_scanout_output,
            update_surface_primary_scanout_output, with_surfaces_surface_tree,
            OutputPresentationFeedback,
        },
        PopupManager, Space,
    },
    input::{
        keyboard::{Keysym, LedState, XkbConfig},
        pointer::{CursorImageStatus, PointerHandle},
        Seat, SeatState,
    },
    output::Output,
    reexports::{
        calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction, RegistrationToken},
        wayland_server::{
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
            Display, DisplayHandle, Resource,
        },
    },
    utils::{Clock, IsAlive, Logical, Monotonic, Physical, Point, Rectangle, Time},
    wayland::{
        commit_timing::{CommitTimerBarrierStateUserData, CommitTimingManagerState},
        compositor::{CompositorClientState, CompositorState},
        dmabuf::DmabufFeedback,
        fifo::{FifoBarrierCachedState, FifoManagerState},
        fractional_scale::{with_fractional_scale, FractionalScaleManagerState},
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState,
        output::OutputManagerState,
        pointer_constraints::PointerConstraintsState,
        presentation::PresentationState,
        relative_pointer::RelativePointerManagerState,
        selection::{
            data_device::DataDeviceState, primary_selection::PrimarySelectionState,
            wlr_data_control::DataControlState,
        },
        shell::{
            wlr_layer::WlrLayerShellState,
            xdg::{decoration::XdgDecorationState, XdgShellState},
        },
        shm::ShmState,
        single_pixel_buffer::SinglePixelBufferState,
        socket::ListeningSocketSource,
        viewporter::ViewporterState,
        xdg_activation::XdgActivationState,
    },
};
#[cfg(feature = "xwayland")]
use smithay::{
    wayland::{xwayland_keyboard_grab::XWaylandKeyboardGrabState, xwayland_shell},
    xwayland::{X11Wm, XWayland, XWaylandEvent},
};
use tracing::{info, warn};

use libluna_core::workspaces::WorkspaceLayout;

use crate::{
    handlers::workspace::WorkspaceProtocol,
    ipc,
    wm::{keybinds::Keybinds, WindowElement, WindowId},
};

/// When do we give a window keyboard focus on pointer movement?
///
/// Kiedy dawać oknu focus, gdy ruszamy myszą.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPolicy {
    /// Only after a click (the default).
    /// Focus zmieniamy dopiero po kliknięciu (domyślnie).
    Click,
    /// As soon as the pointer enters a window.
    /// Focus idzie za wskaźnikiem.
    Hover,
}

impl FocusPolicy {
    fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "click" | "click-to-focus" | "klik" => Some(Self::Click),
            "hover" | "sloppy" => Some(Self::Hover),
            _ => None,
        }
    }
}

/// Keyboard configuration passed to xkbcommon.
///
/// Układ i wariant klawiatury dla xkbcommon.
#[derive(Debug, Clone)]
pub struct KeyboardConfig {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: Option<String>,
}

impl Default for KeyboardConfig {
    fn default() -> Self {
        Self {
            rules: String::new(),
            model: String::new(),
            layout: "pl".into(),
            variant: String::new(),
            options: None,
        }
    }
}

impl KeyboardConfig {
    pub fn xkb(&self) -> XkbConfig<'_> {
        XkbConfig {
            rules: &self.rules,
            model: &self.model,
            layout: &self.layout,
            variant: &self.variant,
            options: self.options.clone(),
        }
    }
}

/// Selene configuration collected from environment variables.
///
/// Konfiguracja Selene z envów.
#[derive(Debug, Clone)]
pub struct SeleneConfig {
    pub keyboard: KeyboardConfig,
    pub keybinds: Keybinds,
    pub focus_policy: FocusPolicy,
    pub terminal: String,
    pub socket_path: PathBuf,
    /// Session/seat name; the udev backend overrides it with libseat's name.
    /// Nazwa sesji/seatu; backend udev nadpisze ją nazwą z libseat.
    pub seat_name: String,
}

impl Default for SeleneConfig {
    fn default() -> Self {
        Self {
            keyboard: KeyboardConfig::default(),
            keybinds: Keybinds::default(),
            focus_policy: FocusPolicy::Click,
            terminal: default_terminal(),
            socket_path: default_ipc_path(),
            seat_name: "selene".into(),
        }
    }
}

/// First non-empty environment variable from the list.
fn env_nonempty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Keyboard layout from `/etc/default/keyboard` (written by the installer).
///
/// Układ klawiatury z `/etc/default/keyboard` (zapisuje instalator).
fn system_keyboard() -> (Option<String>, Option<String>, Option<String>) {
    let mut layout = None;
    let mut variant = None;
    let mut options = None;
    let Ok(text) = std::fs::read_to_string("/etc/default/keyboard") else {
        return (layout, variant, options);
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_owned();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "XKBLAYOUT" => layout = Some(value),
            "XKBVARIANT" => variant = Some(value),
            "XKBOPTIONS" => options = Some(value),
            _ => {}
        }
    }
    (layout, variant, options)
}

impl SeleneConfig {
    pub fn from_env() -> Self {
        let mut config = Self::default();
        let (sys_layout, sys_variant, sys_options) = system_keyboard();

        // Kolejność: SELENE_KEYBOARD_* → XKB_DEFAULT_* (środowisko) →
        // /etc/default/keyboard (instalator) → domyślny „pl”.
        if let Some(layout) = env_nonempty("SELENE_KEYBOARD_LAYOUT")
            .or_else(|| env_nonempty("XKB_DEFAULT_LAYOUT"))
            .or(sys_layout)
        {
            config.keyboard.layout = layout;
        }
        if let Some(variant) = env_nonempty("SELENE_KEYBOARD_VARIANT")
            .or_else(|| env_nonempty("XKB_DEFAULT_VARIANT"))
            .or(sys_variant)
        {
            config.keyboard.variant = variant;
        }
        if let Some(options) = env_nonempty("SELENE_KEYBOARD_OPTIONS")
            .or_else(|| env_nonempty("XKB_DEFAULT_OPTIONS"))
            .or(sys_options)
        {
            config.keyboard.options = Some(options);
        }
        if let Ok(terminal) = env::var("SELENE_TERMINAL") {
            if !terminal.trim().is_empty() {
                config.terminal = terminal;
            }
        }
        if let Ok(policy) = env::var("SELENE_FOCUS_POLICY") {
            if let Some(policy) = FocusPolicy::parse(&policy) {
                config.focus_policy = policy;
            } else {
                warn!(policy, "nieznana wartość SELENE_FOCUS_POLICY, używam click");
            }
        }
        if let Ok(path) = env::var("SELENE_SOCKET") {
            if !path.trim().is_empty() {
                config.socket_path = PathBuf::from(path);
            }
        }
        if let Ok(seat) = env::var("SELENE_SEAT") {
            if !seat.trim().is_empty() {
                config.seat_name = seat;
            }
        }

        config
    }
}

fn default_terminal() -> String {
    for candidate in ["foot", "alacritty", "kitty", "wezterm", "luna-terminal"] {
        if let Some(path) = find_in_path(candidate) {
            return path;
        }
    }
    "foot".into()
}

fn find_in_path(binary: &str) -> Option<String> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn default_ipc_path() -> PathBuf {
    // Tylko prywatny runtime użytkownika; bez fallbacku `/tmp`.
    private_runtime_dir()
        .map(|dir| dir.join("selene.sock"))
        .unwrap_or_else(|| PathBuf::from("/nonexistent/selene.sock"))
}

fn private_runtime_dir() -> Option<PathBuf> {
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let dir = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?;
    libluna_core::runtime::is_private_dir_owned_by(&dir, uid).then_some(dir)
}

/// Where `luna-wayland` / `luna-outputs` markers go.
///
/// Defaults to `XDG_RUNTIME_DIR`. `SELENE_MARKER_DIR` is mainly for nested
/// tests so they don't overwrite the markers of the live session; it must also
/// be a private directory of the current user.
pub(crate) fn marker_dir() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("SELENE_MARKER_DIR").map(PathBuf::from) {
        let uid = std::fs::metadata("/proc/self").ok()?.uid();
        return libluna_core::runtime::is_private_dir_owned_by(&dir, uid).then_some(dir);
    }
    private_runtime_dir()
}

#[derive(Debug, Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

#[derive(Debug)]
pub struct DndIcon {
    pub surface: WlSurface,
    pub offset: Point<i32, Logical>,
}

/// A pending screenshot for one output.
///
/// Oczekujący zrzut dla jednego wyjścia.
#[derive(Debug, Clone)]
pub struct ScreenshotJob {
    pub output: String,
    pub path: PathBuf,
    /// Output-local crop in physical pixels; `None` = the whole output.
    ///
    /// Wycinek w pikselach fizycznych względem wyjścia; `None` = całe wyjście.
    pub crop: Option<Rectangle<i32, Physical>>,
}

/// One window-preview render requested by the shell on taskbar hover.
///
/// Jedno renderowanie podglądu okna zgłoszone przez powłokę po najechaniu na
/// przycisk aplikacji.
#[derive(Debug, Clone)]
pub struct PreviewJob {
    /// Output that should render the preview (the one under the pointer).
    ///
    /// Wyjście, które ma wyrenderować podgląd (to pod kursorem).
    pub output: String,
    /// Request token, echoed back so the shell can drop stale images.
    ///
    /// Token żądania, odsyłany z powrotem, żeby powłoka odrzuciła stare obrazy.
    pub nonce: u64,
    /// Application id (may be empty for some clients).
    ///
    /// Identyfikator aplikacji (może być pusty u niektórych klientów).
    pub app_id: String,
    /// Window title to look up in the registered window list.
    ///
    /// Tytuł okna do odnalezienia na liście zarejestrowanych okien.
    pub title: String,
    pub path: PathBuf,
}

/// Collapses control characters so titles fit the line-based socket protocol.
///
/// Sprowadza znaki sterujące do spacji, żeby tytuły pasowały do linijkowego
/// protokołu gniazda.
fn single_line(value: &str) -> String {
    value.replace(['\t', '\n', '\r'], " ").trim().to_owned()
}

/// What to do with the region chosen interactively.
///
/// Co zrobić z obszarem wybranym interaktywnie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionIntent {
    /// Save the region as a PNG screenshot.
    ///
    /// Zapisz obszar jako zrzut PNG.
    Screenshot,
    /// Start recording the region (optionally with audio).
    ///
    /// Zacznij nagrywać obszar (opcjonalnie z audio).
    Record { audio: bool },
}

/// Interactive region selection in progress.
///
/// Trwające interaktywne zaznaczanie obszaru.
#[derive(Debug, Clone)]
pub struct RegionSelect {
    pub output: Output,
    pub start: Option<Point<f64, Logical>>,
    pub current: Option<Point<f64, Logical>>,
    /// What happens when the selection is confirmed.
    ///
    /// Co się dzieje po zatwierdzeniu zaznaczenia.
    pub intent: RegionIntent,
}

/// State shared by backends and handlers.
///
/// Stan współdzielony przez backendy i handlery.
#[derive(Debug)]
pub struct SeleneState<BackendData: Backend + 'static> {
    pub backend_data: BackendData,
    pub socket_name: Option<String>,
    pub display_handle: DisplayHandle,
    pub running: Arc<AtomicBool>,
    pub handle: LoopHandle<'static, SeleneState<BackendData>>,

    // Przestrzeń robocza i popupy.
    pub space: Space<WindowElement>,
    pub popups: PopupManager,

    // Protokoły Smithaya.
    pub compositor_state: CompositorState,
    pub data_device_state: DataDeviceState,
    pub layer_shell_state: WlrLayerShellState,
    pub output_manager_state: OutputManagerState,
    pub primary_selection_state: PrimarySelectionState,
    pub data_control_state: DataControlState,
    /// Cached plain-text clipboard served by the compositor after the source exits.
    pub clipboard_cache: crate::clipboard::ClipboardCache,
    pub seat_state: SeatState<SeleneState<BackendData>>,
    pub keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    pub shm_state: ShmState,
    pub viewporter_state: ViewporterState,
    pub xdg_activation_state: XdgActivationState,
    pub xdg_decoration_state: XdgDecorationState,
    pub xdg_shell_state: XdgShellState,
    pub presentation_state: PresentationState,
    pub fractional_scale_manager_state: FractionalScaleManagerState,
    pub single_pixel_buffer_state: SinglePixelBufferState,
    pub fifo_manager_state: FifoManagerState,
    pub commit_timing_manager_state: CommitTimingManagerState,
    #[cfg(feature = "xwayland")]
    pub xwayland_shell_state: xwayland_shell::XWaylandShellState,
    pub foreign_toplevel: crate::handlers::foreign_toplevel::ForeignToplevelState,
    pub workspace_protocol: WorkspaceProtocol,

    pub dnd_icon: Option<DndIcon>,

    // Wejście.
    pub suppressed_keys: Vec<Keysym>,
    /// Last forwarded press per keycode; used to drop the duplicate press that
    /// keyboards with two HID interfaces report for a single physical key.
    ///
    /// Ostatnie wysłane wciśnięcie dla każdego kodu klawisza; pozwala odrzucić
    /// zdublowane wciśnięcie, które klawiatury z dwoma interfejsami HID
    /// raportują dla jednego fizycznego klawisza.
    pub recent_key_presses: HashMap<u32, Instant>,
    pub cursor_status: CursorImageStatus,
    pub seat_name: String,
    pub seat: Seat<SeleneState<BackendData>>,
    pub clock: Clock<Monotonic>,
    pub pointer: PointerHandle<SeleneState<BackendData>>,
    pub cursor_position_hint: Option<(WlSurface, Point<f64, Logical>)>,
    /// Running X11 window manager (set once XWayland is ready).
    ///
    /// Działający menedżer okien X11 (ustawiany, gdy XWayland będzie gotowy).
    #[cfg(feature = "xwayland")]
    pub xwm: Option<X11Wm>,
    /// X11 display number (`DISPLAY=:N`), also mirrored to `luna-display`.
    ///
    /// Numer ekranu X11, zapisywany też w pliku `luna-display`.
    #[cfg(feature = "xwayland")]
    pub xdisplay: Option<u32>,

    // Konfiguracja i rejestr okien.
    pub config: SeleneConfig,
    pub next_window_id: u64,
    pub focused_window: Option<WindowId>,
    /// Every registered window, including those hidden on another workspace.
    ///
    /// Wszystkie zarejestrowane okna, także te ukryte na innej przestrzeni.
    pub windows: HashMap<WindowId, WindowElement>,
    /// Selected workspace per window.
    ///
    /// Przestrzeń robocza wybrana dla każdego okna.
    pub window_workspaces: HashMap<WindowId, usize>,
    /// Last on-screen position of windows hidden on another workspace.
    ///
    /// Ostatnia pozycja okien ukrytych na innej przestrzeni.
    pub offscreen_locations: HashMap<WindowId, Point<i32, Logical>>,
    /// Output locations and windows remembered across a temporary unplug.
    ///
    /// Położenia wyjść i okien zachowane na czas chwilowego odłączenia monitora.
    pub output_positions: HashMap<String, Point<i32, Logical>>,
    pub disconnected_window_locations: HashMap<WindowId, (String, Point<i32, Logical>)>,
    /// New windows waiting for the first commit that carries their real size.
    ///
    /// `new_toplevel` runs before the client's first commit, so placement sees
    /// a 0×0 geometry and falls back to a fixed size. Once the real size is
    /// known we recenter from that fallback position.
    ///
    /// Nowe okna czekające na pierwszy commit z prawdziwym rozmiarem. Dopóki go
    /// nie znamy, okno jest wycentrowane z rozmiarem zapasowym.
    pub pending_initial_placement: HashMap<WindowId, Point<i32, Logical>>,
    /// Live workspace layout (`~/.config/luna/workspaces.conf`).
    ///
    /// Bieżący układ przestrzeni roboczych.
    pub workspace_layout: WorkspaceLayout,
    pub current_workspace: usize,
    /// Active workspace-switch slide transition, if any.
    pub workspace_transition: Option<crate::wm::workspace::WorkspaceTransition>,
    /// Short scale-down + fade-out ghosts of recently closed or minimized windows.
    pub closing_windows: Vec<crate::wm::workspace::ClosingWindow>,
    /// IPC socket path, removed when the compositor shuts down.
    /// Ścieżka gniazda IPC; usuwana przy zamknięciu kompozytora.
    pub ipc_path: Option<PathBuf>,
    /// Compatibility control socket (`luna-control`), used by Luna Settings.
    ///
    /// Zgodnościowe gniazdo sterowania Luny, używane przez Ustawienia.
    pub control_path: Option<PathBuf>,
    /// Global Menu IPC broker (`luna-menu`) routing app menus to `luna-shell`.
    pub global_menu: crate::global_menu::GlobalMenuBroker,
    /// Path of the `luna-menu` Unix socket (cleaned up on drop).
    pub global_menu_path: Option<PathBuf>,
    /// Open window overview, if any.
    ///
    /// Otwarty podgląd okien, jeśli jest aktywny.
    pub overview: Option<crate::wm::OverviewState>,
    /// Pending screenshots, one job per output (optionally cropped to a region).
    ///
    /// Oczekujące zrzuty, po jednym zadaniu na wyjście (opcjonalnie przycięte
    /// do zaznaczonego obszaru).
    pub screenshot_jobs: Vec<ScreenshotJob>,
    /// Pending `zwlr_screencopy_v1` copies, one per client request.
    ///
    /// Oczekujące kopie `zwlr_screencopy_v1`, po jednej na żądanie klienta.
    pub screencopy: crate::handlers::screencopy::ScreencopyState,
    /// Running screen recording, if any (`record start` / the REC tile).
    ///
    /// Trwające nagrywanie ekranu, jeśli jest (polecenie `record` / kafelek REC).
    pub recording: Option<crate::record::Recorder>,
    /// Pending window-preview render for the taskbar hover card.
    ///
    /// Oczekujące renderowanie podglądu okna dla karty nad paskiem zadań.
    pub preview_jobs: Vec<PreviewJob>,
    /// Interactive region selection in progress (`Super+F12` → Wycinek).
    ///
    /// Trwające interaktywne zaznaczanie obszaru („Wycinek”).
    pub region_select: Option<RegionSelect>,
    /// Window that had focus before the launcher grabbed it.
    ///
    /// Okno, które miało focus przed przejęciem go przez launcher.
    pub launcher_prev_focus: Option<WindowId>,
    /// Whether the shell's launcher is currently open.
    ///
    /// Czy launcher powłoki jest aktualnie otwarty.
    pub launcher_open: bool,
    /// Whether any panel popup (Quick Panel, Wi-Fi, calendar…) is open.
    ///
    /// Czy dowolny popup panelu powłoki (Quick Panel, Wi-Fi, kalendarz…) jest otwarty.
    pub panel_popup_open: bool,
    /// Last window that received keyboard focus, even if a layer has it now.
    ///
    /// Ostatnie okno z focusem klawiatury, nawet jeśli teraz ma go warstwa.
    pub last_window_focus: Option<WindowId>,
    /// Hot corner the pointer is currently latched in, used to debounce actions.
    ///
    /// Róg ekranu, w którym kursor jest aktualnie zablokowany — tłumi powtórzenia.
    pub corner_armed: Option<crate::wm::workspace::HotCorner>,
    /// Pending dwell timer for the hot corner under the pointer: `(token, corner)`.
    ///
    /// Zaplanowany timer opóźnienia gorącego rogu pod kursorem: `(token, róg)`.
    pub corner_timer: Option<(RegistrationToken, crate::wm::workspace::HotCorner)>,
    /// Latest pointer position in global logical pixels, used by the dwell timer.
    ///
    /// Ostatnia pozycja kursora w globalnych pikselach logicznych, używana przez
    /// timer opóźnienia gorącego rogu.
    pub pointer_location: Option<Point<i32, Logical>>,
    /// Highlighted snap target while a window is dragged to an edge or corner.
    ///
    /// Podświetlony cel przyciągania, gdy okno jest przeciągane do krawędzi lub rogu.
    pub snap_preview: Option<Rectangle<i32, Logical>>,
    /// Cooldown after opening the switcher, so it cannot fire in a rapid loop.
    ///
    /// Cooldown po otwarciu przełącznika, żeby nie odpalał się w szybkiej pętli.
    pub switcher_cooldown_until: Option<std::time::Instant>,
    /// Current night-light strength (0–100), re-applied after mode changes.
    ///
    /// Aktualna siła night lightu (0–100), nakładana ponownie po zmianie trybu.
    pub night_light: u8,
    /// Frozen xdg clients and the "not responding" dialog.
    ///
    /// Zawieszeni klienci xdg i okno „aplikacja nie odpowiada”.
    pub unresponsive: crate::wm::unresponsive::UnresponsiveState,
}

impl<BackendData: Backend + 'static> SeleneState<BackendData> {
    pub fn init(
        display: Display<SeleneState<BackendData>>,
        handle: LoopHandle<'static, SeleneState<BackendData>>,
        backend_data: BackendData,
        config: SeleneConfig,
        listen_on_socket: bool,
    ) -> SeleneState<BackendData> {
        let dh = display.handle();
        let clock = Clock::new();

        let socket_name = if listen_on_socket {
            let source =
                ListeningSocketSource::new_auto().expect("nie można utworzyć gniazda Waylanda");
            let socket_name = source.socket_name().to_string_lossy().into_owned();
            handle
                .insert_source(source, |client_stream, _, data| {
                    if let Err(err) = data
                        .display_handle
                        .insert_client(client_stream, Arc::new(ClientState::default()))
                    {
                        warn!("nie można dodać klienta Waylanda: {err}");
                    }
                })
                .expect("nie można zarejestrować gniazda Waylanda w calloop");
            info!(name = socket_name, "nasłuchuję na gnieździe Waylanda");
            Some(socket_name)
        } else {
            None
        };

        handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, data| {
                    profiling::scope!("dispatch_clients");
                    // Safe: the display lives at least as long as this source.
                    //
                    // Bezpieczeństwo: display żyje co najmniej tak długo jak źródło.
                    unsafe {
                        if let Err(err) = display.get_mut().dispatch_clients(data) {
                            tracing::warn!(?err, "błąd dyspozycji klientów Waylanda");
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .expect("nie można zarejestrować serwera Waylanda w calloop");

        let compositor_state = CompositorState::new::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        // Wrażliwe protokoły tylko dla zaufanych klientów (powłoka, blokada,
        // greeter, portale). Niezaufana aplikacja nie zobaczy ich w rejestrze.
        let layer_shell_state = {
            let filter_dh = dh.clone();
            WlrLayerShellState::new_with_filter::<Self, _>(&dh, move |client| {
                crate::trust::trusted_layer_client(client, &filter_dh)
            })
        };
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let data_control_state = {
            let filter_dh = dh.clone();
            DataControlState::new::<Self, _>(&dh, Some(&primary_selection_state), move |client| {
                crate::trust::trusted_client(client, &filter_dh)
            })
        };
        let clipboard_cache = crate::clipboard::ClipboardCache::new(&handle);
        let mut seat_state = SeatState::new();
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let xdg_activation_state = XdgActivationState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let presentation_state = PresentationState::new::<Self>(&dh, clock.id() as u32);
        let fractional_scale_manager_state = FractionalScaleManagerState::new::<Self>(&dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(&dh);
        let fifo_manager_state = FifoManagerState::new::<Self>(&dh);
        let commit_timing_manager_state = CommitTimingManagerState::new::<Self>(&dh);
        let foreign_toplevel =
            crate::handlers::foreign_toplevel::ForeignToplevelState::new::<Self>(&dh);
        let screencopy = crate::handlers::screencopy::ScreencopyState::new::<Self>(&dh);
        let workspace_protocol = WorkspaceProtocol::new::<Self>(&dh);
        PointerConstraintsState::new::<Self>(&dh);
        if BackendData::HAS_RELATIVE_MOTION {
            RelativePointerManagerState::new::<Self>(&dh);
        }
        let keyboard_shortcuts_inhibit_state = KeyboardShortcutsInhibitState::new::<Self>(&dh);
        #[cfg(feature = "xwayland")]
        let xwayland_shell_state = xwayland_shell::XWaylandShellState::new::<Self>(&dh);
        #[cfg(feature = "xwayland")]
        XWaylandKeyboardGrabState::new::<Self>(&dh);

        let seat_name = backend_data.seat_name();
        let mut seat = seat_state.new_wl_seat(&dh, seat_name.clone());
        let pointer = seat.add_pointer();
        seat.add_keyboard(config.keyboard.xkb(), 200, 25)
            .expect("nie można zainicjalizować klawiatury");

        let ipc_path = Some(config.socket_path.clone());
        if let Err(err) = ipc::start(&handle, &config.socket_path) {
            warn!(?err, "nie można uruchomić IPC Selene");
        }
        let control_path = crate::control::start(&handle);
        let global_menu_path = crate::global_menu::start(&handle);
        let workspace_layout = WorkspaceLayout::load();

        let state = SeleneState {
            backend_data,
            display_handle: dh,
            socket_name,
            running: Arc::new(AtomicBool::new(true)),
            handle,
            space: Space::default(),
            popups: PopupManager::default(),
            compositor_state,
            data_device_state,
            layer_shell_state,
            output_manager_state,
            primary_selection_state,
            data_control_state,
            clipboard_cache,
            seat_state,
            keyboard_shortcuts_inhibit_state,
            shm_state,
            viewporter_state,
            xdg_activation_state,
            xdg_decoration_state,
            xdg_shell_state,
            presentation_state,
            fractional_scale_manager_state,
            single_pixel_buffer_state,
            fifo_manager_state,
            commit_timing_manager_state,
            #[cfg(feature = "xwayland")]
            xwayland_shell_state,
            foreign_toplevel,
            workspace_protocol,
            dnd_icon: None,
            suppressed_keys: Vec::new(),
            recent_key_presses: HashMap::new(),
            cursor_status: CursorImageStatus::default_named(),
            seat_name,
            seat,
            clock,
            pointer,
            cursor_position_hint: None,
            #[cfg(feature = "xwayland")]
            xwm: None,
            #[cfg(feature = "xwayland")]
            xdisplay: None,
            config,
            next_window_id: 1,
            focused_window: None,
            windows: HashMap::new(),
            window_workspaces: HashMap::new(),
            offscreen_locations: HashMap::new(),
            output_positions: HashMap::new(),
            disconnected_window_locations: HashMap::new(),
            pending_initial_placement: HashMap::new(),
            workspace_layout,
            current_workspace: 0,
            workspace_transition: None,
            closing_windows: Vec::new(),
            ipc_path,
            control_path,
            global_menu: crate::global_menu::GlobalMenuBroker::new(),
            global_menu_path,
            overview: None,
            screenshot_jobs: Vec::new(),
            recording: None,
            screencopy,
            preview_jobs: Vec::new(),
            region_select: None,
            launcher_prev_focus: None,
            launcher_open: false,
            panel_popup_open: false,
            last_window_focus: None,
            corner_armed: None,
            corner_timer: None,
            pointer_location: None,
            snap_preview: None,
            switcher_cooldown_until: None,
            night_light: libluna_core::DisplaySettings::load().night_light,
            unresponsive: crate::wm::unresponsive::UnresponsiveState::default(),
        };
        state.schedule_unresponsive_poll();
        state.write_session_markers();
        state
    }

    /// Markers read by `luna-session` and `luna-shell`.
    ///
    /// `luna-wayland` carries the real socket name (it may be `wayland-1` or
    /// `wayland-2`), and `luna-outputs` tells the session how many screens we
    /// have. Missing these files makes the session fall back to `wayland-0`.
    ///
    /// `luna-session` czyta te pliki zamiast zgadywać nazwę gniazda
    /// i liczbę monitorów.
    /// Starts XWayland and the X11 window manager.
    ///
    /// Aplikacje X11 (m.in. Steam i gry) potrzebują serwera X. Selene ogłasza
    /// `xwayland_shell_v1`, uruchamia Xwayland, a po gotowości zapisuje numer
    /// ekranu w `$XDG_RUNTIME_DIR/luna-display` — `luna-session` czyta ten plik
    /// i ustawia `DISPLAY` dla całej sesji.
    #[cfg(feature = "xwayland")]
    pub fn start_xwayland(&mut self) {
        use smithay::wayland::compositor::CompositorHandler;
        use std::process::Stdio;

        if std::env::var_os("SELENE_NO_XWAYLAND").is_some() {
            info!("XWayland wyłączony przez SELENE_NO_XWAYLAND");
            return;
        }

        let runtime = marker_dir();
        if let Some(runtime) = runtime.as_ref() {
            // Marker z poprzedniej sesji wskazywałby na martwy ekran.
            let _ = std::fs::remove_file(runtime.join("luna-display"));
        }

        let stderr = runtime
            .as_ref()
            .and_then(|runtime| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(runtime.join("luna-xwayland.log"))
                    .ok()
            })
            .map(Stdio::from)
            .unwrap_or_else(Stdio::null);

        let (xwayland, client) = match XWayland::spawn(
            &self.display_handle,
            None,
            std::iter::empty::<(String, String)>(),
            true,
            Stdio::null(),
            stderr,
            |_| (),
        ) {
            Ok(pair) => pair,
            Err(err) => {
                warn!(?err, "nie można uruchomić Xwaylanda");
                return;
            }
        };

        let ret = self
            .handle
            .insert_source(xwayland, move |event, _, data| match event {
                XWaylandEvent::Ready {
                    x11_socket,
                    display_number,
                } => {
                    // X11 nie zna skalowania ułamkowego; 1.0 jest bezpiecznym
                    // punktem startowym.
                    data.client_compositor_state(&client).set_client_scale(1.0);
                    match X11Wm::start_wm(data.handle.clone(), x11_socket, client.clone()) {
                        Ok(wm) => {
                            data.xwm = Some(wm);
                            data.xdisplay = Some(display_number);
                            // Dzieci uruchamiane przez Selene (np. terminal ze
                            // skrótu Super+Enter) mają dziedziczyć DISPLAY.
                            std::env::set_var("DISPLAY", format!(":{display_number}"));
                            if let Some(runtime) = marker_dir() {
                                let _ = std::fs::write(
                                    runtime.join("luna-display"),
                                    format!("{display_number}\n"),
                                );
                            }
                            // Tylko prawdziwa sesja publikuje DISPLAY globalnie;
                            // testy zagnieżdżone (SELENE_MARKER_DIR) nie mogą
                            // podmieniać środowiska żywej sesji.
                            if std::env::var_os("SELENE_MARKER_DIR").is_none() {
                                publish_display_env(display_number);
                            }
                            info!(display = display_number, "XWayland gotowy");
                        }
                        Err(err) => {
                            warn!(?err, "nie można uruchomić menedżera okien X11");
                        }
                    }
                }
                XWaylandEvent::Error => {
                    warn!("XWayland zakończył się podczas startu");
                    if let Some(runtime) = marker_dir() {
                        let _ = std::fs::remove_file(runtime.join("luna-display"));
                    }
                }
            });

        if let Err(err) = ret {
            warn!(?err, "nie można dodać Xwaylanda do pętli zdarzeń");
        }
    }

    /// Primary output: connector saved in `displays.conf` (`primary = …`),
    /// falling back to the first output. Used for the panel, launcher and new
    /// windows when the pointer is not over any output.
    ///
    /// Główne wyjście: złącze zapisane w `displays.conf`, a gdy go brak — pierwsze.
    pub fn primary_output(&self) -> Option<Output> {
        let settings = libluna_core::display::DisplaySettings::load();
        if let Some(name) = settings.primary() {
            if let Some(output) = self.space.outputs().find(|output| output.name() == name) {
                return Some(output.clone());
            }
        }
        // No saved choice: leftmost screen (same order as the Settings list).
        let mut outputs: Vec<Output> = self.space.outputs().cloned().collect();
        outputs.sort_by_key(|output| output.name().to_owned());
        outputs.sort_by_key(|output| {
            self.space
                .output_geometry(output)
                .map(|geometry| geometry.loc.x)
                .unwrap_or(0)
        });
        outputs.into_iter().next()
    }

    pub fn write_session_markers(&self) {
        let Some(runtime) = marker_dir() else {
            return;
        };
        if let Some(socket_name) = &self.socket_name {
            let _ = std::fs::write(runtime.join("luna-wayland"), format!("{socket_name}\n"));
        }
        let _ = std::fs::write(
            runtime.join("luna-outputs"),
            format!("{}\n", self.space.outputs().count()),
        );
        let gamma = self.backend_data.supports_night_light();
        let _ = std::fs::write(runtime.join("luna-gamma"), if gamma { "1" } else { "0" });
        self.write_monitors_snapshot();
    }

    /// Writes the monitor snapshot read by Luna Settings → Displays.
    ///
    /// Format: `name|width|height|refresh|x|y|scale|modes`, with `modes` as
    /// `WxH@Hz` entries. The width/height are the **current mode** (physical)
    /// pixels, so the UI shows the real resolution instead of a preferred mode
    /// guessed from `/sys/class/drm`.
    ///
    /// Zapisuje migawkę monitorów dla Ustawień → Ekrany. Szerokość/wysokość to
    /// **bieżący tryb** (piksele fizyczne), więc UI pokazuje rzeczywistą
    /// rozdzielczość zamiast preferred mode zgadywanego z `/sys/class/drm`.
    pub fn write_monitors_snapshot(&self) {
        let Some(runtime) = marker_dir() else {
            return;
        };
        // Smithay trzyma odświeżanie w mHz, a Ustawienia i `displays.conf` w Hz.
        //
        // Smithay stores refresh in millihertz; Settings and `displays.conf` use Hz.
        let hz = |refresh: i32| {
            ((refresh as f64 / 1000.0)
                .round()
                .clamp(0.0, u16::MAX as f64)) as u16
        };
        let mut text = String::from("# luna-monitors: nazwa|szer|wys|hz|x|y|skala|tryby|glowny\n");
        let primary = self.primary_output().map(|output| output.name().to_owned());
        for output in self.space.outputs() {
            let Some(mode) = output.current_mode() else {
                continue;
            };
            let is_primary = primary.as_deref() == Some(output.name().as_str());
            let scale = output.current_scale().fractional_scale();
            let (x, y) = self
                .space
                .output_geometry(output)
                .map(|geometry| (geometry.loc.x, geometry.loc.y))
                .unwrap_or((0, 0));
            let modes: Vec<String> = output
                .modes()
                .iter()
                .map(|mode| {
                    libluna_core::OutputMode::new(
                        mode.size.w.clamp(1, u16::MAX as i32) as u16,
                        mode.size.h.clamp(1, u16::MAX as i32) as u16,
                        hz(mode.refresh),
                    )
                    .config_value()
                })
                .collect();
            text.push_str(&format!(
                "{}|{}|{}|{}|{}|{}|{:.2}|{}|{}\n",
                output.name(),
                mode.size.w,
                mode.size.h,
                hz(mode.refresh),
                x,
                y,
                scale,
                modes.join(","),
                usize::from(is_primary)
            ));
        }
        let _ = std::fs::write(runtime.join("luna-monitors"), text);
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn allocate_window_id(&mut self) -> WindowId {
        let id = WindowId(self.next_window_id);
        self.next_window_id = self.next_window_id.wrapping_add(1).max(1);
        id
    }

    pub fn window_by_id(&self, id: WindowId) -> Option<WindowElement> {
        self.windows
            .get(&id)
            .filter(|window| window.alive())
            .cloned()
    }

    /// Requests a repaint of every output after a local map/unmap change.
    ///
    /// Minimizing, restoring or switching a workspace removes or adds windows
    /// without any client commit. On damage-driven backends (DRM) that leaves
    /// the old frame on screen unless we explicitly ask for a redraw.
    ///
    /// Prosi o przerysowanie wszystkich wyjść po lokalnej zmianie mapowania.
    /// Minimalizacja, przywrócenie albo zmiana przestrzeni dodają lub usuwają
    /// okna bez commita klienta. W backendach sterowanych uszkodzeniami (DRM)
    /// stara klatka zostaje na ekranie, jeśli nie poprosimy o przerysowanie.
    pub fn reset_all_outputs(&mut self) {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in outputs {
            self.backend_data.reset_buffers(&output);
        }
    }

    /// Captures a short scale-down + fade-out ghost for a window that is closing
    /// or minimizing, gated by `SELENE_ANIMATIONS`.
    pub fn record_closing_window(&mut self, window: &WindowElement) {
        if !crate::wm::workspace::animations_enabled() {
            return;
        }
        let Some(rect) = self.space.element_bbox(window) else {
            return;
        };
        if rect.size.w < 32 || rect.size.h < 32 {
            return;
        }
        let Some(output) = self
            .space
            .outputs_for_element(window)
            .into_iter()
            .next()
        else {
            return;
        };
        let maximized = window
            .0
            .toplevel()
            .map(|t| {
                let st = t.current_state().states;
                st.contains(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Maximized)
                    || st.contains(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Fullscreen)
            })
            .unwrap_or(false);
        self.closing_windows.push(crate::wm::workspace::ClosingWindow::new(
            output.name(),
            rect,
            maximized,
            std::time::Instant::now(),
        ));
        self.backend_data.request_repaint(&output);
    }

    /// Drops closing-window animations that have finished and bumps commit
    /// counters on active ones so `OutputDamageTracker` redraws every frame.
    pub fn prune_closing_windows(&mut self, now: std::time::Instant) {
        self.closing_windows.retain_mut(|ghost| {
            if ghost.is_finished(now) {
                false
            } else {
                ghost.commit.increment();
                true
            }
        });
    }

    /// Whether any compositor transition (workspace slide, window open, window close)
    /// is currently active and needs frame-rate redraws.
    pub fn has_active_animations(&self, now: std::time::Instant) -> bool {
        if self.workspace_transition.is_some() || !self.closing_windows.is_empty() {
            return true;
        }
        self.space
            .elements()
            .any(|window| window.is_open_animating(now))
    }

    /// Finds a live window by its application id and (single-line) title.
    ///
    /// Tytuły i identyfikatory są sprowadzone do jednej linii, bo gniazdo
    /// sterowania jest linijkowe, a powłoka wysyła je bez znaków sterujących.
    /// Gdy `app_id` jest puste, dopasowujemy tylko tytuł.
    ///
    /// Szuka żywego okna po identyfikatorze aplikacji i tytule (w jednej linii).
    /// Puste `app_id` dopasowuje samo okno po tytule.
    pub fn window_by_preview(&self, app_id: &str, title: &str) -> Option<WindowElement> {
        let needle_title = single_line(title);
        if needle_title.is_empty() {
            return None;
        }
        let needle_app = single_line(app_id);
        self.windows
            .values()
            .filter(|window| window.alive())
            .find(|window| {
                let title_matches = window
                    .title()
                    .map(|candidate| single_line(&candidate) == needle_title)
                    .unwrap_or(false);
                let app_matches = needle_app.is_empty()
                    || window
                        .app_id()
                        .map(|candidate| single_line(&candidate) == needle_app)
                        .unwrap_or(false);
                title_matches && app_matches
            })
            .cloned()
    }

    pub fn window_for_surface(&self, surface: &WlSurface) -> Option<WindowElement> {
        self.windows
            .values()
            .find(|window| {
                window
                    .wl_surface()
                    .map(|candidate| &*candidate == surface)
                    .unwrap_or(false)
            })
            .cloned()
    }

    pub fn focused_window(&self) -> Option<WindowElement> {
        self.focused_window.and_then(|id| self.window_by_id(id))
    }

    /// Synchronizes the Global Menu broker with the currently active window.
    pub fn sync_global_menu(&mut self) {
        crate::global_menu::sync_active(self);
    }

    /// Registers a new window and assigns it a stable IPC id.
    /// Rejestruje nowe okno i nadaje mu stabilny identyfikator IPC.
    pub fn register_window(&mut self, window: &WindowElement) -> WindowId {
        if let Some(id) = window.id() {
            return id;
        }
        let id = self.allocate_window_id();
        window.set_id(id);
        self.windows.insert(id, window.clone());
        self.window_workspaces.insert(id, self.current_workspace);
        self.foreign_toplevel
            .announce_window::<Self>(&self.display_handle, window);
        id
    }

    #[allow(clippy::mutable_key_type)]
    pub fn pre_repaint(&mut self, output: &Output, frame_target: impl Into<Time<Monotonic>>) {
        let frame_target = frame_target.into();
        // Drop registry entries for closed clients and their workspace bookkeeping.
        //
        // Usuwamy wpisy zamkniętych klientów i ich dane przestrzeni.
        self.windows.retain(|_, window| window.alive());
        let live: Vec<WindowId> = self.windows.keys().copied().collect();
        self.window_workspaces.retain(|id, _| live.contains(id));
        self.offscreen_locations.retain(|id, _| live.contains(id));
        self.pending_initial_placement
            .retain(|id, _| live.contains(id));

        let mut clients: HashMap<ClientId, smithay::reexports::wayland_server::Client> =
            HashMap::new();

        self.space.elements().for_each(|window| {
            window.with_surfaces(|surface, states| {
                if let Some(mut commit_timer_state) = states
                    .data_map
                    .get::<CommitTimerBarrierStateUserData>()
                    .map(|timer| timer.lock().unwrap())
                {
                    commit_timer_state.signal_until(frame_target);
                    if let Some(client) = surface.client() {
                        clients.insert(client.id(), client);
                    }
                }
            });
        });

        let map = smithay::desktop::layer_map_for_output(output);
        for layer_surface in map.layers() {
            layer_surface.with_surfaces(|surface, states| {
                if let Some(mut commit_timer_state) = states
                    .data_map
                    .get::<CommitTimerBarrierStateUserData>()
                    .map(|timer| timer.lock().unwrap())
                {
                    commit_timer_state.signal_until(frame_target);
                    if let Some(client) = surface.client() {
                        clients.insert(client.id(), client);
                    }
                }
            });
        }
        std::mem::drop(map);

        if let CursorImageStatus::Surface(ref surface) = self.cursor_status {
            with_surfaces_surface_tree(surface, |surface, states| {
                if let Some(mut commit_timer_state) = states
                    .data_map
                    .get::<CommitTimerBarrierStateUserData>()
                    .map(|timer| timer.lock().unwrap())
                {
                    commit_timer_state.signal_until(frame_target);
                    if let Some(client) = surface.client() {
                        clients.insert(client.id(), client);
                    }
                }
            });
        }

        if let Some(surface) = self.dnd_icon.as_ref().map(|icon| &icon.surface) {
            with_surfaces_surface_tree(surface, |surface, states| {
                if let Some(mut commit_timer_state) = states
                    .data_map
                    .get::<CommitTimerBarrierStateUserData>()
                    .map(|timer| timer.lock().unwrap())
                {
                    commit_timer_state.signal_until(frame_target);
                    if let Some(client) = surface.client() {
                        clients.insert(client.id(), client);
                    }
                }
            });
        }

        let dh = self.display_handle.clone();
        for client in clients.into_values() {
            crate::handlers::compositor::client_compositor_state_for(&client)
                .blocker_cleared(self, &dh);
        }
    }

    #[allow(clippy::mutable_key_type)]
    pub fn post_repaint(
        &mut self,
        output: &Output,
        time: impl Into<Duration>,
        dmabuf_feedback: Option<SurfaceDmabufFeedback>,
        render_element_states: &RenderElementStates,
    ) {
        let time = time.into();
        let throttle = Some(Duration::from_secs(1));
        let mut clients: HashMap<ClientId, smithay::reexports::wayland_server::Client> =
            HashMap::new();

        self.space.elements().for_each(|window| {
            window.with_surfaces(|surface, states| {
                let primary_scanout_output = surface_primary_scanout_output(surface, states);

                if let Some(output) = primary_scanout_output.as_ref() {
                    with_fractional_scale(states, |fractional_scale| {
                        fractional_scale
                            .set_preferred_scale(output.current_scale().fractional_scale());
                    });
                }

                if primary_scanout_output
                    .as_ref()
                    .map(|o| o == output)
                    .unwrap_or(true)
                {
                    let fifo_barrier = states
                        .cached_state
                        .get::<FifoBarrierCachedState>()
                        .current()
                        .barrier
                        .take();
                    if let Some(fifo_barrier) = fifo_barrier {
                        fifo_barrier.signal();
                        if let Some(client) = surface.client() {
                            clients.insert(client.id(), client);
                        }
                    }
                }
            });

            if self.space.outputs_for_element(window).contains(output) {
                window.send_frame(output, time, throttle, surface_primary_scanout_output);
                if let Some(dmabuf_feedback) = dmabuf_feedback.as_ref() {
                    window.send_dmabuf_feedback(
                        output,
                        surface_primary_scanout_output,
                        |surface, _| {
                            select_dmabuf_feedback(
                                surface,
                                render_element_states,
                                &dmabuf_feedback.render_feedback,
                                &dmabuf_feedback.scanout_feedback,
                            )
                        },
                    );
                }
            }
        });

        let map = smithay::desktop::layer_map_for_output(output);
        for layer_surface in map.layers() {
            layer_surface.with_surfaces(|surface, states| {
                let primary_scanout_output = surface_primary_scanout_output(surface, states);

                if let Some(output) = primary_scanout_output.as_ref() {
                    with_fractional_scale(states, |fractional_scale| {
                        fractional_scale
                            .set_preferred_scale(output.current_scale().fractional_scale());
                    });
                }

                if primary_scanout_output
                    .as_ref()
                    .map(|o| o == output)
                    .unwrap_or(true)
                {
                    let fifo_barrier = states
                        .cached_state
                        .get::<FifoBarrierCachedState>()
                        .current()
                        .barrier
                        .take();
                    if let Some(fifo_barrier) = fifo_barrier {
                        fifo_barrier.signal();
                        if let Some(client) = surface.client() {
                            clients.insert(client.id(), client);
                        }
                    }
                }
            });

            layer_surface.send_frame(output, time, throttle, surface_primary_scanout_output);
            if let Some(dmabuf_feedback) = dmabuf_feedback.as_ref() {
                layer_surface.send_dmabuf_feedback(
                    output,
                    surface_primary_scanout_output,
                    |surface, _| {
                        select_dmabuf_feedback(
                            surface,
                            render_element_states,
                            &dmabuf_feedback.render_feedback,
                            &dmabuf_feedback.scanout_feedback,
                        )
                    },
                );
            }
        }
        std::mem::drop(map);

        if let CursorImageStatus::Surface(ref surface) = self.cursor_status {
            with_surfaces_surface_tree(surface, |surface, states| {
                let primary_scanout_output = surface_primary_scanout_output(surface, states);
                if let Some(output) = primary_scanout_output.as_ref() {
                    with_fractional_scale(states, |fractional_scale| {
                        fractional_scale
                            .set_preferred_scale(output.current_scale().fractional_scale());
                    });
                }
                if primary_scanout_output
                    .as_ref()
                    .map(|o| o == output)
                    .unwrap_or(true)
                {
                    let fifo_barrier = states
                        .cached_state
                        .get::<FifoBarrierCachedState>()
                        .current()
                        .barrier
                        .take();
                    if let Some(fifo_barrier) = fifo_barrier {
                        fifo_barrier.signal();
                        if let Some(client) = surface.client() {
                            clients.insert(client.id(), client);
                        }
                    }
                }
            });
        }

        if let Some(surface) = self.dnd_icon.as_ref().map(|icon| &icon.surface) {
            with_surfaces_surface_tree(surface, |surface, states| {
                let primary_scanout_output = surface_primary_scanout_output(surface, states);
                if let Some(output) = primary_scanout_output.as_ref() {
                    with_fractional_scale(states, |fractional_scale| {
                        fractional_scale
                            .set_preferred_scale(output.current_scale().fractional_scale());
                    });
                }
                if primary_scanout_output
                    .as_ref()
                    .map(|o| o == output)
                    .unwrap_or(true)
                {
                    let fifo_barrier = states
                        .cached_state
                        .get::<FifoBarrierCachedState>()
                        .current()
                        .barrier
                        .take();
                    if let Some(fifo_barrier) = fifo_barrier {
                        fifo_barrier.signal();
                        if let Some(client) = surface.client() {
                            clients.insert(client.id(), client);
                        }
                    }
                }
            });
        }

        let dh = self.display_handle.clone();
        for client in clients.into_values() {
            crate::handlers::compositor::client_compositor_state_for(&client)
                .blocker_cleared(self, &dh);
        }
    }
}

impl<BackendData: Backend + 'static> Drop for SeleneState<BackendData> {
    fn drop(&mut self) {
        if let Some(path) = self.ipc_path.take() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.control_path.take() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.global_menu_path.take() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(runtime) = marker_dir() {
            let _ = std::fs::remove_file(runtime.join("luna-wayland"));
            let _ = std::fs::remove_file(runtime.join("luna-outputs"));
            let _ = std::fs::remove_file(runtime.join("luna-gamma"));
            #[cfg(feature = "xwayland")]
            let _ = std::fs::remove_file(runtime.join("luna-display"));
        }
    }
}

#[cfg(feature = "xwayland")]
fn publish_display_env(display: u32) {
    // Flatpak (m.in. Steam) sprawdza `DISPLAY` zarówno w środowisku aktywacji
    // D-Bus, jak i w `systemd --user`. Robimy to tutaj, bo Selene wie dokładnie,
    // kiedy Xwayland jest gotowy — sesja nie musi zgadywać ani czekać.
    let display_var = format!("DISPLAY=:{display}");
    let _ = std::process::Command::new("dbus-update-activation-environment")
        .args(["--systemd", &display_var])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "import-environment", "DISPLAY"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

pub fn update_primary_scanout_output(
    space: &Space<WindowElement>,
    output: &Output,
    dnd_icon: &Option<DndIcon>,
    cursor_status: &CursorImageStatus,
    render_element_states: &RenderElementStates,
) {
    space.elements().for_each(|window| {
        window.with_surfaces(|surface, states| {
            update_surface_primary_scanout_output(
                surface,
                output,
                states,
                render_element_states,
                default_primary_scanout_output_compare,
            );
        });
    });

    let map = smithay::desktop::layer_map_for_output(output);
    for layer_surface in map.layers() {
        layer_surface.with_surfaces(|surface, states| {
            update_surface_primary_scanout_output(
                surface,
                output,
                states,
                render_element_states,
                default_primary_scanout_output_compare,
            );
        });
    }

    if let CursorImageStatus::Surface(ref surface) = cursor_status {
        with_surfaces_surface_tree(surface, |surface, states| {
            update_surface_primary_scanout_output(
                surface,
                output,
                states,
                render_element_states,
                default_primary_scanout_output_compare,
            );
        });
    }

    if let Some(surface) = dnd_icon.as_ref().map(|icon| &icon.surface) {
        with_surfaces_surface_tree(surface, |surface, states| {
            update_surface_primary_scanout_output(
                surface,
                output,
                states,
                render_element_states,
                default_primary_scanout_output_compare,
            );
        });
    }
}

#[derive(Debug, Clone)]
pub struct SurfaceDmabufFeedback {
    pub render_feedback: DmabufFeedback,
    pub scanout_feedback: DmabufFeedback,
}

pub fn take_presentation_feedback(
    output: &Output,
    space: &Space<WindowElement>,
    render_element_states: &RenderElementStates,
) -> OutputPresentationFeedback {
    let mut output_presentation_feedback = OutputPresentationFeedback::new(output);

    space.elements().for_each(|window| {
        if space.outputs_for_element(window).contains(output) {
            window.take_presentation_feedback(
                &mut output_presentation_feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(surface, render_element_states)
                },
            );
        }
    });
    let map = smithay::desktop::layer_map_for_output(output);
    for layer_surface in map.layers() {
        layer_surface.take_presentation_feedback(
            &mut output_presentation_feedback,
            surface_primary_scanout_output,
            |surface, _| {
                surface_presentation_feedback_flags_from_states(surface, render_element_states)
            },
        );
    }

    output_presentation_feedback
}

/// Backend features that the renderer alone can't express.
///
/// Cechy backendu, których nie da się wyrazić przez sam renderer.
pub trait Backend {
    const HAS_RELATIVE_MOTION: bool = false;
    fn seat_name(&self) -> String;
    fn reset_buffers(&mut self, output: &Output);
    /// Schedules an immediate repaint of `output`.
    ///
    /// Some state changes (a screenshot job, a region overlay) produce no client
    /// commit. Damage-driven backends must be asked to render explicitly,
    /// otherwise an idle output never processes the job.
    ///
    /// Planuje natychmiastowe przerysowanie `output`. Zmiany stanu (zadanie
    /// zrzutu, nakładka wycinka) nie powodują commita klienta, więc backend
    /// sterowany uszkodzeniami trzeba o to poprosić — inaczej bezczynne
    /// wyjście nigdy nie przetworzy zadania.
    fn request_repaint(&mut self, _output: &Output) {}
    /// Applies warm gamma correction (night light) 0–100 on every output.
    /// Returns `true` when at least one output accepted the hardware LUT.
    ///
    /// Nakłada ciepłą korektę gamma na wszystkie wyjścia; `true`, gdy udało się
    /// na przynajmniej jednym CRTC.
    fn set_night_light(&mut self, _percent: u8) -> bool {
        false
    }
    /// Whether any output exposes a hardware gamma LUT.
    fn supports_night_light(&self) -> bool {
        false
    }
    /// Applies a new mode to `output` and returns the mode that was actually set.
    ///
    /// Only the DRM backend can change a physical mode; nested backends return
    /// `None`, so Settings can report that the change was saved for the next login.
    ///
    /// Ustawia nowy tryb wyjścia i zwraca tryb faktycznie zastosowany. Tylko
    /// backend DRM potrafi zmienić tryb fizyczny; zagnieżdżony zwraca `None`.
    fn set_output_mode(
        &mut self,
        _output: &Output,
        _mode: Option<smithay::output::Mode>,
    ) -> Option<smithay::output::Mode> {
        None
    }
    fn early_import(&mut self, surface: &WlSurface);
    fn update_led_state(&mut self, led_state: LedState);
}
