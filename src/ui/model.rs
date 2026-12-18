//! Ce que l'interface sait d'une mise à jour, indépendamment de Win32 : son statut, le texte
//! de ses colonnes et si « Tout sélectionner » la coche.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Status {
    Pending,
    Running,
    Success,
    /// Installée, mais Windows doit redémarrer pour la terminer.
    RebootRequired,
    Failed(String),
}

impl Status {
    pub(super) fn text(&self) -> String {
        match self {
            Status::Pending => "En attente".into(),
            Status::Running => "En cours…".into(),
            Status::Success => "✔ À jour".into(),
            Status::RebootRequired => "✔ Installée — redémarrage requis".into(),
            Status::Failed(e) => format!("✖ {e}"),
        }
    }

    pub(super) fn color(&self, theme: &Theme) -> COLORREF {
        match self {
            Status::Pending => theme.muted,
            Status::Running => theme.accent,
            Status::Success => theme.success,
            Status::RebootRequired => theme.warning,
            Status::Failed(_) => theme.error,
        }
    }

    /// La mise à jour a été appliquée (avec ou sans redémarrage).
    pub(super) fn is_done(&self) -> bool {
        matches!(self, Status::Success | Status::RebootRequired)
    }
}

/// Mise à jour que « Tout sélectionner » ne coche pas : elle doit être choisie une à une.
///
/// - paquet winget « explicite » : épinglé par l'utilisateur, ou que son éditeur réserve aux
///   mises à jour ciblées ; `winget upgrade --all` l'ignore aussi ;
/// - mise à jour Windows facultative (souvent un pilote) : Windows ne l'installe pas de
///   lui-même, car elle présente plus de risques.
pub(super) fn needs_explicit_choice(p: &Package) -> bool {
    match &p.kind {
        Kind::Winget => p.explicit,
        Kind::WindowsUpdate { optional, .. } => *optional,
    }
}

/// Textes des colonnes ID, Version, Disponible et Source d'une mise à jour.
pub(super) fn columns(p: &Package) -> [String; 4] {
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
}
