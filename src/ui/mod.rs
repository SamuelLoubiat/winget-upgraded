//! Interface native Win32 : liste des mises à jour disponibles, sélection et exécution.
//!
//! L'interface utilise les contrôles standards de Windows (ListView, boutons, zones de texte),
//! dessinés par le système sans GPU, ce qui la rend très légère en mémoire.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::mem::{size_of, zeroed};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, NIN_BALLOONUSERCLICK, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::elevation;
use crate::theme::{self, Theme};
use crate::tray;
use crate::win::{self, wide};
use crate::windows_update;
use crate::winget::{self, Kind, Package};

mod actions;
mod instance;
mod model;
mod view;
mod widgets;

pub use instance::{acquire_instance, activate_existing, show_existing_instance};
use model::{Status, columns, needs_explicit_choice};
use widgets::{
    HEADER_TEXT, check_changed, create_child, create_font, enable, get_text, list_subclass_proc, set_cell, set_text,
};

const WM_APP_MSG: u32 = WM_APP + 1;
/// Envoyé par une seconde instance pour afficher la fenêtre de l'instance déjà lancée.
const WM_APP_SHOW: u32 = WM_APP + 3;
/// Des mises à jour Windows installées demandent un redémarrage : on propose de le faire.
const WM_APP_REBOOT: u32 = WM_APP + 4;

const CLASS_NAME: &str = "WingetUpgradedWindow";
const APP_NAME: &str = "Winget Upgraded";

/// Recherche automatique des mises à jour en arrière-plan, toutes les 6 heures.
const TIMER_REFRESH: usize = 1;
const REFRESH_INTERVAL_MS: u32 = 6 * 60 * 60 * 1000;

const ID_REFRESH: i32 = 101;
const ID_FILTER: i32 = 102;
const ID_SELECT_ALL: i32 = 103;
const ID_SELECT_NONE: i32 = 104;
const ID_UPGRADE: i32 = 105;
const ID_ELEVATE: i32 = 106;
const ID_LIST: i32 = 107;
const ID_LOG: i32 = 108;
const ID_STATUS: i32 = 109;
const ID_BANNER: i32 = 110;

// Styles des contrôles STATIC (non exposés par les features de windows-sys utilisées).
const SS_CENTERIMAGE: u32 = 0x0200;
const SS_ENDELLIPSIS: u32 = 0x4000;

const COL_AVAILABLE: i32 = 3;
const COL_STATUS: i32 = 5;
const COLUMNS: [&str; 6] = ["Nom", "ID", "Version", "Disponible", "Source", "Statut"];

/// Taille maximale du journal (en caractères) avant qu'il soit vidé.
const LOG_MAX_CHARS: i32 = 500_000;

/// Messages envoyés par les threads de travail vers l'interface.
enum Msg {
    /// Résultats des recherches winget et Windows Update.
    Loaded(Result<Vec<Package>, String>, Result<Vec<Package>, String>),
    Log(String),
    /// Nouveau statut de la mise à jour de clé donnée (`Package::key`).
    Status(String, Status),
    UpgradeFinished,
}

/// Texte d'une panique rattrapée (le message passé à `panic!`, s'il y en a un).
fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panique inconnue".into())
}

struct Controls {
    refresh: HWND,
    filter: HWND,
    select_all: HWND,
    select_none: HWND,
    upgrade: HWND,
    banner: HWND,
    elevate: HWND,
    status: HWND,
    list: HWND,
    log: HWND,
}

struct App {
    hwnd: HWND,
    c: Controls,
    dpi: u32,
    ui_font: HFONT,
    mono_font: HFONT,

    tx: Sender<Msg>,
    rx: Receiver<Msg>,

    packages: Vec<Package>,
    /// Indices dans `packages` des lignes affichées (après filtrage), dans l'ordre de la liste.
    visible: Vec<usize>,
    /// Clés (`Package::key`) des mises à jour cochées, et statut de chacune.
    selected: HashSet<String>,
    statuses: HashMap<String, Status>,
    filter: String,

