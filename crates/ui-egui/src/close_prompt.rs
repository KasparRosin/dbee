//! The one question a disconnect, a quit or a tab's close asks: every loss the close would cost,
//! in one prompt, and nothing stopped before the answer.
//!
//! An unconfirmed close answers `needsConfirm` with `what: "closeLoses"` and the engine's
//! [`Loss`] list; [`prompt`] words it:
//! - with a transaction among the losses, the transaction is the question: `Commit the
//!   transaction?` with COMMIT and ROLLBACK, or `Roll back the transaction?` with ROLLBACK only
//!   when it failed, its state is unknown, or a query still runs in it. Its sentence comes first;
//! - else `Disconnect anyway?` with DISCONNECT ANYWAY, `Quit anyway?` with QUIT ANYWAY, or for a
//!   tab `Close anyway?` with CLOSE ANYWAY;
//! - the body then says, in this order, the running transfer and what stopping it leaves, then
//!   the query text and staged changes that will be lost.
//!
//! The answer covers exactly the losses the prompt showed: the close runs again with the
//! question's `confirm` and, with a transaction, `end`. A disconnect is never forced: a close that
//! finds a loss the answer did not cover asks again.

use dbee_engine::TransactionState;
use dbee_engine::cmd::connection::Loss;
use dbee_engine::transfers::TransferKind;

use crate::theme::Words;

/// What the close that asks closes: the connection, the app, or one tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closing {
    Disconnect,
    Quit,
    Tab,
}

impl Closing {
    /// The start of the sentence of what the close stops: `Disconnecting stops it, …`.
    fn doing(self) -> &'static str {
        match self {
            Closing::Disconnect => "Disconnecting",
            Closing::Quit => "Quitting",
            Closing::Tab => "Closing the tab",
        }
    }

    /// The title and the button of the question when the close loses something.
    fn anyway(self) -> (&'static str, &'static str) {
        match self {
            Closing::Disconnect => ("Disconnect anyway?", "Disconnect anyway"),
            Closing::Quit => ("Quit anyway?", "Quit anyway"),
            Closing::Tab => ("Close anyway?", "Close anyway"),
        }
    }

    /// The title and the button of the question when nothing is left to lose.
    fn plainly(self) -> (&'static str, &'static str) {
        match self {
            Closing::Disconnect => ("Disconnect?", "Disconnect"),
            Closing::Quit => ("Quit?", "Quit"),
            Closing::Tab => ("Close the tab?", "Close"),
        }
    }
}

/// The kind of a running transfer as a [`Loss`] names it; `None` for a kind this window does not
/// know.
fn transfer_kind(kind: &str) -> Option<TransferKind> {
    [TransferKind::Export, TransferKind::Import, TransferKind::DatabaseExport, TransferKind::DatabaseImport].into_iter().find(|k| k.id() == kind)
}

/// A transaction's state as a [`Loss`] names it.
fn transaction_state(state: &str) -> TransactionState {
    match state {
        "open" => TransactionState::Open,
        "failed" => TransactionState::Failed,
        _ => TransactionState::Unknown,
    }
}

/// A file's name, without its folder.
fn file_name(path: &std::path::Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// A name the engine gave, when it is one.
fn named(name: Option<&String>) -> Option<&str> {
    name.map(|n| n.trim()).filter(|n| !n.is_empty())
}

/// What a button of the prompt answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Commit the transaction, then close; every other loss accepted.
    Commit,
    /// Roll the transaction back, then close; every other loss accepted.
    Rollback,
    /// Close, every loss accepted.
    Accept,
    /// Close: nothing is lost now.
    Close,
}

/// The prompt for a list of losses: its title, its text, and its buttons besides CANCEL (the
/// main one first: its label, its automation id, its answer).
#[derive(Clone, Debug, PartialEq)]
pub struct Prompt {
    pub title: &'static str,
    pub text: Words,
    pub buttons: Vec<(&'static str, &'static str, Answer)>,
}

