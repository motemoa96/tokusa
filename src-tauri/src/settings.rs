use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokusa_lib::settings_file::{
    can_save_at, is_in_use, is_shared, read_own, sanitize_settings, BarPosition, ClaudeSource,
    CliSetup, CliSetups, Found, PerCli, Settings, SettingsState, StoredSettings,
};

use crate::cli_paths::CliKind;
use crate::models::{RuntimeState, ServiceId, SettingsView};
use crate::providers::{Policy, Trigger};
use crate::state::{Connections, ServiceSet, NO_SERVICE};
use crate::win32::RunEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsError {
    WriteFailed,
    RunConflict,
    RunFailed,
}

/// The startup entry as registered in Windows, not as saved in the settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RunState {
    On,
    Off,
    Conflict,
    Unknown,
}

impl From<Result<RunEntry, SettingsError>> for RunState {
    fn from(entry: Result<RunEntry, SettingsError>) -> Self {
        match entry {
            Ok(RunEntry::Own) => Self::On,
            Ok(RunEntry::Absent) => Self::Off,
            Ok(RunEntry::Other) => Self::Conflict,
            Err(_) => Self::Unknown,
        }
    }
}

/// In the order in which they are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SaveWarning {
    /// Queries were resumed, but the file still keeps them off after a restart.
    ResumeSessionOnly,
    /// Something was turned off, but the file still has it on.
    SwitchSessionOnly,
    /// The last change was not applied, or not all of it.
    Failed,
    /// A CLI is no longer asked by itself, but the file does not know that.
    AutoRefreshStopSessionOnly,
    /// Claude is off, but the file that lets its status line record is still there.
    ClaudeFileRemains,
    /// A CLI is off, but the location that was chosen for it could not be forgotten.
    CliChoiceRemains,
}

