#![allow(clippy::upper_case_acronyms)]
#![allow(unexpected_cfgs)]
//! Selene — a Wayland compositor for LunaDesktop.
//!
//! Low-level backends (DRM/KMS, GBM, EGL, libinput, winit) live in
//! [`backends`], Wayland protocol handlers in [`handlers`], and floating-window
//! policy in [`wm`]. Everything shares [`state::SeleneState`].
//!
//! Warstwa niskopoziomowa siedzi w [`backends`], protokoły w
//! [`handlers`], a polityka okien w [`wm`]. Stan współdzielony to
//! [`state::SeleneState`]. Część handlerów i backendów pochodzi z Anvila
//! (Smithay, MIT) — szczegóły w `NOTICE`.

mod backends;
mod clipboard;
mod control;
mod cursor;
mod drawing;
mod global_menu;
mod handlers;
mod ipc;
mod record;
mod render;
mod screenshot;
mod state;
mod trust;
mod ui;
mod wallpaper;
mod wm;

use std::{env, io::IsTerminal, process::ExitCode};

use state::SeleneConfig;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    if let Ok(filter) = EnvFilter::try_from_default_env() {
        tracing_subscriber::fmt()
            .compact()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().compact().init();
    }

    let args: Vec<String> = env::args().collect();
    let mut backend_arg: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            "--version" | "-V" => {
                println!("selene {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--backend" | "-b" => {
                i += 1;
                if let Some(value) = args.get(i) {
                    backend_arg = Some(value.clone());
                } else {
                    eprintln!("--backend wymaga wartości: winit lub udev");
                    return ExitCode::from(2);
                }
            }
            "--winit" => backend_arg = Some("winit".into()),
            "--tty-udev" | "--udev" | "--drm" => backend_arg = Some("udev".into()),
            other if other.starts_with("--backend=") => {
                backend_arg = Some(other["--backend=".len()..].to_string())
            }
            other => {
                eprintln!("nieznany argument: {other}");
                print_usage();
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    if let Err(err) = libluna_core::runtime::ensure_runtime_dir() {
        error!(?err, "brak bezpiecznego XDG_RUNTIME_DIR — odmawiam startu");
        return ExitCode::FAILURE;
    }

    let config = SeleneConfig::from_env();

    let explicit = backend_arg.is_some() || env::var("SELENE_BACKEND").is_ok();
    let requested = backend_arg
        .or_else(|| env::var("SELENE_BACKEND").ok())
        .unwrap_or_else(|| "auto".into())
        .to_ascii_lowercase();
    let requested = if requested == "auto" {
        auto_backend().to_string()
    } else {
        requested
    };

    let result = match requested.as_str() {
        "udev" | "drm" | "tty" => {
            info!("uruchamiam backend udev/DRM");
            backends::udev::run_udev(config.clone())
        }
        "winit" | "nested" | "window" => {
            info!("uruchamiam backend winit (zagnieżdżony)");
            backends::winit::run_winit(config.clone())
        }
        other => {
            error!("nieznany backend: {other} (dozwolone: winit, udev)");
            return ExitCode::from(2);
        }
    };

    // W trybie automatycznym, jeśli DRM/KMS jest zajęty przez inną sesję,
    // nie zabijamy procesu — próbujemy uruchomić się jako okno.
    let result = match result {
        Err(err) if !explicit && requested == "udev" => {
            error!("backend udev niedostępny ({err}); próbuję winit");
            backends::winit::run_winit(config)
        }
        other => other,
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!("kompozytor zakończył się błędem: {err}");
            ExitCode::FAILURE
        }
    }
}

fn auto_backend() -> &'static str {
    // Sesja graficzna (uruchomienie z poziomu innego kompozytora) -> winit.
    if env::var_os("WAYLAND_DISPLAY").is_some() || env::var_os("DISPLAY").is_some() {
        return "winit";
    }
    // Bez sesji graficznej, ale na terminalu: przejmujemy DRM/KMS.
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return "udev";
    }
    "winit"
}

fn print_usage() {
    println!(
        "Selene {} — kompozytor Wayland Luna\n\
         \n\
         Użycie: selene [OPCJE]\n\
         \n\
         Opcje:\n\
         \x20 --backend <winit|udev>   wybór backendu (domyślnie autodetekcja)\n\
         \x20 --winit                 skrót dla --backend winit\n\
         \x20 --tty-udev             skrót dla --backend udev\n\
         \x20 -h, --help              ta pomoc\n\
         \x20 -V, --version           wersja\n\
         \n\
         Zmienne środowiskowe:\n\
         \x20 SELENE_BACKEND          winit | udev | auto\n\
         \x20 SELENE_TERMINAL         polecenie terminala dla Super+Enter\n\
         \x20 SELENE_KEYBOARD_LAYOUT  układ XKB (domyślnie pl)\n\
         \x20 SELENE_KEYBOARD_VARIANT wariant XKB\n\
         \x20 SELENE_FOCUS_POLICY     click | hover\n\
         \x20 SELENE_SOCKET           ścieżka gniazda IPC\n\
         \x20 SELENE_CONTROL_SOCKET   ścieżka gniazda luna-control (zgodność z Ustawieniami)\n\
         \x20 SELENE_DRM_DEVICE       np. /dev/dri/card0\n\
         \x20 SELENE_SCALE            skala UI dla DRM (np. 1.5, domyślnie 1.0)\n\
         \x20 SELENE_CORNER_RADIUS    promień zaokrąglenia okien (domyślnie 12 px)\n\
         \x20 LUNA_WALLPAPER          ścieżka do tapety (PNG)\n\
         \x20 SELENE_NO_WALLPAPER     wyłącza rysowanie tapety\n\
         \x20 RUST_LOG                 poziom logowania (tracing)\n",
        env!("CARGO_PKG_VERSION")
    );
}
