//! Interaction avec Windows Update, via l'API COM de l'agent Windows Update
//! (`Microsoft.Update.Session`) pilotée par un script PowerShell.
//!
//! Le script écrit une ligne par événement, champs séparés par des tabulations, que l'on analyse
//! ici. Les messages affichés à l'utilisateur sont rédigés côté Rust ; le script ne transmet que
//! des données (identifiants, codes d'erreur).

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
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
$cancel = [Threading.EventWaitHandle]::OpenExisting($cancelEvent)
$byId = @{}
foreach ($u in $result.Updates) { $byId[$u.Identity.UpdateID] = $u }
foreach ($id in $ids) {
    if ($cancel.WaitOne(0)) { 'CANCEL'; break }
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
fn powershell(script: &str) -> Result<Command, String> {
    let script = format!("{}{script}", PRELUDE.replace("__CRITERIA__", SEARCH_CRITERIA));
    // -EncodedCommand : le script est transmis tel quel (UTF-16LE en base64), sans souci
    // de guillemets ni d'accents.
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();

    let exe = crate::elevation::system_exe(r"WindowsPowerShell\v1.0\powershell.exe")
        .map_err(|e| format!("PowerShell introuvable ({e})"))?;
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
    Ok(cmd)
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
    let output = powershell(LIST_SCRIPT)?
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
                key: id.to_string(),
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
            on_event(Event::Failed {
                id: u.id.clone(),
                error: error.into(),
            });
        }
    };

    if !crate::elevation::is_elevated() {
        on_event(Event::Log("Windows Update : droits administrateur requis.".into()));
        fail_all(&mut on_event, "Droits administrateur requis");
        return;
    }

    // L'interruption est signalée au script par un événement nommé, vérifié avant chaque mise à
    // jour. Contrairement à un fichier dans %TEMP% (modifiable sans droits administrateur, où un
    // lien symbolique aurait détourné notre écriture), l'événement créé par notre processus élevé
    // n'est accessible qu'aux administrateurs.
    let event_name = format!(r"Local\WingetUpgraded-WU-Cancel-{}", std::process::id());
    let cancel_event = match CancelEvent::create(&event_name) {
        Ok(event) => Arc::new(event),
        Err(e) => {
            fail_all(&mut on_event, &e);
            return;
        }
    };

    let ids: Vec<&str> = updates
        .iter()
        .map(|u| u.id.as_str())
        .filter(|id| is_update_id(id))
        .collect();
    let script = format!(
        "$ids = @({})\n$cancelEvent = '{event_name}'\n{INSTALL_SCRIPT}",
        ids.iter().map(|id| format!("'{id}'")).collect::<Vec<_>>().join(","),
    );

    on_event(Event::Log("Recherche des mises à jour Windows…".into()));
    let spawned = powershell(&script).and_then(|mut cmd| {
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Impossible de lancer PowerShell : {e}"))
    });
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            fail_all(&mut on_event, &e);
            return;
        }
    };

    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (done, cancel, event) = (done.clone(), cancel.clone(), cancel_event.clone());
        thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                if cancel.load(Ordering::SeqCst) {
                    event.set();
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
                    if *step == "download" {
                        "Téléchargement…"
                    } else {
                        "Installation…"
                    }
                    .into(),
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
                on_event(Event::Installed {
                    id: id.to_string(),
                    reboot,
                });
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
                on_event(Event::Failed {
                    id: id.to_string(),
                    error,
                });
            }
            ["MISSING", id] => {
                finished.push(id.to_string());
                let error = "introuvable (déjà installée ?)".to_string();
                on_event(Event::Log(format!("{} : {error}", name_of(id))));
                on_event(Event::Failed {
                    id: id.to_string(),
                    error,
                });
            }
            ["CANCEL"] => on_event(Event::Log("Mises à jour Windows interrompues.".into())),
            ["ERR", hex, msg] => {
                let error = describe_error(hex, msg);
                on_event(Event::Log(format!("Windows Update : {error}")));
                for u in updates {
                    if !finished.contains(&u.id) {
                        finished.push(u.id.clone());
                        on_event(Event::Failed {
                            id: u.id.clone(),
                            error: error.clone(),
                        });
                    }
                }
            }
            _ => {}
        }
    };
    // stderr est lu en parallèle de stdout, pour qu'aucun des deux tubes ne se remplisse.
    let stderr = crate::winget::read_in_background(child.stderr.take());
    let stdout = child.stdout.take().expect("stdout capturé");
    if let Err(e) = crate::winget::stream_lines(stdout, &mut on_line) {
        on_line(format!("ERR\t00000000\t{e}"));
    }
    let stderr = stderr.join().unwrap_or_default();
    let status = child.wait();
    if !status.is_ok_and(|s| s.success()) {
        // Arrêt inattendu du script : les mises à jour non traitées sont en échec.
        let msg = stderr
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("arrêt inattendu");
        on_line(format!("ERR\t00000000\t{}", msg.replace('\t', " ")));
    }

    done.store(true, Ordering::SeqCst);
    let _ = watcher.join();
}

/// Événement Windows nommé, à réinitialisation manuelle, signalant l'interruption au script.
struct CancelEvent(OwnedHandle);

impl CancelEvent {
    fn create(name: &str) -> Result<Self, String> {
        use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
        use windows_sys::Win32::System::Threading::CreateEventW;

        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let handle = CreateEventW(std::ptr::null(), 1, 0, wide.as_ptr());
            if handle.is_null() {
                return Err(format!(
                    "Impossible de créer l'événement d'interruption (erreur {})",
                    GetLastError()
                ));
            }
            let event = Self(OwnedHandle::from_raw_handle(handle));
            // Un objet portant déjà ce nom n'est pas le nôtre : on ne s'y fie pas.
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return Err("Événement d'interruption déjà utilisé par un autre processus".into());
            }
            Ok(event)
        }
    }

    fn set(&self) {
        unsafe { windows_sys::Win32::System::Threading::SetEvent(self.0.as_raw_handle()) };
    }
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
            Kind::WindowsUpdate {
                kb: String::new(),
                optional: true,
                driver: true
            }
        );
    }

    #[test]
    fn parses_error() {
        let (ups, err) = parse_list_output("ERR\t80072EE7\tNo such host\r\n");
        assert!(ups.is_empty());
        assert_eq!(err.unwrap(), "serveur Windows Update injoignable (0x80072EE7)");
    }

    /// Le script PowerShell voit l'événement d'interruption, et son déclenchement.
    #[test]
    fn cancel_event_reaches_powershell() {
        let name = format!(r"Local\WingetUpgraded-Test-{}", std::process::id());
        let event = CancelEvent::create(&name).expect("création de l'événement");
        assert!(CancelEvent::create(&name).is_err(), "un nom déjà pris doit être refusé");
        let wait = || {
            let out = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(format!(
                    "[Threading.EventWaitHandle]::OpenExisting('{name}').WaitOne(0)"
                ))
                .output()
                .expect("powershell");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(wait(), "False");
        event.set();
        assert_eq!(wait(), "True");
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
