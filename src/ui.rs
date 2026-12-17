//! Interface native Win32 : liste des mises à jour disponibles, sélection et exécution.
//!
//! L'interface utilise les contrôles standards de Windows (ListView, boutons, zones de texte),
//! dessinés par le système sans GPU, ce qui la rend très légère en mémoire.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::iter::once;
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
use crate::windows_update;
use crate::winget::{self, Kind, Package};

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

#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Pending,
    Running,
    Success,
    /// Installée, mais Windows doit redémarrer pour la terminer.
    RebootRequired,
    Failed(String),
}

impl Status {
    fn text(&self) -> String {
        match self {
            Status::Pending => "En attente".into(),
            Status::Running => "En cours…".into(),
            Status::Success => "✔ À jour".into(),
            Status::RebootRequired => "✔ Installée — redémarrage requis".into(),
            Status::Failed(e) => format!("✖ {e}"),
        }
    }

    fn color(&self, theme: &Theme) -> COLORREF {
        match self {
            Status::Pending => theme.muted,
            Status::Running => theme.accent,
            Status::Success => theme.success,
            Status::RebootRequired => theme.warning,
            Status::Failed(_) => theme.error,
        }
    }

    /// La mise à jour a été appliquée (avec ou sans redémarrage).
    fn is_done(&self) -> bool {
        matches!(self, Status::Success | Status::RebootRequired)
    }
}

/// Mise à jour que « Tout sélectionner » ne coche pas : elle doit être choisie une à une.
///
/// - paquet winget « explicite » : épinglé par l'utilisateur, ou que son éditeur réserve aux
///   mises à jour ciblées ; `winget upgrade --all` l'ignore aussi ;
/// - mise à jour Windows facultative (souvent un pilote) : Windows ne l'installe pas de
///   lui-même, car elle présente plus de risques.
fn needs_explicit_choice(p: &Package) -> bool {
    match &p.kind {
        Kind::Winget => p.explicit,
        Kind::WindowsUpdate { optional, .. } => *optional,
    }
}

/// Textes des colonnes ID, Version, Disponible et Source d'une mise à jour.
fn columns(p: &Package) -> [String; 4] {
    match &p.kind {
        Kind::Winget => {
            let source = if p.explicit {
                format!("{} (explicite)", p.source)
            } else {
                p.source.clone()
            };
            [p.id.clone(), p.version.clone(), p.available.clone(), source]
        }
        Kind::WindowsUpdate { kb, optional, driver } => {
            let id = if kb.is_empty() { "—".to_string() } else { kb.clone() };
            let available = match (p.available.is_empty(), *driver) {
                (false, _) => p.available.clone(),
                (true, true) => "Pilote".into(),
                (true, false) => "Windows".into(),
            };
            let source = if *optional {
                format!("{} (facultative)", p.source)
            } else {
                p.source.clone()
            };
            [id, String::new(), available, source]
        }
    }
}

