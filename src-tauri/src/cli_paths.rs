//! Which installed CLI the user chose. Kept on this PC only, outside roaming settings.
//! `CliLocation` deliberately implements neither `Serialize` nor `Debug`: it can hold a path
//! with the Windows user name, so it must not reach the webview or a log.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf, Prefix};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::settings::{lock_files, write_atomic};
pub use tokusa_lib::settings_file::CliKind;
use tokusa_lib::settings_file::{is_shared, read_own};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KnownLocation {
    CodexStandalone,
    CodexNpm,
    CodexNpmVendor,
    AgyLocal,
    ClaudeNative,
}

impl KnownLocation {
    fn kind(self) -> CliKind {
        match self {
            Self::CodexStandalone | Self::CodexNpm | Self::CodexNpmVendor => CliKind::Codex,
            Self::AgyLocal => CliKind::Antigravity,
            Self::ClaudeNative => CliKind::Claude,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum CliLocation {
    Known(KnownLocation),
    Manual(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliPathsError {
    NoLocation,
    Invalid,
    ReadFailed,
    WriteFailed,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum StoredLocation {
    Known { location_id: KnownLocation },
    Manual { absolute_path: String },
}

type StoredFile = BTreeMap<CliKind, StoredLocation>;

/// A file that is not even JSON, exactly as it was when the user was asked about it. No `Debug`:
/// it can hold a path.
pub struct Damaged(Vec<u8>);

/// None also if the file cannot be read or has another form: only what is broken for sure may be
/// replaced as a whole, and only once the user has agreed.
pub fn damaged(path: Option<&Path>) -> Option<Damaged> {
    let raw = read_own(path?).ok()?;
    serde_json::from_slice::<Value>(&raw)
        .is_err()
        .then_some(Damaged(raw))
}

pub fn default_cli_paths_path() -> Option<PathBuf> {
    dirs::data_local_dir()
        .filter(|base| base.is_absolute())
        .map(|base| base.join("tokusa").join("cli-paths.json"))
}

fn is_valid(kind: CliKind, location: &StoredLocation) -> bool {
    match location {
        StoredLocation::Known { location_id } => location_id.kind() == kind,
        StoredLocation::Manual { absolute_path } => is_local_exe(kind, absolute_path),
    }
}

pub fn is_local_exe(kind: CliKind, text: &str) -> bool {
    is_local_file(text, kind.exe_name())
}

/// An absolute path on a drive letter that ends in exactly this file name.
pub fn is_local_file(text: &str, name: &str) -> bool {
    let path = Path::new(text);
    let on_drive = matches!(
        path.components().next(),
        Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_))
    );
    // Checked on the text: `Path` ignores a separator or a dot after the file name.
    let last = text.rsplit(['\\', '/']).next().unwrap_or_default();
    let plain = !text
        .chars()
        .skip(2)
        .any(|c| c.is_control() || "<>:\"|?*".contains(c));
    on_drive
        && plain
        && path.is_absolute()
        && !path.components().any(|c| c == Component::ParentDir)
        && last.eq_ignore_ascii_case(name)
}

fn read_file(path: &Path) -> Result<StoredFile, CliPathsError> {
    let raw = match read_own(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(StoredFile::new()),
        Err(_) => return Err(CliPathsError::ReadFailed),
    };
    let file: StoredFile = serde_json::from_slice(&raw).map_err(|_| CliPathsError::Invalid)?;
    if file
        .iter()
        .all(|(kind, location)| is_valid(*kind, location))
    {
        Ok(file)
    } else {
        Err(CliPathsError::Invalid)
    }
}

/// The entries as they are, right or wrong. None if there is no file.
fn read_object(path: &Path) -> Result<Option<Map<String, Value>>, CliPathsError> {
    match read_own(path) {
        Ok(raw) => serde_json::from_slice(&raw).map_err(|_| CliPathsError::Invalid),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(CliPathsError::ReadFailed),
    }
}

fn write_file(path: &Path, file: &impl Serialize) -> Result<(), CliPathsError> {
    let bytes = serde_json::to_vec_pretty(file).map_err(|_| CliPathsError::WriteFailed)?;
    write_atomic(path, &bytes).map_err(|_| CliPathsError::WriteFailed)
}

/// `Ok(None)` means nothing was chosen. An error must stop the service, not start a search.
pub fn load(path: Option<&Path>, kind: CliKind) -> Result<Option<CliLocation>, CliPathsError> {
    let mut file = read_file(path.ok_or(CliPathsError::NoLocation)?)?;
    Ok(file.remove(&kind).map(|location| match location {
        StoredLocation::Known { location_id } => CliLocation::Known(location_id),
        StoredLocation::Manual { absolute_path } => {
            CliLocation::Manual(PathBuf::from(absolute_path))
        }
    }))
}

/// Replaces the choice for one service, even an invalid one, and keeps everything else. A damaged
/// file is replaced as a whole, but only if it is still the one the user has `agreed` to lose.
pub fn save(
    path: Option<&Path>,
    kind: CliKind,
    location: &CliLocation,
    agreed: Option<&Damaged>,
) -> Result<(), CliPathsError> {
    let path = path.ok_or(CliPathsError::NoLocation)?;
    let stored = match location {
        CliLocation::Known(location_id) => StoredLocation::Known {
            location_id: *location_id,
        },
        CliLocation::Manual(p) => StoredLocation::Manual {
            absolute_path: p.to_str().ok_or(CliPathsError::Invalid)?.to_string(),
        },
    };
    if !is_valid(kind, &stored) {
        return Err(CliPathsError::Invalid);
    }
    let _lock = lock_files();
    let mut file = match agreed {
        None => read_object(path)?.unwrap_or_default(),
        Some(Damaged(raw)) if read_own(path).is_ok_and(|now| now == *raw) => Map::new(),
        Some(_) => return Err(CliPathsError::Invalid),
    };
    let stored = serde_json::to_value(stored).map_err(|_| CliPathsError::Invalid)?;
    file.insert(kind.key().to_string(), stored);
    write_file(path, &file)
}

/// Forgets one choice, even an invalid one, and keeps everything else in the file as it is.
/// A file that cannot be taken apart safely is left alone and reported as `Invalid`.
pub fn clear(path: Option<&Path>, kind: CliKind) -> Result<(), CliPathsError> {
    let path = path.ok_or(CliPathsError::NoLocation)?;
    let _lock = lock_files();
    let Some(mut file) = read_object(path)? else {
        return Ok(());
    };
    if file.remove(kind.key()).is_none() {
        return Ok(());
    }
    if file.is_empty() && !is_shared(path) {
        fs::remove_file(path).map_err(|_| CliPathsError::WriteFailed)
    } else {
        write_file(path, &file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempFile(PathBuf);
    impl TempFile {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("tokusa-test-{}-cli-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir.join("cli-paths.json"))
        }
        fn path(&self) -> Option<&Path> {
            Some(&self.0)
        }
    }
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    #[test]
    fn stores_one_choice_per_service_and_clears_it() {
        let f = TempFile::new("roundtrip");
        assert!(load(f.path(), CliKind::Codex) == Ok(None));
        let codex = CliLocation::Known(KnownLocation::CodexNpm);
        let agy = CliLocation::Manual(PathBuf::from(r"C:\Synthetic\agy.exe"));
        save(f.path(), CliKind::Codex, &codex, None).unwrap();
        save(f.path(), CliKind::Antigravity, &agy, None).unwrap();
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(&f.0).unwrap()).unwrap();
        assert_eq!(
            raw,
            serde_json::json!({
                "codex": { "kind": "known", "locationId": "codexNpm" },
                "antigravity": { "kind": "manual", "absolutePath": r"C:\Synthetic\agy.exe" }
            })
        );
        assert!(load(f.path(), CliKind::Codex) == Ok(Some(codex)));
        clear(f.path(), CliKind::Codex).unwrap();
        assert!(load(f.path(), CliKind::Codex) == Ok(None));
        assert!(load(f.path(), CliKind::Antigravity) == Ok(Some(agy)));
        clear(f.path(), CliKind::Antigravity).unwrap();
        assert!(!f.0.exists());
    }

    #[test]
    fn each_known_location_belongs_to_one_service() {
        let f = TempFile::new("known");
        for (id, name, owner, stranger) in [
            (
                KnownLocation::CodexStandalone,
                "codexStandalone",
                CliKind::Codex,
                CliKind::Antigravity,
            ),
            (
                KnownLocation::CodexNpm,
                "codexNpm",
                CliKind::Codex,
                CliKind::Antigravity,
            ),
            (
                KnownLocation::CodexNpmVendor,
                "codexNpmVendor",
                CliKind::Codex,
                CliKind::Antigravity,
            ),
            (
                KnownLocation::AgyLocal,
                "agyLocal",
                CliKind::Antigravity,
                CliKind::Codex,
            ),
            (
                KnownLocation::AgyLocal,
                "agyLocal",
                CliKind::Antigravity,
                CliKind::Claude,
            ),
            (
                KnownLocation::ClaudeNative,
                "claudeNative",
                CliKind::Claude,
                CliKind::Codex,
            ),
            (
                KnownLocation::ClaudeNative,
                "claudeNative",
                CliKind::Claude,
                CliKind::Antigravity,
            ),
        ] {
            let location = CliLocation::Known(id);
            assert_eq!(
                save(f.path(), stranger, &location, None),
                Err(CliPathsError::Invalid)
            );
            save(f.path(), owner, &location, None).unwrap();
            assert!(fs::read_to_string(&f.0)
                .unwrap()
                .contains(&format!("\"{name}\"")));
            assert!(load(f.path(), owner) == Ok(Some(location)));
            clear(f.path(), owner).unwrap();
            assert!(load(f.path(), owner) == Ok(None));
        }
    }

    #[test]
    fn rejects_wrong_locations() {
        let f = TempFile::new("reject");
        let manual = |p: &str| CliLocation::Manual(PathBuf::from(p));
        let bad = [
            manual("codex.exe"),
            manual(r"\\server\share\codex.exe"),
            manual(r"\codex.exe"),
            manual(r"C:codex.exe"),
            manual(r"C:\a\..\codex.exe"),
            manual(r"C:\a\codex.cmd"),
            manual(r"C:\a\agy.exe"),
            manual("C:\\a\0\\codex.exe"),
            manual(r"C:\a?\codex.exe"),
            manual(r"C:\a*\codex.exe"),
            manual(r"C:\a:b\codex.exe"),
            manual(r"C:\a\codex.exe\"),
            manual(r"C:\a\codex.exe/"),
            manual(r"C:\a\codex.exe\."),
            manual(r"\\?\C:\a\codex.exe"),
            CliLocation::Known(KnownLocation::AgyLocal),
        ];
        for location in &bad {
            assert_eq!(
                save(f.path(), CliKind::Codex, location, None),
                Err(CliPathsError::Invalid)
            );
        }
        assert!(!f.0.exists());
        assert_eq!(
            save(None, CliKind::Codex, &bad[0], None),
            Err(CliPathsError::NoLocation)
        );
    }

    #[test]
    fn invalid_entry_is_an_error_until_that_service_is_cleared_or_chosen_again() {
        let f = TempFile::new("invalid");
        let ok = CliLocation::Known(KnownLocation::CodexNpm);
        for raw in [
            r#"{"codex":{"kind":"known","locationId":"elsewhere"}}"#,
            r#"{"codex":{"kind":"known","locationId":"codexNpm","absolutePath":"C:\\a\\codex.exe"}}"#,
            r#"{"codex":{"kind":"manual","absolutePath":"codex.exe"}}"#,
            r#"{"codex":{"kind":"manual","absolutePath":"C:\\a\\codex.exe\\"}}"#,
        ] {
            fs::write(&f.0, raw).unwrap();
            assert!(load(f.path(), CliKind::Codex) == Err(CliPathsError::Invalid));
            clear(f.path(), CliKind::Codex).unwrap();
            assert!(load(f.path(), CliKind::Codex) == Ok(None));
            fs::write(&f.0, raw).unwrap();
            save(f.path(), CliKind::Codex, &ok, None).unwrap();
            assert!(load(f.path(), CliKind::Codex) == Ok(Some(ok.clone())));
        }
    }

    #[test]
    fn clearing_one_service_keeps_everything_else() {
        let f = TempFile::new("clear-one");
        let agy = r#""antigravity":{"kind":"known","locationId":"agyLocal"}"#;
        fs::write(
            &f.0,
            format!(r#"{{"codex":{{"kind":"manual","absolutePath":"codex.exe"}},{agy}}}"#),
        )
        .unwrap();
        clear(f.path(), CliKind::Codex).unwrap();
        assert!(
            load(f.path(), CliKind::Antigravity)
                == Ok(Some(CliLocation::Known(KnownLocation::AgyLocal)))
        );

        // An entry this version does not know is kept too, and still reported.
        fs::write(
            &f.0,
            format!(r#"{{"codex":7,{agy},"other":{{"kind":"new"}}}}"#),
        )
        .unwrap();
        clear(f.path(), CliKind::Codex).unwrap();
        let left: Value = serde_json::from_slice(&fs::read(&f.0).unwrap()).unwrap();
        assert_eq!(
            left,
            serde_json::from_str::<Value>(&format!(r#"{{{agy},"other":{{"kind":"new"}}}}"#))
                .unwrap()
        );
        assert!(load(f.path(), CliKind::Codex) == Err(CliPathsError::Invalid));

        for raw in ["{", "[]", "", r#"{"codex":"#] {
            fs::write(&f.0, raw).unwrap();
            assert_eq!(clear(f.path(), CliKind::Codex), Err(CliPathsError::Invalid));
            let codex = CliLocation::Known(KnownLocation::CodexNpm);
            assert_eq!(
                save(f.path(), CliKind::Codex, &codex, None),
                Err(CliPathsError::Invalid)
            );
            assert_eq!(fs::read_to_string(&f.0).unwrap(), raw);
        }
    }

    #[test]
    fn a_damaged_file_is_replaced_only_as_the_user_has_seen_it() {
        let f = TempFile::new("agreed");
        let codex = CliLocation::Known(KnownLocation::CodexNpm);
        let agy = CliLocation::Known(KnownLocation::AgyLocal);
        assert!(damaged(None).is_none() && damaged(f.path()).is_none());
        // Another form, a wrong entry, or a file that nobody can read now: not damaged.
        for text in ["[]", "7", "{}", r#"{"codex":7}"#, r#"{"new":{}}"#] {
            fs::write(&f.0, text).unwrap();
            assert!(damaged(f.path()).is_none(), "{text}");
        }
        fs::write(&f.0, "{").unwrap();
        let lock = {
            use std::os::windows::fs::OpenOptionsExt;
            let mut open = fs::OpenOptions::new();
            open.read(true).share_mode(0).open(&f.0).unwrap()
        };
        assert!(damaged(f.path()).is_none());
        drop(lock);
        let other = f.0.with_extension("other");
        fs::hard_link(&f.0, &other).unwrap();
        assert!(damaged(f.path()).is_none());
        fs::remove_file(&other).unwrap();

        for raw in [&b"{"[..], b"", b"\xff", br#"{"codex":"\xff"}"#] {
            fs::write(&f.0, raw).unwrap();
            let agreed = damaged(f.path()).unwrap();
            // Changed since then, for the better or for the worse: it stays as it is now.
            for now in [
                r#"{"antigravity":{"kind":"known","locationId":"agyLocal"}}"#,
                "{{",
            ] {
                fs::write(&f.0, now).unwrap();
                let refused = save(f.path(), CliKind::Codex, &codex, Some(&agreed));
                assert_eq!(refused, Err(CliPathsError::Invalid));
                assert_eq!(fs::read_to_string(&f.0).unwrap(), now);
            }
            fs::write(&f.0, raw).unwrap();
            save(f.path(), CliKind::Codex, &codex, Some(&agreed)).unwrap();
            assert!(load(f.path(), CliKind::Codex) == Ok(Some(codex.clone())));
            assert!(load(f.path(), CliKind::Antigravity) == Ok(None));
            // The second service keeps the choice for the first one.
            save(f.path(), CliKind::Antigravity, &agy, None).unwrap();
            assert!(load(f.path(), CliKind::Codex) == Ok(Some(codex.clone())));
        }
    }

    #[test]
    fn saving_both_services_at_once_keeps_both() {
        let codex = CliLocation::Known(KnownLocation::CodexNpm);
        let agy = CliLocation::Known(KnownLocation::AgyLocal);
        for round in 0..50 {
            let f = TempFile::new("both");
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                for (kind, location) in [(CliKind::Codex, &codex), (CliKind::Antigravity, &agy)] {
                    let (f, start) = (&f, &start);
                    s.spawn(move || {
                        start.wait();
                        save(f.path(), kind, location, None).unwrap();
                    });
                }
            });
            assert!(
                load(f.path(), CliKind::Codex) == Ok(Some(codex.clone())),
                "round {round}"
            );
            assert!(
                load(f.path(), CliKind::Antigravity) == Ok(Some(agy.clone())),
                "round {round}"
            );
            assert_eq!(
                fs::read_dir(f.0.parent().unwrap()).unwrap().count(),
                1,
                "no temporary file is left"
            );
        }
    }
}
