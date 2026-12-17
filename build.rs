//! Intègre un manifeste Windows : contrôles communs v6 (style visuel moderne)
//! et prise en charge du DPI par écran ; ainsi que l'icône de l'application.

use embed_manifest::{embed_manifest, new_manifest};

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest(new_manifest("WingetUpgraded")).expect("impossible d'intégrer le manifeste");
        embed_resource::compile("assets/app.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("impossible d'intégrer l'icône");
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/logo.ico");
}
