//! `connection.openDatabase`: OPEN after an import into a new database. The open connection's
//! config with only `database` changed, opened unsaved with the credentials the closing connection
//! held in memory, after `connection.close`'s questions unless `force`.

mod common;

use common::{T, TestSession, open, pg14_config, pw, save, session};
use dbee_config::SecretKind;
use dbee_engine::Json;
use dbee_testkit::require_testdb;
use serde_json::json;

fn connections(s: &TestSession) -> Vec<Json> {
    s.inspect()["connections"].as_array().cloned().unwrap_or_default()
}

/// The one open connection's summary.
fn only(s: &TestSession) -> Json {
    let all = connections(s);
    assert_eq!(all.len(), 1, "{all:?}");
    all[0].clone()
}

#[test]
fn open_database_asks_the_close_questions() {
    require_testdb!();
    let mut s = session();
    let id = save(&mut s, pg14_config(), Some(pw()));
    open(&mut s, json!({ "id": id }));
    s.execute("tab.newQuery", json!({ "text": "select 1" })).unwrap();
    let e = s.run_blocking("connection.openDatabase", json!({ "database": "postgres" }), T).unwrap_err();
    assert_eq!(e.code(), "needsConfirm", "{e}");
    assert_eq!(e.data()["what"], "closeLoses", "{}", e.data());
    assert_eq!(e.data()["losses"], json!([{ "what": "queryText", "tabs": 1 }]), "{}", e.data());
    assert!(e.to_string().starts_with("Open postgres?"), "{e}");
    // The question closed nothing and opened nothing.
    assert_eq!(only(&s)["database"], "dbee");
    let r = s.run_blocking("connection.openDatabase", json!({ "database": "postgres", "force": true }), T).unwrap();
    assert_eq!(r["connection"]["database"], "postgres", "{r}");
    assert_eq!(only(&s)["database"], "postgres");
}

#[test]
fn open_database_reuses_in_memory_credentials() {
    require_testdb!();
    let mut s = session();
    // Opened with a typed password that is not saved anywhere: only the open connection holds it.
    open(&mut s, json!({ "config": pg14_config(), "password": pw() }));
    assert!(s.state().store.saved.is_empty());
    let r = s.run_blocking("connection.openDatabase", json!({ "database": "postgres" }), T).unwrap_or_else(|e| panic!("{e} [{}]", e.code()));
    assert_eq!(r["connection"]["database"], "postgres", "{r}");
    assert_eq!(only(&s)["database"], "postgres");
}

#[test]
fn open_database_is_unsaved() {
    require_testdb!();
    let mut s = session();
    let id = save(&mut s, pg14_config(), Some(pw()));
    open(&mut s, json!({ "id": id }));
    let r = s.run_blocking("connection.openDatabase", json!({ "database": "postgres" }), T).unwrap();
    let c = &r["connection"];
    assert_eq!(c["saved"], false, "{r}");
    assert_ne!(c["id"], json!(id), "a config of its own: saving it never changes the saved one");
    assert_eq!((c["host"].clone(), c["port"].clone(), c["user"].clone()), (json!("127.0.0.1"), json!(pg14_config().port), json!("postgres")));
    // The saved connection is as it was.
    let saved = &s.state().store.saved;
    assert_eq!(saved.len(), 1);
    assert_eq!((saved[0].id.as_str(), saved[0].database.as_str()), (id.as_str(), "dbee"));
}

#[test]
fn stored_password_rule_holds() {
    require_testdb!();
    let mut s = session();
    let id = save(&mut s, pg14_config(), Some(pw()));
    open(&mut s, json!({ "id": id }));
    let r = s.run_blocking("connection.openDatabase", json!({ "database": "postgres" }), T).unwrap();
    let new_id = r["connection"]["id"].as_str().unwrap().to_owned();
    // The password stays saved for the saved connection only; nothing is written for the new one.
    assert_eq!(s.stored(&id, SecretKind::DbPassword), Some(pw()));
    assert_eq!(s.stored(&new_id, SecretKind::DbPassword), None);
    // Every other setting is the saved one's.
    let c = only(&s);
    assert_eq!((c["ssh"].clone(), c["kind"].clone(), c["name"].clone()), (json!(false), json!("postgres"), json!(pg14_config().name)));
}

#[test]
fn a_failed_open_leaves_the_old_connection_open() {
    require_testdb!();
    let mut s = session();
    open(&mut s, json!({ "config": pg14_config(), "password": pw() }));
    let before = only(&s)["id"].clone();
    let missing = dbee_testkit::unique("no_such_db");
    let e = s.run_blocking("connection.openDatabase", json!({ "database": missing }), T).unwrap_err();
    assert!(e.to_string().contains(&missing), "{e}");
    let c = only(&s);
    assert_eq!((c["id"].clone(), c["database"].clone()), (before, json!("dbee")), "{c}");
    // It still answers.
    s.execute("tab.newQuery", json!({ "text": "select 1" })).unwrap();
}

