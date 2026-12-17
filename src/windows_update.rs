//! Interaction avec Windows Update, via l'API COM de l'agent Windows Update
//! (`Microsoft.Update.Session`) pilotée par un script PowerShell.
//!
//! Le script écrit une ligne par événement, champs séparés par des tabulations, que l'on analyse
//! ici. Les messages affichés à l'utilisateur sont rédigés côté Rust ; le script ne transmet que
//! des données (identifiants, codes d'erreur).

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use crate::winget::{Kind, Package};

/// Toutes les mises à jour non installées et non masquées : logicielles et pilotes,
/// facultatives (« BrowseOnly ») comprises.
const SEARCH_CRITERIA: &str = "IsInstalled=0 and IsHidden=0";

/// Début commun aux scripts : sortie en UTF-8, erreurs fatales signalées par une ligne `ERR`.
const PRELUDE: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
function Clean($s) { "$s" -replace '[\t\r\n]+', ' ' }
function Hex($e) { '{0:X8}' -f $e.HResult }
trap { "ERR`t$(Hex $_.Exception)`t$(Clean $_.Exception.Message)"; exit 1 }
$session = New-Object -ComObject Microsoft.Update.Session
$session.ClientApplicationID = 'Winget Upgraded'
$result = $session.CreateUpdateSearcher().Search('__CRITERIA__')
"#;

const LIST_SCRIPT: &str = r#"
foreach ($u in $result.Updates) {
    $kb = ($u.KBArticleIDs | ForEach-Object { "KB$_" }) -join ', '
    "UPD`t$($u.Identity.UpdateID)`t$kb`t$([int]$u.BrowseOnly)`t$($u.Type)`t$(Clean $u.Title)"
}
"#;

const INSTALL_SCRIPT: &str = r#"
$byId = @{}
foreach ($u in $result.Updates) { $byId[$u.Identity.UpdateID] = $u }
foreach ($id in $ids) {
    if (Test-Path -LiteralPath $cancelFile) { 'CANCEL'; break }
    $u = $byId[$id]
    if (-not $u) { "MISSING`t$id"; continue }
    try {
        if (-not $u.EulaAccepted) { $u.AcceptEula() }
        $coll = New-Object -ComObject Microsoft.Update.UpdateColl
        [void]$coll.Add($u)
        if (-not $u.IsDownloaded) {
            "STEP`t$id`tdownload"
            $d = $session.CreateUpdateDownloader()
            $d.Updates = $coll
            $r = $d.Download()
            if ($r.ResultCode -ne 2 -and $r.ResultCode -ne 3) {
                "FAIL`t$id`t$(Hex $r.GetUpdateResult(0))`tdownload"
                continue
            }
        }
        "STEP`t$id`tinstall"
        $i = $session.CreateUpdateInstaller()
        $i.Updates = $coll
        $r = $i.Install()
        $ur = $r.GetUpdateResult(0)
        if ($r.ResultCode -eq 2 -or $r.ResultCode -eq 3) {
            "OK`t$id`t$([int]$ur.RebootRequired)"
        } else {
            "FAIL`t$id`t$(Hex $ur)`tinstall"
        }
    } catch {
        "FAIL`t$id`t$(Hex $_.Exception)`t$(Clean $_.Exception.Message)"
    }
}
"#;

