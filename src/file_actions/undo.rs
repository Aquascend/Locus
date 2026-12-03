use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    mem::{offset_of, size_of},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FileRenameInformation, NtSetInformationFile, FILE_RENAME_INFORMATION,
    },
    Win32::{Foundation::RtlNtStatusToDosError, System::IO::IO_STATUS_BLOCK},
};

const ALL_SHARES: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const STABLE_NAME: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
const DRIVE_FIXED: u32 = 3;

fn changed() -> io::Error {
    io::Error::other("文件或所在目录已发生变化，无法安全撤回。")
}

fn open(path: &Path, access: u32, share: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[derive(PartialEq, Eq)]
struct Identity {
    volume: u64,
    id: [u8; 16],
}

fn identity(file: &File) -> io::Result<Identity> {
    let mut id = FILE_ID_INFO::default();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        if GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        ) == 0
            || GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 && info.nNumberOfLinks != 1)
        || id.FileId.Identifier == [0; 16]
    {
        return Err(changed());
    }
    Ok(Identity {
        volume: id.VolumeSerialNumber,
        id: id.FileId.Identifier,
    })
}

fn local_path(path: &Path) -> bool {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return false;
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return false;
    };
    if parts.next() != Some(Component::RootDir) || path.file_name().is_none() {
        return false;
    }
    if !parts.all(|part| matches!(part, Component::Normal(s) if !s.encode_wide().any(|v| v == 0 || v == u16::from(b':')))) {
        return false;
    }
    let drive = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    unsafe { GetDriveTypeW(drive.as_ptr()) == DRIVE_FIXED }
}

// Open each component without following a junction into another directory.
// During reversal, keep all component names stable until the atomic rename.
fn directories(path: &Path, share: u32) -> io::Result<Vec<File>> {
    let mut chain = Vec::new();
    let parents: Vec<_> = path.ancestors().collect();
    for path in parents.into_iter().rev() {
        let directory = open(path, FILE_READ_ATTRIBUTES | FILE_TRAVERSE, share)?;
        let attrs = directory.metadata()?.file_attributes();
        if attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
            != FILE_ATTRIBUTE_DIRECTORY
        {
            return Err(changed());
        }
        chain.push(directory);
    }
    Ok(chain)
}

fn missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

// The three live handles prevent reuse of their IDs. They allow renaming and
// deleting throughout the time the undo entry is displayed.
struct Witness {
    _file: File,
    identity: Identity,
}

impl Witness {
    fn hold(file: File) -> io::Result<Self> {
        Ok(Self {
            identity: identity(&file)?,
            _file: file,
        })
    }

    fn check(&self, current: &File) -> io::Result<()> {
        if identity(current)? != self.identity {
            return Err(changed());
        }
        Ok(())
    }
}

pub(crate) struct UndoRecord {
    pub source: PathBuf,
    pub destination: PathBuf,
    item: Witness,
    old_parent: Witness,
    new_parent: Witness,
}

pub(crate) struct MoveCandidate(UndoRecord);

impl MoveCandidate {
    pub(crate) fn capture(source: &Path, destination: &Path) -> Option<Self> {
        if source == destination
            || source.components().next() != destination.components().next()
            || !local_path(source)
            || !local_path(destination)
        {
            return None;
        }
        let old_parent =
            Witness::hold(directories(source.parent()?, ALL_SHARES).ok()?.pop()?).ok()?;
        let new_parent =
            Witness::hold(directories(destination.parent()?, ALL_SHARES).ok()?.pop()?).ok()?;
        let item = Witness::hold(open(source, FILE_READ_ATTRIBUTES, ALL_SHARES).ok()?).ok()?;
        if item.identity.volume != old_parent.identity.volume
            || item.identity.volume != new_parent.identity.volume
            || !missing(destination)
        {
            return None;
        }
        Some(Self(UndoRecord {
            source: source.into(),
            destination: destination.into(),
            item,
            old_parent,
            new_parent,
        }))
    }

