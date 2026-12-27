//! What was checked must still be the same when it runs. A checked file or folder is kept open
//! in a way that lets nobody replace, rename or delete it, nor rename the folders above it.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use tokusa_lib::local_paths::plain_path;

/// No `Debug`: the path can contain the Windows user name.
pub struct Held {
    file: File,
    place: Place,
}

/// One file or folder: where it really is, and which one it is.
#[derive(Clone, PartialEq)]
pub struct Place {
    path: PathBuf,
    /// The volume and the number of the file on it.
    id: (u64, [u8; 16]),
}

impl Place {
    /// What `path` leads to now. Nothing but its name and number is read.
    pub fn of(path: &Path) -> Option<Self> {
        let opened = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path);
        identify(&opened.ok()?)
    }

    /// Whether it is the very same file, whatever was written to it and wherever it is now.
    pub fn is_same_file(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Held {
    /// The real file behind `path`. While it is held, it cannot be written to either.
    pub fn program(path: &Path) -> Option<Self> {
        let mut options = OpenOptions::new();
        Self::new(options.read(true).share_mode(FILE_SHARE_READ), path)
    }

    /// The folder itself, never what a link leads to. Files can still be made in it.
    pub fn folder(path: &Path) -> Option<Self> {
        let mut options = OpenOptions::new();
        options
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        Self::new(&options, path)
    }

    fn new(options: &OpenOptions, path: &Path) -> Option<Self> {
        let file = options.open(path).ok()?;
        let place = identify(&file)?;
        Some(Self { file, place })
    }

    /// Where it really is, without any link on the way.
    pub fn path(&self) -> &Path {
        &self.place.path
    }

    pub fn place(&self) -> &Place {
        &self.place
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    /// Whether `path` leads to this very file or folder now.
    pub fn is_at(&self, path: &Path) -> bool {
        Place::of(path).is_some_and(|found| found == self.place)
    }
}

fn identify(file: &File) -> Option<Place> {
    let mut buf = vec![0u16; 32768];
    let handle = file.as_raw_handle();
    let len = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
    let path = PathBuf::from(OsString::from_wide(buf.get(..len as usize)?));
    let mut info: FILE_ID_INFO = unsafe { zeroed() };
    let size = size_of::<FILE_ID_INFO>() as u32;
    let known = unsafe {
        GetFileInformationByHandleEx(handle, FileIdInfo, (&raw mut info).cast(), size) != 0
    };
    let path = plain_path(&path)?;
    let id = (info.VolumeSerialNumber, info.FileId.Identifier);
    known.then_some(Place { path, id })
}

#[cfg(test)]
impl Held {
    /// Says that this file or folder is somewhere else than it really is.
    pub fn claiming(mut self, path: &Path) -> Self {
        self.place.path = path.to_path_buf();
        self
    }
}

#[cfg(test)]
impl Place {
    /// The same number on another volume.
    pub fn on_another_volume(mut self) -> Self {
        self.id.0 += 1;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_the_same_file_at_the_same_place_counts() {
        let root = std::env::temp_dir().join(format!("tokusa-test-{}-held", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a")).unwrap();
        let file = root.join(r"a\file");
        fs::write(&file, "x").unwrap();
        fs::copy(&file, root.join(r"a\copy")).unwrap();
        // A second name of the very same file.
        fs::hard_link(&file, root.join(r"a\name")).unwrap();
        super::super::process::tests::junction(&root.join("link"), &root.join("a"));

        let held = Held::program(&file).unwrap();
        assert!(held.is_at(&file) && held.is_at(&root.join(r"link\file")));
        for other in [r"a\copy", r"a\name", r"a\none", "a"] {
            assert!(!held.is_at(&root.join(other)), "{other}");
        }
        assert!(fs::OpenOptions::new().append(true).open(&file).is_err());
        let through = Held::program(&root.join(r"link\file")).unwrap();
        assert!(through.path() == held.path());
        // A folder is held as itself: what a link leads to is another one.
        let folder = Held::folder(&root.join("a")).unwrap();
        let link = Held::folder(&root.join("link")).unwrap();
        assert!(folder.is_at(&root.join("link")) && !link.is_at(&root.join("a")));
        assert!(Held::program(&root.join("none")).is_none());
        drop((held, through, folder, link));
        fs::remove_dir(root.join("link")).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }
}
