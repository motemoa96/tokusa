//! When a service may be asked again. All of it is kept in memory only, and none of it is shortened
//! by connecting again or by a change of the settings. The numbers are the choice of tokusa.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{Alarm, Trigger};
use crate::cli_paths::CliLocation;
use crate::diagnostics::Track;
use crate::models::FetchError;

const MINUTE_MS: i64 = 60_000;
/// Between two runs of the same CLI. Claude Code seems to give the same answer again for about a minute.
const REST_MS: i64 = 65_000;
/// For scheduled requests after a failure that could have been a limit: longer after every one.
const STEPS_MS: [i64; 5] = [
    5 * MINUTE_MS,
    10 * MINUTE_MS,
    20 * MINUTE_MS,
    40 * MINUTE_MS,
    60 * MINUTE_MS,
];
/// After a scheduled request that got no answer in time, if nothing had failed before it.
const QUICK_MS: i64 = 90_000;
/// How long the end of a run may take, also if it begins only when its time is over, until the user is
/// told about it.
const LATE_MS: i64 = 3_000;

/// Counts milliseconds and is never set.
pub type Counter = Arc<dyn Fn() -> i64 + Send + Sync>;

/// What a single run measures its own time with. Only tests can set it.
#[derive(Clone, Default)]
pub struct Watch {
    #[cfg(test)]
    pub set: Option<Arc<Mutex<Instant>>>,
}

impl Watch {
    pub fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(set) = &self.set {
            return *set.lock().unwrap();
        }
        Instant::now()
    }
}

/// Nothing runs for it yet.
const RESERVED: u8 = 0;
const BEGUN: u8 = 1;
/// What it was allowed for is no longer so, and nothing has run for it. Nothing ever will.
const VOID: u8 = 2;

/// How far a request has come that was allowed. It either begins or becomes void, whichever is first,
/// and nobody ever waits here for anybody else. A process that was made does not run until then.
pub struct Gate {
    stage: AtomicU8,
    /// From when on, by the counter, it is late if something of it is still there.
    late_from: AtomicI64,
    /// Kept apart, as whoever waits for the request has to know that also when the run is over.
    is_late: Arc<AtomicBool>,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            stage: AtomicU8::new(RESERVED),
            late_from: AtomicI64::new(i64::MAX),
            is_late: Arc::default(),
        })
    }

    /// The earliest of these counts, so whoever is first to know that its end has begun may say so.
    fn ends_by(&self, count: i64) {
        self.late_from.fetch_min(count, Ordering::SeqCst);
    }

    /// Whether that was seen by whoever looks every second.
    pub fn is_late(&self) -> bool {
        self.is_late.load(Ordering::SeqCst)
    }

    /// The same for later. Once it is true, it stays so. It keeps nothing of the run.
    pub fn late(&self) -> Arc<AtomicBool> {
        self.is_late.clone()
    }

    fn turn(&self, to: u8) -> bool {
        let turned =
            (self.stage).compare_exchange(RESERVED, to, Ordering::SeqCst, Ordering::SeqCst);
        turned.is_ok()
    }

    /// Lets it run, unless it is void. If `go` fails, nothing has run and it has not begun.
    pub fn begin(&self, go: impl FnOnce() -> Result<(), FetchError>) -> Result<(), FetchError> {
        if !self.turn(BEGUN) {
            return Err(FetchError::Disabled);
        }
        let result = go();
        if result.is_err() {
            self.stage.store(RESERVED, Ordering::SeqCst);
        }
        result
    }

    /// From now on nothing can begin. False if it has, and then it goes on.
    pub fn void(&self) -> bool {
        self.turn(VOID) || self.is_void()
    }

    pub fn has_begun(&self) -> bool {
        self.stage.load(Ordering::SeqCst) == BEGUN
    }

    pub fn is_void(&self) -> bool {
        self.stage.load(Ordering::SeqCst) == VOID
    }
}

/// When one CLI has run, by the counter. No connection, no setting and no other source
/// shortens that. It is kept in memory only.
#[derive(Clone, Default)]
pub struct Runs(Arc<Mutex<Ran>>);

#[derive(Clone, Default)]
struct Ran {
    going: Option<Arc<Gate>>,
    track: Option<Arc<Track>>,
    ended: Option<i64>,
}

impl Runs {
    /// Whether something of a run is still there, also of one that nobody waits for any longer or that
    /// became void after its process was made.
    pub fn is_going(&self) -> bool {
        self.0.lock().unwrap().going.is_some()
    }

    /// Whether that has been there for too long. Nothing else runs until it is gone, however long.
    pub fn is_late(&self) -> bool {
        let ran = self.0.lock().unwrap();
        ran.going.as_ref().is_some_and(|gate| gate.is_late())
    }

    /// Looks whether it takes too long by now. If that is new, returns how far it has come.
    pub fn look(&self, count: i64) -> Option<Arc<Track>> {
        let ran = self.0.lock().unwrap();
        let gate = ran.going.as_ref()?;
        let is_late = count >= gate.late_from.load(Ordering::SeqCst);
        let was_late = gate.is_late.fetch_or(is_late, Ordering::SeqCst);
        ran.track.clone().filter(|_| is_late && !was_late)
    }

