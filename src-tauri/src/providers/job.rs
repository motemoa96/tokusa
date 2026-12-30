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
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, SendError, Sender};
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
use super::timing::{Ending, Gate, Run, Watch};
use crate::cli_paths::CliKind;
use crate::diagnostics::Track;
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
    RootEnded,
    /// Every process has ended. Carries how many were seen starting.
    AllEnded(u32),
    /// The same, but nobody has told it. Windows was asked.
    NoneLeft,
    Cancelled,
}

/// An event and when it was told.
pub type Told = (Instant, Event);

#[derive(Clone)]
pub struct Events {
    sender: Sender<Told>,
    watch: Watch,
}

impl Events {
    pub fn new(watch: Watch) -> (Self, Receiver<Told>) {
        let (sender, events) = channel();
        (Self { sender, watch }, events)
    }

    pub fn send(&self, event: Event) -> Result<(), SendError<Told>> {
        self.sender.send((self.watch.now(), event))
    }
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
    /// Its gate is void once the program is not wanted any more, as long as that has not begun to run.
    pub run: &'a Run,
    pub watch: &'a Watch,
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
    (sender, events): (Events, Receiver<Told>),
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
    if matches!(result, Err(FetchError::UnexpectedChild)) {
        launch.run.warn();
    }
    if result.is_err() {
        launch.run.note(Track::fails);
    }
    if !running.finish(launch.run, &events) {
        return Err(FetchError::UnexpectedChild);
    }
    result
}

/// Judges a program that has not run yet. It has no output and no children, so other than a
/// cancellation nothing can have been reported unless it is lost already.
fn still_wanted(
    launch: &Launch,
    deadline: Instant,
    events: &Receiver<Told>,
) -> Result<(), FetchError> {
    match events.try_recv().map(|(_, event)| event) {
        Ok(Event::Cancelled) => Err(FetchError::Disabled),
        Ok(Event::UnexpectedChild) => Err(FetchError::UnexpectedChild),
        Ok(_) => Err(FetchError::Unavailable),
        Err(_) if launch.run.gate().is_void() => Err(FetchError::Disabled),
        Err(_) if launch.watch.now() >= deadline => Err(FetchError::Timeout),
        Err(_) => Ok(()),
    }
}

