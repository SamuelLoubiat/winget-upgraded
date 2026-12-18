//! Petits utilitaires communs pour appeler les API Windows.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

/// Chaîne UTF-16 terminée par un zéro, comme l'attendent les API Windows (`PCWSTR`).
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Tampon UTF-16 rempli par une API Windows (terminé par un zéro ou non) vers un chemin.
pub fn from_wide(buf: &[u16]) -> PathBuf {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    PathBuf::from(OsString::from_wide(&buf[..len]))
}

/// Empêche un programme console lancé par l'application (qui n'a pas de console) d'ouvrir une
/// fenêtre noire.
pub fn hide_console(cmd: &mut Command) -> &mut Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_round_trip() {
        let w = wide("Mise à jour €");
        assert_eq!(w.last(), Some(&0));
        assert_eq!(from_wide(&w), PathBuf::from("Mise à jour €"));
        // Sans zéro final : tout le tampon est pris.
        assert_eq!(from_wide(&w[..w.len() - 1]), PathBuf::from("Mise à jour €"));
    }
}
