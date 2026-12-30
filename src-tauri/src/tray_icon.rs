//! The tray icon and its tooltip: one bar for each service that is connected and shown.

use chrono::{Local, TimeZone};

use crate::models::{
    error_text, format_countdown_compact, freshness, get_display_percent, Freshness, Presence,
    ServiceId, ServiceStatus, ServiceView, SettingsView, SyncPhase, UsageSnapshot, UsageWindow,
    WindowKind,
};
use crate::theme::{Color as Rgb, Look, Reading};
use tokusa_lib::settings_file::{ClaudeSource, CliSetup, Settings, SettingsState, TrayWindow};

/// From here on a bar warns. Compared with the exact value, before any rounding.
const WARN_FROM: f64 = 90.0;

/// What the bar of one service stands for. Height and warning always follow the used share, also
/// when the remaining one is what is written. A last value keeps its height and never warns.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrayBar {
    pub service: ServiceId,
    /// None if no window can be named: nothing was chosen and nothing is there.
    pub window: Option<WindowKind>,
    pub used: Option<f64>,
    /// The chosen window does not exist at the moment, so this is what `Auto` would show.
    pub fallback: bool,
    /// Of what is used. Hidden if there is nothing.
    pub freshness: Freshness,
}

impl TrayBar {
    fn warns(&self) -> bool {
        self.freshness == Freshness::Fresh && self.used.is_some_and(|used| used >= WARN_FROM)
    }
}

/// The columns of the icon. A service without a value keeps its place.
pub fn select_tray_bars(
    settings: &Settings,
    snapshot: &UsageSnapshot,
    now_ms: i64,
) -> Vec<TrayBar> {
    let (enabled, shown) = (
        settings.enabled_services.flags(),
        settings.show_services.flags(),
    );
    let choices = settings.tray_window_by_service.choices();
    ServiceId::ALL
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| enabled[i] && shown[i])
        .map(|(i, service)| {
            let seen = snapshot.services.get(&service);
            select_tray_bar(service, snapshot.claude_source, choices[i], seen, now_ms)
        })
        .collect()
}

fn select_tray_bar(
    service: ServiceId,
    source: ClaudeSource,
    choice: TrayWindow,
    seen: Option<&ServiceView>,
    now_ms: i64,
) -> TrayBar {
    let used = |kind| {
        let seen = seen?;
        let window = window_of(seen, kind)?;
        let fresh = freshness(
            service,
            source,
            seen.observed_at_ms,
            window.reset_at_ms,
            now_ms,
        );
        (fresh != Freshness::Hidden).then_some(window.used_percent)
    };
    let absent = |kind| {
        seen.is_some_and(|seen| match kind {
            WindowKind::FiveHour => seen.window_availability.five_hour == Presence::Absent,
            WindowKind::Weekly => seen.window_availability.weekly == Presence::Absent,
        })
    };
    let chosen = match choice {
        TrayWindow::Auto => None,
        TrayWindow::FiveHour => Some(WindowKind::FiveHour),
        TrayWindow::Weekly => Some(WindowKind::Weekly),
    };
    let fallback = chosen.is_some_and(absent);
    let (window, used) = match chosen.filter(|_| !fallback) {
        Some(kind) => (Some(kind), used(kind)),
        None => match (used(WindowKind::FiveHour), used(WindowKind::Weekly)) {
            (None, None) => (None, None),
            (short, long) if short >= long => (Some(WindowKind::FiveHour), short),
            (_, long) => (Some(WindowKind::Weekly), long),
        },
    };
    let reset_at_ms = seen
        .zip(window)
        .and_then(|(seen, kind)| window_of(seen, kind)?.reset_at_ms);
    TrayBar {
        service,
        window,
        used,
        fallback,
        freshness: match used {
            Some(_) => freshness(
                service,
                source,
                seen.and_then(|seen| seen.observed_at_ms),
                reset_at_ms,
                now_ms,
            ),
            None => Freshness::Hidden,
        },
    }
}

fn window_of(seen: &ServiceView, kind: WindowKind) -> Option<UsageWindow> {
    match kind {
        WindowKind::FiveHour => seen.five_hour,
        WindowKind::Weekly => seen.weekly,
    }
}

// --- Drawing ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceColors {
    pub fill: Rgb,
    pub unused: Rgb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub ground: Rgb,
    pub border: Rgb,
    /// In the order of `ServiceId::ALL`.
    pub services: [ServiceColors; 3],
    /// A column with a last value, the same for every service.
    pub last: ServiceColors,
    /// A column without a value, the same for every service: its place and the short filling at
    /// the bottom. Zero percent is only the unused color of the service.
    pub empty: Rgb,
    pub missing: Rgb,
    pub warning: Rgb,
    pub line: Rgb,
    /// The unused part is striped, for want of a third color.
    pub striped: bool,
}

const fn rgb(hex: u32) -> Rgb {
    [(hex >> 16) as u8, (hex >> 8) as u8, hex as u8]
}

const fn colors(fill: u32, unused: u32) -> ServiceColors {
    ServiceColors {
        fill: rgb(fill),
        unused: rgb(unused),
    }
}

/// The design L v3. The same numbers as in its description, except for Codex, which is green here,
/// and for columns with a last value or without any.
pub const LIGHT: Palette = Palette {
    ground: rgb(0xFAFBFF),
    border: rgb(0xA7B1C3),
    services: [
        colors(0xCE5D32, 0xF1CBB9),
        colors(0x0A7D61, 0xBFE6DA),
        colors(0x176DE0, 0xBBD7FC),
    ],
    last: colors(0x727C8E, 0xE2E5EC),
    empty: rgb(0xDDE1EA),
    missing: rgb(0x5A6376),
    warning: rgb(0xCC0036),
    line: rgb(0xFFFFFF),
    striped: false,
};

pub const DARK: Palette = Palette {
    ground: rgb(0x172039),
    border: rgb(0x526079),
    services: [
        colors(0xFF986B, 0x704637),
        colors(0x22C39A, 0x17584F),
        colors(0x59A1FF, 0x294F80),
    ],
    last: colors(0x969FB1, 0x3A4256),
    empty: rgb(0x282E3C),
    missing: rgb(0x575E6E),
    warning: rgb(0xFF425D),
    line: rgb(0x050812),
    striped: false,
};

/// Colors for one look. High contrast uses only those that the user has chosen in Windows.
pub fn palette(look: Look, system: &Reading) -> Palette {
    match look {
        Look::Light => LIGHT,
        Look::Dark => DARK,
        Look::HighContrast => {
            let colors = system.colors;
            let service = ServiceColors {
                fill: colors.text,
                unused: colors.text,
            };
            Palette {
                ground: colors.ground,
                border: colors.text,
                services: [service; 3],
                last: ServiceColors {
                    fill: colors.text,
                    unused: colors.ground,
                },
                empty: colors.ground,
                missing: colors.text,
                warning: colors.accent,
                line: colors.ground,
                striped: true,
            }
        }
    }
}

/// Left, top, right and bottom.
#[derive(Clone, Copy)]
struct Area(f64, f64, f64, f64);

impl Area {
    fn has(self, (x, y): (f64, f64), radius: f64) -> bool {
        let Self(left, top, right, bottom) = self;
        if x < left || x >= right || y < top || y >= bottom {
            return false;
        }
        let dx = (left + radius - x).max(x - (right - radius)).max(0.0);
        let dy = (top + radius - y).max(y - (bottom - radius)).max(0.0);
        dx * dx + dy * dy <= radius * radius
    }

    fn inside(self, by: f64) -> Self {
        Self(self.0 + by, self.1 + by, self.2 - by, self.3 - by)
    }
}

/// Everything on whole pixels, so that the bars stay sharp. The design is made for 16 of them.
fn columns(count: usize, size: f64) -> (Vec<f64>, f64) {
    let scale = size / 16.0;
    let (width, gap) = match count {
        1 => (8.0, 0.0),
        2 => (5.0, 2.0),
        _ => (4.0, 1.0),
    };
    let (width, gap) = ((width * scale).round(), f64::floor(gap * scale));
    let all = width * count as f64 + gap * (count as f64 - 1.0);
    let left = ((size - all) / 2.0).round();
    let lefts = (0..count).map(|i| left + (width + gap) * i as f64);
    (lefts.collect(), width)
}

