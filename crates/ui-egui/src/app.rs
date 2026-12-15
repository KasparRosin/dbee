//! The app shell: [`DbeeApp`] runs one window's frames over a [`Session`].
//!
//! The first frame only applies the theme and the fonts, and draws nothing: egui loads fonts at
//! the start of the next frame, and the screens name them. Before every frame
//! ([`DbeeApp::feed_input`]) the mode chosen is set and the synthetic input fed in. Every later
//! frame runs in this order ([`DbeeApp::ui`]):
//! 1. `session.pump()`: the results of finished jobs are applied; a page whose opener ended in
//!    failure says so in a notice ([`DbeeApp::open_page`]);
//! 2. the control replies that waited (for a job, idleness, input or a picture) are answered;
//! 3. the control requests that arrived are handled ([`crate::control`]); then the window's
//!    close request, which starts a quit when something would be lost or left unfinished
//!    ([`DbeeApp::close_requested`]); then the file the
//!    command line named ([`DbeeApp::with_file`]), in the first frame that draws, or else the
//!    first file dropped on the window opens (`connection.openFile`; a file of no type dbee opens shows the
//!    refusal as a notice; while a connection is open, it closes first, through its questions,
//!    as a quick search switch does). A drop while a dialog shows or a connect runs is let go, not kept;
//! 4. the open cell editor takes its keys and commits on a press outside it, or Enter over a
//!    selection opens one ([`crate::editors`]); then the keyboard shortcuts run
//!    ([`crate::shortcuts`]; the value panel's copy first), before any widget sees the keys (not
//!    while a dialog or the quick search is open: the quick search handles its own keys);
//! 5. a quit closes the next connection, or the window ([`DbeeApp::quit_pending`]); a connection
//!    chosen in the quick search connects once the one open has closed
//!    ([`connections::switch_pending`]); the screen is drawn, tagging its widgets
//!    ([`crate::automation`]), then the quick search over it while it is open
//!    ([`crate::quick_search`]), then the dialog, if any ([`crate::dialogs`]); then the cell
//!    editor's key acts, on the text it has now;
//! 6. the session's UI requests (dialogs, notices) are taken, to show from the next frame.
//!
//! While a job runs the window repaints every 100 ms, so waits time out and progress shows even
//! without input. The UI is thin: screens read `session.state()` and act through
//! [`DbeeApp::run`]. A command the user started (a shortcut, a button, a dialog) goes through
//! [`DbeeApp::start`], which gives a new query tab the tree's selected schema and hands its
//! outcome back to where it came from ([`Origin`]), at once
//! or when its job ends: a `needs…` error opens a dialog that runs it again with the answer; a
//! close that the transaction prompt ran again with `end` says how it went in a toast
//! ([`dialogs::ended`]), and a check for updates what it found (the automatic check and a control
//! channel's check say nothing in the window); other errors show as a notice (a command that
//! cannot run now gives its reason alone, as a sentence: [`notice_text`]), or under the
//! connection form's buttons; the database error of a page load's job or an Apply's shows only in
//! the table tab's card, and a query run's error that the engine recorded on its tab only in the
//! query tab's card ([`crate::query_tab`]). Logs name command ids and error codes only.
//!
//! The connection screen is [`crate::connections`]; the workspace (menu bar, tree, tabs, status
//! bar, quick search) is [`crate::workspace`].

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use dbee_engine::cmd::connection::{OPEN, OPEN_FILE, RECONNECT};
use dbee_engine::{CommandInfo, ConnectionId, EngineError, JobId, Json, Outcome, Screen, Session, TabId, UpdateState, Which};
use serde_json::json;

use crate::automation::Tags;
use crate::browser::{self, Browser, LateFailure};
use crate::components::toast::{self, Act, Kind, Toast};
use crate::components::update::UpdateLook;
use crate::connections::{self, ConnScreen};
use crate::control::{self, ControlRequest, Deferred, Input};
use crate::dialogs::{self, Dialog, Ending, Rerun};
use crate::quick_search::{self, QuickSearch};
use crate::quiet::Watch;
use crate::theme::{self, Words};
use crate::workspace::Workspace;
use crate::{editors, shortcuts, ui_commands, workspace};

/// The Apply command, whose job errors the table tab's card shows.
const APPLY: &str = "edit.apply";

/// The command that opens a query tab.
const NEW_QUERY: &str = "tab.newQuery";

/// The jobs that connect: while one runs, a dropped file is let go.
const CONNECTING: [&str; 2] = [OPEN, RECONNECT];

/// How often a busy session repaints.
const BUSY_REPAINT: Duration = Duration::from_millis(100);

/// How long a plain notice shows, in seconds.
const NOTICE_SECS: f64 = 4.0;
/// How long a notice with an action shows, in seconds: time to read it and reach the action.
const NOTICE_ACTION_SECS: f64 = 8.0;
/// Most toasts on screen at once; another notice waits until one goes.
const MAX_TOASTS: usize = 3;
/// The tags of the toasts on screen, of their closes, their actions, their warning lines and
/// their DETAILS, the oldest first.
const TOAST_TAGS: [[&str; 5]; MAX_TOASTS] = [
    ["notice", "notice-close", "notice-action", "notice-warnings", "notice-details"],
    ["notice-2", "notice-close-2", "notice-action-2", "notice-warnings-2", "notice-details-2"],
    ["notice-3", "notice-close-3", "notice-action-3", "notice-warnings-3", "notice-details-3"],
];

/// Most control requests handled in one frame; the rest wait for the next.
const REQUESTS_PER_FRAME: usize = 64;

/// How long a quit waits, once it has closed every connection, for the work those closes stopped
/// to end, so the servers get the cancel requests before the window goes.
const QUIT_WAIT: Duration = Duration::from_secs(3);

/// What a notice says for `e`, as a sentence. A command that cannot run now (`Disabled`), is busy
/// or got bad params gives its reason alone: `No staged changes.`, not "`edit.apply` cannot run
/// now: no staged changes". Every other error reads as its own text. [`EngineError`]'s `Display`,
/// which names the command, stays for the control channel and the logs.
pub(crate) fn notice_text(e: &EngineError) -> String {
    sentence(&reason(e))
}

/// Why `e` failed, in the words a notice uses ([`notice_text`]), not yet made a sentence.
pub(crate) fn reason(e: &EngineError) -> String {
    match e {
        EngineError::Disabled { why: text, .. } | EngineError::BadParams { msg: text, .. } | EngineError::Busy(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `text` trimmed, its first letter upper-cased, ending in a full stop (unless it ends in one
/// already, or in `?`, `!` or `…`).
pub(crate) fn sentence(text: &str) -> String {
    let text = text.trim();
    let mut chars = text.chars();
    let Some(first) = chars.next() else { return String::new() };
    let mut out: String = first.to_uppercase().chain(chars).collect();
    if !out.ends_with(['.', '?', '!', '…']) {
        out.push('.');
    }
    out
}

/// What the notice says when a theme choice couldn't be saved: the file, and what to do.
fn not_saved(e: &dbee_config::SaveError) -> Words {
    match e {
        dbee_config::SaveError::Newer(file) => {
            Words::from("The theme is set for now, but a newer dbee wrote ").name(file.display().to_string()).plain(", so it isn't changed.")
        }
        dbee_config::SaveError::Io(file, why) => {
            // The system's words, without their number: "Permission denied (os error 13)".
            let why = why.to_string();
            let why = why.split(" (os error").next().unwrap_or_default().trim_end_matches('.');
            let folder = file.parent().unwrap_or(file);
            Words::from("The theme is set for now, but it couldn't be saved in ")
                .name(file.display().to_string())
                .plain(format!(" ({why}): check that you can write to "))
                .name(folder.display().to_string())
                .plain(".")
        }
    }
}

/// The command the update button runs.
const UPDATE: &str = "app.update";
/// The command whose job an update check is.
pub(crate) const CHECK_FOR_UPDATES: &str = "app.checkForUpdates";
/// The running version as the connection screen's version bar names it.
pub(crate) const VERSION_WORDS: &str = concat!("dbee ", env!("CARGO_PKG_VERSION"));
/// The running version, the number alone, as About's Check for Updates shows it.
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");
/// How soon after the press before it a press on what opens a page is let go: a key held down
/// presses its button many times a second, and each press would start an opener.
const OPEN_AGAIN_SECS: f64 = 2.0;
/// A page that did not open: its address, why, and when its opener's waiting thread said so.
type NotOpened = (String, String, Instant);

/// The window over one session.
pub struct DbeeApp {
    pub(crate) session: Session,
    control: Option<Receiver<ControlRequest>>,
    pub(crate) tags: Tags,
    pub(crate) view: View,
    pub(crate) input: Input,
    pub(crate) deferred: Vec<Deferred>,
    /// The last screenshot token handed out.
    pub(crate) shots: u64,
    /// The one folder `ui.screenshot` writes in ([`DbeeApp::with_screenshot_dir`]).
    pub(crate) screenshot_dir: Option<PathBuf>,
    /// `app.quit` was answered when this many frames were drawn: close the window at a later
    /// frame, from this instant on.
    pub(crate) quit: Option<(u64, std::time::Instant)>,
    /// The window's close request is being answered ([`DbeeApp::quit_pending`]).
    quitting: Option<Quitting>,
    /// The window closes itself ([`DbeeApp::close_window`]): the close request that brings goes
    /// through.
    closing: bool,
    frames: u64,
    /// Jobs started by the user's own actions ([`DbeeApp::start`]), whose outcome goes back to
    /// where they came from.
    ui_jobs: Vec<UiJob>,
    /// Texts the app copied this frame, for egui at its end.
    clipboard: Vec<String>,
    /// With [`Clipboard::Memory`], the last text copied (`Some(None)` before any copy).
    memory: Option<Option<String>>,
    themed: bool,
    /// The theme choice and the folder that keeps it ([`DbeeApp::with_settings_dir`]).
    pub(crate) theme_choice: dbee_config::ThemeChoice,
    settings_dir: Option<PathBuf>,
    /// What the desktop said at startup ([`DbeeApp::with_desktop_mode`]), and, once the first frame
    /// has settled it, the mode `System` means.
    desktop_mode: Option<egui::Theme>,
    pub(crate) system_mode: Option<egui::Theme>,
    /// Keyboard events held back for the next frame: those after a cell editor's key in the same
    /// frame ([`crate::editors::before_frame`]).
    pub(crate) carry: Vec<egui::Event>,
    /// The file to open in the first frame that draws ([`DbeeApp::with_file`]).
    file: Option<PathBuf>,
    /// The last page the window was asked to open in the browser ([`DbeeApp::open_page`]).
    opened_url: Option<String>,
    /// The last file the window was asked to show in its folder (`ui.showInFolder`).
    pub(crate) opened_folder: Option<PathBuf>,
    /// What opens a page ([`DbeeApp::with_browser`]); with none, no page is opened.
    browser: Option<Browser>,
    /// When what opens a page was last pressed, on egui's clock ([`OPEN_AGAIN_SECS`]).
    pressed_at: Option<f64>,
    /// The pages whose opener ended in failure after it had started, each with why and when
    /// that was told, from the threads that waited for them to the next frame.
    not_opened: (Sender<NotOpened>, Receiver<NotOpened>),
}

/// Where copied text goes ([`DbeeApp::with_clipboard`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Clipboard {
    /// The system clipboard, through egui (`Context::copy_text`) at the end of the frame.
    #[default]
    System,
    /// The app only (`DBEE_CLIPBOARD=memory`, which `cargo xtask run-isolated` sets): at the end of
    /// each frame every copy and cut egui was asked for, the grid's and the text fields' alike, is
    /// taken out of its output and the last one kept, so none reaches the system clipboard.
    /// `document.inspect` shows the start of the last as `clipboard`, and its length.
    Memory,
}

/// Where a command the user started came from, so its outcome goes back there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// A shortcut or a menu: errors show as notices.
    Menu,
    /// A table tab's page load (filters, paging, sort, refresh): as [`Origin::Menu`], except that
    /// a database error of the load's job shows only in the tab's own card (`TableTab::error`).
    /// An error before any job started (a lost connection found at once) still shows as a notice.
    Page,
    /// The connection form while it showed this generation ([`ConnScreen::generation`]):
    /// results and errors show under its buttons.
    Form(u64),
    /// The connection form's SSH login line (`connection.sshKey`).
    KeyLine,
    /// A quit's close of a connection ([`DbeeApp::quit_pending`]): as [`Origin::Menu`], with its
    /// questions worded for quitting.
    Quit,
}

/// A quit under way: the connections it still closes, in the order they opened, and the one it
/// asked about last; once none is left, until when it waits for the work the closes stopped.
#[derive(Debug)]
struct Quitting {
    left: VecDeque<ConnectionId>,
    asked: Option<ConnectionId>,
    until: Option<Instant>,
}

/// A job [`DbeeApp::start`] started, with the params it ran with (for running it again after a
/// dialog), and what it ends when it is a close that ends a transaction. The params can hold
/// secrets: `Debug` leaves them out.
struct UiJob {
    job: JobId,
    command: &'static str,
    params: Json,
    origin: Origin,
    ending: Option<Ending>,
}

impl std::fmt::Debug for UiJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiJob").field("job", &self.job).field("command", &self.command).field("origin", &self.origin).finish_non_exhaustive()
    }
}

/// What only the window keeps.
#[derive(Debug)]
pub(crate) struct View {
    /// Each import page's own state ([`crate::import_tab`]).
    pub imports: std::collections::HashMap<dbee_engine::TabId, crate::import_tab::Page>,
    /// The value panel shows ([`crate::value_panel`]).
    pub value_panel: bool,
    /// The value panel wraps its text (WRAP, `ui.toggleValueWrap`); off, it scrolls sideways.
    pub value_wrap: bool,
    /// The value panel's value, its rows and the selection in it.
    pub panel: crate::value_panel::PanelState,
    /// The workspace's tree, tabs and editors.
    pub work: Workspace,
    /// The quick search ([`crate::quick_search`]).
    pub quick: QuickSearch,
    /// The widget to give the keyboard back to in the next frame, once the quick search has
    /// closed, while the window still shows what the search opened over.
    pub quick_refocus: Option<(egui::Id, (Screen, Option<String>))>,
    /// The dialog on screen ([`crate::dialogs`]).
    pub dialog: Option<Dialog>,
    /// Whether nothing but the notices would take Escape as the last frame ended: no dialog, no
    /// open list or menu, no field being typed in.
    pub escape_free: bool,
    /// The notice one of whose controls had the keyboard as the last frame ended.
    pub keys_on_notice: Option<Words>,
    /// Notices, oldest first; the newest [`MAX_TOASTS`] show ([`DbeeApp::post`]).
    pub notices: VecDeque<Notice>,
    /// How many notices that stay until closed went unread past [`MAX_KEPT`], since the last time
    /// none waited.
    pub notices_dropped: usize,
    /// The window's file picker and the answer it gave this frame ([`crate::picker`]).
    pub pick: crate::picker::Pickers,
    /// The connection screen's form, lists and jobs.
    pub conn: ConnScreen,
    /// When the window first saw each job it shows waiting for, for both screens: nothing shows a
    /// job waits before it has run 300 ms ([`crate::quiet`]).
    pub quiet: crate::quiet::Quiet,
    /// The query editor's cursor, a byte offset into the active query tab's text, for
    /// Ctrl+Shift+Enter (run the statement under the cursor).
    pub query_cursor: Option<usize>,
    /// The query editor's share of a query tab's height: the split between it and the results,
    /// the same for every query tab, for the window's run ([`crate::query_tab`]).
    pub query_split: f32,
    /// Why Export Database…'s search for the tool could not run, while its dialog shows.
    pub tool_search_failed: Option<String>,
    /// Export Database…'s form while the export it started runs: a `toolMissing` or
    /// `toolRefused` its job ends with keeps it for its notice's REOPEN ([`crate::dialogs::reopen_after`]).
    pub sent_database: Option<(JobId, Box<crate::database_dialogs::DatabaseForm>)>,
    /// That form, with what the job said, until Export Database… opens again (on the form's
    /// connection it shows this form) or another export starts.
    pub told_database: Option<Box<crate::database_dialogs::DatabaseForm>>,
    /// Each running query export's job and the result it was started from, as the tab showed
    /// it then: EXPORT ROWS SHOWN offers those rows only.
    pub exported_from: Vec<(JobId, Option<Shown>)>,
}

