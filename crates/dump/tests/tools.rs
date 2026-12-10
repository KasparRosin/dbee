//! Tool discovery: the version lines, the family rule, `pg_wrapper`, the search order,
//! the caps on probing and the version rules. The stubs are shell scripts in a folder of the
//! test's own under `target/`, so these tests run on Unix only.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dbee_dump::tools::{ArchiveFormat, Found, Misfit, Need, Os, PROBE_LIMIT, ToolEnv, ToolFamily, Version, choose, parse_version_line, search};

// ---- helpers -----------------------------------------------------------------------------------

/// A fresh folder under `target/dump-tools/`, removed first if an earlier run left it.
fn scratch(name: &str) -> PathBuf {
    let dir = dbee_testkit::repo_root().join("target").join("dump-tools").join(dbee_testkit::unique(name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A stub at `dir/name` that appends its own path to `log` (when given) and prints `line`.
fn stub(dir: &Path, name: &str, line: &str, log: Option<&Path>) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    let mut text = String::from("#!/bin/sh\n");
    if let Some(log) = log {
        text.push_str(&format!("echo \"$0\" >> '{}'\n", log.display()));
    }
    text.push_str(&format!("echo '{line}'\n"));
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A Postgres set: `pg_dump` and `pg_restore` of `version` in `dir`.
fn pg_set(dir: &Path, version: &str, log: Option<&Path>) {
    stub(dir, "pg_dump", &format!("pg_dump (PostgreSQL) {version}"), log);
    stub(dir, "pg_restore", &format!("pg_restore (PostgreSQL) {version}"), log);
}

/// An environment that reads nothing of this machine: Linux, the OS folders under `root`.
fn env(root: &Path) -> ToolEnv {
    ToolEnv::new(Os::Linux, root.to_path_buf())
}

fn log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log).unwrap_or_default().lines().map(str::to_owned).collect()
}

fn v(major: u32, minor: u32) -> Version {
    Version { major, minor, patch: 0 }
}

/// The folder of the chosen tool for `need`, among `found`.
fn chosen_folder(found: &[Found], need: &Need) -> Option<PathBuf> {
    choose(found, need).chosen.map(|i| found[i].folder.clone())
}

// ---- version lines -----------------------------------------------------------------------------

#[test]
fn version_lines_parse() {
    use ToolFamily::*;
    let cases: &[(&str, ToolFamily, (u32, u32, u32), &str)] = &[
        // The development image's tools.
        ("pg_dump (PostgreSQL) 18.7 (Ubuntu 18.7-1.pgdg26.04+5)", Postgres, (18, 7, 0), "18.7"),
        ("pg_dump (PostgreSQL) 14.25 (Ubuntu 14.25-1.pgdg26.04+1)", Postgres, (14, 25, 0), "14.25"),
        ("pg_restore (PostgreSQL) 18.7 (Ubuntu 18.7-1.pgdg26.04+5)", Postgres, (18, 7, 0), "18.7"),
        ("mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)", Mysql, (26, 10, 0), "26.10.0"),
        ("mariadb-dump from 13.0.2-MariaDB, client 10.20 for debian-linux-gnu (x86_64)", Mariadb, (13, 0, 2), "13.0.2"),
        // The test servers' own tools.
        ("pg_dump (PostgreSQL) 14.25", Postgres, (14, 25, 0), "14.25"),
        ("mysqldump  Ver 10.13 Distrib 5.7.44, for Linux (x86_64)", Mysql, (5, 7, 44), "5.7.44"),
        ("mysqldump  Ver 8.0.46 for Linux on x86_64 (MySQL Community Server - GPL)", Mysql, (8, 0, 46), "8.0.46"),
        ("mysqldump  Ver 10.19 Distrib 10.11.19-MariaDB, for debian-linux-gnu (x86_64)", Mariadb, (10, 11, 19), "10.11.19"),
        ("mariadb-dump  Ver 10.19 Distrib 10.11.19-MariaDB, for debian-linux-gnu (x86_64)", Mariadb, (10, 11, 19), "10.11.19"),
        // Development and Windows forms.
        ("pg_dump (PostgreSQL) 19devel", Postgres, (19, 0, 0), "19devel"),
        ("pg_dump (PostgreSQL) 18beta2", Postgres, (18, 0, 0), "18beta2"),
        ("pg_dump.exe (PostgreSQL) 17.2\r", Postgres, (17, 2, 0), "17.2"),
    ];
    for (line, family, (major, minor, patch), text) in cases {
        let r = parse_version_line(line).unwrap_or_else(|| panic!("{line:?} did not parse"));
        assert_eq!(r.family, *family, "{line}");
        assert_eq!(r.version, Version { major: *major, minor: *minor, patch: *patch }, "{line}");
        assert_eq!(r.text, *text, "{line}");
    }
    // Hostile or foreign lines are no version, never a panic.
    let long = format!("pg_dump (PostgreSQL) {}", "9".repeat(400));
    for line in [
        "",
        "pg_dump",
        "pg_dump (PostgreSQL)",
        "pg_dump (PostgreSQL) x.1",
        "mysqldump  Ver",
        "mysqldump  Ver Distrib",
        "mariadb-dump from -MariaDB,",
        "sh: 1: pg_dump: not found",
        "pg_dump (PostgreSQL) 99999999999999999999.1",
        long.as_str(),
        "\u{0}\u{ffff} Ver \u{0}",
    ] {
        assert_eq!(parse_version_line(line), None, "{line:?}");
    }
}

// ---- the family rule ---------------------------------------------------------------------------

#[test]
fn family_rule_refuses_mariadb_mysqldump_for_mysql() {
    let root = scratch("family");
    let bin = root.join("bin");
    stub(&bin, "mysqldump", "mysqldump  Ver 10.19 Distrib 10.11.19-MariaDB, for debian-linux-gnu (x86_64)", None);
    let mut e = env(&root);
    e.path = vec![bin.clone()];

    let found = search(&e, ToolFamily::Mysql).found;
    assert_eq!(found.len(), 1, "{found:?}");
    let verdict = choose(&found, &Need::Export { family: ToolFamily::Mysql, server: v(8, 0) });
    assert_eq!(verdict.chosen, None);
    let wrong = Misfit::WrongFamily { is: ToolFamily::Mariadb, needed: ToolFamily::Mysql };
    assert_eq!(verdict.misfits[0], Some(wrong.clone()));
    assert_eq!(wrong.why(), "MariaDB's tool, not MySQL's");

    // The same tool fits a MariaDB server of its version or older.
    let found = search(&e, ToolFamily::Mariadb).found;
    let verdict = choose(&found, &Need::Export { family: ToolFamily::Mariadb, server: v(10, 11) });
    assert_eq!(verdict.chosen, Some(0));
    // And not a newer MariaDB.
    let verdict = choose(&found, &Need::Export { family: ToolFamily::Mariadb, server: v(13, 0) });
    assert_eq!(verdict.chosen, None);
    assert_eq!(verdict.misfits[0], Some(Misfit::OlderThan("13.0".into())));
}

// ---- pg_wrapper --------------------------------------------------------------------------------

#[test]
fn pg_wrapper_is_skipped() {
    let root = scratch("wrapper");
    let log = root.join("probes.log");
    // Debian's layout: /usr/bin/pg_dump -> ../share/postgresql-common/pg_wrapper, which would
    // answer with the newest installed version.
    let common = root.join("usr/share/postgresql-common");
    stub(&common, "pg_wrapper", "pg_dump (PostgreSQL) 18.7", Some(&log));
    let usr_bin = root.join("usr/bin");
    std::fs::create_dir_all(&usr_bin).unwrap();
    std::os::unix::fs::symlink("../share/postgresql-common/pg_wrapper", usr_bin.join("pg_dump")).unwrap();
    std::os::unix::fs::symlink("../share/postgresql-common/pg_wrapper", usr_bin.join("pg_restore")).unwrap();
    // The real set, in the OS folder.
    pg_set(&root.join("usr/lib/postgresql/14/bin"), "14.25", Some(&log));
    let mut e = env(&root);
    e.path = vec![usr_bin];
    // A stub starts slowly on a loaded machine; this test is about which file runs.
    e.probe_limit = std::time::Duration::from_secs(60);

    let found = search(&e, ToolFamily::Postgres).found;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].folder, root.join("usr/lib/postgresql/14/bin"));
    assert_eq!(found[0].reported.as_ref().map(|r| r.version), Some(Version { major: 14, minor: 25, patch: 0 }));
    // The wrapper was never started.
    assert!(log_lines(&log).iter().all(|l| !l.contains("pg_wrapper") && !l.contains("usr/bin")), "{:?}", log_lines(&log));
}

