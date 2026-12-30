use std::collections::BTreeMap;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::settings::{RunState, SaveWarning};
use crate::theme::TaskbarView;
pub use tokusa_lib::settings_file::{BarPosition, Settings};
use tokusa_lib::settings_file::{ClaudeSource, CliKind, CliSetups, PerCli, SettingsState};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const STALE_AFTER_MS: i64 = 15 * MINUTE_MS;
/// The status line sends its values by itself, so silence is told sooner. Exactly this long is not
/// silence.
const CLAUDE_FRESH_MS: i64 = 5 * MINUTE_MS;
const HIDE_AFTER_MS: i64 = 60 * MINUTE_MS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceId {
    Claude,
    Codex,
    Antigravity,
}

impl ServiceId {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Antigravity];

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
        }
    }

    /// The name in the settings and in what is sent to the webviews.
    pub fn key(self) -> &'static str {
        self.kind().key()
    }

    /// Its CLI, whether or not that is what tells the limits.
    pub fn kind(self) -> CliKind {
        CliKind::ALL[self as usize]
    }

    /// None for Claude, for the tests in which it has its status line.
    #[cfg(test)]
    pub fn cli(self) -> Option<CliKind> {
        (self != Self::Claude).then_some(self.kind())
    }

    pub fn abbreviation(self) -> &'static str {
        match self {
            Self::Claude => "CL",
            Self::Codex => "CX",
            Self::Antigravity => "AG",
        }
    }
}

impl From<CliKind> for ServiceId {
    fn from(kind: CliKind) -> Self {
        match kind {
            CliKind::Claude => Self::Claude,
            CliKind::Codex => Self::Codex,
            CliKind::Antigravity => Self::Antigravity,
        }
    }
}

/// Those that are asked as soon as they are connected.
#[cfg(test)]
pub const TWO_CLIS: [CliKind; 2] = [CliKind::Codex, CliKind::Antigravity];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    FiveHour,
    Weekly,
}