/// The one question for `losses` when the user disconnects, quits or closes a tab (`closing`);
/// `None` when the close loses nothing.
pub fn prompt(losses: &[Loss], closing: Closing) -> Option<Prompt> {
    if losses.is_empty() {
        return None;
    }
    let doing = closing.doing();
    let mut sentences: Vec<Words> = Vec::new();
    let transaction = losses.iter().find_map(|l| match l {
        Loss::OpenTransaction { state, name, running, .. } => {
            Some((transaction_state(state), name.trim(), running.as_ref().map(|r| r.title.as_str())))
        }
        _ => None,
    });
    if let Some((state, name, running)) = transaction {
        sentences.push(match (running, state) {
            (Some(run), _) => Words::default()
                .name(run)
                .plain(" is still running in the transaction on ")
                .name(name)
                .plain(format!(". {doing} stops it, so the transaction can only be rolled back.")),
            (None, TransactionState::Open) => Words::default().name(name).plain(" has a transaction that isn't committed yet."),
            (None, TransactionState::Failed) => Words::from("The transaction on ").name(name).plain(" failed, so it can only be rolled back."),
            (None, TransactionState::Unknown | TransactionState::Idle) => {
                Words::from("dbee can't tell whether ").name(name).plain(" still has a transaction open.")
            }
        });
    }
    for loss in losses {
        if let Loss::TransferRunning { kind, file, schema, database, .. } = loss
            && let Some(kind) = transfer_kind(kind)
        {
            let file = file.as_deref().map(file_name);
            sentences.push(transfer_sentence(kind, file.as_deref(), named(schema.as_ref()), named(database.as_ref()), doing));
        }
    }
    let (query_tabs, table_tabs) = losses.iter().fold((0usize, 0usize), |(text, edits), l| match l {
        Loss::QueryText { tabs } => (text.saturating_add(*tabs), edits),
        Loss::StagedEdits { tabs } => (text, edits.saturating_add(*tabs)),
        _ => (text, edits),
    });
    if query_tabs + table_tabs > 0 {
        sentences.push(Words::from(unsaved_sentence(query_tabs, table_tabs)));
    }
    let text = sentences.into_iter().fold(Words::default(), |w, s| if w.to_string().is_empty() { s } else { w.plain(" ").and(&s) });
    let (title, buttons) = match transaction {
        Some((TransactionState::Open, _, None)) => {
            ("Commit the transaction?", vec![("Commit", "dialog-ok", Answer::Commit), ("Rollback", "dialog-rollback", Answer::Rollback)])
        }
        Some(_) => ("Roll back the transaction?", vec![("Rollback", "dialog-ok", Answer::Rollback)]),
        None => {
            let (title, button) = closing.anyway();
            (title, vec![(button, "dialog-ok", Answer::Accept)])
        }
    };
    Some(Prompt { title, text, buttons })
}

/// The prompt for a close's `closeLoses` `losses`; `lost` is the engine's sentence for them, its
/// question left out. The prompt says every item of the list: when a transfer is of a kind this
/// window cannot word, the engine's sentence stands for the whole list.
pub fn asked(losses: &[Loss], lost: &str, closing: Closing) -> Prompt {
    // Nothing left to lose is no alarm: a plain `Disconnect?` (or `Quit?`, `Close the tab?`).
    if losses.is_empty() {
        let (title, button) = closing.plainly();
        return Prompt { title, text: Words::from(lost), buttons: vec![(button, "dialog-ok", Answer::Close)] };
    }
    let known = |l: &Loss| !matches!(l, Loss::TransferRunning { kind, .. } if transfer_kind(kind).is_none());
    let worded = if losses.iter().all(known) { prompt(losses, closing) } else { None };
    worded.unwrap_or_else(|| anyway(Words::from(lost), closing))
}

/// `Disconnect anyway?`, `Quit anyway?` or `Close anyway?` with `text`, its one button accepting
/// every loss.
fn anyway(text: Words, closing: Closing) -> Prompt {
    let (title, button) = closing.anyway();
    Prompt { title, text, buttons: vec![(button, "dialog-ok", Answer::Accept)] }
}