// ---- the Postgres export rule ------------------------------------------------------------------

#[test]
fn pg_export_picks_the_servers_major_else_the_lowest_above() {
    let root = scratch("pgexport");
    for (major, version) in [("14", "14.25"), ("16", "16.9"), ("18", "18.7")] {
        pg_set(&root.join(format!("usr/lib/postgresql/{major}/bin")), version, None);
    }
    let found = search(&env(&root), ToolFamily::Postgres).found;
    assert_eq!(found.len(), 3, "{found:?}");
    let folder = |major: &str| Some(root.join(format!("usr/lib/postgresql/{major}/bin")));
    let export = |major: u32, minor: u32| Need::Export { family: ToolFamily::Postgres, server: v(major, minor) };

    // pg14 gets 14 and pgnew 18: the server's own major, never the newest.
    assert_eq!(chosen_folder(&found, &export(14, 25)), folder("14"));
    assert_eq!(chosen_folder(&found, &export(18, 7)), folder("18"));
    // No 15 installed: the lowest above, 16, not 18.
    assert_eq!(chosen_folder(&found, &export(15, 3)), folder("16"));
    // Nothing reaches 19: none fits, and every set says why.
    let verdict = choose(&found, &export(19, 0));
    assert_eq!(verdict.chosen, None);
    assert!(verdict.misfits.iter().all(|m| *m == Some(Misfit::OlderThan("19".into()))), "{:?}", verdict.misfits);
    assert_eq!(Misfit::OlderThan("19".into()).why(), "older than 19");
    assert_eq!(export(14, 25).tool(), "pg_dump");
    assert_eq!(export(14, 25).at_least(), "14");
    // A tool of another family never fits a Postgres export.
    let mut other = found[0].clone();
    other.reported = parse_version_line("mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)");
    assert_eq!(choose(&[other], &export(14, 25)).misfits[0], Some(Misfit::WrongFamily { is: ToolFamily::Mysql, needed: ToolFamily::Postgres }));
}

/// Of two sets of the chosen major, the newer minor: a 14.3 found first never wins over a 14.25.
#[test]
fn pg_export_takes_the_newest_minor_of_its_major() {
    let root = scratch("pgminor");
    pg_set(&root.join("usr/lib/postgresql/14/bin"), "14.3", None);
    pg_set(&root.join("usr/pgsql-14/bin"), "14.25", None);
    pg_set(&root.join("usr/pgsql-16/bin"), "16.9", None);
    let found = search(&env(&root), ToolFamily::Postgres).found;
    assert_eq!(found.len(), 3, "{found:?}");
    assert_eq!(found[0].folder, root.join("usr/lib/postgresql/14/bin"), "the 14.3 is found first");
    let export = Need::Export { family: ToolFamily::Postgres, server: v(14, 1) };
    assert_eq!(chosen_folder(&found, &export), Some(root.join("usr/pgsql-14/bin")));
    // Equal versions: the first found.
    let twice = [found[1].clone(), found[1].clone()];
    assert_eq!(choose(&twice, &export).chosen, Some(0));
}

#[test]
fn pg_sets_need_pg_dump_and_pg_restore_not_psql() {
    let root = scratch("pgset");
    // pg_dump and psql, no pg_restore: no set.
    let half = root.join("usr/lib/postgresql/16/bin");
    stub(&half, "pg_dump", "pg_dump (PostgreSQL) 16.9", None);
    stub(&half, "psql", "psql (PostgreSQL) 16.9", None);
    // pg_dump and pg_restore, no psql: a set.
    pg_set(&root.join("usr/lib/postgresql/17/bin"), "17.6", None);
    // pg_restore alone: no set.
    stub(&root.join("usr/lib/postgresql/18/bin"), "pg_restore", "pg_restore (PostgreSQL) 18.7", None);

    let found = search(&env(&root), ToolFamily::Postgres).found;
    let folders: Vec<_> = found.iter().map(|f| f.folder.clone()).collect();
    assert_eq!(folders, vec![root.join("usr/lib/postgresql/17/bin")]);
    assert_eq!(found[0].tool, "pg_dump");
    assert_eq!(found[0].path_of("pg_restore"), root.join("usr/lib/postgresql/17/bin/pg_restore"));
}

// ---- the Postgres import rule ------------------------------------------------------------------

#[test]
fn pg_import_needs_a_pg_restore_that_reads_the_archive_format() {
    let root = scratch("pgimport");
    // A set with the psql beside it that runs the script pg_restore writes.
    let set = |major: &str, version: &str| {
        let dir = root.join(format!("usr/lib/postgresql/{major}/bin"));
        pg_set(&dir, version, None);
        client(&dir, "psql", &format!("psql (PostgreSQL) {version}"), PSQL_HELP, None);
    };
    set("14", "14.25");
    set("16", "16.9");
    let only_14_and_16 = search(&env(&root), ToolFamily::Postgres).found;
    set("18", "18.7");
    let found = search(&env(&root), ToolFamily::Postgres).found;
    let import = |minor: u8| Need::PgImport { archive: ArchiveFormat { major: 1, minor } };
    let folder = |major: &str| Some(root.join(format!("usr/lib/postgresql/{major}/bin")));

    // Format 1.16 (pg_dump 17 and newer): pg_restore 14 and 16 cannot read it, 18 can.
    assert_eq!(chosen_folder(&found, &import(16)), folder("18"));
    let verdict = choose(&only_14_and_16, &import(16));
    assert_eq!(verdict.chosen, None);
    assert_eq!(verdict.misfits[0], Some(Misfit::CannotReadArchive(ArchiveFormat { major: 1, minor: 16 })));
    assert_eq!(verdict.misfits[0].as_ref().unwrap().why(), "cannot read archive format 1.16");
    assert_eq!(import(16).tool(), "pg_restore");
    assert_eq!(import(16).at_least(), "17");
    // Format 1.14 (pg_dump 12 to 15): the newest that reads it, as pg_restore never connects.
    assert_eq!(chosen_folder(&found, &import(14)), folder("18"));
    assert_eq!(chosen_folder(&only_14_and_16, &import(14)), folder("16"));
    // Format 1.15 (pg_dump 16): 14 cannot.
    assert_eq!(choose(&only_14_and_16, &import(15)).misfits[0], Some(Misfit::CannotReadArchive(ArchiveFormat { major: 1, minor: 15 })));
    // A format newer than any dbee knows: the known tools cannot; a tool newer than dbee knows may.
    assert_eq!(choose(&found, &import(17)).chosen, None);
    let mut future = found[0].clone();
    future.reported = parse_version_line("pg_restore (PostgreSQL) 19.1");
    assert_eq!(choose(&[future], &import(17)).chosen, Some(0));
    // A set without a psql, or with one that cannot turn off its own commands, does not fit.
    let bare = scratch("pgimport-bare");
    let bin = bare.join("usr/lib/postgresql/18/bin");
    pg_set(&bin, "18.7", None);
    assert_eq!(choose(&search(&env(&bare), ToolFamily::Postgres).found, &import(16)).misfits, vec![Some(Misfit::NoClient("psql".into()))]);
    client(&bin, "psql", PSQL, PSQL_HELP_OLD, None);
    let too_old = Misfit::ClientTooOld { tool: "psql".into(), family: ToolFamily::Postgres };
    assert_eq!(choose(&search(&env(&bare), ToolFamily::Postgres).found, &import(16)).misfits, vec![Some(too_old)]);
}

// ---- the search order --------------------------------------------------------------------------

