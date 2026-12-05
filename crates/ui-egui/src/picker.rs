//! The window's file picker: rfd runs on a thread of its own and sends the chosen path back over
//! a channel, so the UI thread never waits for it. One picker at a time for the whole window.
//!
//! A picker's answer goes to its target ([`Target`]): a field of the connection form (CHOOSE for
//! the SSH key and for the CA file, CHOOSE and NEW FILE for a database file), or a screen that
//! asked with [`open`] (a file to save or to open, a folder, a tool's binary) and holds the
//! ticket it got. A screen takes its answer with [`Pickers::take`] in the frame it arrives;
//! one nobody takes (its dialog closed meanwhile) is dropped at the frame's end. A database
//! file's pickers list the type's extensions first, then all files; NEW FILE is a save dialog,
//! and the file it names is made by the next test or connect.
//!
//! "Stop" only stops waiting in the form; the picker's answer still lands when it comes, unless
//! the form shows another connection by then. Notes about a picker (one is already open, none
//! could open, it stopped without an answer) go to the form's message slot, so the rows keep
//! showing what they show; a screen gets the same words from [`said`].

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use dbee_config::Settings;

use crate::automation::Tags;
use crate::conn_form::Auth;
use crate::connections::{ConnScreen, Message};

/// A picker that answers "nothing" faster than this most likely never showed (no portal, no
/// zenity): a person takes longer to cancel one.
const PICKER_GAVE_UP: Duration = Duration::from_millis(800);

/// What the form says when a picker gave nothing back that fast (Linux and the BSDs).
pub(crate) const NO_PICKER: &str = "No file chosen. If no file picker appeared, dbee needs xdg-desktop-portal or zenity to show one.";

/// Which field a file picker fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pick {
    Key,
    Ca,
    /// A database file to open.
    File,
    /// A database file to make.
    NewFile,
}

/// The filter that lists every file.
const ALL_FILES: &[&str] = &["*"];

/// What a picker asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Wanted {
    /// A file to open (an import's file, a tool's binary).
    Open,
    /// A file to make, named `name` to start with (an export's FILE).
    Save { name: String },
    /// A folder (an export of several tables).
    #[expect(dead_code, reason = "the export of several tables asks for one (ui-work S4)")]
    Folder,
}

/// What a picker shows: its title, what it asks for, the folder it starts in, and named
/// extension lists, the first shown first.
#[derive(Clone, Debug)]
pub(crate) struct Ask {
    pub title: &'static str,
    pub wanted: Wanted,
    pub dir: Option<PathBuf>,
    pub filters: Vec<(String, &'static [&'static str])>,
}

/// Who a picker's answer is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// A field of the connection form, for the connection it showed then (its generation).
    Form { pick: Pick, generation: u64 },
    /// A screen that asked with [`open`]: the ticket it got.
    Screen(u64),
}

/// The window's picker, the answer that came this frame for a screen, and the next ticket.
#[derive(Debug, Default)]
pub(crate) struct Pickers {
    pub open: Option<Picker>,
    arrived: Option<(u64, Answer)>,
    tickets: u64,
}

impl Pickers {
    /// The answer for `ticket`, when it came this frame.
    #[cfg_attr(not(test), expect(dead_code, reason = "the export and import screens take these (ui-work S2, S4, S6, S10, S17)"))]
    pub(crate) fn take(&mut self, ticket: u64) -> Option<Answer> {
        match self.arrived.take() {
            Some((t, answer)) if t == ticket => Some(answer),
            other => {
                self.arrived = other;
                None
            }
        }
    }

    /// The frame is drawn: an answer no screen took is for one that closed, and goes.
    pub(crate) fn end_frame(&mut self) {
        self.arrived = None;
    }
}

/// A file picker running on its own thread.
#[derive(Debug)]
pub(crate) struct Picker {
    pub target: Target,
    /// Its title, as `picker-waiting` says it.
    pub title: &'static str,
    /// The user stopped waiting; the answer still lands if it comes.
    pub stopped: bool,
    rx: Receiver<Option<PathBuf>>,
    started: Instant,
}