/// Messages envoyés par les threads de travail vers l'interface.
enum Msg {
    /// Résultats des recherches winget et Windows Update.
    Loaded(Result<Vec<Package>, String>, Result<Vec<Package>, String>),
    Log(String),
    /// Nouveau statut de la mise à jour de clé donnée (`Package::key`).
    Status(String, Status),
    UpgradeFinished,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(once(0)).collect()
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
    /// Couleur du texte des en-têtes de colonnes (lue par la sous-classe de la liste).
    static HEADER_TEXT: Cell<COLORREF> = const { Cell::new(0) };
    /// Message diffusé quand la barre des tâches est recréée (redémarrage de l'Explorateur).
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

/// Sous-classe de la liste : l'en-tête envoie ses notifications de dessin à la liste (son
/// parent) et non à la fenêtre principale ; on les intercepte ici pour colorer son texte.
unsafe extern "system" fn list_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        if msg == WM_NOTIFY && (*(lparam as *const NMHDR)).code == NM_CUSTOMDRAW {
            let cd = &*(lparam as *const NMCUSTOMDRAW);
            match cd.dwDrawStage {
                CDDS_PREPAINT => return CDRF_NOTIFYITEMDRAW as LRESULT,
                CDDS_ITEMPREPAINT => {
                    SetTextColor(cd.hdc, HEADER_TEXT.with(Cell::get));
                    return CDRF_DODEFAULT as LRESULT;
                }
                _ => {}
            }
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}

/// Accède à l'état de l'application. Retourne `None` s'il est déjà emprunté : c'est le cas des
/// notifications envoyées de façon synchrone par les contrôles pendant que l'on modifie la liste,
/// qui sont alors volontairement ignorées.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

unsafe fn create_child(parent: HWND, class: &str, text: &str, style: u32, ex_style: u32, id: i32) -> HWND {
    let (class, text) = (wide(class), wide(text));
    unsafe {
        CreateWindowExW(
            ex_style,
            class.as_ptr(),
            text.as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            0,
            0,
            parent,
            id as usize as HMENU,
            GetModuleHandleW(null()),
            null(),
        )
    }
}

fn create_font(name: &str, points: i32, dpi: u32) -> HFONT {
    let name = wide(name);
    unsafe {
        CreateFontW(
            -(points * dpi as i32 / 72),
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32,
            name.as_ptr(),
        )
    }
}

fn set_text(hwnd: HWND, text: &str) {
    let text = wide(text);
    unsafe { SetWindowTextW(hwnd, text.as_ptr()) };
}

fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

fn enable(hwnd: HWND, enabled: bool) {
    unsafe { EnableWindow(hwnd, enabled as i32) };
}

impl App {
    fn create(hwnd: HWND, elevated: bool) -> Self {
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let tabstop = WS_TABSTOP;
        let c = unsafe {
            Controls {
                refresh: create_child(hwnd, "BUTTON", "Rafraîchir", tabstop, 0, ID_REFRESH),
                filter: create_child(
                    hwnd,
                    "EDIT",
                    "",
                    tabstop | ES_AUTOHSCROLL as u32,
                    WS_EX_CLIENTEDGE,
                    ID_FILTER,
                ),
                select_all: create_child(hwnd, "BUTTON", "Tout sélectionner", tabstop, 0, ID_SELECT_ALL),
                select_none: create_child(hwnd, "BUTTON", "Tout désélectionner", tabstop, 0, ID_SELECT_NONE),
                upgrade: create_child(
                    hwnd,
                    "BUTTON",
                    "Mettre à jour (0)",
                    tabstop | BS_DEFPUSHBUTTON as u32,
                    0,
                    ID_UPGRADE,
                ),
                banner: create_child(
                    hwnd,
                    "STATIC",
                    "⚠ Sans droits administrateur : Windows demandera une autorisation pour \
                     chaque programme installé pour tous les utilisateurs, et les mises à jour \
                     Windows ne pourront pas être installées.",
                    SS_CENTERIMAGE | SS_ENDELLIPSIS,
                    0,
                    ID_BANNER,
                ),
                elevate: create_child(hwnd, "BUTTON", "Relancer en administrateur", tabstop, 0, ID_ELEVATE),
                status: create_child(hwnd, "STATIC", "", SS_CENTERIMAGE | SS_ENDELLIPSIS, 0, ID_STATUS),
                list: create_child(
                    hwnd,
                    "SysListView32",
                    "",
                    tabstop | LVS_REPORT | LVS_SHOWSELALWAYS,
                    WS_EX_CLIENTEDGE,
                    ID_LIST,
                ),
                log: create_child(
                    hwnd,
                    "EDIT",
                    "",
                    tabstop | WS_VSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32,
                    WS_EX_CLIENTEDGE,
                    ID_LOG,
                ),
            }
        };

        unsafe {
            let cue = wide("Filtrer par nom ou ID…");
            SendMessageW(c.filter, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
            SendMessageW(c.log, EM_SETLIMITTEXT, 0, 0);

            let ex = LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
            SendMessageW(c.list, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as WPARAM, ex as LPARAM);
            for (i, title) in COLUMNS.iter().enumerate() {
                let text = wide(title);
                let col = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH | LVCF_SUBITEM,
                    cx: 100 * dpi as i32 / 96,
                    pszText: text.as_ptr() as *mut u16,
                    iSubItem: i as i32,
                    ..zeroed()
                };
                SendMessageW(c.list, LVM_INSERTCOLUMNW, i, &col as *const _ as LPARAM);
            }

            SetWindowSubclass(c.list, Some(list_subclass_proc), 1, 0);

            if elevated {
                ShowWindow(c.banner, SW_HIDE);
                ShowWindow(c.elevate, SW_HIDE);
            }

            // Taille initiale adaptée au DPI de l'écran.
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                1000 * dpi as i32 / 96,
                680 * dpi as i32 / 96,
                SWP_NOMOVE | SWP_NOZORDER,
            );
        }

        let (tx, rx) = channel();
        let mut app = Self {
            hwnd,
            c,
            dpi,
            ui_font: null_mut(),
            mono_font: null_mut(),
            theme: Theme::current(),
            tx,
            rx,
            packages: Vec::new(),
            visible: Vec::new(),
            selected: HashSet::new(),
            statuses: HashMap::new(),
            filter: String::new(),
            loading: false,
            load_message: None,
            upgrading: false,
            refresh_pending: false,
            cancel: Arc::new(AtomicBool::new(false)),
            elevated,
        };
        app.apply_fonts();
        app.apply_theme();
        app
    }