#[test]
fn dbee_tools_path_comes_before_path() {
    let root = scratch("order");
    let tools = root.join("tools");
    let on_path = root.join("on-path");
    let os = root.join("usr/lib/postgresql/18/bin");
    let picked = root.join("picked");
    for dir in [&tools, &on_path, &os, &picked] {
        pg_set(dir, "18.7", None);
    }
    let mut e = env(&root);
    e.tools_path = vec![tools.clone()];
    e.path = vec![on_path.clone()];
    let folders = |e: &ToolEnv| search(e, ToolFamily::Postgres).found.iter().map(|f| f.folder.clone()).collect::<Vec<_>>();

    // DBEE_TOOLS_PATH, then PATH, then the OS folders; the first of equal versions is chosen.
    assert_eq!(folders(&e), vec![tools.clone(), on_path.clone(), os.clone()]);
    let found = search(&e, ToolFamily::Postgres).found;
    assert_eq!(chosen_folder(&found, &Need::Export { family: ToolFamily::Postgres, server: v(18, 7) }), Some(tools.clone()));

    // The user's pick comes first of all, and is marked as the pick.
    e.picks = vec![(ToolFamily::Postgres, picked.join("pg_dump"))];
    assert_eq!(folders(&e), vec![picked.clone(), tools.clone(), on_path.clone(), os.clone()]);
    let found = search(&e, ToolFamily::Postgres).found;
    assert!(found[0].picked && found[1..].iter().all(|f| !f.picked));
    // Another family's pick is not this family's.
    e.picks = vec![(ToolFamily::Mysql, picked.join("pg_dump"))];
    assert_eq!(folders(&e), vec![tools.clone(), on_path.clone(), os.clone()]);

    // A folder named twice is searched once.
    e.picks = vec![];
    e.path = vec![tools.clone(), on_path.clone(), os.clone()];
    assert_eq!(folders(&e), vec![tools, on_path, os]);
}

/// An isolated run searches only `DBEE_TOOLS_PATH` and the pick: nothing on `PATH` or in the
/// OS folders is started, not even for its version. `found_major` keeps exactly one major.
#[test]
fn isolated_search_reads_only_the_listed_folders() {
    let root = scratch("listed");
    let log = root.join("ran.log");
    let listed = root.join("listed");
    pg_set(&listed, "14.20", Some(&log));
    pg_set(&listed.join("18"), "18.1", Some(&log));
    let mut e = ToolEnv::listed_only(vec![listed.clone(), listed.join("18")], Vec::new(), &[]);
    e.path = Vec::new();
    let found = search(&e, ToolFamily::Postgres);
    assert_eq!(found.found.iter().map(|f| f.folder.clone()).collect::<Vec<_>>(), [listed.clone(), listed.join("18")]);
    assert!(log_lines(&log).iter().all(|l| l.starts_with(listed.to_str().unwrap())), "{:?}", log_lines(&log));
    // Nothing of this machine's PATH or OS folders: on the dev image /usr/lib/postgresql holds sets.
    assert_eq!(found.found.len(), 2);
    assert_eq!(dbee_dump::tools::found_major(&found, ToolFamily::Postgres, 18).map(|f| f.folder), Some(listed.join("18")));
    assert_eq!(dbee_dump::tools::found_major(&found, ToolFamily::Postgres, 14).map(|f| f.folder), Some(listed.clone()));
    assert_eq!(dbee_dump::tools::found_major(&found, ToolFamily::Postgres, 16), None);
    assert_eq!(dbee_dump::tools::found_major(&found, ToolFamily::Mysql, 14), None);
}

/// An isolated run starts no program outside its folders, also not through a link in a listed
/// folder or through the saved pick: candidates are checked by their real files.
#[test]
fn isolated_search_checks_canonical_paths_and_the_pick() {
    let root = scratch("confined");
    let log = root.join("ran.log");
    let outside = root.join("outside");
    pg_set(&outside, "18.1", Some(&log));
    let listed = root.join("listed");
    std::fs::create_dir_all(&listed).unwrap();
    for tool in ["pg_dump", "pg_restore"] {
        std::os::unix::fs::symlink(outside.join(tool), listed.join(tool)).unwrap();
    }
    let allowed = root.join("home");
    std::fs::create_dir_all(&allowed).unwrap();
    let inside = allowed.join("bin");
    pg_set(&inside, "18.2", Some(&log));
    let picks = vec![(ToolFamily::Postgres, outside.join("pg_dump"))];
    let mut e = ToolEnv::listed_only(vec![listed.clone(), inside.clone()], picks, std::slice::from_ref(&allowed));
    e.path = Vec::new();
    let found = search(&e, ToolFamily::Postgres);
    assert_eq!(found.found.iter().map(|f| f.folder.clone()).collect::<Vec<_>>(), std::slice::from_ref(&inside), "{:?}", found.found);
    assert!(log_lines(&log).iter().all(|l| !l.contains("outside")), "ran outside the run's folders: {:?}", log_lines(&log));
}

#[test]
fn relative_folders_are_never_searched() {
    let root = scratch("relative");
    let bin = root.join("bin");
    pg_set(&bin, "18.7", None);
    // The same folder, named relative to the test's working directory: a PATH entry such as `.`
    // or `bin` follows whatever folder dbee runs in, so it is never searched. Nor is a relative
    // pick.
    let cwd = std::env::current_dir().unwrap();
    let up = cwd.components().count();
    let relative = PathBuf::from("../".repeat(up)).join(bin.strip_prefix("/").unwrap());
    assert!(relative.is_relative() && relative.join("pg_dump").exists());
    let mut e = env(&root);
    e.path = vec![relative.clone(), PathBuf::from(""), PathBuf::from(".")];
    e.tools_path = vec![relative.clone()];
    e.picks = vec![(ToolFamily::Postgres, relative.join("pg_dump"))];
    assert!(search(&e, ToolFamily::Postgres).found.is_empty());
    // The same folder named absolutely is found.
    e.path = vec![bin];
    assert_eq!(search(&e, ToolFamily::Postgres).found.len(), 1);
}

#[test]
fn at_most_32_candidates_and_a_5s_limit() {
    assert_eq!(PROBE_LIMIT, Duration::from_secs(5));

    // 40 candidates on PATH: 32 are started, the rest never.
    let root = scratch("cap");
    let log = root.join("probes.log");
    let mut e = env(&root);
    for i in 0..40 {
        let dir = root.join(format!("d{i:02}"));
        stub(&dir, "mysqldump", "mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)", Some(&log));
        e.path.push(dir);
    }
    let s = search(&e, ToolFamily::Mysql);
    assert_eq!(log_lines(&log).len(), 32);
    assert_eq!(s.found.len(), 32);
    assert_eq!(s.found.last().map(|f| f.folder.clone()), Some(root.join("d31")));

    // A candidate that never answers is given up after 5 s; the next one is still read.
    let root = scratch("slow");
    let slow = root.join("slow");
    std::fs::create_dir_all(&slow).unwrap();
    let path = slow.join("mysqldump");
    std::fs::write(&path, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let good = root.join("good");
    stub(&good, "mysqldump", "mysqldump  Ver 8.0.46 for Linux on x86_64 (MySQL Community Server - GPL)", None);
    let mut e = env(&root);
    e.path = vec![slow.clone(), good.clone()];
    let start = Instant::now();
    let found = search(&e, ToolFamily::Mysql).found;
    let took = start.elapsed();
    assert!(took >= Duration::from_secs(5) && took < Duration::from_secs(15), "{took:?}");
    assert_eq!(found.len(), 2);
    assert_eq!((found[0].reported.as_ref(), found[0].no_answer), (None, true));
    assert_eq!(found[1].reported.as_ref().map(|r| r.text.as_str()), Some("8.0.46"));
    assert_eq!(choose(&found, &Need::Export { family: ToolFamily::Mysql, server: v(8, 0) }).misfits[0], Some(Misfit::NoAnswer));

    // A first line longer than 256 bytes is no version.
    let root = scratch("long");
    let bin = root.join("bin");
    stub(&bin, "mysqldump", &format!("mysqldump  Ver 8.0.46 {}", "x".repeat(300)), None);
    let mut e = env(&root);
    e.path = vec![bin];
    let found = search(&e, ToolFamily::Mysql).found;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].reported, None);
}

