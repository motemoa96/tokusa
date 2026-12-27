//! Runs one program inside a Windows job object. Every process it creates is checked, and
//! nothing it started is left running when `execute` returns.

use std::ffi::c_void;
use std::fs;
use std::io::{PipeReader, Read, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{
    GetLastError, SetHandleInformation, ERROR_ACCESS_DENIED, ERROR_BAD_EXE_FORMAT,
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, FILETIME, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, IsProcessInJob, JobObjectAssociateCompletionPortInformation,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetCurrentThread, GetExitCodeProcess,
    GetProcessTimes, InitializeProcThreadAttributeList, OpenProcess, QueryFullProcessImageNameW,
    ResumeThread, SetThreadPriority, UpdateProcThreadAttribute, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE, PROCESS_BASIC_INFORMATION,
    PROCESS_INFORMATION, PROCESS_NAME_NATIVE, PROCESS_QUERY_LIMITED_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatus, PostQueuedCompletionStatus,
};

use super::codex::Step;
use super::held::{Held, Place};
use super::process::ChildEnv;
use super::timing::Gate;
use crate::cli_paths::CliKind;
use crate::models::FetchError;
use tokusa_lib::local_paths::is_real_dir;

const MAX_OUTPUT: usize = 1024 * 1024;
const MAX_LINE: usize = 256 * 1024;
/// How long to wait for the watcher to see what has already happened.
const CLEANUP: Duration = Duration::from_secs(3);
/// How long what Antigravity or Claude started may outlive it.
const GRACE: Duration = Duration::from_millis(500);
/// What may appear in one run of Antigravity besides the program itself. One that has ended still
/// counts. The first number also limits how deep a chain of them can be.
const MOST_AGY: usize = 4;
const MOST_CONSOLE_HOSTS: usize = 5;

const WATCH: usize = 1;
const QUIT: usize = 2;
// winnt.h, JOB_OBJECT_MSG_*
const MSG_ACTIVE_PROCESS_ZERO: u32 = 4;
const MSG_NEW_PROCESS: u32 = 6;
const MSG_EXIT_PROCESS: u32 = 7;
const MSG_ABNORMAL_EXIT_PROCESS: u32 = 8;

pub enum Event {
    Line(Vec<u8>),
    TooMuchOutput,
    /// The end of the output. `cut` if it came in the middle of a line.
    OutputClosed {
        cut: bool,
    },
    UnexpectedChild,
    /// The program itself has ended. What it started may still run.
    RootEnded(Instant),
    /// Every process has ended. Carries how many were seen starting.
    AllEnded(u32),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// Exactly the file in the system folder of Windows.
    ConsoleHost,
    /// The very file that was checked and started, at the same place.
    Itself,
    /// Anything else, and whatever could not be found out.
    Other,
}

/// The files that may run, to be compared with the image of a process.
pub struct Programs {
    console_host: Place,
    itself: Place,
}

impl Programs {
    pub fn new(exe: &Held) -> Result<Self, FetchError> {
        let mut buf = [0u16; 512];
        let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if len == 0 || len >= buf.len() {
            return Err(FetchError::EnvironmentUnsupported);
        }
        let system = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
        Ok(Self {
            console_host: Place::of(&system.join("conhost.exe"))
                .ok_or(FetchError::EnvironmentUnsupported)?,
            itself: exe.place().clone(),
        })
    }

    pub fn which(&self, image: Option<&Place>) -> Program {
        match image {
            Some(image) if *image == self.console_host => Program::ConsoleHost,
            Some(image) if *image == self.itself => Program::Itself,
            _ => Program::Other,
        }
    }
}

/// One process, told apart from a later one with the same id by when it was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Instance {
    pub pid: u32,
    pub created: u64,
    /// None while it runs.
    pub ended: Option<u64>,
}

/// What was found out about a process that appeared in the job.
pub struct Child {
    pub program: Program,
    pub instance: Instance,
    pub parent: u32,
}

/// Decides which processes may appear in one run.
pub struct Family {
    kind: CliKind,
    /// Every process allowed so far, the root first. Kept after a process has ended.
    members: Vec<(Program, Instance)>,
}

impl Family {
    pub fn new(kind: CliKind, root: Instance) -> Self {
        Self {
            kind,
            members: vec![(Program::Itself, root)],
        }
    }