    pub(crate) fn complete(self) -> Option<UndoRecord> {
        let record = self.0;
        let (old, new) = record.parents(ALL_SHARES).ok()?;
        record
            .item
            .check(&open(&record.destination, FILE_READ_ATTRIBUTES, ALL_SHARES).ok()?)
            .ok()?;
        if !missing(&record.source) {
            return None;
        }
        drop((old, new));
        Some(record)
    }
}

impl UndoRecord {
    fn parents(&self, share: u32) -> io::Result<(Vec<File>, Vec<File>)> {
        let old = directories(self.source.parent().ok_or_else(changed)?, share)?;
        let new = directories(self.destination.parent().ok_or_else(changed)?, share)?;
        self.old_parent.check(old.last().ok_or_else(changed)?)?;
        self.new_parent.check(new.last().ok_or_else(changed)?)?;
        Ok((old, new))
    }

    pub(crate) fn undo(&self) -> io::Result<()> {
        let (old, _new) = self.parents(STABLE_NAME)?;
        let current = open(
            &self.destination,
            FILE_READ_ATTRIBUTES | DELETE,
            STABLE_NAME,
        )?;
        self.item.check(&current)?;
        if !missing(&self.source) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "原位置已被占用或无法访问。",
            ));
        }
        let parent = old.last().ok_or_else(changed)?;
        rename_into(
            &current,
            parent,
            self.source.file_name().ok_or_else(changed)?,
        )
    }
}

// The source handle denies concurrent renames and the name is relative to
// the checked parent handle. The kernel refuses to replace a name claimed
// after our presence check. No user-controlled path is resolved a second time.
fn rename_into(current: &File, parent: &File, name: &OsStr) -> io::Result<()> {
    let units: Vec<_> = name.encode_wide().collect();
    let size = size_of::<FILE_RENAME_INFORMATION>() + size_of_val(units.as_slice());
    let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    unsafe {
        (*info).RootDirectory = parent.as_raw_handle();
        (*info).FileNameLength = size_of_val(units.as_slice()) as u32;
        let output = info
            .cast::<u8>()
            .add(offset_of!(FILE_RENAME_INFORMATION, FileName))
            .cast::<u16>();
        std::ptr::copy_nonoverlapping(units.as_ptr(), output, units.len());
        let mut result = IO_STATUS_BLOCK::default();
        let status = NtSetInformationFile(
            current.as_raw_handle(),
            &mut result,
            info.cast(),
            size as u32,
            FileRenameInformation,
        );
        if status < 0 {
            return Err(io::Error::from_raw_os_error(
                RtlNtStatusToDosError(status) as i32
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fixture;
    use super::*;

    #[test]
    fn kernel_refuses_a_late_collision_and_holds_the_verified_parent_in_place() {
        let fixture = Fixture::new();
        let original = fixture.0.join("original");
        let elsewhere = fixture.0.join("another parent");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        let source = original.join("entry");
        let destination = elsewhere.join("entry");
        fs::write(&source, b"moved").unwrap();
        let candidate = MoveCandidate::capture(&source, &destination).unwrap();
        fs::rename(&source, &destination).unwrap();
        let record = candidate.complete().unwrap();
        let (parents, _new) = record.parents(STABLE_NAME).unwrap();
        let current = open(&destination, FILE_READ_ATTRIBUTES | DELETE, STABLE_NAME).unwrap();
        record.item.check(&current).unwrap();
        assert!(missing(&source));

        let parked = fixture.0.join("parked");
        assert!(fs::rename(&original, parked).is_err());
        assert!(fs::rename(&destination, elsewhere.join("other")).is_err());
        fs::write(&source, b"late occupant").unwrap();
        let result = rename_into(
            &current,
            parents.last().unwrap(),
            source.file_name().unwrap(),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&source).unwrap(), b"late occupant");
        assert_eq!(fs::read(&destination).unwrap(), b"moved");
    }
}