/// On SQLite the other database is another file, named by its absolute path (as an import into a
/// new file made it); a name that is no file is refused and changes nothing.
#[test]
fn sqlite_opens_another_file() {
    common::for_sqlite(|_, s| {
        let e = s.run_blocking("connection.openDatabase", json!({ "database": "other" }), T).unwrap_err();
        assert_eq!(e.code(), "badParams", "{e}");
        let missing = s.home.home.join("missing.sqlite");
        let e = s.run_blocking("connection.openDatabase", json!({ "database": missing }), T).unwrap_err();
        assert!(e.to_string().contains("names no database file"), "{e}");
        assert_eq!(connections(s).len(), 1);
        let other = s.home.home.join("other.sqlite");
        let made = std::process::Command::new("sqlite3").arg(&other).arg("CREATE TABLE t(a);").status();
        if !made.is_ok_and(|st| st.success()) {
            std::fs::write(&other, b"").unwrap();
        }
        let r = s.run_blocking("connection.openDatabase", json!({ "database": other }), T).unwrap_or_else(|e| panic!("{e} [{}]", e.code()));
        assert_eq!(r["connection"]["saved"], false, "{r}");
        assert_eq!(connections(s).len(), 1);
        let open = s.state().connection(dbee_engine::Which::Active).unwrap().config.file.clone();
        assert_eq!(open, Some(other));
    });
}

#[test]
fn open_database_acts_only_on_the_connection_it_names() {
    require_testdb!();
    let mut s = session();
    open(&mut s, json!({ "config": pg14_config(), "password": pw() }));
    let first = only(&s)["connection"].clone();
    s.run_blocking("connection.close", json!({ "force": true }), T).unwrap();
    open(&mut s, json!({ "config": pg14_config(), "password": pw() }));
    let second = only(&s)["connection"].clone();
    assert_ne!(first, second);
    // OPEN offered for a connection that has since closed does not act on the one open now.
    let e = s.run_blocking("connection.openDatabase", json!({ "connection": first, "database": "postgres" }), T).unwrap_err();
    assert!(e.to_string().contains("is open"), "{e}");
    let c = only(&s);
    assert_eq!((c["connection"].clone(), c["database"].clone()), (second.clone(), json!("dbee")), "{c}");
    let r = s.run_blocking("connection.openDatabase", json!({ "connection": second, "database": "postgres" }), T).unwrap();
    assert_eq!(r["connection"]["database"], "postgres", "{r}");
}

#[test]
fn open_database_asks_once_for_every_loss() {
    require_testdb!();
    let mut s = session();
    open(&mut s, json!({ "config": pg14_config(), "password": pw() }));
    s.execute("tab.newQuery", json!({ "text": "BEGIN" })).unwrap();
    s.run_blocking("query.run", json!({}), T).unwrap();
    assert!(only(&s)["transaction"].is_object(), "{}", only(&s));
    let e = s.run_blocking("connection.openDatabase", json!({ "database": "postgres" }), T).unwrap_err();
    assert_eq!((e.code(), e.data()["what"].clone()), ("needsConfirm", json!("closeLoses")), "{e}");
    let mut whats: Vec<String> = e.data()["losses"].as_array().unwrap().iter().map(|l| l["what"].as_str().unwrap().to_owned()).collect();
    whats.sort();
    assert_eq!(whats, ["openTransaction", "queryText"], "{}", e.data());
    assert!(e.to_string().starts_with("Open postgres?"), "{e}");
    // OPEN has no commit: the question says the transaction will be rolled back.
    assert!(e.to_string().contains("isn't committed yet. Opening postgres rolls it back."), "{e}");
    // The question ended nothing and opened nothing.
    assert_eq!(only(&s)["database"], "dbee");
    assert!(only(&s)["transaction"].is_object(), "{}", only(&s));
    // One loss accepted of two: asked again.
    let e = s.run_blocking("connection.openDatabase", json!({ "database": "postgres", "accept": ["queryText"] }), T).unwrap_err();
    assert_eq!(e.data()["what"], "closeLoses", "{e}");
    assert_eq!(only(&s)["database"], "dbee");
    let r = s
        .run_blocking("connection.openDatabase", json!({ "database": "postgres", "accept": ["openTransaction", "queryText"] }), T)
        .unwrap_or_else(|e| panic!("{e} [{}]", e.code()));
    assert_eq!(r["connection"]["database"], "postgres", "{r}");
    assert_eq!(only(&s)["transaction"], Json::Null);
}

