//! What has gone wrong with the CLIs in the last days, in a small file that stays on this PC. It has
//! nothing but the times, numbers and fixed words of `QueryError`: no text of a program, no path, no
//! account and no limit. Nothing here decides anything. Whatever cannot be noted is simply left out.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime};
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use tokusa_lib::claude_limits::{open_own, FileError};
use tokusa_lib::local_paths::is_real_dir;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorCount, GetSystemTimes, ALL_PROCESSOR_GROUPS,
};

use crate::cli_paths::CliKind;
use crate::models::FetchError;
use crate::providers::Trigger;

const HOUR_MS: i64 = 3_600_000;
const KEEP_MS: i64 = 7 * 24 * HOUR_MS;
/// For each of the two files.
const LIMIT: usize = 65_536;
/// As many can wait for the disk. More are left out.
const QUEUE: usize = 32;
const TIME: &str = "%Y-%m-%dT%H:%M:%SZ";
/// What is in front of each value of a line, and the words that there are, all in their order.
const KEYS: [&str; 10] = [
    "{\"atUtc\":",
    "\"service\":",
    "\"trigger\":",
    "\"result\":",
    "\"phase\":",
    "\"totalMs\":",
    "\"startMs\":",
    "\"responseMs\":",
    "\"cleanupMs\":",
    "\"cpuPercent\":",
];
const WORDS: [&[&str]; 4] = [
    &["claude", "codex", "antigravity"],
    &["manual", "connected", "scheduled"],
    &[
        "missingCli",
        "pathChanged",
        "environmentUnsupported",
        "unexpectedChild",
        "authRequired",
        "unsupported",
        "unsupportedResponse",
        "trafficRestricted",
        "limitsUnavailable",
        "noData",
        "invalidData",
        "timeout",
        "limited",
        "unavailable",
        "cleanupDelayed",
    ],
    &["start", "response", "cleanup"],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Cause {
    Manual,
    Connected,
    Scheduled,
}

/// The codes of `FetchError` that a CLI can end with, and that it does not end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Found {
    MissingCli,
    PathChanged,
    EnvironmentUnsupported,
    UnexpectedChild,
    AuthRequired,
    Unsupported,
    UnsupportedResponse,
    TrafficRestricted,
    LimitsUnavailable,
    NoData,
    InvalidData,
    Timeout,
    Limited,
    Unavailable,
    CleanupDelayed,
}

impl Found {
    /// None for what the user has taken back, which is no error.
    fn of(error: FetchError) -> Option<Self> {
        Some(match error {
            FetchError::Disabled => return None,
            FetchError::MissingCli => Self::MissingCli,
            FetchError::PathChanged => Self::PathChanged,
            FetchError::EnvironmentUnsupported => Self::EnvironmentUnsupported,
            FetchError::UnexpectedChild => Self::UnexpectedChild,
            FetchError::AuthRequired => Self::AuthRequired,
            FetchError::Unsupported => Self::Unsupported,
            FetchError::UnsupportedResponse => Self::UnsupportedResponse,
            FetchError::TrafficRestricted => Self::TrafficRestricted,
            FetchError::LimitsUnavailable => Self::LimitsUnavailable,
            FetchError::NoData => Self::NoData,
            FetchError::InvalidData | FetchError::Withheld => Self::InvalidData,
            FetchError::Timeout => Self::Timeout,
            FetchError::Limited { .. } => Self::Limited,
            FetchError::Unavailable => Self::Unavailable,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Phase {
    /// Until the program runs.
    Start,
    /// Until its end begins.
    Response,
    /// Until nothing is left of it.
    Cleanup,
}

/// One line of the file, and everything there is to know about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryError {
    /// In whole seconds.
    #[serde(
        rename = "atUtc",
        serialize_with = "write_time",
        deserialize_with = "read_time"
    )]
    at_ms: i64,
    service: CliKind,
    trigger: Cause,
    result: Found,
    phase: Phase,
    total_ms: u64,
    start_ms: u64,
    response_ms: u64,
    cleanup_ms: u64,
    /// Of the whole PC. The key is there also if it is not known.
    #[serde(deserialize_with = "Option::deserialize")]
    cpu_percent: Option<u8>,
}

fn write_time<S: Serializer>(at_ms: &i64, serializer: S) -> Result<S::Ok, S::Error> {
    let at = DateTime::from_timestamp_millis(*at_ms).ok_or(serde::ser::Error::custom("time"))?;
    serializer.serialize_str(&at.format(TIME).to_string())
}

fn read_time<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    let text = String::deserialize(deserializer)?;
    let at = time_of(&text).ok_or(de::Error::custom("time"))?;
    Ok(at.and_utc().timestamp_millis())
}

fn time_of(text: &str) -> Option<NaiveDateTime> {
    let at = NaiveDateTime::parse_from_str(text, TIME).ok()?;
    // The same time can be written in more than one way, but only one is ours.
    (at.format(TIME).to_string() == text).then_some(at)
}

impl QueryError {
    fn read(line: &[u8]) -> Option<Self> {
        let is_object = line.starts_with(b"{");
        let row: Self = serde_json::from_slice(line).ok().filter(|_| is_object)?;
        let sum = (row.start_ms.checked_add(row.response_ms))?.checked_add(row.cleanup_ms)?;
        let is_possible = sum == row.total_ms && row.cpu_percent.is_none_or(|cpu| cpu <= 100);
        is_possible.then_some(row)
    }
}

/// What all processors have done since the PC was started, in units of 100 ns. `kernel` has the idle
/// time in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    idle: u64,
    kernel: u64,
    user: u64,
    processors: u32,
}

impl Sample {
    fn read() -> Option<Self> {
        let [mut idle, mut kernel, mut user] = [FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        }; 3];
        let known = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0;
        let long =
            |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
        known.then(|| Self {
            idle: long(idle),
            kernel: long(kernel),
            user: long(user),
            processors: unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) },
        })
    }
}

/// How busy the whole PC was between these two. None if that cannot be said: beyond 64 processors
/// Windows only counts some of them.
fn cpu_percent(from: Option<Sample>, to: Option<Sample>) -> Option<u8> {
    let (from, to) = (from?, to?);
    if from.processors != to.processors || !(1..=64).contains(&from.processors) {
        return None;
    }
    let idle = to.idle.checked_sub(from.idle)?;
    let kernel = to.kernel.checked_sub(from.kernel)?;
    let user = to.user.checked_sub(from.user)?;
    let all = u128::from(kernel) + u128::from(user);
    if all == 0 || idle > kernel {
        return None;
    }
    let busy = all - u128::from(idle);
    u8::try_from((100 * busy + all / 2) / all).ok()
}

