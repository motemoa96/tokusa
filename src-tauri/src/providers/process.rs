//! Finds the CLI the user installed, checks it again right before every start, and runs it with a
//! short list of environment variables. No path, variable or output of a CLI leaves this module.

use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, FILE_EXECUTE, VS_FIXEDFILEINFO,
};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemDirectoryW, GetWindowsDirectoryW, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};

use super::held::{Held, Place};
use super::job::{execute, is_empty, Event, Events, Launch};
use super::timing::{Ending, Gate, Run, Watch};
use super::{antigravity, claude, codex};
use crate::cli_paths::{
    self, is_local_exe, CliKind, CliLocation, CliPathsError, Damaged, KnownLocation,
};
use crate::diagnostics::Track;
use crate::models::{now_ms, FetchError, Observation};
use tokusa_lib::local_paths::{compare, is_real_dir, on_local_drive, plain_path};

const COMMON_ENV: [&str; 21] = [
    "SystemRoot",
    "WINDIR",
    "SystemDrive",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];
const CODEX_ENV: [&str; 2] = ["CODEX_HOME", "CODEX_CA_CERTIFICATE"];
/// What the user may have set for Claude Code, and what goes along to it as it is.
const CLAUDE_ENV: [&str; 3] = [CLAUDE_HOME, "DISABLE_TELEMETRY", "DO_NOT_TRACK"];
const CLAUDE_HOME: &str = "CLAUDE_CONFIG_DIR";
/// With any value, also 0 or false, Claude Code does not ask for the limits. This is a choice of
/// the user, so nothing is run then. https://code.claude.com/docs/en/env-vars.md
const CLAUDE_QUIET: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
/// Only for the process that tokusa starts, like the one for Antigravity.
const CLAUDE_FIXED: [(&str, &str); 4] = [
    ("DISABLE_AUTOUPDATER", "1"),
    ("DISABLE_ERROR_REPORTING", "1"),
    ("CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL", "1"),
    ("CLAUDE_CODE_SKIP_PROMPT_HISTORY", "1"),
];
/// The version whose answer was checked. An older one could take the command for a question.
const CLAUDE_FROM: [u16; 4] = [2, 1, 358, 0];
/// Only for the process that tokusa starts: the user's own environment stays as it is.
/// https://antigravity.google/docs/cli/troubleshooting/
const NO_AGY_UPDATE: (&str, &str) = ("AGY_CLI_DISABLE_AUTO_UPDATE", "true");

/// The environment of a CLI. No `Debug`: proxy variables can hold a password.
pub struct ChildEnv(Vec<(&'static str, OsString)>);

impl ChildEnv {
    /// The form CreateProcessW expects: sorted by name, every entry and the whole ended by zero.
    pub fn block(&self) -> Vec<u16> {
        let mut sorted: Vec<_> = self.0.iter().collect();
        sorted.sort_by_key(|(name, _)| name.to_ascii_uppercase());
        let mut block = Vec::new();
        for (name, value) in sorted {
            block.extend(
                name.encode_utf16()
                    .chain(Some(u16::from(b'=')))
                    .chain(value.encode_wide()),
            );
            block.push(0);
        }
        block.push(0);
        block
    }
}

/// Why the user's connection has no location to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectError {
    /// Nothing was found, or it cannot be used.
    NotFound(FetchError),
    /// Something was found, but it could not be remembered.
    NotSaved,
}

/// What the webview learns about a choice: whether it worked, and the kind of installation.
#[derive(Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChoiceResult {
    ok: bool,
    installation: Option<&'static str>,
    /// Why not, as one of the fixed codes.
    notice: Option<&'static str>,
}

impl ChoiceResult {
    pub fn is_ok(&self) -> bool {
        self.ok
    }

    pub fn failed(error: FetchError) -> Self {
        Self {
            notice: error.code(),
            ..Self::default()
        }
    }

    /// The program is fine, but it could not be remembered.
    pub fn unsaved() -> Self {
        Self {
            notice: Some("notSaved"),
            ..Self::default()
        }
    }

    /// It works like any other, but nobody has checked this version.
    pub fn with_newer_version(mut self) -> Self {
        self.notice = Some("newerVersion");
        self
    }

    /// The service itself is on now; the kind of installation is not known here.
    pub fn connected() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }
}

/// Where things are on this PC. A field is None if Windows did not say.
pub struct Places {
    local: Option<PathBuf>,
    roaming: Option<PathBuf>,
    home: Option<PathBuf>,
    cli_paths: Option<PathBuf>,
    /// Only the variables that a CLI may get.
    env: Vec<(&'static str, OsString)>,
    /// Processor type of Windows itself, not of this program.
    machine: u16,
    /// The program of each CLI that passed every check, but that Windows did not start.
    refused: Mutex<[Option<(Place, FetchError)>; 3]>,
    watch: Watch,
    #[cfg(test)]
    searches: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    hook: tests::Hook,
}

/// All that a run needs, checked and held.
struct Ready {
    saved: CliLocation,
    env: ChildEnv,
    dir: Held,
    exe: Held,
}

/// Asks for the listed variables one by one. The others are never read.
fn listed_env(read: impl Fn(&str) -> Option<OsString>) -> Vec<(&'static str, OsString)> {
    let names = COMMON_ENV
        .into_iter()
        .chain(CODEX_ENV)
        .chain(CLAUDE_ENV)
        .chain([CLAUDE_QUIET]);
    names.filter_map(|name| Some((name, read(name)?))).collect()
}

impl Places {
    pub fn system() -> Self {
        // Tests must never reach the CLIs that are really installed.
        if cfg!(test) {
            panic!("tests bring their own places");
        }
        let (mut process, mut machine) = (0, 0);
        if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut machine) } == 0 {
            machine = 0;
        }
        let absolute = |dir: Option<PathBuf>| dir.filter(|d| d.is_absolute());
        Self {
            local: absolute(dirs::data_local_dir()),
            roaming: absolute(dirs::data_dir()),
            home: absolute(dirs::home_dir()),
            cli_paths: cli_paths::default_cli_paths_path(),
            env: listed_env(|name| std::env::var_os(name)),
            machine,
            refused: Mutex::default(),
            watch: Watch::default(),
            #[cfg(test)]
            searches: Default::default(),
            #[cfg(test)]
            hook: Default::default(),
        }
    }

    /// What the time of a run is measured with.
    pub fn now(&self) -> Instant {
        self.watch.now()
    }

    fn var(&self, name: &str) -> Option<&OsStr> {
        let (_, value) = self.env.iter().find(|(n, _)| *n == name)?;
        Some(value.as_os_str()).filter(|v| !v.is_empty())
    }

    /// Whether Claude Code may be run in this environment at all. A folder that was set but cannot
    /// be used, or that is empty, is an error: the default would be another account.
    fn check_claude_env(&self) -> Result<(), FetchError> {
        if self.var(CLAUDE_QUIET).is_some() {
            return Err(FetchError::TrafficRestricted);
        }
        let set = self.env.iter().find(|(name, _)| *name == CLAUDE_HOME);
        let usable = set.is_none_or(|(_, folder)| {
            // A separator at the end makes it no other folder.
            let folder: PathBuf = Path::new(folder).components().collect();
            is_real_dir(&folder)
        });
        usable
            .then_some(())
            .ok_or(FetchError::EnvironmentUnsupported)
    }

    /// Everything that has to be fine before this CLI can be run.
    fn prepare(&self, kind: CliKind) -> Result<Ready, FetchError> {
        if kind == CliKind::Claude {
            // Before anything else: this holds wherever the CLI is.
            self.check_claude_env()?;
        }
        let saved = self.saved(kind)?.ok_or(FetchError::PathChanged)?;
        let env = self.child_env(kind)?;
        let dir = self.work_dir()?;
        let exe = self.resolve_cli(kind, &saved)?;
        Ok(Ready {
            saved,
            env,
            dir,
            exe,
        })
    }

    /// Why a CLI could not be run now, without running it: exactly what a run would find before its
    /// start, and what the last one has met there. `located` if there should be a location for it.
    pub fn obstacle(&self, kind: CliKind, located: bool) -> Option<FetchError> {
        if !located {
            let rest = self.child_env(kind).and_then(|_| self.work_dir());
            return rest.err();
        }
        match self.prepare(kind) {
            Ok(ready) => {
                let mut refused = self.refused.lock().unwrap();
                let known = &mut refused[kind as usize];
                // Another file is there now, which nobody has tried yet.
                known.take_if(|(exe, _)| !exe.is_same_file(ready.exe.place()));
                known.as_ref().map(|(_, error)| *error)
            }
            Err(error) => Some(error),
        }
    }

    /// The CLI did not start. If no check can see why, that holds until another file is there or
    /// the user has settled its place again. Of a request that is void by then, nothing is kept.
    fn remember_refusal(&self, kind: CliKind, exe: &Held, error: FetchError, gate: &Gate) {
        let unseen = matches!(
            error,
            FetchError::PathChanged | FetchError::EnvironmentUnsupported
        ) && self.obstacle(kind, true).is_none();
        let mut refused = self.refused.lock().unwrap();
        if unseen && !gate.is_void() {
            refused[kind as usize] = Some((exe.place().clone(), error));
        }
    }

    /// Whether the Claude Code that would run is newer than the one that was checked.
    pub fn has_newer_claude(&self) -> bool {
        let saved = self.saved(CliKind::Claude).ok().flatten();
        let exe = saved.and_then(|saved| self.resolve_any(CliKind::Claude, &saved).ok());
        exe.is_some_and(|exe| file_version(exe.path()) > Some(CLAUDE_FROM))
    }

    /// A home that was set but cannot be used is an error. The default would be another account.
    fn codex_home(&self) -> Result<PathBuf, FetchError> {
        match self.var("CODEX_HOME").map(PathBuf::from) {
            Some(set) if set.is_absolute() && set.is_dir() => Ok(set),
            Some(_) => Err(FetchError::EnvironmentUnsupported),
            None => Ok(self
                .home
                .as_ref()
                .ok_or(FetchError::EnvironmentUnsupported)?
                .join(".codex")),
        }
    }

    /// The exact file, and the folders (below a base) its real target may be in.
    fn known(
        &self,
        location: KnownLocation,
    ) -> Result<(PathBuf, Vec<(PathBuf, PathBuf)>), FetchError> {
        let local = || self.local.clone().ok_or(FetchError::EnvironmentUnsupported);
        let npm = |inner: PathBuf| {
            let base = self
                .roaming
                .clone()
                .ok_or(FetchError::EnvironmentUnsupported)?;
            let package = PathBuf::from(r"npm\node_modules\@openai\codex");
            Ok((base.join(&package).join(inner), vec![(base, package)]))
        };
        let (arch, target) = match self.machine {
            IMAGE_FILE_MACHINE_AMD64 => ("x64", "x86_64-pc-windows-msvc"),
            IMAGE_FILE_MACHINE_ARM64 => ("arm64", "aarch64-pc-windows-msvc"),
            _ => return Err(FetchError::EnvironmentUnsupported),
        };
        let vendor = PathBuf::from(format!(r"vendor\{target}\bin\codex.exe"));
        match location {
            KnownLocation::CodexStandalone => {
                let own = PathBuf::from(r"Programs\OpenAI\Codex\bin");
                // The official installer links the folder to its packages in the Codex home. That
                // is where the link may lead, not another place to search.
                let packages = (self.codex_home()?, PathBuf::from(r"packages\standalone"));
                Ok((
                    local()?.join(&own).join("codex.exe"),
                    vec![(local()?, own), packages],
                ))
            }
            KnownLocation::CodexNpm => {
                npm(PathBuf::from(format!(r"node_modules\@openai\codex-win32-{arch}")).join(vendor))
            }
            KnownLocation::CodexNpmVendor => npm(vendor),
            KnownLocation::AgyLocal => {
                let own = PathBuf::from("agy");
                Ok((
                    local()?.join(&own).join(r"bin\agy.exe"),
                    vec![(local()?, own)],
                ))
            }
            KnownLocation::ClaudeNative => {
                let home = self
                    .home
                    .clone()
                    .ok_or(FetchError::EnvironmentUnsupported)?;
                let own = PathBuf::from(r".local\bin");
                Ok((home.join(&own).join("claude.exe"), vec![(home, own)]))
            }
        }
    }

    fn check_known(&self, kind: CliKind, location: KnownLocation) -> Result<Held, FetchError> {
        let (exe, roots) = self.known(location)?;
        let real = self.check(kind, &exe)?;
        let inside = roots.iter().any(|(base, below)| {
            let base = fs::canonicalize(base).ok().and_then(|b| plain_path(&b));
            base.is_some_and(|base| starts_with(real.path(), &base.join(below)))
        });
        inside.then_some(real).ok_or(FetchError::PathChanged)
    }

    /// Returns the real file behind `exe`. It stays what it is for as long as it is held.
    fn check(&self, kind: CliKind, exe: &Path) -> Result<Held, FetchError> {
        let local = |path: &Path| {
            path.to_str().is_some_and(|text| is_local_exe(kind, text)) && on_local_drive(path)
        };
        let gone = FetchError::PathChanged;
        if !local(exe) {
            return Err(gone);
        }
        let real = Held::program(exe).ok_or(gone)?;
        if !local(real.path()) || !real.file().metadata().is_ok_and(|m| m.is_file()) {
            return Err(gone);
        }
        match exe_machine(real.file()) {
            Some(machine) if machine == self.machine => Ok(real),
            Some(_) => Err(FetchError::EnvironmentUnsupported),
            None => Err(gone),
        }
    }

    /// Looks at the known locations in order. The first that exists decides; if it cannot be
    /// used, that is reported instead of quietly choosing another installation.
    fn discover_cli(&self, kind: CliKind) -> Result<CliLocation, FetchError> {
        #[cfg(test)]
        self.searches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let candidates: &[KnownLocation] = match kind {
            CliKind::Claude => &[KnownLocation::ClaudeNative],
            CliKind::Codex => &[
                KnownLocation::CodexStandalone,
                KnownLocation::CodexNpm,
                KnownLocation::CodexNpmVendor,
            ],
            CliKind::Antigravity => &[KnownLocation::AgyLocal],
        };
        for &location in candidates {
            let (exe, _) = self.known(location)?;
            match fs::symlink_metadata(&exe) {
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                _ => {
                    self.check_known(kind, location)?;
                    return Ok(CliLocation::Known(location));
                }
            }
        }
        Err(FetchError::MissingCli)
    }

    /// Checks the saved choice, right before it runs. Never looks anywhere else.
    fn resolve_cli(&self, kind: CliKind, saved: &CliLocation) -> Result<Held, FetchError> {
        let real = self.resolve_any(kind, saved)?;
        // Read from the file that is held, which nobody can replace meanwhile.
        if kind == CliKind::Claude {
            if file_version(real.path()) < Some(CLAUDE_FROM) {
                return Err(FetchError::Unsupported);
            }
            let allowed = fs::OpenOptions::new()
                .access_mode(FILE_EXECUTE)
                .open(real.path());
            if allowed.is_err_and(|e| e.kind() == ErrorKind::PermissionDenied) {
                return Err(FetchError::PathChanged);
            }
        }
        Ok(real)
    }

    /// Whether the saved location still leads to the very file that was run.
    fn is_still(&self, saved: &CliLocation, exe: &Held) -> bool {
        #[cfg(test)]
        if self.hook.swapped {
            return false;
        }
        let path = match saved {
            CliLocation::Known(location) => self.known(*location).ok().map(|(path, _)| path),
            CliLocation::Manual(path) => Some(path.clone()),
        };
        path.is_some_and(|path| exe.is_at(&path))
    }

    /// Without its version.
    fn resolve_any(&self, kind: CliKind, saved: &CliLocation) -> Result<Held, FetchError> {
        match saved {
            CliLocation::Known(location) => self.check_known(kind, *location),
            CliLocation::Manual(path) => {
                // What was approved is this very file, not whatever a link points to today.
                let real = self.check(kind, path)?;
                (compare(real.path(), path) == Ordering::Equal)
                    .then_some(real)
                    .ok_or(FetchError::PathChanged)
            }
        }
    }

    fn child_env(&self, kind: CliKind) -> Result<ChildEnv, FetchError> {
        let extra: &[&'static str] = match kind {
            CliKind::Claude => {
                self.check_claude_env()?;
                &CLAUDE_ENV
            }
            CliKind::Codex => {
                self.codex_home()?;
                &CODEX_ENV
            }
            CliKind::Antigravity => &[],
        };
        let mut env: Vec<_> = COMMON_ENV
            .iter()
            .chain(extra)
            .filter_map(|&name| Some((name, self.var(name)?.to_os_string())))
            .collect();
        env.push((
            "PATH",
            system_path().ok_or(FetchError::EnvironmentUnsupported)?,
        ));
        let fixed: &[_] = match kind {
            CliKind::Claude => &CLAUDE_FIXED,
            CliKind::Codex => &[],
            CliKind::Antigravity => &[NO_AGY_UPDATE],
        };
        env.extend(fixed.iter().map(|&(name, value)| (name, value.into())));
        Ok(ChildEnv(env))
    }

    /// An empty folder of our own, so that the CLI finds no project. Never cleaned up by force.
    fn work_dir(&self) -> Result<Held, FetchError> {
        let refused = FetchError::EnvironmentUnsupported;
        let ours = self.local.as_ref().ok_or(refused)?.join("tokusa");
        let dir = ours.join("cli-work");
        // The outer one first, so that nothing is made behind a link.
        for dir in [&ours, &dir] {
            if !matches!(fs::create_dir(dir), Err(e) if e.kind() != ErrorKind::AlreadyExists)
                && is_real_dir(dir)
            {
                continue;
            }
            return Err(refused);
        }
        // Judged once more now that it cannot be replaced any longer.
        let held = Held::folder(&dir).ok_or(refused)?;
        let same = is_real_dir(&dir) && held.is_at(&dir) && is_empty(&dir);
        same.then_some(held).ok_or(refused)
    }

    /// Called when the user connects a service. Always searches: whatever is left from an earlier
    /// connection is no choice for this one. `run` uses nothing but the saved choice.
    pub fn connect(&self, kind: CliKind, agreed: Option<&Damaged>) -> Result<(), ConnectError> {
        self.find(kind, agreed, || ()).map(|_| ())
    }

    fn find(
        &self,
        kind: CliKind,
        agreed: Option<&Damaged>,
        before_saving: impl FnOnce(),
    ) -> Result<CliLocation, ConnectError> {
        let found = self.discover_cli(kind).map_err(ConnectError::NotFound)?;
        before_saving();
        match self.save(kind, &found, agreed) {
            Ok(()) => Ok(found),
            Err(_) => Err(ConnectError::NotSaved),
        }
    }

    /// The saved locations, if they are so broken that the user has to agree to lose them.
    pub fn damaged(&self) -> Option<Damaged> {
        cli_paths::damaged(self.cli_paths.as_deref())
    }

    /// Fine if there was nothing to forget.
    pub fn forget(&self, kind: CliKind) -> Result<(), CliPathsError> {
        self.allow_again(kind);
        match cli_paths::clear(self.cli_paths.as_deref(), kind) {
            Err(CliPathsError::NoLocation) => Ok(()),
            result => result,
        }
    }

    /// Searches again. The present choice stays unless something else could be saved. `before_saving`
    /// runs only if there is something to save.
    pub fn reset(
        &self,
        kind: CliKind,
        agreed: Option<&Damaged>,
        before_saving: impl FnOnce(),
    ) -> Result<ChoiceResult, ConnectError> {
        let found = self.find(kind, agreed, before_saving);
        found.map(|location| chosen(&location))
    }

    /// `picked` comes from the native file dialog. `before_saving` runs only if it can be used.
    pub fn choose(
        &self,
        kind: CliKind,
        picked: &Path,
        agreed: Option<&Damaged>,
        before_saving: impl FnOnce(),
    ) -> ChoiceResult {
        let location = match self.check(kind, picked) {
            Ok(real) => CliLocation::Manual(real.path().to_path_buf()),
            Err(error) => return ChoiceResult::failed(error),
        };
        before_saving();
        match self.save(kind, &location, agreed) {
            Ok(()) => chosen(&location),
            Err(_) => ChoiceResult::unsaved(),
        }
    }

    /// The program that a request would start now, checked in the same way.
    #[cfg(test)]
    pub fn would_run(&self, kind: CliKind) -> Result<PathBuf, FetchError> {
        Ok(self.prepare(kind)?.exe.path().to_path_buf())
    }

    /// As if Windows had not started the program that a request would start now.
    #[cfg(test)]
    pub fn refuse_start(&self, kind: CliKind, gate: &Gate) -> FetchError {
        let refused = FetchError::EnvironmentUnsupported;
        if let Ok(ready) = self.prepare(kind) {
            self.remember_refusal(kind, &ready.exe, refused, gate);
        }
        refused
    }

    /// Where a request that is allowed now has to find its program.
    pub fn location(&self, kind: CliKind) -> Option<CliLocation> {
        self.saved(kind).ok().flatten()
    }

    fn saved(&self, kind: CliKind) -> Result<Option<CliLocation>, FetchError> {
        cli_paths::load(self.cli_paths.as_deref(), kind).map_err(|_| FetchError::PathChanged)
    }

    /// The user has dealt with its place, so it may be tried once more.
    fn allow_again(&self, kind: CliKind) {
        self.refused.lock().unwrap()[kind as usize] = None;
    }

    fn save(
        &self,
        kind: CliKind,
        location: &CliLocation,
        agreed: Option<&Damaged>,
    ) -> Result<(), FetchError> {
        cli_paths::save(self.cli_paths.as_deref(), kind, location, agreed)
            .map_err(|_| FetchError::PathChanged)?;
        // Something wrong elsewhere in the file would make the choice useless.
        self.saved(kind)?;
        self.allow_again(kind);
        Ok(())
    }
}

