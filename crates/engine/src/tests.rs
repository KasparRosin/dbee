//! Session, registry, job and guard tests, and the test-only commands they drive.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dbee_config::MemoryStore;
use dbee_core::TableRef;
use dbee_ssh::SshEnv;
use serde_json::json;

use crate::cmd::{self, CommandSpec, p};
use crate::edits::UNKNOWN_OUTCOME;
use crate::state::{CurrentDatabase, PageView, QueryRun, Tab, TableTab, Total};
use crate::{EngineError, Json, Outcome, Session, SessionOptions, TabId};

/// `test.panic` changes the state, then panics; `test.panicEnabled` panics in its `enabled`;
/// `test.panicAfterJob` starts a job, then panics; `test.sleepJob {ms, tab?, panic?: "job" |
/// "apply" | "applyAfterJob"}` is a job that sleeps. With `tab`, the job is the tab's marker:
/// `running` of a query tab (which its `Apply` clears), or `loading`, `counting` and `applying`
/// of a table tab (which it leaves for the session to clear).
pub(crate) const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: "test.panic",
        label: "Panic (test)",
        menu: &[],
        shortcut: None,
        params: "{}",
        enabled: cmd::always,
        run: run_panic,
        journal: true,
        undoable: false,
    },
    CommandSpec {
        id: "test.panicEnabled",
        label: "Panic in enabled (test)",
        menu: &[],
        shortcut: None,
        params: "{}",
        enabled: panic_enabled,
        run: run_panic,
        journal: true,
        undoable: false,
    },
    CommandSpec {
        id: "test.panicAfterJob",
        label: "Panic after starting a job (test)",
        menu: &[],
        shortcut: None,
        params: "{}",
        enabled: cmd::always,
        run: run_panic_after_job,
        journal: true,
        undoable: false,
    },
    CommandSpec {
        id: "test.sleepJob",
        label: "Sleep job (test)",
        menu: &[],
        shortcut: None,
        params: "{ms, tab?, panic?: \"job\" | \"apply\"}",
        enabled: cmd::always,
        run: run_sleep_job,
        journal: true,
        undoable: false,
    },
];

fn run_panic(s: &mut Session, _: &Json) -> Result<Outcome, EngineError> {
    // Change everything a command could change before it fails, so the restore is visible.
    s.state.tabs.clear();
    s.state.active = None;
    s.state.next_tab = 999;
    s.state.store_warning = Some("changed".into());
    s.ui_requests.push(crate::UiRequest::Notice("from a panicking command".into()));
    panic!("test.panic panics on purpose");
}

/// A job whose `Apply` leaves a mark in the state, so a run that should have been dropped shows.
fn marking_job(s: &mut Session) -> crate::JobId {
    s.spawn_job("test.mark", async {
        let apply: crate::Apply = Box::new(|s: &mut Session| {
            s.state.store_warning = Some("an orphaned job was applied".into());
            Ok(json!({}))
        });
        apply
    })
}

fn run_panic_after_job(s: &mut Session, _: &Json) -> Result<Outcome, EngineError> {
    marking_job(s);
    s.state.tabs.clear();
    panic!("test.panicAfterJob panics on purpose");
}

fn panic_enabled(_: &Session) -> Result<(), String> {
    panic!("test.panicEnabled panics on purpose");
}

fn run_sleep_job(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let ms = p::usize(params, "ms")?;
    let tab = p::opt_tab_id(params, "tab")?;
    let panic_in = p::opt_str(params, "panic")?.map(str::to_owned);
    if let Some(t) = tab
        && s.state.tab(t).is_none()
    {
        return Err(EngineError::BadParams { id: String::new(), msg: format!("no tab {}", t.0) });
    }
    let millis = u64::try_from(ms).unwrap_or(u64::MAX);
    let job = s.spawn_job("test.sleepJob", async move {
        tokio::time::sleep(Duration::from_millis(millis)).await;
        if panic_in.as_deref() == Some("job") {
            panic!("the sleep job panics on purpose");
        }
        let apply: crate::Apply = Box::new(move |s: &mut Session| {
            if panic_in.as_deref() == Some("apply") {
                s.state.tabs.clear();
                panic!("the sleep job's apply panics on purpose");
            }
            if panic_in.as_deref() == Some("applyAfterJob") {
                marking_job(s);
                panic!("the sleep job's apply panics after starting a job, on purpose");
            }
            // Only touch the tab when it is still open and still runs this job.
            let me = s.applying_job();
            if let Some(Tab::Query(q)) = tab.and_then(|t| s.state.tab_mut(t))
                && q.running == me
            {
                q.running = None;
            }
            Ok(json!({ "slept": ms }))
        });
        apply
    });
    match tab.and_then(|t| s.state.tab_mut(t)) {
        Some(Tab::Query(q)) => q.running = Some(job),
        Some(Tab::Table(t)) => {
            t.loading = Some(job);
            t.counting = Some(job);
            t.applying = Some(job);
        }
        Some(Tab::Import(i)) => i.previewing = Some(job),
        None => {}
    }
    Ok(Outcome::Started(job))
}

fn options() -> SessionOptions {
    SessionOptions {
        config_dir: None,
        secrets: Some(Arc::new(MemoryStore::default())),
        ssh: SshEnv::default(),
        notify: None,
        allowed_targets: None,
        allowed_dirs: None,
        drivers: dbee_driver::Drivers::default(),
        updates: None,
    }
}

fn session() -> Session {
    Session::new(options()).unwrap()
}

fn new_query(s: &mut Session, text: &str) -> TabId {
    let Outcome::Done(r) = s.execute("tab.newQuery", json!({ "text": text })).unwrap() else { panic!("newQuery started a job") };
    TabId(r["tab"].as_u64().unwrap())
}

fn started(o: Outcome) -> crate::JobId {
    match o {
        Outcome::Started(j) => j,
        Outcome::Done(v) => panic!("expected a job, got {v}"),
    }
}

/// A table tab on no server, active, asking for page 4 of a load that never comes (page 0 shows),
/// counting with an estimate of 5, and one new row staged.
fn table_tab(s: &mut Session) -> TabId {
    let id = s.state.take_tab_id();
    let mut t = TableTab::new(id, crate::ConnectionId(0), TableRef { schema: "s".into(), name: "t".into() }, vec![], PageView::default());
    t.page = 3;
    t.total = Total::Counting { estimate: Some(5) };
    Arc::make_mut(&mut t.edits).add_row(&dbee_core::ResultSet::default());
    s.state.tabs.push(Tab::Table(t));
    s.state.active = Some(id);
    id
}

#[test]
fn no_marker_outlives_its_job() {
    for panic in [None, Some("job"), Some("apply")] {
        let mut s = session();
        let query = new_query(&mut s, "");
        let table = table_tab(&mut s);
        let with = |tab: TabId| {
            let mut p = json!({ "ms": 1, "tab": tab.0 });
            if let Some(how) = panic {
                p["panic"] = json!(how);
            }
            p
        };
        let a = started(s.execute("test.sleepJob", with(query)).unwrap());
        let b = started(s.execute("test.sleepJob", with(table)).unwrap());
        let Some(Tab::Table(t)) = s.state().tab(table) else { panic!("no table tab") };
        assert_eq!((t.loading, t.counting, t.applying), (Some(b), Some(b), Some(b)));
        let ra = s.wait(a, Duration::from_secs(5));
        let rb = s.wait(b, Duration::from_secs(5));
        assert_eq!((ra.is_ok(), rb.is_ok()), (panic.is_none(), panic.is_none()), "{panic:?}");
        let Some(Tab::Query(q)) = s.state().tab(query) else { panic!("no query tab") };
        assert_eq!(q.running, None, "{panic:?}");
        let Some(Tab::Table(t)) = s.state().tab(table) else { panic!("no table tab") };
        assert_eq!((t.loading, t.counting, t.applying), (None, None, None), "{panic:?}");
        // As if the load failed, the count ended without a number and the outcome of the apply
        // is not known.
        assert_eq!((t.page, t.total), (0, Total::Estimate(5)), "{panic:?}");
        assert_eq!(t.edits.failed.as_ref().map(|f| (f.row, f.message.as_str(), f.code)), Some((0, UNKNOWN_OUTCOME, "connectionLost")), "{panic:?}");
        assert_eq!(t.edits.count(), 1);
    }
}

#[test]
fn running_names_the_commands_whose_jobs_run() {
    let mut s = session();
    assert!(!s.running("test.sleepJob"));
    let job = started(s.execute("test.sleepJob", json!({ "ms": 50 })).unwrap());
    assert!(s.running("test.sleepJob"));
    assert!(!s.running("connection.reconnect") && !s.running(""));
    s.wait(job, Duration::from_secs(5)).unwrap();
    assert!(!s.running("test.sleepJob"), "applied: no longer running");
}

#[test]
fn every_command_survives_empty_params() {
    let mut s = session();
    for c in s.commands() {
        // These return Internal by design.
        if c.id.starts_with("test.panic") {
            continue;
        }
        if let Err(EngineError::Internal { .. }) = s.execute(c.id, json!({})) {
            panic!("{} panicked", c.id)
        }
        let _ = s.wait_idle(Duration::from_secs(5));
    }
}

#[test]
fn panicking_command_is_caught_and_state_restored() {
    let mut s = session();
    s.execute("tab.newQuery", json!({"text": "select 1"})).unwrap();
    let before = s.inspect();
    assert!(matches!(s.execute("test.panic", json!({})), Err(EngineError::Internal { .. })));
    assert_eq!(s.inspect(), before);
    assert_eq!(s.state().next_tab, 2);
    assert!(s.take_ui_requests().is_empty(), "a panicking command's UI requests are dropped");
    // The session keeps working.
    new_query(&mut s, "");
    assert_eq!(s.state().tabs.len(), 2);
}

#[test]
fn internal_error_names_the_command() {
    let mut s = session();
    let e = s.execute("test.panic", json!({})).unwrap_err();
    assert_eq!(e.code(), "internal");
    assert_eq!(e.data()["command"], "test.panic");
    assert!(e.to_string().contains("panics on purpose"), "{e}");
}

#[test]
fn panicking_enabled_is_caught() {
    let mut s = session();
    let info = s.commands().into_iter().find(|c| c.id == "test.panicEnabled").unwrap();
    assert!(!info.enabled);
    assert!(info.disabled_reason.is_some());
    assert_eq!(s.execute("test.panicEnabled", json!({})).unwrap_err().code(), "internal");
}

#[test]
fn journal_leaves_out_secrets() {
    let mut s = session();
    let _ = s.execute("tab.newQuery", json!({"text": "x", "password": "pw", "sshPassphrase": "pp"}));
    let j = serde_json::to_string(s.journal()).unwrap();
    assert!(!j.contains("pw") && !j.contains("pp"));
}

#[test]
fn secret_params_are_recognised() {
    for k in ["password", "passphrase", "sshPassword", "dbPassword", "sshPassphrase"] {
        assert!(cmd::is_secret_param(k), "{k}");
    }
    for k in ["text", "passwordHint", "user", "tab"] {
        assert!(!cmd::is_secret_param(k), "{k}");
    }
    let kept = cmd::journal_params(&json!({
        "text": "keep",
        "password": "pw1",
        "nested": {"sshPassword": "pw2", "list": [{"sshPassphrase": "pp"}, {"user": "u"}]}
    }));
    assert_eq!(kept, json!({"text": "keep", "nested": {"list": [{}, {"user": "u"}]}}));
    let kept = cmd::journal_params(&json!({"config": {"id": "a"}, "trustHostKey": "SHA256:x"}));
    assert_eq!(kept, json!({"config": {"id": "a"}}), "a replay asks about the host key again");
}

#[test]
fn journal_records_successful_journaled_commands_only() {
    let mut s = session();
    let t = new_query(&mut s, "select 1");
    s.execute("tab.list", json!({})).unwrap();
    let _ = s.execute("tab.activate", json!({"tab": 999}));
    s.execute("tab.activate", json!({"tab": t.0})).unwrap();
    let ids: Vec<&str> = s.journal().iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["tab.newQuery", "tab.activate"]);
    assert_eq!(s.journal()[1].1, json!({"tab": t.0}));
}

#[test]
fn typing_collapses_into_one_journal_entry() {
    let mut s = session();
    new_query(&mut s, "");
    for text in ["s", "se", "sel", "select 1"] {
        s.execute("query.setText", json!({ "text": text })).unwrap();
    }
    assert_eq!(s.journal().len(), 2);
    assert_eq!(s.journal()[1], ("query.setText".to_string(), json!({"text": "select 1"})));
}

#[test]
fn draft_filters_collapse_into_one_journal_entry() {
    let entry = |id: &str, p: Json| (id.to_string(), p);
    let draft = |filters: Json| json!({ "filters": filters, "apply": false });
    let f = "table.setFilters";
    // Typed, not applied, with the same keys: the newer sets everything the older did.
    assert!(crate::journal_coalesces(&entry(f, draft(json!([1]))), f, &draft(json!([2]))));
    assert!(crate::journal_coalesces(&entry("query.setText", json!({ "text": "a" })), "query.setText", &json!({ "text": "ab" })));
    // Other keys, an apply, a missing `apply` (true) or another command each keep their entry.
    assert!(!crate::journal_coalesces(&entry(f, draft(json!([1]))), f, &json!({ "raw": "x", "apply": false })));
    assert!(!crate::journal_coalesces(&entry(f, draft(json!([1]))), f, &json!({ "filters": [1], "apply": true })));
    assert!(!crate::journal_coalesces(&entry(f, json!({ "apply": true })), f, &json!({ "apply": true })));
    assert!(!crate::journal_coalesces(&entry(f, json!({ "filters": [1] })), f, &json!({ "filters": [2] })));
    assert!(!crate::journal_coalesces(&entry(f, json!({ "filters": [1], "apply": true })), f, &draft(json!([2]))));
    assert!(!crate::journal_coalesces(&entry("table.open", draft(json!([1]))), f, &draft(json!([2]))));
    assert!(!crate::journal_coalesces(&entry(f, json!(null)), f, &json!(null)));
}