/// A picker's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Picked(PathBuf),
    /// Nothing chosen; `quick` when it came back too fast for a person to have cancelled.
    Nothing {
        quick: bool,
    },
    /// The thread ended without answering.
    Failed,
}

impl Picker {
    /// Opens the picker `ask` describes on its own thread.
    fn spawn(target: Target, ask: Ask, ctx: &egui::Context) -> Result<Picker, String> {
        let title = ask.title;
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        std::thread::Builder::new()
            .name("dbee-file-picker".into())
            .spawn(move || {
                let mut dialog = rfd::FileDialog::new().set_title(ask.title);
                if let Some(dir) = ask.dir.filter(|d| d.is_dir()) {
                    dialog = dialog.set_directory(dir);
                }
                for (name, extensions) in &ask.filters {
                    dialog = dialog.add_filter(name, extensions);
                }
                let _ = tx.send(match ask.wanted {
                    Wanted::Open => dialog.pick_file(),
                    Wanted::Save { name } if name.is_empty() => dialog.save_file(),
                    Wanted::Save { name } => dialog.set_file_name(name).save_file(),
                    Wanted::Folder => dialog.pick_folder(),
                });
                repaint.request_repaint();
            })
            .map_err(|e| e.to_string())?;
        Ok(Picker { target, title, stopped: false, rx, started: Instant::now() })
    }

    /// A picker whose answer the test sends.
    #[cfg(test)]
    pub(crate) fn for_test(target: Target, title: &'static str) -> (std::sync::mpsc::Sender<Option<PathBuf>>, Picker) {
        let (tx, rx) = std::sync::mpsc::channel();
        (tx, Picker { target, title, stopped: false, rx, started: Instant::now() })
    }

    /// Its answer, once it has one.
    fn answer(&self) -> Option<Answer> {
        match self.rx.try_recv() {
            Err(TryRecvError::Empty) => None,
            Ok(Some(path)) => Some(Answer::Picked(path)),
            Ok(None) => Some(Answer::Nothing { quick: self.started.elapsed() < PICKER_GAVE_UP }),
            Err(TryRecvError::Disconnected) => Some(Answer::Failed),
        }
    }
}

/// What to say about `answer`, when there is something to say: [`NO_PICKER`] when nothing came
/// back too fast for a person (Linux and the BSDs; rfd says "nothing" for a cancel too, so this
/// claims no failure), or that the picker stopped without an answer.
pub(crate) fn said(answer: &Answer) -> Option<&'static str> {
    match answer {
        Answer::Nothing { quick: true } if cfg!(not(any(target_os = "macos", target_os = "windows"))) => Some(NO_PICKER),
        Answer::Failed => Some(FAILED),
        _ => None,
    }
}

/// What is said when a picker's thread ended without answering.
const FAILED: &str = "The file picker stopped without an answer.";
/// What is said when a picker is asked for while one is open.
const ALREADY_OPEN: &str = "A file picker is already open: choose a file there, or close it first.";

fn note(text: impl Into<String>) -> Option<Message> {
    Some(Message::note(text))
}

/// Takes the window's picker's answer, if it has one, to its target (step 5 of the frame, before
/// drawing): into the form, or held this frame for the screen that has its ticket. While it
/// waits, the window polls it a few times a second.
pub(crate) fn poll(pickers: &mut Pickers, conn: &mut ConnScreen, ctx: &egui::Context) {
    let Some(p) = &pickers.open else { return };
    let Some(answer) = p.answer() else {
        ctx.request_repaint_after(Duration::from_millis(250));
        return;
    };
    let (target, stopped) = (p.target, p.stopped);
    pickers.open = None;
    conn.waiting = None;
    match target {
        // An answer for a connection the form no longer shows is dropped.
        Target::Form { generation, .. } if generation != conn.generation => {}
        Target::Form { pick, .. } => {
            if let Answer::Picked(path) = &answer {
                let path = path.clone();
                match pick {
                    Pick::Key => {
                        conn.form.ssh_key = Some(path);
                        conn.form.ssh_auth = Auth::Key;
                    }
                    Pick::Ca => conn.form.ca_file = Some(path),
                    Pick::File | Pick::NewFile => {
                        conn.form.file = Some(path);
                        conn.form.create_file = pick == Pick::NewFile;
                    }
                }
            }
            // Once the user stopped waiting, nothing is said about it.
            if let Some(words) = said(&answer).filter(|_| !stopped) {
                conn.message = note(words);
            }
        }
        Target::Screen(ticket) => pickers.arrived = Some((ticket, answer)),
    }
}