type Probe = Box<dyn Fn() -> Option<Sample> + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Where errors are handed in. By default nothing becomes of them.
#[derive(Clone, Default)]
pub struct Log(Option<Arc<Desk>>);

struct Desk {
    queue: SyncSender<QueryError>,
    probe: Probe,
}

impl Log {
    /// The one of this PC.
    #[cfg(not(test))]
    pub fn system() -> Self {
        let folder = dirs::data_local_dir().map(|local| local.join("tokusa"));
        let clock = Arc::new(crate::models::now_ms);
        let begun = folder.and_then(|folder| Self::begin(folder, clock, Box::new(Sample::read)));
        begun.map(|(log, _)| log).unwrap_or_default()
    }

    /// `AppState` is never made in a test, so nothing here ever gets to the files of the user.
    #[cfg(test)]
    pub fn system() -> Self {
        panic!("the files of the user are no place for a test");
    }

    /// Nobody ever waits for the thread that writes. It ends when all of the log is gone.
    fn begin(folder: PathBuf, clock: Clock, probe: Probe) -> Option<(Self, JoinHandle<()>)> {
        #[cfg(test)]
        tests::assert_temporary(&folder);
        let (queue, errors) = sync_channel(QUEUE);
        let writes = move || write(&folder, &*clock, &errors);
        let writer = std::thread::Builder::new().spawn(writes).ok()?;
        Some((Self(Some(Arc::new(Desk { queue, probe }))), writer))
    }

    fn sample(&self) -> Option<Sample> {
        self.0.as_ref().and_then(|desk| (desk.probe)())
    }

    /// Left out if there is no room for it at this moment.
    fn try_record(&self, event: QueryError) {
        if let Some(desk) = &self.0 {
            let _ = desk.queue.try_send(event);
        }
    }
}

/// How far one run has come. Only for the log: neither what may run nor what is late depends on it.
pub struct Track {
    log: Log,
    service: CliKind,
    trigger: Trigger,
    /// Of the connection it is for.
    pub generation: u64,
    clock: Clock,
    counter: Clock,
    progress: Mutex<Progress>,
}

/// The times are by the counter.
#[derive(Clone, Copy, Default)]
struct Progress {
    from: Option<i64>,
    cpu: Option<Sample>,
    runs: Option<i64>,
    ends: Option<i64>,
    /// Where it was first known that there will be no answer.
    failed: Option<Phase>,
    /// The same for an unexpected program, which can be found later and counts more.
    warned: Option<Phase>,
}

impl Progress {
    fn phase(&self) -> Phase {
        match (self.runs, self.ends) {
            (_, Some(_)) => Phase::Cleanup,
            (Some(_), None) => Phase::Response,
            (None, None) => Phase::Start,
        }
    }
}

impl Track {
    pub fn new(
        log: Log,
        (service, trigger, generation): (CliKind, Trigger, u64),
        clock: Clock,
        counter: Clock,
    ) -> Self {
        Self {
            log,
            service,
            trigger,
            generation,
            clock,
            counter,
            progress: Mutex::default(),
        }
    }

    /// The request begins now.
    pub fn begins(&self) {
        let (cpu, now) = (self.log.sample(), (self.counter)());
        let mut progress = self.progress.lock().unwrap();
        (progress.cpu, progress.from) = (cpu, Some(now));
    }

    /// The program runs now.
    pub fn runs(&self) {
        let now = (self.counter)();
        self.progress.lock().unwrap().runs.get_or_insert(now);
    }

    /// Its end begins now, unless it has already.
    pub fn ends(&self) {
        let now = (self.counter)();
        self.progress.lock().unwrap().ends.get_or_insert(now);
    }

    /// There will be no answer.
    pub fn fails(&self) {
        let mut progress = self.progress.lock().unwrap();
        let phase = progress.phase();
        progress.failed.get_or_insert(phase);
    }

    /// The same, but it is what the program has said, although that is only looked at now.
    pub fn fails_by_its_answer(&self) {
        let mut progress = self.progress.lock().unwrap();
        progress.failed.get_or_insert(Phase::Response);
    }

    /// There is an unexpected program.
    pub fn warns(&self) {
        let mut progress = self.progress.lock().unwrap();
        let phase = progress.phase();
        progress.warned.get_or_insert(phase);
    }

    /// It takes too long to end.
    pub fn is_late(&self) {
        let progress = *self.progress.lock().unwrap();
        self.event(Found::CleanupDelayed, progress.phase(), progress)
            .record(self);
    }

    /// Nothing is left of it. None if that is no error.
    pub fn failure(&self, error: FetchError) -> Option<Event> {
        let result = Found::of(error)?;
        let progress = *self.progress.lock().unwrap();
        let known = match result {
            Found::UnexpectedChild => progress.warned,
            _ => progress.failed,
        };
        let phase = known.unwrap_or(progress.phase());
        Some(self.event(result, phase, progress))
    }

    fn event(&self, result: Found, phase: Phase, progress: Progress) -> Event {
        let now = (self.counter)();
        let from = progress.from.unwrap_or(now).min(now);
        let ends = progress.ends.unwrap_or(now).clamp(from, now);
        let runs = progress.runs.unwrap_or(ends).clamp(from, now);
        let ends = ends.max(runs);
        let ms = |from: i64, to: i64| to.abs_diff(from);
        let event = QueryError {
            at_ms: (self.clock)().div_euclid(1000) * 1000,
            service: self.service,
            trigger: match self.trigger {
                Trigger::Manual => Cause::Manual,
                Trigger::Connected => Cause::Connected,
                _ => Cause::Scheduled,
            },
            result,
            phase,
            total_ms: ms(from, now),
            start_ms: ms(from, runs),
            response_ms: ms(runs, ends),
            cleanup_ms: ms(ends, now),
            cpu_percent: None,
        };
        Event(event, progress.cpu)
    }
}

/// One that is still without the share of the processors.
pub struct Event(QueryError, Option<Sample>);

impl Event {
    pub fn record(self, track: &Track) {
        let Self(event, from) = self;
        track.log.try_record(QueryError {
            cpu_percent: cpu_percent(from, track.log.sample()),
            ..event
        });
    }
}