#[test]
fn journal_keeps_the_newest_entries() {
    let mut s = session();
    let t = new_query(&mut s, "");
    for _ in 0..10_001 {
        s.execute("tab.activate", json!({"tab": t.0})).unwrap();
    }
    // 10,002 entries pushed; each time the journal passes 10,000 the oldest 5,000 go.
    let mut expected = 0;
    for _ in 0..1 + 10_001 {
        expected += 1;
        if expected > 10_000 {
            expected -= 5_000;
        }
    }
    assert_eq!(expected, 5_002);
    assert_eq!(s.journal().len(), expected);
    assert_eq!(s.journal()[0].0, "tab.activate", "the oldest entries went first");
}

#[test]
fn unknown_and_disabled() {
    let mut s = session();
    assert_eq!(s.execute("nope", json!({})).unwrap_err().code(), "unknownCommand");
    assert_eq!(s.execute("query.setText", json!({"text": "a"})).unwrap_err().code(), "disabled");
}

#[test]
fn errors_carry_codes_and_data() {
    let mut s = session();
    let e = s.execute("nope", json!({})).unwrap_err();
    assert_eq!(e.data(), json!({"command": "nope"}));
    let e = s.execute("query.setText", json!({"text": "a"})).unwrap_err();
    assert_eq!(e.data()["command"], "query.setText");
    assert!(e.data()["why"].as_str().is_some_and(|w| !w.is_empty()));
    let e = s.execute("tab.newQuery", json!({"text": 5})).unwrap_err();
    assert_eq!(e.code(), "badParams");
    assert_eq!(e.data()["command"], "tab.newQuery", "the helpers' BadParams gets the command id");
    assert!(e.to_string().contains("text"), "{e}");
}

#[test]
fn needs_codes_and_data() {
    use crate::{EndAbout, Need, Running, TransactionState};
    let cases = [
        (Need::HostKey { host: "h".into(), key_type: "ssh-ed25519".into(), fingerprint: "SHA256:x".into() }, "needsHostKey"),
        (Need::Passphrase { key: "/k".into() }, "needsPassphrase"),
        (Need::Password, "needsPassword"),
        (Need::SshPassword, "needsSshPassword"),
        (Need::Confirm { what: "queryText".into() }, "needsConfirm"),
    ];
    for (need, code) in cases {
        assert_eq!(EngineError::Needs { need, message: "m".into() }.code(), code);
    }
    let end = |state, about, lost: Option<&str>, running| EngineError::Needs {
        need: Need::EndTransaction { state, about, name: "Query 1".into(), lost: lost.map(str::to_owned), running },
        message: "m".into(),
    };
    let e = end(TransactionState::Open, EndAbout::Tab, None, None);
    assert_eq!(
        (e.code(), e.data()),
        ("needsTransactionEnd", json!({"state": "open", "about": "tab", "name": "Query 1", "lost": null, "running": null}))
    );
    let running = Some(Running { title: "Query 2".into(), count: 1 });
    let e = end(TransactionState::Unknown, EndAbout::Connection, Some("The text of 1 query tab will be lost."), running);
    let data = json!({
        "state": "unknown", "about": "connection", "name": "Query 1",
        "lost": "The text of 1 query tab will be lost.", "running": {"title": "Query 2", "count": 1},
    });
    assert_eq!(e.data(), data);
    assert_eq!(end(TransactionState::Failed, EndAbout::Tab, None, None).data()["state"], "failed");
    let e = EngineError::Needs {
        need: Need::HostKey { host: "h".into(), key_type: "ssh-ed25519".into(), fingerprint: "SHA256:x".into() },
        message: "m".into(),
    };
    assert_eq!(e.data(), json!({"host": "h", "keyType": "ssh-ed25519", "fingerprint": "SHA256:x"}));
    let db = EngineError::Db { code: "connectionLost", message: "gone".into(), data: json!({"x": 1}) };
    assert_eq!((db.code(), db.data()), ("connectionLost", json!({"x": 1})));
    assert_eq!(EngineError::Busy("apply in progress".into()).code(), "busy");
    assert_eq!(EngineError::Timeout.code(), "timeout");
    assert_eq!(EngineError::Config("c".into()).code(), "config");
    assert_eq!(EngineError::Disabled { id: "a".into(), why: "b".into() }.code(), "disabled");
}

#[test]
fn params_must_be_an_object() {
    let mut s = session();
    assert_eq!(s.execute("tab.newQuery", json!([1, 2])).unwrap_err().code(), "badParams");
    assert_eq!(s.execute("tab.newQuery", json!("text")).unwrap_err().code(), "badParams");
    // `null` counts as no params.
    assert!(s.execute("tab.newQuery", Json::Null).is_ok());
}

#[test]
fn param_helpers_name_the_key() {
    let p = json!({"s": "x", "n": 3, "neg": -1, "f": 1.5, "b": true, "nul": null, "t": 7});
    assert_eq!(p::str(&p, "s").unwrap(), "x");
    assert_eq!(p::opt_str(&p, "missing").unwrap(), None);
    assert_eq!(p::opt_str(&p, "nul").unwrap(), None);
    assert_eq!(p::usize(&p, "n").unwrap(), 3);
    assert_eq!(p::opt_usize(&p, "missing").unwrap(), None);
    assert!(p::bool_or(&p, "missing", true).unwrap());
    assert!(p::bool_or(&p, "b", false).unwrap());
    assert_eq!(p::tab_id(&p, "t").unwrap(), TabId(7));
    assert_eq!(p::opt_tab_id(&p, "missing").unwrap(), None);
    let fails = [
        p::str(&p, "n").map(|_| ()),
        p::str(&p, "missing").map(|_| ()),
        p::opt_str(&p, "n").map(|_| ()),
        p::usize(&p, "neg").map(|_| ()),
        p::usize(&p, "f").map(|_| ()),
        p::usize(&p, "s").map(|_| ()),
        p::opt_usize(&p, "s").map(|_| ()),
        p::bool_or(&p, "s", true).map(|_| ()),
        p::tab_id(&p, "missing").map(|_| ()),
        p::opt_tab_id(&p, "neg").map(|_| ()),
    ];
    for (i, r) in fails.into_iter().enumerate() {
        match r {
            Err(EngineError::BadParams { msg, .. }) => assert!(msg.contains('`'), "case {i}: {msg}"),
            other => panic!("case {i}: {other:?}"),
        }
    }
}

#[test]
fn registry_ids_are_unique_and_shortcuts_set() {
    let s = session();
    let infos = s.commands();
    let mut ids: Vec<&str> = infos.iter().map(|c| c.id).collect();
    ids.sort_unstable();
    let before = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), before, "duplicate command ids");
    let get = |id: &str| infos.iter().find(|c| c.id == id).unwrap();
    assert_eq!(get("tab.newQuery").shortcut, Some("Ctrl+T"));
    assert_eq!(get("tab.close").shortcut, Some("Ctrl+W"));
    assert_eq!(get("tab.newQuery").menu, ["File"]);
    let json = serde_json::to_value(get("tab.close")).unwrap();
    assert_eq!(json["disabledReason"], "no tab is open");
    assert_eq!(json["enabled"], false);
}

#[test]
fn new_query_tabs_are_numbered_and_active() {
    let mut s = session();
    let a = new_query(&mut s, "");
    let b = new_query(&mut s, "select 2");
    assert_ne!(a, b);
    assert_eq!(s.state().active, Some(b));
    let titles: Vec<String> = s.state().tabs.iter().map(Tab::title).collect();
    assert_eq!(titles, ["Query 1", "Query 2"]);
    s.execute("tab.close", json!({"tab": a.0})).unwrap();
    new_query(&mut s, "");
    let titles: Vec<String> = s.state().tabs.iter().map(Tab::title).collect();
    assert_eq!(titles, ["Query 2", "Query 1"], "the lowest free number is reused");
    let list = s.execute("tab.list", json!({})).unwrap();
    let Outcome::Done(list) = list else { panic!() };
    assert_eq!(list["tabs"].as_array().unwrap().len(), 2);
    assert_eq!(list["tabs"][0]["kind"], "query");
}

#[test]
fn set_text_changes_the_active_query_tab() {
    let mut s = session();
    let a = new_query(&mut s, "a");
    let b = new_query(&mut s, "b");
    s.execute("tab.activate", json!({"tab": a.0})).unwrap();
    s.execute("query.setText", json!({"text": "select 'a;b' -- 🐙"})).unwrap();
    let text = |s: &Session, t: TabId| match s.state().tab(t) {
        Some(Tab::Query(q)) => q.text.clone(),
        _ => panic!("no query tab {t:?}"),
    };
    assert_eq!(text(&s, a), "select 'a;b' -- 🐙");
    assert_eq!(text(&s, b), "b");
    assert_eq!(s.inspect()["query"]["text"], "select 'a;b' -- 🐙");
    assert_eq!(s.execute("tab.activate", json!({"tab": 42})).unwrap_err().code(), "badParams");
}

#[test]
fn closing_query_tab_with_text_needs_confirmation() {
    let mut s = session();
    new_query(&mut s, "select 1");
    let e = s.execute("tab.close", json!({})).unwrap_err();
    assert_eq!(e.code(), "needsConfirm");
    assert_eq!(s.state().tabs.len(), 1);
    s.execute("tab.close", json!({"force": true})).unwrap();
    assert!(s.state().tabs.is_empty());
    assert_eq!(s.state().active, None);
}

#[test]
fn blank_query_tab_closes_without_asking() {
    let mut s = session();
    new_query(&mut s, "  \n\t ");
    s.execute("tab.close", json!({})).unwrap();
    assert!(s.state().tabs.is_empty());
}

#[test]
fn closing_the_active_tab_activates_a_neighbour() {
    let mut s = session();
    let a = new_query(&mut s, "");
    let b = new_query(&mut s, "");
    let c = new_query(&mut s, "");
    s.execute("tab.activate", json!({"tab": b.0})).unwrap();
    s.execute("tab.close", json!({})).unwrap();
    assert_eq!(s.state().active, Some(c), "the tab to the right");
    s.execute("tab.close", json!({})).unwrap();
    assert_eq!(s.state().active, Some(a), "the last tab: the one to the left");
    let d = new_query(&mut s, "");
    s.execute("tab.close", json!({"tab": a.0})).unwrap();
    assert_eq!(s.state().active, Some(d), "closing another tab keeps the active one");
}

#[test]
fn jobs_finish_through_pump_and_wait() {
    let mut s = session();
    let Outcome::Started(j) = s.execute("test.sleepJob", json!({"ms": 50})).unwrap() else { panic!() };
    assert!(s.busy());
    assert_eq!(s.wait(j, Duration::from_secs(5)).unwrap(), json!({"slept": 50}));
    assert!(!s.busy());
}

