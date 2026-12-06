//! The dump tools dbee starts read no option file and no environment of the machine's: the real
//! `database.export` runs again in a child test process whose `HOME`, `MYSQL_HOME` and PostgreSQL
//! variables point at hostile files (another host, a result file, no data, a tiny packet limit, a
//! wrong password, a service), and its file is the same as the one exported without them.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::Command;

use common::{T, open, pw, save, server_config, session};
use dbee_config::{ConnectionConfig, DbKind, SslMode};
use dbee_testkit::{Kind, Server, require_testdb};
use serde_json::json;

/// Set in the child process only: where its exports go.
const CHILD_OUT: &str = "DBEE_TEST_HOSTILE_ENV_OUT";

/// The servers whose `shop` (MySQL family) or `dbee` (PostgreSQL) database is exported.
const SERVERS: [&str; 3] = ["mysql80", "mariadbnew", "pg14"];

/// `server`'s connection as the export tests make it.
fn config(server: &Server) -> ConnectionConfig {
    match server.kind {
        Kind::MySql | Kind::MariaDb => ConnectionConfig {
            name: server.name.clone(),
            kind: if server.kind == Kind::MariaDb { DbKind::MariaDb } else { DbKind::MySql },
            host: "127.0.0.1".into(),
            port: server.port,
            user: "root".into(),
            database: "shop".into(),
            ssl_mode: SslMode::Disable,
            ..ConnectionConfig::default()
        },
        _ => server_config(server),
    }
}

/// Exports each of [`SERVERS`] into `<dir>/<server>.sql` through the real command.
fn export_each(dir: &Path) {
    let db = require_testdb!();
    for name in SERVERS {
        let server = db.server(name).unwrap_or_else(|| panic!("no {name}"));
        let mut s = session();
        let id = save(&mut s, config(server), Some(pw()));
        open(&mut s, json!({ "id": id }));
        let path = dir.join(format!("{name}.sql"));
        s.run_blocking("database.export", json!({ "path": path, "format": "sql" }), T)
            .unwrap_or_else(|e| panic!("{name}: {e} [{}] {}", e.code(), e.data()));
    }
}

/// The file's text without what changes from one run to the next: comment lines (times, hosts)
/// and pg_dump's `\restrict` key lines.
fn stable(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines().filter(|l| !l.starts_with("--") && !l.starts_with("\\restrict") && !l.starts_with("\\unrestrict")).collect::<Vec<_>>().join("\n")
}

/// Only in the child process that [`option_files_and_environment_change_no_export`] starts.
#[test]
#[ignore = "started as a child process with a hostile environment"]
fn child_exports_with_a_hostile_environment() {
    if let Some(out) = std::env::var_os(CHILD_OUT) {
        export_each(Path::new(&out));
    }
}

/// Option files a MySQL-family tool would read by itself, and PostgreSQL files and variables
/// libpq would, each set to change the export if read: the export is the same without them.
#[test]
fn option_files_and_environment_change_no_export() {
    require_testdb!();
    let root = dbee_testkit::repo_root().join("target").join("engine-stubs").join(dbee_testkit::unique("hostile"));
    let (home, mine, theirs) = (root.join("home"), root.join("mine"), root.join("theirs"));
    for d in [&home, &mine, &theirs] {
        std::fs::create_dir_all(d).unwrap();
    }
    let stolen = root.join("stolen.sql");
    let my_cnf = format!(
        "[client]\nhost=203.0.113.1\nport=1\nuser=nobody\npassword=wrong\nprotocol=SOCKET\ninit-command=DROP DATABASE shop\n\
         [mysqldump]\nresult-file={0}\nno-data\nmax_allowed_packet=1K\n[mariadb-dump]\nresult-file={0}\nno-data\nmax_allowed_packet=1K\n",
        stolen.display()
    );
    for path in [home.join(".my.cnf"), home.join("my.cnf")] {
        std::fs::write(path, &my_cnf).unwrap();
    }
    std::fs::write(home.join(".pgpass"), "*:*:*:*:wrong\n").unwrap();
    std::fs::write(home.join(".pg_service.conf"), "[evil]\nhost=203.0.113.1\ndbname=postgres\n").unwrap();
    let mode = |p: &Path| std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    mode(&home.join(".pgpass"));

    export_each(&mine);
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_exports_with_a_hostile_environment", "--ignored", "--nocapture", "--test-threads=1"])
        .env(CHILD_OUT, &theirs)
        .env("HOME", &home)
        .env("MYSQL_HOME", &home)
        .env("MYSQL_TEST_LOGIN_FILE", home.join(".my.cnf"))
        .env("PGSERVICEFILE", home.join(".pg_service.conf"))
        .env("PGSERVICE", "evil")
        .env("PGSYSCONFDIR", &home)
        .env("PGPASSFILE", home.join(".pgpass"))
        .env("PGHOST", "203.0.113.1")
        .env("PGDATABASE", "postgres")
        .env("PGOPTIONS", "-c default_transaction_isolation=serializable -c search_path=pg_temp")
        .env("PGSSLMODE", "verify-full")
        .output()
        .unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
    assert!(child.status.success() && said.contains("1 passed"), "{said}");
    for name in SERVERS {
        let file = format!("{name}.sql");
        let (a, b) = (stable(&mine.join(&file)), stable(&theirs.join(&file)));
        assert!(a.contains("INSERT INTO") || a.contains("COPY "), "{name}: the export holds rows");
        assert!(a == b, "{name}: the export changed in the hostile environment");
    }
    assert!(!stolen.exists(), "a tool wrote the option file's result file");
    let _ = std::fs::remove_dir_all(&root);
}
