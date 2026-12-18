//! Petites fonctions autour des contrôles Win32 (création, texte, cellules de la liste).

use super::*;

thread_local! {
    /// Couleur du texte des en-têtes de colonnes (lue par la sous-classe de la liste).
    pub(super) static HEADER_TEXT: Cell<COLORREF> = const { Cell::new(0) };
}

/// Sous-classe de la liste : l'en-tête envoie ses notifications de dessin à la liste (son
/// parent) et non à la fenêtre principale ; on les intercepte ici pour colorer son texte.
pub(super) unsafe extern "system" fn list_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        if msg == WM_NOTIFY && (*(lparam as *const NMHDR)).code == NM_CUSTOMDRAW {
            let cd = &*(lparam as *const NMCUSTOMDRAW);
            match cd.dwDrawStage {
                CDDS_PREPAINT => return CDRF_NOTIFYITEMDRAW as LRESULT,
                CDDS_ITEMPREPAINT => {
                    SetTextColor(cd.hdc, HEADER_TEXT.with(Cell::get));
                    return CDRF_DODEFAULT as LRESULT;
                }
                _ => {}
            }
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}

pub(super) unsafe fn create_child(parent: HWND, class: &str, text: &str, style: u32, ex_style: u32, id: i32) -> HWND {
    let (class, text) = (wide(class), wide(text));
    unsafe {
        CreateWindowExW(
            ex_style,
            class.as_ptr(),
            text.as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            0,
            0,
            parent,
            id as usize as HMENU,
            GetModuleHandleW(null()),
            null(),
        )
    }
}

pub(super) fn create_font(name: &str, points: i32, dpi: u32) -> HFONT {
    let name = wide(name);
    unsafe {
        CreateFontW(
            -(points * dpi as i32 / 72),
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32,
            name.as_ptr(),
        )
    }
}

pub(super) fn set_text(hwnd: HWND, text: &str) {
    let text = wide(text);
    unsafe { SetWindowTextW(hwnd, text.as_ptr()) };
}

pub(super) fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

pub(super) fn enable(hwnd: HWND, enabled: bool) {
    unsafe { EnableWindow(hwnd, enabled as i32) };
}

pub(super) fn check_changed(nm: &NMLISTVIEW) -> bool {
    nm.uChanged & LVIF_STATE != 0 && (nm.uNewState ^ nm.uOldState) & LVIS_STATEIMAGEMASK != 0
}

pub(super) fn set_cell(list: HWND, row: usize, col: i32, text: &str) {
    let text = wide(text);
    let item = LVITEMW {
        iSubItem: col,
        pszText: text.as_ptr() as *mut u16,
        ..unsafe { zeroed() }
    };
    unsafe { SendMessageW(list, LVM_SETITEMTEXTW, row, &item as *const _ as LPARAM) };
}
