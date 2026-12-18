//! Affichage : création des contrôles, thème, polices, disposition, liste et journal.

use super::*;

impl App {
    pub(super) fn create(hwnd: HWND, elevated: bool) -> Self {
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
    pub(super) fn apply_theme(&mut self) {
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
    pub(super) fn control_colors(&self, ctrl: HWND) -> (COLORREF, COLORREF, HBRUSH) {
        let t = &self.theme;
        if ctrl == self.c.log || ctrl == self.c.filter {
            (t.text, t.field_bg, t.field_brush)
        } else if ctrl == self.c.banner {
            (t.warning, t.bg, t.bg_brush)
        } else {
            (t.text, t.bg, t.bg_brush)
        }
    }

    pub(super) fn scale(&self, v: i32) -> i32 {
        v * self.dpi as i32 / 96
    }

    /// (Re)crée les polices pour le DPI courant et les applique aux contrôles.
    pub(super) fn apply_fonts(&mut self) {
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

    pub(super) fn layout(&self) {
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
    pub(super) fn fit_status_column(&self) {
        unsafe {
            SendMessageW(
                self.c.list,
                LVM_SETCOLUMNWIDTH,
                COL_STATUS as WPARAM,
                LVSCW_AUTOSIZE_USEHEADER as LPARAM,
            )
        };
    }

    /// Reconstruit la liste à partir des paquets et du filtre courant.
    pub(super) fn populate_list(&mut self) {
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
    pub(super) fn apply_checks(&self) {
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
    pub(super) fn row_of(&self, key: &str) -> Option<usize> {
        self.visible.iter().position(|&i| self.packages[i].key == key)
    }

    pub(super) fn set_row_text(&self, id: &str, col: i32, text: &str) {
        if let Some(row) = self.row_of(id) {
            set_cell(self.c.list, row, col, text);
        }
    }

    pub(super) fn set_status(&mut self, id: &str, status: Status) {
        self.set_row_text(id, COL_STATUS, &status.text());
        self.statuses.insert(id.to_string(), status);
    }

    pub(super) fn append_log(&self, line: &str) {
        unsafe {
            if GetWindowTextLengthW(self.c.log) > LOG_MAX_CHARS {
                set_text(self.c.log, "");
            }
            let len = GetWindowTextLengthW(self.c.log) as WPARAM;
            SendMessageW(self.c.log, EM_SETSEL, len, len as LPARAM);
            let text = wide(format!("{line}\r\n"));
            SendMessageW(self.c.log, EM_REPLACESEL, 0, text.as_ptr() as LPARAM);
        }
    }

    /// Met à jour les libellés et l'état activé/désactivé des contrôles.
    pub(super) fn update_controls(&self) {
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

    pub(super) fn is_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    /// Colore la colonne « Disponible » et la colonne « Statut ».
    pub(super) fn custom_draw(&self, cd: &mut NMLVCUSTOMDRAW) -> LRESULT {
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

    pub(super) fn set_dpi(&mut self, dpi: u32) {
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