/// The icon of the app itself, for a tray without any service. It never changes its colors.
pub fn render_fixed_icon_rgba(size: u32) -> Vec<u8> {
    let bar = |service, used| TrayBar {
        service,
        window: None,
        used: Some(used),
        fallback: false,
        freshness: Freshness::Fresh,
    };
    let [first, second, third] = ServiceId::ALL;
    let bars = [bar(first, 60.0), bar(second, 45.0), bar(third, 75.0)];
    // As in the files of the icon, where Codex is white.
    let [claude, _, antigravity] = DARK.services;
    let palette = Palette {
        services: [claude, colors(0xFFFFFF, 0x535D72), antigravity],
        ..DARK
    };
    render_tray_icon_rgba(&bars, &palette, size)
}

/// `size` × `size` pixels, four bytes each. `bars` must not be empty.
pub fn render_tray_icon_rgba(bars: &[TrayBar], palette: &Palette, size: u32) -> Vec<u8> {
    const SAMPLES: usize = 8;
    let side = f64::from(size);
    let scale = side / 16.0;
    let border = (0.65 * scale).round();
    let all = Area(0.0, 0.0, side, side);
    let (lefts, width) = columns(bars.len(), side);
    let (top, height) = ((2.0 * scale).round(), (12.0 * scale).round());
    let bottom = top + height;
    let line = ((5.0 * scale).round(), (6.0 * scale).round());
    let missing_from = bottom - (12.0 * scale * 0.15).round();

    let color_at = |point: (f64, f64)| -> Option<Rgb> {
        if !all.has(point, 2.0 * scale) {
            return None;
        }
        if !all.inside(border).has(point, 2.0 * scale - border) {
            return Some(palette.border);
        }
        for (bar, &left) in bars.iter().zip(&lefts) {
            let area = Area(left, top, left + width, bottom);
            if !area.has(point, 0.7 * scale) {
                continue;
            }
            let y = point.1;
            let Some(used) = bar.used else {
                return Some(if y < missing_from {
                    palette.empty
                } else {
                    palette.missing
                });
            };
            let colors = match bar.freshness {
                Freshness::Stale => palette.last,
                _ => palette.services[bar.service as usize],
            };
            let filled = (12.0 * scale * used / 100.0).round();
            return Some(if y < bottom - filled {
                let gap = palette.striped && (y / scale.round()).floor() as i64 % 2 == 1;
                if gap {
                    palette.ground
                } else {
                    colors.unused
                }
            } else if bar.warns() && y >= line.1 {
                palette.warning
            } else if bar.warns() && y >= line.0 {
                palette.line
            } else {
                colors.fill
            });
        }
        Some(palette.ground)
    };

    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (mut sum, mut hits) = ([0u32; 3], 0u32);
            for sample in 0..SAMPLES * SAMPLES {
                let at =
                    |pixel: u32, n: usize| f64::from(pixel) + (n as f64 + 0.5) / SAMPLES as f64;
                let point = (at(x, sample % SAMPLES), at(y, sample / SAMPLES));
                if let Some(color) = color_at(point) {
                    hits += 1;
                    for (sum, part) in sum.iter_mut().zip(color) {
                        *sum += u32::from(part);
                    }
                }
            }
            let average = |sum: u32| (sum + hits / 2).checked_div(hits).unwrap_or(0) as u8;
            rgba.extend(sum.map(average));
            let samples = (SAMPLES * SAMPLES) as u32;
            rgba.push(((hits * 255 + samples / 2) / samples) as u8);
        }
    }
    rgba
}

// --- Tooltip ---

/// Windows cuts a tooltip off after this many UTF-16 units, wherever that is.
const TOOLTIP_LIMIT: usize = 127;

const FIRST_TEXT: &str = "아직 조회하지 않았습니다. [지금 동기화]를 누르세요.";

/// What has to change on this PC before a CLI can be run at all. The same list as in the pages.
const OBSTACLES: [&str; 5] = [
    "missingCli",
    "pathChanged",
    "environmentUnsupported",
    "unsupported",
    "trafficRestricted",
];

/// Whether something else has to be done before the CLI of this service can be run.
fn is_blocked(id: ServiceId, seen: Option<&ServiceView>, view: &SettingsView) -> bool {
    let runs_cli = id != ServiceId::Claude || view.settings.claude_source == ClaudeSource::Cli;
    let code = seen.and_then(|seen| seen.error_code).unwrap_or_default();
    let must_choose = view.runtime.cli_setup.get(id.kind()) == Some(CliSetup::ChooseRequired);
    runs_cli && (must_choose || OBSTACLES.contains(&code))
}

/// Whether its last run still has not ended, and nobody knows when it will.
pub fn is_late(seen: &ServiceView) -> bool {
    seen.sync.phase == SyncPhase::CleanupDelayed
}

/// Whether a sync would ask this service now. The same rule as `nextQuery` in the pages.
fn can_sync(id: ServiceId, seen: Option<&ServiceView>, view: &SettingsView) -> bool {
    if is_blocked(id, seen, view) {
        return false;
    }
    // As long as the app tells of a wait, it is not over, whatever the clock says.
    let waits = seen.is_some_and(|seen| {
        seen.sync.phase == SyncPhase::Running || seen.sync.manual_at_ms.is_some() || is_late(seen)
    });
    view.runtime.settings_state == SettingsState::Ready && !waits
}

/// Whether nothing was asked of a CLI since it was connected or the app started, and nothing will be
/// before the user does. The same rule as `isAwaitingFirst` in the pages.
fn awaits_first(id: ServiceId, seen: Option<&ServiceView>, view: &SettingsView) -> bool {
    let kind = id.kind();
    let nothing = seen.is_some_and(|seen| {
        (
            seen.sync.completed_at_ms,
            seen.observed_at_ms,
            seen.error_code,
        ) == (None, None, None)
    });
    let waits = view.runtime.resume_required || view.runtime.cli_setup.get(kind).is_some();
    let by_user = view.settings.uses_cli(kind) && !view.settings.auto_refresh.get(kind);
    nothing && by_user && !waits && can_sync(id, seen, view)
}

/// The line of one service, from the shortest wording to the longest.
fn service_line(
    bar: &TrayBar,
    seen: Option<&ServiceView>,
    view: &SettingsView,
    now_ms: i64,
) -> [String; 3] {
    let name = bar.service.name();
    let abbreviation = bar.service.abbreviation();
    let has_reason = is_blocked(bar.service, seen, view) || seen.is_some_and(is_late);
    if view.runtime.resume_required && !has_reason {
        let text = if can_sync(bar.service, seen, view) {
            "지금 동기화를 눌러 조회를 시작하세요"
        } else {
            "동기화 필요"
        };
        return [
            format!("{abbreviation} {text}"),
            format!("{abbreviation} {text}"),
            format!("{name}: {text}"),
        ];
    }
    let mode = view.settings.display_mode.as_str();
    let mode_label = if mode == "remaining" {
        "잔여"
    } else {
        "사용"
    };
    let status = seen.map_or(ServiceStatus::Idle, |seen| seen.status);
    let reason = (status == ServiceStatus::Error)
        .then(|| error_text(seen.and_then(|seen| seen.error_code).unwrap_or_default()));

    let value = get_display_percent(bar.used, mode).map(|shown| shown.to_string());
    let labels = |names: [&str; 2], arrow: &str| {
        let window = match bar.window {
            Some(WindowKind::FiveHour) => names[0],
            Some(WindowKind::Weekly) => names[1],
            None => "기본",
        };
        match (bar.fallback, bar.window) {
            (true, Some(_)) => format!("기본{arrow}{window}"),
            _ => window.to_string(),
        }
    };
    let observed_at_ms = seen
        .and_then(|seen| seen.observed_at_ms)
        .filter(|&at| at <= now_ms);
    let window = seen
        .zip(bar.window)
        .and_then(|(seen, kind)| window_of(seen, kind));

    let line = |short: bool, reason: Option<&str>| {
        let mut parts = Vec::new();
        let label = if short {
            labels(["5h", "7d"], "→")
        } else {
            labels(["5시간", "주간"], " → ")
        };
        match &value {
            Some(value) if short => parts.push(format!("{label} {mode_label} {value}%")),
            Some(value) => {
                parts.push(format!("막대 {label}"));
                let countdown = window
                    .filter(|w| w.reset_at_ms.is_some())
                    .map(|w| format!(" ({})", format_countdown_compact(w.reset_at_ms, now_ms)));
                let countdown = countdown.unwrap_or_default();
                parts.push(format!("{mode_label} {value}%{countdown}"));
            }
            None => parts.push(format!("{label} —")),
        }
        if bar.warns() {
            parts.push("경고".into());
        }
        parts.extend(reason.map(str::to_string));
        if reason.is_none() && status == ServiceStatus::Loading {
            parts.push("조회 중".into());
        }
        let seen = match (bar.service, view.settings.claude_source) {
            (ServiceId::Claude, ClaudeSource::Statusline) => "최근 수신",
            _ => "최근 관측",
        };
        match (observed_at_ms, bar.freshness) {
            (None, _) => parts.push("관측 없음".into()),
            // An age would look like that of a value, and there is none.
            (Some(_), Freshness::Hidden) if short => {}
            (Some(at), Freshness::Hidden) => parts.push(format!("{seen} {}", local_minute(at))),
            (Some(at), freshness) => {
                let age = format!("{}분 전", (now_ms - at) / 60_000);
                parts.push(match freshness {
                    Freshness::Stale => format!("마지막 값 · {age}"),
                    _ if short => age,
                    _ => format!("{seen} {} ({age})", local_minute(at)),
                });
            }
        }
        if short {
            format!("{abbreviation} {}", parts.join(" "))
        } else {
            format!("{name}: {}", parts.join(" · "))
        }
    };
    [
        line(true, reason.map(|_| "조회 실패")),
        line(true, reason),
        line(false, reason),
    ]
}