#[test]
fn pump_returns_finished_jobs() {
    let mut s = session();
    let j = started(s.execute("test.sleepJob", json!({"ms": 10})).unwrap());
    let mut got = Vec::new();
    for _ in 0..500 {
        got.extend(s.pump());
        if !got.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(got, vec![(j, Ok(json!({"slept": 10})))]);
    assert!(!s.busy());
    assert!(s.pump().is_empty());
}

#[test]
fn results_applied_while_waiting_come_from_the_next_pump() {
    let mut s = session();
    let first = started(s.execute("test.sleepJob", json!({"ms": 10})).unwrap());
    let second = started(s.execute("test.sleepJob", json!({"ms": 200})).unwrap());
    assert_eq!(s.wait(second, Duration::from_secs(5)).unwrap(), json!({"slept": 200}));
    assert_eq!(s.pump(), vec![(first, Ok(json!({"slept": 10})))]);
    // A finished job not yet pumped can still be waited for.
    let third = started(s.execute("test.sleepJob", json!({"ms": 10})).unwrap());
    assert!(s.wait_idle(Duration::from_secs(5)));
    assert_eq!(s.wait(third, Duration::from_secs(1)).unwrap(), json!({"slept": 10}));
    assert!(s.pump().is_empty());
    assert_eq!(s.wait(third, Duration::from_secs(1)).unwrap_err().code(), "badParams", "already delivered");
}

#[test]
fn run_blocking_returns_done_and_job_results() {
    let mut s = session();
    assert_eq!(s.run_blocking("tab.newQuery", json!({}), Duration::from_secs(1)).unwrap(), json!({"tab": 1}));
    assert_eq!(s.run_blocking("test.sleepJob", json!({"ms": 5}), Duration::from_secs(5)).unwrap(), json!({"slept": 5}));
    assert_eq!(s.run_blocking("nope", json!({}), Duration::from_secs(1)).unwrap_err().code(), "unknownCommand");
}

#[test]
fn wait_times_out() {
    let mut s = session();
    let j = started(s.execute("test.sleepJob", json!({"ms": 2000})).unwrap());
    assert_eq!(s.wait(j, Duration::from_millis(50)).unwrap_err().code(), "timeout");
    assert!(s.busy());
    assert!(s.wait_idle(Duration::from_secs(5)));
    assert!(!s.busy());
}

#[test]
fn wait_idle_times_out_while_a_job_runs() {
    let mut s = session();
    started(s.execute("test.sleepJob", json!({"ms": 1000})).unwrap());
    assert!(!s.wait_idle(Duration::from_millis(20)));
    assert!(s.wait_idle(Duration::from_secs(5)));
    assert!(s.wait_idle(Duration::ZERO), "nothing runs");
    // A huge timeout must not overflow the deadline.
    assert!(s.wait_idle(Duration::MAX));
}

#[test]
fn panicking_job_becomes_internal() {
    let mut s = session();
    new_query(&mut s, "keep");
    let j = started(s.execute("test.sleepJob", json!({"ms": 1, "panic": "job"})).unwrap());
    let e = s.wait(j, Duration::from_secs(5)).unwrap_err();
    assert_eq!(e.code(), "internal");
    assert_eq!(e.data()["command"], "test.sleepJob");
    assert!(!s.busy());
    assert_eq!(s.state().tabs.len(), 1);
}

/// A query run whose result was never applied (its future or its `Apply` panicked) may have
/// moved the query connection: once it has ended, the database it is in is unknown, and so is
/// its transaction. Another job's end leaves them alone.
#[test]
fn a_query_run_left_unapplied_leaves_the_database_not_known() {
    let home = dbee_testkit::temp_home(None, None);
    let config = dbee_config::ConnectionConfig { kind: dbee_config::DbKind::Sqlite, file: Some(home.home.join("t.sqlite")), ..Default::default() };
    let mut s = Session::new(SessionOptions { drivers: dbee_drivers::all(), ..options() }).unwrap();
    s.run_blocking("connection.open", json!({ "config": config, "createFile": true }), Duration::from_secs(30)).unwrap();
    let shop = || CurrentDatabase::known(Some("shop".into()));
    let (run, other) = (crate::JobId(901), crate::JobId(902));
    let c = s.state.connection_mut(crate::Which::Active).unwrap();
    c.query_database = shop();
    c.query_run = Some(QueryRun { job: run, stop: Arc::default() });
    s.job_ended(other);
    let c = s.state.connection(crate::Which::Active).unwrap();
    assert_eq!((c.query_run.as_ref().map(|r| r.job), &c.query_database), (Some(run), &shop()), "another job's end");
    s.job_ended(run);
    let c = s.state.connection(crate::Which::Active).unwrap();
    assert_eq!((c.query_run.as_ref().map(|r| r.job), &c.query_database), (None, &CurrentDatabase { known: false, ..shop() }));
    let unknown = crate::Transaction { state: dbee_driver::TransactionState::Unknown, tab: None };
    assert_eq!(c.transaction, Some(unknown));
}

/// An import tab opens (one per target: opening it again brings it forward), is listed
/// with its kind and title, keeps its place across a reconnect with its preview's job dropped,
/// and closes as any tab does, by itself or with its connection.
#[test]
fn import_tab_opens_closes_and_survives_reconnect() {
    use crate::cmd::import::ImportInto;
    let home = dbee_testkit::temp_home(None, None);
    let config = dbee_config::ConnectionConfig { kind: dbee_config::DbKind::Sqlite, file: Some(home.home.join("t.sqlite")), ..Default::default() };
    let mut s = Session::new(SessionOptions { drivers: dbee_drivers::all(), ..options() }).unwrap();
    let t = Duration::from_secs(30);
    s.run_blocking("connection.open", json!({ "config": config, "createFile": true }), t).unwrap();
    let c = s.state.connection(crate::Which::Active).unwrap().id;
    let prices = || ImportInto::Table(TableRef { schema: "main".into(), name: "prices".into() });
    let id = s.state.open_import(c, prices());
    let new = s.state.open_import(c, ImportInto::NewTable { schema: "main".into() });
    assert_eq!(s.state.open_import(c, prices()), id, "the one open is brought forward");
    assert_eq!(s.state().active, Some(id));
    let summary = |s: &Session, id| s.state().tab(id).map(Tab::summary);
    assert_eq!(summary(&s, id), Some(json!({ "id": id, "kind": "import", "title": "Import into prices", "connection": c })));
    assert_eq!(summary(&s, new).map(|t| t["title"].clone()), Some(json!("New table")), "SQLite's main goes unsaid");
    if let Some(Tab::Import(i)) = s.state.tab_mut(id) {
        i.previewing = Some(crate::JobId(77));
    }
    s.run_blocking("connection.reconnect", json!({}), t).unwrap();
    let Some(Tab::Import(i)) = s.state().tab(id) else { panic!("the import tab survives the reconnect") };
    assert_eq!((i.previewing, &i.into, i.connection), (None, &prices(), c), "its preview ran on the old connection");
    s.execute("tab.close", json!({ "tab": id.0 })).unwrap();
    assert!(s.state().tab(id).is_none(), "closed");
    s.run_blocking("connection.close", json!({}), t).unwrap();
    assert!(s.state().tabs.is_empty(), "closed with its connection");
}

#[test]
fn panicking_apply_restores_the_state() {
    let mut s = session();
    new_query(&mut s, "keep");
    let before = s.inspect();
    let j = started(s.execute("test.sleepJob", json!({"ms": 1, "panic": "apply"})).unwrap());
    let e = s.wait(j, Duration::from_secs(5)).unwrap_err();
    assert_eq!(e.code(), "internal");
    assert_eq!(s.inspect(), before);
    assert!(!s.busy());
}

#[test]
fn notify_is_called_after_each_result() {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let mut s = Session::new(SessionOptions {
        notify: Some(Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        })),
        ..options()
    })
    .unwrap();
    for ms in [1, 5] {
        let j = started(s.execute("test.sleepJob", json!({ "ms": ms })).unwrap());
        s.wait(j, Duration::from_secs(5)).unwrap();
    }
    // The worker sends the result first and calls `notify` after it, so `wait` can return
    // before the last call: poll.
    let deadline = Instant::now() + Duration::from_secs(5);
    while count.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[test]
fn result_for_closed_tab_is_ignored() {
    let mut s = session();
    let t = new_query(&mut s, "select pg_sleep(1)");
    let j = started(s.execute("test.sleepJob", json!({"ms": 100, "tab": t.0})).unwrap());
    match s.state().tab(t) {
        Some(Tab::Query(q)) => assert_eq!(q.running, Some(j)),
        other => panic!("{other:?}"),
    }
    s.execute("tab.close", json!({"tab": t.0, "force": true})).unwrap();
    assert!(s.wait(j, Duration::from_secs(5)).is_ok());
    assert!(s.state().tabs.is_empty());
    assert_eq!(s.state().active, None);
}

#[test]
fn finished_job_clears_its_tab() {
    let mut s = session();
    let t = new_query(&mut s, "");
    let j = started(s.execute("test.sleepJob", json!({"ms": 1, "tab": t.0})).unwrap());
    assert_eq!(s.inspect()["query"]["running"], json!(j.0));
    s.wait(j, Duration::from_secs(5)).unwrap();
    assert_eq!(s.inspect()["query"]["running"], Json::Null);
}

#[test]
fn inspect_summarises_the_session() {
    let mut s = session();
    let i = s.inspect();
    assert_eq!(i["screen"], "connections");
    assert_eq!(i["connection"], Json::Null);
    assert_eq!(i["connections"], json!([]));
    assert_eq!(i["active"], Json::Null);
    assert_eq!(i["secretStore"], "memory");
    let t = new_query(&mut s, "select 1");
    let j = started(s.execute("test.sleepJob", json!({"ms": 1000})).unwrap());
    let i = s.inspect();
    assert_eq!(i["active"], json!(t.0));
    assert_eq!(i["tabs"], json!([{"id": t.0, "kind": "query", "title": "Query 1", "connection": null}]));
    assert_eq!(i["query"]["text"], "select 1");
    assert_eq!(i["table"], Json::Null);
    assert_eq!(i["jobs"], json!([{"job": j.0, "label": "test.sleepJob"}]));
    assert!(s.wait_idle(Duration::from_secs(5)));
}

#[test]
fn corrupt_connections_file_gives_a_store_warning() {
    let home = dbee_testkit::temp_home(None, None);
    std::fs::write(home.home.join(dbee_config::store::FILE), "{ not json").unwrap();
    let s = Session::new(SessionOptions { config_dir: Some(home.home.clone()), ..options() }).unwrap();
    let w = s.state().store_warning.clone().unwrap();
    assert!(w.contains("damaged"), "{w}");
    assert_eq!(s.inspect()["storeWarning"], json!(w));
    let clean = Session::new(options()).unwrap();
    assert_eq!(clean.state().store_warning, None);
}

#[test]
fn jobs_started_by_a_panicking_command_are_orphaned() {
    let mut s = session();
    new_query(&mut s, "keep");
    let before = s.inspect();
    assert_eq!(s.execute("test.panicAfterJob", json!({})).unwrap_err().code(), "internal");
    // The job is not aborted: it runs to its end, and then its result is dropped.
    assert!(s.wait_idle(Duration::from_secs(5)));
    let results = s.pump();
    assert_eq!(results.len(), 1, "{results:?}");
    let e = results[0].1.clone().unwrap_err();
    assert_eq!((e.code(), e.data()["command"].as_str()), ("internal", Some("test.mark")));
    assert_eq!(s.state().store_warning, None, "the orphan's Apply must not run");
    assert_eq!(s.inspect(), before);
}

#[test]
fn jobs_started_by_a_panicking_apply_are_orphaned() {
    let mut s = session();
    let before = s.inspect();
    let j = started(s.execute("test.sleepJob", json!({"ms": 1, "panic": "applyAfterJob"})).unwrap());
    assert_eq!(s.wait(j, Duration::from_secs(5)).unwrap_err().code(), "internal");
    assert!(s.wait_idle(Duration::from_secs(5)));
    let results = s.pump();
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].1.clone().unwrap_err().code(), "internal");
    assert_eq!(s.state().store_warning, None, "the orphan's Apply must not run");
    assert_eq!(s.inspect(), before);
}

#[test]
fn jobs_of_a_successful_command_are_not_orphaned_by_a_later_panic() {
    let mut s = session();
    let j = started(s.execute("test.sleepJob", json!({"ms": 50})).unwrap());
    assert_eq!(s.execute("test.panic", json!({})).unwrap_err().code(), "internal");
    assert_eq!(s.wait(j, Duration::from_secs(5)).unwrap(), json!({"slept": 50}));
}

/// Drops a session whose job sleeps 10 s inside async code; how long the drop took.
fn drop_in_async_code() -> Duration {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut s = session();
    started(s.execute("test.sleepJob", json!({"ms": 10_000})).unwrap());
    let t = Instant::now();
    rt.block_on(async move { drop(s) });
    t.elapsed()
}

#[test]
fn session_can_be_dropped_inside_async_code() {
    drop_in_async_code();
}

#[test]
#[ignore = "timing; run with --ignored --nocapture"]
fn dropping_a_session_waits_for_no_job() {
    let took = drop_in_async_code();
    println!("dropping a session with a 10 s job: {took:?}");
    assert!(took < Duration::from_secs(5), "dropping waited for the job: {took:?}");
}

#[test]
fn session_is_send() {
    fn send<T: Send>() {}
    send::<Session>();
}

// ---- M4 skeleton ------------------------------------------------------------------------

/// A session with one open connection on a stand-in server (no network): a catalog with schema
/// `shop` and its table `orders`, writable or read-only.
fn m4_session(read_only: bool) -> Session {
    use dbee_core::{Catalog, RelKind, SchemaInfo, TableInfo};
    let mut s = session();
    let orders = TableInfo {
        table: TableRef { schema: "shop".into(), name: "orders".into() },
        kind: RelKind::Table,
        columns: Vec::new(),
        primary_key: Vec::new(),
        unique_keys: Vec::new(),
        foreign_keys: Vec::new(),
        estimated_rows: Some(5),
        no_edit_reason: None,
    };
    let catalog = Catalog { schemas: vec![SchemaInfo { name: "shop".into(), system: false, tables: vec![orders] }], default_schema: None };
    let conn: Arc<dyn dbee_driver::Connection> = Arc::new(crate::turns::tests::Quick::default());
    let mut info = conn.info().clone();
    info.read_only = read_only;
    let c = crate::Connected {
        id: s.state.take_connection_id(),
        config: dbee_config::ConnectionConfig { database: "shop".into(), ..Default::default() },
        info,
        dialect: dbee_sql::Dialect::Postgres,
        catalog: Arc::new(catalog),
        lost: false,
        browse: crate::turns::InTurn::new(conn),
        query: None,
        query_database: CurrentDatabase::default(),
        query_run: None,
        session_moves: 0,
        transaction: None,
        tunnel: None,
        credentials: Default::default(),
        apply_gate: None,
        replacing: None,
    };
    s.state.connections.push(c);
    s.state.screen = crate::Screen::Workspace;
    s
}