/// Held from reading a file to replacing it, so that changes inside this app happen one by one.
pub fn lock_files() -> MutexGuard<'static, ()> {
    static FILES: Mutex<()> = Mutex::new(());
    FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn write_temp(path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let unique = format!(
        "{}-{}.tmp",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = path.with_extension(unique);
    let mut file = File::create_new(&tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// Writes next to the target and then replaces it in one step, so the target is always either
/// the previous file or the new one. The error is `PermissionDenied` only if Windows does not
/// allow it at all, not if another program has the target open.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    tests::kill_point(path);
    let tmp = write_temp(path, bytes)?;
    #[cfg(test)]
    tests::kill_point(path);
    let replace = || {
        if is_shared(path) {
            return Err(ErrorKind::TooManyLinks.into());
        }
        fs::rename(&tmp, path).map_err(|e| match is_in_use(path) {
            true => ErrorKind::ResourceBusy.into(),
            false => e,
        })
    };
    replace()
        // Either it is not allowed, or the other program has just closed it.
        .or_else(|e| match e.kind() {
            ErrorKind::PermissionDenied => replace(),
            _ => Err(e),
        })
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
}

/// Copies the damaged file to `settings.corrupt.json`. The original stays where it is.
fn back_up_damaged(path: &Path, raw: &[u8]) -> io::Result<()> {
    let backup = path.with_file_name("settings.corrupt.json");
    write_atomic(&backup, raw)?;
    if read_own(&backup)? == raw {
        Ok(())
    } else {
        Err(ErrorKind::InvalidData.into())
    }
}

/// `patch[key][entry]`, if it is one of the possible values.
fn known<T: serde::de::DeserializeOwned>(
    patch: &serde_json::Map<String, Value>,
    key: &str,
    entry: &str,
) -> Option<T> {
    T::deserialize(patch.get(key)?.get(entry)?).ok()
}

pub fn apply_patch(base: &Settings, patch: &Value) -> Settings {
    let mut next = base.clone();
    let Some(obj) = patch.as_object() else {
        return sanitize_settings(next);
    };

    if let Some(v) = obj.get("barVisible").and_then(Value::as_bool) {
        next.bar_visible = v;
    }
    if let Some(v) = obj.get("barLocked").and_then(Value::as_bool) {
        next.bar_locked = v;
    }
    if let Some(v) = obj.get("barCompact").and_then(Value::as_bool) {
        next.bar_compact = v;
    }
    if let Some(v) = obj.get("barShowProgress").and_then(Value::as_bool) {
        next.bar_show_progress = v;
    }
    if let Some(v) = obj.get("barAlign").and_then(Value::as_str) {
        next.bar_align = v.to_string();
    }
    if let Some(v) = obj.get("barAgentStyle").and_then(Value::as_str) {
        next.bar_agent_style = v.to_string();
    }
    if let Some(pos_val) = obj.get("barPosition") {
        if pos_val.is_null() {
            next.bar_position = None;
        } else if let Some(po) = pos_val.as_object() {
            if let (Some(x), Some(y)) = (
                po.get("x").and_then(Value::as_f64),
                po.get("y").and_then(Value::as_f64),
            ) {
                if x.is_finite() && y.is_finite() {
                    next.bar_position = Some(BarPosition {
                        x: x.round() as i32,
                        y: y.round() as i32,
                    });
                }
            }
        }
    }
    if let Some(v) = obj.get("displayMode").and_then(Value::as_str) {
        next.display_mode = v.to_string();
    }
    for kind in CliKind::ALL {
        if let Some(on) = known(obj, "autoRefresh", kind.key()) {
            next.auto_refresh.set(kind, on);
        }
        if let Some(interval) = known(obj, "refreshIntervalSec", kind.key()) {
            next.refresh_interval_sec.set(kind, interval);
        }
    }
    let tray = &mut next.tray_window_by_service;
    for (key, choice) in [
        ("claude", &mut tray.claude),
        ("codex", &mut tray.codex),
        ("antigravity", &mut tray.antigravity),
    ] {
        *choice = known(obj, "trayWindowByService", key).unwrap_or(*choice);
    }
    if let Some(theme) = obj
        .get("theme")
        .and_then(|v| Deserialize::deserialize(v).ok())
    {
        next.theme = theme;
    }
    if let Some(v) = obj.get("transparentMiniBar").and_then(Value::as_bool) {
        next.transparent_mini_bar = v;
    }
    if let Some(v) = obj.get("autoLaunch").and_then(Value::as_bool) {
        next.auto_launch = v;
    }
    if let Some(svcs) = obj.get("enabledServices").and_then(Value::as_object) {
        if let Some(v) = svcs.get("claude").and_then(Value::as_bool) {
            next.enabled_services.claude = v;
        }
        if let Some(v) = svcs.get("codex").and_then(Value::as_bool) {
            next.enabled_services.codex = v;
        }
        if let Some(v) = svcs.get("antigravity").and_then(Value::as_bool) {
            next.enabled_services.antigravity = v;
        }
    }
    if let Some(svcs) = obj.get("showServices").and_then(Value::as_object) {
        if let Some(v) = svcs.get("claude").and_then(Value::as_bool) {
            next.show_services.claude = v;
        }
        if let Some(v) = svcs.get("codex").and_then(Value::as_bool) {
            next.show_services.codex = v;
        }
        if let Some(v) = svcs.get("antigravity").and_then(Value::as_bool) {
            next.show_services.antigravity = v;
        }
    }
    if let Some(wins) = obj.get("showWindows").and_then(Value::as_object) {
        if let Some(v) = wins.get("fiveHour").and_then(Value::as_bool) {
            next.show_windows.five_hour = v;
        }
        if let Some(v) = wins.get("weekly").and_then(Value::as_bool) {
            next.show_windows.weekly = v;
        }
    }
    if let Some(source) = obj
        .get("claudeSource")
        .and_then(|v| ClaudeSource::deserialize(v).ok())
    {
        next.claude_source = source;
    }
    // Choosing where the numbers come from connects nothing.
    next.enabled_services.claude &= next.claude_source == base.claude_source;
    next.auto_refresh.claude &= base.uses_cli(CliKind::Claude);
    for kind in CliKind::ALL {
        if next.uses_cli(kind) && !base.uses_cli(kind) {
            // Whatever was chosen for an earlier connection, a new one begins like the first.
            next.auto_refresh.set(kind, false);
            next.refresh_interval_sec.set(kind, Default::default());
        }
    }

    sanitize_settings(next)
}

/// `prev` with the part of `want` that needs no saving: a switch may be turned off for this run,
/// and turned on again if the file still has it on. A connection always has to be saved.
fn without_saving(prev: &Settings, want: &Settings, saved: &Settings) -> Settings {
    let (mut next, mut want, mut saved) = (prev.clone(), want.clone(), saved.clone());
    for ((on, wanted), saved) in next
        .switches()
        .into_iter()
        .zip(want.switches())
        .zip(saved.switches())
    {
        *on = *wanted && (*on || *saved);
    }
    next.enabled_services = next.enabled_services.and(&prev.enabled_services);
    next
}

/// What the end of a request means for the requests a CLI gets by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// None until one made by the user succeeds.
    Held,
    /// One has succeeded.
    Lifted,
    /// Something unexpected ran. None until the user connects again or turns them on again.
    TurnedOff,
}

/// Startup and what is shown, out of `Settings::switches`. The connections in between are the
/// business of `Connections`.
const OTHER_SWITCHES: [usize; 4] = [0, 4, 5, 6];

pub struct SettingsStore {
    file_path: Option<PathBuf>,
    state: SettingsState,
    /// Whether `current` comes from what the user saved. Otherwise everything is off only because
    /// nobody knows better.
    known: bool,
    /// There was a file in this run. If it is gone later, that is no first run.
    had_file: bool,
    /// The bytes last read from or written to the file, to notice a change made outside.
    raw: Option<Vec<u8>>,
    /// What the file holds. `current` differs from it only by what could not be saved.
    disk: StoredSettings,
    current: Settings,
    /// Which CLIs may not run yet. Like `current`, it can be ahead of the file.
    cli_setup: CliSetups,
    /// Like `retry_requires_user` in the file, which can be behind.
    held: PerCli<bool>,
    /// Automatic refresh is off for this run, although the file still has it on.
    turned_off: PerCli<bool>,
    /// What was turned off for this run only, from before the file became unusable. While it is
    /// usable, the difference between `current` and `disk` tells it.
    kept_off: [bool; OTHER_SWITCHES.len()],
    /// What became of each connection in this run, whatever the file says.
    connections: Connections,
    /// Set by a damaged file. Queries stay off until the user connects a service or syncs.
    resume_required: bool,
    /// Windows refused to save although the rights looked fine. Holds until the next change.
    save_refused: bool,
    /// The last save failed only because another program has the file open at the moment.
    in_use: bool,
    /// The end of a connection could not be saved, and not just because the file is in use.
    end_refused: bool,
    run: RunState,
    /// The last change was not applied.
    pub failed: bool,
    /// Kept by `Core`, which looks after that file. Shown only while the settings are readable.
    pub claude_file_remains: bool,
    /// The same for the chosen location of each CLI, in the order of `CliKind::ALL`.
    pub cli_choice_remains: [bool; 3],
    revision: u64,
}

impl SettingsStore {
    /// Never writes. `run` is the actual state of the startup entry, which decides what is shown.
    pub fn load(file_path: Option<PathBuf>, run: Result<RunEntry, SettingsError>) -> Self {
        let found = Found::read(file_path.as_deref());
        let run = RunState::from(run);
        let mut disk = found.stored.unwrap_or_else(|| {
            StoredSettings::new(Settings::default(), false, CliSetups::default())
        });
        disk.settings.auto_launch = run == RunState::On;
        let mut connections = Connections::default();
        if found.known {
            connections.read(&disk);
        }
        Self {
            file_path,
            state: found.state,
            known: found.known,
            had_file: found.raw.is_some(),
            raw: found.raw,
            current: disk.settings.clone(),
            cli_setup: disk.cli_setup,
            held: disk.retry_requires_user,
            turned_off: PerCli::default(),
            kept_off: Default::default(),
            connections,
            resume_required: disk.resume_required,
            save_refused: false,
            in_use: false,
            end_refused: false,
            disk,
            run,
            failed: false,
            claude_file_remains: false,
            cli_choice_remains: [false; 3],
            revision: 0,
        }
    }

    pub fn get(&self) -> Settings {
        self.current.clone()
    }

    pub fn is_ready(&self) -> bool {
        self.state == SettingsState::Ready
    }

    /// Whether what is off now is really off. Without usable settings, everything looks
    /// disconnected although nobody did that.
    pub fn is_settled(&self) -> bool {
        self.is_ready() && self.known
    }

    /// There is a file that can be read and replaced.
    fn is_usable(&self) -> bool {
        self.is_settled() && self.raw.is_some()
    }

    pub fn connections(&mut self) -> &mut Connections {
        &mut self.connections
    }

    /// The next change by the user replaces the file.
    pub fn is_corrupt(&self) -> bool {
        self.state == SettingsState::Corrupt
    }

    pub fn cli_setup(&self, kind: CliKind) -> Option<CliSetup> {
        self.cli_setup.get(kind)
    }

    /// Whether this service is one that is asked through its CLI.
    pub fn has_cli(&self, id: ServiceId) -> bool {
        id != ServiceId::Claude || self.current.claude_source == ClaudeSource::Cli
    }

    pub fn view(&self) -> SettingsView {
        // Without readable settings nobody knows whether these are meant to be off.
        let ready = self.is_ready();
        let save_warning = [
            (self.resumed_unsaved(), SaveWarning::ResumeSessionOnly),
            (self.off_unsaved(), SaveWarning::SwitchSessionOnly),
            (self.failed, SaveWarning::Failed),
            (
                CliKind::ALL.iter().any(|&kind| self.stop_is_unsaved(kind)),
                SaveWarning::AutoRefreshStopSessionOnly,
            ),
            (
                ready && self.claude_file_remains,
                SaveWarning::ClaudeFileRemains,
            ),
            (
                ready && self.cli_choice_remains.contains(&true),
                SaveWarning::CliChoiceRemains,
            ),
        ];
        let save_warning = save_warning
            .into_iter()
            .filter(|(on, _)| *on)
            .map(|(_, code)| code)
            .collect();
        // Nothing is asked until an end is saved, whatever has refused that.
        let settings_state = match self.state {
            SettingsState::Ready if self.end_refused => SettingsState::Unavailable,
            state => state,
        };
        let runtime = RuntimeState {
            settings_state,
            resume_required: self.resume_required,
            run_state: self.run,
            save_warning,
            cli_setup: self.cli_setup,
            retry_requires_user: self.held,
        };
        let mut settings = self.current.clone();
        settings.auto_refresh = self.auto_refresh();
        SettingsView::from_state(&settings, runtime)
    }

    /// Something is off for this run only.
    fn off_unsaved(&self) -> bool {
        let mut saved = Settings {
            enabled_services: self.current.enabled_services.clone(),
            ..self.disk.settings.clone()
        };
        saved.settle_claude();
        self.connections.unsaved() != NO_SERVICE
            || self.kept_off.contains(&true)
            || self.current != saved
    }

    /// Whether each CLI may be asked by itself, as far as the settings are concerned.
    fn auto_refresh(&self) -> PerCli<bool> {
        let mut on = self.current.auto_refresh;
        for kind in CliKind::ALL {
            on.set(kind, on.get(kind) && !self.turned_off.get(kind));
        }
        on
    }

    /// A restart would start the automatic refresh again.
    fn stop_is_unsaved(&self, kind: CliKind) -> bool {
        let held = self.held.get(kind) && !self.disk.retry_requires_user.get(kind);
        held || (self.turned_off.get(kind) && self.disk.settings.auto_refresh.get(kind))
    }

    /// Saves what the end of a request means, and nothing else. If that fails, it holds for this
    /// run all the same.
    pub fn note(&mut self, kind: CliKind, outcome: Outcome) {
        let held = outcome == Outcome::Held;
        if outcome == Outcome::Lifted
            && !self.held.get(kind)
            && !self.disk.retry_requires_user.get(kind)
        {
            return;
        }
        let _lock = lock_files();
        self.read_again();
        let mut stored = self.disk.clone();
        match outcome {
            Outcome::TurnedOff => stored.settings.auto_refresh.set(kind, false),
            Outcome::Held | Outcome::Lifted => stored.retry_requires_user.set(kind, held),
        }
        let saved = self.is_usable() && (stored == self.disk || self.write(stored).is_ok());
        match outcome {
            Outcome::TurnedOff if saved => {
                self.current.auto_refresh.set(kind, false);
                self.turned_off.set(kind, false);
            }
            Outcome::TurnedOff => self.turned_off.set(kind, true),
            Outcome::Held | Outcome::Lifted => self.held.set(kind, held),
        }
    }

    fn resumed_unsaved(&self) -> bool {
        self.disk.resume_required && !self.resume_required
    }

    /// Before anything is decided: the file and its folder as they are now, and then whatever was
    /// ended without being saved, except for the services in `skip`. A manual sync by the user
    /// resumes queries after a damaged file, but only once the settings are saved normally.
    pub fn look(&mut self, trigger: Trigger, skip: ServiceSet) {
        let _lock = lock_files();
        self.save_refused &= self.connections.unsaved() == NO_SERVICE;
        self.read_again();
        self.save_ends(skip);
        let waiting = self.resume_required || self.disk.resume_required;
        if trigger == Trigger::Manual && self.is_usable() && waiting {
            self.resume_required = false;
            // If this fails, queries resume for this run only and the file keeps them off.
            let _ = self.write(self.stored(self.current.clone(), false, self.cli_setup));
        }
    }

    /// Before a change by the user: even after a refusal, saving is given another chance.
    pub fn look_anew(&mut self) {
        let _lock = lock_files();
        self.save_refused = false;
        self.read_again();
    }

    /// Adds nothing but the end of these connections to what the file says now.
    fn save_ends(&mut self, skip: ServiceSet) {
        self.end_refused = false;
        let mut stored = self.disk.clone();
        let mut any = false;
        for (i, unsaved) in self.connections.unsaved().into_iter().enumerate() {
            if unsaved && !skip[i] {
                stored.settings.enabled_services.set(i, false);
                any = true;
            }
        }
        if any && self.is_usable() {
            stored.settings.settle_claude();
            stored.cli_setup.keep_connected(&stored.settings);
            // If this fails, it still holds for this run and is tried again.
            self.end_refused = self.write(stored).is_err() && !self.in_use;
        }
    }

    /// Ends a connection at once, whether or not that can be saved. What is left of it is never
    /// used again.
    pub fn end(&mut self, id: ServiceId) {
        self.connections.end(id);
        self.current.enabled_services.set(id as usize, false);
        self.current.settle_claude();
        self.cli_setup.keep_connected(&self.current);
        if self.has_cli(id) {
            self.cli_choice_remains[id as usize] = true;
        }
    }

    /// The last step of connecting the status line of Claude in the change that replaced a damaged file. Queries
    /// still wait for the first sync. False if it could not be saved.
    pub fn connect_claude_after_recovery(&mut self) -> bool {
        let _lock = lock_files();
        self.read_again();
        let mut stored = self.disk.clone();
        stored.settings.enabled_services.claude = true;
        let connected = |connections: &mut Connections| connections.confirm(ServiceId::Claude);
        let saved = self.is_usable() && self.write_and(stored, connected).is_ok();
        self.current.enabled_services.claude |= saved;
        saved
    }

    /// Whether a CLI is held is saved only by `note`: any other save leaves it as it is.
    fn stored(
        &self,
        settings: Settings,
        resume_required: bool,
        setups: CliSetups,
    ) -> StoredSettings {
        let mut stored = StoredSettings::new(settings, resume_required, setups);
        stored.retry_requires_user = self.disk.retry_requires_user;
        stored
    }

    /// What may be queried and shown, as of the last look.
    pub fn policy(&mut self) -> Policy {
        self.revision += 1;
        let (auto, interval) = (self.auto_refresh(), self.current.refresh_interval_sec);
        // What the status line has received is never asked for: it comes by itself.
        let asked = self.has_cli(ServiceId::Claude);
        Policy {
            revision: self.revision,
            allowed: self.is_ready() && !self.resume_required && !self.end_refused,
            resumable: self.is_usable() && self.resume_required && !self.end_refused,
            enabled: self.current.enabled_services.flags(),
            shown: self.current.show_services.flags(),
            claude_source: self.current.claude_source,
            waiting: CliKind::ALL.map(|kind| self.cli_setup.get(kind)),
            auto: [asked && auto.claude, auto.codex, auto.antigravity],
            held: [
                asked && self.held.claude,
                self.held.codex,
                self.held.antigravity,
            ],
            interval_ms: CliKind::ALL.map(|kind| interval.get(kind).ms()),
        }
    }

    /// Whoever connects something has made sure before that it can begin.
    pub fn update(
        &mut self,
        patch: &Value,
        mut set_run: impl FnMut(bool) -> Result<(), SettingsError>,
        read_run: impl Fn() -> Result<RunEntry, SettingsError>,
    ) -> Settings {
        let before = self.current.auto_launch;
        let were_on = self.current.enabled_services.flags();
        for id in ServiceId::ALL {
            // Whatever it looks like at the moment: from now on it is off.
            if patch.pointer(&format!("/enabledServices/{}", id.key())) == Some(&json!(false)) {
                self.end(id);
            }
        }
        let source = patch
            .get("claudeSource")
            .and_then(|v| ClaudeSource::deserialize(v).ok());
        if were_on[0] && source.is_some_and(|source| source != self.current.claude_source) {
            // First it is off. The other source is saved together with that, and is connected
            // only by the user.
            self.end(ServiceId::Claude);
        }
        let asked = patch
            .get("autoLaunch")
            .and_then(Value::as_bool)
            .filter(|on| *on != before);
        let run_failed = asked.is_some_and(|on| set_run(on).is_err());
        let registered = match (asked, RunState::from(read_run())) {
            (None, _) => before,
            (Some(on), RunState::Unknown) => on != run_failed,
            (Some(_), run) => run == RunState::On,
        };
        self.commit(patch, registered);
        for kind in CliKind::ALL {
            // Both are the user's way to start it again.
            let i = ServiceId::from(kind) as usize;
            let connected = !were_on[i] && self.current.enabled_services.flags()[i];
            let on = patch.pointer(&format!("/autoRefresh/{}", kind.key()));
            if connected || on == Some(&Value::Bool(true)) {
                self.turned_off.set(kind, false);
            }
        }
        if registered && !self.current.auto_launch {
            // It could not be saved, so it must not stay registered either.
            let _ = set_run(false);
        }
        self.sync_run(read_run());
        // Whatever the entry looks like now, it is not what the user asked for.
        self.failed |= run_failed || asked.is_some_and(|on| on != registered);
        self.get()
    }

    /// Keeps the previous position if the new one cannot be saved.
    pub fn set_bar_position(
        &mut self,
        pos: BarPosition,
        read_run: impl Fn() -> Result<RunEntry, SettingsError>,
    ) {
        let patch = json!({ "barPosition": pos });
        self.commit(&patch, self.current.auto_launch);
        self.sync_run(read_run());
    }

    /// Saves the next step of a CLI that waits for a location, and nothing else. Without a step
    /// left, it is connected. If that fails, nothing has changed.
    pub fn set_cli_setup(&mut self, kind: CliKind, setup: Option<CliSetup>) -> bool {
        let _lock = lock_files();
        self.read_again();
        let id = ServiceId::from(kind);
        if !self.is_usable() || self.cli_setup.get(kind).is_none() {
            return false;
        }
        let mut stored = self.disk.clone();
        stored.cli_setup.set(kind, setup);
        let saved = self.write_and(stored, |connections| match setup {
            Some(setup) => connections.next_step(id, setup),
            None => connections.confirm(id),
        });
        if saved.is_ok() {
            self.cli_setup.set(kind, setup);
        }
        saved.is_ok()
    }

    /// The user chose a location for a connected CLI that was waiting for one. Like any other
    /// connection made by the user, this resumes queries. False if it could not be saved.
    pub fn settle_cli(&mut self, kind: CliKind) -> bool {
        if !self.set_cli_setup(kind, None) {
            return false;
        }
        self.look(Trigger::Manual, NO_SERVICE);
        self.is_ready()
    }

    /// The user decided what becomes of a startup entry that belongs to another place.
    pub fn note_run(
        &mut self,
        changed: Result<(), SettingsError>,
        entry: Result<RunEntry, SettingsError>,
    ) {
        self.sync_run(entry);
        self.failed = changed.is_err();
    }

    /// Shows the startup entry as it really is, whoever changed it.
    fn sync_run(&mut self, entry: Result<RunEntry, SettingsError>) {
        self.run = entry.into();
        let on = self.run == RunState::On;
        if self.run != RunState::Unknown && on != self.current.auto_launch {
            self.current.auto_launch = on;
            self.disk.settings.auto_launch = on;
        }
    }

    /// Judges the file and its folder again, exactly as at the start. Only what was turned off
    /// or resumed for this run is kept on top.
    fn read_again(&mut self) {
        let mut found = Found::read(self.file_path.as_deref());
        if self.save_refused {
            found.state = SettingsState::Unavailable;
        }
        self.take(found);
    }

    fn take(&mut self, found: Found) {
        // A file that is gone says nothing about the connections, unless there never was one.
        let known = found.known && (found.raw.is_some() || !self.had_file);
        let says = known && found.raw.is_some();
        if (found.state, &found.raw) != (self.state, &self.raw) {
            self.adopt(found, known);
        }
        if says {
            self.connections.read(&self.disk);
        }
        if known {
            self.current.enabled_services = self.connections.enabled();
            self.current.settle_claude();
            self.cli_setup.keep_connected(&self.current);
        }
    }

    fn adopt(&mut self, found: Found, known: bool) {
        let was_corrupt = self.state == SettingsState::Corrupt;
        self.had_file |= found.raw.is_some();
        (self.state, self.raw) = (found.state, found.raw);
        let Some(mut disk) = found.stored else {
            // Nothing new is known about the settings. The state alone blocks everything.
            return;
        };
        self.known = known;
        let resumed = known && self.resumed_unsaved();
        let mut current = disk.settings.clone();
        let (mut old_disk, mut old) = (self.disk.settings.clone(), self.current.clone());
        let (saved, now) = (old_disk.switches(), old.switches());
        for (i, on) in current.switches().into_iter().enumerate() {
            let Some(other) = OTHER_SWITCHES.iter().position(|&other| other == i) else {
                continue;
            };
            let kept = &mut self.kept_off[other];
            *kept |= *saved[i] && !*now[i];
            if known {
                *on &= !std::mem::take(kept);
            }
        }
        // The startup entry decides this one, not the file.
        current.auto_launch = old.auto_launch;
        disk.settings.auto_launch = old_disk.auto_launch;
        if !known {
            // What the user connects next is what was shown, not what happens to be the default.
            current.claude_source = old.claude_source;
            disk.settings.claude_source = old.claude_source;
        }
        self.resume_required = was_corrupt || (disk.resume_required && !resumed);
        // A CLI that was waiting for a location still is, unless it was disconnected.
        for kind in CliKind::ALL {
            let setup = disk.cli_setup.get(kind).or(self.cli_setup.get(kind));
            self.cli_setup.set(kind, setup);
        }
        for kind in CliKind::ALL {
            // What this run knows better than the file stays.
            if self.held.get(kind) == self.disk.retry_requires_user.get(kind) {
                self.held.set(kind, disk.retry_requires_user.get(kind));
            }
        }
        (self.current, self.disk) = (current, disk);
    }

    fn commit(&mut self, patch: &Value, auto_launch: bool) {
        let _lock = lock_files();
        let was_corrupt = self.state == SettingsState::Corrupt;
        self.save_refused = false;
        self.read_again();
        self.failed = false;
        let mut want = Settings {
            auto_launch,
            ..apply_patch(&self.current, patch)
        };
        // The change that replaces a damaged file never resumes queries, even if it connects.
        let recovers = was_corrupt || self.is_corrupt();
        let before = self.current.enabled_services.flags();
        let asked = want.clone();
        let connected = ServiceId::ALL
            .map(|id| want.enabled_services.flags()[id as usize] && !before[id as usize]);
        if recovers {
            // First everything is saved as off. Only then something can be connected anew.
            for (i, _) in connected.iter().enumerate().filter(|(_, on)| **on) {
                want.enabled_services.set(i, false);
            }
        }
        let mut setups = self.cli_setup;
        want.settle_claude();
        setups.keep_connected(&want);
        let connects = connected.contains(&true);
        let unsaved = self.connections.unsaved() != NO_SERVICE;
        let same = want == self.current && want == self.disk.settings;
        if same && setups == self.disk.cli_setup && !self.resumed_unsaved() && !connects && !unsaved
        {
            return;
        }
        let resumes = connects && !recovers;
        let waits = recovers || (self.disk.resume_required && !resumes);
        let stored = self.stored(want.clone(), waits, setups);
        // What was never saved as off is still on in the file, but that is the old connection.
        let on_disk = self.is_ready() && stored == self.disk && !connects && !unsaved;
        let confirm = |connections: &mut Connections| {
            for id in ServiceId::ALL {
                if resumes && connected[id as usize] {
                    connections.confirm(id);
                }
            }
        };
        if on_disk || self.write_and(stored, confirm).is_ok() {
            self.current = want;
            self.kept_off = Default::default();
            self.resume_required = recovers || (self.resume_required && !resumes);
            self.cli_setup = setups;
            if recovers {
                self.connect_after_recovery(connected);
            }
        } else {
            self.current = without_saving(&self.current, &want, &self.disk.settings);
            let current = self.current.switches();
            for (kept, i) in self.kept_off.iter_mut().zip(OTHER_SWITCHES) {
                *kept &= !*current[i];
            }
        }
        // Whoever connects the status line after a recovery has more to do before that is complete.
        let mut applied = self.current.clone();
        applied.enabled_services.claude |=
            recovers && connected[0] && !self.has_cli(ServiceId::Claude);
        self.failed = applied != asked;
        self.current.settle_claude();
        self.cli_setup.keep_connected(&self.current);
    }

    /// The second step of replacing a damaged file: these CLIs will be looked for by the first
    /// manual sync. Until then nothing of an earlier connection is used.
    fn connect_after_recovery(&mut self, connected: ServiceSet) {
        let mut stored = self.disk.clone();
        let clis = CliKind::ALL.map(|kind| (kind, ServiceId::from(kind)));
        let clis = clis
            .into_iter()
            .filter(|(_, id)| connected[*id as usize] && self.has_cli(*id));
        let clis: Vec<_> = clis.collect();
        for &(kind, id) in &clis {
            stored.settings.enabled_services.set(id as usize, true);
            stored.cli_setup.set(kind, Some(CliSetup::DiscoverOnce));
        }
        let setups = stored.cli_setup;
        let begin = |connections: &mut Connections| {
            for &(_, id) in &clis {
                connections.recover(id, CliSetup::DiscoverOnce);
            }
        };
        if !clis.is_empty() && self.write_and(stored, begin).is_ok() {
            self.cli_setup = setups;
        }
    }

    /// Accepted risk: another program may still change the file between `read_again` and the
    /// replacement in here. This app itself runs only once and changes its files one by one.
    fn write(&mut self, stored: StoredSettings) -> Result<(), SettingsError> {
        self.write_and(stored, |_| {})
    }

    /// `then` is what it means for the connections. That applies only if the file really says so
    /// afterwards.
    fn write_and(
        &mut self,
        stored: StoredSettings,
        then: impl FnOnce(&mut Connections),
    ) -> Result<(), SettingsError> {
        let failed = SettingsError::WriteFailed;
        self.in_use = false;
        let path = self.file_path.clone().ok_or(failed)?;
        let bytes = serde_json::to_vec_pretty(&stored).map_err(|_| failed)?;
        let backed_up = match (self.state, &self.raw) {
            (SettingsState::Ready, _) => Ok(()),
            (SettingsState::Corrupt, Some(raw)) => back_up_damaged(&path, raw),
            _ => return Err(failed),
        };
        let written = backed_up.and_then(|()| write_atomic(&path, &bytes));
        if let Err(e) = written {
            self.in_use = e.kind() == ErrorKind::ResourceBusy;
            // If the reason can be seen, so can its end.
            let blocked = !can_save_at(&path);
            self.save_refused = e.kind() == ErrorKind::PermissionDenied && !blocked;
            if self.save_refused || blocked {
                self.state = SettingsState::Unavailable;
            }
            return Err(failed);
        }
        let found = Found::read(Some(&path));
        if found.raw.as_ref() != Some(&bytes) {
            // Somebody was faster. What is there now counts.
            self.take(found);
            return Err(failed);
        }
        (self.state, self.raw, self.disk) = (found.state, found.raw, stored);
        (self.known, self.had_file) = (true, true);
        then(&mut self.connections);
        self.connections.read(&self.disk);
        self.current.enabled_services = self.connections.enabled();
        self.current.settle_claude();
        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::windows::fs::OpenOptionsExt;
    use tokusa_lib::settings_file::{ShowServices, Theme};

    /// A private stand-in for `%APPDATA%` with a synthetic old app folder in it.
    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("tokusa-test-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("ai-usage-taskbar")).unwrap();
            fs::write(root.join("ai-usage-taskbar/settings.json"), OLD).unwrap();
            fs::create_dir_all(root.join(OLD_PROFILE)).unwrap();
            fs::write(root.join(OLD_PROFILE).join("state"), OLD).unwrap();
            Self(root)
        }
        fn file(&self) -> PathBuf {
            self.0.join("tokusa").join("settings.json")
        }
        fn seed(&self, bytes: &[u8]) -> PathBuf {
            fs::create_dir_all(self.0.join("tokusa")).unwrap();
            fs::write(self.file(), bytes).unwrap();
            self.file()
        }
        fn names(&self) -> Vec<String> {
            let Ok(dir) = fs::read_dir(self.0.join("tokusa")) else {
                return Vec::new();
            };
            let mut names: Vec<_> = dir
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let old = fs::read(self.0.join("ai-usage-taskbar/settings.json"));
            let profile = fs::read(self.0.join(OLD_PROFILE).join("state"));
            let _ = fs::remove_dir_all(&self.0);
            if !std::thread::panicking() {
                assert_eq!(old.unwrap(), OLD, "the old app's settings changed");
                assert_eq!(profile.unwrap(), OLD, "the old app's profile changed");
            }
        }
    }

    const OLD: &[u8] = br#"{"barCompact":true,"autoLaunch":true}"#;
    const OLD_PROFILE: &str = "com.example.old-app/EBWebView";
    const VALID: &[u8] = br#"{"schemaVersion":1,"barCompact":true}"#;

    type BeforeWrite = (PathBuf, Box<dyn FnOnce()>);

    thread_local! {
        static KILL_AFTER: Cell<Option<usize>> = const { Cell::new(None) };
        /// Happens once, between the last look at this file and the first write to it.
        pub static BEFORE_WRITE: Cell<Option<BeforeWrite>> = const { Cell::new(None) };
    }

    /// Stands for the app being ended between two file operations: nothing after it runs.
    pub fn kill_point(path: &Path) {
        match BEFORE_WRITE.take() {
            Some((file, act)) if file == path => act(),
            other => BEFORE_WRITE.set(other),
        }
        KILL_AFTER.with(|left| match left.get() {
            Some(0) => panic!("killed"),
            Some(n) => left.set(Some(n - 1)),
            None => {}
        });
    }

    fn open(path: PathBuf) -> SettingsStore {
        SettingsStore::load(Some(path), Ok(RunEntry::Absent))
    }
    fn no_run(_: bool) -> Result<(), SettingsError> {
        panic!("the startup entry must not be touched")
    }
    fn absent() -> Result<RunEntry, SettingsError> {
        Ok(RunEntry::Absent)
    }
    fn state(store: &SettingsStore) -> (SettingsState, bool, Vec<SaveWarning>) {
        let view = store.view();
        (
            view.runtime.settings_state,
            view.runtime.resume_required,
            view.runtime.save_warning,
        )
    }
    /// What the app does before a query.
    pub fn look(store: &mut SettingsStore, trigger: Trigger) -> Policy {
        store.look(trigger, NO_SERVICE);
        store.policy()
    }
    fn allowed(store: &mut SettingsStore, trigger: Trigger) -> bool {
        look(store, trigger).allowed
    }
    fn saved(sb: &Sandbox) -> Value {
        serde_json::from_slice(&fs::read(sb.file()).unwrap()).unwrap()
    }
    /// Nobody else can even read the file.
    fn locked(path: &Path) -> File {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }
    /// The file can be read but not replaced.
    fn write_locked(path: &Path) -> File {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(path)
            .unwrap()
    }

    /// Connected, with the source and the entries given as JSON.
    fn claude(source: &str, auto: &str, interval: &str) -> String {
        format!(
            r#"{{"schemaVersion":1,"enabledServices":{{"claude":true,"codex":true}},"theme":"dark"{source},
                "autoRefresh":{{"codex":false{auto}}},"refreshIntervalSec":{{"codex":60{interval}}}}}"#
        )
    }
    const CLI: &str = r#","claudeSource":"cli""#;

    #[test]
    fn settings_from_before_keep_the_status_line_and_everything_else() {
        let sb = Sandbox::new("claude-old");
        let mut store = open(sb.seed(claude("", "", "").as_bytes()));
        let settings = store.get();
        assert_eq!(settings.claude_source, ClaudeSource::Statusline);
        assert_eq!(settings.enabled_services.flags(), [true, true, false]);
        assert_eq!(settings.theme, Theme::Dark);
        assert_eq!(
            json!(settings.auto_refresh),
            json!({ "claude": false, "codex": false, "antigravity": false })
        );
        assert_eq!(
            json!(settings.refresh_interval_sec),
            json!({ "claude": 300, "codex": 90, "antigravity": 300 })
        );
        assert_eq!(state(&store), (SettingsState::Ready, false, vec![]));
        let policy = look(&mut store, Trigger::Scheduled);
        assert_eq!(policy.claude_source, ClaudeSource::Statusline);
        assert_eq!((policy.auto[0], policy.held[0]), (false, false));
        store.update(&json!({ "barCompact": true }), no_run, absent);
        assert_eq!(saved(&sb)["claudeSource"], "statusline");
        assert_eq!(state(&store), (SettingsState::Ready, false, vec![]));
    }

    #[test]
    fn the_interval_and_the_automatic_refresh_of_claude_follow_rules_of_their_own() {
        for (auto, interval, on, seconds) in [
            ("", "", false, 300),
            (r#","claude":true"#, "", true, 300),
            (r#","claude":false"#, r#","claude":600"#, false, 600),
            (r#","claude":true"#, r#","claude":600"#, true, 600),
            (r#","claude":true"#, r#","claude":300"#, true, 300),
            (r#","claude":true"#, r#","claude":60"#, true, 90),
            (r#","claude":true"#, r#","claude":90"#, true, 90),
            (r#","claude":true"#, r#","claude":180"#, true, 180),
            // Whatever is no choice at all was not made by this app, so nothing is asked.
            (r#","claude":true"#, r#","claude":1"#, false, 300),
            (r#","claude":true"#, r#","claude":900"#, false, 300),
            (r#","claude":true"#, r#","claude":"600""#, false, 300),
            (r#","claude":true"#, r#","claude":null"#, false, 300),
            (r#","claude":1"#, "", false, 300),
            (r#","claude":"true""#, "", false, 300),
            (r#","claude":null"#, "", false, 300),
        ] {
            let case = format!("{auto} {interval}");
            let raw = claude(CLI, auto, interval);
            let settings = StoredSettings::parse(raw.as_bytes()).expect(&case).settings;
            assert_eq!(settings.auto_refresh.claude, on, "{case}");
            let interval = json!(settings.refresh_interval_sec);
            assert_eq!(interval["claude"], seconds, "{case}");
            // The others are as they were.
            assert_eq!(interval["codex"], 90, "{case}");
            assert!(!settings.auto_refresh.codex, "{case}");
            assert_eq!(settings.theme, Theme::Dark, "{case}");
        }
        // Without a connection to the CLI there is nothing to refresh.
        let on = r#","claude":true"#;
        let line = StoredSettings::parse(claude("", on, "").as_bytes()).unwrap();
        assert!(!line.settings.auto_refresh.claude);
        let off = claude(CLI, on, "").replace(r#""claude":true,"codex":true"#, r#""codex":true"#);
        let off = StoredSettings::parse(off.as_bytes()).unwrap();
        assert!(!off.settings.enabled_services.claude && !off.settings.auto_refresh.claude);
    }

    /// What was saved for one CLI, read by the app of today.
    #[test]
    fn a_saved_interval_and_a_saved_switch_are_read_for_each_cli_on_its_own() {
        for key in ["claude", "codex", "antigravity"] {
            let of_claude = key == "claude";
            // The switch and the interval as saved, and as read. None stands for a missing entry.
            for (auto, interval, on, seconds) in [
                (Some("true"), Some("60"), true, 90),
                (Some("false"), Some("60"), false, 90),
                (None, Some("60"), false, 90),
                (Some("true"), Some("90"), true, 90),
                (Some("true"), Some("120"), !of_claude, 300),
                (Some("false"), Some("120"), false, 300),
                (Some("true"), Some("180"), true, 180),
                (Some("true"), Some("300"), true, 300),
                (Some("true"), Some("600"), true, 600),
                (Some("true"), Some("null"), !of_claude, 300),
                (Some("true"), Some("\"60\""), !of_claude, 300),
                (Some("true"), Some("60.5"), !of_claude, 300),
                (Some("true"), Some("-60"), !of_claude, 300),
                (Some("true"), None, true, 300),
                (Some("false"), None, false, 300),
                (None, None, false, 300),
            ] {
                let entry = |value: Option<&str>| {
                    value.map_or("{}".into(), |value| format!(r#"{{"{key}":{value}}}"#))
                };
                let raw = format!(
                    r#"{{"schemaVersion":1,"claudeSource":"cli","enabledServices":{{"claude":true,"codex":true,"antigravity":true}},"autoRefresh":{},"refreshIntervalSec":{}}}"#,
                    entry(auto),
                    entry(interval)
                );
                let sb = Sandbox::new("saved-refresh");
                let mut store = open(sb.seed(raw.as_bytes()));
                for round in 0..2 {
                    let case = format!("{key} {auto:?} {interval:?} {round}");
                    let settings = store.get();
                    assert_eq!(settings.enabled_services.flags(), [true; 3], "{case}");
                    for other in ["claude", "codex", "antigravity"] {
                        let (on, seconds) = match other == key {
                            true => (on, seconds),
                            false => (false, 300),
                        };
                        let what = format!("{case} {other}");
                        assert_eq!(json!(settings.auto_refresh)[other], on, "{what}");
                        let read = &json!(settings.refresh_interval_sec)[other];
                        assert_eq!(*read, seconds, "{what}");
                    }
                    assert_eq!(state(&store).0, SettingsState::Ready);
                    // Saved with something else and read again, it is the same.
                    store.update(&json!({ "barCompact": true }), no_run, absent);
                    store = open(sb.file());
                }
            }
        }
        // Without either of them, as before they were known.
        for raw in [
            r#"{"schemaVersion":1,"enabledServices":{"codex":true,"antigravity":true}}"#,
            r#"{"schemaVersion":1,"enabledServices":{"codex":true,"antigravity":true},"autoRefresh":{}}"#,
        ] {
            let settings = StoredSettings::parse(raw.as_bytes()).unwrap().settings;
            assert_eq!(settings.auto_refresh, PerCli::all(false), "{raw}");
        }
    }

    #[test]
    fn a_new_connection_begins_without_the_automatic_refresh_and_with_five_minutes() {
        for kind in CliKind::ALL {
            let key = kind.key();
            let mut base = Settings {
                claude_source: ClaudeSource::Cli,
                ..Settings::default()
            };
            let part = |name: &str, value: Value| json!({ name: { key: value } });
            let on = part("enabledServices", json!(true));
            let mut both = on.clone();
            both["autoRefresh"] = json!({ key: true });
            both["refreshIntervalSec"] = json!({ key: 90 });
            // Also if something else is asked for together with it.
            for connect in [&on, &both] {
                base.enabled_services
                    .set(ServiceId::from(kind) as usize, false);
                let first = apply_patch(&base, connect);
                assert!(
                    first.uses_cli(kind) && !first.auto_refresh.get(kind),
                    "{key}"
                );
                assert_eq!(first.refresh_interval_sec.get(kind).ms(), 300_000);
                // Connected already: nothing begins anew.
                let chosen = apply_patch(&first, &both);
                assert!(chosen.auto_refresh.get(kind));
                assert_eq!(chosen.refresh_interval_sec.get(kind).ms(), 90_000);
                assert_eq!(apply_patch(&chosen, &on), chosen);
                // The others keep theirs.
                let mut others = chosen.clone();
                others.enabled_services = Default::default();
                for other in CliKind::ALL {
                    others.auto_refresh.set(other, other != CliKind::Claude);
                }
                let again = apply_patch(&others, connect);
                for other in CliKind::ALL.into_iter().filter(|&other| other != kind) {
                    let kept = others.auto_refresh.get(other);
                    assert_eq!(again.auto_refresh.get(other), kept, "{key}");
                }
                assert!(!again.auto_refresh.get(kind));
                assert_eq!(again.refresh_interval_sec.get(kind).ms(), 300_000);
            }
        }
    }

    #[test]
    fn an_unknown_source_is_damage_and_runs_nothing() {
        for source in [
            r#""CLI""#,
            r#""api""#,
            "null",
            "1",
            "true",
            "{}",
            r#"{"cli":null}"#,
            r#"["cli"]"#,
        ] {
            let sb = Sandbox::new("claude-source");
            let raw = claude(&format!(r#","claudeSource":{source}"#), "", "");
            let mut store = open(sb.seed(raw.as_bytes()));
            assert_eq!(state(&store).0, SettingsState::Corrupt, "{source}");
            let policy = look(&mut store, Trigger::Manual);
            assert!(!policy.allowed && policy.enabled == [false; 3], "{source}");
            assert_eq!(fs::read(sb.file()).unwrap(), raw.as_bytes(), "{source}");
        }
    }

    #[test]
    fn a_page_can_choose_the_source_but_not_connect_with_that() {
        let mut base = Settings::default();
        base.enabled_services.claude = true;
        let to_cli = apply_patch(
            &base,
            &json!({ "claudeSource": "cli", "enabledServices": { "claude": true },
                "autoRefresh": { "claude": true } }),
        );
        assert_eq!(to_cli.claude_source, ClaudeSource::Cli);
        assert!(!to_cli.enabled_services.claude && !to_cli.auto_refresh.claude);
        // Connecting does not turn on the automatic refresh, whatever is asked for with it.
        let connect =
            json!({ "enabledServices": { "claude": true }, "autoRefresh": { "claude": true } });
        let connected = apply_patch(&to_cli, &connect);
        assert!(connected.enabled_services.claude && !connected.auto_refresh.claude);
        let auto = apply_patch(&connected, &json!({ "autoRefresh": { "claude": true } }));
        assert!(auto.auto_refresh.claude);
        for (seconds, taken) in [(60, 300), (90, 90), (180, 180), (600, 600), (300, 300)] {
            let next = apply_patch(
                &auto,
                &json!({ "refreshIntervalSec": { "claude": seconds } }),
            );
            assert_eq!(json!(next.refresh_interval_sec)["claude"], taken);
            assert!(next.auto_refresh.claude);
        }
        let line = apply_patch(&auto, &json!({ "claudeSource": "statusline" }));
        assert!(!line.enabled_services.claude && !line.auto_refresh.claude);
        for bad in [
            json!("api"),
            Value::Null,
            json!(true),
            json!({ "statusline": null }),
            json!(["statusline"]),
        ] {
            assert_eq!(apply_patch(&auto, &json!({ "claudeSource": bad })), auto);
        }
        // Without names, nobody has said which service a value is for.
        for bad in [
            json!({ "autoRefresh": [false, false, false] }),
            json!({ "autoRefresh": false }),
            json!({ "refreshIntervalSec": [600, 600, 600] }),
            json!({ "refreshIntervalSec": { "claude": { "600": null } } }),
        ] {
            assert_eq!(apply_patch(&auto, &bad), auto, "{bad}");
        }
    }

    #[test]
    fn settings_clamp_and_window_fallback() {
        let base = Settings::default();
        assert_eq!(
            json!(base.refresh_interval_sec),
            json!({ "claude": 300, "codex": 300, "antigravity": 300 })
        );
        assert_eq!(base.auto_refresh, PerCli::all(false));
        assert_eq!(base.bar_align, "right");
        assert!(base.bar_show_progress);
        assert_eq!(base.bar_agent_style, "auto");
        assert!(base.show_windows.five_hour && base.show_windows.weekly);

        let patched = apply_patch(
            &base,
            &json!({
                "refreshIntervalSec": { "codex": 90, "antigravity": 61 },
                "autoRefresh": { "codex": true },
                "displayMode": "remaining",
                "barAlign": "left",
                "barShowProgress": false,
                "barAgentStyle": "name",
                "showWindows": { "fiveHour": true, "weekly": false }
            }),
        );
        assert_eq!(
            json!(patched.refresh_interval_sec),
            json!({ "claude": 300, "codex": 90, "antigravity": 300 })
        );
        assert_eq!(
            json!(patched.auto_refresh),
            json!({ "claude": false, "codex": true, "antigravity": false })
        );
        assert_eq!(patched.display_mode, "remaining");
        assert_eq!(patched.bar_align, "left");
        assert!(!patched.bar_show_progress);
        assert_eq!(patched.bar_agent_style, "name");
        assert!(patched.show_windows.five_hour && !patched.show_windows.weekly);

        let both_off = apply_patch(
            &patched,
            &json!({ "showWindows": { "fiveHour": false, "weekly": false } }),
        );
        assert!(both_off.show_windows.five_hour && both_off.show_windows.weekly);
    }

    #[test]
    fn app_identity_is_separate_from_the_old_app() {
        let conf: Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(conf["productName"], json!("tokusa"));
        assert_eq!(conf["version"], json!(env!("CARGO_PKG_VERSION")));
        assert_eq!(conf["identifier"], json!("io.github.motemoa96.tokusa"));
        assert_eq!(conf["bundle"]["publisher"], json!("motemoa96"));
        assert_eq!(conf["bundle"]["active"], json!(false));
    }

    #[test]
    fn default_path_is_the_new_folder_only() {
        let path = tokusa_lib::settings_file::default_settings_path().unwrap();
        assert!(path.is_absolute() && path.ends_with("tokusa/settings.json"));
    }

    #[test]
    fn first_run_uses_defaults_and_saves_with_schema_version() {
        let sb = Sandbox::new("first");
        let mut store = open(sb.file());
        assert_eq!(store.get(), Settings::default());
        assert_eq!(
            store.get().enabled_services.flags(),
            [false; 3],
            "nothing is connected at first"
        );
        assert_eq!(state(&store), (SettingsState::Ready, false, vec![]));
        assert!(allowed(&mut store, Trigger::Scheduled));
        assert!(sb.names().is_empty(), "loading must not write");

        store.update(&json!({ "barCompact": true }), no_run, absent);
        assert_eq!(sb.names(), ["settings.json"]);
        assert_eq!(saved(&sb)["schemaVersion"], json!(1));
        assert!(open(sb.file()).get().bar_compact);
    }

    #[test]
    fn damaged_file_blocks_queries_until_saved_and_resumed_by_the_user() {
        let cases: [&[u8]; 6] = [
            b"{",
            b"[]",
            b"",
            br#"{"barCompact":true}"#,
            br#"{"schemaVersion":1,"barAlign":7}"#,
            br#"{"schemaVersion":1,"resumeRequired":"no"}"#,
        ];
        for (n, bytes) in cases.into_iter().enumerate() {
            let sb = Sandbox::new(&format!("damaged{n}"));
            let mut store = open(sb.seed(bytes));
            assert_eq!(store.get(), Settings::default());
            assert_eq!(state(&store), (SettingsState::Corrupt, true, vec![]));
            assert!(!allowed(&mut store, Trigger::Scheduled));
            assert!(
                !allowed(&mut store, Trigger::Manual),
                "not before a normal save"
            );
            assert_eq!(
                fs::read(sb.file()).unwrap(),
                bytes,
                "neither loading nor a sync may write"
            );

            // This save connects a service, but it is still only the recovery save.
            store.update(
                &json!({ "enabledServices": { "codex": true } }),
                no_run,
                absent,
            );
            assert_eq!(sb.names(), ["settings.corrupt.json", "settings.json"]);
            assert_eq!(
                fs::read(sb.0.join("tokusa/settings.corrupt.json")).unwrap(),
                bytes
            );
            assert_eq!(state(&store), (SettingsState::Ready, true, vec![]));
            assert!(
                !allowed(&mut store, Trigger::Scheduled)
                    && !allowed(&mut store, Trigger::SettingsChange)
            );
            store.update(&json!({ "barCompact": true }), no_run, absent);
            assert_eq!(
                saved(&sb)["resumeRequired"],
                json!(true),
                "another save does not resume either"
            );

            let mut restarted = open(sb.file());
            assert_eq!(state(&restarted), (SettingsState::Ready, true, vec![]));
            assert!(
                !allowed(&mut restarted, Trigger::Scheduled),
                "a restart does not resume"
            );

            if n % 2 == 0 {
                assert!(allowed(&mut store, Trigger::Manual));
            } else {
                store.update(
                    &json!({ "enabledServices": { "claude": true } }),
                    no_run,
                    absent,
                );
            }
            assert_eq!(state(&store), (SettingsState::Ready, false, vec![]));
            assert_eq!(saved(&sb)["resumeRequired"], json!(false));
            assert!(
                allowed(&mut store, Trigger::Scheduled)
                    && allowed(&mut open(sb.file()), Trigger::Scheduled)
            );
        }
    }

    #[test]
    fn resuming_without_saving_lasts_until_the_restart() {
        let sb = Sandbox::new("resume");
        let path = sb.seed(br#"{"schemaVersion":1,"resumeRequired":true}"#);
        let mut store = open(path.clone());
        let lock = write_locked(&path);
        assert!(allowed(&mut store, Trigger::Manual));
        let resumed = (
            SettingsState::Ready,
            false,
            vec![SaveWarning::ResumeSessionOnly],
        );
        assert_eq!(state(&store), resumed);
        assert!(allowed(&mut store, Trigger::Scheduled));
        drop(lock);

        // An unrelated save neither lifts the block on disk nor the warning about it.
        store.update(&json!({ "barCompact": true }), no_run, absent);
        assert_eq!(
            (
                saved(&sb)["barCompact"].clone(),
                saved(&sb)["resumeRequired"].clone()
            ),
            (json!(true), json!(true))
        );
        assert_eq!(state(&store), resumed);
        assert!(!allowed(&mut open(path.clone()), Trigger::Scheduled));

        assert!(
            allowed(&mut store, Trigger::Manual),
            "the next sync tries to save it again"
        );
        assert_eq!(state(&store), (SettingsState::Ready, false, vec![]));
        assert!(allowed(&mut open(path), Trigger::Scheduled));
    }

    #[test]
    fn only_true_makes_the_bar_transparent_and_nothing_else_is_lost() {
        let around =
            r#""schemaVersion":1,"barCompact":true,"theme":"dark","showServices":{"codex":false}"#;
        for (value, on) in [
            (None, false),
            (Some("false"), false),
            (Some("true"), true),
            (Some("null"), false),
            (Some("1"), false),
            (Some("1.5"), false),
            (Some(r#""true""#), false),
            (Some("[true]"), false),
            (Some(r#"{"on":true}"#), false),
        ] {
            let sb = Sandbox::new("transparent-read");
            let field = value.map_or(String::new(), |v| format!(r#","transparentMiniBar":{v}"#));
            let bytes = format!("{{{around}{field}}}");
            let mut store = open(sb.seed(bytes.as_bytes()));
            assert_eq!(state(&store), (SettingsState::Ready, false, vec![]));
            let expected = Settings {
                bar_compact: true,
                theme: Theme::Dark,
                transparent_mini_bar: on,
                show_services: ShowServices {
                    codex: false,
                    ..ShowServices::default()
                },
                ..Settings::default()
            };
            assert_eq!(store.view().settings, expected, "{value:?}");
            look(&mut store, Trigger::Poll);
            let now = fs::read(sb.file()).unwrap();
            assert_eq!(now, bytes.as_bytes(), "{value:?}: reading does not write");
        }
        let sb = Sandbox::new("transparent-theme");
        let odd = br#"{"schemaVersion":1,"theme":"sepia","transparentMiniBar":true}"#;
        let settings = open(sb.seed(odd)).view().settings;
        assert_eq!(settings.theme, Theme::System);
        assert!(settings.transparent_mini_bar);
        assert_eq!(json!(Settings::default())["transparentMiniBar"], false);
    }

    #[test]
    fn a_transparent_bar_is_kept_and_comes_back_if_it_cannot_be_saved() {
        let sb = Sandbox::new("transparent-save");
        let path = sb.seed(br#"{"schemaVersion":1,"theme":"light"}"#);
        let mut store = open(path.clone());
        let set = |store: &mut SettingsStore, value: Value| {
            let patch = json!({ "transparentMiniBar": value });
            store.update(&patch, no_run, absent);
            let settings = store.view().settings;
            assert_eq!(settings.theme, Theme::Light);
            settings.transparent_mini_bar
        };
        assert!(set(&mut store, json!(true)));
        assert_eq!(saved(&sb)["transparentMiniBar"], true);
        assert_eq!(saved(&sb)["schemaVersion"], 1);
        for odd in [json!("false"), json!(0), json!(null)] {
            assert!(set(&mut store, odd), "not a choice");
        }
        for on in [true, false] {
            assert_eq!(set(&mut store, json!(on)), on);
            let again = open(path.clone()).view().settings;
            assert_eq!(again.transparent_mini_bar, on, "after a restart");
            assert_eq!(again.theme, Theme::Light);

            let lock = write_locked(&path);
            assert_eq!(set(&mut store, json!(!on)), on, "back to what is saved");
            let failed = (SettingsState::Ready, false, vec![SaveWarning::Failed]);
            assert_eq!(state(&store), failed);
            assert_eq!(saved(&sb)["transparentMiniBar"], on);
            drop(lock);
        }
    }

    #[test]
    fn a_failed_connect_does_not_resume() {
        let sb = Sandbox::new("connect");
        let path = sb.seed(br#"{"schemaVersion":1,"resumeRequired":true}"#);
        let mut store = open(path.clone());
        let _lock = write_locked(&path);
        store.update(
            &json!({ "enabledServices": { "codex": true } }),
            no_run,
            absent,
        );
        assert_eq!(
            state(&store),
            (SettingsState::Ready, true, vec![SaveWarning::Failed])
        );
        assert_eq!(
            look(&mut store, Trigger::SettingsChange).enabled,
            [false; 3]
        );
    }

    #[test]
    fn a_kill_during_recovery_leaves_the_damaged_or_the_new_file() {
        let mut steps = 0;
        loop {
            let sb = Sandbox::new("kill");
            let mut store = open(sb.seed(b"{damaged"));
            KILL_AFTER.set(Some(steps));
            let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                store.update(
                    &json!({ "enabledServices": { "codex": true } }),
                    no_run,
                    absent,
                );
            }))
            .is_err();
            KILL_AFTER.set(None);

            let mut restarted = open(sb.file());
            let now = fs::read(sb.file()).expect("settings.json must never be missing");
            // First the copy of the damaged file, then everything off, then the connection.
            assert_eq!(now == b"{damaged", steps < 4, "step {steps}");
            let found = if steps < 4 {
                SettingsState::Corrupt
            } else {
                SettingsState::Ready
            };
            assert_eq!(state(&restarted), (found, true, vec![]));
            assert_eq!(restarted.get().enabled_services.codex, !killed);
            assert!(!allowed(&mut restarted, Trigger::Scheduled));
            if !killed {
                break;
            }
            steps += 1;
        }
        assert_eq!(steps, 6, "before and after each of the three writes");
    }

    #[test]
    fn a_file_changed_outside_is_judged_again_before_saving() {
        let change = json!({ "barLocked": true });
        let sb = Sandbox::new("outside");
        let start = || open(sb.seed(VALID));

        // A normal file: only this change is added to it.
        let mut store = start();
        sb.seed(
            br#"{"schemaVersion":1,"displayMode":"remaining","enabledServices":{"codex":true}}"#,
        );
        let next = store.update(&change, no_run, absent);
        assert!(next.bar_locked && !next.bar_compact && next.enabled_services.codex);
        assert_eq!(next.display_mode, "remaining");
        assert_eq!(next, open(sb.file()).get());
        store.set_bar_position(BarPosition { x: 3, y: 4 }, absent);
        let now = open(sb.file()).get();
        assert!(now.bar_locked && now.bar_position == Some(BarPosition { x: 3, y: 4 }));

        // Another version: as if it had been there from the start.
        let mut store = start();
        let future = br#"{"schemaVersion":2,"new":1}"#;
        sb.seed(future);
        assert!(!store.update(&change, no_run, absent).bar_locked);
        assert_eq!(
            state(&store),
            (SettingsState::Unsupported, false, vec![SaveWarning::Failed])
        );
        assert!(!allowed(&mut store, Trigger::Manual));
        assert_eq!(
            (store.get(), fs::read(sb.file()).unwrap()),
            (open(sb.file()).get(), future.to_vec())
        );

        // Unreadable.
        let mut store = start();
        let lock = locked(&sb.file());
        assert!(!store.update(&change, no_run, absent).bar_locked);
        assert_eq!(
            state(&store),
            (SettingsState::Unreadable, false, vec![SaveWarning::Failed])
        );
        assert!(!allowed(&mut store, Trigger::Manual));
        drop(lock);
        assert_eq!(fs::read(sb.file()).unwrap(), VALID);
        assert!(
            allowed(&mut store, Trigger::Manual) && store.get().bar_compact,
            "judged again as soon as it can be read"
        );

        // Damaged: the change starts from the defaults, keeps a copy, and does not resume.
        let mut store = start();
        sb.seed(b"{outside");
        let next = store.update(
            &json!({ "enabledServices": { "codex": true } }),
            no_run,
            absent,
        );
        assert!(!next.bar_compact && next.enabled_services.codex);
        assert_eq!(
            fs::read(sb.0.join("tokusa/settings.corrupt.json")).unwrap(),
            b"{outside"
        );
        assert_eq!(state(&store), (SettingsState::Ready, true, vec![]));
        assert!(!allowed(&mut open(sb.file()), Trigger::Scheduled));

        // A manual sync never repairs a file.
        fs::write(sb.file(), b"{again").unwrap();
        assert!(!allowed(&mut store, Trigger::Manual));
        assert_eq!(state(&store).0, SettingsState::Corrupt);
        assert_eq!(fs::read(sb.file()).unwrap(), b"{again");
    }

    #[test]
    fn what_was_turned_off_for_this_run_stays_off_when_the_file_changes() {
        let sb = Sandbox::new("carry");
        let path = sb.seed(VALID);
        let mut store = open(path.clone());
        let lock = write_locked(&path);
        store.update(
            &json!({ "showServices": { "claude": false } }),
            no_run,
            absent,
        );
        drop(lock);
        fs::write(&path, br#"{"schemaVersion":1,"barAlign":"left"}"#).unwrap();
        store.update(&json!({ "barLocked": true }), no_run, absent);
        let saved = open(path).get();
        assert!(!saved.show_services.claude && saved.bar_locked && saved.bar_align == "left");
    }

    #[test]
    fn stores_in_one_app_do_not_lose_each_others_changes() {
        for round in 0..30 {
            let sb = Sandbox::new("two-stores");
            let path = sb.seed(VALID);
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                for patch in [
                    json!({ "barLocked": true }),
                    json!({ "displayMode": "remaining" }),
                ] {
                    let (path, start) = (path.clone(), &start);
                    s.spawn(move || {
                        let mut store = open(path);
                        start.wait();
                        store.update(&patch, no_run, absent);
                    });
                }
            });
            let both = open(path).get();
            assert!(
                both.bar_locked && both.display_mode == "remaining",
                "round {round}"
            );
            assert_eq!(sb.names(), ["settings.json"]);
        }
    }

    #[test]
    fn a_blocked_folder_is_not_a_first_run() {
        let sb = Sandbox::new("blocked");
        fs::write(sb.0.join("tokusa"), b"a file").unwrap();
        for path in [
            sb.file(),
            sb.0.join("missing").join("tokusa").join("settings.json"),
        ] {
            let mut store = open(path);
            assert_eq!(state(&store), (SettingsState::Unavailable, false, vec![]));
            assert!(!allowed(&mut store, Trigger::Manual));
            store.update(&json!({ "barCompact": true }), no_run, absent);
            assert_eq!(
                state(&store),
                (SettingsState::Unavailable, false, vec![SaveWarning::Failed])
            );
        }
        assert_eq!(fs::read(sb.0.join("tokusa")).unwrap(), b"a file");
        assert!(!sb.0.join("missing").exists());
    }

    #[test]
    fn warnings_do_not_replace_each_other() {
        let sb = Sandbox::new("warnings");
        let path = sb.seed(VALID);
        let other = || Ok(RunEntry::Other);
        let mut store = SettingsStore::load(Some(path.clone()), other());
        let seen = |store: &SettingsStore| {
            (
                store.view().runtime.run_state,
                store.view().runtime.save_warning,
            )
        };
        assert_eq!(
            seen(&store),
            (RunState::Conflict, vec![]),
            "shown although auto launch is off"
        );

        let lock = write_locked(&path);
        let hide = json!({ "showServices": { "codex": false } });
        store.update(&hide, no_run, other);
        assert_eq!(
            seen(&store),
            (RunState::Conflict, vec![SaveWarning::SwitchSessionOnly])
        );
        store.update(&hide, no_run, other);
        assert_eq!(
            seen(&store),
            (RunState::Conflict, vec![SaveWarning::SwitchSessionOnly]),
            "the same value again"
        );
        store.update(&json!({ "barLocked": true }), no_run, other);
        assert_eq!(
            seen(&store),
            (
                RunState::Conflict,
                vec![SaveWarning::SwitchSessionOnly, SaveWarning::Failed]
            )
        );
        store.update(&hide, no_run, || Err(SettingsError::RunFailed));
        assert_eq!(
            seen(&store),
            (RunState::Unknown, vec![SaveWarning::SwitchSessionOnly]),
            "still only in this run"
        );
        drop(lock);

        // The startup entry is read again after every save, whoever changed it.
        assert!(
            store
                .update(&hide, no_run, || Ok(RunEntry::Own))
                .auto_launch
        );
        assert_eq!(seen(&store), (RunState::On, vec![]), "saved now");
        store.set_bar_position(BarPosition { x: 1, y: 2 }, absent);
        assert_eq!(
            (seen(&store), store.get().auto_launch),
            ((RunState::Off, vec![]), false)
        );

        // Settings that cannot be read, a conflict and a failed save are all visible at once.
        let lock = locked(&path);
        let mut store = SettingsStore::load(Some(path.clone()), other());
        store.update(&json!({ "barLocked": true }), no_run, other);
        assert_eq!(
            state(&store),
            (SettingsState::Unreadable, false, vec![SaveWarning::Failed])
        );
        assert_eq!(seen(&store).0, RunState::Conflict);
        drop(lock);
    }

    #[test]
    fn only_what_must_outlast_the_app_is_written() {
        let sb = Sandbox::new("disk");
        let mut store = SettingsStore::load(Some(sb.seed(b"{")), Ok(RunEntry::Other));
        store.update(&json!({ "barCompact": true, "settingsState": "ready", "runState": "on", "saveWarning": ["failed"] }), no_run, absent);
        let view = serde_json::to_value(store.view()).unwrap();
        let file = saved(&sb);
        assert_eq!(
            state(&store),
            (SettingsState::Ready, true, vec![]),
            "a patch cannot set these"
        );
        assert_eq!(store.view().runtime.run_state, RunState::Off);
        for key in ["settingsState", "runState", "saveWarning"] {
            assert!(view.get(key).is_some() && file.get(key).is_none(), "{key}");
        }
        let mut want = serde_json::to_value(store.get()).unwrap();
        want["schemaVersion"] = json!(1);
        want["resumeRequired"] = json!(true);
        want["retryRequiresUser"] = json!(PerCli::<bool>::default());
        assert_eq!(file, want);
    }

    #[test]
    fn every_disconnect_applies_even_if_it_cannot_be_saved() {
        let sb = Sandbox::new("disconnect");
        let bytes = br#"{"schemaVersion":1,"enabledServices":{"claude":true,"codex":true}}"#;
        let path = sb.seed(bytes);
        let mut store = open(path.clone());
        assert_eq!(
            look(&mut store, Trigger::Scheduled).enabled,
            [true, true, false]
        );
        let _lock = write_locked(&path);
        let patch = json!({ "enabledServices": { "claude": false, "antigravity": true }, "barLocked": true });
        assert!(!store.update(&patch, no_run, absent).bar_locked);
        assert_eq!(
            look(&mut store, Trigger::SettingsChange).enabled,
            [false, true, false]
        );
        assert_eq!(
            state(&store).2,
            vec![SaveWarning::SwitchSessionOnly, SaveWarning::Failed],
            "only a part was applied"
        );
        store.update(&json!({}), no_run, absent);
        assert_eq!(
            state(&store).2,
            vec![SaveWarning::SwitchSessionOnly],
            "still not saved"
        );
    }

    #[test]
    fn damaged_backup_is_one_file_and_a_failed_backup_overwrites_nothing() {
        let sb = Sandbox::new("backup");
        let path = sb.seed(b"second");
        let backup = path.with_file_name("settings.corrupt.json");
        fs::write(&backup, b"first").unwrap();
        open(path.clone()).update(&json!({ "barCompact": true }), no_run, absent);
        assert_eq!(fs::read(&backup).unwrap(), b"second");
        assert_eq!(sb.names().len(), 2);

        fs::write(&path, b"third").unwrap();
        let mut store = open(path.clone());
        let lock = locked(&backup);
        let next = store.update(&json!({ "barCompact": true }), no_run, absent);
        assert!(!next.bar_compact);
        assert_eq!(
            state(&store),
            (SettingsState::Corrupt, true, vec![SaveWarning::Failed])
        );
        drop(lock);
        assert_eq!(fs::read(&path).unwrap(), b"third");
        assert_eq!(fs::read(&backup).unwrap(), b"second");
        assert_eq!(sb.names().len(), 2, "no temporary file is left");
        assert!(!allowed(&mut store, Trigger::Manual));
    }

    #[test]
    fn unknown_version_is_never_overwritten() {
        for v in ["2", "0", "\"1\"", "null"] {
            let sb = Sandbox::new(&format!(
                "version{}",
                v.len() * 10 + v.as_bytes()[0] as usize
            ));
            let bytes = format!(r#"{{"schemaVersion":{v},"barCompact":true}}"#).into_bytes();
            let mut store = open(sb.seed(&bytes));
            assert_eq!(state(&store), (SettingsState::Unsupported, false, vec![]));
            assert!(!allowed(&mut store, Trigger::Scheduled));

            assert!(
                !store
                    .update(&json!({ "barCompact": true }), no_run, absent)
                    .bar_compact
            );
            store.set_bar_position(BarPosition { x: 1, y: 2 }, absent);
            assert_eq!(store.get().bar_position, None);
            let off = store.update(
                &json!({ "showServices": { "claude": false }, "barLocked": true }),
                no_run,
                absent,
            );
            assert!(
                !off.show_services.claude && !off.bar_locked,
                "only turning off applies"
            );
            assert_eq!(
                state(&store),
                (
                    SettingsState::Unsupported,
                    false,
                    vec![SaveWarning::SwitchSessionOnly, SaveWarning::Failed]
                )
            );
            assert!(!allowed(&mut store, Trigger::Manual));
            assert_eq!(fs::read(sb.file()).unwrap(), bytes);
            assert_eq!(sb.names(), ["settings.json"]);
        }
    }

    #[test]
    fn missing_location_never_falls_back_to_the_current_folder() {
        let list = || -> Vec<_> {
            fs::read_dir(".")
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect()
        };
        let before = list();
        let mut store = SettingsStore::load(None, Ok(RunEntry::Absent));
        assert!(!allowed(&mut store, Trigger::Manual));
        assert!(
            !store
                .update(&json!({ "barCompact": true }), no_run, absent)
                .bar_compact
        );
        assert_eq!(
            state(&store),
            (SettingsState::Unavailable, false, vec![SaveWarning::Failed])
        );
        assert_eq!(before, list());
    }

    #[test]
    fn unreadable_file_is_not_replaced_and_a_failed_write_keeps_the_old_file() {
        let sb = Sandbox::new("locked");
        let path = sb.seed(VALID);
        let lock = locked(&path);
        let mut store = open(path.clone());
        assert_eq!(state(&store), (SettingsState::Unreadable, false, vec![]));
        // Nobody knows whether these files are meant to be there.
        store.claude_file_remains = true;
        store.cli_choice_remains = [true; 3];
        assert_eq!(warnings(&store), Vec::<Value>::new());
        assert!(!allowed(&mut store, Trigger::Manual));
        store.update(&json!({ "barLocked": true }), no_run, absent);
        drop(lock);
        assert_eq!(fs::read(&path).unwrap(), VALID);

        let mut store = open(path.clone());
        assert!(store.get().bar_compact && allowed(&mut store, Trigger::Scheduled));
        let lock = write_locked(&path);
        assert!(
            !store
                .update(&json!({ "barLocked": true }), no_run, absent)
                .bar_locked
        );
        assert_eq!(state(&store).2, vec![SaveWarning::Failed]);
        assert!(
            !store
                .update(
                    &json!({ "showServices": { "codex": false } }),
                    no_run,
                    absent
                )
                .show_services
                .codex
        );
        assert_eq!(state(&store).2, vec![SaveWarning::SwitchSessionOnly]);
        assert!(
            allowed(&mut store, Trigger::Scheduled),
            "a failed save does not stop queries"
        );
        drop(lock);
        assert_eq!(fs::read(&path).unwrap(), VALID);
        assert_eq!(sb.names(), ["settings.json"]);
        assert!(
            store
                .update(&json!({ "barLocked": true }), no_run, absent)
                .bar_locked
        );
        assert_eq!(state(&store), (SettingsState::Ready, false, vec![]));
    }

    #[test]
    fn auto_launch_shows_the_real_startup_entry() {
        let sb = Sandbox::new("run-view");
        let on = sb.seed(br#"{"schemaVersion":1,"autoLaunch":true}"#);
        for (run, state) in [
            (Ok(RunEntry::Own), RunState::On),
            (Ok(RunEntry::Absent), RunState::Off),
            (Ok(RunEntry::Other), RunState::Conflict),
            (Err(SettingsError::RunFailed), RunState::Unknown),
        ] {
            let view = SettingsStore::load(Some(on.clone()), run).view();
            assert_eq!(
                (view.runtime.run_state, view.settings.auto_launch),
                (state, state == RunState::On)
            );
        }

        // The entry survives damaged settings until the user turns it off.
        let run = Cell::new(Ok(RunEntry::Own));
        let mut store = SettingsStore::load(Some(sb.seed(b"{")), run.get());
        assert_eq!(
            (
                store.view().runtime.settings_state,
                store.view().runtime.run_state
            ),
            (SettingsState::Corrupt, RunState::On)
        );
        let set = |on: bool| {
            run.set(Ok(if on { RunEntry::Own } else { RunEntry::Absent }));
            Ok(())
        };
        assert!(
            !store
                .update(&json!({ "autoLaunch": false }), set, || run.get())
                .auto_launch
        );
        assert_eq!(
            (run.get(), store.view().runtime.run_state),
            (Ok(RunEntry::Absent), RunState::Off)
        );
    }

    #[test]
    fn auto_launch_failures_are_not_shown_as_success() {
        let sb = Sandbox::new("run-fail");
        let path = sb.seed(VALID);
        let turn_on = json!({ "autoLaunch": true });
        let turn_off = json!({ "autoLaunch": false });
        let result = |store: &SettingsStore| {
            (
                store.view().runtime.run_state,
                store.view().runtime.save_warning,
            )
        };
        for (e, run, shown) in [
            (
                SettingsError::RunConflict,
                RunEntry::Other,
                (RunState::Conflict, vec![SaveWarning::Failed]),
            ),
            (
                SettingsError::RunFailed,
                RunEntry::Absent,
                (RunState::Off, vec![SaveWarning::Failed]),
            ),
        ] {
            let mut store = open(path.clone());
            // Finding out about the conflict is not a failed change.
            store.update(&json!({ "barAlign": "left" }), no_run, || Ok(run));
            assert_eq!(result(&store), (shown.0, vec![]));
            assert!(!store.update(&turn_on, |_| Err(e), || Ok(run)).auto_launch);
            assert_eq!(result(&store), shown);
            store.set_bar_position(
                BarPosition {
                    x: run as i32,
                    y: 0,
                },
                || Ok(run),
            );
            assert_eq!(result(&store), (shown.0, vec![]), "the next change worked");
        }
        // It seemed to work, but somebody else was faster.
        let mut store = open(path.clone());
        let other = || Ok(RunEntry::Other);
        assert!(!store.update(&turn_on, |_| Ok(()), other).auto_launch);
        assert_eq!(
            result(&store),
            (RunState::Conflict, vec![SaveWarning::Failed])
        );
        // Turning off fails: the entry is read again instead of being guessed.
        let fail = |_: bool| Err(SettingsError::RunFailed);
        let mut store = SettingsStore::load(Some(path.clone()), Ok(RunEntry::Own));
        assert!(
            store
                .update(&turn_off, fail, || Ok(RunEntry::Own))
                .auto_launch
        );
        assert!(
            store
                .update(&turn_off, fail, || Err(SettingsError::RunFailed))
                .auto_launch
        );
        assert_eq!(
            result(&store),
            (RunState::Unknown, vec![SaveWarning::Failed])
        );
        assert!(!store.update(&turn_off, fail, absent).auto_launch);
        assert_eq!(result(&store), (RunState::Off, vec![SaveWarning::Failed]));

        // Registered but not saved: undone. If undoing fails too, the real state is shown.
        let run = Cell::new(Ok(RunEntry::Absent));
        let mut store = open(path.clone());
        let _lock = write_locked(&path);
        let mut calls = Vec::new();
        let set = |on: bool| {
            calls.push(on);
            run.set(Ok(if on { RunEntry::Own } else { RunEntry::Absent }));
            Ok(())
        };
        assert!(!store.update(&turn_on, set, || run.get()).auto_launch);
        assert_eq!(calls, [true, false]);
        assert_eq!(result(&store), (RunState::Off, vec![SaveWarning::Failed]));
        let set = |on: bool| {
            if on {
                Ok(())
            } else {
                Err(SettingsError::RunFailed)
            }
        };
        assert!(
            store
                .update(&turn_on, set, || Ok(RunEntry::Own))
                .auto_launch
        );
        assert_eq!(result(&store), (RunState::On, vec![SaveWarning::Failed]));
    }

    /// Denies everybody these rights, in the notation of icacls.
    pub fn deny(path: &Path, rights: &str) {
        icacls(path, &["/deny", &format!("*S-1-1-0:{rights}")]);
    }

    pub fn allow_again(path: &Path) {
        icacls(path, &["/remove:d", "*S-1-1-0"]);
    }

    fn icacls(path: &Path, args: &[&str]) {
        let done = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .output();
        assert!(done.unwrap().status.success());
    }

    /// Nobody can make files and folders in `dir` any longer. Reading stays possible.
    pub fn deny_adding(dir: &Path) {
        deny(dir, "(OI)(CI)(WD,AD)");
        assert!(
            fs::write(dir.join("probe"), "").is_err() && fs::create_dir(dir.join("probe")).is_err()
        );
    }

    #[test]
    fn a_folder_that_cannot_be_written_to_blocks_queries() {
        for (name, folder, file) in [
            ("deny-nothing-yet", false, None),
            ("deny-no-file", true, None),
            ("deny-valid-file", true, Some(VALID)),
            ("deny-damaged-file", true, Some(&b"{"[..])),
        ] {
            let sb = Sandbox::new(name);
            if folder {
                fs::create_dir_all(sb.0.join("tokusa")).unwrap();
            }
            if let Some(bytes) = file {
                sb.seed(bytes);
            }
            deny_adding(&if folder {
                sb.0.join("tokusa")
            } else {
                sb.0.clone()
            });
            let before = sb.names();
            let mut store = open(sb.file());
            assert_eq!(state(&store).0, SettingsState::Unavailable, "{name}");
            for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
                assert!(!allowed(&mut store, trigger), "{name}");
            }
            store.update(
                &json!({ "enabledServices": { "codex": true } }),
                no_run,
                absent,
            );
            assert!(!allowed(&mut store, Trigger::Manual), "{name}");
            assert_eq!(sb.names(), before, "{name}: nothing was written");
            assert_eq!(fs::read(sb.file()).ok().as_deref(), file, "{name}");
        }

        // Only the file is held by another program, the folder is fine.
        let sb = Sandbox::new("deny-only-locked");
        let _lock = write_locked(&sb.seed(VALID));
        let mut store = open(sb.file());
        assert_eq!(state(&store), (SettingsState::Ready, false, vec![]));
        assert!(allowed(&mut store, Trigger::Scheduled));
    }

    #[test]
    fn a_folder_that_loses_the_right_blocks_from_the_next_change_on() {
        let sb = Sandbox::new("deny-later");
        let mut store = open(sb.seed(br#"{"schemaVersion":1,"showServices":{"claude":false}}"#));
        assert!(allowed(&mut store, Trigger::Scheduled));
        deny_adding(&sb.0.join("tokusa"));
        store.update(&json!({ "barLocked": true }), no_run, absent);
        assert_eq!(
            state(&store),
            (SettingsState::Unavailable, false, vec![SaveWarning::Failed])
        );
        assert!(!allowed(&mut store, Trigger::Manual));
        assert!(
            !store.get().show_services.claude,
            "what the file says is still shown"
        );
    }

    #[test]
    fn what_counts_is_whether_the_file_can_be_made_or_replaced() {
        let ready = |sb: &Sandbox| state(&open(sb.file())).0 == SettingsState::Ready;
        let saves = |sb: &Sandbox| {
            open(sb.file()).update(&json!({ "barLocked": true }), no_run, absent);
            fs::read(sb.file())
                .is_ok_and(|raw| StoredSettings::parse(&raw).unwrap().settings.bar_locked)
        };
        // The prediction and what really happens agree each time.
        for (name, seed, on, rights, expected) in [
            ("no-subfolders", true, "tokusa", "(AD)", true),
            ("no-files", true, "tokusa", "(WD)", false),
            ("nobody-deletes", true, "tokusa", "(OI)(DE,DC)", false),
            (
                "deletes-by-folder",
                true,
                "tokusa/settings.json",
                "(DE)",
                true,
            ),
            ("above-no-folder", false, "", "(AD)", false),
            ("above-no-files", false, "", "(WD)", true),
            // The folder that would be made gets this one, not the folder it is made in.
            ("above-for-new", false, "", "(CI)(IO)(WD)", false),
            ("above-for-new-folders", false, "", "(CI)(IO)(AD)", true),
        ] {
            let sb = Sandbox::new(&format!("rights-{name}"));
            if seed {
                sb.seed(VALID);
            }
            deny(&sb.0.join(on), rights);
            let before = sb.names();
            assert_eq!(ready(&sb), expected, "{name}");
            assert_eq!(sb.names(), before, "{name}: looking writes nothing");
            assert_eq!(saves(&sb), expected, "{name}");
            for path in [sb.0.clone(), sb.0.join("tokusa"), sb.file()] {
                if path.exists() {
                    allow_again(&path);
                }
            }
        }
    }

    #[test]
    fn a_refused_write_blocks_queries_at_once() {
        for first_save in [false, true] {
            let sb = Sandbox::new(&format!("refused-{first_save}"));
            if !first_save {
                sb.seed(VALID);
            }
            let mut store = open(sb.file());
            assert!(allowed(&mut store, Trigger::Scheduled));
            let dir = sb.0.join("tokusa");
            let (denied, above) = (dir.clone(), sb.0.clone());
            let lose = move || {
                if first_save {
                    deny(&above, "(CI)(IO)(WD)");
                } else {
                    deny(&denied, "(WD)");
                }
            };
            BEFORE_WRITE.set(Some((sb.file(), Box::new(lose))));
            let patch = json!({ "barLocked": true });
            assert!(!store.update(&patch, no_run, absent).bar_locked);
            let blocked = (SettingsState::Unavailable, false, vec![SaveWarning::Failed]);
            // At once, before anything looks again.
            assert_eq!(state(&store), blocked);
            assert!(!store.policy().allowed);
            for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
                assert!(!allowed(&mut store, trigger));
            }
            allow_again(&sb.0);
            allow_again(&dir);
            assert!(store.update(&patch, no_run, absent).bar_locked);
            assert_eq!(state(&store), (SettingsState::Ready, false, vec![]));
        }
    }

    #[test]
    fn while_an_end_cannot_be_saved_nothing_is_asked_and_the_settings_say_so() {
        let sb = Sandbox::new("end-refused");
        let connected =
            br#"{"schemaVersion":1,"enabledServices":{"codex":true,"antigravity":true}}"#;
        let mut store = open(sb.seed(connected));
        store.end(ServiceId::Codex);
        // The new file is gone before it can take the place of the old one.
        let (folder, file) = (sb.0.join("tokusa"), sb.file());
        let written = move || {
            for entry in fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_some_and(|end| end == "tmp") {
                    fs::remove_file(path).unwrap();
                }
            }
        };
        let begins = move || BEFORE_WRITE.set(Some((file, Box::new(written))));
        BEFORE_WRITE.set(Some((sb.file(), Box::new(begins))));
        assert!(!allowed(&mut store, Trigger::Scheduled));
        let policy = store.policy();
        assert_eq!((policy.allowed, policy.resumable), (false, false));
        assert_eq!(state(&store).0, SettingsState::Unavailable);
        // The next look saves it.
        assert!(allowed(&mut store, Trigger::Scheduled));
        assert_eq!(state(&store).0, SettingsState::Ready);
        assert_eq!(saved(&sb)["enabledServices"]["codex"], false);
    }

    #[test]
    fn a_right_lost_while_running_blocks_the_next_query() {
        for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
            for resume in [false, true] {
                let sb = Sandbox::new(&format!("lost-{trigger:?}-{resume}"));
                let text = format!(r#"{{"schemaVersion":1,"resumeRequired":{resume}}}"#);
                let mut store = open(sb.seed(text.as_bytes()));
                deny(&sb.0.join("tokusa"), "(WD)");
                assert!(!allowed(&mut store, trigger));
                assert_eq!(state(&store).0, SettingsState::Unavailable);
                assert_eq!(state(&store).1, resume, "a sync does not resume here");
                allow_again(&sb.0.join("tokusa"));
                assert_eq!(
                    allowed(&mut store, trigger),
                    !resume || trigger == Trigger::Manual
                );
            }
        }
    }

    #[test]
    fn what_waits_for_a_location_is_shown_but_not_set_by_a_webview() {
        let sb = Sandbox::new("cli-setup");
        let connect =
            json!({ "enabledServices": { "claude": true, "codex": true, "antigravity": true } });
        let mut store = open(sb.seed(b"{"));
        store.update(&connect, no_run, absent);
        let search = json!({ "codex": "discoverOnce", "antigravity": "discoverOnce" });
        assert_eq!(saved(&sb)["cliSetup"], search);
        assert!(store.set_cli_setup(CliKind::Antigravity, Some(CliSetup::ChooseRequired)));
        let both = json!({ "codex": "discoverOnce", "antigravity": "chooseRequired" });
        assert_eq!(saved(&sb)["cliSetup"], both);
        assert_eq!(json!(store.view())["cliSetup"], both);
        // A webview can neither end nor start the waiting.
        for forged in [json!({}), Value::Null, json!({ "codex": null })] {
            let patch = json!({ "cliSetup": forged, "barCompact": !store.get().bar_compact });
            store.update(&patch, no_run, absent);
            assert_eq!(saved(&sb)["cliSetup"], both);
        }
        let mut store = open(sb.file());
        let waiting = [
            None,
            Some(CliSetup::DiscoverOnce),
            Some(CliSetup::ChooseRequired),
        ];
        assert_eq!(look(&mut store, Trigger::Manual).waiting, waiting);
        // Disconnecting one ends it for that one, and connecting normally does not bring it back.
        let codex = |on: bool| json!({ "enabledServices": { "codex": on } });
        store.update(&codex(false), no_run, absent);
        assert_eq!(
            saved(&sb)["cliSetup"],
            json!({ "antigravity": "chooseRequired" })
        );
        store.update(&codex(true), no_run, absent);
        assert_eq!(
            saved(&sb)["cliSetup"],
            json!({ "antigravity": "chooseRequired" })
        );
        assert!(store.set_cli_setup(CliKind::Antigravity, None));
        assert_eq!(saved(&sb).get("cliSetup"), None);

        // Only the three services and the two values exist.
        for bad in [
            json!({ "claude": "later" }),
            json!({ "codex": "later" }),
            json!("discoverOnce"),
            json!({ "other": "chooseRequired" }),
        ] {
            let text = json!({ "schemaVersion": 1, "cliSetup": bad }).to_string();
            let store = open(sb.seed(text.as_bytes()));
            assert_eq!(state(&store).0, SettingsState::Corrupt, "{bad}");
        }
    }

    fn warnings(store: &SettingsStore) -> Vec<Value> {
        let view = serde_json::to_value(store.view()).unwrap();
        view["saveWarning"].as_array().unwrap().clone()
    }

    #[test]
    fn every_combination_of_warnings_is_listed_in_order() {
        let (resume, switch, failed) = ("resumeSessionOnly", "switchSessionOnly", "failed");
        for bits in 0..64 {
            let sb = Sandbox::new("combine");
            let path = sb.seed(br#"{"schemaVersion":1,"resumeRequired":true}"#);
            let mut store = open(path.clone());
            let _lock = write_locked(&path);
            // The other way round, so that the order does not come from what happened first.
            let mut want = Vec::new();
            if bits & 2 != 0 {
                store.update(
                    &json!({ "showServices": { "claude": false } }),
                    no_run,
                    absent,
                );
                store.update(
                    &json!({ "showServices": { "codex": false } }),
                    no_run,
                    absent,
                );
                want.push(switch);
            }
            if bits & 4 != 0 {
                store.update(&json!({ "barLocked": true }), no_run, absent);
                store.update(&json!({ "barLocked": true }), no_run, absent);
                want.push(failed);
            }
            if bits & 1 != 0 {
                assert!(allowed(&mut store, Trigger::Manual));
                want.insert(0, resume);
            }
            if bits & 8 != 0 {
                store.claude_file_remains = true;
                want.push("claudeFileRemains");
            }
            // One or both, it is said once.
            store.cli_choice_remains = [false, bits & 16 != 0, bits & 32 != 0];
            if bits & 48 != 0 {
                want.push("cliChoiceRemains");
            }
            assert_eq!(warnings(&store), want, "{bits}");
        }
    }

    #[test]
    fn the_resume_warning_goes_only_when_the_file_says_so() {
        let sb = Sandbox::new("gone-resume");
        let path = sb.seed(br#"{"schemaVersion":1,"resumeRequired":true}"#);
        let mut store = open(path.clone());
        let lock = write_locked(&path);
        look(&mut store, Trigger::Manual);
        store.update(&json!({ "barLocked": true }), no_run, absent);
        assert_eq!(warnings(&store), ["resumeSessionOnly", "failed"]);
        drop(lock);
        store.update(&json!({ "barCompact": true }), no_run, absent);
        assert_eq!(
            warnings(&store),
            ["resumeSessionOnly"],
            "another save worked, the file still blocks"
        );
        assert_eq!(saved(&sb)["resumeRequired"], json!(true));
        assert!(allowed(&mut store, Trigger::Manual));
        assert_eq!(
            (warnings(&store), saved(&sb)["resumeRequired"].clone()),
            (vec![], json!(false))
        );
    }

    #[test]
    fn the_switch_warning_goes_when_every_switch_agrees_with_the_file() {
        let sb = Sandbox::new("gone-switch");
        let path = sb.seed(br#"{"schemaVersion":1,"enabledServices":{"claude":true}}"#);
        let show = |on: bool| json!({ "showServices": { "codex": on } });
        let connect = |on: bool| json!({ "enabledServices": { "claude": on } });

        // Turned on again, one after the other, while the file still cannot be written.
        let mut store = open(path.clone());
        let lock = write_locked(&path);
        store.update(&show(false), no_run, absent);
        store.update(&connect(false), no_run, absent);
        assert_eq!(warnings(&store), ["switchSessionOnly"]);
        assert!(
            store
                .update(&show(true), no_run, absent)
                .show_services
                .codex
        );
        assert_eq!(
            warnings(&store),
            ["switchSessionOnly"],
            "Claude is still off for this run only"
        );
        // Connecting is more than taking the disconnect back: it has to be saved.
        let after = store.update(&connect(true), no_run, absent);
        assert!(!after.enabled_services.claude);
        assert_eq!(warnings(&store), ["switchSessionOnly", "failed"]);

        // Saved together with a later change.
        drop(lock);
        store.update(&json!({ "barCompact": true }), no_run, absent);
        assert_eq!(warnings(&store), Vec::<Value>::new());
        assert_eq!(saved(&sb)["enabledServices"]["claude"], json!(false));
    }

    #[test]
    fn the_failed_warning_goes_with_the_next_change_that_works() {
        let sb = Sandbox::new("gone-failed");
        let path = sb.seed(br#"{"schemaVersion":1,"resumeRequired":true}"#);
        let mut store = open(path.clone());
        let lock = write_locked(&path);
        look(&mut store, Trigger::Manual);
        store.update(&json!({ "barLocked": true }), no_run, absent);
        look(&mut store, Trigger::Manual);
        look(&mut store, Trigger::Scheduled);
        assert_eq!(
            warnings(&store),
            ["resumeSessionOnly", "failed"],
            "a sync is not a change"
        );
        store.update(
            &json!({ "showServices": { "codex": false } }),
            no_run,
            absent,
        );
        assert_eq!(warnings(&store), ["resumeSessionOnly", "switchSessionOnly"]);
        drop(lock);
    }

    #[test]
    fn warnings_come_and_go_one_by_one() {
        let (resume, switch, failed) = ("resumeSessionOnly", "switchSessionOnly", "failed");
        let sb = Sandbox::new("one-by-one");
        let damaged =
            r#"{"schemaVersion":1,"resumeRequired":true,"enabledServices":{"claude":true}"#;
        let path = sb.seed(format!("{damaged}}}").as_bytes());
        let mut store = open(path.clone());
        let lock = write_locked(&path);
        assert_eq!(warnings(&store), Vec::<Value>::new());
        for _ in 0..2 {
            look(&mut store, Trigger::Manual);
            store.update(
                &json!({ "showServices": { "codex": false } }),
                no_run,
                absent,
            );
            store.update(
                &json!({ "enabledServices": { "claude": false } }),
                no_run,
                absent,
            );
            store.update(&json!({ "barLocked": true }), no_run, absent);
            assert_eq!(warnings(&store), [resume, switch, failed]);
        }
        drop(lock);

        // Somebody else hides Codex in the file. Claude is still off for this run only.
        fs::write(
            &path,
            format!(r#"{damaged},"showServices":{{"codex":false}}}}"#),
        )
        .unwrap();
        let lock = write_locked(&path);
        store.update(&json!({ "barLocked": true }), no_run, absent);
        assert_eq!(warnings(&store), [resume, switch, failed]);
        store.update(
            &json!({ "enabledServices": { "claude": true } }),
            no_run,
            absent,
        );
        assert_eq!(warnings(&store), [resume, switch, failed]);
        drop(lock);
        store.look(Trigger::Poll, NO_SERVICE);
        assert_eq!(warnings(&store), [resume, failed]);
        store.update(&json!({ "barLocked": true }), no_run, absent);
        assert_eq!(warnings(&store), [resume]);
        look(&mut store, Trigger::Manual);
        assert_eq!(warnings(&store), Vec::<Value>::new());
        assert_eq!(warnings(&open(path)), Vec::<Value>::new());
    }

    #[test]
    fn a_failed_startup_entry_does_not_hide_a_switch_that_was_not_saved() {
        let sb = Sandbox::new("run-and-save");
        let path = sb.seed(br#"{"schemaVersion":1,"enabledServices":{"claude":true}}"#);
        let mut store = SettingsStore::load(Some(path.clone()), Ok(RunEntry::Own));
        let _lock = write_locked(&path);
        let patch = json!({ "autoLaunch": false, "enabledServices": { "claude": false } });
        let next = store.update(
            &patch,
            |_| Err(SettingsError::RunFailed),
            || Ok(RunEntry::Own),
        );
        assert!(next.auto_launch && !next.enabled_services.claude);
        assert_eq!(warnings(&store), ["switchSessionOnly", "failed"]);
    }

    #[test]
    fn warnings_come_from_the_store_only() {
        let sb = Sandbox::new("own-warnings");
        let mut store = open(sb.seed(VALID));
        for forged in [json!(["failed"]), json!("failed"), json!(null)] {
            store.update(
                &json!({ "saveWarning": forged, "barLocked": true }),
                no_run,
                absent,
            );
            assert_eq!(warnings(&store), Vec::<Value>::new());
        }
        let lock = write_locked(&sb.file());
        store.update(
            &json!({ "barLocked": false, "saveWarning": [] }),
            no_run,
            absent,
        );
        assert_eq!(warnings(&store), ["failed"]);
        drop(lock);
        store.update(&json!({ "barCompact": false }), no_run, absent);
        assert_eq!(saved(&sb).get("saveWarning"), None);
    }
}