/// In the time zone of this PC.
fn local_minute(at_ms: i64) -> String {
    let time = Local.timestamp_millis_opt(at_ms).single();
    time.map_or_else(|| "—".into(), |t| t.format("%Y-%m-%d %H:%M").to_string())
}

/// What the bars stand for, in words. `bars` are the ones in the icon.
pub fn build_tray_tooltip(
    bars: &[TrayBar],
    snapshot: &UsageSnapshot,
    view: &SettingsView,
    now_ms: i64,
) -> String {
    if bars.is_empty() {
        let connected = view.settings.enabled_services.flags().contains(&true);
        let text = if connected {
            "표시할 서비스 없음"
        } else {
            "연결 안 됨"
        };
        return format!("tokusa\n{text}");
    }
    let lines: Vec<_> = bars
        .iter()
        .map(|bar| service_line(bar, snapshot.services.get(&bar.service), view, now_ms))
        .collect();
    // Once for all of them. Their lines say that they have no value.
    let first =
        |bar: &TrayBar| awaits_first(bar.service, snapshot.services.get(&bar.service), view);
    let first = bars.iter().any(first).then_some(FIRST_TEXT);
    let text = |used: &[usize]| {
        let lines = used.iter().zip(&lines).map(|(&i, line)| line[i].as_str());
        lines.chain(first).collect::<Vec<_>>().join("\n")
    };
    let fits = |text: &str| text.encode_utf16().count() <= TOOLTIP_LIMIT;
    let mut best = text(&vec![2; lines.len()]);
    if !fits(&best) {
        // The shortest wordings always fit. A reason is written out wherever there is room.
        let mut used = vec![0; lines.len()];
        for i in 0..lines.len() {
            used[i] = 1;
            if !fits(&text(&used)) {
                used[i] = 0;
            }
        }
        best = text(&used);
    }
    let titled = format!("tokusa\n{best}");
    if fits(&titled) {
        titled
    } else {
        best
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::models::{SyncChoice, SyncState, WindowAvailability};
    use crate::settings::SettingsStore;
    use crate::theme::{SystemColors, SystemLook};
    use crate::win32::RunEntry;
    use tokusa_lib::settings_file::{
        EnabledServices, ShowServices, ShowWindows, Theme, TrayWindows,
    };

    const NOW: i64 = 1_893_456_000_000;
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    use Presence::{Absent, Present, Unknown};

    fn window(used_percent: f64, after_ms: i64) -> UsageWindow {
        UsageWindow {
            used_percent,
            reset_at_ms: Some(NOW + after_ms),
            group: None,
        }
    }

    /// Both limits, observed right now.
    fn seen(five_hour: Option<f64>, weekly: Option<f64>) -> ServiceView {
        let presence = |used: Option<f64>| if used.is_some() { Present } else { Unknown };
        ServiceView {
            status: ServiceStatus::Ok,
            error_code: None,
            sync: SyncState::default(),
            observed_at_ms: Some(NOW),
            five_hour: five_hour.map(|used| window(used, 2 * HOUR)),
            weekly: weekly.map(|used| window(used, 48 * HOUR)),
            window_availability: WindowAvailability {
                five_hour: presence(five_hour),
                weekly: presence(weekly),
            },
        }
    }

    fn snapshot(services: [Option<ServiceView>; 3]) -> UsageSnapshot {
        let services = ServiceId::ALL.into_iter().zip(services);
        UsageSnapshot {
            updated_at_ms: NOW,
            services: services
                .filter_map(|(id, view)| Some((id, view?)))
                .collect(),
            ..UsageSnapshot::default()
        }
    }

    fn view(enabled: [bool; 3]) -> SettingsView {
        let mut view = SettingsStore::load(None, Ok(RunEntry::Absent)).view();
        let [claude, codex, antigravity] = enabled;
        view.settings.enabled_services = EnabledServices {
            claude,
            codex,
            antigravity,
        };
        view
    }

    /// What the tray says for a snapshot.
    /// Whether the tooltip would tell the user to ask this service.
    pub fn says_can_sync(id: ServiceId, seen: &ServiceView, view: &SettingsView) -> bool {
        can_sync(id, Some(seen), view)
    }

    pub fn tooltip(snapshot: &UsageSnapshot, view: &SettingsView, now: i64) -> String {
        let bars = select_tray_bars(&view.settings, snapshot, now);
        build_tray_tooltip(&bars, snapshot, view, now)
    }

    /// The same if every service is connected.
    pub fn tooltip_of_all(snapshot: &UsageSnapshot, view: &SettingsView, now: i64) -> String {
        picture_and_tooltip_of_all(snapshot, view, now).1
    }

    pub fn picture_and_tooltip_of_all(
        snapshot: &UsageSnapshot,
        view: &SettingsView,
        now: i64,
    ) -> (Vec<u8>, String) {
        let mut view = view.clone();
        view.settings.enabled_services = self::view([true; 3]).settings.enabled_services;
        let bars = select_tray_bars(&view.settings, snapshot, now);
        let picture = render_tray_icon_rgba(&bars, &LIGHT, 16);
        (picture, build_tray_tooltip(&bars, snapshot, &view, now))
    }

    fn choose(view: &mut SettingsView, choice: TrayWindow) {
        view.settings.tray_window_by_service = TrayWindows {
            claude: choice,
            codex: choice,
            antigravity: choice,
        };
    }

    /// The bar of one service, its tooltip at `now`, and its picture.
    fn one(seen: &ServiceView, view: &SettingsView, now: i64) -> (TrayBar, String) {
        let snapshot = snapshot([None, Some(seen.clone()), None]);
        let bars = select_tray_bars(&view.settings, &snapshot, now);
        assert_eq!(bars.len(), 1);
        (bars[0], build_tray_tooltip(&bars, &snapshot, view, now))
    }

    const CODEX: [bool; 3] = [false, true, false];

    #[test]
    fn a_bar_stands_for_the_chosen_window() {
        use TrayWindow::{Auto, FiveHour, Weekly};
        let (five, week) = (Some(WindowKind::FiveHour), Some(WindowKind::Weekly));
        for (short, long, choice, window, used) in [
            (Some(20.0), Some(93.0), Auto, week, Some(93.0)),
            (Some(93.0), Some(20.0), Auto, five, Some(93.0)),
            (Some(50.0), Some(50.0), Auto, five, Some(50.0)),
            (Some(20.0), Some(93.0), FiveHour, five, Some(20.0)),
            (Some(93.0), Some(20.0), Weekly, week, Some(20.0)),
            (Some(20.0), None, Auto, five, Some(20.0)),
            (None, Some(0.0), Auto, week, Some(0.0)),
            (None, None, Auto, None, None),
            // Not known to be missing: nothing else takes its place.
            (None, Some(93.0), FiveHour, five, None),
            (Some(93.0), None, Weekly, week, None),
        ] {
            let mut view = view(CODEX);
            choose(&mut view, choice);
            for windows in [(true, true), (true, false), (false, true)] {
                view.settings.show_windows = ShowWindows {
                    five_hour: windows.0,
                    weekly: windows.1,
                };
                let (bar, _) = one(&seen(short, long), &view, NOW);
                let expected = TrayBar {
                    service: ServiceId::Codex,
                    window,
                    used,
                    fallback: false,
                    freshness: match used {
                        Some(_) => Freshness::Fresh,
                        None => Freshness::Hidden,
                    },
                };
                assert_eq!(bar, expected, "{short:?} {long:?} {choice:?}");
            }
        }
    }

    #[test]
    fn only_a_window_that_does_not_exist_is_replaced() {
        for (choice, here, gone) in [
            (TrayWindow::FiveHour, WindowKind::Weekly, "5시간"),
            (TrayWindow::Weekly, WindowKind::FiveHour, "주간"),
        ] {
            let mut view = view(CODEX);
            choose(&mut view, choice);
            let mut alone = match here {
                WindowKind::Weekly => seen(None, Some(93.0)),
                WindowKind::FiveHour => seen(Some(93.0), None),
            };
            let (bar, _) = one(&alone, &view, NOW);
            assert_eq!((bar.used, bar.fallback), (None, false), "unknown");
            match here {
                WindowKind::Weekly => alone.window_availability.five_hour = Absent,
                WindowKind::FiveHour => alone.window_availability.weekly = Absent,
            }
            let (bar, tip) = one(&alone, &view, NOW);
            assert_eq!((bar.window, bar.used), (Some(here), Some(93.0)));
            assert!(bar.fallback);
            assert!(tip.contains("막대 기본 → "), "{tip}");
            assert!(!tip.contains(&format!("→ {gone}")), "{tip}");
            // It is back: so is the choice.
            let (bar, _) = one(&seen(Some(1.0), Some(2.0)), &view, NOW);
            assert!(!bar.fallback && bar.window != Some(here));
        }
    }

    #[test]
    fn values_end_with_their_time() {
        let both = seen(Some(20.0), Some(93.0));
        let mut swapped = seen(Some(93.0), Some(20.0));
        swapped.five_hour = Some(window(93.0, 10 * MINUTE));
        let auto = view(CODEX);
        let mut fixed = view(CODEX);
        choose(&mut fixed, TrayWindow::FiveHour);
        // The larger one resets: only the default goes on to the other.
        let at = NOW + 10 * MINUTE;
        assert_eq!(one(&swapped, &auto, at - 1).0.used, Some(93.0));
        assert_eq!(one(&swapped, &auto, at).0.used, Some(20.0));
        assert_eq!(one(&swapped, &fixed, at).0.used, None);
        assert_eq!(
            one(&swapped, &fixed, at).0.window,
            Some(WindowKind::FiveHour)
        );

        for (minutes, stale) in [(14, false), (15, true), (59, true)] {
            let (bar, tip) = one(&both, &auto, NOW + minutes * MINUTE);
            assert_eq!(bar.used, Some(93.0));
            assert_eq!(bar.freshness == Freshness::Stale, stale);
            assert_eq!(tip.contains("경고"), !stale, "{tip}");
            let age = match stale {
                true => format!(" · 마지막 값 · {minutes}분 전"),
                false => format!("({minutes}분 전)"),
            };
            assert!(tip.ends_with(&age), "{tip}");
        }
        let (bar, tip) = one(&both, &auto, NOW + 60 * MINUTE);
        assert_eq!((bar.window, bar.used), (None, None));
        assert_eq!(bar.freshness, Freshness::Hidden);
        let day = local_minute(NOW);
        assert_eq!(tip, format!("tokusa\nCodex: 기본 — · 최근 관측 {day}"));
        // Without a reset time only the age counts, and no time is made up.
        let mut open = seen(Some(80.0), None);
        open.five_hour = Some(UsageWindow {
            reset_at_ms: None,
            ..window(80.0, 0)
        });
        let (bar, tip) = one(&open, &auto, NOW + 59 * MINUTE);
        assert_eq!(bar.used, Some(80.0));
        assert!(tip.contains("사용 80% ·"), "{tip}");
        assert_eq!(one(&open, &auto, NOW + 60 * MINUTE).0.used, None);
    }

    #[test]
    fn a_last_value_is_gray_and_keeps_its_height() {
        let claude = |seen: ServiceView, view: &SettingsView, now: i64| {
            let all = snapshot([Some(seen), None, None]);
            let bars = select_tray_bars(&view.settings, &all, now);
            let picture = render_tray_icon_rgba(&bars, &LIGHT, 16);
            (picture, build_tray_tooltip(&bars, &all, view, now))
        };
        let auto = view([true, false, false]);
        let day = local_minute(NOW);
        let both = seen(Some(92.0), Some(20.0));
        let gray = {
            let mut bar = bars(&[(0, Some(92.0))]);
            bar[0].freshness = Freshness::Stale;
            render_tray_icon_rgba(&bar, &LIGHT, 16)
        };
        let (picture, tip) = claude(both.clone(), &auto, NOW + 300_000);
        assert!(picture != gray);
        assert_eq!(
            tip,
            format!(
                "tokusa\nClaude: 막대 5시간 · 사용 92% (1h55m) · 경고 · 최근 수신 {day} (5분 전)"
            )
        );
        for (age, minutes) in [
            (300_001, 5),
            (359_999, 5),
            (360_000, 6),
            (900_000, 15),
            (3_599_999, 59),
        ] {
            let (picture, tip) = claude(both.clone(), &auto, NOW + age);
            assert!(picture == gray, "{age}");
            assert!(tip.contains("사용 92%") && !tip.contains("경고"), "{tip}");
            let end = format!(" · 마지막 값 · {minutes}분 전");
            assert!(tip.ends_with(&end), "{tip}");
            assert_eq!(tip.matches("분 전").count(), 1, "{tip}");
            assert!(!tip.contains("최근"), "{tip}");
        }
        // Without a value there is no age. That something was received is still told.
        let (_, tip) = claude(both.clone(), &auto, NOW + HOUR);
        assert_eq!(tip, format!("tokusa\nClaude: 기본 — · 최근 수신 {day}"));
        // The chosen window has reset, and the other one is not what the bar stands for.
        let mut fixed = view([true, false, false]);
        choose(&mut fixed, TrayWindow::FiveHour);
        let mut short = both.clone();
        short.five_hour = Some(window(92.0, 10 * MINUTE));
        let (_, tip) = claude(short.clone(), &fixed, NOW + 10 * MINUTE);
        assert_eq!(tip, format!("tokusa\nClaude: 5시간 — · 최근 수신 {day}"));
        let (_, tip) = claude(short, &auto, NOW + 10 * MINUTE);
        assert!(tip.contains("막대 주간 · 사용 20%"), "{tip}");
        assert!(tip.ends_with("마지막 값 · 10분 전"), "{tip}");
        // An error comes first and does not hide it.
        let mut failed = both;
        failed.status = ServiceStatus::Error;
        failed.error_code = Some("unavailable");
        let (_, tip) = claude(failed, &auto, NOW + 6 * MINUTE);
        let end = "(1h54m) · 잠시 후 다시 시도하세요 · 마지막 값 · 6분 전";
        assert!(tip.ends_with(end), "{tip}");
        let mut never = seen(None, None);
        never.observed_at_ms = None;
        never.status = ServiceStatus::Idle;
        assert_eq!(
            claude(never, &auto, NOW).1,
            "tokusa\nClaude: 기본 — · 관측 없음"
        );
    }

    #[test]
    fn only_connected_and_shown_services_have_a_column() {
        let all = snapshot([10.0, 20.0, 30.0].map(|used| Some(seen(Some(used), None))));
        for mask in 0..8usize {
            let on = [0, 1, 2].map(|i| mask & (1 << i) != 0);
            let expected: Vec<_> = (0..3)
                .filter(|&i| on[i])
                .map(|i| ServiceId::ALL[i])
                .collect();
            let disconnected = view(on);
            let mut hidden = view([true; 3]);
            hidden.settings.show_services = ShowServices {
                claude: on[0],
                codex: on[1],
                antigravity: on[2],
            };
            for (view, none) in [(disconnected, "연결 안 됨"), (hidden, "표시할 서비스 없음")]
            {
                let bars = select_tray_bars(&view.settings, &all, NOW);
                let services: Vec<_> = bars.iter().map(|bar| bar.service).collect();
                assert_eq!(services, expected);
                let tip = build_tray_tooltip(&bars, &all, &view, NOW);
                assert!(tip.encode_utf16().count() <= TOOLTIP_LIMIT);
                for (i, id) in ServiceId::ALL.into_iter().enumerate() {
                    let named = tip.contains(id.name()) || tip.contains(id.abbreviation());
                    assert_eq!(named, on[i], "{tip}");
                }
                if expected.is_empty() {
                    assert_eq!(tip, format!("tokusa\n{none}"));
                }
                // Nothing received yet: the columns are there all the same.
                let empty = select_tray_bars(&view.settings, &UsageSnapshot::default(), NOW);
                assert_eq!(empty.len(), expected.len());
                assert!(empty.iter().all(|bar| bar.used.is_none()));
            }
        }
    }

    #[test]
    fn the_tooltip_is_exact_and_the_picture_does_not_know_the_mode() {
        let used = view(CODEX);
        let mut left = view(CODEX);
        left.settings.display_mode = "remaining".into();
        for (percent, shown, rest, warns) in [
            (0.0, "0", "100", false),
            (15.0, "15", "85", false),
            (20.0, "20", "80", false),
            (89.9, "89.9", "10.1", false),
            // Shown as 90, but it is not yet.
            (89.99, "90", "10", false),
            (90.0, "90", "10", true),
            (90.1, "90.1", "9.9", true),
            (100.0, "100", "0", true),
        ] {
            let seen = seen(Some(percent), None);
            let (a, b) = (one(&seen, &used, NOW), one(&seen, &left, NOW));
            assert!(a.1.contains(&format!("사용 {shown}%")), "{}", a.1);
            assert!(b.1.contains(&format!("잔여 {rest}%")), "{}", b.1);
            assert_eq!(a.0, b.0);
            for tip in [a.1, b.1] {
                assert_eq!(tip.contains("경고"), warns, "{tip}");
            }
        }
        let time = Local.timestamp_millis_opt(NOW).unwrap();
        let (_, tip) = one(&seen(Some(20.0), Some(7.0)), &used, NOW + MINUTE);
        let expected = format!(
            "tokusa\nCodex: 막대 5시간 · 사용 20% (1h59m) · 최근 관측 {} (1분 전)",
            time.format("%Y-%m-%d %H:%M")
        );
        assert_eq!(tip, expected);
    }

    #[test]
    fn a_full_tooltip_keeps_what_matters() {
        let texts: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/messages.json")).unwrap();
        let codes = texts["errors"].as_object().unwrap().keys();
        let codes: Vec<&'static str> = codes
            .map(|code| -> &'static str { code.clone().leak() })
            .collect();
        assert_eq!(codes.len(), 15);
        // Only Claude can have these.
        let of_claude = [
            "unsupportedResponse",
            "trafficRestricted",
            "limitsUnavailable",
        ];
        let elsewhere = |code: Option<&str>| code.is_some_and(|code| of_claude.contains(&code));
        let mut view = view([true; 3]);
        view.settings.display_mode = "remaining".into();
        choose(&mut view, TrayWindow::FiveHour);
        let mut choices = vec![(None, seen(None, Some(99.9)))];
        for &code in &codes {
            for value in [None, Some(99.9)] {
                let mut failed = seen(None, value);
                failed.status = ServiceStatus::Error;
                failed.error_code = Some(code);
                choices.push((Some(code), failed));
            }
        }
        for (_, seen) in &mut choices {
            seen.window_availability.five_hour = Absent;
        }
        // The columns are all full, but none of these values warns any more.
        let now = NOW + 59 * MINUTE;
        for a in &choices {
            for b in &choices {
                for c in &choices {
                    if elsewhere(b.0) || elsewhere(c.0) {
                        continue;
                    }
                    let all = snapshot([a, b, c].map(|(_, seen)| Some(seen.clone())));
                    let bars = select_tray_bars(&view.settings, &all, now);
                    let tip = build_tray_tooltip(&bars, &all, &view, now);
                    assert!(tip.encode_utf16().count() <= TOOLTIP_LIMIT, "{tip}");
                    let lines: Vec<_> = tip.lines().filter(|line| *line != "tokusa").collect();
                    assert_eq!(lines.len(), 3, "{tip}");
                    let values = [a, b, c].iter().filter(|(_, s)| s.weekly.is_some()).count();
                    assert!(!tip.contains("경고"), "{tip}");
                    // Next to this one, another reason may have no room.
                    let is_long = [a, b, c]
                        .iter()
                        .any(|(code, _)| *code == Some("cleanupDelayed"));
                    for (line, (code, seen)) in lines.iter().zip([a, b, c]) {
                        if seen.weekly.is_some() {
                            for part in ["기본→7d 잔여 0.1%", "마지막 값 · 59분 전"] {
                                assert!(line.contains(part), "{part}: {tip}");
                            }
                        } else {
                            assert!(!line.contains("분 전"), "{tip}");
                        }
                        if let Some(code) = code {
                            let text = texts["errors"][code].as_str().unwrap();
                            // Written out in full if there is not much else to say.
                            let full = line.contains(text);
                            assert!(full || line.contains("조회 실패"), "{tip}");
                            assert!(full || values >= 1 || is_long, "{tip}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn what_was_never_asked_is_told_once_and_only_while_a_sync_would_ask_it() {
        const FIRST: &str = "아직 조회하지 않았습니다. [지금 동기화]를 누르세요.";
        const LINE: [&str; 3] = [
            "Claude: 기본 — · 관측 없음",
            "Codex: 기본 — · 관측 없음",
            "Antigravity: 기본 — · 관측 없음",
        ];
        let mut never = seen(None, None);
        never.status = ServiceStatus::Idle;
        never.observed_at_ms = None;
        let off = |enabled| {
            let mut view = view(enabled);
            view.settings.claude_source = ClaudeSource::Cli;
            view.runtime.settings_state = SettingsState::Ready;
            view
        };
        let tip = |services: [Option<&ServiceView>; 3], view: &SettingsView| {
            tooltip(&snapshot(services.map(|seen| seen.cloned())), view, NOW)
        };
        // One, two or all three: a line for each, and the hint below them once.
        for services in 1..8 {
            let enabled = [0, 1, 2].map(|i| services >> i & 1 == 1);
            let shown = enabled.map(|on| on.then_some(&never));
            let lines = LINE.into_iter().zip(enabled).filter(|(_, on)| *on);
            let lines = lines.map(|(line, _)| line).chain([FIRST]);
            let text = lines.collect::<Vec<_>>().join("\n");
            let seen = tip(shown, &off(enabled));
            assert_eq!(seen.strip_prefix("tokusa\n").unwrap_or(&seen), text);
            assert!(seen.encode_utf16().count() <= TOOLTIP_LIMIT, "{seen}");
        }
        // Codex alone, in every state in which this is not all there is to say.
        type Act = fn(&mut ServiceView, &mut SettingsView);
        let others: [(&str, Act); 9] = [
            ("asked", |seen, _| {
                seen.sync.completed_at_ms = Some(NOW - MINUTE)
            }),
            ("failed", |seen, _| seen.error_code = Some("timeout")),
            ("over", |seen, _| seen.observed_at_ms = Some(NOW - 2 * HOUR)),
            ("running", |seen, _| seen.sync.phase = SyncPhase::Running),
            ("waiting", |seen, _| {
                seen.sync.manual_at_ms = Some(NOW + 60_000)
            }),
            ("on", |_, view| {
                view.settings
                    .auto_refresh
                    .set(crate::cli_paths::CliKind::Codex, true)
            }),
            ("on hold", |_, view| view.runtime.resume_required = true),
            ("damaged", |_, view| {
                view.runtime.settings_state = SettingsState::Corrupt
            }),
            ("hidden", |_, view| {
                view.settings.show_services.codex = false
            }),
        ];
        for (name, act) in others {
            let (mut seen, mut view) = (never.clone(), off(CODEX));
            assert!(tip([None, Some(&seen), None], &view).ends_with(FIRST));
            act(&mut seen, &mut view);
            let tip = tip([None, Some(&seen), None], &view);
            assert!(!tip.contains("아직 조회하지"), "{name}: {tip}");
        }
        // The status line of Claude is not asked at all.
        let status_line = view([true, false, false]);
        assert!(!tip([Some(&never), None, None], &status_line).contains("아직"));
        // Next to the longest that the others can have to say, everything still has its line.
        let (mut last, mut failed) = (seen(Some(99.9), Some(88.8)), never.clone());
        last.observed_at_ms = Some(NOW - 59 * MINUTE);
        failed.status = ServiceStatus::Error;
        for code in [None, Some("limitsUnavailable"), Some("unsupportedResponse")] {
            failed.error_code = code;
            last.error_code = code;
            for all in [
                [&never, &last, &last],
                [&last, &never, &last],
                [&last, &last, &never],
                [&never, &failed, &last],
                [&failed, &last, &never],
                [&never, &never, &last],
                [&failed, &failed, &never],
            ] {
                let tip = tip(all.map(Some), &off([true; 3]));
                assert!(tip.encode_utf16().count() <= TOOLTIP_LIMIT, "{tip}");
                assert_eq!(tip.matches(FIRST).count(), 1, "{tip}");
                let lines: Vec<_> = tip.lines().filter(|line| *line != "tokusa").collect();
                assert_eq!(lines.len(), 4, "{tip}");
                for (line, id) in lines.iter().zip(ServiceId::ALL) {
                    let names = [id.name(), id.abbreviation()];
                    assert!(names.iter().any(|name| line.starts_with(name)), "{tip}");
                }
            }
        }
    }

    /// What still has not ended is told as that, and nobody is told to press or how long to wait.
    #[test]
    fn what_does_not_end_is_told_in_the_tooltip_and_the_menu() {
        let late_text = error_text("cleanupDelayed");
        let mut late = seen(None, None);
        late.status = ServiceStatus::Error;
        late.error_code = Some("cleanupDelayed");
        late.sync.phase = SyncPhase::CleanupDelayed;
        late.observed_at_ms = None;
        let mut view = view(CODEX);
        view.runtime.settings_state = SettingsState::Ready;
        let line = format!("tokusa\nCodex: 기본 — · {late_text} · 관측 없음");
        for resume in [false, true] {
            view.runtime.resume_required = resume;
            assert_eq!(one(&late, &view, NOW).1, line, "{resume}");
        }
        view.runtime.resume_required = false;
        let mut with_value = seen(Some(20.0), None);
        with_value.status = ServiceStatus::Error;
        with_value.error_code = late.error_code;
        with_value.sync.phase = late.sync.phase;
        let tip = one(&with_value, &view, NOW + 16 * MINUTE).1;
        assert!(tip.contains("사용 20%"), "{tip}");
        let end = format!("{late_text} · 마지막 값 · 16분 전");
        assert!(tip.ends_with(&end), "{tip}");
        let mut strange = late.clone();
        strange.error_code = Some("unexpectedChild");
        let tip = one(&strange, &view, NOW).1;
        assert!(tip.contains(error_text("unexpectedChild")), "{tip}");

        let at = NOW + MINUTE;
        let wait = format!("지금 동기화 ({} 이후 가능)", crate::clock_time(at));
        for (sync, connected, is_late, label) in [
            (None, true, true, "지금 동기화 (동기화 중…)"),
            (
                None,
                true,
                false,
                "지금 동기화 (설정에서 연결을 확인하세요)",
            ),
            (None, false, false, "지금 동기화 (연결 안 됨)"),
            (
                Some(SyncChoice::Running),
                true,
                true,
                "지금 동기화 (동기화 중…)",
            ),
            (Some(SyncChoice::Possible), true, true, "지금 동기화"),
            (Some(SyncChoice::WaitUntil(at)), true, true, wait.as_str()),
        ] {
            assert_eq!(crate::sync_label(sync, connected, is_late), label);
        }
    }

    #[test]
    fn the_tooltip_uses_fixed_texts_for_each_state() {
        let texts: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/messages.json")).unwrap();
        let mut view = view(CODEX);
        let tip = |seen: ServiceView, view: &SettingsView| one(&seen, view, NOW).1;
        let mut state = seen(None, None);
        state.observed_at_ms = None;
        state.status = ServiceStatus::Loading;
        let loading = tip(state.clone(), &view);
        assert_eq!(loading, "tokusa\nCodex: 기본 — · 조회 중 · 관측 없음");
        state.status = ServiceStatus::Error;
        state.error_code = Some("limited");
        let limited = texts["errors"]["limited"].as_str().unwrap();
        assert!(tip(state.clone(), &view).contains(limited));
        view.runtime.resume_required = true;
        view.runtime.settings_state = SettingsState::Ready;
        let resume = format!("tokusa\nCodex: {}", texts["resume"].as_str().unwrap());
        assert_eq!(tip(state.clone(), &view), resume);
        // Nobody is told to press what does nothing now.
        let needed = "tokusa\nCodex: 동기화 필요";
        let mut sync = |code, phase, manual_at_ms| {
            state.error_code = code;
            state.sync = SyncState {
                phase,
                manual_at_ms,
                // When it is asked by itself has no say in this.
                retry_at_ms: Some(NOW + 300_000),
                ..SyncState::default()
            };
            tip(state.clone(), &view)
        };
        for (code, phase) in [
            (Some("limited"), SyncPhase::Limited),
            (Some("unavailable"), SyncPhase::Failed),
            (Some("timeout"), SyncPhase::Failed),
            (None, SyncPhase::Updated),
        ] {
            // It is over when the app says so, whatever the clock says.
            for at in [NOW - 1, NOW, NOW + 1] {
                assert_eq!(sync(code, phase, Some(at)), needed, "{code:?}");
            }
            assert_eq!(sync(code, phase, None), resume, "{code:?}");
        }
        assert_eq!(sync(None, SyncPhase::Running, None), needed);
        for blocked in [
            SettingsState::Corrupt,
            SettingsState::Unreadable,
            SettingsState::Unsupported,
            SettingsState::Unavailable,
        ] {
            view.runtime.settings_state = blocked;
            assert_eq!(tip(state.clone(), &view), needed, "{blocked:?}");
        }
        view.runtime.settings_state = SettingsState::Ready;
        let none = UsageSnapshot::default();
        for (enabled, key) in [([false; 3], "notConnected"), ([true; 3], "allHidden")] {
            let mut view = super::tests::view(enabled);
            view.settings.show_services = ShowServices {
                claude: false,
                codex: false,
                antigravity: false,
            };
            let tip = build_tray_tooltip(&[], &none, &view, NOW);
            assert_eq!(tip, format!("tokusa\n{}", texts[key].as_str().unwrap()));
        }
    }

    fn bars(values: &[(usize, Option<f64>)]) -> Vec<TrayBar> {
        bars_of(values.iter().copied())
    }

    fn bars_of(values: impl Iterator<Item = (usize, Option<f64>)>) -> Vec<TrayBar> {
        let bar = |(service, used): (usize, Option<f64>)| TrayBar {
            service: ServiceId::ALL[service],
            window: Some(WindowKind::Weekly),
            used,
            fallback: false,
            freshness: match used {
                Some(_) => Freshness::Fresh,
                None => Freshness::Hidden,
            },
        };
        values.map(bar).collect()
    }

    /// The pixel at a place given in the 16 units of the design.
    fn pixel(rgba: &[u8], size: u32, x: f64, y: f64) -> [u8; 4] {
        let at = |unit: f64| (unit * f64::from(size) / 16.0) as usize;
        let i = (at(y) * size as usize + at(x)) * 4;
        rgba[i..i + 4].try_into().unwrap()
    }

    fn opaque([r, g, b]: Rgb) -> [u8; 4] {
        [r, g, b, 255]
    }

    #[test]
    fn columns_stand_where_the_design_has_them() {
        for (count, size, lefts, width) in [
            (1, 16, vec![4.0], 8.0),
            (2, 16, vec![2.0, 9.0], 5.0),
            (3, 16, vec![1.0, 6.0, 11.0], 4.0),
            (3, 24, vec![2.0, 9.0, 16.0], 6.0),
            (3, 32, vec![2.0, 12.0, 22.0], 8.0),
            (2, 32, vec![4.0, 18.0], 10.0),
        ] {
            assert_eq!(
                columns(count, f64::from(size)),
                (lefts, width),
                "{count} {size}"
            );
        }
        for size in [16, 20, 24, 28, 32, 40, 48] {
            for count in 1..4 {
                let (lefts, width) = columns(count, f64::from(size));
                assert!(lefts[0] >= 1.0);
                assert!(lefts.last().unwrap() + width <= f64::from(size) - 1.0);
                assert!(lefts.windows(2).all(|pair| pair[0] + width < pair[1]));
            }
        }
    }

    #[test]
    fn heights_and_the_warning_follow_the_used_share() {
        for palette in [LIGHT, DARK] {
            for size in [16, 20, 24, 32] {
                let draw = |used| render_tray_icon_rgba(&bars(&[(1, used)]), &palette, size);
                let colors = palette.services[1];
                let count = |rgba: &[u8], color: Rgb| {
                    let x = size as usize / 2;
                    (0..size as usize)
                        .filter(|y| rgba[(y * size as usize + x) * 4..][..4] == opaque(color))
                        .count()
                };
                let height = |used: f64| (12.0 * f64::from(size) / 16.0 * used / 100.0).round();
                for used in [0.0, 15.0, 20.0, 50.0, 89.9] {
                    let rgba = draw(Some(used));
                    assert_eq!(
                        count(&rgba, colors.fill) as f64,
                        height(used),
                        "{size} {used}"
                    );
                    assert_eq!(count(&rgba, palette.warning), 0, "{size} {used}");
                }
                assert_eq!(rgba_len(size), draw(Some(5.0)).len());
                for used in [90.0, 90.1, 100.0] {
                    let rgba = draw(Some(used));
                    assert_eq!(pixel(&rgba, size, 8.0, 5.4), opaque(palette.line));
                    for y in [6.5, 10.0, 13.0] {
                        assert_eq!(pixel(&rgba, size, 8.0, y), opaque(palette.warning));
                    }
                    assert_eq!(pixel(&rgba, size, 8.0, 4.0), opaque(colors.fill));
                }
                let rgba = draw(None);
                assert_eq!(rgba[3], pixel(&rgba, size, 15.9, 15.9)[3]);
                assert!(rgba[3] < 128, "the corners are round");
            }
        }
        let same = |used| render_tray_icon_rgba(&bars(&[(0, Some(used))]), &DARK, 16);
        assert_eq!(same(15.0), same(20.0), "both two pixels high");
    }

    /// The pixels in the middle of column `i` of `count`, from top to bottom.
    fn middle_of(rgba: &[u8], size: u32, count: usize, i: usize) -> Vec<[u8; 4]> {
        let (lefts, width) = columns(count, f64::from(size));
        let x = (lefts[i] + width / 2.0) as usize;
        (0..size as usize)
            .map(|y| (y * size as usize + x) * 4)
            .map(|at| rgba[at..at + 4].try_into().unwrap())
            .collect()
    }

    #[test]
    fn a_missing_value_is_a_short_gray_filling_and_changes_nothing_else() {
        let looks = [LIGHT, DARK];
        let codex = looks.map(|p| (p.services[1].fill, p.services[1].unused));
        assert_eq!(codex[0], (rgb(0x0A7D61), rgb(0xBFE6DA)));
        assert_eq!(codex[1], (rgb(0x22C39A), rgb(0x17584F)));
        assert_eq!(looks.map(|p| p.empty), [rgb(0xDDE1EA), rgb(0x282E3C)]);
        assert_eq!(looks.map(|p| p.missing), [rgb(0x5A6376), rgb(0x575E6E)]);
        let sets: [&[usize]; 7] = [&[0], &[1], &[2], &[0, 1], &[0, 2], &[1, 2], &[0, 1, 2]];
        for palette in looks {
            for (size, short) in [(16, 2), (20, 2), (24, 3), (28, 3), (32, 4)] {
                let (top, height) = match size {
                    20 => (3, 15),
                    28 => (4, 21),
                    _ => (size as usize / 8, size as usize * 3 / 4),
                };
                let missing = |column: &[[u8; 4]], what: &str| {
                    let place = &column[top..top + height - short];
                    assert!(place.iter().all(|c| *c == opaque(palette.empty)), "{what}");
                    let filling = &column[top + height - short..top + height];
                    let gray = opaque(palette.missing);
                    assert!(filling.iter().all(|c| *c == gray), "{what}");
                };
                for services in sets {
                    let count = services.len();
                    // Zero, what is really 15 percent, normal and warning ones stand beside it.
                    for used in [0.0, 15.0, 50.0, 95.0] {
                        let with = |none: &dyn Fn(usize) -> bool| {
                            let value = |i| (!none(i)).then_some(used);
                            let bars = (0..count).map(|i| (services[i], value(i)));
                            render_tray_icon_rgba(&bars_of(bars), &palette, size)
                        };
                        let full = with(&|_| false);
                        for gone in 0..count {
                            let what = format!("{size} {services:?} {used} without {gone}");
                            let rgba = with(&|i| i == gone);
                            missing(&middle_of(&rgba, size, count, gone), &what);
                            let (lefts, width) = columns(count, f64::from(size));
                            let own = lefts[gone] as u32..(lefts[gone] + width) as u32;
                            let differs = |(i, (a, b)): (usize, (&[u8], &[u8]))| {
                                (a != b).then_some(i as u32 % size)
                            };
                            let pairs = rgba.chunks(4).zip(full.chunks(4)).enumerate();
                            let changed: Vec<u32> = pairs.filter_map(differs).collect();
                            assert!(!changed.is_empty(), "{what}");
                            assert!(changed.iter().all(|x| own.contains(x)), "{what}");
                        }
                        let none = with(&|_| true);
                        for i in 0..count {
                            missing(&middle_of(&none, size, count, i), "all of them");
                        }
                        if used == 0.0 || used == 15.0 {
                            for (i, &service) in services.iter().enumerate() {
                                let colors = palette.services[service];
                                let filled = if used == 0.0 { 0 } else { short };
                                let column = middle_of(&full, size, count, i);
                                let (unused, fill) =
                                    column[top..top + height].split_at(height - filled);
                                assert!(unused.iter().all(|c| *c == opaque(colors.unused)));
                                assert!(fill.iter().all(|c| *c == opaque(colors.fill)));
                            }
                        }
                    }
                }
            }
        }
        // The very lines for the smallest size.
        let rgba = render_tray_icon_rgba(&bars(&[(1, None)]), &LIGHT, 16);
        let column = middle_of(&rgba, 16, 1, 0);
        assert!(column[2..12].iter().all(|c| *c == [0xDD, 0xE1, 0xEA, 255]));
        assert!(column[12..14].iter().all(|c| *c == [0x5A, 0x63, 0x76, 255]));
    }

    /// One after the other and all together, beside normal ones, warnings and columns without a value.
    #[test]
    fn a_last_value_changes_the_colors_of_its_own_column_only() {
        let luminance = |color: Rgb| {
            let [r, g, b] = color.map(|part| {
                let share = f64::from(part) / 255.0;
                match share <= 0.04045 {
                    true => share / 12.92,
                    false => ((share + 0.055) / 1.055).powf(2.4),
                }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        assert_eq!(
            (LIGHT.last.fill, LIGHT.last.unused),
            (rgb(0x727C8E), rgb(0xE2E5EC))
        );
        assert_eq!(
            (DARK.last.fill, DARK.last.unused),
            (rgb(0x969FB1), rgb(0x3A4256))
        );
        for (palette, least) in [(LIGHT, 3.33), (DARK, 3.76)] {
            let [a, b] = [palette.last.fill, palette.last.unused].map(luminance);
            assert!((a.max(b) + 0.05) / (a.min(b) + 0.05) >= least);
        }
        let system = Reading {
            high_contrast: true,
            colors: SystemColors {
                ground: [0, 0, 0],
                text: [255, 255, 0],
                accent: [0, 255, 255],
            },
            taskbar_light: None,
            apps_light: None,
            tray_size: 16,
        };
        let palettes = [LIGHT, DARK, palette(Look::HighContrast, &system)];
        std::thread::scope(|scope| {
            for palette in &palettes {
                scope.spawn(|| gray_columns(palette));
            }
        });
    }

    fn gray_columns(palette: &Palette) {
        let sets: [&[usize]; 7] = [&[0], &[1], &[2], &[0, 1], &[0, 2], &[1, 2], &[0, 1, 2]];
        for size in [16u32, 20, 24, 28, 32] {
            let scale = f64::from(size) / 16.0;
            let (top, height) = ((2.0 * scale).round(), (12.0 * scale).round());
            let (top, height) = (top as usize, height as usize);
            for services in sets {
                let count = services.len();
                let (lefts, width) = columns(count, f64::from(size));
                for used in [0.0, 15.0, 20.0, 89.99, 90.0, 92.0, 100.0] {
                    // `None` for a column without a value, and whether it is a last one.
                    let draw = |column: &dyn Fn(usize) -> Option<bool>| {
                        let values = (0..count).map(|i| (services[i], column(i).map(|_| used)));
                        let mut bars = bars_of(values);
                        for (i, bar) in bars.iter_mut().enumerate() {
                            if column(i) == Some(true) {
                                bar.freshness = Freshness::Stale;
                                assert!(!bar.warns());
                            }
                        }
                        render_tray_icon_rgba(&bars, palette, size)
                    };
                    let is_gray = |rgba: &[u8], i: usize, what: &str| {
                        let column = middle_of(rgba, size, count, i);
                        let filled = (12.0 * scale * used / 100.0).round() as usize;
                        let (place, fill) = column[top..top + height].split_at(height - filled);
                        let is = |part: &[[u8; 4]], color| part.iter().all(|c| *c == opaque(color));
                        assert!(is(place, palette.last.unused), "{what}");
                        assert!(is(fill, palette.last.fill), "{what}");
                    };
                    let only_own = |a: &[u8], b: &[u8], i: usize, what: &str| {
                        let own = lefts[i] as u32..(lefts[i] + width) as u32;
                        let pairs = a.chunks(4).zip(b.chunks(4)).enumerate();
                        let mut changed = pairs.filter(|(_, (a, b))| a != b);
                        let inside = changed.all(|(at, _)| own.contains(&(at as u32 % size)));
                        assert!(inside, "{what}");
                    };
                    let fresh = draw(&|_| Some(false));
                    for i in 0..count {
                        let what = format!("{size} {services:?} {used}: {i}");
                        let rgba = draw(&|at| Some(at == i));
                        is_gray(&rgba, i, &what);
                        only_own(&rgba, &fresh, i, &what);
                        // Beside columns without a value, as low and as high as it gets there.
                        if count > 1 && [15.0, 92.0].contains(&used) {
                            let [old, new] =
                                [true, false].map(|old| draw(&|at| (at == i).then_some(old)));
                            is_gray(&old, i, &what);
                            only_own(&old, &new, i, &what);
                        }
                    }
                    let all = draw(&|_| Some(true));
                    (0..count).for_each(|i| is_gray(&all, i, "all of them"));
                }
            }
        }
    }

    /// At 16 pixels a small last value is as high as no value. The words tell them apart.
    #[test]
    fn a_small_last_value_and_none_are_told_apart_by_the_words() {
        for used in [15.0, 20.0] {
            for (id, old) in [(0, 6), (1, 16), (2, 16)] {
                let mut services = [None, None, None];
                services[id] = Some(seen(Some(used), None));
                services[(id + 1) % 3] = Some(seen(None, None));
                let mut view = view([true; 3]);
                view.settings.show_services = ShowServices {
                    claude: services[0].is_some(),
                    codex: services[1].is_some(),
                    antigravity: services[2].is_some(),
                };
                let snapshot = snapshot(services);
                let tip = tooltip(&snapshot, &view, NOW + old * MINUTE);
                let lines: Vec<_> = tip.lines().filter(|line| *line != "tokusa").collect();
                assert_eq!(lines.len(), 2, "{tip}");
                let name = |id: usize| {
                    let id = ServiceId::ALL[id];
                    lines.iter().find(|line| {
                        line.starts_with(id.name()) || line.starts_with(id.abbreviation())
                    })
                };
                let (last, none) = (name(id).unwrap(), name((id + 1) % 3).unwrap());
                assert!(last.contains(&format!("{used}%")), "{tip}");
                assert!(last.ends_with(&format!("마지막 값 · {old}분 전")), "{tip}");
                assert!(none.contains('—') && !none.contains("분 전"), "{tip}");
            }
        }
    }

    #[test]
    fn a_value_that_is_missing_for_any_reason_looks_the_same() {
        let auto = view(CODEX);
        let mut fixed = view(CODEX);
        choose(&mut fixed, TrayWindow::FiveHour);
        let mut ended = seen(Some(40.0), None);
        ended.five_hour = Some(window(40.0, MINUTE));
        let mut none_yet = seen(None, None);
        none_yet.observed_at_ms = None;
        let nothing = render_tray_icon_rgba(&bars(&[(1, None)]), &DARK, 16);
        for (seen, view, now) in [
            (&none_yet, &auto, NOW),
            (&ended, &auto, NOW + MINUTE),
            (&seen(Some(40.0), Some(20.0)), &auto, NOW + 60 * MINUTE),
            (&seen(None, Some(20.0)), &fixed, NOW),
        ] {
            let (bar, tip) = one(seen, view, now);
            assert_eq!(render_tray_icon_rgba(&[bar], &DARK, 16), nothing);
            assert!(tip.contains(" —"), "{tip}");
        }
        let (bar, tip) = one(&seen(Some(0.0), None), &auto, NOW);
        assert_ne!(render_tray_icon_rgba(&[bar], &DARK, 16), nothing);
        assert!(tip.contains("사용 0%"), "{tip}");
    }

    /// The option of the bar changes nothing here, not even where the bar changes its colors.
    #[test]
    fn the_icon_and_its_tooltip_do_not_know_the_transparent_bar() {
        let seen = snapshot([
            Some(seen(Some(30.0), Some(93.0))),
            Some(seen(None, Some(42.0))),
            None,
        ]);
        let mut pictures = std::collections::BTreeSet::new();
        for theme in [Theme::Light, Theme::Dark, Theme::System] {
            for taskbar_light in [Some(true), Some(false), None] {
                for high_contrast in [false, true] {
                    let system = SystemLook::new(Reading {
                        high_contrast,
                        colors: SystemColors {
                            ground: [0, 0, 0],
                            text: [255, 255, 0],
                            accent: [0, 255, 255],
                        },
                        taskbar_light,
                        apps_light: Some(true),
                        tray_size: 32,
                    });
                    let [off, on] = [false, true].map(|transparent| {
                        let mut view = view([true; 3]);
                        view.settings.theme = theme;
                        view.settings.transparent_mini_bar = transparent;
                        let bars = select_tray_bars(&view.settings, &seen, NOW);
                        let image = crate::tray_image(&bars, &system, &view.settings);
                        let tooltip = build_tray_tooltip(&bars, &seen, &view, NOW);
                        (image.rgba().to_vec(), tooltip)
                    });
                    assert!(off == on, "{theme:?} {taskbar_light:?} {high_contrast}");
                    pictures.insert(off.0);
                }
            }
        }
        assert_eq!(pictures.len(), 3, "light, dark and high contrast");
    }

    #[test]
    fn high_contrast_tells_everything_without_a_color_of_its_own() {
        let colors = SystemColors {
            ground: [0, 0, 0],
            text: [255, 255, 0],
            accent: [0, 255, 255],
        };
        let system = Reading {
            high_contrast: true,
            colors,
            taskbar_light: None,
            apps_light: None,
            tray_size: 16,
        };
        let palette = palette(Look::HighContrast, &system);
        let values = [Some(0.0), Some(95.0), None];
        let bars = bars(&[(0, values[0]), (1, values[1]), (2, values[2])]);
        for (size, short) in [(16, 2), (20, 2), (24, 3), (28, 3), (32, 4)] {
            let rgba = render_tray_icon_rgba(&bars, &palette, size);
            let column = |i| middle_of(&rgba, size, 3, i);
            let [ground, text, accent] = [colors.ground, colors.text, colors.accent].map(opaque);
            let count = |column: &[[u8; 4]], color| column.iter().filter(|c| **c == color).count();
            let middle = |i| column(i)[size as usize / 4..size as usize * 3 / 4].to_vec();
            // Nothing used: stripes. No value: only a short filling. A warning: line and accent.
            assert!(count(&middle(0), text) >= 3 && count(&middle(0), ground) >= 3);
            assert_eq!(count(&middle(2), text), 0, "{size}");
            let bottom = size as usize - 2;
            assert_eq!(count(&column(2)[2..bottom], text), short, "{size}");
            assert!(count(&column(1), accent) >= size as usize / 3, "{size}");
            assert!(count(&column(1), ground) >= 1, "the line");
            assert_eq!(count(&column(0), accent) + count(&column(2), accent), 0);
        }
        // A last value: its height and nothing else, also from 90 percent on.
        let mut old = bars.clone();
        for bar in &mut old[..2] {
            bar.freshness = Freshness::Stale;
        }
        let rgba = render_tray_icon_rgba(&old, &palette, 16);
        let [ground, text] = [colors.ground, colors.text].map(opaque);
        assert!(middle_of(&rgba, 16, 3, 0)[2..14]
            .iter()
            .all(|c| *c == ground));
        let full = &middle_of(&rgba, 16, 3, 1)[2..14];
        assert!(
            full[0] == ground && full[1..].iter().all(|c| *c == text),
            "11 of 12"
        );
        assert_eq!(super::palette(Look::Light, &system), LIGHT);
        assert_eq!(super::palette(Look::Dark, &system), DARK);
    }

    fn rgba_len(size: u32) -> usize {
        (size * size * 4) as usize
    }

    /// The fixed icon was drawn by the designer with the same rules: 60, 45 and 75 percent.
    #[test]
    fn the_picture_is_the_one_of_the_design() {
        let icon = include_bytes!("../icons/icon.ico");
        let number = |at: usize| u32::from_le_bytes(icon[at..at + 4].try_into().unwrap()) as usize;
        let count = usize::from(icon[4]);
        let mut sizes = Vec::new();
        for entry in (0..count).map(|i| 6 + 16 * i) {
            let size = match icon[entry] {
                0 => 256,
                size => u32::from(size),
            };
            sizes.push(size);
            let (len, at) = (number(entry + 8), number(entry + 12));
            let frame = tauri::image::Image::from_bytes(&icon[at..at + len]).unwrap();
            assert_eq!((frame.width(), frame.height()), (size, size));
            if size == 256 {
                // Drawn without smooth edges. The tray never gets this one.
                continue;
            }
            let ours = render_fixed_icon_rgba(size);
            for (i, (a, b)) in ours.chunks(4).zip(frame.rgba().chunks(4)).enumerate() {
                let far = a.iter().zip(b).any(|(a, b)| a.abs_diff(*b) > 24);
                let (x, y) = (i as u32 % size, i as u32 / size);
                assert!(!far || a[3].max(b[3]) < 24, "{size}: {x},{y} {a:?} {b:?}");
            }
        }
        assert_eq!(sizes, [16, 24, 32, 48, 256]);
    }
}
