pub(crate) mod cascade;
pub(crate) mod worker;
use std::{
    io,
    os::windows::ffi::OsStrExt,
    path::{Component, Path, PathBuf, Prefix},
    ptr,
};
use windows::{
    core::{Interface, Result as WinResult, PCSTR, PCWSTR, PSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER},
        UI::{
            Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT},
            Shell::{
                BHID_SFObject, Common::ITEMIDLIST, DefSubclassProc, ExplorerBrowser, IContextMenu,
                IContextMenu2, IContextMenu3, IExplorerBrowser, IFolderView, ILFindLastID,
                IResultsFolder, IShellFolder, IShellItem, IShellView, RemoveWindowSubclass,
                SHBindToParent, SHCreateItemFromParsingName, SHParseDisplayName, SetWindowSubclass,
                ShellExecuteW, CMF_CANRENAME, CMF_EXTENDEDVERBS, CMF_NORMAL, CMF_OPTIMIZEFORINVOKE,
                CMIC_MASK_CONTROL_DOWN, CMIC_MASK_PTINVOKE, CMIC_MASK_SHIFT_DOWN,
                CMINVOKECOMMANDINFOEX, EBF_NONE, EBO_NOPERSISTVIEWSTATE, GCS_VERBW,
                SEE_MASK_UNICODE, SVGIO_BACKGROUND,
            },
            WindowsAndMessaging::{
                CreatePopupMenu, DestroyMenu, TrackPopupMenuEx, HMENU, SW_SHOWNORMAL,
                TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM,
                WM_MENUCHAR,
            },
        },
    },
};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HGLOBAL},
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
        Ole::CF_UNICODETEXT,
    },
};

#[derive(Debug, PartialEq, Eq)]
pub enum MenuAction {
    None,
    Changed,
    Rename,
    Open,
    Reveal,
    Invoke(InvokeCall),
}

/// A Shell command captured on the UI thread and carried to the worker STA.
/// The marshaled stream keeps the exact menu offsets, including verbs that
/// third-party extensions never expose by name.
#[derive(Debug, PartialEq, Eq)]
pub struct InvokeCall {
    pub stream: isize,
    pub offset: usize,
    pub directory: PathBuf,
    pub point: Option<(i32, i32)>,
    pub modifiers: u32,
}

pub fn modifier_mask() -> u32 {
    let mut mask = 0;
    unsafe {
        if GetKeyState(VK_CONTROL.0 as i32) < 0 {
            mask |= CMIC_MASK_CONTROL_DOWN;
        }
        if GetKeyState(VK_SHIFT.0 as i32) < 0 {
            mask |= CMIC_MASK_SHIFT_DOWN;
        }
    }
    mask
}

pub fn marshal_call(
    context: &IContextMenu,
    offset: usize,
    directory: &Path,
    point: Option<POINT>,
    modifiers: u32,
) -> Result<InvokeCall, String> {
    use windows::Win32::System::Com::Marshal::CoMarshalInterThreadInterfaceInStream;
    let stream = unsafe { CoMarshalInterThreadInterfaceInStream(&IContextMenu::IID, context) }
        .map_err(|e| format!("无法转交此系统命令：{e}"))?;
    // The worker releases the stream; this thread must not drop its reference.
    let stream = std::mem::ManuallyDrop::new(stream);
    Ok(InvokeCall {
        stream: stream.as_raw() as isize,
        offset,
        directory: directory.to_owned(),
        point: point.map(|p| (p.x, p.y)),
        modifiers,
    })
}

const FIRST_COMMAND: u32 = 1;
const LAST_COMMAND: u32 = 0x7fff;
const REVEAL_COMMAND: u32 = LAST_COMMAND + 1;

struct ClipboardText(HGLOBAL);

