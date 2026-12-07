//! Dialogs: the modal cards the window shows over either screen, one at a time
//! ([`crate::app::View::dialog`]).
//!
//! A command the user started (a button, a card, a shortcut) that needs an answer returns a
//! `needs…` error; [`ask`] turns it into a dialog that keeps the command and its params
//! ([`Rerun`]), and the dialog's OK runs it again with the answer added:
//! - `needsHostKey` → [`Dialog::HostKey`]: the fingerprint, Trust and connect (`trustHostKey`);
//! - `needsPassphrase`, `needsPassword`, `needsSshPassword` → [`Dialog::Secret`]: a secret field
//!   (`sshPassphrase`, `password`, `sshPassword`) and, for `connection.open`, "Save in keyring":
//!   `savePassword` for a saved connection; for an open that saves the connection (`save`), the
//!   config's `saveSecrets`, so unticked nothing goes to the secret store;
//! - `needsConfirm` → [`Dialog::Confirm`]: Close anyway, or Apply again after an unknown outcome (`force`);
//! - `needsTransactionEnd` → [`Dialog::EndTransaction`], the transaction prompt: COMMIT (the main
//!   button, Enter), ROLLBACK or CANCEL, or only ROLLBACK and CANCEL when the transaction failed or
//!   a run still goes in it (`end`). The close it runs again says how it went in a toast
//!   ([`ended`]).
//!
//! A disconnect or a quit (`connection.close`'s `needsConfirm` `closeLoses`) asks one question
//! that names every loss ([`crate::close_prompt`], [`Dialog::CloseLoses`]); nothing is stopped
//! before the answer. The answer runs the close again with the question's `confirm` (every loss it
//! showed, exactly) and,
//! with a transaction, `end`. With a transfer among the losses the engine's close is a job: it
//! ends the transaction as answered, then stops the transfers and waits for them (up to 10 s);
//! the window stops nothing itself. A close whose transfer outlives that wait leaves the
//! connection open and says so in the engine's words (`transferStillStopping`); only a quit the
//! user confirmed then goes on forced. A quit shows its prompt meanwhile with its buttons off and
//! `Stopping the export to …` (`dialog-waiting`). A close that finds a loss the answer did not
//! cover asks
//! again, with the whole list.
//!
//! Quitting ([`Origin::Quit`]) closes each connection in turn through these questions
//! ([`quit_close`]), worded for quitting: `Quit anyway?` and QUIT ANYWAY for `needsConfirm`, and
//! "Quitting stops it" for a run in the transaction. Both say first what still runs and quitting
//! stops ([`Stops`]); a connection whose only loss is a run still going asks `Quit anyway?` before
//! its close, which would not ask.
//!
//! The connection screen also opens [`Dialog::FillFromUrl`] (runs `connection.parseUrl`, and takes
//! only a URL of the database types it was opened for) and [`Dialog::DeleteConnection`].
//! Programmatic calls (the control channel's `engine.execute`) never come here: they get the
//! `needs…` error back.
//!
//! Every dialog is drawn by [`crate::components::dialog`]: a fixed-width card at a fixed place
//! (centred, near the top) over the scrim, so its widgets are where `ui.inspect` says from its
//! first frame on. Escape and Cancel close it; a click on the scrim does nothing. Automation ids:
//! `dialog-ok`, `dialog-cancel`, `dialog-text`, and per dialog `dialog-rollback`, `dialog-url`,
//! `dialog-error`, `dialog-fingerprint`, `dialog-secret`, `dialog-save`. The URL and secret
//! fields are tagged as secrets: `ui.inspect` says whether they are filled in, never what they
//! hold, and neither `Debug` nor the logs show them.

use dbee_config::{ConnectionConfig, DbKind};
use dbee_engine::cmd::query::{COMMIT_SESSION_LOST, FAILED_COMMIT, NO_TRANSACTION};
use std::time::{Duration, Instant};

use dbee_engine::transfers::{Transfer, TransferFrom, TransferKind};
use dbee_engine::{ConnectionId, EndAbout, EngineError, JobId, Json, Need, Outcome, Running, State, Tab, TabId, TransactionState, Which};
use egui::Key;
use serde_json::json;

use crate::app::{Notice, Origin, reason, sentence};
use crate::automation::Tags;
use crate::components::checkbox::Checkbox;
use crate::components::dialog::{self, Button};
use crate::components::input::{Field, Input};
use crate::components::tooltip::Hint;
use crate::components::toast::Kind;
use crate::theme::{self, Text, Words};
use crate::{DbeeApp, connections::tilde};
use crate::{connections, workspace};

/// Where a dialog's main button and its Cancel are among its buttons (the first on the right).
const OK: usize = 0;
const CANCEL: usize = 1;

/// The `what` of the `Quit anyway?` a quit asks itself when a connection only has runs going
/// ([`quit_close`]): its answer runs the close unforced.
pub(crate) const QUIT_STOPS: &str = "quitStops";

/// A running transfer the answered close stops: the waiting line after QUIT ANYWAY.
#[derive(Clone, Debug)]
pub(crate) struct Stopped {
    waiting: Words,
}

impl Stopped {
    /// `t` in the prompts' words: an export by its file (several tables by their schema, a
    /// database by its name), an import by its file or its database.
    fn of(state: &State, t: &Transfer) -> Stopped {
        let file = t.file.as_ref().and_then(|f| f.file_name()).map(|f| f.to_string_lossy().into_owned());
        let database = match &t.from {
            TransferFrom::Database(Some(d)) => Some(d.clone()),
            _ => state.connection(Which::Id(t.connection)).map(|c| c.config.database.clone()).filter(|d| !d.is_empty()),
        }
        .or_else(|| file.clone())
        .unwrap_or_default();
        let named = |before: &str, name: &str, after: &str| Words::from(before).name(name).plain(after);
        let waiting = match (t.kind, &t.from, &file) {
            (TransferKind::Export, _, Some(f)) => named("Stopping the export to ", f, "…"),
            (TransferKind::Export, TransferFrom::Schema(s), None) => named("Stopping the export of ", s, "'s tables…"),
            (TransferKind::Export, ..) => Words::from("Stopping the export…"),
            (TransferKind::DatabaseExport, ..) => named("Stopping the export of ", &database, "…"),
            (TransferKind::Import, _, Some(f)) => named("Stopping the import from ", f, "…"),
            (TransferKind::Import, ..) => Words::from("Stopping the import…"),
            (TransferKind::DatabaseImport, ..) => named("Stopping the import into ", &database, "…"),
        };
        Stopped { waiting }
    }
}

/// The command that closes a tab.
pub(crate) const TAB_CLOSE: &str = "tab.close";
/// The error band's ROLLBACK runs it; its outcome is a toast, as a close's end is.
const QUERY_ROLLBACK: &str = "query.rollback";

/// A command to run again once the user has answered, with the params it ran with.
pub(crate) struct Rerun {
    pub command: &'static str,
    /// May hold secrets: never logged, never in `Debug`.
    pub params: Json,
    pub origin: Origin,
}

impl std::fmt::Debug for Rerun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rerun").field("command", &self.command).field("origin", &self.origin).finish_non_exhaustive()
    }
}

/// The secret a [`Dialog::Secret`] asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SecretAsk {
    /// The passphrase of this key file.
    Passphrase { key: String },
    /// The database password.
    Password,
    /// The SSH password.
    SshPassword,
}

impl SecretAsk {
    /// The param the answer goes in.
    fn param(&self) -> &'static str {
        match self {
            SecretAsk::Passphrase { .. } => "sshPassphrase",
            SecretAsk::Password => "password",
            SecretAsk::SshPassword => "sshPassword",
        }
    }
}

/// Whether a secret dialog offers "Save in keyring".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Keep {
    /// Not for this command (only `connection.open` can keep a secret).
    NotOffered,
    /// Offered, checked or not at first.
    Yes { checked: bool },
    /// Shown off and disabled, for this reason.
    No(&'static str),
}

/// What still runs on a connection, which quitting stops: the titles of the query tabs whose run
/// goes on, and the tables whose Apply goes on, in tab order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stops {
    queries: Vec<String>,
    applies: Vec<String>,
}

impl Stops {
    /// What runs on connection `id`, by its tabs' markers.
    fn on(state: &State, id: ConnectionId) -> Stops {
        let mut stops = Stops::default();
        for tab in state.tabs.iter().filter(|t| t.connection() == Some(id)) {
            match tab {
                Tab::Query(q) if q.running.is_some() => stops.queries.push(q.title.clone()),
                Tab::Table(t) if t.applying.is_some() => stops.applies.push(t.table.name.clone()),
                _ => {}
            }
        }
        stops
    }

    fn is_empty(&self) -> bool {
        self.queries.is_empty() && self.applies.is_empty()
    }

    /// `words`, then what quitting stops, the queries first: "`Query 1` is still running.
    /// Quitting stops it." or "2 queries are still running. Quitting stops them.", then "The Apply
    /// on `orders` is still running. Quitting stops it, and nothing is written."
    fn said_after(&self, words: Words) -> Words {
        let words = match self.queries.as_slice() {
            [] => words,
            [one] => then(words).name(one.as_str()).plain(" is still running. Quitting stops it."),
            many => then(words).plain(format!("{} queries are still running. Quitting stops them.", many.len())),
        };
        match self.applies.as_slice() {
            [] => words,
            [one] => then(words).plain("The Apply on ").name(one.as_str()).plain(" is still running. Quitting stops it, and nothing is written."),
            many => then(words).plain(format!("{} Applies are still running. Quitting stops them, and nothing is written.", many.len())),
        }
    }
}

/// `words` ready for the next sentence: a space after them, unless there are none.
fn then(words: Words) -> Words {
    if words.to_string().is_empty() { words } else { words.plain(" ") }
}

/// What a [`Dialog::EndTransaction`] asks about: the need's data, and the display name of the
/// connection whose transaction it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EndAsk {
    pub state: TransactionState,
    pub about: EndAbout,
    /// The tab's title or the connection's name, as `about` says.
    pub name: String,
    pub connection: String,
    /// What the close loses besides, as a sentence.
    pub lost: Option<String>,
    pub running: Option<Running>,
    /// Quitting asks, not a close.
    pub quit: bool,
    /// What else quitting stops: the Applies (the query runs are the transaction's, `running`).
    pub stops: Stops,
}

impl EndAsk {
    /// Only a rollback can end it: it failed, or a run still goes in it.
    fn only_rollback(&self) -> bool {
        self.running.is_some() || self.state == TransactionState::Failed
    }

    /// The prompt's title and text: why it asks, then what else quitting stops, then what the
    /// close loses besides.
    fn words(&self) -> (&'static str, Words) {
        let (name, connection) = (self.name.as_str(), self.connection.as_str());
        let closing = if self.quit { "Quitting" } else { "Closing" };
        let why = match (&self.running, self.state, self.about) {
            (Some(run), _, _) => Words::default()
                .name(run.title.as_str())
                .plain(" is still running in the transaction on ")
                .name(connection)
                .plain(format!(". {closing} stops it, so the transaction can only be rolled back.")),
            (None, TransactionState::Failed, _) => {
                Words::from("The transaction on ").name(connection).plain(" failed, so it can only be rolled back.")
            }
            (None, TransactionState::Open, EndAbout::Tab) => Words::default().name(name).plain(" opened a transaction that isn't committed yet."),
            (None, TransactionState::Open, EndAbout::Connection) => Words::default().name(name).plain(" has a transaction that isn't committed yet."),
            (None, TransactionState::Unknown | TransactionState::Idle, _) => {
                Words::from("dbee can't tell whether ").name(name).plain(" still has a transaction open.")
            }
        };
        let why = self.stops.said_after(why);
        let text = match &self.lost {
            Some(lost) => then(why).plain(lost.as_str()),
            None => why,
        };
        let title = if self.only_rollback() { "Roll back the transaction?" } else { "Commit the transaction?" };
        (title, text)
    }
}

/// A close run again with `end`: whether it commits, and the name of the connection whose
/// transaction it ends, taken before it runs (the close may take the connection with it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ending {
    commit: bool,
    connection: String,
}

/// The [`Ending`] of `command` run with `params`, when it is `tab.close` or `connection.close`
/// with `end`, or `query.rollback` (the error band's ROLLBACK), whose outcome is toasted alike.
pub(crate) fn ending(app: &DbeeApp, command: &str, params: &Json) -> Option<Ending> {
    if command == QUERY_ROLLBACK {
        return Some(Ending { commit: false, connection: closed_connection(app, command, params)? });
    }
    if command != TAB_CLOSE && command != connections::CLOSE {
        return None;
    }
    let commit = match params.get("end").and_then(Json::as_str)? {
        "commit" => true,
        "rollback" => false,
        _ => return None,
    };
    Some(Ending { commit, connection: closed_connection(app, command, params)? })
}