/// A query tab on the stand-in connection with one result of two rows, active.
fn query_with_result(s: &mut Session) -> TabId {
    let t = new_query(s, "select 1");
    let result = dbee_core::ResultSet { rows: vec![vec![Some("1".into())], vec![Some("2".into())]], complete: true, ..Default::default() };
    let connection = s.state.connections.first().map(|c| c.id);
    if let Some(Tab::Query(q)) = s.state.tab_mut(t) {
        q.connection = connection;
        q.results.push(crate::state::StatementOutcome::new(0..8, Arc::new(result), 3).with_statement("select 1"));
    }
    t
}

const M4_COMMANDS: &[(&str, &str, &[&str])] = &[
    ("table.export", "Export Table…", &["File"]),
    ("schema.exportTables", "Export Tables…", &[]),
    ("query.export", "Export Result…", &["Query"]),
    ("table.import", "Import into Table…", &["File"]),
    ("schema.importNewTable", "Import as New Table…", &["File"]),
    ("import.preview", "Preview Import", &[]),
    ("export.cancel", "Cancel Export", &[]),
    ("import.cancel", "Cancel Import", &[]),
    ("database.export", "Export Database…", &["File"]),
    ("database.import", "Import Database…", &["File"]),
    ("database.inspectFile", "Inspect Dump File", &[]),
    ("database.findTools", "Find Database Tools", &[]),
    ("database.setTool", "Choose Database Tool", &[]),
    ("database.undoInterrupted", "Undo Interrupted Import", &[]),
];

#[test]
fn m4_commands_are_registered_with_menus() {
    let s = session();
    let listed = s.commands();
    for (id, label, menu) in M4_COMMANDS {
        let info = listed.iter().find(|c| c.id == *id).unwrap_or_else(|| panic!("`{id}` is not registered"));
        assert_eq!((info.label, info.menu), (*label, *menu), "{id}");
        let spec = cmd::find(id).unwrap();
        assert!(!spec.journal && !spec.undoable, "{id} is neither journaled nor undoable");
    }
    // No connection: every one of them but the two that need none is off, saying why.
    for c in listed.iter().filter(|c| M4_COMMANDS.iter().any(|(id, _, _)| *id == c.id)) {
        let free = ["database.inspectFile", "database.setTool"].contains(&c.id);
        assert_eq!(c.enabled, free, "{}: {:?}", c.id, c.disabled_reason);
        if !free {
            assert_eq!(c.disabled_reason.as_deref(), Some(cmd::NOT_CONNECTED), "{}", c.id);
        }
    }
}

#[test]
fn m4_commands_refuse_on_read_only() {
    let s = m4_session(true);
    for id in ["table.import", "schema.importNewTable", "import.preview", "database.import", "database.undoInterrupted"] {
        assert_eq!(s.enabled(id), Err(cmd::READ_ONLY.to_owned()), "{id}");
    }
    // Reading is fine on a read-only connection.
    for id in ["table.export", "schema.exportTables", "database.export", "export.cancel", "import.cancel", "database.findTools"] {
        assert_eq!(s.enabled(id), Ok(()), "{id}");
    }
    // A result is exported from a query tab that shows one.
    assert_eq!(s.enabled("query.export"), Err(cmd::NO_QUERY_TAB.to_owned()));
    let mut s = m4_session(true);
    new_query(&mut s, "select 1");
    assert_eq!(s.enabled("query.export"), Err(cmd::query::NO_RESULT.to_owned()));
    query_with_result(&mut s);
    assert_eq!(s.enabled("query.export"), Ok(()));
    let mut s = m4_session(true);
    let e = s.execute("database.import", json!({ "path": "/tmp/x.sql", "into": "new" })).unwrap_err();
    assert_eq!(e, EngineError::Disabled { id: "database.import".into(), why: cmd::READ_ONLY.into() });
    // A connection the settings make read-only counts too.
    let mut s = m4_session(false);
    s.state.connections[0].config.read_only = true;
    assert_eq!(s.enabled("table.import"), Err(cmd::READ_ONLY.to_owned()));
}

#[test]
fn m4_commands_answer_comes_later() {
    let mut s = m4_session(false);
    let query = query_with_result(&mut s);
    let c = s.state.connections[0].id;
    let import = s.state.open_import(c, crate::cmd::import::ImportInto::Table(TableRef { schema: "shop".into(), name: "orders".into() }));
    s.state.active = Some(query);
    // `table.export`, `schema.exportTables`, `query.export` (`crates/engine/tests/export.rs`,
    // `query_export.rs`), `table.import`, `schema.importNewTable` and `import.preview` in any
    // encoding (`import.rs`), `database.findTools` and `database.setTool` (`cmd::database`'s
    // tests), `database.inspectFile` and `database.import` on PostgreSQL
    // (`crates/engine/tests/database_import.rs`) run.
    let runs = [("database.undoInterrupted", json!({ "journal": "1" }))];
    for (id, params) in runs {
        assert_eq!(s.execute(id, params), Err(EngineError::Disabled { id: id.into(), why: cmd::COMES_LATER.into() }), "{id}");
    }
    // The params are parsed before that: a wrong one is named.
    for (id, params) in [
        ("table.export", json!({ "schema": "shop", "table": "orders", "path": "/tmp/o.csv", "format": "xlsx" })),
        ("table.export", json!({ "schema": "shop", "path": "/tmp/o.csv" })),
        ("import.preview", json!({ "tab": import.0, "path": "/tmp/in.csv", "rows": 101 })),
        (
            "schema.importNewTable",
            json!({ "schema": "shop", "path": "/tmp/in.json", "newColumns": [{ "from": "a", "name": "a", "type": "text); DROP TABLE t; --" }] }),
        ),
        ("import.preview", json!({ "tab": query.0, "path": "/tmp/in.csv" })),
        ("table.import", json!({ "schema": "shop", "table": "orders", "path": "/tmp/in.csv", "columns": [{ "table": "id", "from": true }] })),
        ("database.import", json!({ "path": "/tmp/shop.dump" })),
        ("database.export", json!({ "path": "/tmp/shop.dump", "format": "zip" })),
        ("database.setTool", json!({ "family": "sqlite", "path": null })),
    ] {
        assert!(matches!(s.execute(id, params.clone()), Err(EngineError::BadParams { .. })), "{id} {params}");
    }
    // Nothing runs, so a cancel sends nothing; that is no error.
    for id in ["export.cancel", "import.cancel"] {
        assert_eq!(s.execute(id, json!({})).unwrap(), Outcome::Done(json!({ "job": null, "sent": false })), "{id}");
    }
}

/// `dialog: true` opens the import page only for something rows can go into: a table of the
/// catalog, a schema of it.
#[test]
fn import_dialog_refuses_what_takes_no_rows() {
    let mut s = m4_session(false);
    let mut view = s.state.connections[0].catalog.schemas[0].tables[0].clone();
    view.table.name = "recent".into();
    view.kind = dbee_core::RelKind::View;
    Arc::make_mut(&mut s.state.connections[0].catalog).schemas[0].tables.push(view);
    for (id, params, says) in [
        ("table.import", json!({ "schema": "shop", "table": "recent", "dialog": true }), "is a view"),
        ("table.import", json!({ "schema": "shop", "table": "gone", "dialog": true }), "no table"),
        ("table.import", json!({ "schema": "shop", "dialog": true }), "go together"),
        ("schema.importNewTable", json!({ "schema": "elsewhere", "dialog": true }), "no schema"),
    ] {
        let e = s.execute(id, params).unwrap_err();
        assert!(matches!(&e, EngineError::BadParams { msg, .. } if msg.contains(says)), "{id}: {e:?}");
    }
    let e = s.execute("table.import", json!({ "dialog": true })).unwrap_err();
    assert_eq!(e, EngineError::Disabled { id: "table.import".into(), why: cmd::table::NO_TABLE_TAB.into() }, "no table tab is active");
    assert!(s.state.tabs.is_empty(), "no tab opened");
    let done = s.execute("schema.importNewTable", json!({ "dialog": true })).unwrap();
    let Outcome::Done(done) = done else { panic!("{done:?}") };
    let tab = crate::TabId(done["tab"].as_u64().unwrap());
    assert_eq!(s.inspect()["import"]["into"], json!({ "schema": "shop", "newTable": true }), "the catalog's one schema");
    let e = s.execute("table.import", json!({ "tab": tab.0, "dialog": true })).unwrap_err();
    assert!(matches!(&e, EngineError::BadParams { msg, .. } if msg.contains("shows no table")), "{e:?}");
}

/// What the system says about a file that cannot be written is said in plain words, with what to
/// do where there is one thing to do; never its error number.
#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_written_is_said_in_plain_words() {
    let path = std::path::Path::new("/home/someone/ro/x.csv");
    for (errno, says) in [
        (13, "dbee can't write /home/someone/ro/x.csv: permission denied. Choose a folder you can write to."),
        (2, "dbee can't write /home/someone/ro/x.csv: its folder is not there."),
        (28, "dbee can't write /home/someone/ro/x.csv: the disk is full. Free some space, or choose another disk."),
        (36, "dbee can't write /home/someone/ro/x.csv: its name is too long."),
    ] {
        let e = crate::transfers::file_failed(path, std::io::Error::from_raw_os_error(errno).to_string());
        assert_eq!(e.to_string(), says, "{errno}");
        assert_eq!(e.data()["path"], json!(path));
    }
    // A reason of dbee's own stays as it is.
    let e = crate::transfers::file_failed(path, "it is not a folder");
    assert_eq!(e.to_string(), "dbee can't write /home/someone/ro/x.csv: it is not a folder.");
    // Inside the home folder the words say `~`; the data keeps the whole path.
    use crate::transfers::as_said;
    let home = std::path::Path::new("/home/someone");
    assert_eq!(as_said(path, Some(home)), "~/ro/x.csv");
    assert_eq!(as_said(home, Some(home)), "~");
    assert_eq!(as_said(std::path::Path::new("/home/someone2/x.csv"), Some(home)), "/home/someone2/x.csv");
    assert_eq!(as_said(path, None), "/home/someone/ro/x.csv");
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from).filter(|h| h.is_absolute()) {
        let e = crate::transfers::file_failed(&home.join("ro/x.csv"), "it is not a folder");
        assert_eq!(e.to_string(), "dbee can't write ~/ro/x.csv: it is not a folder.");
        assert_eq!(e.data()["path"], json!(home.join("ro/x.csv")));
    }
}

/// A file name over 255 bytes is refused as too long, also in an isolated run, whose folder
/// check would otherwise answer first.
#[test]
fn a_name_too_long_is_refused_as_too_long() {
    let mut s = m4_session(false);
    let inside = std::env::temp_dir();
    let path = inside.join(format!("{}.csv", "n".repeat(300)));
    for allowed in [None, Some(vec![inside.clone()])] {
        s.allowed_dirs = allowed;
        let e = s.execute("table.export", json!({ "schema": "shop", "table": "orders", "path": path })).unwrap_err();
        assert_eq!(e.code(), "file", "{e:?}");
        assert_eq!(e.to_string(), "The file name is too long: 304 bytes, and a file name holds at most 255. Choose a shorter one.");
        assert_eq!(e.data()["path"], json!(path));
    }
}

#[test]
fn transfer_paths_are_absolute_and_inside_an_isolated_runs_folders() {
    let mut s = m4_session(false);
    for path in ["~/orders.csv", "orders.csv", "./orders.csv", "/tmp/a\u{0}b.csv"] {
        let e = s.execute("table.export", json!({ "schema": "shop", "table": "orders", "path": path })).unwrap_err();
        assert!(matches!(&e, EngineError::BadParams { msg, .. } if msg.contains("absolute path")), "{path}: {e:?}");
    }
    let inside = std::env::temp_dir();
    s.allowed_dirs = Some(vec![inside.join("dbee-m4-allowed-nowhere")]);
    let e = s.execute("table.export", json!({ "schema": "shop", "table": "orders", "path": inside.join("orders.csv") })).unwrap_err();
    assert_eq!(e.code(), "config", "{e:?}");
    assert_eq!(e.data()["path"], json!(inside.join("orders.csv")));
}

