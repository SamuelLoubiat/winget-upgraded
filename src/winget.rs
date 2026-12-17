//! Interaction avec `winget` : récupération des mises à jour disponibles et exécution des mises à jour.

use std::io::{BufReader, Read};
use std::process::{Command, Stdio};

use unicode_width::UnicodeWidthChar;

/// Origine d'une mise à jour.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Winget,
    /// Mise à jour de Windows ; `id` est alors l'identifiant (GUID) Windows Update.
    WindowsUpdate {
        /// Article(s) de la base de connaissances (« KB5034441 »), vide pour la plupart des pilotes.
        kb: String,
        /// Mise à jour facultative (proposée mais pas installée automatiquement par Windows).
        optional: bool,
        driver: bool,
    },
}

/// Un logiciel installé (ou Windows) pour lequel une mise à jour est disponible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub id: String,
    pub version: String,
    pub available: String,
    pub source: String,
    /// `true` si winget exige un ciblage explicite pour ce paquet (épinglé, etc.).
    pub explicit: bool,
    pub kind: Kind,
}

/// Crée une commande `winget` qui n'ouvre pas de fenêtre console.
fn winget_command() -> Command {
    let mut cmd = Command::new("winget");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Lance `winget upgrade` et retourne la liste des paquets pouvant être mis à jour.
pub fn list_upgrades() -> Result<Vec<Package>, String> {
    let output = winget_command()
        .args([
            "upgrade",
            "--include-unknown",
            "--accept-source-agreements",
            "--disable-interactivity",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Impossible de lancer winget : {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let packages = parse_upgrade_output(&stdout);

    // Sans tableau et avec un code d'erreur, on remonte le message de winget
    // (qui peut aussi simplement indiquer qu'aucune mise à jour n'est disponible).
    if packages.is_empty() && !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if let Some(msg) = last_meaningful_line(&stdout).or_else(|| last_meaningful_line(&stderr)) {
            return Err(msg);
        }
    }
    Ok(packages)
}

fn last_meaningful_line(text: &str) -> Option<String> {
    clean_lines(text)
        .into_iter()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
}

/// Découpe la sortie en lignes en gérant les `\r` utilisés par winget pour ses animations :
/// seule la dernière partie de chaque ligne (ce qui reste affiché) est conservée.
fn clean_lines(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| {
            let line = line.trim_end_matches('\r');
            line.rsplit('\r').next().unwrap_or(line).to_string()
        })
        .collect()
}

fn is_separator(line: &str) -> bool {
    let line = line.trim();
    line.len() >= 10 && line.chars().all(|c| c == '-')
}

/// Positions (en largeur d'affichage) du début de chaque colonne de l'en-tête.
fn column_starts(header: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut pos = 0;
    let mut prev_space = true;
    for c in header.chars() {
        let is_space = c.is_whitespace();
        if !is_space && prev_space {
            starts.push(pos);
        }
        prev_space = is_space;
        pos += c.width().unwrap_or(0);
    }
    starts
}

/// Découpe une ligne du tableau selon les positions de colonnes.
///
/// Retourne `None` si la ligne n'est pas alignée sur les colonnes (un mot chevauche le début
/// d'une colonne), ce qui permet d'ignorer le texte libre qui suit le tableau.
fn split_row(row: &str, starts: &[usize]) -> Option<Vec<String>> {
    let mut cells = vec![String::new(); starts.len()];
    let mut pos = 0;
    let mut prev: Option<char> = None;
    for c in row.chars() {
        let col = starts.iter().rposition(|&s| s <= pos).unwrap_or(0);
        if col > 0 && pos == starts[col] && prev.is_some_and(|p| !p.is_whitespace()) {
            return None;
        }
        cells[col].push(c);
        pos += c.width().unwrap_or(0);
        prev = Some(c);
    }
    Some(cells.into_iter().map(|c| c.trim().to_string()).collect())
}

/// Analyse la sortie texte de `winget upgrade`.
///
/// La sortie est localisée, on ne se fie donc pas aux noms de colonnes mais à leur position :
/// chaque tableau est un en-tête suivi d'une ligne de tirets, puis d'une ligne par paquet.
/// Les colonnes sont, dans l'ordre : Nom, ID, Version, Disponible, Source (optionnelle).
pub fn parse_upgrade_output(text: &str) -> Vec<Package> {
    let lines = clean_lines(text);
    let mut packages = Vec::new();
    let mut table_index = 0;

    let mut i = 1;
    while i < lines.len() {
        if !is_separator(&lines[i]) {
            i += 1;
            continue;
        }
        let starts = column_starts(&lines[i - 1]);
        i += 1;
        if starts.len() >= 4 {
            while i < lines.len() && !lines[i].trim().is_empty() && !is_separator(&lines[i]) {
                // Une ligne non alignée ou incomplète (ex. « 33 mises à niveau disponibles. »)
                // termine le tableau.
                let Some(cells) = split_row(&lines[i], &starts) else {
                    break;
                };
                let id = cells[1].clone();
                if id.is_empty() || id.contains(' ') || cells[3].is_empty() {
                    break;
                }
                packages.push(Package {
                    name: cells[0].clone(),
                    id,
                    version: cells[2].clone(),
                    available: cells[3].clone(),
                    source: cells.get(4).cloned().unwrap_or_default(),
                    explicit: table_index > 0,
                    kind: Kind::Winget,
                });
                i += 1;
            }
            table_index += 1;
        }
    }
    packages
}

/// Code winget : action interdite en administrateur sur un paquet installé pour l'utilisateur seul.
const ADMIN_CONTEXT_ACTION_PROHIBITED: u32 = 0x8A15_007D;

/// Met à jour un paquet. Chaque ligne de sortie de winget est transmise à `on_line`.
///
/// Si winget refuse la mise à jour parce que l'application tourne en administrateur alors que le
/// paquet est installé pour l'utilisateur seul, on retente automatiquement sans droits admin.
pub fn upgrade_package(pkg: &Package, mut on_line: impl FnMut(String)) -> Result<(), String> {
    let mut args: Vec<String> = [
        "upgrade",
        "--id",
        &pkg.id,
        "--exact",
        "--silent",
        "--include-unknown",
        "--accept-package-agreements",
        "--accept-source-agreements",
        "--disable-interactivity",
    ]
    .map(String::from)
    .into();
    if !pkg.source.is_empty() {
        args.extend(["--source".to_string(), pkg.source.clone()]);
    }

    let mut code = run_winget(&args, &mut on_line)?;
    if code == ADMIN_CONTEXT_ACTION_PROHIBITED && crate::elevation::is_elevated() {
        on_line("Paquet installé pour l'utilisateur seul : nouvel essai sans droits administrateur…".into());
        code = run_winget_unelevated(&args, &mut on_line)?;
    }
    if code == 0 {
        Ok(())
    } else {
        Err(format!("Échec (code 0x{code:08X})"))
    }
}

/// Lance winget avec les droits de l'application et retourne son code de sortie.
fn run_winget(args: &[String], on_line: &mut dyn FnMut(String)) -> Result<u32, String> {
    let mut child = winget_command()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Impossible de lancer winget : {e}"))?;

    stream_lines(child.stdout.take().expect("stdout capturé"), on_line)?;

    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    for line in stderr.lines() {
        if is_displayable(line.trim()) {
            on_line(line.trim().to_string());
        }
    }

    let status = child.wait().map_err(|e| e.to_string())?;
    Ok(status.code().unwrap_or(-1) as u32)
}

/// Lance winget sans droits administrateur (depuis une application élevée) et retourne son code
/// de sortie. stdout et stderr sont regroupés dans le même tube.
fn run_winget_unelevated(args: &[String], on_line: &mut dyn FnMut(String)) -> Result<u32, String> {
    let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    let nul = std::fs::File::open("NUL").map_err(|e| e.to_string())?;
    let command_line = std::iter::once(winget_path())
        .chain(args.iter().cloned())
        .map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a })
        .collect::<Vec<_>>()
        .join(" ");

    let child = crate::elevation::spawn_unelevated(&command_line, &nul, &writer)
        .map_err(|e| format!("Impossible de relancer winget sans droits administrateur : {e}"))?;
    // Nos copies des extrémités doivent être fermées pour que la lecture se termine avec winget.
    drop(writer);
    drop(nul);

    stream_lines(reader, on_line)?;
    child.wait()
}