/// Says in a toast how a close that ends a transaction (or the error band's ROLLBACK) went: `Committed on <connection>` or
/// `Rolled back on <connection>`, or why it failed (nothing closed then). Nothing when no
/// transaction was open any more, or the connection went meanwhile. A commit that found the query
/// connection lost says so without the engine's advice to run again, which fits a run, not a close.
pub(crate) fn ended(app: &mut DbeeApp, ending: &Ending, result: Result<Json, EngineError>) {
    let (done, what) = if ending.commit { ("Committed on ", "commit") } else { ("Rolled back on ", "rollback") };
    let failed = |why: &str| sentence(&format!("The {what} failed: {why}"));
    match result {
        Err(EngineError::Db { message, .. }) if message == COMMIT_SESSION_LOST => {
            let what_happened = COMMIT_SESSION_LOST.split_once(". ").map_or(COMMIT_SESSION_LOST, |(first, _)| first);
            app.notice_again(Kind::Error, failed(what_happened));
        }
        Ok(r) if r.get("ignored") == Some(&Json::Bool(true)) => {}
        Ok(r) => match r.get("note").and_then(Json::as_str) {
            Some(NO_TRANSACTION) => {}
            // The server rolled a failed transaction back: nothing was committed.
            Some(FAILED_COMMIT) => app.notice_again(Kind::Error, failed(FAILED_COMMIT)),
            _ => app.notice_again(Kind::Success, Words::from(done).name(ending.connection.as_str())),
        },
        // The engine ended the transaction before it stopped the transfer: how (`ended`, and
        // `note` as a close that went through says it) first, then that the connection stayed.
        Err(e) if e.code() == STILL_STOPPING => {
            let data = e.data();
            let stayed = crate::app::notice_text(&e);
            let how = match (data["ended"].as_str(), data["note"].as_str()) {
                (_, Some(NO_TRANSACTION)) => None,
                (_, Some(FAILED_COMMIT)) => Some(Words::from(failed(FAILED_COMMIT).trim_end_matches('.').to_owned())),
                (Some("rollback"), _) => Some(Words::from("Rolled back on ").name(ending.connection.as_str())),
                (Some("commit"), _) => Some(Words::from("Committed on ").name(ending.connection.as_str())),
                _ => Some(Words::from(done).name(ending.connection.as_str())),
            };
            let text = match how {
                Some(how) => how.plain(". ").plain(stayed),
                None => Words::from(stayed),
            };
            app.notice_again(Kind::Error, text);
        }
        Err(e) => app.notice_again(Kind::Error, failed(&reason(&e))),
    }
}

/// The engine's close or OPEN whose transfer was still stopping after its wait: the connection
/// stayed open.
pub(crate) const STILL_STOPPING: &str = "transferStillStopping";

/// The dialog on screen.
pub(crate) enum Dialog {
    /// "Fill from URL…": a URL of one of `kinds` to parse into the connection form.
    FillFromUrl { url: String, error: Option<String>, focused: bool, kinds: Vec<DbKind> },
    /// An SSH server not in `known_hosts`.
    HostKey { host: String, key_type: String, fingerprint: String, rerun: Rerun },
    /// A password or passphrase; `line` says whose.
    Secret { ask: SecretAsk, line: Words, value: String, keep: Keep, save: bool, focused: bool, rerun: Rerun },
    /// Something will be lost: the engine's message, or for a quit what still runs and what is
    /// lost.
    Confirm { text: Words, what: String, rerun: Rerun },
    /// After QUIT ANYWAY, the quit prompt waits with its buttons off while the engine's close
    /// stops the transfer.
    Waiting { stopped: Stopped },
    /// The one question of a disconnect or a quit: every loss the close would cost; the answer
    /// covers exactly what it showed (the engine's `confirm`). `job`: the transfer among them,
    /// which a quit's prompt names while the close stops it. `held`: asked again in place, its
    /// answers take no input until then ([`CHANGED_HOLD`]).
    CloseLoses { prompt: crate::close_prompt::Prompt, confirm: String, job: Option<JobId>, held: Option<Instant>, rerun: Rerun },
    /// Closing would drop a transaction: COMMIT, ROLLBACK or CANCEL.
    EndTransaction { ask: EndAsk, rerun: Rerun },
    /// Deleting a saved connection (and its secrets).
    DeleteConnection { id: String, name: String },
    /// The export of one table or a query result (`table.export`'s `export`, `query.export`'s
    /// `queryExport`: [`crate::export_dialog`]).
    Export(Box<crate::export_dialog::ExportForm>),
    /// Export Database… (`database.export`'s `exportDatabase`: [`crate::database_dialogs`]).
    ExportDatabase(Box<crate::database_dialogs::DatabaseForm>),
    /// Import Database… (`database.import`'s `importDatabase`: [`crate::database_import`]).
    ImportDatabase(Box<crate::database_import::ImportForm>),
    /// A tool's command and output, from a failure's DETAILS ([`crate::output_dialog`]).
    Output(Box<crate::output_dialog::Output>),
    /// A dialog a command asked for (`UiRequest::Dialog`) that this window does not draw.
    Requested { name: &'static str },
}

impl std::fmt::Debug for Dialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The fields can hold secrets (a URL, a password): only the name.
        f.debug_tuple("Dialog").field(&self.name()).finish()
    }
}

impl Dialog {
    /// The name `ui.inspect` reports.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Dialog::FillFromUrl { .. } => "fillFromUrl",
            Dialog::HostKey { .. } => "hostKey",
            Dialog::Secret { ask: SecretAsk::Passphrase { .. }, .. } => "passphrase",
            Dialog::Secret { ask: SecretAsk::Password, .. } => "password",
            Dialog::Secret { ask: SecretAsk::SshPassword, .. } => "sshPassword",
            Dialog::Confirm { .. } | Dialog::Waiting { .. } => "confirm",
            Dialog::EndTransaction { .. } => "transactionEnd",
            // The transaction's question when it asks about one, else a confirm, as before.
            Dialog::CloseLoses { prompt, .. } if prompt.title.ends_with("transaction?") => "transactionEnd",
            Dialog::CloseLoses { .. } => "confirm",
            Dialog::DeleteConnection { .. } => "deleteConnection",
            Dialog::Export(form) => form.name(),
            Dialog::ExportDatabase(_) => "exportDatabase",
            Dialog::ImportDatabase(_) => "importDatabase",
            Dialog::Output(_) => "output",
            Dialog::Requested { name } => name,
        }
    }

    /// The empty "Fill from URL" dialog, for a URL of one of `kinds`.
    pub(crate) fn fill_from_url(kinds: Vec<DbKind>) -> Dialog {
        Dialog::FillFromUrl { url: String::new(), error: None, focused: false, kinds }
    }
}

/// Opens the dialog for `e`, a `needs…` error of `rerun`'s command; `false` (and nothing opens)
/// for any other error.
pub(crate) fn ask(app: &mut DbeeApp, e: &EngineError, rerun: Rerun) -> bool {
    let EngineError::Needs { need, message } = e else { return false };
    let secret = |ask: SecretAsk, keep: Keep, rerun: Rerun, app: &DbeeApp| Dialog::Secret {
        line: secret_line(app, &ask, &rerun),
        ask,
        value: String::new(),
        keep,
        save: matches!(keep, Keep::Yes { checked: true }),
        focused: false,
        rerun,
    };
    let dialog = match need {
        Need::HostKey { host, key_type, fingerprint } => {
            Dialog::HostKey { host: host.clone(), key_type: key_type.clone(), fingerprint: fingerprint.clone(), rerun }
        }
        Need::Passphrase { key } => {
            let keep = keep_of(app, &rerun);
            secret(SecretAsk::Passphrase { key: key.clone() }, keep, rerun, app)
        }
        Need::Password => {
            let keep = keep_of(app, &rerun);
            secret(SecretAsk::Password, keep, rerun, app)
        }
        Need::SshPassword => {
            let keep = keep_of(app, &rerun);
            secret(SecretAsk::SshPassword, keep, rerun, app)
        }
        Need::Confirm { what } => {
            let text = match rerun.origin {
                Origin::Quit => quit_text(app, &rerun, message),
                Origin::Menu | Origin::Page | Origin::Form(_) | Origin::KeyLine => Words::from(message.as_str()),
            };
            Dialog::Confirm { text, what: what.clone(), rerun }
        }
        Need::CloseLoses { connection, losses } => {
            let confirm = e.data()["confirm"].as_str().unwrap_or_default().to_owned();
            close_loses(app, (*connection, losses), confirm, message, rerun)
        }
        Need::EndTransaction { state, about, name, lost, running } => {
            let connection = closed_connection(app, rerun.command, &rerun.params).unwrap_or_else(|| name.clone());
            let quit = rerun.origin == Origin::Quit;
            let mut stops = closed_id(&rerun).filter(|_| quit).map(|id| Stops::on(app.session.state(), id)).unwrap_or_default();
            stops.queries.clear();
            let ask =
                EndAsk { state: *state, about: *about, name: name.clone(), connection, lost: lost.clone(), running: running.clone(), quit, stops };
            Dialog::EndTransaction { ask, rerun }
        }
    };
    app.view.dialog = Some(dialog);
    true
}

/// The one question of a disconnect, a quit or a tab's close ([`crate::close_prompt`]): every
/// loss the close would cost, and for a quit what else still runs. Its answer sends the
/// question's `confirm`, which covers exactly the losses it showed.
fn close_loses(
    app: &DbeeApp,
    (connection, losses): (ConnectionId, &[dbee_engine::cmd::connection::Loss]),
    confirm: String,
    message: &str,
    rerun: Rerun,
) -> Dialog {
    let quit = rerun.origin == Origin::Quit;
    let job = losses.iter().find_map(|l| match l {
        dbee_engine::cmd::connection::Loss::TransferRunning { job, .. } => Some(*job),
        _ => None,
    });
    let name = app.session.state().connection(Which::Id(connection)).map(|c| c.config.display_name());
    let lost = name.and_then(|n| message.strip_prefix(format!("Disconnect from {n}? ").as_str())).unwrap_or(message);
    let closing = match (quit, rerun.command) {
        (true, _) => crate::close_prompt::Closing::Quit,
        (false, TAB_CLOSE) => crate::close_prompt::Closing::Tab,
        (false, _) => crate::close_prompt::Closing::Disconnect,
    };
    let mut asked = crate::close_prompt::asked(losses, lost, closing);
    if quit {
        let mut stops = Stops::on(app.session.state(), connection);
        // A query running in the open transaction is named by the transaction's sentence.
        if losses.iter().any(|l| matches!(l, dbee_engine::cmd::connection::Loss::OpenTransaction { running: Some(_), .. })) {
            stops.queries.clear();
        }
        asked.text = stops.said_after(asked.text);
    }
    Dialog::CloseLoses { prompt: asked, confirm, job, held: None, rerun: on_connection(rerun, connection) }
}

/// A close question follows its losses: when what the close would cost changes under it (the
/// export it names ends, text is typed in a query tab), it is asked again in place, with the
/// losses as they are now and their `confirm`, so the answer covers what the question shows.
/// It asks the engine again only when a command ran or a job ended since it last asked, or
/// [`LOSSES_CALM`] has gone by.
fn follow_losses(app: &mut DbeeApp) {
    let Some(Dialog::CloseLoses { confirm, rerun, .. }) = &app.view.dialog else {
        app.view.losses_asked = None;
        return;
    };
    let Some(id) = closed_id(rerun) else { return };
    let ran = app.view.ran;
    if app.view.losses_asked.is_some_and(|(seen, at)| seen == ran && at.elapsed() < LOSSES_CALM) {
        return;
    }
    app.view.losses_asked = Some((ran, Instant::now()));
    let losses = dbee_engine::cmd::connection::close_losses(&app.session, id);
    let now = dbee_engine::cmd::connection::losses_token(id, &losses);
    if now == *confirm {
        return;
    }
    let Some(Dialog::CloseLoses { rerun, .. }) = app.view.dialog.take() else { return };
    let message = if losses.is_empty() { NOTHING_LOST } else { "" };
    let mut asked = close_loses(app, (id, &losses), now, message, rerun);
    // A press meant for the question as it was must not answer the new one.
    if let Dialog::CloseLoses { held, .. } = &mut asked {
        *held = Instant::now().checked_add(CHANGED_HOLD);
    }
    app.view.dialog = Some(asked);
}

/// How long a close question asked again in place takes no answer: its buttons show off, so the
/// change is seen, and a press or Enter already on its way meets nothing.
pub(crate) const CHANGED_HOLD: Duration = Duration::from_millis(600);

/// How long a close question goes without asking the engine for its losses when nothing ran.
const LOSSES_CALM: Duration = Duration::from_millis(500);

/// A close question whose losses have all gone meanwhile.
const NOTHING_LOST: &str = "Nothing is lost now.";

/// The title and button of a confirm dialog; both re-run the command with `force`.
fn confirm_words(what: &str, origin: Origin) -> (&'static str, &'static str) {
    match (origin, what) {
        (Origin::Quit, _) => ("Quit anyway?", "Quit anyway"),
        (_, "applyAfterUnknownOutcome") => ("Apply again?", "Apply again"),
        _ => ("Close anyway?", "Close anyway"),
    }
}

/// The text of `Quit anyway?` for `connection.close`'s `needsConfirm`: what still runs on the
/// connection, then the `message`'s sentence of what is lost, without its question
/// (`Disconnect from <connection>? `).
fn quit_text(app: &DbeeApp, rerun: &Rerun, message: &str) -> Words {
    let question = closed_connection(app, rerun.command, &rerun.params).map(|name| format!("Disconnect from {name}? "));
    let lost = question.and_then(|q| message.strip_prefix(q.as_str())).unwrap_or(message);
    let stops = closed_id(rerun).map(|id| Stops::on(app.session.state(), id)).unwrap_or_default();
    then(stops.said_after(Words::default())).plain(lost)
}

/// The connection `connection.close` names in `rerun`'s params.
fn closed_id(rerun: &Rerun) -> Option<ConnectionId> {
    if rerun.command != connections::CLOSE {
        return None;
    }
    rerun.params.get("connection").and_then(Json::as_u64).map(ConnectionId)
}

/// Quitting would lose something or leave it unfinished, so it asks first: a connection has a
/// transaction (open, failed or unknown), a query, an Apply or a transfer running, query text or
/// staged edits.
pub(crate) fn quit_asks(state: &State) -> bool {
    state.connections.iter().any(|c| {
        c.transaction().is_some() || loses(state, c.id) || !Stops::on(state, c.id).is_empty() || state.transfers.iter().any(|t| t.connection == c.id)
    })
}

/// A quit's waiting prompt goes once the close it waits for has ended (the engine's job; its
/// outcome goes on with the quit or says why not).
fn close_waited(app: &mut DbeeApp) {
    if matches!(app.view.dialog, Some(Dialog::Waiting { .. })) && !app.session.running(connections::CLOSE) && !app.session.running(TAB_CLOSE) {
        app.view.dialog = None;
    }
}

/// `rerun`, a close, naming `connection`, the one its question was about: run again later, it
/// closes that one whichever connection is active by then.
fn on_connection(rerun: Rerun, connection: ConnectionId) -> Rerun {
    if rerun.command != connections::CLOSE || rerun.params.get("connection").is_some() {
        return rerun;
    }
    Rerun { params: with(rerun.params, "connection", json!(connection.0)), ..rerun }
}