// ---- the other operating systems' folders (from their documentation; untested on them) ---------

#[test]
fn other_systems_folders_are_searched_by_the_table() {
    // macOS: Homebrew's versioned formulae.
    let root = scratch("macos");
    pg_set(&root.join("opt/homebrew/opt/postgresql@16/bin"), "16.9", None);
    stub(&root.join("opt/homebrew/opt/mysql-client@8.4/bin"), "mysqldump", "mysqldump  Ver 8.4.6 for macos15 on arm64 (Homebrew)", None);
    let e = ToolEnv::new(Os::Macos, root.clone());
    assert_eq!(search(&e, ToolFamily::Postgres).found.len(), 1);
    assert_eq!(search(&e, ToolFamily::Mysql).found.len(), 1);
    // The Linux folders are not macOS's.
    let root = scratch("notmac");
    pg_set(&root.join("usr/lib/postgresql/16/bin"), "16.9", None);
    assert!(search(&ToolEnv::new(Os::Macos, root), ToolFamily::Postgres).found.is_empty());

    // Windows: under %ProgramFiles%, with `.exe` names.
    let root = scratch("windows");
    let program_files = root.join("Program Files");
    let bin = program_files.join("PostgreSQL/17/bin");
    stub(&bin, "pg_dump.exe", "pg_dump.exe (PostgreSQL) 17.2", None);
    stub(&bin, "pg_restore.exe", "pg_restore.exe (PostgreSQL) 17.2", None);
    stub(&program_files.join("MariaDB 11.4/bin"), "mariadb-dump.exe", "mariadb-dump  Ver 10.19 Distrib 11.4.5-MariaDB, for Win64 (AMD64)", None);
    let mut e = ToolEnv::new(Os::Windows, root.clone());
    e.program_files = Some(program_files);
    let pg = search(&e, ToolFamily::Postgres).found;
    assert_eq!(pg.len(), 1);
    assert_eq!(pg[0].path_of("pg_restore"), bin.join("pg_restore.exe"));
    assert_eq!(search(&e, ToolFamily::Mariadb).found.len(), 1);

    // FreeBSD: packages in /usr/local/bin.
    let root = scratch("freebsd");
    pg_set(&root.join("usr/local/bin"), "17.6", None);
    assert_eq!(search(&ToolEnv::new(Os::Freebsd, root), ToolFamily::Postgres).found.len(), 1);
}

#[test]
fn flatpak_skips_discovery() {
    let root = scratch("flatpak");
    pg_set(&root.join("usr/lib/postgresql/18/bin"), "18.7", None);
    let mut e = env(&root);
    e.flatpak = true;
    let s = search(&e, ToolFamily::Postgres);
    assert!(s.sandboxed);
    assert!(s.found.is_empty());
}

// ---- this machine's tools ----------------------------------------------------------------------

/// The real tools of the development image and CI: found from this process's own `PATH` and
/// the OS folders, with Debian's `pg_wrapper` on `PATH` passed over.
#[test]
fn real_tools_in_the_dev_image_are_found() {
    // The dev image's and CI's tools where their packages put them (docs/testing.md §3), asked for
    // by path: this test checks that discovery finds them, so it cannot be what finds them first.
    for (path, what) in [
        ("/usr/lib/postgresql/14/bin/pg_dump", "pg_dump 14"),
        ("/usr/lib/postgresql/18/bin/pg_dump", "pg_dump 18"),
        ("/usr/local/mysql/bin/mysqldump", "mysqldump 26.10"),
        ("/usr/bin/mariadb-dump", "mariadb-dump 13.0"),
    ] {
        dbee_testkit::require_tool!(Some(path).filter(|p| Path::new(p).is_file()), format!("{what} ({path})"));
    }
    let e = ToolEnv::of_this_machine(Vec::new(), Vec::new());
    assert_eq!(e.os, Os::Linux);

    let pg = search(&e, ToolFamily::Postgres).found;
    assert!(pg.iter().all(|f| f.folder != Path::new("/usr/bin")), "pg_wrapper was taken: {pg:?}");
    let export = |major: u32| Need::Export { family: ToolFamily::Postgres, server: v(major, 0) };
    assert_eq!(chosen_folder(&pg, &export(14)), Some(PathBuf::from("/usr/lib/postgresql/14/bin")));
    assert_eq!(chosen_folder(&pg, &export(18)), Some(PathBuf::from("/usr/lib/postgresql/18/bin")));

    let my = search(&e, ToolFamily::Mysql).found;
    let i = choose(&my, &Need::Export { family: ToolFamily::Mysql, server: v(26, 10) }).chosen.unwrap();
    assert_eq!(my[i].path_of("mysqldump"), Path::new("/usr/local/mysql/bin/mysqldump"));
    assert_eq!(my[i].reported.as_ref().map(|r| r.text.as_str()), Some("26.10.0"));

    let ma = search(&e, ToolFamily::Mariadb).found;
    let i = choose(&ma, &Need::Export { family: ToolFamily::Mariadb, server: v(13, 0) }).chosen.unwrap();
    assert_eq!(ma[i].path_of("mariadb-dump"), Path::new("/usr/bin/mariadb-dump"));
    assert_eq!(ma[i].reported.as_ref().map(|r| r.text.as_str()), Some("13.0.2"));
}

/// A MySQL-family export needs a tool with the client-command fix: `mysqldump` 8.0.37 in 8.0,
/// any 8.4 or newer, never 5.7 or 8.1 to 8.3; `mariadb-dump` 10.5.25, 10.6.18, 10.11.8, 11.0.6,
/// 11.1.5, 11.2.4, 11.4.2, any 11.5 or newer. A misfit says the version needed.
#[test]
fn mysql_family_export_needs_the_client_command_fix() {
    let line = |family: ToolFamily, version: &str| match family {
        ToolFamily::Mysql => format!("mysqldump  Ver {version} for Linux on x86_64 (MySQL Community Server - GPL)"),
        _ => format!("mariadb-dump from {version}-MariaDB, client 10.20 for debian-linux-gnu (x86_64)"),
    };
    let root = scratch("client-fix");
    std::fs::create_dir_all(root.join("usr/bin")).unwrap();
    stub(&root.join("usr/bin"), "mysqldump", "mysqldump  Ver 8.0.36 for Linux on x86_64 (MySQL Community Server - GPL)", None);
    let base = search(&env(&root), ToolFamily::Mysql).found.into_iter().next().unwrap();
    let verdict = |family: ToolFamily, tool: &str, server: Version| {
        let mut one = base.clone();
        one.reported = parse_version_line(&line(family, tool));
        assert!(one.reported.is_some(), "{tool}");
        choose(&[one], &Need::Export { family, server }).misfits[0].clone()
    };
    use ToolFamily::*;
    let older = |v: &str| Some(Misfit::OlderThan(v.into()));
    for (family, tool, server, misfit) in [
        (Mysql, "8.0.36", v(8, 0), older("8.0.37")),
        (Mysql, "8.0.37", v(8, 0), None),
        (Mysql, "5.7.44", v(5, 7), older("8.0.37")),
        (Mysql, "8.3.0", v(8, 0), older("8.4")),
        (Mysql, "8.4.0", v(8, 4), None),
        (Mysql, "9.1.0", v(8, 0), None),
        (Mysql, "26.10.0", v(5, 7), None),
        (Mariadb, "10.11.6", v(10, 11), older("10.11.8")),
        (Mariadb, "10.11.8", v(10, 11), None),
        (Mariadb, "10.4.34", v(10, 4), older("10.5.25")),
        (Mariadb, "10.6.17", v(10, 6), older("10.6.18")),
        (Mariadb, "11.3.2", v(11, 3), older("11.4.2")),
        (Mariadb, "11.4.1", v(11, 4), older("11.4.2")),
        (Mariadb, "11.8.2", v(10, 11), None),
        (Mariadb, "13.0.2", v(13, 0), None),
    ] {
        assert_eq!(verdict(family, tool, server), misfit, "{family:?} {tool} for {server:?}");
    }
    let need = |family, server| Need::Export { family, server };
    assert_eq!(
        [need(Mysql, v(8, 0)), need(Mysql, v(5, 7)), need(Mysql, v(8, 4)), need(Mariadb, v(10, 11)), need(Mariadb, v(11, 8))].map(|n| n.at_least()),
        ["8.0.37", "8.0.37", "8.4", "10.11.8", "11.8"].map(String::from)
    );
}