impl ClipboardText {
    unsafe fn from_utf16(mut text: Vec<u16>) -> io::Result<Self> {
        text.push(0);
        let handle = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(text.as_slice()));
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let block = Self(handle);
        let destination = GlobalLock(handle).cast::<u16>();
        if destination.is_null() {
            return Err(io::Error::last_os_error());
        }
        ptr::copy_nonoverlapping(text.as_ptr(), destination, text.len());
        GlobalUnlock(handle);
        Ok(block)
    }
    unsafe fn from_paths<'a>(paths: impl IntoIterator<Item = &'a Path>) -> io::Result<Self> {
        let mut text = Vec::new();
        for (index, path) in paths.into_iter().enumerate() {
            if index > 0 {
                text.extend([u16::from(b'\r'), u16::from(b'\n')]);
            }
            text.extend(path.as_os_str().encode_wide());
        }
        Self::from_utf16(text)
    }
    unsafe fn from_names<'a>(paths: impl IntoIterator<Item = &'a Path>) -> io::Result<Self> {
        let mut text = Vec::new();
        for (index, path) in paths.into_iter().enumerate() {
            if index > 0 {
                text.extend([u16::from(b'\r'), u16::from(b'\n')]);
            }
            text.extend(path.file_name().unwrap_or(path.as_os_str()).encode_wide());
        }
        Self::from_utf16(text)
    }
}

impl Drop for ClipboardText {
    fn drop(&mut self) {
        unsafe { GlobalFree(self.0) };
    }
}

pub unsafe fn copy_path_text(
    owner: windows_sys::Win32::Foundation::HWND,
    path: &Path,
) -> Result<(), String> {
    copy_path_lines(owner, [path])
}

pub unsafe fn copy_paths_text(
    owner: windows_sys::Win32::Foundation::HWND,
    paths: &[PathBuf],
) -> Result<(), String> {
    match paths {
        [] => Err("没有可复制的路径".into()),
        [path] => copy_path_text(owner, path),
        _ => copy_path_lines(owner, paths.iter().map(PathBuf::as_path)),
    }
}

unsafe fn copy_path_lines<'a>(
    owner: windows_sys::Win32::Foundation::HWND,
    paths: impl IntoIterator<Item = &'a Path>,
) -> Result<(), String> {
    // Prepare all paths before opening or clearing the user's clipboard.
    let text = ClipboardText::from_paths(paths).map_err(|e| format!("无法复制路径（{e}）"))?;
    set_clipboard_text(owner, text, "路径")
}

pub unsafe fn copy_names_text(
    owner: windows_sys::Win32::Foundation::HWND,
    paths: &[PathBuf],
) -> Result<(), String> {
    if paths.is_empty() {
        return Err("没有可复制的名称".into());
    }
    let text = ClipboardText::from_names(paths.iter().map(PathBuf::as_path))
        .map_err(|e| format!("无法复制名称（{e}）"))?;
    set_clipboard_text(owner, text, "名称")
}

unsafe fn set_clipboard_text(
    owner: windows_sys::Win32::Foundation::HWND,
    text: ClipboardText,
    label: &str,
) -> Result<(), String> {
    let failed = |error: io::Error| format!("无法复制{label}（{error}）");
    if owner.is_null() {
        return Err(format!("无法复制{label}，窗口不可用"));
    }
    if OpenClipboard(owner) == 0 {
        return Err(failed(io::Error::last_os_error()));
    }
    let result =
        if EmptyClipboard() != 0 && !SetClipboardData(CF_UNICODETEXT.into(), text.0).is_null() {
            std::mem::forget(text); // Windows owns the allocation after SetClipboardData succeeds.
            Ok(())
        } else {
            Err(failed(io::Error::last_os_error()))
        };
    if CloseClipboard() == 0 && result.is_ok() {
        return Err(failed(io::Error::last_os_error()));
    }
    result
}

pub fn open_terminal(directory: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    let dir = directory.to_string_lossy().into_owned();
    // Prefer Windows Terminal; fall back to a PowerShell console in the same folder.
    let terminal = std::process::Command::new("wt.exe")
        .arg("-d")
        .arg(directory)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn();
    if terminal.is_ok() {
        return Ok(());
    }
    std::process::Command::new("powershell.exe")
        .arg("-NoExit")
        .arg("-Command")
        .arg(format!("Set-Location -LiteralPath '{}'", dir.replace('\'', "''")))
        .current_dir(directory)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法打开终端（{e}）"))
}

fn wide(path: &Path) -> Vec<u16> {
    // std::fs::canonicalize returns Win32 extended paths; the Shell namespace
    // parser expects drive/UNC display names. Keep arbitrary UTF-16 intact.
    let text = path.as_os_str().encode_wide();
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            Prefix::VerbatimDisk(_) => return text.skip(4).chain(Some(0)).collect(),
            Prefix::VerbatimUNC(_, _) => {
                return [b'\\' as u16; 2]
                    .into_iter()
                    .chain(text.skip(8))
                    .chain(Some(0))
                    .collect();
            }
            _ => {}
        }
    }
    text.chain(Some(0)).collect()
}