    /// Relit le thème de Windows (clair / sombre, accent) et l'applique à toute la fenêtre.
    fn apply_theme(&mut self) {
        self.theme = Theme::current();
        let (t, c) = (&self.theme, &self.c);
        let dark = t.dark;
        theme::set_app_mode(dark);
        theme::apply_title_bar(self.hwnd, dark);
        for h in [c.refresh, c.select_all, c.select_none, c.upgrade, c.elevate, c.list] {
            theme::apply_control(h, "Explorer", dark);
        }
        theme::apply_control(c.filter, "CFD", dark);
        // Journal : barre de défilement sombre (« Explorer »), mais ce style dessine la bordure 3D
        // en blanc ; en mode sombre on la remplace donc par une bordure simple.
        theme::apply_control(c.log, "Explorer", dark);
        unsafe {
            let ex = GetWindowLongPtrW(c.log, GWL_EXSTYLE) as u32;
            let style = GetWindowLongPtrW(c.log, GWL_STYLE) as u32;
            let (ex, style) = if dark {
                (ex & !WS_EX_CLIENTEDGE, style | WS_BORDER)
            } else {
                (ex | WS_EX_CLIENTEDGE, style & !WS_BORDER)
            };
            SetWindowLongPtrW(c.log, GWL_EXSTYLE, ex as isize);
            SetWindowLongPtrW(c.log, GWL_STYLE, style as isize);
            SetWindowPos(
                c.log,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        }
        HEADER_TEXT.with(|h| h.set(t.text));
        unsafe {
            let header = SendMessageW(c.list, LVM_GETHEADER, 0, 0) as HWND;
            theme::apply_control(header, "ItemsView", dark);
            SendMessageW(c.list, LVM_SETBKCOLOR, 0, t.field_bg as LPARAM);
            SendMessageW(c.list, LVM_SETTEXTBKCOLOR, 0, t.field_bg as LPARAM);
            SendMessageW(c.list, LVM_SETTEXTCOLOR, 0, t.text as LPARAM);
            RedrawWindow(
                self.hwnd,
                null(),
                null_mut(),
                RDW_ERASE | RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN,
            );
        }
    }

    /// Couleurs (texte, fond, pinceau) d'un contrôle STATIC ou EDIT.
    fn control_colors(&self, ctrl: HWND) -> (COLORREF, COLORREF, HBRUSH) {
        let t = &self.theme;
        if ctrl == self.c.log || ctrl == self.c.filter {
            (t.text, t.field_bg, t.field_brush)
        } else if ctrl == self.c.banner {
            (t.warning, t.bg, t.bg_brush)
        } else {
            (t.text, t.bg, t.bg_brush)
        }
    }

    fn scale(&self, v: i32) -> i32 {
        v * self.dpi as i32 / 96
    }

    /// (Re)crée les polices pour le DPI courant et les applique aux contrôles.
    fn apply_fonts(&mut self) {
        let (old_ui, old_mono) = (self.ui_font, self.mono_font);
        self.ui_font = create_font("Segoe UI", 9, self.dpi);
        self.mono_font = create_font("Consolas", 9, self.dpi);
        let c = &self.c;
        for h in [
            c.refresh,
            c.filter,
            c.select_all,
            c.select_none,
            c.upgrade,
            c.banner,
            c.elevate,
            c.status,
            c.list,
        ] {
            unsafe { SendMessageW(h, WM_SETFONT, self.ui_font as WPARAM, 1) };
        }
        unsafe {
            SendMessageW(c.log, WM_SETFONT, self.mono_font as WPARAM, 1);
            if !old_ui.is_null() {
                DeleteObject(old_ui);
                DeleteObject(old_mono);
            }
        }
    }

    fn layout(&self) {
        let mut rc: RECT = unsafe { zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut rc) };
        let (w, h) = (rc.right, rc.bottom);
        let s = |v| self.scale(v);
        let mv = |hwnd: HWND, x: i32, y: i32, cw: i32, ch: i32| unsafe {
            MoveWindow(hwnd, x, y, cw.max(0), ch.max(0), 1);
        };

        let (m, gap, bh) = (s(10), s(6), s(28));
        let mut x = m;
        let mut y = m;
        for (hwnd, width) in [
            (self.c.refresh, s(100)),
            (self.c.filter, s(220)),
            (self.c.select_all, s(130)),
            (self.c.select_none, s(140)),
        ] {
            mv(hwnd, x, y, width, bh);
            x += width + gap;
        }
        mv(self.c.upgrade, w - m - s(170), y, s(170), bh);
        y += bh + s(8);

        if !self.elevated {
            let bw = s(200);
            mv(self.c.elevate, w - m - bw, y, bw, bh);
            mv(self.c.banner, m, y, w - 2 * m - bw - gap, bh);
            y += bh + s(8);
        }

        mv(self.c.status, m, y, w - 2 * m, s(20));
        y += s(20) + s(4);

        let log_h = s(150);
        mv(self.c.list, m, y, w - 2 * m, h - y - log_h - m - gap);
        mv(self.c.log, m, h - m - log_h, w - 2 * m, log_h);
        self.fit_status_column();
    }

