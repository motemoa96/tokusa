//! Orders nobody has thought of. A seed gives a list of steps: the user, the schedule, other
//! programs and Windows all interfere with three services at once. Beside the app runs a second,
//! much simpler account of what it may do, and every query and every step is held against it.
//!
//! The usual run is short. `TOKUSA_RANDOM_RUNS` makes it longer, `TOKUSA_RANDOM_FROM` leaves out
//! the orders before that one, so that several processes can share a long run,
//! `TOKUSA_RANDOM_SEED` starts elsewhere, `TOKUSA_RANDOM_ONLY` repeats one order, `TOKUSA_RANDOM_SKIP` passes over some kinds
//! of failures (separated by commas) to see what comes after them, and `TOKUSA_RANDOM_REPORT`
//! names a file for the counts and failures. Only the installed programs and the answers to
//! dialogs are made up.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde_json::{json, Value};
use tokusa_lib::claude_limits::{now_ms, Limit, LimitsFile, MinimalLimits};

use self::app::{ask, poll};
use crate::cli_paths::CliKind;
use crate::models::{Observation, ServiceId, SyncPhase, UsageWindow, WindowKind, TWO_CLIS};
use crate::providers::process_tests::Pc;
use crate::providers::{read_claude, Provider, Trigger, UsageAggregator};
use crate::settings::tests::BEFORE_WRITE;
use crate::settings::{SettingsError, SettingsStore};
use crate::state::{shown, Change, Core, Dialogs};
use crate::tray_icon::tests::tooltip;
use crate::win32::RunEntry;

const MINUTE: i64 = 60_000;
const START: &str = r#"{"schemaVersion":1}"#;
const DAMAGED: &str = "{damaged";
const NEWER: &str = r#"{"schemaVersion":2,"enabledServices":{"claude":true}}"#;

/// The same calls as in `main.rs`.
mod app {
    use super::*;
    use crate::state::{ALL_SERVICES, CLAUDE_ONLY};

    /// At the start, right after a connection, on schedule and for a sync.
    pub async fn ask(core: &Core, trigger: Trigger) {
        shown::ask(core, trigger).await;
        let plan = core.prepare_query(trigger, ALL_SERVICES);
        core.aggregator.run(plan.permits).await;
        core.settle();
    }

    /// Every five seconds.
    pub async fn poll(core: &Core) {
        let plan = core.prepare_query(Trigger::Poll, CLAUDE_ONLY);
        core.aggregator.run(plan.permits).await;
        core.settle();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Settings,
    Locations,
    Numbers,
}

/// What the user does with the questions of a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// Lets it search, and picks another program if nothing is found.
    Search,
    /// Points at a program at once.
    Pick,
    /// Closes the file dialog without a choice.
    Cancel,
    /// Picks something that is no program.
    Wrong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    On(ServiceId, Answer),
    /// The same, with a query while the dialog is open.
    OnMeanwhile(ServiceId, Answer),
    Off(ServiceId),
    /// For a CLI that waits for a location after damaged settings.
    Locate(CliKind, Answer),
    Sync,
    Scheduled,
    Poll,
    Change,
    Restart,
    /// Another program has the file open: it can be read, but not replaced.
    Hold(Item),
    /// Not even read.
    HoldFully,
    Release(Item),
    Deny(Item),
    /// The right is lost at the very moment of the next save.
    DenyAtSaving,
    Allow(Item),
    Newer,
    Damage,
    Remove,
    /// The last usable bytes come back.
    Restore,
    /// The bytes from when the most services were on come back.
    RestoreOn,
    /// Another usable file: something unrelated is different.
    Outside,
    OutsideOff(ServiceId),
    OutsideOn(ServiceId),
    Clock(i64),
    Input,
    Offer(CliKind, bool),
}

struct Random(u64);

impl Random {
    /// SplitMix64.
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

/// Order number `n` of `seed`. Depends on nothing else.
fn order(seed: u64, n: u64) -> Vec<Op> {
    use Item::*;
    let mut r = Random(seed ^ n.wrapping_mul(0xd6e8_feb8_6659_fd93));
    let mut ops = Vec::new();
    // Most orders begin with more than one connection.
    for id in ServiceId::ALL {
        if r.below(4) > 0 {
            ops.push(Op::On(id, r.pick(&[Answer::Pick, Answer::Search])));
        }
    }
    ops.push(Op::Input);
    ops.push(Op::Poll);
    let steps = 6 + r.below(17);
    for _ in 0..steps {
        let id = r.pick(&ServiceId::ALL);
        let kind = r.pick(&TWO_CLIS);
        let item = r.pick(&[Settings, Settings, Settings, Locations, Numbers]);
        let answers = [
            Answer::Search,
            Answer::Search,
            Answer::Pick,
            Answer::Pick,
            Answer::Cancel,
            Answer::Wrong,
        ];
        ops.push(match r.below(100) {
            0..=8 => Op::On(id, r.pick(&answers)),
            9..=11 => Op::OnMeanwhile(id, r.pick(&answers)),
            12..=23 => Op::Off(id),
            24..=26 => Op::Locate(kind, r.pick(&answers)),
            27..=33 => Op::Sync,
            34..=37 => Op::Scheduled,
            38..=45 => Op::Poll,
            46..=47 => Op::Change,
            48..=51 => Op::Restart,
            52..=56 => Op::Hold(item),
            57 => Op::HoldFully,
            58..=62 => Op::Release(item),
            63..=65 => Op::Deny(item),
            66..=68 => Op::DenyAtSaving,
            69..=74 => Op::Allow(item),
            75..=76 => Op::Newer,
            77..=79 => Op::Damage,
            80 => Op::Remove,
            81..=84 => Op::Restore,
            85..=87 => Op::RestoreOn,
            88 => Op::Outside,
            89 => Op::OutsideOff(id),
            90 => Op::OutsideOn(id),
            91..=93 => Op::Clock(r.pick(&[-90, -5, -1, 1, 7, 90])),
            94..=97 => Op::Input,
            _ => Op::Offer(kind, r.below(2) == 0),
        });
    }
    ops
}

/// The settings file as anybody could find it.
enum Disk {
    Usable(Value),
    Missing,
    Damaged,
    Newer,
    Unreadable,
}

fn disk(path: &Path) -> Disk {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Disk::Missing,
        Err(_) => return Disk::Unreadable,
    };
    match serde_json::from_slice::<Value>(&raw) {
        Err(_) => Disk::Damaged,
        Ok(value) if value["schemaVersion"] != json!(1) => Disk::Newer,
        Ok(value) => Disk::Usable(value),
    }
}

fn is_read_only(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.permissions().readonly())
}

fn set_read_only(path: &Path, on: bool) {
    if let Ok(meta) = fs::metadata(path) {
        let mut permissions = meta.permissions();
        permissions.set_readonly(on);
        fs::set_permissions(path, permissions).unwrap();
    }
}

fn on_disk(value: &Value, id: ServiceId) -> bool {
    value["enabledServices"][id.key()] == json!(true)
}

fn stage_on_disk(value: &Value, id: ServiceId) -> Option<String> {
    value["cliSetup"][id.key()].as_str().map(str::to_string)
}

/// What one service may do, told only by what was done and what is on disk.
#[derive(Clone, Default)]
struct Account {
    /// None until usable settings were there once.
    connected: Option<bool>,
    /// Ended in this run, and not connected anew by the user since.
    ended: bool,
    /// Ended, but the last usable settings do not say so.
    unsaved: bool,
    /// The step of a recovery that waits for a location.
    stage: Option<String>,
    /// That step was made in this run. Only then does it have to match the file.
    own_stage: bool,
    /// The program of this connection.
    place: Option<PathBuf>,
    /// The one before, if the user has only moved a connection that was never ended.
    moved_from: Option<PathBuf>,
}

struct Book {
    settings: PathBuf,
    accounts: [Account; 3],
    /// The numbers that belong to the present connection of Claude.
    numbers: HashSet<u64>,
    all_numbers: HashSet<u64>,
    /// Another program lets the settings be read but not replaced.
    busy: bool,
    trigger: Option<Trigger>,
    problems: Vec<String>,
    queries: usize,
    polls: usize,
}

impl Book {
    fn problem(&mut self, what: impl Into<String>) {
        self.problems.push(what.into());
    }

    /// The app reads the settings now.
    fn read(&mut self, places: impl Fn(ServiceId) -> Option<PathBuf>) {
        let Disk::Usable(value) = disk(&self.settings) else {
            return;
        };
        for id in ServiceId::ALL {
            let (on, stage) = (on_disk(&value, id), stage_on_disk(&value, id));
            let account = &mut self.accounts[id as usize];
            if account.own_stage {
                if on && stage == account.stage {
                    account.unsaved = false;
                    continue;
                }
                (account.own_stage, account.stage) = (false, None);
            }
            if account.ended {
                account.unsaved = on;
                account.connected = Some(false);
                continue;
            }
            match account.connected {
                None => {
                    account.connected = Some(on);
                    if on {
                        account.stage = stage;
                        account.place = places(id);
                        if id == ServiceId::Claude {
                            self.numbers = self.all_numbers.clone();
                        }
                    }
                }
                Some(true) if !on => {
                    (account.ended, account.connected) = (true, Some(false));
                    account.stage = None;
                }
                Some(false) if on => {
                    // Not by the user of the app: nothing from before belongs to it.
                    account.connected = Some(true);
                    (account.place, account.stage) = (None, stage);
                    if id == ServiceId::Claude {
                        self.numbers.clear();
                    }
                }
                Some(true) => account.stage = stage.or(account.stage.take()),
                _ => {}
            }
        }
    }

    fn end(&mut self, id: ServiceId) {
        self.accounts[id as usize] = Account {
            connected: Some(false),
            ended: true,
            unsaved: true,
            ..Account::default()
        };
    }

    fn confirm(&mut self, id: ServiceId, place: Option<PathBuf>) {
        let before = std::mem::take(&mut self.accounts[id as usize]);
        let was_on = before.connected == Some(true) && !before.ended;
        self.accounts[id as usize] = Account {
            connected: Some(true),
            place,
            moved_from: before.place.filter(|_| was_on),
            ..Account::default()
        };
        if id == ServiceId::Claude {
            self.numbers.clear();
        }
    }

    /// Right before a program would start, or the numbers of Claude would be read.
    fn query(&mut self, id: ServiceId, place: Option<&Path>, found: &Path) {
        if id == ServiceId::Claude {
            self.polls += 1;
        } else {
            self.queries += 1;
        }
        let name = id.key();
        let now = disk(&self.settings);
        let Disk::Usable(value) = &now else {
            let state = match now {
                Disk::Missing => "missing",
                Disk::Damaged => "damaged",
                Disk::Newer => "newer",
                _ => "unreadable",
            };
            return self.problem(format!("blocked-query: {name} asked, settings {state}"));
        };
        if is_read_only(&self.settings) {
            return self.problem(format!("blocked-query: {name} asked, settings read-only"));
        }
        for other in ServiceId::ALL {
            let account = &self.accounts[other as usize];
            let ended = account.ended && !account.own_stage;
            if ended && on_disk(value, other) && !self.busy {
                let other = other.key();
                self.problem(format!(
                    "unsaved-at-query: {name} asked before {other} was saved as off"
                ));
            }
        }
        let account = &self.accounts[id as usize];
        if account.stage.is_some() {
            // Only a sync settles it, and only with what it has just found and saved.
            let settled = self.trigger == Some(Trigger::Manual)
                && on_disk(value, id)
                && stage_on_disk(value, id).is_none()
                && place == Some(found);
            if !settled {
                self.problem(format!("old-run: {name} asked before its location was set"));
            }
        } else if account.ended {
            self.problem(format!("old-run: {name} asked after it was ended"));
        } else if id != ServiceId::Claude && place != account.place.as_deref() {
            self.problem(format!("old-run: {name} asked with another location"));
        }
    }
}

struct World {
    pc: Arc<Pc>,
    core: Option<Core>,
    book: Arc<Mutex<Book>>,
    ahead: Arc<AtomicI64>,
    held: BTreeMap<u8, fs::File>,
    usable: Vec<u8>,
    most_on: (usize, Vec<u8>),
    next_number: u64,
    next_program: usize,
    counts: BTreeMap<&'static str, usize>,
}

/// Programs to pick, installed once for all orders of one thread.
const PROGRAMS: usize = 5;

fn program(pc: &Pc, kind: CliKind, i: usize) -> PathBuf {
    pc.root().join(format!(r"bin\{i}\{}", kind.exe_name()))
}

fn found_program(pc: &Pc, kind: CliKind) -> PathBuf {
    match kind {
        CliKind::Codex => pc.npm(),
        CliKind::Antigravity => pc.agy(),
        CliKind::Claude => pc.claude(),
    }
}

/// Every program gives a number of its own.
fn number_of(pc: &Pc, kind: CliKind, place: &Path) -> u64 {
    let base = 20 * kind as u64 - 10;
    let picked = (0..PROGRAMS).find(|&i| program(pc, kind, i) == place);
    picked.map_or(base + 9, |i| base + i as u64)
}

fn install_programs(pc: &Pc) {
    for kind in TWO_CLIS {
        for i in 0..PROGRAMS {
            pc.install(&program(pc, kind, i));
        }
        pc.install(&found_program(pc, kind));
    }
}

fn absent() -> Result<RunEntry, SettingsError> {
    Ok(RunEntry::Absent)
}

struct User<'a> {
    world: &'a World,
    answer: Answer,
    picks: PathBuf,
    meanwhile: bool,
    /// Whether a question was shown at all.
    asked: Cell<bool>,
}

impl User<'_> {
    fn interfere(&self) {
        if !self.meanwhile {
            return;
        }
        // Another thread of the app goes on while the dialog is open.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread();
                let runtime = { runtime }.enable_all().build().unwrap();
                self.world.ahead.fetch_add(20 * MINUTE, Ordering::SeqCst);
                self.world.book.lock().unwrap().trigger = Some(Trigger::Scheduled);
                runtime.block_on(ask(self.world.core(), Trigger::Scheduled));
                runtime.block_on(poll(self.world.core()));
            });
        });
    }
}

impl Dialogs for User<'_> {
    fn agrees_to_replace(&self) -> bool {
        self.asked.set(true);
        self.answer != Answer::Cancel
    }
    fn pick(&self, _: CliKind, _: bool) -> Option<PathBuf> {
        self.asked.set(true);
        self.interfere();
        match self.answer {
            Answer::Search | Answer::Pick => Some(self.picks.clone()),
            Answer::Cancel => None,
            Answer::Wrong => Some(self.world.settings()),
        }
    }
    fn show(&self, change: Change) {
        shown::show(change);
    }
}