fn chosen(location: &CliLocation) -> ChoiceResult {
    let installation = match location {
        CliLocation::Known(KnownLocation::CodexStandalone) => "codexStandalone",
        CliLocation::Known(KnownLocation::CodexNpm) => "codexNpm",
        CliLocation::Known(KnownLocation::CodexNpmVendor) => "codexNpmVendor",
        CliLocation::Known(KnownLocation::AgyLocal) => "agyLocal",
        CliLocation::Known(KnownLocation::ClaudeNative) => "claudeNative",
        CliLocation::Manual(_) => "manual",
    };
    ChoiceResult {
        ok: true,
        installation: Some(installation),
        notice: None,
    }
}

/// Dropped too early, it ends a run: what has not begun never does, and what runs is told.
pub struct Cancel(Option<(Arc<Gate>, Ending, Events)>);

impl Cancel {
    pub fn new(run: &Run, events: Events) -> Self {
        Self(Some((run.gate().clone(), run.ending(), events)))
    }

    /// The run has come to its own end.
    pub fn done(mut self) {
        self.0 = None;
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        if let Some((gate, ending, events)) = self.0.take() {
            gate.void();
            ending.begins();
            let _ = events.send(Event::Cancelled);
        }
    }
}

/// Asks the CLI once, at the place that `this_run` is for. Dropping the future ends the CLI too, and
/// `this_run` is over once nothing of it is left.
pub async fn run(
    places: Arc<Places>,
    kind: CliKind,
    deadline: Instant,
    this_run: Run,
) -> Result<Observation, FetchError> {
    let (sender, events) = Events::new(places.watch.clone());
    let cancel = Cancel::new(&this_run, sender.clone());
    let ask = move |this_run: &Run| -> Result<Observation, FetchError> {
        let Ready {
            saved,
            env,
            dir,
            exe,
        } = places.prepare(kind)?;
        if !this_run.is_for(&saved) {
            return Err(FetchError::Disabled);
        }
        #[cfg(test)]
        places.hook.at(tests::Moment::Checked);
        let launch = Launch {
            kind,
            exe: &exe,
            args: match kind {
                CliKind::Claude => claude::ARGS,
                CliKind::Codex => codex::ARGS,
                CliKind::Antigravity => antigravity::ARGS,
            },
            env: &env,
            dir: &dir,
            run: this_run,
            watch: &places.watch,
            #[cfg(test)]
            hook: places.hook.clone(),
        };
        let channel = (sender, events);
        let silent = Err(FetchError::Unavailable);
        let remembered = |result: Result<Observation, FetchError>| {
            if let Err(error) = result {
                places.remember_refusal(kind, &exe, error, this_run.gate());
            }
            result
        };
        match kind {
            CliKind::Claude => {
                let mut stream = claude::Stream::default();
                // When it said the last of it. To end it can take long.
                let mut said_ms = now_ms();
                let ended = execute(launch, deadline, channel, "", Ok(()), |line| {
                    said_ms = now_ms();
                    stream.push_line(line).map(|()| codex::Step::Wait)
                });
                let result = ended.and_then(|()| {
                    let said = stream.finish(said_ms);
                    if said.is_err() {
                        this_run.note(Track::fails_by_its_answer);
                    }
                    said
                });
                match result {
                    // This comes first whatever became of the file.
                    Err(FetchError::UnexpectedChild | FetchError::Disabled) => result,
                    _ if places.is_still(&saved, &exe) => remembered(result),
                    // Replaced while it ran, as an update does. If the new one is fine, only this
                    // answer is lost.
                    _ => {
                        drop(exe);
                        #[cfg(test)]
                        places.hook.at(tests::Moment::LetGo);
                        places.resolve_cli(kind, &saved)?;
                        Err(FetchError::Unavailable)
                    }
                }
            }
            CliKind::Codex => {
                let mut session = codex::Session::default();
                let opening = codex::INITIALIZE;
                remembered(execute(
                    launch,
                    deadline,
                    channel,
                    opening,
                    silent,
                    |line| session.receive(line, now_ms()),
                ))
            }
            CliKind::Antigravity => {
                remembered(execute(launch, deadline, channel, "", silent, |output| {
                    Ok(codex::Step::Done(antigravity::parse_usage(
                        output,
                        now_ms(),
                    )))
                }))
            }
        }
    };
    let done = tokio::task::spawn_blocking(move || {
        let result = ask(&this_run);
        this_run.end(result.err());
        result
    });
    let result = done.await.unwrap_or(Err(FetchError::Unavailable));
    cancel.done();
    result
}

/// Whole folder names, ignoring ASCII case.
fn starts_with(path: &Path, folder: &Path) -> bool {
    let lower = |p: &Path| PathBuf::from(p.as_os_str().to_ascii_lowercase());
    lower(path).starts_with(lower(folder))
}

/// The processor type in the header of a Windows program.
fn exe_machine(mut file: &fs::File) -> Option<u16> {
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos).ok()?;
    let at = u32::from_le_bytes(dos[60..].try_into().ok()?);
    file.seek(SeekFrom::Start(at.into())).ok()?;
    let mut pe = [0u8; 6];
    file.read_exact(&mut pe).ok()?;
    (dos.starts_with(b"MZ") && pe.starts_with(b"PE\0\0"))
        .then(|| u16::from_le_bytes([pe[4], pe[5]]))
}

/// The version in the resources of a Windows program. Nothing of it is run for that.
fn file_version(path: &Path) -> Option<[u16; 4]> {
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let root = [u16::from(b'\\'), 0];
    let fixed = unsafe {
        let size = GetFileVersionInfoSizeW(name.as_ptr(), std::ptr::null_mut());
        let mut info = vec![0u32; (size as usize).div_ceil(4)];
        let (mut value, mut len) = (std::ptr::null_mut(), 0);
        let found = size > 0
            && GetFileVersionInfoW(name.as_ptr(), 0, size, info.as_mut_ptr().cast()) != 0
            && VerQueryValueW(info.as_ptr().cast(), root.as_ptr(), &mut value, &mut len) != 0
            && len as usize >= size_of::<VS_FIXEDFILEINFO>();
        found.then(|| value.cast::<VS_FIXEDFILEINFO>().read_unaligned())?
    };
    if fixed.dwSignature != 0xFEEF_04BD {
        return None;
    }
    let parts = |value: u32| [(value >> 16) as u16, value as u16];
    let ([a, b], [c, d]) = (parts(fixed.dwFileVersionMS), parts(fixed.dwFileVersionLS));
    Some([a, b, c, d])
}

