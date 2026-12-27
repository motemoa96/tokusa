//! The orders in which connecting, disconnecting, losing the right to save and restarting can
//! follow each other. Every row runs for every service, on a made-up PC with programs that only
//! write down that they were started. With `TOKUSA_ORDER_TABLE`, the results are added to that
//! file as rows of a table.

use std::cell::RefCell;
use std::fs;
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokusa_lib::claude_limits::{now_ms, Limit, LimitsFile, MinimalLimits};

use crate::cli_paths::CliKind;
use crate::models::ServiceId;
use crate::providers::process_tests::{agy_answer, answer, weekly, Pc, HELLO};
use crate::providers::{Provider, Trigger, UsageAggregator};
use crate::settings::tests::{allow_again, deny, BEFORE_WRITE};
use crate::settings::{SettingsError, SettingsStore};
use crate::state::{shown, Change, Core, Dialogs, ALL_SERVICES, CLAUDE_ONLY};
use crate::win32::RunEntry;

/// What the old connection shows (X), and what only a new one can show (Y).
const X: f64 = 77.0;
const Y: f64 = 22.0;
/// What the old connection could show only if it was asked while nothing could be saved.
const Z: f64 = 55.0;

/// The ways in which the settings cannot be saved.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Denial {
    Rights,
    ReadOnly,
    /// The right is lost at the very moment of saving.
    RightsAtSaving,
}

fn absent() -> Result<RunEntry, SettingsError> {
    Ok(RunEntry::Absent)
}

/// What the user answers. None closes the file dialog without a choice.
struct User(Option<PathBuf>);

impl Dialogs for User {
    fn agrees_to_replace(&self) -> bool {
        true
    }
    fn pick(&self, _: CliKind, _: bool) -> Option<PathBuf> {
        self.0.clone()
    }
    fn show(&self, change: Change) {
        shown::show(change);
    }
}

/// Collects what `file` holds before each write from now on.
fn watch(file: &Path, seen: Rc<RefCell<Vec<Vec<u8>>>>) {
    let path = file.to_path_buf();
    let act = move || {
        seen.borrow_mut().push(fs::read(&path).unwrap());
        watch(&path, seen);
    };
    BEFORE_WRITE.set(Some((file.to_path_buf(), Box::new(act))));
}

struct World {
    id: ServiceId,
    core: Option<Core>,
    pc: Pc,
    /// How far the clock of the requests is ahead, in ms.
    ahead: Arc<AtomicI64>,
    settings: PathBuf,
    denied: Option<Denial>,
    held: Option<fs::File>,
    /// The user has ended the old connection.
    ended: bool,
    /// The app was closed before that could be saved anywhere.
    excepted: bool,
    starts: [usize; 2],
    old_runs: usize,
    old_shown: usize,
    blocked_queries: usize,
    after_exception: (usize, usize),
    new_runs: usize,
    new_shown: usize,
    trace: Vec<String>,
    problems: Vec<String>,
}