    /// What a CLI may start: Codex the console host, Claude only one of them, and Antigravity
    /// also itself, a few times.
    pub fn admit(&mut self, child: &Child) -> bool {
        let new = child.instance;
        if self.kind == CliKind::Codex {
            return child.program == Program::ConsoleHost;
        }
        let claude = self.kind == CliKind::Claude;
        let most = match child.program {
            Program::ConsoleHost if claude => 1,
            Program::ConsoleHost => MOST_CONSOLE_HOSTS,
            Program::Itself if claude => 1,
            Program::Itself => 1 + MOST_AGY, // The root is one of them.
            Program::Other => return false,
        };
        let same = |(program, _): &&(Program, Instance)| *program == child.program;
        // A process that ended before this one began cannot have started it, whatever the id says.
        let has_parent = self.members.iter().any(|(program, parent)| {
            *program == Program::Itself
                && parent.pid == child.parent
                && parent.created <= new.created
                && parent.ended.is_none_or(|ended| new.created <= ended)
        });
        let known = |(_, member): &(Program, Instance)| {
            (member.pid, member.created) == (new.pid, new.created)
        };
        let fine = has_parent
            && !self.members.iter().any(known)
            && self.members.iter().filter(same).count() < most;
        if fine {
            self.members.push((child.program, new));
        }
        fine
    }

    /// Takes over what is known by now about members that have ended.
    pub fn note_ends(&mut self, ended: impl Fn(u32, u64) -> Option<u64>) {
        for (_, member) in &mut self.members {
            member.ended = member.ended.or_else(|| ended(member.pid, member.created));
        }
    }
}

/// `exe` and `dir` have been checked and are held until the end.
pub struct Launch<'a> {
    pub kind: CliKind,
    pub exe: &'a Held,
    pub args: &'static str,
    pub env: &'a ChildEnv,
    pub dir: &'a Held,
    /// Void once the program is not wanted any more, as long as it has not begun to run.
    pub gate: &'a Gate,
    #[cfg(test)]
    pub hook: super::process::tests::Hook,
}

/// Sends `opening`, or closes the input if there is nothing to send. Then `reply` judges the
/// output up to its end: each line from Codex and Claude, everything at once from Antigravity.
/// Without an answer the result is `none`. It counts only if all processes ended before
/// `deadline`. Whatever the result is, a process that was not allowed, or that escaped the
/// watching, comes first.
pub fn execute<T>(
    launch: Launch,
    deadline: Instant,
    (sender, events): (Sender<Event>, Receiver<Event>),
    opening: &str,
    none: Result<T, FetchError>,
    reply: impl FnMut(&[u8]) -> Result<Step<T>, FetchError>,
) -> Result<T, FetchError> {
    let (mut running, suspended) = Running::make(&launch, deadline, &events)?;
    // Whatever becomes of it from here on, there is only this one way out.
    let begun = running.begin(&launch, suspended, deadline, &sender, &events);
    let result =
        begun.and_then(|()| converse(&mut running, deadline, &events, opening, none, reply));
    #[cfg(test)]
    launch.hook.at(super::process::tests::Moment::Decided);
    let all_seen = running.finish(launch.gate.has_begun());
    let mut left = events.try_iter();
    if !all_seen || left.any(|event| matches!(event, Event::UnexpectedChild)) {
        return Err(FetchError::UnexpectedChild);
    }
    result
}

/// Judges a program that has not run yet. It has no output and no children, so other than a
/// cancellation nothing can have been reported unless it is lost already.
fn still_wanted(
    gate: &Gate,
    deadline: Instant,
    events: &Receiver<Event>,
) -> Result<(), FetchError> {
    match events.try_recv() {
        Ok(Event::Cancelled) => Err(FetchError::Disabled),
        Ok(Event::UnexpectedChild) => Err(FetchError::UnexpectedChild),
        Ok(_) => Err(FetchError::Unavailable),
        Err(_) if gate.is_void() => Err(FetchError::Disabled),
        Err(_) if Instant::now() >= deadline => Err(FetchError::Timeout),
        Err(_) => Ok(()),
    }
}

