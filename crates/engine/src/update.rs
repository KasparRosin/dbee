//! The update check's state in the session, and the session's side of it: when the automatic
//! check runs, what a check's answer does, and the install step's progress.
//!
//! The parts below the engine are `dbee-update`'s. Everything the check reads from the machine or
//! the network comes in through [`Updates`] ([`crate::SessionOptions::updates`]): with none, a
//! session never checks, which is how tests, isolated runs and development builds run.
//!
//! The automatic check runs [`Updates::first_check`] after every start, then an hour after each
//! check that starts, automatic or by hand, while the session lasts; five minutes after a check
//! that ends with no answer, the first of a row only, which a check by hand in between does not
//! put off; after a sleep, once the wall clock says an hour has passed since the last check
//! started ([`Clock`]). A session starts with no offer: the button shows once its first check has
//! answered.
//!
//! The state goes `none → available → updating → ready`, or `→ failed` and from there back to
//! `updating` on a retry. No install step exists yet ([`Updates::installer`] is `None` in the
//! app), so every offer's action opens the release's page and the state stops at `available`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant, SystemTime};

use dbee_update::{Action, Fetch, Install, InstallKind, Manifest, Offer, Platform, Progress, Repo, Version};
use serde_json::json;

use crate::{Apply, EngineError, JobId, Json, Session};

/// The command that checks, and the label of a check's job.
pub(crate) const CHECK: &str = "app.checkForUpdates";
/// The command the update button runs, and the label of an install's job.
pub(crate) const UPDATE: &str = "app.update";

/// How long after a check starts the next automatic one runs while the session lasts: an hour, so
/// a copy left open learns of a release within the hour it is published.
const RECHECK: Duration = Duration::from_secs(60 * 60);

/// How long after a check that ended with no answer the next automatic one runs, once: a start
/// before the network was up still learns of a release within minutes.
const RETRY: Duration = Duration::from_secs(5 * 60);

/// When the automatic check is due. Its times count on the monotonic clock from this clock's
/// start, which on Linux and macOS stands still while the machine sleeps; so the wall-clock time
/// at which the last check started is kept too ([`Clock::wait`]).
struct Clock {
    /// When this clock started, on the monotonic clock.
    origin: Instant,
    /// How long after `origin` the next automatic check is due.
    due: Duration,
    /// When the last check started, after `origin` and on the wall clock; `None` before the first.
    started: Option<(Duration, SystemTime)>,
    /// Whether a check has ended with no answer since the last one that had one: only the first
    /// is tried again after [`RETRY`], so a failure that lasts (no network, a repository with no
    /// release) asks once in [`RECHECK`].
    unanswered: bool,
}

impl Clock {
    /// A clock that starts at `now`: the first check is `first_check` away.
    fn new(now: Instant, first_check: Duration) -> Clock {
        Clock { origin: now, due: first_check, started: None, unanswered: false }
    }

    /// A check started at `now` (`wall` on the wall clock): the next automatic one is [`RECHECK`]
    /// away. Not after a check by hand (`automatic` false) while checks go unanswered: it leaves
    /// a next check that is not due yet where it is, so a retry that waits is not pushed an hour
    /// on, and its end decides ([`Clock::answered`], [`Clock::failed`]).
    fn start(&mut self, now: Instant, wall: SystemTime, automatic: bool) {
        let at = self.since_origin(now);
        if automatic || !self.unanswered || self.due <= at {
            self.due = at.saturating_add(RECHECK);
        }
        self.started = Some((at, wall));
    }

    /// A check ended at `now` with no answer: the first of a row puts the next automatic one
    /// [`RETRY`] away; one after it changes nothing.
    fn failed(&mut self, now: Instant) {
        if !self.unanswered {
            self.due = self.since_origin(now).saturating_add(RETRY);
        }
        self.unanswered = true;
    }

    /// A check ended with an answer: the next automatic one is [`RECHECK`] after its start.
    fn answered(&mut self) {
        self.unanswered = false;
        if let Some((at, _)) = self.started {
            self.due = at.saturating_add(RECHECK);
        }
    }

    /// How long from `now` (`wall` on the wall clock) until the automatic check is due; zero once
    /// it is. By the wall clock it is due [`RECHECK`] after the last check started, though not
    /// within [`RETRY`] of that start on the monotonic clock: a wall clock stepped forward again
    /// and again starts no checks back to back. A wall clock earlier than the last start (it was
    /// set back) makes nothing due.
    fn wait(&self, now: Instant, wall: SystemTime) -> Duration {
        let mut due = self.due;
        if let Some((at, wall_at)) = self.started
            && wall.duration_since(wall_at).is_ok_and(|ago| ago >= RECHECK)
        {
            due = due.min(at.saturating_add(RETRY));
        }
        due.saturating_sub(self.since_origin(now))
    }