#[test]
fn dialog_param_pushes_a_dialog_request() {
    let mut s = m4_session(false);
    let q = query_with_result(&mut s);
    let opened = |s: &mut Session, id: &str, params: Json| -> (&'static str, Json) {
        let done = s.execute(id, params).unwrap();
        let mut requests = s.take_ui_requests();
        assert_eq!(requests.len(), 1, "{id}: {requests:?}");
        let Some(crate::UiRequest::Dialog { name, data }) = requests.pop() else { panic!("{id}: no dialog") };
        assert_eq!(done, Outcome::Done(json!({ "dialog": name })), "{id}");
        (name, data)
    };
    let (name, data) = opened(&mut s, "table.export", json!({ "schema": "shop", "table": "orders", "dialog": true }));
    assert_eq!(name, "export");
    assert_eq!((&data["schema"], &data["table"], &data["staged"], &data["filtered"]), (&json!("shop"), &json!("orders"), &json!(0), &json!(false)));
    assert_eq!(data["options"], json!({ "format": "csv", "header": true, "delimiter": "," }));
    // `shop.orders-YYYY-MM-DD-HHMM.csv`.
    let suggested = data["suggested"].as_str().unwrap();
    let stamp = suggested.strip_prefix("shop.orders-").and_then(|n| n.strip_suffix(".csv")).unwrap_or_else(|| panic!("{suggested}"));
    assert!(
        stamp.len() == 15 && stamp.bytes().enumerate().all(|(i, b)| if [4, 7, 10].contains(&i) { b == b'-' } else { b.is_ascii_digit() }),
        "{suggested}"
    );
    // From a table tab: how many changes it has staged, which the export leaves out.
    let tab = s.state.take_tab_id();
    let connection = s.state.connection(crate::Which::Active).unwrap().id;
    let mut t = TableTab::new(tab, connection, TableRef { schema: "shop".into(), name: "orders".into() }, vec![], PageView::default());
    for _ in 0..3 {
        Arc::make_mut(&mut t.edits).add_row(&dbee_core::ResultSet::default());
    }
    s.state.tabs.push(Tab::Table(t));
    s.state.active = Some(tab);
    let (_, data) = opened(&mut s, "table.export", json!({ "dialog": true }));
    assert_eq!(data["staged"], json!(3));
    s.state.tabs.retain(|t| t.id() != tab);
    s.state.active = Some(q);
    let (name, data) = opened(&mut s, "schema.exportTables", json!({ "schema": "shop", "dialog": true }));
    assert_eq!(name, "exportTables");
    assert_eq!(data["tables"], json!([{ "name": "orders", "kind": "table", "estimatedRows": 5 }]));
    let (name, data) = opened(&mut s, "query.export", json!({ "dialog": true }));
    assert_eq!(name, "queryExport");
    assert_eq!((&data["tab"], &data["shown"], &data["complete"], &data["statement"]), (&json!(q.0), &json!(2), &json!(true), &json!("select 1")));
    let (name, data) = opened(&mut s, "database.export", json!({ "dialog": true }));
    assert_eq!(name, "exportDatabase");
    assert_eq!((&data["database"], &data["tables"]), (&json!("shop"), &json!([{ "schema": "shop", "table": "orders" }])));
    let (name, _) = opened(&mut s, "database.import", json!({ "dialog": true }));
    assert_eq!(name, "importDatabase");
    // A dialog for a table that is not there opens nothing.
    assert!(matches!(s.execute("table.export", json!({ "schema": "shop", "table": "nope", "dialog": true })), Err(EngineError::BadParams { .. })));
    // Without a table named and with no table tab active, there is nothing to export.
    let e = s.execute("table.export", json!({ "dialog": true })).unwrap_err();
    assert_eq!(e, EngineError::Disabled { id: "table.export".into(), why: cmd::table::NO_TABLE_TAB.into() });
    assert!(s.take_ui_requests().is_empty());
}

/// A transfer marked running on the session's connection, as its command's job will mark it.
fn running_transfer(s: &mut Session, kind: crate::transfers::TransferKind) -> crate::JobId {
    let job = crate::JobId(77);
    let connection = s.state.connections[0].id;
    s.state.transfers.push(crate::transfers::Transfer {
        job,
        kind,
        connection,
        from: crate::transfers::TransferFrom::Table(TableRef { schema: "shop".into(), name: "orders".into() }),
        file: Some("/tmp/orders.csv".into()),
        started: Instant::now(),
        stop: Arc::default(),
        progress: Arc::default(),
    });
    job
}

#[test]
fn close_with_a_transfer_running_needs_confirm() {
    use crate::transfers::TransferKind;
    let mut s = m4_session(false);
    let job = running_transfer(&mut s, TransferKind::Export);
    // One transfer per connection: the others are off while it runs, cancels are not.
    assert_eq!(s.enabled("table.export"), Err(crate::transfers::EXPORT_RUNNING.to_owned()));
    assert_eq!(s.enabled("database.import"), Err(crate::transfers::EXPORT_RUNNING.to_owned()));
    assert_eq!(s.enabled("export.cancel"), Ok(()));
    let e = s.execute("connection.close", json!({})).unwrap_err();
    assert_eq!(e.code(), "needsConfirm");
    assert_eq!(e.data()["losses"][0]["what"], "transferRunning", "{}", e.data());
    assert!(e.to_string().contains("An export (/tmp/orders.csv) is still running"), "{e}");
    assert_eq!(s.state.connections.len(), 1, "nothing closed");
    // Cancel stops it once; an import's cancel leaves an export alone.
    assert_eq!(s.execute("import.cancel", json!({})).unwrap(), Outcome::Done(json!({ "job": null, "sent": false })));
    assert_eq!(s.execute("export.cancel", json!({})).unwrap(), Outcome::Done(json!({ "job": job, "sent": true })));
    assert_eq!(s.execute("export.cancel", json!({ "job": job.0 })).unwrap(), Outcome::Done(json!({ "job": job, "sent": false, "stopping": true })));
    assert_eq!(s.inspect()["transfers"][0]["stopping"], true);
    // With force the close goes ahead.
    let done = s.execute("connection.close", json!({ "force": true })).unwrap();
    assert!(matches!(done, Outcome::Done(_)));
    assert!(s.state.connections.is_empty());
}

#[test]
fn inspect_has_the_m4_keys() {
    let i = session().inspect();
    for key in ["transfers", "tools", "leftovers"] {
        assert_eq!(i[key], json!([]), "{key}");
    }
    assert!(i.as_object().unwrap().contains_key("lastTransfer"));
    assert_eq!(i["lastTransfer"], Json::Null);
    let mut s = m4_session(false);
    running_transfer(&mut s, crate::transfers::TransferKind::DatabaseImport);
    let t = &s.inspect()["transfers"][0];
    assert_eq!(
        (&t["job"], &t["kind"], &t["from"], &t["stopping"]),
        (&json!(77), &json!("databaseImport"), &json!({ "schema": "shop", "table": "orders" }), &json!(false))
    );
}

// ---- M4 skeleton: `connection.openDatabase` and the final shapes -------------------------------

#[test]
fn open_database_is_registered_and_needs_a_connection() {
    let s = session();
    let info = s.commands().into_iter().find(|c| c.id == "connection.openDatabase").expect("`connection.openDatabase` is registered");
    assert!(info.menu.is_empty(), "no menu: the import's OPEN runs it");
    let spec = cmd::find("connection.openDatabase").unwrap();
    assert!(!spec.journal && !spec.undoable, "neither journaled nor undoable");
    assert_eq!((info.enabled, info.disabled_reason.as_deref()), (false, Some(cmd::NOT_CONNECTED)));
    // Connected, read-only or not, it is on: its params are read, then the open starts.
    for read_only in [false, true] {
        let mut s = m4_session(read_only);
        assert_eq!(s.enabled("connection.openDatabase"), Ok(()));
        for params in [json!({}), json!({ "database": "" }), json!({ "database": 7 }), json!({ "database": "x", "force": "yes" })] {
            assert!(matches!(s.execute("connection.openDatabase", params.clone()), Err(EngineError::BadParams { .. })), "{params}");
        }
        let o = s.execute("connection.openDatabase", json!({ "database": "shop_new", "force": true }));
        assert!(!matches!(&o, Err(EngineError::Disabled { why, .. }) if why == cmd::COMES_LATER), "{o:?}");
    }
}

/// A confirmation covers what its question showed: the question's `confirm` token, sent back,
/// closes only while the losses pending are still the ones it listed; else the question comes
/// again with the new list.
#[test]
fn a_confirmation_covers_what_the_question_showed() {
    let token = |e: &EngineError| e.data()["confirm"].as_str().map(str::to_owned).unwrap_or_else(|| panic!("no token: {}", e.data()));
    let mut s = m4_session(false);
    pending(&mut s, &["queryText"]);
    let first = token(&s.execute("connection.close", json!({})).unwrap_err());
    // One tab with text has become two: asked again.
    pending(&mut s, &["queryText"]);
    let e = s.execute("connection.close", json!({ "confirm": first })).unwrap_err();
    assert_eq!(e.code(), "needsConfirm");
    assert_eq!(s.state.connections.len(), 1);
    let second = token(&e);
    assert_ne!(first, second);
    assert_eq!(s.execute("connection.close", json!({ "confirm": second })).map(|o| matches!(o, Outcome::Done(_))), Ok(true));
    // A transfer that ended while another started: not the one the question named.
    let mut s = m4_session(false);
    pending(&mut s, &["transferRunning"]);
    let asked = token(&s.execute("connection.close", json!({})).unwrap_err());
    s.state.transfers.clear();
    pending(&mut s, &["transferRunning"]);
    if let Some(t) = s.state.transfers.first_mut() {
        t.job = crate::JobId(78);
    }
    let e = s.execute("connection.close", json!({ "confirm": asked })).unwrap_err();
    assert_eq!(e.code(), "needsConfirm");
    assert!(s.state.transfers.iter().all(|t| !t.stop.is_set()), "nothing stopped");
    assert!(matches!(s.execute("connection.close", json!({ "confirm": 7 })), Err(EngineError::BadParams { .. })));
}

/// `connection.close`'s question, asked through `close_questions` with another sentence, as
/// `connection.openDatabase` asks it, and by `connection.close`: the same code, `data` and words
/// after the sentence.
#[test]
fn close_questions_are_one_function() {
    use crate::cmd::connection::close_questions;
    let asked = |s: &Session| close_questions(s, s.state.connections[0].id, "Open shop_new?", &[], None, false).err();
    let same = |s: &mut Session| {
        let f = asked(s).expect("a question");
        let c = s.execute("connection.close", json!({})).expect_err("a question");
        assert_eq!(s.state.connections.len(), 1, "a question closes nothing");
        assert_eq!((f.code(), f.data()), ("needsConfirm", c.data()), "{f:?} / {c:?}");
        let (f, c) = (f.to_string(), c.to_string());
        assert!(f.starts_with("Open shop_new?") && c.starts_with("Disconnect from "), "{f} / {c}");
        assert_eq!(f.strip_prefix("Open shop_new?"), c.split_once('?').map(|(_, rest)| rest), "the same words after the sentence");
    };
    let mut s = m4_session(false);
    assert_eq!(asked(&s), None);
    pending(&mut s, &["queryText"]);
    same(&mut s);
    pending(&mut s, &["openTransaction"]);
    same(&mut s);
    pending(&mut s, &["transferRunning"]);
    same(&mut s);
    // With `ending`, only a transfer is asked about.
    let id = s.state.connections[0].id;
    assert!(close_questions(&s, id, "Open shop_new?", &[], None, true).is_err());
    assert!(close_questions(&s, id, "Open shop_new?", &["transferRunning"], None, true).is_ok());
    s.state.transfers.clear();
    assert_eq!(close_questions(&s, id, "Open shop_new?", &[], None, true), Ok(true));
    assert!(matches!(s.execute("connection.close", json!({ "force": true })), Ok(Outcome::Done(_))));
    assert!(s.state.connections.is_empty());
}