/// Closing connection `id` loses query text or staged edits: what its `needsConfirm` asks about.
fn loses(state: &State, id: ConnectionId) -> bool {
    state.tabs.iter().any(|t| t.connection() == Some(id) && workspace::dirty(t))
}

/// Quitting's turn for connection `id`: `connection.close` with its questions, worded for quitting.
/// A connection that loses only a run still going would close without asking, so `Quit anyway?`
/// asks first here, and its answer runs the close unforced ([`QUIT_STOPS`]). With a transfer
/// running the close asks the one question, which names the transfer and the runs.
pub(crate) fn quit_close(app: &mut DbeeApp, id: ConnectionId) {
    let state = app.session.state();
    let Some(c) = state.connection(Which::Id(id)) else { return };
    let stops = Stops::on(state, id);
    let rerun = Rerun { command: connections::CLOSE, params: json!({ "connection": id.0 }), origin: Origin::Quit };
    let transfer = state.transfers.iter().any(|t| t.connection == id);
    if c.transaction().is_none() && !loses(state, id) && !transfer && !stops.is_empty() {
        app.view.dialog = Some(Dialog::Confirm { text: stops.said_after(Words::default()), what: QUIT_STOPS.into(), rerun });
        return;
    }
    app.start(rerun.command, rerun.params, rerun.origin);
}

/// The display name of the connection a close acts on: `tab.close`'s tab's, `connection.close`'s
/// connection's, else the active one's.
fn closed_connection(app: &DbeeApp, command: &str, params: &Json) -> Option<String> {
    let which = match command {
        TAB_CLOSE | QUERY_ROLLBACK => params.get("tab").and_then(Json::as_u64).map(|t| Which::Tab(TabId(t))),
        connections::CLOSE => params.get("connection").and_then(Json::as_u64).map(|c| Which::Id(ConnectionId(c))),
        _ => None,
    };
    app.session.state().connection(which.unwrap_or(Which::Active)).map(|c| c.config.display_name())
}

/// The connection `rerun`'s command is about: its `config`, or the saved or recent connection
/// its `id` names.
fn config_of(app: &DbeeApp, rerun: &Rerun) -> Option<ConnectionConfig> {
    if let Some(c) = rerun.params.get("config").filter(|c| c.is_object()) {
        return serde_json::from_value::<ConnectionConfig>(c.clone()).ok();
    }
    let id = rerun.params.get("id").and_then(Json::as_str)?;
    app.session.state().store.get(id).cloned()
}

/// What the secret dialog says it asks for: whose password, or plain wording when the command
/// names no connection dbee knows (never blanks).
fn secret_line(app: &DbeeApp, ask: &SecretAsk, rerun: &Rerun) -> Words {
    let config = config_of(app, rerun);
    let named = |user: &str, host: &str| !user.trim().is_empty() && !host.trim().is_empty();
    match ask {
        SecretAsk::Passphrase { key } => Words::from("The key ").name(tilde(key)).plain(" is protected by a passphrase."),
        SecretAsk::Password => match config.filter(|c| named(&c.user, &c.host)) {
            Some(c) => Words::from("Enter the password of ").name(c.user).plain(" on ").name(c.host).plain("."),
            None => "Enter the database password.".into(),
        },
        SecretAsk::SshPassword => match config.and_then(|c| c.ssh).filter(|s| named(&s.user, &s.host)) {
            Some(s) => Words::from("Enter the SSH password of ").name(s.user).plain(" on ").name(s.host).plain("."),
            None => "Enter the SSH password.".into(),
        },
    }
}

/// "Save in keyring" for a secret `rerun` asks for: offered for `connection.open`, and possible
/// only with a secret store, for a saved connection or one the open saves (`save`; the engine
/// keeps nothing for an unsaved one). Checked as the form says ("Save passwords") when the form
/// asked, else as the saved connection says.
fn keep_of(app: &DbeeApp, rerun: &Rerun) -> Keep {
    if rerun.command != connections::OPEN {
        return Keep::NotOffered;
    }
    if !app.view.conn.has_store {
        return Keep::No("There is no keyring, so dbee asks each time.");
    }
    let id = rerun.params.get("config").and_then(|c| c.get("id")).or_else(|| rerun.params.get("id")).and_then(Json::as_str).unwrap_or_default();
    let form_says = match rerun.origin {
        Origin::Form(_) => rerun.params.get("config").and_then(|c| c.get("saveSecrets")).and_then(Json::as_bool),
        Origin::Menu | Origin::Page | Origin::KeyLine | Origin::Quit => None,
    };
    match app.session.state().store.saved.iter().find(|c| !id.is_empty() && c.id == id) {
        Some(saved) => Keep::Yes { checked: form_says.unwrap_or(saved.save_secrets) },
        None if saves(&rerun.params) => Keep::Yes { checked: form_says.unwrap_or(true) },
        None => Keep::No("Save the connection to keep its passwords."),
    }
}

/// The open saves the connection once it connects (`save: true`).
fn saves(params: &Json) -> bool {
    params.get("save").and_then(Json::as_bool) == Some(true)
}

/// `params` of an open whose secret dialog's "Save in keyring" says `keep`: an open that saves
/// the connection keeps its secrets as its `saveSecrets` says, so that is set to `keep`, and with
/// it off nothing goes to the secret store; another keeps the secrets given with `savePassword`,
/// set to `keep` either way, so an untick undoes the form's "Save passwords" asking for it.
fn kept(params: Json, keep: bool) -> Json {
    if !saves(&params) {
        return with(params, "savePassword", json!(keep));
    }
    let mut params = params;
    if let Some(config) = params.get_mut("config").and_then(Json::as_object_mut) {
        config.insert("saveSecrets".into(), json!(keep));
    }
    params
}

/// What the user did in a dialog this frame.
enum Act {
    None,
    Cancel,
    Rerun(Rerun),
    ParseUrl(String),
    Delete(String),
    /// The one question answered: the close's params with `confirm` (and `end`).
    CloseAnswered(Json),
}

/// Draws the dialog, if any, and acts on its buttons.
pub(crate) fn show(app: &mut DbeeApp, ctx: &egui::Context) {
    close_waited(app);
    follow_losses(app);
    if matches!(app.view.dialog, Some(Dialog::Export(_))) {
        export(app, ctx);
        return;
    }
    if matches!(app.view.dialog, Some(Dialog::ExportDatabase(_))) {
        export_database(app, ctx);
        return;
    }
    if matches!(app.view.dialog, Some(Dialog::ImportDatabase(_))) {
        import_database(app, ctx);
        return;
    }
    if let Some(Dialog::Output(out)) = &app.view.dialog {
        use crate::output_dialog::Act as Asked;
        match crate::output_dialog::draw(ctx, out, &mut app.tags) {
            Asked::None => {}
            Asked::Close => app.view.dialog = None,
            Asked::Copy(text) => app.copy_text(text),
        }
        return;
    }
    let act = {
        let DbeeApp { view, tags, .. } = app;
        let Some(dialog) = view.dialog.as_mut() else { return };
        draw(ctx, dialog, tags)
    };
    match act {
        Act::None => {}
        Act::Cancel => app.view.dialog = None,
        Act::Rerun(rerun) => {
            app.view.dialog = None;
            app.start(rerun.command, rerun.params, rerun.origin);
        }
        Act::ParseUrl(url) => match app.run(connections::PARSE_URL, json!({ "url": url })) {
            Ok(Outcome::Done(parts)) => {
                let kind = parts.get("kind").and_then(Json::as_str).and_then(DbKind::from_id);
                match app.view.dialog.as_mut() {
                    Some(Dialog::FillFromUrl { error, kinds, .. }) if !kind.is_some_and(|k| kinds.contains(&k)) => {
                        *error = Some(format!("Paste a {} URL.", schemes(kinds)));
                    }
                    _ => {
                        app.view.dialog = None;
                        let password = dbee_config::parse_url(&url).ok().and_then(|u| u.password);
                        connections::fill_from_url(app, &parts, password);
                    }
                }
            }
            Ok(Outcome::Started(_)) => app.view.dialog = None,
            Err(e) => {
                if let Some(Dialog::FillFromUrl { error, .. }) = app.view.dialog.as_mut() {
                    *error = Some(connections::error_text(&e));
                }
            }
        },
        Act::Delete(id) => {
            app.view.dialog = None;
            connections::delete(app, &id);
        }
        Act::CloseAnswered(params) => {
            let Some(Dialog::CloseLoses { job, rerun, .. }) = app.view.dialog.take() else { return };
            let state = app.session.state();
            let stopped = job.and_then(|job| state.transfers.iter().find(|t| t.job == job)).map(|t| Stopped::of(state, t));
            // The engine ends the transaction as answered, then stops the transfer and waits for
            // it; a quit shows its prompt meanwhile.
            let (command, origin) = (rerun.command, rerun.origin);
            app.start(command, params, origin);
            if let Some(stopped) = stopped.filter(|_| origin == Origin::Quit && app.session.running(command)) {
                app.view.dialog = Some(Dialog::Waiting { stopped });
            }
        }
    }
}

/// The export dialog ([`crate::export_dialog`]): EXPORT starts its export; an error it answers
/// at once about the file keeps the dialog, with the reason under FILE.
fn export(app: &mut DbeeApp, ctx: &egui::Context) {
    use crate::export_dialog::Act as Asked;
    let asked = {
        let DbeeApp { view, tags, .. } = app;
        let Some(Dialog::Export(form)) = view.dialog.as_mut() else { return };
        crate::export_dialog::draw(ctx, form, &mut view.pick, tags)
    };
    match asked {
        Asked::None => {}
        Asked::Cancel => app.view.dialog = None,
        Asked::Export(command, params) => match app.start_or_refused(command, params) {
            Ok(_) => app.view.dialog = None,
            Err(e) => {
                let kept = match app.view.dialog.as_mut() {
                    Some(Dialog::Export(form)) => form.refused(&e),
                    _ => false,
                };
                if !kept {
                    closed_refused(app, &e);
                }
            }
        },
    }
}

/// Export Database… ([`crate::database_dialogs`]): the tool as the session knows it (its search
/// started when the dialog opens, and again on LOOK AGAIN), then EXPORT starts the export; an
/// error it answers at once about the file or the tool keeps the dialog. The form is kept while
/// its export runs: a `toolMissing` or `toolRefused` the job ends with reopens it ([`reopened`]).
fn export_database(app: &mut DbeeApp, ctx: &egui::Context) {
    use crate::database_dialogs::{Act as Asked, Tool, tool_of};
    let Some(Dialog::ExportDatabase(form)) = app.view.dialog.as_ref() else { return };
    let connection = form.connection().clone();
    let (looking, searched) = (form.looking, form.searched);
    let running = looking.is_some_and(|job| app.session.job_running(job));
    let state = app.session.state();
    let mut tool = tool_of(form, state, running, app.view.tool_search_failed.as_deref());
    if !searched && tool != Tool::None {
        tool = Tool::Asking;
        let ran = app.run("database.findTools", json!({ "connection": connection }));
        if let Some(Dialog::ExportDatabase(form)) = app.view.dialog.as_mut() {
            form.searched = true;
            if let Ok(Outcome::Started(job)) = &ran {
                form.looking = Some(*job);
            }
        }
        match ran {
            Ok(Outcome::Started(_)) => {}
            Ok(Outcome::Done(_)) => {}
            Err(e) => {
                app.view.tool_search_failed = Some(reason(&e));
                tool = Tool::Failed(reason(&e));
            }
        }
    } else if tool == Tool::Asking && looking.is_some() && !running {
        // The search ended without a `ToolState` (it failed).
        let why = "the search for the tool did not finish".to_owned();
        app.view.tool_search_failed = Some(why.clone());
        tool = Tool::Failed(why);
    }
    let (asked, to_ask) = {
        let DbeeApp { view, tags, .. } = app;
        let Some(Dialog::ExportDatabase(form)) = view.dialog.as_mut() else { return };
        let asked = crate::database_dialogs::draw(ctx, form, &tool, &mut view.pick, tags);
        (asked, form.to_ask.take())
    };
    // DATABASE picked: the engine answers that database's dialog data (its tables, the file's
    // name), which the open form takes.
    if let Some(database) = to_ask
        && let Err(e) = app.run("database.export", json!({ "dialog": true, "connection": connection, "database": database }))
    {
        app.notice(Kind::Error, crate::app::notice_text(&e));
    }
    match asked {
        Asked::None => {}
        Asked::Cancel => {
            app.view.dialog = None;
            app.view.tool_search_failed = None;
        }
        Asked::LookAgain => {
            app.view.tool_search_failed = None;
            if let Some(Dialog::ExportDatabase(form)) = app.view.dialog.as_mut() {
                form.look_again();
            }
        }
        Asked::ChooseTool => {}
        Asked::SetTool(path) => {
            let family = match app.view.dialog.as_ref() {
                Some(Dialog::ExportDatabase(form)) => form.family(),
                _ => return,
            };
            let set = app.run("database.setTool", json!({ "family": family, "path": path }));
            app.view.tool_search_failed = None;
            if let Some(Dialog::ExportDatabase(form)) = app.view.dialog.as_mut() {
                // Taken or refused, the search runs again: a refusal is said over what it finds.
                form.look_again();
                form.tool_pick.refused = set.err().map(|e| reason(&e));
            }
        }
        Asked::Copy(line) => {
            app.copy_text(line);
            app.notice_again(Kind::Success, "Copied");
        }
        Asked::Export(params) => match app.start_or_refused("database.export", params) {
            Ok(job) => {
                if let (Some(job), Some(Dialog::ExportDatabase(form))) = (job, app.view.dialog.take()) {
                    app.view.sent_database = Some((job, form));
                }
                app.view.dialog = None;
            }
            Err(e) => {
                let kept = match app.view.dialog.as_mut() {
                    Some(Dialog::ExportDatabase(form)) => form.refused(&e),
                    _ => false,
                };
                if !kept {
                    closed_refused(app, &e);
                }
            }
        },
    }
}

