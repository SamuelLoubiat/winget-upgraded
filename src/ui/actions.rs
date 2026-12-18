//! Actions : recherche des mises à jour, installation, messages des threads de travail et
//! commandes de l'utilisateur.

use super::*;

impl App {
    pub(super) fn post(&self) -> impl Fn(Msg) + Send + 'static {
        let tx = self.tx.clone();
        let hwnd = self.hwnd as usize;
        move |msg| {
            if tx.send(msg).is_ok() {
                unsafe { PostMessageW(hwnd as HWND, WM_APP_MSG, 0, 0) };
            }
        }
    }

    /// Relance la recherche des mises à jour en arrière-plan.
    pub(super) fn refresh(&mut self) {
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
    pub(super) fn start_upgrade(&mut self) {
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

    pub(super) fn process_messages(&mut self) {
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

    pub(super) fn matches_filter(&self, p: &Package) -> bool {
        let f = self.filter.to_lowercase();
        let kb = match &p.kind {
            Kind::WindowsUpdate { kb, .. } => kb.to_lowercase(),
            Kind::Winget => String::new(),
        };
        f.is_empty() || p.name.to_lowercase().contains(&f) || p.id.to_lowercase().contains(&f) || kb.contains(&f)
    }

    pub(super) fn on_command(&mut self, id: i32, code: u32) {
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

    pub(super) unsafe fn on_notify(&mut self, ptr: *mut NMHDR) -> Option<LRESULT> {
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
}