    /// By when what is there should have ended, as far as anybody has said.
    #[cfg(test)]
    pub fn ends_by(&self) -> Option<i64> {
        let ran = self.0.lock().unwrap();
        let gate = ran.going.as_ref();
        gate.map(|gate| gate.late_from.load(Ordering::SeqCst))
    }

    /// The first moment at which it may run again. None if it never has.
    pub fn next(&self) -> Option<i64> {
        self.0.lock().unwrap().ended.map(|at| at + REST_MS)
    }

    /// `place` is what may be run, and nothing else.
    pub fn begin(&self, counter: Counter, gate: Arc<Gate>, place: Option<CliLocation>) -> Run {
        self.0.lock().unwrap().going = Some(gate.clone());
        Run {
            runs: self.clone(),
            counter,
            gate,
            place,
            alarm: None,
            track: None,
            #[cfg(test)]
            basis: None,
        }
    }
}

/// One run, from the decision to make it until all its processes have ended.
pub struct Run {
    runs: Runs,
    counter: Counter,
    gate: Arc<Gate>,
    place: Option<CliLocation>,
    alarm: Option<Alarm>,
    track: Option<Arc<Track>>,
    /// What the app says it is for, and of which connection. Only for whoever writes that down.
    #[cfg(test)]
    pub basis: Option<(Trigger, u64)>,
}

impl Run {
    pub fn with(mut self, alarm: Alarm, track: Track) -> Self {
        let track = Some(Arc::new(track));
        self.runs.0.lock().unwrap().track = track.clone();
        (self.alarm, self.track) = (Some(alarm), track);
        self
    }

    /// Notes for the log how far it has come.
    pub fn note(&self, what: fn(&Track)) {
        self.track.iter().for_each(|track| what(track));
    }

    /// It is handed over now and has so long for everything but its end.
    pub fn lasts(&self, limit: Duration) {
        self.note(Track::begins);
        let limit_ms = limit.as_millis() as i64;
        self.gate.ends_by((self.counter)() + limit_ms + LATE_MS);
    }

    pub fn ending(&self) -> Ending {
        Ending {
            gate: self.gate.clone(),
            counter: self.counter.clone(),
            track: self.track.clone(),
        }
    }

    /// There is an unexpected program. What that means does not wait until it is gone.
    pub fn warn(&self) {
        self.note(Track::warns);
        if let Some(alarm) = &self.alarm {
            alarm.raise();
        }
    }

    /// All its processes have ended. If there was an unexpected one, that is known before this run
    /// is over, so that nothing can be allowed in between, whatever has become of the request.
    pub fn end(mut self, error: Option<FetchError>) {
        let is_unexpected = error == Some(FetchError::UnexpectedChild);
        let alarm = self.alarm.take();
        let failure = error.filter(|_| is_unexpected || !self.gate.is_void());
        let failure = failure.filter(|_| alarm.as_ref().is_some_and(Alarm::is_current));
        let track = self.track.clone();
        let failure = track.as_ref().zip(failure);
        let failure = failure.and_then(|(track, error)| Some((track, track.failure(error)?)));
        let alarm = alarm.filter(|_| is_unexpected);
        if let Some(alarm) = &alarm {
            alarm.finish();
        }
        drop(self);
        // Nothing waits for this any more.
        if let Some((track, failure)) = failure {
            failure.record(track);
        }
        if let Some(alarm) = alarm {
            alarm.show();
        }
    }

    #[cfg(test)]
    pub fn because(mut self, trigger: Trigger, generation: u64) -> Self {
        self.basis = Some((trigger, generation));
        self
    }

    pub fn gate(&self) -> &Arc<Gate> {
        &self.gate
    }

    /// Whether this is still where the program was when it was allowed. If not, it never runs.
    pub fn is_for(&self, place: &CliLocation) -> bool {
        let moved = self.place.as_ref() != Some(place);
        !(moved && self.gate.void())
    }

    #[cfg(test)]
    pub fn is_wanted(&self) -> bool {
        !self.gate.is_void()
    }

    /// For what runs no program. Without this, nothing has run and nobody has to wait afterwards.
    #[cfg(test)]
    pub fn start(&self) -> bool {
        let has_begun = self.gate.begin(|| Ok(())).is_ok();
        self.note(if has_begun { Track::runs } else { |_| {} });
        has_begun
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let has_run = self.gate.has_begun();
        let mut ran = self.runs.0.lock().unwrap();
        (ran.going, ran.track) = (None, None);
        if has_run {
            ran.ended = Some((self.counter)());
        }
    }
}

/// Whoever begins to end a run says so with this, also if it is not the first to do that.
#[derive(Clone)]
pub struct Ending {
    gate: Arc<Gate>,
    counter: Counter,
    track: Option<Arc<Track>>,
}

impl Ending {
    pub fn begins(&self) {
        self.gate.ends_by((self.counter)() + LATE_MS);
        self.is_all_there_is();
    }