/// A transfer's dialog was refused at once with `e`, for a reason that is not its own (another
/// export runs, the connection went): the dialog closes and the notice saying why stays until
/// closed, as a failure does, since the words the user was reading went with the dialog.
fn closed_refused(app: &mut DbeeApp, e: &EngineError) {
    app.view.dialog = None;
    app.post(Notice::new(Kind::Error, crate::app::notice_text(e)).stays());
}

/// Import Database… ([`crate::database_import`]): FILE is read by `database.inspectFile` each
/// time it names another whole path ([`inspected`] takes the answer), then IMPORT or REPLACE
/// starts the import; an error it answers at once about a path keeps the dialog.
fn import_database(app: &mut DbeeApp, ctx: &egui::Context) {
    use crate::database_dialogs::Act as Asked;
    let Some(Dialog::ImportDatabase(form)) = app.view.dialog.as_mut() else { return };
    if let Some((path, schema)) = form.next_read() {
        let mut params = json!({ "connection": form.connection(), "path": path });
        if let Some(schema) = &schema {
            params["schema"] = json!(schema);
        }
        if let Some(Dialog::ImportDatabase(form)) = app.view.dialog.as_mut() {
            form.reading(None, schema.clone());
        }
        match app.start_or_refused("database.inspectFile", params) {
            Ok(job) => {
                if let (Some(job), Some(Dialog::ImportDatabase(form))) = (job, app.view.dialog.as_mut()) {
                    form.reading = Some(job);
                }
            }
            Err(e) => {
                if let Some(Dialog::ImportDatabase(form)) = app.view.dialog.as_mut() {
                    form.inspected(&path.display().to_string(), schema.as_deref(), None, &Err(e));
                }
            }
        }
    }
    let asked = {
        let DbeeApp { view, tags, session, .. } = app;
        let Some(Dialog::ImportDatabase(form)) = view.dialog.as_mut() else { return };
        let connection = form.connection().as_u64();
        let state = session.state();
        form.interrupted = state.leftovers.iter().any(|l| Some(l.connection.0) == connection && l.target == form.database());
        let open = connection.map(dbee_engine::ConnectionId).map_or(Which::Active, Which::Id);
        form.schemas =
            state.connection(open).map(|c| c.catalog.schemas.iter().filter(|s| !s.system).map(|s| s.name.clone()).collect()).unwrap_or_default();
        crate::database_import::draw(ctx, form, &mut view.pick, tags)
    };
    match asked {
        Asked::None => {}
        Asked::Cancel => app.view.dialog = None,
        Asked::LookAgain => {
            // The file's tool is read with its facts: read the file again.
            if let Some(Dialog::ImportDatabase(form)) = app.view.dialog.as_mut() {
                form.tool_pick.refused = None;
                form.read_again();
            }
        }
        Asked::ChooseTool => {}
        Asked::SetTool(path) => {
            let set = app.run("database.setTool", json!({ "family": "postgres", "path": path }));
            if let Some(Dialog::ImportDatabase(form)) = app.view.dialog.as_mut() {
                form.read_again();
                form.tool_pick.refused = set.err().map(|e| reason(&e));
            }
        }
        Asked::Copy(line) => {
            app.copy_text(line);
            app.notice_again(Kind::Success, "Copied");
        }
        Asked::Export(params) => match app.start_or_refused("database.import", params.clone()) {
            // A replace keeps its form while it runs: a refusal its job ends with before anything
            // changed opens the dialog again with it ([`import_refused`]).
            Ok(Some(job)) if params["into"] == "replace" => {
                if let Some(Dialog::ImportDatabase(form)) = app.view.dialog.take() {
                    app.view.sent_import.push((job, form));
                }
            }
            Ok(_) => app.view.dialog = None,
            Err(e) => {
                let kept = match app.view.dialog.as_mut() {
                    Some(Dialog::ImportDatabase(form)) => form.refused(&e),
                    _ => false,
                };
                if !kept {
                    closed_refused(app, &e);
                }
            }
        },
    }
}

/// `database.inspectFile`, run with `params`, answered `result`: the import dialog takes it when
/// it still names that file. `true` when the answer was the dialog's.
pub(crate) fn inspected(app: &mut DbeeApp, params: &Json, job: Option<JobId>, result: &Result<Json, EngineError>) -> bool {
    let Some(Dialog::ImportDatabase(form)) = app.view.dialog.as_mut() else { return false };
    form.inspected(params["path"].as_str().unwrap_or_default(), params["schema"].as_str(), job, result);
    true
}

/// The errors a replace of rows ends with before anything changed, which its dialog shows: the
/// file or the catalog refused (`replaceRefused`, but `rowsKept`, found after the rows went and
/// rolled back), a statement the import does not run (`dumpRefused`), a file cut short. Any
/// other code, one the engine adds later among them, is a failure notice in the engine's words:
/// the dialog comes back only for what is known to have changed nothing.
fn refused_before_any_change(code: &str, data: &Json) -> bool {
    match code {
        "replaceRefused" => data["whatToDo"]["code"] != "rowsKept",
        "dumpRefused" | "dumpIncomplete" => true,
        _ => false,
    }
}

/// A replace of rows' job `job` ended with `result`: a refusal before anything changed opens its
/// dialog again, as it was, with the refusal in the engine's words above the buttons, when no
/// other dialog shows. `true` when it did; the form kept for the job is dropped either way.
pub(crate) fn import_refused(app: &mut DbeeApp, job: Option<JobId>, result: &Result<Json, EngineError>) -> bool {
    let Some(at) = app.view.sent_import.iter().position(|(sent, _)| job == Some(*sent)) else { return false };
    let (_, mut form) = app.view.sent_import.swap_remove(at);
    let Err(e) = result else { return false };
    let data = e.data();
    if app.view.dialog.is_some() || !refused_before_any_change(e.code(), &data) {
        return false;
    }
    let why = crate::app::notice_text(e);
    // A refusal's `whatToDo` may repeat its why: said once.
    let what = if data["whatToDo"]["code"] == "changedSinceInspected" {
        Some(changed_since(&data))
    } else {
        data["whatToDo"]["message"].as_str().map(str::trim).filter(|w| !w.is_empty() && !why.starts_with(*w)).map(str::to_owned)
    };
    form.refusal = Some((why, what));
    form.refusal_new = true;
    form.ask_again();
    app.view.dialog = Some(Dialog::ImportDatabase(form));
    true
}

/// What changed since the file was read, from a `changedSinceInspected` refusal's `objects`
/// (`change` new or gone), and that the dialog reads the file again.
fn changed_since(data: &Json) -> String {
    let named = |change: &str| -> Vec<String> {
        data["objects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["change"] == change)
            .map(|o| {
                let name = match o["schema"].as_str().filter(|s| !s.is_empty()) {
                    Some(schema) => format!("{schema}.{}", o["name"].as_str().unwrap_or_default()),
                    None => o["name"].as_str().unwrap_or_default().to_owned(),
                };
                format!("{} {name}", o["kind"].as_str().unwrap_or("object"))
            })
            .collect()
    };
    let mut parts = Vec::new();
    let new = named("new");
    if !new.is_empty() {
        parts.push(format!("New since it was read: {}.", new.join(", ")));
    }
    let gone = named("gone");
    if !gone.is_empty() {
        parts.push(format!("Gone since: {}.", gone.join(", ")));
    }
    parts.push("The file is read again: REPLACE waits until you have seen what it now replaces.".to_owned());
    parts.join(" ")
}

/// Export database's job `job` ended with `result`: a `toolMissing` or `toolRefused` it ended
/// with reopens its dialog, as it was, with the tool block or the refusal in the tool line's
/// place (the export may look for its tool inside the job, so these can come late), when
/// no other dialog shows. `true` when it did; the form kept for the job is dropped either way.
pub(crate) fn reopened(app: &mut DbeeApp, job: Option<JobId>, result: &Result<Json, EngineError>) -> bool {
    let Some((sent, _)) = &app.view.sent_database else { return false };
    if job != Some(*sent) {
        return false;
    }
    let Some((_, mut form)) = app.view.sent_database.take() else { return false };
    match result {
        Err(EngineError::Db { code, data, .. }) if app.view.dialog.is_none() && form.told(code, data) => {
            app.view.dialog = Some(Dialog::ExportDatabase(form));
            true
        }
        _ => false,
    }
}

/// The URL schemes of `kinds`: `postgres://, postgresql:// or mysql://`.
fn schemes(kinds: &[DbKind]) -> String {
    let all: Vec<String> = kinds.iter().flat_map(|k| k.info().url_schemes).map(|s| format!("{s}://")).collect();
    match all.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// An example URL of the first of `kinds`, with its default port.
fn url_hint(kinds: &[DbKind]) -> String {
    let Some(kind) = kinds.first() else { return String::new() };
    let scheme = kind.info().url_schemes.last().copied().unwrap_or_default();
    let port = kind.default_port().map(|p| format!(":{p}")).unwrap_or_default();
    format!("{scheme}://user:password@host{port}/database")
}

/// `params` with `key` set to `value`.
fn with(mut params: Json, key: &str, value: Json) -> Json {
    if let Some(p) = params.as_object_mut() {
        p.insert(key.to_string(), value);
    }
    params
}

fn draw(ctx: &egui::Context, dialog: &mut Dialog, tags: &mut Tags) -> Act {
    let id = egui::Id::new("dbee-dialog").with(dialog.name());
    let ok = |label| Button::primary(label, "dialog-ok");
    let cancel = Button::outline("Cancel", "dialog-cancel");
    match dialog {
        Dialog::FillFromUrl { url, error, focused, kinds } => {
            let hint = url_hint(kinds);
            let mut entered = false;
            let shown = dialog::Dialog::new(id, "Fill from URL")
                .body(|ui, buttons| {
                    let input = Input::data(url).id(egui::Id::new("dialog-url")).placeholder(&hint).error(error.is_some());
                    // The line for the reason a URL did not parse keeps its room.
                    let field = Field::unlabelled(input).error(error.as_deref()).keep_error_room(true).show(ui);
                    // The URL can carry a password.
                    tags.tag_secret_as("dialog-url", &field.input, !url.is_empty(), true);
                    focus(&field.input, focused);
                    entered = field.input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if let (Some(e), Some(line)) = (error.as_ref(), field.error.as_ref()) {
                        tags.tag_value_as("dialog-error", line, e.as_str(), true);
                    }
                    buttons[OK].enabled = !url.trim().is_empty();
                })
                .buttons([ok("Fill"), cancel])
                .show(ctx);
            let pressed = tagged(tags, &shown, "");
            if pressed == Some(CANCEL) {
                Act::Cancel
            } else if (pressed == Some(OK) || entered) && !url.trim().is_empty() {
                Act::ParseUrl(url.clone())
            } else {
                Act::None
            }
        }
        Dialog::HostKey { host, key_type, fingerprint, rerun } => {
            let text = Words::from("dbee has not connected to ")
                .name(host.as_str())
                .plain(" before. Its ")
                .name(key_type.as_str())
                .plain(" host key has this fingerprint:");
            let shown = dialog::Dialog::new(id, "Unknown SSH server")
                .text(text.clone())
                .body(|ui, _| {
                    let r = ui.add(egui::Label::new(Text::Data.rich(fingerprint.as_str())).selectable(true));
                    tags.tag_value_as("dialog-fingerprint", &r, fingerprint.as_str(), true);
                    muted(ui, "Trust it only if it is the fingerprint the server's administrator gave you. dbee then adds it to ~/.ssh/known_hosts.");
                })
                .buttons([ok("Trust and connect"), cancel])
                .show(ctx);
            match tagged(tags, &shown, &text) {
                Some(OK) => {
                    let params = with(rerun.params.take(), "trustHostKey", json!(fingerprint));
                    Act::Rerun(Rerun { command: rerun.command, params, origin: rerun.origin })
                }
                Some(_) => Act::Cancel,
                None => Act::None,
            }
        }
        Dialog::Secret { ask, line, value, keep, save, focused, rerun } => {
            let heading = match ask {
                SecretAsk::Passphrase { .. } => "Key passphrase",
                SecretAsk::Password => "Database password",
                SecretAsk::SshPassword => "SSH password",
            };
            let ok_label = if rerun.command == connections::TEST { "Test" } else { "Connect" };
            let t = theme::tokens(ctx);
            let mut entered = false;
            let shown = dialog::Dialog::new(id, heading)
                .text(line.clone())
                .body(|ui, buttons| {
                    let r = ui.add(Input::body(value).id(egui::Id::new("dialog-secret")).password(true));
                    tags.tag_secret_as("dialog-secret", &r, !value.is_empty(), true);
                    focus(&r, focused);
                    entered = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    match keep {
                        Keep::NotOffered => {}
                        Keep::Yes { .. } => {
                            let r = ui.add(Checkbox::new(save, "Save in keyring"));
                            tags.tag_value_as("dialog-save", &r, *save, true);
                        }
                        Keep::No(why) => {
                            let mut off = false;
                            ui.horizontal_top(|ui| {
                                let r = ui.add_enabled(false, Checkbox::new(&mut off, "Save in keyring"));
                                tags.tag_value_as("dialog-save", &r, false, false);
                                ui.label(Text::Small.rich(*why).color(t.text_muted));
                            });
                        }
                    }
                    buttons[OK].enabled = !value.is_empty();
                })
                .buttons([ok(ok_label), cancel])
                .show(ctx);
            let pressed = tagged(tags, &shown, line);
            if pressed == Some(CANCEL) {
                Act::Cancel
            } else if (pressed == Some(OK) || entered) && !value.is_empty() {
                let mut params = with(rerun.params.take(), ask.param(), json!(std::mem::take(value)));
                if matches!(keep, Keep::Yes { .. }) {
                    params = kept(params, *save);
                }
                Act::Rerun(Rerun { command: rerun.command, params, origin: rerun.origin })
            } else {
                Act::None
            }
        }
        Dialog::Confirm { text, what, rerun } => {
            let (heading, button) = confirm_words(what, rerun.origin);
            let shown = dialog::Dialog::new(id, heading).text(text.clone()).buttons([Button::danger(button, "dialog-ok"), cancel]).show(ctx);
            match tagged(tags, &shown, &*text) {
                Some(OK) if what.as_str() == QUIT_STOPS => {
                    Act::Rerun(Rerun { command: rerun.command, params: rerun.params.take(), origin: rerun.origin })
                }
                Some(OK) => {
                    let params = with(rerun.params.take(), "force", json!(true));
                    Act::Rerun(Rerun { command: rerun.command, params, origin: rerun.origin })
                }
                Some(_) => Act::Cancel,
                None => Act::None,
            }
        }
        Dialog::Waiting { stopped, .. } => {
            // The quit prompt as it was, its buttons off, the text line saying what it waits for.
            let buttons = [Button::danger("Quit anyway", "dialog-ok").enabled(false), Button::outline("Cancel", "dialog-cancel").enabled(false)];
            let shown = dialog::Dialog::new(id, "Quit anyway?").text(stopped.waiting.clone()).buttons(buttons).show(ctx);
            tagged(tags, &shown, &stopped.waiting);
            if let Some(r) = &shown.text {
                tags.tag_value_as("dialog-waiting", r, stopped.waiting.to_string(), true);
            }
            ctx.request_repaint_after(Duration::from_millis(100));
            Act::None
        }
        Dialog::CloseLoses { prompt, confirm, held, rerun, .. } => {
            use crate::close_prompt::Answer;
            let commits = prompt.buttons.iter().any(|b| b.2 == Answer::Commit);
            let wait = held.and_then(|until| until.checked_duration_since(Instant::now())).filter(|w| !w.is_zero());
            if let Some(wait) = wait {
                ctx.request_repaint_after(wait);
            }
            let mut buttons: Vec<Button> = prompt
                .buttons
                .iter()
                .map(|&(label, tag, answer)| match (answer, tag) {
                    (Answer::Commit | Answer::Close, _) => Button::primary(label, tag),
                    (Answer::Rollback, "dialog-rollback") => Button::outline(label, tag),
                    _ => Button::danger(label, tag),
                })
                .map(|b| b.enabled(wait.is_none()))
                .collect();
            buttons.push(cancel);
            let last = buttons.len().saturating_sub(1);
            let shown = dialog::Dialog::new(id, prompt.title).text(prompt.text.clone()).buttons(buttons).show(ctx);
            let pressed = tagged(tags, &shown, &prompt.text).or_else(|| (commits && entered(ctx, &shown)).then_some(OK));
            let answer = match pressed {
                None => return Act::None,
                Some(i) if i == last => return Act::Cancel,
                Some(i) => prompt.buttons.get(i).map(|b| b.2),
            };
            let mut params = with(rerun.params.clone(), "confirm", json!(confirm));
            match answer {
                Some(Answer::Commit) => params = with(params, "end", json!("commit")),
                Some(Answer::Rollback) => params = with(params, "end", json!("rollback")),
                Some(Answer::Accept | Answer::Close) | None => {}
            }
            Act::CloseAnswered(params)
        }
        Dialog::EndTransaction { ask, rerun } => {
            let (title, text) = ask.words();
            let only_rollback = ask.only_rollback();
            let buttons =
                if only_rollback { vec![ok("Rollback"), cancel] } else { vec![ok("Commit"), Button::outline("Rollback", "dialog-rollback"), cancel] };
            let last = buttons.len().saturating_sub(1);
            let shown = dialog::Dialog::new(id, title).text(text.clone()).buttons(buttons).show(ctx);
            let end = match tagged(tags, &shown, &text).or_else(|| entered(ctx, &shown).then_some(OK)) {
                None => return Act::None,
                Some(i) if i == last => return Act::Cancel,
                Some(OK) if !only_rollback => "commit",
                Some(_) => "rollback",
            };
            let params = with(rerun.params.take(), "end", json!(end));
            Act::Rerun(Rerun { command: rerun.command, params, origin: rerun.origin })
        }
        Dialog::DeleteConnection { id: connection, name } => {
            let text = Words::from("Delete “").name(name.as_str()).plain("”? Its saved passwords are deleted with it.");
            let shown =
                dialog::Dialog::new(id, "Delete connection").text(text.clone()).buttons([Button::danger("Delete", "dialog-ok"), cancel]).show(ctx);
            match tagged(tags, &shown, &text) {
                Some(OK) => Act::Delete(connection.clone()),
                Some(_) => Act::Cancel,
                None => Act::None,
            }
        }
        // Drawn by `export` and `export_database` above.
        Dialog::Export(_) | Dialog::ExportDatabase(_) | Dialog::ImportDatabase(_) | Dialog::Output(_) => Act::None,
        Dialog::Requested { name } => {
            let text = Words::from("A command asked for the “").name(*name).plain("” dialog, which this version of dbee does not have.");
            // Its one button, Close, is its cancel too: Escape presses it.
            let shown = dialog::Dialog::new(id, name).text(text.clone()).buttons([ok("Close")]).show(ctx);
            if tagged(tags, &shown, &text).is_some() { Act::Cancel } else { Act::None }
        }
    }
}

/// Tags what `shown` drew, its text (`text`, as plain words) and its buttons; the button pressed.
pub(crate) fn tagged(tags: &mut Tags, shown: &dialog::Shown, text: impl std::fmt::Display) -> Option<usize> {
    tagged_off(tags, shown, text, None)
}

/// [`tagged`], the OK button's hover saying `off` when it is off for that reason.
pub(crate) fn tagged_off(tags: &mut Tags, shown: &dialog::Shown, text: impl std::fmt::Display, off: Option<&str>) -> Option<usize> {
    if let Some(r) = &shown.text {
        tags.tag_value_as("dialog-text", r, text.to_string(), true);
    }
    for (button, r) in &shown.buttons {
        let r = match off {
            Some(why) if button.tag == "dialog-ok" => r.clone().hint_disabled(why),
            _ => r.clone(),
        };
        tags.tag_value_as(button.tag, &r, button.label, button.enabled);
    }
    shown.pressed
}

/// Enter while no widget has the keyboard presses the main button, once the dialog takes input
/// (egui draws its first frame disabled). On a button the keyboard reached, Enter presses that one.
fn entered(ctx: &egui::Context, shown: &dialog::Shown) -> bool {
    let live = shown.buttons.first().is_some_and(|(_, r)| r.enabled());
    live && ctx.memory(|m| m.focused().is_none()) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter))
}

