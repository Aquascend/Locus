use super::*;
use crate::extensions::Extension;
pub(crate) type Child<'a> = (HMENU, &'a Extension);
use std::cell::{Cell, OnceCell};
use windows_sys::Win32::UI::{
    Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT},
    WindowsAndMessaging::{
        AppendMenuW, DeleteMenu, GetMenuItemCount, GetMenuItemInfoW, GetMenuStringW, GetSubMenu,
        InsertMenuItemW, RemoveMenu, MENUITEMINFOW, MF_BYPOSITION, MF_GRAYED, MIIM_BITMAP,
        MIIM_CHECKMARKS, MIIM_DATA, MIIM_FTYPE, MIIM_ID, MIIM_STATE, MIIM_STRING, MIIM_SUBMENU,
    },
};

pub(crate) enum Pick {
    Locus(u32),
    Extension(Result<(), String>),
}

struct Slot<'a> {
    menu: HMENU,
    handler: &'a Extension,
    first: u32,
    last: u32,
    tried: Cell<bool>,
    live: OnceCell<(IContextMenu, MenuMessages)>,
}

struct Session<'a> {
    directory: &'a Path,
    paths: &'a [PathBuf],
    slots: Vec<Slot<'a>>,
}

impl Slot<'_> {
    unsafe fn populate(&self, session: &Session) {
        if self.tried.replace(true) {
            return;
        }
        DeleteMenu(self.menu.0, 0, MF_BYPOSITION);
        let loaded = extension_context(session.directory, session.paths, &self.handler.id)
            .and_then(|context| {
                let mut flags = CMF_NORMAL;
                if GetKeyState(VK_SHIFT.0 as i32) < 0 {
                    flags |= CMF_EXTENDEDVERBS;
                }
                context
                    .QueryContextMenu(self.menu, 0, self.first, self.last, flags)
                    .ok()?;
                if self.handler.id == crate::extensions::SEVEN_ZIP {
                    flatten_seven_zip(self.menu);
                }
                let messages = MenuMessages::new(&context);
                let _ = self.live.set((context, messages));
                Ok(())
            });
        if GetMenuItemCount(self.menu.0) == 0 {
            let label = if let Err(error) = loaded {
                format!("无法加载此扩展（0x{:08X}）", error.code().0 as u32)
            } else {
                "当前选择没有可用操作".into()
            };
            AppendMenuW(self.menu.0, MF_GRAYED, 0, crate::app::wide(&label).as_ptr());
        }
    }
    fn owns_command(&self, id: u32) -> bool {
        (self.first..=self.last).contains(&id)
    }
}

/// 7-Zip can contribute both "7-Zip" and "CRC SHA". Put its archive actions
/// directly under our 7-Zip entry, keeping CRC SHA and its native command IDs.
unsafe fn flatten_seven_zip(menu: HMENU) {
    for position in 0..GetMenuItemCount(menu.0) {
        let nested = GetSubMenu(menu.0, position);
        if nested.is_null() {
            continue;
        }
        let mut label = [0u16; 64];
        let n = GetMenuStringW(
            menu.0,
            position as u32,
            label.as_mut_ptr(),
            label.len() as i32,
            MF_BYPOSITION,
        );
        if n <= 0
            || !String::from_utf16_lossy(&label[..n as usize])
                .replace('&', "")
                .eq_ignore_ascii_case("7-Zip")
        {
            continue;
        }
        let mut at = position as u32;
        while GetMenuItemCount(nested) > 0 {
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as _,
                fMask: MIIM_FTYPE
                    | MIIM_STATE
                    | MIIM_ID
                    | MIIM_SUBMENU
                    | MIIM_CHECKMARKS
                    | MIIM_DATA
                    | MIIM_STRING
                    | MIIM_BITMAP,
                ..Default::default()
            };
            if GetMenuItemInfoW(nested, 0, 1, &mut item) == 0 {
                return;
            }
            let mut text = vec![0u16; item.cch as usize + 1];
            item.dwTypeData = text.as_mut_ptr();
            item.cch = text.len() as u32;
            if GetMenuItemInfoW(nested, 0, 1, &mut item) == 0
                || InsertMenuItemW(menu.0, at, 1, &item) == 0
            {
                return;
            }
            if RemoveMenu(nested, 0, MF_BYPOSITION) == 0 {
                RemoveMenu(menu.0, at, MF_BYPOSITION);
                return;
            }
            at += 1;
        }
        DeleteMenu(menu.0, at, MF_BYPOSITION);
        break;
    }
}

unsafe fn owns_menu(parent: HMENU, child: HMENU) -> bool {
    parent == child
        || (0..GetMenuItemCount(parent.0)).any(|index| {
            let sub = GetSubMenu(parent.0, index);
            !sub.is_null() && owns_menu(HMENU(sub), child)
        })
}

