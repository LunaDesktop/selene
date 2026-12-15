//! Zaufanie do klientów Waylanda.
//!
//! Wrażliwe protokoły (`ext_data_control_v1`, `wlr-layer-shell`,
//! `zwlr_foreign_toplevel_manager_v1`, `wp_drm_lease_device_v1`) są widoczne
//! tylko dla klientów z allowlisty. Sam UID nie wystarcza — w sesji gracza
//! wszystkie aplikacje mają ten sam UID, więc sprawdzamy także executable
//! klienta przez `SO_PEERCRED` + `/proc/<pid>/exe`.

use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use smithay::reexports::wayland_server::{Client, DisplayHandle};

/// Klienci, którym wolno korzystać z menedżera schowka i listy okien.
const TRUSTED_CLIENTS: &[&str] = &[
    "luna-shell",
    "luna-lock",
    "luna-greeter",
    "luna-clipboard",
    "xdg-desktop-portal",
    "xdg-desktop-portal-luna",
    "xdg-desktop-portal-gtk",
    "xdg-desktop-portal-gnome",
    "xdg-desktop-portal-kde",
];

/// Klienci, którym wolno tworzyć powierzchnie `wlr-layer-shell`.
const TRUSTED_LAYER_CLIENTS: &[&str] = &[
    "luna-shell",
    "luna-lock",
    "luna-greeter",
    "luna-panel",
    "luna-desktop",
    "luna-osd",
    "luna-notifications",
];

/// Klienci, którym wolno używać `luna-control` (Ustawienia, powłoka, panel).
pub const CONTROL_CLIENTS: &[&str] = &[
    "luna-shell",
    "luna-settings",
    "luna-panel",
    "luna-desktop",
    "luna-lock",
    "luna-greeter",
];

/// Klienci, którym wolno sterować oknami przez `selene.sock`.
pub const IPC_CLIENTS: &[&str] = &["luna-shell", "luna-panel", "luna-desktop"];

fn client_matches(client: &Client, display_handle: &DisplayHandle, allowed: &[&str]) -> bool {
    let Ok(credentials) = client.get_credentials(display_handle) else {
        return false;
    };
    trusted_process(credentials.pid, credentials.uid, allowed)
}

/// `read_link("/proc/<pid>/exe")` po aktualizacji binarki zwraca ścieżkę
/// z dopiskiem `(deleted)`. Do weryfikacji bierzemy plik, który leży teraz pod
/// tą samą nazwą.
fn normalize_exe_path(path: &Path) -> PathBuf {
    match path.to_string_lossy().strip_suffix(" (deleted)") {
        Some(stripped) => PathBuf::from(stripped),
        None => path.to_path_buf(),
    }
}

/// Wspólna weryfikacja procesu po `SO_PEERCRED` (pid + uid).
pub fn trusted_process(pid: i32, uid: u32, allowed: &[&str]) -> bool {
    // Procesy roota (np. portal systemowy) są zaufane z definicji.
    if uid == 0 {
        return true;
    }
    if pid <= 0 {
        return false;
    }
    let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
        return false;
    };
    // A binary replaced by an upgrade shows up as `... (deleted)`: the literal
    // path no longer exists. Verify the file now installed at the same path
    // instead, otherwise the running session loses access to the control socket.
    //
    // Binarka wymieniona przez aktualizację ma w `/proc/<pid>/exe` dopisek
    // ` (deleted)` i pod tą nazwą nie istnieje. Weryfikujemy plik, który leży
    // teraz pod tą samą ścieżką — inaczej działająca sesja traci dostęp do
    // gniazda sterowania po każdej instalacji.
    let exe = normalize_exe_path(&exe);
    // Ścieżka z /proc jest dowiązaniem; rozwiązujemy ją, by sprawdzić
    // rzeczywisty plik (i odrzucić usunięte/nieistniejące binaria).
    let Ok(exe) = std::fs::canonicalize(&exe) else {
        return false;
    };
    let Some(name) = exe.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !allowed.contains(&name) {
        return false;
    }
    executable_is_trusted(&exe, uid)
}

/// PID procesu po drugiej stronie gniazda Unix (`SO_PEERCRED`).
pub fn peer_pid(stream: &UnixStream) -> Option<i32> {
    let credentials = rustix::net::sockopt::get_socket_peercred(stream).ok()?;
    Some(credentials.pid.as_raw_nonzero().get())
}

/// Sprawdza poświadczenia klienta gniazda Unix (pid/uid z `SO_PEERCRED`).
pub fn trusted_unix_peer(stream: &UnixStream, allowed: &[&str]) -> bool {
    let Ok(credentials) = rustix::net::sockopt::get_socket_peercred(stream) else {
        return false;
    };
    let pid = credentials.pid.as_raw_nonzero().get();
    trusted_process(pid, credentials.uid.as_raw(), allowed)
}

/// Plik wykonywalny musi być regularny, bez zapisu dla grupy/innych i należeć
/// do roota albo do tego samego użytkownika w prywatnym katalogu instalacji.
fn executable_is_trusted(path: &Path, client_uid: u32) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() || metadata.mode() & 0o022 != 0 {
        return false;
    }
    if metadata.uid() == 0 {
        return true;
    }
    if metadata.uid() != client_uid {
        return false;
    }
    // Instalacja per-user / build deweloperski. Odrzucamy światopisywalne
    // katalogi (np. /tmp), bo każdy mógłby podstawić tam `luna-shell`.
    let text = path.to_string_lossy();
    text.contains("/.local/bin/")
        || text.contains("/target/debug/")
        || text.contains("/target/release/")
}

/// Czy klient może używać wrażliwych protokołów (schowek, lista okien, DRM lease).
pub fn trusted_client(client: &Client, display_handle: &DisplayHandle) -> bool {
    client_matches(client, display_handle, TRUSTED_CLIENTS)
}

/// Czy klient może tworzyć powierzchnie `wlr-layer-shell`.
pub fn trusted_layer_client(client: &Client, display_handle: &DisplayHandle) -> bool {
    client_matches(client, display_handle, TRUSTED_LAYER_CLIENTS)
}

#[cfg(test)]
mod tests {
    use super::{executable_is_trusted, normalize_exe_path};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    #[test]
    fn strip_deleted_suffix_from_proc_exe() {
        assert_eq!(
            normalize_exe_path(Path::new("/home/u/.local/bin/luna-shell (deleted)")),
            PathBuf::from("/home/u/.local/bin/luna-shell")
        );
        assert_eq!(
            normalize_exe_path(Path::new("/usr/bin/luna-shell")),
            PathBuf::from("/usr/bin/luna-shell")
        );
    }

    #[test]
    fn rejects_world_writable_binary() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("luna-trust-test-{}", std::process::id()));
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777)).unwrap();
        let uid = std::fs::metadata(&path).unwrap().uid();
        assert!(!executable_is_trusted(&path, uid));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn accepts_private_binary() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("luna-trust-test-ok-{}", std::process::id()));
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        // Katalog tymczasowy nie jest prywatnym katalogiem instalacji, więc
        // binarka użytkownika powinna zostać odrzucona, a rootowska przyjęta.
        let expected = metadata.uid() == 0;
        assert_eq!(executable_is_trusted(&path, metadata.uid()), expected);
        let _ = std::fs::remove_file(path);
    }
}