/// Opens the picker `ask` describes for a screen, unless one is open already; the ticket its
/// answer comes with ([`Pickers::take`]), or what to say instead.
#[cfg_attr(not(test), expect(dead_code, reason = "the export and import screens open these (ui-work S2, S4, S6, S10, S17)"))]
pub(crate) fn open(pickers: &mut Pickers, ask: Ask, ctx: &egui::Context) -> Result<u64, String> {
    if pickers.open.is_some() {
        return Err(ALREADY_OPEN.to_owned());
    }
    pickers.tickets = pickers.tickets.wrapping_add(1);
    let ticket = pickers.tickets;
    let p = Picker::spawn(Target::Screen(ticket), ask, ctx).map_err(|e| format!("The file picker could not be started: {e}"))?;
    pickers.open = Some(p);
    Ok(ticket)
}

/// Lists the picker the window waits for as `picker-waiting` (value: its title).
pub(crate) fn tag(pickers: &Pickers, tags: &mut Tags) {
    if let Some(p) = &pickers.open {
        tags.fact("picker-waiting", p.title);
    }
}

/// Opens a file picker for the form's `target`, unless one is open already (then the form says
/// so).
pub(crate) fn start(pickers: &mut Pickers, conn: &mut ConnScreen, target: Pick, ctx: &egui::Context) {
    if pickers.open.is_some() {
        conn.message = note(ALREADY_OPEN);
        return;
    }
    let ssh_dir = dbee_config::home_dir().map(|h| h.join(".ssh"));
    let folder_of = |path: Option<&Path>| path.and_then(Path::parent).map(Path::to_path_buf).or_else(dbee_config::home_dir);
    let open = |title, dir| Ask { title, wanted: Wanted::Open, dir, filters: Vec::new() };
    let ask = match target {
        // ~/.ssh, or the folder of the key the login uses when there is no ~/.ssh.
        Pick::Key => open(
            "Choose an SSH key",
            ssh_dir.filter(|d| d.is_dir()).or_else(|| conn.key.path.as_deref().and_then(Path::parent).map(Path::to_path_buf)),
        ),
        Pick::Ca => open("Choose a CA certificate", folder_of(conn.form.ca_file.as_deref())),
        Pick::File | Pick::NewFile => {
            let kind = conn.form.kind;
            let mut filters = Vec::new();
            if let Settings::File { extensions } = kind.info().settings {
                filters.push((format!("{} files", kind.label()), extensions));
            }
            filters.push(("All files".to_string(), ALL_FILES));
            let dir = folder_of(conn.form.file.as_deref());
            match target {
                Pick::NewFile => Ask { title: "New database file", wanted: Wanted::Save { name: String::new() }, dir, filters },
                _ => Ask { title: "Choose a database file", wanted: Wanted::Open, dir, filters },
            }
        }
    };
    match Picker::spawn(Target::Form { pick: target, generation: conn.generation }, ask, ctx) {
        Ok(p) => {
            pickers.open = Some(p);
            conn.waiting = Some(target);
        }
        Err(e) => conn.message = note(format!("The file picker could not be started: {e}")),
    }
}