/// A plain-SQL export needs a `pg_dump` whose minor has the `\restrict` fix (a hostile server's
/// names cannot run psql meta-commands when the file is restored): 17.6, 16.10, 15.14, 14.19, 13.22
/// and every 18. Older minors are misfits that say the version needed; an archive takes any.
#[test]
fn plain_sql_needs_the_restrict_fix() {
    let root = scratch("restrict");
    for (major, version) in [("13", "13.21"), ("14", "14.19"), ("16", "16.9"), ("17", "17.5")] {
        pg_set(&root.join(format!("usr/lib/postgresql/{major}/bin")), version, None);
    }
    let found = search(&env(&root), ToolFamily::Postgres).found;
    assert_eq!(found.len(), 4, "{found:?}");
    let at = |version: &str| found.iter().position(|f| f.reported.as_ref().is_some_and(|r| r.text == version)).unwrap();
    let sql = |major: u32| Need::PgPlainExport { server: v(major, 0) };
    // A 16 server: 16.9 lacks the fix, and so does 17.5; nothing fits.
    let verdict = choose(&found, &sql(16));
    assert_eq!(verdict.chosen, None);
    assert_eq!(verdict.misfits[at("16.9")], Some(Misfit::OlderThan("16.10".into())));
    assert_eq!(verdict.misfits[at("17.5")], Some(Misfit::OlderThan("17.6".into())));
    assert_eq!(verdict.misfits[at("14.19")], Some(Misfit::OlderThan("16.10".into())));
    // A 14 server: 14.19 has it.
    assert_eq!(choose(&found, &sql(14)).chosen, Some(at("14.19")));
    assert_eq!(choose(&found, &sql(13)).misfits[at("13.21")], Some(Misfit::OlderThan("13.22".into())));
    assert_eq!(
        (sql(16).tool(), sql(16).at_least(), sql(18).at_least(), sql(12).at_least()),
        ("pg_dump", "16.10".into(), "18".into(), "13.22".into())
    );
    // The archive of the same 16 server takes 16.9.
    assert_eq!(choose(&found, &Need::Export { family: ToolFamily::Postgres, server: v(16, 0) }).chosen, Some(at("16.9")));
    // The fixed minors fit.
    for fixed in ["17.6", "16.10", "15.14", "14.19", "13.22", "18.0"] {
        let mut one = found[0].clone();
        one.reported = parse_version_line(&format!("pg_dump (PostgreSQL) {fixed}"));
        let major: u32 = fixed.split('.').next().unwrap().parse().unwrap();
        assert_eq!(choose(&[one], &sql(major)).chosen, Some(0), "{fixed}");
    }
}

// ---- tools others could have replaced ----------------------------------------------------------

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Searches `bin` for MySQL's tool, whose stub logs to `log`: the one entry found, and whether
/// the stub ran.
fn search_one(bin: &Path, log: &Path) -> (Found, bool) {
    let mut e = env(&bin.join("no-os-folders"));
    e.path = vec![bin.to_path_buf()];
    let found = search(&e, ToolFamily::Mysql).found;
    assert_eq!(found.len(), 1, "{found:?}");
    let ran = !log_lines(log).is_empty();
    (found.into_iter().next().unwrap(), ran)
}

const MYSQLDUMP: &str = "mysqldump  Ver 8.0.46 for Linux on x86_64 (MySQL Community Server - GPL)";

/// Listed, not run, and refused with what is wrong and where.
fn assert_not_trusted(found: &Found, ran: bool, path: &Path) {
    assert!(!ran, "a tool others could have replaced was run");
    assert_eq!(found.reported, None);
    let misfit = choose(std::slice::from_ref(found), &Need::Export { family: ToolFamily::Mysql, server: v(8, 0) }).misfits[0].clone();
    let Some(Misfit::NotTrusted(what)) = &misfit else { panic!("{misfit:?}") };
    assert!(what.contains(&path.display().to_string()) && what.contains("writable by others"), "{what}");
    assert!(misfit.as_ref().unwrap().why().contains(&path.display().to_string()));
}

#[test]
fn a_tool_file_writable_by_others_is_not_run() {
    let root = scratch("trust-file");
    let log = root.join("ran.log");
    let bin = root.join("bin");
    let tool = stub(&bin, "mysqldump", MYSQLDUMP, Some(&log));
    chmod(&tool, 0o757);
    let (found, ran) = search_one(&bin, &log);
    assert_not_trusted(&found, ran, &tool);
}

#[test]
fn a_tool_in_a_folder_writable_by_others_is_not_run_sticky_or_not() {
    for (name, mode) in [("trust-dir", 0o777), ("trust-dir-sticky", 0o1777)] {
        let root = scratch(name);
        let log = root.join("ran.log");
        let bin = root.join("bin");
        stub(&bin, "mysqldump", MYSQLDUMP, Some(&log));
        chmod(&bin, mode);
        let (found, ran) = search_one(&bin, &log);
        chmod(&bin, 0o755);
        assert_not_trusted(&found, ran, &bin);
    }
    // The real path is checked: a link from a clean folder to such a tool is refused too.
    let root = scratch("trust-link");
    let log = root.join("ran.log");
    let open = root.join("open");
    stub(&open, "mysqldump", MYSQLDUMP, Some(&log));
    chmod(&open, 0o777);
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(open.join("mysqldump"), bin.join("mysqldump")).unwrap();
    let (found, ran) = search_one(&bin, &log);
    chmod(&open, 0o755);
    assert_not_trusted(&found, ran, &open);
}

#[test]
fn a_tool_below_a_folder_writable_by_others_without_the_sticky_bit_is_not_run() {
    let root = scratch("trust-above");
    let log = root.join("ran.log");
    let above = root.join("above");
    let bin = above.join("x").join("bin");
    stub(&bin, "mysqldump", MYSQLDUMP, Some(&log));
    chmod(&above, 0o777);
    let (found, ran) = search_one(&bin, &log);
    chmod(&above, 0o755);
    assert_not_trusted(&found, ran, &above);
}

/// A tool another account owns is listed and not run when dbee found it by itself in one of the
/// system's usual folders, and its reason says who owns it and what runs it; the same file reached
/// through `PATH` or picked runs. No file of another account can be made without root: the test
/// takes the `mysqldump` of MySQL's tarball in `/usr/local/mysql/bin`, which keeps its build's
/// owner when root unpacks it (the development image and CI install it so).
#[test]
fn a_tool_another_account_owns_runs_only_from_path_or_the_pick() {
    use std::os::unix::fs::MetadataExt;
    let bin = Path::new("/usr/local/mysql/bin");
    let tool = bin.join("mysqldump");
    let empty = scratch("owner");
    let me = std::fs::metadata(&empty).unwrap().uid();
    let Some(owner) = std::fs::metadata(&tool).ok().map(|m| m.uid()).filter(|o| *o != 0 && *o != me) else {
        let why = format!("{}: {} is missing, or root's or this user's", module_path!(), tool.display());
        assert!(!dbee_testkit::oracles_required(), "DBEE_REQUIRE_ORACLES=1 and {why}");
        dbee_testkit::skipped(&why);
        return;
    };
    let in_bin = |e: &ToolEnv| search(e, ToolFamily::Mysql).found.into_iter().find(|f| f.folder.as_path() == bin && f.tool == "mysqldump");
    let unasked = in_bin(&ToolEnv::new(Os::Linux, PathBuf::from("/"))).unwrap();
    assert_eq!(unasked.reported, None, "{unasked:?}");
    assert_eq!(
        unasked.not_trusted.as_deref().unwrap_or_default(),
        format!("{} belongs to user id {owner}, not to you or root: to run this tool, choose its folder yourself", tool.display())
    );
    assert!(unasked.client().is_some_and(|c| c.not_trusted.is_some() && c.reported.is_none()), "{unasked:?}");
    let mut on_path = env(&empty);
    on_path.path = vec![bin.to_path_buf()];
    let mut picked = env(&empty);
    picked.picks = vec![(ToolFamily::Mysql, tool.clone())];
    for e in [on_path, picked] {
        let found = in_bin(&e).unwrap();
        assert!(found.not_trusted.is_none() && found.reported.is_some(), "{found:?}");
        assert!(found.client().is_some_and(|c| c.not_trusted.is_none() && c.reported.is_some()), "{found:?}");
    }
}