/// Everything that is ever done with the files, one after the other.
fn write(folder: &Path, clock: &dyn Fn() -> i64, errors: &Receiver<QueryError>) {
    let mut next = tidy(folder, clock(), None);
    loop {
        let event = match next {
            Some(wait) => errors.recv_timeout(wait),
            None => errors.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        next = match event {
            Ok(event) => tidy(folder, clock(), Some(event)),
            Err(RecvTimeoutError::Timeout) => tidy(folder, clock(), None),
            Err(RecvTimeoutError::Disconnected) => return,
        };
    }
}

/// Leaves out what is too old and adds this one. Returns when to do that again. That is after an hour
/// at the latest, as the clock can be set and the PC can sleep.
fn tidy(folder: &Path, now_ms: i64, event: Option<QueryError>) -> Option<Duration> {
    let oldest = match rewrite(folder, now_ms, event) {
        Some(rows) => rows.iter().map(|row| row.at_ms).min()?,
        None => now_ms,
    };
    let left = (oldest + KEEP_MS - now_ms).clamp(1000, HOUR_MS);
    Some(Duration::from_millis(left as u64))
}

/// None if the files are not as they should be. Then nothing is changed.
fn rewrite(folder: &Path, now_ms: i64, event: Option<QueryError>) -> Option<Vec<QueryError>> {
    let [path, pending] = ["query-errors.jsonl", "query-errors.pending"].map(|n| folder.join(n));
    let left = match open_own(&pending) {
        Err(FileError::Missing) => None,
        Ok(file) => {
            let identity = identity(&file)?;
            read_rows(file, identity)?;
            Some(identity)
        }
        Err(_) => return None,
    };
    let (found, mut rows, lines) = match open_own(&path) {
        Err(FileError::Missing) if is_real_dir(folder) => (None, Vec::new(), 0),
        Ok(file) if !file.metadata().ok()?.permissions().readonly() => {
            let identity = identity(&file)?;
            let (rows, lines) = read_rows(file, identity)?;
            (Some(identity), rows, lines)
        }
        _ => return None,
    };
    // What is left of an interrupted attempt is not used.
    if let Some(left) = left {
        remove_same(&pending, left)?;
    }
    let is_new = event.is_some();
    rows.extend(event);
    rows.retain(|row| (0..KEEP_MS).contains(&(now_ms - row.at_ms)));
    rows.sort_by_key(|row| row.at_ms);
    let mut texts = Vec::new();
    for row in &rows {
        texts.push(serde_json::to_string(row).ok()? + "\n");
    }
    let mut size: usize = texts.iter().map(String::len).sum();
    let too_many = texts.iter().take_while(|text| {
        let is_over = size > LIMIT;
        size -= if is_over { text.len() } else { 0 };
        is_over
    });
    let too_many = too_many.count();
    rows.drain(..too_many);
    if !is_new && rows.len() == lines {
        return Some(rows);
    }
    let bytes = texts.split_off(too_many).concat();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&pending)
        .ok()?;
    let written = file.write_all(bytes.as_bytes());
    let written = written.and_then(|()| file.sync_all()).is_ok();
    let made = identity(&file)?;
    drop(file);
    #[cfg(test)]
    tests::before(tests::Step::Replace);
    // Only what was read is replaced, and only by what was just written.
    let is_same = match open_own(&path) {
        Err(FileError::Missing) => found.is_none(),
        Ok(file) => found.is_some() && identity(&file) == found,
        Err(_) => false,
    };
    if written && is_same && is_still(&pending, made) && fs::rename(&pending, &path).is_ok() {
        return Some(rows);
    }
    remove_same(&pending, made);
    None
}

/// All that are whole, and how many lines there are. None if this is not a file of ours: only its
/// last line can have been cut off.
fn read_rows(file: File, [.., size, _]: [u64; 4]) -> Option<(Vec<QueryError>, usize)> {
    if size > LIMIT as u64 {
        return None;
    }
    #[cfg(test)]
    tests::before(tests::Step::Read);
    let mut bytes = Vec::new();
    file.take(LIMIT as u64).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != size {
        return None;
    }
    let (mut rows, mut lines) = (Vec::new(), 0);
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        let whole = line.strip_suffix(b"\n");
        match QueryError::read(whole.unwrap_or(line)) {
            Some(row) => rows.push(row),
            None if whole.is_none() && is_cut(line) => {}
            None => return None,
        }
        lines += 1;
    }
    Some((rows, lines))
}

/// Whether some `QueryError` is written with exactly these bytes at its beginning. Every value but
/// the last one has to be whole, and the last one has to begin as one that is possible there.
fn is_cut(line: &[u8]) -> bool {
    let Ok(line) = std::str::from_utf8(line) else {
        return false;
    };
    let last = line.matches(',').count();
    // What the times that still follow come to.
    let mut left = u64::MAX;
    line.split(',').enumerate().all(|(i, part)| {
        let Some(key) = KEYS.get(i) else {
            return false;
        };
        let Some(value) = part.strip_prefix(key) else {
            return i == last && key.starts_with(part);
        };
        let fits = |whole: &str| whole == value || i == last && whole.starts_with(value);
        match i {
            // After some digits a day can only go on with a 0, and after others not with it.
            0 => ["\"2000-01-01T00:00:00Z\"", "\"2000-01-10T00:00:00Z\""]
                .iter()
                .filter_map(|end| Some(value.to_string() + end.get(value.len()..)?))
                .filter(|whole| fits(whole))
                .any(|whole| serde_json::from_str(&whole).is_ok_and(|at| time_of(at).is_some())),
            1..=4 => (WORDS[i - 1].iter()).any(|word| fits(&format!("\"{word}\""))),
            5..=7 if value.is_empty() => i == last,
            5..=7 => value.parse::<u64>().is_ok_and(|ms| {
                let is_possible = ms.to_string() == value && ms <= left;
                left = if i == 5 { ms } else { left.saturating_sub(ms) };
                is_possible
            }),
            8 => fits(&left.to_string()),
            _ => fits("null") || (0..=100).any(|cpu| fits(&cpu.to_string())),
        }
    })
}

/// Whether the file of this name is this one, and still as it was then.
fn is_still(path: &Path, known: [u64; 4]) -> bool {
    open_own(path).is_ok_and(|file| identity(&file) == Some(known))
}

/// Removes nothing but this one.
fn remove_same(path: &Path, known: [u64; 4]) -> Option<()> {
    #[cfg(test)]
    tests::before(tests::Step::Remove);
    is_still(path, known).then(|| fs::remove_file(path).ok())?
}

