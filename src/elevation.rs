//! Gestion des droits administrateur.
//!
//! Si l'application tourne en administrateur, les processus `winget` qu'elle lance héritent de
//! ces droits : les installateurs ne déclenchent alors plus de demande UAC chacun de leur côté.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID,
    TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation, TokenPrimary,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CreateProcessWithTokenW, GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcess,
    OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESHOWWINDOW,
    STARTF_USESTDHANDLES, STARTUPINFOW, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId, SW_HIDE, SW_SHOWNORMAL};

/// Argument permettant de lancer l'application sans tenter de passer en administrateur.
pub const NO_ELEVATE_ARG: &str = "--no-elevate";

pub enum RelaunchError {
    /// L'utilisateur a refusé la demande UAC.
    Cancelled,
    Other(String),
}

/// Indique si le processus courant possède les droits administrateur.
pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// Chemin d'un programme de Windows, relatif au dossier `System32`.
///
/// Le dossier est demandé à Windows, et non lu dans la variable `SystemRoot` ou cherché dans le
/// PATH : l'utilisateur peut redéfinir les deux sans droits administrateur, et l'application,
/// elle, tourne en administrateur.
pub fn system_exe(relative: &str) -> Result<PathBuf, String> {
    let mut buf = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 {
        return Err(last_error("GetSystemDirectoryW"));
    }
    if len >= buf.len() {
        return Err("GetSystemDirectoryW : chemin trop long".into());
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..len])).join(relative))
}

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Relance l'application en administrateur (une seule demande UAC).
/// Les arguments `extra` sont ajoutés à ceux de l'instance courante (sans doublon).
/// En cas de succès, l'instance courante doit se fermer.
pub fn relaunch_elevated(extra: &[&str]) -> Result<(), RelaunchError> {
    let exe = std::env::current_exe().map_err(|e| RelaunchError::Other(e.to_string()))?;
    let params = std::env::args()
        .skip(1)
        .filter(|a| a != NO_ELEVATE_ARG && !extra.contains(&a.as_str()))
        .chain(extra.iter().map(|a| a.to_string()))
        .map(|a| format!("\"{}\"", a.replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(" ");
    let cwd = std::env::current_dir().unwrap_or_default();

    let (verb, file, params, cwd) = (wide("runas"), wide(&exe), wide(&params), wide(&cwd));
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            cwd.as_ptr(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW renvoie une valeur > 32 en cas de succès.
    if result as usize > 32 {
        return Ok(());
    }
    match unsafe { GetLastError() } {
        ERROR_CANCELLED => Err(RelaunchError::Cancelled),
        code => Err(RelaunchError::Other(format!("code {code}"))),
    }
}

/// Processus lancé par [`spawn_unelevated`].
pub struct UnelevatedChild {
    process: OwnedHandle,
}

impl UnelevatedChild {
    /// Attend la fin du processus et retourne son code de sortie.
    pub fn wait(&self) -> Result<u32, String> {
        let handle = self.process.as_raw_handle();
        unsafe {
            if WaitForSingleObject(handle, INFINITE) != WAIT_OBJECT_0 {
                return Err(last_error("WaitForSingleObject"));
            }
            let mut code = 0u32;
            if GetExitCodeProcess(handle, &mut code) == 0 {
                return Err(last_error("GetExitCodeProcess"));
            }
            Ok(code)
        }
    }
}

fn last_error(context: &str) -> String {
    format!("{context} : erreur {}", unsafe { GetLastError() })
}

/// Lance `command_line` **sans** droits administrateur depuis un processus élevé.
///
/// On réutilise le jeton de l'Explorateur Windows (le shell de la session), qui tourne avec les
/// droits standard de l'utilisateur. `CreateProcessWithTokenW` nécessite le privilège
/// `SeImpersonatePrivilege`, dont disposent les processus administrateur.
/// La console du processus est masquée ; `stdin` et `output` (stdout + stderr) sont dupliqués
/// dans le nouveau processus par le service d'ouverture de session secondaire.
pub fn spawn_unelevated(
    command_line: &str,
    stdin: &impl AsRawHandle,
    output: &impl AsRawHandle,
) -> Result<UnelevatedChild, String> {
    unsafe {
        let shell = GetShellWindow();
        if shell.is_null() {
            return Err("Explorateur Windows introuvable".into());
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(shell, &mut pid);
        if pid == 0 {
            return Err(last_error("GetWindowThreadProcessId"));
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return Err(last_error("OpenProcess"));
        }
        let process = OwnedHandle::from_raw_handle(process);

        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(process.as_raw_handle(), TOKEN_DUPLICATE, &mut token) == 0 {
            return Err(last_error("OpenProcessToken"));
        }
        let token = OwnedHandle::from_raw_handle(token);

        let mut primary: HANDLE = ptr::null_mut();
        let access =
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
        if DuplicateTokenEx(
            token.as_raw_handle(),
            access,
            ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        ) == 0
        {
            return Err(last_error("DuplicateTokenEx"));
        }
        let primary = OwnedHandle::from_raw_handle(primary);

        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
        si.wShowWindow = SW_HIDE as u16;
        si.hStdInput = stdin.as_raw_handle();
        si.hStdOutput = output.as_raw_handle();
        si.hStdError = output.as_raw_handle();

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let mut cmd = wide(command_line);
        let ok = CreateProcessWithTokenW(
            primary.as_raw_handle(),
            0,
            ptr::null(),
            cmd.as_mut_ptr(),
            CREATE_NEW_CONSOLE,
            ptr::null(),
            ptr::null(),
            &si,
            &mut pi,
        );
        if ok == 0 {
            return Err(last_error("CreateProcessWithTokenW"));
        }
        CloseHandle(pi.hThread);
        Ok(UnelevatedChild {
            process: OwnedHandle::from_raw_handle(pi.hProcess),
        })
    }
}