pub fn open(hwnd: isize, path: &Path) -> Result<(), String> {
    let file = wide(path);
    let parent = path.parent().map(wide);
    let directory = parent
        .as_ref()
        .map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr()));
    let result = unsafe {
        ShellExecuteW(
            Some(HWND(hwnd as _)),
            PCWSTR::null(),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            directory,
            SW_SHOWNORMAL,
        )
    }
    .0 as isize;
    if result > 32 {
        Ok(())
    } else {
        Err(format!(
            "无法打开 {}（Windows Shell 错误 {result}）",
            path.display()
        ))
    }
}

struct Pidl(*mut ITEMIDLIST);

impl Pidl {
    fn parse(path: &Path) -> WinResult<Self> {
        let text = wide(path);
        let mut pidl = ptr::null_mut();
        unsafe { SHParseDisplayName(PCWSTR(text.as_ptr()), None, &mut pidl, 0, None)? };
        Ok(Self(pidl))
    }
}

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

struct Popup(HMENU);

impl Drop for Popup {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}

struct ResultsView(IExplorerBrowser);

impl Drop for ResultsView {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Destroy();
        }
    }
}

struct Menu {
    popup: Popup,
    context: IContextMenu,
    _results: Option<ResultsView>,
}

fn item_menu(owner: HWND, paths: &[PathBuf]) -> WinResult<(IContextMenu, Option<ResultsView>)> {
    let ids: Vec<Pidl> = paths
        .iter()
        .map(|path| Pidl::parse(path))
        .collect::<WinResult<_>>()?;
    unsafe {
        if paths.iter().all(|path| path.parent() == paths[0].parent()) {
            let parent: IShellFolder = SHBindToParent(ids[0].0, None)?;
            let children: Vec<_> = ids
                .iter()
                .map(|id| ILFindLastID(id.0).cast_const())
                .collect();
            Ok((parent.GetUIObjectOf(owner, &children, None)?, None))
        } else {
            // Give cross-directory search hits a common virtual parent. Using
            // children from different physical folders would target wrong files.
            let browser: IExplorerBrowser =
                CoCreateInstance(&ExplorerBrowser, None, CLSCTX_INPROC_SERVER)?;
            browser.SetOptions(EBO_NOPERSISTVIEWSTATE)?;
            browser.Initialize(owner, &RECT::default(), None)?;
            let browser = ResultsView(browser);
            browser.0.FillFromObject(None, EBF_NONE)?;
            let view: IFolderView = browser.0.GetCurrentView()?;
            let folder: IShellFolder = view.GetFolder()?;
            let results: IResultsFolder = folder.cast()?;
            let mut children = Vec::with_capacity(ids.len());
            for id in &ids {
                let mut child = ptr::null_mut();
                results.AddIDList(id.0, Some(&mut child))?;
                children.push(Pidl(child));
            }
            let children: Vec<_> = children.iter().map(|id| id.0.cast_const()).collect();
            Ok((folder.GetUIObjectOf(owner, &children, None)?, Some(browser)))
        }
    }
}

fn background_menu(owner: HWND, directory: &Path) -> WinResult<IContextMenu> {
    let text = wide(directory);
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(text.as_ptr()), None)?;
        let folder: IShellFolder = item.BindToHandler(None, &BHID_SFObject)?;
        folder
            .CreateViewObject::<IShellView>(owner)
            .and_then(|view| view.GetItemObject(SVGIO_BACKGROUND))
            .or_else(|_| folder.CreateViewObject(owner))
    }
}

struct MenuMessages {
    v3: Option<IContextMenu3>,
    v2: Option<IContextMenu2>,
}

unsafe extern "system" fn forward_menu(
    hwnd: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    // WM_DRAWITEM and WM_MEASUREITEM also reach owner-drawn controls. A
    // menu's wParam is zero; foreign controls must reach the normal wndproc.
    let menu_message = match message {
        WM_DRAWITEM | WM_MEASUREITEM => wp.0 == 0,
        WM_INITMENUPOPUP | WM_MENUCHAR => true,
        _ => false,
    };
    unsafe {
        if menu_message {
            let messages = &*(data as *const MenuMessages);
            if let Some(result) = messages.handle(message, wp, lp) {
                return result;
            }
        }
        DefSubclassProc(hwnd, message, wp, lp)
    }
}