impl View {
    /// The window's own state; `has_store` says whether the session keeps secrets.
    fn new(has_store: bool) -> View {
        View {
            value_panel: true,
            value_wrap: true,
            panel: crate::value_panel::PanelState::default(),
            work: Workspace::default(),
            quick: QuickSearch::default(),
            quick_refocus: None,
            dialog: None,
            escape_free: false,
            keys_on_notice: None,
            tool_search_failed: None,
            sent_database: None,
            told_database: None,
            exported_from: Vec::new(),
            imports: std::collections::HashMap::new(),
            notices: VecDeque::new(),
            notices_dropped: 0,
            pick: crate::picker::Pickers::default(),
            conn: ConnScreen::new(has_store),
            quiet: crate::quiet::Quiet::default(),
            query_cursor: None,
            query_split: crate::query_tab::DEFAULT_SPLIT,
        }
    }
}

/// Most notices kept: past it the oldest timed one is dropped; one that stays until closed is
/// not, up to [`MAX_KEPT`].
const MAX_NOTICES: usize = 8;

/// Most notices kept at all: past it the oldest one that stays until closed goes too, and the line
/// over the toasts counts it ([`View::notices_dropped`]), so none goes unsaid.
const MAX_KEPT: usize = 32;

/// A notice: what it says (its names marked), whether it reports a result or a failure, its
/// action, and how long it stays: [`NOTICE_SECS`], [`NOTICE_ACTION_SECS`] with an action, or
/// until its close is clicked ([`Notice::stays`]). Its clock (`until`, on egui's clock) starts
/// when it first shows and stands still while the pointer is on it (`held`: the seconds it had
/// left then).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Notice {
    pub text: Words,
    pub kind: Kind,
    pub action: Option<NoticeAction>,
    /// The connection its action acts on, when the command names none (OPEN after an import
    /// into a new database acts on the open connection): the action goes once another is open.
    pub on: Option<ConnectionId>,
    /// The result its action exports the rows of: the action goes once the tab shows another.
    pub of: Option<Shown>,
    pub warnings: Vec<NoticeWarning>,
    pub details: Option<NoticeAction>,
    pub stays: bool,
    pub until: Option<f64>,
    pub held: Option<f64>,
}

/// OPEN after an import into a new PostgreSQL database or SQLite file: the connection the import ran on
/// and `connection.openDatabase`'s params for it (the file by its path). `kind` gives an open connection's type.
pub(crate) fn open_after(
    command: &str,
    params: &Json,
    result: &Result<Json, EngineError>,
    kind: impl Fn(ConnectionId) -> Option<dbee_config::DbKind>,
) -> Option<(ConnectionId, Json)> {
    if command != "database.import" {
        return None;
    }
    let connection = ConnectionId(params.get("connection")?.as_u64()?);
    // A new PostgreSQL database by its name; a new SQLite file by its path.
    let made = match kind(connection)? {
        dbee_config::DbKind::Postgres => "database",
        dbee_config::DbKind::Sqlite => "file",
        _ => return None,
    };
    let made = result.as_ref().ok()?.get(made)?.as_str()?;
    Some((connection, json!({ "connection": connection.0, "database": made })))
}

/// The `schema.refresh` params after a database import into a new MySQL or MariaDB database:
/// there a new database is one more in the tree of the connection the import ran on, which the
/// tree shows once it has read the server again. `None` for another engine or a failure.
pub(crate) fn refresh_after(
    command: &str,
    params: &Json,
    result: &Result<Json, EngineError>,
    kind: impl Fn(ConnectionId) -> Option<dbee_config::DbKind>,
) -> Option<Json> {
    if command != "database.import" {
        return None;
    }
    let connection = ConnectionId(params.get("connection")?.as_u64()?);
    if !matches!(kind(connection)?, dbee_config::DbKind::MySql | dbee_config::DbKind::MariaDb) {
        return None;
    }
    result.as_ref().ok()?.get("database")?.as_str()?;
    Some(json!({ "connection": connection.0 }))
}

/// A warning's line (and any engine word with an `object`): `message` with each part in
/// backticks marked as a name and its backticks dropped, as the engine marks names; an `object`
/// the message holds bare is marked too.
pub(crate) fn warning_words(object: Option<&str>, message: &str) -> Words {
    let parts: Vec<&str> = message.split('`').collect();
    // An even count of backticks: every other part is a name.
    if parts.len() > 1 && parts.len() % 2 == 1 {
        return parts.iter().enumerate().fold(Words::default(), |w, (i, part)| if i % 2 == 1 { w.name(*part) } else { w.plain(*part) });
    }
    match object.filter(|o| !o.is_empty()).and_then(|o| message.find(o).map(|at| (at, o))) {
        Some((at, o)) => {
            let (before, after) = (message.get(..at).unwrap_or_default(), message.get(at + o.len()..).unwrap_or_default());
            Words::from(before).name(o).plain(after)
        }
        None => Words::from(message),
    }
}

/// A warning on a notice: its code (what `notice-warnings` reports) and its line.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NoticeWarning {
    pub code: String,
    pub words: Words,
}

/// A query tab's result as it was shown: the tab, the result's place, and the tab's run that made
/// it, as the engine numbers runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Shown {
    tab: TabId,
    place: usize,
    run: u64,
}

impl Shown {
    /// The result a query export's `params` name (`tab`, `result`), as the tab shows it now.
    pub(crate) fn of(state: &dbee_engine::State, params: &Json) -> Option<Shown> {
        let tab = TabId(params.get("tab")?.as_u64()?);
        let place = usize::try_from(params.get("result")?.as_u64()?).ok()?;
        let Some(dbee_engine::Tab::Query(q)) = state.tab(tab) else { return None };
        Some(Shown { tab, place, run: q.results.get(place)?.run })
    }

    /// The tab still shows this run's result at its place.
    pub(crate) fn still(&self, state: &dbee_engine::State) -> bool {
        let Some(dbee_engine::Tab::Query(q)) = state.tab(self.tab) else { return false };
        q.results.get(self.place).is_some_and(|o| o.run == self.run)
    }
}

/// A notice's action: its label (drawn in capitals) and the command a click runs, as the user's,
/// once: a UI-only command or the engine's.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NoticeAction {
    pub label: String,
    pub command: &'static str,
    pub params: Json,
}

impl Notice {
    /// A notice of `kind` saying `text`, with no action, for [`NOTICE_SECS`].
    pub(crate) fn new(kind: Kind, text: impl Into<Words>) -> Notice {
        Notice {
            text: text.into(),
            kind,
            action: None,
            on: None,
            of: None,
            warnings: Vec::new(),
            details: None,
            stays: false,
            until: None,
            held: None,
        }
    }

    /// With one more warning (a result's `{code, object?, message}`): `message` as a line under
    /// the text, `object` in it marked as a name.
    pub(crate) fn warning(mut self, code: impl Into<String>, object: Option<&str>, message: &str) -> Notice {
        self.warnings.push(NoticeWarning { code: code.into(), words: warning_words(object, message) });
        self
    }

    /// The same outcome as `other`: the same words with the same action and DETAILS.
    pub(crate) fn same_outcome(&self, other: &Notice) -> bool {
        self.text == other.text && self.action == other.action && self.details == other.details
    }

    /// What DETAILS after `and N more` warnings runs: `command` with `params`.
    pub(crate) fn details(mut self, command: &'static str, params: Json) -> Notice {
        self.details = Some(NoticeAction { label: "Details".into(), command, params });
        self
    }

    /// With an action: `label`, which runs `command` with `params`. It then shows for
    /// [`NOTICE_ACTION_SECS`].
    pub(crate) fn action(mut self, label: impl Into<String>, command: &'static str, params: Json) -> Notice {
        self.action = Some(NoticeAction { label: label.into(), command, params });
        self
    }

    /// Its action acts on `connection`: it goes when that connection is no longer the open one.
    pub(crate) fn on(mut self, connection: ConnectionId) -> Notice {
        self.on = Some(connection);
        self
    }

    /// Stays until its close (or its action) is clicked: a failure that needs reading.
    pub(crate) fn stays(mut self) -> Notice {
        self.stays = true;
        self
    }

    /// How long it shows once it shows, in seconds; `None` until it is closed (a warning is
    /// something to read).
    fn secs(&self) -> Option<f64> {
        match (self.stays || !self.warnings.is_empty(), &self.action) {
            (true, _) => None,
            (false, Some(_)) => Some(NOTICE_ACTION_SECS),
            (false, None) => Some(NOTICE_SECS),
        }
    }
}

impl std::fmt::Debug for DbeeApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbeeApp").field("session", &self.session).field("frames", &self.frames).finish_non_exhaustive()
    }
}

impl DbeeApp {
    /// The app over `session`; `control` brings the control channel's requests
    /// ([`crate::control_server::listen`]).
    pub fn new(session: Session, control: Option<Receiver<ControlRequest>>) -> DbeeApp {
        let has_store = !session.inspect()["secretStore"].is_null();
        DbeeApp {
            session,
            control,
            tags: Tags::default(),
            view: View::new(has_store),
            input: Input::default(),
            deferred: Vec::new(),
            shots: 0,
            screenshot_dir: None,
            quit: None,
            quitting: None,
            closing: false,
            frames: 0,
            ui_jobs: Vec::new(),
            clipboard: Vec::new(),
            memory: None,
            themed: false,
            theme_choice: dbee_config::ThemeChoice::System,
            settings_dir: None,
            desktop_mode: None,
            system_mode: None,
            carry: Vec::new(),
            file: None,
            opened_url: None,
            opened_folder: None,
            browser: None,
            pressed_at: None,
            not_opened: channel(),
        }
    }

    /// This app opening the database file at `path` once the window is up
    /// (`connection.openFile`): the file the command line names.
    pub fn with_file(mut self, path: PathBuf) -> DbeeApp {
        self.file = Some(path);
        self
    }

    /// This app with copied text going to `clipboard` (the system clipboard by default).
    pub fn with_clipboard(mut self, clipboard: Clipboard) -> DbeeApp {
        self.memory = (clipboard == Clipboard::Memory).then_some(None);
        self
    }

    /// This app with `browser` opening the pages it opens (the real app: [`crate::browser::system`]).
    /// Without one no page is opened, which is what tests and other windows want.
    pub fn with_browser(mut self, browser: Browser) -> DbeeApp {
        self.browser = Some(browser);
        self
    }

    /// This app with `ui.screenshot` writing its files in `dir`; without one, it only sends the
    /// picture back.
    pub fn with_screenshot_dir(mut self, dir: Option<PathBuf>) -> DbeeApp {
        self.screenshot_dir = dir;
        self
    }

    /// This app keeping the theme choice in `dir` (`settings.json`), and starting with the one
    /// kept there; without a folder it keeps nothing.
    pub fn with_settings_dir(mut self, dir: Option<PathBuf>) -> DbeeApp {
        self.theme_choice = dbee_config::load_theme(dir.as_deref());
        self.settings_dir = dir;
        self
    }

    /// This app taking `mode` as the desktop's, for `System`; without one, egui's own reading.
    pub fn with_desktop_mode(mut self, mode: Option<egui::Theme>) -> DbeeApp {
        self.desktop_mode = mode;
        self
    }

    /// The mode the window draws in now.
    pub(crate) fn mode(&self) -> egui::Theme {
        theme::mode_for(self.theme_choice, self.system_mode)
    }

    /// Takes `choice` and keeps it; the next frame draws it. A choice that cannot be kept still
    /// applies, and a notice says so.
    pub(crate) fn choose_theme(&mut self, choice: dbee_config::ThemeChoice) {
        self.theme_choice = choice;
        if let Err(e) = dbee_config::save_theme(self.settings_dir.as_deref(), choice) {
            self.notice_again(Kind::Error, not_saved(&e));
        }
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Marks the theme as set, for a test whose context has it already.
    #[cfg(test)]
    pub(crate) fn themed_for_test(&mut self) {
        self.themed = true;
    }

    /// Frames drawn so far.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn tags(&self) -> &Tags {
        &self.tags
    }

    /// What the update button says now, from the session's update state; `None` with no newer
    /// release, when there is no button.
    pub(crate) fn update_look(&self) -> Option<UpdateLook> {
        Some(match &self.session.state().update {
            UpdateState::None => return None,
            UpdateState::Available(offer) => match &offer.action {
                dbee_update::Action::Install { .. } => UpdateLook::Update { from: offer.from.to_string(), to: offer.to.to_string() },
                dbee_update::Action::OpenPage { .. } => UpdateLook::Download { to: offer.to.to_string() },
            },
            UpdateState::Updating(_) => UpdateLook::Updating { percent: self.session.update_percent() },
            UpdateState::Ready(_) => UpdateLook::Restart,
            UpdateState::Failed { reason, .. } => UpdateLook::Failed { reason: reason.clone() },
        })
    }

    /// What a check started from the menu says of its `answer`: that the release it names
    /// (`latest`) is available, or that this copy (`current`) is up to date. The update button the
    /// answer left only picks the clause after the colon: what the button does with the release,
    /// none while it shows an install. Whole sentences of their own, not through [`sentence`],
    /// which would write `Dbee`.
    fn checked_words(&self, answer: &Json) -> String {
        let version = |key: &str| answer[key].as_str().unwrap_or_default().to_owned();
        if answer["available"] != true {
            return format!("dbee {} is up to date.", version("current"));
        }
        let does = match self.update_look() {
            Some(UpdateLook::Update { .. }) => ": UPDATE installs it",
            Some(UpdateLook::Download { .. }) => ": DOWNLOAD opens its page",
            _ => "",
        };
        format!("dbee {} is available{does}.", version("latest"))
    }

    /// A click on the update button or its RETRY: runs `app.update`, and opens the release's page
    /// when that is what the offer does. An install shows its progress and its end in the button,
    /// so only a refusal becomes a notice. A restart is not built yet: `RESTART TO UPDATE` does
    /// nothing more.
    pub(crate) fn update_clicked(&mut self, ctx: &egui::Context) {
        match self.run(UPDATE, json!({})) {
            Ok(Outcome::Done(answer)) => {
                if answer["action"] == "openPage"
                    && let Some(url) = answer["url"].as_str()
                {
                    self.open_page(ctx, url);
                }
            }
            Ok(Outcome::Started(_)) => {}
            Err(e) => self.notice(Kind::Error, notice_text(&e)),
        }
    }

    /// Opens `url` in the browser ([`crate::browser`]): a plain HTTPS page only
    /// ([`browser::plain_page`]; any other address is refused in a notice that does not repeat
    /// it). With [`Clipboard::Memory`] (isolated runs and tests) nothing leaves the app, and the
    /// URL is only kept, as [`DbeeApp::opened_url`]; so it is in an app without a browser. A
    /// press within [`OPEN_AGAIN_SECS`] of the press before it is let go. A page that does not
    /// open says so, at once or when its opener ends ([`DbeeApp::page_not_opened`]).
    pub(crate) fn open_page(&mut self, ctx: &egui::Context, url: &str) {
        if !browser::plain_page(url) {
            self.notice(Kind::Error, "The page did not open: its address is not one dbee hands to a browser.");
            return;
        }
        self.opened_url = Some(url.to_owned());
        if self.memory.is_some() {
            return;
        }
        let Some(browser) = &self.browser else { return };
        let now = ctx.input(|i| i.time);
        // Every press counts, also one let go: a key held down opens one page, not one every
        // two seconds.
        if self.pressed_at.replace(now).is_some_and(|before| (now - before).abs() < OPEN_AGAIN_SECS) {
            return;
        }
        let (later, page, ctx) = (self.not_opened.0.clone(), url.to_owned(), ctx.clone());
        let failed: LateFailure = Box::new(move |why| {
            let _ = later.send((page, why, Instant::now()));
            ctx.request_repaint();
        });
        if let Err(why) = browser(url, failed) {
            self.page_not_opened(url, &why);
        }
    }

    /// Says that the page at `url` did not open and why, and leaves its address on the
    /// clipboard: a notice's text cannot be copied.
    fn page_not_opened(&mut self, url: &str, why: &str) {
        self.copy_text(url.to_owned());
        let said = Words::from(format!("The browser did not open: {why}. The page's address is on the clipboard: ")).name(url).plain(".");
        self.notice_again(Kind::Error, said);
    }

    /// The last page the window was asked to open in the browser, opened or not.
    pub fn opened_url(&self) -> Option<&str> {
        self.opened_url.as_deref()
    }