    /// La dernière colonne (« Statut ») occupe toute la largeur restante.
    fn fit_status_column(&self) {
        unsafe {
            SendMessageW(
                self.c.list,
                LVM_SETCOLUMNWIDTH,
                COL_STATUS as WPARAM,
                LVSCW_AUTOSIZE_USEHEADER as LPARAM,
            )
        };
    }

    fn post(&self) -> impl Fn(Msg) + Send + 'static {
        let tx = self.tx.clone();
        let hwnd = self.hwnd as usize;
        move |msg| {
            if tx.send(msg).is_ok() {
                unsafe { PostMessageW(hwnd as HWND, WM_APP_MSG, 0, 0) };
            }
        }
    }

    /// Relance la recherche des mises à jour en arrière-plan.
    fn refresh(&mut self) {
        // Pendant les mises à jour, la recherche (en pratique celle du minuteur, les autres
        // commandes étant désactivées) est reportée à leur fin, au lieu d'attendre 6 heures.
        if self.upgrading {
            self.refresh_pending = true;
            return;
        }
        if self.loading {
            return;
        }
        self.refresh_pending = false;
        self.loading = true;
        self.load_message = None;
        self.update_controls();
        let send = self.post();
        thread::spawn(move || {
            // Les deux recherches en parallèle : Windows Update est souvent la plus lente.
            let wu = thread::spawn(windows_update::list_updates);
            // Le résultat doit toujours parvenir à l'interface, même en cas de panique :
            // sinon elle resterait bloquée sur « Recherche des mises à jour… ».
            let wg = catch_unwind(AssertUnwindSafe(winget::list_upgrades))
                .unwrap_or_else(|p| Err(format!("erreur interne : {}", panic_message(&*p))));
            let wu = wu
                .join()
                .unwrap_or_else(|p| Err(format!("erreur interne : {}", panic_message(&*p))));
            send(Msg::Loaded(wg, wu));
        });
    }

    /// Lance la mise à jour séquentielle des paquets sélectionnés, puis des mises à jour
    /// Windows sélectionnées.
    fn start_upgrade(&mut self) {
        let to_upgrade: Vec<Package> = self
            .packages
            .iter()
            .filter(|p| self.selected.contains(&p.key))
            .cloned()
            .collect();
        if to_upgrade.is_empty() || self.upgrading || self.loading {
            return;
        }
        self.upgrading = true;
        self.cancel.store(false, Ordering::SeqCst);
        for p in &to_upgrade {
            self.set_status(&p.key, Status::Pending);
        }
        self.update_controls();

        let (to_upgrade, windows): (Vec<Package>, Vec<Package>) =
            to_upgrade.into_iter().partition(|p| p.kind == Kind::Winget);
        let send = self.post();
        let cancel = self.cancel.clone();
        thread::spawn(move || {
            // `UpgradeFinished` doit toujours être envoyé, même en cas de panique : sinon
            // l'interface resterait indéfiniment en mode « mises à jour en cours ».
            let run = catch_unwind(AssertUnwindSafe(|| {
                for pkg in to_upgrade {
                    if cancel.load(Ordering::SeqCst) {
                        send(Msg::Log("Mises à jour interrompues.".into()));
                        break;
                    }
                    send(Msg::Status(pkg.key.clone(), Status::Running));
                    send(Msg::Log(format!(
                        "=== {} ({}) : {} → {} ===",
                        pkg.name, pkg.id, pkg.version, pkg.available
                    )));
                    let status = match winget::upgrade_package(&pkg, |line| send(Msg::Log(line))) {
                        Ok(()) => Status::Success,
                        Err(e) => {
                            send(Msg::Log(format!("Erreur : {e}")));
                            Status::Failed(e)
                        }
                    };
                    send(Msg::Status(pkg.key.clone(), status));
                }
                if !windows.is_empty() && !cancel.load(Ordering::SeqCst) {
                    windows_update::install(&windows, &cancel, |event| match event {
                        windows_update::Event::Log(line) => send(Msg::Log(line)),
                        windows_update::Event::Running(id) => send(Msg::Status(id, Status::Running)),
                        windows_update::Event::Installed { id, reboot } => send(Msg::Status(
                            id,
                            if reboot {
                                Status::RebootRequired
                            } else {
                                Status::Success
                            },
                        )),
                        windows_update::Event::Failed { id, error } => send(Msg::Status(id, Status::Failed(error))),
                    });
                }
            }));
            if let Err(p) = run {
                send(Msg::Log(format!("Erreur interne : {}", panic_message(&*p))));
            }
            send(Msg::UpgradeFinished);
        });
    }

    fn process_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Loaded(winget_result, wu_result) => {
                    self.loading = false;
                    self.statuses.clear();
                    let mut packages = Vec::new();
                    let mut errors = Vec::new();
                    match winget_result {
                        Ok(p) => packages.extend(p),
                        Err(e) => errors.push(e),
                    }
                    match wu_result {
                        Ok(p) => packages.extend(p),
                        Err(e) => {
                            let e = format!("Windows Update : {e}");
                            self.append_log(&e);
                            errors.push(e);
                        }
                    }
                    let result = if packages.is_empty() && !errors.is_empty() {
                        Err(errors.join(" — "))
                    } else {
                        Ok(packages)
                    };
                    match result {
                        Ok(packages) => {
                            // On conserve la sélection des paquets toujours présents.
                            let keys: HashSet<&str> = packages.iter().map(|p| p.key.as_str()).collect();
                            self.selected.retain(|key| keys.contains(key.as_str()));
                            // Notification seulement pour les mises à jour pas encore signalées.
                            let new = packages
                                .iter()
                                .filter(|p| !self.packages.iter().any(|old| old.key == p.key))
                                .count();
                            if new > 0 && !self.is_visible() {
                                tray::notify(
                                    self.hwnd,
                                    APP_NAME,
                                    &format!(
                                        "{} mise(s) à jour disponible(s). Cliquez pour les afficher.",
                                        packages.len()
                                    ),
                                );
                            }
                            self.packages = packages;
                        }
                        Err(msg) => {
                            self.packages.clear();
                            self.selected.clear();
                            self.load_message = Some(msg);
                        }
                    }
                    self.populate_list();
                }
                Msg::Log(line) => self.append_log(&line),
                Msg::Status(id, status) => {
                    if status.is_done() {
                        self.selected.remove(&id);
                        self.apply_checks();
                    }
                    self.set_status(&id, status);
                }
                Msg::UpgradeFinished => {
                    self.upgrading = false;
                    // Les paquets non traités (interruption) ne sont plus « en attente ».
                    let pending: Vec<String> = self
                        .statuses
                        .iter()
                        .filter(|(_, s)| **s == Status::Pending)
                        .map(|(id, _)| id.clone())
                        .collect();
                    for id in pending {
                        self.statuses.remove(&id);
                        self.set_row_text(&id, COL_STATUS, "");
                    }
                    // Une mise à jour encore « en cours » à ce stade a été interrompue (erreur
                    // interne) : on ne la laisse pas affichée comme toujours active.
                    let running: Vec<String> = self
                        .statuses
                        .iter()
                        .filter(|(_, s)| **s == Status::Running)
                        .map(|(id, _)| id.clone())
                        .collect();
                    for id in running {
                        self.set_status(&id, Status::Failed("interrompue".into()));
                    }
                    let ok = self.statuses.values().filter(|s| s.is_done()).count();
                    let reboot = self.statuses.values().any(|s| *s == Status::RebootRequired);
                    let ko = self
                        .statuses
                        .values()
                        .filter(|s| matches!(s, Status::Failed(_)))
                        .count();
                    self.append_log(&format!("Terminé : {ok} réussie(s), {ko} en échec."));
                    if reboot {
                        self.append_log(
                            "Un redémarrage est nécessaire pour terminer l'installation des mises à jour Windows.",
                        );
                    }
                    if !self.is_visible() {
                        let restart = if reboot { " Redémarrage nécessaire." } else { "" };
                        tray::notify(
                            self.hwnd,
                            APP_NAME,
                            &format!("Mises à jour terminées : {ok} réussie(s), {ko} en échec.{restart}"),
                        );
                    } else if reboot {
                        // Traité hors de `with_app` : la boîte de dialogue fait tourner une boucle de messages.
                        unsafe { PostMessageW(self.hwnd, WM_APP_REBOOT, 0, 0) };
                    }
                    if self.refresh_pending {
                        self.refresh();
                    }
                }
            }
            self.update_controls();
        }
    }

    fn matches_filter(&self, p: &Package) -> bool {
        let f = self.filter.to_lowercase();
        let kb = match &p.kind {
            Kind::WindowsUpdate { kb, .. } => kb.to_lowercase(),
            Kind::Winget => String::new(),
        };
        f.is_empty() || p.name.to_lowercase().contains(&f) || p.id.to_lowercase().contains(&f) || kb.contains(&f)
    }

    /// Reconstruit la liste à partir des paquets et du filtre courant.
    fn populate_list(&mut self) {
        self.visible = (0..self.packages.len())
            .filter(|&i| self.matches_filter(&self.packages[i]))
            .collect();
        let list = self.c.list;
        unsafe {
            SendMessageW(list, WM_SETREDRAW, 0, 0);
            SendMessageW(list, LVM_DELETEALLITEMS, 0, 0);
            for (row, &i) in self.visible.iter().enumerate() {
                let p = &self.packages[i];
                let name = wide(&p.name);
                let item = LVITEMW {
                    mask: LVIF_TEXT,
                    iItem: row as i32,
                    pszText: name.as_ptr() as *mut u16,
                    ..zeroed()
                };
                SendMessageW(list, LVM_INSERTITEMW, 0, &item as *const _ as LPARAM);
                let [id, version, available, source] = columns(p);
                let status = self.statuses.get(&p.key).map(Status::text).unwrap_or_default();
                for (col, text) in [(1, &id), (2, &version), (3, &available), (4, &source), (5, &status)] {
                    set_cell(list, row, col, text);
                }
            }
            for col in 0..COLUMNS.len() as i32 - 1 {
                SendMessageW(
                    list,
                    LVM_SETCOLUMNWIDTH,
                    col as WPARAM,
                    LVSCW_AUTOSIZE_USEHEADER as LPARAM,
                );
            }
        }
        self.fit_status_column();
        self.apply_checks();
        unsafe {
            SendMessageW(list, WM_SETREDRAW, 1, 0);
            InvalidateRect(list, null(), 1);
        }
        self.update_controls();
    }

    /// Synchronise les cases à cocher de la liste avec `selected`.
    fn apply_checks(&self) {
        for (row, &i) in self.visible.iter().enumerate() {
            let checked = self.selected.contains(&self.packages[i].key);
            let item = LVITEMW {
                stateMask: LVIS_STATEIMAGEMASK,
                state: if checked { 2 << 12 } else { 1 << 12 },
                ..unsafe { zeroed() }
            };
            unsafe { SendMessageW(self.c.list, LVM_SETITEMSTATE, row, &item as *const _ as LPARAM) };
        }
    }

    /// Ligne de la liste affichant la mise à jour de clé `key`.
    fn row_of(&self, key: &str) -> Option<usize> {
        self.visible.iter().position(|&i| self.packages[i].key == key)
    }

    fn set_row_text(&self, id: &str, col: i32, text: &str) {
        if let Some(row) = self.row_of(id) {
            set_cell(self.c.list, row, col, text);
        }
    }

    fn set_status(&mut self, id: &str, status: Status) {
        self.set_row_text(id, COL_STATUS, &status.text());
        self.statuses.insert(id.to_string(), status);
    }

    fn append_log(&self, line: &str) {
        unsafe {
            if GetWindowTextLengthW(self.c.log) > LOG_MAX_CHARS {
                set_text(self.c.log, "");
            }
            let len = GetWindowTextLengthW(self.c.log) as WPARAM;
            SendMessageW(self.c.log, EM_SETSEL, len, len as LPARAM);
            let text = wide(&format!("{line}\r\n"));
            SendMessageW(self.c.log, EM_REPLACESEL, 0, text.as_ptr() as LPARAM);
        }
    }

    /// Met à jour les libellés et l'état activé/désactivé des contrôles.
    fn update_controls(&self) {
        let busy = self.loading || self.upgrading;
        let n = self.selected.len();
        enable(self.c.refresh, !busy);
        enable(self.c.select_all, !self.upgrading);
        enable(self.c.select_none, !self.upgrading);
        enable(self.c.elevate, !self.upgrading);
        if self.upgrading {
            let stopping = self.cancel.load(Ordering::SeqCst);
            set_text(self.c.upgrade, if stopping { "Arrêt en cours…" } else { "Arrêter" });
            enable(self.c.upgrade, !stopping);
        } else {
            set_text(self.c.upgrade, &format!("Mettre à jour ({n})"));
            enable(self.c.upgrade, n > 0 && !self.loading);
        }

        let status = if self.loading {
            "Recherche des mises à jour disponibles…".to_string()
        } else if self.packages.is_empty() {
            self.load_message
                .clone()
                .unwrap_or_else(|| "Aucune mise à jour disponible. ✔".into())
        } else {
            format!(
                "{} mise(s) à jour disponible(s) — {} sélectionnée(s)",
                self.packages.len(),
                n
            )
        };
        set_text(self.c.status, &status);

        let tip = if self.upgrading {
            "Mises à jour en cours…".to_string()
        } else if self.loading {
            "Recherche des mises à jour…".to_string()
        } else if self.packages.is_empty() {
            "Aucune mise à jour disponible".to_string()
        } else {
            format!("{} mise(s) à jour disponible(s)", self.packages.len())
        };
        tray::set_tip(self.hwnd, &format!("{APP_NAME} — {tip}"));
    }

    fn is_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    fn on_command(&mut self, id: i32, code: u32) {
        match (id, code) {
            (ID_REFRESH, BN_CLICKED) => self.refresh(),
            (ID_FILTER, EN_CHANGE) => {
                self.filter = get_text(self.c.filter).trim().to_string();
                self.populate_list();
            }
            (ID_SELECT_ALL, BN_CLICKED) => {
                let mut skipped = 0;
                for &i in &self.visible {
                    let p = &self.packages[i];
                    if self.statuses.get(&p.key).is_some_and(Status::is_done) {
                        continue;
                    }
                    if needs_explicit_choice(p) {
                        skipped += 1;
                    } else {
                        self.selected.insert(p.key.clone());
                    }
                }
                if skipped > 0 {
                    self.append_log(&format!(
                        "{skipped} mise(s) à jour explicite(s) ou facultative(s) non sélectionnée(s) : \
                         cochez-les une à une pour les installer."
                    ));
                }
                self.apply_checks();
                self.update_controls();
            }
            (ID_SELECT_NONE, BN_CLICKED) => {
                self.selected.clear();
                self.apply_checks();
                self.update_controls();
            }
            (ID_UPGRADE, BN_CLICKED) => {
                if self.upgrading {
                    self.cancel.store(true, Ordering::SeqCst);
                    self.update_controls();
                } else {
                    self.start_upgrade();
                }
            }
            _ => {}
        }
    }

    unsafe fn on_notify(&mut self, ptr: *mut NMHDR) -> Option<LRESULT> {
        let hdr = unsafe { &*ptr };
        if hdr.idFrom != ID_LIST as usize {
            return None;
        }
        match hdr.code {
            LVN_ITEMCHANGING => {
                let nm = unsafe { &*(ptr as *const NMLISTVIEW) };
                // Pas de modification de la sélection pendant les mises à jour.
                Some((self.upgrading && check_changed(nm)) as LRESULT)
            }
            LVN_ITEMCHANGED => {
                let nm = unsafe { &*(ptr as *const NMLISTVIEW) };
                if check_changed(nm)
                    && let Some(&i) = self.visible.get(nm.iItem as usize)
                {
                    let id = self.packages[i].key.clone();
                    if (nm.uNewState & LVIS_STATEIMAGEMASK) >> 12 == 2 {
                        self.selected.insert(id);
                    } else {
                        self.selected.remove(&id);
                    }
                    self.update_controls();
                }
                Some(0)
            }
            NM_CUSTOMDRAW => {
                let cd = unsafe { &mut *(ptr as *mut NMLVCUSTOMDRAW) };
                Some(self.custom_draw(cd))
            }
            _ => None,
        }
    }

    /// Colore la colonne « Disponible » et la colonne « Statut ».
    fn custom_draw(&self, cd: &mut NMLVCUSTOMDRAW) -> LRESULT {
        match cd.nmcd.dwDrawStage {
            CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW as LRESULT,
            CDDS_ITEMPREPAINT => CDRF_NOTIFYSUBITEMDRAW as LRESULT,
            stage if stage == CDDS_ITEMPREPAINT | CDDS_SUBITEM => {
                let row = cd.nmcd.dwItemSpec;
                let default = self.theme.text;
                cd.clrText = match cd.iSubItem {
                    COL_AVAILABLE => self.theme.accent,
                    COL_STATUS => self
                        .visible
                        .get(row)
                        .and_then(|&i| self.statuses.get(&self.packages[i].key))
                        .map_or(default, |s| s.color(&self.theme)),
                    _ => default,
                };
                CDRF_NEWFONT as LRESULT
            }
            _ => CDRF_DODEFAULT as LRESULT,
        }
    }

    fn set_dpi(&mut self, dpi: u32) {
        self.dpi = dpi;
        self.apply_fonts();
        for col in 0..COLUMNS.len() as i32 - 1 {
            unsafe {
                SendMessageW(
                    self.c.list,
                    LVM_SETCOLUMNWIDTH,
                    col as WPARAM,
                    LVSCW_AUTOSIZE_USEHEADER as LPARAM,
                )
            };
        }
    }
}

