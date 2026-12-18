//! Pastas do usuário que está na frente do computador.
//!
//! O worker do serviço roda como SYSTEM na sessão do console, então
//! `%USERPROFILE%` dele não é a pasta do usuário. Aqui a pasta Downloads é
//! resolvida pelo token do usuário logado no console.

use std::path::{Path, PathBuf};

/// Pasta usada quando não dá para descobrir a do usuário.
#[cfg(windows)]
const FALLBACK: &str = r"C:\Users\Public\Downloads";

/// Pasta Downloads do usuário logado no console (a cada chamada, porque o
/// usuário pode trocar). Em processo de usuário (GUI sem serviço) é a do
/// próprio usuário. Cai em `C:\Users\Public\Downloads` se nada der certo.
#[cfg(windows)]
pub fn console_downloads_dir() -> PathBuf {
    let dir = console_user_downloads().unwrap_or_else(|| PathBuf::from(FALLBACK));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(not(windows))]
pub fn console_downloads_dir() -> PathBuf {
    crate::download_dir()
}

#[cfg(windows)]
fn console_user_downloads() -> Option<PathBuf> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    // SAFETY: o token devolvido por WTSQueryUserToken é nosso e fechado abaixo;
    // o PWSTR de SHGetKnownFolderPath é copiado e liberado com CoTaskMemFree.
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == 0xFFFF_FFFF {
            return None;
        }
        let mut token = HANDLE::default();
        // Só funciona como SYSTEM; em processo de usuário usa a pasta do próprio.
        let queried = WTSQueryUserToken(session, &mut token).is_ok();
        // Sem usuário no console e rodando como SYSTEM (conta "PC$"): a pasta
        // do SYSTEM não serve; fica o reserva público.
        if !queried && std::env::var("USERNAME").is_ok_and(|u| u.ends_with('$')) {
            return None;
        }
        let path = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, if queried { token } else { HANDLE::default() });
        if queried {
            let _ = CloseHandle(token);
        }
        let path = path.ok()?;
        let s = path.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(path.0 as *const core::ffi::c_void));
        s.filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

/// Pasta (oculta no Windows) onde os arquivos colados esperam o Ctrl+V.
pub fn clip_dir_for(download_dir: &Path) -> PathBuf {
    let dir = download_dir.join(".elo-colar");
    let _ = std::fs::create_dir_all(&dir);
    hide(&dir);
    dir
}

#[cfg(windows)]
fn hide(dir: &Path) {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};
    // SAFETY: o HSTRING vive durante a chamada.
    unsafe {
        let _ = SetFileAttributesW(&HSTRING::from(dir.as_os_str()), FILE_ATTRIBUTE_HIDDEN);
    }
}

#[cfg(not(windows))]
fn hide(_dir: &Path) {}