    /// Shows the file at `path` in its folder (OPEN FOLDER, `ui.showInFolder`): kept as
    /// [`DbeeApp::opened_folder`], and, as [`DbeeApp::open_page`] does, handed to what opens pages
    /// ([`browser::FOLDER`]) only with the system clipboard (not in an isolated run). Its late
    /// failure is only logged.
    pub(crate) fn show_in_folder(&mut self, path: &Path) -> Result<(), String> {
        self.opened_folder = Some(path.to_path_buf());
        let Some(browser) = self.browser.as_ref().filter(|_| self.memory.is_none()) else { return Ok(()) };
        let Some(path) = path.to_str() else { return Err("its name is not text dbee can hand on".into()) };
        browser(&format!("{}{path}", browser::FOLDER), Box::new(|why| log::warn!("showing a file in its folder: {why}")))
    }

    /// The last file the window was asked to show in its folder (OPEN FOLDER), shown or not.
    pub fn opened_folder(&self) -> Option<&Path> {
        self.opened_folder.as_deref()
    }

    /// Runs command `id`: a UI-only command ([`crate::ui_commands`]) or the engine's.
    pub fn run(&mut self, id: &str, params: Json) -> Result<Outcome, EngineError> {
        match ui_commands::find(id) {
            Some(c) => ui_commands::run(self, c, params),
            None => self.session.execute(id, params),
        }
    }

    /// Every command, the engine's then the UI-only ones, with whether it can run now.
    pub fn commands(&self) -> Vec<CommandInfo> {
        let mut list = self.session.commands();
        let ui = ui_commands::infos(self, &list);
        list.extend(ui);
        list
    }

    /// Before the frame about to run: sets the mode chosen since the last frame, so this frame draws
    /// wholly in it (egui makes a frame's widgets' style when the frame starts), then feeds the
    /// synthetic input of `ui.click`, `ui.key` and `ui.text` (one batch per frame) into its raw
    /// input, after the keyboard events held back from the last frame (they came first). eframe
    /// calls it through `raw_input_hook`; a test harness calls it before each frame.
    pub fn feed_input(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if self.themed && ctx.theme() != self.mode() {
            ctx.set_theme(self.mode());
        }
        if !self.carry.is_empty() {
            raw.events.splice(0..0, self.carry.drain(..));
        }
        self.input.feed(raw, self.frames, &self.tags);
    }

    /// Puts `text` on the clipboard at the end of this frame (with [`Clipboard::Memory`], in the
    /// app's own).
    pub(crate) fn copy_text(&mut self, text: String) {
        self.clipboard.push(text);
    }

    /// With [`Clipboard::Memory`], the last text copied (`Some(None)` before any copy); `None`
    /// with the system clipboard.
    pub(crate) fn kept_clipboard(&self) -> Option<Option<&str>> {
        self.memory.as_ref().map(Option::as_deref)
    }

    /// The end of the frame: the app's copies go to egui, and with [`Clipboard::Memory`] every
    /// copy egui was asked for this frame (a text field's too) is taken back out, the last kept.
    fn hand_over_copies(&mut self, ctx: &egui::Context) {
        for text in self.clipboard.drain(..) {
            ctx.copy_text(text);
        }
        let Some(kept) = &mut self.memory else { return };
        let mut last = None;
        ctx.output_mut(|o| {
            o.commands.retain_mut(|c| match c {
                egui::OutputCommand::CopyText(text) => {
                    last = Some(std::mem::take(text));
                    false
                }
                egui::OutputCommand::CopyImage(_) => false,
                egui::OutputCommand::OpenUrl(_) => true,
            });
        });
        if let Some(text) = last {
            *kept = Some(text);
        }
    }

    /// Shows `text` as a notice of `kind` (a result or a failure) for a few seconds.
    pub(crate) fn notice(&mut self, kind: Kind, text: impl Into<Words>) {
        self.post(Notice::new(kind, text));
    }

    /// Shows `notice` (with its action and its hold), unless the same text is waiting or showing
    /// already (a button clicked twice): once is enough. The newest [`MAX_TOASTS`] notices show,
    /// so a new one never waits behind older ones and the toast on screen names the latest
    /// outcome: a timed notice it pushes out of view is dropped (it would have said something
    /// already past), and one that stays until closed (a failure, warnings) waits and shows again
    /// once there is room.
    pub(crate) fn post(&mut self, notice: Notice) {
        if self.view.notices.iter().any(|n| n.same_outcome(&notice)) {
            return;
        }
        // Full: the oldest timed notice gives way; one that stays until closed never does (a
        // failure nobody has read yet), so with only those the queue grows and they wait.
        if self.view.notices.len() >= MAX_NOTICES
            && let Some(at) = self.view.notices.iter().position(|n| n.secs().is_some())
        {
            self.view.notices.remove(at);
        }
        self.view.notices.push_back(notice);
        let hidden = self.view.notices.len().saturating_sub(MAX_TOASTS);
        let mut at = 0;
        self.view.notices.retain(|n| {
            at += 1;
            at > hidden || n.secs().is_none()
        });
        // Past the most kept, the oldest goes and is counted: the line above the toasts says so.
        while self.view.notices.len() > MAX_KEPT {
            self.view.notices.pop_front();
            self.view.notices_dropped = self.view.notices_dropped.saturating_add(1);
        }
    }

    /// Shows `notice`, a finished job's outcome: the same outcome waiting or showing (the same
    /// text with the same action and DETAILS) goes, and this one shows as the newest, its time
    /// from now. The same words for another folder or with other DETAILS are another outcome.
    pub(crate) fn post_afresh(&mut self, notice: Notice) {
        self.view.notices.retain(|n| !n.same_outcome(&notice));
        self.post(notice);
    }

    /// [`DbeeApp::notice`], except that the same text waiting or showing already starts its time
    /// again: a second copy of as many rows says so again.
    pub(crate) fn notice_again(&mut self, kind: Kind, text: impl Into<Words>) {
        let text = text.into();
        match self.view.notices.iter_mut().find(|n| n.text == text) {
            Some(n) => n.until = None,
            None => self.notice(kind, text),
        }
    }

    /// Opens the database file at `path` as the user asked: dropped on the window, or named on the
    /// command line. A refusal (a file of no type dbee opens, one that is not there) is a notice.
    pub(crate) fn open_file(&mut self, path: &Path) {
        self.start(OPEN_FILE, json!({ "path": path.to_string_lossy() }), Origin::Menu);
    }

    /// A database file dropped on the window: while a connection is open, through the questions
    /// of `connection.close` first, as a switch in the quick search is ([`connections::switch_to`]),
    /// unless the file would be refused anyway (that refusal is the notice, and nothing closes).
    fn dropped_file(&mut self, path: &Path) {
        if self.session.state().connection(Which::Active).is_none() {
            self.open_file(path);
            return;
        }
        match dbee_engine::cmd::connection::file_config(&self.session, path) {
            Ok(_) => connections::switch_to(self, connections::SwitchTo::File(path.to_path_buf())),
            Err(e) => self.notice(Kind::Error, notice_text(&e)),
        }
    }

    /// Runs command `id` for a shortcut; `query.run` with `current` gets the editor's cursor,
    /// within the active query tab's text.
    pub(crate) fn run_shortcut(&mut self, id: &'static str, mut params: Json) {
        if id == "query.run"
            && params.get("current") == Some(&Json::Bool(true))
            && let Some(cursor) = self.view.query_cursor
            && let Some(dbee_engine::Tab::Query(q)) = self.session.state().active_tab()
            && let Some(p) = params.as_object_mut()
        {
            let mut at = cursor.min(q.text.len());
            while !q.text.is_char_boundary(at) {
                at = at.saturating_sub(1);
            }
            p.entry("cursor").or_insert(Json::from(at));
        }
        self.run_from_ui(id, params);
    }

    /// `params` of a command the user started, with what the tree has selected where the command
    /// takes it, while the catalog holds it, unless `params` name one: a new query tab (from a
    /// shortcut, the menu or `+` alike) opens on the selected schema, or the selected table's (the
    /// engine uses it where the dialect has `USE`); Import as New Table… imports into it and Export
    /// Tables… exports from it; and on
    /// MySQL and MariaDB, where schemas are databases, Export Database… and Import Database… act
    /// on it (else the engine takes the connection's).
    fn with_selection(&self, command: &str, mut params: Json) -> Json {
        let Some(c) = self.session.state().connection(Which::Active) else { return params };
        let databases = matches!(c.config.kind, dbee_config::DbKind::MySql | dbee_config::DbKind::MariaDb);
        let key = match command {
            NEW_QUERY | "schema.importNewTable" | "schema.exportTables" => "schema",
            "database.export" | "database.import" if databases => "database",
            _ => return params,
        };
        if let Some(schema) = self.view.work.tree.selected_schema(&c.catalog)
            && let Some(p) = params.as_object_mut()
        {
            p.entry(key).or_insert_with(|| Json::from(schema));
        }
        params
    }

    /// Whether the tree has a schema selected, or a table of one, in the active connection's
    /// catalog ([`DbeeApp::with_selection`] gives it to the commands that take one).
    pub(crate) fn schema_selected(&self) -> bool {
        self.session.state().connection(Which::Active).is_some_and(|c| self.view.work.tree.selected_schema(&c.catalog).is_some())
    }

    /// Runs command `id` because the user asked (a shortcut, a menu): a `needs…` error opens a
    /// dialog, other errors show as a notice, a job's too once it ends; a command that cannot run
    /// now says why in a notice (buttons that show the reason themselves are disabled instead).
    pub(crate) fn run_from_ui(&mut self, id: &'static str, params: Json) {
        self.start(id, params, Origin::Menu);
    }

    /// Runs `command` because the user asked, and hands its outcome to `origin`: now, or when
    /// its job ends (then the job is returned).
    pub(crate) fn start(&mut self, command: &'static str, params: Json, origin: Origin) -> Option<JobId> {
        let params = self.with_selection(command, params);
        let ending = dialogs::ending(self, command, &params);
        // The params are kept to run the command again after a dialog.
        match self.run(command, params.clone()) {
            Ok(Outcome::Started(job)) => {
                self.bind_export(job, command, &params);
                self.ui_jobs.push(UiJob { job, command, params, origin, ending });
                if let Origin::Form(_) = origin {
                    connections::started(self, job, command);
                }
                Some(job)
            }
            Ok(Outcome::Done(v)) => {
                self.answer(command, params, origin, None, ending, Ok(v));
                None
            }
            Err(e) => {
                self.answer(command, params, origin, None, ending, Err(e));
                None
            }
        }
    }

    /// The export dialog of a query result, from `query.export`'s dialog data: the result named as
    /// its result tab's title reads, TABLE NAME from the query tab's title, and the rows the server
    /// sent when the result is cut.
    fn query_export_form(&self, data: &Json) -> crate::export_dialog::ExportForm {
        let state = self.session.state();
        let tab = TabId(data["tab"].as_u64().unwrap_or(0));
        let statement = data["statement"].as_str().unwrap_or_default();
        let title = crate::query_tab::result_title(state.dialect(Which::Tab(tab)), statement);
        let seen = data["rowsSeen"].as_u64();
        // The run that made the result the dialog is about, as the engine numbers it.
        let place = data["result"].as_u64().and_then(|r| usize::try_from(r).ok());
        let run = match (state.tab(tab), place) {
            (Some(dbee_engine::Tab::Query(q)), Some(place)) => q.results.get(place).map(|o| o.run),
            _ => None,
        };
        crate::export_dialog::ExportForm::query(data, &title, seen, run).within(self.allowed_dirs())
    }

    /// Export Database…'s form for `database.export`'s dialog data: the connection's engine,
    /// name and database (SQLite: the file's stem).
    fn database_form(&self, data: &Json) -> crate::database_dialogs::DatabaseForm {
        let c = self.connection_of(data);
        let kind = c.map(|c| c.config.kind);
        let name = c.map(|c| c.config.display_name()).unwrap_or_default();
        let server = c.map(|c| dbee_engine::state::server_text(&c.info)).unwrap_or_default();
        crate::database_dialogs::DatabaseForm::new(data, kind, (&name, &server), &self.database_name(data), self.allowed_dirs())
    }

    fn import_form(&self, data: &Json) -> crate::database_import::ImportForm {
        let c = self.connection_of(data);
        let kind = c.map(|c| c.config.kind);
        let name = c.map(|c| c.config.display_name()).unwrap_or_default();
        let server = c.map(|c| dbee_engine::state::server_text(&c.info)).unwrap_or_default();
        let file = c.and_then(|c| c.config.file.clone());
        // On MySQL and MariaDB a connection may have no database open: the dialog then names none.
        let none_open = c
            .is_some_and(|c| matches!(c.config.kind, dbee_config::DbKind::MySql | dbee_config::DbKind::MariaDb) && c.config.database.is_empty())
            && data["database"].as_str().is_none_or(str::is_empty);
        let database = if none_open { String::new() } else { self.database_name(data) };
        crate::database_import::ImportForm::new(data, kind, (&name, &server), &database, file.as_deref(), self.allowed_dirs())
    }

    /// The open connection `params` name by `connection`, else the active one.
    fn connection_of(&self, params: &Json) -> Option<&dbee_engine::state::Connected> {
        let (state, id) = (self.session.state(), params["connection"].as_u64().map(dbee_engine::ConnectionId));
        id.and_then(|id| state.connection(Which::Id(id))).or_else(|| state.connection(Which::Active))
    }

    /// The database a transfer's `params` act on, by name: the param, else the connection's
    /// (SQLite: its file's stem).
    pub(crate) fn database_name(&self, params: &Json) -> String {
        if let Some(d) = params["database"].as_str().filter(|d| !d.is_empty()) {
            return d.to_owned();
        }
        let Some(c) = self.connection_of(params) else { return String::new() };
        match (&c.config.file, c.config.database.is_empty()) {
            (Some(file), _) if c.config.kind.uses_file() => file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            (_, false) => c.config.database.clone(),
            _ => c.config.display_name(),
        }
    }

    /// The folders an isolated run may write in, for a dialog that looks at paths.
    pub(crate) fn allowed_dirs(&self) -> Option<Vec<PathBuf>> {
        self.session.allowed_dirs().map(<[PathBuf]>::to_vec)
    }

