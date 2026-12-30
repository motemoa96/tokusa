//! The settings, the usage and the chosen CLIs, kept in step with each other.
//! Every change of the settings goes through `Core::change`, and so does every occasion on which
//! the file may be read again. What is no longer allowed is cancelled and hidden before anybody
//! can read the new settings.
//!
//! Three rules live here and nowhere else. What the user has ended stays ended until the user
//! connects it anew, whatever happens to the file (`Connections`). Nobody can ask anything
//! without a permit, and permits come only from `Core`: from `prepare_query`, and with the very
//! change by which the user has connected a service. A permit is no promise to look again later: its
//! service counts as being asked from the moment it was given out. And a new connection of Claude
//! always begins with an empty file, because it is a new connection, not because of a time.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::{json, Value};

use tokusa_lib::claude_limits::LimitsFile;
use tokusa_lib::settings_file::{ClaudeSource, CliSetup, EnabledServices, StoredSettings};

use crate::cli_paths::{CliKind, CliPathsError, Damaged};
use crate::models::{BarPosition, FetchError, ServiceId, Settings, SettingsView, UsageSnapshot};
use crate::providers::{
    ChoiceResult, ConnectError, Outcomes, Places, Reserved, Trigger, UsageAggregator,
};
use crate::settings::{SettingsError, SettingsStore};
use crate::win32::RunEntry;

/// One entry for every service, in the order of `ServiceId::ALL`.
pub type ServiceSet = [bool; 3];
pub const NO_SERVICE: ServiceSet = [false; 3];
pub const ALL_SERVICES: ServiceSet = [true; 3];
pub const CLAUDE_ONLY: ServiceSet = [true, false, false];

fn only(id: ServiceId) -> ServiceSet {
    ServiceId::ALL.map(|other| other == id)
}

/// What became of the connection of one service in this run. Only told by what the user does and
/// by what usable settings say, never by comparing what is shown with what is on disk.
#[derive(Default)]
struct Connection {
    /// None until usable settings were read once.
    on: Option<bool>,
    /// It was on in this run and was ended. Saving that does not change it: only a new connection
    /// that the user has completed does.
    ended: bool,
    /// Ended, but the last usable settings did not say that it is off.
    unsaved: bool,
    /// While damaged settings were replaced, tokusa itself has saved this CLI as on and waiting
    /// at this step. That is no unsaved end, and no permission to run anything either.
    recovery: Option<CliSetup>,
    /// Connected by another program.
    joined: bool,
    /// Grows with every end and every new connection.
    turn: u64,
}

#[derive(Default)]
pub struct Connections {
    all: [Connection; 3],
    /// What usable settings said last about where the numbers of Claude come from.
    source: Option<ClaudeSource>,
}

impl Connections {
    /// What usable settings say now. Everything else that a file can be tells nothing.
    pub fn read(&mut self, saved: &StoredSettings) {
        let on = saved.settings.enabled_services.flags();
        let source = saved.settings.claude_source;
        if self.source.replace(source).is_some_and(|old| old != source) {
            // Nothing of the old source counts any more. If tokusa itself has done this, Claude
            // was off already. Otherwise it is now, until the user connects it.
            let claude = &mut self.all[ServiceId::Claude as usize];
            (claude.recovery, claude.turn) = (None, claude.turn + 1);
            claude.ended |= claude.on == Some(true) || on[ServiceId::Claude as usize];
        }
        for id in ServiceId::ALL {
            let (this, on) = (&mut self.all[id as usize], on[id as usize]);
            let step = saved.cli_setup.get(id.kind());
            if this.recovery.is_some() && !(on && step == this.recovery) {
                // Not what tokusa has saved. It does not count again if the same step comes back.
                (this.recovery, this.turn) = (None, this.turn + 1);
            }
            if this.recovery.is_some() {
                (this.on, this.unsaved) = (Some(true), false);
            } else if this.ended {
                (this.on, this.unsaved) = (Some(false), on);
            } else if this.on == Some(true) && !on {
                // Ended by another program, which counts just the same.
                (this.on, this.ended) = (Some(false), true);
                this.turn += 1;
            } else {
                this.joined |= this.on == Some(false) && on;
                this.on = Some(on);
            }
        }
    }

    /// At once, whether or not it can be saved.
    pub fn end(&mut self, id: ServiceId) {
        let turn = self.all[id as usize].turn + 1;
        self.all[id as usize] = Connection {
            on: Some(false),
            ended: true,
            unsaved: true,
            turn,
            ..Connection::default()
        };
    }

    /// The user has connected it anew, and everything that takes is saved.
    pub fn confirm(&mut self, id: ServiceId) {
        let turn = self.all[id as usize].turn + 1;
        self.all[id as usize] = Connection {
            on: Some(true),
            turn,
            ..Connection::default()
        };
    }

    /// Damaged settings were replaced, and this is the first step of the new connection.
    pub fn recover(&mut self, id: ServiceId, step: CliSetup) {
        self.end(id);
        self.all[id as usize].recovery = Some(step);
    }

    /// tokusa has saved the next step. After a restart there is nothing to remember.
    pub fn next_step(&mut self, id: ServiceId, step: CliSetup) {
        let recovery = &mut self.all[id as usize].recovery;
        *recovery = recovery.and(Some(step));
    }

    pub fn enabled(&self) -> EnabledServices {
        let mut enabled = EnabledServices::default();
        for (i, this) in self.all.iter().enumerate() {
            enabled.set(i, this.on == Some(true));
        }
        enabled
    }

    /// Ended, but still on after a restart.
    pub fn unsaved(&self) -> ServiceSet {
        self.all.each_ref().map(|this| this.unsaved)
    }

    fn turn(&self, id: ServiceId) -> u64 {
        self.all[id as usize].turn
    }

    /// What was connected by another program since the last call.
    fn take_joined(&mut self) -> ServiceSet {
        self.all
            .each_mut()
            .map(|this| std::mem::take(&mut this.joined))
    }
}

/// Lets one service be asked once, as it was connected when this was given out. It can neither
/// be made elsewhere nor be used twice.
pub struct QueryPermit(Reserved);

impl QueryPermit {
    pub fn redeem(self) -> Reserved {
        self.0
    }

    pub fn reserved(&self) -> &Reserved {
        &self.0
    }

    #[cfg(test)]
    pub fn for_test(reserved: Reserved) -> Self {
        Self(reserved)
    }

    #[cfg(test)]
    pub fn id(&self) -> ServiceId {
        self.0.id()
    }
}

/// What `Core::prepare_query` has decided.
#[must_use]
pub struct QueryPlan {
    pub change: Change,
    /// Somebody could notice a difference.
    pub noticed: bool,
    /// To be used at once: these services count as being asked already.
    pub permits: Vec<QueryPermit>,
}

pub struct Core {
    /// Held while a change is applied and while the state is read, so that settings and usage
    /// always belong to the same moment. Locked before anything in the aggregator.
    store: Mutex<SettingsStore>,
    pub aggregator: UsageAggregator,
    pub places: Arc<Places>,
    claude: LimitsFile,
}

/// To be shown by the caller: windows, tray and webviews do not notice by themselves.
#[must_use]
pub struct Change {
    pub before: Settings,
    pub after: Settings,
    /// Meant to be connected, but there is nothing to run.
    pub refused: Vec<(CliKind, FetchError)>,
    /// For what the user has connected with this change, to be used at once. If that service could not
    /// be asked at that moment, nothing is left of it for later.
    pub permits: Vec<QueryPermit>,
}

impl Change {
    /// Whose automatic refresh was turned on. That asks once, as soon as it may.
    pub fn begins(&self) -> ServiceSet {
        let on = |settings: &Settings, id: ServiceId| settings.auto_refresh.get(id.kind());
        ServiceId::ALL.map(|id| on(&self.after, id) && !on(&self.before, id))
    }
}

/// What a connection may have to ask or show. Nothing is locked meanwhile.
pub trait Dialogs {
    /// The saved locations of all CLIs are damaged and would be replaced as a whole.
    fn agrees_to_replace(&self) -> bool;
    /// `searched` if nothing usable was found before.
    fn pick(&self, kind: CliKind, searched: bool) -> Option<PathBuf>;
    fn show(&self, change: Change);
}

impl Core {
    pub fn new(
        store: SettingsStore,
        aggregator: UsageAggregator,
        places: Arc<Places>,
        claude: LimitsFile,
    ) -> Self {
        Self {
            store: Mutex::new(store),
            aggregator,
            places,
            claude,
        }
    }

    pub fn settings(&self) -> Settings {
        self.store.lock().unwrap().get()
    }

    pub fn state(&self) -> (UsageSnapshot, SettingsView) {
        let store = self.store.lock().unwrap();
        (self.aggregator.snapshot(), store.view())
    }

    /// The user changed settings.
    pub fn update(
        &self,
        patch: &Value,
        set_run: impl FnMut(bool) -> Result<(), SettingsError>,
        read_run: impl Fn() -> Result<RunEntry, SettingsError>,
    ) -> Change {
        self.apply(patch, None, set_run, read_run, None)
    }

    /// Whether a connection could be saved at all. Looked at before the user is asked anything.
    /// Returns the turn of the service as well. If that has changed when the user is done, somebody
    /// else has ended or connected it, and this connection comes to nothing.
    fn can_connect(&self, id: ServiceId) -> (bool, u64, Change) {
        let (mut ready, mut turn) = (false, 0);
        let skip = only(id);
        let change = self.change(Trigger::SettingsChange, skip, skip, |store| {
            store.look_anew();
            ready = store.is_ready();
            turn = store.connections().turn(id);
            Edit::default()
        });
        (ready, turn, change)
    }

    /// The user connects one service. `agreed` is the damaged file of locations that the user
    /// lets this replace.
    fn connect(
        &self,
        id: ServiceId,
        agreed: Option<&Damaged>,
        turn: u64,
        read_run: impl Fn() -> Result<RunEntry, SettingsError>,
    ) -> (ChoiceResult, Change) {
        let asked = Some((id, turn));
        let change = self.apply(&connection(id), agreed, no_startup_change, read_run, asked);
        let result = match change.refused.first() {
            Some(&(_, error)) => ChoiceResult::failed(error),
            None if change.after.enabled_services.flags()[id as usize] => ChoiceResult::connected(),
            None => ChoiceResult::default(),
        };
        (result, change)
    }

    /// The user settled what the startup entry of another copy of tokusa should be.
    pub fn note_run(
        &self,
        changed: Result<(), SettingsError>,
        read_run: impl Fn() -> Result<RunEntry, SettingsError>,
    ) -> Change {
        self.change(Trigger::SettingsChange, NO_SERVICE, NO_SERVICE, |store| {
            store.note_run(changed, read_run());
            Edit::default()
        })
    }

    /// `asked` is set if the user is being asked about one connection, with its turn. Then its end
    /// is left unsaved until that has come to an end.
    fn apply(
        &self,
        patch: &Value,
        agreed: Option<&Damaged>,
        set_run: impl FnMut(bool) -> Result<(), SettingsError>,
        read_run: impl Fn() -> Result<RunEntry, SettingsError>,
        asked: Option<(ServiceId, u64)>,
    ) -> Change {
        let connecting = ServiceId::ALL.map(|id| connects(patch, id));
        let later = asked.map_or(NO_SERVICE, |(id, _)| only(id));
        self.change(Trigger::SettingsChange, connecting, later, |store| {
            store.look_anew();
            let mut edit = Edit::default();
            if asked.is_some_and(|(id, turn)| store.connections().turn(id) != turn) {
                return edit;
            }
            let mut patch = patch.clone();
            if changes_source(store, &patch) {
                // Nothing is prepared for a connection that this does not make.
                switch_off(&mut patch, ServiceId::Claude);
            }
            let asks = |id: ServiceId| connects(&patch, id);
            let claude = ServiceId::Claude;
            if asked.is_some_and(|(id, _)| id == claude) && is_on(store, claude) {
                // It was shown as off only because the settings could not be read. The user has
                // connected it now, so that it begins anew like after any other end.
                store.end(claude);
                self.apply_policy(store);
            }
            if store.is_corrupt() {
                // Replacing damaged settings saves the connections and does nothing else. That of
                // Claude is only complete once its file has begun anew.
                let status_line = asks(claude) && !store.has_cli(claude);
                store.update(&patch, set_run, read_run);
                if status_line {
                    edit.new_claude = store.is_ready()
                        && self.begin_claude()
                        && store.connect_claude_after_recovery();
                    store.failed |= !edit.new_claude;
                }
                return edit;
            }
            let mut unsaved = false;
            for id in ServiceId::ALL {
                if !connects(&patch, id) || is_on(store, id) {
                    continue;
                }
                // First everything a connection needs, then the connection itself. What is left
                // of an earlier one is never used.
                let begins = store.is_ready()
                    && match store.has_cli(id).then_some(id.kind()) {
                        None => {
                            edit.new_claude = self.begin_claude();
                            edit.new_claude
                        }
                        Some(kind) => match self.places.connect(kind, agreed) {
                            Ok(()) => {
                                store.cli_choice_remains[kind as usize] = false;
                                true
                            }
                            Err(ConnectError::NotSaved) => false,
                            Err(ConnectError::NotFound(error)) => {
                                edit.refused.push((kind, error));
                                switch_off(&mut patch, id);
                                continue;
                            }
                        },
                    };
                if !begins {
                    unsaved = true;
                    switch_off(&mut patch, id);
                }
            }
            let before = store.get().enabled_services.flags();
            let after = store
                .update(&patch, set_run, read_run)
                .enabled_services
                .flags();
            store.failed |= unsaved;
            edit.connects = before.iter().zip(after).any(|(before, now)| now && !before);
            edit.connected = ServiceId::ALL.map(|id| {
                let i = id as usize;
                connects(&patch, id) && after[i] && !before[i]
            });
            edit
        })
    }

    /// The user moved the bar. If that cannot be saved, the previous position stays.
    pub fn move_bar(
        &self,
        position: BarPosition,
        read_run: impl Fn() -> Result<RunEntry, SettingsError>,
    ) -> Change {
        self.change(Trigger::SettingsChange, NO_SERVICE, NO_SERVICE, |store| {
            store.set_bar_position(position, read_run);
            Edit::default()
        })
    }

    /// The only way to a query, whatever the reason for it. First the settings are read, then
    /// whatever was ended without being saved is saved, also for services nobody wants to ask,
    /// and only then it is decided who of the `targets` may be asked. A manual one may resume
    /// queries after a damaged file, and look once for a CLI that was connected while the file
    /// was replaced.
    pub fn prepare_query(&self, trigger: Trigger, targets: ServiceSet) -> QueryPlan {
        let mut store = self.store.lock().unwrap();
        let before = (store.view(), self.aggregator.obstacles());
        let nothing = |_: &mut SettingsStore| Edit::default();
        let change = self.change_locked(&mut store, trigger, NO_SERVICE, NO_SERVICE, nothing);
        QueryPlan {
            change,
            noticed: (store.view(), self.aggregator.obstacles()) != before,
            permits: self.permits(trigger, targets),
        }
    }

    /// For those of the `targets` that are asked at this moment. Only while the store is locked.
    fn permits(&self, trigger: Trigger, targets: ServiceSet) -> Vec<QueryPermit> {
        let reserved = self.aggregator.reserve(trigger, targets).into_iter();
        reserved.map(QueryPermit).collect()
    }

    /// The user picked the program of a CLI. For a service that is off, or whose location is not
    /// settled yet, this is what connects it: check, save, connect. Only the first is a new
    /// connection that asks at once.
    fn choose(
        &self,
        kind: CliKind,
        picked: PathBuf,
        agreed: Option<&Damaged>,
        turn: u64,
        read_run: impl Fn() -> Result<RunEntry, SettingsError>,
    ) -> (ChoiceResult, Change) {
        let mut result = ChoiceResult::default();
        let id = ServiceId::from(kind);
        let change = self.change(Trigger::SettingsChange, only(id), NO_SERVICE, |store| {
            let mut edit = Edit::default();
            store.look_anew();
            if !store.is_ready() || store.connections().turn(id) != turn || !store.has_cli(id) {
                return edit;
            }
            let withdraw = || self.aggregator.withdraw(id);
            let chosen = self.places.choose(kind, &picked, agreed, withdraw);
            let waited = store.cli_setup(kind).is_some();
            if !chosen.is_ok() {
                if waited && chosen == ChoiceResult::unsaved() {
                    give_up(store, id);
                }
                result = chosen;
                return edit;
            }
            store.cli_choice_remains[kind as usize] = false;
            if !is_on(store, id) {
                store.update(&connection(id), no_startup_change, read_run);
                edit.connects = is_on(store, id);
                edit.connected[id as usize] = edit.connects;
            } else if waited {
                edit.connects = store.settle_cli(kind);
                if store.cli_setup(kind).is_some() {
                    give_up(store, id);
                }
            }
            if is_on(store, id) && store.cli_setup(kind).is_none() {
                result = chosen;
            }
            edit
        });
        (result, change)
    }

    /// The user does not want to choose a location for a CLI that waits for one.
    fn stop_waiting(&self, kind: CliKind, turn: u64) -> Change {
        let id = ServiceId::from(kind);
        self.change(Trigger::SettingsChange, NO_SERVICE, NO_SERVICE, |store| {
            if store.cli_setup(kind).is_some() && store.connections().turn(id) == turn {
                store.end(id);
            }
            Edit::default()
        })
    }

    /// Looks again for the CLI of a connected service. The present choice is kept if that fails.
    pub fn reset(
        &self,
        kind: CliKind,
        agreed: Option<&Damaged>,
    ) -> (Result<ChoiceResult, ConnectError>, Change) {
        let mut result = Err(ConnectError::NotSaved);
        let change = self.change(Trigger::SettingsChange, NO_SERVICE, NO_SERVICE, |store| {
            store.look_anew();
            if store.is_ready() && store.get().uses_cli(kind) && store.cli_setup(kind).is_none() {
                let withdraw = || self.aggregator.withdraw(kind.into());
                result = self.places.reset(kind, agreed, withdraw);
            }
            Edit::default()
        });
        (result, change)
    }

    /// Everything that a click on "connect" leads to. `pick` is set if the user wants to point at
    /// the program instead of having it searched for.
    pub fn connect_asking(
        &self,
        id: ServiceId,
        pick: bool,
        user: &impl Dialogs,
        read_run: impl Fn() -> Result<RunEntry, SettingsError> + Copy,
    ) -> ChoiceResult {
        let (ready, turn, change) = self.can_connect(id);
        user.show(change);
        let has_cli = self.store.lock().unwrap().has_cli(id);
        let kind = (ready && has_cli).then_some(id.kind());
        let result = match kind {
            Some(kind) => self.connect_cli_asking(kind, pick, turn, user, read_run),
            None => {
                // Nothing is searched for or asked. This connects the status line, replaces damaged
                // settings, or tells that nothing can be saved.
                let (result, change) = self.connect(id, None, turn, read_run);
                user.show(change);
                result
            }
        };
        if !result.is_ok() {
            // Cancelled, or it did not work: an end that was left unsaved for this is saved now.
            let change = self.change(Trigger::SettingsChange, NO_SERVICE, NO_SERVICE, |_| {
                Edit::default()
            });
            user.show(change);
        }
        self.tell_version(id.kind(), result)
    }

    /// Adds what is worth knowing about the program that is used from now on.
    fn tell_version(&self, kind: CliKind, result: ChoiceResult) -> ChoiceResult {
        let used = kind == CliKind::Claude && result.is_ok() && self.settings().uses_cli(kind);
        match used && self.places.has_newer_claude() {
            true => result.with_newer_version(),
            false => result,
        }
    }

    fn connect_cli_asking(
        &self,
        kind: CliKind,
        pick: bool,
        turn: u64,
        user: &impl Dialogs,
        read_run: impl Fn() -> Result<RunEntry, SettingsError> + Copy,
    ) -> ChoiceResult {
        let agreed = self.places.damaged();
        if agreed.is_some() && !user.agrees_to_replace() {
            return ChoiceResult::default();
        }
        let agreed = agreed.as_ref();
        let mut searched = ChoiceResult::default();
        if !pick {
            let (result, change) = self.connect(kind.into(), agreed, turn, read_run);
            let missing = !change.refused.is_empty();
            user.show(change);
            if !missing {
                return result;
            }
            searched = result;
        }
        let Some(picked) = user.pick(kind, !pick) else {
            return searched;
        };
        let (result, change) = self.choose(kind, picked, agreed, turn, read_run);
        user.show(change);
        result
    }

    /// The user wants another location for a connected CLI, or has to choose one after damaged
    /// settings. The present one stays until a new one is saved. One that was still waiting for a
    /// location is off again if the user cancels.
    pub fn relocate_asking(
        &self,
        kind: CliKind,
        pick: bool,
        user: &impl Dialogs,
        read_run: impl Fn() -> Result<RunEntry, SettingsError> + Copy,
    ) -> ChoiceResult {
        self.tell_version(kind, self.relocate(kind, pick, user, read_run))
    }

    fn relocate(
        &self,
        kind: CliKind,
        pick: bool,
        user: &impl Dialogs,
        read_run: impl Fn() -> Result<RunEntry, SettingsError> + Copy,
    ) -> ChoiceResult {
        let (ready, turn, change) = self.can_connect(kind.into());
        let on = change.after.uses_cli(kind);
        user.show(change);
        if !ready || !on {
            return ChoiceResult::default();
        }
        let agreed = self.places.damaged();
        if agreed.is_some() && !user.agrees_to_replace() {
            user.show(self.stop_waiting(kind, turn));
            return ChoiceResult::default();
        }
        let agreed = agreed.as_ref();
        let pick = pick || self.store.lock().unwrap().cli_setup(kind).is_some();
        let mut searched = ChoiceResult::default();
        if !pick {
            let (result, change) = self.reset(kind, agreed);
            user.show(change);
            searched = match result {
                Ok(result) => return result,
                Err(ConnectError::NotSaved) => return ChoiceResult::unsaved(),
                Err(ConnectError::NotFound(error)) => ChoiceResult::failed(error),
            };
        }
        let Some(picked) = user.pick(kind, !pick) else {
            user.show(self.stop_waiting(kind, turn));
            return searched;
        };
        let (result, change) = self.choose(kind, picked, agreed, turn, read_run);
        user.show(change);
        result
    }

    /// Once something has ended: what it means for the schedule is saved, or at least holds.
    pub fn settle(&self) {
        let mut store = self.store.lock().unwrap();
        self.note_outcomes(&mut store);
        // Nobody is told to ask again if that cannot be done.
        self.look_at_programs(&store, self.aggregator.unexpected());
        self.note_outcomes(&mut store);
    }

    fn note_outcomes(&self, store: &mut SettingsStore) {
        if Self::note(store, self.aggregator.take_outcomes()) {
            self.apply_policy(store);
        }
    }

    /// Something may end until the very moment at which its service is another one. That is not lost.
    fn apply_policy(&self, store: &mut SettingsStore) {
        loop {
            let policy = store.policy();
            if !Self::note(store, self.aggregator.apply(policy)) {
                break;
            }
        }
    }

    fn note(store: &mut SettingsStore, outcomes: Outcomes) -> bool {
        let mut any = false;
        for kind in CliKind::ALL {
            let i = ServiceId::from(kind) as usize;
            for outcome in outcomes[i].into_iter().flatten() {
                store.note(kind, outcome);
                any = true;
            }
        }
        any
    }

    fn change(
        &self,
        trigger: Trigger,
        first: ServiceSet,
        later: ServiceSet,
        edit: impl FnOnce(&mut SettingsStore) -> Edit,
    ) -> Change {
        let mut store = self.store.lock().unwrap();
        self.change_locked(&mut store, trigger, first, later, edit)
    }

    /// The user is connecting the services in `first` with this, and still is afterwards for those
    /// in `later`. Their end is not saved on its own meanwhile, that of all others is.
    fn change_locked(
        &self,
        store: &mut SettingsStore,
        trigger: Trigger,
        first: ServiceSet,
        later: ServiceSet,
        edit: impl FnOnce(&mut SettingsStore) -> Edit,
    ) -> Change {
        let (before, was_settled) = (store.get(), store.is_settled());
        // What has just ended belongs to the services as they were, and the user decides after that.
        self.note_outcomes(store);
        store.look(Trigger::Poll, first);
        let mut edit = edit(store);
        store.look(trigger, later);
        if trigger == Trigger::Manual && store.is_settled() {
            self.discover_once(store, &mut edit);
        }
        // Something that could not be removed is tried again now, but not every few seconds. What
        // was disconnected just now is removed in any case.
        let retry = trigger != Trigger::Poll || (!was_settled && store.is_settled());
        // Without usable settings no other file is touched, and who has connected what is still to
        // be dealt with later.
        if store.is_settled() {
            let joined = store.connections().take_joined();
            self.keep_claude_file(store, trigger, &before, &edit, joined, retry);
            self.keep_cli_choices(store, &before, joined, retry);
        }
        self.apply_policy(store);
        // Every few seconds that matters only for those that could not be run, or may not be able to.
        let looked_at = match trigger {
            Trigger::Poll => {
                let (known, unexpected) =
                    (self.aggregator.obstacles(), self.aggregator.unexpected());
                std::array::from_fn(|i| known[i].is_some() || unexpected[i])
            }
            _ => ALL_SERVICES,
        };
        self.look_at_programs(store, looked_at);
        for &(kind, error) in &edit.refused {
            self.aggregator.refuse(kind.into(), error);
        }
        self.note_outcomes(store);
        Change {
            before,
            after: store.get(),
            refused: edit.refused,
            permits: self.permits(Trigger::Connected, edit.connected),
        }
    }

    /// Whether each of these CLIs could be run at all, before anybody is told that it can be asked.
    fn look_at_programs(&self, store: &SettingsStore, wanted: ServiceSet) {
        for kind in CliKind::ALL {
            let id = ServiceId::from(kind);
            #[cfg(test)]
            if self.aggregator.is_made_up(id) {
                continue;
            }
            if wanted[id as usize] && store.is_settled() && store.get().uses_cli(kind) {
                let located = store.cli_setup(kind).is_none();
                let obstacle = self.places.obstacle(kind, located);
                self.aggregator.set_obstacle(id, obstacle, located);
            }
        }
    }

    /// The file with the numbers is there exactly while the status line of Claude is connected.
    fn keep_claude_file(
        &self,
        store: &mut SettingsStore,
        trigger: Trigger,
        before: &Settings,
        edit: &Edit,
        joined: ServiceSet,
        retry: bool,
    ) {
        let status_line = |settings: &Settings| {
            settings.enabled_services.claude && settings.claude_source == ClaudeSource::Statusline
        };
        let was_on = status_line(before);
        if !status_line(&store.get()) {
            if retry || was_on {
                store.claude_file_remains = self.claude.disconnect().is_err();
            }
        } else if edit.new_claude {
            store.claude_file_remains = false;
        } else if joined[ServiceId::Claude as usize] {
            // Connected in the file, not by the user: nothing from before may be left.
            self.claude.begin(self.aggregator.now_ms());
            store.claude_file_remains = self.claude.disconnect().is_err();
            if store.claude_file_remains {
                self.end_joined(store, ServiceId::Claude);
            }
        } else if store.policy().allowed && (edit.connects || trigger == Trigger::Manual) {
            // Whether that worked is seen when it is read.
            let _ = self.claude.keep(self.aggregator.now_ms());
        }
    }