/// On Windows dbee cannot tell who may change a folder, so it searches only the tool the user
/// picked and the installers' folders under `%ProgramFiles%`: a tool on `PATH` or in
/// `DBEE_TOOLS_PATH` is neither listed nor run, not even for its version.
#[test]
fn windows_searches_only_the_pick_and_the_installers_folders() {
    let root = scratch("windows");
    let log = root.join("ran.log");
    let (path, listed, pick) = (root.join("path"), root.join("listed"), root.join("pick"));
    let installed = root.join("pf").join("PostgreSQL").join("15").join("bin");
    for (dir, version) in [(&path, "17.1"), (&listed, "17.2"), (&pick, "16.3"), (&installed, "15.4")] {
        stub(dir, "pg_dump.exe", &format!("pg_dump (PostgreSQL) {version}"), Some(&log));
        stub(dir, "pg_restore.exe", &format!("pg_restore (PostgreSQL) {version}"), Some(&log));
    }
    let mut e = ToolEnv::new(Os::Windows, root.clone());
    e.path = vec![path.clone()];
    e.tools_path = vec![listed.clone()];
    e.picks = vec![(ToolFamily::Postgres, pick.join("pg_dump.exe"))];
    e.program_files = Some(root.join("pf"));
    let found = search(&e, ToolFamily::Postgres).found;
    let folders: Vec<&Path> = found.iter().map(|f| f.folder.as_path()).collect();
    assert_eq!(folders, [pick.as_path(), installed.as_path()], "{found:?}");
    let ran: Vec<PathBuf> = log_lines(&log).iter().map(|l| Path::new(l).parent().unwrap().to_path_buf()).collect();
    assert_eq!(ran, [pick.canonicalize().unwrap(), installed.canonicalize().unwrap()]);
}

/// A `/tmp`-like folder above (writable by all, sticky) and a group-writable folder are fine: a
/// private group cannot be told from a shared one without the group database.
#[test]
fn a_sticky_folder_above_and_group_writable_folders_are_fine() {
    let root = scratch("trust-fine");
    let log = root.join("ran.log");
    let tmp = root.join("tmp");
    let bin = tmp.join("me").join("bin");
    let tool = stub(&bin, "mysqldump", MYSQLDUMP, Some(&log));
    chmod(&tmp, 0o1777);
    chmod(&bin, 0o775);
    chmod(&tool, 0o775);
    let (found, ran) = search_one(&bin, &log);
    chmod(&tmp, 0o755);
    assert!(ran);
    assert_eq!(found.reported.as_ref().map(|r| r.text.as_str()), Some("8.0.46"));
    assert_eq!(choose(std::slice::from_ref(&found), &Need::Export { family: ToolFamily::Mysql, server: v(8, 0) }).chosen, Some(0));
}

/// A Postgres set is refused when either of its two tools could have been replaced.
#[test]
fn a_pg_set_whose_pg_restore_is_writable_by_others_is_not_run() {
    let root = scratch("trust-pgset");
    let log = root.join("ran.log");
    let bin = root.join("bin");
    pg_set(&bin, "18.7", Some(&log));
    chmod(&bin.join("pg_restore"), 0o757);
    let mut e = env(&root.join("no-os-folders"));
    e.path = vec![bin.clone()];
    let found = search(&e, ToolFamily::Postgres).found;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(log_lines(&log).is_empty());
    let misfit = choose(&found, &Need::Export { family: ToolFamily::Postgres, server: v(18, 0) }).misfits[0].clone();
    assert!(matches!(&misfit, Some(Misfit::NotTrusted(w)) if w.contains("pg_restore")), "{misfit:?}");
}

/// An isolated run's confinement holds for each tool on its own: `pg_dump` linked out of the
/// run's folders with `pg_restore` inside, and a MySQL-family tool linked out (that family has no
/// second tool the set could be dropped for).
#[test]
fn isolated_search_confines_each_tool_on_its_own() {
    let root = scratch("confined-one");
    let log = root.join("ran.log");
    let outside = root.join("outside");
    pg_set(&outside, "18.1", Some(&log));
    stub(&outside, "mysqldump", "mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)", Some(&log));
    let allowed = root.join("home");
    let listed = allowed.join("bin");
    pg_set(&listed, "18.2", Some(&log));
    std::fs::remove_file(listed.join("pg_dump")).unwrap();
    std::os::unix::fs::symlink(outside.join("pg_dump"), listed.join("pg_dump")).unwrap();
    std::os::unix::fs::symlink(outside.join("mysqldump"), listed.join("mysqldump")).unwrap();
    let mut e = ToolEnv::listed_only(vec![listed.clone()], Vec::new(), std::slice::from_ref(&allowed));
    e.path = Vec::new();
    assert_eq!(search(&e, ToolFamily::Postgres).found, Vec::<Found>::new());
    assert_eq!(search(&e, ToolFamily::Mysql).found, Vec::<Found>::new());
    assert!(log_lines(&log).is_empty(), "ran outside the run's folders: {:?}", log_lines(&log));
}

/// The program a run starts is the real file the search checked, not the link it was found by:
/// a link re-pointed after the search does not change what runs.
#[test]
fn the_run_starts_the_file_the_search_checked() {
    let root = scratch("program");
    let real = root.join("real");
    stub(&real, "mysqldump", "mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)", None);
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(real.join("mysqldump"), bin.join("mysqldump")).unwrap();
    let mut e = env(&root.join("no-os-folders"));
    e.path = vec![bin.clone()];
    let found = search(&e, ToolFamily::Mysql).found;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].program(), std::fs::canonicalize(real.join("mysqldump")).unwrap());
    assert_eq!(found[0].path_of("mysqldump"), bin.join("mysqldump"), "listed by the path it was found by");
}

/// The version probe runs the file the search checked (links resolved), not the link: a link
/// re-pointed after the check would otherwise run once unchecked.
#[test]
fn the_probe_runs_the_checked_file_not_the_link() {
    let root = scratch("probe-real");
    let log = root.join("ran.log");
    let real = root.join("real");
    pg_set(&real, "18.1", Some(&log));
    let listed = root.join("listed");
    std::fs::create_dir_all(&listed).unwrap();
    for tool in ["pg_dump", "pg_restore"] {
        std::os::unix::fs::symlink(real.join(tool), listed.join(tool)).unwrap();
    }
    let mut e = ToolEnv::listed_only(vec![listed.clone()], Vec::new(), std::slice::from_ref(&root));
    e.path = Vec::new();
    let found = search(&e, ToolFamily::Postgres);
    assert_eq!(found.found.len(), 1, "{:?}", found.found);
    let ran = log_lines(&log);
    assert!(!ran.is_empty() && ran.iter().all(|l| l.starts_with(&*real.to_string_lossy())), "ran: {ran:?}");
}

/// A MySQL-family tool loads client plugins from `<its folder>/../lib/plugin`: a plugin folder,
/// or a plugin in it, that others can write makes the tool one others could change, and it is
/// not run.
#[test]
fn a_tool_whose_plugin_folder_or_plugin_others_can_write_is_not_run() {
    for (name, folder_mode, file_mode) in [("trust-plugins", 0o777, 0o644), ("trust-plugin", 0o755, 0o666)] {
        let root = scratch(name);
        let log = root.join("ran.log");
        let bin = root.join("bin");
        stub(&bin, "mysqldump", MYSQLDUMP, Some(&log));
        let plugins = root.join("lib").join("plugin");
        std::fs::create_dir_all(&plugins).unwrap();
        let plugin = plugins.join("auth.so");
        std::fs::write(&plugin, b"").unwrap();
        chmod(&plugin, file_mode);
        chmod(&plugins, folder_mode);
        let (found, ran) = search_one(&bin, &log);
        chmod(&plugins, 0o755);
        let bad = if file_mode == 0o666 { plugin } else { plugins };
        assert_not_trusted(&found, ran, &bad);
    }
    // A clean plugin folder is no reason.
    let root = scratch("trust-plugins-clean");
    let log = root.join("ran.log");
    let bin = root.join("bin");
    stub(&bin, "mysqldump", MYSQLDUMP, Some(&log));
    std::fs::create_dir_all(root.join("lib").join("plugin")).unwrap();
    let (found, ran) = search_one(&bin, &log);
    assert!(ran && found.not_trusted.is_none(), "{found:?}");
}