/// Crée une commande PowerShell (sans fenêtre console) exécutant `script`.
fn powershell(script: &str) -> Command {
    let script = format!("{}{script}", PRELUDE.replace("__CRITERIA__", SEARCH_CRITERIA));
    // -EncodedCommand : le script est transmis tel quel (UTF-16LE en base64), sans souci
    // de guillemets ni d'accents.
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();

    // Chemin complet : l'application tourne en administrateur, on ne se fie pas au PATH.
    let exe = std::env::var_os("SystemRoot")
        .map(|root| std::path::Path::new(&root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|p| p.exists())
        .map(|p| p.into_os_string())
        .unwrap_or_else(|| "powershell.exe".into());
    let mut cmd = Command::new(exe);
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        &base64(&utf16),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null());
    cmd
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Message lisible pour un code d'erreur de Windows Update (HRESULT en hexadécimal).
fn describe_error(hex: &str, fallback: &str) -> String {
    let known = match hex {
        "80070005" | "80240044" => Some("droits administrateur requis"),
        "8024402C" | "80072EE7" | "80072EFD" | "80072EFE" => Some("serveur Windows Update injoignable"),
        "80240016" => Some("une autre installation est déjà en cours"),
        "8024001E" => Some("service Windows Update arrêté"),
        "80070422" => Some("service Windows Update désactivé"),
        "80240024" => Some("aucune mise à jour"),
        _ => None,
    };
    match (known, fallback) {
        (Some(msg), _) => format!("{msg} (0x{hex})"),
        (None, "") => format!("code 0x{hex}"),
        (None, msg) => format!("{msg} (0x{hex})"),
    }
}

/// Recherche les mises à jour Windows disponibles. Peut prendre de quelques secondes
/// à quelques minutes (interrogation des serveurs de Microsoft).
pub fn list_updates() -> Result<Vec<Package>, String> {
    let output = powershell(LIST_SCRIPT)
        .output()
        .map_err(|e| format!("Impossible de lancer PowerShell : {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (updates, error) = parse_list_output(&stdout);
    match error {
        Some(e) => Err(e),
        None if !output.status.success() => Err(format!(
            "la recherche a échoué ({})",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        None => Ok(updates),
    }
}

/// Analyse la sortie du script de recherche : les mises à jour, et l'erreur éventuelle.
fn parse_list_output(text: &str) -> (Vec<Package>, Option<String>) {
    let mut updates = Vec::new();
    let mut error = None;
    for line in text.lines() {
        let f: Vec<&str> = line.trim_end_matches('\r').split('\t').collect();
        match f.as_slice() {
            ["UPD", id, kb, browse_only, kind, title] if is_update_id(id) => updates.push(Package {
                name: title.to_string(),
                id: id.to_string(),
                version: String::new(),
                available: trailing_version(title).unwrap_or_default(),
                source: "Windows Update".into(),
                explicit: false,
                kind: Kind::WindowsUpdate {
                    kb: kb.to_string(),
                    optional: *browse_only == "1",
                    driver: *kind == "2",
                },
            }),
            ["ERR", hex, msg] => error = Some(describe_error(hex, msg)),
            _ => {}
        }
    }
    (updates, error)
}

/// Version entre parenthèses à la fin d'un titre, comme dans « HP Inc. System Driver Update (1.88.4838.0) ».
fn trailing_version(title: &str) -> Option<String> {
    let inner = title.trim_end().strip_suffix(')')?.rsplit_once('(')?.1;
    (inner.contains('.') && inner.chars().all(|c| c.is_ascii_digit() || c == '.')).then(|| inner.to_string())
}

/// Un identifiant de mise à jour est un GUID : on le vérifie avant de l'insérer dans un script.
fn is_update_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// Événements de l'installation, transmis à l'interface.
pub enum Event {
    Log(String),
    Running(String),
    Installed { id: String, reboot: bool },
    Failed { id: String, error: String },
}

/// Installe les mises à jour Windows `updates`, une par une. L'interruption (`cancel`) prend
/// effet entre deux mises à jour : celle en cours se termine toujours.
pub fn install(updates: &[Package], cancel: &Arc<AtomicBool>, mut on_event: impl FnMut(Event)) {
    let name_of = |id: &str| {
        updates
            .iter()
            .find(|u| u.id == id)
            .map_or_else(|| id.to_string(), |u| u.name.clone())
    };
    let fail_all = |on_event: &mut dyn FnMut(Event), error: &str| {
        for u in updates {
            on_event(Event::Failed { id: u.id.clone(), error: error.into() });
        }
    };

    if !crate::elevation::is_elevated() {
        on_event(Event::Log("Windows Update : droits administrateur requis.".into()));
        fail_all(&mut on_event, "Droits administrateur requis");
        return;
    }

    let ids: Vec<&str> = updates.iter().map(|u| u.id.as_str()).filter(|id| is_update_id(id)).collect();
    let cancel_file = std::env::temp_dir().join(format!("winget-upgraded-wu-cancel-{}", std::process::id()));
    let _ = std::fs::remove_file(&cancel_file);
    let script = format!(
        "$ids = @({})\n$cancelFile = '{}'\n{INSTALL_SCRIPT}",
        ids.iter().map(|id| format!("'{id}'")).collect::<Vec<_>>().join(","),
        cancel_file.to_string_lossy().replace('\'', "''"),
    );

    on_event(Event::Log("Recherche des mises à jour Windows…".into()));
    let mut child = match powershell(&script).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(child) => child,
        Err(e) => {
            fail_all(&mut on_event, &format!("Impossible de lancer PowerShell : {e}"));
            return;
        }
    };

    // L'interruption est signalée au script par un fichier, vérifié avant chaque mise à jour.
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (done, cancel, file) = (done.clone(), cancel.clone(), cancel_file.clone());
        thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                if cancel.load(Ordering::SeqCst) {
                    let _ = std::fs::write(&file, b"");
                    break;
                }
                thread::sleep(Duration::from_millis(300));
            }
        })
    };

    let mut finished: Vec<String> = Vec::new();
    let mut running: Option<String> = None;
    let mut on_line = |line: String| {
        let f: Vec<&str> = line.split('\t').collect();
        match f.as_slice() {
            ["STEP", id, step] => {
                // Première étape d'une mise à jour (téléchargement, ou installation directe).
                if running.as_deref() != Some(*id) {
                    running = Some(id.to_string());
                    on_event(Event::Running(id.to_string()));
                    on_event(Event::Log(format!("=== Windows Update : {} ===", name_of(id))));
                }
                on_event(Event::Log(
                    if *step == "download" { "Téléchargement…" } else { "Installation…" }.into(),
                ));
            }
            ["OK", id, reboot] => {
                finished.push(id.to_string());
                let reboot = *reboot == "1";
                on_event(Event::Log(if reboot {
                    "Installée : redémarrage nécessaire.".into()
                } else {
                    "Installée.".into()
                }));
                on_event(Event::Installed { id: id.to_string(), reboot });
            }
            ["FAIL", id, hex, detail] => {
                finished.push(id.to_string());
                let detail = match *detail {
                    "download" => "échec du téléchargement",
                    "install" => "échec de l'installation",
                    other => other,
                };
                let error = describe_error(hex, detail);
                on_event(Event::Log(format!("Erreur : {error}")));
                on_event(Event::Failed { id: id.to_string(), error });
            }
            ["MISSING", id] => {
                finished.push(id.to_string());
                let error = "introuvable (déjà installée ?)".to_string();
                on_event(Event::Log(format!("{} : {error}", name_of(id))));
                on_event(Event::Failed { id: id.to_string(), error });
            }
            ["CANCEL"] => on_event(Event::Log("Mises à jour Windows interrompues.".into())),
            ["ERR", hex, msg] => {
                let error = describe_error(hex, msg);
                on_event(Event::Log(format!("Windows Update : {error}")));
                for u in updates {
                    if !finished.contains(&u.id) {
                        finished.push(u.id.clone());
                        on_event(Event::Failed { id: u.id.clone(), error: error.clone() });
                    }
                }
            }
            _ => {}
        }
    };
    let stdout = child.stdout.take().expect("stdout capturé");
    if let Err(e) = crate::winget::stream_lines(stdout, &mut on_line) {
        on_line(format!("ERR\t00000000\t{e}"));
    }
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    let status = child.wait();
    if !status.is_ok_and(|s| s.success()) {
        // Arrêt inattendu du script : les mises à jour non traitées sont en échec.
        let msg = stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("arrêt inattendu");
        on_line(format!("ERR\t00000000\t{}", msg.replace('\t', " ")));
    }

    done.store(true, Ordering::SeqCst);
    let _ = watcher.join();
    let _ = std::fs::remove_file(&cancel_file);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_reference() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn parses_list() {
        let out = "UPD\t1a2b-3c\tKB5034441\t0\t1\tMise à jour cumulative\r\n\
                   UPD\tbad id;\t\t0\t1\tInjection\r\n\
                   UPD\tffee-01\t\t1\t2\tHP Inc. System Driver Update (1.88.4838.0)\r\n";
        let (ups, err) = parse_list_output(out);
        assert!(err.is_none());
        assert_eq!(ups.len(), 2);
        assert_eq!(ups[0].name, "Mise à jour cumulative");
        assert_eq!(ups[0].available, "");
        assert_eq!(ups[1].available, "1.88.4838.0");
        assert_eq!(
            ups[1].kind,
            Kind::WindowsUpdate { kb: String::new(), optional: true, driver: true }
        );
    }

    #[test]
    fn parses_error() {
        let (ups, err) = parse_list_output("ERR\t80072EE7\tNo such host\r\n");
        assert!(ups.is_empty());
        assert_eq!(err.unwrap(), "serveur Windows Update injoignable (0x80072EE7)");
    }

    /// Test sur la machine réelle : `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_windows_update() {
        for u in list_updates().expect("recherche Windows Update") {
            println!("{u:?}");
        }
    }
}