/// The database commands' `data` as the wire carries it: `ToolState` with its `refusal`, each
/// error code with its `data`, `database.inspectFile`'s facts, `database.import`'s `replaced`, and
/// the database export's dialog data. What is checked is what a derive can get wrong: renames,
/// camelCase, keys absent or null when unknown, cuts.
#[test]
fn database_error_data_shapes() {
    use crate::cmd::database::{
        Cause, DatabaseError, Dependent, DumpKind, DumpSource, FileFacts, ForeignKeyFails, MadeBy, ObjectCounts, Refusal, Replaced, ToolFailed,
        ToolState, Versions,
    };
    use crate::transfers::Words;
    let refusal = Refusal {
        why: Words::new("sandboxed", "This build runs in a sandbox."),
        what_to_do: Words::new("useAnotherBuild", "Use the .deb, .rpm or AppImage build."),
    };
    let refusal_json = json!({ "why": refusal.why, "whatToDo": refusal.what_to_do });
    // ToolState: every key, `refusal` null when nothing is known to refuse.
    let none = serde_json::to_value(ToolState::default()).unwrap();
    let mut keys: Vec<&str> = none.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["chosen", "family", "formats", "found", "install", "needs", "refusal", "sandboxed"]);
    assert_eq!(none["refusal"], Json::Null);
    let tools = ToolState { family: "postgres".into(), refusal: Some(refusal.clone()), ..Default::default() };
    let mut s = m4_session(false);
    let id = s.state.connections[0].id;
    s.state.tools.push((id, tools.clone()));
    assert_eq!(s.inspect()["tools"], json!([{ "connection": id, "tools": serde_json::to_value(&tools).unwrap() }]));
    assert_eq!(s.inspect()["tools"][0]["tools"]["refusal"], refusal_json);

    // Each code with its `data`; the message is the error's words.
    let versions = Versions { file: "PostgreSQL 18".into(), server: "PostgreSQL 14".into() };
    let failed = ToolFailed {
        tool: "psql".into(),
        exit: Some(3),
        first_line: "ERROR: unrecognized configuration parameter".into(),
        known: Some(Cause::OlderTarget),
        object: Some("transaction_timeout".into()),
        versions: Some(versions.clone()),
    };
    let made_by = MadeBy { tool: "pg_dump".into(), version: Some("18.7".into()) };
    let cases = [
        (DatabaseError::ToolMissing(Box::new(tools.clone())), "toolMissing", serde_json::to_value(&tools).unwrap()),
        (DatabaseError::ToolRefused(refusal.clone()), "toolRefused", refusal_json.clone()),
        (
            DatabaseError::ToolFailed(failed.clone()),
            "toolFailed",
            json!({ "tool": "psql", "exit": 3, "firstLine": failed.first_line, "known": "olderTarget", "object": "transaction_timeout",
                    "versions": { "file": "PostgreSQL 18", "server": "PostgreSQL 14" } }),
        ),
        (
            DatabaseError::ToolFailed(ToolFailed { tool: "mysql".into(), exit: None, first_line: "killed".into(), ..Default::default() }),
            "toolFailed",
            json!({ "tool": "mysql", "exit": null, "firstLine": "killed" }),
        ),
        (
            DatabaseError::DumpMismatch { file_kind: DumpKind::MysqlSql, connection_kind: "postgres".into() },
            "dumpMismatch",
            json!({ "fileKind": "mysqlSql", "connectionKind": "postgres" }),
        ),
        (
            DatabaseError::DumpRefused {
                why: Words::new("notADumpStatement", "a statement no dump tool writes"),
                object: None,
                statement: Some("ALTER SYSTEM".into()),
                line: Some(4120),
                what_to_do: Words::new("useADump", "Use a file a dump tool made."),
            },
            "dumpRefused",
            json!({ "why": { "code": "notADumpStatement", "message": "a statement no dump tool writes" }, "statement": "ALTER SYSTEM", "line": 4120,
                    "whatToDo": { "code": "useADump", "message": "Use a file a dump tool made." } }),
        ),
        (DatabaseError::DumpIncomplete { made_by: made_by.clone() }, "dumpIncomplete", json!({ "madeBy": { "tool": "pg_dump", "version": "18.7" } })),
        (
            DatabaseError::ReplaceRefused {
                objects: vec![Dependent {
                    kind: "view".into(),
                    schema: Some("reports".into()),
                    name: "daily".into(),
                    depends_on: "shop.orders".into(),
                    change: None,
                }],
                what_to_do: Words::new("dropFirst", "Export them with the tables, or drop them first."),
            },
            "replaceRefused",
            json!({ "objects": [{ "kind": "view", "schema": "reports", "name": "daily", "dependsOn": "shop.orders" }],
                    "whatToDo": { "code": "dropFirst", "message": "Export them with the tables, or drop them first." } }),
        ),
        (
            DatabaseError::ForeignKeyFails(ForeignKeyFails {
                constraint: "invoices_order_id_fkey".into(),
                table: "public.invoices".into(),
                references: "public.orders".into(),
                sample: json!({ "order_id": "42" }),
            }),
            "foreignKeyFails",
            json!({ "constraint": "invoices_order_id_fkey", "table": "public.invoices", "references": "public.orders", "sample": { "order_id": "42" } }),
        ),
        (DatabaseError::ReplaceRunning { target: "app-db-1".into() }, "replaceRunning", json!({ "target": "app-db-1" })),
    ];
    for (error, code, data) in cases {
        assert_eq!(error.code(), code);
        let e = error.into_error("the words");
        assert_eq!((e.code(), e.data(), e.to_string()), (code, data, "the words".to_owned()));
    }
    // `object` cut at 256 characters: it comes from a tool's output.
    let long = ToolFailed { object: Some("é".repeat(1000)), ..failed };
    let object = DatabaseError::ToolFailed(long).into_error("x").data()["object"].as_str().unwrap().to_owned();
    assert_eq!(object.chars().count(), 256);

    // `database.inspectFile`'s facts and `database.import`'s `replaced`.
    let facts = FileFacts {
        kind: DumpKind::PgArchive,
        compressed: false,
        source: Some(DumpSource { engine: "PostgreSQL".into(), version: Some("18.7".into()), database: Some("shop".into()) }),
        made_by: Some(made_by),
        made: Some("2026-12-04 14:32".into()),
        archive_format: Some("1.16".into()),
        complete: None,
        has_drops: true,
        has_owners: true,
        data_only: false,
        tables: Some(vec![TableRef { schema: "shop".into(), name: "orders".into() }]),
        objects: Some(ObjectCounts { tables: 48, views: 3, ..Default::default() }),
        fits: true,
        why: None,
        what_to_do: None,
        tool: None,
        older_target: Some(versions),
        suggested_name: Some("shop_2026_12_04".into()),
        replaces: None,
    };
    assert_eq!(
        serde_json::to_value(&facts).unwrap(),
        json!({
            "kind": "pgArchive", "compressed": false,
            "source": { "engine": "PostgreSQL", "version": "18.7", "database": "shop" },
            "madeBy": { "tool": "pg_dump", "version": "18.7" }, "made": "2026-12-04 14:32", "archiveFormat": "1.16",
            "complete": null, "hasDrops": true, "hasOwners": true, "dataOnly": false,
            "tables": [{ "schema": "shop", "table": "orders" }],
            "objects": { "tables": 48, "views": 3, "routines": 0, "triggers": 0, "events": 0 },
            "fits": true, "why": null, "whatToDo": null, "tool": null,
            "olderTarget": { "file": "PostgreSQL 18", "server": "PostgreSQL 14" },
            "suggestedName": "shop_2026_12_04",
        })
    );
    let plain = FileFacts { kind: DumpKind::Sql, ..Default::default() };
    let plain = serde_json::to_value(&plain).unwrap();
    for absent in ["archiveFormat", "tables", "objects", "olderTarget"] {
        assert!(plain.get(absent).is_none(), "{absent} only when known: {plain}");
    }
    for (kind, name) in [
        (DumpKind::PgArchive, "pgArchive"),
        (DumpKind::PgSql, "pgSql"),
        (DumpKind::MysqlSql, "mysqlSql"),
        (DumpKind::MariadbSql, "mariadbSql"),
        (DumpKind::SqliteSql, "sqliteSql"),
        (DumpKind::Sql, "sql"),
    ] {
        assert_eq!(serde_json::to_value(kind).unwrap(), json!(name));
    }
    let replaced = Replaced { objects: ObjectCounts { tables: 48, views: 3, ..Default::default() }, carried_foreign_keys: 3, grants_kept: true };
    assert_eq!(
        serde_json::to_value(replaced).unwrap(),
        json!({ "tables": 48, "views": 3, "routines": 0, "triggers": 0, "events": 0, "carriedForeignKeys": 3, "grantsKept": true })
    );

    // The new dialog-data fields: `needsTool17` (database export) and `differs` (query export).
    let dialog = |s: &mut Session, id: &str| {
        s.execute(id, json!({ "dialog": true })).unwrap();
        match s.take_ui_requests().pop() {
            Some(crate::UiRequest::Dialog { data, .. }) => data,
            other => panic!("{id}: {other:?}"),
        }
    };
    // Not known before a search chose a tool, unless the server is 17 or newer.
    assert_eq!(dialog(&mut s, "database.export")["needsTool17"], Json::Null);
    query_with_result(&mut s);
    assert_eq!(dialog(&mut s, "query.export")["differs"], json!([]));
}

/// In an isolated run a tool path (`database.setTool`) lies in the run's folders or in
/// `DBEE_TOOLS_PATH`'s ([`Session::tool_dirs`]); elsewhere it is a `config` error naming it.
#[test]
fn tool_paths_in_an_isolated_run_lie_in_its_folders() {
    let base = std::env::temp_dir().join(format!("dbee-m4-70-tools-{}", std::process::id()));
    let (home, tools, elsewhere) = (base.join("home"), base.join("tools"), base.join("elsewhere"));
    for dir in [&home, &tools, &elsewhere] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let mut s = m4_session(false);
    let set = |s: &mut Session, path: &std::path::Path| s.execute("database.setTool", json!({ "family": "postgres", "path": path }));
    // Taken: past the folder check (its search runs as a job).
    let taken = |r: Result<Outcome, EngineError>| !matches!(r, Err(EngineError::Db { code: "config", .. }) | Err(EngineError::BadParams { .. }));
    // Not isolated: any absolute path is taken.
    assert!(taken(set(&mut s, &elsewhere.join("pg_dump"))));
    s.allowed_dirs = Some(vec![home.clone()]);
    let e = set(&mut s, &elsewhere.join("pg_dump")).unwrap_err();
    assert_eq!((e.code(), e.data()["path"].clone()), ("config", json!(elsewhere.join("pg_dump"))), "{e:?}");
    assert!(matches!(set(&mut s, &tools.join("pg_dump")), Err(EngineError::Db { code: "config", .. })));
    s.set_tool_dirs(vec![tools.clone()]);
    for inside in [home.join("bin/pg_dump"), tools.join("pg_dump")] {
        std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
        assert!(taken(set(&mut s, &inside)), "{inside:?}");
    }
    // Forgetting the pick names no path.
    assert!(taken(s.execute("database.setTool", json!({ "family": "postgres", "path": null }))));
    std::fs::remove_dir_all(&base).unwrap();
}

/// A forced close stops the connection's transfer and drops it from `transfers`.
#[test]
fn forced_close_stops_and_drops_the_transfer() {
    let mut s = m4_session(false);
    running_transfer(&mut s, crate::transfers::TransferKind::DatabaseExport);
    let stop = Arc::clone(&s.state.transfers[0].stop);
    assert!(!stop.is_set());
    assert!(matches!(s.execute("connection.close", json!({ "force": true })), Ok(Outcome::Done(_))));
    assert!(stop.is_set(), "the transfer was told to stop");
    assert!(s.state.transfers.is_empty() && s.inspect()["transfers"] == json!([]));
}

/// `end` (COMMIT or ROLLBACK first) answers the transaction, not the transfer: a close with `end`
/// still asks, and closes nothing.
#[test]
fn close_with_end_still_asks_transfer_running() {
    for end in ["commit", "rollback"] {
        let mut s = m4_session(false);
        let quick: Arc<dyn dbee_driver::Connection> = Arc::new(crate::turns::tests::Quick::default());
        s.state.connections[0].query = Some(quick);
        s.state.connections[0].transaction = Some(crate::state::Transaction { state: dbee_driver::TransactionState::Open, tab: None });
        running_transfer(&mut s, crate::transfers::TransferKind::Import);
        let e = s.execute("connection.close", json!({ "end": end })).unwrap_err();
        assert_eq!((e.code(), &e.data()["what"]), ("needsConfirm", &json!("closeLoses")), "{end}: {e:?}");
        assert_eq!((s.state.connections.len(), s.state.transfers.len()), (1, 1), "{end}: nothing closed or stopped");
        assert!(!s.state.transfers[0].stop.is_set());
    }
}