fn system_path() -> Option<OsString> {
    let directory = |read: unsafe extern "system" fn(*mut u16, u32) -> u32| {
        let mut buf = [0u16; 512];
        let len = unsafe { read(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        (len > 0 && len < buf.len()).then(|| OsString::from_wide(&buf[..len]))
    };
    let mut path = directory(GetSystemDirectoryW)?;
    path.push(";");
    path.push(directory(GetWindowsDirectoryW)?);
    Some(path)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::models::TWO_CLIS;
    use serde_json::{json, Value};
    use std::future::Future;
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::mpsc::channel;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    const PLENTY: Duration = Duration::from_secs(15);
    const PACKAGE: &str = r"roaming\npm\node_modules\@openai\codex";

    /// Points in a run at which a test can interfere.
    #[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
    pub enum Moment {
        /// Program and folder have been checked.
        Checked,
        /// The program is made next.
        Making,
        /// The program has been made but not started.
        Suspended,
        /// The watcher has a thread but has not looked yet.
        Watching,
        /// Everything is fine, and it is let go next, if it is still wanted.
        Ready,
        /// It was still wanted a moment ago.
        Wanted,
        /// Nothing can hold it back any more, but Windows has not let it go yet.
        Resuming,
        /// The program has just been let go.
        Resumed,
        /// The program runs, but nothing of its output has been read.
        Reading,
        /// The run has heard that the program itself has ended.
        RootEnded,
        /// The result is known, but its processes have not been counted yet.
        Decided,
        /// It is told to end next.
        Ending,
        /// Nothing of it is left.
        Reaped,
        /// The watcher has seen everything, but its thread has not ended yet.
        Watched,
        /// It was replaced while it ran, and what is there now has not been checked yet.
        LetGo,
    }

    /// Gets the job as well, and whom the watcher tells.
    type Inside = Arc<dyn Fn(Moment, HANDLE, &Events) + Send + Sync>;
    /// How many processes there are, instead of what Windows says.
    type Active = Arc<dyn Fn(Option<u32>) -> Option<u32> + Send + Sync>;

    #[derive(Clone, Default)]
    pub struct Hook {
        act: Option<Arc<dyn Fn(Moment) + Send + Sync>>,
        inside: Option<Inside>,
        pub active: Option<Active>,
        /// Windows does not let the program go.
        pub stuck: bool,
        /// The watcher hears of nothing but the first process.
        pub deaf: bool,
        /// Something else is where the program was. Windows prevents that while it is held.
        pub swapped: bool,
    }

    impl Hook {
        fn when(wanted: Moment, act: impl Fn() + Send + Sync + 'static) -> Self {
            let act = move |moment| {
                if moment == wanted {
                    act();
                }
            };
            Self {
                act: Some(Arc::new(act)),
                ..Self::default()
            }
        }

        pub fn counting(
            active: impl Fn(Option<u32>) -> Option<u32> + Send + Sync + 'static,
        ) -> Self {
            Self {
                active: Some(Arc::new(active)),
                ..Self::default()
            }
        }

        pub fn at(&self, moment: Moment) {
            if let Some(act) = &self.act {
                act(moment);
            }
        }

        pub fn inside(&self, moment: Moment, job: HANDLE, events: &Events) {
            if let Some(inside) = &self.inside {
                inside(moment, job, events);
            }
            self.at(moment);
        }
    }

    use super::super::held::Place;
    use super::super::job::{Child, Family, Instance, Program, Programs};
    use super::super::timing::{Gate, Runs};

    pub const HELLO: &str = "read\nsay {\"id\":1,\"result\":{}}\nread\nread\n";

    /// A made-up PC in a temporary folder. The installed CLIs are out of its reach.
    pub struct Pc {
        root: PathBuf,
        places: Places,
        /// Its environment.
        vars: Vec<(String, OsString)>,
    }

    impl Pc {
        pub fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("tokusa-test-{}-pc-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            for dir in ["local", "roaming", "home", "bin"] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            let root = plain_path(&fs::canonicalize(root).unwrap()).unwrap();
            let places = Places {
                local: Some(root.join("local")),
                roaming: Some(root.join("roaming")),
                home: Some(root.join("home")),
                cli_paths: Some(root.join(r"local\tokusa\cli-paths.json")),
                env: Vec::new(),
                machine: exe_machine(&fs::File::open(fake_cli()).unwrap()).unwrap(),
                refused: Default::default(),
                watch: Default::default(),
                searches: Default::default(),
                hook: Default::default(),
            };
            let mut pc = Self {
                root,
                places,
                vars: Vec::new(),
            };
            pc.set("SystemRoot", std::env::var_os("SystemRoot").unwrap());
            pc
        }

        /// A PC on which Codex is installed with npm and connected.
        pub fn with_codex(name: &str, script: &str) -> Self {
            let pc = Self::new(name);
            pc.install(&pc.npm());
            pc.script(script);
            assert_eq!(pc.places.connect(CliKind::Codex, None), Ok(()));
            pc
        }

        /// A PC on which Claude Code is installed and its CLI connected.
        pub fn with_claude(name: &str, script: &str) -> Self {
            let pc = Self::new(name);
            pc.install(&pc.claude());
            pc.claude_script(script);
            assert_eq!(pc.places.connect(CliKind::Claude, None), Ok(()));
            pc
        }

        pub fn claude(&self) -> PathBuf {
            self.path(r"home\.local\bin\claude.exe")
        }

        pub fn claude_script(&self, text: &str) {
            fs::write(self.claude().with_file_name("script"), text).unwrap();
        }

        pub fn claude_note(&self, name: &str) -> String {
            fs::read_to_string(self.claude().with_file_name(name)).unwrap_or_default()
        }

        async fn run_claude(&self) -> Result<Observation, FetchError> {
            self.run_claude_for(PLENTY).await
        }

        async fn run_claude_for(&self, limit: Duration) -> Result<Observation, FetchError> {
            let deadline = Instant::now() + limit;
            run_until(self.places(), CliKind::Claude, deadline).await
        }

        /// A PC on which Antigravity is installed and connected.
        pub fn with_agy(name: &str, script: &str) -> Self {
            let pc = Self::new(name);
            pc.install(&pc.agy());
            pc.agy_script("script", script);
            assert_eq!(pc.places.connect(CliKind::Antigravity, None), Ok(()));
            pc
        }

        pub fn agy(&self) -> PathBuf {
            self.path(r"local\agy\bin\agy.exe")
        }

        pub fn agy_script(&self, name: &str, text: &str) {
            fs::write(self.agy().with_file_name("x").with_file_name(name), text).unwrap();
        }

        pub fn agy_note(&self, name: &str) -> String {
            fs::read_to_string(self.agy().with_file_name(name)).unwrap_or_default()
        }

        async fn run_agy(&self) -> Result<Observation, FetchError> {
            self.run_agy_for(PLENTY).await
        }

        async fn run_agy_for(&self, limit: Duration) -> Result<Observation, FetchError> {
            let deadline = Instant::now() + limit;
            run_until(self.places(), CliKind::Antigravity, deadline).await
        }

        /// Does something else at each of these moments of every run.
        pub fn interfere(&mut self, act: impl Fn(Moment) + Send + Sync + 'static) {
            self.places.hook.act = Some(Arc::new(act));
        }

        /// The same, and once `odd` is set, that happens first at its moment, and only once.
        pub fn interfere_oddly(
            &mut self,
            odd: Arc<Mutex<Option<(Odd, Moment)>>>,
            act: impl Fn(Moment) + Send + Sync + 'static,
        ) {
            let of_run = Arc::new(Mutex::new(None));
            let known = of_run.clone();
            self.places.hook.inside = Some(Arc::new(move |now, job, events| {
                if now == Moment::Suspended {
                    *known.lock().unwrap() = Some((job as usize, events.clone()));
                }
            }));
            self.interfere(move |now| {
                if let Some((odd, _)) = odd.lock().unwrap().take_if(|(_, at)| *at == now) {
                    let of_run = of_run.lock().unwrap();
                    let (job, events): &(usize, Events) = of_run.as_ref().unwrap();
                    if let Some(other) = odd.happen(*job as HANDLE, events) {
                        unsafe { CloseHandle(other) };
                    }
                }
                act(now);
            });
        }

        pub fn places(&self) -> Arc<Places> {
            let p = &self.places;
            Arc::new(Places {
                local: p.local.clone(),
                roaming: p.roaming.clone(),
                home: p.home.clone(),
                cli_paths: p.cli_paths.clone(),
                env: p.env.clone(),
                machine: p.machine,
                refused: Default::default(),
                watch: p.watch.clone(),
                searches: Default::default(),
                hook: p.hook.clone(),
            })
        }

        /// A PC on which Codex can be found, but was never connected.
        pub fn with_codex_installed(name: &str) -> Self {
            let pc = Self::new(name);
            pc.install(&pc.npm());
            pc.script(&format!("{HELLO}{}until-closed\n", good_answer()));
            pc
        }

        /// A PC on which this one is connected and gives a good answer. The name has to be short.
        pub fn answering(name: &str, kind: CliKind) -> Self {
            match kind {
                CliKind::Codex => {
                    Self::with_codex(name, &format!("{HELLO}{}until-closed\n", good_answer()))
                }
                CliKind::Antigravity => Self::with_agy(name, &agy_answer(0.8)),
                CliKind::Claude => Self::with_claude(name, &claude_answer(25.0)),
            }
        }

        /// What is needed to run this one, without running it.
        pub fn launch<T>(
            &self,
            kind: CliKind,
            run: &Run,
            watch: &Watch,
            hook: Hook,
            act: impl FnOnce(&Launch) -> T,
        ) -> T {
            let ready = self.places.prepare(kind).unwrap();
            act(&Launch {
                kind,
                exe: &ready.exe,
                args: "x",
                env: &ready.env,
                dir: &ready.dir,
                run,
                watch,
                hook,
            })
        }

        /// Its runs measure their time with this from now on.
        pub fn set_watch(&mut self) -> Arc<Mutex<Instant>> {
            let set = Arc::new(Mutex::new(Instant::now()));
            self.places.watch.set = Some(set.clone());
            set
        }

        pub fn hook(&mut self) -> &mut Hook {
            &mut self.places.hook
        }

        pub fn exe(&self, kind: CliKind) -> PathBuf {
            match kind {
                CliKind::Codex => self.npm(),
                CliKind::Antigravity => self.agy(),
                CliKind::Claude => self.claude(),
            }
        }

        /// How often the program of this one has run.
        pub fn starts(&self, kind: CliKind) -> usize {
            let note = fs::read_to_string(self.exe(kind).with_file_name("starts"));
            note.unwrap_or_default().len()
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.root.join(relative)
        }

        pub fn root(&self) -> &Path {
            &self.root
        }

        fn arch(&self) -> (&'static str, &'static str) {
            if self.places.machine == IMAGE_FILE_MACHINE_ARM64 {
                ("arm64", "aarch64-pc-windows-msvc")
            } else {
                ("x64", "x86_64-pc-windows-msvc")
            }
        }

        pub fn npm(&self) -> PathBuf {
            let (arch, target) = self.arch();
            let inner =
                format!(r"node_modules\@openai\codex-win32-{arch}\vendor\{target}\bin\codex.exe");
            self.path(PACKAGE).join(inner)
        }

        fn vendor(&self) -> PathBuf {
            self.path(PACKAGE)
                .join(format!(r"vendor\{}\bin\codex.exe", self.arch().1))
        }

        fn standalone(&self) -> PathBuf {
            self.path(r"local\Programs\OpenAI\Codex\bin\codex.exe")
        }

        /// The installed Codex moves to another place that would be found.
        pub fn move_codex(&self) {
            self.install(&self.vendor());
            fs::remove_file(self.npm()).unwrap();
        }

        pub fn install(&self, exe: &Path) {
            // Files can be made there, but Windows starts no program with so long a path. Without
            // this, the test would fail much later and look as if the app had shown nothing.
            let length = exe.as_os_str().encode_wide().count();
            assert!(
                length < 260,
                "This test needs a shorter temporary folder (TEMP): its program would have a path of \
                 {length} characters, and Windows starts only those of up to 259"
            );
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::copy(fake_cli(), exe).unwrap();
            if exe.ends_with("claude.exe") {
                set_version(exe, CLAUDE_FROM);
            }
            // Without this file it does nothing at all.
            fs::write(exe.with_file_name("tokusa-fake-cli"), "").unwrap();
        }

        pub fn script(&self, text: &str) {
            fs::write(self.npm().with_file_name("script"), text).unwrap();
        }

        /// What the fake CLI wrote down about its run.
        pub fn note(&self, name: &str) -> String {
            fs::read_to_string(self.npm().with_file_name(name)).unwrap_or_default()
        }

        /// Everything in the folder of tokusa itself, except the empty work folder.
        pub fn files_of_tokusa(&self) -> Vec<(String, Value)> {
            assert_eq!(
                fs::read_dir(self.path(r"local\tokusa\cli-work"))
                    .unwrap()
                    .count(),
                0
            );
            let entries = fs::read_dir(self.path(r"local\tokusa"))
                .unwrap()
                .map(Result::unwrap);
            entries
                .filter(|entry| entry.file_name() != "cli-work")
                .map(|entry| {
                    let raw = fs::read(entry.path()).unwrap();
                    (
                        entry.file_name().into_string().unwrap(),
                        serde_json::from_slice(&raw).unwrap(),
                    )
                })
                .collect()
        }

        fn set(&mut self, name: &str, value: impl Into<OsString>) {
            self.vars.push((name.into(), value.into()));
            self.read_env();
        }

        fn unset_last(&mut self) {
            self.vars.pop();
            self.read_env();
        }

        /// Like Windows, which ignores the case of a name. Returns what was asked for.
        fn read_env(&mut self) -> Vec<String> {
            let asked = std::cell::RefCell::new(Vec::new());
            self.places.env = listed_env(|name| {
                asked.borrow_mut().push(name.to_string());
                let found = self.vars.iter().find(|(n, _)| n.eq_ignore_ascii_case(name));
                found.map(|(_, value)| value.clone())
            });
            asked.into_inner()
        }

        async fn run(&self) -> Result<Observation, FetchError> {
            self.run_for(PLENTY).await
        }

        async fn run_for(&self, limit: Duration) -> Result<Observation, FetchError> {
            run_until(self.places(), CliKind::Codex, Instant::now() + limit).await
        }

        /// Windows refuses to delete a program that is still running.
        pub fn assert_nothing_is_running(self) {
            let give_up = Instant::now() + Duration::from_secs(3);
            while let Err(error) = fs::remove_dir_all(&self.root) {
                assert!(
                    Instant::now() < give_up,
                    "something is still running: {error}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for Pc {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// Asks this CLI where it is now.
    async fn run_until(
        places: Arc<Places>,
        kind: CliKind,
        deadline: Instant,
    ) -> Result<Observation, FetchError> {
        run_of(&Runs::default(), places, kind, deadline).await
    }

    async fn run_of(
        runs: &Runs,
        places: Arc<Places>,
        kind: CliKind,
        deadline: Instant,
    ) -> Result<Observation, FetchError> {
        let place = places.location(kind);
        let this_run = runs.begin(Arc::new(|| 0), Gate::new(), place);
        run(places, kind, deadline, this_run).await
    }

    /// Everything of it has ended.
    async fn gone(runs: &Runs) {
        let until = Instant::now() + Duration::from_secs(20);
        while runs.is_going() {
            assert!(Instant::now() < until, "something is still there");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// As many at once as is useful: Windows examines every new program.
    pub const A_FEW: usize = 6;

    /// Runs all of these, even if one is wrong.
    pub fn side_by_side<T: Send, F: Future<Output = ()>>(
        at_once: usize,
        cases: Vec<T>,
        run: impl Fn(T) -> F + Sync,
    ) {
        let (count, wrong) = (cases.len(), Mutex::new(0));
        let cases = Mutex::new(cases.into_iter());
        let next = || cases.lock().unwrap().next();
        std::thread::scope(|scope| {
            for _ in 0..at_once {
                scope.spawn(|| {
                    while let Some(case) = next() {
                        let one = || {
                            let runtime = tokio::runtime::Builder::new_current_thread();
                            let runtime = { runtime }.enable_all().build().unwrap();
                            runtime.block_on(run(case));
                        };
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(one)).is_err() {
                            *wrong.lock().unwrap() += 1;
                        }
                    }
                });
            }
        });
        let wrong = wrong.into_inner().unwrap();
        assert!(wrong == 0, "{wrong} of {count} are wrong");
    }

    pub fn searches(places: &Places) -> usize {
        places.searches.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn fake_cli() -> PathBuf {
        // How deep the test program lies below the profile folder depends on the version of cargo.
        let tests = std::env::current_exe().unwrap();
        let exe = tests
            .ancestors()
            .map(|dir| dir.join(r"examples\fake-cli.exe"))
            .find(|exe| exe.exists());
        exe.expect("build it with `cargo build --example fake-cli`; `cargo test` with a name filter does not")
    }

    /// Gives a program the version that Windows shows for it.
    pub fn set_version(exe: &Path, [a, b, c, d]: [u16; 4]) {
        use windows_sys::Win32::System::LibraryLoader::{
            BeginUpdateResourceW, EndUpdateResourceW, UpdateResourceW,
        };
        let pair = |high: u16, low: u16| (u32::from(high) << 16 | u32::from(low)).to_le_bytes();
        let mut info: Vec<u8> = [92u16, 52, 0]
            .iter()
            .flat_map(|n| n.to_le_bytes())
            .collect();
        info.extend(
            "VS_VERSION_INFO\0"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        info.resize(40, 0);
        info.extend(0xFEEF_04BDu32.to_le_bytes());
        info.extend(0x0001_0000u32.to_le_bytes());
        info.extend([pair(a, b), pair(c, d)].concat());
        info.resize(92, 0);
        let name: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        // 16 is RT_VERSION. A scanner may still be looking at a file that was just made.
        let update = || unsafe {
            let handle = BeginUpdateResourceW(name.as_ptr(), 0);
            !handle.is_null()
                && UpdateResourceW(handle, 16 as _, 1 as _, 0, info.as_ptr().cast(), 92) != 0
                && EndUpdateResourceW(handle, 0) != 0
        };
        let done = (0..50).any(|_| {
            update() || {
                std::thread::sleep(Duration::from_millis(20));
                false
            }
        });
        assert!(done && file_version(exe) == Some([a, b, c, d]));
    }

    pub fn junction(link: &Path, target: &Path) {
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::create_dir_all(target).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap();
        assert!(made.status.success());
    }

    /// The program that a search leads to.
    fn found(pc: &Pc, kind: CliKind) -> Result<PathBuf, FetchError> {
        pc.places
            .discover_cli(kind)
            .and_then(|location| resolved(pc, kind, &location))
    }

    fn resolved(pc: &Pc, kind: CliKind, saved: &CliLocation) -> Result<PathBuf, FetchError> {
        let held = pc.places.resolve_cli(kind, saved)?;
        Ok(held.path().to_path_buf())
    }

    pub fn weekly(used: i64) -> Value {
        json!({ "usedPercent": used, "windowDurationMins": 10080, "resetsAt": now_ms() / 1000 + 86400 })
    }

    pub fn answer(result: Value) -> String {
        format!("say {}\n", json!({ "id": 2, "result": result }))
    }

    pub fn good_answer() -> String {
        answer(
            json!({ "rateLimitsByLimitId": { "codex": { "primary": weekly(25), "secondary": null } } }),
        )
    }

    /// What `agy usage --json` answers, cut down to one limit of five hours.
    pub fn agy_answer(remaining: f64) -> String {
        let bucket = json!({ "window": "5h", "remaining_fraction": remaining });
        let data = json!({ "groups": [{ "name": "Gemini Models", "buckets": [bucket] }] });
        let answer = json!({ "status": "SUCCESS", "command": { "name": "usage", "data": data } });
        format!("say {answer}\n")
    }

    fn used(result: Result<Observation, FetchError>) -> Result<f64, FetchError> {
        result.map(|seen| seen.weekly.unwrap().used_percent)
    }

    #[tokio::test]
    async fn a_normal_run_sends_three_lines_and_leaves_nothing_behind() {
        let mut pc = Pc::with_codex("normal", &format!("{HELLO}{}until-closed\n", good_answer()));
        pc.set("MARK_SECRET", "MARK-value");
        assert_eq!(used(pc.run().await), Ok(25.0));
        assert_eq!(
            pc.note("input"),
            concat!(
                r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"tokusa","title":"tokusa","version":"0.1.1"}}}"#,
                "\n{\"method\":\"initialized\",\"params\":{}}\n{\"id\":2,\"method\":\"account/rateLimits/read\"}\n",
            )
        );
        assert_eq!(
            (pc.note("starts").as_str(), pc.note("args").as_str()),
            ("x", "app-server")
        );
        assert_eq!(
            (pc.note("own-folder"), pc.note("mark")),
            ("x".into(), String::new())
        );
        pc.assert_nothing_is_running();
    }

    /// On a busy PC, the thread of the watcher may get its first turn late.
    #[tokio::test]
    async fn a_late_watcher_takes_nothing_for_an_unexpected_child() {
        let late = || {
            Hook::when(Moment::Watching, || {
                std::thread::sleep(Duration::from_millis(400))
            })
        };
        for (name, script, codex) in [
            ("late-silent", "", FetchError::Unavailable),
            ("late-wrong", "say {\"wrong\":\n", FetchError::InvalidData),
        ] {
            let mut pc = Pc::with_codex(name, script);
            pc.places.hook = late();
            assert_eq!(pc.run().await, Err(codex), "{name}");
            let mut pc = Pc::with_agy(&format!("{name}-agy"), script);
            pc.places.hook = late();
            assert_eq!(pc.run_agy().await, Err(FetchError::InvalidData), "{name}");
        }
        let mut pc = Pc::with_agy("late-answer", &agy_answer(0.8));
        pc.places.hook = late();
        assert!(pc.run_agy().await.is_ok());
    }

    #[tokio::test]
    async fn noise_around_the_answer_is_skipped() {
        let hello = "complain 300000\nread\nsay {\"method\":\"warning\",\"params\":{\"MARK\":1}}\n\
                     say-crlf {\"id\":1,\"result\":{\"codexHome\":\"MARK\"}}\nread\nread\nsay \nnoise 200\n";
        let pc = Pc::with_codex(
            "noise",
            &format!("{hello}{}noise 5\nuntil-closed\n", good_answer()),
        );
        assert_eq!(used(pc.run().await), Ok(25.0));
        pc.assert_nothing_is_running();
    }

    #[tokio::test]
    async fn a_late_program_is_ended_in_time() {
        for (name, script) in [
            ("silent", "sleep 60000\n".to_string()),
            ("no-limits", format!("{HELLO}sleep 60000\n")),
            (
                "trickle",
                format!(
                    "{HELLO}say {{\"method\":\"x\"}}\n{}",
                    "sleep 100\nsay {\"method\":\"x\"}\n".repeat(600)
                ),
            ),
            (
                "will-not-end",
                format!("{HELLO}{}sleep 60000\n", good_answer()),
            ),
        ] {
            let pc = Pc::with_codex(name, &script);
            let started = Instant::now();
            assert_eq!(
                pc.run_for(Duration::from_millis(1500)).await,
                Err(FetchError::Timeout),
                "{name}"
            );
            assert!(started.elapsed() < Duration::from_secs(5), "{name}");
            pc.assert_nothing_is_running();
        }
    }

    #[tokio::test]
    async fn broken_output_is_not_an_answer() {
        let answer = good_answer();
        let cut = format!("part {}\n", &answer[4..answer.len() / 2]);
        for (name, script, expected) in [
            ("cut", format!("{HELLO}{cut}"), FetchError::Unavailable),
            ("gone", "read\n".to_string(), FetchError::Unavailable),
            ("gone-at-once", String::new(), FetchError::Unavailable),
            (
                "text",
                "read\nsay welcome\nsleep 60000\n".to_string(),
                FetchError::InvalidData,
            ),
            (
                "early",
                format!("read\n{answer}sleep 60000\n"),
                FetchError::InvalidData,
            ),
            (
                "question",
                format!("{HELLO}say {{\"id\":9,\"method\":\"ask\"}}\nsleep 60000\n"),
                FetchError::InvalidData,
            ),
            (
                "long-line",
                "read\nbytes 300000\nsleep 60000\n".to_string(),
                FetchError::InvalidData,
            ),
            (
                "endless",
                "read\nnoise 1000000\n".to_string(),
                FetchError::InvalidData,
            ),
            (
                "endless-after",
                format!("{HELLO}{answer}noise 1000000\n"),
                FetchError::InvalidData,
            ),
            (
                "question-after",
                format!("{HELLO}{answer}say {{\"id\":9,\"method\":\"ask\"}}\n"),
                FetchError::InvalidData,
            ),
            (
                "broken-after",
                format!("{HELLO}{answer}say {{\"method\":\nuntil-closed\n"),
                FetchError::InvalidData,
            ),
            (
                "cut-after",
                format!("{HELLO}{answer}until-closed\npart {{\"method\":\"x\"\n"),
                FetchError::InvalidData,
            ),
            (
                "method-after",
                format!("{HELLO}{answer}until-closed\nsay {{\"method\":5}}\n"),
                FetchError::InvalidData,
            ),
            (
                // It does not hear the question, so this cannot be the answer to it.
                "deaf",
                format!("read\nclose-in\nsay {{\"id\":1,\"result\":{{}}}}\nsleep 300\n{answer}"),
                FetchError::Unavailable,
            ),
        ] {
            // Some of these end by themselves, and their console host with them. It has to live long
            // enough to be identified even on a busy computer.
            let pc = Pc::with_codex(name, &format!("sleep 300\n{script}"));
            assert_eq!(pc.run().await, Err(expected), "{name}");
            pc.assert_nothing_is_running();
        }
    }

    /// Whatever part of the output it is in, and whether anybody needs that part or not.
    #[tokio::test]
    async fn output_that_is_not_utf8_is_no_answer() {
        let raw = |parts: &[&[u8]]| -> String {
            let hex = |part: &&[u8]| part.iter().map(|b| format!("{b:02x}")).collect::<String>();
            // Each part arrives by itself.
            let steps: Vec<_> = parts.iter().map(|p| format!("raw {}\n", hex(p))).collect();
            steps.join("sleep 60\n")
        };
        let end = "until-closed\n";
        let good = good_answer();
        let note = |text: &[u8]| {
            let (open, close) = (&br#"{"method":"x","params":{"a":""#[..], &b"\"}}"[..]);
            raw(&[&[open, text, close, &b"\n"[..]].concat()])
        };
        let unused = weekly(25).to_string();
        let unused = |text: &[u8]| {
            let open =
                format!(r#"{{"id":2,"result":{{"rateLimits":{{"primary":{unused}}},"plan":""#);
            raw(&[&[open.as_bytes(), text, &b"\"}}\n"[..]].concat()])
        };
        let korean = "한".as_bytes();
        let split = raw(&[br#"{"method":""#, &korean[..1], &korean[1..], b"\"}\n"]);
        let cut_last = raw(&[br#"{"method":""#, &korean[..2]]);
        let bad = Err(FetchError::InvalidData);
        for (i, (rest, expected)) in [
            (format!("{}{good}{end}", note(b"\xff")), bad),
            (format!("{good}{}{end}", note(b"\xff")), bad),
            (format!("{}{end}", unused(b"\xc0\xaf")), bad),
            (format!("{good}{cut_last}"), bad),
            (format!("{}{good}{end}", note(korean)), Ok(25.0)),
            (format!("{split}{good}{split}{end}"), Ok(25.0)),
            (format!("{}{end}", unused(korean)), Ok(25.0)),
        ]
        .into_iter()
        .enumerate()
        {
            let pc = Pc::with_codex(&format!("utf8-{i}"), &format!("{HELLO}{rest}"));
            assert_eq!(used(pc.run().await), expected, "codex {i}");
            pc.assert_nothing_is_running();
        }

        let answer = agy_answer(0.75);
        let answer = answer.trim_start_matches("say ").trim_end();
        let with = |field: &str, text: &[&[u8]]| {
            let open = format!(r#"{{"{field}":""#);
            let rest = format!("\",{}", &answer[1..]);
            let mut parts = vec![open.as_bytes()];
            parts.extend(text);
            parts.push(rest.as_bytes());
            raw(&parts)
        };
        for (i, (script, good)) in [
            (with("response", &[b"\xff"]), false),
            (with("description", &[b"\xed\xa0\x80"]), false),
            (raw(&[answer.as_bytes(), b"\xff"]), false),
            (with("response", &[&korean[..2], &korean[2..]]), true),
        ]
        .into_iter()
        .enumerate()
        {
            let pc = Pc::with_agy(&format!("agy-utf8-{i}"), &script);
            let seen = pc.run_agy().await.map(|seen| seen.five_hour.unwrap());
            let expected = if good { Ok(25.0) } else { bad };
            assert_eq!(seen.map(|w| w.used_percent), expected, "agy {i}");
            pc.assert_nothing_is_running();
        }
    }

    /// The program may have ended long before its output has been read.
    #[test]
    fn the_output_is_read_to_its_end_after_the_program_ended() {
        let pc = Pc::with_codex("slow-reader", "say answer\nsay broken\n");
        let exe = Held::program(&pc.npm()).unwrap();
        let work = pc.places.work_dir().unwrap();
        let launch = Launch {
            kind: CliKind::Codex,
            exe: &exe,
            args: "x",
            env: &pc.places.child_env(CliKind::Codex).unwrap(),
            dir: &work,
            run: &Runs::default().begin(Arc::new(|| 0), Gate::new(), None),
            watch: &Watch::default(),
            hook: Hook::when(Moment::Reading, || {
                std::thread::sleep(Duration::from_millis(500))
            }),
        };
        let deadline = Instant::now() + PLENTY;
        let none = Err(FetchError::Unavailable);
        let result: Result<Observation, _> = execute(
            launch,
            deadline,
            Events::new(Watch::default()),
            "",
            none,
            |line| {
                if line.starts_with(b"answer") {
                    return Ok(codex::Step::Done(Err(FetchError::Unavailable)));
                }
                Err(FetchError::InvalidData)
            },
        );
        assert_eq!(result, Err(FetchError::InvalidData));
        drop((exe, work));
        pc.assert_nothing_is_running();
    }

    /// A second name leads to a file that may belong to something else.
    #[tokio::test]
    async fn locations_in_a_file_with_two_names_are_neither_used_nor_changed() {
        let pc = Pc::with_codex(
            "two-names",
            &format!("{HELLO}{}until-closed\n", good_answer()),
        );
        let (file, other) = (
            pc.path(r"local\tokusa\cli-paths.json"),
            pc.path("other.json"),
        );
        let before = fs::read(&file).unwrap();
        fs::hard_link(&file, &other).unwrap();
        assert_eq!(pc.run().await, Err(FetchError::PathChanged));
        assert_eq!(pc.note("starts"), "");
        let kind = CliKind::Codex;
        assert_eq!(pc.places.connect(kind, None), Err(ConnectError::NotSaved));
        assert!(!pc.places.choose(kind, &pc.npm(), None, || ()).is_ok());
        assert!(!pc.places.reset(kind, None, || ()).is_ok());
        assert!(pc.places.forget(kind).is_err());
        for path in [&file, &other] {
            assert_eq!(fs::read(path).unwrap(), before);
        }
        fs::remove_file(&other).unwrap();
        assert_eq!(used(pc.run().await), Ok(25.0));
        pc.assert_nothing_is_running();
    }

    #[test]
    fn the_fake_cli_does_nothing_outside_the_tests() {
        let pc = Pc::with_codex("unmarked", "litter\n");
        let dir = pc.npm().parent().unwrap().to_path_buf();
        fs::remove_file(dir.join("tokusa-fake-cli")).unwrap();
        let files = || fs::read_dir(&dir).unwrap().count();
        let before = files();
        let mut run = std::process::Command::new(pc.npm());
        assert!(run.current_dir(&dir).status().unwrap().success());
        assert_eq!(files(), before);
    }

    #[tokio::test]
    async fn a_refusal_is_reported_once_and_not_worked_around() {
        let sentence = "codex account authentication required to read rate limits 429";
        for (code, message, expected) in [
            (
                -32600,
                "codex account authentication required to read rate limits",
                FetchError::AuthRequired,
            ),
            (
                -32600,
                "chatgpt authentication required to read rate limits",
                FetchError::AuthRequired,
            ),
            (
                -32603,
                "failed to fetch codex rate limits: proxy MARK",
                FetchError::Unavailable,
            ),
        ] {
            let error = json!({ "id": 2, "error": { "code": code, "message": message } });
            let mut pc = Pc::with_codex(
                "refusal",
                &format!("tell {sentence}\n{HELLO}say {error}\nuntil-closed\n"),
            );
            pc.set("HTTPS_PROXY", "http://user:secret@proxy.invalid:1");
            assert_eq!(pc.run().await, Err(expected));
            assert_eq!(
                pc.note("starts"),
                "x",
                "no second attempt, with or without the proxy"
            );
            assert_eq!(pc.note("proxy"), "x");
            pc.assert_nothing_is_running();
        }
    }

    #[tokio::test]
    async fn a_program_codex_may_not_start_ends_the_run() {
        let rest = format!("{HELLO}{}until-closed\n", good_answer());
        for (name, copy, child, start) in [
            ("itself", None, "sleep 60000\n", "start codex.exe child"),
            (
                "other",
                Some("helper.exe"),
                "sleep 60000\n",
                "start helper.exe child",
            ),
            (
                "short",
                Some("helper.exe"),
                "",
                "start-wait helper.exe child",
            ),
            (
                "false-host",
                Some("conhost.exe"),
                "sleep 60000\n",
                "start conhost.exe child",
            ),
        ] {
            let pc = Pc::with_codex(name, &format!("{start}\n{rest}"));
            if let Some(copy) = copy {
                pc.install(&pc.npm().with_file_name(copy));
            }
            fs::write(pc.npm().with_file_name("child"), child).unwrap();
            assert_eq!(pc.run().await, Err(FetchError::UnexpectedChild), "{name}");
            pc.assert_nothing_is_running();
        }
    }

    #[tokio::test]
    async fn what_was_checked_cannot_be_replaced_before_it_runs() {
        let mut pc = Pc::with_codex(
            "replace",
            &format!("{HELLO}{}until-closed\n", good_answer()),
        );
        let other = pc.path(r"bin\other.exe");
        pc.install(&other);
        let exe = pc.npm();
        let work = pc.path(r"local\tokusa\cli-work");
        fs::create_dir_all(&work).unwrap();
        let link = pc.path("elsewhere");
        let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = tries.clone();
        let (package, tokusa) = (pc.path(PACKAGE), pc.path(r"local\tokusa"));
        let act = move || {
            let away = |path: &Path| fs::rename(path, path.with_extension("away"));
            for replaced in [
                // The program, its folder and one far above it.
                fs::copy(&other, &exe).map(|_| ()),
                fs::rename(&other, &exe),
                fs::remove_file(&exe),
                away(&exe),
                away(exe.parent().unwrap()),
                away(&package),
                // The work folder and the one around it.
                fs::remove_dir(&work),
                fs::rename(&work, &link),
                away(&tokusa),
            ] {
                assert!(replaced.is_err());
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        };
        for moment in [Moment::Checked, Moment::Suspended] {
            pc.places.hook = Hook::when(moment, act.clone());
            assert_eq!(used(pc.run().await), Ok(25.0), "{moment:?}");
        }
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 18);
        // Afterwards the CLI can be updated again.
        fs::rename(pc.path(r"bin\other.exe"), pc.npm()).unwrap();
        fs::remove_dir(pc.path(r"local\tokusa\cli-work")).unwrap();
        pc.assert_nothing_is_running();
    }

    const BEFORE_IT_RUNS: [Moment; 4] = [
        Moment::Making,
        Moment::Suspended,
        Moment::Watching,
        Moment::Ready,
    ];

    /// It is cancelled, or its time is over, while it is made, while it waits for its watcher, or right
    /// before it would be let go.
    #[test]
    fn what_is_not_wanted_any_more_never_runs() {
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for moment in BEFORE_IT_RUNS {
                cases.extend([true, false].map(|cancelled| (kind, moment, cancelled)));
            }
            // After the last look at the time, only a cancellation can still come first.
            cases.push((kind, Moment::Wanted, true));
        }
        side_by_side(A_FEW, cases, |(kind, moment, cancelled)| async move {
            let case = format!("{kind:?} {moment:?} cancelled {cancelled}");
            let (k, m, c) = (kind as u8, moment as u8, u8::from(cancelled));
            let mut pc = Pc::answering(&format!("unw-{k}{m}{c}"), kind);
            let limit = if cancelled { 15_000 } else { 2500 };
            let deadline = Instant::now() + Duration::from_millis(limit);
            let ((here, there), (go_on, wait)) = (channel(), channel::<()>());
            let (wait, seen) = (Mutex::new(wait), Arc::new(Mutex::new(Vec::new())));
            let log = seen.clone();
            pc.interfere(move |now| {
                log.lock().unwrap().push(now);
                if now == moment {
                    here.send(()).unwrap();
                    let _ = wait.lock().unwrap().recv();
                }
            });
            let (runs, places) = (Runs::default(), pc.places());
            let mut asks = Box::pin(run_of(&runs, places, kind, deadline));
            let there = tokio::task::spawn_blocking(move || there.recv().unwrap());
            tokio::select! {
                result = &mut asks => panic!("{case}: {result:?}"),
                there = there => there.unwrap(),
            }
            if cancelled {
                drop(asks);
                drop(go_on);
            } else {
                tokio::time::sleep_until(deadline.into()).await;
                assert!(runs.is_going(), "{case}");
                drop(go_on);
                assert_eq!(asks.await, Err(FetchError::Timeout), "{case}");
            }
            gone(&runs).await;
            let seen = seen.lock().unwrap().clone();
            let count = |of: Moment| seen.iter().filter(|now| **now == of).count();
            assert_eq!(count(Moment::Resuming), 0, "{case}: {seen:?}");
            // What was made is gone before anything else can begin, and nobody has to rest.
            assert_eq!(count(Moment::Suspended), count(Moment::Reaped), "{case}");
            assert_eq!((pc.starts(kind), runs.next()), (0, None), "{case}");
            pc.assert_nothing_is_running();
        });
    }

    /// Cancelled when it has been decided that it runs, but before Windows has let it go: like any
    /// other one that runs.
    #[test]
    fn what_is_cancelled_while_it_is_let_go_has_run() {
        side_by_side(A_FEW, CliKind::ALL.to_vec(), |kind| async move {
            let mut pc = Pc::answering(&format!("letgo-{}", kind as u8), kind);
            let ((here, there), (go_on, wait)) = (channel(), channel::<()>());
            let (wait, reaped) = (Mutex::new(wait), Arc::new(Mutex::new(0)));
            let count = reaped.clone();
            pc.interfere(move |now| match now {
                Moment::Resuming => {
                    here.send(()).unwrap();
                    let _ = wait.lock().unwrap().recv();
                }
                Moment::Reaped => *count.lock().unwrap() += 1,
                _ => {}
            });
            let (runs, places) = (Runs::default(), pc.places());
            let mut asks = Box::pin(run_of(&runs, places, kind, Instant::now() + PLENTY));
            let there = tokio::task::spawn_blocking(move || there.recv().unwrap());
            tokio::select! {
                result = &mut asks => panic!("{result:?}"),
                there = there => there.unwrap(),
            }
            drop(asks);
            assert!(runs.is_going());
            drop(go_on);
            gone(&runs).await;
            assert_eq!(*reaped.lock().unwrap(), 1);
            assert!(runs.next().is_some(), "{kind:?}");
            pc.assert_nothing_is_running();
        });
    }

    /// Windows does not let it go. That is a failure to start, and nothing has run.
    #[test]
    fn what_windows_does_not_let_go_has_not_run() {
        side_by_side(A_FEW, CliKind::ALL.to_vec(), |kind| async move {
            let mut pc = Pc::answering(&format!("stuck-{}", kind as u8), kind);
            pc.places.hook.stuck = true;
            let runs = Runs::default();
            let result = run_of(&runs, pc.places(), kind, Instant::now() + PLENTY).await;
            assert_eq!(result, Err(FetchError::Unavailable), "{kind:?}");
            assert_eq!((runs.is_going(), runs.next()), (false, None), "{kind:?}");
            assert_eq!(pc.starts(kind), 0);
            pc.assert_nothing_is_running();
        });
    }

    /// What goes wrong in a run.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Odd {
        Nothing,
        /// The watcher has said that something is wrong.
        Alarm,
        /// Another process is in the job, and the watcher sees it or not.
        Stranger,
        Unseen,
    }

    impl Odd {
        /// The other process, if there is one now. Whoever gets it has to close it.
        fn happen(self, job: HANDLE, events: &Events) -> Option<HANDLE> {
            use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
            match self {
                Self::Nothing => None,
                Self::Alarm => {
                    events.send(Event::UnexpectedChild).unwrap();
                    None
                }
                Self::Stranger | Self::Unseen => {
                    let other = suspended(&fake_cli());
                    assert_ne!(unsafe { AssignProcessToJobObject(job, other) }, 0);
                    Some(other)
                }
            }
        }
    }

    /// A process that does nothing. Unlike `Command`, it does not get what other tests have open: with
    /// one of their pipes, it would keep them waiting for the end of their output.
    fn suspended(exe: &Path) -> HANDLE {
        use std::os::windows::ffi::OsStrExt;
        let exe: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            let (mut start, mut made): (STARTUPINFOW, PROCESS_INFORMATION) =
                (std::mem::zeroed(), std::mem::zeroed());
            start.cb = size_of::<STARTUPINFOW>() as u32;
            let flags = CREATE_SUSPENDED | CREATE_NO_WINDOW;
            let (none, dir) = (std::ptr::null_mut(), std::ptr::null());
            let ok = CreateProcessW(
                exe.as_ptr(),
                none,
                dir as _,
                dir as _,
                0,
                flags,
                dir as _,
                dir,
                &start,
                &mut made,
            );
            assert_ne!(ok, 0);
            CloseHandle(made.hThread);
            made.hProcess
        }
    }

    /// Whatever has been seen or counted comes first, also if the program has never run. Only without
    /// that, a watcher that gets its first turn too late is an ordinary failure.
    #[test]
    fn a_program_that_never_ran_is_judged_like_any_other() {
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for odd in [Odd::Nothing, Odd::Alarm, Odd::Stranger, Odd::Unseen] {
                for moment in [
                    Moment::Suspended,
                    Moment::Watching,
                    Moment::Ready,
                    Moment::Resuming,
                ] {
                    cases.push((kind, odd, moment));
                }
            }
        }
        side_by_side(A_FEW, cases, |(kind, odd, moment)| async move {
            let case = format!("{kind:?} {odd:?} {moment:?}");
            let (k, o, m) = (kind as u8, odd as u8, moment as u8);
            let mut pc = Pc::answering(&format!("odd-{k}{o}{m}"), kind);
            let others = Arc::new(Mutex::new(Vec::new()));
            let made = others.clone();
            pc.places.hook.deaf = odd == Odd::Unseen;
            pc.places.hook.inside = Some(Arc::new(move |now, job, events| {
                if now != moment {
                    return;
                }
                let other = odd.happen(job, events);
                made.lock()
                    .unwrap()
                    .extend(other.map(|other| other as usize));
                if moment == Moment::Watching {
                    // Longer than anybody waits for it.
                    std::thread::sleep(Duration::from_millis(3250));
                }
            }));
            let runs = Runs::default();
            let result = run_of(&runs, pc.places(), kind, Instant::now() + PLENTY).await;
            let is_late = moment == Moment::Watching;
            match odd {
                Odd::Nothing if is_late => {
                    assert_eq!(result, Err(FetchError::Unavailable), "{case}");
                }
                Odd::Nothing => assert!(result.is_ok(), "{case}: {result:?}"),
                _ => assert_eq!(result, Err(FetchError::UnexpectedChild), "{case}"),
            }
            if is_late {
                assert_eq!((pc.starts(kind), runs.next()), (0, None), "{case}");
            }
            for other in others.lock().unwrap().drain(..) {
                let other = other as HANDLE;
                assert_eq!(unsafe { WaitForSingleObject(other, 10_000) }, 0, "{case}");
                unsafe { CloseHandle(other) };
            }
            pc.assert_nothing_is_running();
        });
    }

    #[tokio::test]
    async fn the_work_folder_must_still_be_empty_when_the_program_starts() {
        let mut pc = Pc::with_codex(
            "litter",
            &format!("litter\n{HELLO}{}until-closed\n", good_answer()),
        );
        let mut agy = Pc::with_agy("litter-agy", &agy_answer(0.8));
        let litter = r"local\tokusa\cli-work\litter.txt";
        for moment in [Moment::Checked, Moment::Suspended, Moment::Watching] {
            for (pc, codex) in [(&mut pc, true), (&mut agy, false)] {
                let file = pc.path(litter);
                let new = file.clone();
                pc.places.hook = Hook::when(moment, move || fs::write(&new, "mine").unwrap());
                let (result, starts) = match codex {
                    true => (pc.run().await, pc.note("starts")),
                    false => (pc.run_agy().await, pc.agy_note("starts")),
                };
                let refused = Err(FetchError::EnvironmentUnsupported);
                assert_eq!(result, refused, "{moment:?}, Codex: {codex}");
                assert_eq!(starts, "", "{moment:?}, Codex: {codex}: it never ran");
                assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
                fs::remove_file(&file).unwrap();
            }
        }
        agy.assert_nothing_is_running();
        // What appears once it runs does not matter until the next time.
        pc.places.hook = Hook::default();
        assert_eq!(used(pc.run().await), Ok(25.0));
        assert_eq!(pc.run().await, Err(FetchError::EnvironmentUnsupported));
        assert_eq!(pc.note("starts"), "x");
        pc.assert_nothing_is_running();
    }

    #[test]
    fn the_new_process_must_be_what_was_checked() {
        let pc = Pc::with_codex("image", &format!("{HELLO}{}until-closed\n", good_answer()));
        let other = pc.path(r"bin\codex.exe");
        pc.install(&other);
        fs::write(other.with_file_name("script"), "").unwrap();
        fs::create_dir(pc.path("empty")).unwrap();
        let exe = |path: &Path| Held::program(path).unwrap();
        let start = |exe: &Held, dir: &Held| {
            let launch = Launch {
                kind: CliKind::Codex,
                exe,
                args: codex::ARGS,
                env: &pc.places.child_env(CliKind::Codex)?,
                dir,
                run: &Runs::default().begin(Arc::new(|| 0), Gate::new(), None),
                watch: &Watch::default(),
                hook: Hook::default(),
            };
            let mut session = codex::Session::default();
            let deadline = Instant::now() + PLENTY;
            let none = Err(FetchError::Unavailable);
            execute(
                launch,
                deadline,
                Events::new(Watch::default()),
                codex::INITIALIZE,
                none,
                |line| session.receive(line, now_ms()),
            )
        };
        let work = pc.places.work_dir().unwrap();
        // Same content, but not the same file. Then the same for the folder.
        let wrong = exe(&pc.npm()).claiming(&other);
        assert_eq!(start(&wrong, &work), Err(FetchError::PathChanged));
        drop(wrong);
        assert!(!other.with_file_name("starts").exists());
        let wrong = pc.places.work_dir().unwrap().claiming(&pc.path("empty"));
        let refused = Err(FetchError::EnvironmentUnsupported);
        assert_eq!(start(&exe(&pc.npm()), &wrong), refused);
        assert_eq!(pc.note("starts"), "");
        assert_eq!(used(start(&exe(&pc.npm()), &work)), Ok(25.0));
        drop((wrong, work));
        pc.assert_nothing_is_running();
    }

    /// Runs without a pause until the last moment, so that the child appears around the result.
    #[test]
    fn a_child_at_the_last_moment_comes_before_every_result() {
        const ROUNDS: usize = 100;
        let refusal = json!({ "id": 2, "error": { "code": -32600, "message": "no" } });
        let start = "start helper.exe child\n";
        let cases = [
            (
                "last-good",
                format!("{HELLO}{}{start}", good_answer()),
                PLENTY,
            ),
            (
                "last-broken",
                format!("{HELLO}say {{\n{start}sleep 60000\n"),
                PLENTY,
            ),
            (
                "last-refused",
                format!("{HELLO}say {refusal}\n{start}"),
                PLENTY,
            ),
            (
                "last-timeout",
                format!("read\n{start}sleep 60000\n"),
                Duration::from_millis(1),
            ),
        ];
        std::thread::scope(|scope| {
            for (name, script, limit) in cases {
                scope.spawn(move || {
                    let mut pc = Pc::with_codex(name, &script);
                    pc.install(&pc.npm().with_file_name("helper.exe"));
                    fs::write(pc.npm().with_file_name("child"), "").unwrap();
                    let spawned = pc.npm().with_file_name("spawned");
                    let made = spawned.clone();
                    // The result is there. Only now it is certain that there was a child.
                    pc.places.hook = Hook::when(Moment::Decided, move || {
                        let give_up = Instant::now() + PLENTY;
                        while !made.exists() && Instant::now() < give_up {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    });
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .build()
                        .unwrap();
                    let mut limit = limit;
                    for round in 0..ROUNDS {
                        let mut result = runtime.block_on(pc.run_for(limit));
                        // Too short even to start. The shortest that is enough is wanted.
                        while result == Err(FetchError::Timeout) && !spawned.exists() {
                            limit += limit / 2;
                            result = runtime.block_on(pc.run_for(limit));
                        }
                        assert!(spawned.exists(), "{name} {round}");
                        assert_eq!(result, Err(FetchError::UnexpectedChild), "{name} {round}");
                        fs::remove_file(&spawned).unwrap();
                    }
                    drop(runtime);
                    pc.assert_nothing_is_running();
                });
            }
        });
    }

    #[tokio::test]
    async fn a_child_nobody_heard_of_comes_before_every_result() {
        let refusal = json!({ "id": 2, "error": { "code": -32600, "message": "no" } });
        for (name, end, limit) in [
            ("unheard-good", good_answer(), PLENTY),
            ("unheard-broken", "say {\nsleep 60000\n".to_string(), PLENTY),
            ("unheard-refused", format!("say {refusal}\n"), PLENTY),
            (
                "unheard-timeout",
                "sleep 60000\n".to_string(),
                Duration::from_millis(700),
            ),
        ] {
            let mut pc =
                Pc::with_codex(name, &format!("start-wait helper.exe child\n{HELLO}{end}"));
            pc.install(&pc.npm().with_file_name("helper.exe"));
            fs::write(pc.npm().with_file_name("child"), "").unwrap();
            pc.places.hook.deaf = true;
            let result = pc.run_for(limit).await;
            assert_eq!(result, Err(FetchError::UnexpectedChild), "{name}");
            pc.assert_nothing_is_running();
        }
    }

    #[tokio::test]
    async fn antigravity_is_asked_once_and_leaves_nothing_behind() {
        let mut pc = Pc::with_agy("agy-normal", &agy_answer(0.8));
        // Not passed on by itself, whatever the user has set.
        pc.set("AGY_CLI_DISABLE_AUTO_UPDATE", "MARK");
        pc.set("CODEX_HOME", pc.path("home"));
        let seen = pc.run_agy().await.unwrap();
        assert_eq!(seen.five_hour.unwrap().used_percent, 20.0);
        assert_eq!(pc.agy_note("starts"), "x");
        assert_eq!(pc.agy_note("args"), "usage --json");
        assert_eq!(pc.agy_note("own-folder"), "x");
        assert_eq!(pc.agy_note("no-update"), "x");
        assert_eq!(pc.agy_note("mark"), "");
        // Its input is closed, so it cannot wait for an answer.
        pc.agy_script("script", &format!("until-closed\n{}", agy_answer(0.7)));
        let seen = pc.run_agy().await.unwrap();
        assert_eq!(seen.five_hour.unwrap().used_percent, 30.0);
        pc.assert_nothing_is_running();
    }

    /// The conditions of a success: one document, a good end, nothing left over.
    #[tokio::test]
    async fn an_answer_of_antigravity_counts_only_with_a_good_end() {
        let good = agy_answer(0.8);
        for (name, script, expected) in [
            (
                "agy-exit",
                format!("{good}exit 3\n"),
                FetchError::Unavailable,
            ),
            ("agy-silent", String::new(), FetchError::InvalidData),
            (
                "agy-silent-exit",
                "exit 1\n".into(),
                FetchError::Unavailable,
            ),
            (
                "agy-text",
                format!("say hello\n{good}"),
                FetchError::InvalidData,
            ),
            ("agy-twice", good.repeat(2), FetchError::InvalidData),
            (
                "agy-endless",
                "noise 1100\n".into(),
                FetchError::InvalidData,
            ),
            (
                "agy-late",
                format!("{good}sleep 60000\n"),
                FetchError::Timeout,
            ),
            (
                "agy-status",
                good.replace("SUCCESS", "ERROR"),
                FetchError::Unavailable,
            ),
            // No answer to keep, so nothing is waited for either.
            (
                "agy-exit-child",
                format!("start agy.exe child\n{good}exit 3\n"),
                FetchError::Unavailable,
            ),
        ] {
            let pc = Pc::with_agy(name, &script);
            pc.agy_script("child", "sleep 60000\n");
            let limit = if name == "agy-late" { 1500 } else { 15_000 };
            let started = Instant::now();
            let result = pc.run_agy_for(Duration::from_millis(limit)).await;
            assert_eq!(result, Err(expected), "{name}");
            assert!(started.elapsed() < Duration::from_secs(5), "{name}");
            pc.assert_nothing_is_running();
        }
        // An answer spread over several lines, without a line end.
        let pc = Pc::with_agy(
            "agy-lines",
            &good[4..]
                .replace(',', ",\n")
                .lines()
                .map(|l| format!("say {l}\n"))
                .collect::<String>(),
        );
        assert!(pc.run_agy().await.is_ok());
        pc.agy_script("script", &format!("part {}", &good[4..]));
        assert!(pc.run_agy().await.is_ok());
        pc.assert_nothing_is_running();
    }

    #[tokio::test]
    async fn antigravity_may_start_itself_a_few_times() {
        let unexpected = Err(FetchError::UnexpectedChild);
        let alone = "start-console agy.exe";
        // Every one has a console of its own: four besides the program, and five console hosts.
        let chain = |n: usize| -> Vec<(String, String)> {
            let step = |i: usize| match i {
                _ if i == n => String::from("sleep 50\n"),
                _ => format!("start-console-wait agy.exe c{}\n", i + 1),
            };
            (1..=n).map(|i| (format!("c{i}"), step(i))).collect()
        };
        let one = |text: &str| vec![("child".to_string(), text.to_string())];
        for (name, start, scripts, expected) in [
            (
                "agy-once",
                "start-wait agy.exe child\n".to_string(),
                one("sleep 50\n"),
                Ok(20.0),
            ),
            (
                "agy-short",
                "start-wait agy.exe child\n".repeat(4),
                one(""),
                Ok(20.0),
            ),
            (
                "agy-short-5",
                "start-wait agy.exe child\n".repeat(5),
                one(""),
                unexpected,
            ),
            (
                "agy-siblings",
                // They have ended before the program does, however slow the PC is.
                format!("{}sleep 1000\n", format!("{alone} child\n").repeat(4)),
                one("sleep 200\n"),
                Ok(20.0),
            ),
            (
                "agy-siblings-5",
                format!("{alone} child\n").repeat(5),
                one("sleep 200\n"),
                unexpected,
            ),
            (
                "agy-chain",
                "start-console-wait agy.exe c1\n".into(),
                chain(4),
                Ok(20.0),
            ),
            (
                "agy-chain-5",
                "start-console-wait agy.exe c1\n".into(),
                chain(5),
                unexpected,
            ),
            // The one in the middle ends first. What it started still belongs to the family, and has
            // ended before the program does, also on a busy PC.
            (
                "agy-orphan",
                "start-wait agy.exe child\nsleep 1000\n".into(),
                vec![
                    ("child".into(), "start agy.exe last\n".into()),
                    ("last".into(), "sleep 50\nstart-wait agy.exe end\n".into()),
                    ("end".into(), String::new()),
                ],
                Ok(20.0),
            ),
            (
                "agy-elsewhere",
                "start copy\\agy.exe child\n".into(),
                one("sleep 60000\n"),
                unexpected,
            ),
            (
                "agy-other",
                "start helper.exe child\n".into(),
                one("sleep 60000\n"),
                unexpected,
            ),
            (
                "agy-false-host",
                "start conhost.exe child\n".into(),
                one("sleep 60000\n"),
                unexpected,
            ),
        ] {
            let pc = Pc::with_agy(name, &format!("{start}{}", agy_answer(0.8)));
            for copy in [r"copy\agy.exe", "helper.exe", "conhost.exe"] {
                pc.install(&pc.agy().with_file_name("x").with_file_name(copy));
            }
            for (script, text) in &scripts {
                pc.agy_script(script, text);
            }
            pc.agy_script(r"copy\child", "sleep 60000\n");
            let result = pc.run_agy().await;
            let used = result.map(|seen| seen.five_hour.unwrap().used_percent);
            assert_eq!(used, expected, "{name}");
            pc.assert_nothing_is_running();
        }
    }

    #[tokio::test]
    async fn what_antigravity_leaves_behind_gets_half_a_second() {
        let start = format!("start agy.exe child\n{}", agy_answer(0.8));
        for (name, child, expected) in [
            ("grace-short", "sleep 100\n", None),
            ("grace-long", "sleep 60000\n", Some(FetchError::Unavailable)),
            (
                "grace-other",
                "sleep 100\nstart helper.exe last\n",
                Some(FetchError::UnexpectedChild),
            ),
        ] {
            let mut pc = Pc::with_agy(name, &start);
            pc.install(&pc.agy().with_file_name("helper.exe"));
            // How long it takes to start the others depends on the PC, so no time passes meanwhile.
            if name != "grace-long" {
                pc.set_watch();
            }
            pc.agy_script("child", child);
            pc.agy_script("last", "");
            let started = Instant::now();
            assert_eq!(pc.run_agy().await.err(), expected, "{name}");
            assert!(started.elapsed() < Duration::from_secs(5), "{name}");
            pc.assert_nothing_is_running();
        }
        // The time for the whole request is not extended by it.
        let mut pc = Pc::with_agy("grace-deadline", &start);
        pc.agy_script("child", "sleep 60000\n");
        let set = pc.set_watch();
        let deadline = *set.lock().unwrap() + Duration::from_millis(400);
        pc.interfere(move |now| {
            if now == Moment::RootEnded {
                *set.lock().unwrap() = deadline;
            }
        });
        let result = run_until(pc.places(), CliKind::Antigravity, deadline).await;
        assert_eq!(result, Err(FetchError::Unavailable));
        pc.assert_nothing_is_running();
    }

    /// What it left behind was allowed, or it has just failed. Something else that is wrong still
    /// comes first, also if that is known only at the very end.
    #[test]
    fn an_ordinary_failure_hides_nothing_unexpected() {
        let mut cases = Vec::new();
        for (kind, leaves) in [
            (CliKind::Claude, false),
            (CliKind::Codex, false),
            (CliKind::Antigravity, false),
            (CliKind::Antigravity, true),
        ] {
            for (odd, moment) in [
                (Odd::Nothing, Moment::Decided),
                (Odd::Alarm, Moment::Decided),
                (Odd::Stranger, Moment::Decided),
                (Odd::Unseen, Moment::Decided),
                (Odd::Alarm, Moment::Ending),
                (Odd::Alarm, Moment::Reaped),
                // Here the watcher itself fails.
                (Odd::Nothing, Moment::Watched),
            ] {
                cases.push((kind, leaves, odd, moment));
            }
        }
        side_by_side(A_FEW, cases, |(kind, leaves, odd, moment)| async move {
            let case = format!("{kind:?} {leaves} {odd:?} {moment:?}");
            let (k, o, m) = (kind as u8, odd as u8, moment as u8);
            let mut pc = Pc::answering(&format!("fails-{k}{o}{m}{leaves}"), kind);
            let script = pc.exe(kind).with_file_name("script");
            if leaves {
                pc.agy_script("child", "sleep 60000\n");
                let answer = agy_answer(0.8);
                fs::write(script, format!("start agy.exe child\n{answer}")).unwrap();
            } else {
                fs::write(script, "exit 3\n").unwrap();
            }
            pc.places.hook.deaf = odd == Odd::Unseen;
            let fails = moment == Moment::Watched;
            pc.interfere_oddly(Arc::new(Mutex::new(Some((odd, moment)))), move |now| {
                if fails && now == Moment::Watched {
                    std::panic::resume_unwind(Box::new("the watcher fails"));
                }
            });
            let runs = Runs::default();
            let result = run_of(&runs, pc.places(), kind, Instant::now() + PLENTY).await;
            let expected = match odd {
                Odd::Nothing if !fails => FetchError::Unavailable,
                _ => FetchError::UnexpectedChild,
            };
            assert_eq!(result, Err(expected), "{case}");
            pc.assert_nothing_is_running();
        });
    }

    #[tokio::test]
    async fn dropping_the_request_ends_antigravity_and_what_it_started() {
        let pc = Pc::with_agy("agy-cancel", "start agy.exe child\nsleep 60000\n");
        pc.agy_script("child", "sleep 60000\n");
        let deadline = Instant::now() + PLENTY;
        let request = tokio::spawn(run_until(pc.places(), CliKind::Antigravity, deadline));
        while pc.agy_note("spawned").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        pc.assert_nothing_is_running();
    }

    /// What `claude -p "/usage" …` answers, cut down to one limit.
    pub fn claude_answer(used: f64) -> String {
        let limit =
            json!({ "kind": "weekly_all", "percent": used, "resets_at": null, "scope": null });
        let report = json!({ "session": {}, "rate_limits": { "limits": [limit] } });
        [
            json!({ "type": "system", "subtype": "init", "session_id": "MARK", "cwd": "MARK" }),
            json!({ "type": "assistant", "message": { "content": [] }, "usage_report": report }),
            json!({ "type": "result", "subtype": "success", "is_error": false, "num_turns": 0 }),
        ]
        .map(|event| format!("say {event}\n"))
        .concat()
    }

    #[tokio::test]
    async fn claude_is_asked_with_exactly_these_arguments_and_variables() {
        let mut pc = Pc::new("claude 공백 있는");
        pc.install(&pc.claude());
        pc.claude_script(&format!("until-closed\n{}", claude_answer(12.5)));
        assert_eq!(pc.places.connect(CliKind::Claude, None), Ok(()));
        assert_eq!(used(pc.run_claude().await), Ok(12.5));
        assert_eq!(pc.claude_note("starts"), "x");
        assert_eq!(pc.claude_note("input"), "", "its input is closed");
        assert_eq!(pc.claude_note("own-folder"), "x");
        let args = concat!(
            r#"["-p", "/usage", "--output-format", "stream-json", "--verbose", "--safe-mode", "#,
            r#""--no-session-persistence", "--strict-mcp-config", "--tools", "", "#,
            r#""--permission-prompts", "none", "--max-turns", "1"]"#,
            "\n"
        );
        assert_eq!(pc.claude_note("each-arg"), args);
        let mut fixed: Vec<_> = CLAUDE_FIXED.iter().map(|(name, _)| *name).collect();
        fixed.sort_unstable();
        let set = pc.claude_note("ones");
        let mut set: Vec<_> = set.lines().collect();
        set.sort_unstable();
        assert_eq!(set, fixed);
        let names = pc.claude_note("names");
        for name in ["CLAUDE_CONFIG_DIR", "DISABLE_TELEMETRY", "DO_NOT_TRACK"] {
            assert!(!names.contains(name), "{name} is not made up");
        }

        // What the user has set is passed on, and nothing else of this app or of others.
        let account = pc.path("home").join("own account 계정");
        fs::create_dir_all(&account).unwrap();
        pc.set("CLAUDE_CONFIG_DIR", &account);
        pc.set("DISABLE_TELEMETRY", "yes");
        pc.set("DO_NOT_TRACK", "0");
        pc.set("CODEX_HOME", pc.path("home"));
        for name in ["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDECODE"] {
            pc.set(name, "MARK");
        }
        assert_eq!(used(pc.run_claude().await), Ok(12.5));
        assert_eq!(pc.claude_note("own-account"), "x");
        assert_eq!(pc.claude_note("mark"), "");
        let names = pc.claude_note("names");
        let names: Vec<_> = names.lines().last().unwrap().split(' ').collect();
        assert!(names.contains(&"DISABLE_TELEMETRY") && names.contains(&"DO_NOT_TRACK"));
        assert!(!names.contains(&"CODEX_HOME"));
        // They are for this program only.
        for kind in TWO_CLIS {
            let env = pc.places.child_env(kind).ok().unwrap().0;
            let own = |name: &str| name.contains("CLAUDE") || name.contains("DISABLE_TELEMETRY");
            assert!(!env.iter().any(|(name, _)| own(name)), "{kind:?}");
        }
        for (name, _) in CLAUDE_FIXED {
            assert!(!pc.places.env.iter().any(|(known, _)| *known == name));
        }
        pc.assert_nothing_is_running();
    }

    #[tokio::test]
    async fn an_environment_that_keeps_claude_from_answering_starts_nothing() {
        let mut pc = Pc::with_claude("claude-env", &claude_answer(1.0));
        let quiet = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
        for value in ["0", "false", "1", " "] {
            pc.set(quiet, value);
            let restricted = FetchError::TrafficRestricted;
            assert_eq!(pc.run_claude().await, Err(restricted), "{value:?}");
            assert_eq!(pc.places.obstacle(CliKind::Claude, true), Some(restricted));
            assert_eq!(pc.places.obstacle(CliKind::Claude, false), Some(restricted));
            pc.unset_last();
        }
        let file = pc.path("file");
        fs::write(&file, "").unwrap();
        let (real, link) = (pc.path("real"), pc.path("link"));
        junction(&link, &real);
        let inner = link.join("inner");
        fs::create_dir_all(real.join("inner")).unwrap();
        for folder in [
            "".into(),
            "relative".into(),
            r"\\localhost\share".into(),
            pc.path("none"),
            file,
            link.clone(),
            inner,
        ] {
            pc.set("CLAUDE_CONFIG_DIR", &folder);
            let refused = FetchError::EnvironmentUnsupported;
            assert_eq!(pc.run_claude().await, Err(refused), "{folder:?}");
            assert_eq!(pc.places.obstacle(CliKind::Claude, false), Some(refused));
            pc.unset_last();
        }
        assert!(!pc.path("none").exists(), "it is not made");
        assert_eq!(pc.claude_note("starts"), "");
        // An empty one says nothing, and neither concerns the others.
        pc.set(quiet, "");
        assert_eq!(pc.places.obstacle(CliKind::Claude, true), None);
        assert_eq!(used(pc.run_claude().await), Ok(1.0));
        assert!(
            !pc.claude_note("names").contains(quiet),
            "nor is it passed on"
        );
        pc.set(quiet, "1");
        assert!(TWO_CLIS
            .iter()
            .all(|&kind| pc.places.child_env(kind).is_ok()));
        pc.assert_nothing_is_running();
    }

    #[tokio::test]
    async fn only_a_known_version_of_claude_is_run() {
        let pc = Pc::with_claude("claude-version", &claude_answer(1.0));
        for (version, fine) in [
            ([2, 1, 357, 9], false),
            ([1, 99, 999, 0], false),
            ([2, 0, 999, 0], false),
            ([0, 0, 0, 0], false),
            ([2, 1, 358, 0], true),
            ([2, 1, 359, 0], true),
            ([3, 0, 0, 0], true),
        ] {
            set_version(&pc.claude(), version);
            let obstacle = (!fine).then_some(FetchError::Unsupported);
            assert_eq!(
                pc.places.obstacle(CliKind::Claude, true),
                obstacle,
                "{version:?}"
            );
            let before = pc.claude_note("starts").len();
            assert_eq!(pc.run_claude().await.err(), obstacle, "{version:?}");
            let runs = pc.claude_note("starts").len() - before;
            assert_eq!(runs, usize::from(fine), "{version:?}");
            assert_eq!(pc.places.has_newer_claude(), version > CLAUDE_FROM);
        }
        // Without any version in it.
        fs::copy(fake_cli(), pc.claude()).unwrap();
        assert_eq!(pc.run_claude().await, Err(FetchError::Unsupported));
        pc.assert_nothing_is_running();
    }

    #[tokio::test]
    async fn claude_is_looked_for_in_one_place_and_a_picked_one_stays() {
        let pc = Pc::new("claude-place");
        let kind = CliKind::Claude;
        let missing = Err(ConnectError::NotFound(FetchError::MissingCli));
        for other in [
            r"roaming\npm\claude.exe",
            r"home\.local\bin\claude-old.exe",
            r"home\.claude\local\claude.exe",
            r"local\Programs\claude\claude.exe",
        ] {
            pc.install(&pc.path(other));
        }
        assert_eq!(pc.places.connect(kind, None), missing);
        let picked = pc.path(r"bin\내 도구\claude.exe");
        pc.install(&picked);
        fs::write(picked.with_file_name("script"), claude_answer(3.0)).unwrap();
        assert!(pc.places.choose(kind, &picked, None, || ()).ok);
        assert_eq!(used(pc.run_claude().await), Ok(3.0));
        // One turns up in the usual place later. Nobody has chosen that.
        pc.install(&pc.claude());
        pc.claude_script(&claude_answer(4.0));
        assert_eq!(used(pc.run_claude().await), Ok(3.0));
        fs::remove_file(&picked).unwrap();
        assert_eq!(pc.run_claude().await, Err(FetchError::PathChanged));
        assert_eq!(
            pc.places.obstacle(CliKind::Claude, true),
            Some(FetchError::PathChanged)
        );
        assert_eq!(pc.claude_note("starts"), "");
        assert!(pc.places.reset(kind, None, || ()).unwrap().ok);
        assert_eq!(used(pc.run_claude().await), Ok(4.0));

        // The folder in the usual place leads somewhere else.
        let bin = pc.claude().parent().unwrap().to_path_buf();
        let moved = pc.path("moved");
        fs::rename(&bin, &moved).unwrap();
        junction(&bin, &moved);
        assert_eq!(pc.run_claude().await, Err(FetchError::PathChanged));
        pc.assert_nothing_is_running();
    }

    /// Leaves everything that is checked as it was, but Windows takes it for a program of a later
    /// Windows and refuses to start it.
    pub fn spoil(exe: &Path) {
        let mut bytes = fs::read(exe).unwrap();
        let header = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;
        // IMAGE_OPTIONAL_HEADER, MajorSubsystemVersion
        bytes[header + 24 + 48..][..2].copy_from_slice(&99u16.to_le_bytes());
        fs::write(exe, bytes).unwrap();
    }

    /// Makes it a program for the other kind of processor.
    pub fn for_another_machine(exe: &Path) {
        let mut bytes = fs::read(exe).unwrap();
        let header = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;
        let machine = u16::from_le_bytes([bytes[header + 4], bytes[header + 5]]);
        let other = match machine {
            IMAGE_FILE_MACHINE_AMD64 => IMAGE_FILE_MACHINE_ARM64,
            _ => IMAGE_FILE_MACHINE_AMD64,
        };
        bytes[header + 4..][..2].copy_from_slice(&other.to_le_bytes());
        fs::write(exe, bytes).unwrap();
    }

    /// The user has settled nothing if the choice cannot be read back.
    #[test]
    fn a_choice_that_was_not_saved_does_not_end_a_refusal() {
        let pc = Pc::with_agy("refused-unsaved", "");
        let (places, kind) = (pc.places(), CliKind::Antigravity);
        let exe = places.would_run(kind).unwrap();
        let refused = Some(places.refuse_start(kind, &Gate::new()));
        assert_eq!(places.obstacle(kind, true), refused);

        let file = pc.path(r"local\tokusa\cli-paths.json");
        let good = fs::read_to_string(&file).unwrap();
        let mut paths: serde_json::Value = serde_json::from_str(&good).unwrap();
        paths["codex"] = serde_json::json!({ "kind": "strange" });
        let strange = paths.to_string();
        fs::write(&file, &strange).unwrap();
        assert!(places.reset(kind, None, || ()).is_err());
        assert!(!places.choose(kind, &exe, None, || ()).ok);
        assert_eq!(places.obstacle(kind, true), Some(FetchError::PathChanged));
        fs::write(&file, &good).unwrap();
        assert_eq!(places.obstacle(kind, true), refused);
        assert!(places.choose(kind, &exe, None, || ()).ok);
        assert_eq!(places.obstacle(kind, true), None);
    }

    /// Puts another program in the place of one that may be running, as an update does.
    fn update(exe: &Path, new: &Path) {
        fs::rename(exe, exe.with_extension("old")).unwrap();
        fs::rename(new, exe).unwrap();
    }

    #[tokio::test]
    async fn an_update_of_claude_is_checked_and_then_run() {
        let mut pc = Pc::with_claude("claude-update", &claude_answer(5.0));
        assert!(pc.run_claude().await.is_ok());
        let made = |name: &str, version| {
            let new = pc.path("bin").join(name).join("claude.exe");
            pc.install(&new);
            set_version(&new, version);
            new
        };
        let news = [
            made("a", [2, 1, 360, 0]),
            made("b", [2, 1, 361, 0]),
            made("c", [2, 1, 300, 0]),
        ];
        let [newer, newest, older] = news;
        // Between two runs: the new one is checked like the first, and nobody has to choose again.
        update(&pc.claude(), &newer);
        assert_eq!(used(pc.run_claude().await), Ok(5.0));
        assert_eq!(pc.claude_note("starts"), "xx");

        // From the check to the end of a run, the file cannot be moved away.
        for moment in [Moment::Checked, Moment::Suspended, Moment::Reading] {
            let exe = pc.claude();
            pc.places.hook = Hook::when(moment, move || {
                assert!(fs::rename(&exe, exe.with_extension("away")).is_err());
            });
            assert_eq!(used(pc.run_claude().await), Ok(5.0), "{moment:?}");
        }

        // Should it happen all the same: that answer is lost, and the next run is a normal one.
        let mut starts = pc.claude_note("starts").len();
        let gone = |pc: &Pc| fs::remove_file(pc.claude().with_extension("old")).unwrap();
        for (new, seen, next) in [
            (Some(newest), FetchError::Unavailable, Ok(5.0)),
            // Too old, or not there: nothing is run any more.
            (
                Some(older),
                FetchError::Unsupported,
                Err(FetchError::Unsupported),
            ),
            (None, FetchError::PathChanged, Err(FetchError::PathChanged)),
        ] {
            gone(&pc);
            let exe = pc.claude();
            pc.places.hook = Hook::when(Moment::LetGo, move || match &new {
                Some(new) => update(&exe, new),
                None => fs::rename(&exe, exe.with_extension("old")).unwrap(),
            });
            pc.places.hook.swapped = true;
            set_version(&pc.claude(), CLAUDE_FROM);
            assert_eq!(pc.run_claude().await, Err(seen));
            starts += 1;
            pc.places.hook = Hook::default();
            assert_eq!(used(pc.run_claude().await), next);
            starts += usize::from(next.is_ok());
            assert_eq!(pc.claude_note("starts").len(), starts, "{seen:?}");
        }
        pc.assert_nothing_is_running();
    }

    #[tokio::test]
    async fn an_answer_of_claude_counts_only_with_a_good_end() {
        let good = claude_answer(8.0);
        let (first, rest) = good.split_once('\n').unwrap();
        for (name, script, expected) in [
            ("fine", good.clone(), None),
            ("crlf", good.replace("say ", "say-crlf "), None),
            (
                "news",
                format!("{first}\nsay {{\"type\":\"news\"}}\n{rest}"),
                None,
            ),
            (
                "exit",
                format!("{good}exit 3\n"),
                Some(FetchError::Unavailable),
            ),
            (
                "silent",
                String::new(),
                Some(FetchError::UnsupportedResponse),
            ),
            (
                "silent-exit",
                "exit 1\n".into(),
                Some(FetchError::Unavailable),
            ),
            (
                "half",
                format!("{first}\n"),
                Some(FetchError::UnsupportedResponse),
            ),
            (
                "cut",
                format!("{good}part {{\"type\":"),
                Some(FetchError::InvalidData),
            ),
            (
                "text",
                format!("say hello\n{good}"),
                Some(FetchError::InvalidData),
            ),
            (
                "bytes",
                format!("{good}raw ff0a\n"),
                Some(FetchError::InvalidData),
            ),
            (
                "long",
                format!("bytes 300000\n{good}"),
                Some(FetchError::InvalidData),
            ),
            (
                "endless",
                format!("say {}\n", json!({ "type": "news", "x": "n".repeat(1000) })).repeat(1100),
                Some(FetchError::InvalidData),
            ),
            (
                "late",
                format!("{good}sleep 60000\n"),
                Some(FetchError::Timeout),
            ),
            (
                "asks",
                format!("{first}\nsay {{\"type\":\"control_request\"}}\nsleep 60000\n"),
                Some(FetchError::UnsupportedResponse),
            ),
            (
                "late-report",
                format!("{good}say {{\"type\":\"x\",\"usage_report\":{{}}}}\n"),
                Some(FetchError::UnsupportedResponse),
            ),
            ("tells", format!("complain 5000\ntell MARK\n{good}"), None),
            // Whatever it starts, even itself or a false console host, ends everything.
            (
                "child",
                format!("start claude.exe child\n{good}"),
                Some(FetchError::UnexpectedChild),
            ),
            (
                "short-child",
                format!("start-wait claude.exe short\n{good}"),
                Some(FetchError::UnexpectedChild),
            ),
            (
                "helper",
                format!("start helper.exe child\n{good}"),
                Some(FetchError::UnexpectedChild),
            ),
            (
                "false-host",
                format!("start conhost.exe child\n{good}exit 3\n"),
                Some(FetchError::UnexpectedChild),
            ),
        ] {
            let pc = Pc::with_claude(&format!("claude-{name}"), &script);
            for copy in ["helper.exe", "conhost.exe"] {
                pc.install(&pc.claude().with_file_name(copy));
            }
            for (script, text) in [("child", "sleep 60000\n"), ("short", "")] {
                fs::write(pc.claude().with_file_name(script), text).unwrap();
            }
            let limit = if name == "late" { 1500 } else { 15_000 };
            let started = Instant::now();
            let result = pc.run_claude_for(Duration::from_millis(limit)).await;
            assert_eq!(result.err(), expected, "{name}");
            assert!(started.elapsed() < Duration::from_secs(6), "{name}");
            assert!(!format!("{result:?}").contains("MARK"), "{name}");
            pc.assert_nothing_is_running();
        }
    }

    #[test]
    fn claude_has_one_console_host_of_its_own_at_most() {
        use Program::{ConsoleHost, Itself, Other};
        let host = |pid, parent, created| process(ConsoleHost, pid, parent, created);
        let mut claude = family(CliKind::Claude);
        assert!(claude.admit(&host(2, 1, 20)));
        assert!(!claude.admit(&host(3, 1, 21)), "a second one");
        for wrong in [
            host(2, 77, 20),
            host(2, 1, 9),
            process(Itself, 2, 1, 20),
            process(Other, 2, 1, 20),
        ] {
            assert!(!family(CliKind::Claude).admit(&wrong));
        }
    }

    fn process(program: Program, pid: u32, parent: u32, created: u64) -> Child {
        let instance = Instance {
            pid,
            created,
            ended: None,
        };
        Child {
            program,
            instance,
            parent,
        }
    }

    fn family(kind: CliKind) -> Family {
        Family::new(kind, process(Program::Itself, 1, 0, 10).instance)
    }

    #[test]
    fn a_family_has_four_programs_and_five_console_hosts_at_most() {
        use Program::{ConsoleHost, Itself, Other};
        for order in [[Itself, ConsoleHost], [ConsoleHost, Itself]] {
            let mut family = family(CliKind::Antigravity);
            let mut pid = 1;
            for program in order {
                let most = if program == Itself { 4 } else { 5 };
                for n in 0..7 {
                    pid += 1;
                    let fine = family.admit(&process(program, pid, 1, 20));
                    assert_eq!(fine, n < most, "{program:?} {n}");
                }
            }
        }
        // As measured: the program and one console host. Something else is never allowed.
        let mut one = family(CliKind::Antigravity);
        assert!(one.admit(&process(ConsoleHost, 2, 1, 20)));
        assert!(!one.admit(&process(Other, 3, 1, 20)));
        // Codex: any number of console hosts, whoever started them, and nothing else.
        let mut codex = family(CliKind::Codex);
        for pid in 2..40 {
            assert!(codex.admit(&process(ConsoleHost, pid, 77, 20)));
        }
        assert!(!codex.admit(&process(Itself, 50, 1, 20)));
        assert!(!codex.admit(&process(Other, 51, 1, 20)));
    }

    #[test]
    fn every_member_needs_a_parent_that_lived_when_it_began() {
        use Program::{ConsoleHost, Itself};
        let mut agy = family(CliKind::Antigravity);
        assert!(agy.admit(&process(Itself, 2, 1, 20)));
        assert!(agy.admit(&process(ConsoleHost, 3, 2, 21)));
        for (pid, parent, created, why) in [
            (4, 3, 30, "a console host starts nothing"),
            (4, 9, 30, "unknown parent"),
            (4, 1, 9, "older than its parent"),
            (4, 2, 19, "older than its parent"),
            (2, 1, 20, "seen before"),
        ] {
            let child = process(Itself, pid, parent, created);
            assert!(!agy.admit(&child), "{why}");
        }
        // Number 2 ends. What it started before that is still judged by what is known about it.
        agy.note_ends(|pid, created| ((pid, created) == (2, 20)).then_some(40));
        assert!(agy.admit(&process(Itself, 5, 2, 40)));
        assert!(!agy.admit(&process(Itself, 6, 2, 41)), "it had ended");
        // The same id later is another process, and only this one can be the parent then.
        assert!(agy.admit(&process(Itself, 2, 1, 50)));
        assert!(agy.admit(&process(ConsoleHost, 7, 2, 51)));
        assert!(!agy.admit(&process(ConsoleHost, 8, 2, 45)));
    }

    #[test]
    fn a_program_is_known_by_its_place_and_its_file() {
        let pc = Pc::with_agy("which", "");
        let exe = Held::program(&pc.agy()).unwrap();
        let copy = pc.agy().with_file_name("copy.exe");
        fs::copy(pc.agy(), &copy).unwrap();
        let name = pc.agy().with_file_name("name.exe");
        fs::hard_link(pc.agy(), &name).unwrap();
        let programs = Programs::new(&exe).unwrap();
        let which = |path: &Path| programs.which(Place::of(path).as_ref());
        assert_eq!(which(&pc.agy()), Program::Itself);
        assert_eq!(which(&copy), Program::Other, "another file");
        assert_eq!(which(&name), Program::Other, "the same file somewhere else");
        let elsewhere = Place::of(&pc.agy()).unwrap().on_another_volume();
        assert_eq!(programs.which(Some(&elsewhere)), Program::Other);
        assert_eq!(programs.which(None), Program::Other);
        let at = Held::program(&copy).unwrap().claiming(&pc.agy());
        let same_path = Some(at.place());
        assert_eq!(programs.which(same_path), Program::Other, "same path only");

        let system = PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32");
        assert_eq!(which(&system.join("conhost.exe")), Program::ConsoleHost);
        let upper = system.to_str().unwrap().to_uppercase();
        let upper = PathBuf::from(upper).join("CONHOST.EXE");
        assert_eq!(which(&upper), Program::ConsoleHost);
        assert_eq!(which(&system.join("cmd.exe")), Program::Other);
        pc.install(&pc.agy().with_file_name("conhost.exe"));
        let false_host = pc.agy().with_file_name("conhost.exe");
        assert_eq!(which(&false_host), Program::Other);
    }

    #[tokio::test]
    async fn dropping_the_request_ends_the_program() {
        let pc = Pc::with_codex("cancel", "read\nsleep 60000\n");
        let deadline = Instant::now() + PLENTY;
        let request = tokio::spawn(run_until(pc.places(), CliKind::Codex, deadline));
        while pc.note("input").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            fs::remove_file(pc.npm()).is_err(),
            "a running program cannot be deleted"
        );
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        pc.assert_nothing_is_running();
    }

    #[tokio::test]
    async fn nothing_starts_without_a_usable_choice() {
        let mut pc = Pc::with_codex("no-choice", "");
        let refused = Err(FetchError::EnvironmentUnsupported);

        // The work folder is ours alone, and its content is never removed.
        let ours = pc.path(r"local\tokusa");
        let work = ours.join("cli-work");
        fs::create_dir_all(&work).unwrap();
        let mine = work.join("mine.txt");
        fs::write(&mine, "keep").unwrap();
        assert_eq!(pc.run().await, refused);
        assert!(std::process::Command::new("attrib")
            .args(["+h", "+s"])
            .arg(&mine)
            .status()
            .unwrap()
            .success());
        assert_eq!(pc.run().await, refused, "a hidden file counts");
        assert_eq!(fs::read_to_string(&mine).unwrap(), "keep");
        fs::remove_dir_all(&work).unwrap();
        junction(&work, &pc.path("elsewhere"));
        assert_eq!(pc.run().await, refused);
        fs::remove_dir(&work).unwrap();
        fs::write(&work, "").unwrap();
        assert_eq!(pc.run().await, refused);
        fs::remove_file(&work).unwrap();
        // The folder around it is a link: nothing is made behind it.
        let moved = pc.path("moved");
        fs::rename(&ours, &moved).unwrap();
        junction(&ours, &moved);
        assert_eq!(pc.run().await, refused);
        assert!(!moved.join("cli-work").exists());
        fs::remove_dir(&ours).unwrap();
        fs::rename(&moved, &ours).unwrap();

        // No right to look into the folder, or to make it: also refused, and nothing is lost.
        let icacls = |args: [&str; 2]| {
            let done = std::process::Command::new("icacls")
                .arg(if work.exists() { &work } else { &ours })
                .args(args)
                .output();
            assert!(done.unwrap().status.success());
        };
        fs::create_dir_all(&work).unwrap();
        fs::write(&mine, "keep").unwrap();
        icacls(["/deny", "*S-1-1-0:(RD)"]);
        assert!(fs::read_dir(&work).is_err());
        assert_eq!(pc.run().await, refused);
        assert_eq!(fs::read_to_string(&mine).unwrap(), "keep");
        icacls(["/remove:d", "*S-1-1-0"]);
        fs::remove_dir_all(&work).unwrap();
        icacls(["/deny", "*S-1-1-0:(AD)"]);
        assert_eq!(pc.run().await, refused);
        assert!(!work.exists());
        icacls(["/remove:d", "*S-1-1-0"]);

        // A home that cannot be used does not fall back to the default one.
        for home in ["relative", r"C:\tokusa-test-no-such-folder"] {
            pc.set("CODEX_HOME", home);
            assert_eq!(pc.run().await, refused);
            pc.unset_last();
        }

        // A damaged file, no choice, a lost program: no search, although others are installed.
        pc.install(&pc.standalone());
        pc.install(&pc.vendor());
        let file = pc.places.cli_paths.clone().unwrap();
        let saved = fs::read(&file).unwrap();
        for text in [
            "{",
            r#"{"codex":{"kind":"known","locationId":"agyLocal"}}"#,
            "{}",
        ] {
            fs::write(&file, text).unwrap();
            assert_eq!(pc.run().await, Err(FetchError::PathChanged), "{text}");
        }
        fs::write(&file, &saved).unwrap();
        fs::remove_file(pc.npm()).unwrap();
        assert_eq!(pc.run().await, Err(FetchError::PathChanged));
        assert_eq!(fs::read(&file).unwrap(), saved);

        assert_eq!(pc.note("starts"), "");
        for exe in [pc.standalone(), pc.vendor()] {
            assert!(!exe.with_file_name("starts").exists());
        }
        // Installed, but not chosen: it is not run either.
        pc.install(&pc.agy());
        assert_eq!(pc.run_agy().await, Err(FetchError::PathChanged));
        assert_eq!(pc.agy_note("starts"), "");
        pc.assert_nothing_is_running();
    }

    #[test]
    fn known_locations_are_searched_in_order() {
        let pc = Pc::new("order");
        let find = || found(&pc, CliKind::Codex);
        assert_eq!(find(), Err(FetchError::MissingCli));
        // Leftovers of an update and wrappers are not installations.
        for name in [".codex-win32-x64-a1b2", ".codex.exe-old"] {
            pc.install(
                &pc.path(r"roaming\npm\node_modules\@openai")
                    .join(name)
                    .join("codex.exe"),
            );
        }
        fs::write(pc.path(r"roaming\npm\codex.cmd"), "").unwrap();
        assert_eq!(find(), Err(FetchError::MissingCli));
        assert_eq!(
            pc.places.connect(CliKind::Codex, None),
            Err(ConnectError::NotFound(FetchError::MissingCli))
        );
        assert!(!pc.places.cli_paths.as_ref().unwrap().exists());

        for exe in [pc.vendor(), pc.npm(), pc.standalone()] {
            pc.install(&exe);
            assert_eq!(find(), Ok(exe));
        }
        // The first one exists but cannot be used: say so instead of running the next one.
        fs::write(pc.standalone(), "not a program").unwrap();
        assert_eq!(find(), Err(FetchError::PathChanged));

        let agy = pc.path(r"local\agy\bin\agy.exe");
        assert_eq!(
            found(&pc, CliKind::Antigravity),
            Err(FetchError::MissingCli)
        );
        pc.install(&agy);
        assert_eq!(found(&pc, CliKind::Antigravity), Ok(agy));
    }

    #[test]
    fn connecting_searches_and_a_failed_reset_keeps_the_choice() {
        let pc = Pc::new("keep");
        let kind = CliKind::Codex;
        let known = |location| Ok(Some(CliLocation::Known(location)));
        let (npm, vendor) = (KnownLocation::CodexNpm, KnownLocation::CodexNpmVendor);
        // What is left from an earlier connection is no choice, not even while it still works.
        let left = CliLocation::Manual(pc.path(r"bin\codex.exe"));
        pc.install(&pc.path(r"bin\codex.exe"));
        pc.places.save(kind, &left, None).unwrap();
        assert_eq!(
            pc.places.connect(kind, None),
            Err(ConnectError::NotFound(FetchError::MissingCli))
        );
        pc.install(&pc.vendor());
        assert_eq!(pc.places.connect(kind, None), Ok(()));
        assert!(pc.places.saved(kind) == known(vendor));

        pc.install(&pc.npm());
        assert_eq!(
            pc.places.reset(kind, None, || ()),
            Ok(ChoiceResult {
                ok: true,
                installation: Some("codexNpm"),
                notice: None
            })
        );
        assert!(pc.places.saved(kind) == known(npm));
        // Nothing usable is found: the choice stays, and still nothing else is run for it.
        fs::remove_file(pc.vendor()).unwrap();
        fs::remove_file(pc.npm()).unwrap();
        let missing = Err(ConnectError::NotFound(FetchError::MissingCli));
        assert_eq!(pc.places.reset(kind, None, || ()), missing);
        assert!(pc.places.saved(kind) == known(npm));
        // Found, but it cannot be saved: the same.
        pc.install(&pc.vendor());
        let file = pc.places.cli_paths.clone().unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&file)
            .unwrap();
        assert_eq!(
            pc.places.reset(kind, None, || ()),
            Err(ConnectError::NotSaved)
        );
        assert_eq!(
            pc.places
                .choose(kind, &pc.path(r"bin\codex.exe"), None, || ()),
            ChoiceResult::unsaved()
        );
        assert_eq!(pc.places.connect(kind, None), Err(ConnectError::NotSaved));
        drop(lock);
        assert!(pc.places.saved(kind) == known(npm));

        assert_eq!(pc.places.forget(kind), Ok(()));
        assert!(pc.places.saved(kind) == Ok(None));
        let nowhere = Places {
            cli_paths: None,
            ..Arc::into_inner(pc.places()).unwrap()
        };
        assert_eq!(nowhere.connect(kind, None), Err(ConnectError::NotSaved));
        assert_eq!(nowhere.forget(kind), Ok(()));
    }

    #[test]
    fn links_must_stay_inside_the_installation() {
        let mut pc = Pc::new("links");
        let kind = CliKind::Codex;
        let bin = pc.standalone().parent().unwrap().to_path_buf();
        // How the official installer sets it up.
        let packages = pc.path(r"home\.codex\packages\standalone");
        let release = packages.join(r"releases\1.0.0\bin");
        pc.install(&release.join("codex.exe"));
        junction(&packages.join("current"), &packages.join(r"releases\1.0.0"));
        junction(&bin, &packages.join(r"current\bin"));
        assert_eq!(found(&pc, kind), Ok(release.join("codex.exe")));

        // With another Codex home, the old one is no longer part of the installation.
        pc.set("CODEX_HOME", pc.path("bin"));
        assert_eq!(found(&pc, kind), Err(FetchError::PathChanged));
        pc.unset_last();

        fs::remove_dir(&bin).unwrap();
        // The inside of the packages alone is no installation: it is never searched.
        assert_eq!(found(&pc, kind), Err(FetchError::MissingCli));
        for outside in [
            r"home\.codex\packages\standalone-old\bin",
            r"local\Programs\OpenAI\Codex\bin-old",
        ] {
            pc.install(&pc.path(outside).join("codex.exe"));
            junction(&bin, &pc.path(outside));
            assert_eq!(found(&pc, kind), Err(FetchError::PathChanged), "{outside}");
            fs::remove_dir(&bin).unwrap();
        }
        // The first link stays inside, the second one leads out.
        fs::remove_dir(packages.join("current")).unwrap();
        junction(
            &packages.join("current"),
            &pc.path(r"home\.codex\packages\standalone-old"),
        );
        junction(&bin, &packages.join(r"current\bin"));
        assert_eq!(found(&pc, kind), Err(FetchError::PathChanged));

        fs::remove_dir(&bin).unwrap();

        // A package folder that is itself a link leads out as well.
        let copy = pc
            .path("bin")
            .join(pc.npm().strip_prefix(pc.path(PACKAGE)).unwrap());
        pc.install(&copy);
        junction(&pc.path(PACKAGE), &pc.path("bin"));
        assert_eq!(found(&pc, kind), Err(FetchError::PathChanged));
        // A link to nowhere is no installation.
        fs::remove_dir(pc.path(PACKAGE)).unwrap();
        junction(&bin, &pc.path("gone"));
        fs::remove_dir(pc.path("gone")).unwrap();
        assert_eq!(found(&pc, kind), Err(FetchError::MissingCli));
    }

    #[test]
    fn a_picked_program_is_checked_and_stays_the_same_file() {
        let pc = Pc::new("manual");
        let kind = CliKind::Codex;
        let exe = pc.path(r"bin\Tools 도구\codex.exe");
        pc.install(&exe);
        let share = format!(
            r"\\localhost\{}",
            exe.to_str().unwrap().replacen(':', "$", 1)
        );
        let text = pc.path(r"bin\text\codex.exe");
        fs::create_dir_all(text.parent().unwrap()).unwrap();
        fs::write(&text, "MZ").unwrap();
        fs::create_dir_all(pc.path(r"bin\folder\codex.exe")).unwrap();
        pc.install(&pc.path(r"bin\codex.cmd"));
        pc.install(&pc.path(r"bin\agy.exe"));
        for wrong in [
            PathBuf::from("codex.exe"),
            PathBuf::from(share),
            text,
            pc.path(r"bin\folder\codex.exe"),
            pc.path(r"bin\codex.cmd"),
            pc.path(r"bin\agy.exe"),
            pc.path(r"bin\none\codex.exe"),
        ] {
            assert_eq!(
                pc.places.choose(kind, &wrong, None, || ()),
                ChoiceResult::failed(FetchError::PathChanged),
                "{wrong:?}"
            );
        }
        assert!(pc.places.saved(kind) == Ok(None));

        // Picked through a link, the file behind it is what counts.
        let link = pc.path(r"bin\link");
        junction(&link, exe.parent().unwrap());
        let chosen = pc.places.choose(kind, &link.join("codex.exe"), None, || ());
        assert_eq!(
            serde_json::to_value(&chosen).unwrap(),
            json!({ "ok": true, "installation": "manual", "notice": null })
        );
        let saved = pc.places.saved(kind).unwrap().unwrap();
        assert!(saved == CliLocation::Manual(exe.clone()));
        assert_eq!(resolved(&pc, kind, &saved), Ok(exe.clone()));

        // The approved folder now leads somewhere else.
        let folder = exe.parent().unwrap();
        fs::rename(folder, pc.path(r"bin\moved")).unwrap();
        assert_eq!(resolved(&pc, kind, &saved), Err(FetchError::PathChanged));
        junction(folder, &pc.path(r"bin\moved"));
        assert_eq!(resolved(&pc, kind, &saved), Err(FetchError::PathChanged));

        // A program for another processor type.
        let mut other = fs::read(fake_cli()).unwrap();
        let at = u32::from_le_bytes(other[60..64].try_into().unwrap()) as usize;
        other[at + 4..at + 6].copy_from_slice(&0x014cu16.to_le_bytes());
        let x86 = pc.path(r"bin\x86\codex.exe");
        fs::create_dir_all(x86.parent().unwrap()).unwrap();
        fs::write(&x86, other).unwrap();
        assert_eq!(
            pc.places.check(kind, &x86).map(|_| ()),
            Err(FetchError::EnvironmentUnsupported)
        );
    }

    #[test]
    fn only_listed_variables_are_passed_on() {
        let mut pc = Pc::new("env");
        for name in COMMON_ENV
            .iter()
            .chain(&CODEX_ENV)
            .filter(|n| !["SystemRoot", "CODEX_HOME"].contains(n))
        {
            pc.set(&name.to_lowercase(), format!("value of {name}"));
        }
        let home = pc.path("home");
        pc.set("codex_home", &home);
        for name in [
            "PATH",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "CODEX_API_KEY",
            "CODEX_ACCESS_TOKEN",
            "NODE_OPTIONS",
            "NODE_EXTRA_CA_CERTS",
            "RUST_LOG",
            "AGY_BIN",
            "GEMINI_API_KEY",
            "ANTHROPIC_API_KEY",
            "CODEX_HOME2",
        ] {
            pc.set(name, "MARK");
        }
        assert_eq!(
            pc.read_env(),
            [&COMMON_ENV[..], &CODEX_ENV, &CLAUDE_ENV, &[CLAUDE_QUIET]].concat(),
            "the others are not even read"
        );
        let env = |kind| -> Vec<(&str, OsString)> { pc.places.child_env(kind).ok().unwrap().0 };
        let names = |kind| -> Vec<&str> { env(kind).into_iter().map(|(name, _)| name).collect() };
        assert_eq!(
            names(CliKind::Codex),
            [&COMMON_ENV[..], &CODEX_ENV, &["PATH"]].concat()
        );
        assert_eq!(
            names(CliKind::Claude),
            [
                &COMMON_ENV[..],
                &["PATH"],
                &CLAUDE_FIXED.map(|(name, _)| name)
            ]
            .concat()
        );
        assert_eq!(
            names(CliKind::Antigravity),
            [&COMMON_ENV[..], &["PATH", "AGY_CLI_DISABLE_AUTO_UPDATE"]].concat()
        );
        let last = env(CliKind::Antigravity).pop().unwrap();
        assert_eq!(last, ("AGY_CLI_DISABLE_AUTO_UPDATE", "true".into()));
        assert!(std::env::var_os("AGY_CLI_DISABLE_AUTO_UPDATE").is_none());
        for (name, value) in env(CliKind::Codex) {
            let value = value.to_str().unwrap();
            match name {
                "SystemRoot" => {}
                "CODEX_HOME" => assert_eq!(Path::new(value), home),
                "PATH" => {
                    let windows = std::env::var("SystemRoot").unwrap();
                    assert!(
                        value.eq_ignore_ascii_case(&format!(r"{windows}\system32;{windows}")),
                        "{value}"
                    );
                }
                _ => assert_eq!(value, format!("value of {name}")),
            }
        }
        // Variables that are not set are not made up, and an empty one counts as not set.
        let mut bare = Pc::new("env-bare");
        bare.set("CODEX_HOME", "");
        bare.set("HTTP_PROXY", "");
        let env = bare.places.child_env(CliKind::Codex).ok().unwrap();
        assert_eq!(
            env.0.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            ["SystemRoot", "PATH"]
        );
        let block = String::from_utf16(&env.block()).unwrap();
        assert!(
            block.starts_with("PATH=")
                && block.contains("\0SystemRoot=")
                && block.ends_with("\0\0")
        );
    }
}