impl MenuMessages {
    fn new(context: &IContextMenu) -> Self {
        Self {
            v3: context.cast().ok(),
            v2: context.cast().ok(),
        }
    }
    unsafe fn handle(&self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if let Some(context) = &self.v3 {
            let mut result = LRESULT::default();
            context
                .HandleMenuMsg2(msg, wp, lp, Some(&mut result))
                .ok()
                .map(|_| result)
        } else if msg != WM_MENUCHAR {
            self.v2
                .as_ref()?
                .HandleMenuMsg(msg, wp, lp)
                .ok()
                .map(|_| LRESULT((msg != WM_INITMENUPOPUP) as isize))
        } else {
            None
        }
    }
}

fn command_name(context: &IContextMenu, offset: usize) -> Option<String> {
    let mut buffer = [0u16; 128];
    let result = unsafe {
        context.GetCommandString(
            offset,
            GCS_VERBW,
            None,
            PSTR(buffer.as_mut_ptr().cast()),
            buffer.len() as u32,
        )
    };
    result.ok()?;
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]).to_ascii_lowercase())
}

unsafe fn track_context_menu(
    owner: HWND,
    context: &IContextMenu,
    menu: HMENU,
    x: i32,
    y: i32,
) -> Result<u32, String> {
    let messages = MenuMessages::new(context);
    let id = &messages as *const _ as usize;
    if !SetWindowSubclass(owner, Some(forward_menu), id, id).as_bool() {
        return Err("无法接收 Windows 菜单消息".into());
    }
    let choice = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, x, y, owner, None).0;
    let _ = RemoveWindowSubclass(owner, Some(forward_menu), id);
    Ok(choice as u32)
}

pub(crate) fn file_data_object(paths: &[PathBuf]) -> WinResult<windows::Win32::System::Com::IDataObject> {
    use windows::Win32::UI::Shell::{BHID_DataObject, SHCreateShellItemArrayFromIDLists};
    let items: Vec<_> = paths.iter().map(|p| Pidl::parse(p)).collect::<WinResult<_>>()?;
    let ids: Vec<_> = items.iter().map(|id| id.0.cast_const()).collect();
    unsafe { SHCreateShellItemArrayFromIDLists(&ids)?.BindToHandler(None, &BHID_DataObject) }
}

unsafe fn extension_context(
    directory: &Path,
    paths: &[PathBuf],
    id: &str,
) -> WinResult<IContextMenu> {
    use windows::Win32::{
        System::{
            Com::CLSIDFromString,
            Registry::{RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CLASSES_ROOT, KEY_READ},
        },
        UI::Shell::IShellExtInit,
    };
    let clsid = CLSIDFromString(PCWSTR(crate::app::wide(id).as_ptr()))?;
    let extension: IShellExtInit = CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER)?;
    struct ClassKey(HKEY);
    impl Drop for ClassKey {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }
    let class = crate::extensions::class_for(paths.first().map(PathBuf::as_path));
    let mut key = ClassKey(HKEY::default());
    let class_key = RegOpenKeyExW(
        HKEY_CLASSES_ROOT,
        PCWSTR(crate::app::wide(&class).as_ptr()),
        None,
        KEY_READ,
        &mut key.0,
    )
    .is_ok()
    .then_some(key.0);
    if paths.is_empty() {
        let folder = Pidl::parse(directory)?;
        extension.Initialize(Some(folder.0), None, class_key)?;
    } else {
        let data = file_data_object(paths)?;
        extension.Initialize(None, &data, class_key)?;
    }
    extension.cast()
}

fn remove_explorer_view_commands(menu: HMENU, context: &IContextMenu) {
    // These commands only configure the Shell's own view. Locus owns the
    // visible list and exposes its sort order in its column headers.
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DeleteMenu, GetMenuItemCount, GetMenuItemInfoW, MENUITEMINFOW, MF_BYPOSITION, MIIM_ID,
        MIIM_SUBMENU,
    };
    unsafe {
        for position in (0..GetMenuItemCount(menu.0)).rev() {
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_ID | MIIM_SUBMENU,
                ..Default::default()
            };
            if GetMenuItemInfoW(menu.0, position as u32, 1, &mut item) == 0
                || item.hSubMenu.is_null()
                || !(FIRST_COMMAND..=LAST_COMMAND).contains(&item.wID)
            {
                continue;
            }
            if matches!(
                command_name(context, (item.wID - FIRST_COMMAND) as usize).as_deref(),
                Some("view" | "arrange" | "groupby")
            ) {
                DeleteMenu(menu.0, position as u32, MF_BYPOSITION);
            }
        }
    }
}