fn converse<T>(
    running: &mut Running,
    deadline: Instant,
    events: &Receiver<Event>,
    opening: &str,
    none: Result<T, FetchError>,
    mut reply: impl FnMut(&[u8]) -> Result<Step<T>, FetchError>,
) -> Result<T, FetchError> {
    if opening.is_empty() {
        running.input = None;
    } else {
        running.send(opening)?;
    }
    // The answer, or the refusal, is final only when nothing wrong has come after it.
    let (mut answer, mut closed, mut ended) = (None, false, false);
    // Runs from the end of the program itself until all it started has ended as well.
    let mut grace: Option<Instant> = None;
    loop {
        let (until, late) = match grace {
            Some(end) => (end.min(deadline), FetchError::UnexpectedChild),
            None => (deadline, FetchError::Timeout),
        };
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(late);
        }
        match events.recv_timeout(left).map_err(|_| late)? {
            Event::Line(line) => match reply(&line)? {
                Step::Wait => {}
                Step::Send(text) => running.send(text)?,
                Step::Done(result) => {
                    answer = Some(result);
                    running.input = None; // Closing its input asks the program to end.
                }
            },
            Event::TooMuchOutput => return Err(FetchError::InvalidData),
            Event::OutputClosed { cut } if cut && answer.is_some() => {
                return Err(FetchError::InvalidData);
            }
            Event::OutputClosed { .. } => closed = true,
            Event::UnexpectedChild => return Err(FetchError::UnexpectedChild),
            Event::RootEnded(at) if running.kind == CliKind::Antigravity && !ended => {
                if !running.root_succeeded() {
                    return Err(FetchError::Unavailable);
                }
                grace = Some(at + GRACE);
            }
            // Whether it failed is judged after all it has said, which can be the better reason.
            Event::RootEnded(at) if running.kind == CliKind::Claude && !ended => {
                grace = Some(at + GRACE);
            }
            Event::RootEnded(_) => {}
            Event::AllEnded(seen) => {
                // Windows does not promise to deliver every notification, so compare the count.
                if running
                    .accounting()
                    .is_none_or(|a| a.TotalProcesses != seen)
                {
                    return Err(FetchError::UnexpectedChild);
                }
                if running.kind == CliKind::Antigravity && !running.root_succeeded() {
                    return Err(FetchError::Unavailable);
                }
                (ended, grace) = (true, None);
            }
            Event::Cancelled => return Err(FetchError::Disabled),
        }
        if ended && closed {
            if running.kind == CliKind::Claude && !running.root_succeeded() {
                return Err(FetchError::Unavailable);
            }
            return answer.unwrap_or(none);
        }
        // Nothing is waited for if there is no answer to keep.
        if let (Some(_), Some(Err(error))) = (grace, &answer) {
            return Err(*error);
        }
    }
}

struct Running {
    kind: CliKind,
    job: Arc<OwnedHandle>,
    port: Arc<OwnedHandle>,
    /// Kept open so that Windows cannot give the process id to another program.
    process: OwnedHandle,
    input: Option<std::io::PipeWriter>,
    /// How many processes the watcher has judged.
    seen: Arc<AtomicU32>,
    watcher: Option<JoinHandle<()>>,
    /// Nothing of it is left.
    is_over: bool,
    #[cfg(test)]
    hook: super::process::tests::Hook,
}

/// What it takes to let a program run that was made.
struct Suspended {
    main_thread: OwnedHandle,
    pid: u32,
    output: PipeReader,
    errors: PipeReader,
}