/// The running transfer and what stopping it leaves: `An export to `orders.csv` is still running.
/// Disconnecting stops it, and no file is left.`
fn transfer_sentence(kind: TransferKind, file: Option<&str>, schema: Option<&str>, database: Option<&str>, doing: &str) -> Words {
    let named = |before: &str, name: &str, after: &str| Words::from(before).name(name).plain(after);
    let running = match (kind, file, schema, database) {
        (TransferKind::Export, Some(f), ..) => named("An export to ", f, " is still running."),
        (TransferKind::Export, None, Some(s), _) => named("An export of ", s, "'s tables is still running."),
        (TransferKind::Export, ..) => Words::from("An export is still running."),
        (TransferKind::DatabaseExport, _, _, Some(d)) => named("Exporting ", d, " is still running."),
        (TransferKind::DatabaseExport, Some(f), ..) => named("An export to ", f, " is still running."),
        (TransferKind::DatabaseExport, ..) => Words::from("An export is still running."),
        (TransferKind::Import, Some(f), ..) => named("An import from ", f, " is still running."),
        (TransferKind::Import, ..) => Words::from("An import is still running."),
        (TransferKind::DatabaseImport, _, _, Some(d)) => named("Importing into ", d, " is still running."),
        (TransferKind::DatabaseImport, ..) => Words::from("An import is still running."),
    };
    // Several tables are written a file each, each whole: those done stay.
    if let (TransferKind::Export, None, Some(_)) = (kind, file, schema) {
        return running.plain(format!(" {doing} stops it: the files already written stay, and the one being written is removed."));
    }
    let leaves = match kind {
        TransferKind::Export | TransferKind::DatabaseExport => "no file is left",
        TransferKind::Import => "nothing is written",
        TransferKind::DatabaseImport => "nothing is changed",
    };
    running.plain(format!(" {doing} stops it, and {leaves}."))
}

/// `The text of 2 query tabs and the staged changes of 1 table tab will be lost.`
fn unsaved_sentence(query_tabs: usize, table_tabs: usize) -> String {
    let tabs = |n: usize, what: &str| if n == 1 { format!("1 {what} tab") } else { format!("{n} {what} tabs") };
    let mut lost = Vec::new();
    if query_tabs > 0 {
        lost.push(format!("text of {}", tabs(query_tabs, "query")));
    }
    if table_tabs > 0 {
        lost.push(format!("staged changes of {}", tabs(table_tabs, "table")));
    }
    format!("The {} will be lost.", lost.join(" and the "))
}

#[cfg(test)]
mod tests {
    use dbee_engine::{JobId, Running};

    use super::*;

    /// The prompt for `losses` as `(title, text, button labels)`.
    fn said(losses: Vec<Loss>, quit: bool) -> Option<(&'static str, String, Vec<&'static str>)> {
        prompt(&losses, if quit { Closing::Quit } else { Closing::Disconnect })
            .map(|p| (p.title, p.text.to_string(), p.buttons.iter().map(|b| b.0).collect()))
    }

    /// A transfer of `kind` running, named by `file`, `schema` or `database`.
    fn transfer(kind: &'static str, file: Option<&str>, schema: Option<&str>, database: Option<&str>) -> Loss {
        let own = |s: Option<&str>| s.map(str::to_owned);
        Loss::TransferRunning { job: JobId(7), kind, file: file.map(Into::into), schema: own(schema), database: own(database) }
    }

    fn export() -> Loss {
        transfer("export", Some("/home/k/orders.csv"), None, None)
    }

    /// A transaction on `Shop` in `state`, with `running` still going in it.
    fn transaction(state: &'static str, running: Option<&str>) -> Loss {
        let running = running.map(|t| Running { title: t.to_owned(), count: 1 });
        Loss::OpenTransaction { state, about: "connection", name: "Shop".into(), running, why: String::new() }
    }

    fn open() -> Loss {
        transaction("open", None)
    }

    fn text() -> Loss {
        Loss::QueryText { tabs: 2 }
    }

    #[test]
    fn one_question_names_every_loss_of_a_disconnect() {
        assert_eq!(said(vec![], false), None, "nothing lost, nothing asked");
        assert_eq!(
            said(vec![export()], false),
            Some((
                "Disconnect anyway?",
                "An export to orders.csv is still running. Disconnecting stops it, and no file is left.".into(),
                vec!["Disconnect anyway"]
            ))
        );
        assert_eq!(
            said(vec![text()], false),
            Some(("Disconnect anyway?", "The text of 2 query tabs will be lost.".into(), vec!["Disconnect anyway"]))
        );
        assert_eq!(
            said(vec![export(), text(), Loss::StagedEdits { tabs: 1 }], false),
            Some((
                "Disconnect anyway?",
                "An export to orders.csv is still running. Disconnecting stops it, and no file is left. The text of 2 query tabs and the staged changes of 1 table tab will be lost.".into(),
                vec!["Disconnect anyway"]
            ))
        );
        assert_eq!(
            said(vec![export(), open(), text()], false),
            Some((
                "Commit the transaction?",
                "Shop has a transaction that isn't committed yet. An export to orders.csv is still running. Disconnecting stops it, and no file is left. The text of 2 query tabs will be lost.".into(),
                vec!["Commit", "Rollback"]
            )),
            "the transaction is the question, said first, whatever order the list has"
        );
        assert_eq!(
            said(vec![open(), text()], false),
            Some((
                "Commit the transaction?",
                "Shop has a transaction that isn't committed yet. The text of 2 query tabs will be lost.".into(),
                vec!["Commit", "Rollback"]
            ))
        );
        assert_eq!(
            said(vec![export(), transaction("failed", None)], false),
            Some((
                "Roll back the transaction?",
                "The transaction on Shop failed, so it can only be rolled back. An export to orders.csv is still running. Disconnecting stops it, and no file is left.".into(),
                vec!["Rollback"]
            ))
        );
        assert_eq!(
            said(vec![transaction("open", Some("Query 1"))], false).map(|s| (s.0, s.2)),
            Some(("Roll back the transaction?", vec!["Rollback"])),
            "a query still running in it can only be rolled back"
        );
    }