    /// Somebody else has connected a service, but it cannot begin without what was there before.
    fn end_joined(&self, store: &mut SettingsStore, id: ServiceId) {
        store.end(id);
        store.look(Trigger::Poll, NO_SERVICE);
    }

    /// After damaged settings were replaced, the first manual sync looks for the CLI. Each step
    /// is saved before the next one, so that an interruption never leads to an old location. If
    /// what was found cannot be saved, there is no connection.
    fn discover_once(&self, store: &mut SettingsStore, edit: &mut Edit) {
        for kind in CliKind::ALL {
            if store.cli_setup(kind) != Some(CliSetup::DiscoverOnce) {
                continue;
            }
            let id = ServiceId::from(kind);
            if !store.set_cli_setup(kind, Some(CliSetup::ChooseRequired)) {
                edit.refused.push((kind, FetchError::Unavailable));
                continue;
            }
            let saved = match self.places.connect(kind, None) {
                Ok(()) => {
                    store.cli_choice_remains[kind as usize] = false;
                    store.set_cli_setup(kind, None)
                }
                Err(ConnectError::NotFound(error)) => {
                    edit.refused.push((kind, error));
                    continue;
                }
                // Not even the user could choose one without agreeing to lose the file first.
                Err(ConnectError::NotSaved) if self.places.damaged().is_some() => {
                    edit.refused.push((kind, FetchError::PathChanged));
                    continue;
                }
                Err(ConnectError::NotSaved) => false,
            };
            if !saved {
                give_up(store, id);
            }
        }
        store.look(Trigger::Poll, NO_SERVICE);
    }

    /// A new connection: the file begins empty, and from now on only what is received later
    /// counts. False if that is not possible.
    fn begin_claude(&self) -> bool {
        self.claude.connect(self.aggregator.now_ms()).is_ok()
    }

    /// The location of a CLI is valid exactly while the service is connected.
    fn keep_cli_choices(
        &self,
        store: &mut SettingsStore,
        before: &Settings,
        joined: ServiceSet,
        retry: bool,
    ) {
        for kind in CliKind::ALL {
            let i = kind as usize;
            let id = ServiceId::from(kind);
            let was_on = before.uses_cli(kind);
            if !store.get().uses_cli(kind) {
                // A file that cannot be read says nothing about a CLI that nobody has used.
                let used = kind != CliKind::Claude || was_on || store.cli_choice_remains[i];
                if retry || was_on {
                    store.cli_choice_remains[i] = match self.places.forget(kind) {
                        Ok(()) => false,
                        Err(CliPathsError::WriteFailed) => true,
                        Err(_) => used,
                    };
                }
            } else if joined[id as usize] || store.cli_choice_remains[i] {
                // Connected again in the file, not by the user. What is left there is no choice.
                store.cli_choice_remains[i] = self.places.forget(kind).is_err();
                // One that waits for a location does not use it anyway.
                if store.cli_choice_remains[i] && store.cli_setup(kind).is_none() {
                    self.end_joined(store, id);
                }
            }
        }
    }
}

/// What a change of the settings leads to.
#[derive(Default)]
struct Edit {
    /// The user connected something.
    connects: bool,
    /// The services that were off and that the user has connected.
    connected: ServiceSet,
    /// This change has begun the file of Claude anew and connected it.
    new_claude: bool,
    /// Connected by the user, but there is nothing to run.
    refused: Vec<(CliKind, FetchError)>,
}

/// A new connection has failed at its last steps. It is off, and that is saved like any other end.
fn give_up(store: &mut SettingsStore, id: ServiceId) {
    store.end(id);
    store.failed = true;
}

/// Whether the user connects this service with a change.
fn connects(patch: &Value, id: ServiceId) -> bool {
    patch.pointer(&format!("/enabledServices/{}", id.key())) == Some(&Value::Bool(true))
}

/// Whether a change chooses the other source for Claude.
fn changes_source(store: &SettingsStore, patch: &Value) -> bool {
    let source = patch
        .get("claudeSource")
        .and_then(|value| ClaudeSource::deserialize(value).ok());
    source.is_some_and(|source| source != store.get().claude_source)
}

fn is_on(store: &SettingsStore, id: ServiceId) -> bool {
    store.get().enabled_services.flags()[id as usize]
}

/// Nothing changes for this service.
fn switch_off(patch: &mut Value, id: ServiceId) {
    for part in ["enabledServices", "autoRefresh"] {
        if let Some(services) = patch.get_mut(part).and_then(Value::as_object_mut) {
            services.remove(id.key());
        }
    }
}

/// The change that connects one service.
fn connection(id: ServiceId) -> Value {
    json!({ "enabledServices": { id.key(): true } })
}

/// Choosing a program never changes whether tokusa starts with Windows.
fn no_startup_change(_: bool) -> Result<(), SettingsError> {
    Err(SettingsError::RunFailed)
}

/// What `main` is shown, until a test does what `main` does about it.
#[cfg(test)]
pub mod shown {
    use super::*;
    use std::cell::RefCell;

    thread_local!(static CHANGES: RefCell<Vec<Change>> = const { RefCell::new(Vec::new()) });

    pub fn show(change: Change) {
        CHANGES.with_borrow_mut(|changes| changes.push(change));
    }

    pub fn take() -> Vec<Change> {
        CHANGES.take()
    }

    /// The new connections are asked now or never: any other `trigger` comes too late for them.
    pub async fn ask(core: &Core, trigger: Trigger) {
        for change in take() {
            if trigger == Trigger::SettingsChange {
                core.aggregator.run(change.permits).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{FetchError, Observation, UsageWindow, WindowKind, TWO_CLIS};
    use crate::providers::process_tests::{
        claude_answer, good_answer, searches, side_by_side, Moment, Odd, Pc, A_FEW, HELLO,
    };
    use crate::providers::tests::Fake;
    use crate::providers::Provider;
    use crate::settings::tests::{allow_again, deny, deny_adding, BEFORE_WRITE};
    use crate::settings::SaveWarning;
    use crate::tray_icon::tests::tooltip;
    use serde_json::json;
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::sync::mpsc::channel;
    use std::time::Duration;
    use tokusa_lib::claude_limits::{now_ms, Limit, MinimalLimits, PublishResult};
    use tokusa_lib::settings_file::SettingsState;

    const ALL_ON: &str = r#"{"schemaVersion":1,"enabledServices":{"claude":true,"codex":true,"antigravity":true},"autoRefresh":{"codex":true,"antigravity":true}}"#;

    fn absent() -> Result<RunEntry, SettingsError> {
        Ok(RunEntry::Absent)
    }
    fn no_run(_: bool) -> Result<(), SettingsError> {
        panic!("the startup entry must not be touched")
    }

    /// What `main` does at the start, on schedule and for a sync.
    async fn query(core: &Core, trigger: Trigger) {
        shown::ask(core, trigger).await;
        let plan = core.prepare_query(trigger, ALL_SERVICES);
        core.aggregator.run(plan.permits).await;
    }

    /// What it does every few seconds.
    async fn poll(core: &Core) {
        let plan = core.prepare_query(Trigger::Poll, CLAUDE_ONLY);
        core.aggregator.run(plan.permits).await;
    }

    /// The same without anything to ask. Whether somebody could notice a difference.
    fn look(core: &Core) -> bool {
        core.prepare_query(Trigger::Poll, NO_SERVICE).noticed
    }

    fn used(percent: f64) -> Result<Observation, FetchError> {
        let now = now_ms();
        let window = UsageWindow {
            used_percent: percent,
            reset_at_ms: Some(now + 86_400_000),
            group: None,
        };
        Observation::new(&[(WindowKind::Weekly, window)], Some(now), now)
    }

    /// Where the status line program of this made-up PC records, as a process of its own.
    fn limits_file(pc: &Pc) -> LimitsFile {
        LimitsFile::new(pc.root().join(r"local\tokusa"))
    }

    fn clock(ahead: &Arc<std::sync::atomic::AtomicI64>) -> impl Fn() -> i64 + Send + Sync {
        let ahead = ahead.clone();
        move || now_ms() + ahead.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A whole app without windows: a settings file, three services and a made-up PC.
    struct Rig {
        core: Core,
        fakes: [Fake; 3],
        file: PathBuf,
        pc: Pc,
        /// How far the clock of the requests is ahead, in ms.
        ahead: Arc<std::sync::atomic::AtomicI64>,
    }

    impl Rig {
        fn new(name: &str, settings: &str) -> Self {
            Self::with(
                name,
                settings,
                [
                    Fake::new(used(11.0)),
                    Fake::new(used(37.0)),
                    Fake::new(used(59.0)),
                ],
            )
        }
        fn with(name: &str, settings: &str, fakes: [Fake; 3]) -> Self {
            Self::on(Pc::with_codex_installed(name), settings, fakes)
        }
        fn on(pc: Pc, settings: &str, fakes: [Fake; 3]) -> Self {
            let file = pc.root().join(r"roaming\tokusa\settings.json");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, settings).unwrap();
            let store = SettingsStore::load(Some(file.clone()), absent());
            let ahead: Arc<std::sync::atomic::AtomicI64> = Arc::default();
            let clock = clock(&ahead);
            let aggregator = UsageAggregator::with(fakes.clone().map(Provider::Fake), clock);
            Self {
                core: Core::new(store, aggregator, pc.places(), limits_file(&pc)),
                fakes,
                file,
                pc,
                ahead,
            }
        }
        async fn refresh(&self, trigger: Trigger) {
            query(&self.core, trigger).await;
            self.core.settle();
        }
        fn update(&self, patch: Value) -> Change {
            self.core.update(&patch, no_run, absent)
        }
        fn calls(&self) -> [usize; 3] {
            [0, 1, 2].map(|i| self.fakes[i].calls())
        }
        /// Long enough for every CLI to have rested, and not for the schedule.
        fn rest(&self) {
            self.ahead
                .fetch_add(65_000, std::sync::atomic::Ordering::SeqCst);
        }
        /// Everything a webview and the tray would show now.
        fn shown(&self) -> (Value, String) {
            let (snapshot, view) = self.core.state();
            let tooltip = tooltip(&snapshot, &view, now_ms());
            (json!({ "snapshot": snapshot, "settings": view }), tooltip)
        }
        fn assert_codex_is_gone(&self) {
            let (sent, tooltip) = self.shown();
            assert!(
                sent["snapshot"]["services"].get("codex").is_none(),
                "{sent}"
            );
            assert!(
                !sent["snapshot"].to_string().contains(r#""usedPercent":37"#)
                    && !tooltip.contains("37%"),
                "{sent} {tooltip}"
            );
        }
    }

    #[tokio::test]
    async fn settings_and_usage_belong_to_the_same_moment() {
        for round in 0..12 {
            let rig = Rig::new(&format!("same-moment-{round}"), ALL_ON);
            rig.refresh(Trigger::Scheduled).await;
            assert!(rig.shown().1.contains("37%"));
            let (changing, wait) = channel();
            let core = &rig.core;
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    let _ = core.change(Trigger::SettingsChange, NO_SERVICE, NO_SERVICE, |store| {
                        changing.send(()).unwrap();
                        // The other side is reading the state by now.
                        std::thread::sleep(Duration::from_millis(30));
                        store.update(
                            &json!({ "showServices": { "codex": false } }),
                            no_run,
                            absent,
                        );
                        Edit::default()
                    });
                });
                wait.recv().unwrap();
                let (snapshot, view) = core.state();
                assert!(!view.settings.show_services.codex);
                assert!(
                    !snapshot.services.contains_key(&ServiceId::Codex),
                    "round {round}"
                );
            });
        }
    }

    #[tokio::test]
    async fn moving_the_bar_applies_what_the_file_says_now() {
        for (name, outside) in [
            (
                "bar-hidden",
                r#"{"schemaVersion":1,"enabledServices":{"codex":true},"showServices":{"codex":false}}"#,
            ),
            (
                "bar-disconnected",
                r#"{"schemaVersion":1,"enabledServices":{"codex":false}}"#,
            ),
        ] {
            let rig = Rig::new(name, ALL_ON);
            rig.refresh(Trigger::Scheduled).await;
            fs::write(&rig.file, outside).unwrap();
            let change = rig.core.move_bar(BarPosition { x: 5, y: 6 }, absent);
            assert!(change.before.show_services.codex && change.before.enabled_services.codex);
            assert_eq!(change.after, rig.core.settings());
            assert_eq!(change.after.bar_position, Some(BarPosition { x: 5, y: 6 }));
            rig.assert_codex_is_gone();
        }
    }

    #[tokio::test]
    async fn moving_the_bar_cancels_what_the_file_has_disconnected() {
        let fakes = [
            Fake::new(used(11.0)),
            Fake::waiting(used(37.0)),
            Fake::new(used(59.0)),
        ];
        let rig = Rig::with("bar-cancel", ALL_ON, fakes);
        let request = rig.refresh(Trigger::Scheduled);
        let edit = async {
            while rig.calls()[1] == 0 {
                tokio::task::yield_now().await;
            }
            fs::write(&rig.file, r#"{"schemaVersion":1}"#).unwrap();
            let _ = rig.core.move_bar(BarPosition { x: 5, y: 6 }, absent);
        };
        // The answer never comes, so this ends only if the request was cancelled.
        let both = async { tokio::join!(request, edit) };
        tokio::time::timeout(Duration::from_secs(5), both)
            .await
            .expect("the request goes on");
        rig.assert_codex_is_gone();
    }

    #[tokio::test]
    async fn a_manual_sync_applies_what_the_file_says_now() {
        let resume =
            r#"{"schemaVersion":1,"resumeRequired":true,"enabledServices":{"codex":true}}"#;
        let rig = Rig::new("sync-outside", resume);
        fs::write(
            &rig.file,
            r#"{"schemaVersion":1,"resumeRequired":true,"enabledServices":{"claude":true}}"#,
        )
        .unwrap();
        rig.refresh(Trigger::Manual).await;
        assert_eq!(rig.calls(), [1, 0, 0]);
        rig.assert_codex_is_gone();
    }

    #[tokio::test]
    async fn one_switch_leaves_what_was_changed_outside() {
        let rig = Rig::new("one-switch", ALL_ON);
        fs::write(
            &rig.file,
            r#"{"schemaVersion":1,"showServices":{"claude":false}}"#,
        )
        .unwrap();
        let after = rig
            .update(json!({ "showServices": { "codex": false } }))
            .after;
        assert_eq!(after.show_services.flags(), [false, false, true]);
        fs::write(
            &rig.file,
            r#"{"schemaVersion":1,"showWindows":{"fiveHour":true,"weekly":false}}"#,
        )
        .unwrap();
        let after = rig
            .update(json!({ "showWindows": { "fiveHour": true } }))
            .after;
        assert!(after.show_windows.five_hour && !after.show_windows.weekly);
    }

    #[tokio::test]
    async fn hiding_is_told_at_once_and_its_sum_is_never_saved() {
        let rig = Rig::new("hidden-sum", ALL_ON);
        rig.refresh(Trigger::Manual).await;
        let sum = json!({ "state": "possible" });
        for (patch, sent, left) in [
            (json!({ "claude": false }), Some(&sum), 2),
            (
                json!({ "codex": false, "antigravity": false }),
                Some(&sum),
                0,
            ),
            (
                json!({ "claude": true, "codex": true, "antigravity": true }),
                None,
                3,
            ),
        ] {
            // What a page sends of it is not taken either.
            let forged = json!({ "hiddenSync": sum });
            let _ = rig.update(json!({
                "showServices": patch,
                "hiddenSync": sum,
                "snapshot": forged,
            }));
            let snapshot = serde_json::to_value(rig.core.state().0).unwrap();
            assert_eq!(snapshot.get("hiddenSync"), sent);
            assert_eq!(snapshot["services"].as_object().unwrap().len(), left);
            rig.refresh(Trigger::Manual).await;
            for (_, bytes) in local_files(&rig).into_iter().chain([(
                rig.file.clone().into_os_string(),
                fs::read(&rig.file).unwrap(),
            )]) {
                let text = String::from_utf8_lossy(&bytes).to_lowercase();
                for word in [
                    "hiddensync",
                    "hidden_sync",
                    "snapshot",
                    "waituntil",
                    "possible",
                ] {
                    assert!(!text.contains(word), "{word}");
                }
            }
        }
        let saved: Value = serde_json::from_slice(&fs::read(&rig.file).unwrap()).unwrap();
        assert_eq!(saved["showServices"]["claude"], json!(true));
    }

    #[tokio::test]
    async fn a_folder_that_cannot_be_written_to_gets_no_query() {
        for (name, dir) in [("deny-app", r"roaming\tokusa"), ("deny-above", "roaming")] {
            let pc = Pc::with_codex_installed(name);
            let file = pc.root().join(r"roaming\tokusa\settings.json");
            if name == "deny-app" {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(&file, ALL_ON).unwrap();
            }
            deny_adding(&pc.root().join(dir));
            let fakes = [0; 3].map(|_| Fake::new(used(37.0)));
            let aggregator = UsageAggregator::with(fakes.clone().map(Provider::Fake), now_ms);
            let core = Core::new(
                SettingsStore::load(Some(file), absent()),
                aggregator,
                pc.places(),
                limits_file(&pc),
            );
            for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
                let _ = core.update(
                    &json!({ "enabledServices": { "codex": true } }),
                    no_run,
                    absent,
                );
                query(&core, trigger).await;
            }
            assert_eq!(
                core.state().1.runtime.settings_state,
                SettingsState::Unavailable
            );
            assert_eq!(fakes.map(|fake| fake.calls()), [0; 3], "{name}");
            assert_eq!(searches(&core.places), 0);
        }
    }

