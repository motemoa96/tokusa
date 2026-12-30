mod antigravity;
mod claude;
mod codex;
mod held;
mod job;
mod process;
mod timing;

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, Notify};
use tokusa_lib::claude_limits::LimitsFile;
use tokusa_lib::settings_file::{ClaudeSource, CliSetup};

use self::timing::{Counter, Gate, Moment, Now, Run, Runs, Timing};
use crate::cli_paths::{CliKind, CliLocation};
use crate::diagnostics::{Log, Track};
use crate::models::{
    freshness, now_ms, FetchError, Freshness, Observation, ServiceId, ServiceStatus, ServiceView,
    SyncChoice, SyncPhase, SyncState, UsageSnapshot, UsageWindow, WindowAvailability,
};
use crate::settings::Outcome;
use crate::state::QueryPermit;

#[cfg(test)]
pub use claude::read as read_claude;
#[cfg(test)]
pub use process::tests as process_tests;
pub use process::{ChoiceResult, ConnectError, Places};
#[cfg(test)]
pub use tests::{all_gone, pause, PAUSE};
#[cfg(test)]
pub use timing::Run as ServiceRun;

/// One request, from the start of the CLI until all of its processes have ended by themselves.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
/// How long whoever looks all the time may miss a change.
const LOOK_MS: i64 = 1000;
/// By how much two readings of the clock and the counter may differ without the clock being set.
const CLOCK_NOISE_MS: i64 = 50;

pub enum Provider {
    Claude(LimitsFile),
    Cli(CliKind, Arc<Places>),
    /// Does nothing at all.
    #[cfg(test)]
    NotConnected,
    #[cfg(test)]
    Fake(tests::Fake),
    #[cfg(test)]
    Watched(tests::Watched),
    #[cfg(test)]
    Staged(tests::Staged),
}

impl Provider {
    /// `run` is over as soon as it is dropped.
    async fn fetch(&self, now_ms: i64, run: Option<Run>) -> Result<Observation, FetchError> {
        if let Some(run) = &run {
            run.lasts(REQUEST_LIMIT);
        }
        match self {
            #[cfg(test)]
            Self::NotConnected => Err(FetchError::Disabled),
            Self::Claude(file) => {
                let file = file.clone();
                tokio::task::spawn_blocking(move || claude::read(&file, now_ms))
                    .await
                    .unwrap_or(Err(FetchError::Unavailable))
            }
            Self::Cli(kind, places) => {
                let run = run.ok_or(FetchError::Disabled)?;
                let deadline = places.now() + REQUEST_LIMIT;
                process::run(places.clone(), *kind, deadline, run).await
            }
            #[cfg(test)]
            Self::Fake(fake) => {
                if run.as_ref().is_some_and(|run| !run.start()) {
                    return Err(FetchError::Disabled);
                }
                let result = fake.fetch(now_ms).await;
                if let Some(run) = run {
                    run.end(result.err());
                }
                result
            }
            #[cfg(test)]
            Self::Watched(watched) => {
                let result = watched(now_ms, run.as_ref());
                if let Some(run) = run {
                    run.end(result.err());
                }
                result
            }
            #[cfg(test)]
            Self::Staged(staged) => tests::run_staged(staged.clone(), run.unwrap()).await,
        }
    }

    /// Where its program is, if it runs one.
    fn location(&self) -> Option<CliLocation> {
        match self {
            Self::Cli(kind, places) => places.location(*kind),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Manual,
    Scheduled,
    /// The user has just connected this service. Asks it once, now or never.
    Connected,
    /// Asks whatever a change of the settings has made due.
    SettingsChange,
    /// Looks at what costs nothing and takes no time. Nobody notices unless something is new.
    Poll,
}

/// What the settings allow. `revision` grows with every policy made, so that a request that was
/// waiting cannot bring back settings the user has changed since.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Policy {
    pub revision: u64,
    pub allowed: bool,
    /// Not allowed only because the settings were damaged, which a sync by the user ends.
    pub resumable: bool,
    pub enabled: [bool; 3],
    pub shown: [bool; 3],
    /// Where the numbers of Claude come from. Only its CLI is ever asked.
    pub claude_source: ClaudeSource,
    /// Connected, but without a location to run yet. Nothing is started for these.
    pub waiting: [Option<CliSetup>; 3],
    /// Which services are asked again by themselves, and how long after the last request.
    pub auto: [bool; 3],
    pub interval_ms: [i64; 3],
    /// Not asked by itself until a request made by the user succeeds.
    pub held: [bool; 3],
}

impl Policy {
    fn lets(&self, i: usize) -> bool {
        self.allowed && self.enabled[i] && self.waiting[i].is_none()
    }

    /// Whether this is Claude, asked through its CLI.
    fn runs_claude(&self, i: usize) -> bool {
        i == ServiceId::Claude as usize && self.claude_source == ClaudeSource::Cli
    }

    /// Whether a program is run for it.
    fn runs_cli(&self, i: usize) -> bool {
        !self.reads_claude(i)
    }

    /// Whether this is Claude, as its status line tells it.
    fn reads_claude(&self, i: usize) -> bool {
        i == ServiceId::Claude as usize && self.claude_source == ClaudeSource::Statusline
    }
}

/// What has to change on this PC before a CLI can be run at all.
fn is_obstacle(error: FetchError) -> bool {
    matches!(
        error,
        FetchError::MissingCli
            | FetchError::PathChanged
            | FetchError::EnvironmentUnsupported
            | FetchError::Unsupported
            | FetchError::TrafficRestricted
    )
}

/// The request that a service is busy with. That is over at the latest when nobody has the gate any
/// longer, however that came about.
struct Request {
    gate: Weak<Gate>,
    /// What it was really allowed for, whoever came first.
    trigger: Trigger,
    /// Dropped together with this, which ends whatever still runs for it.
    _cancel: oneshot::Sender<()>,
}

#[derive(Default)]
struct Slot {
    /// Grows when the service is disconnected. A result of an older generation is dropped.
    generation: u64,
    request: Option<Request>,
    /// Holds scheduled requests back until one made by the user succeeds, before the settings know
    /// and also if they never will.
    held: bool,
    /// The same after an unexpected program, until the user turns the automatic refresh on again.
    turned_off: bool,
    /// To be told to the settings.
    outcome: Option<Outcome>,
    /// The same about an unexpected program, which nothing that comes later takes back.
    unexpected: Option<Outcome>,
    timing: Timing,
    /// The automatic refresh was turned on, or was on at the start, and nothing has run since. Never
    /// while the schedule has stopped.
    first: bool,
    /// When a CLI was asked last, by the counter. The interval counts from there.
    from: Option<i64>,
    observation: Option<Observation>,
    /// Of the status line only: when the last value was received that is known here, and None before the
    /// file was ever read. `Some(None)` if there was nothing in it.
    received: Option<Option<i64>>,
    availability: WindowAvailability,
    error: Option<FetchError>,
    sync: SyncState,
}

impl Slot {
    fn take_outcomes(&mut self) -> [Option<Outcome>; 2] {
        [self.unexpected.take(), self.outcome.take()]
    }

    /// Asked, or allowed to be asked and not yet begun.
    fn is_running(&self) -> bool {
        self.gate().is_some()
    }

    fn gate(&self) -> Option<Arc<Gate>> {
        self.request.as_ref()?.gate.upgrade()
    }

    /// What it was allowed for is no longer so. If nothing has begun, nothing ever will, and it is as
    /// if nobody had asked. A process that was made for it still has to go before the next one, and an
    /// unexpected one beside it still counts. False if something runs already.
    fn void(&mut self) -> bool {
        let is_void = self.gate().is_none_or(|gate| gate.void());
        if is_void {
            self.request = None;
        }
        is_void
    }

    /// There is an unexpected program, so nothing is asked by itself until the user turns that on again.
    /// `was_held` if the settings hold it back already.
    fn turn_off(&mut self, was_held: bool) {
        self.turned_off = true;
        self.first = false;
        self.held = was_held || self.outcome == Some(Outcome::Held);
        self.unexpected = Some(Outcome::TurnedOff);
        self.error = Some(FetchError::UnexpectedChild);
    }

    /// `policy` tells whether the settings hold it back already.
    fn finish(
        &mut self,
        i: usize,
        result: Result<Observation, FetchError>,
        policy: &Policy,
        now_ms: i64,
    ) {
        let (was_held, reads) = (policy.held[i], policy.reads_claude(i));
        let runs = policy.runs_claude(i);
        match result {
            // What the status line has received says nothing about the CLI.
            _ if reads => {}
            Ok(_) => {
                self.held = false;
                self.outcome = Some(Outcome::Lifted);
            }
            // `turn_off` has told that, maybe long before the end.
            Err(FetchError::UnexpectedChild) => {}
            Err(error) => {
                self.held |= needs_user(error, runs) || was_held;
                if self.held {
                    self.outcome = Some(Outcome::Held);
                }
            }
        }
        let phase = match result {
            Ok(new) if reads => self.receive(new.observed_at_ms, now_ms),
            Ok(new) if self.observation == Some(new) => SyncPhase::Unchanged,
            Ok(_) => SyncPhase::Updated,
            Err(FetchError::Disabled) => SyncPhase::Idle,
            Err(FetchError::Limited { .. }) => SyncPhase::Limited,
            Err(_) => SyncPhase::Failed,
        };
        self.sync = SyncState {
            phase,
            completed_at_ms: Some(now_ms),
            ..SyncState::default()
        };
        self.error = result.err();
        self.availability = WindowAvailability::default();
        match result {
            Ok(new) => {
                self.availability = new.availability;
                // Without its values, a time that was in the future says nothing until the next look.
                let is_known = |&at: &i64| !reads || at <= now_ms;
                self.observation = Some(Observation {
                    observed_at_ms: new.observed_at_ms.filter(is_known),
                    ..new
                });
            }
            // The account may have changed, so its numbers must not stay on screen.
            Err(FetchError::AuthRequired | FetchError::Withheld | FetchError::Disabled) => {
                self.observation = None;
            }
            // Neither says whose limits the earlier ones were, or they are over.
            Err(FetchError::LimitsUnavailable | FetchError::NoData) if runs => {
                self.observation = None;
            }
            Err(_) => {}
        }
    }

    /// The CLI could not even be started now, or could be again. Nothing was asked. It means the
    /// same for the schedule as if a request had found it.
    fn set_obstacle(&mut self, obstacle: Option<FetchError>, runs_claude: bool) {
        let known = self.error.filter(|&error| is_obstacle(error));
        if obstacle == known {
            return;
        }
        self.error = obstacle;
        self.sync.phase = match (obstacle, known) {
            (Some(_), _) => SyncPhase::Failed,
            (None, Some(FetchError::EnvironmentUnsupported)) => SyncPhase::Cleared,
            (None, _) => SyncPhase::Idle,
        };
        if obstacle.is_some_and(|error| needs_user(error, runs_claude)) {
            self.held = true;
            self.first = false;
            self.outcome = Some(Outcome::Held);
        }
    }

    /// Whether Claude has sent something since the last look. That a limit has reset, that the
    /// clock was set, or that the app has just started is no news from Claude. A time in the
    /// future is remembered as well, but there is nothing to show for it.
    fn receive(&mut self, received_at_ms: Option<i64>, now_ms: i64) -> SyncPhase {
        let known = self.received;
        self.received = Some(received_at_ms.or(known.flatten()));
        let is_hidden = received_at_ms.is_some_and(|at| at > now_ms);
        if known.is_some() && self.received != known && !is_hidden {
            SyncPhase::Updated
        } else {
            SyncPhase::Unchanged
        }
    }

    /// If the clock was set back, nothing was done in the future.
    fn set_clock(&mut self, now_ms: i64) {
        self.sync.completed_at_ms = self.sync.completed_at_ms.map(|at| at.min(now_ms));
    }

    /// Whether something else has to be done before its program can be run. The user is not told to
    /// ask then, and nothing asks.
    fn is_blocked(&self, policy: &Policy, i: usize) -> bool {
        let must_choose = policy.waiting[i] == Some(CliSetup::ChooseRequired);
        policy.runs_cli(i) && (must_choose || self.error.is_some_and(is_obstacle))
    }

    /// Whether a request may be made at all, if the time for it has come.
    fn is_allowed(&self, policy: &Policy, i: usize) -> bool {
        policy.lets(i) && !self.is_blocked(policy, i)
    }

    /// Whether a sync by the user would lead to one. It may resume queries and look for the program.
    fn is_syncable(&self, policy: &Policy, i: usize) -> bool {
        let can_resume = policy.allowed || policy.resumable;
        can_resume && policy.enabled[i] && !self.is_blocked(policy, i)
    }

    /// When it is asked by itself, which may have come already. None if it is not. This is the only
    /// place that says so, and it depends on nothing but what is true now.
    fn due(&self, policy: &Policy, i: usize, times: &Times) -> Option<Moment> {
        let at_once = Moment::Count(times.now.count);
        if !self.is_allowed(policy, i) || self.held || self.turned_off || policy.held[i] {
            return None;
        }
        if policy.reads_claude(i) {
            // Looked up once at the start. After that, `poll` sees whatever is new.
            return self.sync.completed_at_ms.is_none().then_some(at_once);
        }
        let next = match (self.timing.failure_ends(policy.interval_ms[i]), self.from) {
            (Some(failure), _) => failure,
            _ if self.first => at_once,
            (None, Some(from)) => Moment::Count(from + policy.interval_ms[i]),
            // It is running, or nothing has turned it on yet.
            (None, None) => return None,
        };
        let next = next
            .later(self.timing.ends(policy.interval_ms[i]), &times.now)
            .later(self.free(policy, i, times), &times.now);
        policy.auto[i].then_some(next)
    }

    /// From when on the user can ask. None if there is nothing to wait for.
    fn free(&self, policy: &Policy, i: usize, times: &Times) -> Option<Moment> {
        let rest = times.next[i].filter(|_| policy.runs_cli(i));
        let free = match (rest.map(Moment::Count), self.timing.limit_ends()) {
            (Some(rest), limit) => Some(rest.later(limit, &times.now)),
            (None, limit) => limit,
        };
        free.filter(|free| free.left(&times.now) > 0)
    }

    /// Whether something is on its way that will tell more: a request, or for a CLI also one that
    /// begins right now. Not once it takes too long to end, as nobody knows when that will be.
    fn is_busy(&self, policy: &Policy, i: usize, times: &Times) -> bool {
        if times.is_late(policy, i) {
            return false;
        }
        let begins = self.first && self.is_due(policy, i, times);
        let ends = policy.runs_cli(i) && times.going[i];
        self.is_running() || ends || (policy.runs_cli(i) && begins)
    }

    fn is_due(&self, policy: &Policy, i: usize, times: &Times) -> bool {
        let due = self.due(policy, i, times);
        due.is_some_and(|due| due.left(&times.now) <= 0)
    }

    fn view(&self, policy: &Policy, i: usize, times: &Times) -> ServiceView {
        let (now_ms, busy) = (times.now.ms, self.is_busy(policy, i, times));
        let late = times.is_late(policy, i);
        let waiting = policy.waiting[i];
        // Also after a restart, when nobody has been told yet, and before what can wait.
        let missing = (waiting == Some(CliSetup::ChooseRequired)).then_some(FetchError::MissingCli);
        let known = self.error;
        let error = known
            .filter(|&error| missing.is_none() || is_obstacle(error))
            .or(missing);
        let id = ServiceId::ALL[i];
        // The clock may have been set back since then, and for Claude also before the file was read.
        let observed_at_ms = self
            .observation
            .and_then(|o| o.observed_at_ms)
            .filter(|&at| at <= now_ms);
        let mut stale = false;
        let mut visible = |window: Option<UsageWindow>| {
            window.filter(|w| {
                match freshness(
                    id,
                    policy.claude_source,
                    observed_at_ms,
                    w.reset_at_ms,
                    now_ms,
                ) {
                    Freshness::Fresh => true,
                    Freshness::Stale => {
                        stale = true;
                        true
                    }
                    Freshness::Hidden => false,
                }
            })
        };
        let five_hour = visible(self.observation.and_then(|o| o.five_hour));
        let weekly = visible(self.observation.and_then(|o| o.weekly));
        let status = match error {
            _ if late => ServiceStatus::Error,
            Some(FetchError::Disabled) => ServiceStatus::Disabled,
            Some(_) => ServiceStatus::Error,
            None if stale => ServiceStatus::Stale,
            None if five_hour.is_some() || weekly.is_some() => ServiceStatus::Ok,
            None if busy => ServiceStatus::Loading,
            None => ServiceStatus::Idle,
        };
        // While it is asked, nobody knows when it will be asked next.
        let told = |moment: Option<Moment>| {
            let known = moment.filter(|_| !busy && !late);
            known.map(|at| at.shown(&times.now))
        };
        let due = self.due(policy, i, times).filter(|_| policy.runs_cli(i));
        let phase = match self.sync.phase {
            _ if late => SyncPhase::CleanupDelayed,
            _ if busy => SyncPhase::Running,
            phase => phase,
        };
        ServiceView {
            status,
            error_code: match error {
                Some(FetchError::UnexpectedChild) => FetchError::UnexpectedChild.code(),
                _ if late => Some("cleanupDelayed"),
                _ => error.and_then(FetchError::code),
            },
            sync: SyncState {
                phase,
                completed_at_ms: self.sync.completed_at_ms.filter(|_| !late),
                retry_at_ms: told(due),
                manual_at_ms: told(self.free(policy, i, times)),
            },
            observed_at_ms,
            five_hour,
            weekly,
            window_availability: self.availability,
        }
    }
}

/// What has ended, for each service.
pub type Outcomes = [[Option<Outcome>; 2]; 3];

/// Whether the schedule stops after this until a request made by the user succeeds.
fn needs_user(error: FetchError, runs_claude: bool) -> bool {
    match error {
        FetchError::MissingCli
        | FetchError::PathChanged
        | FetchError::EnvironmentUnsupported
        | FetchError::AuthRequired => true,
        FetchError::UnsupportedResponse
        | FetchError::LimitsUnavailable
        | FetchError::InvalidData => runs_claude,
        _ => runs_claude && is_obstacle(error),
    }
}

/// What the CLIs have to wait for.
struct Times {
    now: Now,
    going: [bool; 3],
    /// Still there, although it should have ended long ago.
    late: [bool; 3],
    /// From when on they may run again, by the counter.
    next: [Option<i64>; 3],
}

impl Times {
    fn is_late(&self, policy: &Policy, i: usize) -> bool {
        policy.runs_cli(i) && self.late[i]
    }
}

/// One service that may be asked once, decided for one moment and one reason. Until this is used up
/// or dropped, the service counts as being asked. Nothing is decided again later: it only ends
/// without a run if something has changed that it was decided on.
pub struct Reserved {
    id: ServiceId,
    /// Of the connection it is for.
    generation: u64,
    /// None if the file of the status line is only looked at.
    asks: Option<Asks>,
}

struct Asks {
    gate: Arc<Gate>,
    trigger: Trigger,
    run: Option<Run>,
    cancelled: oneshot::Receiver<()>,
}

impl Reserved {
    pub fn id(&self) -> ServiceId {
        self.id
    }

    fn late(&self) -> Option<Arc<AtomicBool>> {
        self.asks.as_ref().map(|asks| asks.gate.late())
    }
}

#[derive(Default)]
struct State {
    policy: Policy,
    slots: [Slot; 3],
    last: UsageSnapshot,
    /// Of each CLI, whatever becomes of its connection.
    runs: [Runs; 3],
    /// The waits of the source of Claude that is not in use.
    other_source: Timing,
    /// How far the clock was ahead of the counter when that was last found to have changed.
    ahead: Option<i64>,
}

impl State {
    /// If the clock was set, the times that are shown go with it. The two are never read at the very
    /// same moment, and what is shown must not change because of that.
    fn times(&mut self, now_ms: i64, count: i64) -> Times {
        let ahead = now_ms - count;
        let known = self
            .ahead
            .filter(|known| (known - ahead).abs() <= CLOCK_NOISE_MS);
        let ahead = *self.ahead.insert(known.unwrap_or(ahead));
        Times {
            now: Now {
                ms: now_ms,
                count,
                ahead,
            },
            going: self.runs.each_ref().map(Runs::is_going),
            late: self.late(),
            next: self.runs.each_ref().map(Runs::next),
        }
    }

    /// Which are there for too long. One that has ended since stays so until its answer is noted, as
    /// it would seem to go on normally in between.
    fn late(&self) -> [bool; 3] {
        std::array::from_fn(|i| {
            let gate = self.slots[i].gate();
            self.runs[i].is_late() || gate.is_some_and(|gate| gate.is_late())
        })
    }

    /// What the answer to a request means for its service.
    fn finish(
        &mut self,
        i: usize,
        result: Result<Observation, FetchError>,
        trigger: Trigger,
        (now_ms, count): (i64, i64),
    ) {
        let now = self.times(now_ms, count).now;
        let (policy, slot) = (self.policy, &mut self.slots[i]);
        let is_cli = policy.runs_cli(i);
        slot.finish(i, result, &policy, now_ms);
        slot.first = false;
        slot.from = is_cli.then_some(count);
        slot.timing.finish(result.err(), is_cli, trigger, &now);
    }

    /// None if nothing is connected of what `among` names, or none of it can be asked.
    fn sync_choice(&mut self, now_ms: i64, count: i64, among: [bool; 3]) -> Option<SyncChoice> {
        let mut choice = None;
        let (times, policy) = (self.times(now_ms, count), self.policy);
        for (i, slot) in self.slots.iter_mut().enumerate().filter(|(i, _)| among[*i]) {
            slot.set_clock(now_ms);
            let is_busy = slot.is_busy(&policy, i, &times);
            if times.is_late(&policy, i) || (!is_busy && !slot.is_syncable(&policy, i)) {
                continue;
            }
            let this = match slot.free(&policy, i, &times) {
                _ if is_busy => SyncChoice::Running,
                Some(until) => SyncChoice::WaitUntil(until.shown(&times.now)),
                None => SyncChoice::Possible,
            };
            choice = Some(match (choice, this) {
                (None, this) => this,
                (Some(SyncChoice::Possible), _) | (_, SyncChoice::Possible) => SyncChoice::Possible,
                (Some(SyncChoice::WaitUntil(a)), SyncChoice::WaitUntil(b)) => {
                    SyncChoice::WaitUntil(a.min(b))
                }
                (Some(SyncChoice::WaitUntil(until)), _) | (_, SyncChoice::WaitUntil(until)) => {
                    SyncChoice::WaitUntil(until)
                }
                _ => SyncChoice::Running,
            });
        }
        choice
    }
}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
type Listener = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;

/// How a run tells that there was an unexpected program. Nobody has to wait for that run any more.
pub struct Alarm {
    /// Known already, before the end of the run.
    is_raised: AtomicBool,
    i: usize,
    /// Of the connection it is for.
    generation: u64,
    trigger: Trigger,
    clock: Clock,
    counter: Counter,
    state: Arc<Mutex<State>>,
    on_change: Listener,
}

impl Alarm {
    /// Nothing is asked by itself from now on, unless this is about an older connection. The run goes
    /// on until nothing is left of it. Counts only once.
    pub fn raise(&self) {
        let mut state = self.state.lock().unwrap();
        if self.is_raised.load(Ordering::SeqCst) || !self.turn_off(&mut state) {
            return;
        }
        drop(state);
        self.is_raised.store(true, Ordering::SeqCst);
        // To save that can take long, and ending the program does not wait for it. If there is no
        // thread for it, `show` still comes.
        let on_change = self.on_change.clone();
        let _ = std::thread::Builder::new().spawn(move || tell(&on_change));
    }

    fn turn_off(&self, state: &mut State) -> bool {
        let was_held = state.policy.held[self.i];
        let slot = &mut state.slots[self.i];
        let is_its_own = slot.generation == self.generation;
        if is_its_own {
            slot.turn_off(was_held);
        }
        is_its_own
    }

    /// Whether the connection it is for is still there.
    pub fn is_current(&self) -> bool {
        self.state.lock().unwrap().slots[self.i].generation == self.generation
    }

    /// Nothing is left of it.
    pub fn finish(&self) {
        let at = ((self.clock)(), (self.counter)());
        let mut state = self.state.lock().unwrap();
        let is_known = self.is_raised.load(Ordering::SeqCst);
        if state.slots[self.i].generation != self.generation {
            return;
        }
        if !is_known {
            self.turn_off(&mut state);
        }
        // The user may have turned it on again since it was raised, and knows about it then.
        let first = state.slots[self.i].first;
        let result = Err(FetchError::UnexpectedChild);
        state.finish(self.i, result, self.trigger, at);
        state.slots[self.i].first = first;
    }

    /// Lets the settings and the screens follow.
    pub fn show(&self) {
        tell(&self.on_change);
    }
}

fn tell(on_change: &Listener) {
    if let Some(listener) = on_change.get() {
        listener();
    }
}

/// Everything of which the screens have to follow a change that nobody has asked for.
type Shown = (i64, Option<SyncChoice>, [Option<i64>; 3], [bool; 3]);

/// What was there at the last look, for whoever looks every second.
#[derive(Default)]
pub struct ShownWatch(Option<Shown>);

impl ShownWatch {
    /// Whether the screens have to be drawn again. Always at the first look: what they show is
    /// from before it, and something may have ended since.
    pub fn has_changed(&mut self, now: Shown) -> bool {
        self.0.replace(now) != Some(now)
    }
}

pub struct UsageAggregator {
    providers: [Provider; 3],
    /// The other source of Claude. The first one above is its status line.
    claude_cli: Provider,
    clock: Clock,
    /// For what must not depend on the clock.
    counter: Counter,
    state: Arc<Mutex<State>>,
    on_change: Listener,
    /// Whoever waits for a request hears every second that it was looked for what is late.
    late_told: Arc<Notify>,
    log: Log,
}

impl UsageAggregator {
    pub fn new(places: Arc<Places>, claude: LimitsFile) -> Self {
        let start = Instant::now();
        Self::with_claude_cli(
            [
                Provider::Claude(claude),
                Provider::Cli(CliKind::Codex, places.clone()),
                Provider::Cli(CliKind::Antigravity, places.clone()),
            ],
            Provider::Cli(CliKind::Claude, places),
            now_ms,
            move || start.elapsed().as_millis() as i64,
        )
    }

    /// Without a CLI for Claude, and with a clock that is never set.
    #[cfg(test)]
    pub fn with(providers: [Provider; 3], clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        let clock = Arc::new(clock);
        let counter = clock.clone();
        Self::with_claude_cli(
            providers,
            Provider::NotConnected,
            move || clock(),
            move || counter(),
        )
    }

    pub fn with_claude_cli(
        providers: [Provider; 3],
        claude_cli: Provider,
        clock: impl Fn() -> i64 + Send + Sync + 'static,
        counter: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            providers,
            claude_cli,
            clock: Arc::new(clock),
            counter: Arc::new(counter),
            state: Arc::default(),
            on_change: Arc::default(),
            late_told: Arc::default(),
            log: Log::default(),
        }
    }

    /// Where the errors of the CLIs are noted.
    pub fn with_log(self, log: Log) -> Self {
        Self { log, ..self }
    }

    /// `listener` runs whenever a request starts or one service is done.
    pub fn on_change(&self, listener: impl Fn() + Send + Sync + 'static) {
        let _ = self.on_change.set(Box::new(listener));
    }

    /// Takes effect at once: a service that is now disconnected or hidden is gone from the next
    /// snapshot, and the result of a request still running for a disconnected one is dropped. What
    /// has ended until this very moment still counts and is returned, for the settings to remember.
    pub fn apply(&self, policy: Policy) -> Outcomes {
        let mut state = self.state.lock().unwrap();
        if policy.revision < state.policy.revision {
            return Outcomes::default();
        }
        let (now_ms, count) = ((self.clock)(), (self.counter)());
        let (before, first) = (state.policy, state.policy.revision == 0);
        let times = state.times(now_ms, count);
        let State {
            slots,
            other_source,
            ..
        } = &mut *state;
        let outcomes = slots.each_mut().map(Slot::take_outcomes);
        for (i, slot) in slots.iter_mut().enumerate() {
            if i == ServiceId::Claude as usize && before.claude_source != policy.claude_source {
                // Another source, so nothing of the old one stays but its waits.
                std::mem::swap(&mut slot.timing, other_source);
                slot.void();
                *slot = Slot {
                    generation: slot.generation + 1,
                    timing: slot.timing,
                    ..Slot::default()
                };
            }
            if before.auto[i] != policy.auto[i] {
                // One that is running already is the first.
                let runs = slot.gate().is_some_and(|gate| gate.has_begun());
                slot.first = policy.auto[i] && !runs;
                // Whoever turns it on again knows about the unexpected program.
                slot.turned_off &= !policy.auto[i];
            }
            match (before.enabled[i], policy.enabled[i]) {
                (true, false) => {
                    slot.void();
                    // Connecting again changes nothing about why the schedule has stopped, also if the
                    // settings never hear of it.
                    *slot = Slot {
                        generation: slot.generation + 1,
                        held: slot.held,
                        turned_off: slot.turned_off,
                        timing: slot.timing,
                        ..Slot::default()
                    };
                }
                (false, true) => {
                    // Asked now only if it refreshes itself. The file of the status line is simply read.
                    slot.first = policy.auto[i];
                    // Its file begins empty, so whatever is in there is new.
                    slot.received = (!first).then_some(None);
                    let waits = slot.timing.waits_for(policy.interval_ms[i], &times.now);
                    if let Some((error, done_ms)) = waits {
                        // Nothing is asked before the time has come, so this still applies.
                        slot.error = Some(error);
                        slot.sync = SyncState {
                            phase: match error {
                                FetchError::Limited { .. } => SyncPhase::Limited,
                                _ => SyncPhase::Failed,
                            },
                            completed_at_ms: Some(done_ms),
                            ..SyncState::default()
                        };
                    }
                }
                _ => {}
            }
            // Turning it on starts no schedule that waits for the user.
            slot.first &= !slot.held && !policy.held[i];
            // What was allowed and has not begun must still be allowed. The schedule is simply looked
            // at again, and has to have come by the settings of now.
            let by_itself = |request: &Request| request.trigger == Trigger::Scheduled;
            let is_due = || slot.is_due(&policy, i, &times);
            let fits = slot.is_allowed(&policy, i)
                && (!slot.request.as_ref().is_some_and(by_itself) || is_due());
            if !fits {
                slot.void();
            }
        }
        state.policy = policy;
        outcomes
    }

    /// The program of this CLI is about to get another place, or the same one anew. A request that was
    /// allowed before and has not begun never runs then, whatever becomes of the change.
    pub fn withdraw(&self, id: ServiceId) {
        self.state.lock().unwrap().slots[id as usize].void();
    }

    /// The user connected a service, but it cannot be queried at all.
    pub fn refuse(&self, id: ServiceId, error: FetchError) {
        let mut state = self.state.lock().unwrap();
        let (i, policy) = (id as usize, state.policy);
        if policy.enabled[i] {
            state.slots[i].finish(i, Err(error), &policy, (self.clock)());
        }
    }

    /// Why each CLI cannot run, as far as is known.
    pub fn obstacles(&self) -> [Option<FetchError>; 3] {
        let state = self.state.lock().unwrap();
        std::array::from_fn(|i| {
            let error = state.slots[i].error.filter(|&error| is_obstacle(error));
            error.filter(|_| state.policy.runs_cli(i))
        })
    }

    /// Which CLIs were last left by an unexpected program. That comes first, so whatever else is in the
    /// way of them has not been told.
    pub fn unexpected(&self) -> [bool; 3] {
        let state = self.state.lock().unwrap();
        state
            .slots
            .each_ref()
            .map(|slot| slot.error == Some(FetchError::UnexpectedChild))
    }

    /// Whether this service answers without any program.
    #[cfg(test)]
    pub fn is_made_up(&self, id: ServiceId) -> bool {
        matches!(self.providers[id as usize], Provider::Fake(_))
    }

    /// What was found out about a CLI just now. Without a `located` one, nothing is known about its
    /// place.
    pub fn set_obstacle(&self, id: ServiceId, obstacle: Option<FetchError>, located: bool) {
        let mut state = self.state.lock().unwrap();
        let (i, policy) = (id as usize, state.policy);
        let connected = policy.runs_cli(i) && policy.enabled[i];
        let slot = &mut state.slots[i];
        let place = matches!(
            slot.error,
            Some(FetchError::MissingCli | FetchError::PathChanged)
        );
        let tells = connected && (located || !place || obstacle.is_some());
        // Of what runs already, its result will tell.
        if tells && (!slot.is_running() || (obstacle.is_some() && slot.void())) {
            slot.set_obstacle(obstacle, policy.runs_claude(i));
        }
    }

