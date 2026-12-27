//! Stands in for the status line somebody already has, in `tests/statusline.rs`. It does what
//! the variable `FAKE_STATUSLINE` says, one step after the other.
//! `cargo test` builds it; it is not part of the app.

use std::io::{stderr, stdin, stdout, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

const DETACHED_PROCESS: u32 = 8;

fn bytes(hex: &str) -> Vec<u8> {
    let digits = hex.as_bytes().chunks(2);
    digits
        .map(|two| u8::from_str_radix(std::str::from_utf8(two).unwrap(), 16).unwrap())
        .collect()
}

/// Joins a job that forbids to open another one inside, then runs the arguments in it.
fn run_in_closed_job() -> ! {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicUIRestrictions,
        SetInformationJobObject, JOBOBJECT_BASIC_UI_RESTRICTIONS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let limits = JOBOBJECT_BASIC_UI_RESTRICTIONS {
        UIRestrictionsClass: JOB_OBJECT_UILIMIT_EXITWINDOWS,
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        let size = std::mem::size_of_val(&limits) as u32;
        let limits = (&raw const limits).cast();
        assert!(SetInformationJobObject(job, JobObjectBasicUIRestrictions, limits, size) != 0);
        assert!(AssignProcessToJobObject(job, GetCurrentProcess()) != 0);
    }
    let mut args = std::env::args_os().skip(1);
    let mut command = Command::new(args.next().unwrap());
    command
        .args(args)
        .env("FAKE_STATUSLINE", "echo;sleep 200;exit 7");
    std::process::exit(command.status().unwrap().code().unwrap());
}

/// Otherwise what is started next holds the output open, and whoever reads it waits for that.
fn keep_output_to_myself() {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
    for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe { SetHandleInformation(GetStdHandle(id), HANDLE_FLAG_INHERIT, 0) };
    }
}

#[allow(clippy::zombie_processes)] // Leaving a child behind is what one test is about.
fn main() {
    let script = std::env::var("FAKE_STATUSLINE").unwrap();
    let mut out = stdout();
    for step in script.split(';') {
        let (command, rest) = step.split_once(' ').unwrap_or((step, ""));
        match command {
            "echo" => {
                let mut input = Vec::new();
                stdin().read_to_end(&mut input).unwrap();
                out.write_all(&input).unwrap();
            }
            "read" => stdin()
                .read_exact(&mut vec![0; rest.parse().unwrap()])
                .unwrap(),
            "out" => out.write_all(&bytes(rest)).unwrap(),
            "err" => stderr().write_all(&bytes(rest)).unwrap(),
            "args" => {
                for arg in std::env::args_os().skip(1) {
                    writeln!(out, "{:x?}", arg.encode_wide().collect::<Vec<_>>()).unwrap();
                }
            }
            "place" => {
                writeln!(out, "{:?}", std::env::current_dir().unwrap()).unwrap();
                for entry in std::env::vars_os() {
                    writeln!(out, "{entry:?}").unwrap();
                }
            }
            "sleep" => {
                out.flush().unwrap();
                std::thread::sleep(Duration::from_millis(rest.parse().unwrap()));
            }
            // A process that goes on, with its number in the file `rest`.
            "leave" => {
                keep_output_to_myself();
                let mut child = Command::new(std::env::current_exe().unwrap());
                child
                    .env("FAKE_STATUSLINE", format!("pid {rest};sleep 60000"))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(DETACHED_PROCESS);
                child.spawn().unwrap();
                while !std::path::Path::new(rest).exists() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            "pid" => std::fs::write(rest, std::process::id().to_string()).unwrap(),
            "closed-job" => run_in_closed_job(),
            "exit" => {
                out.flush().unwrap();
                std::process::exit(rest.parse::<u32>().unwrap() as i32)
            }
            _ => panic!("unknown step"),
        }
    }
    out.flush().unwrap();
}