    fn since_origin(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.origin)
    }
}

/// The progress cell's value while an install has no percent to show.
const NO_PERCENT: u16 = u16::MAX;

/// What a session needs to check for updates.
#[derive(Clone)]
pub struct Updates {
    /// Reads the newest release's manifest (the app's is `dbee_update::HttpFetch`).
    pub fetch: Arc<dyn Fetch>,
    /// The install step; `None` while dbee has none, and then every offer opens the release's page.
    pub installer: Option<Arc<dyn Install>>,
    /// This copy's version.
    pub current: Version,
    /// How this copy was installed.
    pub kind: InstallKind,
    pub platform: Platform,
    /// The repository whose releases are checked; release pages are built from it.
    pub repo: Repo,
    /// Whether the session checks by itself, while the settings leave the check on. Off, only
    /// `app.checkForUpdates` checks.
    pub automatic: bool,
    /// How long after the start the first automatic check runs.
    pub first_check: Duration,
}

impl std::fmt::Debug for Updates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Updates")
            .field("installer", &self.installer.is_some())
            .field("current", &self.current)
            .field("kind", &self.kind)
            .field("platform", &self.platform)
            .field("repo", &self.repo)
            .field("automatic", &self.automatic)
            .finish_non_exhaustive()
    }
}

/// Where the update stands, in the session state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateState {
    /// No newer release is known.
    #[default]
    None,
    /// A newer release exists.
    Available(Offer),
    /// The install runs; its percent is [`Session::update_percent`].
    Updating(Offer),
    /// The release is installed, and the next start runs it.
    Ready(Offer),
    /// The install failed; a retry runs it again.
    Failed { offer: Offer, reason: String },
}

impl UpdateState {
    /// The offer the state is about.
    pub fn offer(&self) -> Option<&Offer> {
        match self {
            UpdateState::None => None,
            UpdateState::Available(offer) | UpdateState::Updating(offer) | UpdateState::Ready(offer) | UpdateState::Failed { offer, .. } => {
                Some(offer)
            }
        }
    }

    fn id(&self) -> &'static str {
        match self {
            UpdateState::None => "none",
            UpdateState::Available(_) => "available",
            UpdateState::Updating(_) => "updating",
            UpdateState::Ready(_) => "ready",
            UpdateState::Failed { .. } => "failed",
        }
    }
}

/// An action as JSON: `{type: "openPage", url}` or `{type: "install", asset}`.
pub(crate) fn action_json(action: &Action) -> Json {
    match action {
        Action::OpenPage { url } => json!({ "type": "openPage", "url": url }),
        Action::Install { asset } => json!({ "type": "install", "asset": asset }),
    }
}

/// The session's update checker: the options, the clock of the automatic check and the install's
/// progress.
pub(crate) struct Updater {
    pub(crate) options: Updates,
    clock: Clock,
    /// The running install's percent, or [`NO_PERCENT`].
    progress: Arc<AtomicU16>,
}

impl Updater {
    /// The checker of a session that starts now: its first automatic check is
    /// [`Updates::first_check`] away.
    pub(crate) fn start(options: Updates) -> Updater {
        let clock = Clock::new(Instant::now(), options.first_check);
        Updater { options, clock, progress: Arc::new(AtomicU16::new(NO_PERCENT)) }
    }
}

/// The offer `options`' copy gets when the newest release is `latest`.
fn offer(options: &Updates, latest: &Version) -> Option<Offer> {
    let installer = options.installer.as_ref().is_some_and(|i| i.supports(options.kind));
    dbee_update::offer(&options.current, latest, options.kind, options.platform, &options.repo, installer)
}

fn update_error(e: impl std::fmt::Display) -> EngineError {
    EngineError::Update(e.to_string())
}

impl Session {
    /// The install's percent while one runs and has one.
    pub fn update_percent(&self) -> Option<u8> {
        let updater = self.updates.as_ref()?;
        matches!(self.state.update, UpdateState::Updating(_)).then(|| updater.progress.load(Ordering::Relaxed)).and_then(|p| u8::try_from(p).ok())
    }

    /// Whether the automatic check is on: this run checks at all, by itself, and the settings
    /// leave it on.
    pub fn update_check_automatic(&self) -> bool {
        self.update_check_enabled && self.updates.as_ref().is_some_and(|u| u.options.automatic)
    }

