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

    // L'application tourne en arrière-plan : si elle est déjà lancée, on affiche simplement
    // sa fenêtre au lieu d'en démarrer une seconde.
    if !has_arg(ui::REPLACE_ARG) && ui::activate_existing() {
        return;
    }

    // On demande les droits administrateur une seule fois au démarrage, pour que les
    // installateurs lancés ensuite par winget n'affichent plus de demande UAC chacun.
    let elevated = elevation::is_elevated();
    if !elevated && !has_arg(elevation::NO_ELEVATE_ARG) && elevation::relaunch_elevated(&[]).is_ok()
    {
        return;
    }

    // Refus de l'UAC ou échec : on continue sans droits, l'interface le signale.

    // Sans `--show`, seule l'icône de la zone de notification apparaît.
    if let Err(e) = ui::run(elevated, has_arg(ui::SHOW_ARG)) {
        // Sans console, une erreur au démarrage doit être affichée dans une boîte de dialogue.
        let wide = |s: &str| {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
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
