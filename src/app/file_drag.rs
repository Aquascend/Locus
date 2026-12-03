use super::file_drop::LocalSource;
mod picture;
pub(super) use picture::DragPicture;
use crate::{archive::DragExport, shell};
use std::{mem::ManuallyDrop, os::windows::ffi::OsStrExt, path::PathBuf, ptr, sync::OnceLock};
use windows::{
    core::{
        implement, w, Error, IUnknownImpl, Interface, Ref, Result, BOOL, GUID, HRESULT, PCWSTR,
    },
    Win32::{
        Foundation::*,
        System::{
            Com::{
                CoCreateGuid, IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC,
                IEnumSTATDATA, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0,
                TYMED_HGLOBAL,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
            Ole::{
                ReleaseStgMedium, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK,
                DROPEFFECT_MOVE,
            },
        },
        UI::Shell::{
            DragQueryFileW, SHCreateDataObject, SHCreateStdEnumFmtEtc, CFSTR_PREFERREDDROPEFFECT,
            DROPFILES, HDROP,
        },
    },
};

fn format(id: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: id,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}

// The allocation is movable, unlocked and read-only after construction. Its
// lifetime may span apartments when an asynchronous target retains a medium.
struct GlobalBlock(usize);

impl GlobalBlock {
    fn new(bytes: usize, write: impl FnOnce(*mut u8)) -> Result<Self> {
        unsafe {
            let handle = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
            let block = Self(handle.0 as usize);
            let data = GlobalLock(handle);
            if data.is_null() {
                return Err(Error::from_thread());
            }
            write(data.cast());
            let _ = GlobalUnlock(handle);
            Ok(block)
        }
    }

    fn handle(&self) -> HGLOBAL {
        HGLOBAL(self.0 as _)
    }
}

impl Drop for GlobalBlock {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(Some(self.handle()));
        }
    }
}

pub(super) fn set_bytes(data: &IDataObject, name: PCWSTR, bytes: &[u8]) -> Result<u16> {
    unsafe {
        let id = RegisterClipboardFormatW(name);
        if id == 0 {
            return Err(Error::from_thread());
        }
        let block = GlobalBlock::new(bytes.len(), |p| {
            ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len())
        })?;
        let medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 {
                hGlobal: block.handle(),
            },
            ..Default::default()
        };
        data.SetData(&format(id as u16), &medium, true)?;
        std::mem::forget(block);
        Ok(id as u16)
    }
}

fn preferred(data: &IDataObject, effect: DROPEFFECT) -> Result<()> {
    set_bytes(data, CFSTR_PREFERREDDROPEFFECT, &effect.0.to_le_bytes()).map(|_| ())
}

fn read_global<T>(
    data: &IDataObject,
    id: u16,
    read: impl FnOnce(HGLOBAL) -> Option<T>,
) -> Option<T> {
    unsafe {
        let mut medium = data.GetData(&format(id)).ok()?;
        let value = if medium.tymed == TYMED_HGLOBAL.0 as u32 && !medium.u.hGlobal.0.is_null() {
            read(medium.u.hGlobal)
        } else {
            None
        };
        ReleaseStgMedium(&mut medium);
        value
    }
}

fn single_drop_name(data: &IDataObject) -> Option<Vec<u16>> {
    read_global(data, CF_HDROP.0, |block| unsafe {
        let files = HDROP(block.0);
        if DragQueryFileW(files, u32::MAX, None) != 1 {
            return None;
        }
        let len = DragQueryFileW(files, 0, None);
        if !(1..=32767).contains(&len) {
            return None;
        }
        let mut name = vec![0; len as usize + 1];
        (DragQueryFileW(files, 0, Some(&mut name)) == len).then_some(name)
    })
}

#[derive(Clone, Copy)]
pub(super) struct DragStamp {
    format_id: u16,
    value: GUID,
}

impl DragStamp {
    pub(super) fn publish(data: &IDataObject) -> Option<Self> {
        let value = unsafe { CoCreateGuid().ok()? };
        let format_id = set_bytes(
            data,
            w!("Locus.FileDrag.v1"),
            &value.to_u128().to_le_bytes(),
        )
        .ok()?;
        Some(Self { format_id, value })
    }