    /// Runs `command` as [`DbeeApp::start`] does from a menu, except that an error it answers at
    /// once comes back instead of being shown: the dialog that ran it says it. The job it started,
    /// if it started one.
    pub(crate) fn start_or_refused(&mut self, command: &'static str, params: Json) -> Result<Option<JobId>, EngineError> {
        match self.run(command, params.clone()) {
            Ok(Outcome::Started(job)) => {
                self.bind_export(job, command, &params);
                self.ui_jobs.push(UiJob { job, command, params, origin: Origin::Menu, ending: None });
                Ok(Some(job))
            }
            Ok(Outcome::Done(v)) => {
                self.answer(command, params, Origin::Menu, None, None, Ok(v));
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// A query export that started as `job` keeps the result its `params` name, as the tab shows
    /// it now: EXPORT ROWS SHOWN on its failure offers those rows, never a later run's.
    fn bind_export(&mut self, job: JobId, command: &str, params: &Json) {
        if command == "query.export" {
            let shown = Shown::of(self.session.state(), params);
            self.view.exported_from.push((job, shown));
        }
    }

    /// The outcome of a command [`DbeeApp::start`] ran: a toast for a close that ends a
    /// transaction ([`dialogs::ended`]); any other goes back where it came from.
    fn answer(
        &mut self,
        command: &'static str,
        params: Json,
        origin: Origin,
        job: Option<JobId>,
        ending: Option<Ending>,
        result: Result<Json, EngineError>,
    ) {
        match ending {
            Some(ending) => {
                if let Err(e) = &result {
                    log::debug!("command {command} from the UI: {}", e.code());
                }
                self.quit_goes_on(command, origin, &result);
                dialogs::ended(self, &ending, result);
            }
            None => self.outcome(command, params, origin, job, result),
        }
    }

    /// A quit's close whose transfer outlived the engine's wait leaves its connection open: the
    /// user answered the quit's question, so the quit goes on as if it had closed, and the window
    /// closes once the others have. Whether it did.
    fn quit_goes_on(&mut self, command: &str, origin: Origin, result: &Result<Json, EngineError>) -> bool {
        let still = matches!(result, Err(e) if e.code() == dialogs::STILL_STOPPING);
        let goes_on = command == connections::CLOSE && origin == Origin::Quit && still;
        if let Some(quitting) = self.quitting.as_mut().filter(|_| goes_on) {
            quitting.asked = None;
        }
        goes_on
    }

    /// The outcome of a command [`DbeeApp::start`] ran (`job` when it ran as one).
    fn outcome(&mut self, command: &'static str, params: Json, origin: Origin, job: Option<JobId>, result: Result<Json, EngineError>) {
        let from = job.and_then(|j| self.view.exported_from.iter().position(|(k, _)| *k == j)).map(|i| self.view.exported_from.swap_remove(i).1);
        if let Err(e) = &result {
            log::debug!("command {command} from the UI: {}", e.code());
        }
        // The import dialog reads the file it names, and again once its CHANGE or SEARCH AGAIN
        // has kept or forgotten the pick.
        if command == "database.inspectFile" {
            dialogs::inspected(self, &params, job, &result);
            return;
        }
        if command == "database.setTool" && dialogs::import_tool_set(self, job, &result) {
            return;
        }
        // A database export that found no tool, or was refused one, keeps its form for REOPEN.
        let reopen = if command == "database.export" { dialogs::reopen_after(self, &params, job, &result) } else { None };
        // The pick its dialog's CHANGE or SEARCH AGAIN kept or forgot: the dialog searches again.
        if command == "database.setTool" && dialogs::tool_set(self, job, &result) {
            return;
        }
        // A read of another file the import page refused says why under its FILE.
        if command == "import.preview"
            && let Err(e) = &result
            && crate::import_tab::preview_refused(self, &params, e)
        {
            return;
        }
        // An import the import page ran ends on its page, as does one refused at once because its
        // file is no longer the one previewed.
        let file_changed = matches!(&result, Err(e) if e.code() == "fileChanged");
        if matches!(command, "table.import" | "schema.importNewTable")
            && (job.is_some() || file_changed)
            && crate::import_tab::ended(self, &params, &result)
        {
            return;
        }
        // A transfer's job that ended says how in its own notice.
        if job.is_some()
            && let Some(notice) = crate::transfers::ended(
                command,
                &params,
                &result,
                &self.database_name(&params),
                crate::transfers::last_for(self.session.state().last_transfer.as_ref(), job),
            )
        {
            if let Some(mut notice) = notice {
                // A new PostgreSQL database or SQLite file opens in this window: the connection the
                // import ran on, its database changed; OPEN goes once another connection is the open one.
                let kind = |c: ConnectionId| self.session.state().connection(Which::Id(c)).map(|c| c.config.kind);
                if let Some((on, open)) = open_after(command, &params, &result, kind) {
                    notice = notice.action("Open", "connection.openDatabase", open).on(on);
                }
                if let Some((on, reopen)) = reopen.filter(|_| notice.action.is_none()) {
                    notice = notice.action("Reopen", "database.export", reopen).on(on);
                }
                let refresh = refresh_after(command, &params, &result, kind);
                // EXPORT ROWS SHOWN exports the result the export started from, while the tab
                // still shows it, and goes with it; none when the tab shows another by now.
                if command == "query.export" && notice.action.as_ref().is_some_and(|a| a.params["rows"] == "shown") {
                    match from.flatten().filter(|of| of.still(self.session.state())) {
                        Some(of) => notice.of = Some(of),
                        None => notice.action = None,
                    }
                }
                self.post_afresh(notice);
                if let Some(params) = refresh {
                    let _ = self.start("schema.refresh", params, Origin::Menu);
                }
            }
            return;
        }
        if self.quit_goes_on(command, origin, &result) {
            return;
        }
        // A check started from the menu says what it found; its failure is an error as any other.
        if command == CHECK_FOR_UPDATES
            && let Ok(answer) = &result
        {
            if answer["checked"] == true {
                let words = self.checked_words(answer);
                self.notice_again(Kind::Success, words);
            }
            return;
        }
        match origin {
            Origin::KeyLine => connections::key_line_done(self, job, result),
            Origin::Form(generation) => connections::form_done(self, command, params, generation, job, result),
            Origin::Menu | Origin::Page | Origin::Quit => {
                // The card above the grid shows a page load's job error (`TableTab::error`), and
                // an Apply's however it was started (`Edits::failed`).
                let carded = origin == Origin::Page || command == APPLY;
                let in_card =
                    (carded && job.is_some() && matches!(result, Err(EngineError::Db { .. }))) || crate::query_tab::in_card(command, &result);
                if let Err(e) = result
                    && !dialogs::ask(self, &e, Rerun { command, params, origin })
                    && !in_card
                {
                    self.notice(Kind::Error, notice_text(&e));
                }
            }
        }
    }

    /// Closes the window. The close request that brings goes through without asking.
    pub(crate) fn close_window(&mut self, ctx: &egui::Context) {
        self.closing = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// The desktop asks the window to close (its close button, Alt+F4, logging out). With nothing
    /// to lose or leave unfinished ([`dialogs::quit_asks`]) it closes at once. Else the close waits
    /// and a quit starts ([`DbeeApp::quit_pending`]); a dialog that was showing goes unanswered,
    /// and a switch waiting for its close is dropped. Asked again during the quit, the close waits
    /// again.
    fn close_requested(&mut self, ctx: &egui::Context) {
        if self.closing || self.quit.is_some() || !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        if self.quitting.is_none() && !dialogs::quit_asks(self.session.state()) {
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        ctx.request_repaint();
        if self.quitting.is_none() {
            let left = self.session.state().connections.iter().map(|c| c.id).collect();
            self.quitting = Some(Quitting { left, asked: None, until: None });
            self.view.dialog = None;
            self.view.conn.switch = None;
        }
    }

    /// Each frame of a quit, once no dialog shows and no close is ending a transaction: the
    /// connection asked about last still open (CANCEL, an end that failed, not a transfer still
    /// stopping: [`DbeeApp::quit_goes_on`]) stops the quit, and the window stays. Else the next connection closes with its questions ([`dialogs::quit_close`]).
    /// With none left the window closes, once the work the closes stopped has ended, or after
    /// [`QUIT_WAIT`].
    fn quit_pending(&mut self, ctx: &egui::Context) {
        // A quit goes on only in a frame, and the window draws one only on input or when asked.
        if self.quitting.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let waiting = self.view.dialog.is_some() || self.session.running(connections::CLOSE) || self.session.running(dialogs::TAB_CLOSE);
        let state = self.session.state();
        let Some(quitting) = self.quitting.as_mut().filter(|_| !waiting) else { return };
        if quitting.asked.take().is_some_and(|id| state.connection(Which::Id(id)).is_some()) {
            self.quitting = None;
            return;
        }
        while let Some(id) = quitting.left.pop_front() {
            if state.connection(Which::Id(id)).is_some() {
                quitting.asked = Some(id);
                dialogs::quit_close(self, id);
                // A close with nothing to ask is done already: the next frame goes on.
                ctx.request_repaint();
                return;
            }
        }
        let now = Instant::now();
        let until = *quitting.until.get_or_insert(now.checked_add(QUIT_WAIT).unwrap_or(now));
        if self.session.busy() && now < until {
            return;
        }
        self.quitting = None;
        self.close_window(ctx);
    }

    /// One frame (see the module docs). Usable from a test harness: call [`DbeeApp::feed_input`]
    /// before it, as eframe does.
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if !self.themed {
            // The fonts load at the start of the next frame, and the screens name them: draw
            // nothing until then.
            theme::apply(&ctx);
            self.system_mode = self.desktop_mode.or_else(|| ctx.system_theme());
            ctx.set_theme(self.mode());
            self.themed = true;
            ctx.request_repaint();
            return;
        }
        // 1. Job results, and the pages whose opener ended in failure.
        let finished = self.session.pump();
        while let Ok((url, why, told)) = self.not_opened.1.try_recv() {
            // A frame that comes long after (the window was minimized) lets it go: the notice
            // would put the address over a clipboard that has moved on.
            if told.elapsed() <= browser::TOLD_WITHIN {
                self.page_not_opened(&url, &why);
            }
        }
        // 2. Waiting replies.
        let unclaimed = control::answer_deferred(self, &ctx, finished);
        for (job, result) in unclaimed {
            if let Some(i) = self.ui_jobs.iter().position(|j| j.job == job) {
                let UiJob { job, command, params, origin, ending } = self.ui_jobs.swap_remove(i);
                self.answer(command, params, origin, Some(job), ending, result);
            }
        }
        // 3. Control requests.
        if let Some(rx) = self.control.take() {
            for _ in 0..REQUESTS_PER_FRAME {
                let Ok(req) = rx.try_recv() else { break };
                control::handle(self, &ctx, req);
            }
            self.control = Some(rx);
        }
        self.close_requested(&ctx);
        let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        let busy = self.view.dialog.is_some() || CONNECTING.iter().any(|c| self.session.running(c));
        if let Some(path) = self.file.take() {
            self.open_file(&path);
        } else if let Some(path) = dropped.filter(|_| !busy) {
            self.dropped_file(&path);
        }
        // 4. The cell editor, then shortcuts, unless a dialog or the quick search is open.
        editors::before_frame(self, &ctx);
        if self.view.dialog.is_none() && !self.view.quick.open {
            shortcuts::handle(self, &ctx);
        }
        // 5. Forget the jobs that no longer run, so the next starts its own 300 ms; draw, then the
        // cell editor's key.
        self.forget_ended_jobs();
        crate::picker::poll(&mut self.view.pick, &mut self.view.conn, &ctx);
        self.tags.begin_frame();
        self.draw(ui);
        crate::picker::tag(&self.view.pick, &mut self.tags);
        editors::after_draw(self, &ctx);
        // 6. Dialogs and notices for the next frame.
        let requests = self.session.take_ui_requests();
        if !requests.is_empty() {
            ctx.request_repaint();
        }
        for r in requests {
            match r {
                dbee_engine::UiRequest::Dialog { name: "export", data } => {
                    // The engine names the tab whose rows it exports (its filters and sort apply);
                    // without one, the whole table (from the tree).
                    let on_tab = data.get("tab").is_some_and(|t| !t.is_null());
                    let form = crate::export_dialog::ExportForm::new(&data, on_tab).within(self.allowed_dirs());
                    self.view.dialog = Some(Dialog::Export(Box::new(form)));
                }
                dbee_engine::UiRequest::Dialog { name: "exportDatabase", data } => {
                    // The answer to DATABASE's pick goes into the dialog that asked.
                    if let Some(Dialog::ExportDatabase(open)) = self.view.dialog.as_mut()
                        && open.answered(&data)
                    {
                        continue;
                    }
                    // The form a late `toolMissing` or `toolRefused` kept comes back as it was.
                    let own = |f: &crate::database_dialogs::DatabaseForm| data["database"].as_str().is_none_or(|d| d == f.database());
                    let kept = self.view.told_database.take().filter(|f| f.connection() == &data["connection"] && own(f));
                    let form = kept.unwrap_or_else(|| Box::new(self.database_form(&data)));
                    self.view.tool_search_failed = None;
                    self.view.dialog = Some(Dialog::ExportDatabase(form));
                }
                dbee_engine::UiRequest::Dialog { name: "importDatabase", data } => {
                    let form = self.import_form(&data);
                    self.view.dialog = Some(Dialog::ImportDatabase(Box::new(form)));
                }
                dbee_engine::UiRequest::Dialog { name: "exportTables", data } => {
                    let form = crate::export_dialog::ExportForm::tables(&data).within(self.allowed_dirs());
                    self.view.dialog = Some(Dialog::Export(Box::new(form)));
                }
                dbee_engine::UiRequest::Dialog { name: "queryExport", data } => {
                    let form = self.query_export_form(&data);
                    self.view.dialog = Some(Dialog::Export(Box::new(form)));
                }
                dbee_engine::UiRequest::Dialog { name, .. } => self.view.dialog = Some(Dialog::Requested { name }),
                // What the engine says this way went wrong or needs care (a secret not kept, a
                // file not written, a connection's warning).
                dbee_engine::UiRequest::Notice(text) => self.notice(Kind::Error, text),
            }
        }
        self.hand_over_copies(&ctx);
        if self.session.busy() {
            ctx.request_repaint_after(BUSY_REPAINT);
        }
        // The automatic update check starts in a frame's pump: wake up for it. While a check
        // runs, its job's end wakes the window.
        if let Some(wait) = self.session.next_update_check().filter(|_| !self.session.running(CHECK_FOR_UPDATES)) {
            ctx.request_repaint_after(wait);
        }
        // A mode chosen in this frame is set before the next one (`feed_input`).
        if control::needs_frames(self) || !self.carry.is_empty() || ctx.theme() != self.mode() {
            ctx.request_repaint();
        }
        self.frames = self.frames.saturating_add(1);
    }

    /// [`crate::quiet::Quiet::keep`]: a tab's job lives while the tab has it as a marker
    /// (`loading`, `counting`, `applying`, `running`), the form's while the form runs it, a
    /// command's while the session runs it.
    fn forget_ended_jobs(&mut self) {
        let state = self.session.state();
        let form = self.view.conn.running.map(|(job, _)| job);
        self.view.quiet.keep(|watch| match *watch {
            Watch::Tab(id, job) => state.tabs.iter().find(|t| t.id() == id).is_some_and(|tab| workspace::jobs(tab).contains(&job)),
            Watch::Form(job) => form == Some(job),
            Watch::Command(_, job) => self.session.job_running(job),
        });
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        self.quit_pending(ui.ctx());
        connections::switch_pending(self);
        match self.session.state().screen {
            Screen::Connections => {
                self.view.work.leave();
                self.view.panel.clear();
                connections::screen(self, ui);
            }
            Screen::Workspace => {
                self.view.conn.forget_list();
                workspace::screen(self, ui);
            }
        }
        quick_search::show(self, ui.ctx());
        dialogs::show(self, ui.ctx());
        self.notices(ui);
        let ctx = ui.ctx();
        self.view.escape_free = self.view.dialog.is_none() && !egui::Popup::is_any_open(ctx) && !ctx.text_edit_focused();
    }

    /// The newest [`MAX_TOASTS`] notices as toasts, bottom right (above the workspace's status bar
    /// and a table tab's paging bar), the oldest lowest, each for its own time from when it first
    /// showed ([`Notice::secs`]; the clock stands still while the pointer or the keyboard is on
    /// it) or until its close is clicked. A click on its action closes it and runs the action's
    /// command once. Escape closes the notice the keyboard was on; with the keyboard on none and
    /// nothing else to take Escape ([`View::escape_free`]), the newest shown notice that stays.
    /// Tagged `notice`, `notice-2` and `notice-3` with their texts, their closes `notice-close`,
    /// `notice-close-2` and `notice-close-3`, their actions `notice-action`, `notice-action-2` and
    /// `notice-action-3` with their labels.
    fn notices(&mut self, ui: &mut egui::Ui) {
        // egui lets go of the keyboard as Escape comes in: what had it is what the last frame saw.
        let (escape_free, keys_were_on) = (self.view.escape_free, self.view.keys_on_notice.take());
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        // Only the notices shown have a clock; each goes when its own runs out. One under the
        // pointer keeps the time it had left.
        for n in &mut self.view.notices {
            if let Some(left) = n.held {
                n.until = Some(now + left);
            }
        }
        self.view.notices.retain(|n| n.until.is_none_or(|until| now < until));
        let open = self.session.state().connection(Which::Active).map(|c| c.id);
        let state = self.session.state();
        for n in &mut self.view.notices {
            let gone = n.of.as_ref().is_some_and(|of| !of.still(state));
            if gone || (n.on.is_some() && n.on != open) {
                (n.action, n.on, n.of) = (None, None, None);
            }
        }
        // Above the bars at the window's bottom: the status bar, and a table tab's paging bar (its
        // Apply and Reset) or the import page's bottom bar (its CANCEL and IMPORT); on the
        // connection screen the version bar, and the form's bar (its TEST and CONNECT) while the
        // form shows.
        let lift = match (self.session.state().screen, self.session.state().active_tab()) {
            (Screen::Workspace, Some(dbee_engine::Tab::Table(_))) => workspace::STATUS_H + crate::paging::BAR_H,
            (Screen::Workspace, Some(dbee_engine::Tab::Import(_))) => workspace::STATUS_H + crate::import_tab::foot_h(&ctx),
            (Screen::Workspace, _) => workspace::STATUS_H,
            (Screen::Connections, _) if self.view.conn.step == connections::Step::Form => theme::size::SLIM_BAR_H + theme::size::BAR_H,
            (Screen::Connections, _) => theme::size::SLIM_BAR_H,
        };
        let mut soonest = f64::INFINITY;
        let waiting = self.view.notices.len().saturating_sub(MAX_TOASTS);
        if waiting == 0 {
            self.view.notices_dropped = 0;
        }
        for notice in self.view.notices.iter_mut().skip(waiting) {
            if let Some(secs) = notice.secs() {
                soonest = soonest.min(*notice.until.get_or_insert(now + secs));
            }
        }
        let lines: Vec<Vec<Words>> = self.view.notices.iter().skip(waiting).map(|n| n.warnings.iter().map(|w| w.words.clone()).collect()).collect();
        let mut toasts = Vec::with_capacity(MAX_TOASTS);
        for (notice, lines) in self.view.notices.iter().skip(waiting).zip(&lines) {
            let toast = Toast::new(notice.kind, notice.text.clone()).warnings(lines, notice.details.as_ref().map(|d| d.label.as_str()));
            toasts.push(match &notice.action {
                Some(a) => toast.action(&a.label),
                None => toast,
            });
        }
        if toasts.is_empty() {
            return;
        }
        let shown = toast::show(&ctx, &toasts, lift);
        drop(toasts);
        for (i, ([tag, close_tag, action_tag, warnings_tag, details_tag], notice)) in
            TOAST_TAGS.iter().zip(self.view.notices.iter_mut().skip(waiting)).enumerate()
        {
            let (Some(r), Some(close)) = (shown.toasts.get(i), shown.closes.get(i)) else { break };
            self.tags.tag_value(tag, r, notice.text.to_string());
            self.tags.tag(close_tag, close);
            if let (Some(Some(action)), Some(a)) = (shown.actions.get(i), &notice.action) {
                self.tags.tag_value(action_tag, action, a.label.clone());
            }
            if let Some(Some(warned)) = shown.warnings.get(i) {
                self.tags.tag_value(warnings_tag, warned, notice.warnings.iter().map(|w| w.code.clone()).collect::<Vec<_>>());
            }
            if let (Some(Some(details)), Some(d)) = (shown.details.get(i), &notice.details) {
                self.tags.tag_value(details_tag, details, d.label.clone());
            }
            let keys = [Some(close), shown.actions.get(i).and_then(Option::as_ref), shown.details.get(i).and_then(Option::as_ref)]
                .into_iter()
                .flatten()
                .any(egui::Response::has_focus);
            if keys {
                self.view.keys_on_notice = Some(notice.text.clone());
            }
            notice.held = match (r.contains_pointer() || keys, notice.until) {
                (true, Some(until)) => Some(notice.held.unwrap_or(until - now)),
                _ => None,
            };
        }
        if waiting > 0 {
            let top = shown.toasts.iter().map(|r| r.rect.top()).fold(f32::INFINITY, f32::min);
            self.waiting_line(&ctx, waiting, top);
        }
        let act = shown.act.or_else(|| {
            if !ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                return None;
            }
            let shown_notices = || self.view.notices.iter().skip(waiting);
            let keys = keys_were_on.as_ref().and_then(|text| shown_notices().rposition(|n| &n.text == text));
            let newest = || escape_free.then(|| shown_notices().rposition(|n| n.secs().is_none())).flatten();
            keys.or_else(newest).map(|i| (i, Act::Close))
        });
        match act {
            Some((i, Act::Close)) => {
                self.view.notices.remove(waiting + i);
                ctx.request_repaint();
                return;
            }
            Some((i, Act::Details)) => {
                if let Some(NoticeAction { command, params, .. }) = self.view.notices.get(waiting + i).and_then(|n| n.details.clone()) {
                    self.run_from_ui(command, params);
                }
                ctx.request_repaint();
                return;
            }
            Some((i, Act::Action)) => {
                // REOPEN (an action that opens a dialog) does nothing while another dialog is open,
                // so what is typed there stays; the notice stays too.
                let opens = self.view.notices.get(waiting + i).and_then(|n| n.action.as_ref()).is_some_and(|a| a.params["dialog"] == true);
                if opens && self.view.dialog.is_some() {
                    self.notice(Kind::Error, sentence(crate::ui_commands::DIALOG_OPEN));
                    return;
                }
                if let Some(NoticeAction { command, params, .. }) = self.view.notices.remove(waiting + i).and_then(|n| n.action) {
                    self.run_from_ui(command, params);
                }
                ctx.request_repaint();
                return;
            }
            None => {}
        }
        if soonest.is_finite() {
            let left = Duration::try_from_secs_f64((soonest - now).clamp(0.05, NOTICE_ACTION_SECS)).unwrap_or(Duration::from_millis(50));
            ctx.request_repaint_after(left);
        }
    }
}

impl DbeeApp {
    /// Over the toasts, right-aligned with them (`top` the highest toast's top): how many notices
    /// wait behind the shown ones, and how many older ones went past [`MAX_KEPT`]: `2 more
    /// waiting`, `29 more waiting, 3 older dropped`. Tagged `notices-waiting` with its words.
    fn waiting_line(&mut self, ctx: &egui::Context, waiting: usize, top: f32) {
        use crate::theme::size::{RADIUS_FLOAT, TOAST_MARGIN, TOAST_STACK_GAP, TOOLTIP_PAD_X, TOOLTIP_PAD_Y};
        let t = theme::tokens(ctx);
        let said = match self.view.notices_dropped {
            0 => format!("{} more waiting", crate::tree::thousands(waiting as u64)),
            n => format!("{} more waiting, {} older dropped", crate::tree::thousands(waiting as u64), crate::tree::thousands(n as u64)),
        };
        let at = egui::pos2(ctx.content_rect().right() - TOAST_MARGIN, top - TOAST_STACK_GAP);
        let shown = egui::Area::new(egui::Id::new("dbee-toasts-waiting"))
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::RIGHT_BOTTOM)
            .fixed_pos(at)
            .movable(false)
            .fade_in(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(t.raised)
                    .stroke(egui::Stroke::new(1.0, t.raised_line))
                    .corner_radius(egui::CornerRadius::same(RADIUS_FLOAT))
                    .inner_margin(egui::Margin::symmetric(TOOLTIP_PAD_X, TOOLTIP_PAD_Y))
                    .show(ui, |ui| ui.add(egui::Label::new(crate::theme::Text::Small.rich(said.as_str()).color(t.text_muted)).extend()))
                    .response
            });
        self.tags.tag_value("notices-waiting", &shown.inner, said);
    }
}

impl eframe::App for DbeeApp {
    /// While the window is hidden (minimized) eframe runs only this: a close asked for then asks
    /// first too.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.close_requested(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        DbeeApp::ui(self, ui);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        self.feed_input(ctx, raw);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;