impl Running {
    /// Makes the program, which does not run yet. An error means that there is none.
    fn make(
        launch: &Launch,
        deadline: Instant,
        events: &Receiver<Event>,
    ) -> Result<(Self, Suspended), FetchError> {
        let failed = |_| FetchError::Unavailable;
        let port = Arc::new(owned(unsafe {
            CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1)
        })?);
        let job = Arc::new(create_job(&port)?);
        let (child_in, input) = std::io::pipe().map_err(failed)?;
        let (output, child_out) = std::io::pipe().map_err(failed)?;
        let (errors, child_err) = std::io::pipe().map_err(failed)?;
        let pipes = [raw(&child_in), raw(&child_out), raw(&child_err)];
        still_wanted(launch.gate, deadline, events)?;
        #[cfg(test)]
        launch.hook.at(super::process::tests::Moment::Making);
        // This can take seconds, for example if every new program is examined first.
        let (process, main_thread, pid) = create_suspended(launch, &job, pipes)?;
        // From here on, dropping `running` ends the process.
        let running = Self {
            kind: launch.kind,
            job,
            port,
            process,
            input: Some(input),
            seen: Arc::default(),
            watcher: None,
            is_over: false,
            #[cfg(test)]
            hook: launch.hook.clone(),
        };
        let suspended = Suspended {
            main_thread,
            pid,
            output,
            errors,
        };
        Ok((running, suspended))
    }

    /// Lets the program run, if it is still wanted by then.
    fn begin(
        &mut self,
        launch: &Launch,
        suspended: Suspended,
        deadline: Instant,
        sender: &Sender<Event>,
        events: &Receiver<Event>,
    ) -> Result<(), FetchError> {
        let failed = |_| FetchError::Unavailable;
        let Suspended {
            main_thread,
            pid,
            output,
            errors,
        } = suspended;
        #[cfg(test)]
        let job = self.job.clone();
        let spawn = |body: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new().spawn(body).map_err(failed)
        };
        #[cfg(test)]
        let at = |moment| launch.hook.inside(moment, raw(&*job), sender);
        #[cfg(test)]
        at(super::process::tests::Moment::Suspended);
        still_wanted(launch.gate, deadline, events)?;
        let root = instance_of(&self.process, pid).ok_or(FetchError::Unavailable)?;
        let mut watcher = Watcher {
            port: self.port.clone(),
            job: self.job.clone(),
            root: pid,
            programs: Programs::new(launch.exe)?,
            family: Family::new(launch.kind, root),
            held: Vec::new(),
            seen: self.seen.clone(),
            events: sender.clone(),
            #[cfg(test)]
            deaf: launch.hook.deaf,
        };
        #[cfg(test)]
        let hook = launch.hook.clone();
        self.watcher = Some(spawn(Box::new(move || {
            #[cfg(test)]
            hook.inside(
                super::process::tests::Moment::Watching,
                raw(&*watcher.job),
                &watcher.events,
            );
            watcher.watch();
        }))?);
        // The two readers end by themselves once no process holds the other end of the pipe.
        let (kind, tx) = (launch.kind, sender.clone());
        #[cfg(test)]
        let hook = launch.hook.clone();
        spawn(Box::new(move || {
            #[cfg(test)]
            hook.at(super::process::tests::Moment::Reading);
            match kind {
                CliKind::Claude => read_lines(output, &tx, true),
                CliKind::Codex => read_lines(output, &tx, false),
                CliKind::Antigravity => read_all(output, &tx),
            }
        }))?;
        spawn(Box::new(move || discard(errors)))?;
        self.wait_for_watcher(launch.gate, deadline)?;
        // That may have taken seconds. So all of this is looked at now and not before.
        self.verify(launch.exe, launch.dir)?;
        #[cfg(test)]
        at(super::process::tests::Moment::Ready);
        still_wanted(launch.gate, deadline, events)?;
        #[cfg(test)]
        at(super::process::tests::Moment::Wanted);
        launch.gate.begin(|| {
            #[cfg(test)]
            at(super::process::tests::Moment::Resuming);
            #[cfg(test)]
            if launch.hook.stuck {
                return Err(FetchError::Unavailable);
            }
            let resumed = unsafe { ResumeThread(raw(&main_thread)) } != u32::MAX;
            resumed.then_some(()).ok_or(FetchError::Unavailable)
        })?;
        #[cfg(test)]
        launch.hook.at(super::process::tests::Moment::Resumed);
        Ok(())
    }

    /// The program only runs once the watcher is awake and has seen it. On a busy PC, a child that
    /// lives for a moment would otherwise be gone before the watcher first looks. If that takes too
    /// long, it is an ordinary failure: what has never run has started nothing either.
    fn wait_for_watcher(&self, gate: &Gate, deadline: Instant) -> Result<(), FetchError> {
        let give_up = Instant::now() + CLEANUP;
        while self.seen.load(Ordering::SeqCst) == 0 {
            // What is not wanted any more is told apart afterwards.
            if gate.is_void() || Instant::now() >= deadline {
                break;
            }
            if Instant::now() >= give_up {
                return Err(FetchError::Unavailable);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    /// The program has been made but has not run yet. It must be the file that was checked, in
    /// the folder that was checked, and that folder must still be empty.
    fn verify(&self, exe: &Held, dir: &Held) -> Result<(), FetchError> {
        if place_of(&self.process).as_ref() != Some(exe.place()) {
            return Err(FetchError::PathChanged);
        }
        let path = dir.path();
        let same = dir.is_at(path) && is_real_dir(path) && is_empty(path);
        same.then_some(()).ok_or(FetchError::EnvironmentUnsupported)
    }

    fn root_succeeded(&self) -> bool {
        let mut code = 1;
        let known = unsafe { GetExitCodeProcess(raw(&self.process), &mut code) } != 0;
        known && code == 0
    }

    /// What could not be asked cannot have been answered.
    fn send(&mut self, text: &str) -> Result<(), FetchError> {
        let input = self.input.as_mut().ok_or(FetchError::Unavailable)?;
        let sent = input.write_all(text.as_bytes());
        sent.map_err(|_| FetchError::Unavailable)
    }

    /// Ends everything. True if the watcher has judged every process there ever was. A process
    /// can only be judged while it lives, so the watcher catches up before any of them is ended.
    /// What has never run needs no judge if there was nothing beside it.
    fn finish(mut self, has_run: bool) -> bool {
        if !has_run {
            self.end();
            return self.accounting().is_some_and(|a| a.TotalProcesses == 1);
        }
        self.input = None;
        // From now on nothing new can start.
        limit_job(&self.job, Some(1));
        let all_seen = |running: &Self| {
            let seen = running.seen.load(Ordering::SeqCst);
            running
                .accounting()
                .is_some_and(|a| a.TotalProcesses == seen)
        };
        let give_up = Instant::now() + CLEANUP;
        while !all_seen(&self) && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(1));
        }
        let caught_up = all_seen(&self);
        self.end();
        caught_up && all_seen(&self)
    }

    /// Returns only when nothing is left, however long that takes: the next one must not begin
    /// before. Nobody but this service waits for it.
    fn end(&mut self) {
        if std::mem::replace(&mut self.is_over, true) {
            return;
        }
        self.input = None;
        #[cfg(test)]
        self.hook.at(super::process::tests::Moment::Ending);
        loop {
            unsafe { TerminateJobObject(raw(&*self.job), 1) };
            if self.accounting().is_some_and(|a| a.ActiveProcesses == 0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        #[cfg(test)]
        self.hook.at(super::process::tests::Moment::Reaped);
        if let Some(watcher) = self.watcher.take() {
            if unsafe { PostQueuedCompletionStatus(raw(&*self.port), 0, QUIT, null()) } != 0 {
                let _ = watcher.join();
            }
        }
    }

    fn accounting(&self) -> Option<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { zeroed() };
        let ok = unsafe {
            QueryInformationJobObject(
                raw(&*self.job),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                null_mut(),
            )
        };
        (ok != 0).then_some(info)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.end();
    }
}

fn raw(handle: &impl AsRawHandle) -> HANDLE {
    handle.as_raw_handle()
}

fn owned(handle: HANDLE) -> Result<OwnedHandle, FetchError> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(FetchError::Unavailable);
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn create_job(port: &OwnedHandle) -> Result<OwnedHandle, FetchError> {
    let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
    let notify = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
        CompletionKey: WATCH as *mut c_void,
        CompletionPort: raw(port),
    };
    let ok = limit_job(&job, None)
        && unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectAssociateCompletionPortInformation,
                (&raw const notify).cast(),
                size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
            ) != 0
        };
    ok.then_some(job).ok_or(FetchError::Unavailable)
}