    #[tokio::test]
    async fn only_the_user_connecting_searches_for_the_cli() {
        let rig = Rig::new("search", r#"{"schemaVersion":1}"#);
        let count = || searches(&rig.core.places);
        let connect = |on: bool| rig.update(json!({ "enabledServices": { "codex": on } }));
        rig.refresh(Trigger::Scheduled).await;
        rig.refresh(Trigger::Manual).await;
        shown::show(rig.update(json!({ "barLocked": true })));
        assert_eq!(count(), 0);
        let _ = connect(true);
        let _ = connect(true);
        for trigger in [Trigger::SettingsChange, Trigger::Scheduled, Trigger::Manual] {
            rig.refresh(trigger).await;
        }
        assert_eq!((count(), rig.calls()), (1, [0, 1, 0]));
        rig.rest();
        rig.refresh(Trigger::Manual).await;
        assert_eq!((count(), rig.calls()), (1, [0, 2, 0]));
        // Disconnecting forgets the choice, connecting again searches once more.
        let _ = connect(false);
        assert_eq!(
            fs::read_dir(rig.pc.root().join(r"local\tokusa"))
                .unwrap()
                .count(),
            0
        );
        let _ = connect(true);
        assert_eq!(count(), 2);

        // Connected in the file only: nobody asked for a search, nor for the numbers. Those that
        // refresh themselves are asked.
        let off = ALL_ON.replace(r#""codex":true,"antigravity":true}}"#, r#""codex":true}}"#);
        for (settings, calls) in [(ALL_ON, [1, 1, 1]), (&off, [1, 1, 0])] {
            let rig = Rig::new("search-file", r#"{"schemaVersion":1}"#);
            fs::write(&rig.file, settings).unwrap();
            shown::show(rig.update(json!({ "barLocked": true })));
            rig.refresh(Trigger::SettingsChange).await;
            assert_eq!((searches(&rig.core.places), rig.calls()), (0, calls));
        }
    }

    #[tokio::test]
    async fn recovering_a_damaged_file_waits_for_the_first_sync() {
        let rig = Rig::new("search-recovery", "{");
        let connect = json!({ "enabledServices": { "codex": true } });
        assert!(rig.update(connect.clone()).after.enabled_services.codex);
        rig.refresh(Trigger::SettingsChange).await;
        rig.refresh(Trigger::Scheduled).await;
        assert_eq!((searches(&rig.core.places), rig.calls()), (0, [0; 3]));
        rig.refresh(Trigger::Manual).await;
        assert_eq!((searches(&rig.core.places), rig.calls()), (1, [0, 1, 0]));
        rig.rest();
        rig.refresh(Trigger::Manual).await;
        assert_eq!((searches(&rig.core.places), rig.calls()), (1, [0, 2, 0]));
        shown::show(rig.update(json!({ "enabledServices": { "codex": false } })));
        shown::show(rig.update(connect));
        assert_eq!(searches(&rig.core.places), 2);
    }

    #[tokio::test]
    async fn a_cli_that_is_not_there_is_not_connected() {
        let fakes = [0; 3].map(|_| Fake::new(used(37.0)));
        let rig = Rig::on(Pc::new("search-nothing"), r#"{"schemaVersion":1}"#, fakes);
        let change = rig.update(json!({ "enabledServices": { "codex": true }, "barLocked": true }));
        assert_eq!(change.refused, [(CliKind::Codex, FetchError::MissingCli)]);
        // The rest of the change applies.
        assert!(change.after.bar_locked && !change.after.enabled_services.codex);
        for trigger in [Trigger::SettingsChange, Trigger::Scheduled, Trigger::Manual] {
            rig.refresh(trigger).await;
        }
        rig.assert_codex_is_gone();
        assert_eq!((rig.setup(), rig.warnings()), (Value::Null, vec![]));
        assert_eq!((searches(&rig.core.places), rig.calls()), (1, [0; 3]));
    }

    #[test]
    fn a_disconnect_that_cannot_be_saved_still_applies() {
        use std::os::windows::fs::OpenOptionsExt;
        let rig = Rig::new("unsaved-off", ALL_ON);
        let _lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&rig.file)
            .unwrap();
        shown::show(rig.update(json!({ "enabledServices": { "codex": false } })));
        rig.assert_codex_is_gone();
        assert_eq!(
            rig.core.state().1.runtime.save_warning,
            [SaveWarning::SwitchSessionOnly]
        );
    }

    #[tokio::test]
    async fn a_right_lost_while_running_stops_every_kind_of_query() {
        let rig = Rig::new("lost", ALL_ON);
        rig.refresh(Trigger::Scheduled).await;
        assert_eq!(rig.calls(), [1; 3]);
        deny(rig.file.parent().unwrap(), "(WD)");
        for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
            rig.refresh(trigger).await;
        }
        poll(&rig.core).await;
        assert_eq!(rig.calls(), [1; 3]);
        let state = || rig.core.state().1.runtime.settings_state;
        assert_eq!(state(), SettingsState::Unavailable);
        // The small look between queries sees it as well, and says so once.
        allow_again(rig.file.parent().unwrap());
        assert!(look(&rig.core));
        assert!(!look(&rig.core));
        assert_eq!(state(), SettingsState::Ready);
        rig.rest();
        rig.refresh(Trigger::Manual).await;
        assert_eq!(rig.calls(), [2; 3]);
        rig.rest();
        deny(rig.file.parent().unwrap(), "(WD)");
        assert!(look(&rig.core));
        poll(&rig.core).await;
        query(&rig.core, Trigger::Manual).await;
        assert_eq!(rig.calls(), [2; 3]);
        allow_again(rig.file.parent().unwrap());
    }

    /// Only a file that is merely in use at the moment may still be saved later.
    #[tokio::test]
    async fn settings_that_cannot_be_replaced_stop_every_query() {
        for (name, blocked) in [
            ("read-only", 1),
            ("denied", 2),
            ("two-names", 3),
            ("in-use", 0),
        ] {
            for restart in [false, true] {
                let mut rig = Rig::new(&format!("replace-{name}-{restart}"), ALL_ON);
                let other = rig.pc.root().join("other.json");
                let file = rig.file.clone();
                let read_only = |on: bool| {
                    let mut permissions = fs::metadata(&file).unwrap().permissions();
                    permissions.set_readonly(on);
                    fs::set_permissions(&file, permissions).unwrap();
                };
                let folder = rig.file.parent().unwrap().to_path_buf();
                let mut held = None;
                match blocked {
                    1 => read_only(true),
                    2 => deny(&folder, "(OI)(DE,DC)"),
                    3 => fs::hard_link(&rig.file, &other).unwrap(),
                    _ => held = Some(hold(&rig.file)),
                }
                if restart {
                    rig.restart();
                }
                for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
                    rig.refresh(trigger).await;
                    rig.rest();
                }
                let state = |rig: &Rig| rig.core.state().1.runtime.settings_state;
                let after = rig.update(json!({ "barLocked": true })).after;
                assert!(!after.bar_locked, "{name}");
                if blocked == 0 {
                    assert_eq!((state(&rig), rig.calls()), (SettingsState::Ready, [2; 3]));
                } else {
                    let expected = (SettingsState::Unavailable, [0; 3]);
                    assert_eq!((state(&rig), rig.calls()), expected, "{name}");
                }
                assert_eq!(fs::read_to_string(&rig.file).unwrap(), ALL_ON, "{name}");
                assert_eq!(rig.warnings(), [SaveWarning::Failed], "{name}");
                let is_read_only = fs::metadata(&rig.file).unwrap().permissions().readonly();
                assert_eq!(is_read_only, blocked == 1, "the attribute stays as it is");

                match blocked {
                    1 => read_only(false),
                    2 => allow_again(&folder),
                    3 => fs::remove_file(&other).unwrap(),
                    _ => drop(held),
                }
                let after = rig.update(json!({ "barLocked": true })).after;
                assert!(after.bar_locked, "{name}");
                assert_eq!(
                    (state(&rig), rig.warnings()),
                    (SettingsState::Ready, vec![])
                );
            }
        }
    }

    const TWO_CHOICES: &str = r#"{"antigravity":{"kind":"known","locationId":"agyLocal"},"codex":{"kind":"manual","absolutePath":"C:\\gone\\codex.exe"}}"#;
    const REMAINS: [SaveWarning; 1] = [SaveWarning::CliChoiceRemains];

    impl Rig {
        fn choices_file(&self) -> PathBuf {
            self.pc.root().join(r"local\tokusa\cli-paths.json")
        }
        fn seed_choices(&self, text: &str) {
            fs::create_dir_all(self.choices_file().parent().unwrap()).unwrap();
            fs::write(self.choices_file(), text).unwrap();
        }
        /// Which services have a choice in the file.
        fn choices(&self) -> Vec<String> {
            let Ok(raw) = fs::read(self.choices_file()) else {
                return Vec::new();
            };
            let file: Value = serde_json::from_slice(&raw).unwrap();
            file.as_object().unwrap().keys().cloned().collect()
        }
        /// The next start of the app on the same PC.
        fn restart(&mut self) {
            let store = SettingsStore::load(Some(self.file.clone()), absent());
            let clock = clock(&self.ahead);
            let aggregator = UsageAggregator::with(self.fakes.clone().map(Provider::Fake), clock);
            let places = self.pc.places();
            self.core = Core::new(store, aggregator, places, limits_file(&self.pc));
        }
        fn warnings(&self) -> Vec<SaveWarning> {
            self.core.state().1.runtime.save_warning
        }
        fn setup(&self) -> Value {
            let saved: Value = serde_json::from_slice(&fs::read(&self.file).unwrap()).unwrap();
            saved["cliSetup"].clone()
        }
        fn searches(&self) -> usize {
            searches(&self.core.places)
        }
    }

    /// Can be read, but neither replaced nor removed.
    fn hold(path: &std::path::Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        let mut open = fs::OpenOptions::new();
        open.read(true).share_mode(1).open(path).unwrap()
    }

    fn connect(kind: CliKind, on: bool) -> Value {
        json!({ "enabledServices": { kind.key(): on } })
    }

    #[tokio::test]
    async fn every_way_to_disconnect_forgets_the_location() {
        let codex_off =
            r#"{"schemaVersion":1,"enabledServices":{"claude":true,"antigravity":true}}"#;
        type Way = (&'static str, bool, fn(&mut Rig) -> Option<Trigger>);
        let ways: [Way; 7] = [
            ("switch", false, |rig| {
                shown::show(rig.update(connect(CliKind::Codex, false)));
                None
            }),
            ("unsaved", false, |rig| {
                let _held = hold(&rig.file);
                shown::show(rig.update(connect(CliKind::Codex, false)));
                assert_eq!(rig.warnings(), [SaveWarning::SwitchSessionOnly]);
                None
            }),
            ("look", true, |rig| {
                assert!(look(&rig.core));
                None
            }),
            ("bar", true, |rig| {
                let _ = rig.core.move_bar(BarPosition { x: 1, y: 2 }, absent);
                None
            }),
            ("schedule", true, |_| Some(Trigger::Scheduled)),
            ("sync", true, |_| Some(Trigger::Manual)),
            ("restart", true, |rig| {
                rig.restart();
                Some(Trigger::Scheduled)
            }),
        ];
        for (name, outside, way) in ways {
            let mut rig = Rig::new(&format!("forget-{name}"), ALL_ON);
            rig.seed_choices(TWO_CHOICES);
            if outside {
                fs::write(&rig.file, codex_off).unwrap();
            }
            if let Some(trigger) = way(&mut rig) {
                rig.refresh(trigger).await;
            }
            assert_eq!(rig.choices(), ["antigravity"], "{name}");
            shown::show(rig.update(connect(CliKind::Antigravity, false)));
            assert!(!rig.choices_file().exists(), "{name}");
            assert_eq!(rig.searches(), 0, "{name}");
        }
    }

    #[tokio::test]
    async fn a_location_that_remains_is_reported_once_until_it_is_gone() {
        for retry in ["start", "schedule", "sync", "settings", "gone"] {
            let mut rig = Rig::new(&format!("choice-{retry}"), ALL_ON);
            rig.seed_choices(TWO_CHOICES);
            let held = hold(&rig.choices_file());
            for kind in TWO_CLIS {
                shown::show(rig.update(connect(kind, false)));
                assert_eq!(rig.warnings(), REMAINS);
            }
            assert_eq!(
                rig.core.settings().enabled_services.flags(),
                [true, false, false]
            );
            rig.restart();
            for trigger in [Trigger::Scheduled, Trigger::Manual] {
                rig.refresh(trigger).await;
                assert_eq!(rig.warnings(), REMAINS, "{retry}");
            }
            assert_eq!(rig.calls()[1..], [0, 0]);
            let sent = rig.shown().0.to_string();
            assert!(
                !sent.contains("gone") && !sent.contains("agyLocal"),
                "{sent}"
            );
            assert!(!fs::read_to_string(&rig.file).unwrap().contains("emains"));
            drop(held);
            match retry {
                "start" => {
                    rig.restart();
                    rig.refresh(Trigger::Scheduled).await;
                }
                "schedule" => rig.refresh(Trigger::Scheduled).await,
                "sync" => rig.refresh(Trigger::Manual).await,
                "settings" => drop(rig.update(json!({ "barLocked": true }))),
                _ => {
                    // Somebody else was faster.
                    fs::remove_file(rig.choices_file()).unwrap();
                    rig.refresh(Trigger::Scheduled).await;
                }
            }
            assert_eq!(rig.warnings(), [], "{retry}");
            assert!(!rig.choices_file().exists(), "{retry}");
        }
    }

    #[tokio::test]
    async fn a_location_that_remains_is_never_used_again() {
        let mut rig = Rig::new("choice-again", ALL_ON);
        rig.seed_choices(TWO_CHOICES);
        let held = hold(&rig.choices_file());
        let codex = CliKind::Codex;
        shown::show(rig.update(connect(codex, false)));
        // Nothing new can be saved either: there is no connection.
        let after = rig.update(connect(codex, true)).after;
        assert!(!after.enabled_services.codex);
        let both = [SaveWarning::Failed, SaveWarning::CliChoiceRemains];
        assert_eq!(rig.warnings(), both);
        // Switched on in the file: without its own location there is no connection.
        let text = r#"{"schemaVersion":1,"enabledServices":{"codex":true}}"#;
        fs::write(&rig.file, text).unwrap();
        for trigger in [Trigger::Scheduled, Trigger::Manual] {
            rig.refresh(trigger).await;
        }
        assert!(!rig.core.settings().enabled_services.codex);
        assert_eq!((rig.calls()[1], rig.setup()), (0, Value::Null));
        rig.restart();
        rig.refresh(Trigger::Manual).await;
        assert_eq!((rig.calls()[1], rig.searches()), (0, 0));
        drop(held);

        // Connecting looks for it anew, whatever is still there.
        shown::show(rig.update(connect(codex, false)));
        rig.seed_choices(TWO_CHOICES);
        shown::show(rig.update(connect(codex, true)));
        rig.refresh(Trigger::SettingsChange).await;
        assert_eq!(
            (rig.searches(), rig.calls()[1], rig.warnings()),
            (1, 1, vec![])
        );
        let saved = fs::read_to_string(rig.choices_file()).unwrap();
        assert!(
            saved.contains("codexNpm") && !saved.contains("gone"),
            "{saved}"
        );
    }

    #[tokio::test]
    async fn a_broken_file_of_locations_is_reported_and_kept() {
        let rig = Rig::new("choice-broken", ALL_ON);
        for text in ["{", "[]", ""] {
            rig.seed_choices(text);
            for on in [false, true] {
                shown::show(rig.update(connect(CliKind::Codex, on)));
                rig.refresh(Trigger::Manual).await;
                assert!(!rig.core.settings().enabled_services.codex);
                assert!(rig.warnings().contains(&SaveWarning::CliChoiceRemains));
                assert_eq!(fs::read_to_string(rig.choices_file()).unwrap(), text);
            }
        }
    }

    #[tokio::test]
    async fn picking_a_program_checks_saves_and_connects_in_one_step() {
        let rig = Rig::new("pick", r#"{"schemaVersion":1}"#);
        let codex = CliKind::Codex;
        let picked = rig.pc.root().join(r"bin\codex.exe");
        let pick = |path: Option<&PathBuf>| {
            let user = User::new(true, path);
            rig.core.connect_asking(codex.into(), true, &user, absent)
        };
        let is_on = || rig.core.settings().enabled_services.codex;
        // Cancelled, or nothing that can run.
        for wrong in [None, Some(&picked)] {
            assert!(!pick(wrong).is_ok() && !is_on());
            assert!(!rig.choices_file().exists());
        }
        rig.pc.install(&picked);
        // It cannot be connected: the location is not kept either.
        let held = hold(&rig.file);
        assert!(!pick(Some(&picked)).is_ok() && !is_on());
        assert_eq!(
            (rig.choices(), rig.warnings()),
            (vec![], vec![SaveWarning::Failed])
        );
        drop(held);
        // The location cannot be saved: it is not connected.
        rig.seed_choices(TWO_CHOICES);
        let held = hold(&rig.choices_file());
        assert!(!pick(Some(&picked)).is_ok() && !is_on());
        drop(held);

        assert!(pick(Some(&picked)).is_ok() && is_on());
        assert_eq!(rig.warnings(), []);
        rig.refresh(Trigger::SettingsChange).await;
        assert_eq!((rig.calls()[1], rig.searches()), (1, 0));
        // Later, a failed reset or a cancelled picker changes nothing.
        let saved = fs::read(rig.choices_file()).unwrap();
        assert!(!pick(None).is_ok() && is_on());
        let held = hold(&rig.choices_file());
        assert!(!rig.core.reset(codex, None).0.is_ok() && is_on());
        drop(held);
        assert_eq!(fs::read(rig.choices_file()).unwrap(), saved);
        assert!(rig.core.reset(codex, None).0.is_ok());
        assert_ne!(fs::read(rig.choices_file()).unwrap(), saved);
        rig.refresh(Trigger::SettingsChange).await;
        assert_eq!(rig.calls()[1], 1, "moving alone does not query");
        // There is nothing to reset for a service that is off.
        shown::show(rig.update(connect(codex, false)));
        assert!(!rig.core.reset(codex, None).0.is_ok());
        assert_eq!(rig.choices(), Vec::<String>::new());
    }

    /// A user who answers every question the same way.
    struct User<'a> {
        agrees: bool,
        picks: Option<PathBuf>,
        /// Happens while the user looks at a question.
        meanwhile: &'a dyn Fn(),
        asked: std::cell::RefCell<Vec<&'static str>>,
    }

    impl<'a> User<'a> {
        fn new(agrees: bool, picks: Option<&PathBuf>) -> Self {
            Self {
                agrees,
                picks: picks.cloned(),
                meanwhile: &|| {},
                asked: Default::default(),
            }
        }
        fn asked(&self) -> Vec<&'static str> {
            self.asked.take()
        }
    }

    impl Dialogs for User<'_> {
        fn agrees_to_replace(&self) -> bool {
            self.asked.borrow_mut().push("replace");
            (self.meanwhile)();
            self.agrees
        }
        fn pick(&self, _: CliKind, searched: bool) -> Option<PathBuf> {
            let question = if searched { "offer" } else { "pick" };
            self.asked.borrow_mut().push(question);
            self.picks.clone()
        }
        fn show(&self, change: Change) {
            shown::show(change);
        }
    }

    fn notice(result: &ChoiceResult) -> Value {
        serde_json::to_value(result).unwrap()["notice"].clone()
    }