fn muted(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(Text::Small.rich(text).color(theme::tokens(ui.ctx()).text_muted)).wrap());
}

/// Asks for focus until the field has it (the first frame of a dialog may not grant it).
fn focus(r: &egui::Response, focused: &mut bool) {
    if !*focused {
        r.request_focus();
        *focused = r.has_focus();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dbee_config::MemoryStore;
    use dbee_engine::{Session, SessionOptions};
    use dbee_testkit::temp_home;
    use serde_json::json;

    use super::*;

    /// A close whose transfer was still stopping says how the engine ended the transaction, from
    /// its `ended` and `note`, before the engine's words that the connection stayed.
    #[test]
    fn a_close_still_stopping_says_how_the_transaction_ended() {
        let home = temp_home(None, None);
        let options = SessionOptions {
            config_dir: Some(home.home.join("config")),
            secrets: Some(Arc::new(MemoryStore::default())),
            ..SessionOptions::default()
        };
        let mut app = DbeeApp::new(Session::new(options).unwrap(), None);
        let stayed = "The transfer is still stopping, so the connection stays open.";
        let mut said = |data: Json| {
            app.view.notices.clear();
            let e = EngineError::Db { code: STILL_STOPPING, message: stayed.into(), data };
            ended(&mut app, &Ending { commit: true, connection: "Shop".into() }, Err(e));
            app.view.notices.back().map(|n| n.text.to_string()).unwrap_or_default()
        };
        assert_eq!(said(json!({ "ended": "rollback" })), format!("Rolled back on Shop. {stayed}"), "what the engine did, not what was asked");
        assert_eq!(said(json!({ "ended": "commit" })), format!("Committed on Shop. {stayed}"));
        assert_eq!(said(json!({ "ended": "commit", "note": NO_TRANSACTION })), stayed, "no transaction: nothing ended");
        assert!(said(json!({ "ended": "commit", "note": FAILED_COMMIT })).starts_with("The commit failed: the transaction had failed"));
    }

    /// Two replaces of rows running at once (on two connections): each refusal before anything
    /// changed opens its own form again, whichever job ends first; a code the window does not
    /// know is a notice, not the dialog.
    #[test]
    fn each_running_replace_of_rows_keeps_its_own_form() {
        let home = temp_home(None, None);
        let options = SessionOptions {
            config_dir: Some(home.home.join("config")),
            secrets: Some(Arc::new(MemoryStore::default())),
            ..SessionOptions::default()
        };
        let mut app = DbeeApp::new(Session::new(options).unwrap(), None);
        let form = |schema: &str| {
            let mut f = crate::database_import::ImportForm::new(&json!({}), Some(DbKind::Postgres), ("c", "PostgreSQL 18"), "d", None, None);
            f.schema = Some(schema.to_owned());
            Box::new(f)
        };
        app.view.sent_import.push((JobId(1), form("sales")));
        app.view.sent_import.push((JobId(2), form("stock")));
        let refused = |what: &str| -> Result<Json, EngineError> {
            Err(EngineError::Db { code: "replaceRefused", message: "refused".into(), data: json!({ "whatToDo": { "code": what } }) })
        };
        let schema_shown = |app: &DbeeApp| match &app.view.dialog {
            Some(Dialog::ImportDatabase(f)) => f.schema.clone(),
            _ => None,
        };
        assert!(import_refused(&mut app, Some(JobId(2)), &refused("dropRule")));
        assert_eq!(schema_shown(&app).as_deref(), Some("stock"), "the second job's form");
        app.view.dialog = None;
        assert!(import_refused(&mut app, Some(JobId(1)), &refused("checkSequence")));
        assert_eq!(schema_shown(&app).as_deref(), Some("sales"), "the first job's form, kept meanwhile");
        assert!(app.view.sent_import.is_empty());
        app.view.dialog = None;
        app.view.sent_import.push((JobId(3), form("sales")));
        let unknown: Result<Json, EngineError> = Err(EngineError::Db { code: "someLaterCode", message: "x".into(), data: json!({}) });
        assert!(!import_refused(&mut app, Some(JobId(3)), &unknown), "a code not known: a notice");
        assert!(!import_refused(&mut app, Some(JobId(3)), &refused("rowsKept")), "the form went with its job");
        assert!(app.view.dialog.is_none() && app.view.sent_import.is_empty());
    }

    /// A close's rerun after STOP names the connection its question was about; one that named
    /// it already, and any other command, are left as they were.
    #[test]
    fn the_rerun_after_stop_closes_the_connection_it_asked_about() {
        let close = |params| Rerun { command: connections::CLOSE, params, origin: Origin::Menu };
        assert_eq!(on_connection(close(json!({})), ConnectionId(4)).params, json!({ "connection": 4 }));
        assert_eq!(on_connection(close(json!({ "connection": 2 })), ConnectionId(4)).params, json!({ "connection": 2 }));
        let tab = Rerun { command: TAB_CLOSE, params: json!({ "tab": 1 }), origin: Origin::Menu };
        assert_eq!(on_connection(tab, ConnectionId(4)).params, json!({ "tab": 1 }));
    }

    fn line_of(app: &DbeeApp) -> Words {
        match &app.view.dialog {
            Some(Dialog::Secret { line, .. }) => line.clone(),
            other => panic!("not a secret dialog: {other:?}"),
        }
    }

    use egui::{Event, Key, Rect, Theme, vec2};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use crate::components::{Edge, both, edges_in, fills_in, sections, showcase, texts};

    /// What a dialog's answer does, as `draw` says it (the params with any secret in them).
    #[derive(Debug, PartialEq)]
    enum Done {
        Cancel,
        Rerun(&'static str, Json),
        ParseUrl(String),
        Delete(String),
        CloseAnswered(Json),
    }

    /// A dialog drawn by `draw` each frame, with its tags and what it answered.
    struct Open {
        dialog: Dialog,
        tags: Tags,
        done: Vec<Done>,
    }

    fn open(theme: Theme, dialog: Dialog) -> Harness<'static, Open> {
        let mut ready = false;
        let mut h = Harness::builder().with_size(vec2(1000.0, 700.0)).build_ui_state(
            move |ui, s: &mut Open| {
                if !ready {
                    showcase::prepare(ui.ctx(), theme);
                    ready = true;
                    ui.ctx().request_repaint();
                    return;
                }
                s.tags.begin_frame();
                let done = match draw(ui.ctx(), &mut s.dialog, &mut s.tags) {
                    Act::None => None,
                    Act::Cancel => Some(Done::Cancel),
                    Act::Rerun(r) => Some(Done::Rerun(r.command, r.params)),
                    Act::ParseUrl(url) => Some(Done::ParseUrl(url)),
                    Act::Delete(id) => Some(Done::Delete(id)),
                    Act::CloseAnswered(params) => Some(Done::CloseAnswered(params)),
                };
                s.done.extend(done);
            },
            Open { dialog, tags: Tags::default(), done: Vec::new() },
        );
        h.run();
        h
    }

    fn rerun() -> Rerun {
        Rerun { command: connections::OPEN, params: json!({ "id": "c1" }), origin: Origin::Menu }
    }

    fn secret(ask: SecretAsk, keep: Keep) -> Dialog {
        let save = matches!(keep, Keep::Yes { checked: true });
        Dialog::Secret {
            ask,
            line: "Enter the password of ann on db.example.".into(),
            value: String::new(),
            keep,
            save,
            focused: false,
            rerun: rerun(),
        }
    }

    fn confirm(what: &str) -> Dialog {
        Dialog::Confirm { text: "Close Query 1? Its query text will be lost.".into(), what: what.into(), rerun: rerun() }
    }

    /// `Quit anyway?` for quitting with Query 1 running and its text.
    fn quit_anyway() -> Dialog {
        Dialog::Confirm {
            text: Words::default().name("Query 1").plain(" is still running. Quitting stops it. The text of 1 query tab will be lost."),
            what: "queryText".into(),
            rerun: Rerun { command: connections::CLOSE, params: json!({ "connection": 1 }), origin: Origin::Quit },
        }
    }

    /// The one question for an export, an open transaction and query text: COMMIT sends the
    /// question's `confirm` and ends the transaction with a commit; ROLLBACK with a rollback; a
    /// question with no transaction sends `confirm` alone.
    #[test]
    fn the_close_question_accepts_every_loss_it_named() {
        use crate::close_prompt::prompt;
        use dbee_engine::cmd::connection::Loss;
        let losses = vec![
            Loss::TransferRunning { job: JobId(7), kind: "export", file: Some("/home/k/orders.csv".into()), schema: None, database: None },
            Loss::OpenTransaction { state: "open", about: "connection", name: "Shop".into(), running: None, why: String::new() },
            Loss::QueryText { tabs: 2 },
        ];
        let close = |confirm: &str, losses: &[Loss]| Dialog::CloseLoses {
            prompt: prompt(losses, crate::close_prompt::Closing::Disconnect).unwrap(),
            confirm: confirm.to_owned(),
            job: None,
            held: None,
            rerun: Rerun { command: connections::CLOSE, params: json!({ "connection": 1 }), origin: Origin::Menu },
        };
        for (button, end) in [("Commit", "commit"), ("Rollback", "rollback")] {
            let mut h = open(Theme::Light, close("5c0e3d2a9b41f7e8", &losses));
            assert_eq!(h.state().dialog.name(), "transactionEnd");
            h.get_by_label(button).click();
            h.run();
            let want = json!({ "connection": 1, "confirm": "5c0e3d2a9b41f7e8", "end": end });
            assert_eq!(h.state().done, [Done::CloseAnswered(want)], "{button}");
        }
        let text = [Loss::QueryText { tabs: 2 }];
        let mut h = open(Theme::Light, close("0d1e2f3a4b5c6d7e", &text));
        assert_eq!(h.state().dialog.name(), "confirm");
        h.get_by_label("Disconnect anyway").click();
        h.run();
        assert_eq!(h.state().done, [Done::CloseAnswered(json!({ "connection": 1, "confirm": "0d1e2f3a4b5c6d7e" }))]);
    }

    /// A close question asked again in place (a rollback that became a commit when its query
    /// ended) takes no press and no Enter while it is held: its answers show off, CANCEL stays on.
    /// Once the hold is over COMMIT answers it.
    #[test]
    fn a_close_question_asked_again_takes_no_answer_while_held() {
        use crate::close_prompt::prompt;
        use dbee_engine::cmd::connection::Loss;
        let losses = [Loss::OpenTransaction { state: "open", about: "connection", name: "Shop".into(), running: None, why: String::new() }];
        let held = Instant::now() + Duration::from_secs(60);
        let dialog = Dialog::CloseLoses {
            prompt: prompt(&losses, crate::close_prompt::Closing::Disconnect).unwrap(),
            confirm: "5c0e3d2a9b41f7e8".to_owned(),
            job: None,
            held: Some(held),
            rerun: Rerun { command: connections::CLOSE, params: json!({ "connection": 1 }), origin: Origin::Menu },
        };
        let mut h = open(Theme::Light, dialog);
        h.run();
        for id in ["dialog-ok", "dialog-rollback"] {
            assert_eq!(entry(&h, id).and_then(|e| e.get("enabled").cloned()), Some(json!(false)), "{id} off while held");
        }
        assert!(entry(&h, "dialog-cancel").is_some_and(|e| e.get("enabled").is_none()), "CANCEL on");
        h.get_by_label("Commit").click();
        h.run();
        h.key_press(Key::Enter);
        h.run();
        assert_eq!(h.state().done, [], "no answer while held");
        if let Dialog::CloseLoses { held, .. } = &mut h.state_mut().dialog {
            *held = Some(Instant::now());
        }
        h.run();
        h.get_by_label("Commit").click();
        h.run();
        let want = json!({ "connection": 1, "confirm": "5c0e3d2a9b41f7e8", "end": "commit" });
        assert_eq!(h.state().done, [Done::CloseAnswered(want)]);
    }

    /// What quitting stops: these queries running, and these tables' Applies.
    fn stops(queries: &[&str], applies: &[&str]) -> Stops {
        let own = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        Stops { queries: own(queries), applies: own(applies) }
    }

    /// Every dialog, by what `ui.inspect` names it.
    fn every() -> Vec<(&'static str, Dialog)> {
        vec![
            ("fillFromUrl", Dialog::fill_from_url(vec![DbKind::Postgres])),
            (
                "hostKey",
                Dialog::HostKey { host: "db.example:22".into(), key_type: "ssh-ed25519".into(), fingerprint: "SHA256:abcdef".into(), rerun: rerun() },
            ),
            ("password", secret(SecretAsk::Password, Keep::Yes { checked: true })),
            (
                "passphrase",
                secret(SecretAsk::Passphrase { key: "/home/ann/.ssh/id_ed25519".into() }, Keep::No("There is no keyring, so dbee asks each time.")),
            ),
            ("sshPassword", secret(SecretAsk::SshPassword, Keep::NotOffered)),
            ("confirm", confirm("closeTab")),
            ("confirm", confirm("applyAfterUnknownOutcome")),
            ("confirm", quit_anyway()),
            ("deleteConnection", Dialog::DeleteConnection { id: "c1".into(), name: "Shop live".into() }),
            ("transactionEnd", end(TransactionState::Open, EndAbout::Tab, false, None)),
            ("transactionEnd", end(TransactionState::Failed, EndAbout::Connection, false, None)),
            ("export", Dialog::Requested { name: "export" }),
        ]
    }

    /// The transaction prompt for closing Query 1 (about the tab) or Shop live (about the
    /// connection), the transaction in `state` on Shop live; `running` when Query 1's run still
    /// goes in it.
    fn end(state: TransactionState, about: EndAbout, running: bool, lost: Option<&str>) -> Dialog {
        let name = match about {
            EndAbout::Tab => "Query 1",
            EndAbout::Connection => "Shop live",
        };
        let ask = EndAsk {
            state,
            about,
            name: name.into(),
            connection: "Shop live".into(),
            lost: lost.map(Into::into),
            running: running.then(|| Running { title: "Query 1".into(), count: 1 }),
            quit: false,
            stops: Stops::default(),
        };
        Dialog::EndTransaction { ask, rerun: Rerun { command: TAB_CLOSE, params: json!({ "tab": 1 }), origin: Origin::Menu } }
    }

    /// The prompt's cases: the dialog, its title, its text by part, and its buttons' words from
    /// the right.
    fn prompts() -> Vec<(Dialog, &'static str, Vec<(&'static str, Text)>, Vec<&'static str>)> {
        use EndAbout::{Connection, Tab};
        use Text::{Body, Data};
        use TransactionState::{Failed, Open, Unknown};
        let three = || vec!["Commit", "Rollback", "Cancel"];
        let two = || vec!["Rollback", "Cancel"];
        vec![
            (
                end(Open, Tab, false, None),
                "Commit the transaction?",
                vec![("Query 1", Data), (" opened a transaction that isn't committed yet.", Body)],
                three(),
            ),
            (
                end(Open, Connection, false, None),
                "Commit the transaction?",
                vec![("Shop live", Data), (" has a transaction that isn't committed yet.", Body)],
                three(),
            ),
            (
                end(Failed, Connection, false, None),
                "Roll back the transaction?",
                vec![("The transaction on ", Body), ("Shop live", Data), (" failed, so it can only be rolled back.", Body)],
                two(),
            ),
            (
                end(Open, Tab, true, None),
                "Roll back the transaction?",
                vec![
                    ("Query 1", Data),
                    (" is still running in the transaction on ", Body),
                    ("Shop live", Data),
                    (". Closing stops it, so the transaction can only be rolled back.", Body),
                ],
                two(),
            ),
            (
                end(Unknown, Connection, false, None),
                "Commit the transaction?",
                vec![("dbee can't tell whether ", Body), ("Shop live", Data), (" still has a transaction open.", Body)],
                three(),
            ),
            // What the close loses besides follows the prompt's own words, after one space.
            (
                end(Open, Tab, false, Some("Its query text will be lost.")),
                "Commit the transaction?",
                vec![("Query 1", Data), (" opened a transaction that isn't committed yet. Its query text will be lost.", Body)],
                three(),
            ),
        ]
    }

    /// The tag `id`'s entry in `ui.inspect`'s list.
    fn entry(h: &Harness<'_, Open>, id: &str) -> Option<Json> {
        h.state().tags.to_json().as_array().and_then(|a| a.iter().find(|e| e["id"] == id).cloned())
    }

    fn rect(h: &Harness<'_, Open>, id: &str) -> Rect {
        h.state().tags.rect(id).unwrap_or_else(|| panic!("`{id}` drawn: {:?}", h.state().tags.ids()))
    }

    /// Types `text` into the focused field, then a frame.
    fn type_in(h: &mut Harness<'_, Open>, text: &str) {
        h.event(Event::Text(text.into()));
        h.run();
    }

    /// The box decides for a saved connection too: unticked, the `savePassword` the form's "Save
    /// passwords" asked for (with a database password typed) is off when the open runs again.
    #[test]
    fn an_unticked_save_box_takes_back_the_forms_save_password() {
        let asked = json!({ "id": "c1", "password": "p", "savePassword": true, "sshPassword": "sp" });
        assert_eq!(kept(asked.clone(), false)["savePassword"], false, "unticked");
        assert_eq!(kept(asked, true)["savePassword"], true, "ticked");
        assert_eq!(kept(json!({ "id": "c1", "sshPassword": "sp" }), true)["savePassword"], true, "ticked, the form asked nothing");
    }

    #[test]
    fn escape_cancels_every_dialog() {
        for (name, dialog) in every() {
            let mut h = open(Theme::Light, dialog);
            assert!(h.state().done.is_empty(), "{name}: open");
            h.key_press(Key::Escape);
            h.run();
            assert_eq!(h.state().done, [Done::Cancel], "{name}: Escape cancels");
        }
    }

    #[test]
    fn a_click_on_the_scrim_does_nothing() {
        // A click on the scrim leaves the dialog open and answers nothing; Escape and
        // Cancel still close it.
        for (name, dialog) in every() {
            let mut h = open(Theme::Light, dialog);
            let ok = rect(&h, "dialog-ok");
            for at in [egui::pos2(20.0, 20.0), egui::pos2(500.0, 690.0), egui::pos2(ok.right() + 60.0, ok.center().y)] {
                h.hover_at(at);
                h.drag_at(at);
                h.drop_at(at);
                h.run();
            }
            assert!(h.state().done.is_empty(), "{name}: the scrim answered nothing: {:?}", h.state().done);
            assert_eq!(rect(&h, "dialog-ok"), ok, "{name}: still open, where it was");
        }
    }

    #[test]
    fn enter_submits_the_field_dialogs() {
        let mut h = open(Theme::Light, Dialog::fill_from_url(vec![DbKind::Postgres]));
        type_in(&mut h, "postgres://ann@db.example/shop");
        h.key_press(Key::Enter);
        h.run();
        assert_eq!(h.state().done, [Done::ParseUrl("postgres://ann@db.example/shop".into())], "Enter in the URL field fills");
        let mut h = open(Theme::Light, secret(SecretAsk::Password, Keep::Yes { checked: true }));
        type_in(&mut h, "pw-4");
        h.key_press(Key::Enter);
        h.run();
        let params = json!({ "id": "c1", "password": "pw-4", "savePassword": true });
        assert_eq!(h.state().done, [Done::Rerun(connections::OPEN, params)], "Enter in the password field connects");
        // Nothing typed: Enter does nothing.
        let mut h = open(Theme::Light, secret(SecretAsk::SshPassword, Keep::NotOffered));
        h.key_press(Key::Enter);
        h.run();
        assert!(h.state().done.is_empty(), "nothing typed, nothing sent");
    }

    #[test]
    fn the_url_error_keeps_its_line_and_takes_the_red_edge() {
        // The reason a URL didn't parse in `small` `danger` under the field, which
        // takes a red edge even while it has focus; with no reason the line's room stays, so the
        // buttons don't move.
        for (theme, t) in both() {
            let mut h = open(theme, Dialog::fill_from_url(vec![DbKind::Postgres]));
            let (url, ok) = (rect(&h, "dialog-url"), rect(&h, "dialog-ok"));
            let shapes = h.output().shapes.clone();
            assert_eq!(
                edges_in(&shapes, url, 0.0),
                [Edge { outer: url, width: 2.0, colour: t.ink, radius: egui::CornerRadius::same(2) }],
                "{theme:?}: focused"
            );
            if let Dialog::FillFromUrl { error, .. } = &mut h.state_mut().dialog {
                *error = Some("Not a database URL".into());
            }
            h.run();
            assert_eq!(h.ctx.memory(|m| m.focused()), Some(egui::Id::new("dialog-url")), "{theme:?}: still focused");
            let shapes = h.output().shapes.clone();
            let red = Edge { outer: url, width: 1.0, colour: t.danger, radius: egui::CornerRadius::same(2) };
            assert_eq!(edges_in(&shapes, url, 0.0), [red], "{theme:?}: the red edge wins over the focus edge");
            let line = rect(&h, "dialog-error");
            assert_eq!(h.state().tags.value("dialog-error"), Some(&json!("Not a database URL")), "{theme:?}");
            let drawn = texts(&shapes).into_iter().find(|(w, _, _)| w == "Not a database URL");
            let (_, at, colour) = drawn.unwrap_or_else(|| panic!("{theme:?}: the reason drawn"));
            assert_eq!(colour, t.danger, "{theme:?}: in danger");
            assert!((at.top() - url.bottom() - 4.0).abs() < 0.5 && line.left() == url.left(), "{theme:?}: under the field: {at:?}");
            assert_eq!((rect(&h, "dialog-url"), rect(&h, "dialog-ok")), (url, ok), "{theme:?}: nothing moved");
        }
    }

    #[test]
    fn fill_from_url_has_no_intro_line() {
        // The dialog is its title, the field and the error line: the field 20 under the
        // title, no words between them and no `dialog-text` (the error names the schemes when a
        // paste is wrong).
        let h = open(Theme::Light, Dialog::fill_from_url(vec![DbKind::Postgres, DbKind::MySql]));
        let mut ids = h.state().tags.ids();
        ids.sort_unstable();
        assert_eq!(ids, ["dialog-cancel", "dialog-ok", "dialog-url"], "no dialog-text");
        let drawn = texts(&h.output().shapes);
        let title = drawn.iter().find(|(w, _, _)| w == "Fill from URL").map(|(_, r, _)| *r).unwrap_or_else(|| panic!("the title: {drawn:?}"));
        let url = rect(&h, "dialog-url");
        assert!((url.top() - title.bottom() - 20.0).abs() < 0.5, "the field 20 under the title: {title:?} {url:?}");
        let between: Vec<&String> =
            drawn.iter().filter(|(_, r, _)| r.top() >= title.bottom() && r.bottom() <= url.top()).map(|(w, _, _)| w).collect();
        assert!(between.is_empty(), "nothing between the title and the field: {between:?}");
        assert!(!drawn.iter().any(|(w, _, _)| w.contains("Paste")), "no intro sentence: {drawn:?}");
    }

    #[test]
    fn a_password_dialog_focuses_its_field_with_the_focus_edge() {
        // Review Focus 3: the field has focus as the dialog opens, given by code, and shows it.
        for (theme, t) in both() {
            let h = open(theme, secret(SecretAsk::Password, Keep::Yes { checked: false }));
            assert_eq!(h.ctx.memory(|m| m.focused()), Some(egui::Id::new("dialog-secret")), "{theme:?}: the field has focus");
            let at = rect(&h, "dialog-secret");
            let ink = Edge { outer: at, width: 2.0, colour: t.ink, radius: egui::CornerRadius::same(2) };
            assert_eq!(edges_in(&h.output().shapes, at, 0.0), [ink], "{theme:?}: and shows it");
        }
    }

    #[test]
    fn tab_reaches_every_part_of_the_secret_dialog() {
        // Review Focus 3: from the field, Tab goes to the checkbox (Space ticks it), Cancel, then
        // Connect, in the order they read.
        let mut h = open(Theme::Light, secret(SecretAsk::Password, Keep::Yes { checked: false }));
        assert_eq!(h.ctx.memory(|m| m.focused()), Some(egui::Id::new("dialog-secret")), "the field has focus");
        type_in(&mut h, "pw");
        for label in ["Save in keyring", "Cancel", "Connect"] {
            h.key_press(Key::Tab);
            h.run();
            assert!(h.get_by_label(label).is_focused(), "Tab reached {label}");
            if label == "Save in keyring" {
                h.key_press(Key::Space);
                h.run();
                assert_eq!(h.state().tags.value("dialog-save"), Some(&json!(true)), "Space ticks it");
            }
        }
        h.key_press(Key::Enter);
        h.run();
        let params = json!({ "id": "c1", "password": "pw", "savePassword": true });
        assert_eq!(h.state().done, [Done::Rerun(connections::OPEN, params)], "Enter on Connect connects");
    }

    #[test]
    fn dialogs_keep_their_tags_and_outcomes() {
        let host_text = "dbee has not connected to db.example:22 before. Its ssh-ed25519 host key has this fingerprint:";
        let rows: Vec<(Dialog, Option<&str>, Vec<&str>, &str, Option<&str>, Done)> = vec![
            (
                Dialog::fill_from_url(vec![DbKind::Postgres]),
                None,
                vec!["dialog-url", "dialog-ok", "dialog-cancel"],
                "Fill",
                Some("postgres://h/db"),
                Done::ParseUrl("postgres://h/db".into()),
            ),
            (
                Dialog::HostKey { host: "db.example:22".into(), key_type: "ssh-ed25519".into(), fingerprint: "SHA256:abcdef".into(), rerun: rerun() },
                Some(host_text),
                vec!["dialog-fingerprint", "dialog-text", "dialog-ok", "dialog-cancel"],
                "Trust and connect",
                None,
                Done::Rerun(connections::OPEN, json!({ "id": "c1", "trustHostKey": "SHA256:abcdef" })),
            ),
            (
                secret(SecretAsk::Password, Keep::Yes { checked: true }),
                Some("Enter the password of ann on db.example."),
                vec!["dialog-secret", "dialog-save", "dialog-text", "dialog-ok", "dialog-cancel"],
                "Connect",
                Some("pw"),
                Done::Rerun(connections::OPEN, json!({ "id": "c1", "password": "pw", "savePassword": true })),
            ),
            (
                secret(SecretAsk::Passphrase { key: "/k".into() }, Keep::No("There is no keyring, so dbee asks each time.")),
                Some("Enter the password of ann on db.example."),
                vec!["dialog-secret", "dialog-save", "dialog-text", "dialog-ok", "dialog-cancel"],
                "Connect",
                Some("pp"),
                Done::Rerun(connections::OPEN, json!({ "id": "c1", "sshPassphrase": "pp" })),
            ),
            (
                secret(SecretAsk::SshPassword, Keep::NotOffered),
                Some("Enter the password of ann on db.example."),
                vec!["dialog-secret", "dialog-text", "dialog-ok", "dialog-cancel"],
                "Connect",
                Some("sp"),
                Done::Rerun(connections::OPEN, json!({ "id": "c1", "sshPassword": "sp" })),
            ),
            (
                confirm("closeTab"),
                Some("Close Query 1? Its query text will be lost."),
                vec!["dialog-text", "dialog-ok", "dialog-cancel"],
                "Close anyway",
                None,
                Done::Rerun(connections::OPEN, json!({ "id": "c1", "force": true })),
            ),
            (
                confirm("applyAfterUnknownOutcome"),
                Some("Close Query 1? Its query text will be lost."),
                vec!["dialog-text", "dialog-ok", "dialog-cancel"],
                "Apply again",
                None,
                Done::Rerun(connections::OPEN, json!({ "id": "c1", "force": true })),
            ),
            (
                quit_anyway(),
                Some("Query 1 is still running. Quitting stops it. The text of 1 query tab will be lost."),
                vec!["dialog-text", "dialog-ok", "dialog-cancel"],
                "Quit anyway",
                None,
                Done::Rerun(connections::CLOSE, json!({ "connection": 1, "force": true })),
            ),
            (
                Dialog::Confirm {
                    text: Words::default().name("Query 1").plain(" is still running. Quitting stops it."),
                    what: QUIT_STOPS.into(),
                    rerun: Rerun { command: connections::CLOSE, params: json!({ "connection": 1 }), origin: Origin::Quit },
                },
                Some("Query 1 is still running. Quitting stops it."),
                vec!["dialog-text", "dialog-ok", "dialog-cancel"],
                "Quit anyway",
                None,
                // Not forced: a transfer started meanwhile is asked about, not stopped unnamed.
                Done::Rerun(connections::CLOSE, json!({ "connection": 1 })),
            ),
            (
                Dialog::DeleteConnection { id: "c1".into(), name: "Shop live".into() },
                Some("Delete “Shop live”? Its saved passwords are deleted with it."),
                vec!["dialog-text", "dialog-ok", "dialog-cancel"],
                "Delete",
                None,
                Done::Delete("c1".into()),
            ),
            (
                Dialog::Requested { name: "export" },
                Some("A command asked for the “export” dialog, which this version of dbee does not have."),
                vec!["dialog-text", "dialog-ok"],
                "Close",
                None,
                Done::Cancel,
            ),
        ];
        for (dialog, text, ids, ok, typed, done) in rows {
            let name = dialog.name();
            let at = format!("{name} {ok}");
            // OK.
            let mut h = open(Theme::Light, dialog);
            let mut drawn: Vec<&str> = h.state().tags.ids();
            drawn.sort_unstable();
            let mut want = ids.clone();
            want.sort_unstable();
            assert_eq!(drawn, want, "{at}: its tags");
            assert_eq!(h.state().tags.value("dialog-text"), text.map(|t| json!(t)).as_ref(), "{at}: dialog-text");
            assert_eq!(h.state().tags.value("dialog-ok"), Some(&json!(ok)), "{at}: dialog-ok");
            if ids.contains(&"dialog-cancel") {
                assert_eq!(h.state().tags.value("dialog-cancel"), Some(&json!("Cancel")), "{at}: dialog-cancel");
                assert!(entry(&h, "dialog-cancel").is_some_and(|e| e.get("enabled").is_none()), "{at}: Cancel is on");
            }
            let on = entry(&h, "dialog-ok").is_some_and(|e| e.get("enabled").is_none());
            assert_eq!(on, typed.is_none(), "{at}: OK is off until something is typed");
            if let Some(typed) = typed {
                type_in(&mut h, typed);
                assert!(entry(&h, "dialog-ok").is_some_and(|e| e.get("enabled").is_none()), "{at}: typed, OK is on");
            }
            h.get_by_label(ok).click();
            h.run();
            assert_eq!(h.state().done.first(), Some(&done), "{at}: what OK does");
        }
        // Cancel, where there is one.
        for (name, dialog) in every() {
            let mut h = open(Theme::Light, dialog);
            if h.state().tags.rect("dialog-cancel").is_none() {
                continue;
            }
            h.get_by_label("Cancel").click();
            h.run();
            assert_eq!(h.state().done, [Done::Cancel], "{name}: Cancel");
        }
    }

    #[test]
    fn close_anyway_apply_again_and_delete_are_danger_buttons() {
        // Close anyway, Apply again, Quit anyway and Delete are `danger` with `on_danger` words;
        // Fill, Trust and connect, Connect and Close are the `ink` main button; Cancel an outline.
        for (theme, t) in both() {
            for (name, dialog) in every() {
                let h = open(theme, dialog);
                let shapes = h.output().shapes.clone();
                let ok = rect(&h, "dialog-ok");
                let label = h.state().tags.value("dialog-ok").and_then(Json::as_str).unwrap_or_default().to_owned();
                let at = format!("{theme:?} {name} {label}");
                let danger = ["Close anyway", "Apply again", "Quit anyway", "Delete"].contains(&label.as_str());
                let enabled = entry(&h, "dialog-ok").is_some_and(|e| e.get("enabled").is_none());
                let (ground, words) = match (danger, enabled) {
                    (true, _) => (t.danger, t.on_danger),
                    (false, true) => (t.ink, t.on_ink),
                    (false, false) => (t.fill, t.text_faint),
                };
                assert_eq!(fills_in(&shapes, ok), [(ok, ground)], "{at}: its ground");
                let caps = label.to_uppercase();
                let drawn = texts(&shapes).into_iter().find(|(w, _, _)| *w == caps).map(|(_, _, c)| c);
                assert_eq!(drawn, Some(words), "{at}: its words");
                if let Some(cancel) = h.state().tags.rect("dialog-cancel") {
                    assert_eq!(fills_in(&shapes, cancel), [], "{at}: Cancel has no ground");
                    let line = Edge { outer: cancel, width: 1.0, colour: t.line_strong, radius: egui::CornerRadius::same(2) };
                    assert_eq!(edges_in(&shapes, cancel, 0.0), [line], "{at}: Cancel's outline");
                }
            }
        }
    }

    #[test]
    fn the_transaction_prompt_has_cancel_rollback_and_commit() {
        // The dialog with three buttons, in light and dark: the title, the
        // text in `body` with the names in `data` as written, then CANCEL, ROLLBACK and COMMIT
        // from the left, 8 apart, COMMIT the main button in `ink` and the others outlined. A
        // failed transaction, or a run still going in it, offers CANCEL and ROLLBACK (main).
        for (theme, t) in both() {
            for (dialog, title, text, labels) in prompts() {
                let whole: String = text.iter().map(|(w, _)| *w).collect();
                let at = format!("{theme:?} `{whole}`");
                let h = open(theme, dialog);
                let shapes = h.output().shapes.clone();
                assert_eq!(h.state().tags.value("dialog-text"), Some(&json!(whole)), "{at}: dialog-text as plain words");
                let want: Vec<_> = text.iter().map(|(w, style)| ((*w).to_owned(), style.font(), t.text)).collect();
                assert_eq!(sections(&shapes, &whole), want, "{at}: the names in data, the rest in body");
                let drawn = texts(&shapes);
                assert!(drawn.iter().any(|(w, _, c)| w == title && *c == t.text), "{at}: the title `{title}`: {drawn:?}");
                assert_eq!(font_of(&shapes, title), Some(Text::Title.font()), "{at}: the title in title");
                let tags = if labels.len() == 3 { vec!["dialog-ok", "dialog-rollback", "dialog-cancel"] } else { vec!["dialog-ok", "dialog-cancel"] };
                let mut ids = h.state().tags.ids();
                ids.sort_unstable();
                let mut want_ids = tags.clone();
                want_ids.push("dialog-text");
                want_ids.sort_unstable();
                assert_eq!(ids, want_ids, "{at}: its tags");
                let mut left_of: Option<f32> = None;
                for (i, (tag, label)) in tags.iter().zip(&labels).enumerate() {
                    let at = format!("{at} {tag}");
                    assert_eq!(h.state().tags.value(tag), Some(&json!(label)), "{at}: its words");
                    let r = rect(&h, tag);
                    if let Some(x) = left_of {
                        assert_eq!(r.right(), x - 8.0, "{at}: 8 left of the button before it: {r:?}");
                    }
                    left_of = Some(r.left());
                    let caps = label.to_uppercase();
                    let words = drawn.iter().find(|(w, on, _)| *w == caps && r.expand(0.5).contains_rect(*on)).map(|(_, _, c)| *c);
                    if i == OK {
                        assert_eq!(fills_in(&shapes, r), [(r, t.ink)], "{at}: the main button, on ink");
                        assert_eq!(words, Some(t.on_ink), "{at}: its words in on_ink");
                    } else {
                        assert_eq!(fills_in(&shapes, r), [], "{at}: no ground");
                        let line = Edge { outer: r, width: 1.0, colour: t.line_strong, radius: egui::CornerRadius::same(2) };
                        assert_eq!(edges_in(&shapes, r, 0.0), [line], "{at}: outlined");
                        assert_eq!(words, Some(t.text), "{at}: its words in text");
                    }
                }
            }
        }
    }

    /// The font `words` were drawn in.
    fn font_of(shapes: &[egui::epaint::ClippedShape], words: &str) -> Option<egui::FontId> {
        crate::components::flat(shapes).into_iter().find_map(|s| match s {
            egui::Shape::Text(t) if t.galley.text() == words => t.galley.job.sections.first().map(|s| s.format.font_id.clone()),
            _ => None,
        })
    }

    #[test]
    fn the_transaction_prompt_runs_the_close_again_with_the_end() {
        // COMMIT and Enter run the close again with `end: "commit"`, ROLLBACK with `"rollback"`;
        // CANCEL and Escape leave everything. Enter on a button the keyboard reached presses that
        // one. With only a rollback offered, its main button rolls back.
        use EndAbout::Tab;
        use Key::{Enter, Escape, Tab as Next};
        use TransactionState::{Failed, Open};
        enum Do {
            Click(&'static str),
            Keys(&'static [Key]),
        }
        let rerun = |end: &str| Done::Rerun(TAB_CLOSE, json!({ "tab": 1, "end": end }));
        let rows = [
            (end(Open, Tab, false, None), Do::Click("Commit"), rerun("commit")),
            (end(Open, Tab, false, None), Do::Keys(&[Enter]), rerun("commit")),
            (end(Open, Tab, false, None), Do::Click("Rollback"), rerun("rollback")),
            (end(Open, Tab, false, None), Do::Keys(&[Next, Next, Enter]), rerun("rollback")),
            (end(Open, Tab, false, None), Do::Click("Cancel"), Done::Cancel),
            (end(Open, Tab, false, None), Do::Keys(&[Escape]), Done::Cancel),
            (end(Failed, Tab, false, None), Do::Click("Rollback"), rerun("rollback")),
            (end(Failed, Tab, false, None), Do::Keys(&[Enter]), rerun("rollback")),
            (end(Open, Tab, true, None), Do::Keys(&[Enter]), rerun("rollback")),
            (end(Open, Tab, true, None), Do::Click("Cancel"), Done::Cancel),
        ];
        for (n, (dialog, act, want)) in rows.into_iter().enumerate() {
            let mut h = open(Theme::Light, dialog);
            match act {
                Do::Click(label) => h.get_by_label(label).click(),
                Do::Keys(keys) => {
                    for key in keys {
                        h.key_press(*key);
                        h.run();
                    }
                }
            }
            h.run();
            assert_eq!(h.state().done, [want], "row {n}");
        }
    }

    #[test]
    fn a_close_that_ends_a_transaction_says_how_it_went() {
        // The toasts: `Committed on <connection>` or `Rolled back on <connection>`, the
        // name in `data`; an error toast with the reason when the end failed; none when no
        // transaction was open any more, or the connection went meanwhile.
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..SessionOptions::default() }).unwrap();
        let mut app = DbeeApp::new(session, None);
        let shown = |app: &mut DbeeApp| app.view.notices.drain(..).map(|n| (n.text, n.kind)).collect::<Vec<_>>();
        let commit = Ending { commit: true, connection: "Shop live".into() };
        let rollback = Ending { commit: false, connection: "Shop live".into() };
        let done = |end: &str, note: Option<&str>| Ok(json!({ "closed": 1, "active": null, "ended": end, "note": note }));
        ended(&mut app, &commit, done("commit", None));
        assert_eq!(shown(&mut app), [(Words::from("Committed on ").name("Shop live"), Kind::Success)]);
        ended(&mut app, &rollback, done("rollback", None));
        assert_eq!(shown(&mut app), [(Words::from("Rolled back on ").name("Shop live"), Kind::Success)]);
        // A lost query connection ended it with the session: rolled back all the same.
        ended(&mut app, &rollback, done("rollback", Some(dbee_engine::cmd::query::ENDED_WITH_SESSION)));
        assert_eq!(shown(&mut app), [(Words::from("Rolled back on ").name("Shop live"), Kind::Success)]);
        // Nothing was open any more, or the connection went: no toast.
        ended(&mut app, &commit, done("commit", Some(NO_TRANSACTION)));
        ended(&mut app, &commit, Ok(json!({ "ignored": true })));
        assert_eq!(shown(&mut app), []);
        // A commit the server turned into a rollback.
        ended(&mut app, &commit, done("commit", Some(FAILED_COMMIT)));
        let failed = "The commit failed: the transaction had failed, so the server rolled it back: nothing was committed.";
        assert_eq!(shown(&mut app), [(Words::from(failed), Kind::Error)]);
        // The end failed: the reason, and nothing closed.
        let server = EngineError::Db { code: "server", message: "insert violates foreign key constraint \"fk\"".into(), data: json!({}) };
        ended(&mut app, &commit, Err(server));
        assert_eq!(shown(&mut app), [(Words::from("The commit failed: insert violates foreign key constraint \"fk\"."), Kind::Error)]);
        ended(&mut app, &rollback, Err(EngineError::Busy("a COMMIT is running".into())));
        assert_eq!(shown(&mut app), [(Words::from("The rollback failed: a COMMIT is running."), Kind::Error)]);
        // The query connection was found lost: what happened and that nothing was committed, not
        // the advice to run again that a run's error gives.
        let lost = EngineError::Db { code: "connectionLost", message: COMMIT_SESSION_LOST.into(), data: json!({}) };
        ended(&mut app, &commit, Err(lost));
        let said = "The commit failed: the query connection was lost, and the server rolled its transaction back: nothing was committed.";
        assert_eq!(shown(&mut app), [(Words::from(said), Kind::Error)]);
    }

    #[test]
    fn the_quit_words_say_what_still_runs_first() {
        // The words for quitting: what still runs and quitting stops comes first, the
        // names in `data`, then the sentence of what is lost. In the transaction prompt the
        // transaction's own sentence comes first, and a run in it says that quitting stops it.
        let said = |s: Stops| s.said_after(Words::default());
        let ran = " is still running. Quitting stops it.";
        let wrote = " is still running. Quitting stops it, and nothing is written.";
        assert_eq!(said(stops(&["Query 1"], &[])), Words::default().name("Query 1").plain(ran));
        assert_eq!(said(stops(&["Query 1", "Query 3"], &[])), Words::from("2 queries are still running. Quitting stops them."));
        assert_eq!(said(stops(&[], &["orders"])), Words::from("The Apply on ").name("orders").plain(wrote));
        assert_eq!(said(stops(&[], &["orders", "items"])), Words::from("2 Applies are still running. Quitting stops them, and nothing is written."));
        assert_eq!(
            said(stops(&["Query 2"], &["orders"])),
            Words::default().name("Query 2").plain(ran).plain(" The Apply on ").name("orders").plain(wrote),
            "the queries, then the Apply"
        );
        assert_eq!(said(Stops::default()), Words::default());
        let quitting = |running: bool, applies: &[&str], lost: Option<&str>| EndAsk {
            state: TransactionState::Open,
            about: EndAbout::Connection,
            name: "Shop live".into(),
            connection: "Shop live".into(),
            lost: lost.map(Into::into),
            running: running.then(|| Running { title: "Query 1".into(), count: 1 }),
            quit: true,
            stops: stops(&[], applies),
        };
        let (title, text) = quitting(true, &[], Some("Its query text will be lost.")).words();
        assert_eq!(title, "Roll back the transaction?");
        let rollback_only = ". Quitting stops it, so the transaction can only be rolled back. Its query text will be lost.";
        assert_eq!(text, Words::default().name("Query 1").plain(" is still running in the transaction on ").name("Shop live").plain(rollback_only));
        let (title, text) = quitting(false, &["orders"], Some("The text of 1 query tab will be lost.")).words();
        assert_eq!(title, "Commit the transaction?");
        let want = Words::default()
            .name("Shop live")
            .plain(" has a transaction that isn't committed yet. The Apply on ")
            .name("orders")
            .plain(wrote)
            .plain(" The text of 1 query tab will be lost.");
        assert_eq!(text, want);
        // `Quit anyway?` as drawn: its title, the text with the name in data, QUIT ANYWAY.
        assert_eq!(confirm_words("queryText", Origin::Quit), ("Quit anyway?", "Quit anyway"));
        assert_eq!(confirm_words("queryText", Origin::Menu), ("Close anyway?", "Close anyway"), "a close keeps its words");
        for (theme, t) in both() {
            let h = open(theme, quit_anyway());
            let shapes = h.output().shapes.clone();
            let whole = "Query 1 is still running. Quitting stops it. The text of 1 query tab will be lost.";
            assert_eq!(h.state().tags.value("dialog-text"), Some(&json!(whole)), "{theme:?}");
            let want = vec![
                ("Query 1".to_owned(), Text::Data.font(), t.text),
                (" is still running. Quitting stops it. The text of 1 query tab will be lost.".to_owned(), Text::Body.font(), t.text),
            ];
            assert_eq!(sections(&shapes, whole), want, "{theme:?}: the name in data, the rest in body");
            assert_eq!(font_of(&shapes, "Quit anyway?"), Some(Text::Title.font()), "{theme:?}: the title");
            assert_eq!(h.state().tags.value("dialog-ok"), Some(&json!("Quit anyway")), "{theme:?}");
        }
    }

    #[test]
    fn names_in_dialogs_are_mono_as_written() {
        // The names, hosts and paths dbee puts in a dialog's text are
        // drawn in `data` as written, the rest in `body`, all in `text`; `dialog-text` still says
        // it all as plain words.
        use Text::{Body, Data};
        let rows = || -> Vec<(Dialog, Vec<(&str, Text)>)> {
            vec![
                (
                    Dialog::DeleteConnection { id: "c1".into(), name: "Shop Live".into() },
                    vec![("Delete “", Body), ("Shop Live", Data), ("”? Its saved passwords are deleted with it.", Body)],
                ),
                (
                    Dialog::HostKey {
                        host: "Db.Example:22".into(),
                        key_type: "ssh-ed25519".into(),
                        fingerprint: "SHA256:abcdef".into(),
                        rerun: rerun(),
                    },
                    vec![
                        ("dbee has not connected to ", Body),
                        ("Db.Example:22", Data),
                        (" before. Its ", Body),
                        ("ssh-ed25519", Data),
                        (" host key has this fingerprint:", Body),
                    ],
                ),
                (
                    Dialog::Secret {
                        ask: SecretAsk::Password,
                        line: Words::default().plain("Enter the password of ").name("Ann").plain(" on ").name("pg14.internal").plain("."),
                        value: String::new(),
                        keep: Keep::NotOffered,
                        save: false,
                        focused: false,
                        rerun: rerun(),
                    },
                    vec![("Enter the password of ", Body), ("Ann", Data), (" on ", Body), ("pg14.internal", Data), (".", Body)],
                ),
                (
                    Dialog::Requested { name: "export" },
                    vec![("A command asked for the “", Body), ("export", Data), ("” dialog, which this version of dbee does not have.", Body)],
                ),
            ]
        };
        for (theme, t) in both() {
            for (dialog, want) in rows() {
                let at = format!("{theme:?} {}", dialog.name());
                let h = open(theme, dialog);
                let whole: String = want.iter().map(|(w, _)| *w).collect();
                assert_eq!(h.state().tags.value("dialog-text"), Some(&json!(whole)), "{at}: dialog-text as plain words");
                let want: Vec<_> = want.into_iter().map(|(w, style)| (w.to_owned(), style.font(), t.text)).collect();
                assert_eq!(sections(&h.output().shapes, &whole), want, "{at}: the names in data, the rest in body");
            }
        }
    }

    #[test]
    fn a_secret_dialog_names_the_connection_its_command_names_by_id() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions {
            config_dir: Some(home.home.join("config")),
            secrets: Some(Arc::new(MemoryStore::default())),
            ..SessionOptions::default()
        })
        .unwrap();
        let mut app = DbeeApp::new(session, None);
        let saved = app.run("connection.save", json!({ "config": { "host": "db.example", "user": "ann", "database": "shop" } })).unwrap();
        let Outcome::Done(saved) = saved else { panic!("connection.save ran as a job") };
        let id = saved["id"].as_str().unwrap().to_string();
        let needs = |need: Need| EngineError::Needs { need, message: "asked".into() };
        let rerun = |params: Json| Rerun { command: connections::OPEN, params, origin: Origin::Menu };
        assert!(ask(&mut app, &needs(Need::Password), rerun(json!({ "id": id }))));
        let named = Words::default().plain("Enter the password of ").name("ann").plain(" on ").name("db.example").plain(".");
        assert_eq!(line_of(&app), named, "the user and the host marked as names");
        assert_eq!(line_of(&app).to_string(), "Enter the password of ann on db.example.");
        // A key's path is a name too.
        assert!(ask(&mut app, &needs(Need::Passphrase { key: "/keys/Id_Ed25519".into() }), rerun(json!({ "id": id }))));
        let key = Words::default().plain("The key ").name("/keys/Id_Ed25519").plain(" is protected by a passphrase.");
        assert_eq!(line_of(&app), key, "the key's path marked as a name");
        // An id nothing has, or a connection without a tunnel: no blanks, plain wording.
        assert!(ask(&mut app, &needs(Need::Password), rerun(json!({ "id": "nope" }))));
        assert_eq!(line_of(&app).to_string(), "Enter the database password.");
        assert!(ask(&mut app, &needs(Need::SshPassword), rerun(json!({ "id": id }))));
        assert_eq!(line_of(&app).to_string(), "Enter the SSH password.");
    }
}