fn check_changed(nm: &NMLISTVIEW) -> bool {
    nm.uChanged & LVIF_STATE != 0 && (nm.uNewState ^ nm.uOldState) & LVIS_STATEIMAGEMASK != 0
}

fn set_cell(list: HWND, row: usize, col: i32, text: &str) {
    let text = wide(text);
    let item = LVITEMW {
        iSubItem: col,
        pszText: text.as_ptr() as *mut u16,
        ..unsafe { zeroed() }
    };
    unsafe { SendMessageW(list, LVM_SETITEMTEXTW, row, &item as *const _ as LPARAM) };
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

/// Nom du mutex qui garantit une seule instance par session Windows.
const INSTANCE_MUTEX: &str = r"Local\WingetUpgraded-Instance";

/// Verrou d'instance unique, libéré à la fermeture de l'application.
///
/// `FindWindowW` seul ne suffit pas : deux lancements rapprochés ne trouvent ni l'un ni l'autre
/// de fenêtre (elle n'est pas encore créée) et démarraient tous les deux.
pub struct InstanceLock(Option<std::os::windows::io::OwnedHandle>);

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Some(mutex) = &self.0 {
            use std::os::windows::io::AsRawHandle;
            unsafe { windows_sys::Win32::System::Threading::ReleaseMutex(mutex.as_raw_handle()) };
        }
    }
}

