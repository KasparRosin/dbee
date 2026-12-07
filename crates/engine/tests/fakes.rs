//! The `fakes` feature: with it, `test.fakeTransfer` arms the session, and from then on each
//! M4 command with a fake runs a timed fake job in place of its own work, after its own checks,
//! shaped by the last `test.fakeTransfer`. Built from the engine's own types, so a screen drawn against a fake
//! gets the shapes the real commands will give.
//!
//! Run with `cargo test --workspace --features dbee-engine/fakes --test fakes`. Without the
//! feature only `release_build_has_no_fakes` runs. The SQLite seed copy is the connection, so no
//! test server is needed, except for the tool states, which need a Postgres connection (pg14).

mod common;

#[cfg(feature = "fakes")]
use std::time::Duration;

#[cfg(feature = "fakes")]
use common::{T, TestSession, code, connected_to, run};
#[cfg(feature = "fakes")]
use dbee_engine::{EngineError, JobId, Json, Outcome, Session, Which};
use serde_json::json;

/// The feature is off by default, in the engine and in the app: a release build has no fakes.
#[test]
fn release_build_has_no_fakes() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (manifest, feature) in [("crates/engine/Cargo.toml", "fakes = []"), ("apps/dbee/Cargo.toml", "fakes = [\"dbee-engine/fakes\"]")] {
        let text = std::fs::read_to_string(root.join(manifest)).unwrap();
        let features: Vec<&str> = text.lines().skip_while(|l| l.trim() != "[features]").skip(1).take_while(|l| !l.starts_with('[')).collect();
        assert!(features.iter().any(|l| l.trim() == feature), "{manifest}: no `{feature}` in [features]: {features:?}");
        let default = features.iter().find(|l| l.trim_start().starts_with("default"));
        assert!(default.is_none_or(|d| !d.contains("fakes")), "{manifest}: fakes is on by default: {default:?}");
    }
    // Built without the feature, the command does not exist.
    #[cfg(not(feature = "fakes"))]
    {
        let mut s = common::session();
        assert_eq!(s.execute("test.fakeTransfer", json!({})).unwrap_err().code(), "unknownCommand");
    }
}

// ---- helpers ------------------------------------------------------------------------------------

/// A session on a copy of the SQLite seed, armed with `settings`.
#[cfg(feature = "fakes")]
fn sqlite(settings: Json) -> TestSession {
    let t = common::engine_targets().into_iter().find(dbee_testkit::TestTarget::is_file).unwrap();
    let mut s = connected_to(&t);
    arm(&mut s, settings);
    s
}

#[cfg(feature = "fakes")]
fn arm(s: &mut Session, settings: Json) -> Json {
    run(s, "test.fakeTransfer", settings)
}

/// `name` as a file name holds it: the seed's names have `"`, which no file name holds on Windows
/// and so on no system.
#[cfg(feature = "fakes")]
fn in_file_name(name: &str) -> String {
    name.replace('"', "%22")
}

/// The first table of the connection's catalog.
#[cfg(feature = "fakes")]
fn a_table(s: &Session) -> (String, String) {
    let c = s.state().connection(Which::Active).unwrap();
    let t = c.catalog.schemas.iter().flat_map(|sc| &sc.tables).next().unwrap();
    (t.table.schema.clone(), t.table.name.clone())
}

#[cfg(feature = "fakes")]
fn started(r: Result<Outcome, EngineError>) -> JobId {
    match r {
        Ok(Outcome::Started(job)) => job,
        other => panic!("no job started: {other:?}"),
    }
}

