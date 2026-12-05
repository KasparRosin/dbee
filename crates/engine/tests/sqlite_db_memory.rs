//! SQLite's database export holds memory flat on the seed's million-row table: a test binary
//! of its own, so that no other test shares the process's peak.
#![cfg(target_os = "linux")]

use std::sync::Arc;

use dbee_config::{ConnectionConfig, DbKind};
use dbee_driver::transfer::Progress;
use dbee_driver::{Connection, Purpose, Target};
use dbee_transfer::sqlite_db::export;

/// The process's peak resident memory so far, in bytes.
fn peak() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kb = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).unwrap().trim().trim_end_matches("kB").trim().parse::<u64>().unwrap();
    kb * 1024
}

#[test]
fn memory_stays_flat_on_the_million_row_table() {
    let dir = dbee_testkit::repo_root().join("target").join("sqlite-db");
    let seed = dbee_testkit::sqlite_seeded(&dir);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (before, dumped, after) = rt.block_on(async {
        let c = ConnectionConfig { name: "dump".into(), kind: DbKind::Sqlite, file: Some(seed.clone()), ..ConnectionConfig::default() };
        let t = Target { config: &c, password: None, tunnel: None, purpose: Purpose::Transfer, create_file: false, allowed_dirs: None };
        let drivers = dbee_drivers::all();
        let conn: Arc<dyn Connection> = drivers.for_kind(DbKind::Sqlite).unwrap().connect(t).await.unwrap();
        // The million rows only: one 20 MB cell costs a few copies of itself while it is written,
        // whatever the rows around it.
        conn.run("DROP TABLE big_cell", dbee_driver::QUERY_LIMITS).await.unwrap();
        let before = peak();
        let (_, result) = export(&conn, std::io::sink(), Arc::new(Progress::default()), Arc::new(|| false)).await;
        (before, result.unwrap(), peak())
    });
    let _ = std::fs::remove_file(&seed);
    assert!(dumped.rows >= 1_000_000 && dumped.bytes > 50 << 20, "{dumped:?}");
    let grew = after.saturating_sub(before);
    assert!(grew < 64 << 20, "the peak grew by {} MiB for a {} MiB file", grew >> 20, dumped.bytes >> 20);
}