    /// What has ended since the last call, for the settings to remember.
    pub fn take_outcomes(&self) -> Outcomes {
        let mut state = self.state.lock().unwrap();
        state.slots.each_mut().map(Slot::take_outcomes)
    }

    /// Whether it is time for a scheduled request. Asks nobody.
    pub fn is_due(&self) -> bool {
        let (now_ms, count) = ((self.clock)(), (self.counter)());
        let mut state = self.state.lock().unwrap();
        let (policy, times) = (state.policy, state.times(now_ms, count));
        state.slots.iter_mut().enumerate().any(|(i, slot)| {
            slot.set_clock(now_ms);
            let free = !slot.is_running() && !(policy.runs_cli(i) && times.going[i]);
            free && slot.is_due(&policy, i, &times)
        })
    }

    /// When to look again whether something is due or has ended: every second, and at the very
    /// moment at which the user can ask a service again.
    pub fn next_look(&self) -> Duration {
        let (now_ms, count) = ((self.clock)(), (self.counter)());
        let mut state = self.state.lock().unwrap();
        let (policy, times) = (state.policy, state.times(now_ms, count));
        let slots = state.slots.iter().enumerate();
        let free = slots.filter_map(|(i, slot)| slot.free(&policy, i, &times));
        let left = free.map(|free| free.left(&times.now));
        let next = left.filter(|left| (1..LOOK_MS).contains(left)).min();
        Duration::from_millis(next.unwrap_or(LOOK_MS) as u64)
    }

    /// None if nothing is connected.
    pub fn sync_choice(&self) -> Option<SyncChoice> {
        let (now_ms, count) = ((self.clock)(), (self.counter)());
        let mut state = self.state.lock().unwrap();
        let connected = state.policy.enabled;
        state.sync_choice(now_ms, count, connected)
    }

    /// Changes whenever the screens have to be drawn again although nobody was asked: a value or
    /// a wait has ended, or the last value of a service is another minute old. That one also counts
    /// after an error, when nothing else in the snapshot changes. The same goes for a run that takes
    /// too long to end.
    pub fn shown(&self) -> Shown {
        let snapshot = self.snapshot();
        let minutes = snapshot.last_value_minutes((self.clock)());
        let late = self.state.lock().unwrap().late();
        (snapshot.updated_at_ms, self.sync_choice(), minutes, late)
    }

    /// Looks which runs take too long to end. Only this makes one late, and only its end changes that.
    pub fn look_at_runs(&self) {
        let count = (self.counter)();
        let state = self.state.lock().unwrap();
        let runs = state.runs.iter().zip(&state.slots);
        let late = runs.filter_map(|(runs, slot)| {
            let track = runs.look(count)?;
            (track.generation == slot.generation).then_some(track)
        });
        let late: Vec<_> = late.collect();
        drop(state);
        late.iter().for_each(|track| track.is_late());
    }

    /// Whoever waits for a request looks whether `look_at_runs` has found it to be late.
    pub fn tell_late(&self) {
        self.late_told.notify_waiters();
    }

    /// Asks for these, and waits for the end or until any of them was found to be late, also if that
    /// one has ended meanwhile. `ask` goes on by itself then. The state from then on says so too, or
    /// something newer. The screens may be told before or after that.
    pub async fn ask_or_late<F>(
        &self,
        permits: Vec<QueryPermit>,
        ask: impl FnOnce(Vec<QueryPermit>) -> F,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        let late: Vec<_> = (permits.iter())
            .filter_map(|permit| permit.reserved().late())
            .collect();
        // Hears everything from here on, before anything runs.
        let mut told = std::pin::pin!(self.late_told.notified());
        let mut asking = tokio::spawn(ask(permits));
        loop {
            tokio::select! {
                biased;
                _ = &mut asking => return,
                () = &mut told => {}
            }
            told.set(self.late_told.notified());
            if late.iter().any(|late| late.load(Ordering::SeqCst)) {
                return;
            }
        }
    }

    /// tokusa ends. Whatever still runs is told to end, and nothing begins any more. Waits for nothing.
    pub fn quit(&self) {
        let mut state = self.state.lock().unwrap();
        (state.policy.revision, state.policy.allowed) = (u64::MAX, false);
        for slot in &mut state.slots {
            slot.void();
            slot.request = None;
        }
    }

    /// The clock of everything that is asked.
    pub fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    /// Whose last request is void or cancelled, while something of it is still there.
    #[cfg(test)]
    pub fn ending(&self) -> [bool; 3] {
        let state = self.state.lock().unwrap();
        std::array::from_fn(|i| state.runs[i].is_going() && !state.slots[i].is_running())
    }

    /// Nothing of what was asked is left, and everybody has its answer.
    #[cfg(test)]
    pub fn is_done(&self, id: ServiceId) -> bool {
        let state = self.state.lock().unwrap();
        let i = id as usize;
        !state.runs[i].is_going() && !state.slots[i].is_running()
    }

    /// Something of its last request is left that nobody waits for, or its answer has not been noted.
    #[cfg(test)]
    pub fn is_between(&self, id: ServiceId) -> bool {
        let state = self.state.lock().unwrap();
        let i = id as usize;
        state.runs[i].is_going() != state.slots[i].is_running()
    }

    /// By when what is left of the last request should have ended.
    #[cfg(test)]
    pub fn ends_by(&self, id: ServiceId) -> Option<i64> {
        self.state.lock().unwrap().runs[id as usize].ends_by()
    }

    /// The number of its connection.
    #[cfg(test)]
    pub fn connection(&self, id: ServiceId) -> u64 {
        self.state.lock().unwrap().slots[id as usize].generation
    }

    /// Which connections may be asked once the time for it has come, by generation.
    #[cfg(test)]
    pub fn allowed(&self) -> [Option<u64>; 3] {
        let state = self.state.lock().unwrap();
        ServiceId::ALL.map(|id| {
            let i = id as usize;
            let slot = &state.slots[i];
            slot.is_allowed(&state.policy, i).then_some(slot.generation)
        })
    }

    #[cfg(test)]
    pub async fn refresh(&self, trigger: Trigger, policy: Policy) -> UsageSnapshot {
        self.apply(policy);
        self.query_all(trigger).await;
        self.snapshot()
    }

    /// Without the settings, which these tests stand for.
    #[cfg(test)]
    pub async fn query_all(&self, trigger: Trigger) {
        self.run(self.permits(trigger, [true; 3])).await;
    }

    #[cfg(test)]
    pub fn permits(&self, trigger: Trigger, targets: [bool; 3]) -> Vec<QueryPermit> {
        let reserved = self.reserve(trigger, targets).into_iter();
        reserved.map(QueryPermit::for_test).collect()
    }

    #[cfg(test)]
    pub async fn poll_claude(&self) {
        self.run(self.permits(Trigger::Poll, [true, false, false]))
            .await;
    }

    /// Decides who of the `targets` is asked for this reason, and that at once: whoever is, counts as
    /// being asked from this moment on. For whoever cannot be asked now, nothing is left for later.
    pub fn reserve(&self, trigger: Trigger, targets: [bool; 3]) -> Vec<Reserved> {
        let policy = self.state.lock().unwrap().policy;
        let asks = trigger != Trigger::Poll;
        let mut places = ServiceId::ALL.map(|id| {
            let wanted = asks && targets[id as usize] && policy.runs_cli(id as usize);
            wanted.then(|| self.cli(id).location()).flatten()
        });
        let (now_ms, count) = ((self.clock)(), (self.counter)());
        let mut state = self.state.lock().unwrap();
        let (policy, times) = (state.policy, state.times(now_ms, count));
        let State { slots, runs, .. } = &mut *state;
        let mut reserved = Vec::new();
        for (i, slot) in slots.iter_mut().enumerate() {
            slot.set_clock(now_ms);
            let (id, generation) = (ServiceId::ALL[i], slot.generation);
            let going = policy.runs_cli(i) && times.going[i];
            if !targets[i] || !slot.is_allowed(&policy, i) || slot.is_running() || going {
                continue;
            }
            let is_free = slot.free(&policy, i, &times).is_none();
            let trigger = match trigger {
                Trigger::Poll if policy.reads_claude(i) => {
                    reserved.push(Reserved {
                        id,
                        generation,
                        asks: None,
                    });
                    continue;
                }
                Trigger::Manual if is_free => Trigger::Manual,
                Trigger::Connected if is_free && !policy.runs_claude(i) => Trigger::Connected,
                // It asks by itself now, also if a change of the settings has come first.
                Trigger::Scheduled | Trigger::SettingsChange if slot.is_due(&policy, i, &times) => {
                    Trigger::Scheduled
                }
                _ => continue,
            };
            let gate = Gate::new();
            let (cancel, cancelled) = oneshot::channel();
            slot.request = Some(Request {
                gate: Arc::downgrade(&gate),
                trigger,
                _cancel: cancel,
            });
            let begin = || {
                let run = runs[i].begin(self.counter.clone(), gate.clone(), places[i].take());
                let alarm = Alarm {
                    is_raised: AtomicBool::new(false),
                    i,
                    generation,
                    trigger,
                    clock: self.clock.clone(),
                    counter: self.counter.clone(),
                    state: self.state.clone(),
                    on_change: self.on_change.clone(),
                };
                let track = Track::new(
                    self.log.clone(),
                    (id.kind(), trigger, generation),
                    self.clock.clone(),
                    self.counter.clone(),
                );
                let run = run.with(alarm, track);
                #[cfg(test)]
                let run = run.because(trigger, generation);
                run
            };
            let run = policy.runs_cli(i).then(begin);
            let asks = Some(Asks {
                gate,
                trigger,
                run,
                cancelled,
            });
            reserved.push(Reserved {
                id,
                generation,
                asks,
            });
        }
        reserved
    }

    /// What runs the program of this service.
    fn cli(&self, id: ServiceId) -> &Provider {
        match id {
            ServiceId::Claude => &self.claude_cli,
            _ => &self.providers[id as usize],
        }
    }

    /// The only way to query. Every service finishes on its own.
    pub async fn run(&self, permits: Vec<QueryPermit>) {
        let mut mine = [None, None, None];
        for permit in permits {
            let reserved = permit.redeem();
            let i = reserved.id() as usize;
            mine[i] = Some(reserved);
        }
        if mine.iter().flatten().any(|mine| mine.asks.is_some()) {
            self.changed();
        }
        let [claude, codex, antigravity] = mine;
        tokio::join!(
            self.query(claude),
            self.query(codex),
            self.query(antigravity),
        );
    }

    async fn query(&self, reserved: Option<Reserved>) {
        let Some(Reserved {
            id,
            generation,
            asks,
        }) = reserved
        else {
            return;
        };
        let Some(Asks {
            gate,
            trigger,
            run,
            cancelled,
        }) = asks
        else {
            return self.poll(id, generation).await;
        };
        let i = id as usize;
        let provider = match run {
            Some(_) => self.cli(id),
            None => {
                // Reading the file runs nothing, so there is nothing to wait for either.
                let _ = gate.begin(|| Ok(()));
                &self.providers[i]
            }
        };
        let result = tokio::select! {
            biased;
            _ = cancelled => None,
            result = provider.fetch((self.clock)(), run) => Some(result),
        };
        if let Some(result) = result {
            let (now_ms, count) = ((self.clock)(), (self.counter)());
            let mut state = self.state.lock().unwrap();
            let policy = state.policy;
            let slot = &mut state.slots[i];
            let is_it = slot.gate().is_some_and(|now| Arc::ptr_eq(&now, &gate));
            if slot.generation != generation || !is_it {
                return;
            }
            slot.request = None;
            let (error, is_cli) = (result.err(), policy.runs_cli(i));
            match error.filter(|&error| is_obstacle(error) && !gate.has_begun()) {
                // It ended before anything ran, and nothing is left of it.
                _ if gate.is_void() => {}
                // Its run has told that already.
                _ if is_cli && error == Some(FetchError::UnexpectedChild) => {}
                // Nothing ran either, but now it is known why nothing can.
                Some(obstacle) if is_cli => {
                    slot.set_obstacle(Some(obstacle), policy.runs_claude(i));
                }
                _ => state.finish(i, result, trigger, (now_ms, count)),
            }
        }
        self.changed();
    }

    /// Reads what the status line of Claude has received, which costs nothing and takes no time. Nobody notices unless the
    /// answer is a different one.
    async fn poll(&self, id: ServiceId, generation: u64) {
        let i = id as usize;
        {
            let state = self.state.lock().unwrap();
            let slot = &state.slots[i];
            let lets = state.policy.lets(i) && !state.policy.runs_claude(i);
            if !lets || slot.is_running() || slot.generation != generation {
                return;
            }
        }
        let result = self.providers[i].fetch((self.clock)(), None).await;
        {
            let mut state = self.state.lock().unwrap();
            let policy = Policy {
                held: [false; 3],
                ..state.policy
            };
            let slot = &mut state.slots[i];
            let same = match result {
                Ok(new) => slot.error.is_none() && slot.observation == Some(new),
                Err(error) => slot.error == Some(error),
            };
            if slot.generation != generation || slot.is_running() || same {
                return;
            }
            slot.finish(i, result, &policy, (self.clock)());
        }
        self.changed();
    }

    fn changed(&self) {
        tell(&self.on_change);
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        let (now_ms, count) = ((self.clock)(), (self.counter)());
        let mut state = self.state.lock().unwrap();
        let (policy, times) = (state.policy, state.times(now_ms, count));
        let services = (0..ServiceId::ALL.len())
            .filter(|&i| policy.enabled[i] && policy.shown[i])
            .map(|i| (ServiceId::ALL[i], state.slots[i].view(&policy, i, &times)))
            .collect();
        let hidden = std::array::from_fn(|i| policy.enabled[i] && !policy.shown[i]);
        let hidden_sync = state.sync_choice(now_ms, count, hidden);
        let last = &state.last;
        let claude_source = policy.claude_source;
        if last.updated_at_ms == 0
            || (&last.services, last.hidden_sync) != (&services, hidden_sync)
            || last.claude_source != claude_source
        {
            state.last = UsageSnapshot {
                updated_at_ms: now_ms,
                services,
                hidden_sync,
                claude_source,
            };
        }
        state.last.clone()
    }
}

#[cfg(test)]
pub mod tests {
    use super::process::tests::{answer, weekly as weekly_window, Pc, HELLO};
    use super::*;
    use crate::diagnostics::tests::{sample, stuck, Sheet};
    use crate::models::{AppPayload, RuntimeState, SettingsView, WindowKind};
    use crate::settings::tests::look;
    use crate::settings::{RunState, SettingsStore};
    use crate::tray_icon::tests::{picture_and_tooltip_of_all, says_can_sync, tooltip_of_all};
    use crate::win32::RunEntry;
    use serde_json::{json, Value};
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use tokio::sync::Semaphore;
    use tokusa_lib::claude_limits::{Limit, MinimalLimits};
    use tokusa_lib::settings_file::{CliSetups, Settings, SettingsState};

    const NOW: i64 = 1_893_456_000_000;
    const MINUTE: i64 = 60_000;
    const ALL_ON: Policy = Policy {
        revision: 1,
        allowed: true,
        resumable: false,
        enabled: [true; 3],
        shown: [true; 3],
        claude_source: ClaudeSource::Statusline,
        waiting: [None; 3],
        auto: [true; 3],
        interval_ms: [300_000; 3],
        held: [false; 3],
    };

    const FAILURE: FetchError = FetchError::Unavailable;
    type FakeResult = Result<Observation, FetchError>;
    /// Gets the time and the run, which it starts itself.
    pub type Watched = Box<dyn Fn(i64, Option<&Run>) -> FakeResult + Send + Sync>;
    /// Gets the run, and whether it is still wanted. It makes a program, lets it run and waits until
    /// nothing is left of it, each on its own, and goes on with that also when nobody wants it.
    pub type Staged = Arc<dyn Fn(&Run, &dyn Fn() -> bool) -> FakeResult + Send + Sync>;

    thread_local! {
        /// What one request asks for goes one after the other, always in the same order.
        static TURN: Arc<tokio::sync::Mutex<()>> = Arc::default();
        /// Says whether something else has to be done before this thread goes on, and tells when that
        /// is done by being closed.
        pub static PAUSE: Pause = const { std::cell::RefCell::new(None) };
    }

    type Pause = std::cell::RefCell<Option<Box<dyn Fn() -> Option<Arc<Semaphore>>>>>;

    pub async fn pause() {
        let other = PAUSE.with_borrow(|pause| pause.as_ref().and_then(|pause| pause()));
        if let Some(other) = other {
            assert!(other.acquire().await.is_err(), "it is only ever closed");
        }
    }

    /// Like `process::run`: whoever does the work cannot be stopped, only told.
    pub async fn run_staged(staged: Staged, run: Run) -> FakeResult {
        let (sender, events) = job::Events::new(Default::default());
        let cancel = process::Cancel::new(&run, sender);
        let turn = TURN.with(Arc::clone).lock_owned().await;
        pause().await;
        let done = tokio::task::spawn_blocking(move || {
            let result = staged(&run, &|| events.try_recv().is_err() && run.is_wanted());
            run.end(result.err());
            drop(turn);
            result
        });
        let result = done.await.unwrap();
        cancel.done();
        result
    }

    /// Comes back when nothing is left of what this thread has asked for.
    pub async fn all_gone() {
        drop(TURN.with(Arc::clone).lock_owned().await);
    }

    /// Answers with the last result it was given, after `gate` lets it through.
    #[derive(Clone)]
    pub struct Fake {
        calls: Arc<AtomicUsize>,
        gate: Arc<Semaphore>,
        result: Arc<Mutex<FakeResult>>,
    }

    impl Fake {
        pub fn new(result: FakeResult) -> Self {
            Self {
                calls: Arc::default(),
                gate: Arc::new(Semaphore::new(1000)),
                result: Arc::new(Mutex::new(result)),
            }
        }
        pub fn waiting(result: FakeResult) -> Self {
            Self {
                gate: Arc::new(Semaphore::new(0)),
                ..Self::new(result)
            }
        }
        pub async fn fetch(&self, _now_ms: i64) -> FakeResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.gate.acquire().await.unwrap().forget();
            *self.result.lock().unwrap()
        }
        pub fn set(&self, result: FakeResult) {
            *self.result.lock().unwrap() = result;
        }
        pub fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    struct Rig {
        fakes: [Fake; 3],
        clock: Arc<AtomicI64>,
        aggregator: Arc<UsageAggregator>,
    }

    impl Rig {
        fn new(fakes: [Fake; 3]) -> Self {
            let clock = Arc::new(AtomicI64::new(NOW));
            let time = clock.clone();
            let providers = fakes.clone().map(Provider::Fake);
            let aggregator = Arc::new(UsageAggregator::with(providers, move || {
                time.load(Ordering::SeqCst)
            }));
            Self {
                fakes,
                clock,
                aggregator,
            }
        }
        fn calls(&self) -> [usize; 3] {
            [0, 1, 2].map(|i| self.fakes[i].calls())
        }
        fn later(&self, minutes: i64) {
            self.clock.fetch_add(minutes * MINUTE, Ordering::SeqCst);
        }
        fn view(&self, id: ServiceId) -> ServiceView {
            self.aggregator.snapshot().services[&id].clone()
        }
        /// The user has connected these with that.
        async fn connect(&self, ids: &[ServiceId], policy: Policy) {
            self.aggregator.apply(policy);
            let connected = ServiceId::ALL.map(|id| ids.contains(&id));
            let permits = self.aggregator.permits(Trigger::Connected, connected);
            self.aggregator.run(permits).await;
        }
        fn spawn(
            &self,
            trigger: Trigger,
            policy: Policy,
        ) -> tokio::task::JoinHandle<UsageSnapshot> {
            let aggregator = self.aggregator.clone();
            tokio::spawn(async move { aggregator.refresh(trigger, policy).await })
        }
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    fn weekly(used_percent: f64, observed_at_ms: i64) -> FakeResult {
        let window = UsageWindow {
            used_percent,
            reset_at_ms: Some(NOW + 24 * 60 * MINUTE),
            group: None,
        };
        Observation::new(&[(WindowKind::Weekly, window)], Some(observed_at_ms), NOW)
    }

    fn unconnected() -> UsageAggregator {
        UsageAggregator::with([0; 3].map(|_| Provider::NotConnected), now_ms)
    }

    fn payload(aggregator: &UsageAggregator, store: &SettingsStore) -> AppPayload {
        AppPayload {
            snapshot: aggregator.snapshot(),
            settings: store.view(),
            taskbar: crate::theme::tests::view(),
        }
    }

    #[tokio::test]
    async fn a_service_without_a_provider_answers_disabled() {
        let aggregator = unconnected();
        for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
            let services = aggregator.refresh(trigger, ALL_ON).await.services;
            assert_eq!(services.len(), 3);
            for svc in services.values() {
                assert_eq!(
                    (svc.status, svc.error_code),
                    (ServiceStatus::Disabled, None)
                );
                assert_eq!(
                    (svc.observed_at_ms, svc.five_hour, svc.weekly),
                    (None, None, None)
                );
            }
        }
    }

    /// The same file is what the UI tests render (tests/ui.test.mjs).
    #[tokio::test]
    async fn weekly_only_matches_the_shared_contract() {
        let rig =
            Rig::new([0, 1, 2].map(|_| Fake::new(weekly(25.0, NOW).map(Observation::complete))));
        let policy = Policy {
            enabled: [false, true, false],
            ..ALL_ON
        };
        let snapshot = rig.aggregator.refresh(Trigger::Manual, policy).await;
        let want: Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/weekly-only.json")).unwrap();
        assert_eq!(serde_json::to_value(snapshot).unwrap(), want);
        assert_eq!(rig.calls(), [0, 1, 0]);
    }

    #[tokio::test]
    async fn swapping_providers_gives_the_same_view() {
        for result in [
            weekly(25.0, NOW),
            Err(FetchError::Timeout),
            Err(FetchError::NoData),
        ] {
            let rig = Rig::new([0, 1, 2].map(|_| Fake::new(result)));
            let services = rig
                .aggregator
                .refresh(Trigger::Manual, ALL_ON)
                .await
                .services;
            let mut claude = services[&ServiceId::Claude].clone();
            if result.is_ok() {
                // What its file held before the app started is no news.
                assert_eq!(claude.sync.phase, SyncPhase::Unchanged);
                claude.sync.phase = SyncPhase::Updated;
            }
            // Nothing was run for it, so nothing has to rest.
            let codex = services[&ServiceId::Codex].sync;
            assert_eq!(
                (claude.sync.manual_at_ms, codex.manual_at_ms),
                (None, Some(NOW + REST))
            );
            claude.sync.manual_at_ms = codex.manual_at_ms;
            claude.sync.retry_at_ms = codex.retry_at_ms;
            assert_eq!(claude, services[&ServiceId::Codex]);
            assert_eq!(
                services[&ServiceId::Codex],
                services[&ServiceId::Antigravity]
            );
        }
    }

