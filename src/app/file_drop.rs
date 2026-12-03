use super::{
    file_drag::{set_bytes, DragStamp},
    list, state, Action, App, Location, Refresh,
};
use crate::file_actions::MoveCandidate;
use std::os::windows::ffi::OsStrExt;
use std::{
    cell::{OnceCell, RefCell},
    path::{Path, PathBuf},
};
use windows::{
    core::{implement, IUnknown, Interface, Ref, Result, PCWSTR},
    Win32::{
        Foundation::{HWND, POINT as ShellPoint, POINTL},
        System::{
            Com::{
                CoCreateInstance, IDataObject, CLSCTX_INPROC_SERVER, DVASPECT_CONTENT, FORMATETC,
                TYMED_HGLOBAL,
            },
            Ole::{
                IDropTarget, IDropTarget_Impl, RegisterDragDrop, RevokeDragDrop, CF_HDROP,
                DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE,
                MK_ALT,
            },
            SystemServices::{MK_CONTROL, MK_LBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS},
        },
        UI::Shell::{
            BHID_SFObject, CLSID_DragDropHelper, IDropTargetHelper, IShellFolder, IShellItem,
            SHCreateItemFromParsingName, CFSTR_DROPDESCRIPTION, DROPDESCRIPTION, DROPIMAGE_COPY,
            DROPIMAGE_INVALID, DROPIMAGE_LINK, DROPIMAGE_MOVE, DROPIMAGE_NONE,
        },
    },
};
use windows_sys::Win32::{
    Foundation::{HWND as NativeWindow, POINT, RECT},
    Graphics::Gdi::{PtInRect, ScreenToClient},
    System::DataExchange::RegisterClipboardFormatW,
    UI::WindowsAndMessaging::GetClientRect,
};

#[derive(Clone, PartialEq, Eq)]
enum Mark {
    Row(NativeWindow, usize),
    Chrome(Action),
}

struct Destination {
    folder: PathBuf,
    mark: Mark,
}

struct Feedback {
    folder: Option<PathBuf>,
    requested: DROPEFFECT,
    accepted: DROPEFFECT,
}

struct Source {
    paths: Vec<PathBuf>,
    data: IDataObject,
    stamp: Option<DragStamp>,
}

thread_local! { static SOURCE: RefCell<Option<Source>> = const { RefCell::new(None) }; }

// During a local OLE drag the window continues to receive drop callbacks.
pub(super) struct LocalSource(Option<Source>);
impl LocalSource {
    pub(super) fn new(paths: Vec<PathBuf>, data: &IDataObject) -> Self {
        let stamp = if paths.len() == 1 {
            DragStamp::publish(data)
        } else {
            None
        };
        Self(SOURCE.replace(Some(Source {
            paths,
            data: data.clone(),
            stamp,
        })))
    }
}
impl Drop for LocalSource {
    fn drop(&mut self) {
        SOURCE.replace(self.0.take());
    }
}

fn destination_effect(folder: &Path, keys: MODIFIERKEYS_FLAGS, allowed: DROPEFFECT) -> DROPEFFECT {
    let requested = effect(keys, allowed);
    SOURCE.with_borrow(|source| {
        let Some(Source { paths, .. }) = source else {
            return requested;
        };
        let recursive = requested != DROPEFFECT_LINK && paths.iter().any(|p| folder.starts_with(p));
        let same_folder = requested == DROPEFFECT_MOVE
            && !paths.is_empty()
            && paths.iter().all(|p| p.parent() == Some(folder));
        if recursive || same_folder {
            DROPEFFECT_NONE
        } else {
            requested
        }
    })
}

fn move_candidate(
    folder: &Path,
    requested: DROPEFFECT,
    data: &IDataObject,
) -> Option<MoveCandidate> {
    if requested != DROPEFFECT_MOVE {
        return None;
    }
    // Shell drops may pump messages. Only associate a move with the exact drag
    // object we created, even when another data object advertises the same path.
    let (path, original, stamp) = SOURCE.with_borrow(|source| {
        let source = source.as_ref()?;
        let [path] = source.paths.as_slice() else {
            return None;
        };
        Some((path.clone(), source.data.clone(), source.stamp))
    })?;
    let incoming = data.cast::<IUnknown>().ok()?;
    let original_id = original.cast::<IUnknown>().ok()?;
    if incoming.as_raw() != original_id.as_raw()
        && !stamp.is_some_and(|s| s.matches(data, &original))
    {
        return None;
    }
    let destination = folder.join(path.file_name()?);
    MoveCandidate::capture(&path, &destination)
}