    use dbee_config::MemoryStore;
    use dbee_engine::{Session, SessionOptions};
    use dbee_testkit::temp_home;
    use egui_kittest::Harness;
    use serde_json::json;

    use super::*;
    use crate::ControlRequest;

    /// A quit that waits (here on a dialog; after QUIT ANYWAY on the close that stops a transfer)
    /// asks for another frame: the window draws one only on input or when asked, and the quit goes
    /// on only in a frame.
    #[test]
    fn a_waiting_quit_asks_for_the_next_frame() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..SessionOptions::default() }).unwrap();
        let mut app = DbeeApp::new(session, None);
        app.quitting = Some(Quitting { left: VecDeque::new(), asked: None, until: None });
        app.view.dialog = Some(Dialog::Requested { name: "waiting" });
        let ctx = egui::Context::default();
        // egui asks for frames of its own at first: past those, nothing has asked for one.
        for _ in 0..4 {
            ctx.begin_pass(egui::RawInput::default());
            ctx.end_pass().textures_delta.clear();
        }
        ctx.begin_pass(egui::RawInput::default());
        let before = ctx.has_requested_repaint();
        app.quit_pending(&ctx);
        let asked = ctx.has_requested_repaint();
        ctx.end_pass().textures_delta.clear();
        assert!(!before, "the probe sees only the quit's request");
        assert!(asked, "a frame asked for");
        assert!(app.quitting.is_some(), "still quitting");
    }

    /// A quit's close whose transfer is still stopping after the engine's wait goes on as if it
    /// had closed: the user answered the quit's question. A close that is not a quit's, or one that
    /// went through, leaves the quit as it is.
    #[test]
    fn a_quit_goes_on_past_a_transfer_still_stopping() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..SessionOptions::default() }).unwrap();
        let mut app = DbeeApp::new(session, None);
        let still: Result<Json, EngineError> = Err(EngineError::Db { code: dialogs::STILL_STOPPING, message: String::new(), data: json!({}) });
        app.quitting = Some(Quitting { left: VecDeque::new(), asked: Some(ConnectionId(1)), until: None });
        assert!(!app.quit_goes_on(connections::CLOSE, Origin::Menu, &still), "not a quit's");
        assert!(!app.quit_goes_on(connections::CLOSE, Origin::Quit, &Ok(json!({}))), "closed");
        assert_eq!(app.quitting.as_ref().and_then(|q| q.asked), Some(ConnectionId(1)));
        assert!(app.quit_goes_on(connections::CLOSE, Origin::Quit, &still));
        assert_eq!(app.quitting.as_ref().map(|q| q.asked), Some(None), "the quit goes on");
    }

    #[test]
    fn ui_click_by_id_reaches_the_widget() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions {
            config_dir: Some(home.home.join("config")),
            secrets: Some(Arc::new(MemoryStore::default())),
            ..SessionOptions::default()
        })
        .unwrap();
        let (tx, rx) = mpsc::channel();
        let mut h = Harness::builder().with_size(egui::vec2(1000.0, 700.0)).build_ui_state(
            |ui, app: &mut DbeeApp| {
                if crate::theme::applied(ui.ctx()) {
                    app.ui(ui);
                }
            },
            DbeeApp::new(session, Some(rx)),
        );
        let frame = |h: &mut Harness<'_, DbeeApp>| {
            let mut raw = h.input().clone();
            let ctx = h.ctx.clone();
            h.state_mut().feed_input(&ctx, &mut raw);
            *h.input_mut() = raw;
            h.step();
        };
        frame(&mut h);
        h.state_mut().view.conn.form.name = "typed".into();
        let generation = h.state().view.conn.generation;
        let (req, reply) = ControlRequest::new("ui.click", json!({ "id": "conn-new" }));
        tx.send(req).unwrap();
        let mut answer = None;
        for _ in 0..10 {
            frame(&mut h);
            if let Ok(r) = reply.try_recv() {
                answer = Some(r);
                break;
            }
        }
        let answer = answer.expect("ui.click replies once the click was delivered");
        assert_eq!(answer["ok"], true, "{answer}");
        assert!(answer["result"]["x"].as_f64().is_some(), "{answer}");
        let conn = &h.state().view.conn;
        assert!(conn.form.name.is_empty() && conn.generation != generation, "the click reached the button");
        assert!(h.state().frames() >= 3);
    }

    #[test]
    fn quit_closes_the_window_after_the_reply() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..SessionOptions::default() }).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut h = Harness::builder().build_ui_state(
            |ui, app: &mut DbeeApp| {
                if crate::theme::applied(ui.ctx()) {
                    app.ui(ui);
                }
            },
            DbeeApp::new(session, Some(rx)),
        );
        h.step();
        let closes = |h: &Harness<'_, DbeeApp>| {
            h.output().viewport_output.values().flat_map(|v| v.commands.iter()).any(|c| *c == egui::ViewportCommand::Close)
        };
        let (req, reply) = ControlRequest::new("app.quit", json!({}));
        tx.send(req).unwrap();
        h.step();
        assert_eq!(reply.try_recv().unwrap()["ok"], true);
        assert!(!closes(&h), "the window stays open in the frame that queued the reply");
        let start = std::time::Instant::now();
        let mut closed = false;
        while !closed && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(20));
            h.step();
            closed = closes(&h);
        }
        assert!(closed, "a later frame closes the window");
    }

    #[test]
    fn a_disabled_action_says_why_and_only_job_errors_of_a_page_load_stay_in_its_card() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..SessionOptions::default() }).unwrap();
        let mut app = DbeeApp::new(session, None);
        let shown = |app: &DbeeApp| app.view.notices.iter().map(|n| n.text.to_string()).collect::<Vec<_>>();
        // A user's click on something that cannot run now says why.
        let disabled = EngineError::Disabled { id: "table.sort".into(), why: "apply or reset your changes first".into() };
        app.outcome("table.sort", json!({}), Origin::Page, None, Err(disabled));
        assert_eq!(shown(&app).last().map(String::as_str), Some("Apply or reset your changes first."), "the reason alone, as a sentence");
        // A page load's job error is the card's; the same error before any job started is not.
        let lost = || EngineError::Db { code: "connectionLost", message: "connection lost".into(), data: json!({}) };
        let before = shown(&app).len();
        app.outcome("table.page", json!({}), Origin::Page, Some(JobId(7)), Err(lost()));
        assert_eq!(shown(&app).len(), before, "the card shows it");
        app.outcome("table.page", json!({}), Origin::Page, None, Err(lost()));
        assert_eq!(shown(&app).last().map(String::as_str), Some("Connection lost."));
        // From a menu or a shortcut, job errors show as before.
        let failed = EngineError::Db { code: "server", message: "the count failed".into(), data: json!({}) };
        app.outcome("table.count", json!({}), Origin::Menu, Some(JobId(8)), Err(failed));
        assert_eq!(shown(&app).last().map(String::as_str), Some("The count failed."));
        assert!(app.view.notices.iter().all(|n| n.kind == Kind::Error), "failures: {:?}", app.view.notices);
        // The same text twice (a button clicked again) shows once.
        let n = shown(&app).len();
        app.notice(Kind::Error, "The count failed.");
        assert_eq!(shown(&app).len(), n);
    }

    #[test]
    fn the_same_notice_again_starts_its_time_again() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..SessionOptions::default() }).unwrap();
        let mut app = DbeeApp::new(session, None);
        let copied = |until| Notice { until, ..Notice::new(Kind::Success, "Copied 2 rows") };
        app.notice_again(Kind::Success, "Copied 2 rows");
        app.view.notices[0].until = Some(10.0);
        app.notice(Kind::Success, "Copied 2 rows");
        assert_eq!(app.view.notices, [copied(Some(10.0))], "notice: once is enough");
        app.notice_again(Kind::Success, "Copied 2 rows");
        assert_eq!(app.view.notices, [copied(None)], "shown afresh, still once");
        app.notice_again(Kind::Success, "Copied 1 row");
        assert_eq!(app.view.notices.len(), 2);
    }

    /// A page whose address is not a plain one is not opened: a notice says so without the
    /// address, the browser is handed nothing and nothing is copied.
    #[test]
    fn a_page_whose_address_is_not_a_plain_one_is_not_opened() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..SessionOptions::default() }).unwrap();
        let handed: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let keep = Arc::clone(&handed);
        let mut app = DbeeApp::new(session, None).with_browser(Arc::new(move |url, _| {
            keep.lock().unwrap().push(url.to_owned());
            Ok(())
        }));
        app.open_page(&egui::Context::default(), "https://github.com/KasparRosin/dbee/releases/tag/v0.3.1+a?b");
        let shown: Vec<String> = app.view.notices.iter().map(|n| n.text.to_string()).collect();
        assert_eq!(shown, ["The page did not open: its address is not one dbee hands to a browser."]);
        assert!(handed.lock().unwrap().is_empty());
        assert_eq!(app.opened_url(), None);
        assert!(app.clipboard.is_empty(), "nothing is copied");
    }

    /// A file picked for a screen that is not drawn while the answer comes (the import page with
    /// another tab in front) waits for that screen: the frames that do not take it leave it.
    #[test]
    fn a_picked_file_waits_for_the_screen_that_asked() {
        let (mut h, _tx, _home) = window();
        let (send, picker) = crate::picker::Picker::for_test(crate::picker::Target::Screen(9), "Choose a file to import");
        h.state_mut().view.pick.open = Some(picker);
        send.send(Some(std::path::PathBuf::from("/d/prices.csv"))).unwrap();
        for _ in 0..3 {
            frame(&mut h);
        }
        assert!(h.state().view.pick.open.is_none(), "the answer came");
        let answer = h.state_mut().view.pick.take(9);
        assert_eq!(answer, Some(crate::picker::Answer::Picked(std::path::PathBuf::from("/d/prices.csv"))), "still there for ticket 9");
    }

    /// A window over a session with no database (notices need none), its first frame drawn, and
    /// the sender of its control requests.
    fn window() -> (Harness<'static, DbeeApp>, mpsc::Sender<ControlRequest>, dbee_testkit::TempHome) {
        window_in(egui::vec2(1000.0, 700.0))
    }

    fn window_in(size: egui::Vec2) -> (Harness<'static, DbeeApp>, mpsc::Sender<ControlRequest>, dbee_testkit::TempHome) {
        window_of(size, SessionOptions::default())
    }

    /// [`window_in`] whose session has every driver dbee ships.
    fn window_with_drivers(size: egui::Vec2) -> (Harness<'static, DbeeApp>, mpsc::Sender<ControlRequest>, dbee_testkit::TempHome) {
        window_of(size, SessionOptions { drivers: dbee_drivers::all(), ..SessionOptions::default() })
    }

    /// A window of `size` on a session of `options`, its settings in a home of its own.
    fn window_of(size: egui::Vec2, options: SessionOptions) -> (Harness<'static, DbeeApp>, mpsc::Sender<ControlRequest>, dbee_testkit::TempHome) {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..options }).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut h = Harness::builder().with_size(size).build_ui_state(
            |ui, app: &mut DbeeApp| {
                if crate::theme::applied(ui.ctx()) {
                    app.ui(ui);
                }
            },
            DbeeApp::new(session, Some(rx)),
        );
        frame(&mut h);
        (h, tx, home)
    }

    /// One frame, with the app's input fed in first, as eframe runs it.
    fn frame(h: &mut Harness<'_, DbeeApp>) {
        let mut raw = h.input().clone();
        let ctx = h.ctx.clone();
        h.state_mut().feed_input(&ctx, &mut raw);
        *h.input_mut() = raw;
        h.step();
    }

    /// Frames until the toast of the notice shows and takes the pointer (its first frame is
    /// egui's unseen sizing pass).
    fn until_shown(h: &mut Harness<'_, DbeeApp>) {
        for _ in 0..3 {
            frame(h);
        }
        assert!(h.state().tags.rect("notice").is_some(), "the notice shows");
    }

    /// On the connection screen a toast stands above the version bar, and above the form's bar
    /// while the form shows: never over TEST, CONNECT or the version.
    #[test]
    fn a_toast_on_the_connection_screen_stays_off_its_bars() {
        let (mut h, _tx, _home) = window();
        h.state_mut().notice(Kind::Success, "Copied 13 rows");
        until_shown(&mut h);
        let clear = |h: &Harness<'_, DbeeApp>, ids: &[&str], at: &str| {
            let toast = h.state().tags.rect("notice").unwrap_or_else(|| panic!("{at}: the toast"));
            for id in ids {
                let r = h.state().tags.rect(id).unwrap_or_else(|| panic!("{at}: `{id}` drawn"));
                assert!(toast.bottom() <= r.top() || !toast.intersects(r), "{at}: the toast {toast:?} over `{id}` {r:?}");
            }
        };
        clear(&h, &["conn-version"], "the cards");
        // The form of a new connection (this session has no drivers, so no engine cards to click).
        h.state_mut().view.conn.step = connections::Step::Form;
        for _ in 0..4 {
            frame(&mut h);
        }
        clear(&h, &["conn-version", "conn-test", "conn-connect"], "the form");
    }

    #[test]
    fn a_notice_closes_on_its_close_button() {
        // A notice can be closed. Its close is tagged `notice-close`, so
        // an agent can close it too; the next notice is the oldest shown then.
        let (mut h, tx, _home) = window();
        h.state_mut().notice(Kind::Error, "The count failed.");
        h.state_mut().notice(Kind::Success, "Copied 2 rows");
        until_shown(&mut h);
        assert_eq!(h.state().tags.value("notice"), Some(&json!("The count failed.")));
        let (req, reply) = ControlRequest::new("ui.click", json!({ "id": "notice-close" }));
        tx.send(req).unwrap();
        let mut answer = None;
        for _ in 0..10 {
            frame(&mut h);
            if let Ok(r) = reply.try_recv() {
                answer = Some(r);
                break;
            }
        }
        assert_eq!(answer.map(|a| a["ok"].clone()), Some(json!(true)), "the close was clicked");
        frame(&mut h);
        let texts: Vec<String> = h.state().view.notices.iter().map(|n| n.text.to_string()).collect();
        assert_eq!(texts, ["Copied 2 rows"], "the closed notice is gone, the next one is lowest");
        assert_eq!(h.state().tags.value("notice"), Some(&json!("Copied 2 rows")));
    }

    #[test]
    fn a_notice_still_goes_after_four_seconds() {
        // On egui's clock, moved here rather than waited for: a notice shows until four seconds
        // after it first showed.
        let (mut h, _tx, _home) = window();
        h.state_mut().notice(Kind::Error, "The count failed.");
        frame(&mut h);
        let first = h.ctx.input(|i| i.time);
        let until = h.state().view.notices.front().and_then(|n| n.until).unwrap_or_else(|| panic!("the notice showed"));
        assert_eq!(until, first + 4.0, "four seconds from when it first showed");
        h.input_mut().time = Some(until - 0.01);
        frame(&mut h);
        assert_eq!(h.state().tags.value("notice"), Some(&json!("The count failed.")), "still there just before");
        h.input_mut().time = Some(until);
        frame(&mut h);
        assert!(h.state().view.notices.is_empty() && h.state().tags.value("notice").is_none(), "gone at four seconds");
    }

    /// A notice with an action, OPEN FOLDER, which flips the value panel's wrap: a command whose
    /// running twice would show.
    fn with_action(text: &str) -> Notice {
        Notice::new(Kind::Success, text.to_owned()).action("Open folder", "ui.toggleValueWrap", json!({}))
    }

    /// Clicks `id` through the control channel and waits for the answer.
    fn click(h: &mut Harness<'_, DbeeApp>, tx: &mpsc::Sender<ControlRequest>, id: &str) {
        let (req, reply) = ControlRequest::new("ui.click", json!({ "id": id }));
        tx.send(req).unwrap();
        let mut answer = None;
        for _ in 0..10 {
            frame(h);
            if let Ok(r) = reply.try_recv() {
                answer = Some(r);
                break;
            }
        }
        assert_eq!(answer.map(|a| a["ok"].clone()), Some(json!(true)), "`{id}` was clicked");
        frame(h);
    }

    #[test]
    fn a_notice_with_an_action_shows_eight_seconds_and_a_failure_that_stays_until_closed() {
        let (mut h, tx, _home) = window();
        h.state_mut().post(with_action("Exported 3 rows"));
        h.state_mut().post(Notice::new(Kind::Error, "The export failed.").stays());
        h.state_mut().notice(Kind::Success, "Copied 2 rows");
        frame(&mut h);
        let first = h.ctx.input(|i| i.time);
        let untils: Vec<_> = h.state().view.notices.iter().map(|n| n.until).collect();
        assert_eq!(untils, [Some(first + 8.0), None, Some(first + 4.0)], "8 s with an action, until closed, 4 s plain");
        h.input_mut().time = Some(first + 8.0);
        for _ in 0..3 {
            frame(&mut h);
        }
        assert_eq!(toasts_shown(&h), ["The export failed."], "both timed ones gone");
        h.input_mut().time = Some(first + 3600.0);
        frame(&mut h);
        assert_eq!(toasts_shown(&h), ["The export failed."], "the failure still there an hour on");
        click(&mut h, &tx, "notice-close");
        assert!(h.state().view.notices.is_empty(), "gone once closed");
    }

    #[test]
    fn a_notice_under_the_pointer_keeps_its_time() {
        let (mut h, _tx, _home) = window();
        h.state_mut().notice(Kind::Success, "Copied 2 rows");
        until_shown(&mut h);
        let until = h.state().view.notices.front().and_then(|n| n.until).unwrap_or_else(|| panic!("the notice showed"));
        let now = h.ctx.input(|i| i.time);
        let toast = h.state().tags.rect("notice").unwrap_or_else(|| panic!("the toast"));
        h.input_mut().events.push(egui::Event::PointerMoved(toast.center()));
        frame(&mut h);
        h.input_mut().time = Some(until + 60.0);
        for _ in 0..3 {
            frame(&mut h);
        }
        assert_eq!(toasts_shown(&h), ["Copied 2 rows"], "held a minute past its time while the pointer is on it");
        h.input_mut().events.push(egui::Event::PointerMoved(egui::pos2(10.0, 10.0)));
        frame(&mut h);
        let left = h.state().view.notices.front().and_then(|n| n.until).map(|u| u - (until + 60.0));
        assert!(left.is_some_and(|l| (l - (until - now)).abs() < 0.5), "the time it had left when the pointer came: {left:?}");
        h.input_mut().time = Some(until + 60.0 + (until - now));
        for _ in 0..3 {
            frame(&mut h);
        }
        assert!(toasts_shown(&h).is_empty(), "gone once that time has run out");
    }

    #[test]
    fn a_notice_action_runs_its_command_once_and_closes_it() {
        let (mut h, tx, _home) = window();
        h.state_mut().notice(Kind::Error, "The count failed.");
        h.state_mut().post(with_action("Exported 3 rows"));
        until_shown(&mut h);
        assert_eq!(toasts_shown(&h), ["The count failed.", "Exported 3 rows"]);
        assert!(h.state().tags.rect("notice-action").is_none(), "the first has no action");
        assert_eq!(h.state().tags.value("notice-action-2"), Some(&json!("Open folder")), "the second's action, by its label");
        let wrap = h.state().view.value_wrap;
        click(&mut h, &tx, "notice-action-2");
        frame(&mut h);
        assert_eq!(h.state().view.value_wrap, !wrap, "its command ran, once");
        assert_eq!(toasts_shown(&h), ["The count failed."], "its notice closed, the other stays");
    }

    #[test]
    fn the_same_notice_with_an_action_shows_once() {
        let (mut h, _tx, _home) = window();
        h.state_mut().post(with_action("Exported 3 rows"));
        h.state_mut().post(with_action("Exported 3 rows"));
        until_shown(&mut h);
        assert_eq!(toasts_shown(&h), ["Exported 3 rows"]);
        assert!(h.state().tags.rect("notice-action-2").is_none());
    }

    /// A success with `n` warnings, the first naming a sequence, and DETAILS flipping the value
    /// panel's wrap (a command whose running twice would show).
    fn with_warnings(n: usize) -> Notice {
        let mut notice = Notice::new(Kind::Success, "Imported 1,204 rows into prices").details("ui.toggleValueWrap", json!({}));
        for i in 0..n {
            notice = match i {
                0 => notice.warning("sequenceNotAdvanced", Some("prices_id_seq"), "`prices_id_seq` wasn't moved past the new ids."),
                _ => notice.warning(format!("code{i}"), None, &format!("Warning {i}.")),
            };
        }
        notice
    }

    #[test]
    fn a_warning_marks_its_object_as_a_name() {
        let notice = with_warnings(2);
        let lines: Vec<_> = notice.warnings.iter().map(|w| (w.code.as_str(), w.words.clone())).collect();
        assert_eq!(
            lines,
            [
                ("sequenceNotAdvanced", Words::default().name("prices_id_seq").plain(" wasn't moved past the new ids.")),
                ("code1", Words::from("Warning 1.")),
            ]
        );
        // Every name the engine ticks is a name; a bare object too; odd backticks stay as written.
        assert_eq!(warning_words(None, "`a` and `b`."), Words::default().name("a").plain(" and ").name("b").plain("."));
        assert_eq!(warning_words(Some("t1"), "the table t1 is gone"), Words::from("the table ").name("t1").plain(" is gone"));
        assert_eq!(warning_words(None, "it's `odd"), Words::from("it's `odd"));
    }

    #[test]
    fn a_success_with_warnings_stays_until_closed_and_tags_its_codes() {
        let (mut h, tx, _home) = window();
        h.state_mut().post(with_warnings(2));
        until_shown(&mut h);
        assert_eq!(h.state().view.notices.front().map(|n| n.until), Some(None), "no clock");
        assert_eq!(h.state().tags.value("notice-warnings"), Some(&json!(["sequenceNotAdvanced", "code1"])), "the codes");
        assert!(h.state().tags.rect("notice-details").is_none(), "two need no DETAILS");
        let now = h.ctx.input(|i| i.time);
        h.input_mut().time = Some(now + 3600.0);
        frame(&mut h);
        assert_eq!(toasts_shown(&h), ["Imported 1,204 rows into prices"], "still there an hour on");
        click(&mut h, &tx, "notice-close");
        assert!(h.state().view.notices.is_empty(), "gone once closed");
    }

    #[test]
    fn details_after_more_warnings_runs_its_command_and_the_notice_stays() {
        let (mut h, tx, _home) = window();
        h.state_mut().notice(Kind::Success, "Copied 2 rows");
        h.state_mut().post(with_warnings(5));
        until_shown(&mut h);
        assert!(h.state().tags.value("notice-warnings").is_none(), "the first has none");
        let codes = h.state().tags.value("notice-warnings-2").cloned();
        assert_eq!(codes, Some(json!(["sequenceNotAdvanced", "code1", "code2", "code3", "code4"])), "every code, the unshown too");
        assert_eq!(h.state().tags.value("notice-details-2"), Some(&json!("Details")));
        let wrap = h.state().view.value_wrap;
        click(&mut h, &tx, "notice-details-2");
        frame(&mut h);
        assert_eq!(h.state().view.value_wrap, !wrap, "its command ran, once");
        assert_eq!(toasts_shown(&h), ["Copied 2 rows", "Imported 1,204 rows into prices"], "DETAILS leaves it up");
    }

    /// `key` pressed and let go, and a frame.
    fn press(h: &mut Harness<'_, DbeeApp>, key: egui::Key) {
        h.key_press(key);
        frame(h);
    }

    /// Whether the widget tagged `id` has the keyboard.
    fn has_keys(h: &Harness<'_, DbeeApp>, id: &str) -> bool {
        let tags = h.state().tags.to_json_focused(h.ctx.memory(|m| m.focused()));
        tags.as_array().is_some_and(|all| all.iter().any(|t| t["id"] == id && t["focused"] == json!(true)))
    }

    /// Tab until `id` has the keyboard, at most 80 times.
    fn tab_to(h: &mut Harness<'_, DbeeApp>, id: &str) {
        for _ in 0..80 {
            if has_keys(h, id) {
                return;
            }
            press(h, egui::Key::Tab);
        }
        panic!("Tab reaches `{id}`");
    }

    /// The focus line drawn inside the widget tagged `id`: a 1 px stroke in `colour`.
    fn focus_line_in(h: &Harness<'_, DbeeApp>, id: &str, colour: egui::Color32) -> bool {
        let Some(at) = h.state().tags.rect(id) else { return false };
        let line = |r: &egui::epaint::RectShape| r.stroke.color == colour && r.stroke.width == crate::theme::size::FOCUS_LINE_W;
        crate::components::flat(&h.output().shapes).iter().any(|s| matches!(s, egui::Shape::Rect(r) if line(r) && at.contains_rect(r.rect)))
    }

    #[test]
    fn a_notices_action_details_and_close_work_by_the_keys_alone() {
        for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
            let (mut h, _tx, _home) = window_in(size);
            let on_ink = crate::theme::tokens(&h.ctx).on_ink;
            // A success with five warnings stays until closed: its action, then DETAILS, then its close.
            h.state_mut().post(with_warnings(5).action("Open folder", "ui.toggleValueWrap", json!({})));
            until_shown(&mut h);
            tab_to(&mut h, "notice-action");
            assert!(focus_line_in(&h, "notice-action", on_ink), "{size:?}: the action shows the keyboard on it");
            press(&mut h, egui::Key::Tab);
            assert!(has_keys(&h, "notice-details"), "{size:?}: Tab goes on to DETAILS");
            assert!(focus_line_in(&h, "notice-details", on_ink), "{size:?}: DETAILS shows the keyboard on it");
            let wrap = h.state().view.value_wrap;
            press(&mut h, egui::Key::Enter);
            frame(&mut h);
            assert_eq!(h.state().view.value_wrap, !wrap, "{size:?}: Enter on DETAILS ran its command");
            assert_eq!(toasts_shown(&h), ["Imported 1,204 rows into prices"], "{size:?}: DETAILS leaves it up");
            tab_to(&mut h, "notice-close");
            assert!(focus_line_in(&h, "notice-close", on_ink), "{size:?}: the close shows the keyboard on it");
            press(&mut h, egui::Key::Space);
            frame(&mut h);
            assert!(h.state().view.notices.is_empty(), "{size:?}: Space on the close closed it");
            // A timed notice keeps its time while the keyboard is on it; Enter runs its action.
            h.state_mut().post(with_action("Exported 3 rows"));
            until_shown(&mut h);
            tab_to(&mut h, "notice-action");
            let now = h.ctx.input(|i| i.time);
            h.input_mut().time = Some(now + 60.0);
            for _ in 0..3 {
                frame(&mut h);
            }
            assert_eq!(toasts_shown(&h), ["Exported 3 rows"], "{size:?}: held while the keyboard is on it");
            let wrap = h.state().view.value_wrap;
            press(&mut h, egui::Key::Enter);
            frame(&mut h);
            assert_eq!(h.state().view.value_wrap, !wrap, "{size:?}: Enter on the action ran its command");
            assert!(h.state().view.notices.is_empty(), "{size:?}: and closed it");
            // Escape closes the newest notice that stays, with nothing else taking the key.
            h.state_mut().post(Notice::new(Kind::Error, "The export failed.").stays());
            h.state_mut().post(Notice::new(Kind::Error, "The second export failed.").stays());
            h.state_mut().notice(Kind::Success, "Copied 2 rows");
            until_shown(&mut h);
            press(&mut h, egui::Key::Escape);
            frame(&mut h);
            assert_eq!(toasts_shown(&h), ["The export failed.", "Copied 2 rows"], "{size:?}: Escape closed the newest that stays");
        }
    }

    /// Frames until `done` holds, at most 5 s.
    fn frames_until(h: &mut Harness<'_, DbeeApp>, what: &str, done: impl Fn(&Harness<'_, DbeeApp>) -> bool) {
        let start = Instant::now();
        while !done(h) {
            assert!(start.elapsed() < Duration::from_secs(5), "gave up waiting for {what}");
            frame(h);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Escape in a cell editor, a filter field, an open menu or a dialog does only that one's own
    /// thing, the notice that stays still up after each; with nothing else to take it, the next
    /// Escape closes the notice. On a copy of the SQLite seed, at both sizes.
    #[test]
    fn escape_in_an_editor_a_field_a_menu_or_a_dialog_leaves_the_notice_up() {
        let seed = dbee_testkit::targets_of(&[dbee_testkit::Kind::Sqlite]).pop().unwrap();
        let file = seed.file().map(Path::to_path_buf);
        let config = dbee_config::ConnectionConfig { name: "seed".into(), kind: dbee_config::DbKind::Sqlite, file, ..Default::default() };
        for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
            let (mut h, tx, _home) = window_with_drivers(size);
            let Ok(Outcome::Done(saved)) = h.state_mut().run("connection.save", json!({ "config": config })) else { panic!("saved") };
            h.state_mut().run(OPEN, json!({ "id": saved["id"] })).unwrap();
            frames_until(&mut h, "the workspace", |h| h.state().session.state().screen == Screen::Workspace);
            h.state_mut().run("table.open", json!({ "schema": "main", "table": "orders" })).unwrap();
            frames_until(&mut h, "the rows", |h| h.state().tags.rect("grid-cell-0-1").is_some());
            h.state_mut().post(Notice::new(Kind::Error, "The export failed.").stays());
            until_shown(&mut h);
            let up = |h: &Harness<'_, DbeeApp>, after: &str| assert_eq!(toasts_shown(h), ["The export failed."], "{size:?}: up after {after}");
            // A cell editor: Escape closes it, the value as it was.
            let (req, _reply) = ControlRequest::new("ui.click", json!({ "id": "grid-cell-0-1", "count": 2 }));
            tx.send(req).unwrap();
            frames_until(&mut h, "the cell editor", |h| h.state().tags.rect("cell-editor").is_some());
            frame(&mut h);
            press(&mut h, egui::Key::Escape);
            frame(&mut h);
            assert!(h.state().tags.rect("cell-editor").is_none(), "{size:?}: Escape closed the cell editor");
            up(&h, "the cell editor's Escape");
            // A filter field being typed in.
            click(&mut h, &tx, "tree-filter");
            h.event(egui::Event::Text("ord".into()));
            frame(&mut h);
            assert!(h.ctx.text_edit_focused(), "{size:?}: the filter is typed in");
            press(&mut h, egui::Key::Escape);
            frame(&mut h);
            up(&h, "the filter's Escape");
            // An open menu: Escape closes it.
            click(&mut h, &tx, "menu-File");
            frame(&mut h);
            assert!(h.state().tags.rect("menu-table.export").is_some(), "{size:?}: File is open");
            press(&mut h, egui::Key::Escape);
            frame(&mut h);
            assert!(h.state().tags.rect("menu-table.export").is_none(), "{size:?}: Escape closed File");
            up(&h, "the menu's Escape");
            // A dialog: Escape closes it.
            click(&mut h, &tx, "menu-File");
            frame(&mut h);
            click(&mut h, &tx, "menu-table.export");
            frames_until(&mut h, "the export dialog", |h| h.state().view.dialog.is_some());
            frame(&mut h);
            press(&mut h, egui::Key::Escape);
            frame(&mut h);
            assert!(h.state().view.dialog.is_none(), "{size:?}: Escape closed the dialog");
            up(&h, "the dialog's Escape");
            // Nothing else takes it: the notice goes.
            frame(&mut h);
            press(&mut h, egui::Key::Escape);
            frame(&mut h);
            assert!(toasts_shown(&h).is_empty(), "{size:?}: Escape with nothing else to take it closed the notice");
        }
    }

    /// The text each toast's tag says, the oldest first (`notice`, `notice-2`, `notice-3`).
    fn toasts_shown(h: &Harness<'_, DbeeApp>) -> Vec<String> {
        ["notice", "notice-2", "notice-3", "notice-4"]
            .iter()
            .filter_map(|id| h.state().tags.value(id).and_then(Json::as_str).map(str::to_owned))
            .collect()
    }

    #[test]
    fn toasts_stack_and_the_first_stays_where_it_is() {
        // Two notices in quick succession show at once, 8 apart, the newer above; the one shown
        // already does not move.
        let (mut h, _tx, _home) = window();
        h.state_mut().notice(Kind::Success, "Copied 2 rows");
        until_shown(&mut h);
        let first = h.state().tags.rect("notice").unwrap_or_else(|| panic!("the first toast"));
        h.state_mut().notice(Kind::Error, "The count failed.");
        for _ in 0..3 {
            frame(&mut h);
        }
        assert_eq!(toasts_shown(&h), ["Copied 2 rows", "The count failed."], "both show at once");
        assert_eq!(h.state().tags.rect("notice"), Some(first), "the first has not moved");
        let second = h.state().tags.rect("notice-2").unwrap_or_else(|| panic!("the second toast"));
        assert_eq!(first.top() - second.bottom(), 8.0, "8 apart, the second above: {first:?} {second:?}");
        assert_eq!(second.right(), first.right(), "both 12 from the right");
        assert!(h.state().tags.rect("notice-close-2").is_some(), "the second has its own close");
    }

    /// A full queue of notices that stay until closed drops none of them: the oldest failure is
    /// still there to be read once the newer ones are closed.
    #[test]
    fn a_notice_that_stays_is_never_dropped_from_a_full_queue() {
        let (mut h, _tx, _home) = window();
        for i in 0..MAX_NOTICES + 2 {
            h.state_mut().post(Notice::new(Kind::Error, format!("failed {i}")).stays());
        }
        let texts: Vec<String> = h.state().view.notices.iter().map(|n| n.text.to_string()).collect();
        assert_eq!(texts.len(), MAX_NOTICES + 2, "none dropped: {texts:?}");
        assert_eq!(texts.first().map(String::as_str), Some("failed 0"), "the oldest failure kept");
    }

    /// OPEN acts on the connection its notice came from: with that connection no longer the
    /// open one, the notice loses it; an action bound to no connection stays.
    #[test]
    fn an_action_bound_to_a_connection_goes_when_that_connection_is_not_open() {
        let (mut h, _tx, _home) = window();
        h.state_mut().post(with_action("Imported into the new database shop_2.").on(ConnectionId(99)));
        h.state_mut().post(with_action("Exported 3 rows to orders.csv."));
        until_shown(&mut h);
        assert!(h.state().tags.rect("notice-action").is_none(), "connection 99 is not open: no OPEN");
        assert_eq!(h.state().tags.value("notice-action-2"), Some(&json!("Open folder")), "an action bound to none stays");
    }

    /// OPEN acts on the connection the import ran on, whichever is active when it ends: its
    /// params name that connection; an import on another engine, or into a table, has none, and
    /// one whose connection is not known has none either.
    #[test]
    fn open_after_a_new_database_names_the_imports_own_connection() {
        use dbee_config::DbKind;
        let kind = |c: ConnectionId| match c.0 {
            2 => Some(DbKind::Postgres),
            3 => Some(DbKind::MySql),
            4 => Some(DbKind::Sqlite),
            _ => None,
        };
        let made: Result<Json, EngineError> = Ok(json!({ "database": "shop_2" }));
        let new = |c: Json| json!({ "connection": c, "path": "/tmp/shop.dump" });
        assert_eq!(
            open_after("database.import", &new(json!(2)), &made, kind),
            Some((ConnectionId(2), json!({ "connection": 2, "database": "shop_2" }))),
            "bound to connection 2"
        );
        assert_eq!(open_after("database.import", &new(json!(3)), &made, kind), None, "MySQL: no OPEN");
        let file: Result<Json, EngineError> = Ok(json!({ "database": null, "file": "/home/k/copy.sqlite" }));
        assert_eq!(
            open_after("database.import", &new(json!(4)), &file, kind),
            Some((ConnectionId(4), json!({ "connection": 4, "database": "/home/k/copy.sqlite" }))),
            "SQLite: OPEN opens the new file"
        );
        assert_eq!(open_after("database.import", &new(Json::Null), &made, kind), None, "no connection named: no OPEN");
        assert_eq!(open_after("database.import", &new(json!(9)), &made, kind), None, "a connection no longer open: no OPEN");
    }

    /// A database export's job that ends with `toolMissing` or `toolRefused` posts a notice whose
    /// one action is REOPEN, back to the dialog it was sent from: the failure's notice has no
    /// other action (DETAILS is a tool's command line and output, and no tool ran), so REOPEN,
    /// drawn only where no other action is, is never left out.
    #[test]
    fn a_late_tool_missing_or_refused_has_reopen() {
        let (mut h, _tx, _home) = window();
        let dialog = json!({ "connection": 1, "database": "shop", "tables": [], "tool": null, "family": "postgres", "toolName": "pg_dump",
                             "suggested": null, "folder": "/tmp", "needsTool17": false });
        let missing = json!({ "family": "postgres", "needs": { "tool": "pg_dump", "atLeast": "18" }, "chosen": null, "found": [],
                              "install": null, "sandboxed": false, "refusal": null, "formats": [], "tlsNote": null });
        let refused = json!({ "why": { "code": "verifyFullWithoutCa", "message": "pg_dump 15.4 can't check the server's certificate without a CA file." },
                              "whatToDo": { "code": "setCaFile", "message": "Set a CA file in the connection." } });
        for (job, code, data) in [(JobId(40), "toolMissing", missing), (JobId(41), "toolRefused", refused)] {
            let app = h.state_mut();
            let form =
                crate::database_dialogs::DatabaseForm::new(&dialog, Some(dbee_config::DbKind::Postgres), ("Shop", "PostgreSQL 18.7"), "shop", None);
            app.view.sent_database = Some((job, Box::new(form)));
            let e = EngineError::Db { code, message: "m".into(), data };
            app.outcome("database.export", json!({ "connection": 1, "database": "shop", "path": "/tmp/shop.dump" }), Origin::Menu, Some(job), Err(e));
            let notice = app.view.notices.back().unwrap_or_else(|| panic!("{code}: a notice"));
            let action = notice.action.as_ref().map(|a| (a.label.as_str(), a.command, a.params.clone()));
            let reopen = json!({ "dialog": true, "connection": 1, "database": "shop" });
            assert_eq!(action, Some(("Reopen", "database.export", reopen)), "{code}: the database the export named");
            assert_eq!(notice.on, Some(ConnectionId(1)), "{code}: on the export's connection");
            assert!(app.view.told_database.is_some(), "{code}: the form is kept for REOPEN");
        }
    }

    /// REOPEN clicked while another dialog is open does nothing, as DETAILS is busy then: the
    /// dialog stays as it is, the notice stays for once it is closed, and why is said as DETAILS
    /// says it.
    #[test]
    fn reopen_does_nothing_while_another_dialog_is_open() {
        let (mut h, tx, _home) = window();
        h.state_mut().run(crate::output_dialog::SHOW_OUTPUT, json!({ "title": "Output", "output": "a line" })).unwrap();
        frame(&mut h);
        let failed = "dbee can't find pg_dump any more. No file was written.";
        let reopen = json!({ "dialog": true, "connection": 1 });
        h.state_mut().post(Notice::new(Kind::Error, failed).stays().action("Reopen", "database.export", reopen));
        until_shown(&mut h);
        click(&mut h, &tx, "notice-action");
        frame(&mut h);
        assert!(matches!(h.state().view.dialog, Some(Dialog::Output(_))), "the open dialog stays");
        let texts: Vec<String> = h.state().view.notices.iter().map(|n| n.text.to_string()).collect();
        assert_eq!(texts, [failed, "Another dialog is open: close it first."], "REOPEN stays for later, and why it did nothing is said");
    }

    /// A read of FILE that fails once its dialog is gone (cancelled, or another dialog open)
    /// says nothing: nobody asked for it any more.
    #[test]
    fn a_file_read_for_a_dialog_that_has_gone_says_nothing() {
        let (mut h, _tx, _home) = window();
        let app = h.state_mut();
        let failed = EngineError::Db { code: "file", message: "dbee can't read ~/gone.sql: no such file.".into(), data: json!({}) };
        for dialog in [None, Some(Dialog::Requested { name: "export" })] {
            app.view.dialog = dialog;
            let read = json!({ "connection": 1, "path": "/tmp/gone.sql" });
            app.outcome("database.inspectFile", read, Origin::Menu, Some(JobId(12)), Err(failed.clone()));
            assert!(app.view.notices.is_empty(), "{:?}", app.view.notices.back().map(|n| n.text.to_string()));
        }
    }

    /// The form a late failure kept comes back for its own database only: Export database… asked
    /// for another database of the same connection opens that database's form.
    #[test]
    fn a_kept_export_form_is_shown_for_its_own_database_only() {
        let (mut h, _tx, home) = window_with_drivers(egui::vec2(1000.0, 700.0));
        let file = Some(home.home.join("crm.sqlite"));
        let config = dbee_config::ConnectionConfig { name: "Crm".into(), kind: dbee_config::DbKind::Sqlite, file, ..Default::default() };
        let app = h.state_mut();
        app.session.run_blocking("connection.open", json!({ "config": config, "createFile": true }), Duration::from_secs(30)).unwrap();
        let connection = app.session.state().connections[0].id.0;
        let kept = json!({ "connection": connection, "database": "shop", "suggested": "kept-shop.dump", "folder": home.home });
        let form = crate::database_dialogs::DatabaseForm::new(&kept, Some(dbee_config::DbKind::Sqlite), ("Crm", "SQLite"), "shop", None);
        app.view.told_database = Some(Box::new(form));
        app.run("database.export", json!({ "dialog": true, "database": "crm" })).unwrap();
        frame(&mut h);
        frame(&mut h);
        let file = h.state().tags.value("dialog-file").cloned().unwrap_or_default();
        assert!(file.as_str().is_some_and(|f| f.contains("crm-") && !f.contains("kept-shop")), "crm's own form: {file}");
    }

    /// A new MySQL or MariaDB database is read into the tree of the connection the import ran
    /// on; a PostgreSQL or SQLite one is not (OPEN goes there), nor a failure.
    #[test]
    fn a_new_mysql_database_refreshes_the_imports_own_tree() {
        use dbee_config::DbKind;
        let kind = |c: ConnectionId| match c.0 {
            2 => Some(DbKind::Postgres),
            3 => Some(DbKind::MySql),
            5 => Some(DbKind::MariaDb),
            _ => None,
        };
        let made: Result<Json, EngineError> = Ok(json!({ "database": "shop_2" }));
        let new = |c: Json| json!({ "connection": c, "path": "/tmp/shop.sql", "name": "shop_2" });
        assert_eq!(refresh_after("database.import", &new(json!(3)), &made, kind), Some(json!({ "connection": 3 })), "MySQL");
        assert_eq!(refresh_after("database.import", &new(json!(5)), &made, kind), Some(json!({ "connection": 5 })), "MariaDB");
        assert_eq!(refresh_after("database.import", &new(json!(2)), &made, kind), None, "PostgreSQL: OPEN instead");
        assert_eq!(refresh_after("database.import", &new(json!(9)), &made, kind), None, "a connection no longer open");
        let failed: Result<Json, EngineError> = Err(EngineError::Busy("x".into()));
        assert_eq!(refresh_after("database.import", &new(json!(3)), &failed, kind), None, "a failure");
    }

    /// An older notice goes only for the same outcome: the same words with the same action and
    /// DETAILS. The same words for another folder, or with other DETAILS, are another outcome.
    #[test]
    fn only_the_same_outcome_replaces_an_older_notice() {
        let (mut h, _tx, _home) = window();
        let exported = |path: &str| {
            Notice::new(Kind::Success, "Exported 3 rows to orders.csv.".to_owned()).action("Open folder", "ui.showInFolder", json!({ "path": path }))
        };
        h.state_mut().post_afresh(exported("/a/orders.csv"));
        h.state_mut().post_afresh(exported("/b/orders.csv"));
        assert_eq!(h.state().view.notices.len(), 2, "two folders, two outcomes");
        h.state_mut().post_afresh(exported("/b/orders.csv"));
        assert_eq!(h.state().view.notices.len(), 2, "the same outcome again shows once");
        let failed =
            |details: &str| Notice::new(Kind::Error, "The export failed.".to_owned()).stays().details("ui.toggleValueWrap", json!({ "d": details }));
        h.state_mut().post_afresh(failed("one"));
        h.state_mut().post_afresh(failed("two"));
        let failures = h.state().view.notices.iter().filter(|n| n.text.to_string() == "The export failed.").count();
        assert_eq!(failures, 2, "other DETAILS, another outcome");
    }

    /// In an isolated run OPEN FOLDER shows only a file in the run's own folders; outside them it
    /// is refused and nothing is shown.
    #[test]
    fn show_in_folder_stays_inside_an_isolated_runs_folders() {
        let home = temp_home(None, None);
        let inside = home.home.join("files");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::write(inside.join("orders.csv"), "id\n").unwrap();
        let session = Session::new(SessionOptions {
            config_dir: Some(home.home.join("config")),
            allowed_dirs: Some(vec![inside.clone()]),
            ..SessionOptions::default()
        })
        .unwrap();
        let mut app = DbeeApp::new(session, None);
        assert!(app.run("ui.showInFolder", json!({ "path": inside.join("orders.csv") })).is_ok(), "inside: shown");
        let outside = home.home.join("config");
        std::fs::create_dir_all(&outside).unwrap();
        let r = app.run("ui.showInFolder", json!({ "path": outside.join("x.csv") }));
        assert!(r.is_err(), "outside the run's folders: refused, {r:?}");
        assert!(app.run("ui.showInFolder", json!({ "path": outside })).is_err(), "a folder outside: refused");
        assert_eq!(app.opened_folder(), Some(inside.join("orders.csv").as_path()), "nothing outside was shown");
    }

    /// The same export twice: its second notice shows as the newest, its time afresh, once.
    #[test]
    fn the_same_outcome_again_shows_afresh_as_the_newest() {
        let (mut h, _tx, _home) = window();
        h.state_mut().post_afresh(with_action("Exported 3 rows to orders.csv."));
        h.state_mut().notice(Kind::Success, "Copied 2 rows");
        until_shown(&mut h);
        assert!(h.state().view.notices.iter().all(|n| n.until.is_some()), "both clocks run");
        h.state_mut().post_afresh(with_action("Exported 3 rows to orders.csv."));
        let texts: Vec<String> = h.state().view.notices.iter().map(|n| n.text.to_string()).collect();
        assert_eq!(texts, ["Copied 2 rows", "Exported 3 rows to orders.csv."], "the second shows, newest, once");
        assert_eq!(h.state().view.notices.back().and_then(|n| n.until), None, "its time starts when it shows");
    }

    /// Notices that stay until closed fill the three toasts: a line above them says how many
    /// more wait, and goes when none does.
    #[test]
    fn a_line_says_how_many_notices_wait() {
        let (mut h, _tx, _home) = window();
        for i in 0..5 {
            h.state_mut().post(Notice::new(Kind::Error, format!("failed {i}")).stays());
        }
        until_shown(&mut h);
        assert_eq!(h.state().tags.value("notices-waiting"), Some(&json!("2 more waiting")));
        h.state_mut().view.notices.pop_back();
        frame(&mut h);
        assert_eq!(h.state().tags.value("notices-waiting"), Some(&json!("1 more waiting")));
        h.state_mut().view.notices.pop_back();
        frame(&mut h);
        assert_eq!(h.state().tags.value("notices-waiting"), None, "none waits");
    }

    /// Past the most kept, the oldest notice that stays goes, and the waiting line counts it:
    /// none goes unsaid.
    #[test]
    fn past_the_most_kept_a_dropped_notice_is_counted() {
        let (mut h, _tx, _home) = window();
        for i in 0..35 {
            h.state_mut().post(Notice::new(Kind::Error, format!("failed {i}")).stays());
        }
        assert_eq!(h.state().view.notices.len(), 32, "kept");
        assert_eq!(h.state().view.notices.front().map(|n| n.text.to_string()).as_deref(), Some("failed 3"));
        until_shown(&mut h);
        assert_eq!(h.state().tags.value("notices-waiting"), Some(&json!("29 more waiting, 3 older dropped")));
    }

    #[test]
    fn a_newer_toast_never_waits_behind_older_ones() {
        // The newest three show. A timed one pushed out is gone (its moment has passed); one that
        // stays until closed waits and comes back once there is room.
        let (mut h, _tx, _home) = window();
        h.state_mut().post(Notice::new(Kind::Error, "failed").stays());
        h.state_mut().notice(Kind::Success, "one");
        until_shown(&mut h);
        for text in ["two", "three"] {
            h.state_mut().notice(Kind::Success, text);
        }
        for _ in 0..3 {
            frame(&mut h);
        }
        assert_eq!(toasts_shown(&h), ["one", "two", "three"], "the newest three, the failure waiting");
        h.state_mut().notice(Kind::Success, "four");
        for _ in 0..3 {
            frame(&mut h);
        }
        assert_eq!(toasts_shown(&h), ["two", "three", "four"], "the newest shows at once");
        let texts: Vec<String> = h.state().view.notices.iter().map(|n| n.text.to_string()).collect();
        assert_eq!(texts, ["failed", "two", "three", "four"], "the timed one pushed out is gone, the failure kept");
        let now = h.ctx.input(|i| i.time);
        h.input_mut().time = Some(now + 60.0);
        for _ in 0..3 {
            frame(&mut h);
        }
        assert_eq!(toasts_shown(&h), ["failed"], "the failure back once the others have gone");
    }

    #[test]
    fn closing_the_second_toast_leaves_the_others() {
        let (mut h, tx, _home) = window();
        for text in ["one", "two", "three"] {
            h.state_mut().notice(Kind::Success, text);
        }
        until_shown(&mut h);
        let (req, reply) = ControlRequest::new("ui.click", json!({ "id": "notice-close-2" }));
        tx.send(req).unwrap();
        let mut answer = None;
        for _ in 0..10 {
            frame(&mut h);
            if let Ok(r) = reply.try_recv() {
                answer = Some(r);
                break;
            }
        }
        assert_eq!(answer.map(|a| a["ok"].clone()), Some(json!(true)), "the close was clicked");
        frame(&mut h);
        let texts: Vec<String> = h.state().view.notices.iter().map(|n| n.text.to_string()).collect();
        assert_eq!(texts, ["one", "three"], "the second alone is gone");
        assert_eq!(toasts_shown(&h), ["one", "three"]);
    }

    #[test]
    fn a_long_notice_wraps() {
        // Review Focus 4: a long text wraps inside the toast, which stays at most 480 wide and
        // 12 from the window's right edge, and grows by its lines.
        let long = "The theme is set for now, but it couldn't be saved in /home/someone/.config/dbee/settings.json (Permission denied): \
                    check that you can write to /home/someone/.config/dbee.";
        let (mut h, _tx, _home) = window();
        h.state_mut().notice(Kind::Error, long);
        until_shown(&mut h);
        let toast = h.state().tags.rect("notice").unwrap_or(egui::Rect::NOTHING);
        assert!(toast.width() <= 480.0 + 0.5 && toast.width() > 420.0, "at most 480 wide, the words filling it: {toast:?}");
        assert_eq!(toast.right(), 1000.0 - 12.0, "12 from the right: {toast:?}");
        let words = h.output().shapes.iter().find_map(|c| match &c.shape {
            egui::Shape::Text(t) if t.galley.text() == long => Some((t.galley.rows.len(), t.galley.rect.translate(t.pos.to_vec2()))),
            _ => None,
        });
        let (rows, at) = words.unwrap_or_else(|| panic!("the words drawn"));
        assert!(rows >= 2, "wrapped: {rows} lines");
        assert!(toast.contains_rect(at), "inside the toast: {at:?} in {toast:?}");
        assert!(toast.height() > 44.0, "taller than one line's 44: {toast:?}");
    }

    #[test]
    fn numbers_and_paths_in_toasts_are_mono() {
        // The names, paths and numbers dbee puts in a toast's words are drawn in
        // `data` as written, the rest in `body`; the `notice` tag still says it all as plain words.
        use crate::theme::Text::{Body, Data};
        let (_, _, home) = window();
        let folder = home.home.join("Settings-Is-A-File");
        std::fs::write(&folder, "").unwrap();
        let file = folder.join("settings.json");
        let cases: [(&str, Box<dyn Fn(&mut DbeeApp)>); 4] = [
            ("copied", Box::new(|app| app.notice_again(Kind::Success, crate::ui_commands::copied_notice(1_250)))),
            ("pasted", Box::new(|app| app.notice(Kind::Error, crate::editors::pasted_too_large(3 * 1024 * 1024)))),
            ("too large", Box::new(|app| app.notice(Kind::Error, crate::editors::too_large(2 * 1024 * 1024)))),
            (
                "theme",
                Box::new(move |app| {
                    app.settings_dir = Some(folder.clone());
                    app.choose_theme(dbee_config::ThemeChoice::Light);
                }),
            ),
        ];
        for (case, push) in cases {
            let (mut h, _tx, _home) = window();
            push(h.state_mut());
            until_shown(&mut h);
            let whole = h.state().tags.value("notice").and_then(Json::as_str).unwrap_or_else(|| panic!("{case}: the notice")).to_owned();
            let drawn = crate::components::sections(&h.output().shapes, &whole);
            let colour = drawn.first().map(|(_, _, c)| *c);
            assert!(drawn.iter().all(|(_, _, c)| Some(*c) == colour), "{case}: one colour: {drawn:?}");
            let got: Vec<(&str, egui::FontId)> = drawn.iter().map(|(w, f, _)| (w.as_str(), f.clone())).collect();
            let names: Vec<&str> = got.iter().filter(|(_, f)| *f == Data.font()).map(|(w, _)| *w).collect();
            assert!(got.iter().all(|(_, f)| *f == Data.font() || *f == Body.font()), "{case}: only body and data: {got:?}");
            let shown = file.display().to_string();
            let want: Vec<&str> = match case {
                "copied" => vec!["1,250"],
                "pasted" => vec!["3.0 MiB", "32 KiB"],
                "too large" => vec!["2.0 MiB", "32 KiB"],
                _ => vec![shown.as_str(), shown.strip_suffix("/settings.json").unwrap_or_default()],
            };
            assert_eq!(names, want, "{case}: the names in data: {got:?}");
            assert_eq!(got.iter().map(|(w, _)| *w).collect::<String>(), whole, "{case}: every word drawn, as tagged");
        }
    }

    #[test]
    fn a_query_runs_errors_on_its_tab_show_in_the_card_only() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..SessionOptions::default() }).unwrap();
        let mut app = DbeeApp::new(session, None);
        let shown = |app: &DbeeApp| app.view.notices.iter().map(|n| n.text.to_string()).collect::<Vec<_>>();
        let db = |code, message: &str, data| EngineError::Db { code, message: message.into(), data };
        // The engine records these on the tab (their data names the statement): the card shows them.
        let server = db("server", "column \"nope\" does not exist", json!({ "serverCode": "42703", "position": 7, "statement": 0 }));
        app.outcome("query.run", json!({}), Origin::Menu, Some(JobId(3)), Err(server));
        let cancelled = db("cancelled", "the statement was cancelled", json!({ "position": null, "statement": 1 }));
        app.outcome("query.run", json!({}), Origin::Menu, Some(JobId(4)), Err(cancelled));
        let gone = db("connectionLost", "the query connection was lost", json!({ "position": null, "statement": 0 }));
        app.outcome("query.run", json!({}), Origin::Menu, None, Err(gone));
        assert_eq!(shown(&app), Vec::<String>::new());
        // Not on the tab: a lost browse connection, nothing to run.
        app.outcome(
            "query.run",
            json!({}),
            Origin::Menu,
            None,
            Err(db("connectionLost", "connection lost", json!({ "action": "connection.reconnect" }))),
        );
        let nothing = EngineError::Disabled { id: "query.run".into(), why: "there is no statement to run".into() };
        app.outcome("query.run", json!({}), Origin::Menu, None, Err(nothing));
        let notices = shown(&app);
        assert_eq!(notices, ["Connection lost.", "There is no statement to run."]);
    }

    #[test]
    fn a_notice_gives_the_reason_alone_as_a_sentence() {
        let disabled = |why: &str| EngineError::Disabled { id: "edit.apply".into(), why: why.into() };
        assert_eq!(notice_text(&disabled("no staged changes")), "No staged changes.");
        assert_eq!(notice_text(&disabled("connection lost — reconnect")), "Connection lost — reconnect.");
        assert_eq!(notice_text(&disabled("This row is marked for deletion.")), "This row is marked for deletion.", "one period");
        assert_eq!(notice_text(&disabled("éclair? ")), "Éclair?");
        assert_eq!(notice_text(&disabled("")), "");
        assert_eq!(notice_text(&EngineError::Busy("a query is running in Query 1".into())), "A query is running in Query 1.");
        let bad = EngineError::BadParams { id: "cell.edit".into(), msg: "`value` must be text or null".into() };
        assert_eq!(notice_text(&bad), "`value` must be text or null.");
        // Every other error reads as its own text, as a sentence; Display keeps the command for the
        // control channel.
        let db = EngineError::Db { code: "server", message: "duplicate key (SQLSTATE 23505)".into(), data: json!({}) };
        assert_eq!(notice_text(&db), "Duplicate key (SQLSTATE 23505).");
        let lost = EngineError::Db { code: "connectionLost", message: "the connection was lost".into(), data: json!({}) };
        assert_eq!(notice_text(&lost), "The connection was lost.");
        assert_eq!(notice_text(&EngineError::Timeout), sentence(&EngineError::Timeout.to_string()));
        assert_eq!(disabled("no staged changes").to_string(), "`edit.apply` cannot run now: no staged changes");
    }

    #[test]
    fn ui_commands_run_through_run() {
        let home = temp_home(None, None);
        let session = Session::new(SessionOptions { config_dir: Some(home.home.join("config")), ..SessionOptions::default() }).unwrap();
        let mut app = DbeeApp::new(session, None);
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| app.ui(ui)).drop_without_applying_deltas();
        ctx.run_ui(egui::RawInput::default(), |ui| app.ui(ui)).drop_without_applying_deltas();
        assert_eq!(app.frames(), 1, "the first frame only sets the theme");
        assert!(!app.session().busy());
        // A UI command runs through `run`, like the panels' clicks.
        assert_eq!(app.run("ui.toggleValuePanel", json!({})).unwrap(), Outcome::Done(json!({ "visible": false })));
        assert!(app.run("no.such", json!({})).is_err());
    }
}
