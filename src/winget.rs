//! Interaction avec `winget` : récupération des mises à jour disponibles et exécution des mises à jour.

use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::ptr::null_mut;

use crate::win::{from_wide, hide_console, wide};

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
    /// Identifiant unique de la mise à jour dans la liste (sélection, statut). winget peut lister
    /// plusieurs fois le même ID (installé pour l'utilisateur et pour tous, ou depuis deux
    /// sources) : la clé y ajoute la source, la version installée et, si tout est identique, un
    /// numéro d'ordre. Pour Windows Update, c'est l'ID (un GUID), déjà unique.
    pub key: String,
    pub name: String,
    pub id: String,
    pub version: String,
    pub available: String,
    pub source: String,
    /// `true` si winget exige un ciblage explicite pour ce paquet (épinglé, etc.).
    pub explicit: bool,
    pub kind: Kind,
}

/// Famille du paquet « App Installer » de Microsoft, qui fournit winget.
const APP_INSTALLER_FAMILY: &str = "Microsoft.DesktopAppInstaller_8wekyb3d8bbwe";

/// Chemin de `winget.exe` à exécuter.
///
/// L'application tourne en administrateur : on ne cherche surtout pas `winget` dans le dossier
/// de l'exécutable, le PATH ou l'alias de `%LOCALAPPDATA%\Microsoft\WindowsApps`, tous modifiables
/// sans droits administrateur. On prend le `winget.exe` du paquet App Installer installé, dans
/// `Program Files\WindowsApps` (protégé). Le chemin n'est pas mis en cache : il change à chaque
/// mise à jour d'App Installer.
/// Sans droits administrateur, rien n'est à protéger : à défaut, on se rabat sur le PATH.
fn winget_exe() -> Result<PathBuf, String> {
    if let Some(exe) = trusted_winget() {
        return Ok(exe);
    }
    if crate::elevation::is_elevated() {
        Err("winget introuvable : le paquet « App Installer » de Microsoft n'est pas installé".into())
    } else {
        Ok(PathBuf::from("winget.exe"))
    }
}

/// `winget.exe` du paquet App Installer, s'il est installé dans `Program Files\WindowsApps`.
fn trusted_winget() -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
    use windows_sys::Win32::Storage::Packaging::Appx::{
        FindPackagesByPackageFamily, PACKAGE_FILTER_HEAD, PACKAGE_INFORMATION_BASIC,
    };

    let family = wide(APP_INSTALLER_FAMILY);
    let filters = PACKAGE_FILTER_HEAD | PACKAGE_INFORMATION_BASIC;
    let (mut count, mut len) = (0u32, 0u32);
    let names: Vec<PathBuf> = unsafe {
        let r = FindPackagesByPackageFamily(
            family.as_ptr(),
            filters,
            &mut count,
            null_mut(),
            &mut len,
            null_mut(),
            null_mut(),
        );
        if r != ERROR_INSUFFICIENT_BUFFER || count == 0 {
            return None;
        }
        let mut names = vec![null_mut(); count as usize];
        let mut buf = vec![0u16; len as usize];
        let r = FindPackagesByPackageFamily(
            family.as_ptr(),
            filters,
            &mut count,
            names.as_mut_ptr(),
            &mut len,
            buf.as_mut_ptr(),
            null_mut(),
        );
        if r != ERROR_SUCCESS {
            return None;
        }
        names
            .iter()
            .take(count as usize)
            .filter_map(|&name| package_path(name))
            .collect()
    };

    // Un paquet enregistré en mode développeur peut se trouver n'importe où : seul le dossier
    // protégé des paquets installés est accepté.
    let root = format!("{}\\windowsapps\\", program_files()?.to_string_lossy().to_lowercase());
    names
        .into_iter()
        .map(|dir| dir.join("winget.exe"))
        .find(|exe| exe.to_string_lossy().to_lowercase().starts_with(&root) && exe.is_file())
}

/// Dossier d'installation d'un paquet, à partir de son nom complet.
unsafe fn package_path(full_name: *const u16) -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
    use windows_sys::Win32::Storage::Packaging::Appx::GetPackagePathByFullName;

    let mut len = 0u32;
    unsafe {
        if GetPackagePathByFullName(full_name, &mut len, null_mut()) != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        if GetPackagePathByFullName(full_name, &mut len, buf.as_mut_ptr()) != ERROR_SUCCESS {
            return None;
        }
        Some(from_wide(&buf))
    }
}

/// `Program Files`, lu dans la configuration de Windows (et non dans les variables
/// d'environnement, que l'utilisateur peut redéfinir).
fn program_files() -> Option<PathBuf> {
    use windows_sys::Win32::UI::Shell::{CSIDL_PROGRAM_FILES, SHGetFolderPathW};

    let mut buf = [0u16; 260];
    let hr = unsafe { SHGetFolderPathW(null_mut(), CSIDL_PROGRAM_FILES as i32, null_mut(), 0, buf.as_mut_ptr()) };
    (hr == 0).then(|| from_wide(&buf))
}

