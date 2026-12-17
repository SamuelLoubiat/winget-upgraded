//! Intègre un manifeste Windows : contrôles communs v6 (style visuel moderne)
//! et prise en charge du DPI par écran ; ainsi que l'icône de l'application.
//! Restreint aussi la recherche des DLL importées au dossier System32.

use embed_manifest::{embed_manifest, new_manifest};

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest(new_manifest("WingetUpgraded")).expect("impossible d'intégrer le manifeste");
        embed_resource::compile("assets/app.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("impossible d'intégrer l'icône");

        // L'application demande les droits administrateur. Par défaut, Windows cherche les DLL
        // qu'elle importe (dwmapi.dll, uxtheme.dll…) d'abord dans son propre dossier, souvent
        // Téléchargements : une DLL piégée posée là serait chargée avec les droits admin.
        // 0x800 = LOAD_LIBRARY_SEARCH_SYSTEM32 : ces DLL ne sont cherchées que dans System32.
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/logo.ico");
}