impl World {
    fn new(pc: Arc<Pc>) -> Self {
        for file in [r"roaming\tokusa", r"local\tokusa"] {
            let _ = fs::remove_dir_all(pc.root().join(file));
        }
        let settings = pc.root().join(r"roaming\tokusa\settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, START).unwrap();
        for kind in TWO_CLIS {
            offer(&pc, kind, true);
        }
        Self {
            core: None,
            book: Arc::new(Mutex::new(Book {
                settings,
                accounts: Default::default(),
                numbers: HashSet::new(),
                all_numbers: HashSet::new(),
                busy: false,
                trigger: None,
                problems: Vec::new(),
                queries: 0,
                polls: 0,
            })),
            pc,
            ahead: Arc::default(),
            held: BTreeMap::new(),
            usable: START.into(),
            most_on: (0, START.into()),
            next_number: 50,
            next_program: 0,
            counts: BTreeMap::new(),
        }
    }

    fn core(&self) -> &Core {
        self.core.as_ref().unwrap()
    }

    fn settings(&self) -> PathBuf {
        self.pc.root().join(r"roaming\tokusa\settings.json")
    }

    fn path(&self, item: Item) -> PathBuf {
        self.pc.root().join(match item {
            Item::Settings => r"roaming\tokusa\settings.json",
            Item::Locations => r"local\tokusa\cli-paths.json",
            Item::Numbers => r"local\tokusa\claude-limits.json",
        })
    }

    fn limits(&self) -> LimitsFile {
        LimitsFile::new(self.pc.root().join(r"local\tokusa"))
    }

    fn now(&self) -> i64 {
        now_ms() + self.ahead.load(Ordering::SeqCst)
    }

    /// What the file of locations says for one service.
    fn saved_place(pc: &Pc, id: ServiceId) -> Option<PathBuf> {
        let raw = fs::read(pc.root().join(r"local\tokusa\cli-paths.json")).ok()?;
        let file: Value = serde_json::from_slice(&raw).ok()?;
        match file[id.key()]["absolutePath"].as_str() {
            Some(path) => Some(PathBuf::from(path)),
            None => {
                file[id.key()]["locationId"].as_str()?;
                Some(found_program(pc, id.cli()?))
            }
        }
    }

    /// The app is about to read the settings, or has just done so.
    fn read(&self) {
        let pc = self.pc.clone();
        let mut book = self.book.lock().unwrap();
        book.busy = self.held.contains_key(&(Item::Settings as u8));
        book.read(|id| Self::saved_place(&pc, id));
    }

    async fn start(&mut self) {
        self.core = None;
        {
            let mut book = self.book.lock().unwrap();
            let missing = matches!(disk(&book.settings), Disk::Missing);
            let first = missing.then_some(false);
            book.accounts = [0; 3].map(|_| Account {
                connected: first,
                ..Account::default()
            });
        }
        self.read();
        let store = SettingsStore::load(Some(self.settings()), absent());
        let places = self.pc.places();
        let cli = |kind: CliKind| {
            let (pc, book, places) = (self.pc.clone(), self.book.clone(), places.clone());
            Provider::Watched(Box::new(move |now_ms, _| {
                let place = places.would_run(kind)?;
                let found = found_program(&pc, kind);
                let id = ServiceId::from(kind);
                book.lock().unwrap().query(id, Some(&place), &found);
                let window = UsageWindow {
                    used_percent: number_of(&pc, kind, &place) as f64,
                    reset_at_ms: Some(now_ms + 300 * MINUTE),
                    group: None,
                };
                Observation::new(&[(WindowKind::Weekly, window)], Some(now_ms), now_ms)
            }))
        };
        let (file, book) = (self.limits(), self.book.clone());
        let claude = Provider::Watched(Box::new(move |now_ms, _| {
            let none = Path::new("");
            book.lock().unwrap().query(ServiceId::Claude, None, none);
            read_claude(&file, now_ms)
        }));
        let ahead = self.ahead.clone();
        let aggregator = UsageAggregator::with(
            [claude, cli(CliKind::Codex), cli(CliKind::Antigravity)],
            move || now_ms() + ahead.load(Ordering::SeqCst),
        );
        self.core = Some(Core::new(store, aggregator, places, self.limits()));
        self.ask(Trigger::Scheduled).await;
    }

    async fn ask(&self, trigger: Trigger) {
        self.read();
        self.book.lock().unwrap().trigger = Some(trigger);
        ask(self.core(), trigger).await;
        self.settle_stages(trigger == Trigger::Manual);
        self.read();
    }

    async fn poll(&self) {
        self.read();
        self.book.lock().unwrap().trigger = Some(Trigger::Scheduled);
        poll(self.core()).await;
        self.read();
    }

    /// A sync or a choice may have moved a recovery on. The file tells how far.
    fn settle_stages(&self, may_move: bool) {
        let mut book = self.book.lock().unwrap();
        let Disk::Usable(value) = disk(&book.settings) else {
            return;
        };
        for kind in TWO_CLIS {
            let id = ServiceId::from(kind);
            if !may_move || book.accounts[id as usize].stage.is_none() || !on_disk(&value, id) {
                continue;
            }
            match stage_on_disk(&value, id) {
                None => book.confirm(id, Self::saved_place(&self.pc, id)),
                stage => book.accounts[id as usize].stage = stage,
            }
        }
    }

    fn is_on(&self, id: ServiceId) -> bool {
        self.core().settings().enabled_services.flags()[id as usize]
    }

    /// Whether there was something to click on.
    async fn connect(&mut self, id: ServiceId, answer: Answer, meanwhile: bool) -> bool {
        if self.is_on(id) {
            return false;
        }
        self.read();
        let recovers = matches!(disk(&self.settings()), Disk::Damaged);
        self.next_program += 1;
        let i = self.next_program % PROGRAMS;
        let picks = id.cli().map(|kind| program(&self.pc, kind, i));
        let result = {
            let user = User {
                world: self,
                answer,
                picks: picks.unwrap_or_default(),
                meanwhile,
                asked: Cell::default(),
            };
            let pick = answer != Answer::Search;
            self.core().connect_asking(id, pick, &user, absent)
        };
        let works = result.is_ok();
        if works {
            *self.counts.entry("connected").or_default() += 1;
        }
        if works && recovers && id != ServiceId::Claude {
            let mut book = self.book.lock().unwrap();
            let account = &mut book.accounts[id as usize];
            (account.ended, account.own_stage) = (true, true);
            account.stage = Some("discoverOnce".into());
        } else if works {
            let place = Self::saved_place(&self.pc, id);
            self.book.lock().unwrap().confirm(id, place);
            if id == ServiceId::Claude {
                let file = fs::read(self.path(Item::Numbers)).unwrap_or_default();
                if file != b"{}" {
                    let what = "not-empty: a new connection of claude kept the old file";
                    self.book.lock().unwrap().problem(what);
                }
            }
        }
        // It may turn out that it was on all the time, because the settings can be read again.
        self.read();
        let ended = self.book.lock().unwrap().accounts[id as usize].ended;
        if works != self.is_on(id) && (works || ended) {
            let what = format!("result: connecting {} said {works}", id.key());
            self.book.lock().unwrap().problem(what);
        }
        if works {
            self.read();
            self.after_step("right after connecting", true);
            self.ask(Trigger::SettingsChange).await;
            if id != ServiceId::Claude {
                // Only what refreshes itself could still be asked later without the user.
                self.update(json!({ "autoRefresh": { id.key(): true } }))
                    .await;
            }
        }
        true
    }

    async fn locate(&mut self, kind: CliKind, answer: Answer) -> bool {
        let id = ServiceId::from(kind);
        let waits = self.core().state().1.runtime.cli_setup.get(kind).is_some();
        if !waits || !self.is_on(id) {
            return false;
        }
        self.read();
        self.next_program += 1;
        let user = User {
            world: self,
            answer,
            picks: program(&self.pc, kind, self.next_program % PROGRAMS),
            meanwhile: false,
            asked: Cell::default(),
        };
        let result = self.core().relocate_asking(kind, true, &user, absent);
        let place = Self::saved_place(&self.pc, id);
        {
            let mut book = self.book.lock().unwrap();
            if result.is_ok() {
                book.confirm(id, place);
            } else if user.asked.get() && answer != Answer::Wrong {
                // Cancelled, or a proper choice could not be saved. Both end the recovery.
                book.end(id);
            }
        }
        self.read();
        self.after_step("right after choosing", true);
        self.ask(Trigger::SettingsChange).await;
        true
    }

    async fn update(&self, patch: Value) {
        self.read();
        let no_run = |_: bool| panic!("the startup entry must not be touched");
        shown::show(self.core().update(&patch, no_run, absent));
        self.read();
        self.ask(Trigger::SettingsChange).await;
    }

    /// Somebody else replaces the settings. Not possible while they are held.
    fn replace_settings(&mut self, bytes: Option<&[u8]>) {
        let path = self.settings();
        if self.held.contains_key(&(Item::Settings as u8)) || self.held.contains_key(&9) {
            return;
        }
        let read_only = is_read_only(&path);
        set_read_only(&path, false);
        match bytes {
            Some(bytes) => fs::write(&path, bytes).unwrap(),
            None => {
                let _ = fs::remove_file(&path);
            }
        }
        if bytes.is_some() {
            set_read_only(&path, read_only);
        }
    }

    fn edit_settings(&mut self, edit: impl FnOnce(&mut Value)) {
        if let Disk::Usable(mut value) = disk(&self.settings()) {
            edit(&mut value);
            let bytes = serde_json::to_vec(&value).unwrap();
            self.replace_settings(Some(&bytes));
        }
    }

    /// Whether the app has done something, so that it can be held to account.
    async fn step(&mut self, op: Op) -> bool {
        let settings = self.settings();
        if matches!(disk(&settings), Disk::Usable(_)) {
            self.usable = fs::read(&settings).unwrap();
        }
        match op {
            Op::On(id, answer) => return self.connect(id, answer, false).await,
            Op::OnMeanwhile(id, answer) => return self.connect(id, answer, true).await,
            Op::Off(id) => {
                self.read();
                self.book.lock().unwrap().end(id);
                self.update(json!({ "enabledServices": { id.key(): false } }))
                    .await;
            }
            Op::Locate(kind, answer) => return self.locate(kind, answer).await,
            Op::Sync => {
                self.ahead.fetch_add(2 * MINUTE, Ordering::SeqCst);
                self.ask(Trigger::Manual).await;
            }
            Op::Scheduled => {
                self.ahead.fetch_add(20 * MINUTE, Ordering::SeqCst);
                self.ask(Trigger::Scheduled).await;
            }
            Op::Poll => self.poll().await,
            Op::Change => {
                let locked = !self.core().settings().bar_locked;
                self.update(json!({ "barLocked": locked })).await;
            }
            Op::Restart => {
                let unsaved = self.book.lock().unwrap().accounts.iter().any(|a| a.unsaved);
                if unsaved {
                    *self.counts.entry("restarted-unsaved").or_default() += 1;
                }
                self.start().await;
            }
            Op::Hold(item) => {
                let mut open = fs::OpenOptions::new();
                let open = open.read(true).share_mode(1).open(self.path(item));
                if let (Ok(file), false) = (open, self.held.contains_key(&9)) {
                    self.held.insert(item as u8, file);
                }
                return false;
            }
            Op::HoldFully => {
                self.held.remove(&(Item::Settings as u8));
                let mut open = fs::OpenOptions::new();
                if let Ok(file) = open.read(true).share_mode(0).open(&settings) {
                    self.held.insert(9, file);
                }
                return false;
            }
            Op::Release(item) => {
                self.held.remove(&(item as u8));
                if item == Item::Settings {
                    self.held.remove(&9);
                }
                return false;
            }
            Op::Deny(item) => {
                set_read_only(&self.path(item), true);
                return false;
            }
            Op::DenyAtSaving => {
                let path = settings.clone();
                let lose = move || set_read_only(&path, true);
                BEFORE_WRITE.set(Some((settings, Box::new(lose))));
                return false;
            }
            Op::Allow(item) => {
                BEFORE_WRITE.set(None);
                set_read_only(&self.path(item), false);
                return false;
            }
            Op::Newer => self.replace_settings(Some(NEWER.as_bytes())),
            Op::Damage => self.replace_settings(Some(DAMAGED.as_bytes())),
            Op::Remove => self.replace_settings(None),
            Op::Restore => {
                let bytes = self.usable.clone();
                self.replace_settings(Some(&bytes));
            }
            Op::RestoreOn => {
                let bytes = self.most_on.1.clone();
                self.replace_settings(Some(&bytes));
            }
            Op::Outside => self.edit_settings(|value| {
                value["barCompact"] = json!(value["barCompact"] != json!(true));
            }),
            Op::OutsideOff(id) => self.edit_settings(|value| {
                value["enabledServices"][id.key()] = json!(false);
            }),
            Op::OutsideOn(id) => self.edit_settings(|value| {
                value["enabledServices"][id.key()] = json!(true);
            }),
            Op::Clock(minutes) => {
                self.ahead.fetch_add(minutes * MINUTE, Ordering::SeqCst);
            }
            Op::Input => self.input(),
            Op::Offer(kind, on) => offer(&self.pc, kind, on),
        }
        !matches!(
            op,
            Op::Newer
                | Op::Damage
                | Op::Remove
                | Op::Restore
                | Op::RestoreOn
                | Op::Outside
                | Op::OutsideOff(_)
                | Op::OutsideOn(_)
                | Op::Clock(_)
                | Op::Input
                | Op::Offer(..)
        )
    }

    /// Claude Code has got an answer.
    fn input(&mut self) {
        // The next answer always comes later than the last one.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let number = self.next_number;
        self.next_number = 50 + (number - 49) % 50;
        let now = self.now();
        let limit = Limit {
            used_pct: number as f64,
            resets_at_sec: now / 1000 + 5 * 3600,
        };
        let limits = MinimalLimits {
            five_hour: Some(limit),
            seven_day: None,
            observed_at_ms: now,
        };
        self.limits().publish_at(limits, || now);
        let mut book = self.book.lock().unwrap();
        book.numbers.insert(number);
        book.all_numbers.insert(number);
    }

    /// The numbers on screen, for each service.
    fn numbers(&self) -> [Vec<u64>; 3] {
        let snapshot = json!(self.core().state().0);
        ServiceId::ALL.map(|id| {
            let card = &snapshot["services"][id.key()];
            ["fiveHour", "weekly"]
                .into_iter()
                .filter_map(|window| card[window]["usedPercent"].as_f64())
                .map(|used| used.round() as u64)
                .collect()
        })
    }

    /// What must hold whenever the app has done something. `saves` if it has looked at the
    /// settings and could have saved them.
    fn after_step(&mut self, step: &str, saves: bool) {
        let numbers = self.numbers();
        let (snapshot, view) = self.core().state();
        let shown = tooltip(&snapshot, &view, self.now());
        let warnings = json!(view.runtime.save_warning);
        let warns = warnings
            .as_array()
            .unwrap()
            .iter()
            .filter(|code| **code == json!("switchSessionOnly"))
            .count();
        let on = view.settings.enabled_services.flags();
        let busy = !self.held.is_empty()
            && (self.held.contains_key(&(Item::Settings as u8)) || self.held.contains_key(&9));
        let settings = self.settings();
        let now = disk(&settings);
        let mut book = self.book.lock().unwrap();
        let mut found = Vec::new();
        let unsaved = book.accounts.iter().filter(|a| a.unsaved).count();
        for id in ServiceId::ALL {
            let (name, account) = (id.key(), &book.accounts[id as usize]);
            let numbers = &numbers[id as usize];
            if account.ended && !account.own_stage && on[id as usize] {
                found.push(format!("on: {name} is on although it was ended"));
            }
            let allowed = |number: &u64| match id.cli() {
                None => book.numbers.contains(number) && !account.ended,
                Some(kind) => {
                    let mut places = [&account.place, &account.moved_from].into_iter().flatten();
                    places.any(|place| number_of(&self.pc, kind, place) == *number)
                }
            };
            if let Some(old) = numbers.iter().find(|number| !allowed(number)) {
                let told = if shown.contains(&format!("{old}%")) {
                    " and in the tooltip"
                } else {
                    ""
                };
                found.push(format!("old-number: {name} shows {old}%{told}"));
            }
            if let Disk::Usable(value) = &now {
                let could = saves && !busy && !is_read_only(&settings);
                if could && account.ended && !account.own_stage && on_disk(value, id) {
                    found.push(format!("unsaved: {name} is still on in the settings"));
                }
            }
        }
        if (warns == 1) != (unsaved > 0) {
            found.push(format!(
                "warning: {unsaved} unsaved, but {warns} warnings in {warnings}"
            ));
        }
        if unsaved > 1 {
            *self.counts.entry("several-unsaved").or_default() += 1;
        }
        if on.iter().filter(|on| **on).count() > 1 {
            *self.counts.entry("several-on").or_default() += 1;
        }
        for what in found {
            book.problem(format!("{what} [{step}]"));
        }
    }

    async fn run(&mut self, ops: &[Op]) -> Option<(usize, String)> {
        self.start().await;
        for (i, &op) in ops.iter().enumerate() {
            let before = fs::read(self.settings()).ok();
            let acted = self.step(op).await;
            if acted {
                self.read();
                self.joined_or_not();
                self.after_step("after the step", true);
                self.unchanged(op, before);
            }
            if let Disk::Usable(value) = disk(&self.settings()) {
                let on = ServiceId::ALL.iter().filter(|&&id| on_disk(&value, id));
                let on = on.count();
                if on >= self.most_on.0 && value.get("cliSetup").is_none() {
                    self.most_on = (on, fs::read(self.settings()).unwrap());
                }
            }
            if let Some(problem) = self.first_problem() {
                return Some((i, problem));
            }
        }
        self.finish().await;
        let problem = self.first_problem();
        problem.map(|problem| (ops.len(), problem))
    }

    fn first_problem(&self) -> Option<String> {
        let mut book = self.book.lock().unwrap();
        let skip = std::env::var("TOKUSA_RANDOM_SKIP").unwrap_or_default();
        let counts = |what: &&String| !skip.split(',').any(|s| what.split(':').next() == Some(s));
        let first = book.problems.iter().find(counts).cloned();
        book.problems.clear();
        first
    }

    /// Connected by another program: the app ends that if it cannot begin without what was there.
    fn joined_or_not(&self) {
        let on = self.core().settings().enabled_services.flags();
        let usable = matches!(disk(&self.settings()), Disk::Usable(_));
        let mut book = self.book.lock().unwrap();
        for id in ServiceId::ALL {
            let account = &mut book.accounts[id as usize];
            let joined = account.connected == Some(true) && account.place.is_none();
            if usable && joined && !account.ended && !on[id as usize] {
                (account.ended, account.unsaved) = (true, true);
                account.connected = Some(false);
            }
        }
        drop(book);
        self.read();
    }

    /// What the app may never do to the file by itself.
    fn unchanged(&mut self, op: Op, before: Option<Vec<u8>>) {
        let after = fs::read(self.settings()).ok();
        let by_user = matches!(
            op,
            Op::On(..) | Op::OnMeanwhile(..) | Op::Off(_) | Op::Change | Op::Locate(..)
        );
        let unreadable = self.held.contains_key(&9);
        let problem = match &before {
            None if after.is_some() && !by_user && !unreadable => "made: the missing settings",
            Some(raw) if raw == NEWER.as_bytes() && after != before => "lost: newer settings",
            Some(raw) if raw == DAMAGED.as_bytes() && after != before && !by_user => {
                "replaced: damaged settings"
            }
            _ => return,
        };
        self.book.lock().unwrap().problem(problem);
    }

    /// Everything is possible again. What was ended stays so, and a new connection works.
    async fn finish(&mut self) {
        self.release_all();
        for kind in TWO_CLIS {
            offer(&self.pc, kind, true);
        }
        if !matches!(disk(&self.settings()), Disk::Usable(_)) {
            let bytes = self.usable.clone();
            self.replace_settings(Some(&bytes));
        }
        self.ahead.fetch_add(3 * 1440 * MINUTE, Ordering::SeqCst);
        self.poll().await;
        self.joined_or_not();
        self.after_step("everything possible again", true);
        for id in ServiceId::ALL {
            self.step(Op::Off(id)).await;
            self.after_step("ended at the end", true);
        }
        for id in ServiceId::ALL {
            self.ahead.fetch_add(120 * MINUTE, Ordering::SeqCst);
            self.step(Op::On(id, Answer::Pick)).await;
            self.after_step("connected at the end", true);
        }
        self.step(Op::Sync).await;
        self.step(Op::Input).await;
        for again in [false, true] {
            if again {
                self.start().await;
            }
            self.poll().await;
            self.after_step("used at the end", true);
            let numbers = self.numbers();
            if numbers.iter().any(Vec::is_empty) {
                let what = format!("dead: after everything, the screen shows {numbers:?}");
                self.book.lock().unwrap().problem(what);
            }
        }
    }

    fn release_all(&mut self) {
        BEFORE_WRITE.set(None);
        self.held.clear();
        for item in [Item::Settings, Item::Locations, Item::Numbers] {
            set_read_only(&self.path(item), false);
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Whether a search finds a program.
fn offer(pc: &Pc, kind: CliKind, on: bool) {
    let exe = found_program(pc, kind);
    let away = exe.with_extension("away");
    let (from, to) = if on { (&away, &exe) } else { (&exe, &away) };
    if from.exists() {
        fs::rename(from, to).unwrap();
    }
}

struct Outcome {
    failure: Option<(usize, String)>,
    counts: BTreeMap<&'static str, usize>,
}

fn run(pc: &Arc<Pc>, ops: &[Op]) -> Outcome {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut world = World::new(pc.clone());
    let failure = runtime.block_on(world.run(ops));
    let mut counts = std::mem::take(&mut world.counts);
    let book = world.book.lock().unwrap();
    counts.insert("cli-queries", book.queries);
    counts.insert("claude-reads", book.polls);
    drop(book);
    Outcome { failure, counts }
}

/// The kind of a failure: what was wrong, and in which step it came out.
fn sort(ops: &[Op], (at, problem): &(usize, String)) -> String {
    let what = problem.split(':').next().unwrap_or(problem);
    let step = ops.get(*at).map_or("end".into(), |op| format!("{op:?}"));
    format!("{what} in {}", step.split('(').next().unwrap_or(&step))
}

/// Leaves out every step that is not needed for the same kind of failure.
fn shorten(pc: &Arc<Pc>, ops: &[Op], kind: &str) -> Vec<Op> {
    let mut ops = ops.to_vec();
    let mut i = ops.len();
    while i > 0 {
        i -= 1;
        let mut fewer = ops.clone();
        fewer.remove(i);
        let failure = run(pc, &fewer).failure;
        if failure.is_some_and(|again| sort(&fewer, &again) == kind) {
            ops = fewer;
        }
    }
    ops
}

fn setting(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// Orders that have failed once, as short as they can be.
fn known() -> Vec<(&'static str, Vec<Op>)> {
    use Item::*;
    use ServiceId::*;
    let mut orders = Vec::new();
    for id in ServiceId::ALL {
        for bad in [Op::Newer, Op::Damage, Op::Remove] {
            orders.push((
                "fifth review, 1",
                vec![
                    Op::On(id, Answer::Pick),
                    Op::Input,
                    Op::Poll,
                    Op::Hold(if id == Claude { Numbers } else { Locations }),
                    Op::DenyAtSaving,
                    Op::Off(id),
                    Op::Allow(Settings),
                    bad,
                    Op::Scheduled,
                    Op::Restore,
                    Op::Sync,
                    Op::Release(Numbers),
                    Op::Release(Locations),
                    Op::Restart,
                ],
            ));
        }
    }
    for back in [0, -1, -5, -90] {
        orders.push((
            "fifth review, 2",
            vec![
                Op::On(Claude, Answer::Pick),
                Op::Input,
                Op::Clock(back),
                Op::Hold(Numbers),
                Op::Off(Claude),
                Op::On(Claude, Answer::Pick),
                Op::Release(Numbers),
                Op::Clock(-back + 1),
                Op::Poll,
                Op::Restart,
            ],
        ));
    }
    for id in [Codex, Antigravity] {
        orders.push((
            "fifth review, 3",
            vec![
                Op::On(Claude, Answer::Pick),
                Op::On(id, Answer::Pick),
                Op::Hold(Locations),
                Op::DenyAtSaving,
                Op::Off(id),
                Op::Allow(Settings),
                Op::Input,
                Op::Poll,
                Op::Release(Locations),
                Op::Restart,
            ],
        ));
    }
    // Found by order 2432 of the usual seed.
    for id in [Codex, Antigravity] {
        orders.push((
            "a connection that failed, and another program",
            vec![
                Op::DenyAtSaving,
                Op::On(id, Answer::Pick),
                Op::OutsideOn(id),
                Op::Sync,
            ],
        ));
    }
    // Found by order 9893 of seed 7. Here the second account was wrong: tokusa has to end this.
    for id in [Codex, Antigravity] {
        let kind = id.cli().unwrap();
        for answer in [Answer::Pick, Answer::Cancel] {
            orders.push((
                "a recovery that cannot be completed",
                vec![
                    Op::Damage,
                    Op::On(id, Answer::Search),
                    Op::Hold(Settings),
                    Op::Locate(kind, answer),
                    Op::Release(Settings),
                    Op::Sync,
                ],
            ));
        }
    }
    orders
}

#[test]
fn random_orders_keep_every_rule() {
    let seed = setting("TOKUSA_RANDOM_SEED").unwrap_or(20_261_225);
    let runs = setting("TOKUSA_RANDOM_RUNS").unwrap_or(120);
    let from = setting("TOKUSA_RANDOM_FROM").unwrap_or(0);
    let only = setting("TOKUSA_RANDOM_ONLY");
    let report = std::env::var_os("TOKUSA_RANDOM_REPORT");
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let threads = if only.is_some() { 1 } else { threads.min(12) };
    let next = AtomicUsize::new(0);
    let known = if only.is_some() { Vec::new() } else { known() };
    let numbers: Vec<u64> = only.map_or_else(|| (from..from + runs).collect(), |n| vec![n]);
    // Name, steps, step of the failure, problem, its kind, shortest order.
    type Failure = (String, Vec<Op>, usize, String, String, Vec<Op>);
    let failures: Mutex<Vec<Failure>> = Mutex::default();
    let counts: Mutex<BTreeMap<String, usize>> = Mutex::default();
    let distinct: Mutex<HashSet<String>> = Mutex::default();
    std::thread::scope(|scope| {
        for thread in 0..threads {
            let (next, known, numbers) = (&next, &known, &numbers);
            let (failures, counts, distinct) = (&failures, &counts, &distinct);
            scope.spawn(move || {
                let pc = Arc::new(Pc::new(&format!("random-{thread}")));
                install_programs(&pc);
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let (name, ops) = if let Some((name, ops)) = known.get(i) {
                        (format!("known order {i} ({name})"), ops.clone())
                    } else if let Some(&n) = numbers.get(i - known.len()) {
                        (format!("seed {seed}, order {n}"), order(seed, n))
                    } else {
                        break;
                    };
                    let outcome = run(&pc, &ops);
                    distinct.lock().unwrap().insert(format!("{ops:?}"));
                    {
                        let mut counts = counts.lock().unwrap();
                        for op in &ops {
                            let op = format!("{op:?}");
                            let op = op.split('(').next().unwrap();
                            *counts.entry(format!("step {op}")).or_default() += 1;
                        }
                        for (what, n) in outcome.counts {
                            *counts.entry(format!("seen {what}")).or_default() += n;
                        }
                    }
                    if let Some(failure) = outcome.failure {
                        let kind = sort(&ops, &failure);
                        let mut seen = failures.lock().unwrap();
                        // The first of each kind is enough to work with.
                        let same = seen.iter().filter(|f| f.4 == kind);
                        let short = if same.count() < 3 {
                            drop(seen);
                            let short = shorten(&pc, &ops, &kind);
                            seen = failures.lock().unwrap();
                            short
                        } else {
                            Vec::new()
                        };
                        let (at, problem) = failure;
                        seen.push((name, ops, at, problem, kind, short));
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    let mut text = format!(
        "seed {seed}, from {from}, {} random orders and {} known ones, {} different in all, {} failed\n",
        numbers.len(),
        known.len(),
        distinct.into_inner().unwrap().len(),
        failures.len()
    );
    let mut sorts: BTreeMap<&str, usize> = BTreeMap::new();
    for failure in &failures {
        *sorts.entry(&failure.4).or_default() += 1;
    }
    let _ = writeln!(text, "failures by kind: {sorts:?}");
    for (what, n) in counts.into_inner().unwrap() {
        let _ = writeln!(text, "{what}: {n}");
    }
    for (name, ops, at, problem, _, short) in &failures {
        let _ = writeln!(text, "\n{name}: step {at}: {problem}\n  order: {ops:?}");
        if !short.is_empty() {
            let _ = writeln!(text, "  shortest: {short:?}");
        }
    }
    if let Some(file) = report {
        fs::write(file, &text).unwrap();
    }
    let first: String = text.lines().take(60).collect::<Vec<_>>().join("\n");
    assert!(failures.is_empty(), "{first}");
}

// --- When each CLI is asked ---

/// The schedule against a second account of it. The user turns the automatic refresh on and off,
/// chooses intervals, connects again and syncs, while requests fail, programs come and go or are
/// replaced, and Windows does not let them run. The account is the rule itself: it says of every
/// second whether a CLI has to run or must not. Besides that, every run needs something of its own
/// that has allowed it: that this service was connected, a sync, or its schedule. The account writes
/// that down by itself, and the made-up program what it was told. Both must say the same of each run.
///
/// Whatever a request leads to is done in steps, and between two of them nothing is locked. Every one
/// of these gaps has a name here (`Gap`), at which something else can be done. `TOKUSA_GAP_ONE_OF=1`
/// tries all of them with everything else, which takes most of an hour; the usual run takes one of
/// every 61. `TOKUSA_GAP_TABLE` names a file for the results.
///
/// A `Bundle` is about things that come close together: some chains of events, of which only the order
/// within each chain is given. It tries every order of them that there can be, which takes hours for
/// all bundles; the usual run takes one of every 1499.
mod schedule {
    use super::*;
    use std::cell::Cell;
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::time::Duration;

    use tokio::sync::Semaphore;

    use crate::cli_paths::CliKind::{Antigravity, Claude, Codex};
    use crate::models::FetchError;
    use crate::providers::process_tests::for_another_machine;
    use crate::providers::{all_gone, pause, ServiceRun as Run, PAUSE};
    use crate::state::{QueryPermit, ServiceSet, ALL_SERVICES, NO_SERVICE};
    use tokusa_lib::settings_file::ClaudeSource;

    const NOW: i64 = 1_893_456_000_000;
    const SECOND: i64 = 1000;
    const REST: i64 = 65 * SECOND;
    const STEPS: [i64; 5] = [5, 10, 20, 40, 60];
    const INTERVALS: [i64; 4] = [90, 180, 300, 600];
    const SETTINGS: &str = r#"{"schemaVersion":1,"claudeSource":"cli"}"#;
    /// What the app saves.
    const SAVED: [&str; 2] = [
        r"roaming\tokusa\settings.json",
        r"local\tokusa\cli-paths.json",
    ];

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Reply {
        Fine,
        /// Unavailable, or no answer in time.
        Fails,
        Late,
        /// It was made but could not be let go in time, so that nothing has run.
        Stuck,
        /// An unexpected program was started.
        Child,
        /// Something unexpected was there as soon as the program was made, so that it never runs.
        Early,
        /// The answer was fine. Only when everything had ended, it turned out that something unexpected
        /// had been there.
        Unseen,
        /// Not signed in.
        Login,
        /// Something turned up while it ran.
        Blocked,
        /// With and without saying for how long.
        Limit,
        LimitFor(i64),
    }

    /// What is where a program should be.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum File {
        #[default]
        Good,
        /// It looks fine, but Windows does not start it.
        Refused,
        /// For another processor.
        Wrong,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Do {
        Auto(CliKind, bool),
        /// In seconds.
        Every(CliKind, i64),
        On(CliKind),
        /// Right after that its program is away, until it is replaced.
        OnAway(CliKind),
        Off(CliKind),
        Relocate(CliKind),
        /// The user points at the program, or closes that dialog.
        Pick(CliKind),
        /// Another one, which stays as it is.
        PickOther(CliKind),
        Cancel(CliKind),
        Sync,
        /// What the next requests lead to.
        Next(CliKind, Reply),
        /// Whether the program is there.
        Program(CliKind, bool),
        /// Another file is there now.
        Replace(CliKind, File),
        /// Whether something is in the folder in which all of them run.
        Folder(bool),
        Wait(i64),
        /// The same in milliseconds, and nothing is looked at meanwhile.
        Pass(i64),
        Restart,
        /// Only as the first one: the app starts, and all of them have been connected before.
        Connected,
        /// Something else is saved.
        Other,
        /// The other source of Claude, or back.
        Source(ClaudeSource),
        /// A request, and something else in a gap of what it leads to for this CLI.
        During(Request, CliKind, Gap, Meanwhile),
        /// The time passes, and then the app looks at the schedule as it does every second.
        Look(i64),
        /// What it does every five seconds.
        Check,
        /// Whether something is in the work folder, and nobody looks.
        Litter(bool),
        /// An unexpected program is seen beside the one that runs.
        Alarm(CliKind),
        /// The same change, but it is saved so slowly that the request is over before that. Another
        /// place takes it back at once, and everything else counts only when it is saved.
        Slowly(&'static Do),
        /// The same in several gaps, the first one first.
        Through(Request, CliKind, &'static [(Gap, Do)]),
    }

    /// What is done in which gaps, the first one first.
    type Gaps = Vec<(Gap, Vec<Do>)>;

    impl Do {
        /// If this is about gaps.
        fn gaps(self) -> Option<(Request, CliKind, Gaps)> {
            match self {
                Self::During(request, kind, gap, other) => {
                    Some((request, kind, vec![(gap, other.steps(kind))]))
                }
                Self::Through(request, kind, all) => {
                    let mut gaps = Gaps::new();
                    for &(gap, step) in all {
                        match gaps.last_mut().filter(|(last, _)| *last == gap) {
                            Some((_, steps)) => steps.push(step),
                            None => gaps.push((gap, vec![step])),
                        }
                    }
                    Some((request, kind, gaps))
                }
                _ => None,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Request {
        Connect,
        Sync,
        /// Its schedule comes within so many seconds.
        Schedule(i64),
    }

    /// From the decision to ask until everybody knows the answer: the places where nothing is locked.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum Gap {
        /// The new connection is saved. Its change has not been shown yet.
        Confirmed,
        /// Shown, and handed over to whoever asks.
        Shown,
        /// The screens are told that it begins.
        Told,
        /// The program has not been looked for yet.
        Handed,
        /// It was found and checked.
        Checked,
        /// Windows is making the program, which nobody can take back.
        Making,
        /// It is there and does not run.
        Made,
        /// It was checked once more. Next, it is let go.
        Ready,
        Running,
        /// It is over with it, and Windows is ending it. Until that is done, it is still there.
        Reaping,
        /// Everything of it has ended, but the app has not looked at the answer.
        Answered,
        /// The answer comes while the other change is being saved.
        Saving,
        /// The app has the answer, and the settings do not know what it means for them.
        Noted,
        /// They do.
        Settled,
    }

    const GAPS: [Gap; 14] = [
        Gap::Confirmed,
        Gap::Shown,
        Gap::Told,
        Gap::Handed,
        Gap::Checked,
        Gap::Making,
        Gap::Made,
        Gap::Ready,
        Gap::Running,
        Gap::Reaping,
        Gap::Answered,
        Gap::Saving,
        Gap::Noted,
        Gap::Settled,
    ];

    /// What else can be done, to the same CLI if it is about one.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Meanwhile {
        /// A millisecond.
        Moment,
        /// More than a minute.
        Minute,
        Relocate,
        Pick,
        Cancel,
        /// Something is in the work folder, and the app finds it.
        Block,
        /// And then it is gone again.
        BlockAndFree,
        /// Nobody but the run itself can find that.
        Litter,
        Off,
        Again,
        /// Only for Claude.
        Switch,
        SwitchAndBack,
        AutoOn,
        AutoOff,
        AutoAgain,
        Shorter,
        Longer,
        Sync,
        Other,
        /// Another program than the one it was decided for.
        PickOther,
        /// Each of these takes the request back, and then the user wants another one. A program that
        /// was made for the first must be gone before that.
        RelocateSync,
        PickOtherSync,
        BlockAndFreeSync,
        AgainSync,
        /// Only for Claude.
        SwitchSync,
        AutoOffSync,
    }

    const MEANWHILE: [Meanwhile; 26] = [
        Meanwhile::Moment,
        Meanwhile::Minute,
        Meanwhile::Relocate,
        Meanwhile::Pick,
        Meanwhile::Cancel,
        Meanwhile::Block,
        Meanwhile::BlockAndFree,
        Meanwhile::Litter,
        Meanwhile::Off,
        Meanwhile::Again,
        Meanwhile::Switch,
        Meanwhile::SwitchAndBack,
        Meanwhile::AutoOn,
        Meanwhile::AutoOff,
        Meanwhile::AutoAgain,
        Meanwhile::Shorter,
        Meanwhile::Longer,
        Meanwhile::Sync,
        Meanwhile::Other,
        Meanwhile::PickOther,
        Meanwhile::RelocateSync,
        Meanwhile::PickOtherSync,
        Meanwhile::BlockAndFreeSync,
        Meanwhile::AgainSync,
        Meanwhile::SwitchSync,
        Meanwhile::AutoOffSync,
    ];

    impl Meanwhile {
        fn steps(self, kind: CliKind) -> Vec<Do> {
            match self {
                Self::Moment => vec![Do::Pass(1)],
                Self::Minute => vec![Do::Pass(REST)],
                Self::Relocate => vec![Do::Relocate(kind)],
                Self::Pick => vec![Do::Pick(kind)],
                Self::Cancel => vec![Do::Cancel(kind)],
                Self::Block => vec![Do::Folder(true), Do::Cancel(kind)],
                Self::BlockAndFree => {
                    vec![Do::Folder(true), Do::Cancel(kind), Do::Folder(false)]
                }
                Self::Litter => vec![Do::Folder(true)],
                Self::Off => vec![Do::Off(kind)],
                Self::Again => vec![Do::Off(kind), Do::On(kind)],
                Self::Switch => vec![Do::Source(ClaudeSource::Statusline)],
                Self::SwitchAndBack => vec![
                    Do::Source(ClaudeSource::Statusline),
                    Do::Source(ClaudeSource::Cli),
                ],
                Self::AutoOn => vec![Do::Auto(kind, true)],
                Self::AutoOff => vec![Do::Auto(kind, false)],
                Self::AutoAgain => vec![Do::Auto(kind, false), Do::Auto(kind, true)],
                Self::Shorter => vec![Do::Every(kind, 90)],
                Self::Longer => vec![Do::Every(kind, 600)],
                Self::Sync => vec![Do::Sync],
                Self::Other => vec![Do::Other],
                Self::PickOther => vec![Do::PickOther(kind)],
                Self::RelocateSync => Self::Relocate.then_sync(kind),
                Self::PickOtherSync => Self::PickOther.then_sync(kind),
                Self::BlockAndFreeSync => Self::BlockAndFree.then_sync(kind),
                Self::AgainSync => Self::Again.then_sync(kind),
                Self::SwitchSync => {
                    let mut steps = Self::SwitchAndBack.steps(kind);
                    steps.extend([Do::On(kind), Do::Pass(1150), Do::Sync]);
                    steps
                }
                Self::AutoOffSync => Self::AutoOff.then_sync(kind),
            }
        }

        /// A little later the user asks.
        fn then_sync(self, kind: CliKind) -> Vec<Do> {
            let mut steps = self.steps(kind);
            steps.extend([Do::Pass(1150), Do::Sync]);
            steps
        }
    }

    /// Why a request was made. The only three reasons there are.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Reason {
        Connected,
        Sync,
        Schedule,
    }

    /// One run: which CLI, when, why, in which life of the app, and of which connection. The number of
    /// the step in which it was made comes last.
    type Ran = (CliKind, i64, Reason, (usize, u64), usize);

    /// How far a request is, as the account knows it.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    enum Stage {
        #[default]
        Idle,
        /// Decided, and nothing runs yet.
        Decided(Reason),
        /// Of the connection with this number.
        Runs(Reason, u64),
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Failure {
        Temporary,
        /// The first one, of the schedule and without an answer in time.
        Quick,
        Limited(Option<i64>),
    }

    /// All that is true of one CLI, in seconds and milliseconds of the test.
    #[derive(Clone, Copy, Debug, Default)]
    struct Truth {
        on: bool,
        auto: bool,
        interval: i64,
        /// Turned on, or on at the start, and not asked since.
        first: bool,
        /// When the last run of this connection ended, and the last one at all.
        from: Option<i64>,
        ended: Option<i64>,
        /// The step of the last failure, and when it was.
        failure: Option<(Failure, usize, i64)>,
        needs_user: bool,
        /// Why it cannot run, as far as the app can know.
        error: Option<&'static str>,
        /// The last thing known about it is that an unexpected program was there.
        is_unexpected: bool,
        /// The file that Windows has refused, by its number.
        refused: Option<usize>,
        stage: Stage,
        /// Something of the last request is still there, wanted or not. Nothing else begins then.
        going: bool,
        /// Its turn has not come, so that nothing of it is there yet.
        in_line: bool,
        /// Which connection this is, or was.
        connection: u64,
        /// By when all of it should have ended, and whether the app has seen that it has not.
        ends_by: i64,
        late: bool,
        /// It has been told of an unexpected program, which counts only once.
        odd: bool,
    }

    /// What the card says while something of a request is there: whether that takes too long, and
    /// whether there is an unexpected program. None if it is off.
    type Card = Option<(bool, bool)>;

    impl Truth {
        /// What it was decided for is no longer so. If nothing runs yet, nothing will.
        fn take_back(&mut self, now: i64) {
            if matches!(self.stage, Stage::Decided(_)) {
                (self.stage, self.going) = (Stage::Idle, !self.in_line);
                self.ends(now);
            }
        }
        /// Its end begins, if that has not been said before. What was never handed over has none.
        fn ends(&mut self, now: i64) {
            if self.ends_by != i64::MAX {
                self.ends_by = self.ends_by.min(now + 3 * SECOND);
            }
        }
        /// There is an unexpected program, which counts at once.
        fn warned(&mut self) {
            (self.auto, self.first, self.is_unexpected) = (false, false, true);
            self.error = None;
        }
        fn card(&self) -> Card {
            let is_unexpected = self.is_unexpected && self.error.is_none();
            self.on.then_some((self.late && self.going, is_unexpected))
        }
        /// The user has ended it, or chosen another source.
        fn end(&mut self, now: i64) {
            self.take_back(now);
            self.ends(now);
            self.connection += u64::from(self.on);
            (self.on, self.auto, self.first, self.from) = (false, false, false, None);
            (self.error, self.refused, self.is_unexpected) = (None, None, false);
        }
        fn limit_ends(&self) -> Option<i64> {
            match self.failure? {
                (Failure::Limited(Some(until)), ..) => Some(until),
                (Failure::Limited(None), step, at) => Some(at + STEPS[step] * MINUTE),
                _ => None,
            }
        }
        fn failure_ends(&self) -> Option<i64> {
            match self.failure? {
                (Failure::Temporary, step, at) => {
                    Some(at + (STEPS[step] * MINUTE).max(self.interval))
                }
                (Failure::Quick, _, at) => Some(at + 90 * SECOND),
                _ => self.limit_ends(),
            }
        }
        /// From when on the user can ask.
        fn free(&self) -> i64 {
            let rest = self.ended.map_or(0, |at| at + REST);
            rest.max(self.limit_ends().unwrap_or(0))
        }
        /// When it has to be asked by itself. None if something is in the way or it is off.
        fn due(&self) -> Option<i64> {
            if !self.on || !self.auto || self.needs_user || self.error.is_some() {
                return None;
            }
            let next = match self.failure {
                Some((Failure::Temporary | Failure::Quick, ..)) => self.failure_ends()?,
                _ if self.first => 0,
                _ => self.from? + self.interval,
            };
            Some(next.max(self.free()))
        }
        fn has_come(&self, now: i64) -> bool {
            self.due().is_some_and(|due| due <= now)
        }
        /// And nothing of it is there yet.
        fn is_due(&self, now: i64) -> bool {
            !self.going && self.has_come(now)
        }
        /// It could not be let go. Nobody has to rest after that, but it was a failure like others.
        fn failed_to_start(&mut self, at: i64, reason: Reason) {
            let ended = self.ended;
            self.asked(at, at, Reply::Fails, reason);
            self.ended = ended;
        }
        /// `begun` is when the program was given the time.
        fn asked(&mut self, begun: i64, at: i64, reply: Reply, reason: Reason) {
            (self.from, self.ended) = (Some(at), Some(at));
            self.is_unexpected = matches!(reply, Reply::Child | Reply::Early | Reply::Unseen);
            // Turned on after that was known.
            self.first &= self.is_unexpected;
            let next = |step: usize| (step + 1).min(STEPS.len() - 1);
            self.failure = match reply {
                Reply::Fails | Reply::Late => {
                    let (failure, step) = match (self.failure, reason) {
                        (Some((Failure::Temporary, step, _)), Reason::Schedule) => {
                            (Failure::Temporary, next(step))
                        }
                        (Some((Failure::Temporary, step, _)), _) => (Failure::Temporary, step),
                        (Some((Failure::Quick, ..)), _) => (Failure::Temporary, 0),
                        (_, Reason::Schedule) if reply == Reply::Late => (Failure::Quick, 0),
                        _ => (Failure::Temporary, 0),
                    };
                    Some((failure, step, at))
                }
                Reply::Limit | Reply::LimitFor(_) => {
                    let step = match self.failure {
                        Some((Failure::Limited(_), step, _)) => next(step),
                        _ => 0,
                    };
                    let until = match reply {
                        Reply::LimitFor(minutes) => Some(begun + minutes * MINUTE),
                        _ => None,
                    };
                    Some((Failure::Limited(until), step, at))
                }
                _ => None,
            };
            match reply {
                Reply::Fine => self.needs_user = false,
                Reply::Login => self.needs_user = true,
                Reply::Blocked => {
                    (self.needs_user, self.error) = (true, Some("environmentUnsupported"));
                }
                _ => {}
            }
        }
    }

    type Log = Arc<Mutex<Vec<Ran>>>;

    /// One gap in which a request is held up.
    struct Meet {
        gap: Gap,
        /// Tells that it is there, and waits for the other.
        here: Sender<()>,
        /// Whoever is told there of an unexpected program answers when all of that is done.
        go_on: Receiver<Sender<()>>,
        /// Closed as soon as the other is done.
        done: Arc<Semaphore>,
    }

    /// Holds a request up in some gaps, once in each, until something else is done.
    #[derive(Default)]
    struct Stop {
        kind: Mutex<Option<CliKind>>,
        /// Those that are still to come, in this order, and the last one that was reached.
        meets: Mutex<Vec<Meet>>,
        reached: Mutex<Option<Arc<Semaphore>>>,
        /// Tells the run that is held up of an unexpected program.
        alarm: Mutex<Option<Sender<Sender<()>>>>,
        /// Which CLIs are asked right now by the request that is meant.
        asked: Mutex<[bool; 3]>,
        /// How often the screens were told that something has begun or ended.
        told: AtomicUsize,
        /// That there is an unexpected program is saved as soon as it is told, and how often it was.
        is_warning: AtomicBool,
        warned: AtomicUsize,
        /// What the card has said in the gaps of this step.
        cards: Mutex<Vec<Card>>,
        /// How many of the gaps of all steps were never reached.
        missed: AtomicUsize,
        /// How many programs of each CLI are there, whether they run or not.
        made: Mutex<[usize; 3]>,
        /// The first thing that is wrong whatever the rules say about time.
        wrong: Mutex<Option<String>>,
        /// The requests whose program was made and could not be let go.
        stuck: Log,
    }

    /// Closes it also if the thread has panicked.
    struct Done(Arc<Semaphore>);
    impl Drop for Done {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    impl Stop {
        fn at(&self, kind: CliKind, gap: Gap) {
            self.at_or(kind, gap, &|| unreachable!("nothing runs"));
        }

        fn at_or(&self, kind: CliKind, gap: Gap, warn: &dyn Fn()) {
            if *self.kind.lock().unwrap() != Some(kind) {
                return;
            }
            let meet = {
                let mut meets = self.meets.lock().unwrap();
                let Some(i) = meets.iter().position(|meet| meet.gap == gap) else {
                    return;
                };
                // It has passed those before without coming there.
                self.missed.fetch_add(i, Ordering::SeqCst);
                let meet = meets.remove(i);
                meets.drain(..i);
                meet
            };
            *self.reached.lock().unwrap() = Some(meet.done);
            meet.here.send(()).unwrap();
            // Whoever is gone waits for nothing.
            while let Ok(done) = meet.go_on.recv_timeout(Duration::from_secs(60)) {
                warn();
                done.send(()).unwrap();
            }
        }
    }

    /// One program, from when it is made until nothing is left of it.
    struct Program<'a>(&'a Stop, CliKind);
    impl<'a> Program<'a> {
        fn make(stop: &'a Stop, kind: CliKind) -> Self {
            let mut made = stop.made.lock().unwrap();
            made[kind as usize] += 1;
            if made[kind as usize] > 1 {
                let mut wrong = stop.wrong.lock().unwrap();
                wrong.get_or_insert(format!("two: {} was there already", kind.key()));
            }
            Self(stop, kind)
        }
    }
    impl Drop for Program<'_> {
        fn drop(&mut self) {
            self.0.made.lock().unwrap()[self.1 as usize] -= 1;
        }
    }

    /// One app with its PC. `tick_first` if the schedule is looked at before the app has dealt with
    /// a change of the settings, and not after that.
    struct App {
        pc: Arc<Pc>,
        core: Arc<Core>,
        now: Arc<AtomicI64>,
        replies: Arc<Mutex<[Reply; 3]>>,
        log: Log,
        /// Whether Windows refuses the file that is there.
        refuses: Arc<Mutex<[bool; 3]>>,
        stop: Arc<Stop>,
        /// How often the app was started, and which step this is.
        life: Arc<AtomicUsize>,
        number: Arc<AtomicUsize>,
        tick_first: bool,
    }

    /// What the user picks, if anything.
    struct Choice<'a>(Option<PathBuf>, &'a Stop, CliKind);
    impl Dialogs for Choice<'_> {
        fn agrees_to_replace(&self) -> bool {
            true
        }
        fn pick(&self, _: CliKind, _: bool) -> Option<PathBuf> {
            self.0.clone()
        }
        fn show(&self, change: Change) {
            if change.after.uses_cli(self.2) && !change.before.uses_cli(self.2) {
                self.1.at(self.2, Gap::Confirmed);
            }
            shown::show(change);
        }
    }

    impl App {
        fn new(pc: Arc<Pc>, tick_first: bool, is_connected: bool) -> Self {
            if is_connected {
                Self::connect_all(&pc);
            }
            for folder in [r"roaming\tokusa", r"local\tokusa"] {
                let _ = fs::remove_dir_all(pc.root().join(folder));
            }
            let file = pc.root().join(r"roaming\tokusa\settings.json");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, SETTINGS).unwrap();
            if is_connected {
                fs::create_dir_all(pc.root().join(r"local\tokusa")).unwrap();
                for file in SAVED {
                    fs::copy(pc.root().join("connected").join(file), pc.root().join(file)).unwrap();
                }
            }
            for kind in CliKind::ALL {
                // Windows looks into every new file for long.
                let of =
                    |path: &Path| fs::metadata(path).and_then(|of| Ok((of.len(), of.modified()?)));
                let exe = found_program(&pc, kind);
                if of(&exe).ok() != of(&exe.with_extension("good")).ok() {
                    replace(&pc, kind, File::Good);
                }
            }
            let now = Arc::new(AtomicI64::new(0));
            let replies = Arc::new(Mutex::new([Reply::Fine; 3]));
            let (log, refuses, stop) = (Log::default(), Arc::default(), Arc::default());
            let (life, number) = (Arc::default(), Arc::default());
            let core = Self::start(&pc, &now, &replies, &log, &refuses, &stop, &life, &number);
            Self {
                pc,
                core,
                now,
                replies,
                log,
                refuses,
                stop,
                life,
                number,
                tick_first,
            }
        }

        /// Keeps what is saved then outside the folders of the app.
        fn connect_all(pc: &Arc<Pc>) {
            let kept = |file: &str| pc.root().join("connected").join(file);
            if SAVED.iter().all(|file| kept(file).exists()) {
                return;
            }
            let app = Self::new(pc.clone(), false, false);
            let runtime = tokio::runtime::Builder::new_current_thread();
            let runtime = { runtime }.enable_all().build().unwrap();
            for kind in CliKind::ALL {
                runtime.block_on(app.step(Do::On(kind)));
            }
            for file in SAVED {
                fs::create_dir_all(kept(file).parent().unwrap()).unwrap();
                fs::copy(pc.root().join(file), kept(file)).unwrap();
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn start(
            pc: &Arc<Pc>,
            now: &Arc<AtomicI64>,
            replies: &Arc<Mutex<[Reply; 3]>>,
            log: &Log,
            refuses: &Arc<Mutex<[bool; 3]>>,
            stop: &Arc<Stop>,
            life: &Arc<AtomicUsize>,
            number: &Arc<AtomicUsize>,
        ) -> Arc<Core> {
            let file = pc.root().join(r"roaming\tokusa\settings.json");
            let places = pc.places();
            // Known only when all of it is there.
            let core: Arc<OnceLock<Weak<Core>>> = Arc::default();
            let cli = |kind: CliKind| {
                let core = core.clone();
                let connection = move |id| {
                    let core = core.get().unwrap().upgrade();
                    core.map_or(u64::MAX, |core| core.aggregator.connection(id))
                };
                let (places, log) = (places.clone(), log.clone());
                let (now, replies) = (now.clone(), replies.clone());
                let (refuses, stop) = (refuses.clone(), stop.clone());
                let (life, number) = (life.clone(), number.clone());
                let of_run = move |run: &Run| {
                    let (trigger, generation) = run.basis.unwrap();
                    let reason = match trigger {
                        Trigger::Connected => Reason::Connected,
                        Trigger::Manual => Reason::Sync,
                        _ => Reason::Schedule,
                    };
                    let of = (life.load(Ordering::SeqCst), generation);
                    (reason, of, number.load(Ordering::SeqCst))
                };
                Provider::Staged(Arc::new(move |run, is_wanted| {
                    let now_ms = NOW + now.load(Ordering::SeqCst);
                    // Tells it at once, and comes back when that is saved.
                    let is_odd = Cell::new(false);
                    let warn = || {
                        let (_, generation) = run.basis.unwrap();
                        let counts = connection(ServiceId::from(kind)) == generation;
                        let counts = !is_odd.replace(true) && counts;
                        let before = stop.warned.load(Ordering::SeqCst);
                        stop.is_warning.store(true, Ordering::SeqCst);
                        run.warn();
                        // To save it can take long on a busy PC.
                        let until = std::time::Instant::now() + Duration::from_secs(60);
                        while counts && stop.warned.load(Ordering::SeqCst) == before {
                            assert!(std::time::Instant::now() < until, "nobody was told");
                            std::thread::yield_now();
                        }
                        stop.is_warning.store(false, Ordering::SeqCst);
                    };
                    let wanted = || is_wanted().then_some(()).ok_or(FetchError::Disabled);
                    let run_program = || {
                        stop.at(kind, Gap::Made);
                        wanted()?;
                        // Right before the start, the folder is looked at once more.
                        places.would_run(kind)?;
                        stop.at(kind, Gap::Ready);
                        wanted()?;
                        let (reason, of, number) = of_run(run);
                        let this = (kind, now.load(Ordering::SeqCst), reason, of, number);
                        let reply = replies.lock().unwrap()[kind as usize];
                        if reply == Reply::Early {
                            return Err(FetchError::UnexpectedChild);
                        }
                        if reply == Reply::Stuck {
                            stop.stuck.lock().unwrap().push(this);
                            return Err(FetchError::Unavailable);
                        }
                        if !run.start() {
                            return Err(FetchError::Disabled);
                        }
                        log.lock().unwrap().push(this);
                        stop.at_or(kind, Gap::Running, &warn);
                        let window = UsageWindow {
                            used_percent: 10.0,
                            reset_at_ms: Some(now_ms + 300 * MINUTE),
                            group: None,
                        };
                        // It could have been changed meanwhile.
                        match replies.lock().unwrap()[kind as usize] {
                            Reply::Stuck | Reply::Early => unreachable!("it runs"),
                            Reply::Fine | Reply::Unseen => Observation::new(
                                &[(WindowKind::Weekly, window)],
                                Some(now_ms),
                                now_ms,
                            ),
                            Reply::Fails => Err(FetchError::Unavailable),
                            Reply::Late => Err(FetchError::Timeout),
                            Reply::Child => Err(FetchError::UnexpectedChild),
                            Reply::Login => Err(FetchError::AuthRequired),
                            Reply::Blocked => Err(FetchError::EnvironmentUnsupported),
                            Reply::Limit => Err(FetchError::Limited { retry_at_ms: None }),
                            Reply::LimitFor(minutes) => Err(FetchError::Limited {
                                retry_at_ms: Some(now_ms + minutes * MINUTE),
                            }),
                        }
                    };
                    stop.at(kind, Gap::Handed);
                    places.would_run(kind)?;
                    stop.at(kind, Gap::Checked);
                    wanted()?;
                    stop.at(kind, Gap::Making);
                    if refuses.lock().unwrap()[kind as usize] {
                        return Err(places.refuse_start(kind, run.gate()));
                    }
                    let program = Program::make(&stop, kind);
                    let answer = run_program();
                    // Judged however far it has come and whether it is still wanted.
                    let reply = replies.lock().unwrap()[kind as usize];
                    let answer = match reply {
                        Reply::Early => Err(FetchError::UnexpectedChild),
                        _ => answer,
                    };
                    if answer == Err(FetchError::UnexpectedChild) {
                        warn();
                    }
                    run.ending().begins();
                    stop.at_or(kind, Gap::Reaping, &warn);
                    drop(program);
                    if reply == Reply::Unseen && run.gate().has_begun() {
                        warn();
                    }
                    let answer = match is_odd.get() {
                        true => Err(FetchError::UnexpectedChild),
                        false => answer,
                    };
                    stop.at(kind, Gap::Answered);
                    if answer != Err(FetchError::Unavailable) || run.gate().has_begun() {
                        stop.at(kind, Gap::Saving);
                    }
                    answer
                }))
            };
            let (clock, counter) = (now.clone(), now.clone());
            let limits = || LimitsFile::new(pc.root().join(r"local\tokusa"));
            let aggregator = UsageAggregator::with_claude_cli(
                [Provider::Claude(limits()), cli(Codex), cli(Antigravity)],
                cli(Claude),
                move || NOW + clock.load(Ordering::SeqCst),
                move || counter.load(Ordering::SeqCst),
            );
            let (stop, told) = (stop.clone(), core.clone());
            aggregator.on_change(move || {
                stop.told.fetch_add(1, Ordering::SeqCst);
                if stop.is_warning.load(Ordering::SeqCst) {
                    if let Some(core) = told.get().unwrap().upgrade() {
                        core.settle();
                    }
                    stop.warned.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                let asked = *stop.asked.lock().unwrap();
                for kind in CliKind::ALL
                    .into_iter()
                    .filter(|kind| asked[*kind as usize])
                {
                    stop.at(kind, Gap::Told);
                }
            });
            let store = SettingsStore::load(Some(file), absent());
            let made = Arc::new(Core::new(store, aggregator, places, limits()));
            core.set(Arc::downgrade(&made)).unwrap();
            made
        }

        async fn ask(&self, trigger: Trigger, targets: ServiceSet) {
            let plan = self.core.prepare_query(trigger, targets);
            self.run(plan.permits).await;
        }

        async fn run(&self, permits: Vec<QueryPermit>) {
            let mut asked = [false; 3];
            for permit in &permits {
                asked[permit.id() as usize] = true;
            }
            let all = |gap| {
                for kind in CliKind::ALL
                    .into_iter()
                    .filter(|kind| asked[*kind as usize])
                {
                    self.stop.at(kind, gap);
                }
            };
            all(Gap::Shown);
            *self.stop.asked.lock().unwrap() = asked;
            self.core.aggregator.run(permits).await;
            *self.stop.asked.lock().unwrap() = [false; 3];
            // The other one is done before this goes on, also if nobody has waited for the program. That
            // may have come to its gap only after this has looked.
            pause().await;
            all_gone().await;
            pause().await;
            all(Gap::Noted);
            self.core.settle();
            all(Gap::Settled);
        }

        /// Makes a request, and does something else while it is held up in each of these gaps.
        fn during(&self, request: Request, kind: CliKind, gaps: Gaps) {
            let mut others = Vec::new();
            for (gap, steps) in gaps {
                let ((here, there), (tells, go_on)) = (channel(), channel());
                let done = Arc::new(Semaphore::new(0));
                others.push((gap, steps, there, tells, Done(done.clone())));
                self.stop.meets.lock().unwrap().push(Meet {
                    gap,
                    here,
                    go_on,
                    done,
                });
            }
            *self.stop.kind.lock().unwrap() = Some(kind);
            let runtime = || {
                let runtime = tokio::runtime::Builder::new_current_thread();
                { runtime }.enable_all().build().unwrap()
            };
            std::thread::scope(|scope| {
                let asks = scope.spawn(move || {
                    // Once a gap is reached, nothing else goes on here until the other is done.
                    let stop = self.stop.clone();
                    PAUSE.set(Some(Box::new(move || stop.reached.lock().unwrap().clone())));
                    let request = async {
                        match request {
                            Request::Connect => self.step(Do::On(kind)).await,
                            Request::Sync => self.step(Do::Sync).await,
                            Request::Schedule(seconds) => self.step(Do::Wait(seconds)).await,
                        }
                    };
                    runtime().block_on(request);
                    PAUSE.set(None);
                    // It may never have come that far.
                    let left = std::mem::take(&mut *self.stop.meets.lock().unwrap());
                    self.stop.missed.fetch_add(left.len(), Ordering::SeqCst);
                    self.stop.kind.lock().unwrap().take();
                    self.stop.reached.lock().unwrap().take();
                });
                // Each in a thread of its own, like in the app.
                let does = scope.spawn(move || {
                    for (gap, steps, there, go_on, done) in others {
                        if there.recv().is_err() {
                            continue;
                        }
                        if matches!(gap, Gap::Running | Gap::Reaping) {
                            *self.stop.alarm.lock().unwrap() = Some(go_on.clone());
                        }
                        let mut go_on = Some(go_on);
                        // The request is over before the first write to this file goes on.
                        let mut over_before = |file: &str| {
                            let (go_on, stop) = (go_on.take(), self.stop.clone());
                            let core = self.core.clone();
                            let is_told = gap != Gap::Saving;
                            let over = move || {
                                let told = stop.told.load(Ordering::SeqCst) - usize::from(is_told);
                                drop(go_on);
                                let until = std::time::Instant::now() + Duration::from_secs(10);
                                while stop.told.load(Ordering::SeqCst) == told
                                    || !core.aggregator.is_done(kind.into())
                                {
                                    assert!(std::time::Instant::now() < until, "no answer");
                                    std::thread::yield_now();
                                }
                            };
                            BEFORE_WRITE.set(Some((self.pc.root().join(file), Box::new(over))));
                        };
                        const SETTINGS: &str = r"roaming\tokusa\settings.json";
                        if gap == Gap::Saving {
                            // What the answer means can only be saved after that.
                            over_before(SETTINGS);
                        }
                        runtime().block_on(async {
                            for step in steps {
                                if (Gap::Handed..=Gap::Saving).contains(&gap) {
                                    self.others_have_gone(kind);
                                }
                                match step {
                                    Do::Slowly(&step) => {
                                        over_before(match step {
                                            Do::PickOther(_) => r"local\tokusa\cli-paths.json",
                                            _ => SETTINGS,
                                        });
                                        self.step(step).await;
                                    }
                                    _ => self.step(step).await,
                                }
                                self.end_is_known(kind);
                                self.stop.cards.lock().unwrap().push(self.card(kind));
                            }
                        });
                        BEFORE_WRITE.set(None);
                        self.stop.alarm.lock().unwrap().take();
                        drop((go_on, done));
                    }
                });
                does.join().unwrap();
                asks.join().unwrap();
            });
        }

        fn card(&self, kind: CliKind) -> Card {
            let snapshot = self.core.aggregator.snapshot();
            let card = snapshot.services.get(&ServiceId::from(kind))?;
            let is_late = card.sync.phase == SyncPhase::CleanupDelayed;
            let is_unexpected = card.error_code == Some("unexpectedChild");
            let times = [
                card.sync.completed_at_ms,
                card.sync.retry_at_ms,
                card.sync.manual_at_ms,
            ];
            if is_late
                && (times != [None; 3]
                    || !is_unexpected && card.error_code != Some("cleanupDelayed"))
            {
                let mut wrong = self.stop.wrong.lock().unwrap();
                wrong.get_or_insert(format!("late: {card:?}"));
            }
            Some((is_late, is_unexpected))
        }

        /// Whoever runs a request that nobody wants any more has heard of it. What was never handed
        /// over has nothing that could take long.
        fn end_is_known(&self, kind: CliKind) {
            let until = std::time::Instant::now() + Duration::from_secs(10);
            let is_known = || {
                let aggregator = &self.core.aggregator;
                let by = self.now.load(Ordering::SeqCst) + 3 * SECOND;
                !aggregator.ending()[kind as usize]
                    || (aggregator.ends_by(kind.into())).is_none_or(|at| at <= by || at == i64::MAX)
            };
            while !is_known() {
                assert!(std::time::Instant::now() < until, "nobody has told it");
                std::thread::yield_now();
            }
        }

        /// Whoever was still waiting for its turn, and is not wanted any more, is gone at once. Whoever
        /// had its turn before has its answer.
        fn others_have_gone(&self, kind: CliKind) {
            let until = std::time::Instant::now() + Duration::from_secs(10);
            let is_going =
                |other: CliKind| other != kind && self.core.aggregator.is_between(other.into());
            while CliKind::ALL.into_iter().any(is_going) {
                assert!(std::time::Instant::now() < until, "it is not gone");
                std::thread::yield_now();
            }
        }

        /// What the app does every second.
        async fn tick(&self) {
            self.core.aggregator.look_at_runs();
            if self.core.aggregator.is_due() {
                self.ask(Trigger::Scheduled, ALL_SERVICES).await;
            }
        }

        /// What `show_change` does with every change, and the schedule goes on as always.
        async fn changed(&self) {
            let changes = shown::take();
            if self.tick_first {
                self.tick().await;
            }
            for change in changes {
                let begins = change.begins();
                self.run(change.permits).await;
                if begins != NO_SERVICE {
                    self.ask(Trigger::SettingsChange, begins).await;
                }
            }
            self.tick().await;
        }

        async fn update(&self, patch: Value) {
            let no_run = |_: bool| panic!("the startup entry must not be touched");
            shown::show(self.core.update(&patch, no_run, absent));
            self.changed().await;
        }

        /// Every five seconds the app looks again at what was in the way.
        async fn look(&self) {
            poll(&self.core).await;
            self.tick().await;
        }

        async fn act(&mut self, op: Do) {
            self.number.fetch_add(1, Ordering::SeqCst);
            self.stop.cards.lock().unwrap().clear();
            if let Some((request, kind, gaps)) = op.gaps() {
                self.during(request, kind, gaps);
                return self.look().await;
            }
            match op {
                // It was made like that.
                Do::Connected => self.ask(Trigger::Scheduled, ALL_SERVICES).await,
                Do::Restart => {
                    self.life.fetch_add(1, Ordering::SeqCst);
                    self.core = Self::start(
                        &self.pc,
                        &self.now,
                        &self.replies,
                        &self.log,
                        &self.refuses,
                        &self.stop,
                        &self.life,
                        &self.number,
                    );
                    self.ask(Trigger::Scheduled, ALL_SERVICES).await;
                }
                _ => self.step(op).await,
            }
        }

        async fn step(&self, op: Do) {
            let before = self.core.settings();
            let choice = |picked, kind| Choice(picked, &self.stop, kind);
            match op {
                Do::Auto(kind, on) => {
                    let patch = json!({ "autoRefresh": { kind.key(): on } });
                    self.update(patch).await;
                }
                Do::Every(kind, seconds) => {
                    let patch = json!({ "refreshIntervalSec": { kind.key(): seconds } });
                    self.update(patch).await;
                }
                // The page offers that only for one that is off.
                Do::On(kind) | Do::OnAway(kind)
                    if before.enabled_services.flags()[kind as usize] => {}
                Do::On(Claude) | Do::OnAway(Claude)
                    if before.claude_source == ClaudeSource::Statusline => {}
                Do::On(kind) => {
                    let user = choice(None, kind);
                    let _ = (self.core).connect_asking(kind.into(), false, &user, absent);
                    self.changed().await;
                }
                Do::OnAway(kind) => {
                    let user = choice(None, kind);
                    let _ = (self.core).connect_asking(kind.into(), false, &user, absent);
                    offer(&self.pc, kind, false);
                    self.changed().await;
                }
                Do::Off(kind) => {
                    let patch = json!({ "enabledServices": { kind.key(): false } });
                    self.update(patch).await;
                }
                Do::Relocate(kind) => {
                    let _ = (self.core).relocate_asking(kind, false, &choice(None, kind), absent);
                    self.changed().await;
                }
                Do::Pick(Claude) | Do::PickOther(Claude)
                    if before.claude_source == ClaudeSource::Statusline => {}
                Do::Pick(kind) | Do::PickOther(kind) => {
                    let exe = match op {
                        Do::Pick(_) => found_program(&self.pc, kind),
                        _ => program(&self.pc, kind, 0),
                    };
                    let user = choice(Some(exe), kind);
                    if before.enabled_services.flags()[kind as usize] {
                        let _ = self.core.relocate_asking(kind, true, &user, absent);
                    } else {
                        let _ = (self.core).connect_asking(kind.into(), true, &user, absent);
                    }
                    self.changed().await;
                }
                Do::Cancel(kind) => {
                    let _ = (self.core).relocate_asking(kind, true, &choice(None, kind), absent);
                    self.changed().await;
                }
                Do::Sync => {
                    self.ask(Trigger::Manual, ALL_SERVICES).await;
                    self.tick().await;
                }
                Do::Next(kind, reply) => self.replies.lock().unwrap()[kind as usize] = reply,
                Do::Program(kind, there) => {
                    offer(&self.pc, kind, there);
                    self.look().await;
                }
                Do::Replace(kind, file) => {
                    replace(&self.pc, kind, file);
                    self.refuses.lock().unwrap()[kind as usize] = file == File::Refused;
                    self.look().await;
                }
                Do::Folder(blocked) => {
                    self.litter(blocked);
                    self.look().await;
                }
                Do::Wait(seconds) => {
                    for _ in 0..seconds {
                        self.now.fetch_add(SECOND, Ordering::SeqCst);
                        self.tick().await;
                    }
                    poll(&self.core).await;
                }
                Do::Pass(ms) => drop(self.now.fetch_add(ms, Ordering::SeqCst)),
                Do::Look(ms) => {
                    self.now.fetch_add(ms, Ordering::SeqCst);
                    self.tick().await;
                }
                Do::Check => self.look().await,
                Do::Litter(there) => self.litter(there),
                Do::Alarm(_) => {
                    let (done, is_done) = channel();
                    let alarm = self.stop.alarm.lock().unwrap().clone();
                    alarm.expect("it runs").send(done).unwrap();
                    is_done.recv().unwrap();
                    self.tick().await;
                }
                Do::Other => {
                    let compact = !before.bar_compact;
                    self.update(json!({ "barCompact": compact })).await;
                }
                Do::Source(source) => self.update(json!({ "claudeSource": source })).await,
                Do::Restart | Do::Connected | Do::During(..) | Do::Through(..) | Do::Slowly(_) => {
                    unreachable!("not in a step")
                }
            }
        }

        fn litter(&self, there: bool) {
            let folder = self.pc.root().join(r"local\tokusa\cli-work");
            fs::create_dir_all(&folder).unwrap();
            match there {
                true => fs::write(folder.join("file"), "mine").unwrap(),
                false => drop(fs::remove_file(folder.join("file"))),
            }
        }

        fn shown(&self) -> Value {
            let (snapshot, view) = self.core.state();
            let tooltip = tooltip(&snapshot, &view, self.core.aggregator.now_ms());
            json!({ "snapshot": snapshot, "settings": view, "tooltip": tooltip })
        }
    }

    /// Puts another file where the program should be, also if there is none.
    fn replace(pc: &Pc, kind: CliKind, file: File) {
        let exe = found_program(pc, kind);
        for old in [&exe, &exe.with_extension("away")] {
            let _ = fs::remove_file(old);
        }
        fs::copy(exe.with_extension("good"), &exe).unwrap();
        if file == File::Wrong {
            for_another_machine(&exe);
        }
    }

    /// The same steps as the app, by the rule.
    #[derive(Clone)]
    struct Account {
        now: i64,
        clis: [Truth; 3],
        replies: [Reply; 3],
        there: [bool; 3],
        /// What is there or was before it went away, and how many there have been.
        files: [(File, usize); 3],
        blocked: bool,
        /// Where the numbers of Claude come from.
        by_cli: bool,
        log: Vec<Ran>,
        /// Those that could not be let go.
        stuck: Vec<Ran>,
        life: usize,
        /// Which step this is.
        number: usize,
        /// What else happens during the next request of this CLI, and when.
        others: Vec<(CliKind, Gap, Vec<Do>)>,
        /// What the card says after each of these.
        cards: Vec<Card>,
        /// When the last request was handed to a program.
        begun: i64,
        /// Something unexpected was there before that one ran, and it still has to be told.
        is_early: bool,
        /// Changes with every `Do::Other`.
        compact: bool,
        /// How often each thing was really tried.
        counts: BTreeMap<&'static str, usize>,
    }

    impl Account {
        fn new() -> Self {
            let new = Truth {
                interval: 300 * SECOND,
                ..Truth::default()
            };
            Self {
                now: 0,
                clis: [new; 3],
                replies: [Reply::Fine; 3],
                there: [true; 3],
                files: [(File::Good, 0); 3],
                blocked: false,
                by_cli: true,
                log: Vec::new(),
                stuck: Vec::new(),
                life: 0,
                number: 0,
                others: Vec::new(),
                cards: Vec::new(),
                begun: 0,
                is_early: false,
                compact: false,
                counts: BTreeMap::new(),
            }
        }

        fn count(&mut self, what: &'static str) {
            *self.counts.entry(what).or_default() += 1;
        }

        /// The app looks at every program before it asks or saves anything. Every few seconds it does
        /// so only for those that could not run, or of which it only knows about something unexpected.
        fn look(&mut self, all: bool) {
            const ENVIRONMENT: Option<&str> = Some("environmentUnsupported");
            let (mut freed, now) = (0, self.now);
            for (i, cli) in self.clis.iter_mut().enumerate() {
                // Of one that runs, its answer will tell.
                let runs = matches!(cli.stage, Stage::Runs(_, of) if of == cli.connection);
                if !cli.on || !(all || cli.error.is_some() || cli.is_unexpected) || runs {
                    continue;
                }
                let (file, number) = self.files[i];
                let known = cli.error;
                cli.error = match file {
                    _ if self.blocked => ENVIRONMENT,
                    _ if !self.there[i] => Some("pathChanged"),
                    File::Wrong => ENVIRONMENT,
                    _ => {
                        cli.refused = cli.refused.filter(|&refused| refused == number);
                        cli.refused.and(ENVIRONMENT)
                    }
                };
                freed += usize::from(known.is_some() && cli.error.is_none());
                if cli.error.is_some() {
                    (cli.needs_user, cli.first, cli.is_unexpected) = (true, false, false);
                    cli.take_back(now);
                }
            }
            if freed > 0 {
                self.count("free again");
            }
        }

        /// Whether a search finds it, or the user can choose it.
        fn is_found(&self, kind: CliKind) -> bool {
            self.there[kind as usize] && self.files[kind as usize].0 != File::Wrong
        }

        /// The user connects one that is off. `away` if its program goes away right after that.
        fn connect(&mut self, kind: CliKind, away: bool) {
            let i = kind as usize;
            if self.is_found(kind) {
                let cli = &mut self.clis[i];
                *cli = Truth {
                    on: true,
                    auto: false,
                    interval: 300 * SECOND,
                    first: false,
                    from: None,
                    error: None,
                    is_unexpected: false,
                    refused: None,
                    ..*cli
                };
                // Like a sync by the user, but nobody makes up for it later.
                let waits = cli.free() > self.now || cli.going;
                self.look(true);
                let blocked = self.clis[i].error.is_some();
                self.there[i] &= !away;
                if waits {
                    self.count("connected while it has to wait");
                } else if blocked {
                    self.count("connected while it cannot run");
                } else if kind != Claude && away {
                    let cli = &mut self.clis[i];
                    (cli.error, cli.needs_user) = (Some("pathChanged"), true);
                    self.count("connected and gone at once");
                } else if kind != Claude {
                    self.ask(&[kind], Reason::Connected);
                }
                // It is connected, whether it is asked or not.
                let is_there = |(it, gap, _): &(_, _, _)| (*it, *gap) == (kind, Gap::Confirmed);
                if let Some(i) = self.others.iter().position(is_there) {
                    let (.., steps) = self.others.remove(i);
                    self.meanwhile(kind, &steps);
                }
            }
            self.there[i] &= !away;
        }

        /// All of them are decided on at once. Then one after the other runs, each to its end.
        fn ask(&mut self, kinds: &[CliKind], reason: Reason) {
            for &kind in kinds {
                let cli = &mut self.clis[kind as usize];
                (cli.stage, cli.going) = (Stage::Decided(reason), true);
                (cli.ends_by, cli.late, cli.odd) = (i64::MAX, false, false);
            }
            let is_asked = self.others.iter().all(|(kind, ..)| kinds.contains(kind));
            let others = match is_asked {
                true => std::mem::take(&mut self.others),
                false => Vec::new(),
            };
            let before = |account: &mut Self, now: CliKind, reached: &[Gap]| {
                for gap in reached {
                    let is_there = |(kind, at, _): &&(_, _, _)| (kind, at) == (&now, gap);
                    if let Some((.., steps)) = others.iter().find(is_there) {
                        account.count("something else in a gap");
                        account.meanwhile(now, steps);
                    }
                }
            };
            for &kind in kinds {
                // Nobody has begun yet.
                before(self, kind, &[Gap::Confirmed, Gap::Shown, Gap::Told]);
            }
            for &kind in kinds {
                let cli = &mut self.clis[kind as usize];
                let is_wanted = cli.stage == Stage::Decided(reason);
                (cli.going, cli.in_line) = (is_wanted, is_wanted);
                cli.ends_by = cli.ends_by.min(self.now + 33 * SECOND);
            }
            for &kind in kinds {
                let i = kind as usize;
                self.clis[i].in_line = false;
                self.begun = self.now;
                let of = self.clis[i].connection;
                if self.is_let_go(kind, reason, &before) {
                    self.clis[i].stage = Stage::Runs(reason, of);
                    let run = (kind, self.now, reason, (self.life, of), self.number);
                    self.log.push(run);
                    before(self, kind, &[Gap::Running]);
                    if self.replies[i] == Reply::Child {
                        self.warned(kind, of);
                    }
                    self.clis[i].ends(self.now);
                    before(self, kind, &[Gap::Reaping]);
                    if self.replies[i] == Reply::Unseen {
                        self.warned(kind, of);
                    }
                    before(self, kind, &[Gap::Answered]);
                } else if !std::mem::take(&mut self.is_early) {
                    // Whatever was there of it is gone now.
                    self.clis[i].going = false;
                    continue;
                }
                let is_saving = |(it, gap, _): &&(_, _, _)| (*it, *gap) == (kind, Gap::Saving);
                if let Some((.., steps)) = others.iter().find(is_saving) {
                    self.count("something else in a gap");
                    self.answered_while(kind, reason, of, steps);
                } else {
                    self.has_ended(kind, reason, of);
                }
            }
            for &kind in kinds {
                before(self, kind, &[Gap::Noted, Gap::Settled]);
            }
        }

        /// How it goes until the program runs. False if it never does.
        fn is_let_go(
            &mut self,
            kind: CliKind,
            reason: Reason,
            before: &impl Fn(&mut Self, CliKind, &[Gap]),
        ) -> bool {
            let i = kind as usize;
            let is_wanted = |account: &Self| account.clis[i].stage == Stage::Decided(reason);
            let (there, of) = (self.there, self.clis[i].connection);
            // Not even looked for if it is not wanted any more.
            if !is_wanted(self) {
                return false;
            }
            before(self, kind, &[Gap::Handed]);
            if !is_wanted(self) || !self.begins(kind, false) {
                return false;
            }
            before(self, kind, &[Gap::Checked]);
            if !is_wanted(self) {
                return false;
            }
            before(self, kind, &[Gap::Making]);
            // Windows refuses it, or it is there now, wanted or not.
            let is_refused = self.files[i].0 == File::Refused;
            if self.replies[i] == Reply::Early && !is_refused {
                // That counts for the connection it was made for, whatever becomes of the request
                // until nothing of it is left.
                self.is_early = true;
                before(self, kind, &[Gap::Made]);
                if is_wanted(self) && !self.blocked {
                    before(self, kind, &[Gap::Ready]);
                }
                self.warned(kind, of);
                self.clis[i].ends(self.now);
                before(self, kind, &[Gap::Reaping, Gap::Answered]);
                return false;
            }
            if !is_wanted(self) || (is_refused && !self.begins(kind, true)) {
                return false;
            }
            before(self, kind, &[Gap::Made]);
            if !is_wanted(self) || !self.begins(kind, false) {
                return false;
            }
            assert_eq!(there, self.there, "nothing here takes a program away");
            before(self, kind, &[Gap::Ready]);
            if !is_wanted(self) {
                return false;
            }
            if self.replies[i] != Reply::Stuck {
                return true;
            }
            let of = (self.life, self.clis[i].connection);
            (self.stuck).push((kind, self.now, reason, of, self.number));
            self.clis[i].ends(self.now);
            before(self, kind, &[Gap::Reaping, Gap::Answered]);
            if is_wanted(self) {
                self.clis[i].stage = Stage::Idle;
                self.clis[i].failed_to_start(self.now, reason);
                self.count("could not be let go");
            }
            false
        }

        /// The run with this number of the connection has ended.
        fn has_ended(&mut self, kind: CliKind, reason: Reason, of: u64) {
            let cli = &mut self.clis[kind as usize];
            (cli.stage, cli.going) = (Stage::Idle, false);
            let is_same = cli.connection == of;
            if self.replies[kind as usize] == Reply::Early {
                if is_same {
                    // This comes before whatever else was found, but nobody has to rest after it.
                    let ended = cli.ended;
                    cli.error = None;
                    self.answered(kind, reason);
                    self.clis[kind as usize].ended = ended;
                }
            } else if is_same {
                self.answered(kind, reason);
            } else {
                // Nobody wants its answer any more, but it has run.
                cli.ended = Some(self.now);
                self.count("an answer nobody wants");
            }
        }

        fn meanwhile(&mut self, kind: CliKind, steps: &[Do]) {
            for &step in steps {
                if let Do::Slowly(&step) = step {
                    // As soon as nobody wants it any more, nothing of it is there. The schedule may
                    // ask again right after the change.
                    self.clis[kind as usize].in_line = true;
                    self.aside(step);
                    self.clis[kind as usize].in_line = false;
                } else {
                    self.aside(step);
                }
                self.cards.push(self.clis[kind as usize].card());
            }
        }

        /// Of the connection with this number.
        fn warned(&mut self, kind: CliKind, of: u64) {
            let cli = &mut self.clis[kind as usize];
            let is_first = !std::mem::replace(&mut cli.odd, true);
            if is_first && cli.connection == of && cli.on {
                cli.warned();
            }
        }

        /// While a request is on its way.
        fn aside(&mut self, step: Do) {
            let begun = self.begun;
            self.step(step);
            self.begun = begun;
        }

        /// What is in the file with the settings, as far as anything here can change it.
        fn saved(&self) -> impl PartialEq {
            let of = |cli: &Truth| (cli.on, cli.auto, cli.interval, cli.needs_user);
            (self.clis.each_ref().map(of), self.by_cli, self.compact)
        }

        /// The answer comes with the first write, before that is done, or after all of it if nothing
        /// is written.
        fn answered_while(&mut self, kind: CliKind, reason: Reason, of: u64, steps: &[Do]) {
            let mut is_there = false;
            for &step in steps {
                let mut after = self.clone();
                after.aside(step);
                if is_there || after.saved() == self.saved() {
                    *self = after;
                } else {
                    is_there = true;
                    self.has_ended(kind, reason, of);
                    self.step(step);
                }
                self.cards.push(self.clis[kind as usize].card());
            }
            if !is_there {
                self.has_ended(kind, reason, of);
            }
        }

        /// What the run itself finds before the program runs, by looking or because Windows does not
        /// make it. Then nothing has run, and only that is known now.
        fn begins(&mut self, kind: CliKind, is_refused: bool) -> bool {
            let cli = &mut self.clis[kind as usize];
            let (_, number) = self.files[kind as usize];
            if !self.blocked && !is_refused {
                return true;
            }
            (cli.stage, cli.first, cli.needs_user) = (Stage::Idle, false, true);
            cli.is_unexpected = false;
            cli.error = Some("environmentUnsupported");
            if !self.blocked {
                cli.refused = Some(number);
                self.count("refused by Windows");
            }
            false
        }

        fn answered(&mut self, kind: CliKind, reason: Reason) {
            let cli = &mut self.clis[kind as usize];
            let reply = match self.replies[kind as usize] {
                reply @ (Reply::Early | Reply::Unseen) => reply,
                _ if cli.odd => Reply::Child,
                reply => reply,
            };
            let was = cli.failure;
            cli.asked(self.begun, self.now, reply, reason);
            let step = cli.failure.map(|(_, step, _)| step);
            let is_quick = matches!(cli.failure, Some((Failure::Quick, ..)));
            self.count(match (reason, was, step) {
                _ if is_quick => "a first timeout of the schedule",
                (Reason::Schedule, Some(_), Some(step)) if step > 1 => "a third failure in a row",
                (Reason::Schedule, Some(_), Some(_)) => "a second failure in a row",
                (_, Some(_), Some(_)) => "a failed retry by the user",
                (_, _, Some(_)) => "a first failure",
                _ if reply == Reply::Child => "an unexpected program",
                _ if reply == Reply::Early => "an unexpected program before anything ran",
                _ if reply == Reply::Unseen => "an unexpected program that is known at the end",
                _ if reply == Reply::Login => "not signed in",
                _ => "an answer",
            });
        }

        /// Whatever has to be asked by itself at this moment.
        fn tick(&mut self) {
            for cli in &mut self.clis {
                cli.late |= cli.going && self.now >= cli.ends_by;
            }
            if !self.clis.iter().any(|cli| cli.is_due(self.now)) {
                return;
            }
            self.look(true);
            let is_due = |&kind: &CliKind| self.clis[kind as usize].is_due(self.now);
            let due: Vec<_> = CliKind::ALL.into_iter().filter(is_due).collect();
            self.ask(&due, Reason::Schedule);
        }

        fn act(&mut self, op: Do) {
            self.number += 1;
            self.cards.clear();
            let Some((request, kind, gaps)) = op.gaps() else {
                return self.step(op);
            };
            self.others = (gaps.into_iter())
                .map(|(gap, mut steps)| match steps[0] {
                    Do::Slowly(Do::PickOther(_)) => (kind, gap, steps),
                    Do::Slowly(&step) => {
                        steps[0] = step;
                        (kind, Gap::Saving, steps)
                    }
                    _ => (kind, gap, steps),
                })
                .collect();
            self.step(match request {
                Request::Connect => Do::On(kind),
                Request::Sync => Do::Sync,
                Request::Schedule(seconds) => Do::Wait(seconds),
            });
            self.others.clear();
            self.look(false);
            self.tick();
        }

        fn step(&mut self, op: Do) {
            match op {
                Do::Auto(kind, on) => {
                    let cli = &mut self.clis[kind as usize];
                    // Of one that is not connected there is nothing to turn on.
                    if cli.on && cli.auto != on {
                        // One that is running already is the first.
                        let runs = matches!(cli.stage, Stage::Runs(_, of) if of == cli.connection);
                        (cli.auto, cli.first) = (on, on && !cli.needs_user && !runs);
                    }
                    self.look(true);
                }
                Do::Every(kind, seconds) => {
                    self.clis[kind as usize].interval = seconds * SECOND;
                    self.look(true);
                }
                // The page offers that only for one that is off.
                Do::On(kind) | Do::OnAway(kind) if self.clis[kind as usize].on => {}
                Do::On(Claude) | Do::OnAway(Claude) | Do::Pick(Claude) | Do::PickOther(Claude)
                    if !self.by_cli => {}
                Do::On(kind) => {
                    self.look(true);
                    self.connect(kind, false);
                }
                Do::OnAway(kind) => {
                    self.look(true);
                    self.connect(kind, true);
                }
                Do::Off(kind) => {
                    self.clis[kind as usize].end(self.now);
                    self.look(true);
                }
                Do::Source(source) => {
                    let by_cli = source == ClaudeSource::Cli;
                    if std::mem::replace(&mut self.by_cli, by_cli) != by_cli {
                        self.clis[Claude as usize].end(self.now);
                    }
                    self.look(true);
                }
                Do::Pick(kind) | Do::PickOther(kind) if !self.clis[kind as usize].on => {
                    self.look(true);
                    self.connect(kind, false);
                }
                // The user says that this is the one, so it may be tried again.
                Do::Relocate(kind) | Do::Pick(kind) | Do::PickOther(kind) => {
                    let cli = &mut self.clis[kind as usize];
                    if cli.on
                        && self.there[kind as usize]
                        && self.files[kind as usize].0 != File::Wrong
                    {
                        // Whatever was decided on was to run at the place of before.
                        cli.refused = None;
                        cli.take_back(self.now);
                    }
                    self.look(true);
                }
                Do::Cancel(_) => self.look(true),
                Do::Other => {
                    self.compact = !self.compact;
                    self.look(true);
                }
                Do::Sync => {
                    self.look(true);
                    let can = |&kind: &CliKind| {
                        let cli = &self.clis[kind as usize];
                        cli.on && cli.error.is_none() && cli.free() <= self.now && !cli.going
                    };
                    let all: Vec<_> = CliKind::ALL.into_iter().filter(can).collect();
                    self.ask(&all, Reason::Sync);
                }
                Do::Next(kind, reply) => self.replies[kind as usize] = reply,
                Do::Program(kind, there) => {
                    self.there[kind as usize] = there;
                    // That it has gone is found out when it is needed.
                    self.look(false);
                }
                Do::Replace(kind, file) => {
                    let (now, number) = &mut self.files[kind as usize];
                    (*now, *number) = (file, *number + 1);
                    self.there[kind as usize] = true;
                    self.look(false);
                }
                Do::Folder(blocked) => {
                    self.blocked = blocked;
                    self.look(false);
                }
                Do::Wait(seconds) => {
                    for _ in 0..seconds {
                        self.now += SECOND;
                        self.tick();
                    }
                    self.look(false);
                }
                // Nothing is looked at.
                Do::Pass(ms) => {
                    self.now += ms;
                    return;
                }
                Do::Look(ms) => self.now += ms,
                Do::Check => self.look(false),
                Do::Litter(there) => {
                    self.blocked = there;
                    return;
                }
                Do::Alarm(kind) => {
                    let Stage::Runs(_, of) = self.clis[kind as usize].stage else {
                        unreachable!("it runs");
                    };
                    self.warned(kind, of);
                }
                Do::During(..) | Do::Through(..) | Do::Slowly(_) => unreachable!("not in a step"),
                Do::Connected => {
                    for cli in &mut self.clis {
                        (cli.on, cli.connection) = (true, 1);
                    }
                    return;
                }
                Do::Restart => {
                    self.life += 1;
                    for cli in &mut self.clis {
                        (cli.ended, cli.from, cli.failure) = (None, None, None);
                        (cli.error, cli.refused, cli.is_unexpected) = (None, None, false);
                        cli.first = cli.auto && !cli.needs_user;
                    }
                    self.look(true);
                }
            }
            // By the settings of now it has to have come already.
            for cli in &mut self.clis {
                if cli.stage == Stage::Decided(Reason::Schedule) && !cli.has_come(self.now) {
                    cli.take_back(self.now);
                }
            }
            self.tick();
        }
    }

    /// What is wrong after a step, if anything.
    fn compare(account: &Account, apps: &[App]) -> Option<String> {
        for app in apps {
            if let Some(wrong) = app.stop.wrong.lock().unwrap().clone() {
                return Some(wrong);
            }
            let cards = app.stop.cards.lock().unwrap().clone();
            if cards != account.cards {
                return Some(format!("cards: {cards:?} and not {:?}", account.cards));
            }
            let log = app.log.lock().unwrap().clone();
            let stuck = app.stop.stuck.lock().unwrap().clone();
            for kind in CliKind::ALL {
                let of = |log: &[Ran]| {
                    let runs = log.iter().filter(|(other, ..)| *other == kind);
                    let mut runs: Vec<_> =
                        runs.map(|&(_, at, why, of, n)| (at, why, of, n)).collect();
                    runs.sort_by_key(|(at, ..)| *at);
                    // The app may number its connections as it likes, if only a new one gets a higher
                    // number and none is given twice.
                    let numbers: Vec<_> = runs.iter().map(|(.., of, _)| *of).collect();
                    let ordered = numbers.is_sorted();
                    let mut different = numbers.clone();
                    different.dedup();
                    let place = |of| different.iter().position(|other| *other == of);
                    let runs = runs
                        .into_iter()
                        .map(|(at, why, of, n)| (at, why, place(of), n));
                    (ordered, runs.collect::<Vec<_>>())
                };
                let (runs, wanted) = (of(&log), of(&account.log));
                if runs != wanted {
                    let (name, tick) = (kind.key(), app.tick_first);
                    return Some(format!(
                        "runs: {name} {runs:?} and not {wanted:?}, schedule first: {tick}"
                    ));
                }
                let (stuck, wanted) = (of(&stuck), of(&account.stuck));
                if stuck != wanted {
                    let name = kind.key();
                    return Some(format!("stuck: {name} {stuck:?} and not {wanted:?}"));
                }
            }
        }
        let shown = apps[0].shown();
        for other in apps[1..].iter().map(App::shown) {
            if shown != other {
                return Some(format!("order: {shown} is not {other}"));
            }
        }
        for kind in CliKind::ALL {
            let (cli, name) = (&account.clis[kind as usize], kind.key());
            let card = &shown["snapshot"]["services"][name];
            // What is saved for the next time, also of one that is off.
            let held = shown["settings"]["retryRequiresUser"][name] == json!(true);
            if held != cli.needs_user {
                return Some(format!("held: {name} {held}, but {cli:?}"));
            }
            if !cli.on {
                if !card.is_null() {
                    return Some(format!("card: {name} is off"));
                }
                continue;
            }
            // When it goes on, exactly, or that it does not. A first round that has come and that nobody
            // has looked at yet is shown as begun.
            let begins = cli.first && cli.has_come(account.now);
            let due = cli.due().filter(|_| !begins).map(|due| NOW + due);
            if card["sync"]["retryAtMs"].as_i64() != due {
                return Some(format!("due: {name} {due:?}, but {card}"));
            }
            let free = Some(NOW + cli.free()).filter(|&free| free > NOW + account.now);
            if card["sync"]["manualAtMs"].as_i64() != free {
                return Some(format!("free: {name} {free:?}, but {card}"));
            }
            // Whatever is in the way is told, and by that what to do about it.
            let auto = shown["settings"]["autoRefresh"][name] == json!(true);
            let code = card["errorCode"].as_str();
            let known = ["pathChanged", "environmentUnsupported", "unexpectedChild"];
            let error = code.filter(|code| known.contains(code));
            let wanted = cli.error.or(cli.is_unexpected.then_some("unexpectedChild"));
            if (auto, held, error) != (cli.auto, cli.needs_user, wanted) {
                return Some(format!("reason: {name} {cli:?}, but {shown}"));
            }
        }
        let any = |test: &dyn Fn(&Truth) -> bool| account.clis.iter().any(test);
        let can = any(&|cli| cli.on && cli.error.is_none() && cli.free() <= account.now);
        let menu = apps[0].core.aggregator.sync_choice();
        if can != (menu == Some(crate::models::SyncChoice::Possible)) {
            return Some(format!(
                "menu: {menu:?}, and it is {can} that one can be asked"
            ));
        }
        None
    }

    fn random(seed: u64, n: u64) -> Vec<Do> {
        let mut r = Random(seed ^ n.wrapping_mul(0xa076_1d64_78bd_642f));
        // Most of what matters happens to one CLI, and the others must not be disturbed by it.
        let main = r.pick(&CliKind::ALL);
        let mut ops = vec![Do::On(main)];
        if r.below(3) == 0 {
            ops.push(Do::On(r.pick(&CliKind::ALL)));
        }
        ops.push(Do::Auto(main, true));
        for _ in 0..10 + r.below(20) {
            let kind = if r.below(5) > 0 {
                main
            } else {
                r.pick(&CliKind::ALL)
            };
            let other = r.pick(&CliKind::ALL);
            // In every other order nothing is in the way but time.
            match r.below(if n.is_multiple_of(2) { 100 } else { 185 }) {
                145..=184 => {
                    let request = r.pick(&[
                        Request::Connect,
                        Request::Sync,
                        Request::Sync,
                        Request::Schedule(700),
                    ]);
                    let at = if request == Request::Connect { 0 } else { 1 };
                    let gap = r.pick(&GAPS[at..]);
                    if request == Request::Connect {
                        ops.extend([Do::Off(kind), Do::Wait(r.pick(&[1, 65, 65, 65]))]);
                    }
                    // What is done to a program here is done to the one that is found.
                    let is_found = |other: &Meanwhile| {
                        !matches!(other, Meanwhile::PickOther | Meanwhile::PickOtherSync)
                    };
                    let others: Vec<_> = MEANWHILE.into_iter().filter(is_found).collect();
                    ops.push(Do::During(request, kind, gap, r.pick(&others)));
                    // Most of what follows is about the CLI and not about its status line.
                    ops.push(Do::Source(ClaudeSource::Cli));
                    if r.below(3) == 0 {
                        ops.extend([Do::Folder(false), Do::On(kind), Do::Sync]);
                    }
                }
                100..=102 => ops.push(Do::Folder(true)),
                103..=104 => {
                    ops.extend([Do::Folder(true), Do::Off(kind), Do::Wait(65), Do::On(kind)])
                }
                105..=111 => ops.push(Do::Folder(false)),
                112..=115 => ops.push(Do::Replace(kind, File::Refused)),
                116..=118 => ops.push(Do::Replace(kind, File::Wrong)),
                119..=123 => ops.push(Do::Replace(kind, File::Good)),
                124..=126 => ops.push(Do::Cancel(kind)),
                127..=129 => ops.push(Do::Relocate(kind)),
                130..=132 => ops.push(Do::Pick(kind)),
                133..=134 => ops.extend([Do::Off(kind), Do::Pick(kind)]),
                135..=136 => {
                    let kind = r.pick(&TWO_CLIS);
                    ops.extend([Do::Off(kind), Do::Wait(65), Do::OnAway(kind)]);
                }
                137..=140 => ops.extend([Do::Off(other), Do::On(other)]),
                141..=144 => {
                    ops.extend([Do::Next(kind, Reply::Fails), Do::Wait(600), Do::Sync]);
                }
                0..=8 => ops.push(Do::Auto(kind, r.below(3) > 0)),
                9..=16 => ops.extend([Do::Auto(kind, false), Do::Auto(kind, true)]),
                17..=28 => ops.push(Do::Every(kind, r.pick(&INTERVALS))),
                29..=36 => ops.extend([Do::Off(kind), Do::On(kind)]),
                37..=38 => ops.push(Do::Off(kind)),
                39..=41 => ops.push(Do::On(kind)),
                42..=47 => ops.push(Do::Sync),
                48..=58 => ops.push(Do::Next(
                    kind,
                    r.pick(&[Reply::Fails, Reply::Late, Reply::Stuck]),
                )),
                59..=63 => ops.push(Do::Next(kind, Reply::Fine)),
                64..=67 => ops.push(Do::Next(
                    kind,
                    r.pick(&[Reply::Child, Reply::Early, Reply::Unseen]),
                )),
                68..=69 => ops.push(Do::Next(kind, Reply::Login)),
                70..=71 => ops.push(Do::Next(kind, Reply::Limit)),
                72..=73 => ops.push(Do::Next(kind, Reply::LimitFor(7))),
                74..=76 => ops.push(Do::Program(kind, false)),
                77..=80 => ops.push(Do::Program(kind, true)),
                81..=82 => ops.push(Do::Relocate(kind)),
                83 => ops.push(Do::Restart),
                84 => ops.push(Do::Other),
                _ => ops.push(Do::Wait(r.pick(&[
                    1, 5, 30, 40, 64, 65, 66, 90, 100, 235, 300, 301, 600, 1200, 3600,
                ]))),
            }
        }
        // Whatever has happened: without a reason against it, the next request comes.
        ops.extend([Do::Folder(false), Do::Source(ClaudeSource::Cli)]);
        for kind in CliKind::ALL {
            ops.extend([Do::Replace(kind, File::Good), Do::Next(kind, Reply::Fine)]);
        }
        ops.extend([Do::Wait(3600), Do::Sync, Do::Wait(700)]);
        for kind in CliKind::ALL {
            ops.push(Do::Auto(kind, true));
        }
        ops.push(Do::Wait(700));
        ops
    }

    /// The step that went wrong, and what was wrong.
    fn check(pcs: &[Arc<Pc>; 2], ops: &[Do]) -> Result<Account, (usize, String)> {
        let is_connected = ops.first() == Some(&Do::Connected);
        let apps =
            [false, true].map(|late| App::new(pcs[late as usize].clone(), late, is_connected));
        check_apps(apps, ops)
    }

    fn check_apps<const N: usize>(
        mut apps: [App; N],
        ops: &[Do],
    ) -> Result<Account, (usize, String)> {
        let runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = { runtime }.enable_all().build().unwrap();
        let mut account = Account::new();
        for (i, &op) in ops.iter().enumerate() {
            account.act(op);
            for app in &mut apps {
                runtime.block_on(app.act(op));
            }
            if let Some(problem) = compare(&account, &apps) {
                return Err((i, problem));
            }
        }
        Ok(account)
    }

    fn pcs(name: &str) -> [Arc<Pc>; 2] {
        ["a", "b"].map(|which| {
            let pc = Pc::with_claude(&format!("{name}-{which}"), "");
            for kind in TWO_CLIS {
                pc.install(&found_program(&pc, kind));
            }
            for kind in CliKind::ALL {
                let exe = found_program(&pc, kind);
                fs::copy(&exe, exe.with_extension("good")).unwrap();
                pc.install(&program(&pc, kind, 0));
            }
            Arc::new(pc)
        })
    }

    /// Orders that were wrong once, and those the rules give as examples: when it is due at the end,
    /// in seconds after the start.
    fn known(kind: CliKind) -> Vec<(&'static str, Vec<Do>, Option<i64>)> {
        use Do::*;
        let fails = |interval: i64| {
            vec![
                On(kind),
                Wait(65),
                Every(kind, interval),
                Next(kind, Reply::Fails),
                Auto(kind, true),
            ]
        };
        let late = |interval: i64, then: &[&[Do]]| {
            let mut ops = fails(interval);
            ops[3] = Next(kind, Reply::Late);
            then.iter().for_each(|part| ops.extend_from_slice(part));
            ops
        };
        let again = [Auto(kind, false), Auto(kind, true)];
        let anew = [Off(kind), On(kind), Auto(kind, true)];
        let with = |interval, then: &[&[Do]]| {
            let mut ops = fails(interval);
            then.iter().for_each(|part| ops.extend_from_slice(part));
            ops
        };
        let child = [
            Next(kind, Reply::Child),
            Every(kind, 90),
            Wait(300),
            Next(kind, Reply::Fine),
        ];
        let early = [
            Next(kind, Reply::Early),
            Every(kind, 90),
            Wait(300),
            Next(kind, Reply::Fine),
        ];
        // It has failed at 65. The third failure in a row is at 65 + 600 + 600 with an interval of
        // ten minutes, and it waits for twenty after that.
        vec![
            ("a first timeout", late(600, &[]), Some(65 + 90)),
            (
                "a first timeout, then a longer interval, off and on, and connected again",
                late(90, &[&[Every(kind, 600)], &again, &[Wait(40)], &anew]),
                Some(65 + 90),
            ),
            (
                "a second one",
                late(600, &[&[Wait(90)]]),
                Some(65 + 90 + 600),
            ),
            (
                "a second one of the user",
                late(90, &[&[Wait(70), Sync]]),
                Some(65 + 70 + 300),
            ),
            (
                "a longer interval, then off and on",
                with(90, &[&[Wait(30), Every(kind, 600), Wait(10)], &again]),
                Some(65 + 600),
            ),
            (
                "a second failure after off and on, on before it is due",
                with(
                    90,
                    &[&[Auto(kind, false), Wait(290), Auto(kind, true), Wait(11)]],
                ),
                Some(65 + 300 + 600),
            ),
            (
                "a second failure after off and on, on when it is due",
                with(90, &[&[Auto(kind, false), Wait(301), Auto(kind, true)]]),
                Some(65 + 301 + 600),
            ),
            (
                "an unexpected program, then connected again at once",
                with(90, &[&child, &[Wait(30)], &anew]),
                Some(65 + 300 + 65),
            ),
            (
                "an unexpected program, then connected again and on after a while",
                with(90, &[&child, &anew[..2], &[Wait(100), Auto(kind, true)]]),
                Some(65 + 400 + 300),
            ),
            (
                "an unexpected program, then something in the work folder for a while",
                with(
                    90,
                    &[&child, &[Folder(true), Wait(10), Folder(false), Wait(3600)]],
                ),
                None,
            ),
            (
                "something unexpected before the program ran",
                with(90, &[&early, &[Wait(3600)]]),
                None,
            ),
            (
                "the same and on again, and nobody has to rest after that",
                with(90, &[&early, &[Auto(kind, true)]]),
                Some(65 + 300 + 90),
            ),
            (
                "a program that cannot be let go in time, which waits like any failure",
                with(90, &[&[Next(kind, Reply::Stuck), Wait(300), Wait(599)]]),
                Some(65 + 300 + 600),
            ),
            (
                "the same at the first round, and nobody has to rest after that",
                vec![
                    On(kind),
                    Wait(65),
                    Next(kind, Reply::Stuck),
                    Auto(kind, true),
                    Wait(299),
                    Wait(601),
                    Next(kind, Reply::Fine),
                    Sync,
                ],
                Some(65 + 900 + 300),
            ),
            (
                "a shorter interval while it waits",
                with(600, &[&[Wait(180), Every(kind, 90)]]),
                Some(65 + 300),
            ),
            (
                "a shorter interval when that has passed",
                with(600, &[&[Wait(420), Every(kind, 90)]]),
                Some(65 + 420 + 600),
            ),
            (
                "connected again at the first step",
                with(600, &[&[Wait(30)], &anew]),
                Some(65 + 300),
            ),
            (
                "connected again when the user could ask, which is no step of the schedule",
                with(600, &[&[Wait(65)], &anew]),
                Some(65 + if kind == Claude { 300 } else { 65 + 300 }),
            ),
            (
                "connected again at the third step",
                with(600, &[&[Wait(1200), Wait(30)], &anew]),
                Some(65 + 1200 + 1200),
            ),
            (
                "off and on changes nothing",
                with(600, &[&[Wait(30)], &again, &[Relocate(kind)]]),
                Some(65 + 600),
            ),
            (
                "not signed in, which turning it on does not end",
                with(90, &[&[Next(kind, Reply::Login), Wait(300)], &anew, &again]),
                None,
            ),
            (
                "a program that is gone, which turning it on does not end",
                with(
                    90,
                    &[
                        &[Program(kind, false), Wait(300), Program(kind, true)],
                        &again,
                    ],
                ),
                None,
            ),
        ]
    }

    #[test]
    fn what_was_wrong_once_and_every_example_is_due_when_the_rules_say() {
        std::thread::scope(|scope| {
            for kind in CliKind::ALL {
                scope.spawn(move || {
                    let pcs = pcs(&format!("due-{}", kind.key()));
                    for (name, ops, due) in known(kind) {
                        let account = check(&pcs, &ops);
                        let account = account
                            .unwrap_or_else(|(at, what)| panic!("{name}: step {at}: {what}"));
                        let found = account.clis[kind as usize].due();
                        assert_eq!(found, due.map(|due| due * SECOND), "{kind:?}: {name}");
                    }
                });
            }
        });
    }

    /// The CLI, what asks it and with which start, what it answers, and what else happens where.
    type Case = ((CliKind, Request, bool), Reply, Gap, Meanwhile);

    /// One request with something else in one of its gaps, and what comes before and after it.
    fn with_a_gap(((kind, request, auto), reply, gap, other): Case) -> Vec<Do> {
        // The others are connected as well, and are asked along with it by a sync.
        let mut ops: Vec<_> = CliKind::ALL.into_iter().map(Do::On).collect();
        ops.push(Do::Pass(REST));
        match request {
            // One millisecond too early, or just in time.
            Request::Connect => ops.extend([
                Do::Pass(-i64::from(auto)),
                Do::Off(kind),
                Do::Next(kind, reply),
            ]),
            Request::Sync => {
                ops.extend([Do::Auto(kind, auto), Do::Pass(REST), Do::Next(kind, reply)])
            }
            // The first one comes when it has rested, and another one after the interval.
            Request::Schedule(_) if auto => {
                ops.extend([Do::Sync, Do::Next(kind, reply), Do::Auto(kind, true)]);
                ops.push(Do::Pass(62_000));
            }
            Request::Schedule(_) => {
                ops.extend([Do::Auto(kind, true), Do::Next(kind, reply)]);
                ops.push(Do::Pass(297_000));
            }
        }
        ops.push(Do::During(request, kind, gap, other));
        // Nothing of it may come out later.
        ops.extend([Do::Folder(false), Do::Next(kind, Reply::Fine)]);
        ops.extend([Do::Pass(64_990), Do::Wait(2), Do::Other]);
        ops.extend([
            Do::Pass(230_000),
            Do::Wait(8),
            Do::Pass(290_000),
            Do::Wait(14),
        ]);
        // It goes on only with what is saved, and after a success of the user's own.
        ops.extend([Do::Restart, Do::Source(ClaudeSource::Cli), Do::On(kind)]);
        ops.extend([
            Do::Auto(kind, true),
            Do::Pass(REST),
            Do::Sync,
            Do::Pass(299_000),
        ]);
        ops.push(Do::Wait(2));
        ops
    }

    /// What has slipped into a gap once: with one more run, or without the stop that belongs to it.
    #[test]
    fn what_has_slipped_in_once_does_not_any_more() {
        let mut cases = Vec::new();
        for kind in TWO_CLIS {
            // Connected one millisecond too early, and the permit is used when it is late enough.
            for gap in [Gap::Confirmed, Gap::Shown, Gap::Told] {
                for other in [Meanwhile::Moment, Meanwhile::Minute] {
                    cases.push(((kind, Request::Connect, true), Reply::Fine, gap, other));
                }
            }
            // Allowed for one program, and then the user has picked another one. Or something was in
            // the way, and is gone again when the permit is used.
            for gap in [
                Gap::Confirmed,
                Gap::Shown,
                Gap::Told,
                Gap::Handed,
                Gap::Checked,
            ] {
                for other in [
                    Meanwhile::PickOther,
                    Meanwhile::BlockAndFree,
                    Meanwhile::Again,
                ] {
                    cases.push(((kind, Request::Connect, false), Reply::Fine, gap, other));
                }
            }
        }
        // It ends with a reason to stop, while the user changes to the status line.
        for reply in [Reply::Blocked, Reply::Login, Reply::Child] {
            for gap in [Gap::Answered, Gap::Saving, Gap::Noted] {
                for other in [Meanwhile::Switch, Meanwhile::SwitchAndBack, Meanwhile::Off] {
                    for auto in [false, true] {
                        cases.push(((Claude, Request::Sync, auto), reply, gap, other));
                    }
                }
            }
        }
        // Something unexpected was there before the program ran, and nobody waits for it any more.
        for kind in CliKind::ALL {
            for gap in [Gap::Made, Gap::Ready, Gap::Reaping, Gap::Answered] {
                for other in [
                    Meanwhile::Relocate,
                    Meanwhile::PickOther,
                    Meanwhile::Block,
                    Meanwhile::BlockAndFree,
                    Meanwhile::AutoOff,
                    Meanwhile::AutoAgain,
                    Meanwhile::Longer,
                    Meanwhile::Again,
                ] {
                    let request = Request::Schedule(6);
                    cases.push(((kind, request, false), Reply::Early, gap, other));
                }
            }
        }
        // Each of them with the schedule looked at before and after the change is dealt with.
        let twice: Vec<_> = cases.into_iter().flat_map(|case| [case, case]).collect();
        run_gaps(&twice, "once");
    }

    /// Every gap, everything else, every CLI, every reason and seven kinds of answers. With
    /// `TOKUSA_GAP_TABLE`, the results are written to that file.
    #[test]
    fn nothing_slips_into_a_gap() {
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for (request, auto) in [
                (Request::Connect, false),
                (Request::Connect, true),
                (Request::Sync, false),
                (Request::Sync, true),
                (Request::Schedule(6), true),
                (Request::Schedule(6), false),
            ] {
                if (kind, request) == (Claude, Request::Connect) {
                    continue;
                }
                for reply in [
                    Reply::Fine,
                    Reply::Child,
                    Reply::Early,
                    Reply::Login,
                    Reply::Fails,
                    Reply::Blocked,
                    Reply::Stuck,
                ] {
                    for gap in GAPS {
                        for other in MEANWHILE {
                            let is_confirmed = gap == Gap::Confirmed;
                            // Nothing is asked then, so that is where it ends.
                            let is_early = (request, auto) == (Request::Connect, true);
                            if is_early && (gap > Gap::Told || reply != Reply::Fine) {
                                continue;
                            }
                            let switches = matches!(
                                other,
                                Meanwhile::Switch
                                    | Meanwhile::SwitchAndBack
                                    | Meanwhile::SwitchSync
                            );
                            // Then it never runs, and nothing waits to be saved.
                            if reply == Reply::Stuck && matches!(gap, Gap::Running | Gap::Saving) {
                                continue;
                            }
                            if (reply, gap) == (Reply::Early, Gap::Running) {
                                continue;
                            }
                            if (!is_confirmed || request == Request::Connect)
                                && (!switches || kind == Claude)
                            {
                                cases.push(((kind, request, auto), reply, gap, other));
                            }
                        }
                    }
                }
            }
        }
        // Every so many of them, spread over all kinds. All of them take minutes.
        let one_of = setting("TOKUSA_GAP_ONE_OF").unwrap_or(61) as usize;
        let from = setting("TOKUSA_GAP_FROM").unwrap_or(0) as usize;
        let cases: Vec<_> = cases.into_iter().skip(from).step_by(one_of).collect();
        run_gaps(&cases, "gap");
    }

    fn run_gaps(cases: &[Case], pc_name: &str) {
        // They mostly wait for the disk.
        let threads = setting("TOKUSA_GAP_THREADS").unwrap_or(24) as usize;
        let (next, all) = (AtomicUsize::new(0), cases.len());
        let results: Mutex<Vec<(usize, String, Option<String>)>> = Mutex::default();
        std::thread::scope(|scope| {
            for thread in 0..threads {
                let (next, results) = (&next, &results);
                scope.spawn(move || {
                    let [pc, _] = pcs(&format!("{pc_name}-{thread}"));
                    loop {
                        let n = next.fetch_add(1, Ordering::SeqCst);
                        let Some(&(request, reply, gap, other)) = cases.get(n) else {
                            break;
                        };
                        let ops = with_a_gap((request, reply, gap, other));
                        // The schedule may be looked at before or after a change is dealt with.
                        let app = App::new(pc.clone(), n % 2 == 1, false);
                        let result = check_apps([app], &ops);
                        let (kind, why, auto) = request;
                        let name = format!(
                            "{} | {why:?} {auto} | {reply:?} | {gap:?} | {other:?}",
                            kind.key()
                        );
                        let wrong = result.err().map(|(at, what)| format!("step {at}: {what}"));
                        results.lock().unwrap().push((n, name, wrong));
                    }
                });
            }
        });
        let mut results = results.into_inner().unwrap();
        results.sort();
        assert_eq!(results.len(), all);
        let wrong = results.iter().filter(|(.., wrong)| wrong.is_some());
        let wrong: Vec<_> = wrong.collect();
        if let Some(file) = std::env::var_os("TOKUSA_GAP_TABLE") {
            let mut text = format!("{all} cases, {} wrong\n", wrong.len());
            for (n, name, wrong) in &results {
                let result = wrong.as_deref().unwrap_or("ok");
                let _ = writeln!(text, "{n} | {name} | {result}");
            }
            fs::write(file, text).unwrap();
        }
        let first: Vec<_> = wrong.iter().take(6).collect();
        assert!(wrong.is_empty(), "{} of {all}: {first:#?}", wrong.len());
    }

    /// One thing that happens, or how far the request has come by then. None if it is over.
    #[derive(Clone, Debug)]
    enum Event {
        Do(Vec<Do>),
        At(Option<Gap>),
    }

    /// Some things of which the order is not known, except within each chain.
    struct Bundle {
        kind: CliKind,
        request: Request,
        /// What comes before all of it.
        before: Vec<Do>,
        chains: Vec<Vec<Event>>,
        /// The first change after the request is slowly saved.
        is_slow: bool,
    }

    impl Bundle {
        /// Every order that there is, as the numbers of the chains. The first one is about the request.
        /// Only what comes before a connection makes a difference for it.
        fn orders(&self) -> Vec<Vec<usize>> {
            fn go_on(left: &mut [usize], order: &mut Vec<usize>, all: &mut Vec<Vec<usize>>) {
                if left.iter().all(|left| *left == 0) {
                    all.push(order.clone());
                }
                for i in 0..left.len() {
                    if left[i] > 0 {
                        left[i] -= 1;
                        order.push(i);
                        go_on(left, order, all);
                        order.pop();
                        left[i] += 1;
                    }
                }
            }
            let mut left: Vec<_> = self.chains.iter().map(Vec::len).collect();
            let (mut first, mut all) = (Vec::new(), Vec::new());
            let is_asked = matches!(self.chains[0][0], Event::At(_));
            if is_asked && self.request != Request::Connect {
                left[0] -= 1;
                first.push(0);
            }
            go_on(&mut left, &mut first, &mut all);
            all
        }

        fn events(&self, order: &[usize]) -> Vec<Event> {
            let mut chains: Vec<_> = self.chains.iter().map(|chain| chain.iter()).collect();
            let next = |&i: &usize| chains[i].next().unwrap().clone();
            order.iter().map(next).collect()
        }

        /// The steps of one order. None if it cannot be: something else has ended the request before
        /// it came as far as that.
        fn steps(&self, events: &[Event]) -> Option<Vec<Do>> {
            let kind = self.kind;
            let (mut ops, mut gaps) = (self.before.clone(), Vec::new());
            let mut at = None;
            let is_asked = events.iter().any(|event| matches!(event, Event::At(_)));
            let mut is_over = !is_asked;
            let mut is_slow = self.is_slow;
            for event in events {
                match event {
                    Event::At(Some(gap)) => at = Some(*gap),
                    Event::At(None) => {
                        let gaps: &'static [_] = Box::leak(std::mem::take(&mut gaps).into());
                        ops.push(Do::Through(self.request, kind, gaps));
                        is_over = true;
                    }
                    Event::Do(steps) => match at.filter(|_| !is_over) {
                        // Nothing runs then.
                        None if matches!(steps[..], [Do::Alarm(_)]) => return None,
                        None => ops.extend(steps),
                        Some(gap) => {
                            for &step in steps {
                                let is_first = std::mem::take(&mut is_slow);
                                // For one that has begun this is `Gap::Saving`.
                                if is_first && gap > Gap::Ready {
                                    return None;
                                }
                                // It is over before anything else is done.
                                if self.is_slow && gaps.last().is_some_and(|(at, _)| *at != gap) {
                                    return None;
                                }
                                gaps.push(match is_first {
                                    true => (gap, Do::Slowly(Box::leak(Box::new(step)))),
                                    false => (gap, step),
                                });
                            }
                        }
                    },
                }
            }
            // It would be the same as without that.
            if is_slow && self.is_slow {
                return None;
            }
            let mut account = Account::new();
            for &op in &ops {
                if let Do::Through(_, _, gaps) = op {
                    // It has run by then, or it never will.
                    let is_early = |(gap, step): &(Gap, Do)| {
                        matches!(step, Do::Alarm(_)) && !matches!(gap, Gap::Running | Gap::Reaping)
                    };
                    if gaps.iter().any(is_early) {
                        return None;
                    }
                }
                account.act(op);
                if let Do::Through(_, _, gaps) = op {
                    if account.cards.len() != gaps.len() {
                        return None;
                    }
                }
            }
            // The other rules are the same after it, whatever the order was.
            ops.extend([
                Do::Folder(false),
                Do::Next(kind, Reply::Fine),
                Do::Source(ClaudeSource::Cli),
                Do::On(kind),
                Do::Look(64_999),
                Do::Sync,
                Do::Look(1),
                Do::Sync,
                Do::Auto(kind, true),
                Do::Look(64_999),
                Do::Look(1),
            ]);
            Some(ops)
        }
    }

    /// Every order of all these bundles, for two apps each: one looks at the schedule before it deals
    /// with a change, and one after that. `TOKUSA_GAP_ONE_OF` and the others are as for the gaps.
    fn run_bundles(name: &str, bundles: &[Bundle]) {
        let (mut cases, mut impossible) = (Vec::new(), 0);
        for bundle in bundles {
            for order in bundle.orders() {
                let events = bundle.events(&order);
                match bundle.steps(&events) {
                    Some(ops) => cases.push((bundle, events, ops)),
                    None => impossible += 1,
                }
            }
        }
        let possible = cases.len();
        let one_of = setting("TOKUSA_GAP_ONE_OF").unwrap_or(1499) as usize;
        let from = setting("TOKUSA_GAP_FROM").unwrap_or(0) as usize;
        let cases: Vec<_> = cases.into_iter().skip(from).step_by(one_of).collect();
        let threads = setting("TOKUSA_GAP_THREADS").unwrap_or(12) as usize;
        let next = AtomicUsize::new(0);
        let wrong: Mutex<Vec<(usize, String)>> = Mutex::default();
        let checked = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for thread in 0..threads {
                let (next, cases, wrong, checked) = (&next, &cases, &wrong, &checked);
                scope.spawn(move || {
                    let pcs = pcs(&format!("{name}-{thread}"));
                    loop {
                        let n = next.fetch_add(1, Ordering::SeqCst);
                        let Some((bundle, events, ops)) = cases.get(n) else {
                            break;
                        };
                        let result = check(&pcs, ops);
                        checked.fetch_add(1, Ordering::SeqCst);
                        let Err((_, what)) = result else {
                            continue;
                        };
                        // What is still wrong without the others.
                        let (mut events, mut what) = (events.clone(), what);
                        for i in (0..events.len()).rev() {
                            let mut fewer = events.clone();
                            if matches!(fewer.remove(i), Event::At(_)) {
                                continue;
                            }
                            let Some(ops) = bundle.steps(&fewer) else {
                                continue;
                            };
                            if let Err((_, now)) = check(&pcs, &ops) {
                                (events, what) = (fewer, now);
                            }
                        }
                        let (kind, request) = (bundle.kind, bundle.request);
                        let (before, slow) = (&bundle.before, bundle.is_slow);
                        let text = format!(
                            "{kind:?} {request:?} after {before:?}, slowly saved {slow}: {events:?}"
                        );
                        wrong.lock().unwrap().push((n, format!("{text}: {what}")));
                    }
                });
            }
        });
        let (mut wrong, checked) = (wrong.into_inner().unwrap(), checked.into_inner());
        wrong.sort();
        let left_out = possible - checked;
        let text = format!(
            "{name}: {possible} orders are possible and {impossible} are not, {checked} checked for two \
             apps each, {left_out} left out, {} wrong\n",
            wrong.len()
        );
        if let Some(file) = std::env::var_os("TOKUSA_GAP_TABLE") {
            let mut text = text.clone();
            for (n, wrong) in &wrong {
                let _ = writeln!(text, "{n} | {wrong}");
            }
            fs::write(Path::new(&file).with_extension(format!("{name}.txt")), text).unwrap();
        }
        let first: Vec<_> = wrong.iter().take(3).collect();
        assert!(wrong.is_empty(), "{text}{first:#?}");
        assert!(checked > 0);
    }

    fn one(op: Do) -> Event {
        Event::Do(vec![op])
    }

    fn reaches(gaps: &[Gap]) -> Vec<Event> {
        let gaps = gaps.iter().map(|&gap| Event::At(Some(gap)));
        gaps.chain([Event::At(None)]).collect()
    }

    /// What asks this one next, and what comes before that.
    fn asked_by(kind: CliKind, by_user: bool, reply: Reply) -> (Request, Vec<Do>) {
        let mut before = vec![Do::Connected];
        if by_user {
            before.push(Do::Next(kind, reply));
            return (Request::Sync, before);
        }
        before.extend([Do::Auto(kind, true), Do::Next(kind, reply)]);
        before.push(Do::Pass(299_000));
        (Request::Schedule(1), before)
    }

    /// After the first timeout of the schedule, everything that could move the next request, and one
    /// millisecond before and at each moment that counts.
    #[test]
    fn whatever_comes_while_it_waits_to_ask_once_more() {
        let mut bundles = Vec::new();
        for kind in CliKind::ALL {
            for (interval, other) in [(90, 600), (600, 90)] {
                for reply in [Reply::Fails, Reply::Late] {
                    let mut before = vec![Do::Connected];
                    before.extend([Do::Every(kind, interval), Do::Next(kind, Reply::Late)]);
                    before.extend([Do::Auto(kind, true), Do::Next(kind, reply)]);
                    let anew = [Do::Off(kind), Do::On(kind), Do::Auto(kind, true)];
                    bundles.push(Bundle {
                        kind,
                        request: Request::Sync,
                        before,
                        chains: vec![
                            [64_999, 1, 24_999, 1].map(|ms| one(Do::Look(ms))).into(),
                            vec![one(Do::Every(kind, other))],
                            vec![Event::Do(vec![Do::Auto(kind, false), Do::Auto(kind, true)])],
                            vec![Event::Do(anew.into())],
                            vec![one(Do::Sync)],
                        ],
                        is_slow: false,
                    });
                }
            }
        }
        run_bundles("quick", &bundles);
    }

    #[test]
    fn whatever_comes_while_it_is_being_connected() {
        let mut bundles = Vec::new();
        for kind in CliKind::ALL {
            let other = CliKind::ALL[(kind as usize + 1) % 3];
            // Connecting Claude asks nothing.
            let gaps: &[Gap] = match kind {
                Claude => &[Gap::Confirmed],
                _ => &[Gap::Confirmed, Gap::Shown],
            };
            bundles.push(Bundle {
                kind,
                request: Request::Connect,
                before: Vec::new(),
                chains: vec![
                    reaches(gaps),
                    vec![one(Do::Litter(true)), one(Do::Litter(false))],
                    vec![one(Do::Cancel(kind))],
                    vec![one(Do::Relocate(kind))],
                    vec![one(Do::On(other))],
                    vec![one(Do::Check)],
                ],
                is_slow: false,
            });
        }
        run_bundles("connect", &bundles);
    }

    #[test]
    fn whatever_takes_it_back_before_it_runs() {
        let mut bundles = Vec::new();
        for kind in CliKind::ALL {
            for by_user in [false, true] {
                for is_slow in [false, true] {
                    let (request, before) = asked_by(kind, by_user, Reply::Fine);
                    let gaps = [
                        Gap::Checked,
                        Gap::Making,
                        Gap::Made,
                        Gap::Ready,
                        Gap::Running,
                        Gap::Reaping,
                    ];
                    let mut chains = vec![
                        reaches(&gaps),
                        vec![one(Do::Off(kind)), one(Do::On(kind))],
                        vec![one(Do::PickOther(kind))],
                    ];
                    if kind == Claude {
                        let there = one(Do::Source(ClaudeSource::Statusline));
                        chains.push(vec![there, one(Do::Source(ClaudeSource::Cli))]);
                    }
                    if !is_slow {
                        chains.push(vec![one(Do::Other)]);
                    }
                    bundles.push(Bundle {
                        kind,
                        request,
                        before,
                        chains,
                        is_slow,
                    });
                }
            }
        }
        run_bundles("cancel", &bundles);
    }

    #[test]
    fn whatever_comes_while_windows_ends_it() {
        let mut bundles = Vec::new();
        for kind in CliKind::ALL {
            for by_user in [false, true] {
                for reply in [Reply::Fine, Reply::Late, Reply::Unseen] {
                    let (request, before) = asked_by(kind, by_user, reply);
                    bundles.push(Bundle {
                        kind,
                        request,
                        before,
                        chains: vec![
                            reaches(&[Gap::Reaping]),
                            vec![one(Do::Off(kind)), one(Do::On(kind))],
                            vec![one(Do::Auto(kind, true))],
                            vec![one(Do::Sync)],
                            vec![one(Do::Look(2_999)), one(Do::Look(1))],
                        ],
                        is_slow: false,
                    });
                }
            }
        }
        run_bundles("end", &bundles);
    }

    #[test]
    fn whatever_comes_with_an_unexpected_program() {
        let mut bundles = Vec::new();
        for kind in CliKind::ALL {
            for reply in [Reply::Fine, Reply::Fails, Reply::Unseen] {
                let (request, before) = asked_by(kind, false, reply);
                bundles.push(Bundle {
                    kind,
                    request,
                    before,
                    chains: vec![
                        reaches(&[Gap::Running, Gap::Reaping, Gap::Answered]),
                        vec![one(Do::Alarm(kind)), one(Do::Alarm(kind))],
                        vec![one(Do::Off(kind)), one(Do::On(kind))],
                        vec![one(Do::Auto(kind, true))],
                        vec![one(Do::Look(3_000))],
                    ],
                    is_slow: false,
                });
            }
        }
        run_bundles("alarm", &bundles);
    }

    #[test]
    fn random_orders_keep_the_schedule() {
        let seed = setting("TOKUSA_RANDOM_SEED").unwrap_or(20_261_227);
        let runs = setting("TOKUSA_RANDOM_RUNS").unwrap_or(60);
        let from = setting("TOKUSA_RANDOM_FROM").unwrap_or(0);
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let next = AtomicUsize::new(0);
        let failures: Mutex<Vec<String>> = Mutex::default();
        let counts: Mutex<BTreeMap<&str, usize>> = Mutex::default();
        std::thread::scope(|scope| {
            for thread in 0..threads.min(12) {
                let (next, failures, counts) = (&next, &failures, &counts);
                scope.spawn(move || {
                    let pcs = pcs(&format!("when-{thread}"));
                    loop {
                        let n = next.fetch_add(1, Ordering::SeqCst) as u64;
                        if n >= runs {
                            break;
                        }
                        let mut ops = random(seed, from + n);
                        match check(&pcs, &ops) {
                            Ok(account) => {
                                let mut counts = counts.lock().unwrap();
                                for (what, n) in account.counts {
                                    *counts.entry(what).or_default() += n;
                                }
                            }
                            Err((at, problem)) => {
                                let sort =
                                    |problem: &str| problem.split(':').next().map(String::from);
                                let kind = sort(&problem);
                                ops.truncate(at + 1);
                                for i in (0..ops.len()).rev() {
                                    let mut fewer = ops.clone();
                                    fewer.remove(i);
                                    if check(&pcs, &fewer).is_err_and(|(_, now)| sort(&now) == kind)
                                    {
                                        ops = fewer;
                                    }
                                }
                                let (_, problem) = check(&pcs, &ops).err().unwrap();
                                let n = from + n;
                                let text = format!("order {n}: {problem}\n  shortest: {ops:?}");
                                failures.lock().unwrap().push(text);
                            }
                        }
                    }
                });
            }
        });
        let (failures, counts) = (failures.into_inner().unwrap(), counts.into_inner().unwrap());
        if let Some(file) = std::env::var_os("TOKUSA_RANDOM_REPORT") {
            let failed = failures.len();
            let mut text = format!("seed {seed}, from {from}, {runs} orders of the schedule, {failed} failed\n{counts:#?}\n");
            for failure in &failures {
                let _ = writeln!(text, "{failure}");
            }
            fs::write(Path::new(&file).with_extension("schedule.txt"), text).unwrap();
        }
        let first = failures.iter().take(5).cloned().collect::<Vec<_>>();
        assert!(
            failures.is_empty(),
            "{} failed:\n{}",
            failures.len(),
            first.join("\n")
        );
        // Whatever it is about has really happened.
        if runs >= 60 {
            assert_eq!(counts.len(), 18, "{counts:?}");
        }
    }
}