    #[test]
    fn a_quit_says_quitting_and_every_transfer_kind_says_what_stopping_leaves() {
        let one = |item: Loss| said(vec![item], true).map(|s| (s.0, s.1));
        assert_eq!(one(export()), Some(("Quit anyway?", "An export to orders.csv is still running. Quitting stops it, and no file is left.".into())));
        let several = "An export of public's tables is still running. Quitting stops it: the files already written stay, and the one being \
                       written is removed.";
        assert_eq!(one(transfer("export", None, Some("public"), None)).map(|s| s.1), Some(several.into()), "several tables: the files written stay");
        assert_eq!(
            one(transfer("databaseExport", Some("/tmp/shop.dump"), None, Some("shop"))).map(|s| s.1),
            Some("Exporting shop is still running. Quitting stops it, and no file is left.".into())
        );
        assert_eq!(
            one(transfer("import", Some("/tmp/prices.csv"), None, None)).map(|s| s.1),
            Some("An import from prices.csv is still running. Quitting stops it, and nothing is written.".into())
        );
        assert_eq!(
            one(transfer("databaseImport", None, None, Some("shop_copy"))).map(|s| s.1),
            Some("Importing into shop_copy is still running. Quitting stops it, and nothing is changed.".into())
        );
        assert_eq!(
            one(transfer("mirror", None, None, None)).map(|s| s.1),
            Some(String::new()),
            "a transfer of a kind it does not know is not worded by prompt (asked says the engine's words)"
        );
    }

    #[test]
    fn names_in_the_prompt_are_names() {
        let p = prompt(&[export(), open()], Closing::Disconnect);
        let text = p.map(|p| p.text);
        assert_eq!(text.as_ref().map(Words::name_letters), Some("orders.csv".len()), "the last name is the file's");
    }

    /// A close that has nothing left to lose asks plainly: `Disconnect?` with DISCONNECT, which
    /// is not a danger button.
    #[test]
    fn nothing_left_to_lose_asks_plainly() {
        for (closing, title, button) in
            [(Closing::Disconnect, "Disconnect?", "Disconnect"), (Closing::Quit, "Quit?", "Quit"), (Closing::Tab, "Close the tab?", "Close")]
        {
            let p = asked(&[], "Nothing is lost now.", closing);
            assert_eq!((p.title, p.text.to_string()), (title, "Nothing is lost now.".to_owned()));
            assert_eq!(p.buttons, vec![(button, "dialog-ok", Answer::Close)]);
        }
    }

    /// A loss of a kind this window cannot word is never skipped: the prompt says the engine's
    /// own sentence for the whole list (after its question), and its button accepts all of it.
    #[test]
    fn a_loss_this_window_cannot_word_is_said_in_the_engines_words() {
        let message = "An export (/home/k/orders.csv) is still running. Stopping it leaves no file. Shop holds a lock.";
        for (closing, title) in [(Closing::Disconnect, "Disconnect anyway?"), (Closing::Quit, "Quit anyway?"), (Closing::Tab, "Close anyway?")] {
            let p = asked(&[export(), transfer("mirror", None, None, None)], message, closing);
            assert_eq!(p.title, title);
            assert_eq!(p.text.to_string(), "An export (/home/k/orders.csv) is still running. Stopping it leaves no file. Shop holds a lock.");
            assert_eq!(p.buttons.iter().map(|b| b.2).collect::<Vec<_>>(), [Answer::Accept]);
        }
        let known = asked(&[export()], message, Closing::Disconnect);
        assert_eq!(
            known.text.to_string(),
            "An export to orders.csv is still running. Disconnecting stops it, and no file is left.",
            "a known list in the window's words"
        );
    }
}