/// A session on pg14 whose query session holds `INSERT INTO scratch.<child> VALUES (<pid>)` in an
/// open transaction, `child` referencing `scratch.<parent>` with a deferred key, and its query tab
/// emptied, so the transaction is the one thing OPEN asks about.
fn in_a_transaction(t: &dbee_testkit::TestTarget, parent: &str, child: &str, pid: i32) -> TestSession {
    common::q(t, &format!("INSERT INTO scratch.{parent} VALUES (1)"));
    let mut s = session();
    open(&mut s, json!({ "config": pg14_config(), "password": pw() }));
    s.execute("tab.newQuery", json!({ "text": format!("BEGIN; INSERT INTO scratch.{child} VALUES ({pid})") })).unwrap();
    s.run_blocking("query.run", json!({}), T).unwrap();
    s.execute("query.setText", json!({ "text": "" })).unwrap();
    assert!(only(&s)["transaction"].is_object(), "{}", only(&s));
    s
}

/// OPEN answered COMMIT (`end: "commit"`): the transaction is committed, then the other database
/// opens, and the result says how it ended, as a close's does.
#[test]
fn open_database_with_end_commits_then_opens() {
    require_testdb!();
    let t = common::pg14_target();
    let (parent, child) = (dbee_testkit::unique("open_p"), dbee_testkit::unique("open_c"));
    let _p = common::scratch_table(&t, &parent, "CREATE TABLE {t} (id int PRIMARY KEY)");
    let _c = common::scratch_table(&t, &child, &format!("CREATE TABLE {{t}} (pid int REFERENCES scratch.{parent} DEFERRABLE INITIALLY DEFERRED)"));
    let mut s = in_a_transaction(&t, &parent, &child, 1);
    let r = s
        .run_blocking("connection.openDatabase", json!({ "database": "postgres", "end": "commit" }), T)
        .unwrap_or_else(|e| panic!("`end` answers the question: {e} [{}] {}", e.code(), e.data()));
    assert_eq!((r["connection"]["database"].clone(), r["ended"].clone()), (json!("postgres"), json!("commit")), "{r}");
    assert_eq!(common::q(&t, &format!("SELECT count(*) FROM scratch.{child}")), "1", "committed, not rolled back");
}

/// OPEN answered COMMIT whose COMMIT fails (a deferred foreign key): nothing opens, the connection
/// stays on its database, and the error is the server's.
#[test]
fn open_database_whose_commit_fails_opens_nothing() {
    require_testdb!();
    let t = common::pg14_target();
    let (parent, child) = (dbee_testkit::unique("open_p"), dbee_testkit::unique("open_c"));
    let _p = common::scratch_table(&t, &parent, "CREATE TABLE {t} (id int PRIMARY KEY)");
    let _c = common::scratch_table(&t, &child, &format!("CREATE TABLE {{t}} (pid int REFERENCES scratch.{parent} DEFERRABLE INITIALLY DEFERRED)"));
    let mut s = in_a_transaction(&t, &parent, &child, 999);
    let e = s.run_blocking("connection.openDatabase", json!({ "database": "postgres", "end": "commit" }), T).unwrap_err();
    assert_eq!(e.data()["serverCode"], "23503", "the COMMIT's own failure: {e} [{}] {}", e.code(), e.data());
    assert_eq!(only(&s)["database"], "dbee", "nothing opened");
    assert_eq!(common::q(&t, &format!("SELECT count(*) FROM scratch.{child}")), "0");
}

/// The question's `confirm` answers it only while the losses pending are the ones it listed: a
/// transaction begun between the question and the answer asks again, and the question then says
/// that opening rolls it back.
#[test]
fn open_database_confirm_holds_only_for_the_losses_it_listed() {
    require_testdb!();
    let mut s = session();
    open(&mut s, json!({ "config": pg14_config(), "password": pw() }));
    s.execute("tab.newQuery", json!({ "text": "select 1" })).unwrap();
    let e = s.run_blocking("connection.openDatabase", json!({ "database": "postgres" }), T).unwrap_err();
    let token = e.data()["confirm"].as_str().unwrap().to_owned();
    // A transaction begins before the answer comes.
    s.execute("tab.newQuery", json!({ "text": "BEGIN" })).unwrap();
    s.run_blocking("query.run", json!({}), T).unwrap();
    let e = s.run_blocking("connection.openDatabase", json!({ "database": "postgres", "confirm": token }), T).unwrap_err();
    assert_eq!(e.data()["what"], "closeLoses", "{e}");
    assert!(e.to_string().contains("Opening postgres rolls it back."), "{e}");
    assert_eq!(only(&s)["database"], "dbee", "nothing opened");
    let token = e.data()["confirm"].as_str().unwrap().to_owned();
    let r = s
        .run_blocking("connection.openDatabase", json!({ "database": "postgres", "confirm": token }), T)
        .unwrap_or_else(|e| panic!("{e} [{}]", e.code()));
    assert_eq!(r["connection"]["database"], "postgres", "{r}");
}
