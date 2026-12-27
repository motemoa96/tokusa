//! Stands in for `claude.exe`, `codex.exe` and `agy.exe` in the unit tests, which copy it to a temporary folder.
//! It follows the script file next to it and touches nothing but its pipes and that folder. It
//! does nothing at all without the file `tokusa-fake-cli` there, which only the tests make.
//! `cargo test` builds it; it is not part of the app.

use std::fs::{self, OpenOptions};
use std::io::{stdin, stdout, BufRead, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

fn note(dir: &Path, file: &str, text: &str) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(file))
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

#[allow(clippy::zombie_processes)] // Leaving children behind is what some tests are about.
fn main() {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if !dir.join("tokusa-fake-cli").exists() {
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Started by another copy of itself: `child <script>`.
    let script = match args.as_slice() {
        [child, script] if child == "child" => script.as_str(),
        _ => {
            note(dir, "starts", "x");
            // Its console host can be told apart only while it lives. On a busy PC that takes a
            // moment, and a real CLI does not end sooner either.
            std::thread::sleep(Duration::from_millis(100));
            note(dir, "args", &args.join(" "));
            // The same with an empty one still to be seen.
            note(dir, "each-arg", &format!("{args:?}\n"));
            // Only whether something is as the tests made it up, never a value or a path.
            let work = std::env::current_dir().unwrap();
            if exe
                .ancestors()
                .any(|above| above.join(r"local\tokusa\cli-work") == work)
            {
                note(dir, "own-folder", "x");
            }
            let mut names = Vec::new();
            for (name, value) in std::env::vars_os() {
                names.push(name.to_string_lossy().to_uppercase());
                if value == "1" {
                    note(dir, "ones", &format!("{}\n", name.to_string_lossy()));
                }
                if name == "CLAUDE_CONFIG_DIR" && Path::new(&value).ends_with("own account 계정")
                {
                    note(dir, "own-account", "x");
                }
                if value.to_string_lossy().contains("MARK") {
                    note(dir, "mark", "x");
                }
                if name == "HTTPS_PROXY" && value == "http://user:secret@proxy.invalid:1" {
                    note(dir, "proxy", "x");
                }
                if name == "AGY_CLI_DISABLE_AUTO_UPDATE" && value == "true" {
                    note(dir, "no-update", "x");
                }
            }
            names.sort();
            note(dir, "names", &format!("{}\n", names.join(" ")));
            "script"
        }
    };
    let script = fs::read_to_string(dir.join(script)).unwrap();
    let mut out = stdout();
    for step in script.lines() {
        let (command, rest) = step.split_once(' ').unwrap_or((step, ""));
        match command {
            "read" => {
                let mut line = String::new();
                stdin().lock().read_line(&mut line).unwrap();
                note(dir, "input", &line);
            }
            "say" => writeln!(out, "{rest}").unwrap(),
            "say-crlf" => write!(out, "{rest}\r\n").unwrap(),
            "part" => write!(out, "{rest}").unwrap(),
            // `raw` writes bytes given as hexadecimal numbers.
            "raw" => {
                let byte = |i| u8::from_str_radix(&rest[i..i + 2], 16).unwrap();
                let bytes: Vec<u8> = (0..rest.len()).step_by(2).map(byte).collect();
                out.write_all(&bytes).unwrap();
            }
            "complain" => eprint!("{}", "e".repeat(rest.parse().unwrap())),
            "tell" => eprintln!("{rest}"),
            "bytes" => write!(out, "{}", "a".repeat(rest.parse().unwrap())).unwrap(),
            "noise" => {
                for _ in 0..rest.parse().unwrap() {
                    if writeln!(
                        out,
                        r#"{{"method":"noise","params":"{}"}}"#,
                        "n".repeat(1000)
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            }
            "until-closed" => {
                let mut left = Vec::new();
                stdin().lock().read_to_end(&mut left).unwrap();
                note(dir, "input", std::str::from_utf8(&left).unwrap());
            }
            "sleep" => std::thread::sleep(Duration::from_millis(rest.parse().unwrap())),
            // `start <program> <script>` goes on at once, `start-wait` waits for its end. With
            // `-console`, the child gets a console, and with it a console host, of its own.
            "start" | "start-wait" | "start-console" | "start-console-wait" => {
                let (program, script) = rest.split_once(' ').unwrap();
                let mut child = Command::new(dir.join(program))
                    .args(["child", script])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(if command.contains("console") {
                        CREATE_NO_WINDOW
                    } else {
                        0
                    })
                    .spawn()
                    .unwrap();
                note(dir, "spawned", "x");
                if command.ends_with("wait") {
                    child.wait().unwrap();
                }
            }
            "exit" => std::process::exit(rest.parse().unwrap()),
            "close-in" => drop(unsafe { OwnedHandle::from_raw_handle(stdin().as_raw_handle()) }),
            // A file in the folder it was started in.
            "litter" => fs::write("litter.txt", "").unwrap(),
            other => panic!("unknown step {other}"),
        }
        let _ = out.flush();
    }
}
