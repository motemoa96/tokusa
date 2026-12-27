//! Runs the status line the user already had, as if Claude Code had called it directly: the same
//! input, its own output, its own exit code. Taking the limits out of the input happens on the
//! side and is given up whenever it would get in the way.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::Environment::{FreeEnvironmentStringsW, GetEnvironmentStringsW};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use crate::claude_limits::{now_ms, parse_status, record, MAX_INPUT};
use crate::local_paths::{on_local_drive, plain_path};

/// Only used when there is no exit code of the original command.
pub const BAD_CALL: u32 = 2;
pub const TOO_SLOW: u32 = 124;
pub const NOT_STARTED: u32 = 126;

const TIME_LIMIT: Duration = Duration::from_secs(5);
/// What taking out the limits may cost after the input or the original command has ended.
const EXTRA_TIME: Duration = Duration::from_millis(20);
/// Set for the original command only. Finding it means that the command leads back here.
const MARK: &str = "TOKUSA_STATUSLINE_WRAPPED";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Exe,
    Cmd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedTarget {
    pub kind: TargetKind,
    pub path: PathBuf,
    pub args: Vec<OsString>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Call {
    Standalone,
    Wrapped(WrappedTarget),
}

impl Call {
    /// Nothing at all, or `--wrap-exe <path> -- <arguments>`, or the same with `--wrap-cmd`.
    pub fn from_args(args: impl Iterator<Item = OsString>) -> Option<Self> {
        let mut args = args;
        let Some(kind) = args.next() else {
            return Some(Self::Standalone);
        };
        let kind = match kind.to_str()? {
            "--wrap-exe" => TargetKind::Exe,
            "--wrap-cmd" => TargetKind::Cmd,
            _ => return None,
        };
        let path = args.next()?.into();
        if args.next().is_some_and(|separator| separator != "--") {
            return None;
        }
        Some(Self::Wrapped(WrappedTarget {
            kind,
            path,
            args: args.collect(),
        }))
    }
}

/// Returns the exit code of the original command, or one of the three codes above.
pub fn run_wrapped(target: WrappedTarget, input: impl Read + Send + 'static) -> u32 {
    let received_ms = now_ms();
    if std::env::var_os(MARK).is_some() {
        return BAD_CALL;
    }
    let (program, command) = match prepare(&target) {
        Ok(ready) => ready,
        Err(code) => return code,
    };
    let Some((child, child_input)) = Child::start(&program, &command) else {
        return NOT_STARTED;
    };
    let started = Instant::now();
    let (sender, progress) = channel();
    let copying = std::thread::Builder::new()
        .spawn(move || copy_input(input, child_input, received_ms, &sender));
    if copying.is_err() {
        child.end(NOT_STARTED);
        return NOT_STARTED;
    }
    let code = child.wait(TIME_LIMIT.saturating_sub(started.elapsed()));
    if code.is_ok() {
        wait_for_limits(&progress);
    }
    // The copying thread may still be waiting for input. It ends together with this process.
    code.unwrap_or_else(|code| code)
}

enum Progress {
    InputEnded(Instant),
    Done,
}

fn wait_for_limits(progress: &Receiver<Progress>) {
    let latest = Instant::now() + EXTRA_TIME;
    let mut until = latest;
    while let Ok(Progress::InputEnded(at)) =
        progress.recv_timeout(until.saturating_duration_since(Instant::now()))
    {
        until = latest.min(at + EXTRA_TIME);
    }
}

/// The original command comes first: every piece is passed on as it is, and only a copy of
/// limited size is kept. Its input is closed before anything is done with the copy.
fn copy_input(
    mut input: impl Read,
    output: impl Write,
    received_ms: i64,
    progress: &Sender<Progress>,
) {
    let mut output = Some(output);
    let mut copy = Some(Vec::new());
    let mut piece = vec![0; 64 * 1024];
    loop {
        let read = match input.read(&mut piece) {
            Ok(0) => break,
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // Only the beginning is known, which is not enough for the limits.
            Err(_) => return,
        };
        let piece = &piece[..read];
        copy = copy.filter(|copy: &Vec<u8>| copy.len() + read <= MAX_INPUT);
        if let Some(copy) = &mut copy {
            copy.extend_from_slice(piece);
        }
        // An error means that the command does not want any more input. That is its own business.
        if output.as_mut().is_some_and(|o| o.write_all(piece).is_err()) {
            output = None;
        }
        if output.is_none() && copy.is_none() {
            return;
        }
    }
    drop(output);
    let _ = progress.send(Progress::InputEnded(Instant::now()));
    if let Some(Ok(Some(limits))) = copy.map(|copy| parse_status(copy.as_slice(), received_ms)) {
        let _ = record(limits);
    }
    let _ = progress.send(Progress::Done);
}

// --- What to run ---

/// The program to start and its whole command line.
fn prepare(target: &WrappedTarget) -> Result<(PathBuf, Vec<u16>), u32> {
    let text = target.path.to_str().ok_or(BAD_CALL)?.replace('/', "\\");
    let path = PathBuf::from(&text);
    let extension = match target.kind {
        TargetKind::Exe => "exe",
        TargetKind::Cmd => "cmd",
    };
    // `plain_path` also takes `\\?\C:\`, which `cmd.exe` cannot run.
    let on_letter = plain_path(&path).is_some_and(|plain| plain == path);
    let fits = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension));
    if !on_letter || !fits || !on_local_drive(&path) {
        return Err(BAD_CALL);
    }
    match std::fs::canonicalize(&path) {
        Ok(real) if plain_path(&real).is_none() => return Err(BAD_CALL),
        Ok(_) if is_this_program(&path) => return Err(BAD_CALL),
        Ok(_) => {}
        // An app from the Microsoft Store can be run but not opened.
        Err(_) if std::fs::symlink_metadata(&path).is_ok() => {}
        Err(_) => return Err(NOT_STARTED),
    }
    match target.kind {
        TargetKind::Exe => {
            let mut command = Vec::new();
            quote(path.as_os_str(), &mut command);
            for arg in &target.args {
                command.push(u16::from(b' '));
                quote(arg, &mut command);
            }
            Ok((path, command))
        }
        TargetKind::Cmd => {
            let mut parts = vec![text];
            for arg in &target.args {
                parts.push(arg.to_str().ok_or(BAD_CALL)?.to_string());
            }
            // Inside quotes, `cmd.exe` still gives these a meaning of their own.
            if parts
                .iter()
                .any(|p| p.contains(|c| "\"%!&|<>^\r\n\0".contains(c)))
            {
                return Err(BAD_CALL);
            }
            let shell = system_folder().ok_or(NOT_STARTED)?.join("cmd.exe");
            let parts: Vec<_> = parts.iter().map(|p| format!("\"{p}\"")).collect();
            let shell_text = shell.to_str().ok_or(NOT_STARTED)?;
            let command = format!("\"{shell_text}\" /d /v:off /s /c \"{}\"", parts.join(" "));
            Ok((shell, command.encode_utf16().collect()))
        }
    }
}