/// Which file this is, and which version of it.
fn identity(file: &File) -> Option<[u64; 4]> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let known = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
    let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
    let meta = file.metadata().ok().filter(|_| known)?;
    let volume = u64::from(info.dwVolumeSerialNumber);
    Some([volume, index, meta.file_size(), meta.last_write_time()])
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::providers::process_tests::junction;
    use serde_json::{json, Value};
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use std::time::Instant;

    const NOW: i64 = 1_893_456_000_000;

    /// What is about to be done with a file.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Step {
        Read,
        Replace,
        Remove,
    }

    type Hook = Box<dyn Fn(Step)>;

    thread_local! {
        /// Runs on this thread right before each step.
        static BEFORE: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub fn before(step: Step) {
        BEFORE.with_borrow(|before| before.iter().for_each(|before| before(step)));
    }

    /// Without this, a wrong folder would be the one of the user.
    pub fn assert_temporary(folder: &Path) {
        let there = folder.ancestors().find(|folder| folder.exists()).unwrap();
        let [there, temp] = [there, &std::env::temp_dir()].map(|p| fs::canonicalize(p).unwrap());
        assert!(there.starts_with(&temp) && there != temp, "{there:?}");
        let users = dirs::data_local_dir().map(|local| local.join("tokusa"));
        assert!(users.is_none_or(|users| !there.starts_with(users)));
    }

    fn folder(name: &str) -> PathBuf {
        let name = format!("tokusa-test-{}-errors-{name}", std::process::id());
        let folder = std::env::temp_dir().join(name).join("tokusa");
        let _ = fs::remove_dir_all(folder.parent().unwrap());
        fs::create_dir_all(&folder).unwrap();
        assert_temporary(&folder);
        folder
    }

    /// Its log is full and never gets to write, until the sender is gone.
    pub fn stuck(name: &str) -> (Sheet, std::sync::mpsc::Sender<()>) {
        let (gate, waits) = std::sync::mpsc::channel::<()>();
        let (looks, waits) = (Arc::new(AtomicUsize::new(0)), Mutex::new(waits));
        let seen = looks.clone();
        let clock = Arc::new(move || {
            // The first look is the one at the start.
            if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                let _ = waits.lock().unwrap().recv();
            }
            NOW + HOUR_MS
        });
        let sheet = Sheet::new(name, clock, Box::new(|| None));
        sheet.log.try_record(row(NOW));
        let until = Instant::now() + Duration::from_secs(20);
        while looks.load(Ordering::SeqCst) < 2 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        let begun = Instant::now();
        for i in 1..=QUEUE as i64 + 8 {
            sheet.log.try_record(row(NOW + i * 1000));
        }
        assert!(begun.elapsed() < Duration::from_secs(1));
        (sheet, gate)
    }

    /// A log in a folder of its own.
    pub struct Sheet {
        pub folder: PathBuf,
        pub log: Log,
        writer: JoinHandle<()>,
    }

    impl Sheet {
        pub fn new(name: &str, clock: Clock, probe: Probe) -> Self {
            let folder = folder(name);
            let (log, writer) = Log::begin(folder.clone(), clock, probe).unwrap();
            Self {
                folder,
                log,
                writer,
            }
        }

        /// Every line, once nobody else has this log any more.
        pub fn close(self) -> Vec<Value> {
            drop(self.log);
            let until = Instant::now() + Duration::from_secs(20);
            while !self.writer.is_finished() {
                assert!(Instant::now() < until, "somebody still has the log");
                std::thread::sleep(Duration::from_millis(1));
            }
            self.writer.join().unwrap();
            assert!(!self.folder.join("query-errors.pending").exists());
            let lines = lines(&self.folder);
            fs::remove_dir_all(self.folder.parent().unwrap()).unwrap();
            lines
        }
    }

    /// Only the keys and values that there may be.
    pub fn lines(folder: &Path) -> Vec<Value> {
        let text = fs::read_to_string(folder.join("query-errors.jsonl")).unwrap_or_default();
        assert!(text.is_empty() || text.ends_with('\n'));
        assert!(text.len() <= LIMIT);
        let lines = text.lines().map(|line| {
            let value: Value = serde_json::from_str(line).unwrap();
            assert_known(&value);
            assert!(QueryError::read(line.as_bytes()).is_some());
            value
        });
        lines.collect()
    }

    fn assert_known(line: &Value) {
        let known = |key: &str, all: &[&str]| all.contains(&line[key].as_str().unwrap());
        assert!(known("service", &["claude", "codex", "antigravity"]));
        assert!(known("trigger", &["manual", "connected", "scheduled"]));
        assert!(known("phase", &["start", "response", "cleanup"]));
        let codes = [
            "missingCli",
            "pathChanged",
            "environmentUnsupported",
            "unexpectedChild",
            "authRequired",
            "unsupported",
            "unsupportedResponse",
            "trafficRestricted",
            "limitsUnavailable",
            "noData",
            "invalidData",
            "timeout",
            "limited",
            "unavailable",
            "cleanupDelayed",
        ];
        assert!(known("result", &codes));
        let ms = |key: &str| line[key].as_u64().unwrap();
        let sum = ms("startMs") + ms("responseMs") + ms("cleanupMs");
        assert_eq!(sum, ms("totalMs"));
        let cpu = &line["cpuPercent"];
        assert!(cpu.is_null() || cpu.as_u64().unwrap() <= 100);
        let at = line["atUtc"].as_str().unwrap().as_bytes();
        let pattern = b"0000-00-00T00:00:00Z";
        let fits = |(a, b): (&u8, &u8)| a == b || (*b == b'0' && a.is_ascii_digit());
        assert!(at.len() == pattern.len() && at.iter().zip(pattern).all(fits));
        assert_eq!(line.as_object().unwrap().len(), 10);
    }

    fn row(at_ms: i64) -> QueryError {
        QueryError {
            at_ms,
            service: CliKind::Codex,
            trigger: Cause::Scheduled,
            result: Found::Timeout,
            phase: Phase::Response,
            total_ms: 30_040,
            start_ms: 80,
            response_ms: 29_920,
            cleanup_ms: 40,
            cpu_percent: Some(82),
        }
    }

    fn text(rows: &[QueryError]) -> String {
        let line = |row| serde_json::to_string(row).unwrap() + "\n";
        rows.iter().map(line).collect()
    }

    #[test]
    fn a_line_is_as_designed_and_nothing_else_is_read_as_one() {
        let at = 1_798_506_123_000;
        let line = r#"{"atUtc":"2026-12-29T01:02:03Z","service":"codex","trigger":"scheduled","result":"timeout","phase":"response","totalMs":30040,"startMs":80,"responseMs":29920,"cleanupMs":40,"cpuPercent":82}"#;
        assert_eq!(text(&[row(at)]), format!("{line}\n"));
        assert_eq!(QueryError::read(line.as_bytes()), Some(row(at)));
        let unknown = line.replace("82", "null");
        let read = QueryError::read(unknown.as_bytes()).unwrap();
        assert_eq!(read.cpu_percent, None);
        assert_eq!(text(&[read]), format!("{unknown}\n"));
        for (from, to) in [
            (r#","cpuPercent":82"#, ""),
            ("82", "101"),
            ("82", "-1"),
            ("82", "\"82\""),
            ("82", "8.5"),
            ("82", r#"82,"path":"x""#),
            ("82", r#"82,"cpuPercent":82"#),
            ("30040", "30041"),
            ("30040", "-30040"),
            ("29920", "18446744073709551615"),
            ("codex", "somebody"),
            ("timeout", "disabled"),
            ("timeout", "Timeout"),
            ("scheduled", "settingsChange"),
            ("2026-12-29T01:02:03Z", "2026-12-29T01:02:03.5Z"),
            ("2026-12-29T01:02:03Z", "2026-12-29T01:02:03+00:00"),
            ("2026-12-29T01:02:03Z", "2026-13-29T01:02:03Z"),
            ("2026-12-29T01:02:03Z", "2026-12-29T1:02:03Z"),
            ("}", ""),
        ] {
            let other = line.replacen(from, to, 1);
            assert_ne!(other, line);
            assert_eq!(QueryError::read(other.as_bytes()), None, "{other}");
        }
        let list = json!([
            "2026-12-29T01:02:03Z",
            "codex",
            "scheduled",
            "timeout",
            "response",
            30040,
            80,
            29920,
            40,
            82
        ]);
        assert_eq!(QueryError::read(list.to_string().as_bytes()), None);
    }

    #[test]
    fn every_error_of_a_cli_has_its_word_and_what_was_taken_back_has_none() {
        use FetchError::*;
        assert_eq!(Found::of(Disabled), None);
        for error in [
            MissingCli,
            PathChanged,
            EnvironmentUnsupported,
            UnexpectedChild,
            AuthRequired,
            Unsupported,
            UnsupportedResponse,
            TrafficRestricted,
            LimitsUnavailable,
            NoData,
            InvalidData,
            Withheld,
            Timeout,
            Limited { retry_at_ms: None },
            Unavailable,
        ] {
            let word = serde_json::to_value(Found::of(error).unwrap()).unwrap();
            assert_eq!(word.as_str(), error.code());
        }
    }

    pub const fn sample(idle: u64, kernel: u64, user: u64, processors: u32) -> Sample {
        Sample {
            idle,
            kernel,
            user,
            processors,
        }
    }

    #[test]
    fn the_share_of_the_processors_is_known_or_left_open() {
        let from = sample(1000, 2000, 3000, 8);
        let after = |idle, kernel, user| Some(sample(1000 + idle, 2000 + kernel, 3000 + user, 8));
        for (idle, kernel, user, percent) in [
            (18, 60, 40, Some(82)),
            (50, 50, 0, Some(0)),
            (0, 1, 1, Some(100)),
            (1, 5, 3, Some(88)),
            // Nothing has gone by, or more was idle than there was.
            (0, 0, 0, None),
            (6, 5, 3, None),
            (u64::MAX / 4, u64::MAX / 4, u64::MAX / 4, Some(50)),
        ] {
            assert_eq!(cpu_percent(Some(from), after(idle, kernel, user)), percent);
        }
        let to = after(18, 60, 40);
        assert_eq!(cpu_percent(None, to), None);
        assert_eq!(cpu_percent(Some(from), None), None);
        for back in [
            sample(999, 2060, 3040, 8),
            sample(1018, 1999, 3040, 8),
            sample(1018, 2060, 2999, 8),
        ] {
            assert_eq!(cpu_percent(Some(from), Some(back)), None);
        }
        for (before, now, percent) in [
            (1, 1, Some(82)),
            (64, 64, Some(82)),
            (0, 0, None),
            (65, 65, None),
            (8, 16, None),
            (64, 65, None),
        ] {
            let [mut a, mut b] = [from, to.unwrap()];
            (a.processors, b.processors) = (before, now);
            assert_eq!(cpu_percent(Some(a), Some(b)), percent, "{before} {now}");
        }
        // Windows says something that can be used.
        let real = Sample::read().unwrap();
        assert!(real.idle <= real.kernel && real.processors > 0);
    }

    #[test]
    fn only_the_last_seven_days_are_kept_and_nothing_from_the_future() {
        let folder = folder("days");
        let file = folder.join("query-errors.jsonl");
        let ages = [
            KEEP_MS + 1000,
            KEEP_MS,
            KEEP_MS - 1000,
            HOUR_MS,
            0,
            -1000,
            -KEEP_MS,
        ];
        let rows = ages.map(|age| row(NOW - age));
        fs::write(&file, text(&rows)).unwrap();
        // It is there again after a restart, and the oldest one has a second left.
        assert_eq!(tidy(&folder, NOW, None), Some(Duration::from_secs(1)));
        assert_eq!(fs::read_to_string(&file).unwrap(), text(&rows[2..5]));
        assert_eq!(tidy(&folder, NOW + 999, None), Some(Duration::from_secs(1)));
        assert_eq!(fs::read_to_string(&file).unwrap(), text(&rows[2..5]));
        let next = tidy(&folder, NOW + 1000, None);
        assert_eq!(next, Some(Duration::from_millis(HOUR_MS as u64)));
        assert_eq!(fs::read_to_string(&file).unwrap(), text(&rows[3..5]));
        // The same before one is added. With nothing left, there is nothing to look for.
        let at = NOW + KEEP_MS - HOUR_MS;
        tidy(&folder, at, Some(row(at)));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            text(&[rows[4], row(at)])
        );
        assert_eq!(tidy(&folder, at + KEEP_MS, None), None);
        assert_eq!(fs::read(&file).unwrap(), b"");
        // Without a change nothing is written.
        fs::write(&file, text(&rows[3..5])).unwrap();
        let before = identity(&File::open(&file).unwrap());
        tidy(&folder, NOW, None);
        assert_eq!(identity(&File::open(&file).unwrap()), before);
    }

    /// Rows of exactly this many bytes, which are about as many as there may be.
    fn as_long_as(size: usize) -> Vec<QueryError> {
        let long = text(&[row(NOW)]).len();
        let mut rows: Vec<_> = (0..LIMIT / long)
            .map(|i| row(NOW + i as i64 * 1000))
            .collect();
        let mut rest = size - text(&rows).len();
        for row in &mut rows {
            if rest >= 2 {
                (row.total_ms, row.response_ms) = (130_040, 129_920);
                rest -= 2;
            } else if rest == 1 {
                (row.cpu_percent, rest) = (Some(100), 0);
            }
        }
        assert_eq!(text(&rows).len(), size);
        rows
    }

    #[test]
    fn the_newest_whole_lines_fill_the_file_up_to_its_limit() {
        let folder = folder("size");
        let file = folder.join("query-errors.jsonl");
        let long = text(&[row(NOW)]).len();
        // The last one makes it exactly as long as it may be, or one byte longer.
        for (more, left_out) in [(0, 0), (1, 1)] {
            let rows = as_long_as(LIMIT + more);
            let (new, old) = rows.split_last().unwrap();
            fs::write(&file, text(old)).unwrap();
            assert!(rewrite(&folder, NOW + HOUR_MS, Some(*new)).is_some());
            let kept = fs::read_to_string(&file).unwrap();
            assert_eq!(kept, text(&rows[left_out..]));
        }
        // Much more than there is room for.
        let rows: Vec<_> = (0..800).map(|i| row(NOW + i * 1000)).collect();
        fs::write(&file, "").unwrap();
        for row in &rows {
            assert!(rewrite(&folder, NOW + HOUR_MS, Some(*row)).is_some());
        }
        let kept = fs::read_to_string(&file).unwrap();
        assert!(kept.len() <= LIMIT && kept.len() + long > LIMIT);
        assert!(text(&rows).ends_with(&kept));
    }

    #[test]
    fn what_is_not_whole_goes_and_what_is_not_ours_stays() {
        let folder = folder("lines");
        let [file, pending] =
            ["query-errors.jsonl", "query-errors.pending"].map(|name| folder.join(name));
        let good = text(&[row(NOW)]);
        let new = row(NOW + 1000);
        let both = good.clone() + &text(&[new]);
        let add = || rewrite(&folder, NOW + 2000, Some(new)).is_some();
        for (before, after) in [
            (String::new(), text(&[new])),
            (good.clone(), both.clone()),
            (good.trim_end().to_string(), both.clone()),
            (good.clone() + &good[..60], both.clone()),
            (good.clone() + "{\"atU", both.clone()),
            (good[..60].to_string(), text(&[new])),
        ] {
            fs::write(&file, &before).unwrap();
            assert!(add(), "{before}");
            assert_eq!(fs::read_to_string(&file).unwrap(), after, "{before}");
        }
        let too_long = good.repeat(LIMIT / good.len() + 1);
        let more = good.clone() + "something else\n";
        for foreign in ["my notes\n", "[]", "\u{feff}{}", &more, &too_long] {
            fs::write(&file, foreign).unwrap();
            assert!(!add(), "{foreign:.20}");
            assert_eq!(fs::read_to_string(&file).unwrap(), foreign);
            assert!(!pending.exists());
        }
        // Left by an interrupted attempt: it is never used, and removed only if it is ours.
        for left in [
            String::new(),
            good[..70].to_string(),
            text(&[row(NOW - 1000)]),
        ] {
            fs::write(&file, &good).unwrap();
            fs::write(&pending, left).unwrap();
            assert!(add());
            assert_eq!(fs::read_to_string(&file).unwrap(), both);
            assert!(!pending.exists());
        }
        for foreign in ["my notes\n", too_long.as_str()] {
            fs::write(&file, &good).unwrap();
            fs::write(&pending, foreign).unwrap();
            assert!(!add());
            assert_eq!(fs::read_to_string(&file).unwrap(), good);
            assert_eq!(fs::read_to_string(&pending).unwrap(), foreign);
        }
        fs::remove_file(&pending).unwrap();
        // Removed by the user, it is made again. The folder is not.
        fs::remove_file(&file).unwrap();
        assert!(add());
        assert_eq!(fs::read_to_string(&file).unwrap(), text(&[new]));
        fs::remove_dir_all(&folder).unwrap();
        assert!(!add());
        assert!(!folder.exists());
    }

    /// Neither at the start nor with the next error, in whichever of the two files it is.
    #[test]
    fn one_line_that_is_not_ours_keeps_both_files_as_they_are() {
        let folder = folder("foreign");
        let names = ["query-errors.jsonl", "query-errors.pending"];
        let good = text(&[row(NOW)]);
        let memo = "{\"atUtc\":\"2026-12-30T00:00:00Z\",\"memo\":\"mine\"}\n";
        let more = good.replace('}', ",\"memo\":\"mine\"}");
        let (cut, cut_memo) = (&good[..60], &memo[..40]);
        let mut wrong = Vec::new();
        for foreign in [
            memo.to_string(),
            good.clone() + memo,
            memo.to_string() + &good,
            good.clone() + &more,
            good.clone() + "something else\n",
            cut_memo.to_string(),
            good.clone() + cut_memo,
            // Only what comes last can have been cut off.
            format!("{cut}\n"),
            format!("{good}{cut}\n{good}"),
            format!("{good}\n"),
        ] {
            for name in names {
                for other in [None, Some(&good)] {
                    let files = names.map(|name| folder.join(name));
                    files.iter().for_each(|file| drop(fs::remove_file(file)));
                    for file in &files {
                        match other {
                            _ if file.ends_with(name) => fs::write(file, &foreign).unwrap(),
                            Some(other) => fs::write(file, other).unwrap(),
                            None => {}
                        }
                    }
                    let bytes = || files.each_ref().map(|file| fs::read(file).ok());
                    let before = bytes();
                    for event in [None, Some(row(NOW + 1000))] {
                        let is_done = rewrite(&folder, NOW + 2000, event).is_some();
                        if is_done || bytes() != before {
                            let is_new = event.is_some();
                            wrong.push(format!("{name}, new: {is_new}, {other:?}: {foreign}"));
                        }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{} {wrong:#?}", wrong.len());
    }

    /// One with each word there is, and with short and long numbers.
    fn all_kinds() -> Vec<QueryError> {
        let words = [
            "missingCli",
            "pathChanged",
            "environmentUnsupported",
            "unexpectedChild",
            "authRequired",
            "unsupported",
            "unsupportedResponse",
            "trafficRestricted",
            "limitsUnavailable",
            "noData",
            "invalidData",
            "timeout",
            "limited",
            "unavailable",
            "cleanupDelayed",
        ];
        let rows = words.into_iter().enumerate().map(|(i, word)| {
            let mut row = row(NOW - i as i64 * 40 * HOUR_MS - 59_000);
            row.result = serde_json::from_value(json!(word)).unwrap();
            row.service = CliKind::ALL[i % 3];
            row.trigger = [Cause::Manual, Cause::Connected, Cause::Scheduled][i / 3 % 3];
            row.phase = [Phase::Start, Phase::Response, Phase::Cleanup][i % 3];
            row.cpu_percent = [None, Some(0), Some(7), Some(82), Some(100)][i % 5];
            let max = u64::MAX;
            let all = [(0, 0, 0), (0, 30_000, 5), (max, 0, 0), (1, max - 3, 2)];
            (row.start_ms, row.response_ms, row.cleanup_ms) = all[i % 4];
            row.total_ms = row.start_ms + row.response_ms + row.cleanup_ms;
            row
        });
        rows.collect()
    }

    #[test]
    fn only_the_beginning_of_a_line_of_ours_can_have_been_cut_off() {
        let times = [
            "2026-04-30T23:59:59Z",
            "2028-02-29T10:20:30Z",
            "2026-10-31T09:08:07Z",
        ];
        let times = times.map(|at| time_of(at).unwrap().and_utc().timestamp_millis());
        let mut rows = all_kinds();
        rows.extend(times.map(row));
        for row in rows {
            let line = text(&[row]);
            for end in 1..line.len() - 1 {
                assert!(is_cut(&line.as_bytes()[..end]), "{}", &line[..end]);
                for other in ["#", " ", "\0", "\u{e9}"] {
                    let other = line[..end].to_string() + other;
                    assert!(!is_cut(other.as_bytes()), "{other}");
                }
            }
        }
        let line = text(&[row(NOW)]);
        let from = |key: &str, value: &str| line[..line.find(key).unwrap()].to_string() + value;
        for wrong in [
            from("\"2030", "2"),
            from("2030", "2026-02-3"),
            from("2030", "2026-13"),
            from("2030", "2026-12-30T00:00:00Z\",\"memo"),
            from("2030", "2026-12-30T00:00:0\",\"service"),
            from("codex", "somebody"),
            from("codex", "code\",\"trigger"),
            from("timeout", "Time"),
            from("30040", "030"),
            from("30040", "-3"),
            from("30040", "3.0"),
            from("30040", "99999999999999999999"),
            from("30040", ",\"startMs"),
            // More than the total, or not what is left of it.
            from("80,", "30041"),
            from("29920", "29961"),
            from("40,\"cpu", "41"),
            from("40,\"cpu", "4,\"cpu"),
            from("82}", "101"),
            from("82}", "82,\"memo"),
            from("82}", "nil"),
        ] {
            assert!(!is_cut(wrong.as_bytes()), "{wrong}");
        }
    }

    /// The app can end at any byte while it writes.
    #[test]
    fn a_line_of_ours_can_be_cut_off_anywhere() {
        let folder = folder("cut");
        let [file, pending] =
            ["query-errors.jsonl", "query-errors.pending"].map(|name| folder.join(name));
        let (old, new) = (row(NOW - 1000), row(NOW + 1000));
        for cut in [row(NOW), all_kinds()[0]] {
            let line = text(&[cut]);
            for end in 0..=line.len() {
                let is_whole = end + 1 >= line.len();
                for before in [vec![], vec![old]] {
                    let left = text(&before) + &line[..end];
                    let mut rows = before.clone();
                    rows.extend(is_whole.then_some(cut));
                    rows.sort_by_key(|row| row.at_ms);
                    fs::write(&file, &left).unwrap();
                    assert_eq!(rewrite(&folder, NOW + 2000, None), Some(rows.clone()));
                    if !is_whole {
                        assert_eq!(fs::read_to_string(&file).unwrap(), text(&rows), "{left}");
                        fs::write(&file, &left).unwrap();
                    }
                    rows.push(new);
                    assert!(rewrite(&folder, NOW + 2000, Some(new)).is_some());
                    assert_eq!(fs::read_to_string(&file).unwrap(), text(&rows), "{left}");
                    // The other file is only removed, at the start and before the next error.
                    fs::write(&file, text(&[old])).unwrap();
                    fs::write(&pending, &left).unwrap();
                    assert_eq!(rewrite(&folder, NOW + 2000, None), Some(vec![old]));
                    assert!(!pending.exists(), "{left}");
                    fs::write(&pending, &left).unwrap();
                    assert!(rewrite(&folder, NOW + 2000, Some(new)).is_some());
                    assert_eq!(fs::read_to_string(&file).unwrap(), text(&[old, new]));
                    assert!(!pending.exists(), "{left}");
                }
            }
        }
    }

    /// Something else takes the place of the file that the app has just written, or judged.
    #[test]
    fn a_file_that_came_in_between_is_neither_used_nor_removed() {
        let folder = folder("between");
        let above = folder.parent().unwrap().to_path_buf();
        let [file, pending] =
            ["query-errors.jsonl", "query-errors.pending"].map(|name| folder.join(name));
        let (good, new) = (text(&[row(NOW)]), row(NOW + 1000));
        let ours = text(&[row(NOW - 1000)]);
        let long = good.clone() + &text(&[new]);
        for at in [Step::Replace, Step::Remove] {
            // Also one that could be ours, and one that is as long as ours.
            for by in ["my notes\n", &ours, &"x".repeat(long.len())] {
                for in_place in [false, true] {
                    let case = format!("{at:?} {in_place} {by:.9}");
                    fs::write(&file, &good).unwrap();
                    if at == Step::Remove {
                        fs::write(&pending, &good).unwrap();
                    }
                    let (to, from, text_of_it) =
                        (pending.clone(), above.join("by"), by.to_string());
                    BEFORE.set(Some(Box::new(move |step| {
                        if step == at && in_place {
                            fs::write(&to, &text_of_it).unwrap();
                        } else if step == at {
                            fs::write(&from, &text_of_it).unwrap();
                            fs::rename(&from, &to).unwrap();
                        }
                    })));
                    assert!(rewrite(&folder, NOW + 2000, Some(new)).is_none(), "{case}");
                    BEFORE.set(None);
                    assert_eq!(fs::read_to_string(&file).unwrap(), good, "{case}");
                    assert_eq!(fs::read_to_string(&pending).unwrap(), by, "{case}");
                    // All goes on once nothing is in the way any more.
                    if by != ours {
                        assert!(rewrite(&folder, NOW + 2000, Some(new)).is_none(), "{case}");
                        assert_eq!(fs::read_to_string(&pending).unwrap(), by, "{case}");
                        fs::remove_file(&pending).unwrap();
                    }
                    assert!(rewrite(&folder, NOW + 2000, Some(new)).is_some(), "{case}");
                    assert_eq!(fs::read_to_string(&file).unwrap(), long, "{case}");
                    assert!(!pending.exists(), "{case}");
                }
            }
        }
        // The same when it cannot be used after all, because the other file is held.
        fs::write(&file, &good).unwrap();
        let held = OpenOptions::new().read(true).share_mode(1).open(&file);
        let to = pending.clone();
        BEFORE.set(Some(Box::new(move |step| {
            if step == Step::Remove {
                fs::write(&to, "my notes\n").unwrap();
            }
        })));
        assert!(rewrite(&folder, NOW + 2000, Some(new)).is_none());
        BEFORE.set(None);
        drop(held);
        assert_eq!(fs::read_to_string(&file).unwrap(), good);
        assert_eq!(fs::read_to_string(&pending).unwrap(), "my notes\n");
    }

    #[test]
    fn what_is_too_long_is_not_even_read() {
        let folder = folder("too-long");
        let names = ["query-errors.jsonl", "query-errors.pending"];
        for (more, is_read) in [(0, true), (1, false)] {
            let bytes = text(&as_long_as(LIMIT + more));
            for name in names {
                let _ = names.map(|name| fs::remove_file(folder.join(name)));
                fs::write(folder.join(name), &bytes).unwrap();
                let reads = Arc::new(AtomicUsize::new(0));
                let count = reads.clone();
                BEFORE.set(Some(Box::new(move |step| {
                    count.fetch_add(usize::from(step == Step::Read), Ordering::SeqCst);
                })));
                let new = row(NOW + HOUR_MS);
                let is_done = rewrite(&folder, NOW + HOUR_MS, Some(new)).is_some();
                BEFORE.set(None);
                assert_eq!(is_done, is_read, "{name}");
                assert_eq!(reads.load(Ordering::SeqCst), usize::from(is_read), "{name}");
                let now = names.map(|name| fs::read_to_string(folder.join(name)).ok());
                if !is_read {
                    let there = names.map(|other| (other == name).then(|| bytes.clone()));
                    assert_eq!(now, there, "{name}");
                } else if name == names[0] {
                    assert!(bytes.contains(&now[0].as_ref().unwrap()[..1000]));
                    assert!(now[0].as_ref().unwrap().ends_with(&text(&[new])));
                } else {
                    assert_eq!(now, [Some(text(&[new])), None]);
                }
            }
        }
    }

    #[test]
    fn nothing_that_belongs_to_somebody_else_is_touched() {
        let folder = folder("others");
        let above = folder.parent().unwrap().to_path_buf();
        let [file, pending] =
            ["query-errors.jsonl", "query-errors.pending"].map(|name| folder.join(name));
        let good = text(&[row(NOW)]);
        let other = above.join("other");
        let add = |folder: &Path| rewrite(folder, NOW, Some(row(NOW))).is_some();
        for name in [&file, &pending] {
            // Another name of the same file, a folder, and a link to one.
            fs::write(&other, &good).unwrap();
            fs::hard_link(&other, name).unwrap();
            assert!(!add(&folder));
            assert_eq!(fs::read_to_string(&other).unwrap(), good);
            fs::remove_file(name).unwrap();
            fs::create_dir(name).unwrap();
            assert!(!add(&folder));
            fs::remove_dir(name).unwrap();
            let target = above.join("target");
            junction(name, &target);
            assert!(!add(&folder));
            assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
            fs::remove_dir(name).unwrap();
            // Kept by another program, or not to be changed.
            fs::write(name, &good).unwrap();
            let held = OpenOptions::new().read(true).share_mode(0).open(name);
            assert!(!add(&folder));
            drop(held);
            let mut rights = fs::metadata(name).unwrap().permissions();
            rights.set_readonly(true);
            fs::set_permissions(name, rights.clone()).unwrap();
            if name == &file {
                assert!(!add(&folder));
                assert_eq!(fs::read_to_string(name).unwrap(), good);
            }
            #[allow(clippy::permissions_set_readonly_false)]
            rights.set_readonly(false);
            if name.exists() {
                fs::set_permissions(name, rights).unwrap();
                fs::remove_file(name).unwrap();
            }
            assert!(!file.exists() && !pending.exists());
        }
        // Read by another program that does not let it be replaced.
        fs::write(&file, &good).unwrap();
        let held = OpenOptions::new().read(true).share_mode(1).open(&file);
        assert!(!add(&folder));
        drop(held);
        assert_eq!(fs::read_to_string(&file).unwrap(), good);
        assert!(!pending.exists());
        // The folder itself is somewhere else.
        let link = above.join("link");
        junction(&link, &folder);
        assert!(!add(&link));
        assert_eq!(fs::read_to_string(&file).unwrap(), good);
        // Something has come in between.
        let replaced = "my notes\n";
        let (to, by) = (file.clone(), above.join("by"));
        BEFORE.set(Some(Box::new(move |step| {
            if step == Step::Replace {
                fs::write(&by, replaced).unwrap();
                fs::rename(&by, &to).unwrap();
            }
        })));
        assert!(!add(&folder));
        assert_eq!(fs::read_to_string(&file).unwrap(), replaced);
        assert!(!pending.exists());
        fs::remove_file(&file).unwrap();
        assert!(!add(&folder), "there was none before");
        assert_eq!(fs::read_to_string(&file).unwrap(), replaced);
        BEFORE.set(None);
    }

    #[test]
    fn a_log_that_does_not_move_holds_up_nobody() {
        let (sheet, gate) = stuck("stuck");
        drop(gate);
        // As many as there was room for, and the first ones of them.
        assert_eq!(sheet.close().len(), QUEUE + 1);
    }

    #[test]
    fn a_line_goes_when_its_time_has_come_although_nothing_new_is_noted() {
        let clock = Arc::new(AtomicI64::new(NOW));
        let time = clock.clone();
        let clock_of_log = Arc::new(move || time.load(Ordering::SeqCst));
        let sheet = Sheet::new("timer", clock_of_log, Box::new(|| None));
        sheet.log.try_record(row(NOW - KEEP_MS + 1000));
        let file = sheet.folder.join("query-errors.jsonl");
        let until = Instant::now() + Duration::from_secs(20);
        while lines(&sheet.folder).len() != 1 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        clock.store(NOW + 1000, Ordering::SeqCst);
        while !fs::read(&file).unwrap().is_empty() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(sheet.close().is_empty());
    }
}
