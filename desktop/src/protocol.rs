//! Register only the fixed callback scheme; raw callbacks stay in Rust arguments.
use launcher_core::error::ErrorCode;
#[cfg(target_os = "linux")]
use tauri::Manager;
#[cfg(any(target_os = "linux", test))]
#[path = "linux_game_identity.rs"]
mod linux_game_identity;
#[cfg(any(target_os = "linux", test))]
#[path = "linux_protocol.rs"]
mod linux_protocol;

/// Why the Windows registration was refused, in fixed vocabulary for the session
/// log. `code` is the HRESULT of a failed registry call; `detail` is a fixed word.
#[cfg(windows)]
struct Refusal {
    reason: &'static str,
    code: Option<i32>,
    detail: Option<&'static str>,
}

#[cfg(windows)]
impl Refusal {
    fn new(reason: &'static str) -> Self {
        Self {
            reason,
            code: None,
            detail: None,
        }
    }

    fn registry(reason: &'static str, code: i32) -> Self {
        Self {
            code: Some(code),
            ..Self::new(reason)
        }
    }

    fn line(&self) -> String {
        let mut line = format!("protocol registration refused reason={}", self.reason);
        if let Some(code) = self.code {
            line.push_str(&format!(" code=0x{:08x}", code as u32));
        }
        if let Some(detail) = self.detail {
            line.push_str(&format!(" {detail}"));
        }
        line
    }
}

/// The executable named by a registered `"path" "%1"` command, if it has that shape.
#[cfg(windows)]
fn command_target(command: &str) -> Option<&str> {
    let rest = command.trim_start().strip_prefix('"')?;
    rest.split_once('"').map(|(path, _)| path)
}

#[cfg(windows)]
pub fn register(app: &tauri::AppHandle) -> Result<(), ErrorCode> {
    use tauri::Manager;
    register_windows().map_err(|refusal| {
        // Five different causes share one player-facing code; the log tells them apart.
        if let Some(state) = app.try_state::<crate::DesktopState>() {
            state
                .logs
                .note(launcher_core::session_log::Level::Warn, &refusal.line());
        }
        ErrorCode::CallbackRegistrationFailed
    })
}