/// The shapes of words as `{code, message}` (`why`, `whatToDo`, each
/// `differs` item, each warning), `inspectFile.tool`, a running transfer's `step`, the results'
/// `warnings` with the old-damage codes, and a statement the server rejected during a database
/// import.
#[test]
fn words_warnings_and_step_shapes() {
    use crate::cmd::database::{DatabaseError, FileFacts, Refusal, ToolFound, ToolState};
    use crate::transfers::{Step, TransferKind, Warning, WarningCode, Words};
    let words = |code: &str, message: &str| json!({ "code": code, "message": message });
    let refusal = Refusal {
        why: Words::new("verifyFullWithoutCa", "pg_dump cannot check the server's name without a CA file."),
        what_to_do: Words::new("setCaFile", "Set a CA file in the connection's TLS settings."),
    };
    // A found tool that does not fit says why in words too.
    let found = ToolFound {
        tool: "pg_dump".into(),
        version: "16.4".into(),
        path: "/usr/bin/pg_dump".into(),
        fits: false,
        why: Some(Words::new("tooOld", "older than 18")),
    };
    assert_eq!(serde_json::to_value(&found).unwrap()["why"], words("tooOld", "older than 18"));

    // `database.inspectFile`: `why` and `whatToDo` words or null, and `tool` null unless a tool is
    // needed (a Postgres archive: `pg_restore`).
    let plain = serde_json::to_value(FileFacts::default()).unwrap();
    assert_eq!((&plain["why"], &plain["whatToDo"], &plain["tool"]), (&Json::Null, &Json::Null, &Json::Null));
    assert!(plain.as_object().unwrap().contains_key("tool"), "`tool` is always there: {plain}");
    let tool = ToolState { family: "postgres".into(), refusal: Some(refusal.clone()), ..Default::default() };
    let archive = FileFacts {
        fits: false,
        why: Some(Words::new("otherEngine", "This file is a PostgreSQL archive; this connection is MySQL.")),
        what_to_do: Some(Words::new("useOtherEngine", "Import it into a PostgreSQL connection.")),
        tool: Some(tool.clone()),
        ..Default::default()
    };
    let archive = serde_json::to_value(&archive).unwrap();
    assert_eq!(archive["why"], words("otherEngine", "This file is a PostgreSQL archive; this connection is MySQL."));
    assert_eq!(archive["whatToDo"], words("useOtherEngine", "Import it into a PostgreSQL connection."));
    assert_eq!(archive["tool"], serde_json::to_value(&tool).unwrap());

    // `dumpRefused`: words, the statement cut at its first 120 characters, the line.
    let long = format!("ALTER SYSTEM SET work_mem = '{}'", "9".repeat(300));
    let e = DatabaseError::DumpRefused {
        why: Words::new("changesServer", "The file changes the server's settings."),
        object: Some("work_mem".into()),
        statement: Some(long.clone()),
        line: Some(12),
        what_to_do: Words::new("removeStatement", "Remove that statement from the file."),
    }
    .into_error("x");
    assert_eq!(
        (e.code(), e.data()),
        (
            "dumpRefused",
            json!({
                "why": words("changesServer", "The file changes the server's settings."),
                "object": "work_mem",
                "statement": long.chars().take(120).collect::<String>(),
                "line": 12,
                "whatToDo": words("removeStatement", "Remove that statement from the file."),
            })
        )
    );
    let e = DatabaseError::ReplaceRefused { objects: Vec::new(), what_to_do: Words::new("dropThem", "Drop them first.") }.into_error("x");
    assert_eq!(e.data(), json!({ "objects": [], "whatToDo": words("dropThem", "Drop them first.") }));

    // Warnings: `{code, object?, message}`, with the old-damage codes.
    let codes: Vec<Json> = WarningCode::ALL.iter().map(|c| serde_json::to_value(c).unwrap()).collect();
    assert_eq!(
        codes,
        [
            "sequenceNotAdvanced",
            "contentlessFullText",
            "settingDropped",
            "routineGrantsNotKept",
            "foreignKeyDamagedBefore",
            "viewBrokenBefore",
            "foreignKeyDamagedInFile",
            "settingNotCopied",
            "sessionSettingsUnknown",
            "columnRenamed",
            "eventsLeftOut",
            "routinesLeftOut",
            "triggersLeftOut",
            "maskingPoliciesLeftOut",
            "zoneNotNamed",
            "defaultsRepointed",
            "localTimeTwice"
        ]
        .map(|c| json!(c))
    );
    for c in WarningCode::ALL {
        assert_eq!(WarningCode::parse(c.id()), Some(c));
    }
    let w = Warning { code: WarningCode::ViewBrokenBefore, object: Some("reporting.daily".into()), message: "It failed before.".into() };
    assert_eq!(serde_json::to_value(&w).unwrap(), json!({ "code": "viewBrokenBefore", "object": "reporting.daily", "message": "It failed before." }));
    let w = Warning { object: None, ..w };
    assert_eq!(serde_json::to_value(&w).unwrap(), json!({ "code": "viewBrokenBefore", "message": "It failed before." }));

    // A running transfer's `step`, and `cancellable` false only while committing.
    let mut s = m4_session(false);
    running_transfer(&mut s, TransferKind::DatabaseImport);
    let shown = |s: &Session| {
        let t = &s.inspect()["transfers"][0];
        (t["step"].clone(), t["cancellable"].clone())
    };
    assert_eq!(shown(&s), (Json::Null, json!(true)));
    for (step, id, cancellable) in [
        (Step::Committing, "committing", false),
        (Step::Swapping, "swapping", true),
        (Step::Undoing, "undoing", true),
        (Step::Cleaning, "cleaning", true),
    ] {
        s.state.transfers[0].progress.set_step(Some(step));
        assert_eq!(shown(&s), (json!(id), json!(cancellable)), "{id}");
        assert_eq!(Step::parse(id), Some(step));
    }

    // `query.export`'s dialog: `why` as words, `differs` a list of them.
    let mut s = m4_session(false);
    query_with_result(&mut s);
    s.execute("query.export", json!({ "dialog": true })).unwrap();
    let Some(crate::UiRequest::Dialog { data, .. }) = s.take_ui_requests().pop() else { panic!("no dialog") };
    // A complete result is written from its rows: nothing says why it would not run again.
    assert_eq!((&data["why"], &data["rerun"], &data["complete"]), (&Json::Null, &json!(false), &json!(true)), "{data}");
    assert_eq!(data["differs"], json!([]));
    let keys = [
        "complete",
        "database",
        "differs",
        "folder",
        "options",
        "rerun",
        "result",
        "rowsSeen",
        "shown",
        "sqlTable",
        "statement",
        "suggested",
        "tab",
        "transactionOpen",
        "why",
    ];
    assert_eq!(keys_of(&data), keys, "{data}");
    let differs: Vec<Words> = serde_json::from_value(json!([words("sessionSettingsUnknown", "Other settings may differ.")])).unwrap();
    assert_eq!(differs, [Words::new("sessionSettingsUnknown", "Other settings may differ.")]);
}

/// A refusal is its two lines of words; its case's code is `why.code`, not a key of its own.
#[test]
fn refusal_has_no_code_of_its_own() {
    let r = serde_json::to_value(crate::cmd::database::Refusal::default()).unwrap();
    assert_eq!(keys_of(&r), ["whatToDo", "why"], "{r}");
}

/// `server` means the same under every command: one `data` shape, what is unknown absent.
#[test]
fn server_errors_share_one_shape() {
    let rejected = dbee_driver::DbError::Server(Box::new(dbee_driver::ServerError {
        code: "23505".into(),
        code_label: None,
        message: "duplicate key value violates unique constraint \"orders_pkey\"".into(),
        detail: None,
        hint: Some("h".into()),
        position: None,
        meaning: None,
    }));
    let e = crate::transfers::db_failed(&rejected);
    assert_eq!(e.code(), "server");
    let d = e.data();
    assert_eq!(keys_of(&d), ["hint", "message", "serverCode"], "{d}");
    assert_eq!((&d["serverCode"], &d["hint"]), (&json!("23505"), &json!("h")));

    // A statement of a dump file the server rejected: the same struct, with where it is in the
    // file and the cause; `statement` cut at 120 characters and `object` at 256.
    use crate::cmd::database::{Cause, DatabaseError};
    use crate::transfers::{ServerError, TransferError};
    let rejected = ServerError {
        line: Some(4120),
        statement: Some(format!("ALTER TABLE public.orders OWNER TO app_owner{}", " ".repeat(200))),
        server_code: "42704".into(),
        message: "role \"app_owner\" does not exist".into(),
        known: Some(Cause::RoleMissing),
        object: Some("o".repeat(300)),
        ..ServerError::default()
    };
    let e = DatabaseError::Server(rejected.clone()).into_error("Line 4120: the server refused it.");
    let d = e.data();
    assert_eq!(e.code(), "server");
    assert_eq!(keys_of(&d), ["known", "line", "message", "object", "serverCode", "statement"], "{d}");
    assert_eq!((&d["line"], &d["known"]), (&json!(4120), &json!("roleMissing")));
    assert_eq!(d["statement"].as_str().unwrap().chars().count(), 120);
    assert_eq!(d["object"].as_str().unwrap().chars().count(), 256);
    // A table import's refused row: the same keys where they apply.
    let row = ServerError {
        server_code: "23502".into(),
        message: "m".into(),
        row: Some(2),
        line: Some(3),
        column: Some("c".into()),
        table_column: Some("t".into()),
        ..ServerError::default()
    };
    let d = TransferError::Server(row).into_error("x").data();
    assert_eq!(keys_of(&d), ["column", "line", "message", "row", "serverCode", "tableColumn"], "{d}");
}

/// `known`'s values on the wire, one enum for a tool's failure and a server's rejection.
#[test]
fn known_causes_serialize_as_before() {
    use crate::cmd::database::Cause;
    for (k, name) in [
        (Cause::ConnectionLost, "connectionLost"),
        (Cause::DiskFull, "diskFull"),
        (Cause::RoleMissing, "roleMissing"),
        (Cause::DefinerMissing, "definerMissing"),
        (Cause::DefinerNotAllowed, "definerNotAllowed"),
        (Cause::LockTimeout, "lockTimeout"),
        (Cause::ArchiveTooNew, "archiveTooNew"),
        (Cause::AuthPlugin, "authPlugin"),
        (Cause::Deadlock, "deadlock"),
        (Cause::OlderTarget, "olderTarget"),
        (Cause::PasswordWrong, "passwordWrong"),
        (Cause::DatabaseMissing, "databaseMissing"),
    ] {
        assert_eq!(serde_json::to_value(k).unwrap(), json!(name));
    }
}

/// The database export's dialog proposes `<database>-YYYY-MM-DD-HHMM.dump` (the archive is the
/// default format), named by the same rules as the table exports' files.
#[test]
fn export_database_dialog_suggests_a_file_name() {
    let mut s = m4_session(false);
    s.execute("database.export", json!({ "dialog": true })).unwrap();
    let Some(crate::UiRequest::Dialog { data, .. }) = s.take_ui_requests().pop() else { panic!("no dialog") };
    let suggested = data["suggested"].as_str().unwrap_or_default().to_owned();
    let stamp = suggested.strip_prefix("shop-").and_then(|r| r.strip_suffix(".dump")).unwrap_or_default();
    assert_eq!(stamp.len(), "2026-12-05-1430".len(), "{data}");
    assert!(stamp.bytes().all(|b| b.is_ascii_digit() || b == b'-'), "{suggested}");
    // A database name that holds a separator is still one file name.
    s.state.connections[0].config.database = "a/b%".into();
    s.execute("database.export", json!({ "dialog": true })).unwrap();
    let Some(crate::UiRequest::Dialog { data, .. }) = s.take_ui_requests().pop() else { panic!("no dialog") };
    assert!(data["suggested"].as_str().unwrap_or_default().starts_with("a%2Fb%25-"), "{data}");
}

fn keys_of(v: &Json) -> Vec<&str> {
    let mut k: Vec<&str> = v.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
    k.sort_unstable();
    k
}

// ---- one question per close ------------------------------------------------------------------

/// Gives the session's connection the losses named: a running export, an open transaction on
/// its query session, text in a query tab, a staged change in a table tab.
fn pending(s: &mut Session, losses: &[&str]) {
    let connection = s.state.connections[0].id;
    for loss in losses {
        match *loss {
            "transferRunning" => {
                running_transfer(s, crate::transfers::TransferKind::Export);
            }
            "openTransaction" => {
                let quick: Arc<dyn dbee_driver::Connection> = Arc::new(crate::turns::tests::Quick::default());
                s.state.connections[0].query = Some(quick);
                s.state.connections[0].transaction = Some(crate::state::Transaction { state: dbee_driver::TransactionState::Open, tab: None });
            }
            "queryText" => {
                let t = new_query(s, "select 1");
                if let Some(Tab::Query(q)) = s.state.tab_mut(t) {
                    q.connection = Some(connection);
                }
            }
            "stagedEdits" => {
                let t = table_tab(s);
                if let Some(Tab::Table(t)) = s.state.tab_mut(t) {
                    t.connection = connection;
                }
            }
            other => panic!("no loss {other}"),
        }
    }
}

/// The `losses` of the one question an unconfirmed close answers with `params`, after checking
/// that it is that question and that nothing was closed or stopped.
fn close_loses(s: &mut Session, params: Json) -> Vec<Json> {
    let e = s.execute("connection.close", params.clone()).expect_err("a question");
    assert_eq!(e.code(), "needsConfirm", "{params}: {e}");
    let data = e.data();
    assert_eq!((&data["what"], &data["connection"]), (&json!("closeLoses"), &json!(s.state.connections[0].id)), "{data}");
    assert!(e.to_string().starts_with("Disconnect from "), "{e}");
    assert_eq!(s.state.connections.len(), 1, "a question closes nothing");
    assert!(s.state.transfers.iter().all(|t| !t.stop.is_set()), "a question stops nothing");
    data["losses"].as_array().cloned().unwrap_or_else(|| panic!("no losses: {data}"))
}

fn whats(losses: &[Json]) -> Vec<&str> {
    let mut w: Vec<&str> = losses.iter().map(|l| l["what"].as_str().unwrap_or_default()).collect();
    w.sort_unstable();
    w
}

/// Each loss alone, and two and three together: one answer that lists every loss.
#[test]
fn close_asks_once_for_every_pending_loss() {
    let all = ["openTransaction", "queryText", "stagedEdits", "transferRunning"];
    let mut sets: Vec<Vec<&str>> = all.iter().map(|w| vec![*w]).collect();
    sets.push(vec!["transferRunning", "queryText"]);
    sets.push(vec!["transferRunning", "openTransaction"]);
    sets.push(vec!["openTransaction", "queryText", "transferRunning"]);
    sets.push(all.to_vec());
    for set in sets {
        let mut s = m4_session(false);
        pending(&mut s, &set);
        let losses = close_loses(&mut s, json!({}));
        let mut want = set.clone();
        want.sort_unstable();
        assert_eq!(whats(&losses), want, "{set:?}");
    }
}

/// The items' shapes, as the window reads them.
#[test]
fn close_loses_items_shapes() {
    let mut s = m4_session(false);
    pending(&mut s, &["transferRunning", "openTransaction", "queryText", "stagedEdits"]);
    let name = s.state.connections[0].config.display_name();
    let losses = close_loses(&mut s, json!({}));
    let item = |what: &str| losses.iter().find(|l| l["what"] == what).cloned().unwrap_or_else(|| panic!("no {what}: {losses:?}"));
    assert_eq!(item("transferRunning"), json!({ "what": "transferRunning", "job": 77, "kind": "export", "file": "/tmp/orders.csv" }));
    assert_eq!(item("openTransaction"), json!({ "what": "openTransaction", "state": "open", "about": "connection", "name": name, "running": null }));
    assert_eq!(item("queryText"), json!({ "what": "queryText", "tabs": 1 }));
    assert_eq!(item("stagedEdits"), json!({ "what": "stagedEdits", "tabs": 1 }));
}