// Use the painted path segments and the native list's current item positions.
// No filesystem queries or rendering of delayed archive data happen on mouse movement.
unsafe fn destination(app: &App, screen: POINT) -> Option<Destination> {
    let mut point = screen;
    ScreenToClient(app.hwnd, &mut point);
    if let Some(action) = app.action_at(point) {
        let folder = match action {
            Action::Path(i, path) => {
                let inside_archive = app.panes[*i]
                    .archive_directory()
                    .is_some_and(|(archive, _)| path.starts_with(archive));
                (!inside_archive).then_some(path.as_path())
            }
            Action::Address(i) if app.panes[*i].archive_directory().is_none() => {
                app.panes[*i].location().directory()
            }
            Action::Place(n) => app.places.get(*n).map(|place| place.path.as_path()),
            Action::Favorite(path) => Some(path.as_path()),
            Action::Tab(i, n) => app.panes[*i]
                .tabs
                .get(*n)
                .and_then(|tab| match tab.location() {
                    Location::Folder(path) => Some(path.as_path()),
                    _ => None,
                }),
            _ => None,
        };
        if let Some(path) = folder {
            return Some(Destination {
                folder: path.into(),
                mark: Mark::Chrome(action.clone()),
            });
        }
    }
    for (i, pane) in app.panes.iter().take(app.count).enumerate() {
        let mut point = screen;
        ScreenToClient(pane.list, &mut point);
        let mut bounds = RECT::default();
        GetClientRect(pane.list, &mut bounds);
        // The extra scroll space is a sibling of this list in the registered
        // frame. Its screen point is outside the list's shrunken client rect.
        if PtInRect(&bounds, point) == 0
            && !(list::bottom_inset(pane.list) > 0 && list::is_background(pane.list, point))
        {
            continue;
        }
        if pane.archive_directory().is_some() {
            return None;
        }
        if let Some(n) = list::hit(pane.list, point.x, point.y) {
            let entry = pane.entries.get(n)?;
            let folder = if pane.location().is_search()
                && list::parent_link_at(pane.list, point, &pane.entries) == Some(n)
            {
                entry.path.parent()?
            } else if entry.directory {
                &entry.path
            } else if let Location::Folder(folder) = pane.location() {
                return Some(Destination {
                    folder: folder.clone(),
                    mark: Mark::Chrome(Action::Focus(i)),
                });
            } else {
                return None;
            };
            return Some(Destination {
                folder: folder.into(),
                mark: Mark::Row(pane.list, n),
            });
        }
        if list::is_background(pane.list, point) {
            if let Location::Folder(folder) = pane.location() {
                return Some(Destination {
                    folder: folder.clone(),
                    mark: Mark::Chrome(Action::Focus(i)),
                });
            }
        }
        return None;
    }
    None
}

fn effect(keys: MODIFIERKEYS_FLAGS, allowed: DROPEFFECT) -> DROPEFFECT {
    if allowed == DROPEFFECT_COPY {
        return DROPEFFECT_COPY;
    }
    let ctrl = keys.contains(MK_CONTROL);
    let shift = keys.contains(MK_SHIFT);
    let requested = if keys.0 & MK_ALT != 0 || (ctrl && shift) {
        DROPEFFECT_LINK
    } else if ctrl {
        DROPEFFECT_COPY
    } else if shift || allowed.contains(DROPEFFECT_MOVE) {
        DROPEFFECT_MOVE
    } else if allowed.contains(DROPEFFECT_COPY) {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT_LINK
    };
    requested & allowed
}

unsafe fn offers_files(data: &IDataObject) -> bool {
    [
        CF_HDROP.0 as u16,
        RegisterClipboardFormatW(windows_sys::core::w!("Shell IDList Array")) as u16,
        RegisterClipboardFormatW(windows_sys::core::w!("FileGroupDescriptorW")) as u16,
    ]
    .into_iter()
    .any(|cf| {
        cf != 0
            && data
                .QueryGetData(&FORMATETC {
                    cfFormat: cf,
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                    ..Default::default()
                })
                .is_ok()
    })
}