/// The way in which Windows programs take their command line apart again: backslashes count
/// only in front of a quote.
fn quote(arg: &OsStr, command: &mut Vec<u16>) {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    command.push(QUOTE);
    let mut backslashes = 0;
    for unit in arg.encode_wide() {
        if unit == QUOTE {
            command.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
        }
        backslashes = if unit == BACKSLASH {
            backslashes + 1
        } else {
            0
        };
        command.push(unit);
    }
    command.extend(std::iter::repeat_n(BACKSLASH, backslashes));
    command.push(QUOTE);
}

/// Also true for a link to this program, under whatever name.
fn is_this_program(path: &Path) -> bool {
    let identity = |path: &Path| {
        let file = File::open(path).ok()?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        (unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0).then_some((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    };
    let own = std::env::current_exe().ok().and_then(|own| identity(&own));
    own.is_some() && own == identity(path)
}

fn system_folder() -> Option<PathBuf> {
    let mut buf = [0u16; 512];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    (len > 0 && len < buf.len()).then(|| OsString::from_wide(&buf[..len]).into())
}

/// This program's own environment as it is, plus the mark.
fn environment() -> Option<Vec<u16>> {
    let mut entries: Vec<Vec<u16>> = Vec::new();
    unsafe {
        let start = GetEnvironmentStringsW();
        if start.is_null() {
            return None;
        }
        let mut at = start;
        while *at != 0 {
            let len = (0..).take_while(|&i| *at.add(i) != 0).count();
            entries.push(std::slice::from_raw_parts(at, len).to_vec());
            at = at.add(len + 1);
        }
        FreeEnvironmentStringsW(start);
    }
    // Windows wants the names in order. The ones that start with `=` belong to `cmd.exe`.
    let mark: Vec<u16> = format!("{MARK}=1").encode_utf16().collect();
    let name = |entry: &[u16]| {
        let name = entry.iter().take_while(|&&c| c != u16::from(b'='));
        String::from_utf16_lossy(&name.copied().collect::<Vec<_>>()).to_uppercase()
    };
    let at = entries
        .iter()
        .position(|e| e.first() != Some(&u16::from(b'=')) && name(e).as_str() > MARK)
        .unwrap_or(entries.len());
    entries.insert(at, mark);
    let mut block: Vec<u16> = Vec::new();
    for entry in entries {
        block.extend(entry);
        block.push(0);
    }
    block.push(0);
    Some(block)
}

// --- Running it ---

struct Child {
    process: OwnedHandle,
    /// Everything the command starts. Windows ends it all if this program is ended from outside.
    job: Option<OwnedHandle>,
}

impl Child {
    fn start(program: &Path, command: &[u16]) -> Option<(Self, std::io::PipeWriter)> {
        let environment = environment()?;
        let (theirs, ours) = std::io::pipe().ok()?;
        let input = theirs.as_raw_handle();
        // If this fails, nothing has run yet, and the command is worth more than the job.
        let with_job = create_job().and_then(|job| {
            Some((
                create(program, command, &environment, input, Some(&job))?,
                Some(job),
            ))
        });
        let (process, job) = match with_job {
            Some(started) => started,
            None => (create(program, command, &environment, input, None)?, None),
        };
        Some((Self { process, job }, ours))
    }

    /// The exit code of the command, or the reason why there is none.
    fn wait(&self, limit: Duration) -> Result<u32, u32> {
        let process = self.process.as_raw_handle();
        let mut code = 0;
        match unsafe { WaitForSingleObject(process, limit.as_millis() as u32) } {
            WAIT_OBJECT_0 if unsafe { GetExitCodeProcess(process, &mut code) } != 0 => {
                // What it left running on purpose stays, as it would without this program.
                if let Some(job) = &self.job {
                    set_limits(job, JOB_OBJECT_LIMIT_BREAKAWAY_OK);
                }
                Ok(code)
            }
            WAIT_TIMEOUT => {
                self.end(TOO_SLOW);
                Err(TOO_SLOW)
            }
            _ => {
                self.end(NOT_STARTED);
                Err(NOT_STARTED)
            }
        }
    }

    fn end(&self, code: u32) {
        let give_up = Instant::now() + Duration::from_secs(1);
        match &self.job {
            Some(job) => {
                unsafe { TerminateJobObject(job.as_raw_handle(), code) };
                while is_busy(job) && Instant::now() < give_up {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            None => unsafe {
                TerminateProcess(self.process.as_raw_handle(), code);
                WaitForSingleObject(self.process.as_raw_handle(), 1000);
            },
        }
    }
}

fn owned(handle: HANDLE) -> Option<OwnedHandle> {
    (!handle.is_null() && handle != INVALID_HANDLE_VALUE)
        .then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn create_job() -> Option<OwnedHandle> {
    let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
    // A program that asks to be started outside the job is refused without the second flag.
    set_limits(
        &job,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    )
    .then_some(job)
}

fn set_limits(job: &OwnedHandle, flags: u32) -> bool {
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    limits.BasicLimitInformation.LimitFlags = flags;
    unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0
    }
}

fn is_busy(job: &OwnedHandle) -> bool {
    let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { zeroed() };
    let known = unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast(),
            size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            null_mut(),
        )
    };
    known != 0 && info.ActiveProcesses > 0
}

/// Starts the program in the current folder with the same output as this one.
fn create(
    program: &Path,
    command: &[u16],
    environment: &[u16],
    input: HANDLE,
    job: Option<&OwnedHandle>,
) -> Option<OwnedHandle> {
    let program: Vec<u16> = program.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut command: Vec<u16> = command.iter().copied().chain(Some(0)).collect();
    let jobs = job.map(|job| [job.as_raw_handle()]);
    unsafe {
        let (output, errors) = (
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        );
        for handle in [input, output, errors] {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        }
        let mut startup: STARTUPINFOEXW = zeroed();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = input;
        startup.StartupInfo.hStdOutput = output;
        startup.StartupInfo.hStdError = errors;

        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        let attributes = buffer.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) == 0 {
            return None;
        }
        startup.lpAttributeList = attributes;
        let ready = jobs.as_ref().is_none_or(|jobs| {
            UpdateProcThreadAttribute(
                attributes,
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                jobs.as_ptr().cast(),
                size_of_val(jobs),
                null_mut(),
                null(),
            ) != 0
        });
        let mut info: PROCESS_INFORMATION = zeroed();
        let created = ready
            && CreateProcessW(
                program.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ptr().cast(),
                null(),
                &startup.StartupInfo,
                &mut info,
            ) != 0;
        DeleteProcThreadAttributeList(attributes);
        if !created {
            return None;
        }
        drop(owned(info.hThread));
        owned(info.hProcess)
    }
}