unsafe extern "system" fn menu_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    let session = &*(data as *const Session);
    let slot = match msg {
        WM_INITMENUPOPUP | WM_MENUCHAR => {
            let menu = if msg == WM_INITMENUPOPUP {
                HMENU(wp.0 as _)
            } else {
                HMENU(lp.0 as _)
            };
            session
                .slots
                .iter()
                .find(|s| s.menu == menu || s.live.get().is_some() && owns_menu(s.menu, menu))
        }
        WM_DRAWITEM if wp.0 == 0 && lp.0 != 0 => {
            let id = (*(lp.0 as *const DRAWITEMSTRUCT)).itemID;
            session.slots.iter().find(|s| s.owns_command(id))
        }
        WM_MEASUREITEM if wp.0 == 0 && lp.0 != 0 => {
            let id = (*(lp.0 as *const MEASUREITEMSTRUCT)).itemID;
            session.slots.iter().find(|s| s.owns_command(id))
        }
        _ => None,
    };
    if let Some(slot) = slot {
        if msg == WM_INITMENUPOPUP && slot.menu.0 as usize == wp.0 {
            slot.populate(session);
        }
        if let Some((_, messages)) = slot.live.get() {
            if let Some(result) = messages.handle(msg, wp, lp) {
                return result;
            }
        }
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

pub(crate) unsafe fn track(
    owner: HWND,
    root: HMENU,
    at: POINT,
    directory: Option<&Path>,
    paths: &[PathBuf],
    children: &[Child],
) -> Pick {
    let choose = || {
        TrackPopupMenuEx(
            root,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
            at.x,
            at.y,
            owner,
            None,
        )
        .0 as u32
    };
    let Some(directory) = directory.filter(|_| !children.is_empty()) else {
        return Pick::Locus(choose());
    };
    // Keep a disjoint command range for every open cascade until the tracking loop ends.
    let start = 1024;
    let stride = (LAST_COMMAND - start + 1) / children.len() as u32;
    if stride == 0 {
        return Pick::Locus(choose());
    }
    let session = Session {
        directory,
        paths,
        slots: children
            .iter()
            .copied()
            .enumerate()
            .map(|(i, (menu, handler))| {
                let first = start + i as u32 * stride;
                Slot {
                    menu,
                    handler,
                    first,
                    last: first + stride - 1,
                    tried: Cell::new(false),
                    live: OnceCell::new(),
                }
            })
            .collect(),
    };
    let id = &session as *const Session as usize;
    if !SetWindowSubclass(owner, Some(menu_proc), id, id).as_bool() {
        return Pick::Locus(choose());
    }
    let chosen = choose();
    let _ = RemoveWindowSubclass(owner, Some(menu_proc), id);
    let Some(slot) = session.slots.iter().find(|s| s.owns_command(chosen)) else {
        return Pick::Locus(chosen);
    };
    let Some((context, _)) = slot.live.get() else {
        return Pick::Locus(0);
    };
    let work = paths.first().and_then(|p| p.parent()).unwrap_or(directory);
    let offset = (chosen - slot.first) as usize;
    Pick::Extension(invoke(
        context,
        owner,
        work,
        PCSTR(offset as _),
        PCWSTR(offset as _),
        Some(at),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetMenuItemID, MF_STRING};

    #[test]
    fn opening_the_pinned_seven_zip_submenu_populates_it_once_with_native_commands() {
        let Some(handler) = crate::extensions::installed()
            .iter()
            .find(|ext| ext.id == crate::extensions::SEVEN_ZIP)
        else {
            return;
        };
        unsafe {
            OleInitialize(None).unwrap();
            let menu = Popup(CreatePopupMenu().unwrap());
            AppendMenuW(
                menu.0 .0,
                MF_STRING | MF_GRAYED,
                0,
                windows_sys::core::w!("正在加载…"),
            );
            let path = std::path::absolute("Cargo.toml").unwrap();
            let first = 2048;
            let session = Session {
                paths: std::slice::from_ref(&path),
                directory: path.parent().unwrap(),
                slots: vec![Slot {
                    menu: menu.0,
                    handler,
                    first,
                    last: 4095,
                    tried: Cell::new(false),
                    live: OnceCell::new(),
                }],
            };
            let slot = &session.slots[0];
            assert!(slot.live.get().is_none());
            slot.populate(&session);
            let (commands, _) = slot.live.get().unwrap();
            let count = GetMenuItemCount(slot.menu.0);
            let verbs: Vec<_> = (0..count)
                .filter_map(|n| {
                    let id = GetMenuItemID(slot.menu.0, n);
                    slot.owns_command(id)
                        .then(|| command_name(commands, (id - first) as usize))
                        .flatten()
                })
                .collect();
            assert!(
                verbs.iter().any(|verb| verb.starts_with("sevenzip")),
                "{verbs:?}"
            );
            slot.populate(&session);
            assert_eq!(GetMenuItemCount(slot.menu.0), count);
            drop(menu);
            drop(session);
            OleUninitialize();
        }
    }
}