/// Crée une commande `winget` qui n'ouvre pas de fenêtre console.
fn winget_command() -> Result<Command, String> {
    let mut cmd = Command::new(winget_exe()?);
    hide_console(&mut cmd);
    Ok(cmd)
}

/// Codes de sortie de winget qui signifient simplement « rien à mettre à jour ».
const NO_APPLICABLE_UPGRADE: u32 = 0x8A15_002B;
const NO_PACKAGE_FOUND: u32 = 0x8A15_0014;

/// Lance `winget upgrade` et retourne la liste des paquets pouvant être mis à jour.
///
/// Les paquets dont winget ne connaît pas la version installée ne sont pas demandés
/// (pas de `--include-unknown`, comme winget par défaut) : winget ne pouvant jamais les savoir à
/// jour, ils étaient proposés à chaque recherche, même juste après leur mise à jour.
pub fn list_upgrades() -> Result<Vec<Package>, String> {
    let output = winget_command()?
        .args(["upgrade", "--accept-source-agreements", "--disable-interactivity"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Impossible de lancer winget : {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let packages = parse_upgrade_output(&stdout);

    // Sans tableau et avec un code d'erreur, on remonte le message de winget, sauf s'il
    // signifie simplement qu'il n'y a rien à mettre à jour (par exemple quand les seuls paquets
    // concernés sont ceux, masqués, dont la version est inconnue).
    let code = output.status.code().unwrap_or(-1) as u32;
    if packages.is_empty() && !output.status.success() && !matches!(code, NO_APPLICABLE_UPGRADE | NO_PACKAGE_FOUND) {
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
    let mut packages: Vec<Package> = Vec::new();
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
                let (version, source) = (cells[2].clone(), cells.get(4).cloned().unwrap_or_default());
                let base = format!("{id}|{source}|{version}");
                let twins = packages
                    .iter()
                    .filter(|p| p.key == base || p.key.starts_with(&format!("{base}#")))
                    .count();
                packages.push(Package {
                    key: if twins == 0 { base } else { format!("{base}#{twins}") },
                    name: cells[0].clone(),
                    id,
                    version,
                    available: cells[3].clone(),
                    source,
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
    let mut child = winget_command()?
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Impossible de lancer winget : {e}"))?;

    let stderr = read_in_background(child.stderr.take());
    stream_lines(child.stdout.take().expect("stdout capturé"), on_line)?;
    let stderr = stderr.join().unwrap_or_default();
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
    let command_line = std::iter::once(winget_exe()?.to_string_lossy().into_owned())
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

/// Lit tout `reader` (en pratique le stderr d'un processus) dans un thread à part.
///
/// stdout et stderr doivent être lus en même temps : si l'on attendait la fin de stdout pour
/// lire stderr, un processus qui remplit le tube de stderr (quelques Ko) resterait bloqué en
/// écriture, et nous en lecture de stdout, indéfiniment.
pub(crate) fn read_in_background(reader: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut reader) = reader {
            let _ = reader.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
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

    /// Un processus qui écrit beaucoup sur stderr ne doit pas bloquer la lecture de stdout.
    #[test]
    fn large_stderr_does_not_deadlock() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut child = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg("[Console]::Error.Write('x' * 200000); 'fin'")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("powershell");
            let stderr = read_in_background(child.stderr.take());
            let mut lines = Vec::new();
            stream_lines(child.stdout.take().unwrap(), &mut |l| lines.push(l)).unwrap();
            let stderr = stderr.join().unwrap();
            child.wait().unwrap();
            let _ = tx.send((lines, stderr.len()));
        });
        let (lines, stderr_len) = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("interblocage : la lecture ne s'est pas terminée");
        assert_eq!(lines, ["fin"]);
        assert!(stderr_len >= 200_000);
    }

    /// La ligne finale sur les versions inconnues (sans `--include-unknown`) n'est pas un paquet.
    #[test]
    fn ignores_unknown_version_notice() {
        let out = "Nom   ID           Version Disponible Source\r\n\
                   --------------------------------------------\r\n\
                   uv    astral-sh.uv 0.13.14 0.13.17    winget\r\n\
                   1 mises à niveau disponibles.\r\n\
                   1 package(s) a(ont) des numéros de version qui ne peuvent pas être déterminés. \
                   Utilisez --include-unknown pour afficher tous les résultats.\r\n";
        let pkgs = parse_upgrade_output(out);
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].id, "astral-sh.uv");
    }

    /// Un même ID listé deux fois donne deux lignes distinctes (clés différentes).
    #[test]
    fn duplicate_ids_get_distinct_keys() {
        let out = "Nom  ID         Version Disponible Source\r\n\
                   -----------------------------------------\r\n\
                   App  Vendor.App 1.0     2.0        winget\r\n\
                   App  Vendor.App 1.5     2.0        winget\r\n\
                   App  Vendor.App 1.0     2.0        winget\r\n\
                   App  Vendor.App 1.0     2.0        msstore\r\n";
        let keys: Vec<String> = parse_upgrade_output(out).into_iter().map(|p| p.key).collect();
        assert_eq!(
            keys,
            [
                "Vendor.App|winget|1.0",
                "Vendor.App|winget|1.5",
                "Vendor.App|winget|1.0#1",
                "Vendor.App|msstore|1.0"
            ]
        );
        // Les clés restent les mêmes d'une recherche à l'autre (sélection conservée).
        let again: Vec<String> = parse_upgrade_output(out).into_iter().map(|p| p.key).collect();
        assert_eq!(keys, again);
    }

    /// Sortie de winget en anglais : colonnes alignées sur la largeur d'affichage (un caractère
    /// chinois ou japonais occupe deux colonnes), nom tronqué par « … », tableau des paquets à
    /// cibler explicitement et ligne finale sur les versions inconnues.
    const SAMPLE_EN: &str = concat!(
        "\r   - \r   \\ \rName                                    Id                            Version        Available      Source\r\n",
        "----------------------------------------------------------------------------------------------------------------\r\n",
        "Git                                     Git.Git                       2.56.1         2.56.1.2       winget\r\n",
        "Microsoft Visual C++ 2015-2022 Redist…  Microsoft.VCRedist.2015+.x64  14.38.33135.0  14.42.34433.0  winget\r\n",
        "微信 WeChat                             Tencent.WeChat                3.9.12         4.0.1          winget\r\n",
        "日本語アプリ                            Example.JapaneseApp           1.0            1.1            winget\r\n",
        "4 upgrades available.\r\n",
        "\r\n",
        "The following packages have an upgrade available, but require explicit targeting for upgrade:\r\n",
        "Name    Id              Version  Available Source\r\n",
        "-------------------------------------------------------\r\n",
        "Discord Discord.Discord 1.0.9270 1.0.9271  winget\r\n",
        "1 package(s) have version numbers that cannot be determined. Use --include-unknown to see all results.\r\n",
    );

    #[test]
    fn parses_english_output() {
        let pkgs = parse_upgrade_output(SAMPLE_EN);
        let ids: Vec<&str> = pkgs.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "Git.Git",
                "Microsoft.VCRedist.2015+.x64",
                "Tencent.WeChat",
                "Example.JapaneseApp",
                "Discord.Discord"
            ]
        );
        assert_eq!(pkgs[0].available, "2.56.1.2");
        assert!(pkgs.iter().take(4).all(|p| !p.explicit));
        assert!(pkgs[4].explicit);
    }

    /// Un nom tronqué par winget (« … ») garde l'ID et les versions intacts.
    #[test]
    fn truncated_name_keeps_other_columns() {
        let p = &parse_upgrade_output(SAMPLE_EN)[1];
        assert_eq!(p.name, "Microsoft Visual C++ 2015-2022 Redist…");
        assert_eq!(p.id, "Microsoft.VCRedist.2015+.x64");
        assert_eq!(p.version, "14.38.33135.0");
        assert_eq!(p.available, "14.42.34433.0");
        assert_eq!(p.source, "winget");
    }

    /// Les caractères larges (deux colonnes) ne décalent pas les colonnes suivantes.
    #[test]
    fn wide_characters_keep_columns_aligned() {
        let pkgs = parse_upgrade_output(SAMPLE_EN);
        assert_eq!(pkgs[2].name, "微信 WeChat");
        assert_eq!(pkgs[2].version, "3.9.12");
        assert_eq!(pkgs[2].available, "4.0.1");
        assert_eq!(pkgs[3].name, "日本語アプリ");
        assert_eq!(pkgs[3].id, "Example.JapaneseApp");
        assert_eq!(pkgs[3].available, "1.1");
    }

    #[test]
    fn empty_output() {
        assert!(parse_upgrade_output("Aucun package installé ne correspond.\r\n").is_empty());
    }

    /// Test sur la machine réelle (App Installer installé) : `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_trusted_winget() {
        let exe = trusted_winget().expect("winget.exe du paquet App Installer");
        println!("{}", exe.display());
        let out = Command::new(&exe).arg("--version").output().expect("winget --version");
        assert!(out.status.success());
        println!("{}", String::from_utf8_lossy(&out.stdout).trim());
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