impl World {
    /// Connected with the program A, or with Claude, and showing X.
    async fn connected(name: &str, id: ServiceId) -> Self {
        let pc = Pc::new(&format!("order-{name}-{}", id.key()));
        let settings = pc.root().join(r"roaming\tokusa\settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, r#"{"schemaVersion":1}"#).unwrap();
        let mut world = Self {
            id,
            core: None,
            pc,
            ahead: Arc::default(),
            settings,
            denied: None,
            held: None,
            ended: false,
            excepted: false,
            starts: [0; 2],
            old_runs: 0,
            old_shown: 0,
            blocked_queries: 0,
            after_exception: (0, 0),
            new_runs: 0,
            new_shown: 0,
            trace: Vec::new(),
            problems: Vec::new(),
        };
        world.start().await;
        if id.cli().is_some() {
            let a = world.program(true);
            world.install(&a, X);
            world.connect(Some(a)).await;
        } else {
            world.switch(true).await;
            world.input(X);
        }
        world.query(Trigger::Scheduled).await;
        world.note("켜기");
        world.check("starts connected and showing X", |w| {
            w.is_on() && w.values().contains(&X)
        });
        world
    }

    fn core(&self) -> &Core {
        self.core.as_ref().unwrap()
    }

    fn program(&self, old: bool) -> PathBuf {
        match (old, self.id.cli()) {
            (true, Some(CliKind::Codex)) => self.pc.root().join(r"bin\a\codex.exe"),
            (true, _) => self.pc.root().join(r"bin\a\agy.exe"),
            (false, Some(CliKind::Codex)) => self.pc.npm(),
            (false, _) => self.pc.agy(),
        }
    }

    fn install(&self, exe: &std::path::Path, used: f64) {
        self.pc.install(exe);
        let script = match self.id {
            ServiceId::Codex => {
                let window = json!({ "primary": weekly(used as i64), "secondary": null });
                let limits = answer(json!({ "rateLimitsByLimitId": { "codex": window } }));
                format!("{HELLO}{limits}until-closed\n")
            }
            _ => agy_answer(1.0 - used / 100.0),
        };
        fs::write(exe.with_file_name("script"), script).unwrap();
    }

    /// From now on, a search finds B.
    fn offer_new(&self) {
        if self.id.cli().is_some() {
            self.install(&self.program(false), Y);
        }
    }

    /// Claude Code has got an answer.
    fn input(&self, used: f64) {
        std::thread::sleep(Duration::from_millis(5));
        let limit = Limit {
            used_pct: used,
            resets_at_sec: now_ms() / 1000 + 3600,
        };
        self.limits().publish_if_newer(MinimalLimits {
            five_hour: Some(limit),
            seven_day: None,
            observed_at_ms: now_ms(),
        });
    }

    fn limits(&self) -> LimitsFile {
        LimitsFile::new(self.pc.root().join(r"local\tokusa"))
    }

    /// What is left of a connection on this PC.
    fn target(&self) -> PathBuf {
        self.pc.root().join(if self.id == ServiceId::Claude {
            r"local\tokusa\claude-limits.json"
        } else {
            r"local\tokusa\cli-paths.json"
        })
    }

    async fn start(&mut self) {
        let store = SettingsStore::load(Some(self.settings.clone()), absent());
        let places = self.pc.places();
        let ahead = self.ahead.clone();
        let aggregator = UsageAggregator::with(
            [
                Provider::Claude(self.limits()),
                Provider::Cli(CliKind::Codex, places.clone()),
                Provider::Cli(CliKind::Antigravity, places.clone()),
            ],
            move || now_ms() + ahead.load(Ordering::SeqCst),
        );
        self.core = Some(Core::new(store, aggregator, places, self.limits()));
        self.query(Trigger::Scheduled).await;
    }

    async fn restart(&mut self) {
        self.core = None;
        self.start().await;
        self.note("재시작");
    }

    /// Always as late as it takes for a CLI to be asked again, so that no wait hides anything.
    async fn query(&self, trigger: Trigger) {
        if self.id.cli().is_some() {
            let wait = if trigger == Trigger::Scheduled {
                301_000
            } else {
                66_000
            };
            self.ahead.fetch_add(wait, Ordering::SeqCst);
        }
        let core = self.core();
        shown::ask(core, trigger).await;
        let plan = core.prepare_query(trigger, ALL_SERVICES);
        core.aggregator.run(plan.permits).await;
        if trigger == Trigger::Scheduled {
            let plan = core.prepare_query(Trigger::Poll, CLAUDE_ONLY);
            core.aggregator.run(plan.permits).await;
        }
        core.settle();
    }

    async fn sync(&mut self) {
        self.query(Trigger::Manual).await;
        self.note("동기화");
    }

    async fn schedule(&mut self) {
        self.query(Trigger::Scheduled).await;
        self.note("예약");
    }

    async fn update(&self, patch: Value) {
        let no_run = |_: bool| panic!("the startup entry must not be touched");
        shown::show(self.core().update(&patch, no_run, absent));
        self.query(Trigger::SettingsChange).await;
    }

    /// Everything that a click on "connect" leads to.
    async fn connect(&self, picks: Option<PathBuf>) {
        let pick = picks.is_some();
        let _ = self
            .core()
            .connect_asking(self.id, pick, &User(picks), absent);
        self.query(Trigger::SettingsChange).await;
        // Only what refreshes itself could still be asked later without the user.
        if self.id.cli().is_some() && self.is_on() {
            self.update(json!({ "autoRefresh": { self.id.key(): true } }))
                .await;
        }
    }

    async fn switch(&self, on: bool) {
        if on {
            // A program that is not found is asked for, and here nobody picks one.
            self.connect(None).await;
        } else {
            self.update(json!({ "enabledServices": { self.id.key(): on } }))
                .await;
        }
    }

    async fn on(&mut self) {
        self.switch(true).await;
        self.note("켜기");
    }

    async fn off(&mut self) {
        self.ended = true;
        self.switch(false).await;
        self.note("끄기");
    }

    async fn change(&mut self) {
        let locked = !self.core().settings().bar_locked;
        self.update(json!({ "barLocked": locked })).await;
        self.note("설정 변경");
    }

    fn deny(&mut self, how: Denial) {
        self.denied = Some(how);
        match how {
            Denial::Rights => deny(self.settings.parent().unwrap(), "(WD)"),
            Denial::ReadOnly => self.set_read_only(true),
            Denial::RightsAtSaving => {
                let folder = self.settings.parent().unwrap().to_path_buf();
                let lose = move || deny(&folder, "(WD)");
                BEFORE_WRITE.set(Some((self.settings.clone(), Box::new(lose))));
            }
        }
    }

    fn allow(&mut self) {
        BEFORE_WRITE.set(None);
        match self.denied.take() {
            Some(Denial::Rights | Denial::RightsAtSaving) => {
                allow_again(self.settings.parent().unwrap())
            }
            Some(Denial::ReadOnly) => self.set_read_only(false),
            None => (),
        }
    }

    fn set_read_only(&self, on: bool) {
        let mut permissions = fs::metadata(&self.settings).unwrap().permissions();
        permissions.set_readonly(on);
        fs::set_permissions(&self.settings, permissions).unwrap();
    }

    /// Another program has the file open. It can neither be replaced nor removed.
    fn hold(&mut self, path: &std::path::Path) {
        // Whether it is still there is not the point of any row.
        if !path.exists() {
            fs::write(path, "{}").unwrap();
        }
        let mut open = fs::OpenOptions::new();
        self.held = Some(open.read(true).share_mode(1).open(path).unwrap());
    }

    fn is_on(&self) -> bool {
        self.core().settings().enabled_services.flags()[self.id as usize]
    }

    fn saved(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.settings).unwrap()).unwrap()
    }

    fn saved_on(&self) -> bool {
        self.saved()["enabledServices"][self.id.key()] == json!(true)
    }

    fn setup(&self) -> Value {
        self.saved()["cliSetup"][self.id.key()].clone()
    }

    fn warnings(&self) -> Vec<String> {
        let codes = json!(self.core().state().1.runtime.save_warning);
        serde_json::from_value(codes).unwrap()
    }

    fn warns(&self, code: &str) -> bool {
        self.warnings().iter().any(|warning| warning == code)
    }

    fn card(&self) -> Value {
        json!(self.core().state().0)["services"][self.id.key()].clone()
    }

    /// The numbers on screen.
    fn values(&self) -> Vec<f64> {
        let card = self.card();
        let used = |window: &str| card[window]["usedPercent"].as_f64();
        ["fiveHour", "weekly"]
            .into_iter()
            .filter_map(used)
            .map(f64::round)
            .collect()
    }

    fn note(&mut self, step: &str) {
        let count = |old| {
            let file = self.program(old).with_file_name("starts");
            fs::read_to_string(file).unwrap_or_default().len()
        };
        let starts = if self.id.cli().is_some() {
            [count(true), count(false)]
        } else {
            [0; 2]
        };
        let [old, new] = [0, 1].map(|i| starts[i] - self.starts[i]);
        self.starts = starts;
        let values = self.values();
        let shows_old = usize::from(values.contains(&X) || values.contains(&Z));
        if self.excepted {
            self.after_exception.0 += old;
            self.after_exception.1 += shows_old;
        } else if self.ended {
            self.old_runs += old;
            self.old_shown += shows_old;
        }
        if self.denied.is_some() {
            // Claude starts nothing. A number that is new on screen is what a query leads to.
            let shown = usize::from(values.contains(&Z));
            self.blocked_queries += old + new + shown;
        }
        self.new_runs += new;
        self.new_shown += usize::from(values.contains(&Y));
        let state = if self.is_on() { "켜짐" } else { "꺼짐" };
        let warnings = self.warnings().join("+");
        self.trace.push(format!("{step}({state}, {warnings})"));
    }

    fn check(&mut self, what: &str, holds: impl Fn(&Self) -> bool) {
        if !holds(self) {
            let last = self.trace.last().cloned().unwrap_or_default();
            let (values, error) = (self.values(), &self.card()["errorCode"]);
            self.problems
                .push(format!("{what} [{last}, shows {values:?}, error {error}]"));
        }
    }

    /// The new connection runs B, or shows Y once there was new input.
    async fn check_new(&mut self) {
        self.check("connected anew", |w| w.is_on() && w.saved_on());
        if self.id == ServiceId::Claude {
            self.check("nothing on screen before new input", |w| {
                w.values().is_empty()
            });
            self.input(Y);
        }
        self.schedule().await;
        self.check("shows Y", |w| w.values() == [Y]);
    }

    /// Off, saved as off, and still so after a restart.
    async fn check_off(&mut self) {
        self.check("off and saved", |w| !w.is_on() && !w.saved_on());
        self.check("nothing says it is unsaved", |w| {
            !w.warns("switchSessionOnly")
        });
        self.restart().await;
        self.sync().await;
        self.check("off after the restart", |w| !w.is_on() && !w.saved_on());
        self.check("no card", |w| w.card().is_null());
    }

    fn finish(mut self, row: u8, how: &str) -> Vec<String> {
        self.check("the old program never ran again", |w| w.old_runs == 0);
        self.check("the old numbers never came back", |w| w.old_shown == 0);
        self.check("nothing was asked while nothing could be saved", |w| {
            w.blocked_queries == 0
        });
        let name = format!("{row} {} {how}", self.id.key());
        if let Some(file) = std::env::var_os("TOKUSA_ORDER_TABLE") {
            let runs = |n: usize| match self.id {
                ServiceId::Claude => "해당 없음".to_string(),
                _ => n.to_string(),
            };
            let exception = if self.excepted {
                let (a, x) = self.after_exception;
                format!("예외 재시작 뒤 A 실행 {}, X 표시 {x}", runs(a))
            } else {
                "—".into()
            };
            let line = format!(
                "| {row} | {} | {how} | {} | {} | {} | {} | {} | {exception} | {} | {} |\n",
                self.id.key(),
                runs(self.old_runs),
                self.old_shown,
                self.blocked_queries,
                runs(self.new_runs),
                self.new_shown,
                self.trace.join(" → "),
                if self.problems.is_empty() {
                    "통과".into()
                } else {
                    format!("실패: {}", self.problems.join("; "))
                },
            );
            let mut open = fs::OpenOptions::new();
            let mut table = open.create(true).append(true).open(file).unwrap();
            table.write_all(line.as_bytes()).unwrap();
        }
        let problems = std::mem::take(&mut self.problems);
        problems.iter().map(|p| format!("{name}: {p}")).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.held = None;
        self.allow();
    }
}