// ---- a version probe that does not answer in time ----------------------------------------------

#[test]
fn a_tool_that_does_not_answer_in_time_says_so() {
    let root = scratch("slow");
    let dir = root.join("usr/lib/postgresql/18/bin");
    pg_set(&dir, "18.7", None);
    // pg_dump answers only after 3 s.
    let slow = "#!/bin/sh\nsleep 3\necho 'pg_dump (PostgreSQL) 18.7'\n";
    std::fs::write(dir.join("pg_dump"), slow).unwrap();
    let mut e = env(&root);
    e.probe_limit = std::time::Duration::from_millis(300);
    let found = search(&e, ToolFamily::Postgres).found;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].no_answer, "{found:?}");
    assert_eq!(found[0].reported, None);
    let verdict = choose(&found, &Need::Export { family: ToolFamily::Postgres, server: v(18, 0) });
    assert_eq!(verdict.chosen, None);
    assert_eq!(verdict.misfits[0], Some(Misfit::NoAnswer));
    // With time enough it answers.
    e.probe_limit = std::time::Duration::from_secs(60);
    let found = search(&e, ToolFamily::Postgres).found;
    assert!(!found[0].no_answer, "{found:?}");
    assert_eq!(found[0].reported.as_ref().map(|r| r.version), Some(Version { major: 18, minor: 7, patch: 0 }));
    // A tool that answers at once without a version is not one that did not answer.
    std::fs::write(dir.join("pg_dump"), "#!/bin/sh\necho 'no version here'\n").unwrap();
    e.probe_limit = std::time::Duration::from_millis(300);
    let found = search(&e, ToolFamily::Postgres).found;
    assert!(!found[0].no_answer, "{found:?}");
    assert_eq!(choose(&found, &Need::Export { family: ToolFamily::Postgres, server: v(18, 0) }).misfits[0], Some(Misfit::NoVersion));
}

/// A Postgres set's `pg_restore` a run starts is the real file the search checked, as its
/// `pg_dump` is: a link re-pointed after the search does not change what runs.
#[test]
fn the_run_starts_the_pg_restore_the_search_checked() {
    let root = scratch("restore-program");
    let real = root.join("real");
    pg_set(&real, "18.1", None);
    let other = root.join("other");
    pg_set(&other, "18.1", None);
    let bin = root.join("bin");
    stub(&bin, "pg_dump", "pg_dump (PostgreSQL) 18.1", None);
    std::os::unix::fs::symlink(real.join("pg_restore"), bin.join("pg_restore")).unwrap();
    let mut e = env(&root.join("no-os-folders"));
    e.path = vec![bin.clone()];
    let found = search(&e, ToolFamily::Postgres).found;
    assert_eq!(found.len(), 1, "{found:?}");
    std::fs::remove_file(bin.join("pg_restore")).unwrap();
    std::os::unix::fs::symlink(other.join("pg_restore"), bin.join("pg_restore")).unwrap();
    assert_eq!(found[0].restore_program(), Some(std::fs::canonicalize(real.join("pg_restore")).unwrap().as_path()));
}

// ---- the import clients ------------------------------------------------------------------------

const PSQL: &str = "psql (PostgreSQL) 18.7";
const PSQL_HELP: &str = "General\n  \\copyright             show PostgreSQL usage and distribution terms\n  \\restrict RESTRICT_KEY\n                         enter restricted mode with provided key\n  \\unrestrict RESTRICT_KEY\n                         exit restricted mode if key matches";
const PSQL_HELP_OLD: &str = "General\n  \\copyright             show PostgreSQL usage and distribution terms\n  \\q                     quit psql";
const MYSQL: &str = "mysql  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)";
const MYSQL_HELP: &str = "  --binary-mode       Binary mode allows certain character sequences to be\n  --commands          Enable or disable processing of local mysql commands.\n  --system-command    Enable or disable (by default) system command.\n  -S, --socket=name   The socket file to use for connection.";
/// `--commands` without `--system-command`: both are needed.
const MYSQL_HELP_OLD: &str = "  --binary-mode       Binary mode allows certain character sequences to be\n  --commands          Enable or disable processing of local mysql commands.\n  -S, --socket=name   The socket file to use for connection.";
const MARIADB: &str = "mariadb from 13.0.2-MariaDB, client 15.2 for debian-linux-gnu (x86_64) using  EditLine wrapper";
const MARIADB_HELP: &str = "  --binary-mode       Binary mode allows certain character sequences to be\n  --sandbox           Disallow commands that access the file system (except \\P";
/// `--sandbox` named only in another option's description: not listed.
const MARIADB_HELP_OLD: &str = "  --binary-mode       Binary mode allows certain character sequences to be\n  --local-infile      Enable LOAD DATA LOCAL INFILE (no --sandbox here).";