    #[tokio::test]
    async fn a_click_on_connect_searches_offers_and_connects_in_one_go() {
        let kind = CliKind::Codex;
        let fakes = || [0; 3].map(|_| Fake::new(used(37.0)));
        let rig = Rig::on(Pc::new("ask-none"), r#"{"schemaVersion":1}"#, fakes());
        let picked = rig.pc.root().join(r"bin\codex.exe");
        rig.pc.install(&picked);
        let click =
            |user: &User, pick| (rig.core).connect_asking(ServiceId::Codex, pick, user, absent);
        let is_on = || rig.core.settings().enabled_services.codex;

        // Not found and nothing picked: off, with the reason, and nothing is left to wait for.
        let user = User::new(true, None);
        let result = click(&user, false);
        assert_eq!(
            (user.asked(), notice(&result)),
            (vec!["offer"], json!("missingCli"))
        );
        assert!(!result.is_ok() && !is_on() && !rig.choices_file().exists());
        assert_eq!((rig.setup(), rig.warnings()), (Value::Null, vec![]));
        // The picker was opened directly and closed again: no reason to complain.
        let result = click(&user, true);
        assert_eq!((user.asked(), notice(&result)), (vec!["pick"], Value::Null));
        // What was picked cannot be used.
        let user = User::new(true, Some(&rig.file));
        assert_eq!(notice(&click(&user, false)), json!("pathChanged"));
        assert!(!is_on());

        let user = User::new(true, Some(&picked));
        assert!(click(&user, false).is_ok() && is_on());
        assert!(!rig.core.settings().auto_refresh.codex);
        rig.refresh(Trigger::SettingsChange).await;
        assert_eq!(rig.calls(), [0, 1, 0]);

        // It is found: nobody is asked.
        let rig = Rig::new("ask-found", r#"{"schemaVersion":1}"#);
        let user = User::new(false, None);
        let result = (rig.core).connect_asking(ServiceId::Codex, false, &user, absent);
        assert!(result.is_ok() && user.asked().is_empty());
        // Moving it: searched for again, or picked. Neither of them queries.
        rig.refresh(Trigger::SettingsChange).await;
        let picked = rig.pc.root().join(r"bin\codex.exe");
        rig.pc.install(&picked);
        for (pick, kind_of) in [(true, "manual"), (false, "codexNpm")] {
            let user = User::new(false, Some(&picked));
            let result = rig.core.relocate_asking(kind, pick, &user, absent);
            let result = serde_json::to_value(result).unwrap();
            assert_eq!(result["installation"], json!(kind_of));
            rig.refresh(Trigger::SettingsChange).await;
        }
        assert_eq!(rig.calls(), [0, 1, 0]);
        // Cancelled: the connection and its location stay.
        let saved = fs::read(rig.choices_file()).unwrap();
        let _ = rig
            .core
            .relocate_asking(kind, true, &User::new(false, None), absent);
        assert!(rig.core.settings().enabled_services.codex);
        assert_eq!(fs::read(rig.choices_file()).unwrap(), saved);
    }

    #[tokio::test]
    async fn nothing_is_asked_or_searched_while_nothing_can_be_saved() {
        let rig = Rig::new("ask-unsaved", r#"{"schemaVersion":1}"#);
        rig.seed_choices("{");
        let held = hold(&rig.file);
        drop(held);
        let mut readonly = fs::metadata(&rig.file).unwrap().permissions();
        readonly.set_readonly(true);
        fs::set_permissions(&rig.file, readonly.clone()).unwrap();
        for pick in [false, true] {
            let user = User::new(true, None);
            let result = (rig.core).connect_asking(ServiceId::Codex, pick, &user, absent);
            assert!(!result.is_ok() && user.asked().is_empty());
            assert_eq!((rig.searches(), rig.calls()), (0, [0; 3]));
            assert!(rig.warnings().contains(&SaveWarning::Failed));
        }
        #[allow(clippy::permissions_set_readonly_false)] // Only Windows here.
        readonly.set_readonly(false);
        fs::set_permissions(&rig.file, readonly).unwrap();
        assert_eq!(fs::read_to_string(rig.choices_file()).unwrap(), "{");
    }

    #[tokio::test]
    async fn damaged_locations_are_replaced_only_after_the_user_agrees() {
        let kind = CliKind::Codex;
        let both_on = r#"{"schemaVersion":1,"enabledServices":{"codex":true,"antigravity":true}}"#;
        let off = r#"{"schemaVersion":1}"#;
        for (name, settings) in [("agree-off", off), ("agree-on", both_on)] {
            let rig = Rig::new(name, settings);
            let was_on = settings == both_on;
            let act = |user: &User, pick| match was_on {
                false => (rig.core).connect_asking(ServiceId::Codex, pick, user, absent),
                true => rig.core.relocate_asking(kind, pick, user, absent),
            };
            let is_on = || rig.core.settings().enabled_services.codex;
            let text = || fs::read_to_string(rig.choices_file()).unwrap();
            rig.seed_choices("{");
            // Whatever happens by itself leaves the file alone.
            for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
                rig.refresh(trigger).await;
            }
            assert_eq!(text(), "{");
            let calls = rig.calls();

            // First question answered with no; second one cancelled; the file is locked.
            for pick in [false, true] {
                let user = User::new(false, None);
                assert!(!act(&user, pick).is_ok());
                assert_eq!(
                    (user.asked(), is_on(), text().as_str()),
                    (vec!["replace"], was_on, "{")
                );
            }
            let user = User::new(true, None);
            assert!(!act(&user, true).is_ok());
            assert_eq!(
                (user.asked(), text().as_str()),
                (vec!["replace", "pick"], "{")
            );
            let mut user = User::new(true, None);
            let held = std::cell::RefCell::new(None);
            let lock = || drop(held.replace(Some(hold(&rig.choices_file()))));
            user.meanwhile = &lock;
            assert!(!act(&user, false).is_ok());
            drop(held.take());
            assert_eq!((is_on(), text().as_str()), (was_on, "{"));
            // Somebody else repairs it while the question is open.
            let mut user = User::new(true, None);
            let repair = || rig.seed_choices(TWO_CHOICES);
            user.meanwhile = &repair;
            assert!(!act(&user, false).is_ok());
            assert_eq!(is_on(), was_on);
            if was_on {
                assert_eq!(text(), TWO_CHOICES);
            } else {
                // Readable again, so what belongs to no connection is cleaned up as always.
                assert!(!rig.choices_file().exists());
            }

            rig.seed_choices("{");
            look(&rig.core);
            let user = User::new(true, None);
            assert!(act(&user, false).is_ok() && is_on());
            assert_eq!(user.asked(), ["replace"]);
            assert_eq!(rig.choices(), ["codex"]);
            assert_eq!(
                rig.calls(),
                calls,
                "moving or connecting alone runs nothing yet"
            );
            // It is an ordinary file now: the second service only adds its own location.
            let agy = rig.pc.root().join(r"local\agy\bin\agy.exe");
            rig.pc.install(&agy);
            let user = User::new(false, None);
            let result = match was_on {
                false => (rig.core).connect_asking(ServiceId::Antigravity, false, &user, absent),
                true => (rig.core).relocate_asking(CliKind::Antigravity, false, &user, absent),
            };
            assert!(result.is_ok() && user.asked().is_empty());
            assert_eq!(rig.choices(), ["antigravity", "codex"]);
        }
    }

    #[tokio::test]
    async fn damaged_locations_after_a_recovery_wait_for_the_choice() {
        let rig = Rig::new("agree-recovery", "{");
        rig.seed_choices("{");
        let user = User::new(true, None);
        // The damaged settings are replaced first; the locations are not touched for that.
        let result = (rig.core).connect_asking(ServiceId::Codex, false, &user, absent);
        assert!(result.is_ok() && user.asked().is_empty());
        rig.refresh(Trigger::Manual).await;
        let waits = json!({ "codex": "chooseRequired" });
        assert_eq!((rig.setup(), rig.calls()), (waits.clone(), [0; 3]));
        let _ = rig
            .core
            .relocate_asking(CliKind::Codex, true, &user, absent);
        assert_eq!(
            (user.asked(), rig.setup()),
            (vec!["replace", "pick"], Value::Null)
        );
        // Whoever cancels does not want the connection. It is off, and nothing is unsaved.
        assert!(!rig.core.settings().enabled_services.codex);
        assert_eq!(rig.warnings(), [SaveWarning::CliChoiceRemains]);
        assert_eq!(fs::read_to_string(rig.choices_file()).unwrap(), "{");

        let picked = rig.pc.root().join(r"bin\codex.exe");
        rig.pc.install(&picked);
        let user = User::new(true, Some(&picked));
        assert!(rig
            .core
            .connect_asking(ServiceId::Codex, true, &user, absent)
            .is_ok());
        rig.refresh(Trigger::SettingsChange).await;
        assert_eq!((rig.setup(), rig.calls()), (Value::Null, [0, 1, 0]));
    }

    #[tokio::test]
    async fn a_stop_that_cannot_be_saved_holds_and_is_told_until_it_is_settled() {
        const STOP: SaveWarning = SaveWarning::AutoRefreshStopSessionOnly;
        let child = Err(FetchError::UnexpectedChild);
        let login = Err(FetchError::AuthRequired);
        let start = |name: &str| {
            let fakes = [Fake::new(used(1.0)), Fake::new(login), Fake::new(child)];
            Rig::with(name, ALL_ON, fakes)
        };
        let later = |rig: &Rig| {
            let ten = 600_000;
            rig.ahead
                .fetch_add(ten, std::sync::atomic::Ordering::SeqCst);
        };

        let rig = start("stop-both");
        let held = hold(&rig.file);
        rig.refresh(Trigger::Scheduled).await;
        assert_eq!(rig.warnings(), [STOP], "once for both");
        for _ in 0..2 {
            later(&rig);
            rig.refresh(Trigger::Scheduled).await;
        }
        assert_eq!(
            rig.calls()[1..],
            [1, 1],
            "not saved, but stopped all the same"
        );
        assert!(!rig.core.state().1.settings.auto_refresh.antigravity);
        drop(held);
        // Saving something else settles neither of them.
        shown::show(rig.update(json!({ "barCompact": true })));
        assert_eq!(rig.warnings(), [STOP]);
        // One of them is saved: the other one is still told. A success alone does not start the
        // automatic refresh of the second one again.
        rig.fakes[1].set(used(37.0));
        later(&rig);
        rig.refresh(Trigger::Manual).await;
        let disk: Value = serde_json::from_slice(&fs::read(&rig.file).unwrap()).unwrap();
        assert_eq!(
            disk["autoRefresh"]["antigravity"],
            json!(false),
            "saved now"
        );
        assert_eq!(rig.warnings(), []);

        let rig = start("stop-success");
        rig.fakes[1].set(used(37.0));
        let held = hold(&rig.file);
        rig.refresh(Trigger::Scheduled).await;
        rig.fakes[2].set(used(59.0));
        later(&rig);
        rig.refresh(Trigger::Manual).await;
        drop(held);
        assert_eq!(rig.warnings(), [STOP]);
        later(&rig);
        rig.refresh(Trigger::Scheduled).await;
        assert_eq!(rig.calls()[2], 2, "asked by the user only");
        shown::show(rig.update(json!({ "autoRefresh": { "antigravity": true } })));
        assert_eq!(rig.warnings(), []);
        later(&rig);
        rig.refresh(Trigger::Scheduled).await;
        assert_eq!(rig.calls()[2], 3);

        // Saved at once: no warning, and a restart changes nothing.
        let mut rig = start("stop-saved");
        rig.refresh(Trigger::Scheduled).await;
        assert_eq!(rig.warnings(), []);
        rig.restart();
        for _ in 0..2 {
            later(&rig);
            rig.refresh(Trigger::Scheduled).await;
        }
        assert_eq!(rig.calls()[1..], [1, 1]);
        let view = rig.core.state().1;
        assert!(view.runtime.retry_requires_user.codex);
        assert!(!view.runtime.retry_requires_user.antigravity);
        assert!(!view.settings.auto_refresh.antigravity);
    }

    #[test]
    fn settling_the_startup_entry_shows_what_is_there_afterwards() {
        let rig = Rig::new("note-run", r#"{"schemaVersion":1}"#);
        let run = |rig: &Rig| rig.shown().0["settings"]["runState"].clone();
        let conflict = Err(SettingsError::RunConflict);
        let _ = rig.core.note_run(conflict, || Ok(RunEntry::Other));
        assert_eq!(
            (run(&rig), rig.warnings()),
            (json!("conflict"), vec![SaveWarning::Failed])
        );
        assert!(!rig.core.settings().auto_launch);
        let _ = rig.core.note_run(Ok(()), || Ok(RunEntry::Own));
        assert_eq!((run(&rig), rig.warnings()), (json!("on"), vec![]));
        assert!(rig.core.settings().auto_launch);
        let _ = rig.core.note_run(Ok(()), absent);
        assert_eq!((run(&rig), rig.warnings()), (json!("off"), vec![]));
    }

    #[tokio::test]
    async fn after_a_recovery_only_the_first_sync_looks_for_the_cli() {
        for restart in [false, true] {
            let mut rig = Rig::new(&format!("discover-{restart}"), "{");
            rig.seed_choices(TWO_CHOICES);
            shown::show(rig.update(connect(CliKind::Codex, true)));
            assert_eq!(rig.setup(), json!({ "codex": "discoverOnce" }));
            for _ in 0..2 {
                rig.refresh(Trigger::SettingsChange).await;
                rig.refresh(Trigger::Scheduled).await;
                assert_eq!((rig.searches(), rig.calls()), (0, [0; 3]));
                if restart {
                    rig.restart();
                }
            }
            rig.refresh(Trigger::Manual).await;
            assert_eq!((rig.searches(), rig.calls()), (1, [0, 1, 0]));
            assert_eq!(rig.setup(), Value::Null);
            let saved = fs::read_to_string(rig.choices_file()).unwrap();
            assert!(saved.contains("codexNpm") && !saved.contains("gone"));
            rig.rest();
            for trigger in [Trigger::Manual, Trigger::Scheduled] {
                rig.refresh(trigger).await;
            }
            assert_eq!((rig.searches(), rig.calls()), (1, [0, 2, 0]));
        }
    }

    #[tokio::test]
    async fn a_first_sync_that_finds_nothing_waits_for_the_user() {
        let fakes = [0; 3].map(|_| Fake::new(used(37.0)));
        let mut rig = Rig::on(Pc::new("discover-none"), "{", fakes);
        rig.seed_choices(TWO_CHOICES);
        shown::show(rig.update(connect(CliKind::Codex, true)));
        rig.refresh(Trigger::Manual).await;
        let waits = json!({ "codex": "chooseRequired" });
        for round in 0..2 {
            assert_eq!(rig.setup(), waits);
            let (sent, _) = rig.shown();
            let codex = &sent["snapshot"]["services"]["codex"];
            assert_eq!(codex["errorCode"], json!("missingCli"), "{round}");
            assert_eq!(sent["settings"]["cliSetup"], waits);
            rig.restart();
            for trigger in [Trigger::Manual, Trigger::Scheduled] {
                rig.refresh(trigger).await;
            }
            assert_eq!((rig.searches(), rig.calls()), (0, [0; 3]));
        }
        let picked = rig.pc.root().join(r"bin\codex.exe");
        rig.pc.install(&picked);
        let user = User::new(true, Some(&picked));
        assert!(rig
            .core
            .relocate_asking(CliKind::Codex, true, &user, absent)
            .is_ok());
        rig.refresh(Trigger::SettingsChange).await;
        assert_eq!((rig.setup(), rig.calls()), (Value::Null, [0; 3]));
        rig.refresh(Trigger::Manual).await;
        assert_eq!(rig.calls(), [0, 1, 0]);
    }

    #[tokio::test]
    async fn an_interrupted_first_sync_never_runs_what_was_there_before() {
        // The step before the search cannot be saved: no search.
        let mut rig = Rig::new("discover-step", "{");
        rig.seed_choices(TWO_CHOICES);
        shown::show(rig.update(connect(CliKind::Codex, true)));
        let held = hold(&rig.file);
        rig.refresh(Trigger::Manual).await;
        assert_eq!((rig.searches(), rig.calls()), (0, [0; 3]));
        assert_eq!(rig.warnings(), [SaveWarning::ResumeSessionOnly]);
        drop(held);
        assert_eq!(rig.setup(), json!({ "codex": "discoverOnce" }));

        // The new location cannot be saved: found, but not run, and no longer connected.
        let held = hold(&rig.choices_file());
        rig.refresh(Trigger::Manual).await;
        assert_eq!((rig.searches(), rig.calls()), (1, [0; 3]));
        assert!(rig.warnings().contains(&SaveWarning::Failed));
        drop(held);
        rig.restart();
        rig.refresh(Trigger::Manual).await;
        assert_eq!((rig.searches(), rig.calls()), (0, [0; 3]));
        assert_eq!(rig.setup(), Value::Null);
        assert!(!rig.core.settings().enabled_services.codex);
    }

    fn on_disk(rig: &Rig) -> Value {
        serde_json::from_slice(&fs::read(&rig.file).unwrap()).unwrap()
    }

    /// Which services the file says are on.
    fn disk_flags(rig: &Rig) -> [bool; 3] {
        let saved = on_disk(rig);
        ServiceId::ALL.map(|id| saved["enabledServices"][id.key()] == json!(true))
    }

    #[tokio::test]
    async fn old_settings_that_come_back_connect_nothing() {
        let rig = Rig::new("comes-back", ALL_ON);
        rig.refresh(Trigger::Scheduled).await;
        shown::show(rig.update(connect(CliKind::Codex, false)));
        assert_eq!(disk_flags(&rig), [true, false, true]);
        // Another program brings the old file back, with something of its own in it.
        let old = ALL_ON.replacen('{', r#"{"barCompact":true,"#, 1);
        fs::write(&rig.file, &old).unwrap();
        poll(&rig.core).await;
        assert_eq!(disk_flags(&rig), [true, false, true]);
        assert_eq!(on_disk(&rig)["barCompact"], json!(true));
        assert!(rig.core.settings().bar_compact);
        rig.assert_codex_is_gone();
        assert_eq!(rig.warnings(), []);
        // The same while the file cannot be replaced for a moment: it is told again.
        fs::write(&rig.file, &old).unwrap();
        let held = hold(&rig.file);
        rig.ahead
            .fetch_add(3_600_000, std::sync::atomic::Ordering::SeqCst);
        rig.refresh(Trigger::Manual).await;
        assert_eq!(rig.warnings(), [SaveWarning::SwitchSessionOnly]);
        assert_eq!(rig.calls()[1], 1, "not the one that was ended");
        assert_eq!(rig.calls()[2], 2, "but the others");
        drop(held);
        look(&rig.core);
        assert_eq!((rig.warnings(), disk_flags(&rig)[1]), (vec![], false));

        // It was ended by the other program itself this time.
        let mut off = on_disk(&rig);
        off["enabledServices"]["antigravity"] = json!(false);
        fs::write(&rig.file, off.to_string()).unwrap();
        look(&rig.core);
        fs::write(&rig.file, &old).unwrap();
        look(&rig.core);
        assert_eq!(disk_flags(&rig), [true, false, false]);
    }

    #[tokio::test]
    async fn missing_settings_are_not_made_again_by_themselves() {
        let mut rig = Rig::new("missing", ALL_ON);
        rig.refresh(Trigger::Scheduled).await;
        let held = hold(&rig.file);
        shown::show(rig.update(connect(CliKind::Codex, false)));
        drop(held);
        let calls = rig.calls();
        fs::remove_file(&rig.file).unwrap();
        for trigger in [Trigger::Manual, Trigger::Scheduled, Trigger::Poll] {
            rig.ahead
                .fetch_add(3_600_000, std::sync::atomic::Ordering::SeqCst);
            rig.refresh(trigger).await;
            assert!(!rig.file.exists(), "{trigger:?}");
            assert_eq!(rig.warnings(), [SaveWarning::SwitchSessionOnly]);
        }
        rig.assert_codex_is_gone();
        assert_eq!(rig.calls()[1], calls[1]);
        // A change by the user saves it all in one go.
        shown::show(rig.update(json!({ "barLocked": true })));
        assert_eq!((disk_flags(&rig)[1], rig.warnings()), (false, vec![]));
        assert_eq!(on_disk(&rig)["barLocked"], json!(true));

        fs::remove_file(&rig.file).unwrap();
        rig.restart();
        let calls = rig.calls();
        rig.refresh(Trigger::Scheduled).await;
        assert!(!rig.file.exists());
        assert_eq!((rig.calls(), rig.warnings()), (calls, vec![]));
        assert_eq!(rig.core.settings().enabled_services.flags(), [false; 3]);
    }

    #[tokio::test]
    async fn two_unsaved_ends_do_not_hold_up_the_third_service() {
        for alone in [None, Some(true), Some(false)] {
            let rig = Rig::new(&format!("two-ends-{alone:?}"), ALL_ON);
            rig.refresh(Trigger::Scheduled).await;
            deny(rig.file.parent().unwrap(), "(WD)");
            for kind in TWO_CLIS {
                shown::show(rig.update(connect(kind, false)));
            }
            poll(&rig.core).await;
            assert_eq!(rig.calls(), [1; 3], "nothing at all may be asked");
            allow_again(rig.file.parent().unwrap());
            // Readable again, but somebody has it open: only the two stay off.
            let held = hold(&rig.file);
            poll(&rig.core).await;
            assert_eq!(rig.calls(), [2, 1, 1]);
            assert_eq!(rig.warnings(), [SaveWarning::SwitchSessionOnly]);
            assert_eq!(disk_flags(&rig), [true; 3]);
            if let Some(cancels) = alone {
                // One of them is connected again, or nearly. The other one is still unsaved.
                let picked = rig.pc.root().join(r"bin\codex.exe");
                rig.pc.install(&picked);
                let user = User::new(true, (!cancels).then_some(&picked));
                let codex = ServiceId::Codex;
                let result = rig.core.connect_asking(codex, true, &user, absent);
                assert!(!result.is_ok(), "it cannot be saved");
                assert!(rig.warnings().contains(&SaveWarning::SwitchSessionOnly));
                drop(held);
                let result = rig.core.connect_asking(codex, true, &user, absent);
                assert_eq!(result.is_ok(), !cancels);
                assert_eq!(disk_flags(&rig), [true, !cancels, false]);
            } else {
                drop(held);
                let plan = rig.core.prepare_query(Trigger::Poll, ALL_SERVICES);
                assert_eq!(disk_flags(&rig), [true, false, false], "before any query");
                assert_eq!(plan.permits.len(), 1);
            }
            assert_eq!(rig.warnings(), []);
        }
    }

    #[tokio::test]
    async fn only_the_very_step_that_was_saved_goes_on_after_a_recovery() {
        for id in ServiceId::ALL {
            // Two ends are unsaved when the file is damaged. One service is connected.
            let mut rig = Rig::new(&format!("recovers-{}", id.key()), ALL_ON);
            rig.refresh(Trigger::Scheduled).await;
            let calls = rig.calls();
            let held = hold(&rig.file);
            shown::show(
                rig.update(json!({ "enabledServices": { "claude": false, "codex": false } })),
            );
            drop(held);
            fs::write(&rig.file, "{").unwrap();
            look(&rig.core);
            assert_eq!(rig.warnings(), [SaveWarning::SwitchSessionOnly]);
            let user = User::new(true, None);
            let result = rig.core.connect_asking(id, false, &user, absent);
            assert!(result.is_ok(), "{id:?}");
            assert_eq!(disk_flags(&rig), only(id));
            assert_eq!(on_disk(&rig)["resumeRequired"], json!(true));
            assert_eq!(rig.warnings(), []);
            rig.refresh(Trigger::Scheduled).await;
            assert_eq!(rig.calls(), calls);
            let Some(kind) = id.cli() else {
                continue;
            };
            let waits = json!({ kind.key(): "discoverOnce" });
            assert_eq!(rig.setup(), waits);
            let saved = fs::read(&rig.file).unwrap();
            // The step is gone or another one: that is not what was saved for this connection,
            // and it is none again when the same step comes back.
            for other in [json!({}), json!({ kind.key(): "chooseRequired" })] {
                rig.restart();
                fs::write(&rig.file, "{").unwrap();
                look(&rig.core);
                assert!(rig.core.connect_asking(id, false, &user, absent).is_ok());
                let mut changed = on_disk(&rig);
                changed["cliSetup"] = other;
                fs::write(&rig.file, changed.to_string()).unwrap();
                look(&rig.core);
                assert_eq!(disk_flags(&rig), NO_SERVICE);
                fs::write(&rig.file, &saved).unwrap();
                look(&rig.core);
                assert_eq!((disk_flags(&rig), rig.warnings()), (NO_SERVICE, vec![]));
            }
        }
    }

    #[tokio::test]
    async fn a_recovery_that_stops_half_way_connects_nothing() {
        // Lets the first of the two saves pass, which looks at the file twice.
        fn fail_later(file: PathBuf, left: usize) {
            let path = file.clone();
            let act = move || match left {
                0 => deny(path.parent().unwrap(), "(WD)"),
                _ => fail_later(path, left - 1),
            };
            BEFORE_WRITE.set(Some((file, Box::new(act))));
        }
        for first in [false, true] {
            let mut rig = Rig::new(&format!("half-way-{first}"), ALL_ON);
            fs::write(&rig.file, "{").unwrap();
            look(&rig.core);
            fail_later(rig.file.clone(), if first { 0 } else { 2 });
            let user = User::new(true, None);
            let codex = ServiceId::Codex;
            let result = rig.core.connect_asking(codex, false, &user, absent);
            BEFORE_WRITE.set(None);
            assert!(!result.is_ok());
            assert!(!rig.core.settings().enabled_services.codex);
            allow_again(rig.file.parent().unwrap());
            if first {
                assert_eq!(fs::read(&rig.file).unwrap(), b"{");
            } else {
                assert_eq!(disk_flags(&rig), NO_SERVICE);
                assert_eq!(on_disk(&rig)["resumeRequired"], json!(true));
            }
            rig.restart();
            rig.refresh(Trigger::Manual).await;
            assert_eq!((rig.calls(), rig.searches()), ([0; 3], 0));
        }
    }

    /// Answers the file dialog with whatever this returns.
    struct Picks<'a>(&'a dyn Fn() -> Option<PathBuf>);

    impl Dialogs for Picks<'_> {
        fn agrees_to_replace(&self) -> bool {
            true
        }
        fn pick(&self, _: CliKind, _: bool) -> Option<PathBuf> {
            (self.0)()
        }
        fn show(&self, change: Change) {
            shown::show(change);
        }
    }

    #[tokio::test]
    async fn an_end_waits_for_the_dialog_only_if_that_is_about_the_same_service() {
        for asks_meanwhile in [false, true] {
            let rig = Rig::new(&format!("dialog-{asks_meanwhile}"), ALL_ON);
            deny(rig.file.parent().unwrap(), "(WD)");
            for kind in TWO_CLIS {
                shown::show(rig.update(connect(kind, false)));
            }
            allow_again(rig.file.parent().unwrap());
            let picked = rig.pc.root().join(r"bin\codex.exe");
            rig.pc.install(&picked);
            let pick = || {
                // The other one has been saved before anybody was asked.
                assert_eq!(disk_flags(&rig), [true, true, false]);
                if asks_meanwhile {
                    // A query of the schedule knows nothing about the dialog.
                    let plan = rig.core.prepare_query(Trigger::Scheduled, ALL_SERVICES);
                    assert_eq!(plan.permits.len(), 1);
                    assert_eq!(disk_flags(&rig), [true, false, false]);
                }
                Some(picked.clone())
            };
            let codex = ServiceId::Codex;
            let result = rig.core.connect_asking(codex, true, &Picks(&pick), absent);
            assert!(result.is_ok());
            assert_eq!(disk_flags(&rig), [true, true, false]);
            assert_eq!(rig.warnings(), []);
        }
    }

    #[tokio::test]
    async fn a_connection_that_was_ended_during_the_dialog_does_not_come_back() {
        let rig = Rig::new("dialog-ends", r#"{"schemaVersion":1}"#);
        let picked = rig.pc.root().join(r"bin\codex.exe");
        rig.pc.install(&picked);
        let pick = || {
            shown::show(rig.update(connect(CliKind::Codex, false)));
            Some(picked.clone())
        };
        let codex = ServiceId::Codex;
        let result = rig.core.connect_asking(codex, true, &Picks(&pick), absent);
        assert!(!result.is_ok());
        assert!(!rig.core.settings().enabled_services.codex);
        assert_eq!(disk_flags(&rig), NO_SERVICE);
    }

    #[allow(clippy::permissions_set_readonly_false)] // Only Windows here.
    fn read_only(path: &std::path::Path, on: bool) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(on);
        fs::set_permissions(path, permissions).unwrap();
    }

    /// The user has chosen a program, but the connection could not be saved. Later another program
    /// connects the service in the file: what was chosen then is not used.
    #[tokio::test]
    async fn what_a_failed_connection_leaves_is_not_used_when_another_program_connects() {
        const OFF: &str = r#"{"schemaVersion":1}"#;
        const ON: &str = r#"{"schemaVersion":1,"enabledServices":{"codex":true}}"#;
        // Settings that cannot be replaced, and settings that were not there at the start.
        for i in 0..8 {
            let (missing, seen_early, searches) = (i & 1 != 0, i & 2 != 0, i & 4 != 0);
            let case = format!("left-{missing}-{seen_early}-{searches}");
            let mut rig = Rig::new(&case, OFF);
            let file = rig.file.clone();
            if missing {
                fs::remove_file(&file).unwrap();
                rig.restart();
            }
            let picked = rig.pc.root().join(r"bin\codex.exe");
            rig.pc.install(&picked);
            let path = file.clone();
            let block = move || match missing {
                true => fs::create_dir(&path).unwrap(),
                false => read_only(&path, true),
            };
            BEFORE_WRITE.set(Some((file.clone(), Box::new(block))));
            let pick = || Some(picked.clone());
            let codex = ServiceId::Codex;
            let result = (rig.core).connect_asking(codex, !searches, &Picks(&pick), absent);
            assert!(!result.is_ok(), "{case}");
            assert_eq!(
                rig.choices(),
                ["codex"],
                "{case}: nothing is left to test with"
            );
            match missing {
                true => fs::remove_dir(&file).unwrap(),
                false => read_only(&file, false),
            }
            fs::write(&file, ON).unwrap();
            if seen_early {
                read_only(&file, true);
                rig.refresh(Trigger::Manual).await;
                read_only(&file, false);
            }
            rig.refresh(Trigger::Manual).await;
            // After a refusal, only a change by the user gives saving another chance.
            shown::show(rig.update(json!({ "barCompact": true })));
            assert_eq!(rig.choices(), Vec::<String>::new(), "{case}");
        }
    }

    /// Everything of tokusa on this PC except the settings: names and contents.
    fn local_files(rig: &Rig) -> Vec<(std::ffi::OsString, Vec<u8>)> {
        let folder = fs::read_dir(rig.pc.root().join(r"local\tokusa")).unwrap();
        let mut files: Vec<_> = folder
            .map(|entry| entry.unwrap())
            .map(|entry| (entry.file_name(), fs::read(entry.path()).unwrap()))
            .collect();
        files.sort();
        files
    }

    #[tokio::test]
    async fn without_usable_settings_no_local_file_is_touched() {
        const OFF: &str = r#"{"schemaVersion":1}"#;
        for (name, state) in [
            ("corrupt", SettingsState::Corrupt),
            ("unsupported", SettingsState::Unsupported),
            ("unreadable", SettingsState::Unreadable),
            ("unavailable", SettingsState::Unavailable),
        ] {
            for restart in [false, true] {
                let mut rig = Rig::new(&format!("keep-{name}-{restart}"), ALL_ON);
                rig.seed_choices(TWO_CHOICES);
                let folder = rig.pc.root().join(r"local\tokusa");
                for file in [
                    "claude-limits.json",
                    "claude-limits.lock",
                    "claude-limits.1-0.tmp",
                    "cli-paths.1-0.tmp",
                ] {
                    fs::write(folder.join(file), "{}").unwrap();
                }
                let before = local_files(&rig);
                match state {
                    SettingsState::Corrupt => fs::write(&rig.file, "{").unwrap(),
                    SettingsState::Unsupported => {
                        fs::write(&rig.file, r#"{"schemaVersion":2}"#).unwrap()
                    }
                    SettingsState::Unreadable => {
                        fs::remove_file(&rig.file).unwrap();
                        fs::create_dir(&rig.file).unwrap();
                    }
                    _ => {
                        // It even says that everything is off.
                        fs::write(&rig.file, OFF).unwrap();
                        deny_adding(rig.file.parent().unwrap());
                    }
                }
                if restart {
                    rig.restart();
                }
                for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
                    rig.refresh(trigger).await;
                }
                look(&rig.core);
                if state != SettingsState::Corrupt {
                    shown::show(rig.update(connect(CliKind::Codex, false)));
                    shown::show(rig.update(connect(CliKind::Codex, true)));
                    let _ = rig.core.move_bar(BarPosition { x: 1, y: 2 }, absent);
                }
                let _ = rig.core.reset(CliKind::Codex, None);
                assert_eq!(rig.core.state().1.runtime.settings_state, state, "{name}");
                assert!(local_files(&rig) == before, "{name} {restart}");
                assert_eq!((rig.calls(), rig.searches()), ([0; 3], 0), "{name}");
                for warning in rig.warnings() {
                    assert!(!format!("{warning:?}").contains("Remains"), "{name}");
                }

                // Usable again: what is on is kept, what is off is cleaned up.
                if state == SettingsState::Unreadable {
                    fs::remove_dir(&rig.file).unwrap();
                } else if state == SettingsState::Unavailable {
                    allow_again(rig.file.parent().unwrap());
                }
                fs::write(&rig.file, ALL_ON).unwrap();
                rig.restart();
                rig.refresh(Trigger::Scheduled).await;
                assert_eq!(rig.choices(), ["antigravity", "codex"], "{name}");
                fs::write(&rig.file, OFF).unwrap();
                rig.refresh(Trigger::Scheduled).await;
                assert_eq!((rig.choices(), rig.warnings()), (vec![], vec![]), "{name}");
                assert!(!folder.join("claude-limits.json").exists(), "{name}");
            }
        }
    }

    #[tokio::test]
    async fn a_settled_location_that_is_gone_is_not_searched_for() {
        let pc = Pc::with_codex_installed("settled");
        let file = pc.root().join(r"roaming\tokusa\settings.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let ahead: Arc<std::sync::atomic::AtomicI64> = Arc::default();
        let start = || {
            let places = pc.places();
            let store = SettingsStore::load(Some(file.clone()), absent());
            let aggregator = UsageAggregator::with(
                [
                    Provider::NotConnected,
                    Provider::Cli(CliKind::Codex, places.clone()),
                    Provider::NotConnected,
                ],
                clock(&ahead),
            );
            Core::new(store, aggregator, places, limits_file(&pc))
        };
        let core = start();
        shown::show(core.update(&connect(CliKind::Codex, true), no_run, absent));
        query(&core, Trigger::SettingsChange).await;
        let codex = |core: &Core| json!(core.state().0)["services"]["codex"]["errorCode"].clone();
        assert_eq!(codex(&core), Value::Null);
        // Another installation is there, but nobody chose it.
        pc.move_codex();
        ahead.fetch_add(65_000, std::sync::atomic::Ordering::SeqCst);
        // After the restart the settings still hold the schedule back.
        for core in [core, start()] {
            for trigger in [Trigger::Manual, Trigger::Scheduled] {
                let before = searches(&core.places);
                query(&core, trigger).await;
                assert_eq!(codex(&core), json!("pathChanged"));
                assert_eq!(searches(&core.places), before);
            }
        }
    }

    /// The app as it starts on `pc`, with the part that reads the numbers of Claude.
    struct ClaudeApp {
        core: Core,
        settings: PathBuf,
        json: PathBuf,
    }

    impl ClaudeApp {
        fn start(pc: &Pc) -> Self {
            let settings = pc.root().join(r"roaming\tokusa\settings.json");
            let claude = limits_file(pc);
            let aggregator = UsageAggregator::with(
                [
                    Provider::Claude(claude.clone()),
                    Provider::NotConnected,
                    Provider::NotConnected,
                ],
                now_ms,
            );
            let store = SettingsStore::load(Some(settings.clone()), absent());
            Self {
                core: Core::new(store, aggregator, pc.places(), claude),
                settings,
                json: pc.root().join(r"local\tokusa\claude-limits.json"),
            }
        }
        /// What `main` does at the start, on schedule and for a manual sync.
        async fn refresh(&self, trigger: Trigger) {
            query(&self.core, trigger).await;
            if trigger == Trigger::Scheduled {
                poll(&self.core).await;
            }
            self.core.settle();
        }
        async fn connect(&self, on: bool) {
            let patch = json!({ "enabledServices": { "claude": on } });
            shown::show(self.core.update(&patch, no_run, absent));
            query(&self.core, Trigger::SettingsChange).await;
        }
        fn warnings(&self) -> Vec<SaveWarning> {
            self.core.state().1.runtime.save_warning
        }
        /// The share of the five hours on screen, and the status. `None` if there is no card.
        fn card(&self) -> Option<(Option<f64>, Value)> {
            let sent = json!(self.core.state().0);
            let card = sent["services"].get("claude")?;
            Some((
                card["fiveHour"]["usedPercent"].as_f64(),
                card["status"].clone(),
            ))
        }
        /// Keeps others from replacing or removing the file.
        fn hold(&self) -> fs::File {
            use std::os::windows::fs::OpenOptionsExt;
            let mut open = fs::OpenOptions::new();
            open.read(true).share_mode(3).open(&self.json).unwrap()
        }
    }

    fn claude_pc(name: &str, settings: &str) -> Pc {
        let pc = Pc::new(name);
        fs::create_dir_all(pc.root().join(r"roaming\tokusa")).unwrap();
        fs::write(pc.root().join(r"roaming\tokusa\settings.json"), settings).unwrap();
        pc
    }

    /// One answer of Claude Code, received `ago_ms` ago.
    fn record(pc: &Pc, used: f64, ago_ms: i64) -> PublishResult {
        limits_file(pc).publish_if_newer(MinimalLimits {
            five_hour: Some(Limit {
                used_pct: used,
                resets_at_sec: now_ms() / 1000 + 3600,
            }),
            seven_day: None,
            observed_at_ms: now_ms() - ago_ms,
        })
    }

    const CLAUDE_ON: &str = r#"{"schemaVersion":1,"enabledServices":{"claude":true}}"#;

    #[tokio::test]
    async fn claude_is_read_from_the_connection_to_the_disconnection() {
        let pc = claude_pc("claude-life", r#"{"schemaVersion":1}"#);
        let app = ClaudeApp::start(&pc);
        for trigger in [Trigger::Scheduled, Trigger::Manual] {
            app.refresh(trigger).await;
        }
        assert_eq!(record(&pc, 1.0, 0), PublishResult::NotConnected);
        assert!(!pc.root().join(r"local\tokusa").exists());

        app.connect(true).await;
        assert_eq!(app.card(), Some((None, json!("idle"))));
        assert_eq!(record(&pc, 41.0, 0), PublishResult::Published);
        poll(&app.core).await;
        assert_eq!(app.card(), Some((Some(41.0), json!("ok"))));

        // The app starts again: the connection, and with it the last value, is still there.
        let app = ClaudeApp::start(&pc);
        app.refresh(Trigger::Scheduled).await;
        assert_eq!(app.card(), Some((Some(41.0), json!("ok"))));

        app.connect(false).await;
        assert_eq!((app.card(), app.warnings()), (None, vec![]));
        assert!(!app.json.exists());
        assert_eq!(record(&pc, 42.0, 0), PublishResult::NotConnected);
        app.connect(true).await;
        assert_eq!(record(&pc, 41.0, 5000), PublishResult::NotNewer);
        app.refresh(Trigger::Manual).await;
        assert_eq!(app.card(), Some((None, json!("idle"))));
    }

    #[tokio::test]
    async fn a_file_that_remains_is_reported_until_it_is_gone() {
        for (name, retry) in [
            ("remains-start", None),
            ("remains-schedule", Some(Trigger::Scheduled)),
            ("remains-sync", Some(Trigger::Manual)),
            ("remains-settings", Some(Trigger::SettingsChange)),
        ] {
            let pc = claude_pc(name, CLAUDE_ON);
            let mut app = ClaudeApp::start(&pc);
            app.refresh(Trigger::Manual).await;
            record(&pc, 77.0, 0);
            app.refresh(Trigger::Scheduled).await;
            assert_eq!(app.card(), Some((Some(77.0), json!("ok"))));

            let held = app.hold();
            app.connect(false).await;
            let remains = vec![SaveWarning::ClaudeFileRemains];
            assert_eq!((app.card(), app.warnings()), (None, remains.clone()));
            // The state of this run only: it is not part of the settings.
            let saved = fs::read_to_string(&app.settings).unwrap();
            assert!(!saved.contains("emains"), "{saved}");

            // Not yet possible, neither now nor after a restart.
            app.refresh(Trigger::Manual).await;
            assert_eq!(app.warnings(), remains);
            app = ClaudeApp::start(&pc);
            app.refresh(Trigger::Scheduled).await;
            poll(&app.core).await;
            assert_eq!((app.card(), app.warnings()), (None, remains));
            let (snapshot, view) = app.core.state();
            let sent = json!({ "snapshot": snapshot, "settings": view }).to_string();
            assert!(!sent.contains(r#""usedPercent":77"#), "{sent}");
            assert!(app.json.exists());

            drop(held);
            match retry {
                None => {
                    app = ClaudeApp::start(&pc);
                    app.refresh(Trigger::Scheduled).await;
                }
                Some(Trigger::SettingsChange) => {
                    let patch = json!({ "barLocked": true });
                    shown::show(app.core.update(&patch, no_run, absent));
                }
                Some(trigger) => app.refresh(trigger).await,
            }
            assert_eq!(app.warnings(), [], "{name}");
            assert!(!app.json.exists(), "{name}");
        }
    }

    #[tokio::test]
    async fn connecting_again_ends_the_warning_but_not_with_old_numbers() {
        let pc = claude_pc("remains-again", CLAUDE_ON);
        let app = ClaudeApp::start(&pc);
        app.refresh(Trigger::Manual).await;
        record(&pc, 77.0, 0);
        let held = app.hold();
        app.connect(false).await;
        let remains = SaveWarning::ClaudeFileRemains;
        assert_eq!(app.warnings(), [remains]);

        // Its file cannot begin anew: there is no connection.
        app.connect(true).await;
        assert_eq!(app.warnings(), [SaveWarning::Failed, remains]);
        for trigger in [Trigger::Scheduled, Trigger::Manual] {
            app.refresh(trigger).await;
            poll(&app.core).await;
            assert_eq!(app.card(), None);
        }
        drop(held);
        app.refresh(Trigger::Manual).await;
        assert!(!app.json.exists());
        assert_eq!(app.warnings(), [SaveWarning::Failed]);

        app.connect(true).await;
        assert_eq!(app.warnings(), []);
        assert_eq!(fs::read(&app.json).unwrap(), b"{}");
        assert_eq!(app.card(), Some((None, json!("idle"))));
        assert_eq!(record(&pc, 77.0, 5000), PublishResult::NotNewer);
        assert_eq!(record(&pc, 78.0, 0), PublishResult::Published);
        app.refresh(Trigger::Scheduled).await;
        assert_eq!(app.card(), Some((Some(78.0), json!("ok"))));
    }

    #[tokio::test]
    async fn the_warning_stands_next_to_the_others() {
        use std::os::windows::fs::OpenOptionsExt;
        let pc = claude_pc("remains-more", CLAUDE_ON);
        let app = ClaudeApp::start(&pc);
        app.refresh(Trigger::Manual).await;
        let held = app.hold();
        let mut open = fs::OpenOptions::new();
        let settings = open.read(true).share_mode(1).open(&app.settings).unwrap();
        app.connect(false).await;
        let both = [
            SaveWarning::SwitchSessionOnly,
            SaveWarning::ClaudeFileRemains,
        ];
        assert_eq!((app.card(), app.warnings()), (None, both.to_vec()));
        // Each one ends for its own reason.
        drop(held);
        app.refresh(Trigger::Scheduled).await;
        assert_eq!(app.warnings(), [SaveWarning::SwitchSessionOnly]);
        drop(settings);
    }

    #[tokio::test]
    async fn a_link_in_place_of_the_file_is_reported_and_kept() {
        let pc = claude_pc("remains-link", r#"{"schemaVersion":1}"#);
        let app = ClaudeApp::start(&pc);
        let target = pc.root().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("mine.txt"), "keep").unwrap();
        crate::providers::process_tests::junction(&app.json, &target);
        for trigger in [Trigger::Scheduled, Trigger::Manual] {
            app.refresh(trigger).await;
            assert_eq!(app.warnings(), [SaveWarning::ClaudeFileRemains]);
        }
        assert!(app.json.exists());
        assert_eq!(fs::read(target.join("mine.txt")).unwrap(), b"keep");
    }

    /// While the settings cannot be read, Claude looks disconnected, but nobody disconnected it.
    #[tokio::test]
    async fn unreadable_settings_neither_start_nor_end_the_connection() {
        const NEWER: &str = r#"{"schemaVersion":2,"enabledServices":{"claude":true}}"#;
        for (name, state) in [
            ("corrupt", SettingsState::Corrupt),
            ("unsupported", SettingsState::Unsupported),
            ("unreadable", SettingsState::Unreadable),
            ("unavailable", SettingsState::Unavailable),
        ] {
            for restart in [false, true] {
                let pc = claude_pc(&format!("claude-{name}-{restart}"), CLAUDE_ON);
                let mut app = ClaudeApp::start(&pc);
                app.refresh(Trigger::Manual).await;
                record(&pc, 77.0, 0);
                let kept = fs::read(&app.json).unwrap();
                match state {
                    SettingsState::Corrupt => fs::write(&app.settings, "{").unwrap(),
                    SettingsState::Unsupported => fs::write(&app.settings, NEWER).unwrap(),
                    SettingsState::Unreadable => {
                        fs::remove_file(&app.settings).unwrap();
                        fs::create_dir(&app.settings).unwrap();
                    }
                    _ => deny_adding(app.settings.parent().unwrap()),
                }
                if restart {
                    app = ClaudeApp::start(&pc);
                }
                // A change would replace the damaged file, and Claude would really be off.
                if state != SettingsState::Corrupt {
                    let _ = app.core.move_bar(BarPosition { x: 1, y: 2 }, absent);
                    assert_eq!(app.core.state().1.runtime.settings_state, state, "{name}");
                }
                for trigger in [Trigger::Scheduled, Trigger::SettingsChange] {
                    app.refresh(trigger).await;
                    assert!(!app.warnings().contains(&SaveWarning::ClaudeFileRemains));
                    assert_eq!(fs::read(&app.json).unwrap(), kept, "{name} {restart}");
                }
            }
        }
    }

    #[tokio::test]
    async fn after_a_recovery_the_first_sync_starts_without_old_numbers() {
        for restart in [false, true] {
            let pc = claude_pc(&format!("claude-recovery-{restart}"), CLAUDE_ON);
            let app = ClaudeApp::start(&pc);
            app.refresh(Trigger::Manual).await;
            record(&pc, 77.0, 0);
            fs::write(&app.settings, "{").unwrap();
            let mut app = ClaudeApp::start(&pc);
            // Replacing the damaged file saves the connection and does nothing else.
            app.connect(true).await;
            if restart {
                app = ClaudeApp::start(&pc);
            }
            app.refresh(Trigger::Scheduled).await;
            assert_eq!(app.card(), Some((None, json!("idle"))));
            assert!(app.json.exists());
            std::thread::sleep(Duration::from_millis(5));
            app.refresh(Trigger::Manual).await;
            assert_eq!(fs::read(&app.json).unwrap(), b"{}");
            assert_eq!(app.card(), Some((None, json!("idle"))));
            assert_eq!(record(&pc, 78.0, 0), PublishResult::Published);
            app.refresh(Trigger::Scheduled).await;
            assert_eq!(app.card(), Some((Some(78.0), json!("ok"))));
        }
    }
    /// The app on a PC with Claude Code, with both sources as they really are.
    struct CliApp {
        core: Core,
        pc: Pc,
        settings: PathBuf,
        ahead: Arc<std::sync::atomic::AtomicI64>,
    }

    const CLI_ON: &str =
        r#"{"schemaVersion":1,"claudeSource":"cli","enabledServices":{"claude":true}}"#;
    const CLI_OFF: &str = r#"{"schemaVersion":1,"claudeSource":"cli"}"#;
    const FIVE_MINUTES: i64 = 300_000;

    impl CliApp {
        fn on(pc: Pc, settings: &str) -> Self {
            let file = pc.root().join(r"roaming\tokusa\settings.json");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, settings).unwrap();
            let ahead = Arc::default();
            let core = Self::start(&pc, &file, &ahead);
            Self {
                core,
                pc,
                settings: file,
                ahead,
            }
        }
        /// Claude Code is installed, and a location is saved if `settings` need one.
        fn new(name: &str, settings: &str) -> Self {
            let pc = Pc::with_claude(name, &claude_answer(92.0));
            let app = Self::on(pc, settings);
            app.core.settle();
            app
        }
        fn start(
            pc: &Pc,
            file: &std::path::Path,
            ahead: &Arc<std::sync::atomic::AtomicI64>,
        ) -> Core {
            let store = SettingsStore::load(Some(file.to_path_buf()), absent());
            // Both look at the same PC, as in `main`.
            let places = pc.places();
            let aggregator = UsageAggregator::with_claude_cli(
                [
                    Provider::Claude(limits_file(pc)),
                    Provider::NotConnected,
                    Provider::NotConnected,
                ],
                Provider::Cli(CliKind::Claude, places.clone()),
                clock(ahead),
                clock(ahead),
            );
            Core::new(store, aggregator, places, limits_file(pc))
        }
        fn restart(&mut self) {
            self.core = Self::start(&self.pc, &self.settings, &self.ahead);
        }
        fn later(&self, ms: i64) {
            self.ahead
                .fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
        }
        async fn refresh(&self, trigger: Trigger) {
            query(&self.core, trigger).await;
            poll(&self.core).await;
            self.core.settle();
        }
        async fn change(&self, patch: Value) {
            shown::show(self.core.update(&patch, no_run, absent));
            query(&self.core, Trigger::SettingsChange).await;
            self.core.settle();
        }
        async fn click(&self, user: &User<'_>, pick: bool) -> ChoiceResult {
            let claude = ServiceId::Claude;
            let result = (self.core).connect_asking(claude, pick, user, absent);
            query(&self.core, Trigger::SettingsChange).await;
            self.core.settle();
            result
        }
        fn runs(&self) -> usize {
            self.pc.claude_note("starts").len()
        }
        fn saved(&self) -> Value {
            serde_json::from_slice(&fs::read(&self.settings).unwrap()).unwrap()
        }
        fn card(&self) -> Option<Value> {
            json!(self.core.state().0)["services"]
                .get("claude")
                .cloned()
        }
        fn used(&self) -> Value {
            self.card()
                .map_or(Value::Null, |card| card["weekly"]["usedPercent"].clone())
        }
        fn location(&self) -> Value {
            let file = self.pc.root().join(r"local\tokusa\cli-paths.json");
            let raw = fs::read(file).unwrap_or(b"{}".to_vec());
            serde_json::from_slice::<Value>(&raw).unwrap()["claude"].clone()
        }
        fn numbers(&self) -> PathBuf {
            self.pc.root().join(r"local\tokusa\claude-limits.json")
        }
        fn warnings(&self) -> Vec<SaveWarning> {
            self.core.state().1.runtime.save_warning
        }
    }

    #[tokio::test]
    async fn changing_the_source_of_claude_ends_one_and_starts_none() {
        let app = CliApp::new("source-change", CLAUDE_ON);
        app.refresh(Trigger::Manual).await;
        record(&app.pc, 41.0, 0);
        app.refresh(Trigger::Scheduled).await;
        assert_eq!(app.card().unwrap()["fiveHour"]["usedPercent"], json!(41.0));

        // To the CLI: off, the file is gone, and nothing has been looked for or run.
        app.change(json!({ "claudeSource": "cli", "enabledServices": { "claude": true } }))
            .await;
        let saved = app.saved();
        assert_eq!(saved["claudeSource"], "cli");
        assert_eq!(saved["enabledServices"]["claude"], json!(false));
        assert!(app.card().is_none() && !app.numbers().exists());
        assert_eq!((searches(&app.core.places), app.runs()), (0, 0));
        assert_eq!(record(&app.pc, 42.0, 0), PublishResult::NotConnected);
        assert!(!app.numbers().exists());

        // Connected: nothing runs before the user asks.
        let user = User::new(false, None);
        assert!(app.click(&user, false).await.is_ok() && user.asked().is_empty());
        assert_eq!(app.location()["locationId"], "claudeNative");
        assert_eq!(app.saved()["autoRefresh"]["claude"], json!(false));
        for trigger in [Trigger::Scheduled, Trigger::SettingsChange, Trigger::Poll] {
            app.refresh(trigger).await;
        }
        assert_eq!(app.runs(), 0);
        let card = app.card().unwrap();
        assert_eq!(
            (&card["status"], &card["errorCode"]),
            (&json!("idle"), &Value::Null)
        );
        app.refresh(Trigger::Manual).await;
        assert_eq!((app.runs(), app.used()), (1, json!(92.0)));
        assert!(!app.numbers().exists(), "the file is not for this");
        assert_eq!(record(&app.pc, 43.0, 0), PublishResult::NotConnected);

        // And back: the location is forgotten, and no old number shows up.
        app.change(json!({ "claudeSource": "statusline" })).await;
        assert_eq!((app.location(), app.card()), (Value::Null, None));
        app.later(FIVE_MINUTES);
        app.refresh(Trigger::Manual).await;
        assert_eq!(app.card(), None);
        assert!(app.click(&user, false).await.is_ok());
        assert_eq!(app.used(), Value::Null);
        assert_eq!(fs::read(app.numbers()).unwrap(), b"{}");
        assert_eq!(record(&app.pc, 44.0, 0), PublishResult::Published);
        app.refresh(Trigger::Manual).await;
        assert_eq!(app.card().unwrap()["fiveHour"]["usedPercent"], json!(44.0));
        assert_eq!((app.runs(), app.location()), (1, Value::Null));
        assert_eq!(app.warnings(), []);
    }

    #[tokio::test]
    async fn a_change_of_the_source_that_cannot_be_saved_still_ends_the_old_one() {
        for (from, to) in [(CLAUDE_ON, "cli"), (CLI_ON, "statusline")] {
            let mut app = CliApp::new(&format!("source-held-{to}"), from);
            app.refresh(Trigger::Manual).await;
            record(&app.pc, 41.0, 0);
            app.refresh(Trigger::Scheduled).await;
            let runs = app.runs();
            let held = hold(&app.settings);
            app.change(json!({ "claudeSource": to })).await;
            assert_eq!(app.card(), None, "{to}");
            assert!(app.warnings().contains(&SaveWarning::SwitchSessionOnly));
            app.later(3 * FIVE_MINUTES);
            for trigger in [Trigger::Manual, Trigger::Scheduled, Trigger::SettingsChange] {
                app.refresh(trigger).await;
            }
            assert_eq!((app.runs(), app.card()), (runs, None), "{to}");
            drop(held);
            app.refresh(Trigger::Scheduled).await;
            app.restart();
            app.refresh(Trigger::Manual).await;
            assert_eq!((app.runs(), app.card()), (runs, None), "{to}");
            assert_eq!(app.saved()["enabledServices"]["claude"], json!(false));
        }
    }

    #[tokio::test]
    async fn a_source_that_was_changed_outside_waits_for_the_user() {
        for (from, to) in [(CLAUDE_ON, CLI_ON), (CLI_ON, CLAUDE_ON)] {
            let app = CliApp::new(&format!("source-outside-{}", from == CLI_ON), from);
            app.refresh(Trigger::Manual).await;
            let runs = app.runs();
            assert_eq!(runs, usize::from(from == CLI_ON));
            fs::write(&app.settings, to).unwrap();
            app.later(3 * FIVE_MINUTES);
            for trigger in [Trigger::Scheduled, Trigger::Manual, Trigger::SettingsChange] {
                app.refresh(trigger).await;
                assert_eq!((app.runs(), app.card()), (runs, None));
            }
            let user = User::new(false, None);
            assert!(app.click(&user, false).await.is_ok());
            assert!(app.card().is_some() && app.used() == Value::Null);
        }
    }

    /// It is ended while it runs, also by changing the source.
    #[tokio::test]
    async fn an_answer_that_comes_after_the_change_of_the_source_is_dropped() {
        for patch in [
            json!({ "claudeSource": "statusline" }),
            json!({ "enabledServices": { "claude": false } }),
        ] {
            let app = CliApp::new("source-late", CLI_ON);
            app.pc
                .claude_script(&format!("sleep 300\n{}", claude_answer(92.0)));
            let request = app.refresh(Trigger::Manual);
            let edit = async {
                while app.runs() == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                shown::show(app.core.update(&patch, no_run, absent));
            };
            tokio::join!(request, edit);
            assert_eq!(app.card(), None);
            // Connected again at once, it has to wait as if it had been finished.
            app.change(json!({ "claudeSource": "cli" })).await;
            assert!(app.click(&User::new(false, None), false).await.is_ok());
            app.later(5_000);
            app.refresh(Trigger::Manual).await;
            assert_eq!((app.runs(), app.used()), (1, Value::Null));
            app.later(60_000);
            app.pc.claude_script(&claude_answer(7.0));
            app.refresh(Trigger::Manual).await;
            assert_eq!((app.runs(), app.used()), (2, json!(7.0)));
        }
    }

    /// The settings of somebody who wants Claude to be asked by itself, with one part of them
    /// written in another way.
    #[tokio::test]
    async fn only_plainly_written_settings_let_claude_be_asked_by_itself() {
        let on = |change: &[(&str, &str)]| {
            let mut fields = vec![
                ("schemaVersion", "1"),
                ("claudeSource", r#""cli""#),
                ("enabledServices", r#"{"claude":true}"#),
                ("autoRefresh", r#"{"claude":true}"#),
            ];
            for &(key, value) in change {
                match fields.iter_mut().find(|(name, _)| *name == key) {
                    Some(field) => field.1 = value,
                    None => fields.push((key, value)),
                }
            }
            let fields: Vec<_> = fields
                .iter()
                .map(|(key, value)| format!(r#""{key}":{value}"#))
                .collect();
            format!("{{{}}}", fields.join(","))
        };
        let twice =
            |key: &str, value: &str| on(&[]).replacen('{', &format!(r#"{{"{key}":{value},"#), 1);
        for (name, raw, state) in [
            ("as it is saved", on(&[]), SettingsState::Ready),
            (
                "source by its name",
                on(&[("claudeSource", r#"{"cli":null}"#)]),
                SettingsState::Corrupt,
            ),
            (
                "flags in a row",
                on(&[("autoRefresh", "[true,false,false]")]),
                SettingsState::Corrupt,
            ),
            (
                "two flags",
                on(&[("autoRefresh", "[true,false]")]),
                SettingsState::Corrupt,
            ),
            (
                "one flag",
                on(&[("autoRefresh", "true")]),
                SettingsState::Corrupt,
            ),
            (
                "intervals in a row",
                on(&[("refreshIntervalSec", "[300,300,300]")]),
                SettingsState::Ready,
            ),
            (
                "one interval",
                on(&[("refreshIntervalSec", "300")]),
                SettingsState::Ready,
            ),
            (
                "no interval",
                on(&[("refreshIntervalSec", "null")]),
                SettingsState::Ready,
            ),
            (
                "connections in a row",
                on(&[("enabledServices", "[true,false,false]")]),
                SettingsState::Corrupt,
            ),
            (
                "stops in a row",
                on(&[("retryRequiresUser", "[false,false,false]")]),
                SettingsState::Corrupt,
            ),
            (
                "steps in a row",
                on(&[("cliSetup", "[null,null,null]")]),
                SettingsState::Corrupt,
            ),
            (
                "a step by its name",
                on(&[("cliSetup", r#"{"claude":{"discoverOnce":null}}"#)]),
                SettingsState::Corrupt,
            ),
            (
                "two sources",
                twice("claudeSource", r#""statusline""#),
                SettingsState::Corrupt,
            ),
            (
                "on and off",
                on(&[("autoRefresh", r#"{"claude":false,"claude":true}"#)]),
                SettingsState::Corrupt,
            ),
            (
                "flags twice",
                twice("autoRefresh", r#"{"claude":false}"#),
                SettingsState::Corrupt,
            ),
            (
                "connections twice",
                twice("enabledServices", r#"{"claude":false}"#),
                SettingsState::Corrupt,
            ),
            (
                "two intervals",
                on(&[("refreshIntervalSec", r#"{"claude":600,"claude":300}"#)]),
                SettingsState::Corrupt,
            ),
            (
                "held and not",
                on(&[("retryRequiresUser", r#"{"claude":true,"claude":false}"#)]),
                SettingsState::Corrupt,
            ),
        ] {
            let app = CliApp::new("claude-plain", &raw);
            let found = app.core.state().1.runtime.settings_state;
            for trigger in [Trigger::Scheduled, Trigger::SettingsChange] {
                app.refresh(trigger).await;
            }
            let runs = usize::from(name == "as it is saved");
            assert_eq!((found, app.runs()), (state, runs), "{name}: {raw}");
            assert_eq!(fs::read_to_string(&app.settings).unwrap(), raw, "{name}");
        }
        // Nor does a page change the source with anything but its name.
        let app = CliApp::new("claude-plain-page", CLAUDE_ON);
        app.refresh(Trigger::Manual).await;
        app.change(json!({ "claudeSource": { "cli": null } })).await;
        assert_eq!(app.saved()["claudeSource"], Value::Null);
        assert!(app.card().is_some() && app.numbers().exists());
    }

    #[tokio::test]
    async fn turning_on_the_automatic_refresh_asks_claude_once_and_so_does_a_start() {
        let mut app = CliApp::new("claude-auto", CLI_ON);
        let auto = |on: bool| json!({ "autoRefresh": { "claude": on } });
        app.refresh(Trigger::Scheduled).await;
        assert_eq!(app.runs(), 0);
        app.change(auto(true)).await;
        assert_eq!((app.runs(), app.used()), (1, json!(92.0)));
        for on in [true, false, true] {
            app.change(auto(on)).await;
            app.refresh(Trigger::Scheduled).await;
        }
        app.change(json!({ "refreshIntervalSec": { "claude": 600 } }))
            .await;
        assert_eq!(app.runs(), 1);
        app.restart();
        app.refresh(Trigger::Scheduled).await;
        assert_eq!(app.runs(), 2, "nothing of the wait is kept");
        app.refresh(Trigger::Scheduled).await;
        assert_eq!(app.runs(), 2);

        // An error that needs the user is remembered, although what it was is not.
        app.pc.claude_script("say {}\n");
        app.later(2 * FIVE_MINUTES);
        app.refresh(Trigger::Scheduled).await;
        assert_eq!(app.card().unwrap()["errorCode"], "unsupportedResponse");
        app.restart();
        app.later(2 * FIVE_MINUTES);
        for trigger in [Trigger::Scheduled, Trigger::SettingsChange] {
            app.refresh(trigger).await;
        }
        assert_eq!(app.runs(), 3);
        assert_eq!(app.saved()["retryRequiresUser"]["claude"], json!(true));
        app.pc.claude_script(&claude_answer(8.0));
        app.refresh(Trigger::Manual).await;
        app.later(2 * FIVE_MINUTES);
        app.refresh(Trigger::Scheduled).await;
        assert_eq!((app.runs(), app.used()), (5, json!(8.0)));

        // An unexpected program turns it off for good.
        app.pc.claude_script("start-wait claude.exe child\n");
        fs::write(app.pc.claude().with_file_name("child"), "").unwrap();
        app.later(2 * FIVE_MINUTES);
        app.refresh(Trigger::Scheduled).await;
        assert_eq!(app.card().unwrap()["errorCode"], "unexpectedChild");
        assert_eq!(app.saved()["autoRefresh"]["claude"], json!(false));
    }

    /// An app with all three CLIs, on a made-up PC with programs that answer and write down that
    /// they were started.
    use crate::models::SyncChoice;

    struct AllClis {
        core: Core,
        pc: Pc,
        settings: PathBuf,
        ahead: Arc<std::sync::atomic::AtomicI64>,
    }

    impl AllClis {
        async fn new(name: &str) -> Self {
            use crate::providers::process_tests::{agy_answer, answer, weekly, HELLO};
            let pc = Pc::with_claude(name, &claude_answer(92.0));
            let window = json!({ "primary": weekly(37), "secondary": null });
            let limits = answer(json!({ "rateLimitsByLimitId": { "codex": window } }));
            for (exe, script) in [
                (pc.npm(), format!("{HELLO}{limits}until-closed\n")),
                (pc.agy(), agy_answer(0.5)),
            ] {
                pc.install(&exe);
                fs::write(exe.with_file_name("script"), script).unwrap();
            }
            let settings = pc.root().join(r"roaming\tokusa\settings.json");
            let ahead = Arc::default();
            let core = Self::start(&pc, &settings, &ahead);
            let mut app = Self {
                core,
                pc,
                settings,
                ahead,
            };
            app.restart().await;
            app.change(json!({ "claudeSource": "cli" })).await;
            app
        }
        fn start(
            pc: &Pc,
            file: &std::path::Path,
            ahead: &Arc<std::sync::atomic::AtomicI64>,
        ) -> Core {
            let store = SettingsStore::load(Some(file.to_path_buf()), absent());
            let places = pc.places();
            let cli = |kind| Provider::Cli(kind, places.clone());
            let aggregator = UsageAggregator::with_claude_cli(
                [
                    Provider::Claude(limits_file(pc)),
                    cli(CliKind::Codex),
                    cli(CliKind::Antigravity),
                ],
                cli(CliKind::Claude),
                clock(ahead),
                clock(ahead),
            );
            Core::new(store, aggregator, places, limits_file(pc))
        }
        async fn restart(&mut self) {
            self.core = Self::start(&self.pc, &self.settings, &self.ahead);
            self.refresh(Trigger::Scheduled).await;
        }
        async fn refresh(&self, trigger: Trigger) {
            query(&self.core, trigger).await;
            poll(&self.core).await;
            self.core.settle();
        }
        async fn change(&self, patch: Value) {
            shown::show(self.core.update(&patch, no_run, absent));
            self.refresh(Trigger::SettingsChange).await;
        }
        async fn connect(&self, id: ServiceId) {
            let user = User::new(true, None);
            assert!((self.core).connect_asking(id, false, &user, absent).is_ok());
            self.refresh(Trigger::SettingsChange).await;
        }
        /// The app goes on for that long and looks at its schedule every five seconds.
        async fn wait(&self, seconds: i64) {
            for _ in 0..seconds / 5 {
                self.ahead
                    .fetch_add(5000, std::sync::atomic::Ordering::SeqCst);
                self.refresh(Trigger::Scheduled).await;
            }
        }
        /// How often each program was really started.
        fn starts(&self) -> [usize; 3] {
            [self.pc.claude(), self.pc.npm(), self.pc.agy()].map(|exe| {
                let file = exe.with_file_name("starts");
                fs::read_to_string(file).unwrap_or_default().len()
            })
        }
        /// Whether each refreshes itself, and how often, as it was saved.
        fn schedule(&self) -> [(Value, Value); 3] {
            let saved: Value = serde_json::from_slice(&fs::read(&self.settings).unwrap()).unwrap();
            ServiceId::ALL.map(|id| {
                let of = |name: &str| saved[name][id.key()].clone();
                (of("autoRefresh"), of("refreshIntervalSec"))
            })
        }
    }

    fn of_all(name: &str, value: Value) -> Value {
        json!({ name: { "claude": value, "codex": value, "antigravity": value } })
    }

    impl AllClis {
        fn exe(&self, id: ServiceId) -> PathBuf {
            [self.pc.claude(), self.pc.npm(), self.pc.agy()][id as usize].clone()
        }
        fn look(&self) {
            let _ = self.core.prepare_query(Trigger::Poll, CLAUDE_ONLY);
        }
        /// Whether the menu offers a sync of the only connected service, which is the same as that
        /// one would ask it, also while it is hidden.
        fn offers(&self, id: ServiceId) -> bool {
            let possible = Some(SyncChoice::Possible);
            let offered = self.core.aggregator.sync_choice() == possible;
            for shown in [false, true] {
                let show = json!({ "showServices": { id.key(): shown } });
                shown::show(self.core.update(&show, no_run, absent));
                let hidden = self.core.state().0.hidden_sync;
                assert_eq!(hidden == possible, offered && !shown, "{id:?} {shown}");
            }
            let permits = self.core.aggregator.allowed();
            assert_eq!(permits[id as usize].is_some(), offered, "{id:?}");
            offered
        }
    }

    #[tokio::test]
    async fn a_program_that_is_gone_is_asked_for_again_only_after_its_place_is_settled() {
        for id in ServiceId::ALL {
            let app = AllClis::new(&format!("gone-{}", id.key())).await;
            let kind = id.kind();
            app.connect(id).await;
            app.wait(70).await;
            app.refresh(Trigger::Manual).await;
            let starts = app.starts();
            assert!(starts[id as usize] > 0);
            app.wait(70).await;
            assert!(app.offers(id));

            let (exe, away) = (app.exe(id), app.exe(id).with_extension("away"));
            fs::rename(&exe, &away).unwrap();
            for _ in 0..3 {
                app.refresh(Trigger::Manual).await;
                let error = app.core.state().0.services[&id].error_code;
                assert_eq!((error, app.offers(id)), (Some("pathChanged"), false));
                app.wait(70).await;
            }
            assert_eq!(app.starts(), starts);
            // It is back where it was.
            fs::rename(&away, &exe).unwrap();
            app.look();
            assert!(app.offers(id), "{id:?}");
            // It is somewhere else, and the user says where.
            let other = app.pc.root().join(r"bin\other").join(kind.exe_name());
            fs::create_dir_all(other.parent().unwrap()).unwrap();
            fs::rename(&exe, &other).unwrap();
            // With what it answers, but not how often it has run.
            for file in fs::read_dir(exe.parent().unwrap()).unwrap() {
                let file = file.unwrap().path();
                if file.is_file() && !file.ends_with("starts") {
                    fs::copy(&file, other.with_file_name(file.file_name().unwrap())).unwrap();
                }
            }
            app.refresh(Trigger::Manual).await;
            assert!(!app.offers(id));
            let user = User::new(true, Some(&other));
            assert!((app.core)
                .relocate_asking(kind, true, &user, absent)
                .is_ok());
            assert!(app.offers(id), "{id:?}");
            assert_eq!(app.starts(), starts, "that alone asks nothing");
            app.refresh(Trigger::Manual).await;
            let ran = fs::read_to_string(other.with_file_name("starts"));
            assert_eq!(ran.map(|ran| ran.len()).ok(), Some(1), "{id:?}");
        }
    }

    /// Every check says that it is fine, but Windows does not start it.
    #[tokio::test]
    async fn no_cli_that_windows_refuses_is_offered_again_before_its_place_is_settled() {
        for id in ServiceId::ALL {
            let app = AllClis::new(&format!("refused-{}", id.key())).await;
            app.connect(id).await;
            app.wait(70).await;
            app.refresh(Trigger::Manual).await;
            app.wait(70).await;
            let (exe, starts) = (app.exe(id), app.starts());
            crate::providers::process_tests::spoil(&exe);
            app.look();
            assert!(app.offers(id), "{id:?}: nobody has tried it");
            for _ in 0..3 {
                app.refresh(Trigger::Manual).await;
                app.wait(70).await;
                let error = app.core.state().0.services[&id].error_code;
                let found = (error, app.offers(id));
                assert_eq!(found, (Some("environmentUnsupported"), false), "{id:?}");
            }
            // The user says that this is the one.
            let user = User::new(true, None);
            let result = (app.core).relocate_asking(id.kind(), false, &user, absent);
            assert!(result.is_ok() && app.offers(id), "{id:?}");
            app.refresh(Trigger::Manual).await;
            app.wait(70).await;
            assert!(!app.offers(id), "{id:?}");
            assert_eq!(app.starts(), starts);
            // Installed anew.
            app.install_anew(id);
            app.look();
            assert!(app.offers(id), "{id:?}");
            app.refresh(Trigger::Manual).await;
            assert_eq!(app.starts()[id as usize], starts[id as usize] + 1, "{id:?}");
        }
    }

    /// What keeps a CLI from running although its place is known.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Trouble {
        /// Windows does not start it, although every check says that it is fine.
        Refusal,
        /// Something is in the folder in which it would run.
        Folder,
        /// It is for another processor.
        Machine,
    }

    impl AllClis {
        /// The user looks for another place. As in `main`, that alone is no reason to ask.
        async fn relocate(&self, id: ServiceId, pick: Option<Option<&PathBuf>>) -> bool {
            let user = User::new(true, pick.flatten());
            let result = (self.core).relocate_asking(id.kind(), pick.is_some(), &user, absent);
            self.refresh(Trigger::SettingsChange).await;
            result.is_ok()
        }
        fn work_file(&self) -> PathBuf {
            self.pc.root().join(r"local\tokusa\cli-work\file")
        }
        fn block(&self) {
            fs::create_dir_all(self.work_file().parent().unwrap()).unwrap();
            fs::write(self.work_file(), "mine").unwrap();
        }
        fn unblock(&self) {
            fs::remove_file(self.work_file()).unwrap();
        }
        /// Another file with the same program in its place, as an installer leaves it.
        fn install_anew(&self, id: ServiceId) {
            let exe = self.exe(id);
            fs::rename(&exe, exe.with_extension(format!("old-{}", now_ms()))).unwrap();
            self.pc.install(&exe);
        }
        fn make(&self, trouble: Trouble, id: ServiceId) {
            use crate::providers::process_tests::{for_another_machine, spoil};
            match trouble {
                Trouble::Refusal => spoil(&self.exe(id)),
                Trouble::Folder => self.block(),
                Trouble::Machine => for_another_machine(&self.exe(id)),
            }
        }
        fn undo(&self, trouble: Trouble, id: ServiceId) {
            match trouble {
                Trouble::Folder => self.unblock(),
                _ => self.install_anew(id),
            }
        }
        fn error(&self, id: ServiceId) -> Option<&'static str> {
            self.core.state().0.services[&id].error_code
        }
        fn has_stopped(&self, id: ServiceId) -> bool {
            let saved: Value = serde_json::from_slice(&fs::read(&self.settings).unwrap()).unwrap();
            saved["retryRequiresUser"][id.key()] == json!(true)
        }
        async fn turn(&self, id: ServiceId, on: bool) {
            self.change(json!({ "autoRefresh": { id.key(): on } }))
                .await;
        }
    }

    const NOT_HERE: Option<&str> = Some("environmentUnsupported");

    /// The one request after connecting belongs to that connection alone. What keeps it from being
    /// made does not keep it for later.
    #[tokio::test]
    async fn what_connecting_could_not_ask_is_never_made_up_for() {
        for id in [ServiceId::Codex, ServiceId::Antigravity] {
            let i = id as usize;
            // Something was in the work folder.
            for later in ["cancel", "reset"] {
                let app = AllClis::new(&format!("once-{later}-{}", id.key())).await;
                app.connect(id).await;
                assert_eq!(app.starts()[i], 1);
                app.wait(10).await;
                app.change(json!({ "enabledServices": { id.key(): false } }))
                    .await;
                app.block();
                app.connect(id).await;
                assert_eq!((app.error(id), app.starts()[i]), (NOT_HERE, 1));
                app.unblock();
                app.wait(90).await;
                assert!(app.offers(id));
                let picks = (later == "cancel").then_some(None);
                assert_eq!(app.relocate(id, picks).await, later == "reset");
                app.wait(600).await;
                assert_eq!(app.starts()[i], 1, "{id:?}, {later}");
                app.refresh(Trigger::Manual).await;
                assert_eq!(app.starts()[i], 2, "{id:?}, {later}");
            }

            // The program was away for a moment between the connection and its request.
            let app = AllClis::new(&format!("once-away-{}", id.key())).await;
            let user = User::new(true, None);
            assert!((app.core).connect_asking(id, false, &user, absent).is_ok());
            fs::rename(app.exe(id), app.exe(id).with_extension("away")).unwrap();
            app.refresh(Trigger::SettingsChange).await;
            assert_eq!(app.error(id), Some("pathChanged"));
            app.pc.install(&app.exe(id));
            app.wait(90).await;
            assert!(app.offers(id));
            app.relocate(id, Some(None)).await;
            app.wait(600).await;
            assert_eq!(app.starts(), [0; 3], "{id:?}");

            // Another service is connected later.
            for next in ServiceId::ALL.into_iter().filter(|&next| next != id) {
                let app = AllClis::new(&format!("once-{}-{}", next.key(), id.key())).await;
                app.block();
                app.connect(id).await;
                assert_eq!((app.error(id), app.has_stopped(id)), (NOT_HERE, true));
                app.unblock();
                app.wait(10).await;
                app.connect(next).await;
                app.wait(600).await;
                let mut starts = [0; 3];
                starts[next as usize] = usize::from(next != ServiceId::Claude);
                assert_eq!(app.starts(), starts, "{id:?}, then {next:?}");
                assert!(app.has_stopped(id), "{id:?}, then {next:?}");
            }

            // Too early, and still limited to that when the time has come.
            let app = AllClis::new(&format!("once-early-{}", id.key())).await;
            app.connect(id).await;
            app.wait(10).await;
            app.change(json!({ "enabledServices": { id.key(): false } }))
                .await;
            app.connect(id).await;
            app.wait(90).await;
            app.relocate(id, None).await;
            app.relocate(id, Some(None)).await;
            app.connect(ServiceId::Claude).await;
            app.wait(600).await;
            assert_eq!(app.starts()[i], 1, "{id:?}");
        }
    }

    /// Until the user has seen it work again, none of them asks by itself, whatever became of what
    /// was in the way.
    #[tokio::test]
    async fn an_environment_that_does_not_fit_stops_the_schedule_of_every_cli() {
        for trouble in [Trouble::Refusal, Trouble::Folder, Trouble::Machine] {
            for id in ServiceId::ALL {
                let name = format!("{id:?}, {trouble:?}");
                let i = id as usize;
                let mut app = AllClis::new(&format!("env-{trouble:?}-{}", id.key())).await;
                app.connect(id).await;
                app.wait(70).await;
                app.turn(id, true).await;
                app.wait(70).await;
                let starts = app.starts();
                app.make(trouble, id);
                app.refresh(Trigger::Manual).await;
                let blocked = (NOT_HERE, false, true);
                let seen = |app: &AllClis| (app.error(id), app.offers(id), app.has_stopped(id));
                assert_eq!(seen(&app), blocked, "{name}");
                app.wait(350).await;
                assert_eq!((seen(&app), app.starts()), (blocked, starts), "{name}");

                app.undo(trouble, id);
                app.look();
                let free = (None, true, true);
                assert_eq!(seen(&app), free, "{name}");
                app.wait(325).await;
                assert_eq!(app.starts(), starts, "{name}: by itself");
                app.relocate(id, None).await;
                app.turn(id, false).await;
                app.turn(id, true).await;
                app.change(json!({ "refreshIntervalSec": { id.key(): 90 } }))
                    .await;
                app.wait(200).await;
                assert_eq!((seen(&app), app.starts()), (free, starts), "{name}");
                app.restart().await;
                app.wait(200).await;
                assert_eq!((seen(&app), app.starts()), (free, starts), "{name}");

                app.refresh(Trigger::Manual).await;
                assert_eq!(app.starts()[i], starts[i] + 1, "{name}");
                assert!(!app.has_stopped(id), "{name}");
                app.wait(85).await;
                assert_eq!(app.starts()[i], starts[i] + 1, "{name}");
                app.wait(10).await;
                assert_eq!(app.starts()[i], starts[i] + 2, "{name}: every 90 seconds");
            }
        }
    }

    /// What a new connection has asked counts as asked by the user. If it could not ask, or if that
    /// failed, the schedule is still stopped.
    #[tokio::test]
    async fn a_stop_ends_with_what_a_new_connection_has_asked() {
        for id in ServiceId::ALL {
            let i = id as usize;
            let asks = usize::from(id != ServiceId::Claude);
            let app = AllClis::new(&format!("anew-{}", id.key())).await;
            app.connect(id).await;
            app.wait(70).await;
            app.block();
            app.look();
            app.relocate(id, None).await;
            assert!(app.has_stopped(id), "{id:?}");
            let off = json!({ "enabledServices": { id.key(): false } });
            // Still in the way.
            app.change(off.clone()).await;
            app.connect(id).await;
            app.unblock();
            app.look();
            assert!(app.has_stopped(id), "{id:?}: nothing was asked");
            // Fails.
            app.change(off.clone()).await;
            let script = app.exe(id).with_file_name("script");
            let answer = fs::read(&script).unwrap();
            fs::write(&script, "exit 3\n").unwrap();
            app.connect(id).await;
            assert_eq!(app.starts()[i], 2 * asks, "{id:?}");
            assert!(app.has_stopped(id), "{id:?}: it has failed");
            fs::write(&script, answer).unwrap();
            // Skipped, because it is too early.
            app.change(off.clone()).await;
            app.connect(id).await;
            assert!(app.has_stopped(id), "{id:?}: skipped");
            app.wait(70).await;
            app.change(off).await;
            app.connect(id).await;
            assert_eq!(app.starts()[i], 3 * asks, "{id:?}");
            assert_eq!(app.has_stopped(id), asks == 0, "{id:?}");
            if asks == 0 {
                app.turn(id, true).await;
                app.wait(600).await;
                assert_eq!(app.starts()[i], 0);
                app.refresh(Trigger::Manual).await;
                assert_eq!((app.starts()[i], app.has_stopped(id)), (1, false));
            }
        }
    }

    /// A refusal belongs to one file. It goes with the connection and with the app, and what the
    /// schedule has to wait for does not.
    #[tokio::test]
    async fn a_refusal_ends_with_another_file_or_a_place_that_was_settled() {
        for id in ServiceId::ALL {
            let mut app = AllClis::new(&format!("refusal-{}", id.key())).await;
            app.connect(id).await;
            app.wait(70).await;
            let starts = app.starts();
            let exe = app.exe(id);
            let good = fs::read(&exe).unwrap();
            app.make(Trouble::Refusal, id);
            app.refresh(Trigger::Manual).await;
            let refused = |app: &AllClis, when: &str| {
                assert_eq!(
                    (app.error(id), app.offers(id)),
                    (NOT_HERE, false),
                    "{id:?}, {when}"
                );
            };
            refused(&app, "asked");
            // It is still the same file, whatever is in it and wherever it was meanwhile.
            fs::write(&exe, &good).unwrap();
            app.wait(70).await;
            refused(&app, "written to");
            let away = exe.with_extension("away");
            fs::rename(&exe, &away).unwrap();
            app.look();
            assert_eq!(app.error(id), Some("pathChanged"), "{id:?}");
            assert!(!app.relocate(id, None).await);
            fs::rename(&away, &exe).unwrap();
            app.look();
            refused(&app, "back again, after a search that found nothing");
            assert!(!app.relocate(id, Some(None)).await);
            refused(&app, "cancelled");
            assert!(!app.relocate(id, Some(Some(&app.settings))).await);
            refused(&app, "not a program");
            let held = hold(&app.pc.root().join(r"local\tokusa\cli-paths.json"));
            assert!(!app.relocate(id, None).await);
            refused(&app, "not saved");
            drop(held);

            // The same place once more.
            assert!(app.relocate(id, None).await && app.offers(id), "{id:?}");
            app.make(Trouble::Refusal, id);
            app.refresh(Trigger::Manual).await;
            refused(&app, "refused again");
            assert!(app.relocate(id, Some(Some(&exe))).await && app.offers(id));
            app.refresh(Trigger::Manual).await;
            refused(&app, "and again");
            // Another file was seen there. That is over also if the first one comes back.
            fs::rename(&exe, &away).unwrap();
            app.pc.install(&exe);
            app.look();
            assert!(app.offers(id), "{id:?}");
            fs::rename(&exe, exe.with_extension("new")).unwrap();
            fs::rename(&away, &exe).unwrap();
            app.look();
            assert!(app.offers(id), "{id:?}: it may be tried once");
            app.refresh(Trigger::Manual).await;
            refused(&app, "tried");

            app.restart().await;
            assert_eq!((app.offers(id), app.has_stopped(id)), (true, true));
            app.refresh(Trigger::Manual).await;
            refused(&app, "after a restart");
            app.change(json!({ "enabledServices": { id.key(): false } }))
                .await;
            assert_eq!((app.starts(), app.has_stopped(id)), (starts, true));
            fs::write(&exe, &good).unwrap();
            app.connect(id).await;
            let asked = usize::from(id != ServiceId::Claude);
            assert_eq!(app.starts()[id as usize], starts[id as usize] + asked);
            assert_eq!(app.has_stopped(id), asked == 0, "{id:?}");
        }
    }

    /// Only a service that was off is connected by choosing its program.
    #[tokio::test]
    async fn choosing_the_program_of_a_connected_service_asks_nothing() {
        for id in ServiceId::ALL {
            let app = AllClis::new(&format!("pick-off-{}", id.key())).await;
            let user = User::new(true, Some(&app.exe(id)));
            assert!((app.core).connect_asking(id, true, &user, absent).is_ok());
            app.refresh(Trigger::SettingsChange).await;
            let asks = usize::from(id != ServiceId::Claude);
            assert_eq!(app.starts()[id as usize], asks, "{id:?}");

            let mut app = AllClis::new(&format!("pick-on-{}", id.key())).await;
            fs::create_dir_all(app.settings.parent().unwrap()).unwrap();
            let waits = json!({ "schemaVersion": 1, "claudeSource": "cli",
                "enabledServices": { id.key(): true }, "cliSetup": { id.key(): "chooseRequired" } });
            fs::write(&app.settings, waits.to_string()).unwrap();
            app.restart().await;
            assert!(app.relocate(id, Some(Some(&app.exe(id)))).await);
            app.wait(600).await;
            assert_eq!(app.starts(), [0; 3], "{id:?}");
            assert!(app.offers(id));
            app.refresh(Trigger::Manual).await;
            assert_eq!(app.starts()[id as usize], 1, "{id:?}");
        }
    }

    /// The two sources of Claude have nothing to do with each other.
    #[tokio::test]
    async fn what_the_status_line_receives_does_not_start_the_schedule_of_the_cli() {
        let app = AllClis::new("lift").await;
        let id = ServiceId::Claude;
        app.connect(id).await;
        app.block();
        app.relocate(id, None).await;
        app.unblock();
        assert!(app.has_stopped(id));
        app.change(json!({ "claudeSource": "statusline" })).await;
        let connect = json!({ "enabledServices": { "claude": true } });
        app.change(connect).await;
        assert_eq!(record(&app.pc, 41.0, 0), PublishResult::Published);
        app.wait(10).await;
        app.refresh(Trigger::Manual).await;
        let services = json!(app.core.state().0)["services"].clone();
        assert_eq!(services["claude"]["fiveHour"]["usedPercent"], json!(41.0));
        assert!(app.has_stopped(id), "the CLI has not been asked");
        app.change(json!({ "claudeSource": "cli" })).await;
        app.connect(id).await;
        app.turn(id, true).await;
        app.wait(600).await;
        assert_eq!(app.starts(), [0; 3]);
    }

    /// The end of a request may be told to the settings only after the next change of them.
    #[tokio::test]
    async fn what_a_request_has_found_is_kept_whatever_changes_right_after_it() {
        for (code, script) in [
            ("unexpectedChild", "start-wait claude.exe child\n"),
            ("environmentUnsupported", ""),
        ] {
            let app = AllClis::new(&format!("late-{code}")).await;
            let id = ServiceId::Claude;
            app.connect(id).await;
            app.turn(id, true).await;
            app.wait(70).await;
            match script {
                "" => app.make(Trouble::Refusal, id),
                _ => {
                    fs::write(app.exe(id).with_file_name("script"), script).unwrap();
                    fs::write(app.exe(id).with_file_name("child"), "").unwrap();
                }
            }
            let plan = app.core.prepare_query(Trigger::Manual, ALL_SERVICES);
            app.core.aggregator.run(plan.permits).await;
            assert_eq!(app.error(id), Some(code));
            // Before `settle`.
            app.change(json!({ "claudeSource": "statusline" })).await;
            let on = app.schedule()[0].0 == json!(true);
            let stopped = (app.has_stopped(id), !on);
            assert_eq!(stopped, (script.is_empty(), true), "{code}");
        }
    }

    #[tokio::test]
    async fn a_place_that_has_to_be_chosen_is_chosen_before_anything_can_be_asked() {
        for id in ServiceId::ALL {
            let mut app = AllClis::new(&format!("choose-{}", id.key())).await;
            let kind = id.kind();
            for file in [
                app.settings.clone(),
                app.pc.root().join(r"local\tokusa\cli-paths.json"),
            ] {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, "{").unwrap();
            }
            if id == ServiceId::Claude {
                // Damaged settings do not say that it was asked through its CLI, so this is from later.
                let waits = json!({ "schemaVersion": 1, "claudeSource": "cli",
                    "enabledServices": { "claude": true }, "cliSetup": { "claude": "discoverOnce" } });
                fs::write(&app.settings, waits.to_string()).unwrap();
            }
            app.restart().await;
            let user = User::new(true, None);
            if id != ServiceId::Claude {
                assert!((app.core).connect_asking(id, false, &user, absent).is_ok());
            }
            assert_eq!(
                app.core.aggregator.sync_choice(),
                Some(SyncChoice::Possible),
                "it looks for the program"
            );
            for _ in 0..2 {
                app.refresh(Trigger::Manual).await;
                let setup = app.core.state().1.runtime.cli_setup.get(kind);
                assert_eq!(setup, Some(CliSetup::ChooseRequired), "{id:?}");
                assert!(!app.offers(id), "{id:?}");
                app.wait(70).await;
            }
            assert_eq!(app.starts(), [0; 3]);

            let user = User::new(true, Some(&app.exe(id)));
            assert!((app.core)
                .relocate_asking(kind, true, &user, absent)
                .is_ok());
            assert!(app.offers(id), "{id:?}");
            app.refresh(Trigger::Manual).await;
            assert_eq!(app.starts()[id as usize], 1, "{id:?}");
        }
    }

    #[tokio::test]
    async fn nothing_is_asked_by_itself_before_the_user_has_turned_it_on() {
        let app = AllClis::new("all-new").await;
        let off = [0; 3].map(|_| (json!(false), json!(300)));
        assert_eq!(app.schedule(), off);
        let mut starts = [0; 3];
        for id in ServiceId::ALL {
            app.connect(id).await;
            starts[id as usize] = usize::from(id != ServiceId::Claude);
            assert_eq!(app.starts(), starts, "{id:?}");
        }
        app.wait(600).await;
        assert_eq!((app.starts(), app.schedule()), ([0, 1, 1], off.clone()));

        app.change(of_all("autoRefresh", json!(true))).await;
        assert_eq!(app.starts(), [1, 2, 2], "turned on: at once");
        app.change(of_all("refreshIntervalSec", json!(90))).await;
        app.wait(85).await;
        assert_eq!(app.starts(), [1, 2, 2]);
        app.wait(10).await;
        assert_eq!(app.starts(), [2, 3, 3]);

        app.change(of_all("enabledServices", json!(false))).await;
        app.wait(65).await;
        for id in ServiceId::ALL {
            app.connect(id).await;
        }
        assert_eq!((app.starts(), app.schedule()), ([2, 4, 4], off.clone()));
        app.wait(600).await;
        assert_eq!((app.starts(), app.schedule()), ([2, 4, 4], off));
    }

    #[tokio::test]
    async fn after_a_start_only_the_user_or_what_was_turned_on_asks() {
        const FIRST: &str = "아직 조회하지 않았습니다. [지금 동기화]를 누르세요.";
        use ServiceId::{Antigravity, Claude, Codex};
        let all = ServiceId::ALL.to_vec();
        for (i, (connected, hidden)) in [
            (vec![Claude], vec![]),
            (vec![Codex], vec![]),
            (vec![Antigravity], vec![]),
            (all.clone(), vec![]),
            (all.clone(), vec![Codex]),
            (all.clone(), vec![Claude, Antigravity]),
            (all.clone(), all),
        ]
        .into_iter()
        .enumerate()
        {
            let mut app = AllClis::new(&format!("all-start-{i}")).await;
            for &id in &connected {
                app.connect(id).await;
            }
            for &id in &hidden {
                app.change(json!({ "showServices": { id.key(): false } }))
                    .await;
            }
            let shown = |id: &ServiceId| connected.contains(id) && !hidden.contains(id);
            let shown: Vec<_> = ServiceId::ALL.into_iter().filter(shown).collect();
            let before = app.starts();
            app.restart().await;
            app.wait(600).await;
            assert_eq!(app.starts(), before, "{connected:?}: nobody has asked");
            let seen = || {
                let (snapshot, view) = app.core.state();
                let tip = tooltip(&snapshot, &view, now_ms());
                (json!(snapshot)["services"].clone(), tip)
            };
            let (cards, tip) = seen();
            let names: Vec<_> = cards.as_object().unwrap().keys().cloned().collect();
            assert_eq!(names.len(), shown.len());
            assert_eq!(tip.matches(FIRST).count(), usize::from(!shown.is_empty()));
            for id in ServiceId::ALL {
                let card = &cards[id.key()];
                assert_eq!(card.is_null(), !shown.contains(&id));
                assert_eq!(tip.contains(id.name()), shown.contains(&id), "{tip}");
                if shown.contains(&id) {
                    assert_eq!(card["status"], "idle");
                    for part in ["observedAtMs", "fiveHour", "weekly", "errorCode"] {
                        assert_eq!(card[part], Value::Null, "{part}");
                    }
                }
            }

            let once = ServiceId::ALL.map(|id| usize::from(connected.contains(&id)));
            let plus = |a: [usize; 3], n| [0, 1, 2].map(|i| a[i] + n * once[i]);
            app.refresh(Trigger::Manual).await;
            assert_eq!(app.starts(), plus(before, 1), "{connected:?}: once each");
            assert!(!seen().1.contains(FIRST));
            app.wait(600).await;
            assert_eq!(app.starts(), plus(before, 1));

            // What was turned on stays so, and begins with the start.
            app.change(of_all("autoRefresh", json!(true))).await;
            assert_eq!(app.starts(), plus(before, 2));
            app.restart().await;
            assert_eq!(app.starts(), plus(before, 3));
            app.refresh(Trigger::Scheduled).await;
            assert_eq!(app.starts(), plus(before, 3));
            for &id in &connected {
                assert_eq!(app.schedule()[id as usize], (json!(true), json!(300)));
            }
        }
    }

    #[tokio::test]
    async fn connecting_the_cli_of_claude_offers_to_pick_it() {
        let app = CliApp::on(Pc::new("claude-pick"), CLI_OFF);
        let user = User::new(true, None);
        let result = app.click(&user, false).await;
        assert_eq!(
            (user.asked(), notice(&result)),
            (vec!["offer"], json!("missingCli"))
        );
        assert!(app.card().is_none() && app.location().is_null());
        let picked = app.pc.root().join(r"bin\claude.exe");
        app.pc.install(&picked);
        let user = User::new(true, Some(&picked));
        assert!(app.click(&user, false).await.is_ok());
        assert_eq!(app.location()["kind"], "manual");
        // One in the usual place changes nothing until the user asks for it.
        app.pc.install(&app.pc.claude());
        app.pc.claude_script(&claude_answer(5.0));
        fs::write(picked.with_file_name("script"), claude_answer(6.0)).unwrap();
        app.refresh(Trigger::Manual).await;
        assert_eq!(app.used(), json!(6.0));
        fs::remove_file(&picked).unwrap();
        app.later(FIVE_MINUTES);
        app.refresh(Trigger::Manual).await;
        assert_eq!(app.card().unwrap()["errorCode"], "pathChanged");
        assert_eq!(app.core.aggregator.sync_choice(), None);
        assert_eq!(app.runs(), 0);
        let user = User::new(true, None);
        let result = (app.core).relocate_asking(CliKind::Claude, false, &user, absent);
        assert!(result.is_ok() && notice(&result).is_null());
        assert_eq!(app.location()["locationId"], "claudeNative");
        assert_eq!(app.card().unwrap()["errorCode"], Value::Null);
        assert_eq!(app.runs(), 0, "a new place is no reason to ask");
        app.refresh(Trigger::Manual).await;
        assert_eq!((app.runs(), app.used()), (1, json!(5.0)));

        // A version that nobody has checked is told once, when it is chosen.
        crate::providers::process_tests::set_version(&app.pc.claude(), [2, 1, 400, 0]);
        let result = (app.core).relocate_asking(CliKind::Claude, false, &user, absent);
        assert_eq!(
            (result.is_ok(), notice(&result)),
            (true, json!("newerVersion"))
        );
        crate::providers::process_tests::set_version(&app.pc.claude(), [2, 1, 300, 0]);
        app.refresh(Trigger::SettingsChange).await;
        assert_eq!(app.card().unwrap()["errorCode"], "unsupported");
        assert_eq!((app.runs(), app.core.aggregator.sync_choice()), (1, None));
    }

    /// Every few seconds it is looked at again whether the CLI of Claude can be run. As long as it
    /// cannot, nobody may be told to ask.
    #[tokio::test]
    async fn what_keeps_claude_from_running_is_over_only_when_it_is_gone() {
        type Act = fn(&Pc);
        fn folder(pc: &Pc) -> PathBuf {
            pc.root().join(r"local\tokusa\cli-work")
        }
        fn away(pc: &Pc) -> PathBuf {
            pc.claude().with_extension("away")
        }
        let cases: [(&str, &str, Act, Act); 7] = [
            (
                "a file in the work folder",
                "environmentUnsupported",
                |pc| {
                    fs::create_dir_all(folder(pc)).unwrap();
                    fs::write(folder(pc).join("file"), "mine").unwrap();
                },
                |pc| fs::remove_file(folder(pc).join("file")).unwrap(),
            ),
            (
                "a link in its place",
                "environmentUnsupported",
                |pc| {
                    let _ = fs::remove_dir(folder(pc));
                    fs::create_dir_all(pc.root().join("target")).unwrap();
                    crate::providers::process_tests::junction(
                        &folder(pc),
                        &pc.root().join("target"),
                    );
                },
                |pc| fs::remove_dir(folder(pc)).unwrap(),
            ),
            (
                "a file in its place",
                "environmentUnsupported",
                |pc| {
                    let _ = fs::remove_dir(folder(pc));
                    fs::write(folder(pc), "mine").unwrap();
                },
                |pc| fs::remove_file(folder(pc)).unwrap(),
            ),
            (
                "nothing can be made there",
                "environmentUnsupported",
                |pc| {
                    let _ = fs::remove_dir(folder(pc));
                    deny_adding(folder(pc).parent().unwrap());
                },
                |pc| allow_again(folder(pc).parent().unwrap()),
            ),
            (
                "the program is gone",
                "pathChanged",
                |pc| fs::rename(pc.claude(), away(pc)).unwrap(),
                |pc| fs::rename(away(pc), pc.claude()).unwrap(),
            ),
            (
                "too old",
                "unsupported",
                |pc| crate::providers::process_tests::set_version(&pc.claude(), [2, 1, 300, 0]),
                |pc| crate::providers::process_tests::set_version(&pc.claude(), [2, 1, 358, 0]),
            ),
            (
                "Windows may not start it",
                "pathChanged",
                |pc| deny(&pc.claude(), "(X)"),
                |pc| allow_again(&pc.claude()),
            ),
        ];
        for (name, code, make, undo) in cases {
            let app = CliApp::new("claude-stays", CLI_ON);
            let seen = |when: &str| {
                let card = app.card().unwrap();
                let can = app.core.aggregator.sync_choice();
                assert_eq!(
                    (&card["errorCode"], can),
                    (&json!(code), None),
                    "{name}, {when}"
                );
            };
            make(&app.pc);
            query(&app.core, Trigger::Manual).await;
            seen("asked");
            for _ in 0..3 {
                app.later(5000);
                poll(&app.core).await;
                seen("looked at again");
            }
            app.refresh(Trigger::Manual).await;
            seen("asked again");
            assert_eq!(app.runs(), 0, "{name}");
            undo(&app.pc);
            poll(&app.core).await;
            assert_eq!(app.card().unwrap()["errorCode"], Value::Null, "{name}");
            assert_eq!(
                app.core.aggregator.sync_choice(),
                Some(crate::models::SyncChoice::Possible)
            );
            app.refresh(Trigger::Manual).await;
            assert_eq!((app.runs(), app.used()), (1, json!(92.0)), "{name}");
        }
    }

    /// Windows itself refuses to start what looks fine. Only another file, or the user who chooses
    /// it again, is a reason to try once more.
    #[tokio::test]
    async fn a_program_that_windows_refuses_is_not_offered_again() {
        let app = CliApp::new("claude-refused", CLI_ON);
        crate::providers::process_tests::spoil(&app.pc.claude());
        let refused = |app: &CliApp, when: &str| {
            let card = app.card().unwrap();
            let can = app.core.aggregator.sync_choice();
            assert_eq!(
                (&card["errorCode"], can),
                (&json!("environmentUnsupported"), None),
                "{when}"
            );
        };
        query(&app.core, Trigger::Manual).await;
        refused(&app, "asked");
        for _ in 0..3 {
            app.refresh(Trigger::Manual).await;
            refused(&app, "looked at again");
        }
        // The user says that this is the one: it is tried again, and refused again.
        let user = User::new(true, None);
        let result = (app.core).relocate_asking(CliKind::Claude, false, &user, absent);
        assert!(result.is_ok());
        assert_eq!(
            app.core.aggregator.sync_choice(),
            Some(crate::models::SyncChoice::Possible)
        );
        app.refresh(Trigger::Manual).await;
        refused(&app, "chosen again");
        // Installed anew.
        app.pc.install(&app.pc.claude());
        poll(&app.core).await;
        assert_eq!(
            app.core.aggregator.sync_choice(),
            Some(crate::models::SyncChoice::Possible)
        );
        app.refresh(Trigger::Manual).await;
        assert_eq!((app.runs(), app.used()), (1, json!(92.0)));
    }

    #[tokio::test]
    async fn a_place_of_claude_that_is_lost_is_not_searched_for() {
        let mut app = CliApp::new("claude-lost", CLI_ON);
        let on = r#"{"schemaVersion":1,"claudeSource":"cli","enabledServices":{"claude":true},"autoRefresh":{"claude":true}}"#;
        fs::write(&app.settings, on).unwrap();
        fs::remove_file(app.pc.root().join(r"local\tokusa\cli-paths.json")).unwrap();
        for _ in 0..2 {
            app.restart();
            for trigger in [Trigger::Scheduled, Trigger::SettingsChange, Trigger::Manual] {
                app.refresh(trigger).await;
                assert_eq!(app.card().unwrap()["errorCode"], "pathChanged");
            }
            assert_eq!((searches(&app.core.places), app.runs()), (0, 0));
        }
    }

    #[tokio::test]
    async fn after_a_recovery_the_cli_of_claude_is_looked_for_by_the_first_sync() {
        for restart in [false, true] {
            let mut app = CliApp::new(&format!("claude-discover-{restart}"), CLI_ON);
            fs::write(&app.settings, "{").unwrap();
            app.refresh(Trigger::Scheduled).await;
            let user = User::new(true, None);
            assert!(app.click(&user, false).await.is_ok());
            assert_eq!(app.saved()["claudeSource"], "cli");
            assert_eq!(app.saved()["cliSetup"], json!({ "claude": "discoverOnce" }));
            for trigger in [Trigger::Scheduled, Trigger::SettingsChange] {
                app.refresh(trigger).await;
            }
            if restart {
                app.restart();
                app.refresh(Trigger::Scheduled).await;
            }
            assert_eq!((searches(&app.core.places), app.runs()), (0, 0));
            assert_eq!(
                app.core.aggregator.sync_choice(),
                Some(crate::models::SyncChoice::Possible)
            );
            app.refresh(Trigger::Manual).await;
            assert_eq!((searches(&app.core.places), app.runs()), (1, 1));
            assert_eq!(
                (app.saved()["cliSetup"].clone(), app.used()),
                (Value::Null, json!(92.0))
            );
        }
        // Nothing is found: only the user can say where it is.
        let app = CliApp::on(Pc::new("claude-discover-none"), CLI_ON);
        fs::write(&app.settings, "{").unwrap();
        app.refresh(Trigger::Scheduled).await;
        assert!(app.click(&User::new(true, None), false).await.is_ok());
        app.refresh(Trigger::Manual).await;
        assert_eq!(
            app.saved()["cliSetup"],
            json!({ "claude": "chooseRequired" })
        );
        assert_eq!(app.card().unwrap()["errorCode"], "missingCli");
        assert_eq!(app.core.aggregator.sync_choice(), None);
    }

    /// What Claude Code says of itself stays between it and the numbers.
    #[tokio::test]
    async fn nothing_but_the_numbers_of_claude_is_told_or_kept() {
        let good = claude_answer(92.0);
        for (name, script) in [
            ("good", good.clone()),
            (
                "strange",
                good.replace("\"num_turns\":0", "\"num_turns\":1"),
            ),
            ("failed", format!("tell MARK\n{good}exit 3\n")),
        ] {
            let app = CliApp::new(&format!("claude-private-{name}"), CLI_ON);
            app.pc.claude_script(&script);
            app.refresh(Trigger::Manual).await;
            assert_eq!(app.runs(), 1);
            let (snapshot, view) = app.core.state();
            let tooltip = tooltip(&snapshot, &view, now_ms());
            let sent = json!({ "snapshot": snapshot, "settings": view }).to_string();
            for told in [&sent, &tooltip] {
                assert!(
                    !told.contains("MARK") && !told.contains("claude.exe"),
                    "{told}"
                );
                assert!(!told.contains(app.pc.root().to_str().unwrap()), "{told}");
            }
            let mut folders = vec![app.pc.root().join("local"), app.pc.root().join("roaming")];
            while let Some(folder) = folders.pop() {
                for entry in fs::read_dir(folder).unwrap().map(Result::unwrap) {
                    if entry.path().is_dir() {
                        folders.push(entry.path());
                    } else {
                        let text =
                            String::from_utf8_lossy(&fs::read(entry.path()).unwrap()).into_owned();
                        assert!(!text.contains("MARK"), "{:?}", entry.path());
                    }
                }
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Meanwhile {
        Nothing,
        Relocate,
        PickOther,
        /// Something is in the work folder when the user closes the dialog, and then it is gone.
        BlockAndFree,
        Off,
        /// Connected again at once.
        Again,
        Switch,
        SwitchBack,
        AutoOff,
    }

    /// What the programs of one PC have come to, by what was seen inside of the runs.
    #[derive(Clone, Default)]
    struct Seen {
        made: usize,
        reaped: usize,
        let_go: usize,
        /// The most that were there at the same time.
        most: usize,
    }

    impl Seen {
        fn note(&mut self, moment: Moment) {
            match moment {
                Moment::Suspended => self.made += 1,
                Moment::Resuming => self.let_go += 1,
                Moment::Reaped => self.reaped += 1,
                _ => {}
            }
            self.most = self.most.max(self.made - self.reaped);
        }
    }

    /// The app on this PC, with these connected and refreshing themselves.
    fn core_on(pc: &Pc, kinds: &[CliKind]) -> Arc<Core> {
        core_with(pc, kinds, crate::diagnostics::Log::default())
    }

    fn core_with(pc: &Pc, kinds: &[CliKind], log: crate::diagnostics::Log) -> Arc<Core> {
        let file = pc.root().join(r"roaming\tokusa\settings.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut on = serde_json::Map::new();
        for kind in kinds {
            on.insert(kind.key().to_string(), true.into());
        }
        let settings = json!({
            "schemaVersion": 1, "claudeSource": "cli", "enabledServices": on, "autoRefresh": on,
        });
        fs::write(&file, settings.to_string()).unwrap();
        let places = pc.places();
        let aggregator = UsageAggregator::new(places.clone(), limits_file(pc)).with_log(log);
        let store = SettingsStore::load(Some(file), absent());
        Arc::new(Core::new(store, aggregator, places, limits_file(pc)))
    }

    /// A log that is full and stuck holds up neither a request, nor saving, nor the end of the app.
    #[tokio::test]
    async fn nothing_waits_for_a_log_that_is_stuck() {
        let pc = Pc::with_codex("log-stuck", "say MARK\n");
        let (sheet, gate) = crate::diagnostics::tests::stuck("core");
        let core = core_with(&pc, &[CliKind::Codex], sheet.log.clone());
        let begun = std::time::Instant::now();
        let plan = core.prepare_query(Trigger::Manual, ALL_SERVICES);
        assert_eq!(plan.permits.len(), 1);
        core.aggregator.run(plan.permits).await;
        assert!(core.state().0.services[&ServiceId::Codex]
            .error_code
            .is_some());
        let patch = json!({ "displayMode": "remaining", "enabledServices": { "codex": false } });
        let _ = core.update(&patch, |_| unreachable!(), absent);
        let saved = fs::read_to_string(pc.root().join(r"roaming\tokusa\settings.json")).unwrap();
        let saved: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(saved["displayMode"], "remaining");
        assert_eq!(saved["enabledServices"]["codex"], false);
        core.aggregator.quit();
        assert!(begun.elapsed() < std::time::Duration::from_secs(20));
        drop(core);
        drop(gate);
        // There was no room for it.
        assert_eq!(sheet.close().len(), 33);
    }

    /// Why a request is not wanted any more although the connection is the same one.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum TakenBack {
        Relocate,
        /// Neither the new place can be saved nor, until the end, any setting.
        RelocateUnsaved,
        PickSame,
        PickOther,
        /// Something is in the work folder when the app looks, and then it is gone.
        Blocked,
        AutoOff,
        /// Off, and at once on again.
        AutoAgain,
        /// The time for it has not come by the new interval.
        Longer,
    }

    /// With real processes: whatever becomes of a request, an unexpected program that was there with
    /// its own one turns the automatic refresh off. It makes no difference whether the request is void,
    /// at which moment that was, or whether the settings can be saved. Without such a program, nothing
    /// is left of a request that was void before anything ran.
    ///
    /// All of them take minutes, so every so many are tried. `TOKUSA_ODD_ONE_OF` says how many.
    #[test]
    fn an_unexpected_program_counts_whatever_becomes_of_the_request() {
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for moment in [
                Moment::Suspended,
                Moment::Watching,
                Moment::Ready,
                Moment::Wanted,
                Moment::Resumed,
                Moment::Decided,
                Moment::Ending,
            ] {
                for why in [
                    TakenBack::Relocate,
                    TakenBack::RelocateUnsaved,
                    TakenBack::PickSame,
                    TakenBack::PickOther,
                    TakenBack::Blocked,
                    TakenBack::AutoOff,
                    TakenBack::AutoAgain,
                    TakenBack::Longer,
                ] {
                    let mut odd = vec![
                        (Odd::Nothing, moment),
                        (Odd::Alarm, moment),
                        (Odd::Alarm, Moment::Reaped),
                    ];
                    // Once it has been told to end, Windows lets nothing else in.
                    if moment != Moment::Ending {
                        odd.push((Odd::Stranger, moment));
                    }
                    if moment < Moment::Resumed {
                        odd.push((Odd::Stranger, Moment::Ending));
                    }
                    cases.extend(odd.into_iter().map(|odd| (kind, moment, why, odd)));
                }
            }
        }
        let one_of = std::env::var("TOKUSA_ODD_ONE_OF").ok();
        let one_of = one_of.map_or(3, |n| n.parse().unwrap());
        let cases: Vec<_> = cases.into_iter().enumerate().step_by(one_of).collect();
        side_by_side(A_FEW, cases, |(n, (kind, moment, why, odd))| {
            odd_and_taken_back(n, kind, moment, why, odd)
        });
    }

    async fn odd_and_taken_back(
        n: usize,
        kind: CliKind,
        moment: Moment,
        why: TakenBack,
        odd: (Odd, Moment),
    ) {
        const REST: i64 = 100_000;
        let (case, key) = (format!("{kind:?} {moment:?} {why:?} {odd:?}"), kind.key());
        let mut pc = Pc::answering(&format!("oddly-{n}"), kind);
        let first = pc.exe(kind);
        let second = pc.root().join("bin").join(kind.exe_name());
        pc.install(&second);
        let script = |exe: &PathBuf| exe.with_file_name("script");
        // Whatever is done right after it has begun may take longer than it may take to end. So it
        // begins to answer only when the app listens, which closes the input of these two.
        if kind != CliKind::Codex {
            let answer = fs::read_to_string(script(&first)).unwrap();
            fs::write(script(&first), format!("until-closed\n{answer}")).unwrap();
        }
        fs::copy(script(&first), script(&second)).unwrap();
        let settings = pc.root().join(r"roaming\tokusa\settings.json");
        let folder = pc.root().join(r"local\tokusa");
        let app: Arc<std::sync::OnceLock<std::sync::Weak<Core>>> = Arc::default();
        let (there, picks) = (app.clone(), second.clone());
        // Neither happens in the first run.
        let (odd_now, act_now) = (Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)));
        let (is_time, file) = (act_now.clone(), settings.clone());
        let (done, is_done) = channel();
        // What is done in the thread of the watcher is done before the run looks at what it has heard.
        // Otherwise the user could turn it on again right after that was known.
        let is_acting = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acts = is_acting.clone();
        pc.interfere_oddly(odd_now.clone(), move |now| {
            let is_mine = is_time.lock().unwrap().take_if(|at| *at == now).is_some();
            if !is_mine {
                let until = std::time::Instant::now() + Duration::from_secs(10);
                while now == Moment::Decided && acts.load(std::sync::atomic::Ordering::SeqCst) {
                    assert!(std::time::Instant::now() < until);
                    std::thread::sleep(Duration::from_millis(1));
                }
                return;
            }
            let core = there.get().unwrap().upgrade().unwrap();
            let user = |picks| User::new(true, picks);
            let update = |patch| drop(core.update(&patch, no_run, absent));
            let auto = |on: bool| update(json!({ "autoRefresh": { key: on } }));
            let keep = |path: &PathBuf| {
                let mut open = fs::OpenOptions::new();
                open.read(true).share_mode(1).open(path).unwrap()
            };
            let mut kept = None;
            let mut fine = true;
            match why {
                TakenBack::Relocate => {
                    fine = core
                        .relocate_asking(kind, false, &user(None), absent)
                        .is_ok();
                }
                TakenBack::RelocateUnsaved => {
                    let _places = keep(&folder.join("cli-paths.json"));
                    kept = Some(keep(&file));
                    let user = user(None);
                    fine = !core.relocate_asking(kind, false, &user, absent).is_ok();
                }
                TakenBack::PickSame | TakenBack::PickOther => {
                    let exe = match why {
                        TakenBack::PickSame => &first,
                        _ => &picks,
                    };
                    let user = user(Some(exe));
                    fine = core.relocate_asking(kind, true, &user, absent).is_ok();
                }
                TakenBack::Blocked => {
                    let litter = folder.join(r"cli-work\file");
                    fs::write(&litter, "mine").unwrap();
                    let _ = core.relocate_asking(kind, true, &user(None), absent);
                    fs::remove_file(litter).unwrap();
                }
                TakenBack::AutoOff => auto(false),
                TakenBack::AutoAgain => {
                    auto(false);
                    auto(true);
                }
                TakenBack::Longer => {
                    update(json!({ "refreshIntervalSec": { key: 600 } }));
                }
            }
            // Something of it is still there.
            let changes = shown::take();
            fine &= changes.iter().all(|change| change.permits.is_empty());
            for trigger in [Trigger::Scheduled, Trigger::Manual] {
                fine &= core.prepare_query(trigger, ALL_SERVICES).permits.is_empty();
            }
            done.send((fine, kept)).unwrap();
            acts.store(false, std::sync::atomic::Ordering::SeqCst);
        });
        let on = json!({ key: true });
        let start = json!({
            "schemaVersion": 1, "claudeSource": "cli", "enabledServices": on, "autoRefresh": on,
            "refreshIntervalSec": { key: 90 },
        });
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, start.to_string()).unwrap();
        let (places, later) = (pc.places(), Arc::new(std::sync::atomic::AtomicI64::new(0)));
        let time = move |start: i64, later: &std::sync::atomic::AtomicI64| {
            start + later.load(std::sync::atomic::Ordering::SeqCst)
        };
        let (clock, counter) = (later.clone(), later.clone());
        let began = now_ms();
        let cli = |kind| Provider::Cli(kind, places.clone());
        let aggregator = UsageAggregator::with_claude_cli(
            [
                Provider::Claude(limits_file(&pc)),
                cli(CliKind::Codex),
                cli(CliKind::Antigravity),
            ],
            cli(CliKind::Claude),
            move || time(began, &clock),
            move || time(0, &counter),
        );
        let wait = |ms| {
            later.fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
        };
        let store = SettingsStore::load(Some(settings.clone()), absent());
        let core = Arc::new(Core::new(store, aggregator, places, limits_file(&pc)));
        // Like in the app, whatever is told from anywhere is saved at once.
        let told = Arc::downgrade(&core);
        core.aggregator.on_change(move || {
            if let Some(core) = told.upgrade() {
                core.settle();
            }
        });
        app.set(Arc::downgrade(&core)).unwrap();
        let starts = || {
            let second = fs::read_to_string(second.with_file_name("starts"));
            (pc.starts(kind), second.unwrap_or_default().len())
        };
        let state = || {
            let (snapshot, view) = core.state();
            let (snapshot, view) = (json!(snapshot), json!(view));
            (snapshot["services"][key].clone(), view)
        };

        query(&core, Trigger::Scheduled).await;
        assert_eq!(starts(), (1, 0), "{case}");
        let first_at = state().0["sync"]["completedAtMs"].clone();
        assert_eq!(first_at, json!(began), "{case}");
        wait(REST);
        *act_now.lock().unwrap() = Some(moment);
        *odd_now.lock().unwrap() = Some(odd);
        is_acting.store(
            moment == Moment::Watching,
            std::sync::atomic::Ordering::SeqCst,
        );
        query(&core, Trigger::Scheduled).await;
        let (fine, kept) = is_done.recv_timeout(Duration::from_secs(10)).expect(&case);
        ended(&core).await;
        let has_run = moment >= Moment::Resumed;
        assert!(fine, "{case}");
        let is_odd = odd.0 != Odd::Nothing;
        let mut wanted = starts();
        // It may have been ended before it could note that it has begun.
        if !(is_odd && moment == Moment::Resumed && wanted == (1, 0)) {
            assert_eq!(wanted, (1 + usize::from(has_run), 0), "{case}");
        }

        // Whoever has told the settings may be a moment later than the end of the run.
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while is_odd && state().1["autoRefresh"][key] == json!(true) {
            assert!(std::time::Instant::now() < until, "{case}: {:?}", state());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let (card, view) = state();
        let shown = format!("{case}: {card} {view}");
        let auto = !is_odd && why != TakenBack::AutoOff;
        assert_eq!(view["autoRefresh"][key], json!(auto), "{shown}");
        let code = &card["errorCode"];
        assert_eq!(*code == json!("unexpectedChild"), is_odd, "{shown}");
        let is_unsaved = kept.is_some();
        let warning = json!("autoRefreshStopSessionOnly");
        let warns = view["saveWarning"].as_array().unwrap().contains(&warning);
        assert_eq!(warns, is_odd && is_unsaved, "{shown}");
        let saved: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        let is_saved = saved["autoRefresh"][key] == json!(auto);
        assert_eq!(is_saved, !(is_odd && is_unsaved), "{shown} {saved}");
        // Only what was found while it could still be taken back has stopped the schedule as well.
        let blocked = why == TakenBack::Blocked && !has_run;
        assert_eq!(view["retryRequiresUser"][key], json!(blocked), "{shown}");
        let next = card["sync"]["retryAtMs"].as_i64().map(|at| at - began);
        let ended_at = card["sync"]["completedAtMs"].as_i64().unwrap() - began;
        if is_odd {
            assert_eq!((next, ended_at), (None, REST), "{shown}");
        } else {
            assert_eq!(ended_at, if has_run { REST } else { 0 }, "{shown}");
            let every = if why == TakenBack::Longer {
                600_000
            } else {
                90_000
            };
            let due = (auto && !blocked).then_some(ended_at + every);
            // The first round after it was turned on is shown as begun.
            let is_first = why == TakenBack::AutoAgain && !has_run;
            assert_eq!(next, due.filter(|_| !is_first), "{shown}");
        }

        // The schedule goes on only if nothing was wrong and it is time.
        let goes_on = !is_odd && auto && !blocked && !has_run && why != TakenBack::Longer;
        assert_eq!(core.aggregator.is_due(), goes_on, "{shown}");
        query(&core, Trigger::Scheduled).await;
        let mut count = |by: usize| {
            if why == TakenBack::PickOther {
                wanted.1 += by;
            } else {
                wanted.0 += by;
            }
            wanted
        };
        assert_eq!(starts(), count(usize::from(goes_on)), "{shown}");
        if is_odd {
            for _ in 0..3 {
                wait(3_600_000);
                assert!(!core.aggregator.is_due(), "{case}");
                query(&core, Trigger::Scheduled).await;
            }
            assert_eq!(starts(), count(0), "{case}: it began again");
            // The user can ask, and that turns nothing on again.
            query(&core, Trigger::Manual).await;
            assert_eq!(starts(), count(1), "{case}");
            wait(3_600_000);
            query(&core, Trigger::Scheduled).await;
            assert_eq!(starts(), count(0), "{case}: it began after a sync");
            assert_eq!(state().1["autoRefresh"][key], json!(false), "{case}");
        }
        drop(kept);
        pc.assert_nothing_is_running();
    }

    /// What is in the way of the next run after an unexpected program.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum InTheWay {
        Nothing,
        /// Something is in the work folder.
        Folder,
        /// Nobody knows any longer where the program is.
        Places,
        /// The program is gone. Windows prevents that while it is asked.
        Program,
    }

    /// When that came about.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Since {
        /// Before the program could run. The app has noticed it before the unexpected program.
        Ready,
        /// Right after its answer, when nobody looks.
        Decided,
        /// After all of it was over.
        Over,
    }

    /// With real processes: after an unexpected program, nobody is told to ask while that cannot be
    /// done, and nothing gives the automatic refresh back. `TOKUSA_IN_THE_WAY_REPORT` names a file for
    /// what the screens get.
    #[test]
    fn what_is_in_the_way_is_told_also_after_an_unexpected_program() {
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for since in [Since::Ready, Since::Decided, Since::Over] {
                for way in [InTheWay::Nothing, InTheWay::Folder, InTheWay::Places] {
                    cases.push((kind, since, way));
                }
            }
            cases.push((kind, Since::Over, InTheWay::Program));
        }
        let report = Mutex::new(Vec::new());
        side_by_side(A_FEW, cases, |(kind, since, way)| {
            in_the_way(kind, since, way, &report)
        });
        if let Some(file) = std::env::var_os("TOKUSA_IN_THE_WAY_REPORT") {
            let mut lines = report.into_inner().unwrap();
            lines.sort();
            fs::write(file, lines.join("\n")).unwrap();
        }
    }

    async fn in_the_way(kind: CliKind, since: Since, way: InTheWay, report: &Mutex<Vec<String>>) {
        use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
        let (case, key) = (format!("{kind:?} {since:?} {way:?}"), kind.key());
        let i = ServiceId::from(kind) as usize;
        let mut pc = Pc::answering(
            &format!("way-{}{}{}", kind as u8, since as u8, way as u8),
            kind,
        );
        let folder = pc.root().join(r"local\tokusa");
        let (file, away) = match way {
            InTheWay::Program => (pc.exe(kind), pc.exe(kind).with_extension("away")),
            _ => (folder.join("cli-paths.json"), folder.join("away")),
        };
        let litter = folder.join(r"cli-work\file");
        let put = move |there: bool| match (way, there) {
            (InTheWay::Nothing, _) => {}
            (InTheWay::Folder, true) => fs::write(&litter, "mine").unwrap(),
            (InTheWay::Folder, false) => fs::remove_file(&litter).unwrap(),
            (_, true) => fs::rename(&file, &away).unwrap(),
            (_, false) => fs::rename(&away, &file).unwrap(),
        };
        let code = match way {
            InTheWay::Nothing => "unexpectedChild",
            InTheWay::Folder => "environmentUnsupported",
            InTheWay::Places | InTheWay::Program => "pathChanged",
        };
        let blocked = way != InTheWay::Nothing;

        let app: Arc<std::sync::OnceLock<std::sync::Weak<Core>>> = Arc::default();
        let (there, put_there) = (app.clone(), put.clone());
        let odd = Arc::new(Mutex::new(None));
        let (is_armed, seen) = (odd.clone(), Arc::new(Mutex::new(None)));
        let noted = seen.clone();
        let moment = match since {
            Since::Ready => Moment::Ready,
            Since::Decided | Since::Over => Moment::Decided,
        };
        // The unexpected program is taken out right before this.
        let armed = Arc::new(Mutex::new(false));
        let is_time = armed.clone();
        pc.interfere_oddly(odd, move |now| {
            if now != moment || !std::mem::take(&mut *is_time.lock().unwrap()) {
                return;
            }
            if since != Since::Over {
                put_there(true);
            }
            if since == Since::Ready {
                // The user opens the file dialog and closes it again.
                let core = there.get().unwrap().upgrade().unwrap();
                let _ = core.relocate_asking(kind, true, &User::new(true, None), absent);
                let error = core.state().0.services[&ServiceId::from(kind)].error_code;
                *noted.lock().unwrap() = Some((error, core.aggregator.sync_choice()));
            }
        });
        let settings = pc.root().join(r"roaming\tokusa\settings.json");
        let on = json!({ key: true });
        let start = json!({
            "schemaVersion": 1, "claudeSource": "cli", "enabledServices": on, "autoRefresh": on,
        });
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, start.to_string()).unwrap();
        let (places, later) = (pc.places(), Arc::new(AtomicI64::new(0)));
        let (clock, counter, began) = (later.clone(), later.clone(), now_ms());
        let cli = |kind| Provider::Cli(kind, places.clone());
        let aggregator = UsageAggregator::with_claude_cli(
            [
                Provider::Claude(limits_file(&pc)),
                cli(CliKind::Codex),
                cli(CliKind::Antigravity),
            ],
            cli(CliKind::Claude),
            move || began + clock.load(SeqCst),
            move || counter.load(SeqCst),
        );
        let store = SettingsStore::load(Some(settings.clone()), absent());
        let core = Arc::new(Core::new(store, aggregator, places, limits_file(&pc)));
        let told = Arc::downgrade(&core);
        core.aggregator.on_change(move || {
            if let Some(core) = told.upgrade() {
                core.settle();
            }
        });
        app.set(Arc::downgrade(&core)).unwrap();
        // Everything that says whether the user can ask, before anybody tries it.
        let check = |step: &str, code: Option<&str>, can: bool, held: bool| {
            let (snapshot, view) = core.state();
            let choice = core.aggregator.sync_choice();
            let (snapshot, view) = (json!(snapshot), json!(view));
            let card = &snapshot["services"][key];
            let shown = format!("{case}, {step}: {card} {view}");
            assert_eq!(card["errorCode"].as_str(), code, "{shown}");
            assert_eq!(
                choice,
                can.then_some(SyncChoice::Possible),
                "{shown}: the menu"
            );
            assert_eq!(card["sync"]["retryAtMs"], Value::Null, "{shown}");
            assert_eq!(view["autoRefresh"][key], json!(false), "{shown}");
            assert_eq!(view["retryRequiresUser"][key], json!(held), "{shown}");
            let saved: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            assert_eq!(saved["autoRefresh"][key], json!(false), "{shown}");
            let is_saved = saved["retryRequiresUser"][key] == json!(true);
            assert_eq!(is_saved, held, "{shown} {saved}");
            assert!(!core.aggregator.is_due(), "{shown}");
            // Nobody asks with it, so it leaves nothing.
            let plan = core.prepare_query(Trigger::Manual, ALL_SERVICES);
            assert_eq!(plan.permits.len(), usize::from(can), "{shown}: a sync");
            report.lock().unwrap().push(
                json!({
                    "case": case, "step": step, "key": key, "nowMs": core.aggregator.now_ms(),
                    "snapshot": snapshot, "settings": view, "menu": can, "permits": plan.permits.len(),
                })
                .to_string(),
            );
        };

        *is_armed.lock().unwrap() = Some((Odd::Alarm, moment));
        *armed.lock().unwrap() = true;
        query(&core, Trigger::Scheduled).await;
        ended(&core).await;
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while json!(core.state().1)["autoRefresh"][key] == json!(true) {
            assert!(std::time::Instant::now() < until, "{case}: nobody was told");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        if since == Since::Ready {
            let error = blocked.then_some(code);
            let noticed = Some((error, Some(SyncChoice::Running)));
            assert_eq!(*seen.lock().unwrap(), noticed, "{case}");
        }
        let mut starts = usize::from(since != Since::Ready);
        assert_eq!(pc.starts(kind), starts, "{case}");
        later.fetch_add(70_000, SeqCst);
        if since == Since::Over {
            check("0 before", Some("unexpectedChild"), true, false);
            put(true);
        } else {
            // Without waiting for the next look.
            check("1 at once", Some(code), !blocked, blocked);
        }
        for step in ["2 looked", "3 looked", "4 looked", "5 looked"] {
            later.fetch_add(5_000, SeqCst);
            poll(&core).await;
            check(step, Some(code), !blocked, blocked);
        }
        put(false);
        later.fetch_add(5_000, SeqCst);
        poll(&core).await;
        let code = (!blocked).then_some("unexpectedChild");
        check("6 free", code, true, blocked);
        for _ in 0..3 {
            later.fetch_add(3_600_000, SeqCst);
            query(&core, Trigger::Scheduled).await;
            poll(&core).await;
        }
        assert_eq!(pc.starts(kind), starts, "{case}: it began by itself");
        query(&core, Trigger::Manual).await;
        ended(&core).await;
        core.settle();
        starts += 1;
        assert_eq!(pc.starts(kind), starts, "{case}");
        later.fetch_add(70_000, SeqCst);
        check("7 asked", None, true, false);
        later.fetch_add(3_600_000, SeqCst);
        query(&core, Trigger::Scheduled).await;
        assert_eq!(pc.starts(kind), starts, "{case}: a sync has turned it on");
        assert!(core.state().0.services[&ServiceId::ALL[i]]
            .error_code
            .is_none());
        pc.assert_nothing_is_running();
    }

    /// With real processes: what was allowed is gone after the program was checked, while it is made,
    /// after that, while its watcher starts, or right before it would be let go. It never runs then,
    /// nothing else is asked until nothing of it is left, and after that the user can ask at once.
    #[test]
    fn a_program_that_is_there_already_never_runs_for_what_is_gone() {
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for moment in [
                Moment::Checked,
                Moment::Making,
                Moment::Suspended,
                Moment::Watching,
                Moment::Ready,
                Moment::Wanted,
            ] {
                for other in [
                    Meanwhile::Nothing,
                    Meanwhile::Relocate,
                    Meanwhile::PickOther,
                    Meanwhile::BlockAndFree,
                    Meanwhile::Off,
                    Meanwhile::Again,
                    Meanwhile::Switch,
                    Meanwhile::SwitchBack,
                    Meanwhile::AutoOff,
                ] {
                    let switches = matches!(other, Meanwhile::Switch | Meanwhile::SwitchBack);
                    if !switches || kind == CliKind::Claude {
                        let triggers = [Trigger::Manual, Trigger::Scheduled];
                        cases.extend(triggers.map(|trigger| (kind, moment, trigger, other)));
                    }
                }
            }
        }
        side_by_side(A_FEW, cases, |(kind, moment, trigger, other)| {
            gone(kind, moment, trigger, other)
        });
    }

    async fn gone(kind: CliKind, moment: Moment, trigger: Trigger, other: Meanwhile) {
        let case = format!("{kind:?} {moment:?} {trigger:?} {other:?}");
        // Short, as the whole path of a program has to be.
        let (by, what) = (u8::from(trigger == Trigger::Manual), other as u8);
        let mut pc = Pc::answering(
            &format!("gone-{}{}{by}{what}", kind as u8, moment as u8),
            kind,
        );
        let second = pc.root().join("bin").join(kind.exe_name());
        pc.install(&second);
        let script = |exe: &PathBuf| exe.with_file_name("script");
        fs::copy(script(&pc.exe(kind)), script(&second)).unwrap();
        let (key, picks) = (kind.key(), second.clone());
        // The user has asked for that one, whatever the schedule does.
        let runs = match other {
            Meanwhile::Nothing => true,
            Meanwhile::AutoOff => trigger == Trigger::Manual,
            _ => false,
        };
        let folder = pc.root().join(r"local\tokusa\cli-work");
        let app: Arc<std::sync::OnceLock<std::sync::Weak<Core>>> = Arc::default();
        let (there, times) = (app.clone(), std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let note = seen.clone();
        let (done, is_done) = channel();
        pc.interfere(move |now| {
            note.lock().unwrap().note(now);
            if now != moment || times.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                return;
            }
            let core = there.get().unwrap().upgrade().unwrap();
            let user = User::new(true, None);
            let update = |patch| drop(core.update(&patch, no_run, absent));
            let mut fine = true;
            match other {
                Meanwhile::Nothing => {}
                Meanwhile::Relocate => {
                    fine &= core.relocate_asking(kind, false, &user, absent).is_ok();
                }
                Meanwhile::PickOther => {
                    let user = User::new(true, Some(&picks));
                    fine &= core.relocate_asking(kind, true, &user, absent).is_ok();
                }
                Meanwhile::BlockAndFree => {
                    fs::write(folder.join("file"), "mine").unwrap();
                    let _ = core.relocate_asking(kind, true, &user, absent);
                    fs::remove_file(folder.join("file")).unwrap();
                }
                Meanwhile::Off | Meanwhile::Again => {
                    update(json!({ "enabledServices": { key: false } }));
                }
                Meanwhile::Switch => update(json!({ "claudeSource": "statusline" })),
                Meanwhile::SwitchBack => {
                    update(json!({ "claudeSource": "statusline" }));
                    update(json!({ "claudeSource": "cli" }));
                }
                Meanwhile::AutoOff => update(json!({ "autoRefresh": { key: false } })),
            }
            if matches!(other, Meanwhile::Again | Meanwhile::SwitchBack) {
                let id = ServiceId::from(kind);
                fine &= core.connect_asking(id, false, &user, absent).is_ok();
            }
            // Something of it is still there, so nobody is asked now, for whatever reason.
            let changes = shown::take();
            fine &= changes.iter().all(|change| change.permits.is_empty());
            let mut asked = Vec::new();
            for trigger in [Trigger::Poll, Trigger::Scheduled, Trigger::Manual] {
                asked.push(core.prepare_query(trigger, ALL_SERVICES));
            }
            let ours = |permit: &QueryPermit| permit.id() == ServiceId::from(kind);
            if other == Meanwhile::Switch {
                // What the status line has received may be read.
                asked.clear();
            }
            if !matches!(other, Meanwhile::Off | Meanwhile::Switch) {
                fine &= core.aggregator.sync_choice() == Some(SyncChoice::Running);
            }
            if let Some(plan) = asked.into_iter().find(|plan| plan.permits.iter().any(ours)) {
                // Then there would be two of them.
                fine = false;
                let app = core.clone();
                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread();
                    let runtime = { runtime }.enable_all().build().unwrap();
                    runtime.block_on(app.aggregator.run(plan.permits));
                });
                std::thread::sleep(Duration::from_millis(500));
            }
            done.send(fine).unwrap();
        });
        let core = core_on(&pc, &[kind]);
        app.set(Arc::downgrade(&core)).unwrap();
        let starts = || {
            let second = fs::read_to_string(second.with_file_name("starts"));
            (pc.starts(kind), second.unwrap_or_default().len())
        };

        query(&core, trigger).await;
        let fine = is_done.recv_timeout(Duration::from_secs(10)).expect(&case);
        ended(&core).await;
        let most = seen.lock().unwrap().most;
        assert!(fine && most <= 1, "{case}: {most} at once");
        core.settle();
        assert_eq!(starts(), (usize::from(runs), 0), "{case}");
        let (snapshot, view) = core.state();
        let shown = json!({ "snapshot": snapshot, "settings": view });
        let held = shown["settings"]["retryRequiresUser"][key] == json!(true);
        assert_eq!(held, other == Meanwhile::BlockAndFree, "{case}: {shown}");
        let is_over = |runs: usize| {
            let seen = seen.lock().unwrap().clone();
            assert_eq!((seen.let_go, seen.reaped), (runs, seen.made), "{case}");
            assert!(seen.most <= 1, "{case}: {} at once", seen.most);
        };
        is_over(usize::from(runs));
        if runs {
            return;
        }
        let card = &shown["snapshot"]["services"][key];
        if matches!(other, Meanwhile::Off | Meanwhile::Switch) {
            assert!(card.is_null(), "{case}: {shown}");
        } else {
            // It can be asked at once, as nothing has run.
            let left = ["completedAtMs", "manualAtMs"].map(|name| card["sync"][name].clone());
            assert_eq!(left, [Value::Null, Value::Null], "{case}: {shown}");
            query(&core, Trigger::Poll).await;
            query(&core, Trigger::Manual).await;
            let next = if other == Meanwhile::PickOther {
                (0, 1)
            } else {
                (1, 0)
            };
            assert_eq!(starts(), next, "{case}: the next one");
            is_over(1);
        }
        pc.assert_nothing_is_running();
    }

    /// Nothing is left of any program. Until then, nothing else can be asked.
    async fn ended(core: &Core) {
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while core.aggregator.ending() != [false; 3] {
            assert!(
                std::time::Instant::now() < until,
                "something is still there"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Windows takes long to end it, and that something was wrong is known before. The automatic refresh
    /// is off, also in the file, while the program is still there. Once it is over, nothing is
    /// told twice: whoever has turned it on meanwhile has turned it on.
    #[test]
    fn an_unexpected_program_is_told_before_the_end_of_the_run() {
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for moment in [
                Moment::Suspended,
                Moment::Ready,
                Moment::Resumed,
                Moment::Decided,
            ] {
                for odd in [Odd::Alarm, Odd::Stranger] {
                    for again in [false, true] {
                        cases.push((kind, moment, odd, again));
                    }
                }
            }
        }
        side_by_side(A_FEW, cases, |(kind, moment, odd, again)| async move {
            let case = format!("{kind:?} {moment:?} {odd:?} {again}");
            let name = format!("soon-{}{}{}{again}", kind as u8, moment as u8, odd as u8);
            let mut pc = Pc::answering(&name, kind);
            let odd_now = Arc::new(Mutex::new(Some((odd, moment))));
            let ((here, there), (go_on, wait)) = (channel(), channel::<()>());
            let wait = Mutex::new(wait);
            // The watcher may see it only after the program was let go.
            let has_run = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let runs = has_run.clone();
            // The first look after that is the one at the count, which comes before anything is ended.
            pc.interfere_oddly(odd_now, move |now| {
                if now == Moment::Resumed {
                    runs.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                if now == Moment::Reaped {
                    here.send(()).unwrap();
                    let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(20));
                }
            });
            let core = core_on(&pc, &[kind]);
            let told = Arc::downgrade(&core);
            core.aggregator.on_change(move || {
                if let Some(core) = told.upgrade() {
                    core.settle();
                }
            });
            let app = core.clone();
            let asks = std::thread::spawn(move || {
                let plan = app.prepare_query(Trigger::Manual, ALL_SERVICES);
                let runtime = tokio::runtime::Builder::new_current_thread();
                let runtime = { runtime }.enable_all().build().unwrap();
                runtime.block_on(app.aggregator.run(plan.permits));
            });
            there.recv_timeout(Duration::from_secs(20)).expect(&case);
            let key = kind.key();
            let file = pc.root().join(r"roaming\tokusa\settings.json");
            let saved = || {
                let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                saved["autoRefresh"][key].clone()
            };
            let shown = || {
                let (snapshot, view) = core.state();
                let card = json!(snapshot)["services"][key].clone();
                let auto = json!(view)["autoRefresh"][key].clone();
                (
                    card["errorCode"].clone(),
                    auto,
                    card["sync"]["phase"] == "running",
                )
            };
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while saved() != json!(false) {
                assert!(std::time::Instant::now() < until, "{case}");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let off = (json!("unexpectedChild"), json!(false), true);
            assert_eq!(shown(), off, "{case}");
            if again {
                let patch = json!({ "autoRefresh": { key: true } });
                drop(core.update(&patch, no_run, absent));
            }
            go_on.send(()).unwrap();
            asks.join().unwrap();
            ended(&core).await;
            core.settle();
            // If it never ran, what the user has turned on begins as soon as nothing is left.
            let begins = again && !has_run.load(std::sync::atomic::Ordering::SeqCst);
            let wanted = (json!("unexpectedChild"), json!(again), begins);
            assert_eq!((shown(), saved()), (wanted, json!(again)), "{case}");
            assert_eq!(core.aggregator.is_due(), begins, "{case}");
            pc.assert_nothing_is_running();
        });
    }

    /// Something of Windows takes long for one CLI: making its program, letting it go, ending it, or
    /// seeing that nothing is left. Nobody else waits for that. `TOKUSA_SLOW_MS` says how long, and
    /// `TOKUSA_SLOW_REPORT` names a file for what the others needed meanwhile.
    #[test]
    fn nobody_else_waits_for_windows() {
        let slow = std::env::var("TOKUSA_SLOW_MS").ok();
        let slow = Duration::from_millis(slow.map_or(500, |ms| ms.parse().unwrap()));
        let mut cases = Vec::new();
        for kind in CliKind::ALL {
            for moment in [
                Moment::Making,
                Moment::Resuming,
                Moment::Ending,
                Moment::Reaped,
            ] {
                cases.push((kind, moment));
            }
        }
        let report = Mutex::new(Vec::new());
        side_by_side(A_FEW, cases, |(kind, moment)| {
            let report = &report;
            async move {
                let needed = slow_windows(kind, moment, slow).await;
                let line = format!("{} | {moment:?} | {}", kind.key(), needed.join(" | "));
                report.lock().unwrap().push(line);
            }
        });
        if let Some(file) = std::env::var_os("TOKUSA_SLOW_REPORT") {
            let mut lines = report.into_inner().unwrap();
            lines.sort();
            fs::write(file, lines.join("\n") + "\n").unwrap();
        }
    }

    async fn slow_windows(kind: CliKind, moment: Moment, slow: Duration) -> Vec<String> {
        let case = format!("{kind:?} {moment:?}");
        let mut pc = Pc::answering(&format!("slow-{}{}", kind as u8, moment as u8), kind);
        for other in CliKind::ALL.into_iter().filter(|other| *other != kind) {
            let good = Pc::answering(
                &format!("sl-{}{}{}", kind as u8, moment as u8, other as u8),
                other,
            );
            pc.install(&pc.exe(other));
            let script = |pc: &Pc| pc.exe(other).with_file_name("script");
            fs::copy(script(&good), script(&pc)).unwrap();
            assert!(pc.places().connect(other, None).is_ok());
        }
        let ((here, there), times) = (channel(), std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let note = seen.clone();
        pc.interfere(move |now| {
            // Only the first one, which is the one that is meant.
            let is_first = || times.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            if now == moment && is_first() {
                here.send(()).unwrap();
                std::thread::sleep(slow);
            }
            note.lock().unwrap().note(now);
        });
        let core = core_on(&pc, &CliKind::ALL);
        let (id, app) = (ServiceId::from(kind), core.clone());
        let asks = tokio::task::spawn_blocking(move || {
            let plan = app.prepare_query(Trigger::Manual, only(id));
            assert_eq!(plan.permits.len(), 1);
            let runtime = tokio::runtime::Builder::new_current_thread();
            let runtime = { runtime }.enable_all().build().unwrap();
            runtime.block_on(app.aggregator.run(plan.permits));
        });
        there.recv_timeout(Duration::from_secs(20)).expect(&case);
        let since = std::time::Instant::now();
        let mut needed = Vec::new();
        let mut note_time = |what: &str, begun: std::time::Instant| {
            let took = begun.elapsed();
            // Far below what is slow, but this PC may be busy with other tests.
            assert!(took < Duration::from_secs(10), "{case}: {what} {took:?}");
            needed.push(format!("{what} {} ms", took.as_millis()));
        };
        let key = kind.key();
        let update = |patch| drop(core.update(&patch, no_run, absent));
        let begun = std::time::Instant::now();
        drop((core.settings(), core.state()));
        note_time("look", begun);
        let begun = std::time::Instant::now();
        update(json!({ "refreshIntervalSec": { key: 600 } }));
        note_time("interval", begun);
        let begun = std::time::Instant::now();
        // This one is still there, so only the others are asked.
        let plan = core.prepare_query(Trigger::Manual, ALL_SERVICES);
        let asked: Vec<_> = plan.permits.iter().map(QueryPermit::id).collect();
        assert!(asked.len() == 2 && !asked.contains(&id), "{case}");
        core.aggregator.run(plan.permits).await;
        note_time("others", begun);
        for other in CliKind::ALL.into_iter().filter(|other| *other != kind) {
            assert_eq!(pc.starts(other), 1, "{case}");
        }
        let begun = std::time::Instant::now();
        update(json!({ "enabledServices": { key: false } }));
        note_time("off", begun);
        let is_slow = since.elapsed() < slow;
        needed.push(format!("meanwhile {is_slow}"));
        tokio::task::spawn_blocking(move || drop(asks))
            .await
            .unwrap();
        ended(&core).await;
        assert!(since.elapsed() >= slow, "{case}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.made, seen.reaped, "{case}");
        // It was not made to run after the user has disconnected it.
        let runs = usize::from(moment != Moment::Making);
        assert!(!is_slow || seen.let_go == 2 + runs, "{case}");
        needed
    }

    /// The file with the places is written slowly, and the program is ready to be let go by then. It is
    /// cancelled meanwhile, and in the end the file cannot be written. With `TOKUSA_SLOW_MS`, its time
    /// is over instead, which takes as long as a request may.
    #[test]
    fn nothing_is_let_go_after_it_was_cancelled_during_a_slow_save() {
        let is_long = std::env::var_os("TOKUSA_SLOW_MS").is_some();
        let half = Duration::from_millis(if is_long { 15_400 } else { 400 });
        // One after the other, as only one file is written at a time.
        side_by_side(1, CliKind::ALL.to_vec(), |kind| {
            cancelled_during_a_slow_save(kind, half)
        });
    }

    async fn cancelled_during_a_slow_save(kind: CliKind, half: Duration) {
        let is_long = half > Duration::from_secs(1);
        let mut pc = Pc::answering(&format!("save-{}", kind as u8), kind);
        let ((here, there), (saves, is_saving)) = (channel(), channel());
        let is_saving = Mutex::new(is_saving);
        let seen = Arc::new(Mutex::new(Seen::default()));
        let note = seen.clone();
        pc.interfere(move |now| {
            note.lock().unwrap().note(now);
            if now == Moment::Suspended {
                here.send(()).unwrap();
                is_saving.lock().unwrap().recv().unwrap();
            }
        });
        let core = core_on(&pc, &[kind]);
        let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
        let app = core.clone();
        let asks = std::thread::spawn(move || {
            let plan = app.prepare_query(Trigger::Manual, ALL_SERVICES);
            let runtime = tokio::runtime::Builder::new_current_thread();
            let runtime = { runtime }.enable_all().build().unwrap();
            runtime.block_on(async {
                tokio::select! {
                    Ok(()) = cancelled => {}
                    // What is void before anything is saved ends by itself.
                    () = app.aggregator.run(plan.permits) => {}
                }
            });
        });
        there.recv().unwrap();
        let file = pc.root().join(r"local\tokusa\cli-paths.json");
        let holder = file.clone();
        let act = move || {
            saves.send(()).unwrap();
            std::thread::sleep(half);
            if !is_long {
                let _ = cancel.send(());
            }
            std::thread::sleep(half);
            // It can be read, but not replaced.
            let mut open = fs::File::options();
            let open = open.read(true).share_mode(1).open(holder).unwrap();
            HELD.set(Some(open));
        };
        BEFORE_WRITE.set(Some((file, Box::new(act))));
        assert!(core.reset(kind, None).0.is_err());
        HELD.set(None);
        asks.join().unwrap();
        ended(&core).await;
        let seen = seen.lock().unwrap();
        let all = (seen.made, seen.let_go, seen.reaped);
        assert_eq!((all, pc.starts(kind)), ((1, 0, 1), 0), "{kind:?}");
    }

    thread_local!(static HELD: std::cell::RefCell<Option<fs::File>> = const { std::cell::RefCell::new(None) });

    /// The PC is so busy that no program can be let go in time. The schedule waits after that like
    /// after any other failure, and does not try again at once.
    #[test]
    fn a_busy_pc_is_not_made_busier() {
        side_by_side(A_FEW, CliKind::ALL.to_vec(), |kind| async move {
            let mut pc = Pc::answering(&format!("busy-{}", kind as u8), kind);
            let seen = Arc::new(Mutex::new(Seen::default()));
            let note = seen.clone();
            pc.interfere(move |now| {
                note.lock().unwrap().note(now);
                if now == Moment::Watching {
                    std::thread::sleep(Duration::from_millis(3250));
                }
            });
            let core = core_on(&pc, &[kind]);
            let begun = now_ms();
            query(&core, Trigger::Scheduled).await;
            core.settle();
            let until = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < until {
                if core.aggregator.is_due() {
                    query(&core, Trigger::Scheduled).await;
                }
                poll(&core).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let seen = seen.lock().unwrap();
            assert_eq!((seen.made, seen.let_go, seen.reaped), (1, 0, 1), "{kind:?}");
            let (snapshot, view) = core.state();
            let shown = json!({ "snapshot": snapshot, "settings": view });
            let card = &shown["snapshot"]["services"][kind.key()];
            assert_eq!(card["errorCode"], "unavailable", "{kind:?}: {shown}");
            let sync = &card["sync"];
            let done = sync["completedAtMs"].as_i64().unwrap();
            assert!(
                (begun + 3000..=now_ms()).contains(&done),
                "{kind:?}: {shown}"
            );
            // The first step, and the user does not have to wait.
            let wait = sync["retryAtMs"].as_i64().unwrap() - done;
            // The two times come from two clocks.
            assert!((299_900..=300_100).contains(&wait), "{kind:?}: {shown}");
            assert_eq!(sync["manualAtMs"], Value::Null, "{kind:?}: {shown}");
            assert_eq!(shown["settings"]["autoRefresh"][kind.key()], json!(true));
            assert_eq!(pc.starts(kind), 0, "{kind:?}");
        });
    }

    /// Another tokusa, or whoever else, saves another place between the decision and the start.
    #[tokio::test]
    async fn only_the_program_it_was_allowed_for_can_run() {
        let kind = CliKind::Codex;
        let script = format!("{HELLO}{}until-closed\n", good_answer());
        let pc = Pc::with_codex("other-place", &script);
        let other = pc.root().join(r"bin\codex.exe");
        pc.install(&other);
        fs::write(other.with_file_name("script"), &script).unwrap();
        let file = pc.root().join(r"roaming\tokusa\settings.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let settings = r#"{"schemaVersion":1,"enabledServices":{"codex":true}}"#;
        fs::write(&file, settings).unwrap();
        let places = pc.places();
        let aggregator = UsageAggregator::new(places.clone(), limits_file(&pc));
        let store = SettingsStore::load(Some(file), absent());
        let core = Core::new(store, aggregator, places, limits_file(&pc));
        let starts = || {
            [&pc.npm(), &other]
                .map(|exe| fs::read_to_string(exe.with_file_name("starts")).unwrap_or_default())
        };
        let plan = core.prepare_query(Trigger::Manual, ALL_SERVICES);
        assert_eq!(plan.permits.len(), 1);
        assert!(pc.places().choose(kind, &other, None, || ()).is_ok());
        core.aggregator.run(plan.permits).await;
        core.settle();
        assert_eq!(starts(), ["", ""]);
        let (snapshot, view) = core.state();
        let sync = snapshot.services[&ServiceId::Codex].sync;
        assert_eq!((sync.completed_at_ms, sync.manual_at_ms), (None, None));
        assert!(!json!(view)["retryRequiresUser"]["codex"].as_bool().unwrap());
        query(&core, Trigger::Manual).await;
        assert_eq!(starts(), ["", "x"]);
    }
}