fn build_menu(
    owner: HWND,
    directory: &Path,
    paths: &[PathBuf],
    for_verb: bool,
) -> Result<Menu, String> {
    let (context, results) = if paths.is_empty() {
        background_menu(owner, directory).map(|context| (context, None))
    } else {
        item_menu(owner, paths)
    }
    .map_err(|e| format!("无法取得该位置的 Windows 右键菜单：{e}"))?;

    unsafe {
        let popup = Popup(CreatePopupMenu().map_err(|e| e.to_string())?);
        // Keyboard shortcuts already name a canonical verb. Shell extensions
        // can skip the work of constructing unrelated menu items in this case.
        let mut flags = if for_verb {
            CMF_OPTIMIZEFORINVOKE
        } else {
            CMF_NORMAL
        };
        if paths.len() == 1 {
            flags |= CMF_CANRENAME;
        }
        if GetKeyState(VK_SHIFT.0 as i32) < 0 {
            flags |= CMF_EXTENDEDVERBS;
        }
        context
            .QueryContextMenu(popup.0, 0, FIRST_COMMAND, LAST_COMMAND, flags)
            .ok()
            .map_err(|e| format!("无法加载 Windows 右键菜单：{e}"))?;
        if paths.is_empty() && !for_verb {
            remove_explorer_view_commands(popup.0, &context);
        }
        Ok(Menu {
            popup,
            context,
            _results: results,
        })
    }
}

fn add_reveal_command(menu: HMENU) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetMenuItemCount, InsertMenuW, MF_BYPOSITION, MF_SEPARATOR, MF_STRING,
    };
    unsafe {
        if GetMenuItemCount(menu.0) > 0 {
            InsertMenuW(menu.0, 0, MF_BYPOSITION | MF_SEPARATOR, 0, ptr::null());
        }
        if InsertMenuW(
            menu.0,
            0,
            MF_BYPOSITION | MF_STRING,
            REVEAL_COMMAND as usize,
            windows_sys::core::w!("打开所在文件夹\tCtrl+Enter"),
        ) == 0
        {
            return Err("无法添加打开所在文件夹命令".into());
        }
    }
    Ok(())
}