    #[tokio::test]
    async fn services_finish_on_their_own_and_are_not_queried_twice() {
        let fakes = [
            Fake::waiting(weekly(10.0, NOW)),
            Fake::new(weekly(20.0, NOW)),
            Fake::new(Err(FetchError::Timeout)),
        ];
        let rig = Rig::new(fakes);
        let changes = Arc::new(AtomicUsize::new(0));
        let count = changes.clone();
        rig.aggregator.on_change(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let first = rig.spawn(Trigger::Scheduled, ALL_ON);
        settle().await;
        assert_eq!(
            changes.load(Ordering::SeqCst),
            3,
            "one start and two results"
        );
        assert_eq!(rig.view(ServiceId::Claude).status, ServiceStatus::Loading);
        assert_eq!(rig.view(ServiceId::Claude).sync.phase, SyncPhase::Running);
        assert_eq!(rig.view(ServiceId::Codex).status, ServiceStatus::Ok);
        let failed = rig.view(ServiceId::Antigravity);
        assert_eq!(
            (failed.status, failed.error_code),
            (ServiceStatus::Error, Some("timeout"))
        );

        for (at, calls) in [(REST - 1, [1, 1, 1]), (REST, [1, 2, 2])] {
            rig.at(at);
            for _ in 0..3 {
                rig.aggregator.refresh(Trigger::Manual, ALL_ON).await;
            }
            assert_eq!(rig.calls(), calls);
        }
        rig.fakes[0].gate.add_permits(1);
        assert_eq!(
            first.await.unwrap().services[&ServiceId::Claude].status,
            ServiceStatus::Ok
        );
    }

    /// The task that was to ask is gone, for example as the app ends or has failed.
    #[tokio::test]
    async fn a_permit_that_nobody_uses_leaves_nothing_behind() {
        for trigger in [Trigger::Manual, Trigger::Scheduled, Trigger::Connected] {
            let rig = Rig::new([0; 3].map(|_| Fake::new(weekly(10.0, NOW))));
            rig.aggregator.apply(ALL_ON);
            let two = |permits: &Vec<QueryPermit>| {
                let of_a_cli = permits
                    .iter()
                    .filter(|permit| permit.id() != ServiceId::Claude);
                of_a_cli.count()
            };
            let before = rig.aggregator.snapshot().services;
            let permits = rig.aggregator.permits(trigger, [true; 3]);
            assert_eq!(two(&permits), 2, "{trigger:?}");
            assert_eq!(rig.view(ServiceId::Codex).sync.phase, SyncPhase::Running);
            // Nobody else gets one meanwhile, however much later it is.
            rig.at(REST);
            for other in [Trigger::Manual, Trigger::Scheduled, Trigger::Connected] {
                assert_eq!(
                    two(&rig.aggregator.permits(other, [true; 3])),
                    0,
                    "{other:?}"
                );
            }
            rig.at(0);
            drop(permits);
            assert_eq!(rig.aggregator.snapshot().services, before, "{trigger:?}");
            // The same if it was on its way already, but nobody has begun.
            let run = rig
                .aggregator
                .run(rig.aggregator.permits(trigger, [true; 3]));
            drop(run);
            assert_eq!(rig.aggregator.snapshot().services, before, "{trigger:?}");
            assert_eq!(rig.calls(), [0; 3]);
            assert_eq!(two(&rig.aggregator.permits(trigger, [true; 3])), 2);
        }
    }

    /// Whoever takes a request back can rely on that at once. Nobody has to hear of it first, as the
    /// program may be about to be let go.
    #[test]
    fn what_was_taken_back_is_void_at_once() {
        type Change = fn(&UsageAggregator, Policy);
        let cli = Policy {
            claude_source: ClaudeSource::Cli,
            ..ALL_ON
        };
        let off: Change = |aggregator, policy| {
            let enabled = [false; 3];
            aggregator.apply(Policy { enabled, ..policy });
        };
        let place: Change = |aggregator, _| {
            for id in ServiceId::ALL {
                aggregator.withdraw(id);
            }
        };
        let blocked: Change = |aggregator, _| {
            let obstacle = Some(FetchError::EnvironmentUnsupported);
            for id in ServiceId::ALL {
                aggregator.set_obstacle(id, obstacle, true);
            }
        };
        let source: Change = |aggregator, policy| {
            aggregator.apply(Policy {
                claude_source: ClaudeSource::Statusline,
                ..policy
            });
        };
        let not_by_itself: Change = |aggregator, policy| {
            let auto = [false; 3];
            aggregator.apply(Policy { auto, ..policy });
        };
        for (what, change, trigger, of) in [
            ("off", off, Trigger::Manual, 3),
            ("place", place, Trigger::Manual, 3),
            ("blocked", blocked, Trigger::Manual, 3),
            ("source", source, Trigger::Manual, 1),
            ("not by itself", not_by_itself, Trigger::Scheduled, 3),
        ] {
            let rig = Rig::new([0; 3].map(|_| Fake::new(weekly(10.0, NOW))));
            rig.aggregator.apply(cli);
            let reserved = rig.aggregator.reserve(trigger, [true; 3]);
            assert_eq!(reserved.len(), 3, "{what}");
            change(&rig.aggregator, cli);
            let is_void = |one: &Reserved| one.asks.as_ref().unwrap().gate.is_void();
            let void = reserved.iter().filter(|one| is_void(one)).count();
            assert_eq!(void, of, "{what}");
        }
    }

    /// What the app does at the very moment at which a run is about to tell what it has found.
    type AtOnce = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    /// A request of this CLI by the schedule, with what is left of it once nobody waits for it.
    fn left_alone(id: ServiceId) -> (Arc<UsageAggregator>, Policy, Run, AtOnce) {
        let at_once = AtOnce::default();
        let act = at_once.clone();
        let clock = move || {
            let act = act.lock().unwrap().take();
            if let Some(act) = act {
                act();
            }
            NOW
        };
        let fake = || Provider::Fake(Fake::new(weekly(10.0, NOW)));
        let providers = [fake(), fake(), fake()];
        let app = UsageAggregator::with_claude_cli(providers, fake(), clock, || 0);
        let policy = Policy {
            claude_source: ClaudeSource::Cli,
            enabled: ServiceId::ALL.map(|other| other == id),
            ..ALL_ON
        };
        app.apply(policy);
        let mut reserved = app.reserve(Trigger::Scheduled, [true; 3]);
        assert_eq!(reserved.len(), 1);
        let run = reserved.pop().unwrap().asks.unwrap().run.unwrap();
        (Arc::new(app), policy, run, at_once)
    }

    /// The schedule has stopped before the run is over. In between, nobody could be asked.
    #[test]
    fn an_unexpected_program_is_known_before_its_run_is_over() {
        for id in ServiceId::ALL {
            let (app, _, run, at_once) = left_alone(id);
            app.withdraw(id);
            let (tell, told) = std::sync::mpsc::channel();
            let there = app.clone();
            *at_once.lock().unwrap() = Some(Box::new(move || {
                let asked = |trigger| there.reserve(trigger, [true; 3]).len();
                let asked = [Trigger::Scheduled, Trigger::Manual].map(asked);
                tell.send((asked, there.is_due())).unwrap();
            }));
            run.end(Some(FetchError::UnexpectedChild));
            assert_eq!(told.try_recv(), Ok(([0; 2], false)), "{id:?}");
            assert!(!app.is_due(), "{id:?}");
            assert_eq!(app.reserve(Trigger::Scheduled, [true; 3]).len(), 0);
            assert_eq!(app.reserve(Trigger::Manual, [true; 3]).len(), 1);
            let view = app.snapshot().services[&id].clone();
            assert_eq!(view.error_code, Some("unexpectedChild"));
        }
    }

    /// Nothing else that a request ends with is told once it is not wanted any more, and nothing at
    /// all to another connection.
    #[test]
    fn only_an_unexpected_program_is_told_and_only_to_its_own_connection() {
        let others = [
            None,
            Some(FetchError::Unavailable),
            Some(FetchError::Timeout),
            Some(FetchError::Disabled),
            Some(FetchError::AuthRequired),
            Some(FetchError::EnvironmentUnsupported),
        ];
        for id in ServiceId::ALL {
            for error in others {
                let (app, _, run, _) = left_alone(id);
                app.withdraw(id);
                let before = app.snapshot();
                run.end(error);
                assert_eq!(app.take_outcomes(), Outcomes::default(), "{id:?} {error:?}");
                let (was, is) = (&before.services[&id], &app.snapshot().services[&id]);
                assert_eq!((was.error_code, is.error_code), (None, None));
                assert_eq!(is.sync.completed_at_ms, None);
                assert!(app.is_due(), "{id:?} {error:?}");
            }
            for by_source in [false, true] {
                if by_source && id != ServiceId::Claude {
                    continue;
                }
                let (app, policy, run, _) = left_alone(id);
                app.apply(match by_source {
                    true => Policy {
                        claude_source: ClaudeSource::Statusline,
                        ..policy
                    },
                    false => Policy {
                        enabled: [false; 3],
                        ..policy
                    },
                });
                app.apply(policy);
                run.end(Some(FetchError::UnexpectedChild));
                assert_eq!(app.take_outcomes(), Outcomes::default(), "{id:?}");
                assert_eq!(app.snapshot().services[&id].error_code, None, "{id:?}");
                let slot = &app.state.lock().unwrap().slots[id as usize];
                assert!(!slot.turned_off, "{id:?}");
            }
        }
    }

    /// An unexpected program and something in the way, whichever is found first: the settings hear of
    /// both.
    #[test]
    fn an_unexpected_program_is_not_forgotten_for_something_in_the_way() {
        let blocked = Some(FetchError::EnvironmentUnsupported);
        for id in ServiceId::ALL {
            for child_first in [false, true] {
                let (app, _, run, _) = left_alone(id);
                let block = || app.set_obstacle(id, blocked, true);
                app.withdraw(id);
                if !child_first {
                    block();
                }
                run.end(Some(FetchError::UnexpectedChild));
                if child_first {
                    block();
                }
                let outcomes = app.take_outcomes()[id as usize];
                assert_eq!(outcomes, [Some(Outcome::TurnedOff), Some(Outcome::Held)]);
                let slot = &app.state.lock().unwrap().slots[id as usize];
                assert!(slot.turned_off && slot.held, "{id:?} {child_first}");
            }
        }
    }

    /// It begins or becomes void, whichever is first, and neither ever waits for the other.
    #[test]
    fn a_request_begins_or_is_void_and_nobody_waits() {
        // Void while the program is being let go, which takes as long as it likes: it has begun.
        let gate = Gate::new();
        assert_eq!(
            gate.begin(|| (!gate.void()).then_some(()).ok_or(FAILURE)),
            Ok(())
        );
        assert!(gate.has_begun() && !gate.void() && !gate.is_void());
        // Void first: nothing is let go.
        let gate = Gate::new();
        assert!(gate.void() && gate.void());
        let begun = gate.begin(|| panic!("it runs"));
        assert_eq!(begun, Err(FetchError::Disabled));
        assert!(gate.is_void() && !gate.has_begun());
        // What could not be let go has not begun, and can still become void.
        let gate = Gate::new();
        assert_eq!(gate.begin(|| Err(FAILURE)), Err(FAILURE));
        assert!(!gate.has_begun() && !gate.is_void() && gate.void());
        // Both at the same moment, many times: never both, never neither.
        for _ in 0..2000 {
            let (gate, start) = (Gate::new(), std::sync::Barrier::new(2));
            let (begun, void) = std::thread::scope(|scope| {
                let begins = scope.spawn(|| {
                    start.wait();
                    gate.begin(|| Ok(())).is_ok()
                });
                start.wait();
                let void = gate.void();
                (begins.join().unwrap(), void)
            });
            assert!(begun != void && gate.has_begun() == begun && gate.is_void() == void);
        }
    }

    #[tokio::test]
    async fn disconnecting_drops_the_late_result_and_hiding_keeps_it_out_of_the_snapshot() {
        let rig = Rig::new([0, 1, 2].map(|_| Fake::waiting(weekly(10.0, NOW))));
        let late = rig.spawn(Trigger::Scheduled, ALL_ON);
        settle().await;
        rig.aggregator.apply(Policy {
            revision: 2,
            enabled: [false, true, true],
            shown: [true, false, true],
            ..ALL_ON
        });
        assert_eq!(
            rig.aggregator
                .snapshot()
                .services
                .keys()
                .collect::<Vec<_>>(),
            [&ServiceId::Antigravity]
        );

        // Connected again before the old answer arrives: that answer still does not count.
        let again = Policy {
            revision: 3,
            ..ALL_ON
        };
        rig.aggregator.apply(again);
        rig.fakes.iter().for_each(|f| f.gate.add_permits(1));
        late.await.unwrap();
        assert_eq!(rig.view(ServiceId::Claude).status, ServiceStatus::Idle);
        assert_eq!(rig.view(ServiceId::Codex).status, ServiceStatus::Ok);

        // Only the newly connected service is queried for a settings change.
        rig.fakes[0].gate.add_permits(1);
        rig.aggregator.refresh(Trigger::SettingsChange, again).await;
        assert_eq!(rig.calls(), [2, 1, 1]);

        // A request that was waiting with older settings does not bring them back.
        rig.aggregator.apply(Policy {
            revision: 5,
            enabled: [false; 3],
            ..ALL_ON
        });
        rig.aggregator
            .refresh(
                Trigger::Manual,
                Policy {
                    revision: 4,
                    ..ALL_ON
                },
            )
            .await;
        assert!(rig.aggregator.snapshot().services.is_empty());
        assert_eq!(rig.calls(), [2, 1, 1]);
    }

    #[tokio::test]
    async fn old_values_expire_and_a_failure_does_not_renew_them() {
        let rig = Rig::new([0, 1, 2].map(|_| Fake::new(weekly(10.0, NOW))));
        let codex = &rig.fakes[1];
        let refresh = || rig.aggregator.refresh(Trigger::Manual, ALL_ON);
        refresh().await;
        assert_eq!(rig.view(ServiceId::Codex).sync.phase, SyncPhase::Updated);
        rig.at(REST);
        refresh().await;
        assert_eq!(rig.view(ServiceId::Codex).sync.phase, SyncPhase::Unchanged);

        rig.clock.store(NOW + 14 * MINUTE, Ordering::SeqCst);
        codex.set(Err(FetchError::Limited {
            retry_at_ms: Some(NOW + 20 * MINUTE),
        }));
        refresh().await;
        let limited = rig.view(ServiceId::Codex);
        assert_eq!(
            (limited.status, limited.error_code),
            (ServiceStatus::Error, Some("limited"))
        );
        assert_eq!(limited.observed_at_ms, Some(NOW));
        assert!(limited.weekly.is_some());
        let sync = SyncState {
            phase: SyncPhase::Limited,
            completed_at_ms: Some(NOW + 14 * MINUTE),
            retry_at_ms: Some(NOW + 20 * MINUTE),
            manual_at_ms: Some(NOW + 20 * MINUTE),
        };
        assert_eq!(limited.sync, sync);

        let before = rig.aggregator.snapshot().updated_at_ms;
        rig.clock.store(NOW + 15 * MINUTE, Ordering::SeqCst);
        assert_eq!(rig.view(ServiceId::Claude).status, ServiceStatus::Stale);
        assert!(rig.aggregator.snapshot().updated_at_ms > before);
        rig.clock.store(NOW + 60 * MINUTE, Ordering::SeqCst);
        let (claude, codex_view) = (rig.view(ServiceId::Claude), rig.view(ServiceId::Codex));
        assert_eq!((claude.status, claude.weekly), (ServiceStatus::Idle, None));
        assert_eq!(
            (codex_view.status, codex_view.weekly),
            (ServiceStatus::Error, None)
        );

        rig.later(1);
        codex.set(weekly(10.0, NOW + 61 * MINUTE));
        refresh().await;
        assert!(rig.view(ServiceId::Codex).weekly.is_some());
        codex.set(Err(FetchError::AuthRequired));
        rig.later(2);
        refresh().await;
        let signed_out = rig.view(ServiceId::Codex);
        assert_eq!(
            (
                signed_out.error_code,
                signed_out.weekly,
                signed_out.observed_at_ms
            ),
            (Some("authRequired"), None, None)
        );
    }

    #[tokio::test]
    async fn nothing_is_queried_before_the_user_resumes_after_damaged_settings() {
        for resume_by_connecting in [false, true] {
            let dir = std::env::temp_dir().join(format!(
                "tokusa-test-{}-resume{resume_by_connecting}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("settings.json");
            std::fs::write(&file, "{").unwrap();
            let load = || SettingsStore::load(Some(file.clone()), Ok(RunEntry::Absent));
            let no_run = |_: bool| panic!("the startup entry must not be touched");
            let absent = || Ok(RunEntry::Absent);

            let rig = Rig::new([0, 1, 2].map(|_| Fake::new(weekly(10.0, NOW))));
            let mut store = load();
            for trigger in [Trigger::Scheduled, Trigger::Manual] {
                rig.aggregator
                    .refresh(trigger, look(&mut store, trigger))
                    .await;
            }
            store.update(
                &json!({ "enabledServices": { "claude": true } }),
                no_run,
                absent,
            );
            assert!(store.connect_claude_after_recovery());
            for trigger in [Trigger::SettingsChange, Trigger::Scheduled] {
                rig.aggregator
                    .refresh(trigger, look(&mut store, trigger))
                    .await;
            }
            let mut store = load();
            rig.aggregator
                .refresh(
                    Trigger::Scheduled,
                    Policy {
                        revision: 9,
                        ..look(&mut store, Trigger::Scheduled)
                    },
                )
                .await;
            assert_eq!(rig.calls(), [0, 0, 0]);
            assert_eq!(rig.view(ServiceId::Claude).status, ServiceStatus::Idle);

            if resume_by_connecting {
                store.update(
                    &json!({ "enabledServices": { "antigravity": true } }),
                    no_run,
                    absent,
                );
                let policy = Policy {
                    revision: 10,
                    ..look(&mut store, Trigger::SettingsChange)
                };
                rig.connect(&[ServiceId::Antigravity], policy).await;
                rig.aggregator
                    .refresh(Trigger::SettingsChange, policy)
                    .await;
            } else {
                let policy = Policy {
                    revision: 10,
                    ..look(&mut store, Trigger::Manual)
                };
                rig.aggregator.refresh(Trigger::Manual, policy).await;
            }
            assert_eq!(rig.calls(), [1, 0, usize::from(resume_by_connecting)]);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[tokio::test]
    async fn turning_off_hides_and_cancels_even_if_it_cannot_be_saved() {
        let dir = std::env::temp_dir().join(format!("tokusa-test-{}-turn-off", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        let bytes = r#"{"schemaVersion":1,"enabledServices":{"claude":true,"codex":true,"antigravity":true},"autoRefresh":{"codex":true,"antigravity":true}}"#;
        std::fs::write(&file, bytes).unwrap();
        let mut store = SettingsStore::load(Some(file.clone()), Ok(RunEntry::Absent));

        let rig = Rig::new([0, 1, 2].map(|_| Fake::waiting(weekly(10.0, NOW))));
        let late = rig.spawn(Trigger::Scheduled, look(&mut store, Trigger::Scheduled));
        settle().await;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&file)
            .unwrap();
        let patch =
            json!({ "enabledServices": { "claude": false }, "showServices": { "codex": false } });
        store.update(
            &patch,
            |_| panic!("the startup entry must not be touched"),
            || Ok(RunEntry::Absent),
        );
        rig.aggregator
            .apply(look(&mut store, Trigger::SettingsChange));
        let left = rig.aggregator.snapshot().services;
        assert_eq!(left.keys().collect::<Vec<_>>(), [&ServiceId::Antigravity]);
        drop(lock);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), bytes);

        rig.fakes.iter().for_each(|f| f.gate.add_permits(1));
        late.await.unwrap();
        let shown_again =
            json!({ "enabledServices": { "claude": true }, "showServices": { "codex": true } });
        store.update(
            &shown_again,
            |_| panic!("the startup entry must not be touched"),
            || Ok(RunEntry::Absent),
        );
        rig.aggregator
            .apply(look(&mut store, Trigger::SettingsChange));
        assert_eq!(
            rig.view(ServiceId::Claude).weekly,
            None,
            "the late result was dropped"
        );
        assert!(
            rig.view(ServiceId::Codex).weekly.is_some(),
            "a hidden service keeps its value"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn hidden_services_reach_neither_the_webview_nor_the_tray() {
        let secret = |used_percent| {
            let window = UsageWindow {
                used_percent,
                reset_at_ms: Some(NOW + 61 * MINUTE),
                group: None,
            };
            Observation::new(&[(WindowKind::FiveHour, window)], Some(NOW), NOW)
        };
        for error in [None, Some(FetchError::UnexpectedChild)] {
            let hidden_result = error.map_or(secret(37.3), Err);
            let fakes = [
                Fake::new(hidden_result),
                Fake::new(secret(12.0)),
                Fake::new(hidden_result),
            ];
            let rig = Rig::new(fakes);
            let mut store = SettingsStore::load(None, Ok(RunEntry::Absent));
            let no_run = |_: bool| panic!("the startup entry must not be touched");
            for (hide, left) in [
                (json!({ "claude": false }), vec!["codex", "antigravity"]),
                (json!({ "antigravity": false }), vec!["codex"]),
                (json!({ "codex": false }), vec![]),
            ] {
                store.update(&json!({ "showServices": hide }), no_run, || {
                    Ok(RunEntry::Absent)
                });
                let policy = Policy {
                    allowed: true,
                    enabled: [true; 3],
                    ..look(&mut store, Trigger::Manual)
                };
                let snapshot = rig.aggregator.refresh(Trigger::Manual, policy).await;
                let sent = serde_json::to_value(payload(&rig.aggregator, &store)).unwrap();
                let services = sent["snapshot"]["services"].as_object().unwrap();
                assert_eq!(services.len(), left.len());
                assert!(left.iter().all(|key| services.contains_key(*key)));
                let tooltip = tooltip_of_all(&snapshot, &store.view(), NOW);
                assert!(!tooltip.contains("Claude"));
                if left.len() < 2 {
                    let sent = sent["snapshot"].to_string();
                    for secret in ["37.3", "unexpectedChild"] {
                        assert!(!sent.contains(secret), "{secret}");
                    }
                    assert!(!tooltip.contains("37%") && !tooltip.contains("Antigravity"));
                }
                assert_eq!(tooltip.contains("표시할 서비스 없음"), left.is_empty());
                rig.at(rig.clock.load(Ordering::SeqCst) - NOW + REST);
            }
            assert_eq!(rig.calls(), [3, 3, 3], "hiding is not disconnecting");
        }
    }

    /// Reads a raw answer the way a service module has to: numbers in, everything else dropped.
    fn read_raw(raw: &Value) -> FakeResult {
        if raw.get("error").is_some() {
            return Err(FetchError::Unavailable);
        }
        let windows: Vec<_> = [
            ("fiveHour", WindowKind::FiveHour),
            ("weekly", WindowKind::Weekly),
        ]
        .into_iter()
        .filter_map(|(key, kind)| {
            let window = raw.get(key)?;
            let used_percent = window["usedPercent"].as_f64()?;
            Some((
                kind,
                UsageWindow {
                    used_percent,
                    reset_at_ms: window["resetAtMs"].as_i64(),
                    group: None,
                },
            ))
        })
        .collect();
        Observation::new(&windows, Some(NOW), NOW)
    }

    #[tokio::test]
    async fn private_text_in_an_answer_never_reaches_the_ui() {
        let marks = [
            "C:\\Users\\MARK",
            "MARK@example.com",
            "acct-MARK",
            "sk-MARK",
            "<img src=x onerror=MARK>",
        ];
        let text = marks.join(" ");
        let raws = [
            json!({ "account": text, "plan": text, "weekly": { "usedPercent": 25, "resetAtMs": NOW + MINUTE, "label": text } }),
            json!({ "fiveHour": { "usedPercent": text }, "weekly": { "usedPercent": 5, "resetAtMs": text } }),
            json!({ "error": text, "stderr": text }),
            json!({ "message": text }),
        ];
        for raw in raws {
            let rig = Rig::new([0, 1, 2].map(|_| Fake::new(read_raw(&raw))));
            let snapshot = rig.aggregator.refresh(Trigger::Manual, ALL_ON).await;
            let store = SettingsStore::load(None, Ok(RunEntry::Absent));
            let sent = serde_json::to_string(&payload(&rig.aggregator, &store)).unwrap();
            let tooltip = tooltip_of_all(&snapshot, &store.view(), NOW);
            for part in ["MARK", "Users", "@", "acct", "sk-", "<img"] {
                assert!(!sent.contains(part) && !tooltip.contains(part), "{part}");
                assert!(!format!("{snapshot:?}").contains(part));
            }
        }
    }

    #[test]
    fn payload_keeps_three_parts_and_puts_the_states_in_settings() {
        let store = SettingsStore::load(None, Ok(RunEntry::Absent));
        let sent = serde_json::to_value(payload(&unconnected(), &store)).unwrap();
        let keys: Vec<_> = sent.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["settings", "snapshot", "taskbar"]);
        assert_eq!(
            sent["settings"]["refreshIntervalSec"],
            json!({ "claude": 300, "codex": 300, "antigravity": 300 })
        );
        assert_eq!(sent["settings"]["claudeSource"], json!("statusline"));
        assert_eq!(sent["settings"]["settingsState"], json!("unavailable"));
        assert_eq!(sent["settings"]["resumeRequired"], json!(false));
        assert_eq!(sent["settings"]["runState"], json!("off"));
        assert_eq!(sent["settings"]["saveWarning"], json!([]));
        assert_eq!(sent["snapshot"]["services"], json!({}));
    }

    /// Codex as a real (fake) program behind the aggregator, the other two without a provider.
    fn with_codex(pc: &Pc) -> Arc<UsageAggregator> {
        let providers = [
            Provider::NotConnected,
            Provider::Cli(CliKind::Codex, pc.places()),
            Provider::NotConnected,
        ];
        Arc::new(UsageAggregator::with(providers, now_ms))
    }

    const CODEX_ON: Policy = Policy {
        enabled: [false, true, false],
        ..ALL_ON
    };

    #[tokio::test]
    async fn a_disconnected_or_blocked_codex_is_never_started() {
        let pc = Pc::with_codex("agg-off", "");
        let aggregator = with_codex(&pc);
        for policy in [
            Policy {
                enabled: [false; 3],
                ..CODEX_ON
            },
            Policy {
                enabled: [true, false, true],
                ..CODEX_ON
            },
            Policy {
                allowed: false,
                ..CODEX_ON
            },
        ] {
            for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
                aggregator.refresh(trigger, policy).await;
            }
        }
        assert_eq!(pc.note("starts"), "");
        pc.assert_nothing_is_running();
    }

    #[tokio::test]
    async fn disconnecting_ends_a_running_codex() {
        let pc = Pc::with_codex("agg-cancel", "read\nsleep 60000\n");
        let aggregator = with_codex(&pc);
        let running = aggregator.clone();
        let request = tokio::spawn(async move { running.refresh(Trigger::Manual, CODEX_ON).await });
        while pc.note("input").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        aggregator.apply(Policy {
            revision: 2,
            enabled: [false; 3],
            ..CODEX_ON
        });
        let snapshot = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .unwrap()
            .unwrap();
        assert!(snapshot.services.is_empty());
        pc.assert_nothing_is_running();
    }

    #[tokio::test]
    async fn an_unexpected_program_stops_scheduled_requests() {
        let pc = Pc::with_codex("agg-child", "start codex.exe child\nsleep 60000\n");
        let aggregator = with_codex(&pc);
        let code = |s: UsageSnapshot| s.services[&ServiceId::Codex].error_code;
        assert_eq!(
            code(aggregator.refresh(Trigger::Scheduled, CODEX_ON).await),
            Some("unexpectedChild")
        );
        for _ in 0..3 {
            assert_eq!(
                code(aggregator.refresh(Trigger::Scheduled, CODEX_ON).await),
                Some("unexpectedChild")
            );
        }
        assert_eq!(pc.note("starts"), "x");
        pc.assert_nothing_is_running();
    }

    /// Marks in every field that must not be passed on, looked for everywhere they could end up.
    #[tokio::test]
    async fn nothing_but_the_numbers_gets_out() {
        let bucket = json!({
            "limitId": "codex", "limitName": "MARK1", "primary": weekly_window(25), "secondary": null,
            "credits": { "balance": "MARK2" }, "planType": "MARK3"
        });
        let result = json!({
            "accountId": "MARK4", "planType": "MARK5", "credits": { "balance": "MARK6" },
            "rateLimitResetCredits": { "availableCount": 1, "credits": [{ "id": "MARK7" }] },
            "ordinaryUsageAllowed": true, "rateLimits": bucket,
            "rateLimitsByLimitId": { "codex": bucket, "MARK8": bucket }
        });
        let error = json!({ "id": 2, "error": {
            "code": -32603, "message": "MARK9 C:\\Users\\MARK", "data": { "detail": "MARK" }
        } });
        for (name, last, ok) in [
            ("agg-marks", answer(result), true),
            ("agg-marks-error", format!("say {error}\n"), false),
        ] {
            let script = format!("complain 10\n{HELLO}{last}until-closed\n");
            let pc = Pc::with_codex(name, &script);
            let aggregator = with_codex(&pc);
            let snapshot = aggregator.refresh(Trigger::Manual, CODEX_ON).await;
            assert_eq!(
                snapshot.services[&ServiceId::Codex].error_code,
                (!ok).then_some("unavailable")
            );
            let store = SettingsStore::load(None, Ok(RunEntry::Absent));
            let sent = payload(&aggregator, &store);
            let tooltip = tooltip_of_all(&sent.snapshot, &sent.settings, now_ms());
            let kept = format!(
                "{:?}",
                aggregator.state.lock().unwrap().slots[1].observation
            );
            let seen = format!("{}{tooltip}{kept}", serde_json::to_string(&sent).unwrap());
            for hidden in ["MARK", "Users", "tokusa-test", "codex.exe", "-32603"] {
                assert!(!seen.contains(hidden), "{hidden}");
            }
            // The only file tokusa wrote is the choice of the installation.
            assert_eq!(
                pc.files_of_tokusa(),
                [(
                    "cli-paths.json".to_string(),
                    json!({ "codex": { "kind": "known", "locationId": "codexNpm" } })
                )]
            );
            pc.assert_nothing_is_running();
        }
    }

    #[tokio::test]
    async fn scheduled_requests_wait_until_the_user_has_fixed_it() {
        for error in [
            FetchError::MissingCli,
            FetchError::PathChanged,
            FetchError::AuthRequired,
        ] {
            for (broken, fine) in [(1, 2), (2, 1)] {
                let rig = Rig::new([0; 3].map(|_| Fake::new(weekly(10.0, NOW))));
                rig.fakes[broken].set(Err(error));
                let calls = |n: usize| assert_eq!(rig.calls()[broken], n, "{error:?}");
                let manual = || rig.aggregator.refresh(Trigger::Manual, ALL_ON);
                let scheduled = || {
                    rig.later(5);
                    rig.aggregator.refresh(Trigger::Scheduled, ALL_ON)
                };
                scheduled().await;
                scheduled().await;
                calls(1);
                assert_eq!(rig.calls()[fine], 2, "another service goes on");
                // Every press of the button is one attempt, and a failed one does not start the
                // schedule. While there is nothing to run, it is none at all.
                let fixed = || {
                    let id = ServiceId::ALL[broken];
                    rig.aggregator.set_obstacle(id, None, true);
                };
                if is_obstacle(error) {
                    assert_eq!(rig.aggregator.allowed()[broken], None);
                    manual().await;
                    calls(1);
                    fixed();
                }
                scheduled().await;
                calls(1);
                manual().await;
                scheduled().await;
                calls(2);
                fixed();
                rig.fakes[broken].set(Err(FetchError::Unavailable));
                manual().await;
                scheduled().await;
                calls(3);
                rig.fakes[broken].set(weekly(20.0, NOW));
                manual().await;
                scheduled().await;
                calls(5);
            }
        }
    }

    #[tokio::test]
    async fn after_an_unexpected_program_nothing_is_scheduled_until_it_is_turned_on_again() {
        let rig = Rig::new([0; 3].map(|_| Fake::new(Err(FetchError::UnexpectedChild))));
        let refresh = |trigger, policy| {
            rig.later(5);
            rig.aggregator.refresh(trigger, policy)
        };
        refresh(Trigger::Scheduled, ALL_ON).await;
        rig.fakes[1].set(weekly(20.0, NOW));
        refresh(Trigger::Manual, ALL_ON).await;
        assert_eq!(rig.view(ServiceId::Codex).status, ServiceStatus::Ok);
        rig.fakes[1].set(Err(FetchError::PathChanged));
        refresh(Trigger::Manual, ALL_ON).await;
        rig.fakes[1].set(weekly(20.0, NOW));
        rig.aggregator.set_obstacle(ServiceId::Codex, None, true);
        refresh(Trigger::Manual, ALL_ON).await;
        refresh(Trigger::Scheduled, ALL_ON).await;
        assert_eq!(rig.calls(), [4, 4, 4]);

        rig.aggregator.apply(Policy {
            revision: 2,
            enabled: [true, false, true],
            ..ALL_ON
        });
        // Connected again, which asks once. The automatic refresh is off after that.
        let again = Policy {
            revision: 3,
            auto: [true, false, true],
            ..ALL_ON
        };
        rig.later(5);
        rig.connect(&[ServiceId::Codex], again).await;
        refresh(Trigger::Scheduled, again).await;
        assert_eq!(rig.calls(), [4, 5, 4]);
        let on = Policy {
            revision: 4,
            auto: [true; 3],
            ..again
        };
        refresh(Trigger::SettingsChange, on).await;
        refresh(Trigger::Scheduled, on).await;
        assert_eq!(rig.calls(), [4, 7, 4]);
    }

    #[tokio::test]
    async fn connecting_again_is_one_attempt() {
        for error in [
            FetchError::UnexpectedChild,
            FetchError::PathChanged,
            FetchError::AuthRequired,
        ] {
            let rig = Rig::new([0; 3].map(|_| Fake::new(Err(error))));
            let refresh = |trigger, policy| {
                rig.later(5);
                rig.aggregator.refresh(trigger, policy)
            };
            refresh(Trigger::Scheduled, ALL_ON).await;
            rig.aggregator.apply(Policy {
                revision: 2,
                enabled: [false; 3],
                ..ALL_ON
            });
            // Failing in a different way does not start the schedule either.
            rig.fakes[1].set(Err(FetchError::Timeout));
            let again = Policy {
                revision: 3,
                auto: [false; 3],
                ..ALL_ON
            };
            rig.later(5);
            rig.connect(&ServiceId::ALL, again).await;
            refresh(Trigger::Scheduled, again).await;
            assert_eq!(rig.calls(), [2, 2, 2], "{error:?}");
            let on = Policy {
                revision: 4,
                auto: [true; 3],
                ..again
            };
            // Turning it on is enough after an unexpected program, and after nothing else.
            let ended = error == FetchError::UnexpectedChild;
            for (trigger, calls) in [(Trigger::SettingsChange, 3), (Trigger::Scheduled, 4)] {
                rig.fakes[1].set(weekly(1.0, NOW));
                refresh(trigger, on).await;
                let calls = if ended { calls } else { 2 };
                assert_eq!(rig.calls()[1], calls, "{error:?}");
            }
            if ended {
                continue;
            }
            refresh(Trigger::Manual, on).await;
            refresh(Trigger::Scheduled, on).await;
            assert_eq!(rig.calls()[1], 4, "{error:?}");
        }
    }

    #[tokio::test]
    async fn an_ordinary_failure_is_tried_again_on_schedule() {
        for error in [
            FetchError::Unavailable,
            FetchError::Timeout,
            FetchError::InvalidData,
            FetchError::NoData,
        ] {
            let rig = Rig::new([0; 3].map(|_| Fake::new(Err(error))));
            rig.aggregator.refresh(Trigger::Scheduled, ALL_ON).await;
            rig.later(5);
            rig.aggregator.refresh(Trigger::Scheduled, ALL_ON).await;
            // What Claude Code left is read by `poll`.
            assert_eq!(rig.calls(), [1, 2, 2], "{error:?}");
        }
    }

    impl Rig {
        fn at(&self, ms: i64) {
            self.clock.store(NOW + ms, Ordering::SeqCst);
        }
        async fn asked(&self, trigger: Trigger, policy: Policy) -> [usize; 3] {
            let before = self.calls();
            self.aggregator.refresh(trigger, policy).await;
            let after = self.calls();
            [0, 1, 2].map(|i| after[i] - before[i])
        }
    }

    const FAILED: FakeResult = Err(FetchError::Unavailable);
    const SECOND: i64 = 1000;

    fn every(minutes: i64) -> Policy {
        Policy {
            interval_ms: [minutes * MINUTE; 3],
            ..ALL_ON
        }
    }

    const FIVE: i64 = 5 * MINUTE;
    const REST: i64 = 65 * SECOND;
    /// Those that can be chosen.
    const INTERVALS: [i64; 4] = [90 * SECOND, 3 * MINUTE, FIVE, 10 * MINUTE];
    const LIMITED: FakeResult = Err(FetchError::Limited { retry_at_ms: None });

    /// One service that is asked through its CLI, with a clock that can be set and a counter that
    /// cannot.
    struct CliRig {
        id: ServiceId,
        cli: Fake,
        file: Fake,
        /// What the others would answer. They are off unless a test turns them on.
        others: Fake,
        count: Arc<AtomicI64>,
        ahead: Arc<AtomicI64>,
        aggregator: Arc<UsageAggregator>,
        policy: std::cell::Cell<Policy>,
        /// For the last new connection, as long as nobody has used it.
        connected: std::cell::Cell<Option<QueryPermit>>,
    }

    impl CliRig {
        fn with(id: ServiceId, cli: Fake, provider: Provider, auto: bool) -> Self {
            let (count, ahead) = (Arc::new(AtomicI64::new(0)), Arc::new(AtomicI64::new(NOW)));
            let (now, counter, set) = (count.clone(), count.clone(), ahead.clone());
            let file = Fake::new(weekly(77.0, NOW));
            let others = Fake::new(weekly(55.0, NOW));
            let mut providers = [
                Provider::Fake(file.clone()),
                Provider::Fake(others.clone()),
                Provider::Fake(others.clone()),
            ];
            let mut claude_cli = Provider::Fake(others.clone());
            match id {
                ServiceId::Claude => claude_cli = provider,
                _ => providers[id as usize] = provider,
            }
            let aggregator = Arc::new(UsageAggregator::with_claude_cli(
                providers,
                claude_cli,
                move || now.load(Ordering::SeqCst) + set.load(Ordering::SeqCst),
                move || counter.load(Ordering::SeqCst),
            ));
            let policy = Policy {
                enabled: ServiceId::ALL.map(|other| other == id),
                claude_source: ClaudeSource::Cli,
                auto: [auto; 3],
                ..ALL_ON
            };
            let policy = std::cell::Cell::new(policy);
            aggregator.apply(policy.get());
            Self {
                id,
                cli,
                file,
                others,
                count,
                ahead,
                aggregator,
                policy,
                connected: Default::default(),
            }
        }
        fn new(id: ServiceId, cli: Fake, auto: bool) -> Self {
            Self::with(id, cli.clone(), Provider::Fake(cli), auto)
        }
        fn answering(id: ServiceId, auto: bool) -> Self {
            Self::new(id, Fake::new(weekly(92.0, NOW)), auto)
        }
        fn at(&self, ms: i64) {
            self.count.store(ms, Ordering::SeqCst);
        }
        fn change(&self, change: impl FnOnce(&mut Policy)) {
            let mut policy = self.policy.get();
            change(&mut policy);
            policy.revision += 1;
            self.policy.set(policy);
            self.aggregator.apply(policy);
        }
        fn auto(&self, on: bool) {
            self.change(|policy| policy.auto[self.id as usize] = on);
        }
        fn every(&self, interval_ms: i64) {
            self.change(|policy| policy.interval_ms[self.id as usize] = interval_ms);
        }
        /// By the user, which leaves the automatic refresh off.
        fn connect(&self, on: bool) {
            let i = self.id as usize;
            self.change(|policy| {
                policy.enabled[i] = on;
                policy.auto[i] = false;
            });
            let connected = ServiceId::ALL.map(|id| on && id == self.id);
            let permits = self.aggregator.permits(Trigger::Connected, connected);
            self.connected.set(permits.into_iter().next());
        }
        fn source(&self, source: ClaudeSource) {
            self.connect(false);
            self.change(|policy| policy.claude_source = source);
            self.connect(true);
            self.connected.take();
        }
        /// How often the CLI ran for that.
        async fn asked(&self, trigger: Trigger) -> usize {
            let before = self.cli.calls();
            let due = self.aggregator.is_due();
            if trigger == Trigger::SettingsChange {
                let connected = self.connected.take();
                self.aggregator.run(connected.into_iter().collect()).await;
            }
            self.aggregator.query_all(trigger).await;
            let asked = self.cli.calls() - before;
            assert!(trigger != Trigger::Scheduled || asked <= usize::from(due));
            asked
        }
        /// Everything that could make it run at this moment, one after the other.
        async fn all(&self) -> usize {
            let mut asked = 0;
            for trigger in [Trigger::Poll, Trigger::Scheduled, Trigger::SettingsChange] {
                asked += self.asked(trigger).await;
            }
            asked + self.asked(Trigger::Manual).await
        }
        fn view(&self) -> ServiceView {
            self.aggregator.snapshot().services[&self.id].clone()
        }
        fn phase(&self) -> (SyncPhase, Option<i64>) {
            let sync = self.view().sync;
            (sync.phase, sync.retry_at_ms)
        }
        /// From when on the user can ask.
        fn manual(&self) -> Option<i64> {
            self.view().sync.manual_at_ms
        }
    }

    #[tokio::test]
    async fn neither_connecting_nor_looking_runs_the_cli_of_claude() {
        let rig = CliRig::answering(ServiceId::Claude, false);
        for _ in 0..3 {
            for trigger in [Trigger::SettingsChange, Trigger::Scheduled, Trigger::Poll] {
                assert_eq!(rig.asked(trigger).await, 0);
            }
            rig.aggregator.poll_claude().await;
            rig.at(rig.count.load(Ordering::SeqCst) + 20 * MINUTE);
            rig.connect(false);
            rig.connect(true);
            rig.change(|policy| policy.shown[0] ^= true);
            rig.change(|policy| policy.shown[0] ^= true);
            rig.change(|policy| policy.interval_ms[0] = 2 * FIVE);
        }
        let view = rig.view();
        assert_eq!(view.status, ServiceStatus::Idle);
        assert_eq!(
            (view.sync.completed_at_ms, view.observed_at_ms),
            (None, None)
        );
        assert_eq!(rig.phase(), (SyncPhase::Idle, None));
        assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Possible));
        assert_eq!(
            rig.file.calls(),
            0,
            "nor is the file of the other source read"
        );
        rig.cli.set(weekly(92.0, NOW + 60 * MINUTE));
        assert_eq!(rig.asked(Trigger::Manual).await, 1);
        assert_eq!(rig.view().weekly.unwrap().used_percent, 92.0);
        assert_eq!(rig.file.calls(), 0);
    }

    #[tokio::test]
    async fn every_cli_rests_for_65_seconds_after_every_run() {
        for (id, result) in ServiceId::ALL.into_iter().flat_map(|id| {
            [
                weekly(92.0, NOW),
                FAILED,
                Err(FetchError::Timeout),
                Err(FetchError::InvalidData),
                Err(FetchError::UnsupportedResponse),
                Err(FetchError::LimitsUnavailable),
                Err(FetchError::AuthRequired),
                Err(FetchError::NoData),
                Err(FetchError::UnexpectedChild),
            ]
            .map(|result| (id, result))
        }) {
            let rig = CliRig::new(id, Fake::new(result), false);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            let wait = Some(SyncChoice::WaitUntil(NOW + REST));
            for at in [0, 1, 64_999] {
                rig.at(at);
                assert_eq!(rig.all().await, 0, "{result:?} {at}");
                assert_eq!(rig.manual(), Some(NOW + REST), "{result:?}");
                assert_eq!(rig.phase().1, None, "nothing comes by itself");
                assert_eq!(rig.aggregator.sync_choice(), wait);
            }
            // Nothing of this shortens it.
            for round in 0..3 {
                rig.connect(false);
                rig.connect(true);
                assert_eq!(rig.all().await, 0);
                if id == ServiceId::Claude {
                    rig.source(ClaudeSource::Statusline);
                    assert_eq!(rig.all().await, 0);
                    rig.source(ClaudeSource::Cli);
                    assert_eq!(rig.all().await, 0);
                }
                for interval in INTERVALS {
                    rig.every(interval);
                    assert_eq!(rig.all().await, 0);
                }
                rig.auto(true);
                assert_eq!(rig.all().await, 0, "{result:?} {round}");
                assert_eq!(rig.aggregator.sync_choice(), wait);
            }
            rig.at(65_000);
            rig.cli.set(weekly(1.0, NOW));
            let both = [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange];
            let both = both.map(|trigger| {
                let aggregator = rig.aggregator.clone();
                tokio::spawn(async move { aggregator.query_all(trigger).await })
            });
            for one in both {
                one.await.unwrap();
            }
            assert_eq!(rig.cli.calls(), 2, "{result:?}");
        }
    }

    /// The user has connected it, so that is what they want to see. What cannot be asked then is
    /// not asked later either.
    #[tokio::test]
    async fn connecting_asks_codex_and_antigravity_once_and_claude_never() {
        for id in ServiceId::ALL {
            let once = usize::from(id != ServiceId::Claude);
            let rig = CliRig::answering(id, false);
            // What was connected before is not connected by starting the app.
            for at in [0, 10 * MINUTE] {
                rig.at(at);
                for trigger in [Trigger::SettingsChange, Trigger::Scheduled, Trigger::Poll] {
                    assert_eq!(rig.asked(trigger).await, 0, "{id:?}");
                }
            }
            // Nor is what is off and on again only in the settings, when they can be read again.
            for on in [false, true] {
                rig.change(|policy| policy.enabled[id as usize] = on);
                assert_eq!(rig.asked(Trigger::SettingsChange).await, 0, "{id:?}");
            }
            for round in 1..=2 {
                rig.at(round * 20 * MINUTE);
                rig.connect(false);
                rig.connect(true);
                // A look at the schedule in between does not take it away.
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
                assert_eq!(rig.asked(Trigger::SettingsChange).await, once, "{id:?}");
                for at in [0, 64_999, 65_000, FIVE, 10 * MINUTE] {
                    rig.at(round * 20 * MINUTE + at);
                    for trigger in [Trigger::SettingsChange, Trigger::Scheduled, Trigger::Poll] {
                        assert_eq!(rig.asked(trigger).await, 0, "{id:?} {at}");
                    }
                }
            }
            // Too early: skipped, also when the time has come.
            rig.at(60 * MINUTE);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            rig.connect(false);
            rig.connect(true);
            assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
            assert_eq!(rig.phase(), (SyncPhase::Idle, None));
            assert_eq!(rig.manual(), Some(NOW + 60 * MINUTE + REST));
            rig.at(60 * MINUTE + REST);
            assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Possible));
        }
    }