/// Prend le verrou d'instance unique, en attendant au plus `wait_ms` millisecondes.
/// Renvoie `None` si une autre instance le détient.
pub fn acquire_instance(wait_ms: u32) -> Option<InstanceLock> {
    acquire_named(INSTANCE_MUTEX, wait_ms)
}

fn acquire_named(name: &str, wait_ms: u32) -> Option<InstanceLock> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};

    let name = wide(name);
    unsafe {
        let handle = CreateMutexW(null(), 0, name.as_ptr());
        if handle.is_null() {
            // Accès refusé : le mutex a été créé par une instance administrateur, qui tourne donc.
            // Autre erreur : on ne bloque pas le démarrage pour autant.
            return (GetLastError() != ERROR_ACCESS_DENIED).then_some(InstanceLock(None));
        }
        let mutex = OwnedHandle::from_raw_handle(handle);
        // WAIT_ABANDONED : l'instance précédente s'est arrêtée sans le libérer ; il est à nous.
        match WaitForSingleObject(mutex.as_raw_handle(), wait_ms) {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Some(InstanceLock(Some(mutex))),
            _ => None,
        }
    }
}

/// Une autre instance détient le verrou : affiche sa fenêtre. Elle peut être en train de
/// démarrer, on lui laisse donc quelques secondes pour créer sa fenêtre.
pub fn show_existing_instance() {
    for _ in 0..50 {
        if activate_existing() {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(100));
    }
    message_box(
        null_mut(),
        "Winget Upgraded est déjà en cours d'exécution.",
        MB_ICONINFORMATION | MB_OK,
    );
}