/// A client stub at `dir/name`: asked for its help (`--help=commands`, or `--help` after
/// `--no-defaults`) it prints `help`, else `line`; each run appends its path and arguments to
/// `log` when given.
fn client(dir: &Path, name: &str, line: &str, help: &str, log: Option<&Path>) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    let mut text = String::from("#!/bin/sh\n");
    if let Some(log) = log {
        text.push_str(&format!("echo \"$0 $*\" >> '{}'\n", log.display()));
    }
    text.push_str(&format!("for a in \"$@\"; do case \"$a\" in --help*) printf '%s\\n' '{help}'; exit 0;; esac; done\necho '{line}'\n"));
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// One client of [`three_clients`]: its family, its folder, its name, the arguments it is asked
/// for its help with, and the version it says.
type Stubbed = (ToolFamily, PathBuf, &'static str, &'static str, &'static str);

/// Under `root`, each family's dump tool with its client beside it, the clients' helps from
/// `helps` (psql's, mysql's, mariadb's).
fn three_clients(root: &Path, helps: [&str; 3], log: Option<&Path>) -> [Stubbed; 3] {
    let pg = root.join("usr/lib/postgresql/18/bin");
    pg_set(&pg, "18.7", None);
    client(&pg, "psql", PSQL, helps[0], log);
    let my = root.join("usr/local/mysql/bin");
    stub(&my, "mysqldump", "mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)", None);
    client(&my, "mysql", MYSQL, helps[1], log);
    let ma = root.join("usr/bin");
    stub(&ma, "mariadb-dump", "mariadb-dump from 13.0.2-MariaDB, client 10.20 for debian-linux-gnu (x86_64)", None);
    client(&ma, "mariadb", MARIADB, helps[2], log);
    [
        (ToolFamily::Postgres, pg, "psql", "--help=commands", "18.7"),
        (ToolFamily::Mysql, my, "mysql", "--no-defaults --help", "26.10.0"),
        (ToolFamily::Mariadb, ma, "mariadb", "--no-defaults --help", "13.0.2"),
    ]
}

/// Each family's import client is found beside its dump tool (`psql` in a Postgres set's folder,
/// `mysql` beside `mysqldump`, `mariadb` beside `mariadb-dump`), checked and asked once for its
/// version and once for its help, and chosen for a plain dump's import when its help lists the
/// switch that turns its own commands off.
#[test]
fn each_import_client_is_found_beside_its_dump_tool() {
    let root = scratch("clients");
    let log = root.join("ran.log");
    for (family, folder, name, help, version) in three_clients(&root, [PSQL_HELP, MYSQL_HELP, MARIADB_HELP], Some(&log)) {
        let _ = std::fs::remove_file(&log);
        let found = search(&env(&root), family).found;
        let need = Need::Import { family, server: v(8, 0) };
        assert_eq!(need.tool(), name);
        let verdict = choose(&found, &need);
        let i = verdict.chosen.unwrap_or_else(|| panic!("{name}: {found:?} {verdict:?}"));
        let c = found[i].client().unwrap_or_else(|| panic!("{name}: no client: {:?}", found[i]));
        let real = std::fs::canonicalize(folder.join(name)).unwrap();
        assert_eq!((c.tool.as_str(), &c.path, c.program()), (name, &folder.join(name), real.as_path()));
        assert_eq!(c.reported.as_ref().map(|r| (r.family, r.text.as_str())), Some((family, version)));
        assert_eq!(c.misfit(family), None);
        // A search of the MySQL family also asks the MariaDB tools beside it, and the other way round.
        let runs: Vec<String> = log_lines(&log).into_iter().filter(|l| l.starts_with(&format!("{} ", real.display()))).collect();
        assert_eq!(runs, vec![format!("{} --version", real.display()), format!("{} {help}", real.display())], "{name}");
    }
}

/// A client whose help does not list its switch (`\restrict`; `--commands` and
/// `--system-command`; `--sandbox`) is listed with `clientTooOld` and the release to install,
/// and never chosen for an import; the export still takes its dump tool.
#[test]
fn an_import_client_whose_help_lacks_its_switch_is_listed_and_never_chosen() {
    let root = scratch("clients-old");
    let words = [
        "this psql cannot turn off its own commands; install the PostgreSQL client 17.6 or newer (or 13.22, 14.19, 15.14, 16.10)",
        "this mysql cannot turn off its own commands; install a newer MySQL client",
        "this mariadb cannot turn off its own commands; install the MariaDB client 11.4.2 or newer (or 10.5.25, 10.6.18, 10.11.8, 11.0.6, 11.1.5, 11.2.4)",
    ];
    let clients = three_clients(&root, [PSQL_HELP_OLD, MYSQL_HELP_OLD, MARIADB_HELP_OLD], None);
    for ((family, folder, name, _, _), words) in clients.into_iter().zip(words) {
        let found = search(&env(&root), family).found;
        let need = Need::Import { family, server: v(8, 0) };
        let verdict = choose(&found, &need);
        assert_eq!(verdict.chosen, None, "{name}: {found:?}");
        let i = found.iter().position(|f| f.folder == folder).unwrap_or_else(|| panic!("{name}: {found:?}"));
        let misfit = verdict.misfits[i].clone();
        assert_eq!(misfit, Some(Misfit::ClientTooOld { tool: name.to_owned(), family }), "{name}");
        assert_eq!(misfit.map(|m| m.why()).as_deref(), Some(words));
        let export = match family {
            ToolFamily::Postgres => Need::Export { family, server: v(18, 0) },
            _ => Need::Export { family, server: v(13, 0) },
        };
        assert_eq!(choose(&found, &export).chosen, Some(i), "{name}: the export needs no client");
    }
}

/// A client others could have replaced is listed, never run (not even for its version), and not
/// chosen: the same check as its dump tool's.
#[test]
fn an_import_client_writable_by_others_is_not_run() {
    let root = scratch("clients-trust");
    let log = root.join("ran.log");
    let bin = root.join("usr/lib/postgresql/18/bin");
    pg_set(&bin, "18.7", None);
    let psql = client(&bin, "psql", PSQL, PSQL_HELP, Some(&log));
    chmod(&psql, 0o757);
    let found = search(&env(&root), ToolFamily::Postgres).found;
    assert_eq!(found.len(), 1, "{found:?}");
    let c = found[0].client().unwrap_or_else(|| panic!("no client: {found:?}"));
    assert!(log_lines(&log).is_empty(), "a client others could have replaced was run");
    assert_eq!(c.reported, None);
    let verdict = choose(&found, &Need::Import { family: ToolFamily::Postgres, server: v(18, 0) });
    assert_eq!(verdict.chosen, None);
    let Some(Misfit::NotTrusted(what)) = &verdict.misfits[0] else { panic!("{:?}", verdict.misfits) };
    assert!(what.contains(&psql.display().to_string()) && what.contains("writable by others"), "{what}");
}

/// A set with no client beside its dump tool is not chosen for an import.
#[test]
fn a_set_without_its_client_is_never_chosen_for_an_import() {
    let root = scratch("clients-none");
    pg_set(&root.join("usr/lib/postgresql/18/bin"), "18.7", None);
    let found = search(&env(&root), ToolFamily::Postgres).found;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].client().is_none());
    assert_eq!(choose(&found, &Need::Import { family: ToolFamily::Postgres, server: v(18, 0) }).chosen, None);
}

/// The import clients of the development image and CI, found beside their dump tools, list the
/// switches that turn their own commands off.
#[test]
fn real_import_clients_in_the_dev_image_pass_the_probe() {
    let clients = [
        (ToolFamily::Postgres, "/usr/lib/postgresql/14/bin/psql", "psql 14"),
        (ToolFamily::Postgres, "/usr/lib/postgresql/18/bin/psql", "psql 18"),
        (ToolFamily::Mysql, "/usr/local/mysql/bin/mysql", "mysql 26.10"),
        (ToolFamily::Mariadb, "/usr/bin/mariadb", "mariadb 13.0"),
    ];
    for (_, path, what) in clients {
        dbee_testkit::require_tool!(Some(path).filter(|p| Path::new(p).is_file()), format!("{what} ({path})"));
    }
    let e = ToolEnv::of_this_machine(Vec::new(), Vec::new());
    for (family, path, _) in clients {
        let found = search(&e, family).found;
        let c = found.iter().filter_map(Found::client).find(|c| c.path == Path::new(path)).unwrap_or_else(|| panic!("{path} not found: {found:?}"));
        assert_eq!(c.misfit(family), None, "{path}: {c:?}");
        // MariaDB 13's client and dump tool can be told which certificate to accept.
        if family == ToolFamily::Mariadb {
            assert!(c.has_ssl_fp, "{path}: {c:?}");
            let dump = found.iter().find(|f| f.client().is_some_and(|c| c.path == Path::new(path))).unwrap();
            assert!(dump.lists_ssl_fp(PROBE_LIMIT), "{}", dump.folder.display());
        }
    }
}

/// MariaDB's `--ssl-fp` is read from each program's own help, never from its version: the client's
/// from the one help run of the search, the dump tool's only when asked, once per find (its clones
/// keep the answer).
#[test]
fn mariadb_s_ssl_fp_is_asked_of_the_tool_itself() {
    let with =
        "  --sandbox           Disallow commands that access the file system\n  --ssl-fp=name       Server certificate fingerprint (implies --ssl).";
    let without = "  --sandbox           Disallow commands that access the file system\n  --ssl-verify-server-cert";
    let dump_line = "mariadb-dump from 13.0.2-MariaDB, client 10.20 for debian-linux-gnu (x86_64)";
    for (help, takes) in [(with, true), (without, false)] {
        let root = scratch("ssl-fp");
        let log = root.join("ran.log");
        let bin = root.join("usr/bin");
        let dump = client(&bin, "mariadb-dump", dump_line, help, Some(&log));
        client(&bin, "mariadb", MARIADB, help, Some(&log));
        let found = search(&env(&root), ToolFamily::Mariadb).found;
        let f = found.iter().find(|f| f.folder == bin).unwrap_or_else(|| panic!("{found:?}"));
        let c = f.client().unwrap_or_else(|| panic!("no client: {f:?}"));
        assert_eq!((c.has_switch, c.has_ssl_fp), (true, takes), "{help}");
        let real = std::fs::canonicalize(&dump).unwrap();
        let asked = |log: &Path| log_lines(log).into_iter().filter(|l| l.starts_with(&format!("{} ", real.display()))).collect::<Vec<_>>();
        assert_eq!(asked(&log), vec![format!("{} --version", real.display())], "the search asks the dump tool its version only");
        assert_eq!(f.lists_ssl_fp(PROBE_LIMIT), takes, "{help}");
        assert_eq!(f.clone().lists_ssl_fp(PROBE_LIMIT), takes, "{help}");
        assert_eq!(
            asked(&log),
            vec![format!("{} --version", real.display()), format!("{} --no-defaults --help", real.display())],
            "one help run per find"
        );
    }
}
