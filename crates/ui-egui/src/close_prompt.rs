//! The one question a disconnect or a quit asks: every loss the close would cost, in one prompt,
//! and nothing stopped before the answer.
//!
//! An unconfirmed close answers `needsConfirm` with `what: "closeLoses"` and a `losses` list
//! ([`Loss::list`]); [`prompt`] words it:
//! - with a transaction among the losses, the transaction is the question: `Commit the
//!   transaction?` with COMMIT and ROLLBACK, or `Roll back the transaction?` with ROLLBACK only
//!   when it failed, its state is unknown, or a query still runs in it. Its sentence comes first;
//! - else `Disconnect anyway?` with DISCONNECT ANYWAY, or `Quit anyway?` with QUIT ANYWAY;
//! - the body then says, in this order, the running transfer and what stopping it leaves, then
//!   the query text and staged changes that will be lost.
//!
//! The answer covers exactly the losses the prompt showed: the close runs again with the
//! question's `confirm` and, with a transaction, `end`. A disconnect is never forced: a close that
//! finds a loss the answer did not cover asks again.

use dbee_engine::Json;
use dbee_engine::TransactionState;
use dbee_engine::transfers::TransferKind;

use crate::theme::Words;

/// One thing a close would cost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Loss {
    /// A transfer still running on the connection: its kind, and what names it (a file's name,
    /// several tables' schema, a database).
    Transfer { kind: TransferKind, file: Option<String>, schema: Option<String>, database: Option<String> },
    /// The connection's query session holds a transaction in `state`, named `name`; `running` is
    /// the title of a query still running in it.
    Transaction { state: TransactionState, name: String, running: Option<String> },
    /// Query tabs whose text, and table tabs whose staged changes, would be lost.
    Unsaved { query_tabs: usize, table_tabs: usize },
}

