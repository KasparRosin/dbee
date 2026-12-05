//! The import page: `table.import` and `schema.importNewTable` with `dialog: true` open an import
//! tab for their target, or bring forward the one already open for it, and answer `{tab}`;
//! `document.inspect`'s `import` shows the active one.
//!
//! The SQLite seed copy runs everywhere; pg14 needs the test servers.

mod common;

use common::{TestSession, connected_to, run};
use dbee_engine::{Json, Session, Which};
use serde_json::json;

/// The first table of the connection's catalog.
fn a_table(s: &Session) -> (String, String) {
    let c = s.state().connection(Which::Active).unwrap();
    let t = c.catalog.schemas.iter().flat_map(|sc| &sc.tables).find(|t| t.kind == dbee_core::RelKind::Table).unwrap();
    (t.table.schema.clone(), t.table.name.clone())
}

fn sqlite() -> TestSession {
    connected_to(&common::engine_targets().into_iter().find(dbee_testkit::TestTarget::is_file).unwrap())
}

fn tab_of(done: &Json) -> u64 {
    done["tab"].as_u64().unwrap_or_else(|| panic!("no tab: {done}"))
}

fn opens_or_focuses(s: &mut Session) {
    let (schema, table) = a_table(s);
    let before = s.state().tabs.len();
    let tab = tab_of(&run(s, "table.import", json!({ "schema": schema, "table": table, "dialog": true })));
    let i = s.inspect();
    assert_eq!(i["active"], json!(tab), "the import tab is the active one");
    assert_eq!(s.state().tabs.len(), before + 1);
    let c = s.state().connection(Which::Active).unwrap().id;
    assert_eq!(
        i["import"],
        json!({ "tab": tab, "connection": c, "into": { "schema": schema, "table": table }, "draft": null, "previewing": null, "running": null, "seq": 0 })
    );
    assert_eq!(i["tabs"].as_array().unwrap().last().unwrap()["kind"], "import");

    // Opening it again from the table's page brings the same tab forward.
    run(s, "table.open", json!({ "schema": schema, "table": table }));
    let page = s.state().active.unwrap();
    assert_eq!(s.inspect()["import"], Json::Null, "a table tab is active");
    assert_eq!(tab_of(&run(s, "table.import", json!({ "tab": page.0, "dialog": true }))), tab, "the one open is focused");
    run(s, "tab.activate", json!({ "tab": page.0 }));
    assert_eq!(tab_of(&run(s, "table.import", json!({ "dialog": true }))), tab, "the active table tab's table");
    assert_eq!(s.state().tabs.len(), before + 2, "the table's page and one import tab");
    assert_eq!(s.inspect()["active"], json!(tab));
}

#[test]
fn table_import_dialog_opens_or_focuses_the_tab() {
    let mut s = sqlite();
    opens_or_focuses(&mut s);
    dbee_testkit::require_testdb!();
    let mut s = connected_to(&common::pg14_target());
    opens_or_focuses(&mut s);
}

#[test]
fn new_table_dialog_opens_an_import_tab_for_the_schema() {
    let mut s = sqlite();
    let (schema, table) = a_table(&s);
    let tab = tab_of(&run(&mut s, "schema.importNewTable", json!({ "schema": schema, "dialog": true })));
    let i = s.inspect();
    assert_eq!(i["import"]["into"], json!({ "schema": schema, "newTable": true }));
    assert_eq!(i["tabs"].as_array().unwrap().last().unwrap()["title"], "New table");
    // One per schema, apart from a table's: without `schema` it is the catalog's first one.
    assert_eq!(tab_of(&run(&mut s, "schema.importNewTable", json!({ "dialog": true }))), tab);
    let into_table = tab_of(&run(&mut s, "table.import", json!({ "schema": schema, "table": table, "dialog": true })));
    assert_ne!(into_table, tab);
    assert_eq!(tab_of(&run(&mut s, "schema.importNewTable", json!({ "tab": into_table, "dialog": true }))), tab, "the tab's schema");
    // Closing the connection closes it.
    run(&mut s, "connection.close", json!({}));
    assert_eq!(s.inspect()["tabs"], json!([]));
}