    #[tokio::test]
    async fn a_run_that_was_given_up_counts_and_one_that_never_began_does_not() {
        for id in ServiceId::ALL {
            let rig = CliRig::new(id, Fake::waiting(weekly(1.0, NOW)), false);
            let aggregator = rig.aggregator.clone();
            let request = tokio::spawn(async move { aggregator.query_all(Trigger::Manual).await });
            settle().await;
            assert_eq!(rig.phase(), (SyncPhase::Running, None));
            assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Running));
            rig.at(10 * SECOND);
            rig.connect(false);
            request.await.unwrap();
            rig.cli.gate.add_permits(100);
            rig.connect(true);
            assert_eq!(rig.phase(), (SyncPhase::Idle, None));
            assert_eq!(rig.manual(), Some(NOW + REST + 10 * SECOND));
            rig.at(REST + 10 * SECOND - 1);
            assert_eq!(rig.all().await, 0);
            rig.at(REST + 10 * SECOND);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);

            // Its file was replaced before it could start, say: tried again like after any failure,
            // and by the user at once.
            let tries = Arc::new(AtomicUsize::new(0));
            let count = tries.clone();
            let never = Provider::Watched(Box::new(move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
                FAILED
            }));
            let tries = || tries.load(Ordering::SeqCst);
            let rig = CliRig::with(id, Fake::new(FAILED), never, true);
            rig.every(2 * FIVE);
            rig.asked(Trigger::Scheduled).await;
            let next = Some(NOW + 2 * FIVE);
            assert_eq!((tries(), rig.phase()), (1, (SyncPhase::Failed, next)));
            assert_eq!(rig.manual(), None);
            for (at, all) in [(2 * FIVE - 1, 1), (2 * FIVE, 2)] {
                rig.at(at);
                rig.asked(Trigger::Scheduled).await;
                assert_eq!(tries(), all);
            }
            rig.asked(Trigger::Manual).await;
            assert_eq!(tries(), 3);
        }
    }

    /// Until the last of its processes has ended, a CLI is still running for the next one.
    #[tokio::test]
    async fn nothing_is_started_while_an_earlier_run_still_ends() {
        for id in ServiceId::ALL {
            let rig = CliRig::answering(id, false);
            let ending = {
                let state = rig.aggregator.state.lock().unwrap();
                state.runs[id as usize].begin(rig.aggregator.counter.clone(), Gate::new(), None)
            };
            ending.start();
            rig.connect(false);
            rig.connect(true);
            assert_eq!(rig.all().await, 0, "{id:?}");
            assert_eq!(rig.phase().0, SyncPhase::Running);
            assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Running));
            rig.at(3 * SECOND);
            drop(ending);
            assert_eq!(rig.manual(), Some(NOW + 3 * SECOND + REST));
            rig.at(3 * SECOND + REST - 1);
            assert_eq!(rig.all().await, 0);
            rig.at(3 * SECOND + REST);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
        }
    }

    #[tokio::test]
    async fn the_automatic_refresh_begins_at_once_or_as_soon_as_it_can() {
        let all = |id| INTERVALS.map(|interval| (id, interval));
        for (id, interval) in ServiceId::ALL.into_iter().flat_map(all) {
            // On when the app starts.
            let rig = CliRig::answering(id, true);
            rig.every(interval);
            assert!(rig.aggregator.is_due());
            assert_eq!(
                rig.phase(),
                (SyncPhase::Running, None),
                "nothing else is told first"
            );
            assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Running));
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            assert_eq!(rig.phase().1, Some(NOW + interval));
            assert_eq!(rig.manual(), Some(NOW + REST));
            assert_eq!(rig.all().await, 0);
            rig.at(interval - 1);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            rig.at(interval);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);

            // Off when the app starts, and as long as it is.
            let rig = CliRig::answering(id, false);
            rig.every(interval);
            for at in [0, REST, interval, 10 * MINUTE, 60 * MINUTE] {
                rig.at(at);
                assert_eq!(rig.phase(), (SyncPhase::Idle, None));
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
                assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
            }
            // Turned on, without a run before.
            rig.auto(true);
            assert_eq!(rig.asked(Trigger::SettingsChange).await, 1);
            // The same value again, or another interval, does not turn it on.
            rig.at(60 * MINUTE + REST);
            rig.auto(true);
            assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            assert_eq!(rig.phase().1, Some(NOW + 60 * MINUTE + interval));

            // On and off until one millisecond before: nothing. From then on exactly one.
            for (last, runs) in [(true, 1), (false, 0)] {
                let rig = CliRig::answering(id, false);
                rig.every(interval);
                assert_eq!(rig.asked(Trigger::Manual).await, 1);
                for at in [0, 1, 30 * SECOND, 64_999] {
                    rig.at(at);
                    for on in [true, false, true] {
                        rig.auto(on);
                        assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
                        assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
                    }
                    assert_eq!(rig.phase().1, Some(NOW + REST));
                    assert_eq!(rig.manual(), Some(NOW + REST));
                    assert_eq!(rig.view().observed_at_ms, Some(NOW));
                    rig.auto(last);
                }
                rig.at(65_000);
                assert_eq!(rig.asked(Trigger::Scheduled).await, runs, "{interval}");
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
                rig.at(REST + interval - 1);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
                rig.at(REST + interval);
                assert_eq!(rig.asked(Trigger::Scheduled).await, runs);
            }
            // Long after the last run it is asked at once.
            let rig = CliRig::answering(id, false);
            rig.every(interval);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            rig.at(REST);
            rig.auto(true);
            assert_eq!(rig.asked(Trigger::SettingsChange).await, 1);
        }
        // Turned on while it runs: that one is the first.
        for id in ServiceId::ALL {
            let rig = CliRig::new(id, Fake::waiting(weekly(1.0, NOW)), false);
            let aggregator = rig.aggregator.clone();
            let request = tokio::spawn(async move { aggregator.query_all(Trigger::Manual).await });
            settle().await;
            for on in [true, false, true] {
                rig.auto(on);
                assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
            }
            rig.cli.gate.add_permits(100);
            request.await.unwrap();
            assert_eq!(rig.phase(), (SyncPhase::Updated, Some(NOW + FIVE)));
            rig.at(FIVE);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            assert_eq!(rig.cli.calls(), 2);
        }
    }

    /// In every state of `everyState` in `ui.test.mjs`, in the same order: whether the user can ask.
    /// That test counts the same for the button and finds the same sums. Here it is the menu, the sum
    /// of the hidden ones, the tooltip and whether a click really leads to a request.
    const EVERY_STATE: [(&str, usize, usize, u64); 4] = [
        ("claude", 210, 30, 0x9150_76b4_3469_4713),
        ("codex", 7200, 384, 0xe32f_cfa7_911a_a8a5),
        ("antigravity", 7200, 384, 0xe32f_cfa7_911a_a8a5),
        ("claude cli", 7920, 432, 0x59d5_41ab_035d_2a45),
    ];

    #[test]
    fn in_every_state_a_sync_is_offered_exactly_if_it_would_ask() {
        const ALL: [&str; 22] = [
            "rest",
            "done",
            "running",
            "retried",
            "failed",
            "missing",
            "limited",
            "free",
            "rests",
            "over",
            "waits",
            "waited",
            "late",
            "first",
            "never",
            "environment",
            "cleared",
            "replaced",
            "delayed",
            "strayed",
            "blocked",
            "strange",
        ];
        let found = EVERY_STATE.map(|(name, ..)| {
            let id = match name {
                "codex" => ServiceId::Codex,
                "antigravity" => ServiceId::Antigravity,
                _ => ServiceId::Claude,
            };
            let runs_cli = name != "claude";
            let queries = ALL
                .into_iter()
                .enumerate()
                .filter(|&(n, query)| match name {
                    "claude" => n < 8 && query != "limited",
                    "claude cli" => true,
                    _ => n < 20,
                });
            // FNV-1a.
            let (mut states, mut offered, mut sum) = (0, 0, 0xcbf2_9ce4_8422_2325_u64);
            let either: &[bool] = if runs_cli { &[false, true] } else { &[false] };
            let setups: &[Option<CliSetup>] = match runs_cli {
                true => &[
                    None,
                    Some(CliSetup::DiscoverOnce),
                    Some(CliSetup::ChooseRequired),
                ],
                false => &[None],
            };
            for (_, query) in queries {
                for has_value in [true, true, false] {
                    for settings_state in [
                        SettingsState::Ready,
                        SettingsState::Corrupt,
                        SettingsState::Unreadable,
                        SettingsState::Unsupported,
                        SettingsState::Unavailable,
                    ] {
                        for resume in [false, true] {
                            for &held in either {
                                for &manual in either {
                                    for &setup in setups {
                                        let can = can_ask(
                                            id,
                                            runs_cli,
                                            query,
                                            has_value,
                                            settings_state,
                                            resume,
                                            held,
                                            manual,
                                            setup,
                                        );
                                        states += 1;
                                        offered += usize::from(can);
                                        sum ^= u64::from(can);
                                        sum = sum.wrapping_mul(0x0000_0100_0000_01b3);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            (name, states, offered, sum)
        });
        assert_eq!(found, EVERY_STATE);
        assert_eq!(
            found.iter().map(|(_, states, ..)| states).sum::<usize>(),
            22_530
        );
    }

    /// One of those states. Everything that says whether the user can ask has to say the same.
    #[allow(clippy::too_many_arguments)]
    fn can_ask(
        id: ServiceId,
        runs_cli: bool,
        query: &str,
        has_value: bool,
        settings_state: SettingsState,
        resume: bool,
        held: bool,
        manual: bool,
        setup: Option<CliSetup>,
    ) -> bool {
        let i = id as usize;
        let none = || [0; 3].map(|_| Provider::NotConnected);
        let count = 20 * MINUTE;
        let aggregator =
            UsageAggregator::with_claude_cli(none(), Provider::NotConnected, || NOW, move || count);
        let ready = settings_state == SettingsState::Ready;
        let policy = Policy {
            allowed: ready && !resume,
            resumable: ready && resume,
            enabled: ServiceId::ALL.map(|other| other == id),
            claude_source: if runs_cli {
                ClaudeSource::Cli
            } else {
                ClaudeSource::Statusline
            },
            waiting: ServiceId::ALL.map(|other| setup.filter(|_| other == id)),
            auto: [!manual; 3],
            held: [held; 3],
            ..ALL_ON
        };
        aggregator.apply(policy);
        let gate = Gate::new();
        gate.begin(|| Ok(())).unwrap();
        // Still there until the end.
        let mut late = None;
        {
            let mut state = aggregator.state.lock().unwrap();
            let state = &mut *state;
            let slot = &mut state.slots[i];
            if matches!(query, "running" | "retried") {
                slot.request = Some(Request {
                    gate: Arc::downgrade(&gate),
                    trigger: Trigger::Manual,
                    _cancel: oneshot::channel().0,
                });
            }
            slot.first = query == "first" && !manual;
            slot.error = match query {
                "retried" | "missing" => Some(FetchError::MissingCli),
                "failed" | "late" => Some(FetchError::Timeout),
                "limited" | "free" => Some(FetchError::Limited { retry_at_ms: None }),
                "waits" | "waited" => Some(FetchError::Unavailable),
                "blocked" => Some(FetchError::TrafficRestricted),
                "strange" => Some(FetchError::UnsupportedResponse),
                "strayed" => Some(FetchError::UnexpectedChild),
                _ => None,
            };
            let ago = match query {
                "never" | "cleared" | "blocked" => None,
                "done" | "rests" => Some(SECOND),
                "waits" | "late" => Some(18 * SECOND),
                "over" => Some(REST - 1),
                "first" => Some(MINUTE),
                "limited" => Some(4 * MINUTE),
                "free" | "strange" => Some(FIVE),
                _ => Some(70 * SECOND),
            };
            if let Some(ago) = ago {
                let done = count - ago;
                slot.sync.completed_at_ms = Some(NOW - ago);
                slot.from = Some(done);
                let now = Now {
                    ms: NOW - ago,
                    count: done,
                    ahead: NOW - count,
                };
                // What has rested long enough, or was only read, has nothing to wait for.
                if runs_cli && query != "done" {
                    let run = state.runs[i].begin(Arc::new(move || done), Gate::new(), None);
                    run.start();
                    let error = slot.error;
                    slot.timing.finish(error, true, Trigger::Scheduled, &now);
                }
            }
            if matches!(query, "environment" | "cleared" | "replaced") {
                slot.set_obstacle(
                    Some(FetchError::EnvironmentUnsupported),
                    id == ServiceId::Claude,
                );
                if query != "environment" {
                    slot.set_obstacle(None, id == ServiceId::Claude);
                }
            }
            if has_value {
                slot.observation = weekly(82.0, NOW).ok();
            }
            if matches!(query, "delayed" | "strayed") {
                let run = state.runs[i].begin(Arc::new(|| 0), gate.clone(), None);
                run.lasts(Duration::ZERO);
                state.runs[i].look(count);
                late = Some(run);
            }
        }
        let offers = |choice| choice == Some(SyncChoice::Possible);
        let menu = offers(aggregator.sync_choice());
        let runtime = RuntimeState {
            settings_state,
            resume_required: resume,
            run_state: RunState::Off,
            save_warning: Vec::new(),
            cli_setup: {
                let mut setups = CliSetups::default();
                if runs_cli {
                    setups.set(id.kind(), setup);
                }
                setups
            },
            retry_requires_user: Default::default(),
        };
        let settings = Settings {
            claude_source: policy.claude_source,
            ..Settings::default()
        };
        let view = SettingsView::from_state(&settings, runtime);
        let seen = &aggregator.snapshot().services[&id];
        let tooltip = says_can_sync(id, seen, &view);

        // Hidden, it counts the same. A click resumes, and looks for a program that is not known.
        let mut next = Policy {
            revision: 2,
            shown: [false; 3],
            ..policy
        };
        aggregator.apply(next);
        let hidden = offers(aggregator.snapshot().hidden_sync);
        next.revision = 3;
        next.allowed |= next.resumable;
        next.waiting[i] = setup.filter(|&setup| setup == CliSetup::ChooseRequired);
        aggregator.apply(next);
        let asked = aggregator.reserve(Trigger::Manual, policy.enabled);
        let asks = asked.iter().any(|asked| asked.id() == id);
        let what = (query, settings_state, resume, held, manual, setup);
        assert_eq!([menu, hidden, tooltip], [asks; 3], "{id:?} {what:?}");
        drop(late);
        asks
    }

    /// The interval was changed during the wait after a failure, and then the automatic refresh was
    /// turned off and on: that is no reason to go back to the interval from before.
    #[tokio::test]
    async fn turning_it_off_and_on_does_not_shorten_the_wait_after_a_failure() {
        for id in ServiceId::ALL {
            let rig = CliRig::new(id, Fake::new(FAILED), true);
            rig.every(90 * SECOND);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            rig.at(30 * SECOND);
            rig.every(10 * MINUTE);
            rig.at(40 * SECOND);
            rig.auto(false);
            rig.auto(true);
            assert_eq!(rig.phase().1, Some(NOW + 10 * MINUTE), "{id:?}");
            for at in [40 * SECOND, REST, FIVE, 10 * MINUTE - 1] {
                rig.at(at);
                assert_eq!(rig.asked(Trigger::SettingsChange).await, 0, "{id:?} {at}");
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{id:?} {at}");
            }
            rig.at(10 * MINUTE);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1, "{id:?}");
        }
    }

    /// What waits for its first round when the schedule stops has none to make up for: neither when
    /// the reason is gone, nor right after the user has asked.
    #[tokio::test]
    async fn a_stop_cancels_the_first_round() {
        const LATER: i64 = 60 * MINUTE;
        let refused = FetchError::EnvironmentUnsupported;
        for id in ServiceId::ALL {
            let rig = CliRig::answering(id, false);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            rig.at(10 * SECOND);
            rig.auto(true);
            assert_eq!(rig.phase().1, Some(NOW + REST), "{id:?}");
            rig.aggregator.set_obstacle(id, Some(refused), true);
            assert_eq!(rig.phase(), (SyncPhase::Failed, None), "{id:?}");
            rig.aggregator.set_obstacle(id, None, true);
            assert_eq!(rig.phase(), (SyncPhase::Cleared, None), "{id:?}");
            rig.at(LATER);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{id:?}");
            assert_eq!(rig.asked(Trigger::SettingsChange).await, 0, "{id:?}");
            assert_eq!(rig.asked(Trigger::Manual).await, 1, "{id:?}");
            assert_eq!(rig.phase().1, Some(NOW + LATER + FIVE), "{id:?}");
            rig.at(LATER + FIVE - 1);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{id:?}");
            rig.at(LATER + FIVE);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1, "{id:?}");
        }
    }

    /// The first request after turning it on is one of the schedule, whoever comes first. Those of
    /// the user are not: a sync, and the one right after connecting.
    #[tokio::test]
    async fn the_first_round_is_a_step_of_the_schedule_and_a_request_of_the_user_is_none() {
        for id in ServiceId::ALL {
            for (on_at, asked_at) in [(290 * SECOND, 301 * SECOND), (301 * SECOND, 301 * SECOND)] {
                for first in [Trigger::SettingsChange, Trigger::Scheduled] {
                    let rig = CliRig::new(id, Fake::new(FAILED), true);
                    rig.every(90 * SECOND);
                    assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                    rig.auto(false);
                    rig.at(on_at);
                    rig.auto(true);
                    rig.at(asked_at);
                    assert_eq!(rig.asked(first).await, 1, "{id:?} {on_at}");
                    let next = Some(NOW + asked_at + 10 * MINUTE);
                    assert_eq!(rig.phase().1, next, "{id:?} {on_at} {first:?}");
                }
            }
            // At the first step, one millisecond before it may be asked and at that very moment.
            for (early, asked) in [(1, 0), (0, 1)] {
                let rig = CliRig::new(id, Fake::new(FAILED), true);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                rig.at(REST - early);
                rig.connect(false);
                rig.connect(true);
                let asked = if id == ServiceId::Claude { 0 } else { asked };
                assert_eq!(rig.asked(Trigger::SettingsChange).await, asked, "{id:?}");
                rig.at(REST);
                assert_eq!(
                    rig.asked(Trigger::SettingsChange).await,
                    0,
                    "not made up for"
                );
                rig.auto(true);
                let done = asked as i64 * REST;
                assert_eq!(rig.phase().1, Some(NOW + done + FIVE), "{id:?}");
                rig.at(done + REST);
                assert_eq!(rig.asked(Trigger::Manual).await, 1);
                assert_eq!(rig.phase().1, Some(NOW + done + REST + FIVE), "{id:?}");
            }
        }
    }

    /// Connecting again leaves the automatic refresh off, and turning it on is all that is needed
    /// after an unexpected program. After anything else that only the user can settle, it is not.
    #[tokio::test]
    async fn after_an_unexpected_program_and_a_new_connection_turning_it_on_is_enough() {
        for id in ServiceId::ALL {
            for (error, goes_on) in [
                (FetchError::UnexpectedChild, true),
                (FetchError::AuthRequired, false),
            ] {
                for wait in [30 * SECOND, 100 * SECOND] {
                    let rig = CliRig::new(id, Fake::new(Err(error)), true);
                    assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                    rig.cli.set(weekly(92.0, NOW));
                    rig.at(10 * SECOND);
                    rig.connect(false);
                    rig.connect(true);
                    assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
                    rig.at(wait);
                    rig.auto(true);
                    let due = goes_on.then_some(NOW + wait.max(REST));
                    let next = match rig.phase() {
                        (SyncPhase::Running, _) => Some(NOW + wait),
                        (_, next) => next,
                    };
                    assert_eq!(next, due, "{id:?} {error:?}");
                    rig.at(wait.max(REST));
                    let asked = rig.asked(Trigger::Scheduled).await;
                    assert_eq!(asked, usize::from(goes_on), "{id:?} {error:?}");
                }
            }
        }
    }

    /// Another interval counts from the end of the last run, and is no reason to ask at once.
    #[tokio::test]
    async fn another_interval_counts_from_the_last_run() {
        for id in ServiceId::ALL {
            // The first interval, when it is changed and to what, and when it is asked then.
            for (from, at, to, due) in [
                (10 * MINUTE, FIVE, 90 * SECOND, FIVE),
                (10 * MINUTE, 2 * MINUTE, FIVE, FIVE),
                (10 * MINUTE, 30 * SECOND, 90 * SECOND, 90 * SECOND),
                (90 * SECOND, 30 * SECOND, 10 * MINUTE, 10 * MINUTE),
                // Saved once more.
                (FIVE, 2 * MINUTE, FIVE, FIVE),
                (90 * SECOND, REST, 90 * SECOND, 90 * SECOND),
            ] {
                let case = format!("{id:?} {from} {at} {to}");
                let rig = CliRig::answering(id, true);
                rig.every(from);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                rig.at(at);
                rig.every(to);
                if due > at {
                    assert_eq!(rig.phase().1, Some(NOW + due), "{case}");
                    for early in [at, REST - 1, REST, due - 1] {
                        rig.at(early.clamp(at, due - 1));
                        assert_eq!(rig.asked(Trigger::SettingsChange).await, 0, "{case}");
                        assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{case}");
                    }
                }
                rig.at(due);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1, "{case}");
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{case}");
                assert_eq!(rig.phase().1, Some(NOW + due + to), "{case}");
            }
            // Neither a limit nor the step after a failure gets shorter. What was longer than that was
            // the interval.
            let limited = Err(FetchError::Limited {
                retry_at_ms: Some(NOW + 7 * MINUTE),
            });
            for (result, from, due) in [
                (FAILED, 10 * MINUTE, FIVE),
                (FAILED, 90 * SECOND, FIVE),
                (FAILED, 3 * MINUTE, FIVE),
                (limited, 90 * SECOND, 7 * MINUTE),
            ] {
                let rig = CliRig::new(id, Fake::new(result), true);
                rig.every(from);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                rig.at(3 * MINUTE);
                for to in [FIVE, 90 * SECOND] {
                    rig.every(to);
                    assert_eq!(rig.phase().1, Some(NOW + due), "{result:?}");
                }
                rig.at(due - 1);
                assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
                rig.at(due);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            }
            // The same while the first round after turning it on is waited for, in both directions.
            for (again, first) in [(false, 0), (true, 0), (true, 40 * SECOND)] {
                let rig = CliRig::new(id, Fake::new(FAILED), true);
                rig.every(90 * SECOND);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                for (to, due) in [(10 * MINUTE, 10 * MINUTE), (90 * SECOND, FIVE)] {
                    rig.at(first.max(30 * SECOND));
                    rig.every(to);
                    if again {
                        rig.auto(false);
                        rig.auto(true);
                    }
                    assert_eq!(rig.phase().1, Some(NOW + due), "{id:?} {again}");
                    rig.at(due - 1);
                    assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
                    assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
                }
            }
            // It may have come already. That request is one of the schedule like any other.
            let rig = CliRig::new(id, Fake::new(FAILED), true);
            rig.every(10 * MINUTE);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            rig.at(7 * MINUTE);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            rig.every(90 * SECOND);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            assert_eq!(rig.phase().1, Some(NOW + 17 * MINUTE), "the second step");
            // What is off or was stopped is not started by it.
            for (error, auto) in [(None, false), (Some(FetchError::AuthRequired), true)] {
                let rig = CliRig::new(id, Fake::new(error.map_or(weekly(1.0, NOW), Err)), auto);
                rig.every(10 * MINUTE);
                assert_eq!(rig.asked(Trigger::Manual).await, 1);
                rig.at(FIVE);
                rig.every(90 * SECOND);
                assert_eq!(rig.phase().1, None);
                assert_eq!(rig.asked(Trigger::SettingsChange).await, 0);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            }
        }
    }

    #[tokio::test]
    async fn the_user_can_ask_between_two_scheduled_requests() {
        for id in ServiceId::ALL {
            let rig = CliRig::answering(id, true);
            rig.every(2 * FIVE);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            rig.at(REST);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Possible));
            assert_eq!((rig.phase().1, rig.manual()), (Some(NOW + 2 * FIVE), None));
            rig.at(7 * MINUTE);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            // The schedule goes on from there.
            for (at, asked) in [(17 * MINUTE - 1, 0), (17 * MINUTE, 1)] {
                rig.at(at);
                assert_eq!(rig.asked(Trigger::Scheduled).await, asked, "{at}");
            }
        }
    }

    /// Each of them rests on its own, and a sync asks those that are free.
    #[tokio::test]
    async fn clis_that_ended_at_different_times_are_free_one_after_the_other() {
        let fakes = [0; 3].map(|_| Fake::new(weekly(1.0, NOW)));
        let [claude, codex, antigravity] = fakes.clone().map(Provider::Fake);
        let count = Arc::new(AtomicI64::new(0));
        let (now, counter) = (count.clone(), count.clone());
        let aggregator = UsageAggregator::with_claude_cli(
            [Provider::NotConnected, codex, antigravity],
            claude,
            move || NOW + now.load(Ordering::SeqCst),
            move || counter.load(Ordering::SeqCst),
        );
        aggregator.apply(Policy {
            claude_source: ClaudeSource::Cli,
            auto: [false; 3],
            ..ALL_ON
        });
        let calls = || [0, 1, 2].map(|i| fakes[i].calls());
        let press = |ids: Vec<ServiceId>| {
            let targets = ServiceId::ALL.map(|id| ids.contains(&id));
            aggregator.run(aggregator.permits(Trigger::Manual, targets))
        };
        for (i, id) in ServiceId::ALL.into_iter().enumerate() {
            count.store(i as i64 * 10 * SECOND, Ordering::SeqCst);
            press(vec![id]).await;
        }
        assert_eq!(calls(), [1, 1, 1]);
        let next = |ms| Some(SyncChoice::WaitUntil(NOW + ms));
        assert_eq!(aggregator.sync_choice(), next(REST), "the first of them");
        for (at, want) in [
            (REST - 1, [1, 1, 1]),
            (REST, [2, 1, 1]),
            (REST + 10 * SECOND - 1, [2, 1, 1]),
            (REST + 10 * SECOND, [2, 2, 1]),
            (REST + 20 * SECOND, [2, 2, 2]),
            (2 * REST - 1, [2, 2, 2]),
            (2 * REST + 20 * SECOND, [3, 3, 3]),
        ] {
            count.store(at, Ordering::SeqCst);
            for _ in 0..3 {
                press(ServiceId::ALL.to_vec()).await;
            }
            assert_eq!(calls(), want, "{at}");
        }
    }

    #[tokio::test]
    async fn a_longer_limit_comes_before_the_rest_of_a_cli() {
        let until = |ms| {
            Err(FetchError::Limited {
                retry_at_ms: Some(NOW + ms),
            })
        };
        for id in ServiceId::ALL {
            for (limit, end) in [
                (until(7 * MINUTE), 7 * MINUTE),
                (until(MINUTE), REST),
                (LIMITED, FIVE),
            ] {
                let rig = CliRig::new(id, Fake::new(limit), true);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                let next = end.max(FIVE);
                assert_eq!(rig.phase(), (SyncPhase::Limited, Some(NOW + next)));
                assert_eq!(rig.manual(), Some(NOW + end));
                rig.at(end - 1);
                rig.auto(false);
                rig.auto(true);
                assert_eq!(rig.all().await, 0, "{end}");
                rig.at(end);
                assert_eq!(rig.asked(Trigger::Manual).await, 1, "{end}");
            }
        }
    }

    #[tokio::test]
    async fn after_these_errors_of_claude_only_the_user_starts_the_schedule_again() {
        use FetchError::*;
        for (error, code) in [
            (UnsupportedResponse, "unsupportedResponse"),
            (LimitsUnavailable, "limitsUnavailable"),
            (InvalidData, "invalidData"),
            (AuthRequired, "authRequired"),
            (UnexpectedChild, "unexpectedChild"),
        ] {
            let rig = CliRig::answering(ServiceId::Claude, true);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            let outcome = rig.aggregator.take_outcomes()[0];
            assert_eq!(outcome, [None, Some(Outcome::Lifted)]);
            rig.cli.set(Err(error));
            rig.at(FIVE);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            let view = rig.view();
            assert_eq!(view.error_code, Some(code));
            // Whose numbers they were is not known for these.
            let unsure = matches!(error, LimitsUnavailable | AuthRequired);
            assert_eq!(view.weekly.is_none(), unsure, "{code}");
            rig.at(20 * MINUTE);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{code}");
            assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Possible));
            let outcome = rig.aggregator.take_outcomes()[0];
            let off = error == UnexpectedChild;
            let (turned_off, held) = (Outcome::TurnedOff, Outcome::Held);
            assert_eq!(outcome, [off.then_some(turned_off), (!off).then_some(held)]);
            rig.cli.set(weekly(3.0, NOW));
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            let outcome = rig.aggregator.take_outcomes()[0];
            assert_eq!(outcome, [None, Some(Outcome::Lifted)]);
            rig.at(25 * MINUTE);
            assert_eq!(
                rig.asked(Trigger::Scheduled).await,
                usize::from(!off),
                "{code}"
            );
        }
        // These come and go, so the schedule tries again.
        for (error, times) in [
            (Unavailable, [0, 5, 15, 35]),
            (Timeout, [0, 5, 15, 35]),
            (NoData, [0, 5, 10, 15]),
        ] {
            let rig = CliRig::new(ServiceId::Claude, Fake::new(Err(error)), true);
            for at in times {
                rig.at(at * MINUTE);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1, "{error:?}");
            }
        }
    }

    #[tokio::test]
    async fn what_keeps_the_cli_of_claude_from_running_promises_nothing() {
        use FetchError::*;
        for error in [
            MissingCli,
            PathChanged,
            EnvironmentUnsupported,
            Unsupported,
            TrafficRestricted,
        ] {
            let rig = CliRig::answering(ServiceId::Claude, true);
            rig.aggregator
                .set_obstacle(ServiceId::Claude, Some(error), true);
            assert_eq!(rig.view().error_code, error.code());
            assert_eq!(rig.view().status, ServiceStatus::Error);
            assert_eq!(rig.phase(), (SyncPhase::Failed, None));
            assert_eq!(rig.aggregator.sync_choice(), None, "{error:?}");
            assert!(!rig.aggregator.is_due());
            for at in [0, FIVE, 3 * FIVE] {
                rig.at(at);
                assert_eq!(rig.all().await, 0, "{error:?}");
            }
            assert_eq!(rig.aggregator.obstacles()[0], Some(error));
            // Settled: the user can ask, and with that the schedule goes on.
            rig.aggregator.set_obstacle(ServiceId::Claude, None, true);
            assert_eq!(rig.aggregator.obstacles()[0], None);
            assert_eq!(rig.view().error_code, None);
            assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Possible));
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            rig.at(4 * FIVE);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            // Found by the run itself: the same.
            rig.cli.set(Err(error));
            rig.at(5 * FIVE);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            assert_eq!(rig.aggregator.sync_choice(), None);
            rig.at(9 * FIVE);
            assert_eq!(rig.all().await, 0);
        }
    }

    #[tokio::test]
    async fn setting_the_clock_changes_no_wait() {
        for (id, moved) in ServiceId::ALL
            .into_iter()
            .flat_map(|id| [(id, -600 * MINUTE), (id, 600 * MINUTE)])
        {
            for result in [weekly(92.0, NOW), FAILED] {
                let rig = CliRig::new(id, Fake::new(result), true);
                rig.every(2 * FIVE);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                rig.at(MINUTE);
                rig.ahead.fetch_add(moved, Ordering::SeqCst);
                assert_eq!(rig.all().await, 0);
                let end = SyncChoice::WaitUntil(NOW + moved + REST);
                assert_eq!(
                    rig.aggregator.sync_choice(),
                    Some(end),
                    "told by the new clock"
                );
                assert_eq!(rig.phase().1, Some(NOW + moved + 2 * FIVE));
                rig.at(REST - 1);
                assert_eq!(rig.all().await, 0);
                rig.at(REST);
                assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Possible));
                rig.at(2 * FIVE - 1);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
                rig.at(2 * FIVE);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                // Asleep for long: one request, not all that were missed.
                rig.at(6000 * MINUTE);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            }
        }
    }

    /// Windows sets the clock by a few milliseconds all the time.
    #[tokio::test]
    async fn only_the_counter_says_when_a_cli_may_run_again() {
        for (at, moved) in [
            (REST - 500, 500),
            (REST - 500, 499),
            (REST - 1, 1),
            (REST - 999, 999),
            (REST - 10, 49),
            (REST - MINUTE, MINUTE),
            (REST - 1, -1),
            (REST - 1, -999),
        ] {
            for (id, by_itself) in ServiceId::ALL
                .into_iter()
                .flat_map(|id| [(id, false), (id, true)])
            {
                let case = format!("{id:?} {at} {moved} {by_itself}");
                let rig = CliRig::answering(id, false);
                assert_eq!(rig.asked(Trigger::Manual).await, 1);
                rig.auto(by_itself);
                let next = by_itself.then_some(NOW + REST);
                assert_eq!(rig.phase().1, next, "{case}");
                rig.at(at);
                rig.ahead.fetch_add(moved, Ordering::SeqCst);
                assert_eq!(rig.all().await, 0, "{case}");
                // Nor is anybody told that it could be asked.
                let choice = rig.aggregator.sync_choice();
                let Some(SyncChoice::WaitUntil(told)) = choice else {
                    panic!("{case}: {choice:?}");
                };
                let left = told - (NOW + moved + at);
                assert!((1..=REST - at + 50).contains(&left), "{case}: {left}");
                assert_eq!(rig.manual(), Some(told), "{case}");
                rig.at(REST - 1);
                assert_eq!(rig.all().await, 0, "{case}");
                rig.at(REST);
                let (choice, trigger) = match by_itself {
                    true => (SyncChoice::Running, Trigger::Scheduled),
                    false => (SyncChoice::Possible, Trigger::Manual),
                };
                assert_eq!(rig.aggregator.sync_choice(), Some(choice));
                assert_eq!(rig.manual(), None, "{case}");
                assert_eq!(rig.asked(trigger).await, 1, "{case}");
            }
        }
    }

    /// Otherwise a page would tell of a wait for up to a second after its end.
    #[tokio::test]
    async fn the_end_of_a_wait_is_not_missed() {
        for id in ServiceId::ALL {
            let rig = CliRig::answering(id, false);
            let looks = |at| {
                rig.at(at);
                rig.aggregator.next_look().as_millis() as i64
            };
            assert_eq!(looks(0), 1000, "nothing has run yet");
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            for (at, next) in [
                (0, 1000),
                (REST - 1000, 1000),
                (REST - 999, 999),
                (REST - 1, 1),
                (REST, 1000),
                (2 * REST, 1000),
            ] {
                assert_eq!(looks(at), next, "{at}");
            }
        }
    }

    #[tokio::test]
    async fn the_first_scheduled_request_is_told_also_after_a_failure() {
        for id in ServiceId::ALL {
            for (result, phase, end) in [
                (weekly(1.0, NOW), SyncPhase::Updated, REST),
                (Err(FetchError::Timeout), SyncPhase::Failed, FIVE),
                (FAILED, SyncPhase::Failed, FIVE),
            ] {
                let rig = CliRig::new(id, Fake::new(result), false);
                assert_eq!(rig.asked(Trigger::Manual).await, 1);
                rig.at(MINUTE);
                rig.auto(true);
                assert_eq!(rig.phase(), (phase, Some(NOW + end)), "{result:?}");
                assert_eq!(rig.manual(), Some(NOW + REST));
                let code = result.err().and_then(FetchError::code);
                assert_eq!(rig.view().error_code, code);
                rig.auto(false);
                assert_eq!(rig.phase(), (phase, None), "{result:?}");
                rig.auto(true);
                rig.at(end - 1);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
                rig.at(end);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            }
            // What stops the schedule, or keeps it from running at all, is no such wait.
            for error in [FetchError::AuthRequired, FetchError::PathChanged] {
                let rig = CliRig::new(id, Fake::new(Err(error)), false);
                assert_eq!(rig.asked(Trigger::Manual).await, 1);
                rig.auto(true);
                assert_eq!(rig.phase(), (SyncPhase::Failed, None), "{error:?}");
            }
        }
    }

    /// The very same number, told again, is a new one.
    #[tokio::test]
    async fn the_age_of_claude_depends_on_its_source() {
        let source = |cli| match cli {
            true => ClaudeSource::Cli,
            false => ClaudeSource::Statusline,
        };
        for (cli, stale) in [(true, 15 * MINUTE), (false, FIVE + 1)] {
            let rig = CliRig::answering(ServiceId::Claude, false);
            rig.source(source(cli));
            rig.at(20 * MINUTE);
            let told = weekly(92.0, NOW + 20 * MINUTE);
            rig.cli.set(told);
            rig.file.set(told);
            match cli {
                true => assert_eq!(rig.asked(Trigger::Manual).await, 1),
                false => rig.aggregator.poll_claude().await,
            }
            for (after, status) in [
                (0, ServiceStatus::Ok),
                (stale - 1, ServiceStatus::Ok),
                (stale, ServiceStatus::Stale),
                (60 * MINUTE - 1, ServiceStatus::Stale),
                (60 * MINUTE, ServiceStatus::Idle),
            ] {
                rig.at(20 * MINUTE + after);
                let view = rig.view();
                assert_eq!(view.status, status, "{cli} {after}");
                assert_eq!(view.weekly.is_some(), status != ServiceStatus::Idle);
                assert_eq!(view.observed_at_ms, Some(NOW + 20 * MINUTE));
            }
        }
        let rig = CliRig::answering(ServiceId::Claude, false);
        assert_eq!(rig.asked(Trigger::Manual).await, 1);
        rig.at(20 * MINUTE);
        assert_eq!(rig.view().status, ServiceStatus::Stale);
        rig.cli.set(weekly(92.0, NOW + 20 * MINUTE));
        assert_eq!(rig.asked(Trigger::Manual).await, 1);
        let view = rig.view();
        assert_eq!(
            (view.status, view.sync.phase),
            (ServiceStatus::Ok, SyncPhase::Updated)
        );
        assert_eq!(view.observed_at_ms, Some(NOW + 20 * MINUTE));
    }

    #[tokio::test]
    async fn nothing_of_one_source_of_claude_gets_into_the_other() {
        let rig = CliRig::new(ServiceId::Claude, Fake::waiting(weekly(92.0, NOW)), false);
        rig.source(ClaudeSource::Statusline);
        rig.aggregator.poll_claude().await;
        assert_eq!(rig.view().weekly.unwrap().used_percent, 77.0);
        rig.source(ClaudeSource::Cli);
        let view = rig.view();
        assert!(view.weekly.is_none() && view.observed_at_ms.is_none());
        let aggregator = rig.aggregator.clone();
        let request = tokio::spawn(async move { aggregator.query_all(Trigger::Manual).await });
        settle().await;
        rig.source(ClaudeSource::Statusline);
        rig.cli.gate.add_permits(100);
        request.await.unwrap();
        settle().await;
        let view = rig.view();
        assert!(
            view.weekly.is_none() && view.error_code.is_none(),
            "it came too late"
        );
        assert_eq!(rig.file.calls(), 1);
        rig.at(20 * MINUTE);
        assert_eq!(
            rig.all().await,
            0,
            "the CLI is not asked for the status line"
        );
    }

    /// The popup knows of hidden services only what all of them have in common. With it, its button
    /// can do the same as the menu, which looks at all that is connected.
    #[tokio::test]
    async fn the_popup_hears_that_hidden_services_have_to_wait_but_not_which() {
        let rig = Rig::new([
            Fake::new(weekly(1.0, NOW)),
            Fake::new(FAILED),
            Fake::new(Err(FetchError::Limited {
                retry_at_ms: Some(NOW + 10 * MINUTE),
            })),
        ]);
        rig.asked(Trigger::Scheduled, every(1)).await;
        let (minute, limited) = (NOW + REST, NOW + 10 * MINUTE);
        let wait = SyncChoice::WaitUntil;
        for (enabled, shown, hidden, all) in [
            // The button and the menu are both off, with the same time.
            ([0, 1, 0], [1, 0, 1], Some(wait(minute)), wait(minute)),
            ([0, 1, 1], [0, 0, 0], Some(wait(minute)), wait(minute)),
            ([0, 1, 1], [0, 1, 0], Some(wait(limited)), wait(minute)),
            // One that can be asked is enough, hidden or not.
            (
                [1, 1, 0],
                [1, 0, 0],
                Some(wait(minute)),
                SyncChoice::Possible,
            ),
            (
                [1, 1, 0],
                [0, 1, 0],
                Some(SyncChoice::Possible),
                SyncChoice::Possible,
            ),
            // Nothing is hidden, or it is not connected.
            ([0, 1, 1], [1, 1, 1], None, wait(minute)),
            ([0, 1, 0], [0, 1, 0], None, wait(minute)),
        ] {
            rig.aggregator.apply(Policy {
                enabled: enabled.map(|on| on == 1),
                shown: shown.map(|on| on == 1),
                ..every(1)
            });
            let snapshot = rig.aggregator.snapshot();
            assert_eq!(snapshot.hidden_sync, hidden, "{enabled:?} {shown:?}");
            assert_eq!(rig.aggregator.sync_choice(), Some(all));
            let sent = serde_json::to_value(&snapshot).unwrap();
            let expected = match hidden {
                Some(SyncChoice::WaitUntil(at)) => json!({ "state": "waitUntil", "atMs": at }),
                Some(_) => json!({ "state": "possible" }),
                None => Value::Null,
            };
            assert_eq!(sent["hiddenSync"], expected);
            let count = (0..3).filter(|&i| enabled[i] * shown[i] == 1).count();
            assert_eq!(sent["services"].as_object().unwrap().len(), count);
        }
        // The screens are told when a wait of a hidden one is over.
        rig.aggregator.apply(Policy {
            enabled: [false, true, false],
            shown: [false; 3],
            ..every(1)
        });
        let before = rig.aggregator.snapshot().updated_at_ms;
        rig.at(REST);
        let after = rig.aggregator.snapshot();
        assert_eq!(after.hidden_sync, Some(SyncChoice::Possible));
        assert_ne!(after.updated_at_ms, before);
    }

    /// Three forms, or no key at all. Whatever is behind it, the same form looks the same.
    #[tokio::test]
    async fn what_is_sent_of_hidden_services_is_one_of_three_forms() {
        let limited = |ms| {
            Fake::new(Err(FetchError::Limited {
                retry_at_ms: Some(NOW + ms),
            }))
        };
        let busy = || Fake::waiting(weekly(37.3, NOW));
        let fine = |used| Fake::new(weekly(used, NOW));
        let signed_out = || Fake::new(Err(FetchError::AuthRequired));
        let store = SettingsStore::load(None, Ok(RunEntry::Absent));
        let on = |flags: [u8; 3]| flags.map(|flag| flag == 1);
        let possible = || Some(json!({ "state": "possible" }));
        let running = || Some(json!({ "state": "running" }));
        let wait = |ms: i64| Some(json!({ "state": "waitUntil", "atMs": NOW + ms }));
        let (off, all, codex) = ([0; 3], [1; 3], [0, 1, 0]);
        for (fakes, steps) in [
            // Each step: connected, shown, what is sent of the hidden ones, what the menu can do.
            (
                [fine(37.3), signed_out(), fine(88.8)],
                vec![
                    (all, all, None, SyncChoice::Possible),
                    (all, off, possible(), SyncChoice::Possible),
                    (codex, off, wait(REST), SyncChoice::WaitUntil(NOW + REST)),
                    (all, [0, 1, 1], possible(), SyncChoice::Possible),
                    (all, all, None, SyncChoice::Possible),
                ],
            ),
            (
                [busy(), busy(), busy()],
                vec![
                    (all, off, running(), SyncChoice::Running),
                    (all, codex, running(), SyncChoice::Running),
                    (codex, off, running(), SyncChoice::Running),
                    (codex, codex, None, SyncChoice::Running),
                ],
            ),
            // One that can be asked comes before one that has to wait, and that before a running one.
            (
                [fine(12.5), busy(), limited(90_000)],
                vec![
                    (all, off, possible(), SyncChoice::Possible),
                    ([1, 1, 0], off, possible(), SyncChoice::Possible),
                    (
                        [0, 1, 1],
                        off,
                        wait(90_000),
                        SyncChoice::WaitUntil(NOW + 90_000),
                    ),
                    ([1, 1, 0], codex, possible(), SyncChoice::Possible),
                    (
                        [0, 1, 1],
                        codex,
                        wait(90_000),
                        SyncChoice::WaitUntil(NOW + 90_000),
                    ),
                ],
            ),
            // The rest of the CLI after a failure or a shorter limit, not the longer one of the schedule.
            (
                [limited(90_000), Fake::new(FAILED), limited(60_000)],
                vec![
                    (codex, off, wait(REST), SyncChoice::WaitUntil(NOW + REST)),
                    (
                        [0, 0, 1],
                        off,
                        wait(REST),
                        SyncChoice::WaitUntil(NOW + REST),
                    ),
                    (all, off, wait(REST), SyncChoice::WaitUntil(NOW + REST)),
                    (
                        [1, 1, 0],
                        codex,
                        wait(90_000),
                        SyncChoice::WaitUntil(NOW + REST),
                    ),
                ],
            ),
        ] {
            let rig = Rig::new(fakes);
            let asked = rig.spawn(Trigger::Scheduled, every(1));
            settle().await;
            for (enabled, shown, hidden, menu) in steps {
                rig.aggregator.apply(Policy {
                    enabled: on(enabled),
                    shown: on(shown),
                    ..every(1)
                });
                let sent = serde_json::to_value(payload(&rig.aggregator, &store)).unwrap();
                let what = format!("{enabled:?} {shown:?}");
                assert_eq!(rig.aggregator.sync_choice(), Some(menu), "{what}");
                assert_snapshot(&sent, hidden, enabled, shown, &what);
            }
            rig.aggregator.apply(Policy {
                enabled: [false; 3],
                shown: [false; 3],
                ..every(1)
            });
            let sent = serde_json::to_value(payload(&rig.aggregator, &store)).unwrap();
            assert_eq!(rig.aggregator.sync_choice(), None);
            assert_snapshot(&sent, None, off, off, "disconnected");
            asked.abort();
        }
    }

    fn assert_snapshot(
        sent: &Value,
        hidden: Option<Value>,
        enabled: [u8; 3],
        shown: [u8; 3],
        what: &str,
    ) {
        let snapshot = sent["snapshot"].as_object().unwrap();
        let mut keys: Vec<_> = snapshot.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected = vec!["services", "updatedAtMs"];
        if hidden.is_some() {
            expected.insert(0, "hiddenSync");
        }
        assert_eq!(keys, expected, "{what}");
        assert_eq!(snapshot.get("hiddenSync"), hidden.as_ref(), "{what}");
        let services = snapshot["services"].as_object().unwrap();
        for (i, key) in ["claude", "codex", "antigravity"].into_iter().enumerate() {
            let visible = enabled[i] * shown[i] == 1;
            assert_eq!(services.contains_key(key), visible, "{what} {key}");
        }
    }

    #[tokio::test]
    async fn the_end_of_a_hidden_wait_alone_is_a_change_of_the_snapshot() {
        let rig = Rig::new([
            Fake::new(weekly(1.0, NOW)),
            Fake::new(FAILED),
            Fake::new(FAILED),
        ]);
        rig.asked(Trigger::Scheduled, every(1)).await;
        rig.aggregator.apply(Policy {
            enabled: [true, true, false],
            shown: [true, false, true],
            ..every(1)
        });
        let before = rig.aggregator.snapshot();
        let wait = SyncChoice::WaitUntil(NOW + REST);
        assert_eq!(before.hidden_sync, Some(wait));
        rig.at(REST - 1);
        assert_eq!(rig.aggregator.snapshot(), before, "nothing has changed yet");
        rig.at(REST);
        let after = rig.aggregator.snapshot();
        assert_eq!(after.hidden_sync, Some(SyncChoice::Possible));
        assert_eq!(after.updated_at_ms, NOW + REST);
        assert_eq!(after.services, before.services);

        // The same for the menu, if there is nothing else that could be asked.
        rig.aggregator.apply(Policy {
            enabled: [false, true, false],
            shown: [false; 3],
            ..every(1)
        });
        for (at, choice) in [(REST - 1, wait), (REST, SyncChoice::Possible)] {
            rig.at(at);
            assert_eq!(rig.aggregator.sync_choice(), Some(choice));
            assert_eq!(rig.aggregator.snapshot().hidden_sync, Some(choice));
        }
    }

    /// The times in this test are those of the example in the specification, from 12:00:00.
    #[tokio::test]
    async fn after_a_failure_the_user_waits_65_seconds_and_the_schedule_longer() {
        for id in ServiceId::ALL {
            let rig = CliRig::new(id, Fake::new(FAILED), true);
            rig.every(90 * SECOND);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            assert_eq!(rig.view().sync.completed_at_ms, Some(NOW));
            assert_eq!(rig.phase(), (SyncPhase::Failed, Some(NOW + FIVE)));
            assert_eq!(rig.manual(), Some(NOW + REST));
            rig.at(REST - 1);
            assert_eq!(rig.all().await, 0);

            // From then on, however often the button and the menu are used: once.
            rig.at(REST);
            assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Possible));
            rig.cli.set(Err(FetchError::Timeout));
            while let Ok(permit) = rig.cli.gate.try_acquire() {
                permit.forget();
            }
            let press = || {
                let aggregator = rig.aggregator.clone();
                tokio::spawn(async move { aggregator.query_all(Trigger::Manual).await })
            };
            let presses: Vec<_> = (0..5).map(|_| press()).collect();
            settle().await;
            assert_eq!(rig.aggregator.sync_choice(), Some(SyncChoice::Running));
            rig.at(69 * SECOND);
            rig.cli.gate.add_permits(1000);
            for press in presses {
                press.await.unwrap();
            }
            assert_eq!(rig.cli.calls(), 2);
            assert_eq!(rig.manual(), Some(NOW + 134 * SECOND));
            assert_eq!(rig.phase().1, Some(NOW + 6 * MINUTE + 9 * SECOND));
            rig.at(134 * SECOND - 1);
            assert_eq!(rig.asked(Trigger::Manual).await, 0);
            rig.cli.set(weekly(3.0, NOW));
            rig.at(138 * SECOND);
            assert_eq!(rig.asked(Trigger::Manual).await, 1);
            assert_eq!(rig.manual(), Some(NOW + 203 * SECOND));
            assert_eq!(rig.phase().1, Some(NOW + 228 * SECOND));
            for (at, calls) in [(228 * SECOND - 1, 0), (228 * SECOND, 1)] {
                rig.at(at);
                assert_eq!(rig.asked(Trigger::Scheduled).await, calls);
            }
        }
    }

    #[tokio::test]
    async fn the_schedule_waits_longer_after_every_failure_and_starts_over_after_a_success() {
        let all = |id| INTERVALS.map(|interval| (id, interval));
        for (id, interval) in ServiceId::ALL.into_iter().flat_map(all) {
            let rig = CliRig::new(id, Fake::new(FAILED), true);
            rig.every(interval);
            let mut at = 0;
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            for (i, step) in [5, 10, 20, 40, 60, 60, 60].into_iter().enumerate() {
                let wait = interval.max(step * MINUTE);
                assert_eq!(rig.phase().1, Some(NOW + at + wait));
                // One by the user in between: the same step, from then on.
                if i == 2 {
                    at += REST;
                    rig.at(at);
                    assert_eq!(rig.asked(Trigger::Manual).await, 1);
                    assert_eq!(rig.phase().1, Some(NOW + at + wait));
                }
                rig.at(at + wait - 1);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{wait}");
                at += wait;
                rig.at(at);
                rig.cli.set(if i % 2 == 0 {
                    Err(FetchError::Timeout)
                } else {
                    FAILED
                });
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1, "{wait}");
            }
            // At the last step: still the rest for the user, and nothing makes any wait shorter.
            rig.at(at + REST - 1);
            rig.every(90 * SECOND);
            assert_eq!(rig.all().await, 0);
            rig.auto(false);
            assert_eq!(rig.all().await, 0);
            rig.connect(false);
            rig.connect(true);
            assert_eq!(rig.all().await, 0);
            rig.every(interval);
            rig.auto(true);
            assert_eq!(rig.all().await, 0);
            rig.at(at + 60 * MINUTE - 1);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 0);
            // The user and the schedule at the same moment: one request.
            rig.cli.set(weekly(1.0, NOW));
            rig.at(at + 60 * MINUTE);
            let before = rig.cli.calls();
            let both = [Trigger::Manual, Trigger::Scheduled].map(|trigger| {
                let aggregator = rig.aggregator.clone();
                tokio::spawn(async move { aggregator.query_all(trigger).await })
            });
            for request in both {
                request.await.unwrap();
            }
            assert_eq!(rig.cli.calls() - before, 1);
            // After a success, the first failure is a first one again.
            rig.cli.set(FAILED);
            at += 60 * MINUTE + interval;
            rig.at(at);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            assert_eq!(rig.phase().1, Some(NOW + at + interval.max(FIVE)));
        }
    }

    const LATE: FakeResult = Err(FetchError::Timeout);
    const QUICK: i64 = 90 * SECOND;

    impl CliRig {
        /// One request that ends at this moment, and not before.
        async fn ends_at(&self, trigger: Trigger, ms: i64) {
            while let Ok(permit) = self.cli.gate.try_acquire() {
                permit.forget();
            }
            let (before, aggregator) = (self.cli.calls(), self.aggregator.clone());
            let asks = tokio::spawn(async move { aggregator.query_all(trigger).await });
            settle().await;
            self.at(ms);
            self.cli.gate.add_permits(1000);
            asks.await.unwrap();
            assert_eq!(self.cli.calls() - before, 1);
        }
        /// By itself, one millisecond before this moment not at all and then once.
        async fn asks_itself_at(&self, ms: i64, case: &str) {
            assert_eq!(self.phase().1, Some(NOW + ms), "{case}");
            for (at, asked) in [(ms - 1, 0), (ms, 1), (ms, 0)] {
                self.at(at);
                for (trigger, asked) in [(Trigger::Scheduled, asked), (Trigger::SettingsChange, 0)]
                {
                    assert_eq!(self.asked(trigger).await, asked, "{case}: {trigger:?} {at}");
                }
            }
        }
    }

    /// Whatever the interval is: once, 90 seconds after the end of the first one. After that, or if it
    /// was another failure, the steps are the same as ever.
    #[tokio::test]
    async fn after_the_first_timeout_of_the_schedule_it_asks_once_more_soon() {
        let all = |id| INTERVALS.map(|interval| (id, interval));
        for (id, interval) in ServiceId::ALL.into_iter().flat_map(all) {
            for then in [LATE, FAILED] {
                let case = format!("{id:?} {interval} {then:?}");
                let rig = CliRig::new(id, Fake::new(LATE), true);
                rig.every(interval);
                rig.ends_at(Trigger::Scheduled, 31 * SECOND).await;
                let mut done = 31 * SECOND;
                assert_eq!(rig.manual(), Some(NOW + done + REST), "{case}");
                rig.cli.set(then);
                done += QUICK;
                rig.asks_itself_at(done, &case).await;
                for step in [5, 10, 20, 40, 60, 60] {
                    done += interval.max(step * MINUTE);
                    rig.asks_itself_at(done, &case).await;
                }
                // After a success it is a first one again.
                rig.cli.set(weekly(3.0, NOW));
                done += 60 * MINUTE;
                rig.asks_itself_at(done, &case).await;
                rig.cli.set(LATE);
                done += interval;
                rig.asks_itself_at(done, &case).await;
                rig.asks_itself_at(done + QUICK, &case).await;
            }
            let rig = CliRig::new(id, Fake::new(FAILED), true);
            rig.every(interval);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            rig.cli.set(LATE);
            let first = interval.max(FIVE);
            rig.asks_itself_at(first, "after another failure").await;
            let second = first + interval.max(10 * MINUTE);
            rig.asks_itself_at(second, "the second step").await;
        }
    }

    /// Only the first failure of the schedule, and only if there was no answer in time.
    #[tokio::test]
    async fn nothing_else_makes_it_ask_so_soon() {
        for id in ServiceId::ALL {
            for interval in INTERVALS {
                // The user has asked, by the button or by connecting.
                let rig = CliRig::new(id, Fake::new(LATE), false);
                rig.every(interval);
                assert_eq!(rig.asked(Trigger::Manual).await, 1);
                rig.auto(true);
                let case = format!("{id:?} {interval}");
                rig.asks_itself_at(interval.max(FIVE), &case).await;
                if id != ServiceId::Claude {
                    let rig = CliRig::new(id, Fake::new(LATE), false);
                    rig.connect(false);
                    rig.connect(true);
                    assert_eq!(rig.asked(Trigger::SettingsChange).await, 1);
                    rig.every(interval);
                    rig.auto(true);
                    rig.asks_itself_at(interval.max(FIVE), &case).await;
                }
                // It was off by the time it ended, and nothing asks then.
                let rig = CliRig::new(id, Fake::new(LATE), true);
                rig.every(interval);
                rig.ends_at(Trigger::Scheduled, 0).await;
                rig.auto(false);
                for at in [QUICK, FIVE, 60 * MINUTE] {
                    rig.at(at);
                    assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{case}");
                }
                for (error, due) in [
                    (LIMITED, Some(interval.max(FIVE))),
                    (Err(FetchError::UnexpectedChild), None),
                    (Err(FetchError::AuthRequired), None),
                    (Err(FetchError::Disabled), Some(interval)),
                ] {
                    let rig = CliRig::new(id, Fake::new(error), true);
                    rig.every(interval);
                    assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                    let due = due.map(|due| NOW + due.max(REST));
                    assert_eq!(rig.phase().1, due, "{case} {error:?}");
                    // The same when it was about to ask once more.
                    let rig = CliRig::new(id, Fake::new(LATE), true);
                    rig.every(interval);
                    assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                    rig.cli.set(error);
                    rig.at(70 * SECOND);
                    assert_eq!(rig.asked(Trigger::Manual).await, 1);
                    let due = due.map(|due| due + 70 * SECOND);
                    assert_eq!(rig.phase().1, due, "{case} {error:?}");
                }
            }
        }
    }

    /// The user comes first, or at the same moment, or changes something before it.
    #[tokio::test]
    async fn whatever_else_happens_before_it_asks_once_more() {
        for (id, interval) in
            (ServiceId::ALL.into_iter()).flat_map(|id| INTERVALS.map(|interval| (id, interval)))
        {
            let case = format!("{id:?} {interval}");
            let rig = || async move {
                let rig = CliRig::new(id, Fake::new(LATE), true);
                rig.every(interval);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
                rig
            };
            for (at, then, due) in [
                (REST, weekly(3.0, NOW), REST + interval),
                (70 * SECOND, weekly(3.0, NOW), 70 * SECOND + interval),
                (70 * SECOND, LATE, 70 * SECOND + interval.max(FIVE)),
                (70 * SECOND, FAILED, 70 * SECOND + interval.max(FIVE)),
            ] {
                let rig = rig().await;
                rig.at(REST - 1);
                assert_eq!(rig.asked(Trigger::Manual).await, 0, "{case}");
                rig.cli.set(then);
                rig.at(at);
                assert_eq!(rig.asked(Trigger::Manual).await, 1, "{case}");
                rig.asks_itself_at(due, &case).await;
            }
            // Both at once, whoever is first: one run, and it was not the first failure.
            for order in [
                [Trigger::Manual, Trigger::Scheduled],
                [Trigger::Scheduled, Trigger::Manual],
            ] {
                let rig = rig().await;
                rig.at(QUICK);
                let before = rig.cli.calls();
                let both = order.map(|trigger| {
                    let aggregator = rig.aggregator.clone();
                    tokio::spawn(async move { aggregator.query_all(trigger).await })
                });
                for request in both {
                    request.await.unwrap();
                }
                assert_eq!(rig.cli.calls() - before, 1, "{case} {order:?}");
                rig.asks_itself_at(QUICK + interval.max(FIVE), &case).await;
            }
            // Off and on, connected again, and another interval: it stays at 90 seconds. When those
            // have passed, it asks at once.
            type Changes = [(&'static str, fn(&CliRig)); 5];
            let changes: Changes = [
                ("off and on", |rig| rig.auto(false)),
                ("again", |rig| {
                    rig.connect(false);
                    rig.connect(true);
                    rig.connected.take();
                }),
                ("shorter", |rig| rig.every(QUICK)),
                ("longer", |rig| rig.every(10 * MINUTE)),
                ("the other source and back", |rig| {
                    if rig.id == ServiceId::Claude {
                        rig.source(ClaudeSource::Statusline);
                        rig.source(ClaudeSource::Cli);
                    }
                }),
            ];
            for (what, change) in changes {
                let case = format!("{case}: {what}");
                for (at, due) in [(30 * SECOND, QUICK), (80 * SECOND, QUICK)] {
                    let rig = rig().await;
                    rig.at(at);
                    change(&rig);
                    rig.auto(true);
                    rig.asks_itself_at(due, &case).await;
                    let next = QUICK + rig.policy.get().interval_ms[id as usize].max(FIVE);
                    assert_eq!(rig.phase().1, Some(NOW + next), "{case}");
                }
                let rig = rig().await;
                rig.at(30 * SECOND);
                change(&rig);
                rig.auto(false);
                rig.at(100 * SECOND);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{case}");
                rig.auto(true);
                assert_eq!(rig.asked(Trigger::Scheduled).await, 1, "{case}");
                assert_eq!(rig.asked(Trigger::Scheduled).await, 0, "{case}");
            }
            // It is taken back while it asks once more. That is no failure, and it still has that one.
            let rig = rig().await;
            rig.at(QUICK);
            while let Ok(permit) = rig.cli.gate.try_acquire() {
                permit.forget();
            }
            let aggregator = rig.aggregator.clone();
            let asks = tokio::spawn(async move { aggregator.query_all(Trigger::Scheduled).await });
            settle().await;
            rig.connect(false);
            asks.await.unwrap();
            rig.cli.gate.add_permits(1000);
            rig.connect(true);
            rig.connected.take();
            rig.auto(true);
            rig.asks_itself_at(QUICK + REST, &case).await;
        }
        // The other services have no part in it.
        for id in ServiceId::ALL {
            let rig = CliRig::new(id, Fake::new(LATE), true);
            rig.others.set(FAILED);
            rig.change(|policy| policy.enabled = [true; 3]);
            assert_eq!(rig.asked(Trigger::Scheduled).await, 1);
            for (at, first, second) in [(0, QUICK, FIVE), (QUICK, QUICK + FIVE, FIVE)] {
                rig.at(at);
                rig.asked(Trigger::Scheduled).await;
                for (other, view) in rig.aggregator.snapshot().services {
                    let due = if other == id { first } else { second };
                    assert_eq!(view.sync.retry_at_ms, Some(NOW + due), "{id:?} {other:?}");
                }
            }
        }
    }

    /// What a CLI does next. It goes on until it has an answer, also if nobody wants that any more.
    enum Turn {
        /// Its end begins.
        Ends,
        /// There is an unexpected program.
        Warns,
        /// Nothing. Once this is taken, the one before it is done.
        Waits,
        /// Nothing is left of it, and this has come of it.
        Is(FakeResult),
    }

    /// A CLI that takes long, while the others answer at once.
    struct LongRig {
        rig: CliRig,
        turns: std::sync::mpsc::SyncSender<Turn>,
        starts: Arc<AtomicUsize>,
        /// How often the screens were told that something has begun or ended.
        told: Arc<AtomicUsize>,
        /// What the app has sent of it to the screens, once `sends` was called.
        sent: Arc<Mutex<Vec<SyncPhase>>>,
        app: Arc<OnceLock<Weak<UsageAggregator>>>,
    }

    impl LongRig {
        fn new(id: ServiceId, auto: bool) -> Self {
            let (turns, taken) = std::sync::mpsc::sync_channel(0);
            let (starts, taken) = (Arc::new(AtomicUsize::new(0)), Mutex::new(taken));
            let count = starts.clone();
            let staged = Provider::Staged(Arc::new(move |run, _| {
                if !run.start() {
                    return Err(FetchError::Disabled);
                }
                count.fetch_add(1, Ordering::SeqCst);
                let taken = taken.lock().unwrap();
                loop {
                    match taken.recv().unwrap() {
                        Turn::Ends => run.ending().begins(),
                        Turn::Warns => run.warn(),
                        Turn::Waits => {}
                        Turn::Is(result) => return result,
                    }
                }
            }));
            let rig = CliRig::with(id, Fake::new(LATE), staged, auto);
            rig.change(|policy| policy.enabled = [true; 3]);
            let told = Arc::new(AtomicUsize::new(0));
            let (sent, app) = (Arc::default(), Arc::<OnceLock<Weak<_>>>::default());
            let (listener, screens, sender) = (told.clone(), Arc::clone(&sent), app.clone());
            rig.aggregator.on_change(move || {
                listener.fetch_add(1, Ordering::SeqCst);
                if let Some(aggregator) = sender.get().and_then(Weak::upgrade) {
                    Self::send(&aggregator, id, &screens);
                }
            });
            Self {
                rig,
                turns,
                starts,
                told,
                sent,
                app,
            }
        }
        /// From now on, the screens get it whenever they are told.
        fn sends(&self) {
            let app = Arc::downgrade(&self.rig.aggregator);
            self.app.set(app).unwrap();
        }
        /// Always the state of that moment, and never two at once.
        fn send(aggregator: &UsageAggregator, id: ServiceId, sent: &Mutex<Vec<SyncPhase>>) {
            let mut sent = sent.lock().unwrap();
            sent.push(aggregator.snapshot().services[&id].sync.phase);
        }
        fn starts(&self) -> usize {
            self.starts.load(Ordering::SeqCst)
        }
        /// Does these, and comes back when they are done.
        async fn turn(&self, turns: Vec<Turn>) {
            let sender = self.turns.clone();
            let is_over = matches!(turns.last(), Some(Turn::Is(_)));
            tokio::task::spawn_blocking(move || {
                turns
                    .into_iter()
                    .for_each(|turn| sender.send(turn).unwrap());
                if !is_over {
                    sender.send(Turn::Waits).unwrap();
                }
            })
            .await
            .unwrap();
            if is_over {
                all_gone().await;
                settle().await;
            }
        }
        /// Its run is over when this comes back, and nothing else has gone on here meanwhile.
        fn ends_at_once(&self) {
            self.turns.send(Turn::Is(weekly(3.0, NOW))).unwrap();
            let until = Instant::now() + Duration::from_secs(20);
            while self.rig.aggregator.ends_by(self.rig.id).is_some() {
                assert!(Instant::now() < until);
                std::thread::yield_now();
            }
        }
        /// The others do not answer until they get permits.
        fn hold_the_others(&self) {
            while let Ok(permit) = self.rig.others.gate.try_acquire() {
                permit.forget();
            }
        }
        /// What the page does for the user. Finished as soon as the page has its answer.
        async fn press(&self, ids: [bool; 3]) -> tokio::task::JoinHandle<()> {
            let aggregator = self.rig.aggregator.clone();
            let permits = aggregator.permits(Trigger::Manual, ids);
            let is_asked = permits.iter().any(|permit| permit.id() == self.rig.id);
            let starts = self.starts() + usize::from(is_asked);
            let asks = tokio::spawn(async move {
                let runs = aggregator.clone();
                let ask = |permits| async move { runs.run(permits).await };
                aggregator.ask_or_late(permits, ask).await;
            });
            while self.starts() < starts {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            settle().await;
            asks
        }
        /// What the app does every second, at this moment. True if the screens show something new.
        async fn look(&self, ms: i64, shown: &mut Shown) -> bool {
            self.rig.at(ms);
            self.rig.aggregator.look_at_runs();
            let now = self.rig.aggregator.shown();
            let is_new = std::mem::replace(shown, now) != now;
            self.rig.aggregator.tell_late();
            settle().await;
            is_new
        }
        fn only(&self) -> [bool; 3] {
            ServiceId::ALL.map(|id| id == self.rig.id)
        }
        /// It is shown as late, and that nobody knows when it goes on.
        fn assert_late(&self, code: &str, case: &str) {
            let view = self.rig.view();
            assert_eq!(view.status, ServiceStatus::Error, "{case}");
            assert_eq!(view.error_code, Some(code), "{case}");
            let sync = view.sync;
            assert_eq!(sync.phase, SyncPhase::CleanupDelayed, "{case}");
            let times = (sync.completed_at_ms, sync.manual_at_ms, sync.retry_at_ms);
            assert_eq!(times, (None, None, None), "{case}");
        }
    }

    /// Three seconds after its end has begun, or after its time was over. Until nothing is left of it,
    /// however long that takes, it does not run again, and nobody waits for it.
    #[tokio::test]
    async fn what_does_not_end_is_told_and_keeps_only_itself_from_running() {
        for id in ServiceId::ALL {
            for ends in [true, false] {
                let case = format!("{id:?}, its end has begun: {ends}");
                let long = LongRig::new(id, true);
                let rig = &long.rig;
                let mut shown = rig.aggregator.shown();
                let asks = long.press([true; 3]).await;
                assert_eq!(rig.others.calls(), 2, "{case}");
                let late = if ends {
                    rig.at(SECOND);
                    long.turn(vec![Turn::Ends]).await;
                    // Whoever says so later changes nothing.
                    rig.at(2 * SECOND);
                    long.turn(vec![Turn::Ends]).await;
                    4 * SECOND
                } else {
                    33 * SECOND
                };
                long.look(late - 1, &mut shown).await;
                assert_eq!(rig.phase(), (SyncPhase::Running, None), "{case}");
                assert!(!asks.is_finished(), "{case}");
                assert!(long.look(late, &mut shown).await, "{case}");
                assert!(!long.look(late, &mut shown).await, "{case}: told once");
                long.assert_late("cleanupDelayed", &case);
                assert!(asks.is_finished(), "{case}");
                // Of all of them, one of the others can be asked next.
                let next = Some(SyncChoice::WaitUntil(NOW + REST));
                assert_eq!(rig.aggregator.sync_choice(), next, "{case}");
                for at in [REST, FIVE, 2 * FIVE, 60 * MINUTE] {
                    long.look(at, &mut shown).await;
                    let before = rig.others.calls();
                    for trigger in [
                        Trigger::Scheduled,
                        Trigger::SettingsChange,
                        Trigger::Poll,
                        Trigger::Manual,
                    ] {
                        rig.asked(trigger).await;
                    }
                    assert_eq!(rig.others.calls() - before, 2, "{case} {at}");
                    assert_eq!(long.starts(), 1, "{case} {at}");
                    long.assert_late("cleanupDelayed", &case);
                    // Another request does not wait for this one either.
                    assert!(long.press([true; 3]).await.is_finished(), "{case} {at}");
                }
                // Hidden, there is nothing about it to be known.
                for shows in [ServiceId::ALL.map(|other| other != id), [false; 3]] {
                    rig.change(|policy| {
                        policy.enabled = long.only();
                        policy.shown = shows;
                    });
                    let snapshot = rig.aggregator.snapshot();
                    assert!(snapshot.services.is_empty(), "{case}");
                    assert_eq!(snapshot.hidden_sync, None, "{case}");
                    assert_eq!(rig.aggregator.sync_choice(), None, "{case}");
                }
                rig.change(|policy| {
                    policy.enabled = [true; 3];
                    policy.shown = [true; 3];
                });
                let end = 61 * MINUTE;
                rig.at(end);
                long.turn(vec![Turn::Is(weekly(3.0, NOW + end))]).await;
                // All of it had ended in time, only nobody knew.
                let view = rig.view();
                assert_eq!(view.weekly.map(|w| w.used_percent), Some(3.0), "{case}");
                assert_eq!(view.sync.phase, SyncPhase::Updated, "{case}");
                assert_eq!(view.sync.manual_at_ms, Some(NOW + end + REST), "{case}");
                assert_eq!(view.sync.retry_at_ms, Some(NOW + end + FIVE), "{case}");
                rig.at(end + REST - 1);
                long.press(long.only()).await;
                assert_eq!(long.starts(), 1, "{case}");
                rig.at(end + REST);
                long.press(long.only()).await;
                assert_eq!(long.starts(), 2, "{case}");
                long.turn(vec![Turn::Is(LATE)]).await;
            }
        }
    }

    impl LongRig {
        /// The same with a log. Its writer sees a clock that is ahead of all this.
        fn noted(mut self, log: &Log) -> Self {
            Arc::get_mut(&mut self.rig.aggregator).unwrap().log = log.clone();
            self
        }
    }

    /// Only errors, each once with its own times: when it takes too long to end, and when it has ended
    /// with an error. Nothing any more of a connection that the user has ended.
    #[tokio::test]
    async fn what_goes_wrong_is_noted_once_and_nothing_else() {
        let error = |result: &str, phase: &str, ms: [i64; 3], cpu: i64| {
            json!([result, phase, ms.iter().sum::<i64>(), ms, cpu])
        };
        // It takes too long two seconds after its start and three more, and is over after ten.
        let late = error("cleanupDelayed", "cleanup", [0, 2000, 3000], 0);
        let over = |result| error(result, "cleanup", [0, 2000, 8000], 50);
        let stranger: FakeResult = Err(FetchError::UnexpectedChild);
        type Turns = fn() -> Vec<Turn>;
        let (none, warns): (Turns, Turns) = (Vec::new, || vec![Turn::Warns]);
        for id in ServiceId::ALL {
            for (n, (is_slow, is_ended, turns, result, expected)) in [
                (false, None, none, weekly(3.0, NOW), vec![]),
                (true, None, none, weekly(3.0, NOW), vec![late.clone()]),
                (true, None, none, LATE, vec![late.clone(), over("timeout")]),
                (
                    true,
                    None,
                    none,
                    FAILED,
                    vec![late.clone(), over("unavailable")],
                ),
                (false, None, none, LIMITED, vec![over("limited")]),
                (
                    true,
                    None,
                    warns,
                    stranger,
                    vec![
                        late.clone(),
                        error("unexpectedChild", "response", [0, 2000, 8000], 50),
                    ],
                ),
                (false, None, none, stranger, vec![over("unexpectedChild")]),
                (
                    true,
                    None,
                    none,
                    Err(FetchError::Disabled),
                    vec![late.clone()],
                ),
                // Disconnected and connected again, before or after it was late.
                (true, Some(false), none, LATE, vec![]),
                (true, Some(true), none, LATE, vec![late.clone()]),
                (true, Some(true), none, stranger, vec![late.clone()]),
                (true, Some(true), warns, stranger, vec![late.clone()]),
            ]
            .into_iter()
            .enumerate()
            {
                for hidden in [false, true] {
                    let case = format!("{id:?} {n} {hidden}");
                    let long = LongRig::new(id, false);
                    let count = long.rig.count.clone();
                    // The PC does nothing for 15 seconds, and all it can after that.
                    let probe = move || {
                        let now = count.load(Ordering::SeqCst) as u64;
                        Some(sample(now.min(15_000), now, 0, 8))
                    };
                    let name = format!("noted-{}-{n}-{hidden}", id as u8);
                    let sheet = Sheet::new(&name, Arc::new(|| NOW + FIVE), Box::new(probe));
                    let long = long.noted(&sheet.log);
                    let rig = &long.rig;
                    rig.change(|policy| policy.shown = [!hidden; 3]);
                    let mut shown = rig.aggregator.shown();
                    rig.at(10 * SECOND);
                    long.press([true; 3]).await;
                    rig.at(12 * SECOND);
                    long.turn(turns()).await;
                    long.turn(vec![Turn::Ends]).await;
                    let again = || {
                        for on in [false, true] {
                            rig.change(|policy| policy.enabled[id as usize] = on);
                        }
                    };
                    if is_ended == Some(false) {
                        again();
                    }
                    long.look(15 * SECOND - 1, &mut shown).await;
                    for _ in 0..3 {
                        if is_slow {
                            long.look(15 * SECOND, &mut shown).await;
                        }
                    }
                    if is_ended == Some(true) {
                        again();
                    }
                    rig.at(20 * SECOND);
                    long.turn(vec![Turn::Is(result)]).await;
                    // Nothing that is only skipped, and no look at a file.
                    for trigger in [Trigger::Manual, Trigger::Scheduled, Trigger::Poll] {
                        rig.asked(trigger).await;
                    }
                    drop(long);
                    let lines = sheet.close();
                    let seen = lines.iter().map(|line| {
                        assert_eq!(line["service"], id.kind().key(), "{case}");
                        assert_eq!(line["trigger"], "manual", "{case}");
                        let ms = [&line["startMs"], &line["responseMs"], &line["cleanupMs"]];
                        let cpu = &line["cpuPercent"];
                        json!([line["result"], line["phase"], line["totalMs"], ms, cpu])
                    });
                    assert_eq!(seen.collect::<Vec<_>>(), expected, "{case}");
                }
            }
        }
    }

    /// Two at the same time, each with its own beginning, and why each was asked.
    #[tokio::test]
    async fn each_error_is_noted_for_its_own_request() {
        for (first, second) in [
            (ServiceId::Codex, ServiceId::Antigravity),
            (ServiceId::Antigravity, ServiceId::Codex),
        ] {
            let long = LongRig::new(first, false);
            let count = long.rig.count.clone();
            let probe = move || {
                let now = count.load(Ordering::SeqCst) as u64;
                Some(sample(now.min(15_000), now, 0, 8))
            };
            let name = format!("own-{}", first as u8);
            let sheet = Sheet::new(&name, Arc::new(|| NOW + FIVE), Box::new(probe));
            let long = long.noted(&sheet.log);
            let rig = &long.rig;
            rig.change(|policy| policy.enabled[0] = false);
            rig.others.set(FAILED);
            long.hold_the_others();
            rig.at(10 * SECOND);
            let ids = ServiceId::ALL.map(|id| id == first);
            long.press(ids).await;
            rig.at(14 * SECOND);
            let permits = rig
                .aggregator
                .permits(Trigger::Connected, ids.map(|is| !is));
            assert_eq!(permits.len(), 1);
            let aggregator = rig.aggregator.clone();
            let asks = tokio::spawn(async move { aggregator.run(permits).await });
            settle().await;
            rig.at(18 * SECOND);
            rig.others.gate.add_permits(1000);
            asks.await.unwrap();
            rig.at(20 * SECOND);
            long.turn(vec![Turn::Is(LATE)]).await;
            // By itself, after ninety seconds and in the end after five minutes.
            rig.auto(true);
            drop(long);
            let lines = sheet.close();
            let seen: Vec<_> = (lines.iter())
                .map(|line| {
                    json!([
                        line["service"],
                        line["trigger"],
                        line["totalMs"],
                        line["cpuPercent"]
                    ])
                })
                .collect();
            let expected = [
                json!([second.kind().key(), "connected", 4000, 75]),
                json!([first.kind().key(), "manual", 10_000, 50]),
            ];
            assert_eq!(seen, expected);
        }
        // Whatever makes it due, it is asked by the schedule.
        for id in ServiceId::ALL {
            for trigger in [Trigger::Scheduled, Trigger::SettingsChange] {
                let mut rig = CliRig::new(id, Fake::new(LATE), true);
                let name = format!("due-{}-{trigger:?}", id as u8);
                let sheet = Sheet::new(&name, Arc::new(|| NOW + FIVE), Box::new(|| None));
                Arc::get_mut(&mut rig.aggregator).unwrap().log = sheet.log.clone();
                assert_eq!(rig.asked(trigger).await, 1);
                drop(rig);
                let lines = sheet.close();
                assert_eq!(lines.len(), 1);
                assert_eq!(lines[0]["trigger"], "scheduled");
                assert!(lines[0]["cpuPercent"].is_null());
            }
        }
    }

    /// Whether the log works, is slow, is full and stuck, or has no place at all: everything else is
    /// the same, and waits for nothing.
    #[tokio::test]
    async fn the_log_has_no_part_in_anything_else() {
        for id in ServiceId::ALL {
            let mut traces = Vec::new();
            for kind in ["none", "works", "slow", "stuck", "no place", "no share"] {
                let name = format!(
                    "part-{}-{}",
                    id as u8,
                    &kind[kind.len() - 5.min(kind.len())..]
                );
                let (mut sheet, mut gate) = (None, None);
                let ahead = Arc::new(|| NOW + 60 * MINUTE);
                match kind {
                    "none" => {}
                    "stuck" => {
                        let (stuck, waits) = stuck(&name);
                        (sheet, gate) = (Some(stuck), Some(waits));
                    }
                    "slow" => {
                        let probe = || {
                            std::thread::sleep(Duration::from_millis(30));
                            Some(sample(0, 1, 0, 8))
                        };
                        sheet = Some(Sheet::new(&name, ahead, Box::new(probe)));
                    }
                    _ => {
                        let share = (kind != "no share").then_some(sample(0, 1, 0, 8));
                        sheet = Some(Sheet::new(&name, ahead, Box::new(move || share)));
                    }
                }
                let log = sheet.as_ref().map(|sheet| sheet.log.clone());
                if kind == "no place" {
                    let folder = &sheet.as_ref().unwrap().folder;
                    std::fs::remove_dir_all(folder).unwrap();
                }
                let long = LongRig::new(id, true).noted(&log.clone().unwrap_or_default());
                drop(log);
                let rig = &long.rig;
                let (mut shown, mut trace) = (rig.aggregator.shown(), Vec::new());
                let begun = Instant::now();
                let mut now = 0;
                for result in [LATE, FAILED, LATE, weekly(3.0, NOW), LATE] {
                    let asks = long.press([true; 3]).await;
                    trace.push(format!("{:?} {}", rig.view(), long.starts()));
                    long.look(now + SECOND, &mut shown).await;
                    long.turn(vec![Turn::Ends]).await;
                    let is_new = [3999, 4000, 4001].map(|ms| now + ms);
                    for at in is_new {
                        let is_new = long.look(at, &mut shown).await;
                        trace.push(format!(
                            "{at} {is_new} {} {:?}",
                            asks.is_finished(),
                            rig.view()
                        ));
                    }
                    long.turn(vec![Turn::Is(result)]).await;
                    now += 4001;
                    trace.push(format!("{:?}", rig.view()));
                    for (at, trigger) in [
                        (now + REST - 1, Trigger::Manual),
                        (now + QUICK - 1, Trigger::Scheduled),
                    ] {
                        rig.at(at);
                        trace.push(format!(
                            "{:?}",
                            rig.aggregator.permits(trigger, long.only()).len()
                        ));
                    }
                    now += REST;
                    rig.at(now);
                }
                rig.every(10 * MINUTE);
                rig.auto(false);
                rig.connect(false);
                rig.aggregator.quit();
                trace.push(format!("{:?} {}", rig.aggregator.snapshot(), long.starts()));
                if kind != "slow" {
                    assert!(begun.elapsed() < Duration::from_secs(10), "{kind}");
                }
                traces.push((kind, trace));
                drop((long, gate));
                let Some(sheet) = sheet else {
                    continue;
                };
                let noted = sheet.close().len();
                match kind {
                    "stuck" => assert_eq!(noted, 33),
                    "no place" => assert_eq!(noted, 0),
                    // Each was late, and four have ended with an error.
                    _ => assert_eq!(noted, 9, "{kind}"),
                }
            }
            for (kind, trace) in &traces[1..] {
                assert_eq!(trace, &traces[0].1, "{id:?} {kind}");
            }
        }
    }

    /// It is late first and has ended then. What came of it counts once, as if it had not been late.
    #[tokio::test]
    async fn being_late_is_no_failure_of_its_own() {
        for id in ServiceId::ALL {
            for (result, wait, code) in [
                (weekly(3.0, NOW), Some(FIVE), None),
                (LATE, Some(QUICK), Some("timeout")),
                (FAILED, Some(FIVE), Some("unavailable")),
                (LIMITED, Some(FIVE), Some("limited")),
                (Err(FetchError::AuthRequired), None, Some("authRequired")),
                (
                    Err(FetchError::UnexpectedChild),
                    None,
                    Some("unexpectedChild"),
                ),
            ] {
                let case = format!("{id:?} {result:?}");
                let long = LongRig::new(id, true);
                let rig = &long.rig;
                rig.change(|policy| policy.enabled = long.only());
                let mut shown = rig.aggregator.shown();
                let aggregator = rig.aggregator.clone();
                let asks =
                    tokio::spawn(async move { aggregator.query_all(Trigger::Scheduled).await });
                while long.starts() == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                long.turn(vec![Turn::Ends]).await;
                assert!(long.look(3 * SECOND, &mut shown).await, "{case}");
                let end = 10 * SECOND;
                rig.at(end);
                long.turn(vec![Turn::Is(result)]).await;
                asks.await.unwrap();
                let view = rig.view();
                assert_eq!(view.error_code, code, "{case}");
                let next = wait.map(|wait| NOW + end + wait);
                assert_eq!(view.sync.retry_at_ms, next, "{case}");
                assert_eq!(view.sync.completed_at_ms, Some(NOW + end), "{case}");
                assert!(long.look(end, &mut shown).await, "{case}");
            }
        }
    }

    /// What was asked for an earlier connection, or taken back, says nothing about this one, except
    /// that it is still there.
    #[tokio::test]
    async fn what_is_late_of_an_earlier_connection_changes_nothing_but_the_wait() {
        for id in ServiceId::ALL {
            for (warns, result) in [
                (false, weekly(3.0, NOW)),
                (true, Err(FetchError::UnexpectedChild)),
                (false, LATE),
            ] {
                for late_first in [true, false] {
                    let case = format!("{id:?} {result:?} {late_first}");
                    let long = LongRig::new(id, false);
                    let rig = &long.rig;
                    let mut shown = rig.aggregator.shown();
                    let asks = long.press(long.only()).await;
                    long.turn(vec![Turn::Ends]).await;
                    if late_first {
                        long.look(3 * SECOND, &mut shown).await;
                        long.assert_late("cleanupDelayed", &case);
                    }
                    rig.connect(false);
                    settle().await;
                    assert!(asks.is_finished(), "{case}");
                    rig.connect(true);
                    assert!(rig.connected.take().is_none(), "{case}");
                    rig.auto(true);
                    long.look(3 * SECOND, &mut shown).await;
                    long.assert_late("cleanupDelayed", &case);
                    if warns {
                        long.turn(vec![Turn::Warns]).await;
                        long.assert_late("cleanupDelayed", &case);
                    }
                    long.look(FIVE, &mut shown).await;
                    assert!(!rig.aggregator.is_due(), "{case}");
                    assert_eq!(long.starts(), 1, "{case}");
                    long.turn(vec![Turn::Is(result)]).await;
                    let view = rig.view();
                    assert!(view.weekly.is_none(), "{case}");
                    assert_eq!(view.error_code, None, "{case}");
                    assert_eq!(view.sync.retry_at_ms, Some(NOW + FIVE + REST), "{case}");
                }
            }
        }
    }

    /// That there is an unexpected program counts at once, and not only when nothing is left. It counts
    /// once, so whoever turns it on again meanwhile has turned it on.
    #[tokio::test]
    async fn an_unexpected_program_stops_the_schedule_before_the_end() {
        for id in ServiceId::ALL {
            for (again, late) in [(false, false), (false, true), (true, false), (true, true)] {
                let case = format!("{id:?}, on again: {again}, late: {late}");
                let long = LongRig::new(id, true);
                let rig = &long.rig;
                rig.change(|policy| policy.enabled = long.only());
                let mut shown = rig.aggregator.shown();
                let asks = long.press(long.only()).await;
                let told = long.told.load(Ordering::SeqCst);
                long.turn(vec![Turn::Warns, Turn::Ends, Turn::Warns]).await;
                let until = Instant::now() + Duration::from_secs(10);
                while long.told.load(Ordering::SeqCst) == told {
                    assert!(Instant::now() < until, "{case}");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let i = id as usize;
                let outcomes = rig.aggregator.apply(rig.policy.get())[i];
                assert_eq!(outcomes, [Some(Outcome::TurnedOff), None], "{case}");
                let view = rig.view();
                assert_eq!(view.error_code, Some("unexpectedChild"), "{case}");
                assert_eq!(view.sync.phase, SyncPhase::Running, "{case}");
                if again {
                    rig.auto(false);
                    rig.auto(true);
                }
                if late {
                    long.look(3 * SECOND, &mut shown).await;
                    long.assert_late("unexpectedChild", &case);
                    assert!(asks.is_finished(), "{case}");
                }
                let end = 10 * SECOND;
                rig.at(end);
                long.turn(vec![Turn::Is(Err(FetchError::UnexpectedChild))])
                    .await;
                let outcomes = rig.aggregator.apply(rig.policy.get())[i];
                assert_eq!(outcomes, [None, None], "{case}: told once");
                let view = rig.view();
                assert_eq!(view.error_code, Some("unexpectedChild"), "{case}");
                let next = again.then_some(NOW + end + FIVE);
                assert_eq!(view.sync.retry_at_ms, next, "{case}");
            }
        }
    }

    /// The page gets its answer once: when all it has asked for is done, or as soon as one of these is
    /// late. What others have asked for has no part in that.
    #[tokio::test]
    async fn the_page_waits_for_its_own_request_until_that_is_late() {
        for id in ServiceId::ALL {
            // One has its answer, one is late and one goes on.
            let long = LongRig::new(id, false);
            let rig = &long.rig;
            let mut shown = rig.aggregator.shown();
            while let Ok(permit) = rig.others.gate.try_acquire() {
                permit.forget();
            }
            let asks = long.press([true; 3]).await;
            rig.others.gate.add_permits(1);
            settle().await;
            long.turn(vec![Turn::Ends]).await;
            long.look(3 * SECOND - 1, &mut shown).await;
            assert!(!asks.is_finished(), "{id:?}");
            long.look(3 * SECOND, &mut shown).await;
            assert!(asks.is_finished(), "{id:?}");
            let snapshot = rig.aggregator.snapshot();
            let mut phases: Vec<_> = (snapshot.services.values())
                .map(|view| format!("{:?}", view.sync.phase))
                .collect();
            phases.sort();
            assert_eq!(phases, ["CleanupDelayed", "Running", "Updated"], "{id:?}");
            // Both still come to their end, and each is told.
            let told = long.told.load(Ordering::SeqCst);
            rig.others.gate.add_permits(1000);
            settle().await;
            assert_eq!(long.told.load(Ordering::SeqCst), told + 1, "{id:?}");
            long.turn(vec![Turn::Is(weekly(3.0, NOW))]).await;
            assert_eq!(long.told.load(Ordering::SeqCst), told + 2, "{id:?}");
            assert_eq!(rig.view().sync.phase, SyncPhase::Updated, "{id:?}");

            // Something is late that this one has not asked for.
            let long = LongRig::new(id, false);
            let rig = &long.rig;
            let first = long.press(long.only()).await;
            while let Ok(permit) = rig.others.gate.try_acquire() {
                permit.forget();
            }
            let second = long.press([true; 3]).await;
            long.look(33 * SECOND - 1, &mut shown).await;
            long.look(33 * SECOND, &mut shown).await;
            assert!(first.is_finished(), "{id:?}");
            // The others were asked at the same moment and are late as well.
            assert!(second.is_finished(), "{id:?}");
            rig.others.gate.add_permits(1000);
            long.turn(vec![Turn::Is(LATE)]).await;

            let long = LongRig::new(id, false);
            let rig = &long.rig;
            let first = long.press(long.only()).await;
            long.turn(vec![Turn::Ends]).await;
            while let Ok(permit) = rig.others.gate.try_acquire() {
                permit.forget();
            }
            let second = long.press([true; 3]).await;
            long.look(3 * SECOND, &mut shown).await;
            assert!(first.is_finished() && !second.is_finished(), "{id:?}");
            rig.others.gate.add_permits(1000);
            settle().await;
            assert!(second.is_finished(), "{id:?}");
            // Nothing can be asked now, so there is nothing to wait for.
            assert!(long.press([true; 3]).await.is_finished(), "{id:?}");
            // It ends just when it would be late.
            long.turn(vec![Turn::Is(weekly(3.0, NOW))]).await;
            assert_eq!(rig.view().sync.phase, SyncPhase::Updated, "{id:?}");
        }
    }

    /// The page gets its answer once it hears that one of its requests is late, also if that one
    /// has ended by then, or before the page could listen for the first time. The others go on.
    #[test]
    fn the_page_hears_of_what_was_late_also_if_that_has_ended() {
        let (told, heard, listens) = ("it is told", "it has heard it", "it listens");
        let mut cases = Vec::new();
        for id in ServiceId::ALL {
            cases.extend([told, heard, listens].map(|before| (id, before)));
        }
        process::tests::side_by_side(3, cases, |(id, before)| async move {
            let case = format!("{id:?} has ended before {before}");
            let long = LongRig::new(id, false);
            let (rig, aggregator) = (&long.rig, long.rig.aggregator.clone());
            long.hold_the_others();
            if before == listens {
                let permits = aggregator.permits(Trigger::Manual, [true; 3]);
                let runs = aggregator.clone();
                // All of this happens before `ask_or_late` can wait for anything.
                let ask = |permits| {
                    let (over, is_over) = oneshot::channel();
                    std::thread::spawn(move || {
                        let runtime = tokio::runtime::Builder::new_current_thread();
                        let runtime = { runtime }.enable_all().build().unwrap();
                        runtime.block_on(runs.run(permits));
                        let _ = over.send(());
                    });
                    while long.starts() == 0 || rig.others.calls() < 2 {
                        std::thread::yield_now();
                    }
                    long.turns.send(Turn::Ends).unwrap();
                    long.turns.send(Turn::Waits).unwrap();
                    rig.at(3 * SECOND);
                    aggregator.look_at_runs();
                    long.ends_at_once();
                    aggregator.tell_late();
                    async move { drop(is_over.await) }
                };
                let asks = aggregator.ask_or_late(permits, ask);
                let asks = tokio::time::timeout(Duration::from_secs(10), asks);
                assert!(asks.await.is_ok(), "{case}");
            } else {
                let asks = long.press([true; 3]).await;
                long.turn(vec![Turn::Ends]).await;
                rig.at(3 * SECOND);
                aggregator.look_at_runs();
                long.assert_late("cleanupDelayed", &case);
                settle().await;
                assert!(!asks.is_finished(), "{case}: nobody was told");
                if before == told {
                    long.ends_at_once();
                    settle().await;
                    assert!(!asks.is_finished(), "{case}: nobody was told");
                    aggregator.tell_late();
                } else {
                    aggregator.tell_late();
                    long.ends_at_once();
                }
                settle().await;
                assert!(asks.is_finished(), "{case}");
            }
            let until = Instant::now() + Duration::from_secs(20);
            while !aggregator.is_done(id) {
                assert!(Instant::now() < until, "{case}");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let phases = || {
                let services = aggregator.snapshot().services;
                ServiceId::ALL.map(|id| services[&id].sync.phase)
            };
            let wanted = |others| {
                ServiceId::ALL.map(|other| match other == id {
                    true => SyncPhase::Updated,
                    false => others,
                })
            };
            assert_eq!(phases(), wanted(SyncPhase::Running), "{case}");
            rig.others.gate.add_permits(1000);
            while phases() != wanted(SyncPhase::Updated) {
                assert!(Instant::now() < until, "{case}: {:?}", phases());
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            // Each has run once, and rests from its end on.
            assert_eq!((long.starts(), rig.others.calls()), (1, 2), "{case}");
            for (at, asked) in [(3 * SECOND + REST - 1, 0), (3 * SECOND + REST, 1)] {
                rig.at(at);
                let permits = aggregator.permits(Trigger::Manual, long.only());
                assert_eq!(permits.len(), asked, "{case}: {at}");
            }
        });
    }

    /// It still has to hear that nothing was late a moment ago when the next look finds something. So it
    /// has its answer before the screens are told, and that answer says it already, or what is newer.
    /// The screens get that it is late if it still is. Otherwise what has come of it is enough, and
    /// nothing older comes after that.
    #[tokio::test]
    async fn the_answer_of_the_page_never_says_less_than_that_it_is_late() {
        for id in ServiceId::ALL {
            for then in ["is there", "has ended", "is noted"] {
                let case = format!("{id:?} {then}");
                let long = LongRig::new(id, false);
                let (rig, aggregator) = (&long.rig, long.rig.aggregator.clone());
                long.hold_the_others();
                rig.at(60 * SECOND);
                let answer: Arc<OnceLock<ServiceView>> = Arc::default();
                let (page, seen) = (aggregator.clone(), answer.clone());
                let permits = aggregator.permits(Trigger::Manual, [true; 3]);
                tokio::spawn(async move {
                    let runs = page.clone();
                    let ask = |permits| async move { runs.run(permits).await };
                    page.ask_or_late(permits, ask).await;
                    let view = page.snapshot().services[&id].clone();
                    seen.set(view).unwrap();
                });
                while long.starts() == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                rig.at(62 * SECOND);
                long.turn(vec![Turn::Ends]).await;
                let mut watch = ShownWatch::default();
                rig.at(65 * SECOND - 1);
                aggregator.look_at_runs();
                watch.has_changed(aggregator.shown());
                if then != "is noted" {
                    // From here on the page has something to hear, and does not get to it.
                    aggregator.tell_late();
                }
                let told = long.told.load(Ordering::SeqCst);
                long.sends();
                rig.at(65 * SECOND);
                aggregator.look_at_runs();
                match then {
                    "is there" => {}
                    "has ended" => long.ends_at_once(),
                    _ => {
                        long.ends_at_once();
                        settle().await;
                        assert_eq!(rig.view().sync.phase, SyncPhase::Updated, "{case}");
                        aggregator.tell_late();
                    }
                }
                if then != "is noted" {
                    assert!(answer.get().is_none(), "{case}");
                    long.assert_late("cleanupDelayed", &case);
                }
                settle().await;
                let phase = answer.get().expect(&case).sync.phase;
                match then {
                    "is noted" => assert_eq!(phase, SyncPhase::Updated, "{case}"),
                    _ => assert_eq!(phase, SyncPhase::CleanupDelayed, "{case}"),
                }
                let mut look = || {
                    if watch.has_changed(aggregator.shown()) {
                        LongRig::send(&aggregator, id, &long.sent);
                    }
                    let mut sent = long.sent.lock().unwrap().clone();
                    sent.dedup();
                    sent
                };
                let is_told = long.told.load(Ordering::SeqCst) > told;
                assert_eq!(is_told, then != "is there", "{case}");
                if then == "is there" {
                    assert_eq!(look(), [SyncPhase::CleanupDelayed], "{case}");
                } else {
                    assert_eq!(look(), [SyncPhase::Updated], "{case}");
                }
                rig.others.gate.add_permits(1000);
                if then == "is there" {
                    long.assert_late("cleanupDelayed", &case);
                    long.turn(vec![Turn::Is(weekly(3.0, NOW))]).await;
                }
                settle().await;
                assert_eq!(rig.view().sync.phase, SyncPhase::Updated, "{case}");
                // Also with the next looks, the newest one is the last one.
                for second in 66..69 {
                    rig.at(second * SECOND);
                    aggregator.look_at_runs();
                    match then {
                        "is there" => {
                            let both = [SyncPhase::CleanupDelayed, SyncPhase::Updated];
                            assert_eq!(look(), both, "{case}");
                        }
                        _ => assert_eq!(look(), [SyncPhase::Updated], "{case}"),
                    }
                }
            }
        }
    }

    /// What was late of another request, or of an earlier connection, is not the page's own.
    #[tokio::test]
    async fn the_page_does_not_hear_of_what_was_late_for_somebody_else() {
        for id in ServiceId::ALL {
            let long = LongRig::new(id, false);
            let (rig, aggregator) = (&long.rig, &long.rig.aggregator);
            long.hold_the_others();
            let first = long.press(long.only()).await;
            let second = long.press([true; 3]).await;
            assert_eq!(rig.others.calls(), 2, "{id:?}");
            long.turn(vec![Turn::Ends]).await;
            rig.at(3 * SECOND);
            aggregator.look_at_runs();
            for on in [false, true] {
                rig.change(|policy| policy.enabled[id as usize] = on);
            }
            // The user no longer wants it, so nobody waits for its answer.
            settle().await;
            assert!(first.is_finished() && !second.is_finished(), "{id:?}");
            long.ends_at_once();
            aggregator.tell_late();
            settle().await;
            assert!(!second.is_finished(), "{id:?}");
            rig.others.gate.add_permits(2);
            settle().await;
            assert!(second.is_finished(), "{id:?}");

            // The next one of the same service. The other one was late, and this one is not.
            rig.at(3 * SECOND + REST);
            let next = long.press(long.only()).await;
            assert_eq!(long.starts(), 2, "{id:?}");
            for _ in 0..2 {
                aggregator.look_at_runs();
                aggregator.tell_late();
                settle().await;
                assert!(!next.is_finished(), "{id:?}");
            }
            long.turn(vec![Turn::Is(weekly(4.0, NOW))]).await;
            assert!(next.is_finished(), "{id:?}");
            assert_eq!(rig.view().sync.phase, SyncPhase::Updated, "{id:?}");
        }
    }

    /// Three programs for one request of the page. One has its answer first. One has ended, but its watcher
    /// does not come back until that was found to be late and nobody has been told yet. The third one
    /// is still there all the time.
    #[test]
    fn the_page_does_not_wait_for_the_slowest_program_after_a_late_one() {
        /// Holds up the run on this PC at this moment until the sender is gone.
        fn held(pc: &mut Pc, moment: process::tests::Moment) -> (Arc<AtomicBool>, Sender<()>) {
            let (go_on, waits) = channel::<()>();
            let (is_there, waits) = (Arc::new(AtomicBool::new(false)), Mutex::new(waits));
            let there = is_there.clone();
            pc.interfere(move |now| {
                if now == moment {
                    there.store(true, Ordering::SeqCst);
                    let _ = waits.lock().unwrap().recv();
                }
            });
            (is_there, go_on)
        }
        use std::sync::mpsc::{channel, Sender};
        let cases = CliKind::ALL.to_vec();
        process::tests::side_by_side(3, cases, |late| async move {
            let kinds = [CliKind::Claude, CliKind::Codex, CliKind::Antigravity];
            let mut pcs = kinds.map(|kind| {
                let mut pc = Pc::answering(&format!("three-{}{}", late as u8, kind as u8), kind);
                // On a busy PC, its own end can take longer than half a second.
                pc.set_watch();
                pc
            });
            let of = |kind| ServiceId::from(kind) as usize;
            let slow = kinds.into_iter().rfind(|kind| *kind != late).unwrap();
            let quick = kinds.into_iter().find(|kind| *kind != late).unwrap();
            let (is_known, comes_back) = held(&mut pcs[of(late)], process::tests::Moment::Watched);
            let (is_slow, answers) = held(&mut pcs[of(slow)], process::tests::Moment::Decided);
            let (aggregator, count) = on_pcs(pcs.each_ref(), &ServiceId::ALL);
            let view = |kind| aggregator.snapshot().services[&ServiceId::from(kind)].clone();
            let phase = |kind| view(kind).sync.phase;
            let until = async |what: &str, is_so: &dyn Fn() -> bool| {
                let give_up = Instant::now() + Duration::from_secs(20);
                while !is_so() {
                    assert!(Instant::now() < give_up, "{late:?}: {what}");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            let permits = aggregator.permits(Trigger::Manual, [true; 3]);
            assert_eq!(permits.len(), 3);
            let (runs, page) = (aggregator.clone(), aggregator.clone());
            let ask = |permits| async move { runs.run(permits).await };
            let asks = tokio::spawn(async move { page.ask_or_late(permits, ask).await });
            until("all are there", &|| {
                let there = is_known.load(Ordering::SeqCst) && is_slow.load(Ordering::SeqCst);
                there && phase(quick) == SyncPhase::Updated
            })
            .await;
            count.store(3000, Ordering::SeqCst);
            aggregator.look_at_runs();
            assert_eq!(phase(late), SyncPhase::CleanupDelayed, "{late:?}");
            assert_eq!(phase(slow), SyncPhase::Running, "{late:?}");
            drop(comes_back);
            until("it is over", &|| phase(late) == SyncPhase::Updated).await;
            assert!(!asks.is_finished(), "{late:?}");
            aggregator.tell_late();
            until("the page has its answer", &|| asks.is_finished()).await;
            assert_eq!(phase(slow), SyncPhase::Running, "{late:?}");
            drop(answers);
            until("the slow one is over", &|| {
                phase(slow) == SyncPhase::Updated
            })
            .await;
            for (at, asked) in [(3000 + REST - 1, 0), (3000 + REST, 1)] {
                count.store(at, Ordering::SeqCst);
                let only = ServiceId::ALL.map(|id| id == ServiceId::from(late));
                let permits = aggregator.permits(Trigger::Manual, only);
                assert_eq!(permits.len(), asked, "{late:?}: {at}");
            }
            for (kind, pc) in kinds.into_iter().zip(pcs) {
                let view = view(kind);
                assert!(
                    view.weekly.is_some() || view.five_hour.is_some(),
                    "{kind:?}"
                );
                assert_eq!(pc.starts(kind), 1, "{kind:?}");
                pc.assert_nothing_is_running();
            }
        });
    }

    /// Whatever it has said, a program that says it has failed has no numbers. Why it was refused, or that
    /// there was an unexpected program, is still the better reason.
    #[test]
    fn a_program_that_says_it_has_failed_has_no_numbers() {
        let login = "codex account authentication required to read rate limits";
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for (what, exit, code) in [
                ("answers", 0, None),
                ("answers", 3, Some("unavailable")),
                ("child", 3, Some("unexpectedChild")),
            ] {
                cases.push((kind, what, exit, code));
            }
        }
        cases.push((CliKind::Codex, "refused", 0, Some("authRequired")));
        cases.push((CliKind::Codex, "refused", 3, Some("authRequired")));
        process::tests::side_by_side(4, cases, |(kind, what, exit, code)| async move {
            let case = format!("{kind:?} {what}, exit {exit}");
            let mut pc = Pc::answering(&format!("says-{}{what}{exit}", kind as u8), kind);
            // On a busy PC, its own end can take longer than half a second.
            pc.set_watch();
            let beside = |name: &str| pc.exe(kind).with_file_name(name);
            let mut script = std::fs::read_to_string(beside("script")).unwrap();
            if what == "child" {
                pc.install(&beside("helper.exe"));
                std::fs::write(beside("child"), "").unwrap();
                script = format!("start-wait helper.exe child\n{script}");
            }
            if what == "refused" {
                let error = json!({ "id": 2, "error": { "code": -32600, "message": login } });
                script = format!("{}say {error}\nuntil-closed\n", process::tests::HELLO);
            }
            std::fs::write(beside("script"), format!("{script}exit {exit}\n")).unwrap();
            let id = ServiceId::from(kind);
            let (aggregator, _) = on_pc(&pc, &[id]);
            aggregator.query_all(Trigger::Scheduled).await;
            let view = aggregator.snapshot().services[&id].clone();
            assert_eq!(view.error_code, code, "{case}");
            let has_numbers = view.weekly.is_some() || view.five_hour.is_some();
            assert_eq!(has_numbers, code.is_none(), "{case}");
            // It goes on after the interval or the first step, and not sooner.
            let next = view.sync.retry_at_ms;
            assert_eq!(next.is_some(), what == "answers", "{case}");
            if let Some(next) = next {
                let wait = next - view.sync.completed_at_ms.unwrap();
                assert!((299_000..=301_000).contains(&wait), "{case}: {wait}");
            }
            assert_eq!(pc.starts(kind), 1, "{case}");
            pc.assert_nothing_is_running();
        });
    }

    /// The end of the app waits for nothing, and nothing begins any more.
    #[tokio::test]
    async fn the_end_of_the_app_waits_for_nothing() {
        for id in ServiceId::ALL {
            let long = LongRig::new(id, true);
            let rig = &long.rig;
            let mut shown = rig.aggregator.shown();
            let asks = long.press([true; 3]).await;
            long.turn(vec![Turn::Ends]).await;
            long.look(3 * SECOND, &mut shown).await;
            let begun = Instant::now();
            rig.aggregator.quit();
            assert!(begun.elapsed() < Duration::from_secs(1), "{id:?}");
            settle().await;
            assert!(asks.is_finished(), "{id:?}");
            rig.at(60 * MINUTE);
            assert_eq!(rig.others.calls(), 2, "{id:?}");
            rig.change(|_| ());
            assert!(!rig.aggregator.is_due(), "{id:?}");
            for trigger in [Trigger::Manual, Trigger::Scheduled, Trigger::Connected] {
                let permits = rig.aggregator.permits(trigger, [true; 3]);
                assert!(permits.is_empty(), "{id:?} {trigger:?}");
            }
            long.turn(vec![Turn::Is(weekly(3.0, NOW))]).await;
            assert_eq!((long.starts(), rig.others.calls()), (1, 2), "{id:?}");
        }
    }

    /// The place of each CLI is that of this PC, with a counter that can be set.
    fn on_pc(pc: &Pc, ids: &[ServiceId]) -> (Arc<UsageAggregator>, Arc<AtomicI64>) {
        on_pcs([pc; 3], ids)
    }

    /// The same, but each CLI is on another PC.
    fn on_pcs(pcs: [&Pc; 3], ids: &[ServiceId]) -> (Arc<UsageAggregator>, Arc<AtomicI64>) {
        let cli = |kind| Provider::Cli(kind, pcs[ServiceId::from(kind) as usize].places());
        let count = Arc::new(AtomicI64::new(0));
        let counter = count.clone();
        let aggregator = UsageAggregator::with_claude_cli(
            [
                Provider::NotConnected,
                cli(CliKind::Codex),
                cli(CliKind::Antigravity),
            ],
            cli(CliKind::Claude),
            now_ms,
            move || counter.load(Ordering::SeqCst),
        );
        aggregator.apply(Policy {
            enabled: ServiceId::ALL.map(|id| ids.contains(&id)),
            claude_source: ClaudeSource::Cli,
            ..ALL_ON
        });
        (Arc::new(aggregator), count)
    }

    /// With real programs that fail at each stage: the times and the stage are those of that run, and
    /// nothing that a program has said, or that is known about this PC, gets into the files or pages.
    #[test]
    fn a_real_error_is_noted_with_its_stage_and_without_what_was_said() {
        use process::tests::Moment as At;
        const MARKS: &str =
            r"MARK-token-7f3 somebody@mark.invalid C:\Users\MARKED session_MARK 42.137";
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for what in [
                "fine",
                "no start",
                "no answer",
                "bad answer",
                "exit",
                "stranger",
                "watcher",
                "both",
                "folder",
                "slow start",
                "slow answer",
                "slow end",
                "left",
            ] {
                if what != "left" || kind == CliKind::Antigravity {
                    cases.push((kind, what));
                }
            }
        }
        process::tests::side_by_side(4, cases, |(kind, what)| async move {
            let case = format!("{kind:?} {what}");
            let short: String = what.split(' ').map(|word| &word[..2]).collect();
            let name = format!("n{}{short}", kind as u8);
            let mut pc = Pc::answering(&name, kind);
            let set = pc.set_watch();
            let begun = *set.lock().unwrap();
            let beside = |name: &str| pc.exe(kind).with_file_name(name);
            let good = std::fs::read_to_string(beside("script")).unwrap();
            let hangs = "sleep 60000\n";
            let is_mute = matches!(what, "no answer" | "both" | "slow answer" | "slow end");
            let script = match what {
                _ if is_mute => format!("tell {MARKS}\nsay {MARKS}\n{hangs}"),
                "bad answer" => format!("tell {MARKS}\nsay {MARKS}\n"),
                "exit" => format!("tell {MARKS}\n{good}exit 3\n"),
                "stranger" => format!("start-wait helper.exe child\n{good}"),
                "left" => format!("start agy.exe long\n{good}"),
                _ => good,
            };
            // What is said there would be a bad answer before it is a late one.
            let script = script.replace(&format!("say {MARKS}\nsleep"), "sleep");
            std::fs::write(beside("script"), script).unwrap();
            if what == "stranger" {
                pc.install(&beside("helper.exe"));
                std::fs::write(beside("child"), hangs).unwrap();
            }
            std::fs::write(beside("long"), hangs).unwrap();
            if what == "folder" {
                let work = pc.root().join(r"local\tokusa\cli-work");
                std::fs::create_dir_all(&work).unwrap();
                std::fs::write(work.join("MARK.txt"), MARKS).unwrap();
            }
            let count: Arc<OnceLock<Arc<AtomicI64>>> = Arc::default();
            let (holds, is_held) = (
                Arc::new(AtomicBool::new(what.starts_with("slow"))),
                Arc::new(AtomicBool::new(false)),
            );
            let (time, held, there) = (count.clone(), holds.clone(), is_held.clone());
            pc.interfere(move |now| {
                let at = |ms| time.get().unwrap().store(ms, Ordering::SeqCst);
                let is_over = || *set.lock().unwrap() = begun + Duration::from_secs(31);
                let waits = || {
                    there.store(true, Ordering::SeqCst);
                    while held.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                };
                match now {
                    At::Ready if what == "no start" => is_over(),
                    At::Ready if what == "slow start" => waits(),
                    At::Resuming => at(80),
                    At::Resumed if what == "slow answer" => waits(),
                    At::Resumed if is_mute => is_over(),
                    At::RootEnded if what == "left" => {
                        *set.lock().unwrap() = begun + Duration::from_millis(600);
                    }
                    At::Decided => at(30_000),
                    At::Reaped => at(30_040),
                    At::Watched if what == "slow end" => waits(),
                    At::Watched if matches!(what, "watcher" | "both") => {
                        std::panic::resume_unwind(Box::new("the watcher fails"))
                    }
                    _ => {}
                }
                if now == At::Resumed && what == "slow answer" {
                    is_over();
                }
            });
            let n = AtomicUsize::new(0);
            let probe = move || {
                let n = n.fetch_add(1, Ordering::SeqCst) as u64;
                Some(sample(18 * n, 60 * n, 40 * n, 8))
            };
            let sheet = Sheet::new(&name, Arc::new(now_ms), Box::new(probe));
            let id = ServiceId::from(kind);
            let (aggregator, counter) = on_pc(&pc, &[id]);
            count.set(counter.clone()).unwrap();
            let aggregator = Arc::into_inner(aggregator)
                .unwrap()
                .with_log(sheet.log.clone());
            let aggregator = Arc::new(aggregator);
            let asks = {
                let aggregator = aggregator.clone();
                tokio::spawn(async move { aggregator.query_all(Trigger::Scheduled).await })
            };
            if what.starts_with("slow") {
                let until = Instant::now() + Duration::from_secs(20);
                while !is_held.load(Ordering::SeqCst) {
                    assert!(Instant::now() < until, "{case}");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                counter.store(34_000, Ordering::SeqCst);
                aggregator.look_at_runs();
                aggregator.look_at_runs();
                holds.store(false, Ordering::SeqCst);
            }
            asks.await.unwrap();
            let snapshot = aggregator.snapshot();
            let code = snapshot.services[&id].error_code;
            let page = serde_json::to_string(&snapshot).unwrap();
            assert!(
                !page.contains("MARK") && !page.contains("mark.invalid"),
                "{page}"
            );
            drop(aggregator);
            let folder = sheet.folder.clone();
            let text = std::fs::read_to_string(folder.join("query-errors.jsonl"));
            let text = text.unwrap_or_default();
            assert!(!text.contains("MARK") && !text.contains("mark") && !text.contains("42.137"));
            let lines = sheet.close();
            let seen: Vec<_> = lines
                .iter()
                .map(|line| {
                    assert_eq!(line["service"], kind.key(), "{case}");
                    assert_eq!(line["trigger"], "scheduled", "{case}");
                    assert_eq!(line["cpuPercent"], 82, "{case}");
                    let ms = |key: &str| line[key].as_i64().unwrap();
                    let ms = [ms("startMs"), ms("responseMs"), ms("cleanupMs")];
                    (
                        line["result"].as_str().unwrap(),
                        line["phase"].as_str().unwrap(),
                        ms,
                    )
                })
                .collect();
            let whole = [80, 29_920, 40];
            let late = |phase, ms| ("cleanupDelayed", phase, ms);
            let bad = code.unwrap_or_default();
            let expected = match what {
                "fine" => vec![],
                "no start" => vec![("timeout", "start", [30_000, 0, 40])],
                "no answer" => vec![("timeout", "response", whole)],
                "bad answer" | "exit" => vec![(bad, "response", whole)],
                "stranger" => vec![("unexpectedChild", "response", whole)],
                "watcher" | "both" => vec![("unexpectedChild", "cleanup", whole)],
                "folder" => vec![("environmentUnsupported", "start", [0; 3])],
                "left" => vec![("unavailable", "cleanup", [80, 0, 29_960])],
                "slow start" => vec![late("start", [34_000, 0, 0])],
                "slow answer" => vec![
                    late("response", [80, 33_920, 0]),
                    ("timeout", "response", whole),
                ],
                _ => vec![
                    late("cleanup", [80, 29_920, 4000]),
                    ("timeout", "response", [80, 29_920, 4000]),
                ],
            };
            assert_eq!(seen, expected, "{case}");
            assert_eq!(
                code,
                expected
                    .last()
                    .map(|(code, ..)| *code)
                    .filter(|_| what != "slow start"),
                "{case}"
            );
            pc.assert_nothing_is_running();
        });
    }

    /// The table of the specification: from the request to the last thing that shows that it went well,
    /// with all that comes before the program runs. Nothing is added for any part of it.
    #[test]
    fn everything_together_may_take_less_than_thirty_seconds() {
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for (ms, fine) in [
                (14_999, true),
                (15_000, true),
                (15_001, true),
                (29_999, true),
                (30_000, false),
                (30_001, false),
            ] {
                cases.push((kind, ms, fine));
            }
        }
        process::tests::side_by_side(
            process::tests::A_FEW,
            cases,
            |(kind, ms, fine)| async move {
                let case = format!("{kind:?} {ms}");
                for all_before in [false, true] {
                    let name = format!("time-{}-{ms}-{all_before}", kind as u8);
                    let mut pc = Pc::answering(&name, kind);
                    let set = pc.set_watch();
                    let begun = *set.lock().unwrap();
                    pc.interfere(move |now| {
                        let at = match now {
                            // The program has not even been made to run by then.
                            process::tests::Moment::Making if all_before => ms,
                            process::tests::Moment::Making => 5000,
                            process::tests::Moment::Resumed => ms,
                            _ => return,
                        };
                        *set.lock().unwrap() = begun + Duration::from_millis(at);
                    });
                    let (places, runs) = (pc.places(), Runs::default());
                    let place = places.location(kind);
                    let run = runs.begin(Arc::new(|| 0), Gate::new(), place);
                    let result = Provider::Cli(kind, places).fetch(NOW, Some(run)).await;
                    match fine {
                        true => assert!(result.is_ok(), "{case}: {result:?}"),
                        false => assert_eq!(result, Err(FetchError::Timeout), "{case}"),
                    }
                    let ran = usize::from(fine || !all_before);
                    // It may have been ended before it could note that it has begun.
                    assert!(pc.starts(kind) <= ran, "{case}");
                    assert_eq!(runs.next().is_some(), ran == 1, "{case}");
                    pc.assert_nothing_is_running();
                }
            },
        );
    }

    /// The same without any made-up time: what takes 16 seconds was too late before.
    #[test]
    fn a_slow_answer_is_an_answer() {
        process::tests::side_by_side(3, CliKind::ALL.to_vec(), |kind| async move {
            let pc = Pc::answering(&format!("slow-answer-{}", kind as u8), kind);
            let script = pc.exe(kind).with_file_name("script");
            let answer = std::fs::read_to_string(&script).unwrap();
            let slow = match kind {
                CliKind::Codex => answer.replacen("say {\"id\":2", "sleep 16000\nsay {\"id\":2", 1),
                _ => format!("sleep 16000\n{answer}"),
            };
            assert!(slow.contains("sleep"), "{kind:?}");
            std::fs::write(&script, slow).unwrap();
            let id = ServiceId::from(kind);
            let (aggregator, _) = on_pc(&pc, &[id]);
            let begun = Instant::now();
            aggregator.query_all(Trigger::Scheduled).await;
            assert!(begun.elapsed() >= Duration::from_secs(16), "{kind:?}");
            let view = aggregator.snapshot().services[&id].clone();
            assert_eq!(
                (view.error_code, view.status),
                (None, ServiceStatus::Ok),
                "{kind:?}"
            );
            assert_eq!(pc.starts(kind), 1, "{kind:?}");
            pc.assert_nothing_is_running();
        });
    }

    /// The run looks 600 ms after the program itself has ended, when half a second is over. Whether
    /// that was good depends on what has happened, not on when it looks.
    #[test]
    fn a_run_that_is_held_up_after_the_end_is_judged_by_what_has_happened() {
        let mut cases = vec![("alone", CliKind::Claude, "", None, true)];
        for (name, child, code, goes_on) in [
            ("alone", None, None, true),
            ("short", Some("start agy.exe child"), None, true),
            ("long", Some("start agy.exe long"), Some("unavailable"), true),
            (
                "other",
                Some("start helper.exe child"),
                Some("unexpectedChild"),
                false,
            ),
            (
                // Its name is all that it has of it.
                "false",
                Some("start conhost.exe child"),
                Some("unexpectedChild"),
                false,
            ),
            (
                // Allowed itself, but not what it starts.
                "last",
                Some("start agy.exe starts"),
                Some("unexpectedChild"),
                false,
            ),
            (
                "many",
                Some("start agy.exe child\nstart agy.exe child\nstart agy.exe child\nstart agy.exe child\nstart agy.exe child"),
                Some("unexpectedChild"),
                false,
            ),
        ] {
            let kind = CliKind::Antigravity;
            cases.push((name, kind, child.unwrap_or_default(), code, goes_on));
        }
        process::tests::side_by_side(4, cases, |(name, kind, child, code, goes_on)| async move {
            for held_up in [600, 0] {
                let case = format!("{name} {kind:?} {held_up}");
                let mut pc = Pc::answering(&format!("held-{}-{name}-{held_up}", kind as u8), kind);
                let beside = |name: &str| pc.exe(kind).with_file_name(name);
                for other in ["helper.exe", "conhost.exe"] {
                    pc.install(&beside(other));
                }
                let answer = std::fs::read_to_string(beside("script")).unwrap();
                for (file, text) in [
                    (
                        "script",
                        format!("{child}\n{answer}").trim_start().to_string(),
                    ),
                    ("child", "sleep 100\n".into()),
                    ("long", "sleep 60000\n".into()),
                    ("starts", "sleep 100\nstart helper.exe child\n".into()),
                ] {
                    std::fs::write(beside(file), text).unwrap();
                }
                // How long it takes to start the others depends on the PC. No time passes for the app
                // meanwhile, except what it was held up for.
                let set = (!child.is_empty() && name != "long").then(|| pc.set_watch());
                pc.interfere(move |now| {
                    if now == process::tests::Moment::RootEnded && held_up > 0 {
                        let held_up = Duration::from_millis(held_up);
                        std::thread::sleep(if set.is_some() { 4 * held_up } else { held_up });
                        if let Some(set) = &set {
                            *set.lock().unwrap() += held_up;
                        }
                    }
                });
                let id = ServiceId::from(kind);
                let (aggregator, _) = on_pc(&pc, &[id]);
                aggregator.query_all(Trigger::Scheduled).await;
                let view = aggregator.snapshot().services[&id].clone();
                assert_eq!(view.error_code, code, "{case}");
                let has_numbers = view.weekly.is_some() || view.five_hour.is_some();
                assert_eq!(has_numbers, code.is_none(), "{case}");
                // The schedule goes on, after the interval or the first step, or not at all.
                let sync = view.sync;
                assert_eq!(sync.retry_at_ms.is_some(), goes_on, "{case}");
                if let Some(next) = sync.retry_at_ms {
                    let wait = next - sync.completed_at_ms.unwrap();
                    assert!((299_000..=301_000).contains(&wait), "{case}: {wait}");
                }
                pc.assert_nothing_is_running();
            }
        });
    }

    /// Its answer was fine and it has ended by itself in time, but Windows does not say so, or the
    /// watcher does not come back. That is shown after three seconds. In the end the numbers count,
    /// unless the watcher has failed or somebody has taken it back.
    #[test]
    fn what_ended_in_time_counts_also_if_that_is_known_late() {
        /// Nothing stays stuck, also if something here is wrong.
        struct Frees(Arc<AtomicBool>);
        impl Drop for Frees {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Then {
            Nothing,
            Again,
            Fails,
            /// The program itself says that it has failed.
            Exits3,
        }
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for stuck in ["one is left", "nobody knows", "the watcher"] {
                for then in [Then::Nothing, Then::Again, Then::Fails, Then::Exits3] {
                    if matches!(then, Then::Nothing | Then::Again) || stuck == "the watcher" {
                        cases.push((kind, stuck, then));
                    }
                }
            }
        }
        process::tests::side_by_side(
            process::tests::A_FEW,
            cases,
            |(kind, stuck, then)| async move {
                let case = format!("{kind:?}, {stuck}, {then:?}");
                let name = format!("known-{}{}{}", kind as u8, &stuck[..3], then as u8);
                let mut pc = Pc::answering(&name, kind);
                // On a busy PC, its own end can take longer than half a second.
                pc.set_watch();
                if then == Then::Exits3 {
                    let script = pc.exe(kind).with_file_name("script");
                    let answer = std::fs::read_to_string(&script).unwrap();
                    std::fs::write(script, format!("{answer}exit 3\n")).unwrap();
                }
                let is_stuck = Arc::new(AtomicBool::new(true));
                let _frees = Frees(is_stuck.clone());
                let looks: Arc<Mutex<Vec<Instant>>> = Arc::default();
                let (holds, watcher) = (is_stuck.clone(), stuck == "the watcher");
                let seen = looks.clone();
                pc.interfere(move |now| {
                    if watcher && now == process::tests::Moment::Watched {
                        seen.lock().unwrap().push(Instant::now());
                        while holds.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        if then == Then::Fails {
                            std::panic::resume_unwind(Box::new("the watcher fails"));
                        }
                    }
                });
                if !watcher {
                    let (holds, looks) = (is_stuck.clone(), looks.clone());
                    pc.hook().active = Some(Arc::new(move |active| {
                        looks.lock().unwrap().push(Instant::now());
                        match holds.load(Ordering::SeqCst) {
                            true => (stuck == "one is left").then_some(1),
                            false => active,
                        }
                    }));
                }
                let id = ServiceId::from(kind);
                let (aggregator, count) = on_pc(&pc, &[id]);
                let asks = {
                    let permits = aggregator.permits(Trigger::Scheduled, [true; 3]);
                    let (runs, page) = (aggregator.clone(), aggregator.clone());
                    let ask = |permits| async move { runs.run(permits).await };
                    tokio::spawn(async move { page.ask_or_late(permits, ask).await })
                };
                // Long enough for everything else, and until it looks only now and then.
                tokio::time::sleep(Duration::from_millis(5500)).await;
                let is_slow = || {
                    let looks = looks.lock().unwrap();
                    if watcher {
                        let long = Duration::from_millis(3500);
                        return looks.first().is_some_and(|at| at.elapsed() >= long);
                    }
                    let far = |pair: &[Instant]| pair[1] - pair[0] >= Duration::from_millis(240);
                    looks.len() > 3 && looks[looks.len() - 3..].windows(2).all(far)
                };
                let until = Instant::now() + Duration::from_secs(20);
                while !is_slow() {
                    assert!(Instant::now() < until, "{case}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                let view = || aggregator.snapshot().services[&id].clone();
                assert_eq!(view().sync.phase, SyncPhase::Running, "{case}");
                count.store(2999, Ordering::SeqCst);
                aggregator.look_at_runs();
                assert_eq!(view().sync.phase, SyncPhase::Running, "{case}");
                assert!(!asks.is_finished(), "{case}");
                count.store(3000, Ordering::SeqCst);
                aggregator.look_at_runs();
                assert_eq!(view().sync.phase, SyncPhase::CleanupDelayed, "{case}");
                aggregator.tell_late();
                asks.await.unwrap();
                count.store(FIVE, Ordering::SeqCst);
                let mut policy = Policy {
                    enabled: ServiceId::ALL.map(|other| other == id),
                    claude_source: ClaudeSource::Cli,
                    ..ALL_ON
                };
                if then == Then::Again {
                    for on in [false, true] {
                        policy.revision += 1;
                        policy.enabled[id as usize] = on;
                        aggregator.apply(policy);
                    }
                }
                for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::Connected] {
                    assert!(aggregator.permits(trigger, [true; 3]).is_empty(), "{case}");
                }
                is_stuck.store(false, Ordering::SeqCst);
                let until = Instant::now() + Duration::from_secs(20);
                let is_there =
                    |phase| matches!(phase, SyncPhase::CleanupDelayed | SyncPhase::Running);
                while is_there(view().sync.phase) {
                    assert!(Instant::now() < until, "{case}: {:?}", view());
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let view = view();
                let has_numbers = view.weekly.is_some() || view.five_hour.is_some();
                let code = match then {
                    Then::Nothing | Then::Again => None,
                    Then::Fails => Some("unexpectedChild"),
                    Then::Exits3 => Some("unavailable"),
                };
                assert_eq!(view.error_code, code, "{case}");
                assert_eq!(has_numbers, then == Then::Nothing, "{case}");
                if then == Then::Nothing {
                    // Seen when it was said, long before it was known.
                    let age = view.sync.completed_at_ms.unwrap() - view.observed_at_ms.unwrap();
                    assert!(age >= 3000, "{case}: {age}");
                }
                count.store(FIVE + REST - 1, Ordering::SeqCst);
                assert!(
                    aggregator.permits(Trigger::Manual, [true; 3]).is_empty(),
                    "{case}"
                );
                count.store(FIVE + REST, Ordering::SeqCst);
                assert_eq!(
                    aggregator.permits(Trigger::Manual, [true; 3]).len(),
                    1,
                    "{case}"
                );
                assert_eq!(pc.starts(kind), 1, "{case}");
                pc.assert_nothing_is_running();
            },
        );
    }

    #[tokio::test]
    async fn a_limit_holds_for_the_user_and_the_schedule_alike() {
        let limited = |retry_at_ms| Err(FetchError::Limited { retry_at_ms });
        for i in [1, 2] {
            let rig = Rig::new([0; 3].map(|_| Fake::new(limited(Some(NOW + 7 * MINUTE)))));
            rig.asked(Trigger::Manual, every(1)).await;
            for (at, calls) in [(MINUTE, 0), (7 * MINUTE - 1, 0), (7 * MINUTE, 1)] {
                rig.at(at);
                for trigger in [Trigger::Manual, Trigger::Scheduled] {
                    let calls = if trigger == Trigger::Manual { calls } else { 0 };
                    if calls == 1 {
                        rig.fakes[i].set(limited(None));
                    }
                    assert_eq!(rig.asked(trigger, every(1)).await[i], calls, "{at}");
                }
            }
            // Without a time from the service: ten minutes, as this is the second one in a row.
            for (at, calls) in [(17 * MINUTE - 1, 0), (17 * MINUTE, 1)] {
                rig.at(at);
                assert_eq!(rig.asked(Trigger::Manual, every(1)).await[i], calls, "{at}");
            }
        }
    }

    #[tokio::test]
    async fn a_service_that_was_not_found_is_shown_and_not_queried() {
        let rig = Rig::new([0; 3].map(|_| Fake::new(weekly(10.0, NOW))));
        rig.aggregator
            .refuse(ServiceId::Codex, FetchError::MissingCli);
        assert!(
            rig.aggregator.snapshot().services.is_empty(),
            "not connected, nothing to say"
        );
        rig.aggregator.apply(ALL_ON);
        rig.aggregator
            .refuse(ServiceId::Codex, FetchError::MissingCli);
        rig.aggregator
            .refresh(Trigger::SettingsChange, ALL_ON)
            .await;
        rig.later(5);
        rig.aggregator.refresh(Trigger::Scheduled, ALL_ON).await;
        assert_eq!(rig.view(ServiceId::Codex).error_code, Some("missingCli"));
        assert_eq!(rig.calls(), [1, 0, 2]);
    }

    #[tokio::test]
    async fn polling_is_noticed_only_when_something_is_different() {
        let claude = Fake::new(weekly(10.0, NOW));
        let others = Fake::new(weekly(20.0, NOW));
        let providers = [claude.clone(), others.clone(), others.clone()].map(Provider::Fake);
        let aggregator = UsageAggregator::with(providers, || NOW);
        let noticed = Arc::new(AtomicUsize::new(0));
        let count = noticed.clone();
        aggregator.on_change(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let noticed = || noticed.load(Ordering::SeqCst);
        let poll = || aggregator.poll_claude();

        poll().await;
        aggregator.apply(Policy {
            allowed: false,
            ..ALL_ON
        });
        poll().await;
        assert_eq!((claude.calls(), noticed()), (0, 0));

        aggregator.apply(ALL_ON);
        poll().await;
        assert_eq!(noticed(), 1);
        let before = aggregator.snapshot();
        for _ in 0..3 {
            poll().await;
        }
        assert_eq!(aggregator.snapshot(), before);
        assert_eq!((claude.calls(), noticed()), (4, 1));

        claude.set(Err(FetchError::Unavailable));
        poll().await;
        poll().await;
        assert_eq!(noticed(), 2);
        // The same value as before the error is news again.
        claude.set(weekly(10.0, NOW));
        poll().await;
        assert_eq!(noticed(), 3);
        assert_eq!(others.calls(), 0);
    }

    /// The file of Claude, a clock of its own, and the app that reads it.
    struct ClaudeRig {
        folder: std::path::PathBuf,
        file: LimitsFile,
        clock: Arc<AtomicI64>,
        aggregator: UsageAggregator,
    }

    impl ClaudeRig {
        const ON: Policy = Policy {
            enabled: [true, false, false],
            ..ALL_ON
        };
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("tokusa-test-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let folder =
                tokusa_lib::local_paths::plain_path(&std::fs::canonicalize(root).unwrap()).unwrap();
            let file = LimitsFile::new(folder.join("tokusa"));
            file.connect(NOW).unwrap();
            let clock = Arc::new(AtomicI64::new(NOW));
            let aggregator = Self::start(&file, &clock);
            Self {
                folder,
                file,
                clock,
                aggregator,
            }
        }
        fn start(file: &LimitsFile, clock: &Arc<AtomicI64>) -> UsageAggregator {
            let time = clock.clone();
            let [claude, a, b] = [
                Provider::Claude(file.clone()),
                Provider::NotConnected,
                Provider::NotConnected,
            ];
            let aggregator =
                UsageAggregator::with([claude, a, b], move || time.load(Ordering::SeqCst));
            aggregator.apply(Self::ON);
            aggregator
        }
        fn at(&self, after_ms: i64) {
            self.clock.store(NOW + after_ms, Ordering::SeqCst);
        }
        /// Claude Code sends `used` at that time, with resets that many minutes after the start.
        fn send(&self, after_ms: i64, used: f64, resets: [i64; 2]) {
            let limit = |minutes: i64| {
                Some(Limit {
                    used_pct: used,
                    resets_at_sec: (NOW + minutes * MINUTE) / 1000,
                })
            };
            let next = MinimalLimits {
                five_hour: limit(resets[0]),
                seven_day: limit(resets[1]),
                observed_at_ms: NOW + after_ms,
            };
            self.file
                .publish_at(next, || self.clock.load(Ordering::SeqCst));
        }
        async fn poll(&self) -> ServiceView {
            self.aggregator.poll_claude().await;
            self.view()
        }
        fn view(&self) -> ServiceView {
            self.aggregator.snapshot().services[&ServiceId::Claude].clone()
        }
    }

    impl Drop for ClaudeRig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }

    #[tokio::test]
    async fn the_same_numbers_stay_as_long_as_they_keep_coming() {
        // With the reset after two hours, and so late that only the silence ends the value.
        for (name, resets) in [
            ("same-reset", [120, 2 * 24 * 60]),
            ("same-late", [290, 2 * 24 * 60]),
        ] {
            let rig = ClaudeRig::new(name);
            for minute in (0..=64).step_by(4) {
                rig.at(minute * MINUTE + 10);
                rig.send(minute * MINUTE, 40.0, resets);
                let seen = rig.poll().await;
                assert_eq!(seen.observed_at_ms, Some(NOW + minute * MINUTE));
                assert_eq!(seen.status, ServiceStatus::Ok, "{minute}");
                assert_eq!(seen.five_hour.unwrap().used_percent, 40.0, "{minute}");
                // The numbers in the file keep the time at which they were first seen.
                let kept = rig.file.read().unwrap().unwrap();
                assert_eq!(kept.observed_at_ms, NOW);
            }
            let last = 64 * MINUTE;
            for (age, minutes) in [
                (299_999, None),
                (300_000, None),
                (300_001, Some(5)),
                (359_999, Some(5)),
                (360_000, Some(6)),
                (900_000, Some(15)),
                (3_300_000, Some(55)),
                (3_599_999, Some(59)),
            ] {
                rig.at(last + age);
                // However often the file is read, by itself or by the user.
                let polled = rig.poll().await;
                rig.aggregator.query_all(Trigger::Manual).await;
                let seen = rig.view();
                assert_eq!(seen.observed_at_ms, Some(NOW + last), "{age}");
                assert_eq!(polled.observed_at_ms, seen.observed_at_ms);
                assert_eq!(rig.aggregator.shown().2, [minutes, None, None], "{age}");
                let reset = resets[0] * MINUTE <= last + age;
                assert_eq!(seen.five_hour.is_none(), reset, "{age}");
                assert!(seen.weekly.is_some());
                let wanted = match minutes {
                    Some(_) => ServiceStatus::Stale,
                    None => ServiceStatus::Ok,
                };
                assert_eq!(seen.status, wanted, "{age}");
            }
            rig.at(last + 3_600_000);
            let over = rig.poll().await;
            assert_eq!((over.five_hour, over.weekly), (None, None));
            assert_eq!(over.status, ServiceStatus::Idle);
            assert_eq!(rig.aggregator.shown().2, [None; 3]);
            // It is over, which is not the same as never received.
            assert_eq!(over.observed_at_ms, Some(NOW + last));
            // Neither reading again nor starting again brings it back.
            rig.at(last + 3_700_000);
            rig.aggregator.query_all(Trigger::Manual).await;
            assert_eq!(rig.view().weekly, None);
            let again = ClaudeRig::start(&rig.file, &rig.clock);
            again.query_all(Trigger::Scheduled).await;
            let view = &again.snapshot().services[&ServiceId::Claude];
            assert_eq!((view.weekly, view.observed_at_ms), (None, Some(NOW + last)));
            // The same numbers once more, and everything is as before.
            rig.send(last + 3_700_000, 40.0, [270, 2 * 24 * 60]);
            let back = rig.poll().await;
            assert_eq!(back.status, ServiceStatus::Ok);
            assert_eq!(back.weekly.unwrap().used_percent, 40.0);
            assert_eq!(back.sync.phase, SyncPhase::Updated);
        }
    }

    #[tokio::test]
    async fn only_something_received_is_an_update_of_claude() {
        let rig = ClaudeRig::new("news");
        let resets = [30, 2 * 24 * 60];
        assert_eq!(rig.poll().await.sync.phase, SyncPhase::Unchanged);
        rig.at(1000);
        rig.send(900, 10.0, resets);
        assert_eq!(rig.poll().await.sync.phase, SyncPhase::Updated);
        rig.aggregator.query_all(Trigger::Manual).await;
        assert_eq!(rig.view().sync.phase, SyncPhase::Unchanged);
        rig.at(2000);
        rig.send(1900, 10.0, resets);
        assert_eq!(rig.poll().await.sync.phase, SyncPhase::Updated);
        // Something that was sent before that, but arrives only now.
        rig.send(1500, 99.0, resets);
        let kept = rig.view();
        assert_eq!(rig.poll().await, kept);
        // One of the limits resets.
        rig.at(31 * MINUTE);
        let reset = rig.poll().await;
        assert!(reset.five_hour.is_none() && reset.weekly.is_some());
        assert_eq!(reset.sync.phase, SyncPhase::Unchanged);
        assert_eq!(rig.aggregator.shown().2, [Some(30), None, None]);
        // The clock is set back behind the last value, and forward again.
        rig.at(1000);
        assert_eq!(rig.view().observed_at_ms, None, "before the next look");
        let back = rig.poll().await;
        assert_eq!((back.observed_at_ms, back.weekly), (None, None));
        assert_eq!(
            back.window_availability.weekly,
            crate::models::Presence::Present
        );
        assert_eq!(back.sync.phase, SyncPhase::Unchanged);
        rig.at(10 * MINUTE);
        let forward = rig.poll().await;
        assert_eq!(forward.observed_at_ms, Some(NOW + 1900));
        assert_eq!(forward.sync.phase, SyncPhase::Unchanged);
        assert_eq!(forward.status, ServiceStatus::Stale);
        // The app starts again: the value and its time are the same, and nothing is new.
        let again = ClaudeRig::start(&rig.file, &rig.clock);
        again.query_all(Trigger::Scheduled).await;
        let seen = &again.snapshot().services[&ServiceId::Claude];
        assert_eq!(seen.observed_at_ms, Some(NOW + 1900));
        assert_eq!(seen.sync.phase, SyncPhase::Unchanged);
        // Connected in this run, everything in the file is.
        again.apply(Policy {
            revision: 2,
            enabled: [false; 3],
            ..ALL_ON
        });
        again.apply(Policy {
            revision: 3,
            ..ClaudeRig::ON
        });
        again.query_all(Trigger::SettingsChange).await;
        let seen = &again.snapshot().services[&ServiceId::Claude];
        assert_eq!(seen.sync.phase, SyncPhase::Updated);
    }

    /// A time in the future is not shown, but it is known, unlike a file with nothing in it.
    #[tokio::test]
    async fn what_the_clock_has_hidden_is_no_news_once_it_is_seen() {
        let resets = [120, 2 * 24 * 60];
        let hidden = |view: &ServiceView| {
            assert_eq!((view.observed_at_ms, view.five_hour), (None, None));
            assert_eq!(view.sync.phase, SyncPhase::Unchanged);
            assert_eq!(
                view.window_availability.five_hour,
                crate::models::Presence::Present,
                "it is not the first value"
            );
        };
        let shown = |view: &ServiceView, used: f64, at: i64| {
            assert_eq!(view.observed_at_ms, Some(NOW + at));
            assert_eq!(view.five_hour.unwrap().used_percent, used);
        };
        // Received, and then the app starts with a clock that is one minute behind.
        let mut rig = ClaudeRig::new("hidden");
        rig.at(5 * MINUTE);
        rig.send(5 * MINUTE, 40.0, resets);
        rig.at(4 * MINUTE);
        rig.aggregator = ClaudeRig::start(&rig.file, &rig.clock);
        rig.aggregator.query_all(Trigger::Scheduled).await;
        hidden(&rig.view());
        hidden(&rig.poll().await);
        rig.at(5 * MINUTE + 10);
        hidden(&rig.view());
        let seen = rig.poll().await;
        shown(&seen, 40.0, 5 * MINUTE);
        assert_eq!(seen.sync.phase, SyncPhase::Unchanged, "nothing has come");
        // The same while the app runs, before it has seen the value at all.
        rig.at(7 * MINUTE);
        rig.send(7 * MINUTE, 50.0, resets);
        rig.at(6 * MINUTE);
        hidden(&rig.poll().await);
        rig.at(7 * MINUTE + 10);
        let seen = rig.poll().await;
        shown(&seen, 50.0, 7 * MINUTE);
        assert_eq!(seen.sync.phase, SyncPhase::Unchanged);
        // Something that does come is news, also with the clock behind.
        rig.at(6 * MINUTE);
        hidden(&rig.poll().await);
        rig.send(6 * MINUTE, 50.0, resets);
        let seen = rig.poll().await;
        shown(&seen, 50.0, 6 * MINUTE);
        assert_eq!(seen.sync.phase, SyncPhase::Updated);
        // So is the first value after a start with an empty file.
        let empty = ClaudeRig::new("hidden-empty");
        let first = empty.poll().await;
        assert_eq!(first.sync.phase, SyncPhase::Unchanged);
        assert_eq!(
            first.window_availability.five_hour,
            crate::models::Presence::Unknown
        );
        empty.at(1000);
        empty.send(1000, 40.0, resets);
        assert_eq!(empty.poll().await.sync.phase, SyncPhase::Updated);
    }

    /// The app looks every second, for the first time a second after its first query. Whatever the
    /// tray was drawn with then, it must not stay longer than that.
    #[tokio::test]
    async fn a_value_that_gets_old_or_ends_before_the_first_look_is_seen_by_it() {
        let view = SettingsStore::load(None, Ok(RunEntry::Absent)).view();
        for (age, before, after) in [
            (5 * MINUTE - 500, "경고", "마지막 값 · 5분 전"),
            (60 * MINUTE - 500, "마지막 값 · 59분 전", "기본 —"),
        ] {
            let rig = ClaudeRig::new(&format!("first-look-{age}"));
            rig.at(1);
            rig.send(0, 92.0, [120, 2 * 24 * 60]);
            // As after a start of the app, or a new connection.
            rig.at(age);
            rig.aggregator.query_all(Trigger::Scheduled).await;
            let draw =
                |now_ms| picture_and_tooltip_of_all(&rig.aggregator.snapshot(), &view, now_ms);
            let mut tray = draw(NOW + age);
            assert!(tray.1.contains(before), "{}", tray.1);
            let mut watch = ShownWatch::default();
            let mut drawn = 0;
            for second in 1..=29 {
                let at = age + second * 1000;
                rig.at(at);
                if watch.has_changed(rig.aggregator.shown()) {
                    tray = draw(NOW + at);
                    drawn += 1;
                }
                assert!(tray.1.contains(after), "{second} s: {}", tray.1);
                assert_eq!(tray, draw(NOW + at), "{second} s");
            }
            // And not again as long as nothing changes.
            assert_eq!(drawn, 1);
        }
    }

    #[tokio::test]
    async fn the_age_goes_on_after_an_error_and_is_seen_every_minute() {
        let rig = ClaudeRig::new("age-error");
        rig.at(10);
        rig.send(0, 92.0, [200, 2 * 24 * 60]);
        rig.poll().await;
        let path = rig.folder.join(r"tokusa\claude-limits.json");
        std::fs::write(&path, "{").unwrap();
        rig.at(MINUTE);
        let failed = rig.poll().await;
        assert_eq!(failed.error_code, Some("invalidData"));
        assert_eq!(failed.five_hour.unwrap().used_percent, 92.0);
        let mut last = rig.aggregator.shown();
        let updated_at_ms = last.0;
        let mut changes = Vec::new();
        // As the app does, once every second.
        for second in 61..=3600 {
            rig.at(second * 1000);
            let now = rig.aggregator.shown();
            if now != last {
                assert_eq!(now.2[1..], [None; 2]);
                changes.push((second, now.2[0]));
                last = now;
            }
            // The snapshot itself has nothing new to say until the end.
            assert_eq!(now.0 == updated_at_ms, second < 3600, "{second}");
        }
        let mut expected = vec![(301, Some(5))];
        expected.extend((6..60).map(|minute| (minute * 60, Some(minute))));
        expected.push((3600, None));
        assert_eq!(changes, expected);
        let over = rig.view();
        assert_eq!((over.status, over.five_hour), (ServiceStatus::Error, None));
    }

    /// Both limits, observed at `at_ms`, with resets that many minutes after the start.
    fn limits(used: [f64; 2], at_ms: i64, resets: [i64; 2]) -> FakeResult {
        let window = |i: usize| UsageWindow {
            used_percent: used[i],
            reset_at_ms: Some(NOW + resets[i] * MINUTE),
            group: None,
        };
        let windows = [
            (WindowKind::FiveHour, window(0)),
            (WindowKind::Weekly, window(1)),
        ];
        Observation::new(&windows, Some(at_ms), at_ms)
    }

    /// What the tray draws and says of `rig` at this moment.
    fn tray(rig: &Rig) -> (Vec<u8>, String) {
        let view = SettingsStore::load(None, Ok(RunEntry::Absent)).view();
        let now = rig.clock.load(Ordering::SeqCst);
        picture_and_tooltip_of_all(&rig.aggregator.snapshot(), &view, now)
    }

    /// Every service by itself: its minutes, and when the screens are drawn again.
    #[tokio::test]
    async fn each_service_gets_old_by_its_own_time_and_nobody_is_asked() {
        let rig = Rig::new([0, 1, 2].map(|_| Fake::new(limits([92.0, 10.0], NOW, [120, 2880]))));
        rig.aggregator.refresh(Trigger::Manual, ALL_ON).await;
        let mut last = rig.aggregator.shown();
        let mut drawn = tray(&rig);
        let mut changes = Vec::new();
        for (age, claude, others) in [
            (299_999, None, None),
            (300_000, None, None),
            (300_001, Some(5), None),
            (359_999, Some(5), None),
            (360_000, Some(6), None),
            (899_999, Some(14), None),
            (900_000, Some(15), Some(15)),
            (3_599_999, Some(59), Some(59)),
            (3_600_000, None, None),
        ] {
            rig.clock.store(NOW + age, Ordering::SeqCst);
            let now = rig.aggregator.shown();
            assert_eq!(now.2, [claude, others, others], "{age}");
            let next = tray(&rig);
            // The columns change with the state only, and the words with every minute.
            if next.0 != drawn.0 {
                changes.push(age);
                assert_ne!(now, last, "{age}: seen by the check of every second");
            }
            for (i, minutes) in now.2.into_iter().enumerate() {
                let id = ServiceId::ALL[i];
                let is_own =
                    |line: &&str| line.contains(id.name()) || line.contains(id.abbreviation());
                let line = next.1.lines().find(is_own).unwrap();
                let old = minutes.map(|minutes| format!("마지막 값 · {minutes}분 전"));
                assert_eq!(
                    line.matches("마지막 값").count(),
                    old.iter().count(),
                    "{line}"
                );
                assert!(line.contains(&old.unwrap_or_default()), "{line}");
                assert_eq!(line.contains("경고"), minutes.is_none() && age < 3_600_000);
                assert_eq!(line.contains('—'), age == 3_600_000, "{line}");
            }
            (last, drawn) = (now, next);
        }
        assert_eq!(changes, [300_001, 900_000, 3_600_000]);
        // The clock goes back by a minute, and forward again.
        rig.clock.store(NOW + 59 * MINUTE, Ordering::SeqCst);
        assert_eq!(rig.aggregator.shown().2, [Some(59); 3]);
        rig.clock.store(NOW + 60 * MINUTE, Ordering::SeqCst);
        assert_eq!(rig.aggregator.shown().2, [None; 3]);
        assert_eq!(rig.calls(), [1; 3], "nobody was asked for that");
    }

    /// Within one minute only the larger limit resets. Nothing else tells of it: the service has
    /// an error, and the age of the other limit is the same.
    #[tokio::test]
    async fn one_limit_that_resets_is_seen_although_no_age_changes() {
        for (i, id) in ServiceId::ALL.into_iter().enumerate() {
            let rig = Rig::new([0, 1, 2].map(|_| Fake::new(limits([92.0, 10.0], NOW, [20, 2880]))));
            rig.aggregator.refresh(Trigger::Manual, ALL_ON).await;
            for (minutes, error) in [(20, false), (20, true)] {
                if error {
                    rig.clock.store(NOW + 10 * MINUTE, Ordering::SeqCst);
                    rig.fakes[i].set(Err(FetchError::Unavailable));
                    rig.aggregator.query_all(Trigger::Manual).await;
                    assert_eq!(rig.view(id).status, ServiceStatus::Error);
                }
                rig.clock
                    .store(NOW + minutes * MINUTE - 1, Ordering::SeqCst);
                let (before, tray_before) = (rig.aggregator.shown(), tray(&rig));
                rig.clock
                    .store(NOW + minutes * MINUTE + 1, Ordering::SeqCst);
                let (after, tray_after) = (rig.aggregator.shown(), tray(&rig));
                assert_ne!(before, after);
                assert_ne!(tray_before.0, tray_after.0, "the other limit is drawn");
                let view = rig.view(id);
                assert!(view.five_hour.is_none() && view.weekly.is_some());
            }
            // Now the ages are equal, too.
            rig.clock.store(NOW + 20 * MINUTE + 1, Ordering::SeqCst);
            let after = rig.aggregator.shown();
            rig.clock.store(NOW + 20 * MINUTE - 1, Ordering::SeqCst);
            assert_ne!(rig.aggregator.shown().0, after.0);
        }
    }

    #[tokio::test]
    async fn an_error_changes_no_age_and_a_new_value_brings_the_warning_back() {
        let rig = Rig::new([0, 1, 2].map(|_| Fake::new(limits([92.0, 10.0], NOW, [120, 2880]))));
        let fresh = {
            rig.aggregator.refresh(Trigger::Manual, ALL_ON).await;
            tray(&rig)
        };
        assert_eq!(fresh.1.matches("경고").count(), 3, "{}", fresh.1);
        rig.clock.store(NOW + 2 * MINUTE, Ordering::SeqCst);
        for fake in &rig.fakes {
            fake.set(Err(FetchError::Unavailable));
        }
        rig.aggregator.query_all(Trigger::Manual).await;
        assert_eq!(rig.aggregator.shown().2, [None; 3]);
        assert!(tray(&rig).0 == fresh.0, "an error alone changes no color");
        // Once the user can ask again, nothing else happens.
        rig.at(4 * MINUTE);
        let before = rig.aggregator.shown();
        rig.clock.store(NOW + 15 * MINUTE - 1, Ordering::SeqCst);
        assert_eq!(rig.aggregator.shown().2, [Some(14), None, None]);
        assert_eq!(tray(&rig).1.matches("경고").count(), 2);
        rig.clock.store(NOW + 15 * MINUTE, Ordering::SeqCst);
        let after = rig.aggregator.shown();
        assert_eq!(after.2, [Some(15); 3]);
        assert_eq!(before.0, after.0, "only the minutes tell of it");
        let old = tray(&rig);
        assert!(old.0 != fresh.0 && !old.1.contains("경고"), "{}", old.1);
        for fake in &rig.fakes {
            fake.set(limits([92.0, 10.0], NOW + 15 * MINUTE, [120, 2880]));
        }
        rig.aggregator.query_all(Trigger::Manual).await;
        assert_eq!(rig.aggregator.shown().2, [None; 3]);
        assert!(tray(&rig).0 == fresh.0, "red again at once");
    }

    /// As in `what_the_clock_has_hidden…`, for those that are asked.
    #[tokio::test]
    async fn no_service_shows_a_value_from_the_future() {
        let rig = Rig::new([0, 1, 2].map(|_| Fake::new(limits([92.0, 10.0], NOW, [120, 2880]))));
        let before = {
            rig.aggregator.refresh(Trigger::Manual, ALL_ON).await;
            rig.aggregator.snapshot()
        };
        rig.clock.store(NOW - 1, Ordering::SeqCst);
        let snapshot = rig.aggregator.snapshot();
        for id in ServiceId::ALL {
            let view = &snapshot.services[&id];
            let nothing = (None, None, None);
            assert_eq!((view.observed_at_ms, view.five_hour, view.weekly), nothing);
            assert_eq!(view.status, ServiceStatus::Idle);
        }
        assert_eq!(rig.aggregator.shown().2, [None; 3]);
        let (_, tip) = tray(&rig);
        assert_eq!(tip.matches("관측 없음").count(), 3, "{tip}");
        assert!(!tip.contains('%') && !tip.contains("분 전"), "{tip}");
        // Its time comes, and nothing of that is an update.
        rig.clock.store(NOW, Ordering::SeqCst);
        for id in ServiceId::ALL {
            let (seen, known) = (rig.view(id), &before.services[&id]);
            assert_eq!(seen.observed_at_ms, Some(NOW));
            assert_eq!(
                (seen.five_hour, seen.weekly),
                (known.five_hour, known.weekly)
            );
        }
        assert_eq!(rig.calls(), [1; 3]);
    }

    /// The numbers of the screens and the keys sent to them, for a file with both times.
    #[tokio::test]
    async fn only_the_time_of_the_last_input_is_sent() {
        let rig = ClaudeRig::new("sent");
        let resets = [120, 2 * 24 * 60];
        rig.at(1000);
        rig.send(1, 20.0, resets);
        rig.send(3, 20.0, resets);
        rig.send(2, 40.0, resets);
        rig.poll().await;
        let sent = serde_json::to_value(rig.aggregator.snapshot()).unwrap();
        let claude = &sent["services"]["claude"];
        assert_eq!(claude["observedAtMs"], json!(NOW + 3));
        assert_eq!(claude["fiveHour"]["usedPercent"], json!(20.0));
        let mut keys: Vec<_> = claude.as_object().unwrap().keys().collect();
        keys.sort();
        let expected = [
            "errorCode",
            "fiveHour",
            "observedAtMs",
            "status",
            "sync",
            "weekly",
            "windowAvailability",
        ];
        assert_eq!(keys, expected);
        assert!(!sent.to_string().contains("eceived"));
        for (shown, enabled) in [(false, true), (true, false)] {
            rig.aggregator.apply(Policy {
                revision: 2,
                shown: [shown, true, true],
                enabled: [enabled, false, false],
                ..ALL_ON
            });
            let sent = serde_json::to_value(rig.aggregator.snapshot()).unwrap();
            assert_eq!(sent["services"], json!({}));
            assert!(!sent.to_string().contains("observedAtMs"));
            assert_eq!(rig.aggregator.shown().2, [None; 3]);
        }
    }

    #[tokio::test]
    async fn a_poll_that_ends_after_the_disconnection_is_dropped() {
        let claude = Fake::waiting(weekly(10.0, NOW));
        let providers = [
            Provider::Fake(claude.clone()),
            Provider::NotConnected,
            Provider::NotConnected,
        ];
        let aggregator = UsageAggregator::with(providers, || NOW);
        aggregator.apply(ALL_ON);
        let reconnect = async {
            while claude.calls() == 0 {
                tokio::task::yield_now().await;
            }
            aggregator.apply(Policy {
                revision: 2,
                enabled: [false; 3],
                ..ALL_ON
            });
            aggregator.apply(Policy {
                revision: 3,
                ..ALL_ON
            });
            claude.gate.add_permits(1);
        };
        tokio::join!(aggregator.poll_claude(), reconnect);
        let card = &aggregator.snapshot().services[&ServiceId::Claude];
        assert_eq!((card.status, card.weekly), (ServiceStatus::Idle, None));
    }
}