impl Loss {
    /// The losses of a close's `needsConfirm` data (`{what: "closeLoses", losses: [...]}`), in
    /// the order the prompt says them. Items of a kind this window does not know are skipped;
    /// numbers and names are read as given ([`asked`] says such a list in the engine's words).
    pub fn list(data: &Json) -> Vec<Loss> {
        let text = |item: &Json, key: &str| item[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let count = |item: &Json| item["tabs"].as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
        let mut losses = Vec::new();
        let (mut query_tabs, mut table_tabs) = (0, 0);
        for item in data["losses"].as_array().into_iter().flatten() {
            match item["what"].as_str() {
                Some("transferRunning") => {
                    let kind = match item["kind"].as_str() {
                        Some("export") => TransferKind::Export,
                        Some("import") => TransferKind::Import,
                        Some("databaseExport") => TransferKind::DatabaseExport,
                        Some("databaseImport") => TransferKind::DatabaseImport,
                        _ => continue,
                    };
                    let file =
                        text(item, "file").map(|f| std::path::Path::new(&f).file_name().map_or(f.clone(), |n| n.to_string_lossy().into_owned()));
                    losses.push(Loss::Transfer { kind, file, schema: text(item, "schema"), database: text(item, "database") });
                }
                Some("openTransaction") => {
                    let state = match item["state"].as_str() {
                        Some("open") => TransactionState::Open,
                        Some("failed") => TransactionState::Failed,
                        _ => TransactionState::Unknown,
                    };
                    let running = item["running"]["title"].as_str().map(str::to_owned);
                    losses.push(Loss::Transaction { state, name: text(item, "name").unwrap_or_default(), running });
                }
                Some("queryText") => query_tabs += count(item),
                Some("stagedEdits") => table_tabs += count(item),
                _ => {}
            }
        }
        if query_tabs + table_tabs > 0 {
            losses.push(Loss::Unsaved { query_tabs, table_tabs });
        }
        losses
    }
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
}

/// The prompt for a list of losses: its title, its text, and its buttons besides CANCEL (the
/// main one first: its label, its automation id, its answer).
#[derive(Clone, Debug, PartialEq)]
pub struct Prompt {
    pub title: &'static str,
    pub text: Words,
    pub buttons: Vec<(&'static str, &'static str, Answer)>,
}

/// The one question for `losses` when the user disconnects (`quit` false) or quits; `None` when
/// the close loses nothing.
pub fn prompt(losses: &[Loss], quit: bool) -> Option<Prompt> {
    if losses.is_empty() {
        return None;
    }
    let doing = if quit { "Quitting" } else { "Disconnecting" };
    let mut sentences: Vec<Words> = Vec::new();
    let transaction = losses.iter().find_map(|l| match l {
        Loss::Transaction { state, name, running } => Some((*state, name.as_str(), running.as_deref())),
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
        if let Loss::Transfer { kind, file, schema, database } = loss {
            sentences.push(transfer_sentence(*kind, file.as_deref(), schema.as_deref(), database.as_deref(), doing));
        }
    }
    for loss in losses {
        if let Loss::Unsaved { query_tabs, table_tabs } = loss {
            sentences.push(Words::from(unsaved_sentence(*query_tabs, *table_tabs)));
        }
    }
    let text = sentences.into_iter().fold(Words::default(), |w, s| if w.to_string().is_empty() { s } else { w.plain(" ").and(&s) });
    let (title, buttons) = match transaction {
        Some((TransactionState::Open, _, None)) => {
            ("Commit the transaction?", vec![("Commit", "dialog-ok", Answer::Commit), ("Rollback", "dialog-rollback", Answer::Rollback)])
        }
        Some(_) => ("Roll back the transaction?", vec![("Rollback", "dialog-ok", Answer::Rollback)]),
        None if quit => ("Quit anyway?", vec![("Quit anyway", "dialog-ok", Answer::Accept)]),
        None => ("Disconnect anyway?", vec![("Disconnect anyway", "dialog-ok", Answer::Accept)]),
    };
    Some(Prompt { title, text, buttons })
}

/// The prompt for a close's `needsConfirm` `closeLoses` `data`; `lost` is the engine's sentence
/// for the losses, its question left out. The prompt says every item of the list: when one is of a
/// kind this window cannot word, the engine's sentence stands for the whole list.
pub fn asked(data: &Json, lost: &str, quit: bool) -> Prompt {
    let items = data["losses"].as_array().map(Vec::as_slice).unwrap_or_default();
    let worded = if items.iter().all(known) { prompt(&Loss::list(data), quit) } else { None };
    worded.unwrap_or_else(|| anyway(Words::from(lost), quit))
}

/// A loss [`Loss::list`] words: a transfer of a known kind, a transaction, text, edits.
fn known(item: &Json) -> bool {
    match item["what"].as_str() {
        Some("transferRunning") => matches!(item["kind"].as_str(), Some("export" | "import" | "databaseExport" | "databaseImport")),
        Some("openTransaction" | "queryText" | "stagedEdits") => true,
        _ => false,
    }
}

/// `Disconnect anyway?` or `Quit anyway?` with `text`, its one button accepting every loss.
fn anyway(text: Words, quit: bool) -> Prompt {
    let (title, button) = if quit { ("Quit anyway?", "Quit anyway") } else { ("Disconnect anyway?", "Disconnect anyway") };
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
    let leaves = match (kind, file, schema) {
        (TransferKind::Export, None, Some(_)) => "no files are left",
        (TransferKind::Export | TransferKind::DatabaseExport, ..) => "no file is left",
        (TransferKind::Import, ..) => "nothing is written",
        (TransferKind::DatabaseImport, ..) => "nothing is changed",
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
    use super::*;
    use serde_json::json;

    /// The prompt for `losses` as `(title, text, button labels)`.
    fn said(losses: Json, quit: bool) -> Option<(&'static str, String, Vec<&'static str>)> {
        prompt(&Loss::list(&json!({ "what": "closeLoses", "losses": losses })), quit)
            .map(|p| (p.title, p.text.to_string(), p.buttons.iter().map(|b| b.0).collect()))
    }

    fn export() -> Json {
        json!({ "what": "transferRunning", "job": 7, "kind": "export", "file": "/home/k/orders.csv" })
    }

    fn open() -> Json {
        json!({ "what": "openTransaction", "state": "open", "about": "connection", "name": "Shop", "running": null })
    }

    fn text() -> Json {
        json!({ "what": "queryText", "tabs": 2 })
    }

    #[test]
    fn one_question_names_every_loss_of_a_disconnect() {
        assert_eq!(said(json!([]), false), None, "nothing lost, nothing asked");
        assert_eq!(
            said(json!([export()]), false),
            Some((
                "Disconnect anyway?",
                "An export to orders.csv is still running. Disconnecting stops it, and no file is left.".into(),
                vec!["Disconnect anyway"]
            ))
        );
        assert_eq!(
            said(json!([text()]), false),
            Some(("Disconnect anyway?", "The text of 2 query tabs will be lost.".into(), vec!["Disconnect anyway"]))
        );
        assert_eq!(
            said(json!([export(), text(), { "what": "stagedEdits", "tabs": 1 }]), false),
            Some((
                "Disconnect anyway?",
                "An export to orders.csv is still running. Disconnecting stops it, and no file is left. The text of 2 query tabs and the staged changes of 1 table tab will be lost.".into(),
                vec!["Disconnect anyway"]
            ))
        );
        assert_eq!(
            said(json!([export(), open(), text()]), false),
            Some((
                "Commit the transaction?",
                "Shop has a transaction that isn't committed yet. An export to orders.csv is still running. Disconnecting stops it, and no file is left. The text of 2 query tabs will be lost.".into(),
                vec!["Commit", "Rollback"]
            )),
            "the transaction is the question, said first, whatever order the list has"
        );
        assert_eq!(
            said(json!([open(), text()]), false),
            Some((
                "Commit the transaction?",
                "Shop has a transaction that isn't committed yet. The text of 2 query tabs will be lost.".into(),
                vec!["Commit", "Rollback"]
            ))
        );
        let failed = json!({ "what": "openTransaction", "state": "failed", "about": "connection", "name": "Shop" });
        assert_eq!(
            said(json!([export(), failed]), false),
            Some((
                "Roll back the transaction?",
                "The transaction on Shop failed, so it can only be rolled back. An export to orders.csv is still running. Disconnecting stops it, and no file is left.".into(),
                vec!["Rollback"]
            ))
        );
        let running = json!({ "what": "openTransaction", "state": "open", "name": "Shop", "running": { "title": "Query 1", "count": 1 } });
        assert_eq!(
            said(json!([running]), false).map(|s| (s.0, s.2)),
            Some(("Roll back the transaction?", vec!["Rollback"])),
            "a query still running in it can only be rolled back"
        );
    }

    #[test]
    fn a_quit_says_quitting_and_every_transfer_kind_says_what_stopping_leaves() {
        let one = |item: Json| said(json!([item]), true).map(|s| (s.0, s.1));
        assert_eq!(one(export()), Some(("Quit anyway?", "An export to orders.csv is still running. Quitting stops it, and no file is left.".into())));
        assert_eq!(
            one(json!({ "what": "transferRunning", "kind": "export", "schema": "public" })).map(|s| s.1),
            Some("An export of public's tables is still running. Quitting stops it, and no files are left.".into()),
            "several tables: files"
        );
        assert_eq!(
            one(json!({ "what": "transferRunning", "kind": "databaseExport", "file": "/tmp/shop.dump", "database": "shop" })).map(|s| s.1),
            Some("Exporting shop is still running. Quitting stops it, and no file is left.".into())
        );
        assert_eq!(
            one(json!({ "what": "transferRunning", "kind": "import", "file": "/tmp/prices.csv" })).map(|s| s.1),
            Some("An import from prices.csv is still running. Quitting stops it, and nothing is written.".into())
        );
        assert_eq!(
            one(json!({ "what": "transferRunning", "kind": "databaseImport", "database": "shop_copy" })).map(|s| s.1),
            Some("Importing into shop_copy is still running. Quitting stops it, and nothing is changed.".into())
        );
        assert_eq!(one(json!({ "what": "somethingNew" })), None, "an unknown loss alone asks nothing this window can word");
    }

    #[test]
    fn names_in_the_prompt_are_names() {
        let p = prompt(&Loss::list(&json!({ "losses": [export(), open()] })), false);
        let text = p.map(|p| p.text);
        assert_eq!(text.as_ref().map(Words::name_letters), Some("orders.csv".len()), "the last name is the file's");
    }

    /// A loss of a kind this window cannot word is never skipped: the prompt says the engine's
    /// own sentence for the whole list (after its question), and its button accepts all of it.
    #[test]
    fn a_loss_this_window_cannot_word_is_said_in_the_engines_words() {
        let message = "An export (/home/k/orders.csv) is still running. Stopping it leaves no file. Shop holds a lock.";
        let lock = json!({ "what": "lockHeld", "name": "Shop" });
        let mirror = json!({ "what": "transferRunning", "job": 8, "kind": "mirror" });
        for (item, quit, title) in [(lock, false, "Disconnect anyway?"), (mirror, true, "Quit anyway?")] {
            let p = asked(&json!({ "what": "closeLoses", "losses": [export(), item] }), message, quit);
            assert_eq!(p.title, title);
            assert_eq!(p.text.to_string(), "An export (/home/k/orders.csv) is still running. Stopping it leaves no file. Shop holds a lock.");
            assert_eq!(p.buttons.iter().map(|b| b.2).collect::<Vec<_>>(), [Answer::Accept]);
        }
        let known = asked(&json!({ "losses": [export()] }), message, false);
        assert_eq!(
            known.text.to_string(),
            "An export to orders.csv is still running. Disconnecting stops it, and no file is left.",
            "a known list in the window's words"
        );
    }
}