    /// How long until the next automatic check, for a window that sleeps meanwhile; zero once it
    /// is due, and `None` while none is coming.
    pub fn next_update_check(&self) -> Option<Duration> {
        let updater = self.updates.as_ref().filter(|_| self.update_check_automatic())?;
        Some(updater.clock.wait(Instant::now(), SystemTime::now()))
    }

    /// The update as `document.inspect` shows it.
    pub(crate) fn update_json(&self) -> Json {
        let st = &self.state.update;
        let checks = match &self.updates {
            None => "off",
            Some(_) if self.update_check_automatic() => "automatic",
            Some(_) => "manual",
        };
        let mut v = json!({ "state": st.id(), "checks": checks, "enabled": self.update_check_enabled });
        if let Some(o) = st.offer() {
            v["from"] = json!(o.from.to_string());
            v["to"] = json!(o.to.to_string());
            v["kind"] = json!(o.kind.id());
            v["action"] = action_json(&o.action);
        }
        if let UpdateState::Updating(_) = st {
            v["percent"] = json!(self.update_percent());
        }
        if let UpdateState::Failed { reason, .. } = st {
            v["reason"] = json!(reason);
        }
        v
    }

    /// Starts the automatic check once it is due, from [`Session::pump`]. Its failure is silent:
    /// a line in the debug log, and the state stays as it was.
    pub(crate) fn update_tick(&mut self) {
        // The window's wait ends on the same answer, so a frame that wakes for it starts it.
        if self.next_update_check() == Some(Duration::ZERO) && !self.jobs.is_running_label(CHECK) {
            self.start_update_check(true);
        }
    }

    /// Starts the automatic check's clock afresh, as at a start, after the settings turned the
    /// check on.
    pub(crate) fn update_check_soon(&mut self) {
        if let Some(updater) = self.updates.as_mut() {
            updater.clock = Clock::new(Instant::now(), updater.options.first_check);
        }
    }

    /// Starts a check as a job: the fetch and the parse on a blocking thread, then the answer
    /// applied to the state. It puts the next automatic one [`RECHECK`] away, save a check by
    /// hand while checks go unanswered ([`Clock::start`]). `None` when this run does not check.
    pub(crate) fn start_update_check(&mut self, automatic: bool) -> Option<JobId> {
        let updater = self.updates.as_mut()?;
        updater.clock.start(Instant::now(), SystemTime::now(), automatic);
        let fetch = Arc::clone(&updater.options.fetch);
        let fut = async move {
            let read = tokio::task::spawn_blocking(move || Manifest::parse(&fetch.manifest()?).map(|m| m.version)).await;
            let latest = match read {
                Ok(read) => read.map_err(update_error),
                Err(_) => Err(EngineError::Update("the check stopped before it had an answer".into())),
            };
            let apply: Apply = Box::new(move |s: &mut Session| s.apply_update_check(latest, automatic));
            apply
        };
        // No database work: a stop asked of every job (a disconnect) is none of its business, and
        // it must not count as a statement to cancel.
        Some(self.spawn_stoppable_job(CHECK, Arc::default(), fut))
    }

    /// What a check's answer does: a newer release becomes the offer, anything else takes an
    /// offer away; an install that runs, is done or failed keeps the state. A check with no answer
    /// leaves the state and is tried again [`RETRY`] later, the first of a row only
    /// ([`Clock::failed`]); an automatic check's failure is no error.
    fn apply_update_check(&mut self, latest: Result<Version, EngineError>, automatic: bool) -> Result<Json, EngineError> {
        let latest = match latest {
            Ok(latest) => latest,
            Err(e) => {
                if let Some(updater) = self.updates.as_mut() {
                    updater.clock.failed(Instant::now());
                }
                if !automatic {
                    return Err(e);
                }
                log::debug!("update check: no answer ({})", e.code());
                return Ok(json!({ "checked": false }));
            }
        };
        let Some(updater) = self.updates.as_mut() else { return Ok(crate::cmd::ignored()) };
        updater.clock.answered();
        let found = offer(&updater.options, &latest);
        let current = updater.options.current.to_string();
        if matches!(self.state.update, UpdateState::None | UpdateState::Available(_)) {
            self.state.update = found.clone().map_or(UpdateState::None, UpdateState::Available);
        }
        Ok(json!({ "checked": true, "current": current, "latest": latest.to_string(), "available": found.is_some(), "update": self.update_json() }))
    }

