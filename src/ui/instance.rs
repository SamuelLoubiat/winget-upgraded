//! Une seule instance de l'application par session Windows.

use super::*;

/// Nom du mutex qui garantit une seule instance par session Windows.
const INSTANCE_MUTEX: &str = r"Local\WingetUpgraded-Instance";

/// Verrou d'instance unique, libéré à la fermeture de l'application.
///
/// `FindWindowW` seul ne suffit pas : deux lancements rapprochés ne trouvent ni l'un ni l'autre
/// de fenêtre (elle n'est pas encore créée) et démarraient tous les deux.
pub struct InstanceLock(Option<std::os::windows::io::OwnedHandle>);

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Some(mutex) = &self.0 {
            use std::os::windows::io::AsRawHandle;
            unsafe { windows_sys::Win32::System::Threading::ReleaseMutex(mutex.as_raw_handle()) };
        }
    }
}

/// Prend le verrou d'instance unique, en attendant au plus `wait_ms` millisecondes.
/// Renvoie `None` si une autre instance le détient.
pub fn acquire_instance(wait_ms: u32) -> Option<InstanceLock> {
    acquire_named(INSTANCE_MUTEX, wait_ms)
}

fn acquire_named(name: &str, wait_ms: u32) -> Option<InstanceLock> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};

    let name = wide(name);
    unsafe {
        let handle = CreateMutexW(null(), 0, name.as_ptr());
        if handle.is_null() {
            // Accès refusé : le mutex a été créé par une instance administrateur, qui tourne donc.
            // Autre erreur : on ne bloque pas le démarrage pour autant.
            return (GetLastError() != ERROR_ACCESS_DENIED).then_some(InstanceLock(None));
        }
        let mutex = OwnedHandle::from_raw_handle(handle);
        // WAIT_ABANDONED : l'instance précédente s'est arrêtée sans le libérer ; il est à nous.
        match WaitForSingleObject(mutex.as_raw_handle(), wait_ms) {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Some(InstanceLock(Some(mutex))),
            _ => None,
        }
    }
}

/// Une autre instance détient le verrou : affiche sa fenêtre. Elle peut être en train de
/// démarrer, on lui laisse donc quelques secondes pour créer sa fenêtre.
pub fn show_existing_instance() {
    for _ in 0..50 {
        if activate_existing() {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(100));
    }
    message_box(
        null_mut(),
        "Winget Upgraded est déjà en cours d'exécution.",
        MB_ICONINFORMATION | MB_OK,
    );
}

/// Si une instance tourne déjà, lui demande d'afficher sa fenêtre et renvoie `true`.
pub fn activate_existing() -> bool {
    let class = wide(CLASS_NAME);
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), null());
        if hwnd.is_null() {
            return false;
        }
        PostMessageW(hwnd, WM_APP_SHOW, 0, 0);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Le verrou n'est accordé qu'à une instance à la fois, puis de nouveau une fois libéré.
    /// (Chaque essai a lieu dans son propre thread : un mutex est réentrant pour son détenteur.)
    #[test]
    fn instance_lock_is_exclusive() {
        let name = format!(r"Local\WingetUpgraded-TestLock-{}", std::process::id());
        let try_lock = |wait_ms| {
            let name = name.clone();
            thread::spawn(move || acquire_named(&name, wait_ms).is_some())
                .join()
                .unwrap()
        };
        let first = acquire_named(&name, 0).expect("premier verrou");
        assert!(!try_lock(0), "une seconde instance ne doit pas obtenir le verrou");
        drop(first);
        assert!(try_lock(0), "le verrou doit être de nouveau libre");

        // Avec attente (`--replace`) : obtenu dès que l'instance précédente le libère.
        let first = acquire_named(&name, 0).unwrap();
        let waiter = {
            let name = name.clone();
            thread::spawn(move || acquire_named(&name, 5_000).is_some())
        };
        thread::sleep(std::time::Duration::from_millis(300));
        drop(first);
        assert!(waiter.join().unwrap());
    }
}