fn converse<T>(
    running: &mut Running,
    deadline: Instant,
    events: &Receiver<Told>,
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
    let mut root_ended = false;
    // Runs from the end of the program itself until all it started has ended as well.
    let mut grace: Option<Instant> = None;
    loop {
        let until = grace.map_or(deadline, |end| end.min(deadline));
        let left = until.saturating_duration_since(running.watch.now());
        // What has been told by now is looked at first, also if there is no time left. That comes to an
        // end, as there is a limit for the output.
        let (at, event) = match events.recv_timeout(left) {
            Ok(told @ (_, Event::UnexpectedChild | Event::Cancelled)) => told,
            Ok((at, _)) if at >= deadline => continue,
            Ok(told) => told,
            Err(RecvTimeoutError::Disconnected) => return Err(FetchError::UnexpectedChild),
            Err(RecvTimeoutError::Timeout) if running.watch.now() < until => continue,
            // Windows does not promise to deliver every notification.
            Err(_) if running.active() == Some(0) && running.watch.now() < deadline => {
                (until, Event::NoneLeft)
            }
            Err(_) => {
                return Err(match answer {
                    Some(Err(error)) => error,
                    // Only what may run is left, or else that is known before the end.
                    _ if root_ended && !ended => {
                        running.ending.is_all_there_is();
                        FetchError::Unavailable
                    }
                    _ => FetchError::Timeout,
                });
            }
        };
        match event {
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
            Event::RootEnded => {
                root_ended = true;
                #[cfg(test)]
                running.hook.at(super::process::tests::Moment::RootEnded);
                if running.kind == CliKind::Antigravity && !ended && !running.root_succeeded() {
                    return Err(FetchError::Unavailable);
                }
                // Whether Claude failed is judged after all it has said, which can be the better reason.
                if running.kind != CliKind::Codex && !ended {
                    grace = Some(at + GRACE);
                }
            }
            // Windows does not promise to deliver every notification, so compare the count.
            Event::AllEnded(seen) if running.total() != Some(seen) => {
                return Err(FetchError::UnexpectedChild);
            }
            Event::AllEnded(_) | Event::NoneLeft => {
                if running.kind == CliKind::Antigravity && !running.root_succeeded() {
                    return Err(FetchError::Unavailable);
                }
                (ended, grace) = (true, None);
            }
            Event::Cancelled => return Err(FetchError::Disabled),
        }
        if ended && closed {
            return match answer {
                // Known already, and a better reason than that the program says it has failed.
                Some(Err(error)) => Err(error),
                _ if !running.root_succeeded() => Err(FetchError::Unavailable),
                Some(answer) => answer,
                None => none,
            };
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
    /// Ends with true only if it was told to, so with everything seen until then.
    watcher: Option<JoinHandle<bool>>,
    /// Nothing of it is left.
    is_over: bool,
    ending: Ending,
    watch: Watch,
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
        events: &Receiver<Told>,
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
        still_wanted(launch, deadline, events)?;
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
            ending: launch.run.ending(),
            watch: launch.watch.clone(),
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
        sender: &Events,
        events: &Receiver<Told>,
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
        let thread = std::thread::Builder::new;
        #[cfg(test)]
        let at = |moment| launch.hook.inside(moment, raw(&*job), sender);
        #[cfg(test)]
        at(super::process::tests::Moment::Suspended);
        still_wanted(launch, deadline, events)?;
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
        let watching = thread().spawn(move || {
            #[cfg(test)]
            hook.inside(
                super::process::tests::Moment::Watching,
                raw(&*watcher.job),
                &watcher.events,
            );
            let all_seen = watcher.watch();
            #[cfg(test)]
            hook.at(super::process::tests::Moment::Watched);
            all_seen
        });
        self.watcher = Some(watching.map_err(failed)?);
        // The two readers end by themselves once no process holds the other end of the pipe.
        let (kind, tx) = (launch.kind, sender.clone());
        #[cfg(test)]
        let hook = launch.hook.clone();
        let reading = thread().spawn(move || {
            #[cfg(test)]
            hook.at(super::process::tests::Moment::Reading);
            match kind {
                CliKind::Claude => read_lines(output, &tx, true),
                CliKind::Codex => read_lines(output, &tx, false),
                CliKind::Antigravity => read_all(output, &tx),
            }
        });
        reading.map_err(failed)?;
        thread().spawn(move || discard(errors)).map_err(failed)?;
        self.wait_for_watcher(launch.run.gate(), deadline)?;
        // That may have taken seconds. So all of this is looked at now and not before.
        self.verify(launch.exe, launch.dir)?;
        #[cfg(test)]
        at(super::process::tests::Moment::Ready);
        still_wanted(launch, deadline, events)?;
        #[cfg(test)]
        at(super::process::tests::Moment::Wanted);
        launch.run.gate().begin(|| {
            #[cfg(test)]
            at(super::process::tests::Moment::Resuming);
            #[cfg(test)]
            if launch.hook.stuck {
                return Err(FetchError::Unavailable);
            }
            if launch.watch.now() >= deadline {
                return Err(FetchError::Timeout);
            }
            let resumed = unsafe { ResumeThread(raw(&main_thread)) } != u32::MAX;
            resumed.then_some(()).ok_or(FetchError::Unavailable)
        })?;
        launch.run.note(Track::runs);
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
            if gate.is_void() || self.watch.now() >= deadline {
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

    /// Ends everything. True if the watcher has judged every process there ever was and nothing was
    /// wrong. Otherwise `run` is told as soon as that is known. A process can only be judged while it
    /// lives, so the watcher catches up before any of them is ended. What has never run needs no
    /// judge if there was nothing beside it.
    fn finish(mut self, run: &Run, events: &Receiver<Told>) -> bool {
        self.ending.begins();
        let mut all_fine = true;
        let mut look = |is_fine: bool| {
            let mut told = events.try_iter();
            if !is_fine || told.any(|(_, event)| matches!(event, Event::UnexpectedChild)) {
                all_fine = false;
                run.warn();
            }
        };
        let has_run = run.gate().has_begun();
        let all_seen = |running: &Self| {
            let seen = running.seen.load(Ordering::SeqCst);
            running.total() == Some(if has_run { seen } else { 1 })
        };
        if has_run {
            self.input = None;
            // From now on nothing new can start.
            limit_job(&self.job, Some(1));
            let give_up = Instant::now() + CLEANUP;
            while !all_seen(&self) && Instant::now() < give_up {
                look(true);
                std::thread::sleep(Duration::from_millis(1));
            }
            look(all_seen(&self));
        }
        let watched = self.end(|| look(true));
        look(watched && all_seen(&self));
        all_fine
    }

    /// Returns only when nothing is left, however long that takes: the next one must not begin
    /// before. Nobody but this service waits for it. True if the watcher did not end before it was
    /// told to. Meanwhile, `look` is called again and again.
    fn end(&mut self, mut look: impl FnMut()) -> bool {
        if std::mem::replace(&mut self.is_over, true) {
            return true;
        }
        self.ending.begins();
        self.input = None;
        let since = Instant::now();
        let mut rest = || {
            look();
            // Something that takes so long can take for ever.
            let is_long = since.elapsed() >= CLEANUP;
            std::thread::sleep(Duration::from_millis(if is_long { 250 } else { 5 }));
        };
        #[cfg(test)]
        self.hook.at(super::process::tests::Moment::Ending);
        loop {
            unsafe { TerminateJobObject(raw(&*self.job), 1) };
            if self.active() == Some(0) {
                break;
            }
            rest();
        }
        #[cfg(test)]
        self.hook.at(super::process::tests::Moment::Reaped);
        let Some(watcher) = self.watcher.take() else {
            return true;
        };
        let quit = || unsafe { PostQueuedCompletionStatus(raw(&*self.port), 0, QUIT, null()) } != 0;
        let mut is_told = false;
        while !watcher.is_finished() {
            is_told = is_told || quit();
            rest();
        }
        watcher.join().unwrap_or(false)
    }

    /// How many processes there ever were. None if Windows does not say.
    fn total(&self) -> Option<u32> {
        self.accounting().map(|a| a.TotalProcesses)
    }

    /// How many there are now.
    fn active(&self) -> Option<u32> {
        let active = self.accounting().map(|a| a.ActiveProcesses);
        #[cfg(test)]
        if let Some(pretend) = &self.hook.active {
            return pretend(active);
        }
        active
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
        self.end(|| ());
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
    events: Events,
    #[cfg(test)]
    deaf: bool,
}

impl Watcher {
    /// Reports every process that is not allowed. Losing sight of the job counts as one. True if it
    /// was told to stop.
    fn watch(&mut self) -> bool {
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
                (QUIT, _) => return true,
                (_, MSG_NEW_PROCESS) => {
                    #[cfg(test)]
                    if self.deaf && pid != self.root {
                        continue;
                    }
                    let fine = pid == self.root || self.admit(pid);
                    if !fine && self.events.send(Event::UnexpectedChild).is_err() {
                        return false;
                    }
                    // Counted last, so that whoever sees the count also finds the event.
                    self.seen.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                (_, MSG_EXIT_PROCESS | MSG_ABNORMAL_EXIT_PROCESS) if pid == self.root => {
                    Event::RootEnded
                }
                (_, MSG_ACTIVE_PROCESS_ZERO) => Event::AllEnded(self.seen.load(Ordering::SeqCst)),
                _ => continue,
            };
            if self.events.send(event).is_err() || ok == 0 {
                return false;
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
fn read_all(output: PipeReader, events: &Events) {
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
fn read_lines(mut output: PipeReader, events: &Events, whole: bool) {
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

#[cfg(test)]
mod tests {
    use super::super::process::tests::{Hook, Pc};
    use super::super::timing::{Gate, Runs};
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    /// What is told by this name. There were `total` processes, as Windows may add one for a console.
    fn event(name: &str, total: u32) -> Event {
        match name {
            "good" | "limit" | "more" => Event::Line(name.into()),
            "closed" => Event::OutputClosed { cut: false },
            "cut" => Event::OutputClosed { cut: true },
            "root" => Event::RootEnded,
            "all" => Event::AllEnded(total),
            "too many" => Event::AllEnded(total + 1),
            "odd" => Event::UnexpectedChild,
            "cancelled" => Event::Cancelled,
            other => panic!("{other}"),
        }
    }

    /// A program that has ended with this. What the run hears of it, and when, is made up.
    struct Heard {
        running: Running,
        events: Events,
        told: Receiver<Told>,
        begun: Instant,
        set: Arc<Mutex<Instant>>,
        total: u32,
        /// How often it was asked how many processes are left.
        looks: Arc<AtomicUsize>,
    }

    impl Heard {
        /// `active` is how many processes Windows says are left, if it says so.
        fn new(kind: CliKind, name: &str, exit: i32, active: Option<u32>) -> Self {
            let pc = Pc::answering(name, kind);
            let script = pc.exe(kind).with_file_name("script");
            fs::write(script, format!("exit {exit}\n")).unwrap();
            let begun = Instant::now();
            let set = Arc::new(Mutex::new(begun));
            let watch = Watch {
                set: Some(set.clone()),
            };
            let (events, told) = Events::new(watch.clone());
            let looks = Arc::<AtomicUsize>::default();
            let counts = looks.clone();
            let hook = Hook::counting(move |_| {
                counts.fetch_add(1, Ordering::SeqCst);
                active
            });
            let run = Runs::default().begin(Arc::new(|| 0), Gate::new(), None);
            let (running, suspended) = pc.launch(kind, &run, &watch, hook, |launch| {
                Running::make(launch, begun + Duration::from_secs(30), &told).unwrap()
            });
            assert_ne!(
                unsafe { ResumeThread(raw(&suspended.main_thread)) },
                u32::MAX
            );
            let until = Instant::now() + Duration::from_secs(20);
            while running.accounting().unwrap().ActiveProcesses > 0 {
                assert!(Instant::now() < until);
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(running.root_succeeded(), exit == 0);
            Self {
                total: running.total().unwrap(),
                running,
                events,
                told,
                begun,
                set,
                looks,
            }
        }

        fn at(&self, ms: i64) {
            *self.set.lock().unwrap() = self.begun + Duration::from_millis(ms as u64);
        }

        fn tell(&self, told: &[(i64, &str)]) {
            for (ms, name) in told {
                self.at(*ms);
                self.events.send(event(name, self.total)).unwrap();
            }
        }

        fn judge(&mut self) -> Result<&'static str, FetchError> {
            let deadline = self.begun + Duration::from_secs(30);
            // Claude has said everything only at the end, the others with the answer itself.
            let claude = self.running.kind == CliKind::Claude;
            let none = match claude {
                true => Ok("good"),
                false => Err(FetchError::Unavailable),
            };
            let reply = |line: &[u8]| match line {
                b"good" if claude => Ok(Step::Wait),
                b"good" => Ok(Step::Done(Ok("good"))),
                b"limit" => Ok(Step::Done(Err(FetchError::Limited { retry_at_ms: None }))),
                _ => Ok(Step::Wait),
            };
            converse(&mut self.running, deadline, &self.told, "", none, reply)
        }
    }

    /// Ends for real once it is dropped, whatever the test has said about it.
    impl Drop for Heard {
        fn drop(&mut self) {
            self.running.hook = Hook::default();
        }
    }

    const GONE: Result<&str, FetchError> = Err(FetchError::Unavailable);
    const LATE: Result<&str, FetchError> = Err(FetchError::Timeout);
    const ODD: Result<&str, FetchError> = Err(FetchError::UnexpectedChild);

    /// Everything has been told by then, and only then the run looks at it: what was in time counts,
    /// however late that is.
    #[test]
    fn what_has_been_told_in_time_counts_however_late_it_is_looked_at() {
        use CliKind::{Antigravity, Claude, Codex};
        let two = &[Claude, Antigravity][..];
        let all = &CliKind::ALL[..];
        let limited = Err(FetchError::Limited { retry_at_ms: None });
        let said =
            |rest: &[(i64, &'static str)]| [&[(900, "good"), (950, "closed")], rest].concat();
        let natural = said(&[(1000, "root"), (1100, "all")]);
        let mut cases = Vec::new();
        let mut case = |kinds: &[CliKind], told: &[(i64, &'static str)], at, active, expected| {
            cases
                .extend((kinds.iter()).map(|&kind| (kind, told.to_vec(), at, active, 0, expected)));
        };
        for at in [1100, 1499, 1500, 1501, 1600, 29_999, 30_000, 31_000, 90_000] {
            // Whatever Windows says about how many are left.
            for active in [None, Some(0), Some(1)] {
                case(all, &natural, at, active, Ok("good"));
            }
        }
        // It has ended just when, or after, the half second was over.
        for end in [1499, 1500, 1501, 29_999] {
            for at in [end, end + 1, 31_000] {
                let told = said(&[(1000, "root"), (end, "all")]);
                case(all, &told, at, Some(1), Ok("good"));
            }
        }
        // The end of the output comes last.
        for closed in [1300, 1500, 5000, 29_999] {
            for at in [closed, closed + 1000, 31_000] {
                let told = [
                    (900, "good"),
                    (1000, "root"),
                    (1100, "all"),
                    (closed, "closed"),
                ];
                case(all, &told, at, Some(0), Ok("good"));
            }
        }
        // Something is still there when the half second is over, or nobody can say that it is not.
        for at in [1500, 1501, 1600, 29_999] {
            for active in [Some(1), None] {
                case(two, &said(&[(1000, "root")]), at, active, GONE);
            }
            // Nothing is left, only nobody has said so.
            case(two, &said(&[(1000, "root")]), at, Some(0), Ok("good"));
        }
        // It is known for the first time when all of the time is over, which says nothing about then.
        for at in [30_000, 30_001, 60_000] {
            for active in [Some(0), Some(1), None] {
                case(all, &said(&[(1000, "root")]), at, active, GONE);
                // Codex may take all the time it has.
                let told = said(&[(1000, "root"), (30_000, "all")]);
                case(all, &told, at, active, GONE);
                case(all, &said(&[]), at, active, LATE);
                case(
                    all,
                    &[(900, "good"), (1000, "root"), (1100, "all")],
                    at,
                    active,
                    LATE,
                );
                let told = [
                    (900, "good"),
                    (1000, "root"),
                    (1100, "all"),
                    (30_000, "closed"),
                ];
                case(all, &told, at, active, LATE);
                let told = said(&[(30_000, "root"), (30_000, "all")]);
                case(all, &told, at, active, LATE);
                let told = [(30_000, "good"), (30_000, "closed")];
                case(all, &told, at, active, LATE);
                case(all, &[], at, active, LATE);
                // What was refused stays refused.
                case(
                    &[Codex, Antigravity],
                    &[(900, "limit")],
                    at,
                    active,
                    limited,
                );
            }
        }
        // Nobody waits for the rest if there is no answer to keep.
        let told = [(900, "limit"), (950, "closed"), (1000, "root")];
        case(&[Antigravity], &told, 1100, Some(1), limited);
        // Anything unexpected comes first, also if that is told when the time is over.
        for odd in [1050, 1499, 1501, 29_999, 30_000, 30_500] {
            let told = said(&[(1000, "root"), (odd, "odd")]);
            case(all, &told, 31_000, Some(1), ODD);
            let told = said(&[(1000, "root"), (odd, "cancelled")]);
            case(all, &told, 31_000, Some(1), Err(FetchError::Disabled));
        }
        let told = said(&[(1000, "root"), (1100, "too many")]);
        case(all, &told, 1600, Some(0), ODD);
        // An output that was cut, or a program that says it has failed, is no answer.
        let told = [(900, "good"), (950, "cut"), (1000, "root"), (1100, "all")];
        case(
            &[Codex, Antigravity],
            &told,
            1600,
            Some(0),
            Err(FetchError::InvalidData),
        );
        for told in [&natural, &said(&[(1000, "root")])] {
            for &kind in two {
                cases.push((kind, told.clone(), 1600, Some(0), 3, GONE));
            }
        }
        for at in [1600, 29_999, 31_000] {
            cases.push((Codex, natural.clone(), at, Some(0), 3, GONE));
            // The reason that is known already is the better one.
            let told = [
                (900, "limit"),
                (950, "closed"),
                (1000, "root"),
                (1100, "all"),
            ];
            cases.push((Codex, told.to_vec(), at, Some(0), 3, limited));
            let told = [(900, "good"), (950, "cut"), (1000, "root"), (1100, "all")];
            let cut = Err(FetchError::InvalidData);
            cases.push((Codex, told.to_vec(), at, Some(0), 3, cut));
            let told = [
                (900, "good"),
                (1000, "root"),
                (1050, "odd"),
                (1100, "all"),
                (1200, "closed"),
            ];
            cases.push((Codex, told.to_vec(), at, Some(0), 3, ODD));
        }

        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for thread in 0..6 {
                let (next, cases) = (&next, &cases);
                scope.spawn(move || loop {
                    let n = next.fetch_add(1, Ordering::SeqCst);
                    let Some((kind, told, at, active, exit, expected)) = cases.get(n) else {
                        break;
                    };
                    let mut heard = Heard::new(*kind, &format!("heard-{thread}"), *exit, *active);
                    heard.tell(told);
                    heard.at(*at);
                    let result = heard.judge();
                    let case = format!("{kind:?} {told:?} at {at}, {active:?} left, exit {exit}");
                    assert_eq!(result, *expected, "{case}");
                });
            }
        });
    }

    /// Before the half second is over, or for Codex before all of its time is, it goes on.
    #[test]
    fn it_waits_as_long_as_there_is_time() {
        let before = [(900, "good"), (1000, "root")];
        for (kind, at, then, expected) in [
            (CliKind::Antigravity, 1499, 1499, Ok("good")),
            (CliKind::Claude, 1499, 1499, Ok("good")),
            (CliKind::Codex, 1499, 1499, Ok("good")),
            (CliKind::Codex, 1600, 29_999, Ok("good")),
            (CliKind::Codex, 29_999, 30_000, GONE),
        ] {
            let mut heard = Heard::new(kind, &format!("waits-{}-{at}", kind.key()), 0, Some(1));
            heard.tell(&before);
            heard.at(at);
            let (set, begun, events) = (heard.set.clone(), heard.begun, heard.events.clone());
            let total = heard.total;
            std::thread::scope(|scope| {
                let judges = scope.spawn(|| heard.judge());
                std::thread::sleep(Duration::from_millis(100));
                assert!(!judges.is_finished(), "{kind:?} {at}");
                *set.lock().unwrap() = begun + Duration::from_millis(then);
                for name in ["closed", "all"] {
                    events.send(event(name, total)).unwrap();
                }
                // Those that come too late do not wake it up for good.
                assert_eq!(judges.join().unwrap(), expected, "{kind:?} {at}");
            });
        }
        // Once nothing is left, the half second has no meaning, and the output has all the time.
        for (closed, expected) in [(29_999, Ok("good")), (30_000, LATE)] {
            for kind in [CliKind::Antigravity, CliKind::Claude] {
                let name = format!("output-{}-{closed}", kind.key());
                let mut heard = Heard::new(kind, &name, 0, Some(0));
                heard.tell(&before);
                heard.at(1500);
                let (set, begun, events) = (heard.set.clone(), heard.begun, heard.events.clone());
                let looks = heard.looks.clone();
                std::thread::scope(|scope| {
                    let judges = scope.spawn(|| heard.judge());
                    while looks.load(Ordering::SeqCst) == 0 {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    assert!(!judges.is_finished(), "{kind:?} {closed}");
                    *set.lock().unwrap() = begun + Duration::from_millis(closed);
                    events.send(event("closed", 0)).unwrap();
                    assert_eq!(judges.join().unwrap(), expected, "{kind:?} {closed}");
                });
            }
        }
    }

    /// That nobody can tell anything any more is not the end of the program.
    #[test]
    fn nobody_left_to_tell_is_no_good_end() {
        for kind in CliKind::ALL {
            let mut heard = Heard::new(kind, &format!("nobody-{}", kind.key()), 0, Some(0));
            heard.tell(&[(900, "good"), (950, "closed"), (1000, "root")]);
            let nobody = Events::new(Watch::default()).0;
            drop(std::mem::replace(&mut heard.events, nobody));
            heard.at(1100);
            let result = heard.judge();
            assert_eq!(result, ODD, "{kind:?}");
        }
    }
}