#[cfg(windows)]
fn register_windows() -> Result<(), Refusal> {
    use windows_registry::{CLASSES_ROOT, CURRENT_USER};
    let exe = std::env::current_exe().map_err(|_| Refusal::new("executable_path"))?;
    let exe = exe.to_str().ok_or(Refusal::new("executable_path"))?;
    let command = format!("\"{exe}\" \"%1\"");
    let base = "Software\\Classes\\panitacraft";
    if let Ok(existing) = CURRENT_USER.open(base) {
        let owned = existing.get_string("PanitaClientOwner").ok().as_deref()
            == Some("com.panitacraft.client");
        let registered = CURRENT_USER
            .open(format!("{base}\\shell\\open\\command"))
            .and_then(|key| key.get_string(""))
            .ok();
        let same_command = registered.as_deref() == Some(command.as_str());
        if !owned && !same_command {
            // A stale entry from another install folder looks different from another
            // program's handler, and only the first one is the player's to fix.
            let detail = match registered.as_deref().and_then(command_target) {
                Some(path) if std::path::Path::new(path).exists() => "existing_target=present",
                Some(_) => "existing_target=missing",
                None => "existing_target=unreadable",
            };
            return Err(Refusal {
                detail: Some(detail),
                ..Refusal::new("foreign_registration")
            });
        }
    }
    let result = (|| -> windows_registry::Result<()> {
        let key = CURRENT_USER.create(base)?;
        key.set_string("", "URL:Panita Client OAuth callback")?;
        key.set_string("URL Protocol", "")?;
        key.set_string("PanitaClientOwner", "com.panitacraft.client")?;
        CURRENT_USER
            .create(format!("{base}\\shell\\open\\command"))?
            .set_string("", &command)?;
        Ok(())
    })();
    result.map_err(|error| Refusal::registry("registry_write_failed", error.code().0))?;
    let effective = CLASSES_ROOT
        .open("panitacraft\\shell\\open\\command")
        .and_then(|key| key.get_string(""))
        .map_err(|error| Refusal::registry("read_back_failed", error.code().0))?;
    if effective != command {
        return Err(Refusal::new("read_back_mismatch"));
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn the_registered_executable_is_the_first_quoted_part() {
        assert_eq!(
            command_target("\"C:\\Apps\\panita-client.exe\" \"%1\""),
            Some("C:\\Apps\\panita-client.exe")
        );
        assert_eq!(
            command_target("  \"C:\\a b\\x.exe\" \"%1\""),
            Some("C:\\a b\\x.exe")
        );
        assert_eq!(command_target("C:\\x.exe %1"), None);
        assert_eq!(command_target("\"unterminated"), None);
    }

    #[test]
    fn refusal_lines_carry_only_fixed_words_and_a_hex_code() {
        let line = Refusal {
            code: Some(-2147024891),
            ..Refusal::new("registry_write_failed")
        }
        .line();
        assert_eq!(
            line,
            "protocol registration refused reason=registry_write_failed code=0x80070005"
        );
        let line = Refusal {
            detail: Some("existing_target=missing"),
            ..Refusal::new("foreign_registration")
        }
        .line();
        assert_eq!(
            line,
            "protocol registration refused reason=foreign_registration existing_target=missing"
        );
    }
}

#[cfg(target_os = "linux")]
fn linux_paths(
    app: &tauri::AppHandle,
) -> Result<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf), ErrorCode> {
    let executable = app
        .env()
        .appimage
        .map(std::path::PathBuf::from)
        .unwrap_or(std::env::current_exe().map_err(|_| ErrorCode::CallbackRegistrationFailed)?);
    let data = app
        .path()
        .data_dir()
        .map_err(|_| ErrorCode::CallbackRegistrationFailed)?;
    let directory = data.join("applications");
    let icons = data.join("icons/hicolor/512x512/apps");
    Ok((executable, directory, icons))
}

#[cfg(target_os = "linux")]
pub struct PendingDesktopIntegration {
    executable: std::path::PathBuf,
    directory: std::path::PathBuf,
    changed: bool,
}

/// Publish the canonical launcher identity before GTK maps the first window.
/// This phase intentionally performs local, idempotent file operations only.
#[cfg(target_os = "linux")]
pub fn prepare_desktop_integration(
    app: &tauri::AppHandle,
) -> Result<PendingDesktopIntegration, ErrorCode> {
    let (executable, directory, icons) = linux_paths(app)?;
    let mut changed = linux_protocol::prepare(&executable, &directory, &icons)
        .map_err(|_| ErrorCode::CallbackRegistrationFailed)?;
    // The shared Minecraft window identity is best effort and must never block
    // the launcher: without it the game window only keeps a generic icon.
    if let (Ok(escaped), Some(hicolor)) = (
        linux_protocol::escaped_executable(&executable),
        icons.ancestors().nth(2),
    ) {
        changed |= linux_game_identity::publish(&escaped, &directory, hicolor).unwrap_or(false);
    }
    Ok(PendingDesktopIntegration {
        executable,
        directory,
        changed,
    })
}

/// Refresh shell caches and migrate a legacy MIME default off the startup path.
#[cfg(target_os = "linux")]
pub fn finish_desktop_integration(pending: PendingDesktopIntegration) -> Result<(), ErrorCode> {
    linux_protocol::finish_migration(&pending.executable, &pending.directory, pending.changed)
        .map_err(|_| ErrorCode::CallbackRegistrationFailed)
}

#[cfg(target_os = "linux")]
pub fn register(app: &tauri::AppHandle) -> Result<(), ErrorCode> {
    let (executable, directory, icons) = linux_paths(app)?;
    linux_protocol::register(&executable, &directory, &icons)
        .map_err(|_| ErrorCode::CallbackRegistrationFailed)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn register(_app: &tauri::AppHandle) -> Result<(), ErrorCode> {
    Err(ErrorCode::CallbackRegistrationFailed)
}