/// A close with export, transaction and text pending answers once; the export still runs after it.
#[test]
fn close_asks_once_for_export_transaction_and_text() {
    let mut s = m4_session(false);
    pending(&mut s, &["transferRunning", "openTransaction", "queryText"]);
    let e = s.execute("connection.close", json!({})).unwrap_err();
    let message = e.to_string();
    assert!(message.contains("An export (/tmp/orders.csv) is still running"), "{message}");
    assert!(message.contains("transaction"), "{message}");
    assert!(message.contains("The text of 1 query tab will be lost."), "{message}");
    assert_eq!(s.state.transfers.len(), 1);
    assert!(!s.state.transfers[0].stop.is_set(), "the export still runs");
    assert!(s.state.connections[0].transaction.is_some(), "the transaction is still open");
}

/// One confirmation that names every loss is not asked again: the transfer is told to stop. This
/// stand-in transfer never ends, so after the wait the connection stays open and says so
/// (`transferStillStopping`).
#[test]
fn one_confirmation_covers_every_loss() {
    let mut s = m4_session(false);
    pending(&mut s, &["transferRunning", "queryText", "stagedEdits"]);
    let stop = Arc::clone(&s.state.transfers[0].stop);
    // A close that stops a transfer is a job: it stops the transfer, waits for it, then closes.
    let params = json!({ "accept": ["transferRunning", "queryText", "stagedEdits"] });
    let r = s.run_blocking("connection.close", params, std::time::Duration::from_secs(30));
    assert!(stop.is_set(), "the transfer was told to stop");
    assert_eq!(r.as_ref().map_err(EngineError::code).err(), Some("transferStillStopping"), "{r:?}");
    // With a transaction, the confirmation names how it ends: a job that ends it, then closes
    // (the stand-in server here cannot run the ROLLBACK; the servers' tests run it).
    let mut s = m4_session(false);
    pending(&mut s, &["transferRunning", "openTransaction", "queryText"]);
    let params = json!({ "accept": ["transferRunning", "openTransaction", "queryText"], "end": "rollback" });
    assert!(matches!(s.execute("connection.close", params), Ok(Outcome::Started(_))), "accepted, not asked again");
}

/// An accepted close with `end` whose transfer does not stop in time stays connected, and its
/// `transferStillStopping` says how the transaction ended all the same: `ended`, and `note` as a
/// close that went through says it.
#[test]
fn a_close_with_end_whose_transfer_does_not_stop_says_how_the_transaction_ended() {
    let mut s = m4_session(false);
    pending(&mut s, &["transferRunning"]);
    let params = json!({ "accept": ["transferRunning"], "end": "rollback" });
    let r = s.run_blocking("connection.close", params, std::time::Duration::from_secs(30));
    let e = match r {
        Err(e) => e,
        Ok(done) => panic!("closed: {done}"),
    };
    assert_eq!(e.code(), "transferStillStopping", "{e}");
    assert_eq!(e.data()["ended"], "rollback", "{}", e.data());
    assert_eq!(e.data()["note"], crate::cmd::query::NO_TRANSACTION, "{}", e.data());
    assert!(!s.state.connections.is_empty(), "still connected");
}

/// While another database is being opened in place of a connection, no transfer of that
/// connection can start: the OPEN stops only the transfers it was told about. Opening a new
/// connection, or replacing another one, leaves its transfers free to start.
#[test]
fn no_transfer_starts_on_a_connection_being_replaced() {
    let mut s = m4_session(false);
    let id = s.state.connections[0].id;
    let other = crate::ConnectionId(id.0 + 100);
    // A side connection of the stand-in session may fail for other reasons; only `busy` counts.
    let busy = |s: &Session| crate::transfers::side::SideConnect::of(s, id).err().is_some_and(|e| e.code() == "busy");
    assert!(!busy(&s));
    let job = s.spawn_attempt(crate::cmd::connection::OPEN, |stop| async move {
        stop.stopped().await;
        let apply: crate::Apply = Box::new(|_: &mut Session| Ok(crate::cmd::ignored()));
        apply
    });
    assert!(!busy(&s), "an open of a new connection");
    s.state.reopening = Some((job, other));
    assert!(!busy(&s), "another connection being replaced");
    s.state.reopening = Some((job, id));
    assert!(busy(&s), "this connection being replaced");
    let _ = s.jobs.stop(job);
}

/// One OPEN at a time: while an OPEN of another database runs, a second `connection.openDatabase`
/// answers `busy`, so the first's connection stays the
/// one held back from new transfers until that OPEN ends.
#[test]
fn a_second_open_while_one_replaces_a_connection_is_busy() {
    let mut s = m4_session(false);
    let id = s.state.connections[0].id;
    let job = s.spawn_attempt(crate::cmd::connection::OPEN, |stop| async move {
        stop.stopped().await;
        let apply: crate::Apply = Box::new(|_: &mut Session| Ok(crate::cmd::ignored()));
        apply
    });
    s.state.reopening = Some((job, id));
    let e = s.execute("connection.openDatabase", json!({ "connection": id, "database": "other", "force": true })).err().unwrap();
    assert_eq!(e.code(), "busy", "{e}");
    assert_eq!(s.state.reopening, Some((job, id)));
    let gated = crate::transfers::side::SideConnect::of(&s, id).err().is_some_and(|e| e.code() == "busy");
    assert!(gated, "the first OPEN's connection is still held back");
    let _ = s.jobs.stop(job);
}

/// A MySQL-family `database.export` of rows only opens no side connection of the engine's (the
/// tool connects itself, and needs no control connection), and is held back all the same while an OPEN replaces its connection; so is every
/// other engine's.
#[test]
fn a_database_export_waits_while_its_connection_is_being_replaced() {
    for kind in [dbee_config::DbKind::MySql, dbee_config::DbKind::MariaDb, dbee_config::DbKind::Postgres] {
        let mut s = m4_session(false);
        s.state.connections[0].config.kind = kind;
        let id = s.state.connections[0].id;
        let job = s.spawn_attempt(crate::cmd::connection::OPEN, |stop| async move {
            stop.stopped().await;
            let apply: crate::Apply = Box::new(|_: &mut Session| Ok(crate::cmd::ignored()));
            apply
        });
        s.state.reopening = Some((job, id));
        let path = std::env::temp_dir().join(format!("dbee-never-written-{}.sql", std::process::id()));
        let e = s.execute("database.export", json!({ "connection": id, "path": path, "format": "sql", "what": "data" })).err().unwrap();
        assert_eq!(e.code(), "busy", "{kind:?}: {e}");
        assert!(e.to_string().contains("in place of this one"), "{kind:?}: {e}");
        assert!(!path.exists());
        let _ = s.jobs.stop(job);
    }
}

/// A confirmation that covers fewer losses than are pending when it arrives answers again with
/// the whole list and stops nothing.
#[test]
fn a_confirmation_of_fewer_losses_asks_again() {
    let mut s = m4_session(false);
    pending(&mut s, &["queryText"]);
    assert_eq!(whats(&close_loses(&mut s, json!({}))), ["queryText"]);
    // Meanwhile an export started.
    pending(&mut s, &["transferRunning"]);
    let losses = close_loses(&mut s, json!({ "accept": ["queryText"] }));
    assert_eq!(whats(&losses), ["queryText", "transferRunning"]);
    // `end` answers the transaction and the text, never the transfer.
    pending(&mut s, &["openTransaction"]);
    let losses = close_loses(&mut s, json!({ "end": "rollback" }));
    assert_eq!(whats(&losses), ["openTransaction", "queryText", "transferRunning"]);
    assert_eq!(s.state.transfers.len(), 1);
}

/// Nothing pending: no question, the close closes.
#[test]
fn close_with_nothing_pending_needs_no_answer() {
    let mut s = m4_session(false);
    assert!(matches!(s.execute("connection.close", json!({})), Ok(Outcome::Done(_))));
    assert!(s.state.connections.is_empty());
}

/// `force` closes whatever is pending, as before (a confirmed quit).
#[test]
fn forced_close_is_unchanged() {
    let mut s = m4_session(false);
    pending(&mut s, &["transferRunning", "openTransaction", "queryText", "stagedEdits"]);
    let stop = Arc::clone(&s.state.transfers[0].stop);
    assert!(matches!(s.execute("connection.close", json!({ "force": true })), Ok(Outcome::Done(_))));
    assert!(s.state.connections.is_empty() && stop.is_set());
    // A bad `accept` is refused.
    let mut s = m4_session(false);
    for accept in [json!("queryText"), json!([1]), json!(["nothing"])] {
        let r = s.execute("connection.close", json!({ "accept": accept }));
        assert!(matches!(r, Err(EngineError::BadParams { .. })), "{accept}: {r:?}");
    }
}

/// A reconnect stops its own connection's jobs and leaves every transfer running: its own, which
/// runs on a connection of its own, and another connection's. Only one connection opens through
/// the commands; the second is the first's copy, put in the state.
#[test]
fn reconnect_stops_only_its_own_jobs() {
    use crate::transfers::{Started, TransferFrom, TransferKind};
    let home = dbee_testkit::temp_home(None, None);
    let config = dbee_config::ConnectionConfig { kind: dbee_config::DbKind::Sqlite, file: Some(home.home.join("t.sqlite")), ..Default::default() };
    let mut s = Session::new(SessionOptions { drivers: dbee_drivers::all(), ..options() }).unwrap();
    let t = Duration::from_secs(30);
    s.run_blocking("connection.open", json!({ "config": config, "createFile": true }), t).unwrap();
    let a = s.state.connections[0].id;
    let mut other = s.state.connections[0].clone();
    other.id = s.state.take_connection_id();
    let b = other.id;
    s.state.connections.push(other);
    let start = |s: &mut Session, connection| {
        let stop = Arc::new(crate::jobs::Stop::default());
        let started = Started {
            kind: TransferKind::Export,
            connection,
            from: TransferFrom::Schema("main".into()),
            file: None,
            stop: Arc::clone(&stop),
            progress: Arc::default(),
        };
        crate::transfers::start(s, "schema.exportTables", started, |_| std::future::pending::<Result<Json, EngineError>>(), |_| {});
        stop
    };
    let stop_b = start(&mut s, b);
    let stop_a = start(&mut s, a);
    // A query run of its own on the reconnected connection: stopped.
    let own = Arc::new(crate::jobs::Stop::default());
    let run = s.spawn_stoppable_job("test.pending", Arc::clone(&own), async { std::future::pending::<crate::Apply>().await });
    s.state.connections[0].query_run = Some(QueryRun { job: run, stop: Arc::clone(&own) });
    s.run_blocking("connection.reconnect", json!({ "connection": a.0 }), t).unwrap();
    assert!(!stop_b.is_set(), "the other connection's transfer runs on");
    assert!(!stop_a.is_set(), "the reconnected connection's own transfer runs on");
    assert!(own.is_set(), "the reconnected connection's run is stopped");
    assert_eq!(s.state.transfers.iter().map(|t| t.connection).collect::<Vec<_>>(), [b, a]);
}

/// A transfer whose job panics is no longer listed once the job has ended, and `lastTransfer`
/// says how it ended: the connection does not say "an export is running" until it is closed.
#[test]
fn a_transfer_whose_job_panics_is_no_longer_listed() {
    let mut s = m4_session(false);
    let connection = s.state.connections[0].id;
    let started = crate::transfers::Started {
        kind: crate::transfers::TransferKind::Export,
        connection,
        from: crate::transfers::TransferFrom::Table(TableRef { schema: "shop".into(), name: "orders".into() }),
        file: Some("/tmp/orders.csv".into()),
        stop: Arc::default(),
        progress: Arc::default(),
    };
    let work = move |_| async move {
        if connection.0 < u64::MAX {
            panic!("the transfer panics on purpose");
        }
        Ok::<Json, EngineError>(json!({}))
    };
    let job = crate::transfers::start(&mut s, "test.transfer", started, work, |_| {});
    assert_eq!(s.state.transfers.len(), 1);
    let r = s.wait(job, Duration::from_secs(30));
    assert_eq!(r.as_ref().map_err(EngineError::code).err(), Some("internal"), "{r:?}");
    assert!(s.state.transfers.is_empty(), "no longer listed");
    assert_eq!(s.state.last_transfer.as_ref().map(|l| (l["job"].clone(), l["code"].clone())), Some((json!(job), json!("internal"))));
}

/// A replace's marker on its connection ends with its job, also when the job panics and its
/// result is never applied: the connection's tables are not left waiting for a replace that ended.
#[test]
fn a_replace_whose_job_panics_leaves_no_marker() {
    let mut s = m4_session(false);
    let connection = s.state.connections[0].id;
    let started = crate::transfers::Started {
        kind: crate::transfers::TransferKind::DatabaseImport,
        connection,
        from: crate::transfers::TransferFrom::Database(Some("shop".into())),
        file: Some("/tmp/rows.sql".into()),
        stop: Arc::default(),
        progress: Arc::default(),
    };
    let marked = s.jobs.next_id();
    s.state.connections[0].replacing = Some((marked, "shop".into()));
    let work = move |_| async move {
        if connection.0 < u64::MAX {
            panic!("the replace panics on purpose");
        }
        Ok::<Json, EngineError>(json!({}))
    };
    let job = crate::transfers::start(&mut s, "database.import", started, work, |_| {});
    assert_eq!(job, marked);
    let r = s.wait(job, Duration::from_secs(30));
    assert_eq!(r.as_ref().map_err(EngineError::code).err(), Some("internal"), "{r:?}");
    assert_eq!(s.state.connections[0].replacing, None);
}
