//! Thème de Windows : mode clair / sombre et couleur d'accent de l'utilisateur.

use std::ffi::c_void;
use std::iter::once;
use std::mem::size_of;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{COLORREF, HWND};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, COLOR_GRAYTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateSolidBrush, DeleteObject, GetSysColor, HBRUSH,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_ROUTINE_FLAGS, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD, RegGetValueW,
};
use windows_sys::Win32::UI::Controls::SetWindowTheme;

pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(once(0)).collect()
}

fn read_registry(key: &str, value: &str, flags: REG_ROUTINE_FLAGS, buf: &mut [u8]) -> Option<usize> {
    let (key, value) = (wide(key), wide(value));
    let mut size = buf.len() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            flags,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    (status == 0).then_some(size as usize)
}

/// `true` si Windows est configuré en mode sombre pour les applications.
pub fn system_is_dark() -> bool {
    let mut buf = [0u8; 4];
    read_registry(
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "AppsUseLightTheme",
        RRF_RT_REG_DWORD,
        &mut buf,
    )
    .is_some_and(|_| u32::from_le_bytes(buf) == 0)
}

/// Couleur d'accent de l'utilisateur, dans la nuance que Windows utilise pour du texte :
/// plus claire en mode sombre, plus foncée en mode clair.
fn accent_color(dark: bool) -> COLORREF {
    // AccentPalette : 8 couleurs RGBA, de la plus claire à la plus foncée (index 3 = accent).
    let mut palette = [0u8; 32];
    if read_registry(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent",
        "AccentPalette",
        RRF_RT_REG_BINARY,
        &mut palette,
    ) == Some(32)
    {
        let i = if dark { 1 } else { 4 } * 4;
        return rgb(palette[i], palette[i + 1], palette[i + 2]);
    }
    if dark { rgb(96, 205, 255) } else { rgb(0, 95, 184) }
}

/// Indique à Windows que l'application gère le mode sombre (menus, barres de défilement…).
/// Utilise `SetPreferredAppMode` (uxtheme, ordinal 135), disponible depuis Windows 10 1903.
pub fn set_app_mode(dark: bool) {
    unsafe {
        let uxtheme = LoadLibraryW(wide("uxtheme.dll").as_ptr());
        if uxtheme.is_null() {
            return;
        }
        if let Some(f) = GetProcAddress(uxtheme, 135 as _) {
            let set_preferred_app_mode: extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            // 2 = ForceDark, 3 = ForceLight
            set_preferred_app_mode(if dark { 2 } else { 3 });
        }
        if let Some(f) = GetProcAddress(uxtheme, 136 as _) {
            let flush_menu_themes: extern "system" fn() = std::mem::transmute(f);
            flush_menu_themes();
        }
    }
}

/// Barre de titre claire ou sombre.
pub fn apply_title_bar(hwnd: HWND, dark: bool) {
    let value: i32 = dark as i32;
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&value as *const i32).cast::<c_void>(),
            size_of::<i32>() as u32,
        );
    }
}

/// Applique le style visuel Windows (clair ou sombre) à un contrôle.
/// `class` : "Explorer" pour les boutons, listes et barres de défilement, "CFD" pour les champs.
pub fn apply_control(hwnd: HWND, class: &str, dark: bool) {
    let name = if dark {
        format!("DarkMode_{class}")
    } else {
        class.to_string()
    };
    let name = wide(&name);
    unsafe { SetWindowTheme(hwnd, name.as_ptr(), std::ptr::null()) };
}

/// Couleurs de l'interface pour le thème courant.
pub struct Theme {
    pub dark: bool,
    /// Fond de la fenêtre.
    pub bg: COLORREF,
    /// Fond des champs, de la liste et du journal.
    pub field_bg: COLORREF,
    pub text: COLORREF,
    pub muted: COLORREF,
    pub accent: COLORREF,
    pub warning: COLORREF,
    pub success: COLORREF,
    pub error: COLORREF,
    pub bg_brush: HBRUSH,
    pub field_brush: HBRUSH,
}

impl Theme {
    /// Lit le thème actuellement choisi dans les paramètres de Windows.
    pub fn current() -> Self {
        let dark = system_is_dark();
        let sys = |i| unsafe { GetSysColor(i) };
        let (bg, field_bg, text, muted, warning, success, error) = if dark {
            (
                rgb(32, 32, 32),
                rgb(43, 43, 43),
                rgb(255, 255, 255),
                rgb(160, 160, 160),
                rgb(252, 185, 0),
                rgb(108, 203, 95),
                rgb(255, 99, 97),
            )
        } else {
            (
                sys(COLOR_BTNFACE),
                sys(COLOR_WINDOW),
                sys(COLOR_WINDOWTEXT),
                sys(COLOR_GRAYTEXT),
                rgb(157, 93, 0),
                rgb(15, 123, 15),
                rgb(196, 43, 28),
            )
        };
        Self {
            dark,
            bg,
            field_bg,
            text,
            muted,
            accent: accent_color(dark),
            warning,
            success,
            error,
            bg_brush: unsafe { CreateSolidBrush(bg) },
            field_brush: unsafe { CreateSolidBrush(field_bg) },
        }
    }
}

impl Drop for Theme {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.bg_brush);
            DeleteObject(self.field_brush);
        }
    }
}
