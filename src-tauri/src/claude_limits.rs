//! The Claude limits: taken out of the status line input, and kept in one small file that holds
//! nothing but six numbers. The file exists only while Claude is connected, so it is also the
//! permission to record. The status line program never creates it.

use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::marker::PhantomData;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use windows_sys::Win32::Foundation::{LocalFree, ERROR_SUCCESS};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, IsWellKnownSid, TokenUser, WinBuiltinAdministratorsSid,
    OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::local_paths::is_real_dir;
use crate::settings_file::{
    default_settings_path, has_other_names, ClaudeSource, Found as SettingsFound, SettingsState,
};

/// More input than this is not looked at.
pub const MAX_INPUT: usize = 256 * 1024;
const MAX_FILE: u64 = 1024;
/// How long the status line may wait for its turn. It rather drops a value than being slow.
const RECORD_WAIT: Duration = Duration::from_millis(20);
const APP_WAIT: Duration = Duration::from_millis(500);

pub fn now_ms() -> i64 {
    to_ms(SystemTime::now())
}

fn to_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limit {
    pub used_pct: f64,
    pub resets_at_sec: i64,
}

impl Limit {
    pub fn resets_at_ms(self) -> i64 {
        self.resets_at_sec.saturating_mul(1000)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MinimalLimits {
    pub five_hour: Option<Limit>,
    pub seven_day: Option<Limit>,
    pub observed_at_ms: i64,
}

impl MinimalLimits {
    /// Without the windows that have reset. None if nothing is left.
    fn current(self, now_ms: i64) -> Option<Self> {
        let open = |limit: Option<Limit>| limit.filter(|l| l.resets_at_ms() > now_ms);
        let (five_hour, seven_day) = (open(self.five_hour), open(self.seven_day));
        (five_hour.is_some() || seven_day.is_some()).then_some(Self {
            five_hour,
            seven_day,
            ..self
        })
    }

    fn same_values(&self, other: &Self) -> bool {
        (self.five_hour, self.seven_day) == (other.five_hour, other.seven_day)
    }
}

/// The status line text of tokusa itself, for users who have no status line of their own.
pub fn status_text(limits: Option<&MinimalLimits>) -> String {
    let part = |name, limit: Option<Limit>| Some(format!("{name} {:.0}%", limit?.used_pct));
    let parts = limits.map(|l| [part("5h", l.five_hour), part("7d", l.seven_day)]);
    match parts {
        Some(parts) => parts.into_iter().flatten().collect::<Vec<_>>().join(" · "),
        None => "—".to_string(),
    }
}

// --- Input ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeError {
    ReadFailed,
    TooLarge,
    NotJson,
}

/// Something unexpected counts as missing, so that it does not take the rest down with it. Text
/// is skipped, not copied.
#[derive(Debug)]
struct Lenient<T>(Option<T>);

impl<T> Default for Lenient<T> {
    fn default() -> Self {
        Self(None)
    }
}

/// What a `Lenient` can be made of.
trait Part: Sized {
    fn from_number(_: f64) -> Option<Self> {
        None
    }
    fn from_map<'de, A: MapAccess<'de>>(map: A) -> Result<Option<Self>, A::Error> {
        skip_map(map).map(|()| None)
    }
}

fn skip_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

impl Part for f64 {
    fn from_number(number: f64) -> Option<Self> {
        number.is_finite().then_some(number)
    }
}

/// Lets a type with a derived `Deserialize` be a part.
macro_rules! object_part {
    ($name:ty) => {
        impl Part for $name {
            fn from_map<'de, A: MapAccess<'de>>(map: A) -> Result<Option<Self>, A::Error> {
                Self::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
            }
        }
    };
}

impl<'de, T: Part> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Any<T>(PhantomData<T>);
        impl<'de, T: Part> Visitor<'de> for Any<T> {
            type Value = Lenient<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any value")
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(Lenient(T::from_number(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Lenient(T::from_number(v as f64)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(Lenient(T::from_number(v as f64)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Lenient(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(Lenient(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(Lenient(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Lenient(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::from_map(map).map(Lenient)
            }
        }
        deserializer.deserialize_any(Any(PhantomData))
    }
}

#[derive(Deserialize)]
struct Status {
    #[serde(default)]
    rate_limits: Lenient<RateLimits>,
}

#[derive(Debug, Deserialize)]
struct RateLimits {
    #[serde(default)]
    five_hour: Lenient<Window>,
    #[serde(default)]
    seven_day: Lenient<Window>,
}

#[derive(Debug, Deserialize)]
struct Window {
    #[serde(default)]
    used_percentage: Lenient<f64>,
    #[serde(default)]
    resets_at: Lenient<f64>,
}

object_part!(RateLimits);
object_part!(Window);

impl Window {
    fn limit(self) -> Option<Limit> {
        let used_pct = self
            .used_percentage
            .0
            .filter(|p| (0.0..=100.0).contains(p))?;
        let resets_at = self.resets_at.0.filter(|at| (1.0..1e15).contains(at))?;
        Some(Limit {
            used_pct,
            resets_at_sec: resets_at as i64,
        })
    }
}

/// `Ok(None)` if the input holds no complete window that is still open.
pub fn parse_status(
    input: impl Read,
    received_ms: i64,
) -> Result<Option<MinimalLimits>, IntakeError> {
    let mut bytes = Vec::new();
    input
        .take(MAX_INPUT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| IntakeError::ReadFailed)?;
    if bytes.len() > MAX_INPUT {
        return Err(IntakeError::TooLarge);
    }
    let status: Status = parse_object(&bytes).ok_or(IntakeError::NotJson)?;
    Ok(status.rate_limits.0.and_then(|limits| {
        MinimalLimits {
            five_hour: limits.five_hour.0.and_then(Window::limit),
            seven_day: limits.seven_day.0.and_then(Window::limit),
            observed_at_ms: received_ms,
        }
        .current(received_ms)
    }))
}

// --- File ---

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct Stored {
    #[serde(skip_serializing_if = "Option::is_none")]
    five_hour_used_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    five_hour_resets_at_sec: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seven_day_used_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seven_day_resets_at_sec: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at_ms: Option<i64>,
    /// When the last input with these numbers was received. They keep the time of the first one.
    #[serde(skip_serializing_if = "Option::is_none")]
    last_received_at_ms: Option<i64>,
}

impl Stored {
    fn new(limits: MinimalLimits, last_received_at_ms: i64) -> Self {
        Self {
            five_hour_used_pct: limits.five_hour.map(|l| l.used_pct),
            five_hour_resets_at_sec: limits.five_hour.map(|l| l.resets_at_sec),
            seven_day_used_pct: limits.seven_day.map(|l| l.used_pct),
            seven_day_resets_at_sec: limits.seven_day.map(|l| l.resets_at_sec),
            observed_at_ms: Some(limits.observed_at_ms),
            last_received_at_ms: Some(last_received_at_ms),
        }
    }

    /// `Ok(None)` for the empty object: connected, but nothing was received yet.
    fn received(self) -> Result<Option<Received>, FileError> {
        let limit = |used: Option<f64>, resets: Option<i64>| match (used, resets) {
            (None, None) => Ok(None),
            (Some(used_pct), Some(resets_at_sec))
                if (0.0..=100.0).contains(&used_pct) && resets_at_sec > 0 =>
            {
                Ok(Some(Limit {
                    used_pct,
                    resets_at_sec,
                }))
            }
            _ => Err(FileError::Damaged),
        };
        let five_hour = limit(self.five_hour_used_pct, self.five_hour_resets_at_sec)?;
        let seven_day = limit(self.seven_day_used_pct, self.seven_day_resets_at_sec)?;
        let limits = match (five_hour.or(seven_day), self.observed_at_ms) {
            (None, None) if self.last_received_at_ms.is_none() => return Ok(None),
            (Some(_), Some(observed_at_ms)) if observed_at_ms > 0 => MinimalLimits {
                five_hour,
                seven_day,
                observed_at_ms,
            },
            _ => return Err(FileError::Damaged),
        };
        let last_at_ms = self.last_received_at_ms.unwrap_or(limits.observed_at_ms);
        if last_at_ms < limits.observed_at_ms {
            return Err(FileError::Damaged);
        }
        Ok(Some(Received { limits, last_at_ms }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileError {
    /// Not connected.
    Missing,
    /// A file with other names as well.
    Shared,
    /// A link, a network place or the file of another user.
    Refused,
    Damaged,
    Busy,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishResult {
    Published,
    /// The same numbers as before. They keep the time at which they were first seen.
    Unchanged,
    /// Something received later, or a new connection, was there first.
    NotNewer,
    NotConnected,
    Busy,
    Failed,
}

struct Received {
    limits: MinimalLimits,
    last_at_ms: i64,
}

struct Found {
    content: Result<Option<Received>, FileError>,
    /// Of an empty file: the time from which on it accepts values.
    modified_ms: i64,
}

/// What the status line program does with the numbers. While the settings of tokusa are not
/// usable, or say that this is not where they come from, none of its files is touched.
pub fn record(limits: MinimalLimits) -> PublishResult {
    let settings = SettingsFound::read(default_settings_path().as_deref());
    let stored = settings.stored.map(|stored| stored.settings);
    let connected = stored.is_some_and(|settings| {
        settings.enabled_services.claude && settings.claude_source == ClaudeSource::Statusline
    });
    if settings.state != SettingsState::Ready || !connected {
        return PublishResult::NotConnected;
    }
    LimitsFile::system().publish_if_newer(limits)
}

/// Clones share what is known about the connection.
#[derive(Clone)]
pub struct LimitsFile {
    path: Option<PathBuf>,
    /// When the user connected in this run. Older numbers are from before, even if the file
    /// could not be replaced.
    since_ms: Arc<AtomicI64>,
}

/// What a file without numbers holds.
const EMPTY: &[u8] = b"{}";

impl LimitsFile {
    /// Works in `folder`, which only this Windows user can reach.
    pub fn new(folder: PathBuf) -> Self {
        Self::at(Some(folder.join("claude-limits.json")))
    }

    pub fn system() -> Self {
        let base = dirs::data_local_dir().filter(|base| base.is_absolute());
        Self::at(base.map(|base| base.join("tokusa").join("claude-limits.json")))
    }

    fn at(path: Option<PathBuf>) -> Self {
        Self {
            path,
            since_ms: Arc::default(),
        }
    }

    fn path(&self) -> Result<&PathBuf, FileError> {
        self.path.as_ref().ok_or(FileError::Failed)
    }

    /// The file is replaced under this lock, so the lock is a file of its own. It is empty.
    fn lock(&self, create: bool, wait: Duration) -> Result<File, FileError> {
        let give_up = Instant::now() + wait;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path()?.with_extension("lock"))
            .map_err(|e| match e.kind() {
                ErrorKind::NotFound => FileError::Missing,
                _ => FileError::Failed,
            })?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) if Instant::now() < give_up => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::WouldBlock) => return Err(FileError::Busy),
                Err(TryLockError::Error(_)) => return Err(FileError::Failed),
            }
        }
    }

    fn find(&self) -> Result<Found, FileError> {
        let path = self.path()?;
        let failed = |e: io::Error| match e.kind() {
            ErrorKind::NotFound => FileError::Missing,
            _ => FileError::Failed,
        };
        let file = open_own(path)?;
        let meta = file.metadata().map_err(failed)?;
        let modified_ms = to_ms(meta.modified().map_err(failed)?);
        let mut bytes = Vec::new();
        (&file)
            .take(MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(failed)?;
        let content = if bytes.len() as u64 > MAX_FILE {
            Err(FileError::Damaged)
        } else {
            parse_object::<Stored>(&bytes)
                .ok_or(FileError::Damaged)
                .and_then(Stored::received)
        };
        Ok(Found {
            content,
            modified_ms,
        })
    }

    /// The last numbers received. `Ok(None)` while connected and still waiting for the first.
    pub fn read(&self) -> Result<Option<MinimalLimits>, FileError> {
        Ok(self.read_received()?.map(|(limits, _)| limits))
    }

    /// The same together with the time at which they were last received, which is later than that
    /// of the numbers if the same ones came again. Both are from one look at the file.
    pub fn read_received(&self) -> Result<Option<(MinimalLimits, i64)>, FileError> {
        let since_ms = self.since_ms.load(Ordering::SeqCst);
        let received = self.find()?.content?;
        Ok(received
            .filter(|received| received.limits.observed_at_ms >= since_ms)
            .map(|received| (received.limits, received.last_at_ms)))
    }

    /// Called by the status line program.
    pub fn publish_if_newer(&self, next: MinimalLimits) -> PublishResult {
        self.publish_at(next, now_ms)
    }

    /// The same at a given time, as that program sees it.
    pub fn publish_at(&self, next: MinimalLimits, clock: impl Fn() -> i64) -> PublishResult {
        let failed = |e| match e {
            FileError::Missing => PublishResult::NotConnected,
            FileError::Busy => PublishResult::Busy,
            _ => PublishResult::Failed,
        };
        // Without a connection not even the lock is touched.
        if !self.path.as_ref().is_some_and(|path| path.exists()) {
            return PublishResult::NotConnected;
        }
        let _lock = match self.lock(false, RECORD_WAIT) {
            Ok(lock) => lock,
            Err(e) => return failed(e),
        };
        // Waiting took time: the connection may be gone or new, and a window may have reset.
        let found = match self.find() {
            Ok(found) => found,
            Err(e) => return failed(e),
        };
        let now_ms = clock();
        let Some(next) = next.current(now_ms) else {
            return PublishResult::NotNewer;
        };
        // A time in the future means that the clock was set back. It must not block new values.
        let received_ms = next.observed_at_ms;
        match found.content {
            Ok(Some(last)) if last.last_at_ms <= now_ms => {
                if received_ms <= last.last_at_ms {
                    return PublishResult::NotNewer;
                }
                if next.same_values(&last.limits) {
                    return match self.replace(&Stored::new(last.limits, received_ms), None) {
                        Ok(()) => PublishResult::Unchanged,
                        Err(_) => PublishResult::Failed,
                    };
                }
            }
            _ if found.modified_ms <= now_ms && received_ms < found.modified_ms => {
                return PublishResult::NotNewer;
            }
            _ => {}
        }
        match self.replace(&Stored::new(next, received_ms), None) {
            Ok(()) => PublishResult::Published,
            Err(_) => PublishResult::Failed,
        }
    }

    /// Whatever was received before does not belong to the connection of this app.
    pub fn begin(&self, now_ms: i64) {
        self.since_ms.store(now_ms, Ordering::SeqCst);
    }

    /// A new connection. The file is replaced by an empty one, whatever it holds and whenever
    /// that was received, and only an empty file that is really there counts.
    pub fn connect(&self, now_ms: i64) -> Result<(), FileError> {
        self.begin(now_ms);
        let _lock = self.lock_folder()?;
        self.start_empty(now_ms)?;
        match fs::read(self.path()?) {
            Ok(bytes) if bytes == EMPTY => Ok(()),
            _ => Err(FileError::Failed),
        }
    }

    /// The connection goes on. If the file is gone, it is made again so that values can be
    /// recorded. Otherwise it stays as it is.
    pub fn keep(&self, now_ms: i64) -> Result<(), FileError> {
        let _lock = self.lock_folder()?;
        match self.find() {
            Ok(_) => Ok(()),
            Err(FileError::Missing) => self.start_empty(now_ms),
            Err(e) => Err(e),
        }
    }

    fn lock_folder(&self) -> Result<File, FileError> {
        let folder = self.path()?.parent().ok_or(FileError::Failed)?;
        if let Err(e) = fs::create_dir(folder) {
            if e.kind() != ErrorKind::AlreadyExists {
                return Err(FileError::Failed);
            }
        }
        if !is_real_dir(folder) {
            return Err(FileError::Refused);
        }
        self.lock(true, APP_WAIT)
    }

    /// Only under the lock. A file that is not that of tokusa is left alone.
    fn start_empty(&self, now_ms: i64) -> Result<(), FileError> {
        match open_own(self.path()?) {
            Ok(_) | Err(FileError::Missing) => {}
            Err(e) => return Err(e),
        }
        // What a status line received before this time is not recorded any more.
        let start = UNIX_EPOCH + Duration::from_millis(now_ms.max(0) as u64);
        self.replace(&Stored::default(), Some(start))
            .map_err(|_| FileError::Failed)
    }

    /// Removes the numbers and with them the permission to record. A link, or anything else that
    /// is not the file made by tokusa, is left alone and reported.
    pub fn disconnect(&self) -> Result<(), FileError> {
        let path = self.path()?;
        let leftover = path.with_extension("tmp");
        if [path, &leftover].iter().all(|file| {
            fs::symlink_metadata(file)
                .is_err_and(|e| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory))
        }) {
            return Ok(());
        }
        if !path.parent().is_some_and(is_real_dir) {
            return Err(FileError::Refused);
        }
        let _lock = self.lock(true, APP_WAIT)?;
        // Both are tried, even if the first one fails.
        let removed = [path, &leftover].map(|file| remove_own(file));
        removed.into_iter().collect()
    }

    /// Only under the lock, so one name is enough for the temporary file. What an interrupted
    /// call left there goes first.
    fn replace(&self, stored: &Stored, modified: Option<SystemTime>) -> io::Result<()> {
        let path = self.path().map_err(|_| ErrorKind::NotFound)?;
        let temporary = path.with_extension("tmp");
        remove_own(&temporary).map_err(|_| ErrorKind::PermissionDenied)?;
        if !matches!(open_own(path), Ok(_) | Err(FileError::Missing)) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let written = File::create_new(&temporary).and_then(|mut file| {
            file.write_all(&serde_json::to_vec(stored)?)?;
            if let Some(time) = modified {
                file.set_modified(time)?;
            }
            file.sync_all()
        });
        written
            .and_then(|()| fs::rename(&temporary, path))
            .inspect_err(|_| {
                let _ = fs::remove_file(&temporary);
            })
    }
}

/// Opens the file itself, never what a link leads to.
pub fn open_own(path: &Path) -> Result<File, FileError> {
    let file = OpenOptions::new()
        .read(true)
        // Without the second flag a folder of this name would look like a denied access.
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => FileError::Missing,
            _ => FileError::Failed,
        })?;
    let meta = file.metadata().map_err(|_| FileError::Failed)?;
    let plain = meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0;
    if !plain || !path.parent().is_some_and(is_real_dir) || !is_own(&file) {
        Err(FileError::Refused)
    } else if has_other_names(&file) {
        Err(FileError::Shared)
    } else {
        Ok(file)
    }
}

pub fn remove_own(path: &Path) -> Result<(), FileError> {
    match open_own(path) {
        Ok(_) => fs::remove_file(path).map_err(|_| FileError::Failed),
        Err(FileError::Missing) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Without the first check, a list of the right values would be taken for the object as well.
fn parse_object<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    if bytes.trim_ascii_start().first() != Some(&b'{') {
        return None;
    }
    // The parser skips over text nobody asked for without looking at it.
    serde_json::from_str(std::str::from_utf8(bytes).ok()?).ok()
}

/// Whether the file belongs to this user, or to the administrators because the app was started
/// as one.
fn is_own(file: &File) -> bool {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // A user id takes at most 68 bytes. `u64` keeps the pointer in front of it aligned.
    let mut user = [0u64; 16];
    let mut len = size_of_val(&user) as u32;
    let known = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    };
    let (mut owner, mut descriptor) = (null_mut(), null_mut());
    let found = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if found != ERROR_SUCCESS {
        return false;
    }
    let own = known != 0
        && !owner.is_null()
        && unsafe {
            EqualSid(owner, (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0
                || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0
        };
    unsafe { LocalFree(descriptor) };
    own
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;

    const NOW: i64 = 1_893_456_000_000;
    const SEC: i64 = NOW / 1000;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("tokusa-test-{}-limits-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            // Without a link or a short name on the way, as `%LOCALAPPDATA%` normally is.
            Self(crate::local_paths::plain_path(&fs::canonicalize(root).unwrap()).unwrap())
        }
        fn tokusa(&self) -> PathBuf {
            self.0.join("tokusa")
        }
        fn json(&self) -> PathBuf {
            self.tokusa().join("claude-limits.json")
        }
        fn file(&self) -> LimitsFile {
            LimitsFile::new(self.tokusa())
        }
        fn connected(name: &str) -> (Self, LimitsFile) {
            let folder = Self::new(name);
            let file = folder.file();
            file.begin(NOW);
            file.connect(NOW).unwrap();
            (folder, file)
        }
        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(self.tokusa())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn status(limits: serde_json::Value) -> Vec<u8> {
        serde_json::json!({ "cwd": "C:\\MARK", "session_id": "MARK", "rate_limits": limits })
            .to_string()
            .into_bytes()
    }
    fn window(used: f64, after_sec: i64) -> serde_json::Value {
        serde_json::json!({ "used_percentage": used, "resets_at": SEC + after_sec })
    }
    fn parse(bytes: &[u8]) -> Result<Option<MinimalLimits>, IntakeError> {
        parse_status(bytes, NOW)
    }
    fn values(used: f64, observed_at_ms: i64) -> MinimalLimits {
        MinimalLimits {
            five_hour: Some(Limit {
                used_pct: used,
                resets_at_sec: SEC + 3600,
            }),
            seven_day: None,
            observed_at_ms,
        }
    }

    #[test]
    fn only_complete_open_windows_are_taken() {
        let both = parse(&status(serde_json::json!({
            "five_hour": window(23.5, 60), "seven_day": window(50.0, 120),
            "spend_limit": window(180.0, 60)
        })))
        .unwrap()
        .unwrap();
        assert_eq!(status_text(Some(&both)), "5h 24% · 7d 50%");
        assert_eq!(both.observed_at_ms, NOW);
        assert_eq!(both.five_hour.unwrap().used_pct, 23.5);

        let week = serde_json::json!({ "used_percentage": 41, "resets_at": SEC + 60 });
        let bad = |key: &str, value: serde_json::Value| {
            let mut window = window(10.0, 60);
            window[key] = value;
            window
        };
        use serde_json::{json, Value::Null};
        for broken in [
            Null,
            json!("MARK"),
            json!([1, "MARK"]),
            json!({}),
            json!({ "used_percentage": 10 }),
            json!({ "resets_at": SEC + 60 }),
            bad("used_percentage", json!(-0.1)),
            bad("used_percentage", json!(100.1)),
            bad("used_percentage", json!("10")),
            bad("used_percentage", Null),
            bad("resets_at", json!(SEC)),
            bad("resets_at", json!(0)),
            bad("resets_at", json!(-5)),
            bad("resets_at", json!(1e300)),
            bad("resets_at", json!({ "MARK": 1 })),
        ] {
            let one = parse(&status(json!({ "five_hour": broken, "seven_day": week })));
            let one = one.unwrap().unwrap();
            assert_eq!(one.five_hour, None, "{broken}");
            assert_eq!(status_text(Some(&one)), "7d 41%");
            let none = parse(&status(json!({ "five_hour": broken })));
            assert_eq!(none, Ok(None), "{broken}");
        }
        for (edge, text) in [(0.0, "5h 0%"), (100.0, "5h 100%")] {
            let limits = parse(&status(json!({ "five_hour": window(edge, 1) }))).unwrap();
            assert_eq!(status_text(limits.as_ref()), text);
        }
        // Before the first answer of a session, and for accounts without these limits.
        for limits in [Null, json!(7), json!([]), json!({})] {
            assert_eq!(parse(&status(limits)), Ok(None));
        }
        assert_eq!(parse(b"{}"), Ok(None));
        assert_eq!(status_text(None), "—");
    }

    #[test]
    fn broken_or_too_much_input_gives_nothing() {
        let good = status(serde_json::json!({ "five_hour": window(1.0, 60) }));
        for cut in [0, 1, good.len() / 2, good.len() - 1] {
            assert_eq!(parse(&good[..cut]), Err(IntakeError::NotJson));
        }
        let twice = [good.clone(), good.clone()].concat();
        assert_eq!(parse(&twice), Err(IntakeError::NotJson));
        for other in ["7", "null", "[]", r#"[{"five_hour":{}}]"#, "MARK"] {
            assert_eq!(parse(other.as_bytes()), Err(IntakeError::NotJson));
        }

        let padded = |size: usize| {
            let mut bytes = good.clone();
            bytes.resize(size, b' ');
            bytes
        };
        assert!(parse(&padded(MAX_INPUT)).unwrap().is_some());
        assert_eq!(parse(&padded(MAX_INPUT + 1)), Err(IntakeError::TooLarge));
        // It stops there instead of reading on for ever.
        assert_eq!(
            parse_status(io::repeat(b' '), NOW),
            Err(IntakeError::TooLarge)
        );
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(ErrorKind::BrokenPipe.into())
            }
        }
        assert_eq!(parse_status(Broken, NOW), Err(IntakeError::ReadFailed));
    }

    #[test]
    fn only_six_numbers_are_stored() {
        let (folder, file) = Folder::connected("numbers");
        assert_eq!(fs::read(folder.json()).unwrap(), b"{}");
        let input = status(serde_json::json!({
            "five_hour": window(23.5, 60), "seven_day": window(50.0, 120)
        }));
        let limits = parse_status(input.as_slice(), NOW + 5).unwrap().unwrap();
        assert_eq!(
            file.publish_at(limits, || NOW + 9),
            PublishResult::Published
        );
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.json()).unwrap()).unwrap();
        assert_eq!(
            stored,
            serde_json::json!({
                "fiveHourUsedPct": 23.5, "fiveHourResetsAtSec": SEC + 60,
                "sevenDayUsedPct": 50.0, "sevenDayResetsAtSec": SEC + 120,
                "observedAtMs": NOW + 5, "lastReceivedAtMs": NOW + 5
            })
        );
        assert_eq!(file.read(), Ok(Some(limits)));
        // One window alone replaces both.
        assert_eq!(
            file.publish_at(values(1.0, NOW + 6), || NOW + 9),
            PublishResult::Published
        );
        assert_eq!(file.read(), Ok(Some(values(1.0, NOW + 6))));
        assert_eq!(folder.names(), ["claude-limits.json", "claude-limits.lock"]);
        assert_eq!(
            fs::read(folder.tokusa().join("claude-limits.lock")).unwrap(),
            b""
        );
    }

    #[test]
    fn the_latest_received_wins_whoever_finishes_first() {
        let (_folder, file) = Folder::connected("order");
        let publish = |limits| file.publish_at(limits, || NOW + 1000);
        assert_eq!(publish(values(20.0, NOW + 20)), PublishResult::Published);
        assert_eq!(publish(values(10.0, NOW + 10)), PublishResult::NotNewer);
        // At the same moment the first one stays.
        assert_eq!(publish(values(30.0, NOW + 20)), PublishResult::NotNewer);
        // The same numbers again do not look like a new measurement.
        assert_eq!(publish(values(20.0, NOW + 30)), PublishResult::Unchanged);
        assert_eq!(file.read(), Ok(Some(values(20.0, NOW + 20))));
        let both_times = Ok(Some((values(20.0, NOW + 20), NOW + 30)));
        assert_eq!(file.read_received(), both_times);
        // But they were received: what came in before them is older.
        assert_eq!(publish(values(21.0, NOW + 25)), PublishResult::NotNewer);
        assert_eq!(publish(values(20.0, NOW + 30)), PublishResult::NotNewer);
        assert_eq!(file.read(), Ok(Some(values(20.0, NOW + 20))));
        assert_eq!(file.read_received(), both_times);
        assert_eq!(publish(values(21.0, NOW + 35)), PublishResult::Published);
        // A window that has reset while waiting is not worth storing.
        assert_eq!(
            file.publish_at(values(5.0, NOW + 40), || NOW + 3_600_000),
            PublishResult::NotNewer
        );
        // The clock was set back: the stored time lies ahead and must not block for ever.
        assert_eq!(
            file.publish_at(values(6.0, NOW + 1), || NOW + 2),
            PublishResult::Published
        );
        assert_eq!(file.read(), Ok(Some(values(6.0, NOW + 1))));
    }

    /// X at t1, Y at t2, X again at t3, in every order in which they can finish.
    #[test]
    fn the_order_of_arrival_counts_also_for_equal_numbers() {
        let arrivals = [(1, 20.0), (2, 40.0), (3, 20.0)];
        for (order, first_seen) in [
            ([0, 1, 2], 3),
            ([0, 2, 1], 1),
            ([1, 0, 2], 3),
            ([1, 2, 0], 3),
            ([2, 0, 1], 3),
            ([2, 1, 0], 3),
        ] {
            let (folder, file) = Folder::connected("arrivals");
            for i in order {
                let (at, used) = arrivals[i];
                file.publish_at(values(used, NOW + at), || NOW + 1000);
            }
            let kept = file.read().unwrap().unwrap();
            assert_eq!(kept, values(20.0, NOW + first_seen), "{order:?}");
            assert_eq!(file.read_received(), Ok(Some((kept, NOW + 3))));
            let raw = fs::read(folder.json()).unwrap();
            let stored: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(stored["lastReceivedAtMs"], serde_json::json!(NOW + 3));
            assert_eq!(stored.as_object().unwrap().len(), 4, "one window");
        }
    }

    /// A second name leads to a file that may belong to something else.
    #[test]
    fn a_file_with_two_names_is_neither_read_nor_changed_nor_removed() {
        let (folder, file) = Folder::connected("two-names");
        file.publish_at(values(77.0, NOW + 1), || NOW + 2);
        let other = folder.0.join("other.json");
        fs::hard_link(folder.json(), &other).unwrap();
        let before = fs::read(&other).unwrap();
        assert_eq!(file.read(), Err(FileError::Shared));
        let result = file.publish_at(values(5.0, NOW + 3), || NOW + 4);
        assert_eq!(result, PublishResult::Failed);
        file.begin(NOW + 5);
        assert_eq!(file.connect(NOW + 5), Err(FileError::Shared));
        assert_eq!(file.disconnect(), Err(FileError::Shared));
        for path in [&other, &folder.json()] {
            assert_eq!(fs::read(path).unwrap(), before);
        }
        // With one name left, it is an ordinary file again.
        fs::remove_file(&other).unwrap();
        assert_eq!(file.disconnect(), Ok(()));
    }

    #[test]
    fn many_at_once_leave_the_latest() {
        let (folder, file) = Folder::connected("race");
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let file = &file;
                scope.spawn(move || {
                    for i in 0..12 {
                        let next = values(f64::from(i), NOW + i64::from(i) * 10 + thread);
                        while file.publish_at(next, || NOW + 9999) == PublishResult::Busy {}
                    }
                });
            }
        });
        let last = file.read().unwrap().unwrap();
        assert_eq!(last.five_hour.unwrap().used_pct, 11.0);
        assert_eq!(folder.names(), ["claude-limits.json", "claude-limits.lock"]);
    }

    #[test]
    fn nothing_is_recorded_without_a_connection() {
        let folder = Folder::new("off");
        let file = folder.file();
        let publish = |at| file.publish_at(values(1.0, at), || NOW + 1000);
        assert_eq!(publish(NOW), PublishResult::NotConnected);
        assert!(!folder.tokusa().exists());
        assert_eq!(file.read(), Err(FileError::Missing));
        assert_eq!(file.disconnect(), Ok(()), "nothing to remove is fine");
        assert!(!folder.tokusa().exists());

        file.begin(NOW + 100);
        file.connect(NOW + 100).unwrap();
        assert_eq!(file.read(), Ok(None));
        // Received before the connection was made, finished after it.
        assert_eq!(publish(NOW + 99), PublishResult::NotNewer);
        assert_eq!(publish(NOW + 100), PublishResult::Published);
        // The app was closed and opened: the connection goes on.
        assert_eq!(folder.file().read(), Ok(Some(values(1.0, NOW + 100))));
        folder.file().keep(NOW + 500).unwrap();
        assert_eq!(folder.file().read(), Ok(Some(values(1.0, NOW + 100))));
        // Connected anew without the end in between: it begins empty all the same.
        file.connect(NOW + 600).unwrap();
        assert_eq!(fs::read(folder.json()).unwrap(), b"{}");

        file.disconnect().unwrap();
        assert_eq!(folder.names(), ["claude-limits.lock"]);
        assert_eq!(publish(NOW + 200), PublishResult::NotConnected);
        assert_eq!(folder.names(), ["claude-limits.lock"]);

        file.begin(NOW + 300);
        file.connect(NOW + 300).unwrap();
        assert_eq!(publish(NOW + 200), PublishResult::NotNewer, "from before");
        assert_eq!(file.read(), Ok(None));
    }

    #[test]
    fn a_new_connection_never_shows_what_could_not_be_removed() {
        let (folder, file) = Folder::connected("stuck");
        file.publish_at(values(77.0, NOW + 1), || NOW + 2);
        // Somebody has it open in a way that forbids to replace or remove it.
        let held = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(folder.json())
            .unwrap();
        assert_eq!(file.disconnect(), Err(FileError::Failed));
        file.begin(NOW + 10);
        assert_eq!(file.connect(NOW + 10), Err(FileError::Failed));
        assert_eq!(file.read(), Ok(None));
        drop(held);
        file.connect(NOW + 20).unwrap();
        assert_eq!(fs::read(folder.json()).unwrap(), b"{}");
        let late = file.publish_at(values(77.0, NOW + 9), || NOW + 30);
        assert_eq!(late, PublishResult::NotNewer);
        let next = file.publish_at(values(5.0, NOW + 25), || NOW + 30);
        assert_eq!(next, PublishResult::Published, "since the user connected");
    }

    #[test]
    fn a_busy_lock_is_not_waited_for() {
        let (folder, file) = Folder::connected("busy");
        let lock = file.lock(false, RECORD_WAIT).unwrap();
        let started = Instant::now();
        let result = file.publish_at(values(1.0, NOW + 1), || NOW + 2);
        assert_eq!(result, PublishResult::Busy);
        let waited = started.elapsed();
        assert!(waited >= RECORD_WAIT && waited < Duration::from_millis(200));
        assert_eq!(file.read(), Ok(None));
        drop(lock);
        let result = file.publish_at(values(1.0, NOW + 1), || NOW + 2);
        assert_eq!(result, PublishResult::Published);
        assert_eq!(folder.names().len(), 2);
    }

    #[test]
    fn an_interrupted_write_keeps_the_last_values() {
        let (folder, file) = Folder::connected("interrupted");
        file.publish_at(values(1.0, NOW + 1), || NOW + 2);
        let half = folder.tokusa().join("claude-limits.tmp");
        fs::write(&half, "{\"fiveHo").unwrap();
        assert_eq!(folder.file().read(), Ok(Some(values(1.0, NOW + 1))));
        let result = file.publish_at(values(2.0, NOW + 3), || NOW + 4);
        assert_eq!(result, PublishResult::Published);
        assert!(!half.exists());
        // Also when there is no next value, but the connection ends.
        fs::write(&half, "{").unwrap();
        file.disconnect().unwrap();
        assert_eq!(folder.names(), ["claude-limits.lock"]);
        fs::write(&half, "{").unwrap();
        file.disconnect().unwrap();
        assert_eq!(folder.names(), ["claude-limits.lock"]);
    }

    #[test]
    fn a_file_without_the_second_time_uses_the_first() {
        let (folder, file) = Folder::connected("one-time");
        let write = |text: &str| fs::write(folder.json(), text).unwrap();
        let numbers = format!(
            r#""fiveHourUsedPct":7,"fiveHourResetsAtSec":{},"observedAtMs":{}"#,
            SEC + 3600,
            NOW + 5
        );
        write(&format!("{{{numbers}}}"));
        let first = values(7.0, NOW + 5);
        assert_eq!(file.read_received(), Ok(Some((first, NOW + 5))));
        for (last, expected) in [
            (NOW + 5, Ok(Some((first, NOW + 5)))),
            (NOW + 6, Ok(Some((first, NOW + 6)))),
            (NOW + 4, Err(FileError::Damaged)),
            (0, Err(FileError::Damaged)),
            (-1, Err(FileError::Damaged)),
        ] {
            write(&format!(r#"{{{numbers},"lastReceivedAtMs":{last}}}"#));
            assert_eq!(file.read_received(), expected, "{last}");
        }
        // From before the connection of this run, although the same numbers came again since.
        write(&format!(r#"{{{numbers},"lastReceivedAtMs":{}}}"#, NOW + 90));
        file.begin(NOW + 50);
        assert_eq!(file.read_received(), Ok(None));
    }

    #[test]
    fn a_damaged_file_is_reported_and_replaced_by_the_next_value() {
        let good = serde_json::to_string(&Stored::new(values(1.0, NOW + 1), NOW + 1)).unwrap();
        for text in [
            "",
            "{",
            "[]",
            r#"{"plan":1}"#,
            r#"{"observedAtMs":5}"#,
            r#"{"fiveHourUsedPct":1,"observedAtMs":5}"#,
            r#"{"fiveHourUsedPct":1,"fiveHourResetsAtSec":5}"#,
            r#"{"fiveHourUsedPct":101,"fiveHourResetsAtSec":5,"observedAtMs":5}"#,
            r#"{"fiveHourUsedPct":"1","fiveHourResetsAtSec":5,"observedAtMs":5}"#,
            r#"{"fiveHourUsedPct":1,"fiveHourResetsAtSec":5.5,"observedAtMs":5}"#,
            &format!("{good}{}", " ".repeat(1024)),
        ] {
            let folder = Folder::new("damaged");
            fs::create_dir(folder.tokusa()).unwrap();
            fs::write(folder.json(), text).unwrap();
            fs::write(folder.tokusa().join("claude-limits.lock"), "").unwrap();
            let file = folder.file();
            assert_eq!(file.read(), Err(FileError::Damaged), "{text}");
            let now = super::now_ms();
            let mut next = values(9.0, now + 60_000);
            next.five_hour.as_mut().unwrap().resets_at_sec = now / 1000 + 3600;
            let result = file.publish_at(next, || now + 60_001);
            assert_eq!(result, PublishResult::Published, "{text}");
            assert_eq!(file.read(), Ok(Some(next)));
        }
    }

    fn junction(link: &Path, target: &Path) {
        let made = std::process::Command::new("cmd")
            .raw_arg(format!(
                "/c mklink /j \"{}\" \"{}\"",
                link.display(),
                target.display()
            ))
            .output()
            .unwrap();
        assert!(made.status.success());
    }

    #[test]
    fn links_and_foreign_places_are_left_alone() {
        // The whole folder is a link.
        let folder = Folder::new("linked-folder");
        let target = folder.0.join("target");
        fs::create_dir(&target).unwrap();
        for name in ["claude-limits.json", "claude-limits.lock"] {
            fs::write(target.join(name), "{}").unwrap();
        }
        junction(&folder.tokusa(), &target);
        let file = folder.file();
        assert_eq!(file.read(), Err(FileError::Refused));
        assert_eq!(file.connect(NOW), Err(FileError::Refused));
        assert_eq!(file.disconnect(), Err(FileError::Refused));
        let result = file.publish_at(values(1.0, i64::MAX), || i64::MAX);
        assert_eq!(result, PublishResult::Failed);
        assert_eq!(fs::read(target.join("claude-limits.json")).unwrap(), b"{}");
        fs::remove_dir(folder.tokusa()).unwrap();

        // Something else has the name of the file, or of the temporary one.
        for name in ["claude-limits.json", "claude-limits.tmp"] {
            let folder = Folder::new("linked-file");
            let target = folder.0.join("target");
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join("mine.txt"), "keep").unwrap();
            let file = folder.file();
            file.connect(NOW).unwrap();
            let link = folder.tokusa().join(name);
            let _ = fs::remove_file(&link);
            junction(&link, &target);
            let now = super::now_ms();
            let result = file.publish_at(values(1.0, now + 5), || now + 6);
            assert_eq!(result, PublishResult::Failed, "{name}");
            assert_eq!(file.disconnect(), Err(FileError::Refused), "{name}");
            assert!(link.exists());
            assert_eq!(fs::read_to_string(target.join("mine.txt")).unwrap(), "keep");
            fs::remove_dir(&link).unwrap();
        }
    }

    #[test]
    fn a_folder_without_the_right_to_write_fails_quietly() {
        let (folder, file) = Folder::connected("denied");
        file.publish_at(values(1.0, NOW + 1), || NOW + 2);
        let icacls = |args: [&str; 2]| {
            let done = std::process::Command::new("icacls")
                .arg(folder.tokusa())
                .args(args)
                .output();
            assert!(done.unwrap().status.success());
        };
        icacls(["/deny", "*S-1-1-0:(WD,AD,DC)"]);
        let result = file.publish_at(values(2.0, NOW + 3), || NOW + 4);
        icacls(["/remove:d", "*S-1-1-0"]);
        assert_eq!(result, PublishResult::Failed);
        assert_eq!(file.read(), Ok(Some(values(1.0, NOW + 1))));
    }
}