    /// Notes for the log that nothing but the end is waited for.
    pub fn is_all_there_is(&self) {
        self.track.iter().for_each(|track| track.ends());
    }
}

/// A moment to wait for.
#[derive(Debug, Clone, Copy)]
pub enum Moment {
    /// By the clock, as a service has named it.
    Clock(i64),
    /// By the counter, so that setting the clock makes no wait shorter or longer.
    Count(i64),
}

/// The clock and the counter at the same moment.
pub struct Now {
    pub ms: i64,
    pub count: i64,
    /// How far the clock is ahead of the counter. Changes only if the clock was set.
    pub ahead: i64,
}

impl Moment {
    /// 0 or less if it has come.
    pub fn left(self, now: &Now) -> i64 {
        match self {
            Self::Clock(ms) => ms - now.ms,
            Self::Count(count) => count - now.count,
        }
    }

    /// As a time for the eyes only, and never one that has come while the moment has not.
    pub fn shown(self, now: &Now) -> i64 {
        let ms = match self {
            Self::Clock(ms) => ms,
            Self::Count(count) => count + now.ahead,
        };
        if self.left(now) > 0 {
            ms.max(now.ms + 1)
        } else {
            ms
        }
    }

    pub fn later(self, other: Option<Self>, now: &Now) -> Self {
        match other {
            Some(other) if other.left(now) > self.left(now) => other,
            _ => self,
        }
    }
}

/// What the last answer means for the next request.
#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    wait: Option<Wait>,
}

#[derive(Debug, Clone, Copy)]
struct Wait {
    after: FetchError,
    /// None for the one short wait before the steps, whatever the interval is.
    step: Option<usize>,
    done_ms: i64,
    /// The same by the counter.
    done: i64,
    /// Until when a service has asked to be left alone, if it has said so.
    named_ms: Option<i64>,
}

impl Wait {
    /// For scheduled requests, and after a limit also for the user. Always counted anew, so that it
    /// makes no difference what has happened to the settings since.
    fn ends(&self, interval_ms: i64) -> Moment {
        let step_ms = match self.step {
            Some(step) => STEPS_MS[step],
            None => return Moment::Count(self.done + QUICK_MS),
        };
        match self.named_ms {
            Some(ms) => Moment::Clock(ms),
            None if is_limit(self.after) => Moment::Count(self.done + step_ms),
            None => Moment::Count(self.done + step_ms.max(interval_ms)),
        }
    }
}

fn is_limit(error: FetchError) -> bool {
    matches!(error, FetchError::Limited { .. })
}

impl Timing {
    /// `trigger` is what the request was really started for.
    pub fn finish(&mut self, error: Option<FetchError>, is_cli: bool, trigger: Trigger, now: &Now) {
        let same = |wait: &Wait| error.is_some_and(|error| is_limit(error) == is_limit(wait.after));
        let step = self.wait.filter(same).map(|wait| wait.step);
        let next = |step: Option<Option<usize>>| match step.flatten() {
            Some(step) => (step + 1).min(STEPS_MS.len() - 1),
            None => 0,
        };
        let waits = |after, step, named_ms| {
            Some(Wait {
                after,
                step,
                done_ms: now.ms,
                done: now.count,
                named_ms,
            })
        };
        self.wait = match error {
            Some(after @ FetchError::Limited { retry_at_ms }) => {
                waits(after, Some(next(step)), retry_at_ms)
            }
            // No CLI says whether this was a limit.
            Some(after @ (FetchError::Unavailable | FetchError::Timeout)) if is_cli => {
                let is_scheduled = trigger == Trigger::Scheduled;
                let step = match step {
                    None if is_scheduled && after == FetchError::Timeout => None,
                    _ if is_scheduled => Some(next(step)),
                    _ => Some(step.flatten().unwrap_or(0)),
                };
                waits(after, step, None)
            }
            _ => None,
        };
    }

    /// Until when the schedule waits after a failure, with the interval that is chosen now.
    pub fn ends(&self, interval_ms: i64) -> Option<Moment> {
        self.wait.map(|wait| wait.ends(interval_ms))
    }

    /// The same if it was a failure that says nothing about a limit. Then nothing else counts for the
    /// schedule, also not the interval by itself.
    pub fn failure_ends(&self, interval_ms: i64) -> Option<Moment> {
        let failure = self.wait.filter(|wait| !is_limit(wait.after));
        failure.map(|wait| wait.ends(interval_ms))
    }

    /// Until when nobody can ask, not even the user.
    pub fn limit_ends(&self) -> Option<Moment> {
        let limit = self.wait.filter(|wait| is_limit(wait.after));
        // The interval has no part in a limit.
        limit.map(|wait| wait.ends(0))
    }

    /// The failure that still has to be waited for, and when it was.
    pub fn waits_for(&self, interval_ms: i64, now: &Now) -> Option<(FetchError, i64)> {
        let wait = self.wait?;
        if wait.ends(interval_ms).left(now) <= 0 {
            return None;
        }
        Some((wait.after, wait.done_ms.min(now.ms)))
    }
}