unsafe fn shell_drop(
    owner: HWND,
    folder: &Path,
    data: &IDataObject,
    keys: MODIFIERKEYS_FLAGS,
    point: POINTL,
    requested: DROPEFFECT,
) -> Result<Option<DROPEFFECT>> {
    let path: Vec<_> = folder.as_os_str().encode_wide().chain([0]).collect();
    let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
    let directory: IShellFolder = item.BindToHandler(None, &BHID_SFObject)?;
    let target: IDropTarget = directory.CreateViewObject(owner)?;
    // Give the Shell the same operation that was displayed, including moves across drives.
    let modifiers = keys.0 & !(MK_CONTROL.0 | MK_SHIFT.0 | MK_ALT);
    let explicit = if requested == DROPEFFECT_COPY {
        MK_CONTROL.0
    } else if requested == DROPEFFECT_LINK {
        MK_CONTROL.0 | MK_SHIFT.0
    } else {
        MK_SHIFT.0
    };
    let keys = MODIFIERKEYS_FLAGS(modifiers | explicit);
    let mut accepted = requested;
    // We defer entering the native target until release to keep hover lightweight.
    // A left button must be present at entry or the Shell can open a right-drag menu.
    target.DragEnter(data, keys | MK_LBUTTON, point, &mut accepted)?;
    if (accepted & requested) == DROPEFFECT_NONE {
        target.DragLeave()?;
        return Ok(None);
    }
    accepted = requested;
    target.Drop(data, keys, point, &mut accepted)?;
    Ok(Some(accepted))
}

#[implement(IDropTarget, Agile = false)]
struct FileDrop {
    hwnd: HWND,
    helper: OnceCell<Option<IDropTargetHelper>>,
    data: RefCell<Option<IDataObject>>,
    last: RefCell<Option<Feedback>>,
    mark: RefCell<Option<Mark>>,
}

fn description_text(value: &str) -> [u16; 260] {
    let mut buffer = [0; 260];
    let mut len = 0;
    for c in value.chars() {
        let end = len + c.len_utf16();
        if end >= buffer.len() {
            break;
        }
        c.encode_utf16(&mut buffer[len..end]);
        len = end;
    }
    buffer
}

fn set_description(data: &IDataObject, effect: Option<DROPEFFECT>, folder: Option<&Path>) {
    let (image, text) = match effect {
        Some(DROPEFFECT_MOVE) => (DROPIMAGE_MOVE, "移动到 %1"),
        Some(DROPEFFECT_COPY) => (DROPIMAGE_COPY, "复制到 %1"),
        Some(DROPEFFECT_LINK) => (DROPIMAGE_LINK, "在 %1 创建快捷方式"),
        Some(_) => (DROPIMAGE_NONE, "无法放在这里"),
        None => (DROPIMAGE_INVALID, ""),
    };
    let label = folder.map(|p| p.file_name().unwrap_or(p.as_os_str()).to_string_lossy());
    let description = DROPDESCRIPTION {
        r#type: image,
        szMessage: description_text(text),
        szInsert: description_text(label.as_deref().unwrap_or_default()),
    };
    // DROPDESCRIPTION is a fully initialized packed Shell structure.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&raw const description).cast(),
            size_of::<DROPDESCRIPTION>(),
        )
    };
    let _ = set_bytes(data, CFSTR_DROPDESCRIPTION, bytes);
}

