//! Runs `tokusa-statusline.exe` the way Claude Code would, with made-up input, a stand-in for the
//! status line somebody already has, and a temporary user profile. Claude Code, its settings and
//! the real profile are not touched.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use tokusa_lib::claude_limits::{now_ms, LimitsFile, MAX_INPUT};
use tokusa_lib::local_paths::plain_path;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

const TOKUSA: &str = env!("CARGO_BIN_EXE_tokusa-statusline");
const BASH: &str = r"C:\Program Files\Git\bin\bash.exe";
const POWERSHELL: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";

const SETTINGS: &str = r#"{"schemaVersion":1,"enabledServices":{"claude":true}}"#;

/// A user profile with blanks and Korean letters in its path.
struct Pc(PathBuf);

impl Pc {
    fn new(name: &str) -> Self {
        let id = std::process::id();
        let root = std::env::temp_dir().join(format!("tokusa-test-{id}-line-{name}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = plain_path(&fs::canonicalize(root).unwrap()).unwrap();
        let pc = Self(root);
        for dir in [r"AppData\Local", r"AppData\Roaming"] {
            fs::create_dir_all(pc.home().join(dir)).unwrap();
        }
        fs::copy(TOKUSA, pc.tokusa()).unwrap();
        fs::copy(fake_line(), pc.line()).unwrap();
        pc
    }
    /// Claude has been connected in the app for a minute.
    fn connected(name: &str) -> Self {
        let pc = Self::new(name);
        fs::create_dir_all(pc.settings().parent().unwrap()).unwrap();
        fs::write(pc.settings(), SETTINGS).unwrap();
        let file = pc.file();
        file.begin(now_ms() - 60_000);
        file.connect(now_ms()).unwrap();
        pc
    }
    fn home(&self) -> PathBuf {
        self.0.join("사용자 이름")
    }
    fn tokusa(&self) -> PathBuf {
        self.home().join("tokusa-statusline.exe")
    }
    fn line(&self) -> PathBuf {
        self.home().join("my line.exe")
    }
    fn folder(&self) -> PathBuf {
        self.home().join(r"AppData\Local\tokusa")
    }
    fn settings(&self) -> PathBuf {
        self.home().join(r"AppData\Roaming\tokusa\settings.json")
    }
    fn file(&self) -> LimitsFile {
        LimitsFile::new(self.folder())
    }
    fn command(&self, program: impl AsRef<OsStr>, script: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(self.home())
            .env("USERPROFILE", self.home())
            .env("LOCALAPPDATA", self.home().join(r"AppData\Local"))
            .env("APPDATA", self.home().join(r"AppData\Roaming"))
            .env("FAKE_STATUSLINE", script);
        command
    }
    fn wrapped(&self, kind: &str, program: &Path, args: &[&str], script: &str) -> Command {
        let mut command = self.command(self.tokusa(), script);
        command.arg(kind).arg(program).arg("--").args(args);
        command
    }
    /// Alone and through tokusa. Everything that can be seen from outside must be the same.
    #[track_caller]
    fn same(&self, args: &[&str], script: &str, input: &[u8]) -> Output {
        let mut alone = self.command(self.line(), script);
        let alone = run(alone.args(args), input);
        let mut wrapped = self.wrapped("--wrap-exe", &self.line(), args, script);
        let wrapped = run(&mut wrapped, input);
        assert_same(&alone, &wrapped, script);
        wrapped
    }
    fn stored(&self) -> Option<f64> {
        Some(self.file().read().ok()??.five_hour?.used_pct)
    }
    fn assert_no_mark(&self) {
        let mut folders = vec![self.0.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                assert!(!path.to_str().unwrap().contains("MARK"), "{path:?}");
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension() != Some(OsStr::new("exe")) {
                    assert!(!has_mark(&fs::read(&path).unwrap()), "{path:?}");
                }
            }
        }
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        // A program that has just ended may still be held for a moment.
        for _ in 0..50 {
            if fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn fake_line() -> PathBuf {
    let tests = std::env::current_exe().unwrap();
    let exe = tests
        .ancestors()
        .map(|dir| dir.join(r"examples\fake-statusline.exe"))
        .find(|exe| exe.exists());
    exe.expect("build it with `cargo build --example fake-statusline`; `cargo test` with a name filter does not")
}

fn has_mark(bytes: &[u8]) -> bool {
    bytes.windows(4).any(|w| w == b"MARK")
}

fn input(used: f64) -> Vec<u8> {
    let resets_at = now_ms() / 1000 + 3600;
    let text = serde_json::json!({
        "session_id": "MARK", "cwd": "C:\\MARK\\한글", "transcript_path": "MARK",
        "model": { "display_name": "MARK" }, "MARK": ["MARK"],
        "rate_limits": {
            "five_hour": { "used_percentage": used, "resets_at": resets_at, "MARK": "MARK" },
            "seven_day": { "used_percentage": 50, "resets_at": resets_at + 1 },
            "spend_limit": { "used_percentage": 99, "resets_at": resets_at, "name": "MARK" }
        }
    });
    text.to_string().into_bytes()
}

fn run(command: &mut Command, input: &[u8]) -> Output {
    let pipes = command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = pipes.stderr(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    // The other side may end without reading everything.
    let writing = std::thread::spawn(move || drop(stdin.write_all(&input)));
    let output = child.wait_with_output().unwrap();
    writing.join().unwrap();
    output
}

#[track_caller]
fn assert_same(alone: &Output, wrapped: &Output, what: &str) {
    assert_eq!(alone.status.code(), wrapped.status.code(), "{what}");
    let text = String::from_utf8_lossy;
    assert!(
        alone.stdout == wrapped.stdout,
        "{what}: {:.300} / {:.300}",
        text(&alone.stdout),
        text(&wrapped.stdout)
    );
    assert!(
        alone.stderr == wrapped.stderr,
        "{what}: {:.300} / {:.300}",
        text(&alone.stderr),
        text(&wrapped.stderr)
    );
}

/// Whether the program with this number ends within `ms`.
fn ends(pid: u32, ms: u32) -> bool {
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            return true;
        }
        let ended = WaitForSingleObject(process, ms) == 0;
        CloseHandle(process);
        ended
    }
}

fn wait_for_pid(file: &Path) -> u32 {
    let give_up = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = fs::read_to_string(file).ok().and_then(|p| p.parse().ok()) {
            return pid;
        }
        assert!(Instant::now() < give_up);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn alone_it_prints_the_limits_and_records_them() {
    let pc = Pc::new("alone");
    let line = |input: &[u8]| {
        let output = run(&mut pc.command(pc.tokusa(), ""), input);
        assert_eq!((output.status.code(), output.stderr.len()), (Some(0), 0));
        String::from_utf8(output.stdout).unwrap()
    };
    // Not connected: it shows the numbers and leaves nothing behind.
    assert_eq!(line(&input(23.5)), "5h 24% · 7d 50%\n");
    assert!(!pc.folder().exists());

    fs::create_dir_all(pc.settings().parent().unwrap()).unwrap();
    fs::write(pc.settings(), SETTINGS).unwrap();
    pc.file().connect(now_ms() - 1000).unwrap();
    assert_eq!(line(&input(23.5)), "5h 24% · 7d 50%\n");
    assert_eq!(pc.stored(), Some(23.5));
    let too_long = [input(80.0), vec![b' '; MAX_INPUT]].concat();
    for nothing in [&b""[..], b"{", b"{}", b"MARK", &too_long] {
        assert_eq!(line(nothing), "—\n");
        assert_eq!(pc.stored(), Some(23.5));
    }
    // Recording fails: the line is there all the same.
    let held = OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(pc.folder().join("claude-limits.json"))
        .unwrap();
    assert_eq!(line(&input(60.0)), "5h 60% · 7d 50%\n");
    drop(held);
    assert_eq!(pc.stored(), Some(23.5));
    pc.assert_no_mark();
}

#[test]
fn input_that_is_not_utf8_is_passed_on_but_not_read() {
    let pc = Pc::connected("not-utf8");
    record_with(&pc, 23.5);
    let bad = |bytes: &[u8]| {
        let mut input = input(80.0);
        // In a text that nobody needs. The parser alone would skip over it.
        let field = br#""session_id":""#;
        let at = input.windows(field.len()).position(|w| w == field).unwrap() + field.len();
        input.splice(at..at, bytes.iter().copied());
        input
    };
    for bytes in [&b"\xff"[..], b"\xc0\xaf", b"\xed\xa0\x80", b"\xed\x95"] {
        let input = bad(bytes);
        let alone = run(&mut pc.command(pc.tokusa(), ""), &input);
        assert_eq!(
            (alone.status.code(), &alone.stdout[..]),
            (Some(0), "—\n".as_bytes())
        );
        assert!(pc.same(&[], "echo", &input).stdout == input);
        assert_eq!(pc.stored(), Some(23.5));
    }
    // Text of any language is fine.
    let output = run(&mut pc.command(pc.tokusa(), ""), &bad("한글".as_bytes()));
    assert_eq!(output.stdout, "5h 80% · 7d 50%\n".as_bytes());
    assert_eq!(pc.stored(), Some(80.0));
}

fn record_with(pc: &Pc, used: f64) {
    run(&mut pc.command(pc.tokusa(), ""), &input(used));
    assert_eq!(pc.stored(), Some(used));
}

#[test]
fn a_status_line_behaves_as_without_tokusa() {
    let pc = Pc::connected("same");
    let normal = input(10.0);
    let long = [input(20.0), vec![b' '; 3 * 1024 * 1024]].concat();
    let binary: Vec<u8> = (0..=255).cycle().take(70_000).collect();
    // Everything arrives, byte by byte.
    for input in [&normal, &long, &binary, &Vec::new()] {
        assert!(pc.same(&[], "echo", input).stdout == *input);
    }
    // On a busy computer, 20 ms after the end of the command may not be enough to record.
    pc.same(&[], "echo;sleep 200", &normal);
    assert_eq!(pc.stored(), Some(10.0));

    let colors = "1b5b33316d00ff0d0a0a0d1b5b306d";
    for script in [
        // Colours, line ends of both kinds, bytes that are no text, no line end at the end.
        format!("echo;out {colors};err {colors}"),
        format!("out {colors};sleep 50;err 41;out 42;echo"),
        "exit 0".into(),
        "echo;out 41;err 42;exit 7".into(),
        "echo;exit 3221225477".into(),
        "exit 4294967295".into(),
        // Its own codes 2, 124 and 126 are not changed either.
        "exit 2".into(),
        "out 41;exit 124".into(),
        "exit 126".into(),
    ] {
        pc.same(&[], &script, &normal);
    }
    // It reads nothing, or only the beginning.
    for script in ["out 41;exit 3", "read 10;out 41"] {
        pc.same(&[], script, &long);
    }
}

#[test]
fn arguments_folder_and_variables_arrive_unchanged() {
    let pc = Pc::connected("arguments");
    let args = [
        "",
        " ",
        "a b",
        "한글 이름",
        r#"say "hi""#,
        r"C:\end\",
        r"C:\two words\",
        r#"\\"x\"#,
        "--",
        "--wrap-exe",
        "%PATH%",
        "a&b|c>d<e^f!g",
        "*",
        "tab\tline\n",
    ];
    let output = pc.same(&args, "args", b"");
    let lines = String::from_utf8(output.stdout).unwrap();
    assert_eq!(lines.lines().count(), args.len());

    let lines = |mut command: Command| {
        let output = run(&mut command, b"").stdout;
        let text = String::from_utf8(output).unwrap();
        text.lines().map(str::to_string).collect::<Vec<_>>()
    };
    let alone = lines(pc.command(pc.line(), "place"));
    let mut wrapped = lines(pc.wrapped("--wrap-exe", &pc.line(), &[], "place"));
    let before = wrapped.len();
    wrapped.retain(|line| !line.contains("TOKUSA_STATUSLINE_WRAPPED"));
    assert_eq!(before - wrapped.len(), 1);
    // The environment is not printed if this fails.
    assert!(wrapped == alone, "folder or variables differ");
}

#[test]
fn batch_files_behave_as_without_tokusa() {
    let pc = Pc::connected("cmd");
    let folder = pc.home().join("my (lines)");
    fs::create_dir(&folder).unwrap();
    let batch = folder.join("줄 one.cmd");
    let text = "@\"%~dp0..\\my line.exe\" %*\r\n@exit /b %errorlevel%\r\n";
    fs::write(&batch, text).unwrap();
    let args = ["a b", "한글", "", "x=1;2,3", r"C:\dir", "(c)", "'", "@"];
    let text = input(30.0);
    for script in ["args;echo;sleep 200;exit 7", "echo;err 41"] {
        let alone = run(pc.command(&batch, script).args(args), &text);
        let mut wrapped = pc.wrapped("--wrap-cmd", &batch, &args, script);
        let wrapped = run(&mut wrapped, &text);
        assert_same(&alone, &wrapped, script);
        assert!(!wrapped.stdout.is_empty());
    }
    assert_eq!(pc.stored(), Some(30.0));
    // What `cmd.exe` would take for something else is refused and not run.
    for bad in ["%PATH%", "a&b", "\"", "a|b", "a>b", "^", "!x!", "a\nb"] {
        let mut wrapped = pc.wrapped("--wrap-cmd", &batch, &[bad], "out 41");
        let output = run(&mut wrapped, b"");
        assert_eq!((output.status.code(), output.stdout.len()), (Some(2), 0));
    }
}

/// Git Bash is what Claude Code prefers, PowerShell what it takes without it.
#[test]
fn both_shells_of_claude_code_can_call_it() {
    let pc = Pc::connected("shells");
    let slashes = |path: PathBuf| path.to_str().unwrap().replace('\\', "/");
    let (tokusa, line) = (slashes(pc.tokusa()), slashes(pc.line()));
    let (bash, shell) = (slashes(BASH.into()), slashes(POWERSHELL.into()));
    let sh = pc.home().join("status line.sh");
    let text = "input=$(cat)\nprintf '\\033[32m%s\\n' \"${#input}\"\nexit 3\n";
    fs::write(&sh, text).unwrap();
    let ps1 = pc.home().join("status line.ps1");
    let text = "$text = [Console]::In.ReadToEnd(); Write-Host $text.Length; exit 4\r\n";
    fs::write(&ps1, text).unwrap();
    let (sh, ps1) = (slashes(sh), slashes(ps1));
    let file = "-NoProfile -ExecutionPolicy Bypass -File";

    let (in_40, in_41) = (input(40.0), input(41.0));
    let in_bash = |command: &str| {
        let mut call = pc.command(BASH, "args;echo;sleep 200;exit 7");
        run(call.args(["-c", command]), &in_40)
    };
    let in_powershell = |command: &str| {
        let mut call = pc.command(POWERSHELL, "args;echo;sleep 200;exit 7");
        let command = format!("& {command}; exit $LASTEXITCODE");
        call.args(["-NoProfile", "-NonInteractive", "-Command", &command]);
        run(&mut call, &in_41)
    };
    for (program, args) in [
        (&line, "'a b' 한글".to_string()),
        (&bash, format!("'{sh}'")),
        (&shell, format!("{file} '{ps1}'")),
    ] {
        let alone = format!("'{program}' {args}");
        let wrapped = format!("'{tokusa}' --wrap-exe '{program}' -- {args}");
        for call in [&in_bash as &dyn Fn(&str) -> Output, &in_powershell] {
            let first = call(&alone);
            assert!(!first.stdout.is_empty(), "{alone}");
            assert!(first.status.code() > Some(2), "{alone}");
            assert_same(&first, &call(&wrapped), &wrapped);
        }
    }
    // A batch file is called by name alone, and with the examples of the README through tokusa.
    let cmd = pc.home().join("my line.cmd");
    fs::write(&cmd, "@echo off\r\necho [%~1]\r\nexit /b 5\r\n").unwrap();
    let cmd = slashes(cmd);
    for (kind, program, args) in [("exe", &line, "--compact"), ("cmd", &cmd, "compact")] {
        let wrapped = format!("'{tokusa}' --wrap-{kind} '{program}' -- {args}");
        for call in [&in_bash as &dyn Fn(&str) -> Output, &in_powershell] {
            let first = call(&format!("'{program}' {args}"));
            let ran = !first.stdout.is_empty() && first.status.code() > Some(2);
            assert!(ran, "{args}");
            assert_same(&first, &call(&wrapped), &wrapped);
        }
    }
    assert_eq!(pc.stored(), Some(41.0));
    let alone = in_bash(&format!("'{tokusa}'"));
    assert_eq!(alone.stdout, "5h 40% · 7d 50%\n".as_bytes());
    let alone = in_powershell(&format!("'{tokusa}'"));
    assert_eq!(alone.stdout, "5h 41% · 7d 50%\n".as_bytes());
}

#[test]
fn trouble_on_the_side_of_tokusa_is_not_noticed() {
    let pc = Pc::connected("trouble");
    // On a busy computer, 20 ms after the end of the command may not be enough to record.
    let script = "echo;err 41;sleep 200;exit 7";
    let json = pc.folder().join("claude-limits.json");
    for bad in [&b"MARK"[..], b"{", b"", br#"{"rate_limits":"MARK"}"#] {
        pc.same(&[], script, bad);
    }
    assert_eq!(pc.stored(), None);

    let lock = OpenOptions::new()
        .write(true)
        .open(pc.folder().join("claude-limits.lock"))
        .unwrap();
    lock.lock().unwrap();
    pc.same(&[], script, &input(50.0));
    drop(lock);
    assert_eq!(pc.stored(), None);

    let held = OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&json)
        .unwrap();
    pc.same(&[], script, &input(50.0));
    drop(held);
    assert_eq!(pc.stored(), None);

    fs::write(&json, "MARK").unwrap();
    pc.same(&[], script, &input(51.0));
    assert_eq!(pc.stored(), Some(51.0), "a damaged file is replaced");
    fs::remove_file(&json).unwrap();
    pc.same(&[], script, &input(52.0));
    assert!(!json.exists(), "not connected");
}

#[test]
fn nothing_is_recorded_while_the_settings_cannot_be_trusted() {
    let pc = Pc::connected("states");
    let folder = pc.settings().parent().unwrap().to_path_buf();
    let icacls = |args: [&str; 2]| {
        let done = Command::new("icacls").arg(&folder).args(args).output();
        assert!(done.unwrap().status.success());
    };
    let files = || {
        let entries = fs::read_dir(pc.folder()).unwrap();
        let mut files: Vec<_> = entries
            .map(|entry| entry.unwrap().path())
            .map(|path| (fs::read(&path).unwrap(), path))
            .collect();
        files.sort();
        files
    };
    let record = |used: f64| {
        let output = run(&mut pc.command(pc.tokusa(), ""), &input(used));
        let text = format!("5h {used}% · 7d 50%\n");
        assert_eq!(output.stdout, text.as_bytes(), "it is still printed");
        pc.same(&["a b"], "echo;err 41;sleep 200;exit 7", &input(used));
    };
    record(20.0);
    assert_eq!(pc.stored(), Some(20.0));
    let newer = r#"{"schemaVersion":2,"enabledServices":{"claude":true}}"#;
    for state in ["corrupt", "unsupported", "unreadable", "unavailable"] {
        let before = files();
        match state {
            "corrupt" => fs::write(pc.settings(), "{").unwrap(),
            "unsupported" => fs::write(pc.settings(), newer).unwrap(),
            "unreadable" => {
                fs::remove_file(pc.settings()).unwrap();
                fs::create_dir(pc.settings()).unwrap();
            }
            _ => icacls(["/deny", "*S-1-1-0:(WD)"]),
        }
        record(30.0);
        assert!(files() == before, "{state}");
        match state {
            "unreadable" => fs::remove_dir(pc.settings()).unwrap(),
            "unavailable" => icacls(["/remove:d", "*S-1-1-0"]),
            _ => {}
        }
        fs::write(pc.settings(), SETTINGS).unwrap();
    }
    record(40.0);
    assert_eq!(pc.stored(), Some(40.0));
}

#[test]
fn nothing_but_numbers_is_left_behind() {
    let pc = Pc::connected("marks");
    let script = "read 5;sleep 200;out 41;err 42";
    let mut wrapped = pc.wrapped("--wrap-exe", &pc.line(), &[], script);
    let output = run(&mut wrapped, &input(33.0));
    assert_eq!((output.stdout, output.stderr), (b"A".into(), b"B".into()));
    assert_eq!(pc.stored(), Some(33.0));
    let output = run(&mut pc.command(pc.tokusa(), ""), &input(34.0));
    assert!(!has_mark(&output.stdout) && output.stderr.is_empty());
    let mut names: Vec<_> = fs::read_dir(pc.folder())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["claude-limits.json", "claude-limits.lock"]);
    let text = fs::read(pc.folder().join("claude-limits.json")).unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&text).unwrap();
    let values = stored.as_object().unwrap();
    assert!(values.len() == 6 && values.values().all(|value| value.is_number()));
    pc.assert_no_mark();
}

#[test]
fn a_command_that_leads_back_or_nowhere_is_not_run() {
    let pc = Pc::connected("refused");
    let link = pc.home().join("other name.exe");
    fs::hard_link(pc.tokusa(), &link).unwrap();
    let batch = pc.home().join("again.cmd");
    let text = "@\"%~dp0tokusa-statusline.exe\" %*\r\n@exit /b %errorlevel%\r\n";
    fs::write(&batch, text).unwrap();
    let not_a_program = pc.home().join("text.exe");
    fs::write(&not_a_program, "MARK").unwrap();
    let exe = "--wrap-exe";
    let line = pc.line();
    let line = line.to_str().unwrap();
    for (kind, program, code) in [
        (exe, pc.tokusa().to_str().unwrap(), 2),
        (exe, link.to_str().unwrap(), 2),
        (exe, "my line.exe", 2),
        (exe, &format!(r"\\localhost\{}", line.replace(':', "$")), 2),
        (exe, &format!(r"\\?\{line}"), 2),
        (exe, batch.to_str().unwrap(), 2),
        ("--wrap-cmd", line, 2),
        ("--wrap", line, 2),
        (exe, &format!("{line}x.exe"), 126),
        (exe, not_a_program.to_str().unwrap(), 126),
    ] {
        let mut wrapped = pc.wrapped(kind, Path::new(program), &[], "out 41");
        let output = run(&mut wrapped, &input(1.0));
        assert_eq!(output.status.code(), Some(code), "{kind} {program}");
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    }
    // Another copy, or a batch file in between: the second call finds the mark and stops.
    let copy = pc.home().join("copy.exe");
    fs::copy(TOKUSA, &copy).unwrap();
    for (kind, program) in [(exe, &copy), ("--wrap-cmd", &batch)] {
        let mut wrapped = pc.wrapped(kind, program, &[exe, line], "out 41");
        let output = run(&mut wrapped, &input(2.0));
        assert_eq!(output.status.code(), Some(2), "{kind}");
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    }
    for args in [vec![exe], vec!["--help"], vec![exe, line, "x"], vec![""]] {
        let output = run(pc.command(pc.tokusa(), "out 41").args(&args), b"");
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    }
}

#[test]
fn five_seconds_are_the_limit() {
    let pc = Pc::connected("slow");
    let pid = pc.home().join("pid");
    let script = format!("out 41;leave {};sleep 60000", pid.display());
    let mut wrapped = pc.wrapped("--wrap-exe", &pc.line(), &[], &script);
    let started = Instant::now();
    // Starting a new file may take Windows a while. That is not part of the five seconds.
    let (output, left, runs) = std::thread::scope(|scope| {
        let output = scope.spawn(|| run(&mut wrapped, &input(3.0)));
        let left = wait_for_pid(&pid);
        let runs = Instant::now();
        (output.join().unwrap(), left, runs.elapsed())
    });
    assert_eq!(output.status.code(), Some(124));
    assert_eq!(output.stdout, b"A");
    assert!(started.elapsed() >= Duration::from_secs(5));
    assert!(runs < Duration::from_secs(6), "{runs:?}");
    // It would sleep for a minute. Windows may need a moment to finish what was ended.
    assert!(ends(left, 2000), "with all it has started");
}

#[test]
fn being_cancelled_ends_everything_and_an_open_input_holds_nothing_up() {
    let pc = Pc::connected("cancel");
    let pid = pc.home().join("pid");
    let script = format!("leave {};sleep 60000", pid.display());
    let mut command = pc.wrapped("--wrap-exe", &pc.line(), &[], &script);
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    let left = wait_for_pid(&pid);
    assert!(!ends(left, 0));
    // What Claude Code does when the next update comes.
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(ends(left, 5000));

    // The command ends although nobody closes its input, and so does tokusa.
    let mut command = pc.wrapped("--wrap-exe", &pc.line(), &[], "read 1;exit 9");
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    let mut open = child.stdin.take().unwrap();
    open.write_all(b"{").unwrap();
    let started = Instant::now();
    assert_eq!(child.wait().unwrap().code(), Some(9));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn what_the_command_leaves_running_stays() {
    let pc = Pc::connected("background");
    let pid = pc.home().join("pid");
    let script = format!("echo;leave {}", pid.display());
    let mut wrapped = pc.wrapped("--wrap-exe", &pc.line(), &[], &script);
    let output = run(&mut wrapped, b"x");
    let left = wait_for_pid(&pid);
    let gone = ends(left, 300);
    unsafe {
        let process = OpenProcess(PROCESS_TERMINATE, 0, left);
        TerminateProcess(process, 0);
        CloseHandle(process);
    }
    assert!(ends(left, 5000));
    assert!(!gone);
    assert_eq!(
        (output.status.code(), output.stdout),
        (Some(0), b"x".into())
    );
}

#[test]
fn it_works_where_no_job_can_be_made() {
    let pc = Pc::connected("closed-job");
    let mut command = pc.command(pc.line(), "closed-job");
    command.arg(pc.tokusa()).arg("--wrap-exe").arg(pc.line());
    let text = input(12.0);
    let output = run(&mut command, &text);
    assert_eq!(output.status.code(), Some(7));
    assert!(output.stdout == text && output.stderr.is_empty());
    assert_eq!(pc.stored(), Some(12.0));
}

/// Prints how long the calls take. Run it alone, with `--release` and `--ignored --nocapture`.
#[test]
#[ignore = "measures, does not check"]
fn latency() {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let pc = Pc::connected("latency");
    let one = |mut command: Command, used: f64| {
        let mut input = input(used);
        input.resize(4096, b' ');
        let started = Instant::now();
        let output = run(command.creation_flags(CREATE_NO_WINDOW), &input);
        assert!(output.status.success());
        started.elapsed().as_secs_f64() * 1000.0
    };
    let first = one(pc.command(pc.tokusa(), ""), 0.0);
    println!("first call of a file just copied: {first:.1} ms");
    let lock = OpenOptions::new()
        .write(true)
        .open(pc.folder().join("claude-limits.lock"))
        .unwrap();
    // Other values the second time, so that an old one is not taken for a new one.
    for (state, offset) in [("", 0.0), (", lock taken", 0.1)] {
        if !state.is_empty() {
            lock.lock().unwrap();
        }
        let mut times = [const { Vec::new() }; 4];
        let mut missed = 0;
        for i in 1..=100 {
            let used = f64::from(i) / 2.0 + offset;
            let alone = one(pc.command(pc.tokusa(), ""), used);
            let direct = one(pc.command(pc.line(), "echo"), used);
            let wrapped = pc.wrapped("--wrap-exe", &pc.line(), &[], "echo");
            let wrapped = one(wrapped, used + 0.25);
            for (list, time) in times
                .iter_mut()
                .zip([alone, direct, wrapped, wrapped - direct])
            {
                list.push(time);
            }
            // A value that is not written in time is dropped, and the next one counts.
            missed += usize::from(pc.stored() != Some(used + 0.25));
        }
        println!("not recorded through tokusa{state}: {missed} of 100");
        let names = [
            "standalone",
            "original line alone",
            "original line through tokusa",
            "added by tokusa",
        ];
        for (name, mut times) in names.iter().zip(times) {
            times.sort_by(f64::total_cmp);
            let (median, p95, max) = (times[49], times[94], times[99]);
            println!("{name}{state}: median {median:.1}, p95 {p95:.1}, max {max:.1} ms (n=100)");
        }
    }
}