    // OLE may give a target a wrapper rather than the original interface pointer.
    // Both the current private stamp and the source's exact single HDROP name must survive.
    pub(super) fn matches(self, incoming: &IDataObject, original: &IDataObject) -> bool {
        let value = read_global(incoming, self.format_id, |block| unsafe {
            if GlobalSize(block) < 16 {
                return None;
            }
            let p = GlobalLock(block).cast::<[u8; 16]>();
            if p.is_null() {
                return None;
            }
            let bytes = p.read_unaligned();
            let _ = GlobalUnlock(block);
            Some(bytes)
        });
        value == Some(self.value.to_u128().to_le_bytes())
            && single_drop_name(original)
                .is_some_and(|name| single_drop_name(incoming).as_deref() == Some(name.as_slice()))
    }
}

fn hdrop(paths: &[PathBuf]) -> Result<GlobalBlock> {
    let mut names = Vec::new();
    for path in paths {
        names.extend(path.as_os_str().encode_wide());
        names.push(0);
    }
    names.push(0);
    let offset = size_of::<DROPFILES>();
    GlobalBlock::new(offset + size_of_val(names.as_slice()), |p| unsafe {
        p.cast::<DROPFILES>().write_unaligned(DROPFILES {
            pFiles: offset as u32,
            fWide: true.into(),
            ..Default::default()
        });
        ptr::copy_nonoverlapping(names.as_ptr(), p.add(offset).cast(), names.len());
    })
}

#[implement(IDataObject)]
struct ArchiveFiles {
    export: DragExport,
    block: OnceLock<Result<GlobalBlock>>,
}

impl IDataObject_Impl for ArchiveFiles_Impl {
    fn GetData(&self, request: *const FORMATETC) -> Result<STGMEDIUM> {
        self.QueryGetData(request).ok()?;
        let block = self
            .block
            .get_or_init(|| {
                let paths = self
                    .export
                    .paths()
                    .map_err(|message| Error::new(E_FAIL, message))?;
                hdrop(paths)
            })
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 {
                hGlobal: block.handle(),
            },
            // ReleaseStgMedium releases this reference; the last consumer then
            // releases both the global allocation and its extracted files.
            pUnkForRelease: ManuallyDrop::new(Some(self.to_interface())),
        })
    }

    fn QueryGetData(&self, request: *const FORMATETC) -> HRESULT {
        let Some(request) = (unsafe { request.as_ref() }) else {
            return E_POINTER;
        };
        if request.cfFormat != CF_HDROP.0 {
            DV_E_FORMATETC
        } else if request.dwAspect != DVASPECT_CONTENT.0 {
            DV_E_DVASPECT
        } else if request.lindex != -1 {
            DV_E_LINDEX
        } else if request.tymed & TYMED_HGLOBAL.0 as u32 == 0 {
            DV_E_TYMED
        } else {
            S_OK
        }
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&[format(CF_HDROP.0)]) }
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        let Some(out) = (unsafe { out.as_mut() }) else {
            return E_POINTER;
        };
        out.ptd = ptr::null_mut();
        E_NOTIMPL
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

pub(super) fn archive_data(file: PathBuf, paths: Vec<PathBuf>) -> Result<IDataObject> {
    let inner: IDataObject = ArchiveFiles {
        export: DragExport::new(file, paths),
        block: OnceLock::new(),
    }
    .into();
    // The Shell stores drag images and feedback formats, and delegates the
    // delayed CF_HDROP to the inner object without extracting during a probe.
    let data = unsafe { SHCreateDataObject(None, None, &inner)? };
    preferred(&data, DROPEFFECT_COPY)?;
    Ok(data)
}