    /// Starts the install of `offer` as a job, the state `updating` meanwhile; its end makes it
    /// `ready` or `failed`. `None` when this run has no install step.
    pub(crate) fn start_update_install(&mut self, offer: Offer) -> Option<JobId> {
        let updater = self.updates.as_ref()?;
        let installer = Arc::clone(updater.options.installer.as_ref()?);
        let progress = Arc::clone(&updater.progress);
        progress.store(NO_PERCENT, Ordering::Relaxed);
        self.state.update = UpdateState::Updating(offer.clone());
        let fut = async move {
            let installing = offer.clone();
            let ran = tokio::task::spawn_blocking(move || {
                installer.install(&installing, &|p| {
                    let value = match p {
                        Progress::Percent(n) => u16::from(n.min(100)),
                        Progress::Working => NO_PERCENT,
                    };
                    progress.store(value, Ordering::Relaxed);
                })
            })
            .await;
            let result = match ran {
                Ok(result) => result.map_err(|e| e.to_string()),
                Err(_) => Err("the install stopped before it was done".to_string()),
            };
            let apply: Apply = Box::new(move |s: &mut Session| s.apply_update_install(offer, result));
            apply
        };
        Some(self.spawn_stoppable_job(UPDATE, Arc::default(), fut))
    }

    fn apply_update_install(&mut self, offer: Offer, result: Result<(), String>) -> Result<Json, EngineError> {
        match result {
            Ok(()) => {
                self.state.update = UpdateState::Ready(offer);
                Ok(json!({ "action": "install", "update": self.update_json() }))
            }
            Err(reason) => {
                // An `Err` puts nothing back (only a panic does), so the state says `failed` and
                // the job's caller reads why.
                self.state.update = UpdateState::Failed { offer, reason: reason.clone() };
                Err(EngineError::Update(reason))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);
    const MINUTE: Duration = Duration::from_secs(60);

    /// A start on both clocks: the monotonic clock's now and a fixed wall-clock time.
    fn start() -> (Instant, SystemTime) {
        (Instant::now(), SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000))
    }

    #[test]
    fn the_first_check_is_due_first_check_after_the_start() {
        let (t0, w0) = start();
        let clock = Clock::new(t0, 5 * SECOND);
        assert_eq!(clock.wait(t0, w0), 5 * SECOND);
        assert_eq!(clock.wait(t0 + 2 * SECOND, w0 + 2 * SECOND), 3 * SECOND);
        assert_eq!(clock.wait(t0 + 5 * SECOND, w0 + 5 * SECOND), Duration::ZERO);
        // Before any check started, the wall clock makes nothing due.
        assert_eq!(clock.wait(t0, w0 + 2 * RECHECK), 5 * SECOND);
    }

    /// A check by hand a second after the start, before the first automatic one was due.
    #[test]
    fn any_check_that_starts_puts_the_next_an_hour_away() {
        let (t0, w0) = start();
        let mut clock = Clock::new(t0, 5 * SECOND);
        clock.start(t0 + SECOND, w0 + SECOND, false);
        assert_eq!(clock.wait(t0 + SECOND, w0 + SECOND), RECHECK);
        assert_eq!(clock.wait(t0 + SECOND + RECHECK - MINUTE, w0 + SECOND + RECHECK - MINUTE), MINUTE);
        assert_eq!(clock.wait(t0 + SECOND + RECHECK, w0 + SECOND + RECHECK), Duration::ZERO);
    }

    #[test]
    fn a_check_with_no_answer_is_tried_again_once_after_five_minutes() {
        let (t0, w0) = start();
        let mut clock = Clock::new(t0, 5 * SECOND);
        clock.start(t0 + 5 * SECOND, w0 + 5 * SECOND, true);
        clock.failed(t0 + 20 * SECOND);
        assert_eq!(clock.wait(t0 + 20 * SECOND, w0 + 20 * SECOND), RETRY);
        let (t1, w1) = (t0 + 20 * SECOND + RETRY, w0 + 20 * SECOND + RETRY);
        assert_eq!(clock.wait(t1, w1), Duration::ZERO);
        // The retry has no answer either: the next is an hour after its start.
        clock.start(t1, w1, true);
        clock.failed(t1 + 15 * SECOND);
        assert_eq!(clock.wait(t1 + 15 * SECOND, w1 + 15 * SECOND), RECHECK - 15 * SECOND);
        // An answer, and the next check with none is tried again soon.
        let (t2, w2) = (t1 + RECHECK, w1 + RECHECK);
        clock.start(t2, w2, true);
        clock.answered();
        clock.start(t2 + RECHECK, w2 + RECHECK, true);
        clock.failed(t2 + RECHECK + SECOND);
        assert_eq!(clock.wait(t2 + RECHECK + SECOND, w2 + RECHECK + SECOND), RETRY);
    }

    /// The first check had no answer and its retry waits; a check by hand in between leaves the
    /// retry where it is when it has no answer either, and puts the next an hour on when it has.
    #[test]
    fn a_check_by_hand_leaves_a_waiting_retry_in_place() {
        let (t0, w0) = start();
        let mut clock = Clock::new(t0, 5 * SECOND);
        clock.start(t0 + 5 * SECOND, w0 + 5 * SECOND, true);
        clock.failed(t0 + 20 * SECOND);
        let (retry, retry_wall) = (t0 + 20 * SECOND + RETRY, w0 + 20 * SECOND + RETRY);
        clock.start(t0 + MINUTE, w0 + MINUTE, false);
        assert_eq!(clock.wait(t0 + MINUTE, w0 + MINUTE), RETRY - 40 * SECOND);
        clock.failed(t0 + MINUTE + 10 * SECOND);
        assert_eq!(clock.wait(retry, retry_wall), Duration::ZERO);

        let mut clock = Clock::new(t0, 5 * SECOND);
        clock.start(t0 + 5 * SECOND, w0 + 5 * SECOND, true);
        clock.failed(t0 + 20 * SECOND);
        clock.start(t0 + MINUTE, w0 + MINUTE, false);
        clock.answered();
        assert_eq!(clock.wait(t0 + MINUTE, w0 + MINUTE), RECHECK);
    }

    /// An automatic check the wall clock starts ahead of the waiting one takes its place: with no
    /// answer either, no second one follows at the old time.
    #[test]
    fn an_automatic_check_always_puts_the_next_an_hour_on() {
        let (t0, w0) = start();
        // A retry waits; the machine sleeps two hours, and the wall clock starts a check first.
        let mut clock = Clock::new(t0, 5 * SECOND);
        clock.start(t0 + 5 * SECOND, w0 + 5 * SECOND, true);
        clock.failed(t0 + 20 * SECOND);
        let (t1, w1) = (t0 + 5 * SECOND + RETRY, w0 + 5 * SECOND + RETRY + 2 * RECHECK);
        assert_eq!(clock.wait(t1, w1), Duration::ZERO);
        clock.start(t1, w1, true);
        clock.failed(t1 + SECOND);
        assert_eq!(clock.wait(t1 + SECOND, w1 + SECOND), RECHECK - SECOND);
        // A row with no answer; four minutes of sleep, and the wall clock starts the hourly check
        // four minutes early.
        let (t2, w2) = (t1 + RECHECK - 4 * MINUTE, w1 + RECHECK);
        assert_eq!(clock.wait(t2, w2), Duration::ZERO);
        clock.start(t2, w2, true);
        clock.failed(t2 + SECOND);
        assert_eq!(clock.wait(t2 + SECOND, w2 + SECOND), RECHECK - SECOND);
    }

    /// The machine slept: the monotonic clock counted ten minutes of the hour since the last
    /// check started, the wall clock all of it.
    #[test]
    fn an_hour_on_the_wall_clock_makes_the_check_due() {
        let (t0, w0) = start();
        let mut clock = Clock::new(t0, 5 * SECOND);
        clock.start(t0, w0, true);
        let t = t0 + 10 * MINUTE;
        assert_eq!(clock.wait(t, w0 + RECHECK), Duration::ZERO, "an hour of wall time");
        assert_eq!(clock.wait(t, w0 + RECHECK - SECOND), 50 * MINUTE, "not before");
        assert_eq!(clock.wait(t0 + MINUTE, w0 + RECHECK), RETRY - MINUTE, "not within five minutes of the last start");
        // A wall clock set back makes nothing due; the monotonic clock still counts.
        assert_eq!(clock.wait(t, w0 - RECHECK), 50 * MINUTE, "set back");
        assert_eq!(clock.wait(t0 + RECHECK, w0 - RECHECK), Duration::ZERO);
        // The check that starts then counts both clocks from itself.
        clock.start(t, w0 + RECHECK, true);
        assert_eq!(clock.wait(t, w0 + RECHECK), RECHECK);
        // A wall clock stepped forward again right away starts no check back to back.
        assert_eq!(clock.wait(t, w0 + 3 * RECHECK), RETRY);
    }
}