/// If tokusa itself ends, Windows closes the job and with it everything inside. With `most`, no
/// process can be added while there are that many; the ones that are there go on.
fn limit_job(job: &OwnedHandle, most: Option<u32>) -> bool {
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    let basic = &mut limits.BasicLimitInformation;
    basic.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if let Some(most) = most {
        basic.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        basic.ActiveProcessLimit = most;
    }
    unsafe {
        SetInformationJobObject(
            raw(job),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0
    }
}

/// The process is in the job from its first moment, inherits only its three pipes, and does not
/// run until its main thread is resumed.
fn create_suspended(
    launch: &Launch,
    job: &OwnedHandle,
    pipes: [HANDLE; 3],
) -> Result<(OwnedHandle, OwnedHandle, u32), FetchError> {
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<u16>>()
    };
    let (exe, dir) = (wide(launch.exe.path()), wide(launch.dir.path()));
    // A Windows path cannot contain a quote.
    let mut command: Vec<u16> = Some(u16::from(b'"'))
        .into_iter()
        .chain(launch.exe.path().as_os_str().encode_wide())
        .chain("\" ".encode_utf16())
        .chain(launch.args.encode_utf16())
        .chain(Some(0))
        .collect();
    let env = launch.env.block();
    let jobs = [raw(job)];

    unsafe {
        for pipe in pipes {
            if SetHandleInformation(pipe, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                return Err(FetchError::Unavailable);
            }
        }
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size);
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        let attributes = buffer.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(attributes, 2, 0, &mut size) == 0 {
            return Err(FetchError::Unavailable);
        }
        let set = |attribute: u32, handles: &[HANDLE]| {
            let (value, len) = (handles.as_ptr().cast(), size_of_val(handles));
            UpdateProcThreadAttribute(
                attributes,
                0,
                attribute as usize,
                value,
                len,
                null_mut(),
                null(),
            ) != 0
        };
        let ready = set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &pipes)
            && set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs);

        let mut startup: STARTUPINFOEXW = zeroed();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = pipes[0];
        startup.StartupInfo.hStdOutput = pipes[1];
        startup.StartupInfo.hStdError = pipes[2];
        startup.lpAttributeList = attributes;
        let mut info: PROCESS_INFORMATION = zeroed();
        let created = ready
            && CreateProcessW(
                exe.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_SUSPENDED
                    | CREATE_NO_WINDOW
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                env.as_ptr().cast(),
                dir.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            ) != 0;
        let error = GetLastError();
        DeleteProcThreadAttributeList(attributes);
        if !created {
            return Err(match error {
                ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_ACCESS_DENIED if ready => {
                    FetchError::PathChanged
                }
                ERROR_BAD_EXE_FORMAT if ready => FetchError::EnvironmentUnsupported,
                _ => FetchError::Unavailable,
            });
        }
        Ok((
            owned(info.hProcess)?,
            owned(info.hThread)?,
            info.dwProcessId,
        ))
    }
}

