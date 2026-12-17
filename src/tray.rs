//! Icône dans la zone de notification : l'application tourne en arrière-plan et la fenêtre
//! principale n'est affichée qu'à la demande.

use std::mem::size_of;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{LIM_SMALL, LoadIconMetric};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Message envoyé par l'icône à la fenêtre (clics, notifications).
pub const WM_TRAY: u32 = WM_APP + 2;

pub const ID_TRAY_OPEN: i32 = 201;
pub const ID_TRAY_REFRESH: i32 = 202;
pub const ID_TRAY_QUIT: i32 = 203;

const ICON_ID: u32 = 1;

/// Identifiant de l'icône de l'application dans les ressources (`assets/app.rc`).
pub const APP_ICON: u16 = 1;

/// Petite icône de l'application, à la taille adaptée au DPI de la zone de notification.
fn small_icon() -> HICON {
    let mut icon: HICON = null_mut();
    unsafe {
        let instance = GetModuleHandleW(null_mut());
        if LoadIconMetric(instance, APP_ICON as usize as *const u16, LIM_SMALL, &mut icon) < 0 {
            icon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
    }
    icon
}

/// Copie `s` dans un tampon UTF-16 de taille fixe, tronqué et terminé par un zéro.
fn fill<const N: usize>(buf: &mut [u16; N], s: &str) {
    let mut i = 0;
    for c in s.encode_utf16().take(N - 1) {
        buf[i] = c;
        i += 1;
    }
    buf[i] = 0;
}

fn data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    }
}

/// Ajoute l'icône (à rappeler si l'Explorateur redémarre).
pub fn add(hwnd: HWND, tip: &str) {
    let mut nid = data(hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = small_icon();
    fill(&mut nid.szTip, tip);
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
}

pub fn remove(hwnd: HWND) {
    let nid = data(hwnd);
    unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
}

/// Change l'infobulle affichée au survol de l'icône.
pub fn set_tip(hwnd: HWND, tip: &str) {
    let mut nid = data(hwnd);
    nid.uFlags = NIF_TIP | NIF_SHOWTIP;
    fill(&mut nid.szTip, tip);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

/// Affiche une notification Windows attachée à l'icône.
pub fn notify(hwnd: HWND, title: &str, text: &str) {
    let mut nid = data(hwnd);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_INFO;
    fill(&mut nid.szInfoTitle, title);
    fill(&mut nid.szInfo, text);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

/// Affiche le menu contextuel de l'icône ; le choix arrive en `WM_COMMAND`.
pub fn show_menu(hwnd: HWND, can_refresh: bool) {
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (open, refresh, quit) = (wide("Ouvrir"), wide("Rechercher les mises à jour"), wide("Quitter"));
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        AppendMenuW(menu, MF_STRING, ID_TRAY_OPEN as usize, open.as_ptr());
        let flags = if can_refresh { MF_STRING } else { MF_STRING | MF_GRAYED };
        AppendMenuW(menu, flags, ID_TRAY_REFRESH as usize, refresh.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null_mut());
        AppendMenuW(menu, MF_STRING, ID_TRAY_QUIT as usize, quit.as_ptr());
        SetMenuDefaultItem(menu, ID_TRAY_OPEN as u32, 0);

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        // Sans cela, le menu ne se ferme pas quand on clique ailleurs.
        SetForegroundWindow(hwnd);
        TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, null_mut());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }
}