async fn all_orders(id: ServiceId) {
    let mut problems = Vec::new();
    let is_cli = id.cli().is_some();
    let denials = [Denial::Rights, Denial::ReadOnly, Denial::RightsAtSaving];

    // 1: saved, restarted, connected again. Something of A may still be there.
    for remains in [false, true] {
        let mut w = World::connected(&format!("1-{remains}"), id).await;
        let left = fs::read(w.target()).unwrap();
        w.off().await;
        w.check_off().await;
        w.offer_new();
        if remains {
            fs::write(w.target(), left).unwrap();
        }
        w.on().await;
        w.check_new().await;
        problems.extend(w.finish(
            1,
            if remains {
                "옛 자료 있음"
            } else {
                "옛 자료 없음"
            },
        ));
    }

    for how in denials {
        // 2: connected again as soon as saving is possible.
        let mut w = World::connected(&format!("2-{how:?}"), id).await;
        w.deny(how);
        if how != Denial::RightsAtSaving {
            // Still connected, but nothing may be asked any longer.
            if !is_cli {
                w.input(Z);
            }
            w.sync().await;
            w.schedule().await;
        }
        w.off().await;
        w.check("says it is unsaved", |w| w.warns("switchSessionOnly"));
        w.sync().await;
        w.schedule().await;
        w.check("still off and unsaved", |w| {
            !w.is_on() && w.saved_on() && w.warns("switchSessionOnly")
        });
        w.allow();
        w.offer_new();
        let seen = Rc::default();
        watch(&w.settings, Rc::clone(&seen));
        w.on().await;
        BEFORE_WRITE.set(None);
        w.check("never saved as off on the way", |w| {
            let is_on = |raw: &Vec<u8>| {
                let saved: Value = serde_json::from_slice(raw).unwrap();
                saved["enabledServices"][w.id.key()] == json!(true)
            };
            let seen = seen.borrow();
            !seen.is_empty() && seen.iter().all(is_on)
        });
        w.check("nothing is unsaved any longer", |w| w.warnings().is_empty());
        w.check_new().await;
        w.restart().await;
        w.check("connected after the restart", |w| {
            w.is_on() && w.values() == [Y]
        });
        problems.extend(w.finish(2, &format!("{how:?}")));

        // 3: something else comes first.
        for sync in [false, true] {
            let mut w = World::connected(&format!("3-{how:?}-{sync}"), id).await;
            w.deny(how);
            w.off().await;
            w.allow();
            w.offer_new();
            if sync {
                w.sync().await;
            } else {
                w.change().await;
            }
            w.check_off().await;
            w.on().await;
            w.check_new().await;
            let first = if sync { "동기화" } else { "설정 변경" };
            problems.extend(w.finish(3, &format!("{how:?}, {first}")));
        }

        // 4: connecting again fails at each of its steps.
        let steps: &[&str] = if is_cli {
            &["탐색 실패 뒤 선택 취소", "위치 저장 실패", "연결 확정 실패"]
        } else {
            &["초기화 실패", "켜짐 저장 실패"]
        };
        for (i, step) in steps.iter().enumerate() {
            let mut w = World::connected(&format!("4-{how:?}-{i}"), id).await;
            w.deny(how);
            w.off().await;
            w.allow();
            let last = i + 1 == steps.len();
            if i > 0 {
                w.offer_new();
            }
            let held = if last { w.settings.clone() } else { w.target() };
            if i > 0 || !is_cli {
                w.hold(&held);
            }
            w.on().await;
            w.check("not connected", |w| !w.is_on());
            if i > 0 || !is_cli {
                w.check("says it failed", |w| w.warns("failed"));
            }
            if last {
                w.check("still says it is unsaved", |w| w.warns("switchSessionOnly"));
            }
            w.sync().await;
            w.held = None;
            w.off().await;
            w.check_off().await;
            problems.extend(w.finish(4, &format!("{how:?}, {step}")));
        }

        // 6: nothing can be connected while nothing can be saved.
        let mut w = World::connected(&format!("6-{how:?}"), id).await;
        w.off().await;
        w.offer_new();
        w.deny(how);
        w.on().await;
        w.check("not connected", |w| !w.is_on());
        w.restart().await;
        w.sync().await;
        w.allow();
        w.sync().await;
        w.check("having the right again connects nothing", |w| !w.is_on());
        w.on().await;
        w.check_new().await;
        problems.extend(w.finish(6, &format!("{how:?}")));

        // 8: the app ends before the end of the connection could be saved anywhere.
        let mut w = World::connected(&format!("8-{how:?}"), id).await;
        let before = fs::read(&w.settings).unwrap();
        w.deny(how);
        w.off().await;
        for step in 0..3 {
            w.check("says so until the app ends", |w| {
                !w.is_on() && w.warns("switchSessionOnly")
            });
            match step {
                0 => w.sync().await,
                1 => w.schedule().await,
                _ => w.change().await,
            }
        }
        w.check("says so until the app ends", |w| {
            !w.is_on() && w.warns("switchSessionOnly")
        });
        w.check("nothing on disk says it is off", |w| {
            let folder = fs::read_dir(w.settings.parent().unwrap()).unwrap();
            fs::read(&w.settings).unwrap() == before && folder.count() == 1
        });
        w.core = None;
        w.allow();
        w.excepted = true;
        w.restart().await;
        problems.extend(w.finish(8, &format!("{how:?}")));
    }

    // 5: what is left of the old connection cannot be removed.
    let mut w = World::connected("5", id).await;
    w.hold(&w.target());
    w.off().await;
    w.check("saved as off", |w| !w.is_on() && !w.saved_on());
    w.offer_new();
    w.on().await;
    let remains = if is_cli {
        "cliChoiceRemains"
    } else {
        "claudeFileRemains"
    };
    w.check("not connected, and says why", |w| {
        !w.is_on() && w.warns("failed") && w.warns(remains)
    });
    w.held = None;
    w.restart().await;
    w.check("only cleaned up", |w| {
        !w.is_on() && !w.target().exists() && w.warnings().is_empty()
    });
    problems.extend(w.finish(5, "정리 대상 잠금"));

    // 7: damaged settings are replaced by connecting.
    for works in [true, false] {
        let mut w = World::connected(&format!("7-{works}"), id).await;
        fs::write(&w.settings, "{").unwrap();
        w.ended = true;
        w.restart().await;
        if !works && !is_cli {
            w.hold(&w.target());
        }
        w.on().await;
        w.check("asks for a sync", |w| {
            w.saved()["resumeRequired"] == json!(true)
        });
        if is_cli {
            w.check("will search", |w| w.is_on() && w.setup() == "discoverOnce");
        } else {
            w.check("only connected if its file began anew", |w| {
                (w.is_on(), w.saved_on()) == (works, works)
                    && w.warns("failed") != works
                    && w.warns(remains) != works
            });
        }
        w.held = None;
        w.restart().await;
        w.schedule().await;
        w.check("nothing starts by itself", |w| {
            w.new_runs == 0 && w.values().is_empty()
        });
        if works {
            w.offer_new();
        }
        w.sync().await;
        if works {
            w.check_new().await;
        } else if is_cli {
            w.check("waits for the user", |w| {
                w.setup() == "chooseRequired" && w.card()["errorCode"] == "missingCli"
            });
        } else {
            w.check("does not resume what failed", |w| {
                !w.is_on() && w.card().is_null()
            });
        }
        let how = match (works, is_cli) {
            (true, true) => "B 발견",
            (false, true) => "미발견",
            (true, false) => "초기화 성공",
            (false, false) => "초기화 실패",
        };
        problems.extend(w.finish(7, how));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[tokio::test]
async fn every_order_holds_for_claude() {
    all_orders(ServiceId::Claude).await;
}

#[tokio::test]
async fn every_order_holds_for_codex() {
    all_orders(ServiceId::Codex).await;
}

#[tokio::test]
async fn every_order_holds_for_antigravity() {
    all_orders(ServiceId::Antigravity).await;
}