/// The running transfer as `document.inspect` lists it, once `until` holds for it.
#[cfg(feature = "fakes")]
fn transfer_until(s: &mut Session, what: &str, until: impl Fn(&Json) -> bool) -> Json {
    let deadline = std::time::Instant::now() + T;
    loop {
        s.pump();
        let t = s.inspect()["transfers"][0].clone();
        if !t.is_null() && until(&t) {
            return t;
        }
        assert!(std::time::Instant::now() < deadline, "{what}: never seen; last {t}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(feature = "fakes")]
fn keys(v: &Json) -> Vec<&str> {
    let mut k: Vec<&str> = v.as_object().unwrap_or_else(|| panic!("not an object: {v}")).keys().map(String::as_str).collect();
    k.sort_unstable();
    k
}

// ---- the tests ----------------------------------------------------------------------------------

/// Until `test.fakeTransfer` arms the session, the M4 commands are as built: "comes later".
#[cfg(feature = "fakes")]
#[test]
fn fakes_stay_off_until_armed() {
    let t = common::engine_targets().into_iter().find(dbee_testkit::TestTarget::is_file).unwrap();
    let mut s = connected_to(&t);
    let (schema, table) = a_table(&s);
    let path = s.home.home.join("off.csv");
    // `table.export` and `schema.exportTables` run for real unless the session is
    // armed; `query.export` comes later.
    let folder = s.home.home.join("real");
    let job = started(s.execute("schema.exportTables", json!({ "schema": schema, "tables": [table], "folder": folder })));
    let done = s.wait(job, T).unwrap();
    assert!(done["rows"].as_u64().unwrap() > 0 && folder.join(format!("{schema}.{}.csv", in_file_name(&table))).exists(), "{done}");
    // Armed, a call runs a fake; the params are still the real command's to check.
    let set = arm(&mut s, json!({ "ms": 50 }));
    assert_eq!(set["ms"], 50);
    let job = started(s.execute("table.export", json!({ "schema": schema, "table": table, "path": path })));
    s.wait(job, T).unwrap();
    let e = s.execute("table.export", json!({ "schema": schema, "table": table, "path": "relative.csv" })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
}

#[cfg(feature = "fakes")]
#[test]
fn fake_export_runs_and_can_be_cancelled() {
    let mut s = sqlite(json!({ "ms": 600, "rows": 1000 }));
    let (schema, table) = a_table(&s);
    let path = s.home.home.join("orders.csv");
    let job = started(s.execute("table.export", json!({ "schema": schema, "table": table, "path": path })));
    // Running: its share grows, it can be cancelled, it is not stopping.
    let t = transfer_until(&mut s, "a share", |t| t["share"].as_f64().is_some_and(|x| x > 0.0));
    assert_eq!(
        keys(&t),
        [
            "bytes",
            "bytesTotal",
            "cancellable",
            "connection",
            "file",
            "from",
            "itemsDone",
            "itemsTotal",
            "job",
            "kind",
            "ms",
            "object",
            "rows",
            "share",
            "step",
            "stopping",
            "total"
        ]
    );
    assert_eq!((&t["job"], &t["kind"], &t["from"]), (&json!(job), &json!("export"), &json!({ "schema": schema, "table": table })));
    assert_eq!((&t["cancellable"], &t["stopping"], &t["step"], &t["total"]), (&json!(true), &json!(false), &Json::Null, &json!(1000)));
    assert_eq!(t["file"], json!(path));
    assert_eq!(s.inspect()["jobs"][0]["label"], "table.export", "the job is listed under its command");
    // One transfer per connection.
    assert_eq!(s.enabled("table.export"), Err(dbee_engine::transfers::EXPORT_RUNNING.to_owned()));
    let done = s.wait(job, T).unwrap();
    assert_eq!(keys(&done), ["bytes", "job", "ms", "path", "rows", "scope", "warnings"]);
    assert_eq!((&done["rows"], &done["path"], &done["scope"]), (&json!(1000), &json!(path), &json!("all")));
    let written = std::fs::metadata(&path).unwrap().len();
    assert!(written > 0 && json!(written) == done["bytes"], "{written} {done}");
    assert_eq!(s.inspect()["transfers"], json!([]));
    assert_eq!(s.inspect()["lastTransfer"], done);

    // The file is there now: asked first, then replaced with force.
    let e = s.execute("table.export", json!({ "schema": schema, "table": table, "path": path })).unwrap_err();
    assert_eq!((e.code(), e.data()), ("needsConfirm", json!({ "what": "overwriteFile" })));
    std::fs::remove_file(&path).unwrap();

    // Cancelled: STOPPING for a while, then `cancelled`, and no file, partial or not.
    arm(&mut s, json!({ "ms": 20_000, "stopMs": 300 }));
    let job = started(s.execute("table.export", json!({ "schema": schema, "table": table, "path": path })));
    transfer_until(&mut s, "running", |t| t["rows"].as_u64().is_some_and(|r| r > 0));
    assert_eq!(run(&mut s, "export.cancel", json!({})), json!({ "job": job, "sent": true }));
    let t = transfer_until(&mut s, "stopping", |t| t["stopping"] == true);
    assert_eq!(t["job"], json!(job));
    // What the footer draws, without reading the JSON.
    let running = &s.state().transfers[0];
    assert!(running.stopping() && running.cancellable(), "{running:?}");
    let e = s.wait(job, T).unwrap_err();
    assert_eq!((e.code(), e.data()), ("cancelled", json!({})));
    assert!(!path.exists());
    let leftovers: Vec<_> =
        std::fs::read_dir(&s.home.home).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("orders")).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert_eq!(s.inspect()["lastTransfer"]["code"], "cancelled");
    assert_eq!(s.inspect()["transfers"], json!([]));

    // Several tables: one file each, counted as items, the table worked on as the object.
    arm(&mut s, json!({ "ms": 400, "rows": 30 }));
    let folder = s.home.home.join("several");
    std::fs::create_dir_all(&folder).unwrap();
    let second = {
        let c = s.state().connection(Which::Active).unwrap();
        c.catalog.schemas.iter().flat_map(|sc| &sc.tables).nth(1).unwrap().table.name.clone()
    };
    let job = started(s.execute("schema.exportTables", json!({ "schema": schema, "tables": [table, second], "folder": folder, "format": "jsonl" })));
    let t = transfer_until(&mut s, "items", |t| t["itemsTotal"] == 2 && t["object"].is_string());
    assert_eq!(t["from"], json!({ "schema": schema }));
    let done = s.wait(job, T).unwrap();
    assert_eq!(keys(&done), ["bytes", "files", "folder", "job", "ms", "rows", "warnings"]);
    assert_eq!(done["files"][1], json!({ "table": second, "path": folder.join(format!("{schema}.{second}.jsonl")), "rows": 15 }));
    assert!(folder.join(format!("{schema}.{}.jsonl", in_file_name(&table))).exists());
    let e = s.execute("schema.exportTables", json!({ "schema": schema, "tables": [table], "folder": folder, "format": "jsonl" })).unwrap_err();
    assert_eq!(e.data(), json!({ "what": "overwriteFiles" }));

    // An import commits last, and committing cannot be stopped.
    arm(&mut s, json!({ "ms": 200, "stepMs": 600, "rows": 1204 }));
    let file = s.home.home.join("prices.csv");
    std::fs::write(&file, "id;price\n1;3,50\n").unwrap();
    let job = started(s.execute("table.import", json!({ "schema": schema, "table": table, "path": file, "sameKey": "stop" })));
    let t = transfer_until(&mut s, "committing", |t| t["step"] == "committing");
    assert_eq!((&t["kind"], &t["cancellable"], &t["bytesTotal"]), (&json!("import"), &json!(false), &json!(16)));
    run(&mut s, "import.cancel", json!({ "job": job.0 }));
    let done = s.wait(job, T).unwrap();
    assert_eq!(keys(&done), ["inserted", "job", "ms", "rows", "schema", "skipped", "table", "updated", "warnings"]);
    assert_eq!((&done["rows"], &done["table"]), (&json!(1204), &json!(table)));
}

#[cfg(feature = "fakes")]
#[test]
fn fake_import_preview_gives_the_canned_draft() {
    let mut s = sqlite(json!({}));
    let (schema, table) = a_table(&s);
    let tab = run(&mut s, "table.import", json!({ "schema": schema, "table": table, "dialog": true }))["tab"].clone();
    let new_tab = run(&mut s, "schema.importNewTable", json!({ "schema": schema, "dialog": true }))["tab"].clone();
    let file = s.home.home.join("prices.csv");
    let preview = |s: &mut Session, extra: Json| {
        let mut params = json!({ "tab": tab, "path": file });
        params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        s.run_blocking("import.preview", params, T)
    };
    // The canned preview: a semicolon CSV with a decimal comma, day-first dates, one column left out each
    // way, a key and three rows.
    let d = preview(&mut s, json!({})).unwrap();
    let used = json!({ "delimiter": ";", "decimal": "comma", "dates": "dmy", "datesAmbiguous": false, "bom": false });
    assert_eq!((&d["format"], &d["detected"], &d["used"]), (&json!("csv"), &used, &used));
    assert_eq!(d["path"], json!(file));
    let names = |v: &Json, key: &str| v.as_array().unwrap().iter().map(|c| c[key].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(names(&d["fileColumns"], "name"), ["id", "product", "price", "valid_from", "note"]);
    assert_eq!(names(&d["tableColumns"], "name"), ["id", "product", "price", "valid_from", "currency"]);
    assert_eq!(d["applied"], d["byName"]);
    assert_eq!(d["applied"][4], json!({ "table": "currency", "from": null }), "a table column the file lacks takes its default");
    assert_eq!(d["unused"], json!([4]), "a file column no table column takes");
    assert_eq!((&d["key"], &d["sameKey"], &d["needsValue"]), (&json!(["id"]), &Json::Null, &json!([])));
    assert_eq!(d["rows"].as_array().unwrap().len(), 3);
    assert_eq!(d["rows"][0][2], "3.50", "as the server stores it");
    assert_eq!((&d["encoding"], &d["scan"]), (&json!("utf8"), &json!({ "records": 3, "complete": true, "problems": [] })));
    assert_eq!(d["newTable"], Json::Null);
    let first = d["seq"].as_u64().unwrap();

    // A preview on a new table's tab is a new table's.
    let d = preview(&mut s, json!({ "tab": new_tab, "addId": true })).unwrap();
    assert_eq!(d["seq"].as_u64().unwrap(), first + 1, "each preview its own seq");
    let new = &d["newTable"];
    assert_eq!(keys(new), ["addId", "columns", "idName", "name", "typeChoices"]);
    assert_eq!(new["columns"][0], json!({ "from": "id", "index": 0, "name": "id", "type": "integer", "key": true, "include": true }));
    assert_eq!(new["addId"], true, "as the page sent it");
    assert!(new["typeChoices"].as_array().unwrap().len() > 3);
    assert_eq!(d["tableColumns"], json!([]));

    // The named canned drafts.
    arm(&mut s, json!({ "preview": "notUtf8" }));
    assert_eq!(preview(&mut s, json!({})).unwrap()["encoding"], json!({ "notUtf8": { "line": 3, "byte": 17 } }));
    // A cut file: `cut` on the encoding and on the problem.
    arm(&mut s, json!({ "preview": "cut" }));
    let draft = preview(&mut s, json!({})).unwrap();
    assert_eq!(draft["encoding"], json!({ "notUtf8": { "line": 3, "byte": 17, "cut": "character" } }));
    assert_eq!(draft["scan"]["problems"][0]["cut"], "quotedField", "{draft}");
    arm(&mut s, json!({ "preview": "problems" }));
    let problems = &preview(&mut s, json!({})).unwrap()["scan"]["problems"];
    assert_eq!(keys(&problems[0]), ["column", "line", "message", "row"]);
    arm(&mut s, json!({ "preview": "needsValue" }));
    let d = preview(&mut s, json!({})).unwrap();
    assert_eq!(d["needsValue"], json!(["currency"]));
    // A draft of the test's own, read into the engine's type: what it leaves out is empty.
    arm(&mut s, json!({ "preview": { "bytes": 9, "fileColumns": [{ "index": 0, "name": "a", "example": "1" }], "key": null } }));
    let d = preview(&mut s, json!({})).unwrap();
    assert_eq!((&d["bytes"], &d["fileColumns"][0]["name"], &d["key"], &d["rows"]), (&json!(9), &json!("a"), &Json::Null, &json!([])));
    // A shape the type does not have is refused when armed, not drawn wrong later.
    let e = s.execute("test.fakeTransfer", json!({ "preview": { "fileColumn": [] } })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
    let e = s.execute("test.fakeTransfer", json!({ "preview": "nonsense" })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
}

/// An armed preview keeps its draft on the import tab, where `document.inspect`'s `import` shows
/// it, and a preview with a changed mapping replaces it: the sources, the rows by them, the file
/// columns left unused and the NOT NULL columns left without a value follow the mapping.
#[cfg(feature = "fakes")]
#[test]
fn an_armed_preview_keeps_its_draft_on_the_tab() {
    let mut s = sqlite(json!({}));
    let (schema, table) = a_table(&s);
    let tab = run(&mut s, "table.import", json!({ "schema": schema, "table": table, "dialog": true }))["tab"].clone();
    let file = s.home.home.join("prices.csv");
    let job = started(s.execute("import.preview", json!({ "tab": tab, "path": file })));
    assert_eq!(s.inspect()["import"]["previewing"], json!(job), "the tab shows its preview running");
    let d = s.wait(job, T).unwrap();
    let i = s.inspect()["import"].clone();
    assert_eq!((&i["draft"], &i["previewing"], &i["seq"]), (&d, &Json::Null, &d["seq"]), "the draft is the preview's answer");
    assert_eq!(i["draft"]["applied"][1], json!({ "table": "product", "from": 1 }));

    // The page maps `product` to the file's `note`, by name, and `currency` to column 2 by index.
    let columns = json!([{ "table": "product", "from": "note" }, { "table": "currency", "from": 2 }, { "table": "id", "from": null }]);
    let d = s.run_blocking("import.preview", json!({ "tab": tab, "path": file, "columns": columns, "delimiter": "," }), T).unwrap();
    let draft = s.inspect()["import"]["draft"].clone();
    assert_eq!(draft, d);
    assert_eq!(
        draft["applied"],
        json!([
            { "table": "id", "from": null },
            { "table": "product", "from": 4 },
            { "table": "price", "from": 2 },
            { "table": "valid_from", "from": 3 },
            { "table": "currency", "from": 2 }
        ])
    );
    assert_ne!(draft["byName"], draft["applied"], "the name match stays as it was");
    assert_eq!(draft["rows"][0], json!([null, "house blend", "3.50", "2026-03-01", "3.50"]));
    assert_eq!((&draft["unused"], &draft["needsValue"]), (&json!([0, 1]), &json!(["id"])), "the key has no source now");
    assert_eq!(draft["used"]["delimiter"], ",");
    assert_eq!(
        draft["encodings"],
        json!(["utf-8", "utf-16", "utf-16le", "utf-16be", "windows-1252", "windows-1257"]),
        "the encodings to choose, as a real draft lists them"
    );

    // A mapping the table refuses: the real refusal, and the draft stays.
    for (columns, why) in [
        (json!([{ "table": "nope", "from": 0 }]), "noSuchColumn"),
        (json!([{ "table": "id", "from": 0 }, { "table": "id", "from": 1 }]), "twice"),
        (json!([{ "table": "id", "from": "nope" }]), "noSuchFileColumn"),
        (json!([{ "table": "id", "from": 9 }]), "noSuchFileColumn"),
    ] {
        let e = s.run_blocking("import.preview", json!({ "tab": tab, "path": file, "columns": columns }), T).unwrap_err();
        assert_eq!((e.code(), &e.data()["why"]), ("badMapping", &json!(why)), "{e}");
    }
    assert_eq!(s.inspect()["import"]["draft"], draft, "a refused preview keeps the last draft");

    // A chosen encoding is the draft's, as the real preview says what it read the file in.
    for (given, read) in [("windows-1257", "windows1257"), ("utf-16be", "utf16be"), ("utf-8", "utf8")] {
        let d = s.run_blocking("import.preview", json!({ "tab": tab, "path": file, "encoding": given }), T).unwrap();
        assert_eq!(d["encoding"], read, "{given}: {d}");
    }

    // Only an import tab previews.
    run(&mut s, "table.open", json!({ "schema": schema, "table": table }));
    let page = s.state().active.unwrap();
    let e = s.execute("import.preview", json!({ "tab": page.0, "path": file })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
}

/// `dialog: true` on the two imports does the same armed as unarmed: the real command opens the
/// tab, the fakes do not replace it.
#[cfg(feature = "fakes")]
#[test]
fn the_dialog_half_runs_the_same_armed_and_unarmed() {
    let t = common::engine_targets().into_iter().find(dbee_testkit::TestTarget::is_file).unwrap();
    let mut answers = Vec::new();
    for armed in [false, true] {
        let mut s = connected_to(&t);
        if armed {
            arm(&mut s, json!({ "ms": 50 }));
        }
        let (schema, table) = a_table(&s);
        let a = run(&mut s, "table.import", json!({ "schema": schema, "table": table, "dialog": true }));
        let b = run(&mut s, "schema.importNewTable", json!({ "schema": schema, "dialog": true }));
        let c = run(&mut s, "table.import", json!({ "schema": schema, "table": table, "dialog": true }));
        let e = s.execute("table.import", json!({ "schema": schema, "table": "dbee_no_such_table", "dialog": true })).unwrap_err();
        let mut i = s.inspect();
        i["import"]["connection"] = Json::Null;
        answers.push((a, b, c, e.code(), i["import"].clone(), i["transfers"].clone(), i["jobs"].clone()));
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(answers[1].5, json!([]), "no fake transfer started");
}

/// Each error code of the transfer commands, with its `data` as the engine's types make it.
#[cfg(feature = "fakes")]
#[test]
fn fake_failure_answers_each_m4_error_code() {
    let mut s = sqlite(json!({}));
    let (schema, table) = a_table(&s);
    let file = s.home.home.join("in.sql");
    let import = json!({ "schema": schema, "table": table, "path": file, "sameKey": "stop" });
    let db_import = json!({ "path": file, "into": "replace" });
    let cases: &[(&str, Json, &Json, &[&str])] = &[
        ("server", json!({}), &import, &["column", "line", "message", "row", "serverCode", "tableColumn"]),
        ("connectionLost", json!({}), &import, &["row"]),
        ("sameKey", json!({}), &import, &["key", "line", "row"]),
        ("badValue", json!({}), &import, &["column", "line", "row", "value"]),
        ("badFile", json!({}), &import, &["line", "message", "path", "row"]),
        ("file", json!({}), &import, &["os", "path"]),
        ("noColumns", json!({}), &import, &["fileColumns"]),
        ("badMapping", json!({}), &import, &["column", "why"]),
        ("toolMissing", json!({}), &db_import, &["chosen", "family", "formats", "found", "install", "needs", "refusal", "sandboxed"]),
        ("toolRefused", json!({}), &db_import, &["whatToDo", "why"]),
        ("toolFailed", json!({}), &db_import, &["exit", "firstLine", "known", "object", "tool"]),
        ("toolFailed", json!({ "known": "olderTarget" }), &db_import, &["exit", "firstLine", "known", "object", "tool", "versions"]),
        ("toolFailed", json!({ "known": "deadlock", "object": null }), &db_import, &["exit", "firstLine", "known", "tool"]),
        ("toolFailed", json!({ "known": null }), &db_import, &["exit", "firstLine", "tool"]),
        ("dumpMismatch", json!({}), &db_import, &["connectionKind", "fileKind"]),
        ("dumpRefused", json!({}), &db_import, &["line", "object", "statement", "whatToDo", "why"]),
        ("dumpIncomplete", json!({}), &db_import, &["madeBy"]),
        ("replaceRefused", json!({}), &db_import, &["objects", "whatToDo"]),
        ("foreignKeyFails", json!({}), &db_import, &["constraint", "references", "sample", "table"]),
        ("replaceRunning", json!({}), &db_import, &["target"]),
    ];
    for (want, knobs, params, data_keys) in cases {
        let mut fail = json!({ "code": want });
        fail.as_object_mut().unwrap().extend(knobs.as_object().unwrap().clone());
        arm(&mut s, json!({ "ms": 100, "fail": fail }));
        let id = if params.get("into").is_some() { "database.import" } else { "table.import" };
        let e = s.run_blocking(id, (*params).clone(), T).unwrap_err();
        assert_eq!(e.code(), *want, "{want} {knobs}: {e}");
        assert_eq!(keys(&e.data()), *data_keys, "{want} {knobs}: {}", e.data());
        assert!(!e.to_string().is_empty() && !e.to_string().contains('\n'), "{want}: the message is one plain line: {e}");
        assert_eq!(s.inspect()["transfers"], json!([]), "{want}: nothing left running");
        assert_eq!(code(&e), *want);
    }
    // The data in detail where screens draw from it.
    let fail = |s: &mut Session, fail: Json| {
        arm(s, json!({ "ms": 50, "fail": fail }));
        s.run_blocking("database.import", db_import.clone(), T).unwrap_err().data()
    };
    let d = fail(&mut s, json!({ "code": "toolFailed", "known": "roleMissing" }));
    assert_eq!((&d["known"], &d["object"]), (&json!("roleMissing"), &json!("app_owner")));
    let d = fail(&mut s, json!({ "code": "toolFailed", "known": "olderTarget" }));
    assert_eq!(d["versions"], json!({ "file": "PostgreSQL 18", "server": "PostgreSQL 14" }));
    let d = fail(&mut s, json!({ "code": "toolFailed", "object": "x".repeat(300) }));
    assert_eq!(d["object"].as_str().unwrap().chars().count(), 256, "the object is cut as the real error cuts it");
    for n in [1, 3, 8] {
        let d = fail(&mut s, json!({ "code": "replaceRefused", "count": n }));
        assert_eq!(d["objects"].as_array().unwrap().len(), n);
        assert_eq!(keys(&d["objects"][0]), ["dependsOn", "kind", "name", "schema"]);
    }
    let d = fail(&mut s, json!({ "code": "foreignKeyFails" }));
    assert!(d["sample"].is_object(), "a key, column → value: {d}");
    let d = fail(&mut s, json!({ "code": "dumpIncomplete" }));
    assert_eq!(keys(&d["madeBy"]), ["tool", "version"]);
    // A tool's failure leaves its command and output in lastTransfer, for DETAILS.
    fail(&mut s, json!({ "code": "toolFailed" }));
    let last = s.inspect()["lastTransfer"].clone();
    assert_eq!(last["code"], "toolFailed");
    assert!(last["command"].is_string() && last["output"].as_str().is_some_and(|o| o.lines().count() > 1), "{last}");
    // When it fails: at once (before the job) with `afterMs` 0 meaning the job's start.
    arm(&mut s, json!({ "ms": 5000, "fail": { "code": "dumpIncomplete", "afterMs": 300 } }));
    let job = started(s.execute("database.import", db_import.clone()));
    let t = transfer_until(&mut s, "mid-run", |t| t["bytes"].as_u64().is_some_and(|b| b > 0));
    assert_eq!(t["kind"], "databaseImport");
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "dumpIncomplete");
    // An unknown code is refused when armed.
    let e = s.execute("test.fakeTransfer", json!({ "fail": { "code": "nope" } })).unwrap_err();
    assert_eq!(e.code(), "badParams");
}

/// `database.findTools` and the dialogs as each tool state makes them, on pg14: armed,
/// `database.export` runs its fake there too, although it works for real.
#[cfg(feature = "fakes")]
#[test]
fn fake_tools_found_missing_sandboxed_refused() {
    let db = dbee_testkit::require_testdb!();
    let mut s = connected_to(&dbee_testkit::target(db.server("pg14").unwrap()));
    arm(&mut s, json!({}));
    let found = run(&mut s, "database.findTools", json!({}));
    assert_eq!(keys(&found), ["chosen", "family", "formats", "found", "install", "needs", "refusal", "sandboxed"]);
    assert_eq!(
        (&found["family"], &found["needs"]["tool"], &found["refusal"], &found["sandboxed"]),
        (&json!("postgres"), &json!("pg_dump"), &Json::Null, &json!(false))
    );
    assert_eq!(found["chosen"]["path"], found["found"][0]["path"]);
    assert!(
        found["found"].as_array().unwrap().iter().any(|f| f["fits"] == false && keys(&f["why"]) == ["code", "message"]),
        "one that does not fit, and why in words: {found}"
    );
    // Kept per connection, and the export dialog shows it.
    let id = s.state().connection(Which::Active).unwrap().id;
    assert_eq!(s.inspect()["tools"], json!([{ "connection": id, "tools": found }]));
    run(&mut s, "database.export", json!({ "dialog": true }));
    let dialog = s.take_ui_requests();
    let Some(dbee_engine::UiRequest::Dialog { name: "exportDatabase", data }) = dialog.first() else { panic!("{dialog:?}") };
    assert_eq!(data["tool"], found);
    // A run with the tool found starts.
    let path = s.home.home.join("dbee.dump");
    let job = started(s.execute("database.export", json!({ "path": path })));
    let done = s.wait(job, T).unwrap();
    assert_eq!(keys(&done), ["bytes", "job", "ms", "path", "tables", "tool", "warnings"]);

    let other = s.home.home.join("x.dump");
    arm(&mut s, json!({ "tools": "missing" }));
    let missing = run(&mut s, "database.findTools", json!({}));
    assert_eq!((&missing["chosen"], &missing["refusal"]), (&Json::Null, &Json::Null));
    assert_eq!(keys(&missing["install"]), ["conflicts", "distroGives", "line", "os", "osVersion", "repository"]);
    let e = s.execute("database.export", json!({ "path": other })).unwrap_err();
    assert_eq!((e.code(), e.data()), ("toolMissing", missing.clone()), "a run without a tool answers at once");

    arm(&mut s, json!({ "tools": "sandboxed" }));
    let sandboxed = run(&mut s, "database.findTools", json!({}));
    assert_eq!((&sandboxed["sandboxed"], &sandboxed["found"], &sandboxed["refusal"]["why"]["code"]), (&json!(true), &json!([]), &json!("sandboxed")));

    arm(&mut s, json!({ "tools": "refused" }));
    let refused = run(&mut s, "database.findTools", json!({}));
    assert!(refused["chosen"].is_object());
    assert_eq!(keys(&refused["refusal"]), ["whatToDo", "why"]);
    assert_eq!((keys(&refused["refusal"]["why"]), keys(&refused["refusal"]["whatToDo"])), (vec!["code", "message"], vec!["code", "message"]));
    let e = s.execute("database.export", json!({ "path": other })).unwrap_err();
    assert_eq!((e.code(), e.data()), ("toolRefused", refused["refusal"].clone()), "called anyway: the same refusal");

    arm(&mut s, json!({ "tools": "picked" }));
    assert_eq!(run(&mut s, "database.findTools", json!({}))["chosen"]["picked"], true);

    // A tool in a folder others may write to: listed with why, never chosen.
    arm(&mut s, json!({ "tools": "notTrusted" }));
    let untrusted = run(&mut s, "database.findTools", json!({}));
    assert_eq!((&untrusted["chosen"], &untrusted["found"][0]["why"]["code"]), (&Json::Null, &json!("notTrusted")), "{untrusted}");
    assert!(untrusted["found"][0]["why"]["message"].as_str().unwrap().starts_with("not run: "), "{untrusted}");
    // A tool that did not answer in time: said so, and the state is not kept.
    arm(&mut s, json!({ "tools": "notAnswered" }));
    let silent = run(&mut s, "database.findTools", json!({}));
    assert_eq!((&silent["chosen"], &silent["found"][0]["why"]["code"]), (&Json::Null, &json!("notAnswered")), "{silent}");
    assert_eq!(s.inspect()["tools"], json!([]), "not kept");
}

/// Armed, each fake tool state is built by the real rules for Ubuntu 26.04: `install` is
/// `install_hint`'s for the family and the version needed (null whenever a tool is chosen), each
/// tool that does not fit says why in the real words, an unknown system gets a sentence, a tool
/// without a version is `noVersion`; on SQLite `database.findTools` answers null.
#[cfg(feature = "fakes")]
#[test]
fn fake_tool_states_match_the_real_shapes() {
    use dbee_dump::tools::{Misfit, Os, OsRelease, ToolFamily, Version, install_hint};
    let db = dbee_testkit::require_testdb!();
    let hint = |os: Os, release: Option<OsRelease>, family: ToolFamily, at_least: &Json, other: bool| {
        let needed = Version::parse(at_least.as_str().unwrap()).unwrap();
        let h = install_hint(os, release.as_ref(), family, needed, other);
        json!({
            "os": h.os, "osVersion": h.os_version, "line": h.line,
            "repository": h.repository.map(|r| json!({ "name": r.name, "needed": r.needed })),
            "distroGives": h.distro_gives, "conflicts": h.conflicts,
        })
    };
    let ubuntu = || Some(OsRelease { id: "ubuntu".into(), version_id: "26.04".into() });
    for (server, family, other_family) in [
        ("pg14", ToolFamily::Postgres, None),
        ("mysql80", ToolFamily::Mysql, Some(ToolFamily::Mariadb)),
        ("mariadbnew", ToolFamily::Mariadb, Some(ToolFamily::Mysql)),
    ] {
        let mut s = connected_to(&dbee_testkit::target(db.server(server).unwrap()));
        for case in ["found", "picked", "refused"] {
            arm(&mut s, json!({ "tools": case }));
            let state = run(&mut s, "database.findTools", json!({}));
            assert!(state["chosen"].is_object() && state["install"].is_null(), "{server} {case}: {state}");
        }
        arm(&mut s, json!({ "tools": "found" }));
        let found = run(&mut s, "database.findTools", json!({}));
        let at_least = found["needs"]["atLeast"].clone();
        let why = |m: Misfit, code: &str| json!({ "code": code, "message": m.why() });
        let misfit = match other_family {
            Some(is) => why(Misfit::WrongFamily { is, needed: family }, "otherFamily"),
            None => why(Misfit::OlderThan(at_least.as_str().unwrap().to_owned()), "tooOld"),
        };
        assert_eq!(found["found"][1]["why"], misfit, "{server}: {found}");
        arm(&mut s, json!({ "tools": "missing" }));
        let missing = run(&mut s, "database.findTools", json!({}));
        assert_eq!(missing["install"], hint(Os::Linux, ubuntu(), family, &at_least, other_family.is_some()), "{server}: {missing}");
        arm(&mut s, json!({ "tools": "unknownSystem" }));
        let unknown = run(&mut s, "database.findTools", json!({}));
        let release = Some(OsRelease { id: "solus".into(), version_id: "4.7".into() });
        assert_eq!(unknown["install"], hint(Os::Linux, release, family, &at_least, other_family.is_some()), "{server}: {unknown}");
        assert!(unknown["install"]["line"].as_str().unwrap().ends_with('.'), "a sentence: {unknown}");
        arm(&mut s, json!({ "tools": "noVersion" }));
        let unversioned = run(&mut s, "database.findTools", json!({}));
        assert_eq!(unversioned["chosen"], Json::Null, "{server}: {unversioned}");
        let first = &unversioned["found"][0];
        assert_eq!((&first["version"], &first["fits"], &first["why"]), (&json!(""), &json!(false), &why(Misfit::NoVersion, "noVersion")), "{server}");
        assert_eq!(unversioned["install"], missing["install"], "{server}");
    }
    let sqlite = dbee_testkit::targets_of(&[dbee_testkit::Kind::Sqlite]).pop().expect("the SQLite seed");
    let mut s = connected_to(&sqlite);
    arm(&mut s, json!({}));
    assert_eq!(run(&mut s, "database.findTools", json!({})), Json::Null);
}

/// Armed, the tool states and a failed database export carry what the real commands send: the
/// per-format `formats`, and `job` and `dropped` in `lastTransfer`.
#[cfg(feature = "fakes")]
#[test]
fn fake_tool_states_and_failures_send_the_real_shapes() {
    let db = dbee_testkit::require_testdb!();
    let mut s = connected_to(&dbee_testkit::target(db.server("pg14").unwrap()));
    // The fakes' fitting tool is 18.1: what it writes needs 17 or newer to restore.
    let format = |format: &str, fits: bool, at_least: &str| {
        let restore = if format == "archive" { "pg_restore" } else { "psql" };
        let restore_needs = if fits { json!({ "tool": restore, "atLeast": "17" }) } else { Json::Null };
        json!({ "format": format, "fits": fits, "needs": { "tool": "pg_dump", "atLeast": at_least }, "restoreNeeds": restore_needs })
    };
    for (case, fits) in [("found", true), ("picked", true), ("missing", false), ("sandboxed", false), ("refused", false)] {
        arm(&mut s, json!({ "tools": case }));
        let state = run(&mut s, "database.findTools", json!({}));
        assert_eq!(state["formats"], json!([format("archive", fits, "14"), format("sql", fits, "14.19")]), "{case}: {state}");
    }
    arm(&mut s, json!({ "tools": "found", "ms": 50, "fail": { "code": "toolFailed" } }));
    // The state findTools kept last is the refused one: look again.
    run(&mut s, "database.findTools", json!({}));
    let path = s.home.home.join("x.dump");
    let job = started(s.execute("database.export", json!({ "path": path })));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "toolFailed");
    let last = s.inspect()["lastTransfer"].clone();
    assert_eq!(keys(&last), ["code", "command", "data", "dropped", "job", "message", "output"], "{last}");
    assert_eq!((&last["job"], &last["dropped"]), (&json!(job), &json!(0)), "{last}");
    // A failure without the tool's output has `job` and no `dropped`.
    arm(&mut s, json!({ "tools": "found", "ms": 50, "fail": { "code": "connectionLost" } }));
    let path = s.home.home.join("y.dump");
    let job = started(s.execute("database.export", json!({ "path": path })));
    assert!(s.wait(job, T).is_err());
    let last = s.inspect()["lastTransfer"].clone();
    assert_eq!(keys(&last), ["code", "data", "job", "message"], "{last}");
}

/// The dialogs' data, the file facts, the database results with their new fields, and a leftover.
#[cfg(feature = "fakes")]
#[test]
fn fake_dialogs_facts_results_and_leftovers() {
    let mut s = sqlite(json!({}));
    let (schema, table) = a_table(&s);
    // A dialog's data: the real fields, a suggested name, and the test's own values on top.
    arm(&mut s, json!({ "dialogs": { "export": { "filtered": true, "staged": 3 }, "exportDatabase": { "needsTool17": true } } }));
    run(&mut s, "table.export", json!({ "schema": schema, "table": table, "dialog": true }));
    run(&mut s, "database.export", json!({ "dialog": true }));
    let requests = s.take_ui_requests();
    let data = |name: &str| match requests.iter().find(|r| matches!(r, dbee_engine::UiRequest::Dialog { name: n, .. } if *n == name)) {
        Some(dbee_engine::UiRequest::Dialog { data, .. }) => data.clone(),
        _ => panic!("no {name} dialog: {requests:?}"),
    };
    let export = data("export");
    assert_eq!((&export["filtered"], &export["staged"], &export["table"]), (&json!(true), &json!(3), &json!(table)));
    // The real command's name; SQLite's `main.` is left out.
    let suggested = export["suggested"].as_str().unwrap();
    let named = in_file_name(&table);
    let start = if schema == "main" { format!("{named}-") } else { format!("{schema}.{named}-") };
    assert!(suggested.starts_with(&start) && suggested.ends_with(".csv"), "{suggested}");
    assert_eq!(data("exportDatabase")["needsTool17"], true);
    // A dialog key the real data does not have: the dialog is refused, not opened with it.
    arm(&mut s, json!({ "dialogs": { "export": { "nope": 1 } } }));
    let e = s.execute("table.export", json!({ "schema": schema, "table": table, "dialog": true })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
    assert!(s.take_ui_requests().is_empty());
    let e = s.execute("test.fakeTransfer", json!({ "dialogs": { "nope": {} } })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");

    // The file facts, by name and by the file's extension.
    arm(&mut s, json!({}));
    let facts = |s: &mut Session, name: &str| run(s, "database.inspectFile", json!({ "path": std::env::temp_dir().join(name) }));
    let plain = facts(&mut s, "shop.sql");
    assert_eq!(
        (&plain["kind"], &plain["compressed"], &plain["complete"], &plain["fits"]),
        (&json!("sqliteSql"), &json!(false), &json!(true), &json!(true))
    );
    for key in ["kind", "compressed", "source", "madeBy", "made", "complete", "hasDrops", "hasOwners", "dataOnly", "fits", "why", "whatToDo", "tool"]
    {
        assert!(plain.get(key).is_some(), "{key}: {plain}");
    }
    assert_eq!(facts(&mut s, "shop.sql.gz")["compressed"], true);
    for (name, check) in [
        ("archive", json!({ "kind": "pgArchive", "archiveFormat": "1.16" })),
        ("dataOnly", json!({ "dataOnly": true, "hasDrops": false })),
        ("incomplete", json!({ "complete": false })),
        ("mismatch", json!({ "fits": false })),
        ("olderTarget", json!({ "olderTarget": { "file": "PostgreSQL 18", "server": "PostgreSQL 14" } })),
    ] {
        arm(&mut s, json!({ "facts": name }));
        let f = facts(&mut s, "shop.sql");
        for (k, v) in check.as_object().unwrap() {
            assert_eq!(&f[k], v, "{name}: {f}");
        }
        if name == "archive" {
            assert!(f["tables"][0]["schema"].is_string() && f["objects"]["tables"].is_u64(), "{f}");
        }
        if name == "mismatch" {
            assert_eq!((keys(&f["why"]), keys(&f["whatToDo"])), (vec!["code", "message"], vec!["code", "message"]), "{f}");
        }
    }

    // A database import: replace keeps foreign keys and grants; new names the database.
    arm(&mut s, json!({ "ms": 100 }));
    let file = s.home.home.join("shop.sql");
    let done = s.run_blocking("database.import", json!({ "path": file, "into": "replace" }), T).unwrap();
    assert_eq!(keys(&done), ["file", "into", "job", "ms", "replaced", "tool", "warnings"]);
    assert_eq!(
        keys(&done["replaced"]),
        ["carriedForeignKeys", "events", "existed", "grantsKept", "objects", "routines", "tables", "triggers", "views"]
    );
    assert!(done["replaced"]["objects"][0].as_str().is_some_and(|o| o.ends_with(".customers")), "{done}");
    arm(&mut s, json!({ "ms": 50, "warnings": ["contentlessFullText"] }));
    let path = s.home.home.join("whole.sql");
    let done = s.run_blocking("database.export", json!({ "path": path }), T).unwrap();
    assert_eq!(keys(&done["warnings"][0]), ["code", "message", "object"]);
    assert_eq!(done["warnings"][0]["code"], "contentlessFullText");

    // A leftover of an interrupted replace, and its undo, which runs as an undoing transfer.
    arm(&mut s, json!({ "leftover": "app_db" }));
    let id = s.state().connection(Which::Active).unwrap().id;
    let leftovers = s.inspect()["leftovers"].clone();
    assert_eq!(leftovers, json!([{ "connection": id, "journal": leftovers[0]["journal"], "target": "app_db" }]));
    assert!(leftovers[0]["journal"].is_string());
    arm(&mut s, json!({ "ms": 300 }));
    let job = started(s.execute("database.undoInterrupted", json!({ "journal": leftovers[0]["journal"] })));
    let t = transfer_until(&mut s, "undoing", |t| t["step"] == "undoing");
    assert_eq!((&t["kind"], &t["from"]), (&json!("databaseImport"), &json!({ "database": "app_db" })));
    s.wait(job, T).unwrap();
    assert_eq!(s.inspect()["leftovers"], json!([]));
}

// ---- dump files run by dbee's driver: warnings and step words ----------------------------------

/// `step` armed as a list: one transfer passes through each step after its work, `cancellable` false
/// only while committing; a cancel in a step that can be cancelled shows STOPPING with `stopStep`.
#[cfg(feature = "fakes")]
#[test]
fn fake_transfer_walks_every_step() {
    let mut s = sqlite(json!({ "ms": 100, "stepMs": 400, "step": ["committing", "swapping", "undoing", "cleaning"] }));
    let file = s.home.home.join("shop.sql");
    let job = started(s.execute("database.import", json!({ "path": file, "into": "new" })));
    let t = transfer_until(&mut s, "working", |_| true);
    assert_eq!(t["step"], Json::Null, "no step while it works: {t}");
    for (step, cancellable) in [("committing", false), ("swapping", true), ("undoing", true), ("cleaning", true)] {
        let t = transfer_until(&mut s, step, |t| t["step"] == step);
        assert_eq!(t["cancellable"], json!(cancellable), "{step}: {t}");
    }
    s.wait(job, T).unwrap();

    // Cancelled while swapping: STOPPING, undoing, then `cancelled`.
    arm(&mut s, json!({ "ms": 50, "stepMs": 20_000, "step": "swapping", "stopStep": "undoing", "stopMs": 300 }));
    let job = started(s.execute("database.import", json!({ "path": file, "into": "new" })));
    transfer_until(&mut s, "swapping", |t| t["step"] == "swapping");
    assert_eq!(run(&mut s, "import.cancel", json!({})), json!({ "job": job, "sent": true }));
    let t = transfer_until(&mut s, "undoing", |t| t["step"] == "undoing");
    assert_eq!(t["stopping"], true);
    assert_eq!(s.wait(job, T).unwrap_err().code(), "cancelled");
    // Every step may be armed; anything else is refused.
    for bad in [json!("nope"), json!(["committing", "nope"]), json!([1])] {
        let e = s.execute("test.fakeTransfer", json!({ "step": bad })).unwrap_err();
        assert_eq!(e.code(), "badParams", "{bad}: {e}");
    }
}

/// Each warning code, the old-damage ones included, as `{code, object, message}` on every
/// transfer's result.
#[cfg(feature = "fakes")]
#[test]
fn fake_results_carry_each_warning() {
    let all = ["sequenceNotAdvanced", "contentlessFullText", "settingDropped", "routineGrantsNotKept", "foreignKeyDamagedBefore", "viewBrokenBefore"];
    let mut s = sqlite(json!({ "ms": 50, "warnings": all }));
    let (schema, table) = a_table(&s);
    let file = s.home.home.join("shop.sql");
    let export = s.home.home.join("w.csv");
    for (id, params) in [
        ("database.import", json!({ "path": file, "into": "replace" })),
        ("table.export", json!({ "schema": schema, "table": table, "path": export })),
    ] {
        let done = s.run_blocking(id, params, T).unwrap();
        let warnings = done["warnings"].as_array().unwrap();
        let codes: Vec<&str> = warnings.iter().map(|w| w["code"].as_str().unwrap()).collect();
        assert_eq!(codes, all, "{id}");
        for w in warnings {
            assert_eq!(keys(w), ["code", "message", "object"], "{id}: {w}");
            let (object, message) = (w["object"].as_str().unwrap(), w["message"].as_str().unwrap());
            assert!(!object.is_empty() && message.ends_with('.') && !message.contains('\n'), "{w}");
        }
    }
    let e = s.execute("test.fakeTransfer", json!({ "warnings": ["nope"] })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
}

/// `dumpRefused` names the refused statement (its first words, at most 120 characters) and its
/// line, and says why and what to do in words.
#[cfg(feature = "fakes")]
#[test]
fn fake_dump_refused_names_statement_and_line() {
    let mut s = sqlite(json!({ "ms": 50, "fail": { "code": "dumpRefused" } }));
    let file = s.home.home.join("shop.sql");
    let e = s.run_blocking("database.import", json!({ "path": file, "into": "new" }), T).unwrap_err();
    assert_eq!(e.code(), "dumpRefused");
    let d = e.data();
    assert_eq!(keys(&d), ["line", "object", "statement", "whatToDo", "why"]);
    assert_eq!((keys(&d["why"]), keys(&d["whatToDo"])), (vec!["code", "message"], vec!["code", "message"]));
    let statement = d["statement"].as_str().unwrap();
    assert!(!statement.is_empty() && statement.chars().count() <= 120, "{statement}");
    let line = d["line"].as_u64().unwrap();
    assert!(e.to_string().contains(&format!("Line {line}")), "the message names the line: {e}");
    assert_eq!(s.inspect()["lastTransfer"]["data"], d, "DETAILS reads it from lastTransfer");
}

/// A statement the server rejected during a database import: `server` with its line, first words,
/// the server's code, message, detail and hint, and `known`/`object` as from the server's code.
#[cfg(feature = "fakes")]
#[test]
fn fake_server_rejection_names_line_statement_and_cause() {
    let mut s = sqlite(json!({}));
    let file = s.home.home.join("shop.sql");
    let fail = |s: &mut Session, f: Json| {
        arm(s, json!({ "ms": 50, "fail": f }));
        s.run_blocking("database.import", json!({ "path": file, "into": "new" }), T).unwrap_err()
    };
    let e = fail(&mut s, json!({ "code": "server" }));
    assert_eq!(e.code(), "server");
    let d = e.data();
    assert_eq!(keys(&d), ["detail", "hint", "known", "line", "message", "object", "serverCode", "statement"]);
    assert_eq!((&d["known"], &d["object"], &d["serverCode"]), (&json!("roleMissing"), &json!("app_owner"), &json!("42704")));
    assert!(d["line"].is_u64() && d["statement"].as_str().is_some_and(|t| t.chars().count() <= 120), "{d}");
    assert!(e.to_string().contains(&format!("Line {}", d["line"])), "{e}");
    // Each known cause with its object; none known: no `known`, no `object`.
    for (known, object) in [("lockTimeout", "public.orders"), ("deadlock", "public.orders"), ("olderTarget", "transaction_timeout")] {
        let d = fail(&mut s, json!({ "code": "server", "known": known })).data();
        assert_eq!((&d["known"], &d["object"]), (&json!(known), &json!(object)), "{d}");
    }
    let d = fail(&mut s, json!({ "code": "server", "known": null, "serverCode": "42601" })).data();
    assert_eq!(keys(&d), ["detail", "hint", "line", "message", "serverCode", "statement"]);
    assert_eq!(d["serverCode"], "42601");
    // A table import's `server` keeps its row shape.
    let (schema, table) = a_table(&s);
    arm(&mut s, json!({ "ms": 50, "fail": { "code": "server" } }));
    let e = s.run_blocking("table.import", json!({ "schema": schema, "table": table, "path": file, "sameKey": "stop" }), T).unwrap_err();
    assert_eq!(keys(&e.data()), ["column", "line", "message", "row", "serverCode", "tableColumn"]);
}

/// `database.inspectFile`'s `tool`: a `ToolState` for `pg_restore` for a Postgres archive on a
/// Postgres connection, `null` for a plain file and wherever the archive cannot go.
#[cfg(feature = "fakes")]
#[test]
fn fake_inspect_file_names_a_tool_only_for_an_archive() {
    // On SQLite an archive does not fit and needs no tool.
    let mut s = sqlite(json!({}));
    let facts = |s: &mut Session, name: &str| run(s, "database.inspectFile", json!({ "path": std::env::temp_dir().join(name) }));
    assert_eq!(facts(&mut s, "shop.sql")["tool"], Json::Null);
    let f = facts(&mut s, "shop.dump");
    assert_eq!((&f["kind"], &f["fits"], &f["tool"]), (&json!("pgArchive"), &json!(false), &Json::Null));

    dbee_testkit::require_testdb!();
    let mut s = connected_to(&common::pg14_target());
    arm(&mut s, json!({}));
    assert_eq!(facts(&mut s, "shop.sql")["tool"], Json::Null, "plain SQL runs through dbee's own driver");
    let f = facts(&mut s, "shop.dump");
    let tool = &f["tool"];
    assert_eq!(keys(tool), ["chosen", "family", "formats", "found", "install", "needs", "refusal", "sandboxed"]);
    assert_eq!((&tool["family"], &tool["needs"]["tool"], &tool["chosen"]["tool"]), (&json!("postgres"), &json!("pg_restore"), &json!("pg_restore")));
    // Missing: the facts carry it, and an import of it answers `toolMissing` for `pg_restore`.
    arm(&mut s, json!({ "tools": "missing", "ms": 50 }));
    let f = facts(&mut s, "shop.dump");
    assert_eq!((&f["tool"]["chosen"], &f["tool"]["needs"]["tool"]), (&Json::Null, &json!("pg_restore")));
    let e = s.execute("database.import", json!({ "path": std::env::temp_dir().join("shop.dump"), "into": "new" })).unwrap_err();
    assert_eq!((e.code(), &e.data()["needs"]["tool"]), ("toolMissing", &json!("pg_restore")));
    // A plain file needs none, missing or not.
    let job = started(s.execute("database.import", json!({ "path": std::env::temp_dir().join("shop.sql"), "into": "new" })));
    assert_eq!(s.wait(job, T).unwrap()["tool"], Json::Null);
}

/// Armed fakes never run in place of a real refusal: each kind still answers as itself, nothing is
/// written and nothing is left running: a fake runs only after the real command's checks.
#[cfg(feature = "fakes")]
#[test]
fn armed_fake_keeps_the_real_refusals() {
    use dbee_engine::transfers::EXPORT_RUNNING;
    /// The files in `dir`, sorted.
    fn files(dir: &std::path::Path) -> Vec<String> {
        let mut f: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        f.sort_unstable();
        f
    }
    fn refused(s: &mut TestSession, id: &str, params: Json, code: &str, why: Option<&str>) {
        let before = files(&s.home.home);
        let e = s.execute(id, params.clone()).unwrap_err();
        assert_eq!(e.code(), code, "{id} {params}: {e}");
        if let Some(why) = why {
            assert_eq!(e, EngineError::Disabled { id: id.into(), why: why.into() }, "{id} {params}");
        }
        s.pump();
        assert_eq!(files(&s.home.home), before, "{id} {params}: nothing written");
    }
    let t = common::engine_targets().into_iter().find(dbee_testkit::TestTarget::is_file).unwrap();

    // Bad params, including those the fakes do not check again themselves.
    let mut s = sqlite(json!({ "ms": 50 }));
    let (schema, table) = a_table(&s);
    let home = s.home.home.clone();
    let out = |name: &str| home.join(name);
    let table_export = |extra: Json| {
        let mut p = json!({ "schema": schema, "table": table, "path": out("t.csv") });
        p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        p
    };
    for (id, params) in [
        ("table.export", table_export(json!({ "path": "relative.csv" }))),
        ("table.export", table_export(json!({ "format": "xlsx" }))),
        ("table.export", table_export(json!({ "delimiter": "||" }))),
        ("schema.exportTables", json!({ "schema": schema, "tables": [table], "folder": home, "format": "xlsx" })),
        ("table.import", json!({ "schema": schema, "table": table, "path": out("in.csv"), "delimiter": "||" })),
        ("database.export", json!({ "path": out("d.sql"), "what": "everything" })),
        ("database.import", json!({ "path": out("d.sql") })),
        ("database.import", json!({ "path": out("d.sql"), "into": "elsewhere" })),
        ("database.undoInterrupted", json!({})),
    ] {
        refused(&mut s, id, params, "badParams", None);
    }
    // Names that become file names stay in the folder: an empty one is refused; a table the
    // catalog lacks too, before any fake (the real command looks each one up). How
    // separators, `..`, NUL and an absolute path become one file name in the folder is
    // `cmd::export`'s unit tests' (`export_tables_names_stay_in_the_folder`).
    let folder = out("tables");
    std::fs::create_dir(&folder).unwrap();
    let before = files(&home);
    for (schema, tables) in [(schema.as_str(), vec![""]), ("", vec![table.as_str()])] {
        let params = json!({ "schema": schema, "tables": tables, "folder": folder });
        refused(&mut s, "schema.exportTables", params, "badParams", None);
    }
    assert!(files(&folder).is_empty());
    let escape = home.join("escaped").display().to_string();
    for (schema, table) in [
        (schema.as_str(), "a/../../x"),
        (schema.as_str(), "..\\..\\x"),
        (schema.as_str(), ".."),
        (schema.as_str(), "nul\0here"),
        (escape.as_str(), "t"),
    ] {
        let params = json!({ "schema": schema, "tables": [table], "folder": folder, "format": "csv" });
        refused(&mut s, "schema.exportTables", params.clone(), "badParams", None);
        assert!(files(&folder).is_empty(), "{params}");
        assert_eq!(files(&home), before, "{params}: nothing beside the folder");
    }
    assert!(!std::path::Path::new("/x.csv").exists() && !std::path::Path::new("/x").exists());

    // Not enabled where the real command is not: `table.export` without a table tab or a table.
    refused(&mut s, "table.export", json!({ "path": out("t.csv") }), "disabled", Some(dbee_engine::cmd::table::NO_TABLE_TAB));

    // `query.export`, on a session of its own whose query connection opens the seed copy: a bad
    // `rows`; all rows of a cut result whose statement writes, which is never run again; another
    // transfer running.
    let mut q = connected_to(&t);
    arm(&mut q, json!({ "ms": 50 }));
    let q_home = q.home.home.clone();
    let (q_csv, q2_csv, q3_csv) = (q_home.join("q.csv"), q_home.join("q2.csv"), q_home.join("q3.csv"));
    run(&mut q, "tab.newQuery", json!({ "text": "CREATE TABLE dbee_written (id INTEGER)" }));
    run(&mut q, "query.run", json!({}));
    run(&mut q, "query.setText", json!({ "text": "SELECT 1 AS one" }));
    run(&mut q, "query.run", json!({}));
    refused(&mut q, "query.export", json!({ "path": q_csv, "rows": "every" }), "badParams", None);
    refused(&mut q, "query.export", json!({ "path": "relative.csv" }), "badParams", None);
    let writes =
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10001) INSERT INTO dbee_written SELECT i FROM n RETURNING id";
    run(&mut q, "query.setText", json!({ "text": writes }));
    let r = run(&mut q, "query.run", json!({}));
    assert_eq!(r["results"][0]["complete"], false, "{r}");
    refused(&mut q, "query.export", json!({ "path": q_csv, "rows": "all" }), "disabled", None);
    arm(&mut q, json!({ "ms": 20_000 }));
    let (q_schema, q_table) = a_table(&q);
    let job = started(q.execute("table.export", json!({ "schema": q_schema, "table": q_table, "path": q2_csv })));
    refused(&mut q, "query.export", json!({ "path": q3_csv, "rows": "shown" }), "disabled", Some(EXPORT_RUNNING));
    run(&mut q, "export.cancel", json!({ "job": job.0 }));
    assert_eq!(q.wait(job, T).unwrap_err().code(), "cancelled");

    // A transfer running on the connection: the other transfer commands stay off.
    arm(&mut s, json!({ "ms": 20_000 }));
    let job = started(s.execute("table.export", table_export(json!({}))));
    let file = out("in.csv");
    for (id, params) in [
        ("table.export", table_export(json!({ "path": out("u.csv") }))),
        ("table.import", json!({ "schema": schema, "table": table, "path": file, "sameKey": "stop" })),
        ("database.export", json!({ "path": out("d.sql") })),
        ("database.import", json!({ "path": file, "into": "new" })),
    ] {
        refused(&mut s, id, params, "disabled", Some(EXPORT_RUNNING));
    }
    run(&mut s, "export.cancel", json!({ "job": job.0 }));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "cancelled");

    // A read-only connection: the imports stay off.
    let mut s = common::session();
    let config = dbee_config::ConnectionConfig { read_only: true, ..common::config_for(&t) };
    let id = common::save(&mut s, config, None);
    common::open(&mut s, json!({ "id": id }));
    arm(&mut s, json!({ "ms": 50 }));
    let (schema, table) = a_table(&s);
    let file = s.home.home.join("in.csv");
    let read_only = dbee_engine::cmd::READ_ONLY;
    for (id, params) in [
        ("table.import", json!({ "schema": schema, "table": table, "path": file, "sameKey": "stop" })),
        ("schema.importNewTable", json!({ "schema": schema, "table": "fresh", "path": file })),
        ("database.import", json!({ "path": file, "into": "replace" })),
        ("database.undoInterrupted", json!({ "journal": "x" })),
    ] {
        refused(&mut s, id, params, "disabled", Some(read_only));
    }

    // An isolated run: a path outside its folders is `config`, and no file appears there.
    let seed = t.file().unwrap().parent().unwrap().to_path_buf();
    let mut s = common::session_adjusted(|o| o.allowed_dirs = Some(vec![seed.clone()]));
    let id = common::save(&mut s, common::config_for(&t), None);
    common::open(&mut s, json!({ "id": id }));
    arm(&mut s, json!({ "ms": 50 }));
    let (schema, table) = a_table(&s);
    let outside = s.home.home.clone();
    assert!(!outside.starts_with(&seed), "the home lies outside the run's folders");
    for (id, params) in [
        ("table.export", json!({ "schema": schema, "table": table, "path": outside.join("t.csv") })),
        ("schema.exportTables", json!({ "schema": schema, "tables": [table], "folder": outside })),
        ("import.preview", json!({ "tab": 1, "path": outside.join("in.csv") })),
        ("table.import", json!({ "schema": schema, "table": table, "path": outside.join("in.csv"), "sameKey": "stop" })),
        ("database.export", json!({ "path": outside.join("d.sql") })),
        ("database.import", json!({ "path": outside.join("d.sql"), "into": "new" })),
        ("database.import", json!({ "path": seed.join("dbee-fuzz-none.sql"), "into": "new", "file": outside.join("new.db") })),
        ("database.inspectFile", json!({ "path": outside.join("d.sql") })),
    ] {
        refused(&mut s, id, params, "config", None);
    }
    assert_eq!(s.inspect()["transfers"], json!([]));

    // Postgres, where `database.export` works for real: armed, it runs its fake, but
    // only after every real refusal.
    dbee_testkit::require_testdb!();
    let mut s = connected_to(&common::pg14_target());
    arm(&mut s, json!({ "ms": 50 }));
    let home = s.home.home.clone();
    let there = home.join("there.dump");
    std::fs::write(&there, "x").unwrap();
    refused(&mut s, "database.export", json!({ "path": home.join("d.dump"), "what": "everything" }), "badParams", None);
    refused(&mut s, "database.export", json!({ "path": "relative.dump" }), "badParams", None);
    refused(&mut s, "database.export", json!({ "path": home, "force": true }), "file", None);
    let e = s.execute("database.export", json!({ "path": there })).unwrap_err();
    assert_eq!((e.code(), std::fs::read_to_string(&there).unwrap()), ("needsConfirm", "x".to_owned()), "{e}");
    assert_eq!(s.inspect()["transfers"], json!([]));
    // Past the refusals, the fake: the file comes from it, at once and without a tool.
    let job = started(s.execute("database.export", json!({ "path": home.join("d.dump") })));
    s.wait(job, T).unwrap();
    assert!(home.join("d.dump").exists());
}

/// An armed fake's timings take whole milliseconds up to its limit: a negative or a huge `ms` is
/// refused as `badParams`, not taken silently.
#[cfg(feature = "fakes")]
#[test]
fn a_fake_refuses_an_out_of_range_ms() {
    dbee_testkit::require_testdb!();
    let mut s = sqlite(json!({}));
    for ms in [json!(-1), json!(1_000_000_000_000_u64), json!(1.5)] {
        let e = s.execute("test.fakeTransfer", json!({ "ms": ms })).unwrap_err();
        assert_eq!(e.code(), "badParams", "{ms}: {e}");
    }
}

/// A confirmed disconnect whose transfer has not ended 10 s after it was stopped answers
/// `transferStillStopping`, and the connection stays open and usable.
#[cfg(feature = "fakes")]
#[test]
fn a_transfer_still_stopping_keeps_the_connection() {
    let mut s = sqlite(json!({ "ms": 60000, "stopMs": 14000 }));
    let (schema, table) = a_table(&s);
    let file = s.home.home.join("out.csv");
    let job = started(s.execute("table.export", json!({ "schema": schema, "table": table, "path": file })));
    let e = s.execute("connection.close", json!({})).unwrap_err();
    assert_eq!(e.data()["what"], "closeLoses", "{e}");
    let close = started(s.execute("connection.close", json!({ "confirm": e.data()["confirm"] })));
    let e = s.wait(close, T).unwrap_err();
    assert_eq!(e.code(), "transferStillStopping", "{e}");
    assert_eq!((&e.data()["job"], &e.data()["file"]), (&json!(job), &json!(file)), "{}", e.data());
    assert!(e.to_string().starts_with("An export to out.csv is still stopping, so dbee stayed connected to "), "{e}");
    assert_eq!(s.state().connections.len(), 1);
    run(&mut s, "schema.refresh", json!({}));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "cancelled");
}

/// An accepted OPEN with a transfer running waits for the transfer as a close does: when it has
/// not ended 10 s after it was stopped, the other database is not opened, the connection stays as
/// it was, and the answer says why; when it ends in time, the other database opens.
#[cfg(feature = "fakes")]
#[test]
fn open_database_waits_for_a_transfer_it_stops() {
    let other_file = |s: &TestSession| {
        let other = s.home.home.join("other.sqlite");
        let made = std::process::Command::new("sqlite3").arg(&other).arg("CREATE TABLE t(a);").status();
        if !made.is_ok_and(|st| st.success()) {
            std::fs::write(&other, b"").unwrap();
        }
        other
    };
    let open_file = |s: &TestSession| s.state().connection(Which::Active).unwrap().config.file.clone();

    let mut s = sqlite(json!({ "ms": 60000, "stopMs": 14000 }));
    let (schema, table) = a_table(&s);
    let before = open_file(&s);
    let other = other_file(&s);
    let file = s.home.home.join("out.csv");
    let job = started(s.execute("table.export", json!({ "schema": schema, "table": table, "path": file })));
    let e = s.execute("connection.openDatabase", json!({ "database": other })).unwrap_err();
    assert_eq!(e.data()["what"], "closeLoses", "{e}");
    let open = started(s.execute("connection.openDatabase", json!({ "database": other, "accept": ["transferRunning"] })));
    let e = s.wait(open, T).unwrap_err();
    assert_eq!(e.code(), "transferStillStopping", "{e}");
    assert_eq!((&e.data()["job"], &e.data()["file"]), (&json!(job), &json!(file)), "{}", e.data());
    assert!(e.to_string().starts_with("An export to out.csv is still stopping, so dbee did not open "), "{e}");
    assert_eq!(s.state().connections.len(), 1);
    assert_eq!(open_file(&s), before, "the other database was not opened");
    run(&mut s, "schema.refresh", json!({}));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "cancelled");

    let mut s = sqlite(json!({ "ms": 60000, "stopMs": 50 }));
    let (schema, table) = a_table(&s);
    let other = other_file(&s);
    let file = s.home.home.join("out.csv");
    let job = started(s.execute("table.export", json!({ "schema": schema, "table": table, "path": file })));
    let open = started(s.execute("connection.openDatabase", json!({ "database": other, "accept": ["transferRunning"] })));
    let r = s.wait(open, T).unwrap_or_else(|e| panic!("{e} [{}]", e.code()));
    assert_eq!(r["connection"]["saved"], false, "{r}");
    assert_eq!((s.state().connections.len(), open_file(&s)), (1, Some(other)));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "cancelled");
    assert_eq!(s.inspect()["transfers"], json!([]));
}

/// `previewMs` makes an armed preview read that long, so the page's reading state can be shown.
#[cfg(feature = "fakes")]
#[test]
fn an_armed_preview_reads_for_preview_ms() {
    let mut s = sqlite(json!({ "previewMs": 1500 }));
    let (schema, table) = a_table(&s);
    let tab = run(&mut s, "table.import", json!({ "schema": schema, "table": table, "dialog": true }))["tab"].clone();
    let file = s.home.home.join("prices.csv");
    let began = std::time::Instant::now();
    let job = started(s.execute("import.preview", json!({ "tab": tab, "path": file })));
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert_eq!(s.inspect()["import"]["previewing"], json!(job), "still reading");
    s.wait(job, T).unwrap();
    assert!(began.elapsed() >= std::time::Duration::from_millis(1500), "{:?}", began.elapsed());
    assert_eq!(s.inspect()["import"]["previewing"], Json::Null);
}

/// The fake `inspectFile` on a PostgreSQL connection says what a replace would do in the real
/// `replaces` shape: a whole dump's objects, what of them exists, what refuses it, what it loses
/// and its token; a file of rows' tables; an archive with `tables` picked names them in `picked`
/// and lists only them; the armed case `replaceRefused` refuses with an outside view. On SQLite,
/// and for a file that does not fit, none.
#[cfg(feature = "fakes")]
#[test]
fn fake_inspect_file_says_what_a_replace_would_do() {
    let mut s = sqlite(json!({}));
    let path = |name: &str| std::env::temp_dir().join(name);
    assert_eq!(run(&mut s, "database.inspectFile", json!({ "path": path("shop.sql") })).get("replaces"), None);

    dbee_testkit::require_testdb!();
    let mut s = connected_to(&common::pg14_target());
    arm(&mut s, json!({}));
    let whole = run(&mut s, "database.inspectFile", json!({ "path": path("shop.sql") }));
    let r = &whole["replaces"];
    for key in ["objects", "existed", "refused", "lost", "rowsOf", "triggers", "triggerCount", "gone", "goneCount", "token"] {
        assert!(r.get(key).is_some(), "{key}: {whole}");
    }
    assert_eq!((r["gone"].as_array().map(Vec::len), &r["goneCount"], &r["gone"][0]["kind"]), (Some(2), &json!(2), &json!("comment")), "{whole}");
    assert_eq!((&r["refused"], &r["lost"][0]["owner"], r.get("picked")), (&json!([]), &json!("app_owner"), None), "{whole}");
    assert_eq!(r["token"].as_str().map(str::len), Some(16), "{whole}");

    let picked = run(&mut s, "database.inspectFile", json!({ "path": path("shop.dump"), "tables": [{ "schema": "public", "table": "orders" }] }));
    assert_eq!(picked["replaces"]["picked"], json!([{ "schema": "public", "table": "orders" }]), "{picked}");
    assert_eq!(picked["replaces"]["objects"], json!(["public.orders"]), "{picked}");

    arm(&mut s, json!({ "facts": "replaceRefused" }));
    let refused = run(&mut s, "database.inspectFile", json!({ "path": path("shop.sql") }));
    assert_eq!(refused["replaces"]["refused"][0]["name"], "order_summary", "{refused}");

    arm(&mut s, json!({ "facts": "dataOnly" }));
    let rows = run(&mut s, "database.inspectFile", json!({ "path": path("shop.sql") }));
    assert_eq!((&rows["replaces"]["schema"], rows["replaces"].get("objects")), (&json!("public"), None), "{rows}");

    arm(&mut s, json!({ "facts": "mismatch" }));
    assert_eq!(run(&mut s, "database.inspectFile", json!({ "path": path("shop.sql") })).get("replaces"), None);
}

/// An armed failure of `schema.importNewTable` with `leftTable`: the error names the new table
/// left on the server in `data.leftTable`; without it, no `leftTable`.
#[cfg(feature = "fakes")]
#[test]
fn fake_new_table_left_on_the_server() {
    let mut s = sqlite(json!({}));
    let (schema, _) = a_table(&s);
    let file = s.home.home.join("in.csv");
    std::fs::write(&file, "a\n1\n").unwrap();
    let params = json!({ "schema": schema, "table": "fresh", "path": file });
    arm(&mut s, json!({ "ms": 50, "fail": { "code": "connectionLost", "leftTable": true } }));
    let job = started(s.execute("schema.importNewTable", params.clone()));
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.data()["leftTable"], json!({ "schema": schema, "name": "fresh" }), "{e}");
    arm(&mut s, json!({ "ms": 50, "fail": { "code": "connectionLost" } }));
    let job = started(s.execute("schema.importNewTable", params));
    let e = s.wait(job, T).unwrap_err();
    assert!(e.data().get("leftTable").is_none(), "{e}");
}

/// `fail: {code: "fileChanged"}` refuses `table.import` and `schema.importNewTable` at once, as
/// the real commands refuse a file that is no longer the one previewed, with the file's path.
#[cfg(feature = "fakes")]
#[test]
fn fake_file_changed_since_the_preview() {
    let mut s = sqlite(json!({}));
    let (schema, table) = a_table(&s);
    let file = s.home.home.join("in.csv");
    std::fs::write(&file, "a\n1\n").unwrap();
    arm(&mut s, json!({ "fail": { "code": "fileChanged" } }));
    for (id, params) in [
        ("table.import", json!({ "schema": schema, "table": table, "path": file, "stamp": "previewed" })),
        ("schema.importNewTable", json!({ "schema": schema, "table": "fresh", "path": file, "stamp": "previewed" })),
    ] {
        let e = s.execute(id, params).unwrap_err();
        assert_eq!(e.code(), "fileChanged", "{id}: {e}");
        assert_eq!(e.to_string(), "The file changed since it was previewed. Look at it again.");
        assert_eq!(e.data()["path"], json!(file), "{id}");
    }
}