/// Coordinates are screen coordinates.
///
/// # Safety
/// The owner must be a live window on the calling thread, which must have
/// an OLE single-threaded apartment.
pub unsafe fn context_menu(
    hwnd: isize,
    directory: &Path,
    paths: &[PathBuf],
    can_reveal: bool,
    x: i32,
    y: i32,
) -> Result<MenuAction, String> {
    let owner = HWND(hwnd as _);
    let menu = match build_menu(owner, directory, paths, false) {
        Ok(menu) => menu,
        Err(_) if can_reveal => {
            // A stale index entry can outlive its file. Its parent may still be available.
            let popup = Popup(CreatePopupMenu().map_err(|e| e.to_string())?);
            add_reveal_command(popup.0)?;
            let choice = TrackPopupMenuEx(
                popup.0,
                (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                x,
                y,
                owner,
                None,
            );
            return Ok(if choice.0 as u32 == REVEAL_COMMAND {
                MenuAction::Reveal
            } else {
                MenuAction::None
            });
        }
        Err(error) => return Err(error),
    };
    if can_reveal {
        add_reveal_command(menu.popup.0)?;
    }
    let context = &menu.context;
    unsafe {
        let command = track_context_menu(owner, context, menu.popup.0, x, y)?;
        if command == 0 {
            return Ok(MenuAction::None);
        }
        if can_reveal && command as u32 == REVEAL_COMMAND {
            return Ok(MenuAction::Reveal);
        }
        let offset = command as usize - FIRST_COMMAND as usize;
        match (paths, command_name(context, offset).as_deref()) {
            ([_], Some("rename")) => return Ok(MenuAction::Rename),
            ([path], Some("open")) if path.is_dir() => return Ok(MenuAction::Open),
            ([], Some("refresh")) => return Ok(MenuAction::Changed),
            _ => {}
        }
        let working_dir = paths.first().and_then(|p| p.parent()).unwrap_or(directory);
        // Cross-directory selections ride a temporary ExplorerBrowser that
        // dies with this menu; only self-contained contexts may travel.
        if menu._results.is_none() {
            if let Ok(call) = marshal_call(
                context,
                offset,
                working_dir,
                Some(POINT { x, y }),
                modifier_mask(),
            ) {
                return Ok(MenuAction::Invoke(call));
            }
        }
        invoke(
            context,
            owner,
            working_dir,
            PCSTR(offset as _),
            PCWSTR(offset as _),
            Some(POINT { x, y }),
            modifier_mask(),
        )?;
        Ok(MenuAction::Changed)
    }
}

fn check_paste_sequence(queued: u32, current: u32) -> Result<(), String> {
    if queued == 0 || queued != current {
        return Err("剪贴板已更改或不可用，已取消粘贴。请重新复制后再试。".into());
    }
    Ok(())
}

#[test]
fn queued_paste_requires_the_original_clipboard() {
    assert!(check_paste_sequence(42, 42).is_ok());
    assert!(check_paste_sequence(42, 43).is_err());
    assert!(check_paste_sequence(0, 0).is_err());
    assert!(check_paste_sequence(42, 0).is_err());
}

/// Invoke a canonical Shell verb for the selection, or for the folder
/// background if the selection is empty.
///
/// # Safety
/// The caller must satisfy the same HWND and OLE requirements as context_menu.
pub unsafe fn verb(
    hwnd: isize,
    directory: &Path,
    paths: &[PathBuf],
    verb: &str,
    modifiers: u32,
    paste_sequence: Option<u32>,
) -> Result<(), String> {
    let owner = HWND(hwnd as _);
    let ansi = std::ffi::CString::new(verb).map_err(|e| e.to_string())?;
    let unicode: Vec<_> = verb.encode_utf16().chain(Some(0)).collect();
    let menu = build_menu(owner, directory, paths, true)?;
    let working_dir = paths.first().and_then(|p| p.parent()).unwrap_or(directory);
    // Building the menu may itself run slow third-party shell extensions.
    if let Some(queued) = paste_sequence {
        check_paste_sequence(queued, unsafe {
            windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber()
        })?;
    }
    unsafe {
        invoke(
            &menu.context,
            owner,
            working_dir,
            PCSTR(ansi.as_ptr().cast()),
            PCWSTR(unicode.as_ptr()),
            None,
            modifiers,
        )
    }
}

unsafe fn invoke(
    context: &IContextMenu,
    owner: HWND,
    directory: &Path,
    ansi: PCSTR,
    unicode: PCWSTR,
    position: Option<POINT>,
    modifiers: u32,
) -> Result<(), String> {
    let working_dir = wide(directory);
    unsafe {
        let mut mask = SEE_MASK_UNICODE | modifiers;
        if position.is_some() {
            mask |= CMIC_MASK_PTINVOKE;
        }
        let info = CMINVOKECOMMANDINFOEX {
            cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
            fMask: mask,
            hwnd: owner,
            lpVerb: ansi,
            lpVerbW: unicode,
            lpDirectoryW: PCWSTR(working_dir.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ptInvoke: position.unwrap_or_default(),
            ..Default::default()
        };
        context
            .InvokeCommand((&info as *const CMINVOKECOMMANDINFOEX).cast())
            .map_err(|e| format!("Windows 未能执行此命令：{e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        System::Ole::{OleInitialize, OleUninitialize},
        UI::WindowsAndMessaging::{GetDesktopWindow, GetMenuItemCount, GetMenuItemID},
    };
    use windows_sys::Win32::System::Memory::GlobalSize;

    #[test]
    fn clipboard_path_keeps_exact_windows_text_and_null_terminator() {
        use std::{ffi::OsString, os::windows::ffi::OsStringExt};

        let mut units: Vec<u16> = r"\\?\UNC\server\共享 文件\🎵".encode_utf16().collect();
        units.push(0xd800);
        let path = PathBuf::from(OsString::from_wide(&units));
        units.push(0);
        unsafe {
            let block = ClipboardText::from_paths([path.as_path()]).unwrap();
            assert!(GlobalSize(block.0) >= std::mem::size_of_val(units.as_slice()));
            let pointer = GlobalLock(block.0).cast::<u16>();
            assert!(!pointer.is_null());
            assert_eq!(std::slice::from_raw_parts(pointer, units.len()), units);
            GlobalUnlock(block.0);
        }
    }

    #[test]
    fn copy_paths_joins_the_selection_with_windows_line_endings() {
        let paths = [
            Path::new(r"C:\音乐\🌙.mp3"),
            Path::new(r"\\server\资料\工作 表"),
        ];
        let expected: Vec<u16> = "C:\\音乐\\🌙.mp3\r\n\\\\server\\资料\\工作 表\0"
            .encode_utf16()
            .collect();
        unsafe {
            let block = ClipboardText::from_paths(paths).unwrap();
            assert!(GlobalSize(block.0) >= std::mem::size_of_val(expected.as_slice()));
            let pointer = GlobalLock(block.0).cast::<u16>();
            assert!(!pointer.is_null());
            assert_eq!(
                std::slice::from_raw_parts(pointer, expected.len()),
                expected
            );
            GlobalUnlock(block.0);
            assert_eq!(
                copy_paths_text(ptr::null_mut(), &[]).unwrap_err(),
                "没有可复制的路径"
            );
        }
    }

    #[test]
    fn shell_provides_real_item_selection_and_background_menus() {
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe { OleUninitialize() };
            }
        }
        unsafe { OleInitialize(None).unwrap() };
        let _apartment = Apartment;
        let owner = unsafe { GetDesktopWindow() };
        let here = PathBuf::from(file!()).canonicalize().unwrap();
        let dir = here.parent().unwrap();
        let sibling = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path != &here)
            .unwrap();
        let selected = [here.clone(), sibling];
        let mixed = [here.clone(), dir.to_owned()];
        for (paths, expected) in [
            (&selected[..1], "rename"),
            (&selected[..], "copy"),
            (&mixed[..], "copy"),
            (&[][..], "refresh"),
        ] {
            let menu = build_menu(owner, dir, paths, false).unwrap();
            unsafe {
                let found = (0..GetMenuItemCount(Some(menu.popup.0)))
                    .map(|i| GetMenuItemID(menu.popup.0, i))
                    .filter(|id| (FIRST_COMMAND..=LAST_COMMAND).contains(id))
                    .filter_map(|id| command_name(&menu.context, (id - FIRST_COMMAND) as usize))
                    .any(|verb| verb == expected);
                assert!(found, "missing {expected} in menu for {paths:?}");
                if paths.len() == 1 {
                    add_reveal_command(menu.popup.0).unwrap();
                    assert_eq!(GetMenuItemID(menu.popup.0, 0), REVEAL_COMMAND);
                }
            }
        }
    }

    #[test]
    fn installed_seven_zip_handler_builds_its_real_commands_for_a_selection() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetMenuItemCount, GetMenuItemID, GetMenuStringW, GetSubMenu, MF_BYPOSITION,
        };
        // Machines without this optional integration can still run the native suite.
        if !crate::extensions::installed()
            .iter()
            .any(|ext| ext.id == crate::extensions::SEVEN_ZIP)
        {
            return;
        }
        unsafe fn inspect(menu: HMENU, labels: &mut Vec<String>, ids: &mut Vec<u32>) {
            for index in 0..GetMenuItemCount(menu.0) {
                let mut buf = [0u16; 512];
                let n = GetMenuStringW(
                    menu.0,
                    index as _,
                    buf.as_mut_ptr(),
                    buf.len() as _,
                    MF_BYPOSITION,
                );
                if n > 0 {
                    labels.push(String::from_utf16_lossy(&buf[..n as usize]));
                }
                let child = GetSubMenu(menu.0, index);
                if !child.is_null() {
                    inspect(HMENU(child), labels, ids);
                } else {
                    let id = GetMenuItemID(menu.0, index);
                    if (FIRST_COMMAND..=LAST_COMMAND).contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        unsafe {
            OleInitialize(None).unwrap();
            let path = std::path::absolute(file!()).unwrap();
            let context = extension_context(
                path.parent().unwrap(),
                std::slice::from_ref(&path),
                crate::extensions::SEVEN_ZIP,
            )
            .unwrap();
            let menu = Popup(CreatePopupMenu().unwrap());
            context
                .QueryContextMenu(menu.0, 0, FIRST_COMMAND, LAST_COMMAND, CMF_NORMAL)
                .ok()
                .unwrap();
            let mut labels = Vec::new();
            let mut ids = Vec::new();
            inspect(menu.0, &mut labels, &mut ids);
            assert!(
                ids.len() >= 2
                    && labels
                        .iter()
                        .any(|s| s.contains("7z") || s.contains("7-Zip")),
                "{labels:?}"
            );
            drop((menu, context));
            OleUninitialize();
        }
    }
}