impl FileDrop {
    fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            helper: OnceCell::new(),
            data: RefCell::new(None),
            last: RefCell::new(None),
            mark: RefCell::new(None),
        }
    }

    fn helper(&self) -> Option<&IDropTargetHelper> {
        self.helper
            .get_or_init(|| unsafe {
                CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok()
            })
            .as_ref()
    }

    fn highlight(&self, next: Option<Mark>) {
        if *self.mark.borrow() == next {
            return;
        }
        let old = self.mark.replace(next.clone());
        for (mark, enabled) in [(old, false), (next, true)] {
            match mark {
                Some(Mark::Row(list, row)) => unsafe {
                    list::highlight_drop(list, row, enabled);
                },
                Some(Mark::Chrome(action)) => {
                    state(|a| unsafe { a.set_file_drop_target(enabled.then_some(action)) });
                }
                None => {}
            }
        }
    }

    fn hit(&self, point: &POINTL) -> Option<Destination> {
        if self.data.borrow().is_none() {
            return None;
        }
        state(|a| unsafe {
            destination(
                a,
                POINT {
                    x: point.x,
                    y: point.y,
                },
            )
        })
        .flatten()
    }

    fn feedback(
        &self,
        keys: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        allowed: DROPEFFECT,
    ) -> DROPEFFECT {
        let hit = self.hit(point);
        let (mark, folder) = hit.map_or((None, None), |d| (Some(d.mark), Some(d.folder)));
        let requested = effect(keys, allowed);
        // A drag can include thousands of paths. Check for recursive/same-folder
        // moves once per destination and modifier, rather than per pointer tick.
        let cached = self
            .last
            .borrow()
            .as_ref()
            .filter(|last| last.folder == folder && last.requested == requested)
            .map(|last| last.accepted);
        let accepted = if let Some(accepted) = cached {
            accepted
        } else {
            let accepted = folder.as_deref().map_or(DROPEFFECT_NONE, |path| {
                destination_effect(path, keys, allowed)
            });
            let data = self.data.borrow().clone();
            if let Some(data) = data {
                set_description(&data, Some(accepted), folder.as_deref());
            }
            self.last.replace(Some(Feedback {
                folder,
                requested,
                accepted,
            }));
            accepted
        };
        if accepted == DROPEFFECT_NONE {
            self.highlight(None);
        } else {
            self.highlight(mark);
        }
        accepted
    }

    fn clear(&self) {
        self.highlight(None);
        let data = self.data.take();
        if self.last.take().is_some() {
            if let Some(data) = data {
                set_description(&data, None, None);
            }
        }
    }
}

impl IDropTarget_Impl for FileDrop_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        output: *mut DROPEFFECT,
    ) -> Result<()> {
        let data = data.as_ref();
        self.data
            .replace(data.filter(|d| unsafe { offers_files(d) }).cloned());
        unsafe {
            *output = self.feedback(keys, point, *output);
            if let (Some(helper), Some(data)) = (self.helper(), data) {
                let cursor = ShellPoint {
                    x: point.x,
                    y: point.y,
                };
                let _ = helper.DragEnter(self.hwnd, data, &cursor, *output);
            }
        }
        Ok(())
    }

    fn DragOver(
        &self,
        keys: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        output: *mut DROPEFFECT,
    ) -> Result<()> {
        unsafe {
            *output = self.feedback(keys, point, *output);
            if let Some(helper) = self.helper() {
                let cursor = ShellPoint {
                    x: point.x,
                    y: point.y,
                };
                let _ = helper.DragOver(&cursor, *output);
            }
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        if let Some(helper) = self.helper() {
            unsafe {
                let _ = helper.DragLeave();
            }
        }
        self.clear();
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        output: *mut DROPEFFECT,
    ) -> Result<()> {
        let hit = self.hit(point);
        unsafe {
            let requested = hit.as_ref().map_or(DROPEFFECT_NONE, |d| {
                destination_effect(&d.folder, keys, *output)
            });
            if let (Some(helper), Some(data)) = (self.helper(), data.as_ref()) {
                let cursor = ShellPoint {
                    x: point.x,
                    y: point.y,
                };
                let _ = helper.Drop(data, &cursor, requested);
            }
            self.clear();
            *output = DROPEFFECT_NONE;
            if let (Some(hit), Some(data)) = (hit, data.as_ref()) {
                if requested != DROPEFFECT_NONE && hit.folder.is_dir() {
                    let ticket = state(|a| a.begin_file_change());
                    let candidate = move_candidate(&hit.folder, requested, data);
                    let Some(performed) =
                        shell_drop(self.hwnd, &hit.folder, data, keys, *point, requested)?
                    else {
                        return Ok(());
                    };
                    *output = performed;
                    // An optimized Shell move can report NONE. File identity and
                    // the observed final paths establish whether it really moved.
                    let record = if performed == DROPEFFECT_NONE || performed == DROPEFFECT_MOVE {
                        candidate.and_then(MoveCandidate::complete)
                    } else {
                        None
                    };
                    state(|a| {
                        if let Some(ticket) = ticket {
                            a.finish_file_change(ticket, record);
                        }
                        for i in 0..a.count {
                            if matches!(a.panes[i].location(), Location::Folder(p) if *p == hit.folder)
                            {
                                a.refresh(i, Refresh::Update);
                            }
                        }
                    });
                }
            }
        }
        Ok(())
    }
}