impl WindowKind {
    fn length_ms(self) -> i64 {
        match self {
            Self::FiveHour => 5 * HOUR_MS,
            Self::Weekly => 7 * 24 * HOUR_MS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    /// As received. It is rounded only where it is shown, so that 89.99 is not judged as 90.
    pub used_percent: f64,
    pub reset_at_ms: Option<i64>,
    /// Whose limit this is, where a service has several. It is the one that is used up most.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<UsageGroup>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageGroup {
    Gemini,
    ThirdParty,
    Other,
}

impl UsageWindow {
    /// None if the usage is out of range, the window has already reset, or the reset is further
    /// away than the window is long (for example milliseconds read as seconds).
    pub fn checked(self, kind: WindowKind, now_ms: i64) -> Option<Self> {
        let latest = now_ms.saturating_add(kind.length_ms() + HOUR_MS);
        let reset_ok = self
            .reset_at_ms
            .is_none_or(|at| at > now_ms && at <= latest);
        ((0.0..=100.0).contains(&self.used_percent) && reset_ok).then_some(self)
    }
}

/// Validated numbers from one service. Holds no text, so nothing else can reach the UI.
/// Whether the last good answer had a limit of this length at all, whatever is shown of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Presence {
    Present,
    /// The other one was fine, and there was nothing that could have been this one.
    Absent,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowAvailability {
    pub five_hour: Presence,
    pub weekly: Presence,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Observation {
    pub observed_at_ms: Option<i64>,
    pub five_hour: Option<UsageWindow>,
    pub weekly: Option<UsageWindow>,
    pub availability: WindowAvailability,
}

impl Observation {
    pub fn new(
        windows: &[(WindowKind, UsageWindow)],
        observed_at_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<Self, FetchError> {
        if windows.is_empty() {
            return Err(FetchError::NoData);
        }
        // Two entries for the same window contradict each other, so neither is used.
        let only = |kind| {
            let mut found = windows.iter().filter(|(k, _)| *k == kind);
            let (_, window) = found.next().filter(|_| found.next().is_none())?;
            window.checked(kind, now_ms)
        };
        let (five_hour, weekly) = (only(WindowKind::FiveHour), only(WindowKind::Weekly));
        if five_hour.is_none() && weekly.is_none() {
            return Err(FetchError::InvalidData);
        }
        let presence = |window: Option<_>| match window {
            Some(_) => Presence::Present,
            None => Presence::Unknown,
        };
        Ok(Self {
            observed_at_ms,
            five_hour,
            weekly,
            availability: WindowAvailability {
                five_hour: presence(five_hour),
                weekly: presence(weekly),
            },
        })
    }

    /// The service has told all it has: a limit that is missing does not exist.
    pub fn complete(mut self) -> Self {
        for presence in [
            &mut self.availability.five_hour,
            &mut self.availability.weekly,
        ] {
            if *presence == Presence::Unknown {
                *presence = Presence::Absent;
            }
        }
        self
    }
}

/// Fixed reasons only: a service can never pass its own text on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // No service reports `Limited` so far.
pub enum FetchError {
    /// This build has no way to query the service.
    Disabled,
    MissingCli,
    PathChanged,
    EnvironmentUnsupported,
    UnexpectedChild,
    AuthRequired,
    Unsupported,
    /// Complete and readable, but not the kind of answer that this app knows.
    UnsupportedResponse,
    /// The user has turned off the traffic that the limits need.
    TrafficRestricted,
    /// The answer is fine and says that there are no limits to tell.
    LimitsUnavailable,
    NoData,
    InvalidData,
    /// The same for the user, but nothing from this source may be shown any longer.
    Withheld,
    Timeout,
    Limited {
        retry_at_ms: Option<i64>,
    },
    Unavailable,
}

impl FetchError {
    pub fn code(self) -> Option<&'static str> {
        Some(match self {
            Self::Disabled => return None,
            Self::MissingCli => "missingCli",
            Self::PathChanged => "pathChanged",
            Self::EnvironmentUnsupported => "environmentUnsupported",
            Self::UnexpectedChild => "unexpectedChild",
            Self::AuthRequired => "authRequired",
            Self::Unsupported => "unsupported",
            Self::UnsupportedResponse => "unsupportedResponse",
            Self::TrafficRestricted => "trafficRestricted",
            Self::LimitsUnavailable => "limitsUnavailable",
            Self::NoData => "noData",
            Self::InvalidData | Self::Withheld => "invalidData",
            Self::Timeout => "timeout",
            Self::Limited { .. } => "limited",
            Self::Unavailable => "unavailable",
        })
    }
}

/// The same fixed texts as in `frontend/format-client.js`; both are tested against one list.
pub fn error_text(code: &str) -> &'static str {
    match code {
        "missingCli" => "도구를 찾을 수 없습니다",
        "pathChanged" => "설치 위치를 다시 확인하세요",
        "environmentUnsupported" => "지원하지 않는 환경입니다",
        "unexpectedChild" => "예상하지 못한 프로그램이 실행되어 중단했습니다",
        "authRequired" => "공식 도구에서 로그인 상태를 확인하세요",
        "unsupported" => "지원하지 않는 방식입니다",
        "unsupportedResponse" => "지원하지 않는 응답입니다. Claude 상태줄 방식을 이용하세요.",
        "trafficRestricted" => "비필수 통신 차단 설정으로 CLI 조회를 실행하지 않습니다.",
        "limitsUnavailable" => {
            "한도 정보가 제공되지 않았습니다. Claude Code의 로그인과 사용 환경을 확인하세요."
        }
        "noData" => "지원하는 한도 정보가 없습니다",
        "invalidData" => "받은 정보를 해석할 수 없습니다",
        "timeout" => "응답이 늦어 중단했습니다",
        "cleanupDelayed" => {
            "이전 사용량 조회가 끝나지 않았습니다. 이전 조회가 끝난 것을 확인하고 다시 조회해주세요."
        }
        "limited" => "조회 제한 중입니다. 잠시 후 다시 시도하세요",
        _ => "잠시 후 다시 시도하세요",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    Fresh,
    Stale,
    Hidden,
}

/// `source` decides only for Claude.
pub fn freshness(
    service: ServiceId,
    source: ClaudeSource,
    observed_at_ms: Option<i64>,
    reset_at_ms: Option<i64>,
    now_ms: i64,
) -> Freshness {
    let is_stale = |age| match service {
        ServiceId::Claude if source == ClaudeSource::Statusline => age > CLAUDE_FRESH_MS,
        _ => age >= STALE_AFTER_MS,
    };
    let age = observed_at_ms.and_then(|at| now_ms.checked_sub(at));
    match age {
        _ if reset_at_ms.is_some_and(|at| at <= now_ms) => Freshness::Hidden,
        Some(age @ 0..HIDE_AFTER_MS) if is_stale(age) => Freshness::Stale,
        Some(0..HIDE_AFTER_MS) => Freshness::Fresh,
        _ => Freshness::Hidden,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceStatus {
    Disabled,
    Idle,
    Loading,
    Ok,
    Stale,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncPhase {
    #[default]
    Idle,
    Running,
    Updated,
    Unchanged,
    Limited,
    Failed,
    /// Its environment kept it from running, and does not any longer. Nothing was asked since.
    Cleared,
    /// The last run takes too long to end. Nothing else runs until it is gone.
    CleanupDelayed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncState {
    pub phase: SyncPhase,
    pub completed_at_ms: Option<i64>,
    /// When it is asked by itself. None if it is not.
    pub retry_at_ms: Option<i64>,
    /// From when on the user can ask. None if that is possible now.
    pub manual_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceView {
    pub status: ServiceStatus,
    pub error_code: Option<&'static str>,
    pub sync: SyncState,
    pub observed_at_ms: Option<i64>,
    pub five_hour: Option<UsageWindow>,
    pub weekly: Option<UsageWindow>,
    pub window_availability: WindowAvailability,
}

/// What the user could do with a sync right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "state", content = "atMs", rename_all = "camelCase")]
pub enum SyncChoice {
    Possible,
    /// Every connected service is being asked already.
    Running,
    /// Every connected service has to wait. This is when the first one can be asked again.
    WaitUntil(i64),
}

/// Holds only the services that are both connected and shown.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSnapshot {
    pub updated_at_ms: i64,
    pub services: BTreeMap<ServiceId, ServiceView>,
    /// A sync asks the hidden ones too. This is of all of them together and names none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden_sync: Option<SyncChoice>,
    /// Where the numbers of Claude in here come from. The webviews see it in the settings.
    #[serde(skip)]
    pub claude_source: ClaudeSource,
}

impl UsageSnapshot {
    /// How many minutes ago the values of each service are from, once the screens have to say so.
    /// None while they are new, and if there are none to show. In the order of `ServiceId::ALL`.
    pub fn last_value_minutes(&self, now_ms: i64) -> [Option<i64>; 3] {
        ServiceId::ALL.map(|id| {
            let seen = self.services.get(&id)?;
            let observed_at_ms = seen.observed_at_ms?;
            [seen.five_hour, seen.weekly]
                .into_iter()
                .flatten()
                .any(|window| {
                    let reset_at_ms = window.reset_at_ms;
                    let source = self.claude_source;
                    freshness(id, source, Some(observed_at_ms), reset_at_ms, now_ms)
                        == Freshness::Stale
                })
                .then(|| (now_ms - observed_at_ms) / MINUTE_MS)
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TaskbarMetrics {
    pub size_mode: String,
    pub taskbar_height: i32,
    pub bar_height: i32,
    pub edge: String,
}

impl Default for TaskbarMetrics {
    fn default() -> Self {
        Self {
            size_mode: "default".to_string(),
            taskbar_height: 48,
            bar_height: 48,
            edge: "bottom".to_string(),
        }
    }
}

/// What only this run knows. Of these, only `resume_required` has a saved counterpart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeState {
    pub settings_state: SettingsState,
    pub resume_required: bool,
    pub run_state: RunState,
    /// Everything that applies, each once. Empty if all is saved.
    pub save_warning: Vec<SaveWarning>,
    /// Which CLIs still need a location, and whether the user has to choose it.
    pub cli_setup: CliSetups,
    /// Which CLIs are not asked by themselves until the user has tried it.
    pub retry_requires_user: PerCli<bool>,
}

/// What the webview receives as `settings`. Fixed codes only; no path or OS text is exposed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SettingsView {
    #[serde(flatten)]
    pub settings: Settings,
    #[serde(flatten)]
    pub runtime: RuntimeState,
}

impl SettingsView {
    pub fn from_state(settings: &Settings, runtime: RuntimeState) -> Self {
        Self {
            settings: settings.clone(),
            runtime,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPayload {
    pub snapshot: UsageSnapshot,
    pub settings: SettingsView,
    pub taskbar: TaskbarView,
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub fn clamp_percent(value: f64) -> Option<f64> {
    if !value.is_finite() {
        return None;
    }
    let rounded = (value * 10.0).round() / 10.0;
    Some(rounded.clamp(0.0, 100.0))
}

pub fn get_display_percent(used: Option<f64>, mode: &str) -> Option<f64> {
    let clamped = clamp_percent(used?)?;
    if mode == "remaining" {
        clamp_percent(100.0 - clamped)
    } else {
        Some(clamped)
    }
}

pub fn format_countdown_compact(reset_at_ms: Option<i64>, current_ms: i64) -> String {
    let Some(target) = reset_at_ms else {
        return "-".to_string();
    };
    let diff = target - current_ms;
    if diff <= 0 {
        return "초기화".to_string();
    }
    let total_minutes = (diff + 59_999) / 60_000;
    let days = total_minutes / (60 * 24);
    let hours = (total_minutes % (60 * 24)) / 60;
    let minutes = total_minutes % 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}일{hours}h")
        } else {
            format!("{days}일")
        }
    } else if hours > 0 {
        if minutes > 0 {
            format!("{hours}h{minutes}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{minutes}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use WindowKind::{FiveHour, Weekly};

    const NOW: i64 = 1_893_456_000_000;

    fn window(used_percent: f64, reset_at_ms: Option<i64>) -> UsageWindow {
        UsageWindow {
            used_percent,
            reset_at_ms,
            group: None,
        }
    }
    fn observe(windows: &[(WindowKind, UsageWindow)]) -> Result<Observation, FetchError> {
        Observation::new(windows, Some(NOW), NOW)
    }

    #[test]
    fn missing_values_are_not_zero() {
        assert_eq!(observe(&[]), Err(FetchError::NoData));
        let zero = observe(&[(FiveHour, window(0.0, None))]).unwrap();
        assert_eq!(
            (zero.five_hour, zero.weekly),
            (Some(window(0.0, None)), None)
        );
        let full = observe(&[(Weekly, window(100.0, Some(NOW + HOUR_MS)))]).unwrap();
        assert_eq!(
            (full.five_hour, full.weekly),
            (None, Some(window(100.0, Some(NOW + HOUR_MS))))
        );
        // Not rounded on the way to the screens.
        for used in [33.349, 89.96, 89.99] {
            let seen = observe(&[(Weekly, window(used, None))]).unwrap().weekly;
            assert_eq!(seen, Some(window(used, None)));
            assert_eq!(serde_json::to_value(seen).unwrap()["usedPercent"], used);
        }
    }

    #[test]
    fn invalid_windows_are_dropped_one_by_one() {
        let good = (Weekly, window(25.0, Some(NOW + 24 * HOUR_MS)));
        let bad = [
            window(-0.1, None),
            window(100.1, None),
            window(f64::NAN, None),
            window(f64::INFINITY, None),
            window(10.0, Some(NOW)),
            window(10.0, Some(NOW - 1)),
            window(10.0, Some((NOW + HOUR_MS) / 1000)), // seconds
            window(10.0, Some((NOW + HOUR_MS) * 1000)), // microseconds
            window(10.0, Some(NOW + 7 * HOUR_MS)),
            window(10.0, Some(i64::MAX)),
            window(10.0, Some(i64::MIN)),
        ];
        for w in bad {
            assert_eq!(
                observe(&[(FiveHour, w)]),
                Err(FetchError::InvalidData),
                "{w:?}"
            );
            let kept = observe(&[(FiveHour, w), good]).unwrap();
            assert_eq!((kept.five_hour, kept.weekly), (None, Some(good.1)));
        }
        let twice = [
            (FiveHour, window(1.0, None)),
            (FiveHour, window(2.0, None)),
            good,
        ];
        assert_eq!(observe(&twice).unwrap().five_hour, None);
        assert_eq!(observe(&twice[..2]), Err(FetchError::InvalidData));
    }

    #[test]
    fn every_failure_has_its_own_fixed_code() {
        use FetchError::*;
        let all = [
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
            Limited { retry_at_ms: None },
            Unavailable,
        ];
        let codes: std::collections::BTreeSet<_> = all.iter().filter_map(|e| e.code()).collect();
        assert_eq!((codes.len(), Disabled.code()), (all.len(), None));
        let texts: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/messages.json")).unwrap();
        // What takes too long to end is no failure by itself, but is told like one.
        let told = codes.into_iter().chain(["cleanupDelayed"]);
        let told: Vec<_> = told.collect();
        assert_eq!(texts["errors"].as_object().unwrap().len(), told.len());
        for code in told {
            assert_eq!(texts["errors"][code], error_text(code));
        }
    }

    #[test]
    fn freshness_boundaries() {
        let sources = [ClaudeSource::Statusline, ClaudeSource::Cli];
        for (service, source) in ServiceId::ALL
            .into_iter()
            .flat_map(|id| sources.map(|source| (id, source)))
        {
            let last_fresh = match (service, source) {
                (ServiceId::Claude, ClaudeSource::Statusline) => 300_000,
                _ => 899_999,
            };
            let at = |age_ms: i64| freshness(service, source, Some(NOW - age_ms), None, NOW);
            assert_eq!(at(0), Freshness::Fresh);
            assert_eq!(at(last_fresh), Freshness::Fresh);
            assert_eq!(at(last_fresh + 1), Freshness::Stale);
            assert_eq!(at(900_000), Freshness::Stale);
            assert_eq!(at(3_599_999), Freshness::Stale);
            assert_eq!(at(3_600_000), Freshness::Hidden);
            assert_eq!(at(-1), Freshness::Hidden);
            let judge = |observed, reset| freshness(service, source, observed, reset, NOW);
            assert_eq!(judge(None, None), Freshness::Hidden);
            assert_eq!(judge(Some(i64::MIN), None), Freshness::Hidden);
            assert_eq!(judge(Some(NOW), Some(NOW)), Freshness::Hidden);
            assert_eq!(judge(Some(NOW), Some(NOW + 1)), Freshness::Fresh);
            // A reset comes first, however old the value is.
            assert_eq!(judge(Some(NOW - 1_000_000), Some(NOW)), Freshness::Hidden);
        }
    }

    #[test]
    fn only_a_last_value_has_minutes() {
        let view = |five_hour, weekly| ServiceView {
            status: ServiceStatus::Error,
            error_code: Some("unavailable"),
            sync: SyncState::default(),
            observed_at_ms: Some(NOW),
            five_hour,
            weekly,
            window_availability: WindowAvailability::default(),
        };
        let minutes_of = |id, claude_source, view: &ServiceView, age_ms| {
            let snapshot = UsageSnapshot {
                services: [(id, view.clone())].into(),
                claude_source,
                ..UsageSnapshot::default()
            };
            let minutes = snapshot.last_value_minutes(NOW + age_ms);
            for other in ServiceId::ALL.into_iter().filter(|other| *other != id) {
                assert_eq!(minutes[other as usize], None);
            }
            minutes[id as usize]
        };
        let minutes =
            |id, view: &ServiceView, age_ms| minutes_of(id, ClaudeSource::Statusline, view, age_ms);
        let short = window(10.0, Some(NOW + 20 * MINUTE_MS));
        let both = view(Some(short), Some(window(20.0, Some(NOW + 48 * HOUR_MS))));
        for (age_ms, claude, others) in [
            (299_999, None, None),
            (300_000, None, None),
            (300_001, Some(5), None),
            (359_999, Some(5), None),
            (360_000, Some(6), None),
            (899_999, Some(14), None),
            (900_000, Some(15), Some(15)),
            (3_599_999, Some(59), Some(59)),
            (3_600_000, None, None),
            (-1, None, None),
        ] {
            assert_eq!(minutes(ServiceId::Claude, &both, age_ms), claude);
            assert_eq!(minutes(ServiceId::Codex, &both, age_ms), others);
            let cli = minutes_of(ServiceId::Claude, ClaudeSource::Cli, &both, age_ms);
            assert_eq!(cli, others, "its CLI is judged like the others");
            assert_eq!(minutes(ServiceId::Antigravity, &both, age_ms), others);
        }
        // Until the last window has reset, and none if there never was one.
        let alone = view(Some(short), None);
        for id in ServiceId::ALL {
            assert_eq!(minutes(id, &alone, 1_199_999), Some(19));
            assert_eq!(minutes(id, &alone, 1_200_000), None);
            assert_eq!(minutes(id, &view(None, None), 1_000_000), None);
        }
        let nothing = UsageSnapshot::default().last_value_minutes(NOW);
        assert_eq!(nothing, [None; 3]);
    }
}
