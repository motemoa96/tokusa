//! The settings file: what it may contain, and what it says right now. The app and the status
//! line program judge it with the same code. Nothing here writes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use serde::de::{DeserializeOwned, Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use windows_sys::Win32::Foundation::{LocalFree, ERROR_SHARING_VIOLATION, ERROR_SUCCESS};
use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    AccessCheck, CreatePrivateObjectSecurityEx, DestroyPrivateObjectSecurity, DuplicateToken,
    SecurityImpersonation, DACL_SECURITY_INFORMATION, GENERIC_MAPPING, GROUP_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PRIVILEGE_SET, SEF_DACL_AUTO_INHERIT, TOKEN_DUPLICATE, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ADD_FILE,
    FILE_ADD_SUBDIRECTORY, FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_READ_ATTRIBUTES,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const SCHEMA_VERSION: u64 = 1;

/// The settings file as found at the start. Anything but `Ready` blocks usage queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SettingsState {
    Ready,
    /// Damaged. Replaced, after keeping a copy, only when the user changes a setting.
    Corrupt,
    Unreadable,
    /// Made by another version. Never overwritten, like `Unreadable`.
    Unsupported,
    /// There is no folder to save in, or nothing can be saved in it.
    Unavailable,
}

pub fn default_settings_path() -> Option<PathBuf> {
    dirs::config_dir()
        .filter(|base| base.is_absolute())
        .map(|base| base.join("tokusa").join("settings.json"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BarPosition {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShowServices {
    #[serde(default = "default_true")]
    pub claude: bool,
    #[serde(default = "default_true")]
    pub codex: bool,
    #[serde(default = "default_true")]
    pub antigravity: bool,
}

impl Default for ShowServices {
    fn default() -> Self {
        Self {
            claude: true,
            codex: true,
            antigravity: true,
        }
    }
}

impl ShowServices {
    /// In the order of `ServiceId::ALL`.
    pub fn flags(&self) -> [bool; 3] {
        [self.claude, self.codex, self.antigravity]
    }
}

/// Which services the user connected. Separate from what is shown; everything starts off.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct EnabledServices {
    pub claude: bool,
    pub codex: bool,
    pub antigravity: bool,
}

impl EnabledServices {
    /// In the order of `ServiceId::ALL`.
    pub fn flags(&self) -> [bool; 3] {
        [self.claude, self.codex, self.antigravity]
    }

    /// Turns the service at this place in `flags` on or off.
    pub fn set(&mut self, i: usize, on: bool) {
        *[&mut self.claude, &mut self.codex, &mut self.antigravity][i] = on;
    }

    /// Without the services that are off in `other`.
    pub fn and(&self, other: &Self) -> Self {
        Self {
            claude: self.claude && other.claude,
            codex: self.codex && other.codex,
            antigravity: self.antigravity && other.antigravity,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShowWindows {
    #[serde(default = "default_true")]
    pub five_hour: bool,
    #[serde(default = "default_true")]
    pub weekly: bool,
}

impl Default for ShowWindows {
    fn default() -> Self {
        Self {
            five_hour: true,
            weekly: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_bar_align() -> String {
    "right".to_string()
}

fn default_agent_style() -> String {
    "auto".to_string()
}

fn default_display_mode() -> String {
    "used".to_string()
}

/// Where the limits of Claude come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum ClaudeSource {
    /// The command that the user put in the status line of Claude Code.
    #[default]
    Statusline,
    /// The official CLI, which is then a CLI like the other two.
    Cli,
}

/// Only its name as text. By itself, serde would also take an object with that name in it.
impl TryFrom<String> for ClaudeSource {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        match name.as_str() {
            "statusline" => Ok(Self::Statusline),
            "cli" => Ok(Self::Cli),
            _ => Err("not one of the sources"),
        }
    }
}

/// JSON in which no object has the same name twice. Otherwise the last one would count, and nobody
/// would learn that the others said something else. Such a text is an error of its content
/// (`is_data`), not of its form.
pub struct Unique(pub Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(source: D) -> Result<Self, D::Error> {
        struct Any;
        impl<'de> Visitor<'de> for Any {
            type Value = Value;

            fn expecting(&self, text: &mut std::fmt::Formatter) -> std::fmt::Result {
                text.write_str("any value")
            }
            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_str<E>(self, value: &str) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
                let mut all = Vec::new();
                while let Some(Unique(item)) = items.next_element()? {
                    all.push(item);
                }
                Ok(Value::Array(all))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Value, A::Error> {
                let mut all = Map::new();
                while let Some((name, Unique(value))) = fields.next_entry::<String, _>()? {
                    if all.insert(name, value).is_some() {
                        return Err(A::Error::custom("the same name twice"));
                    }
                }
                Ok(Value::Object(all))
            }
        }
        source.deserialize_any(Any).map(Self)
    }
}

/// One value for each CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct PerCli<T> {
    pub claude: T,
    pub codex: T,
    pub antigravity: T,
}

impl<T: Copy> PerCli<T> {
    pub fn all(value: T) -> Self {
        Self {
            claude: value,
            codex: value,
            antigravity: value,
        }
    }

    pub fn get(&self, kind: CliKind) -> T {
        match kind {
            CliKind::Claude => self.claude,
            CliKind::Codex => self.codex,
            CliKind::Antigravity => self.antigravity,
        }
    }

    pub fn set(&mut self, kind: CliKind, value: T) {
        match kind {
            CliKind::Claude => self.claude = value,
            CliKind::Codex => self.codex = value,
            CliKind::Antigravity => self.antigravity = value,
        }
    }
}

/// Off unless turned on. One of the wrong type makes the whole file damaged, but for Claude it only
/// means off.
fn auto_flags<'de, D: Deserializer<'de>>(field: D) -> Result<PerCli<bool>, D::Error> {
    #[derive(Deserialize)]
    struct Flags {
        #[serde(default, deserialize_with = "true_or_off")]
        claude: bool,
        codex: Option<bool>,
        antigravity: Option<bool>,
    }
    let flags = Flags::deserialize(field)?;
    Ok(PerCli {
        claude: flags.claude,
        codex: flags.codex.unwrap_or(false),
        antigravity: flags.antigravity.unwrap_or(false),
    })
}

/// A missing entry is off. One of the wrong type makes the whole file damaged.
fn off_unless_on<'de, D: Deserializer<'de>>(field: D) -> Result<PerCli<bool>, D::Error> {
    #[derive(Deserialize)]
    struct Flags {
        claude: Option<bool>,
        codex: Option<bool>,
        antigravity: Option<bool>,
    }
    let flags = Flags::deserialize(field)?;
    Ok(PerCli {
        claude: flags.claude.unwrap_or(false),
        codex: flags.codex.unwrap_or(false),
        antigravity: flags.antigravity.unwrap_or(false),
    })
}

/// Whatever is not one of the known choices counts as not chosen.
pub fn known_or_default<T: DeserializeOwned + Default>(value: Option<&Value>) -> T {
    value
        .and_then(|value| T::deserialize(value).ok())
        .unwrap_or_default()
}

/// How often a CLI is asked, in seconds. These are the choices of tokusa; what the services allow
/// is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct Interval(u64);

impl Interval {
    pub const CHOICES: [u64; 4] = [90, 180, 300, 600];

    /// As it was saved. There once was a choice of 1 minute, which becomes the shortest one now.
    fn saved(value: &Value) -> Option<Self> {
        let seconds = value.as_u64()?;
        Self::try_from(if seconds == 60 { 90 } else { seconds }).ok()
    }

    pub fn ms(self) -> i64 {
        self.0 as i64 * 1000
    }
}

impl Default for Interval {
    fn default() -> Self {
        Self(300)
    }
}

impl TryFrom<u64> for Interval {
    type Error = &'static str;

    fn try_from(seconds: u64) -> Result<Self, Self::Error> {
        let known = Self::CHOICES.contains(&seconds);
        known
            .then_some(Self(seconds))
            .ok_or("not one of the choices")
    }
}

impl From<Interval> for u64 {
    fn from(interval: Interval) -> Self {
        interval.0
    }
}

fn intervals<'de, D: Deserializer<'de>>(field: D) -> Result<PerCli<Interval>, D::Error> {
    let value = Value::deserialize(field)?;
    let of = |cli| value.get(cli).and_then(Interval::saved);
    Ok(PerCli {
        claude: of("claude").unwrap_or_default(),
        codex: of("codex").unwrap_or_default(),
        antigravity: of("antigravity").unwrap_or_default(),
    })
}

/// Which limit the bar of a service in the tray icon stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrayWindow {
    /// The one that is used up more.
    #[default]
    Auto,
    FiveHour,
    Weekly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct TrayWindows {
    pub claude: TrayWindow,
    pub codex: TrayWindow,
    pub antigravity: TrayWindow,
}

impl TrayWindows {
    /// In the order of `ServiceId::ALL`.
    pub fn choices(&self) -> [TrayWindow; 3] {
        [self.claude, self.codex, self.antigravity]
    }
}

fn tray_windows<'de, D: Deserializer<'de>>(field: D) -> Result<TrayWindows, D::Error> {
    let value = Value::deserialize(field)?;
    Ok(TrayWindows {
        claude: known_or_default(value.get("claude")),
        codex: known_or_default(value.get("codex")),
        antigravity: known_or_default(value.get("antigravity")),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Theme {
    Light,
    Dark,
    /// As Windows is set.
    #[default]
    System,
}

fn theme<'de, D: Deserializer<'de>>(field: D) -> Result<Theme, D::Error> {
    Ok(known_or_default(Some(&Value::deserialize(field)?)))
}

/// Neither `"true"` nor 1 is a choice.
fn true_or_off<'de, D: Deserializer<'de>>(field: D) -> Result<bool, D::Error> {
    Ok(Value::deserialize(field)?.as_bool().unwrap_or(false))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default = "default_true")]
    pub bar_visible: bool,
    #[serde(default)]
    pub bar_locked: bool,
    #[serde(default)]
    pub bar_compact: bool,
    #[serde(default = "default_true")]
    pub bar_show_progress: bool,
    #[serde(default = "default_bar_align")]
    pub bar_align: String,
    #[serde(default = "default_agent_style")]
    pub bar_agent_style: String,
    #[serde(default)]
    pub bar_position: Option<BarPosition>,
    #[serde(default = "default_display_mode")]
    pub display_mode: String,
    /// Whether a CLI is asked again and again by itself. Has nothing to do with `auto_launch`.
    #[serde(default, deserialize_with = "auto_flags")]
    pub auto_refresh: PerCli<bool>,
    #[serde(default, deserialize_with = "intervals")]
    pub refresh_interval_sec: PerCli<Interval>,
    #[serde(default, deserialize_with = "tray_windows")]
    pub tray_window_by_service: TrayWindows,
    #[serde(default, deserialize_with = "theme")]
    pub theme: Theme,
    /// The bar goes with the taskbar and not with `theme`, so that it needs no ground of its own.
    #[serde(default, deserialize_with = "true_or_off")]
    pub transparent_mini_bar: bool,
    #[serde(default)]
    pub auto_launch: bool,
    /// Without an entry, it is the only one there was before.
    #[serde(default)]
    pub claude_source: ClaudeSource,
    #[serde(default)]
    pub enabled_services: EnabledServices,
    #[serde(default)]
    pub show_services: ShowServices,
    #[serde(default)]
    pub show_windows: ShowWindows,
}

impl Settings {
    /// Whether this CLI is connected. Claude can be connected without it.
    pub fn uses_cli(&self, kind: CliKind) -> bool {
        match kind {
            CliKind::Claude => {
                self.enabled_services.claude && self.claude_source == ClaudeSource::Cli
            }
            CliKind::Codex => self.enabled_services.codex,
            CliKind::Antigravity => self.enabled_services.antigravity,
        }
    }

    /// The automatic refresh of Claude ends with the connection to its CLI. A new one starts
    /// without it.
    pub fn settle_claude(&mut self) {
        self.auto_refresh.claude &= self.uses_cli(CliKind::Claude);
    }

    /// The switches that may still be turned off when saving fails.
    pub fn switches(&mut self) -> [&mut bool; 7] {
        let (enabled, show) = (&mut self.enabled_services, &mut self.show_services);
        [
            &mut self.auto_launch,
            &mut enabled.claude,
            &mut enabled.codex,
            &mut enabled.antigravity,
            &mut show.claude,
            &mut show.codex,
            &mut show.antigravity,
        ]
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bar_visible: true,
            bar_locked: false,
            bar_compact: false,
            bar_show_progress: true,
            bar_align: default_bar_align(),
            bar_agent_style: default_agent_style(),
            bar_position: None,
            display_mode: default_display_mode(),
            auto_refresh: PerCli::default(),
            refresh_interval_sec: PerCli::default(),
            tray_window_by_service: TrayWindows::default(),
            theme: Theme::default(),
            transparent_mini_bar: false,
            auto_launch: false,
            claude_source: ClaudeSource::default(),
            enabled_services: EnabledServices::default(),
            show_services: ShowServices::default(),
            show_windows: ShowWindows::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CliKind {
    Claude,
    Codex,
    Antigravity,
}

impl CliKind {
    /// In the order of `ServiceId::ALL`.
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Antigravity];

    /// Its name in the files of tokusa.
    pub fn key(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    pub fn exe_name(self) -> &'static str {
        match self {
            Self::Claude => "claude.exe",
            Self::Codex => "codex.exe",
            Self::Antigravity => "agy.exe",
        }
    }
}

/// Why a connected CLI may not run yet. Without an entry, its location is settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CliSetup {
    /// Connected while damaged settings were replaced. The first manual sync looks for the CLI.
    DiscoverOnce,
    /// No location could be settled. Only the user can choose one.
    ChooseRequired,
}

/// Kept in the settings file. A webview sees it, but cannot set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CliSetups {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude: Option<CliSetup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex: Option<CliSetup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    antigravity: Option<CliSetup>,
}

impl CliSetups {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn get(&self, kind: CliKind) -> Option<CliSetup> {
        match kind {
            CliKind::Claude => self.claude,
            CliKind::Codex => self.codex,
            CliKind::Antigravity => self.antigravity,
        }
    }

    pub fn set(&mut self, kind: CliKind, setup: Option<CliSetup>) {
        match kind {
            CliKind::Claude => self.claude = setup,
            CliKind::Codex => self.codex = setup,
            CliKind::Antigravity => self.antigravity = setup,
        }
    }

    /// Only a connected CLI can be waiting.
    pub fn keep_connected(&mut self, settings: &Settings) {
        for kind in CliKind::ALL {
            self.set(kind, self.get(kind).filter(|_| settings.uses_cli(kind)));
        }
    }
}

/// What is written to disk: the user's settings and `resumeRequired`, never the state of this run.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSettings {
    schema_version: u64,
    pub resume_required: bool,
    #[serde(skip_serializing_if = "CliSetups::is_empty")]
    pub cli_setup: CliSetups,
    /// The CLIs that are not asked by themselves until a request made by the user succeeds.
    pub retry_requires_user: PerCli<bool>,
    #[serde(flatten)]
    pub settings: Settings,
}

impl StoredSettings {
    pub fn new(settings: Settings, resume_required: bool, cli_setup: CliSetups) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            resume_required,
            cli_setup,
            retry_requires_user: PerCli::default(),
            settings,
        }
    }

    pub fn parse(raw: &[u8]) -> Result<Self, SettingsState> {
        let value: Value = serde_json::from_slice(raw).map_err(|_| SettingsState::Corrupt)?;
        match value.get("schemaVersion") {
            None => return Err(SettingsState::Corrupt),
            Some(v) if v.as_u64() != Some(SCHEMA_VERSION) => {
                return Err(SettingsState::Unsupported)
            }
            Some(_) => {}
        }
        // Without names, nobody has said which service a value is for.
        let named = |key: &str| value.get(key).is_none_or(Value::is_object);
        if !["autoRefresh", "retryRequiresUser", "cliSetup"]
            .into_iter()
            .all(named)
        {
            return Err(SettingsState::Corrupt);
        }
        let step = value.pointer("/cliSetup/claude");
        if step.is_some_and(|step| !step.is_string() && !step.is_null()) {
            return Err(SettingsState::Corrupt);
        }
        // The CLI of Claude runs only for settings that say so in one way.
        let connections_are_named = named("enabledServices");
        let resume_required = match value.get("resumeRequired") {
            None => false,
            Some(v) => v.as_bool().ok_or(SettingsState::Corrupt)?,
        };
        let mut cli_setup = match value.get("cliSetup") {
            None => CliSetups::default(),
            Some(v) => CliSetups::deserialize(v).map_err(|_| SettingsState::Corrupt)?,
        };
        let retry_requires_user = match value.get("retryRequiresUser") {
            None => PerCli::default(),
            Some(v) => off_unless_on(v).map_err(|_| SettingsState::Corrupt)?,
        };
        let odd_interval = value.get("refreshIntervalSec").is_some_and(|all| {
            let interval = all.get("claude");
            !all.is_object() || interval.is_some_and(|value| Interval::saved(value).is_none())
        });
        let mut settings: Settings =
            serde_json::from_value(value).map_err(|_| SettingsState::Corrupt)?;
        if settings.claude_source == ClaudeSource::Cli
            && !(connections_are_named && serde_json::from_slice::<Unique>(raw).is_ok())
        {
            return Err(SettingsState::Corrupt);
        }
        settings.auto_refresh.claude &= !odd_interval;
        cli_setup.keep_connected(&settings);
        Ok(Self {
            retry_requires_user,
            ..Self::new(sanitize_settings(settings), resume_required, cli_setup)
        })
    }
}

pub fn sanitize_settings(mut s: Settings) -> Settings {
    if s.display_mode != "used" && s.display_mode != "remaining" {
        s.display_mode = "used".to_string();
    }
    if s.bar_align != "left" && s.bar_align != "right" {
        s.bar_align = "right".to_string();
    }
    if s.bar_agent_style != "auto" && s.bar_agent_style != "icon" && s.bar_agent_style != "name" {
        s.bar_agent_style = "auto".to_string();
    }
    if !s.show_windows.five_hour && !s.show_windows.weekly {
        s.show_windows = ShowWindows {
            five_hour: true,
            weekly: true,
        };
    }
    s.settle_claude();
    s
}

/// Whether the file has more than one name (hard links). None of them is then changed or removed:
/// tokusa makes no such file, so it belongs to somebody else as well.
pub fn has_other_names(file: &File) -> bool {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let known = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
    !known || info.nNumberOfLinks > 1
}

/// The same for a path. False if there is no file.
pub fn is_shared(path: &Path) -> bool {
    match open_for(path, FILE_READ_ATTRIBUTES) {
        Ok(file) => file.metadata().is_ok_and(|meta| meta.is_file()) && has_other_names(&file),
        Err(_) => false,
    }
}

/// Reads one of the files of tokusa. `TooManyLinks` if it has other names as well.
pub fn read_own(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    if has_other_names(&file) {
        return Err(ErrorKind::TooManyLinks.into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The settings file as it is right now.
pub struct Found {
    pub state: SettingsState,
    pub raw: Option<Vec<u8>>,
    /// None if the file could not even be read. Otherwise the defaults if it is unusable.
    pub stored: Option<StoredSettings>,
    /// Whether `stored` is what the user saved. A missing file means the defaults.
    pub known: bool,
}

impl Found {
    pub fn read(path: Option<&Path>) -> Self {
        let defaults =
            |resume| StoredSettings::new(Settings::default(), resume, CliSetups::default());
        let (state, stored, raw) = match path.map(read_own) {
            None => (SettingsState::Unavailable, None, None),
            Some(Ok(raw)) => match StoredSettings::parse(&raw) {
                Ok(stored) => (SettingsState::Ready, Some(stored), Some(raw)),
                Err(state) => {
                    let stored = defaults(state == SettingsState::Corrupt);
                    (state, Some(stored), Some(raw))
                }
            },
            Some(Err(e)) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                (SettingsState::Ready, Some(defaults(false)), None)
            }
            Some(Err(e)) if e.kind() == ErrorKind::TooManyLinks => {
                (SettingsState::Unavailable, None, None)
            }
            Some(Err(_)) => (SettingsState::Unreadable, None, None),
        };
        let known = state == SettingsState::Ready;
        // Whatever the file says, a place that cannot be written to blocks queries.
        let state = if path.is_some_and(can_save_at) {
            state
        } else {
            SettingsState::Unavailable
        };
        Self {
            state,
            raw,
            stored,
            known,
        }
    }
}

/// Whether the file can be made or replaced: a new file next to it, then in its place. If the
/// folder is missing, it is the folder that would be made that counts. Only asks Windows for the
/// rights; nothing is written. A file that is merely locked by another program does not matter.
pub fn can_save_at(path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    match fs::metadata(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => dir.parent().is_some_and(|above| {
            above.is_dir()
                && has_right(above, FILE_ADD_SUBDIRECTORY)
                && new_folder_takes_files(above)
        }),
        Ok(meta) => meta.is_dir() && has_right(dir, FILE_ADD_FILE) && may_replace(path),
        Err(_) => false,
    }
}

/// False only if Windows denies it. Right for a file that is missing or in use.
fn may_replace(path: &Path) -> bool {
    let read_only = fs::symlink_metadata(path).is_ok_and(|meta| meta.permissions().readonly());
    !read_only && !is_shared(path) && has_right(path, DELETE)
}

/// Whether another program keeps the file from being replaced at this moment.
pub fn is_in_use(path: &Path) -> bool {
    let opened = open_for(path, DELETE);
    matches!(opened, Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
}

fn has_right(path: &Path, right: u32) -> bool {
    !matches!(open_for(path, right), Err(e) if e.kind() == ErrorKind::PermissionDenied)
}

fn open_for(path: &Path, right: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(right)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Whether this user could make files in a folder that is made in `above`. It gets rights of its
/// own from there, which can be fewer than those for `above` itself.
fn new_folder_takes_files(above: &Path) -> bool {
    let name: Vec<u16> = above.as_os_str().encode_wide().chain(Some(0)).collect();
    let what = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mapping = GENERIC_MAPPING {
        GenericRead: FILE_GENERIC_READ,
        GenericWrite: FILE_GENERIC_WRITE,
        GenericExecute: FILE_GENERIC_EXECUTE,
        GenericAll: FILE_ALL_ACCESS,
    };
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        ) == 0
        {
            return false;
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut asking = null_mut();
        if DuplicateToken(token.as_raw_handle(), SecurityImpersonation, &mut asking) == 0 {
            return false;
        }
        let asking = OwnedHandle::from_raw_handle(asking);

        let mut parent = null_mut();
        let found = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            what,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut parent,
        );
        if found != ERROR_SUCCESS {
            return false;
        }
        let mut folder = null_mut();
        let made = CreatePrivateObjectSecurityEx(
            parent,
            null_mut(),
            &mut folder,
            null(),
            1,
            SEF_DACL_AUTO_INHERIT,
            token.as_raw_handle(),
            &mapping,
        );
        LocalFree(parent);
        if made == 0 {
            return false;
        }
        // Room for the few privileges that can take part in such a check.
        let mut privileges = [0u64; 32];
        let mut len = std::mem::size_of_val(&privileges) as u32;
        let (mut granted, mut allowed) = (0, 0);
        let checked = AccessCheck(
            folder,
            asking.as_raw_handle(),
            FILE_ADD_FILE,
            &mapping,
            privileges.as_mut_ptr().cast::<PRIVILEGE_SET>(),
            &mut len,
            &mut granted,
            &mut allowed,
        );
        DestroyPrivateObjectSecurity(&folder);
        checked != 0 && allowed != 0
    }
}