fn target_windows(app: &App) -> impl Iterator<Item = NativeWindow> + '_ {
    std::iter::once(app.hwnd).chain(app.panes.iter().flat_map(|pane| {
        [pane.list, list::padding_window(pane.list)]
            .into_iter()
            .filter(|hwnd| !hwnd.is_null())
    }))
}

pub(super) unsafe fn register(app: &App) -> Result<()> {
    let target: IDropTarget = FileDrop::new(HWND(app.hwnd)).into();
    for (index, window) in target_windows(app).enumerate() {
        if let Err(e) = RegisterDragDrop(HWND(window), &target) {
            for registered in target_windows(app).take(index) {
                let _ = RevokeDragDrop(HWND(registered));
            }
            return Err(e);
        }
    }
    Ok(())
}

pub(super) unsafe fn revoke(app: &App) {
    for window in target_windows(app) {
        let _ = RevokeDragDrop(HWND(window));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{chrome_paint, APP};
    use std::{collections::HashSet, fs, ptr::null_mut, time::SystemTime};
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    use windows_sys::Win32::{
        Graphics::Gdi::ClientToScreen,
        UI::{Controls::*, WindowsAndMessaging::*},
    };

    fn paths_data(path: &Path) -> IDataObject {
        let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            let item: IShellItem =
                SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None).unwrap();
            item.BindToHandler(None, &windows::Win32::UI::Shell::BHID_DataObject)
                .unwrap()
        }
    }

    unsafe fn description(data: &IDataObject) -> (i32, String, String) {
        use windows::Win32::System::{
            Memory::{GlobalLock, GlobalUnlock},
            Ole::ReleaseStgMedium,
        };
        let mut medium = data
            .GetData(&FORMATETC {
                cfFormat: RegisterClipboardFormatW(CFSTR_DROPDESCRIPTION.0) as u16,
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
                ..Default::default()
            })
            .unwrap();
        let memory = medium.u.hGlobal;
        let ptr = GlobalLock(memory).cast::<DROPDESCRIPTION>();
        assert!(!ptr.is_null());
        let desc = ptr.read_unaligned();
        let _ = GlobalUnlock(memory);
        ReleaseStgMedium(&mut medium);
        let read = |text: [u16; 260]| {
            String::from_utf16(&text[..text.iter().position(|&u| u == 0).unwrap()]).unwrap()
        };
        (desc.r#type.0, read(desc.szMessage), read(desc.szInsert))
    }

    #[test]
    fn native_folder_row_moves_and_breadcrumb_copies_files() {
        unsafe {
            OleInitialize(None).unwrap();
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let suffix = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root =
                std::env::temp_dir().join(format!("locus-drop-{}-{suffix}", std::process::id()));
            let current = root.join("current");
            let target_dir = current.join("folder");
            let source_dir = root.join("incoming");
            fs::create_dir_all(&target_dir).unwrap();
            fs::create_dir(&source_dir).unwrap();
            let source = source_dir.join("document.txt");
            fs::write(&source, b"drag test").unwrap();

            let hwnd = CreateWindowExW(
                0,
                windows_sys::core::w!("STATIC"),
                std::ptr::null(),
                WS_POPUP,
                0,
                0,
                1700,
                550,
                null_mut(),
                null_mut(),
                null_mut(),
                std::ptr::null(),
            );
            assert!(!hwnd.is_null());
            let mut app = App::new(hwnd, current);
            app.count = 1;
            app.align();
            register(&app).unwrap();
            let p = &mut app.panes[0];
            p.entries = vec![crate::model::entry(target_dir.clone(), true, None, None)].into();
            p.total = 1;
            p.show_rows(HashSet::new());
            let list = p.list;
            let mut row = RECT::default();
            assert_ne!(
                SendMessageW(list, LVM_GETITEMRECT, 0, &mut row as *mut _ as _),
                0
            );
            let mut row_point = POINT {
                x: 20,
                y: (row.top + row.bottom) / 2,
            };
            ClientToScreen(list, &mut row_point);
            chrome_paint(&mut app);
            let region = app
                .regions
                .iter()
                .find(|r| matches!(&r.action, Action::Path(0, p) if p == &root))
                .unwrap();
            let mut crumb_point = POINT {
                x: app.px(region.x + region.w / 2),
                y: app.px(region.y + region.h / 2),
            };
            ClientToScreen(hwnd, &mut crumb_point);
            APP.with(|slot| *slot.borrow_mut() = Some(app));
            let target: IDropTarget = FileDrop::new(HWND(hwnd)).into();
            let padding_hwnd = list::padding_window(list);
            assert!(!padding_hwnd.is_null());
            assert_eq!(
                RegisterDragDrop(HWND(padding_hwnd), &target)
                    .unwrap_err()
                    .code(),
                windows::Win32::Foundation::DRAGDROP_E_ALREADYREGISTERED,
            );
            let drop_at = |data: &IDataObject, pt: POINT, keys, expected| {
                let pt = POINTL { x: pt.x, y: pt.y };
                let allowed = DROPEFFECT_COPY | DROPEFFECT_MOVE;
                let mut effect = allowed;
                target.DragEnter(data, keys, pt, &mut effect).unwrap();
                assert_eq!(effect, expected);
                effect = allowed;
                target.Drop(data, keys, pt, &mut effect).unwrap();
            };
            let data = paths_data(&source);
            // Move across the targets and change modifiers while still holding
            // the mouse. This is the same public format Explorer renders.
            {
                let allowed = DROPEFFECT_MOVE | DROPEFFECT_COPY | DROPEFFECT_LINK;
                let mut accepted = allowed;
                let point = POINTL {
                    x: row_point.x,
                    y: row_point.y,
                };
                target
                    .DragEnter(&data, MK_LBUTTON, point, &mut accepted)
                    .unwrap();
                assert_eq!(
                    description(&data),
                    (DROPIMAGE_MOVE.0, "移动到 %1".into(), "folder".into())
                );
                accepted = allowed;
                target
                    .DragOver(MK_LBUTTON | MK_CONTROL, point, &mut accepted)
                    .unwrap();
                assert_eq!(
                    description(&data),
                    (DROPIMAGE_COPY.0, "复制到 %1".into(), "folder".into())
                );
                accepted = allowed;
                let point = POINTL {
                    x: crumb_point.x,
                    y: crumb_point.y,
                };
                target
                    .DragOver(MK_LBUTTON | MK_CONTROL | MK_SHIFT, point, &mut accepted)
                    .unwrap();
                assert_eq!(description(&data).0, DROPIMAGE_LINK.0);
                assert!(state(
                    |a| matches!(&a.file_drop_target, Some(Action::Path(0, path)) if path == &root)
                )
                .unwrap());
                accepted = allowed;
                let mut blank = POINT {
                    x: 20,
                    y: row.bottom + 10,
                };
                ClientToScreen(list, &mut blank);
                target
                    .DragOver(
                        MK_LBUTTON,
                        POINTL {
                            x: blank.x,
                            y: blank.y,
                        },
                        &mut accepted,
                    )
                    .unwrap();
                assert_eq!(description(&data).2, "current");
                assert!(state(|a| a.file_drop_target == Some(Action::Focus(0))).unwrap());
                accepted = allowed;
                target
                    .DragOver(
                        MK_LBUTTON,
                        POINTL {
                            x: -10000,
                            y: -10000,
                        },
                        &mut accepted,
                    )
                    .unwrap();
                assert_eq!(accepted, DROPEFFECT_NONE);
                assert_eq!(description(&data).0, DROPIMAGE_NONE.0);
                assert!(state(|a| a.file_drop_target.is_none()).unwrap());
                target.DragLeave().unwrap();
                assert_eq!(description(&data).0, DROPIMAGE_INVALID.0);
            }
            let wrapper: IDataObject =
                windows::Win32::UI::Shell::SHCreateDataObject(None, None, &data).unwrap();
            assert_ne!(
                data.cast::<IUnknown>().unwrap(),
                wrapper.cast::<IUnknown>().unwrap()
            );
            {
                let _source = LocalSource::new(vec![source.clone()], &data);
                assert!(move_candidate(&target_dir, DROPEFFECT_MOVE, &data).is_some());
                drop_at(&wrapper, row_point, MODIFIERKEYS_FLAGS(0), DROPEFFECT_MOVE);
            }
            let moved = target_dir.join("document.txt");
            assert!(!source.exists());
            assert_eq!(fs::read(&moved).unwrap(), b"drag test");
            let undo = state(|a| a.undo_record.take()).flatten().unwrap();
            undo.undo().unwrap();
            drop(undo);
            assert!(!moved.exists());
            assert_eq!(fs::read(&source).unwrap(), b"drag test");

            // A foreign drag object for the same source path must never create
            // a record, even if the local modal drag loop is still active.
            let local = paths_data(&source);
            let external = paths_data(&source);
            {
                let _source = LocalSource::new(vec![source.clone()], &local);
                assert!(move_candidate(&target_dir, DROPEFFECT_MOVE, &wrapper).is_none());
                drop_at(&external, row_point, MK_SHIFT, DROPEFFECT_MOVE);
            }
            assert!(state(|a| a.undo_record.is_none()).unwrap());
            assert!(moved.is_file());
            let copied_data = paths_data(&moved);
            {
                let _source = LocalSource::new(vec![moved.clone()], &copied_data);
                drop_at(&copied_data, crumb_point, MK_CONTROL, DROPEFFECT_COPY);
            }
            assert!(moved.is_file());
            assert_eq!(fs::read(root.join("document.txt")).unwrap(), b"drag test");
            assert!(state(|a| a.undo_record.is_none()).unwrap());
            let padding = state(|a| {
                a.settings.list_end_space = true;
                a.pane_columns(0);
                let pane = &mut a.panes[0];
                pane.entries = (0..150)
                    .map(|n| crate::model::entry(root.join(format!("item-{n}")), false, None, None))
                    .collect::<Vec<_>>()
                    .into();
                pane.show_rows(HashSet::new());
                SendMessageW(list, WM_VSCROLL, SB_BOTTOM as _, 0);
                let mut bounds = RECT::default();
                GetClientRect(list, &mut bounds);
                let inset = list::bottom_inset(list);
                assert!(inset > 0);
                let mut point = POINT {
                    x: 30,
                    y: bounds.bottom + inset / 2,
                };
                ClientToScreen(list, &mut point);
                POINTL {
                    x: point.x,
                    y: point.y,
                }
            })
            .unwrap();
            let mut accepted = DROPEFFECT_COPY;
            target
                .DragEnter(&copied_data, MK_CONTROL, padding, &mut accepted)
                .unwrap();
            assert_eq!(accepted, DROPEFFECT_COPY);
            assert!(state(|a| a.file_drop_target == Some(Action::Focus(0))).unwrap());
            assert_eq!(description(&copied_data).2, "current");
            target.DragLeave().unwrap();
            drop(target);
            state(|app| revoke(app));
            DestroyWindow(hwnd);
            APP.with(|slot| slot.borrow_mut().take());
            fs::remove_dir_all(&root).unwrap();
            OleUninitialize();
        }
    }

    #[test]
    fn move_copy_and_recursive_targets_follow_the_allowed_effects() {
        let all = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
        let no_keys = MODIFIERKEYS_FLAGS(0);
        assert_eq!(effect(no_keys, all), DROPEFFECT_MOVE);
        assert_eq!(effect(MK_CONTROL, all), DROPEFFECT_COPY);
        assert_eq!(effect(MK_CONTROL | MK_SHIFT, all), DROPEFFECT_LINK);
        assert_eq!(effect(MK_SHIFT, DROPEFFECT_COPY), DROPEFFECT_COPY);
        let folder = Path::new(r"C:\source\folder");
        unsafe {
            OleInitialize(None).unwrap();
        }
        let data =
            unsafe { windows::Win32::UI::Shell::SHCreateDataObject(None, None, None).unwrap() };
        let source = LocalSource::new(vec![folder.into()], &data);
        assert_eq!(
            destination_effect(&folder.join("child"), no_keys, all),
            DROPEFFECT_NONE
        );
        assert_eq!(destination_effect(folder, MK_CONTROL, all), DROPEFFECT_NONE);
        assert_eq!(
            destination_effect(folder.parent().unwrap(), no_keys, all),
            DROPEFFECT_NONE
        );
        drop(source);
        drop(data);
        unsafe {
            OleUninitialize();
        }
    }
}