pub(super) unsafe fn begin(
    hwnd: windows_sys::Win32::Foundation::HWND,
    paths: Vec<PathBuf>,
    archive: Option<PathBuf>,
    picture: DragPicture,
) -> std::result::Result<bool, String> {
    let failure = |e: Error| format!("无法拖动所选项目（{e}）");
    if paths.is_empty() {
        return Ok(false);
    }
    let (data, allowed, _source) = if let Some(file) = archive {
        (
            archive_data(file, paths).map_err(failure)?,
            DROPEFFECT_COPY,
            None,
        )
    } else {
        let data = shell::file_data_object(&paths).map_err(failure)?;
        preferred(&data, DROPEFFECT_MOVE).map_err(failure)?;
        let source = LocalSource::new(paths, &data);
        (
            data,
            DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK,
            Some(source),
        )
    };
    picture.attach(hwnd, &data);
    let mut effect = 0;
    // Keep the success HRESULT: an optimized Shell move can legitimately
    // return no effect, whereas cancellation should not refresh the source.
    let result = HRESULT(windows_sys::Win32::UI::Shell::SHDoDragDrop(
        hwnd,
        data.as_raw(),
        ptr::null_mut(),
        allowed.0,
        &mut effect,
    ));
    result.ok().map_err(failure)?;
    Ok(result == DRAGDROP_S_DROP)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsString, fs, os::windows::ffi::OsStringExt, time::SystemTime};
    use windows::Win32::{
        System::Ole::{OleInitialize, OleUninitialize, ReleaseStgMedium},
        UI::Shell::{DragQueryFileW, HDROP},
    };

    #[test]
    fn archive_offers_files_and_copy_before_extraction() {
        unsafe {
            OleInitialize(None).unwrap();
            let missing = PathBuf::from(r"Z:\missing\example.zip");
            let data = archive_data(missing.clone(), vec![missing.join("not-extracted")]).unwrap();
            assert_eq!(data.QueryGetData(&format(CF_HDROP.0)), S_OK);
            let formats = data.EnumFormatEtc(DATADIR_GET.0 as u32).unwrap();
            let mut item = [FORMATETC::default()];
            let mut count = 0;
            let mut has_files = false;
            while formats.Next(&mut item, Some(&mut count)) == S_OK {
                has_files |= item[0].cfFormat == CF_HDROP.0;
            }
            assert!(has_files);
            let preferred = RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) as u16;
            let mut medium = data.GetData(&format(preferred)).unwrap();
            let block = medium.u.hGlobal;
            assert_eq!(*GlobalLock(block).cast::<u32>(), DROPEFFECT_COPY.0);
            let _ = GlobalUnlock(block);
            ReleaseStgMedium(&mut medium);
            drop(formats);
            drop(data);
            OleUninitialize();
        }
    }

    #[test]
    fn files_and_folders_from_different_parents_offer_unicode_hdrop() {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("locus-drag-{}-{stamp}", std::process::id()));
        let folder = root.join("目录");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("文件🎵.txt");
        fs::write(&file, b"cross-directory selection").unwrap();
        let paths = vec![folder, file];
        unsafe {
            OleInitialize(None).unwrap();
            let data = shell::file_data_object(&paths).unwrap();
            preferred(&data, DROPEFFECT_MOVE).unwrap();
            let mut medium = data.GetData(&format(CF_HDROP.0)).unwrap();
            let drop = HDROP(medium.u.hGlobal.0);
            assert_eq!(DragQueryFileW(drop, u32::MAX, None), 2);
            for (index, expected) in paths.iter().enumerate() {
                let size = DragQueryFileW(drop, index as u32, None);
                let mut text = vec![0; size as usize + 1];
                assert_eq!(DragQueryFileW(drop, index as u32, Some(&mut text)), size);
                let received = PathBuf::from(OsString::from_wide(&text[..size as usize]));
                assert_eq!(received.file_name(), expected.file_name());
                assert_eq!(
                    fs::canonicalize(received).unwrap(),
                    fs::canonicalize(expected).unwrap()
                );
            }
            ReleaseStgMedium(&mut medium);
            std::mem::drop(data);

            let original = shell::file_data_object(&paths[..1]).unwrap();
            let other_file = shell::file_data_object(&paths[1..]).unwrap();
            let stamp = DragStamp::publish(&original).unwrap();
            let stamp_format = format(stamp.format_id);
            let stamp_medium = original.GetData(&stamp_format).unwrap();
            other_file
                .SetData(&stamp_format, &stamp_medium, true)
                .unwrap();
            assert!(!stamp.matches(&other_file, &original));
            std::mem::drop((original, other_file));
            OleUninitialize();
        }
        fs::remove_dir_all(root).unwrap();
    }
}