struct Watcher {
    port: Arc<OwnedHandle>,
    job: Arc<OwnedHandle>,
    root: u32,
    programs: Programs,
    family: Family,
    /// Every allowed process with its id and creation time. While its handle is open, Windows
    /// gives the id to no other process and can still tell when it ended.
    held: Vec<(u32, u64, OwnedHandle)>,
    seen: Arc<AtomicU32>,
    events: Sender<Event>,
    #[cfg(test)]
    deaf: bool,
}

impl Watcher {
    /// Reports every process that is not allowed. Losing sight of the job counts as one.
    fn watch(&mut self) {
        // A child may live only for a moment, and it can only be identified while it does.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        loop {
            let (mut message, mut key, mut value) = (0u32, 0usize, null_mut());
            let ok = unsafe {
                let port = raw(&*self.port);
                GetQueuedCompletionStatus(port, &mut message, &mut key, &mut value, INFINITE)
            };
            let pid = value as usize as u32;
            let event = match (key, message) {
                _ if ok == 0 => Event::UnexpectedChild,
                (QUIT, _) => return,
                (_, MSG_NEW_PROCESS) => {
                    #[cfg(test)]
                    if self.deaf && pid != self.root {
                        continue;
                    }
                    let fine = pid == self.root || self.admit(pid);
                    if !fine && self.events.send(Event::UnexpectedChild).is_err() {
                        return;
                    }
                    // Counted last, so that whoever sees the count also finds the event.
                    self.seen.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                (_, MSG_EXIT_PROCESS | MSG_ABNORMAL_EXIT_PROCESS) if pid == self.root => {
                    Event::RootEnded(Instant::now())
                }
                (_, MSG_ACTIVE_PROCESS_ZERO) => Event::AllEnded(self.seen.load(Ordering::SeqCst)),
                _ => continue,
            };
            if self.events.send(event).is_err() || ok == 0 {
                return;
            }
        }
    }