/// Chemin complet de winget (alias d'exécution d'application), à défaut son simple nom.
fn winget_path() -> String {
    std::env::var_os("LOCALAPPDATA")
        .map(|d| std::path::Path::new(&d).join(r"Microsoft\WindowsApps\winget.exe"))
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "winget.exe".into())
}

/// Lit la sortie de winget en continu et transmet chaque ligne affichable à `on_line` ;
/// winget sépare ses barres de progression par des `\r`.
pub(crate) fn stream_lines(reader: impl Read, on_line: &mut dyn FnMut(String)) -> Result<(), String> {
    let mut reader = BufReader::new(reader);
    let mut buf = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    let mut emit = |bytes: &[u8]| {
        let line = String::from_utf8_lossy(bytes).trim().to_string();
        if is_displayable(&line) {
            on_line(line);
        }
    };
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if b == b'\n' || b == b'\r' {
                emit(&pending);
                pending.clear();
            } else {
                pending.push(b);
            }
        }
    }
    emit(&pending);
    Ok(())
}

/// Filtre les lignes d'animation (spinner `-\|/`) et les barres de progression.
fn is_displayable(line: &str) -> bool {
    !line.is_empty()
        && !line.chars().all(|c| matches!(c, '-' | '\\' | '|' | '/' | ' '))
        && !line.contains('█')
        && !line.contains('▒')
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\r   - \r   \\ \rNom                     ID                 Version  Disponible Source\r\n\
---------------------------------------------------------------------------\r\n\
7-Zip 26.01 (x64)       7zip.7zip          26.01    26.06      winget\r\n\
Roblox Player for samul Roblox.Roblox      Unknown  0.747      winget\r\n\
Visual C++ (x64) - 14.5 Microsoft.VCRedist < 14.0   14.52      winget\r\n\
3 mises à niveau disponibles.\r\n\
\r\n\
Les packages suivants ont une mise à niveau disponible, mais nécessitent un ciblage explicite :\r\n\
Nom     ID              Version  Disponible Source\r\n\
--------------------------------------------------\r\n\
Discord Discord.Discord 1.0.9270 1.0.9271   winget\r\n";

    #[test]
    fn parses_both_tables() {
        let pkgs = parse_upgrade_output(SAMPLE);
        assert_eq!(pkgs.len(), 4);
        assert_eq!(pkgs[0].name, "7-Zip 26.01 (x64)");
        assert_eq!(pkgs[0].id, "7zip.7zip");
        assert_eq!(pkgs[0].version, "26.01");
        assert_eq!(pkgs[0].available, "26.06");
        assert_eq!(pkgs[0].source, "winget");
        assert!(!pkgs[0].explicit);
        assert_eq!(pkgs[2].version, "< 14.0");
        assert_eq!(pkgs[3].id, "Discord.Discord");
        assert!(pkgs[3].explicit);
    }

    #[test]
    fn empty_output() {
        assert!(parse_upgrade_output("Aucun package installé ne correspond.\r\n").is_empty());
    }

    /// Test sur la machine réelle : `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_winget() {
        let pkgs = list_upgrades().expect("winget upgrade");
        for p in &pkgs {
            println!("{p:?}");
        }
        assert!(pkgs.iter().all(|p| !p.id.is_empty() && !p.available.is_empty()));
    }
}