/// Si une instance tourne déjà, lui demande d'afficher sa fenêtre et renvoie `true`.
pub fn activate_existing() -> bool {
    let class = wide(CLASS_NAME);
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), null());
        if hwnd.is_null() {
            return false;
        }
        PostMessageW(hwnd, WM_APP_SHOW, 0, 0);
    }
    true
}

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
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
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

    fn package(explicit: bool, kind: Kind) -> Package {
        Package {
            key: "i".into(),
            name: "n".into(),
            id: "i".into(),
            version: String::new(),
            available: String::new(),
            source: String::new(),
            explicit,
            kind,
        }
    }

    #[test]
    fn select_all_skips_explicit_and_optional() {
        let wu = |optional, driver| Kind::WindowsUpdate {
            kb: String::new(),
            optional,
            driver,
        };
        assert!(!needs_explicit_choice(&package(false, Kind::Winget)));
        assert!(needs_explicit_choice(&package(true, Kind::Winget)));
        assert!(!needs_explicit_choice(&package(false, wu(false, false))));
        // Pilote proposé d'office par Windows : sélectionné.
        assert!(!needs_explicit_choice(&package(false, wu(false, true))));
        assert!(needs_explicit_choice(&package(false, wu(true, false))));
        assert!(needs_explicit_choice(&package(false, wu(true, true))));
    }

    /// Le verrou n'est accordé qu'à une instance à la fois, puis de nouveau une fois libéré.
    /// (Chaque essai a lieu dans son propre thread : un mutex est réentrant pour son détenteur.)
    #[test]
    fn instance_lock_is_exclusive() {
        let name = format!(r"Local\WingetUpgraded-TestLock-{}", std::process::id());
        let try_lock = |wait_ms| {
            let name = name.clone();
            thread::spawn(move || acquire_named(&name, wait_ms).is_some())
                .join()
                .unwrap()
        };
        let first = acquire_named(&name, 0).expect("premier verrou");
        assert!(!try_lock(0), "une seconde instance ne doit pas obtenir le verrou");
        drop(first);
        assert!(try_lock(0), "le verrou doit être de nouveau libre");

        // Avec attente (`--replace`) : obtenu dès que l'instance précédente le libère.
        let first = acquire_named(&name, 0).unwrap();
        let waiter = {
            let name = name.clone();
            thread::spawn(move || acquire_named(&name, 5_000).is_some())
        };
        thread::sleep(std::time::Duration::from_millis(300));
        drop(first);
        assert!(waiter.join().unwrap());
    }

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
