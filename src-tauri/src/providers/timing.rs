//! When a service may be asked again. All of it is kept in memory only, and none of it is shortened
//! by connecting again or by a change of the settings. The numbers are the choice of tokusa.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use super::{Alarm, Trigger};
use crate::cli_paths::CliLocation;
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

/// Counts milliseconds and is never set.
pub type Counter = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Nothing runs for it yet.
const RESERVED: u8 = 0;
const BEGUN: u8 = 1;
/// What it was allowed for is no longer so, and nothing has run for it. Nothing ever will.
const VOID: u8 = 2;

/// How far a request has come that was allowed. It either begins or becomes void, whichever is first,
/// and nobody ever waits here for anybody else. A process that was made does not run until then.
pub struct Gate(AtomicU8);

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(AtomicU8::new(RESERVED)))
    }

    fn turn(&self, to: u8) -> bool {
        let turned = (self.0).compare_exchange(RESERVED, to, Ordering::SeqCst, Ordering::SeqCst);
        turned.is_ok()
    }

    /// Lets it run, unless it is void. If `go` fails, nothing has run and it has not begun.
    pub fn begin(&self, go: impl FnOnce() -> Result<(), FetchError>) -> Result<(), FetchError> {
        if !self.turn(BEGUN) {
            return Err(FetchError::Disabled);
        }
        let result = go();
        if result.is_err() {
            self.0.store(RESERVED, Ordering::SeqCst);
        }
        result
    }

    /// From now on nothing can begin. False if it has, and then it goes on.
    pub fn void(&self) -> bool {
        self.turn(VOID) || self.is_void()
    }

    pub fn has_begun(&self) -> bool {
        self.0.load(Ordering::SeqCst) == BEGUN
    }

    pub fn is_void(&self) -> bool {
        self.0.load(Ordering::SeqCst) == VOID
    }
}

/// When one CLI has run, by the counter. No connection, no setting and no other source
/// shortens that. It is kept in memory only.
#[derive(Clone, Default)]
pub struct Runs(Arc<Mutex<Ran>>);

#[derive(Clone, Default)]
struct Ran {
    going: bool,
    ended: Option<i64>,
}

impl Runs {
    /// Whether something of a run is still there, also of one that nobody waits for any longer or that
    /// became void after its process was made.
    pub fn is_going(&self) -> bool {
        self.0.lock().unwrap().going
    }

    /// The first moment at which it may run again. None if it never has.
    pub fn next(&self) -> Option<i64> {
        self.0.lock().unwrap().ended.map(|at| at + REST_MS)
    }

    /// `place` is what may be run, and nothing else.
    pub fn begin(&self, counter: Counter, gate: Arc<Gate>, place: Option<CliLocation>) -> Run {
        self.0.lock().unwrap().going = true;
        Run {
            runs: self.clone(),
            counter,
            gate,
            place,
            alarm: None,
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
    /// What the app says it is for, and of which connection. Only for whoever writes that down.
    #[cfg(test)]
    pub basis: Option<(Trigger, u64)>,
}

impl Run {
    pub fn with(mut self, alarm: Alarm) -> Self {
        self.alarm = Some(alarm);
        self
    }

    /// All its processes have ended. If there was an unexpected one, that is known before this run
    /// is over, so that nothing can be allowed in between, whatever has become of the request.
    pub fn end(mut self, error: Option<FetchError>) {
        let is_unexpected = error == Some(FetchError::UnexpectedChild);
        let alarm = self.alarm.take().filter(|_| is_unexpected);
        if let Some(alarm) = &alarm {
            alarm.raise();
        }
        drop(self);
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
        self.gate.begin(|| Ok(())).is_ok()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let has_run = self.gate.has_begun();
        let mut ran = self.runs.0.lock().unwrap();
        ran.going = false;
        if has_run {
            ran.ended = Some((self.counter)());
        }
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
    step: usize,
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
        let step_ms = STEPS_MS[self.step];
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
        let next = |step: Option<usize>| step.map_or(0, |step| (step + 1).min(STEPS_MS.len() - 1));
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
                waits(after, next(step), retry_at_ms)
            }
            // No CLI says whether this was a limit.
            Some(after @ (FetchError::Unavailable | FetchError::Timeout)) if is_cli => {
                let step = match trigger {
                    Trigger::Scheduled => next(step),
                    _ => step.unwrap_or(0),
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