    loading: bool,
    load_message: Option<String>,
    upgrading: bool,
    /// Une recherche demandée pendant les mises à jour, à lancer dès qu'elles sont terminées.
    refresh_pending: bool,
    cancel: Arc<AtomicBool>,
    elevated: bool,
    theme: Theme,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// Message diffusé quand la barre des tâches est recréée (redémarrage de l'Explorateur).
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

/// Accède à l'état de l'application. Retourne `None` s'il est déjà emprunté : c'est le cas des
/// notifications envoyées de façon synchrone par les contrôles pendant que l'on modifie la liste,
/// qui sont alors volontairement ignorées.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SIZE => {
                with_app(|a| a.layout());
                0
            }
            WM_GETMINMAXINFO => {
                let mmi = &mut *(lparam as *mut MINMAXINFO);
                let dpi = GetDpiForWindow(hwnd).max(96) as i32;
                mmi.ptMinTrackSize = POINT {
                    x: 760 * dpi / 96,
                    y: 420 * dpi / 96,
                };
                0
            }
            WM_COMMAND => {
                let id = (wparam & 0xFFFF) as i32;
                let code = ((wparam >> 16) & 0xFFFF) as u32;
                if id == tray::ID_TRAY_OPEN {
                    show_window(hwnd);
                } else if id == tray::ID_TRAY_REFRESH {
                    with_app(|a| a.refresh());
                } else if id == tray::ID_TRAY_QUIT {
                    quit(hwnd);
                } else if id == ID_ELEVATE {
                    // Hors de `with_app` : la demande UAC peut faire tourner une boucle de messages.
                    // La nouvelle instance remplace celle-ci et s'affiche directement.
                    match elevation::relaunch_elevated(&[SHOW_ARG, REPLACE_ARG]) {
                        Ok(()) => {
                            DestroyWindow(hwnd);
                        }
                        Err(elevation::RelaunchError::Cancelled) => {}
                        Err(elevation::RelaunchError::Other(e)) => {
                            message_box(
                                hwnd,
                                &format!("Impossible de relancer en administrateur : {e}"),
                                MB_ICONERROR | MB_OK,
                            );
                        }
                    }
                } else {
                    with_app(|a| a.on_command(id, code));
                }
                0
            }
            WM_NOTIFY => with_app(|a| a.on_notify(lparam as *mut NMHDR))
                .flatten()
                .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam)),
            // Couleurs des textes, champs et boutons selon le thème.
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORBTN => {
                match with_app(|a| a.control_colors(lparam as HWND)) {
                    Some((text, bg, brush)) => {
                        let hdc = wparam as HDC;
                        SetTextColor(hdc, text);
                        SetBkColor(hdc, bg);
                        brush as LRESULT
                    }
                    None => DefWindowProcW(hwnd, msg, wparam, lparam),
                }
            }
            WM_ERASEBKGND => match with_app(|a| a.theme.bg_brush) {
                Some(brush) => {
                    let mut rc: RECT = zeroed();
                    GetClientRect(hwnd, &mut rc);
                    FillRect(wparam as HDC, &rc, brush);
                    1
                }
                None => DefWindowProcW(hwnd, msg, wparam, lparam),
            },
            // Changement de thème (clair / sombre) ou de couleur d'accent dans Windows.
            WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_DWMCOLORIZATIONCOLORCHANGED => {
                let relevant = msg != WM_SETTINGCHANGE
                    || (lparam != 0 && {
                        let ptr = lparam as *const u16;
                        let len = (0..).take_while(|&i| *ptr.add(i) != 0).count();
                        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)) == "ImmersiveColorScheme"
                    });
                if relevant {
                    with_app(|a| a.apply_theme());
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_APP_MSG => {
                with_app(|a| a.process_messages());
                0
            }
            WM_DPICHANGED => {
                with_app(|a| a.set_dpi(((wparam >> 16) & 0xFFFF) as u32));
                let rc = &*(lparam as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    rc.left,
                    rc.top,
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                0
            }
            // Fermer la fenêtre la cache : l'application continue dans la zone de notification.
            WM_CLOSE => {
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            tray::WM_TRAY => {
                match (lparam & 0xFFFF) as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK => show_window(hwnd),
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        let can_refresh = with_app(|a| !a.loading && !a.upgrading).unwrap_or(false);
                        tray::show_menu(hwnd, can_refresh);
                    }
                    _ => {}
                }
                0
            }
            WM_APP_SHOW => {
                show_window(hwnd);
                0
            }
            WM_APP_REBOOT => {
                if message_box(
                    hwnd,
                    "Des mises à jour Windows nécessitent un redémarrage pour être terminées.\n\
                     Redémarrer l'ordinateur maintenant ?",
                    MB_ICONQUESTION | MB_YESNO,
                ) == IDYES
                {
                    restart_computer(hwnd);
                }
                0
            }
            WM_TIMER if wparam == TIMER_REFRESH => {
                with_app(|a| a.refresh());
                0
            }
            WM_DESTROY => {
                KillTimer(hwnd, TIMER_REFRESH);
                tray::remove(hwnd);
                PostQuitMessage(0);
                0
            }
            _ if msg != 0 && msg == TASKBAR_CREATED.with(Cell::get) => {
                tray::add(hwnd, APP_NAME);
                with_app(|a| a.update_controls());
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Affiche la fenêtre principale et la met au premier plan.
fn show_window(hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
        SetForegroundWindow(hwnd);
    }
}

/// Quitte réellement l'application (menu de l'icône), après confirmation si nécessaire.
fn quit(hwnd: HWND) {
    let upgrading = with_app(|a| a.upgrading).unwrap_or(false);
    if !upgrading
        || message_box(
            hwnd,
            "Des mises à jour sont en cours. Quitter quand même ?\n\
             La mise à jour en cours se terminera en arrière-plan.",
            MB_ICONWARNING | MB_YESNO,
        ) == IDYES
    {
        unsafe { DestroyWindow(hwnd) };
    }
}

/// Argument pour afficher la fenêtre dès le démarrage (sinon l'application démarre cachée).
pub const SHOW_ARG: &str = "--show";
/// Argument de la relance en administrateur : ne pas déléguer à l'instance déjà lancée, mais
/// attendre qu'elle se ferme et libère le verrou d'instance.
pub const REPLACE_ARG: &str = "--replace";

/// Redémarre l'ordinateur (après un court délai laissé aux applications pour se fermer).
fn restart_computer(hwnd: HWND) {
    let shutdown = match elevation::system_exe("shutdown.exe") {
        Ok(path) => path,
        Err(e) => {
            message_box(hwnd, &format!("Impossible de redémarrer : {e}"), MB_ICONERROR | MB_OK);
            return;
        }
    };
    let mut cmd = std::process::Command::new(shutdown);
    cmd.args(["/r", "/t", "10", "/d", "p:2:17"]);
    win::hide_console(&mut cmd);
    if let Err(e) = cmd.spawn() {
        message_box(hwnd, &format!("Impossible de redémarrer : {e}"), MB_ICONERROR | MB_OK);
    }
}

fn message_box(hwnd: HWND, text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let (text, title) = (wide(text), wide(APP_NAME));
    unsafe { MessageBoxW(hwnd, text.as_ptr(), title.as_ptr(), flags) }
}

/// Crée la fenêtre principale et exécute la boucle de messages.
pub fn run(elevated: bool, show: bool) -> Result<(), String> {
    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);

        // Mode clair / sombre choisi avant la création des fenêtres.
        theme::set_app_mode(theme::system_is_dark());

        let instance = GetModuleHandleW(null());
        let class_name = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance,
            hIcon: LoadIconW(instance, tray::APP_ICON as usize as *const u16),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_WINDOW + 1) as usize as HBRUSH,
            lpszClassName: class_name.as_ptr(),
            ..zeroed()
        };
        if RegisterClassW(&wc) == 0 {
            return Err("RegisterClassW a échoué".into());
        }

        let title = wide(if elevated {
            "Winget Upgraded (administrateur)"
        } else {
            "Winget Upgraded"
        });
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1000,
            680,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err("CreateWindowExW a échoué".into());
        }

        // Une instance non administrateur doit pouvoir réveiller celle-ci, même élevée.
        let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        TASKBAR_CREATED.with(|c| c.set(taskbar_created));
        for m in [WM_APP_SHOW, taskbar_created] {
            ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, null_mut());
        }
        tray::add(hwnd, APP_NAME);
        SetTimer(hwnd, TIMER_REFRESH, REFRESH_INTERVAL_MS, None);

        let app = App::create(hwnd, elevated);
        APP.with(|cell| *cell.borrow_mut() = Some(app));
        with_app(|a| {
            a.layout();
            a.update_controls();
            a.refresh();
        });

        // Par défaut, l'application tourne en arrière-plan : seule l'icône est visible.
        if show {
            ShowWindow(hwnd, SW_SHOWDEFAULT);
            UpdateWindow(hwnd);
        }

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            // Navigation au clavier (Tab) entre les contrôles.
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        APP.with(|cell| {
            if let Some(app) = cell.borrow_mut().take() {
                DeleteObject(app.ui_font);
                DeleteObject(app.mono_font);
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_message_reads_payload() {
        let p = catch_unwind(|| panic!("boum")).unwrap_err();
        assert_eq!(panic_message(&*p), "boum");
        let p = catch_unwind(|| panic!("code {}", 42)).unwrap_err();
        assert_eq!(panic_message(&*p), "code 42");
        let p = catch_unwind(|| std::panic::panic_any(7)).unwrap_err();
        assert_eq!(panic_message(&*p), "panique inconnue");
    }
}