/// Stops waiting for the form's picker; its answer still lands when it comes.
pub(crate) fn stop(pickers: &mut Pickers, conn: &mut ConnScreen) {
    if let Some(p) = pickers.open.as_mut().filter(|p| matches!(p.target, Target::Form { .. })) {
        p.stopped = true;
        conn.waiting = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen_ask() -> Ask {
        Ask { title: "Export table", wanted: Wanted::Save { name: "orders-2026-12-05-1432.csv".into() }, dir: None, filters: Vec::new() }
    }

    #[test]
    fn each_target_gets_its_own_answer() {
        let ctx = egui::Context::default();
        let mut conn = ConnScreen::new(false);
        let mut pickers = Pickers::default();
        // A screen's: held for its ticket this frame, the form untouched.
        let (tx, p) = Picker::for_test(Target::Screen(7), "Export table");
        pickers.open = Some(p);
        tx.send(Some(PathBuf::from("/d/orders.csv"))).unwrap();
        poll(&mut pickers, &mut conn, &ctx);
        assert!(pickers.open.is_none() && conn.form.file.is_none() && conn.message.is_none(), "the form untouched");
        assert_eq!(pickers.take(8), None, "not another ticket's");
        assert_eq!(pickers.take(7), Some(Answer::Picked(PathBuf::from("/d/orders.csv"))), "its own");
        assert_eq!(pickers.take(7), None, "taken once");
        // The form's: into its field, nothing held for a screen.
        let (tx, p) = Picker::for_test(Target::Form { pick: Pick::Ca, generation: conn.generation }, "Choose a CA certificate");
        pickers.open = Some(p);
        tx.send(Some(PathBuf::from("/k/ca.pem"))).unwrap();
        poll(&mut pickers, &mut conn, &ctx);
        assert_eq!(conn.form.ca_file, Some(PathBuf::from("/k/ca.pem")));
        assert_eq!(pickers.take(7), None);
    }

    #[test]
    fn a_late_answer_for_a_closed_target_is_dropped() {
        // Its dialog closed while the picker was open: no screen takes the answer in the frame
        // it arrives, and it goes at the frame's end.
        let ctx = egui::Context::default();
        let mut conn = ConnScreen::new(false);
        let mut pickers = Pickers::default();
        let (tx, p) = Picker::for_test(Target::Screen(3), "Export table");
        pickers.open = Some(p);
        tx.send(Some(PathBuf::from("/d/orders.csv"))).unwrap();
        poll(&mut pickers, &mut conn, &ctx);
        pickers.end_frame();
        assert_eq!(pickers.take(3), None, "dropped");
    }

    #[test]
    fn a_fast_empty_answer_says_no_picker() {
        let quick = said(&Answer::Nothing { quick: true });
        if cfg!(not(any(target_os = "macos", target_os = "windows"))) {
            assert_eq!(quick, Some(NO_PICKER));
        }
        assert_eq!(said(&Answer::Nothing { quick: false }), None, "a person cancelled");
        assert_eq!(said(&Answer::Failed), Some(FAILED));
        assert_eq!(said(&Answer::Picked(PathBuf::from("/d/x"))), None);
    }

    #[test]
    fn one_picker_at_a_time_for_the_window() {
        // The form's picker open: a screen's is refused with the form's words, and no thread starts.
        let ctx = egui::Context::default();
        let mut pickers = Pickers::default();
        let (_tx, p) = Picker::for_test(Target::Form { pick: Pick::Key, generation: 0 }, "Choose an SSH key");
        pickers.open = Some(p);
        assert_eq!(open(&mut pickers, screen_ask(), &ctx), Err(ALREADY_OPEN.to_owned()));
        assert!(matches!(pickers.open.as_ref().map(|p| p.target), Some(Target::Form { pick: Pick::Key, .. })), "the form's still open");
    }

    #[test]
    fn the_picker_waited_for_is_listed_with_its_title() {
        let mut pickers = Pickers::default();
        let mut tags = Tags::default();
        tags.begin_frame();
        tag(&pickers, &mut tags);
        assert_eq!(tags.value("picker-waiting"), None, "none open");
        let (_tx, p) = Picker::for_test(Target::Screen(1), "Export table");
        pickers.open = Some(p);
        tags.begin_frame();
        tag(&pickers, &mut tags);
        assert_eq!(tags.value("picker-waiting"), Some(&serde_json::json!("Export table")));
        assert!(tags.hidden("picker-waiting"), "no widget of the window's");
    }
}