    /// False also if anything about the process could not be found out.
    fn admit(&mut self, pid: u32) -> bool {
        let Some((child, process)) = self.inspect(pid) else {
            return false;
        };
        let held = &self.held;
        self.family.note_ends(|pid, created| {
            let (.., process) = held.iter().find(|(p, c, _)| (*p, *c) == (pid, created))?;
            instance_of(process, pid)?.ended
        });
        let fine = self.family.admit(&child);
        if fine {
            self.held.push((pid, child.instance.created, process));
        }
        fine
    }

    fn inspect(&self, pid: u32) -> Option<(Child, OwnedHandle)> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        let process = owned(process).ok()?;
        // The id could already belong to a process outside the job.
        let mut inside = 0;
        let known = unsafe { IsProcessInJob(raw(&process), raw(&*self.job), &mut inside) } != 0;
        if !known || inside == 0 {
            return None;
        }
        let child = Child {
            program: self.programs.which(place_of(&process).as_ref()),
            instance: instance_of(&process, pid)?,
            parent: parent_of(&process)?,
        };
        Some((child, process))
    }
}

/// The file a process was started from. Windows still knows it right after the process ended.
fn place_of(process: &OwnedHandle) -> Option<Place> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    let named = unsafe {
        QueryFullProcessImageNameW(
            raw(process),
            PROCESS_NAME_NATIVE,
            buf.as_mut_ptr(),
            &mut len,
        )
    } != 0;
    // The name of the device instead of a drive letter, which could mean something else by now.
    let mut path = std::ffi::OsString::from(r"\\?\GLOBALROOT");
    path.push(std::ffi::OsString::from_wide(buf.get(..len as usize)?));
    named.then(|| Place::of(Path::new(&path)))?
}

fn instance_of(process: &OwnedHandle, pid: u32) -> Option<Instance> {
    let mut times: [FILETIME; 4] = unsafe { zeroed() };
    let [created, ended, kernel, user] = &mut times;
    let known = unsafe { GetProcessTimes(raw(process), created, ended, kernel, user) } != 0;
    let ticks = |t: &FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    known.then(|| Instance {
        pid,
        created: ticks(created),
        ended: Some(ticks(ended)).filter(|ended| *ended != 0),
    })
}

/// Hidden files count too.
pub fn is_empty(folder: &Path) -> bool {
    fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_none())
}

fn parent_of(process: &OwnedHandle) -> Option<u32> {
    let mut info: PROCESS_BASIC_INFORMATION = unsafe { zeroed() };
    let status = unsafe {
        NtQueryInformationProcess(
            raw(process),
            ProcessBasicInformation,
            (&raw mut info).cast(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            null_mut(),
        )
    };
    (status == 0).then_some(info.InheritedFromUniqueProcessId as u32)
}

/// Passes the whole output on as one piece.
fn read_all(output: PipeReader, events: &Sender<Event>) {
    let mut all = Vec::new();
    let read = output.take(MAX_OUTPUT as u64 + 1).read_to_end(&mut all);
    let event = if all.len() > MAX_OUTPUT || read.is_err() {
        Event::TooMuchOutput
    } else {
        Event::Line(all)
    };
    let _ = events.send(event);
    let _ = events.send(Event::OutputClosed { cut: false });
}

/// `whole` if a last line without its end is to be judged like any other.
fn read_lines(mut output: PipeReader, events: &Sender<Event>, whole: bool) {
    let (mut chunk, mut line, mut total) = ([0u8; 8192], Vec::new(), 0);
    loop {
        let read = match output.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        total += read;
        for part in chunk[..read].split_inclusive(|&b| b == b'\n') {
            line.extend_from_slice(part);
            if line.len() > MAX_LINE || total > MAX_OUTPUT {
                let _ = events.send(Event::TooMuchOutput);
                return;
            }
            if part.ends_with(b"\n") {
                let line = std::mem::take(&mut line);
                if !line.trim_ascii().is_empty() && events.send(Event::Line(line)).is_err() {
                    return;
                }
            }
        }
    }
    let mut cut = !line.trim_ascii().is_empty();
    if cut && whole {
        cut = false;
        let _ = events.send(Event::Line(line));
    }
    let _ = events.send(Event::OutputClosed { cut });
}

fn discard(mut errors: PipeReader) {
    let mut chunk = [0u8; 8192];
    while matches!(errors.read(&mut chunk), Ok(1..)) {}
}
