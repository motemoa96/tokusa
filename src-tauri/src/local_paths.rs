//! What counts as a plain place on this PC, for everything that tokusa writes or runs.

use std::cmp::Ordering;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT};

/// `\\?\C:\x` as `C:\x`. None for anything that is not on a drive letter.
pub fn plain_path(path: &Path) -> Option<PathBuf> {
    let text = path.to_str()?;
    let plain = text.strip_prefix(r"\\?\").unwrap_or(text);
    let bytes = plain.as_bytes();
    (bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == br":\")
        .then(|| PathBuf::from(plain))
}

/// Ignores ASCII case.
pub fn compare(a: &Path, b: &Path) -> Ordering {
    a.as_os_str()
        .to_ascii_lowercase()
        .cmp(&b.as_os_str().to_ascii_lowercase())
}

/// A folder on a local drive, reached without any link on the way.
pub fn is_real_dir(dir: &Path) -> bool {
    let no_link = fs::symlink_metadata(dir)
        .is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
    let real = fs::canonicalize(dir)
        .ok()
        .and_then(|real| plain_path(&real));
    no_link
        && on_local_drive(dir)
        && real.is_some_and(|real| compare(&real, dir) == Ordering::Equal)
}

/// False for a network drive, also one with a letter.
pub fn on_local_drive(path: &Path) -> bool {
    // winbase.h: DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_RAMDISK
    const LOCAL: [u32; 3] = [2, 3, 6];
    let Some(letter) = path.to_str().and_then(|p| p.chars().next()) else {
        return false;
    };
    let root: Vec<u16> = format!("{letter}:\\\0").encode_utf16().collect();
    LOCAL.contains(&unsafe { GetDriveTypeW(root.as_ptr()) })
}
