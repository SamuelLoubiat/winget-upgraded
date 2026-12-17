// Application graphique : jamais de fenêtre console, même en debug (`cargo run`).
#![windows_subsystem = "windows"]

mod elevation;
mod theme;
mod tray;
mod ui;
mod windows_update;
mod winget;

fn main() {
    let has_arg = |name: &str| std::env::args().any(|a| a == name);

    let replace = has_arg(ui::REPLACE_ARG);

    // L'application tourne en arrière-plan : si elle est déjà lancée, on affiche simplement
    // sa fenêtre au lieu d'en démarrer une seconde.
    if !replace && ui::activate_existing() {
        return;
    }

    // Une seule instance à la fois, même pour deux lancements rapprochés. Pris avant l'élévation,
    // le verrou évite aussi une seconde demande UAC. Avec `--replace` (relance en administrateur),
    // l'instance précédente est en train de se fermer : on attend qu'elle libère le verrou.
    let Some(_instance) = ui::acquire_instance(if replace { 10_000 } else { 0 }) else {
        ui::show_existing_instance();
        return;
    };

    // On demande les droits administrateur une seule fois au démarrage, pour que les
    // installateurs lancés ensuite par winget n'affichent plus de demande UAC chacun.
    // La nouvelle instance remplace celle-ci (`--replace`), qui libère le verrou en se fermant.
    let elevated = elevation::is_elevated();
    if !elevated && !has_arg(elevation::NO_ELEVATE_ARG) && elevation::relaunch_elevated(&[ui::REPLACE_ARG]).is_ok() {
        return;
    }

    // Refus de l'UAC ou échec : on continue sans droits, l'interface le signale.

    // Sans `--show`, seule l'icône de la zone de notification apparaît.
    if let Err(e) = ui::run(elevated, has_arg(ui::SHOW_ARG)) {
        // Sans console, une erreur au démarrage doit être affichée dans une boîte de dialogue.
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (text, title) = (wide(&format!("Erreur : {e}")), wide("Winget Upgraded"));
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
            );
        }
        std::process::exit(1);
    }
}
