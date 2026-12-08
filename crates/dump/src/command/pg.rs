//! libpq's part of a Postgres tool's command line (`pg_dump`, `psql`, `pg_restore`): the
//! connection as one conninfo in `--dbname=`, every TLS and certificate parameter explicit, and
//! the password in `PGPASSFILE`; and the import's own arguments of `psql` and `pg_restore`.

use std::path::Path;

use super::{CommandError, ToolCommand};
use crate::secrets::RunDir;
use crate::tls::{LibpqTls, Root};

/// Where and as whom the tool connects.
#[derive(Clone, Copy, Debug)]
pub struct PgTarget<'a> {
    /// The configured host: the name libpq checks the certificate against, also through SSH.
    pub host: &'a str,
    /// The configured port.
    pub port: u16,
    /// The SSH forward's port on `127.0.0.1`: then `hostaddr=127.0.0.1` and this port.
    pub forward: Option<u16>,
    pub user: &'a str,
    pub database: &'a str,
    /// `dbee-export-<job>-…` or `dbee-import-<job>`: the tool's sessions as the server lists them.
    pub application_name: &'a str,
}

/// How long libpq waits for the connection, in seconds (dbee's own connect timeout).
const CONNECT_TIMEOUT: u32 = 15;

/// Adds `--no-password` and `--dbname=<conninfo>` to `cmd`, and `PGPASSFILE` (the password file,
/// written now) to its environment. `--no-password`: a server that asks for a password the file
/// does not give (an empty one is not given) fails the run at once; without it the tool would ask
/// on the terminal dbee was started from and wait there.
pub fn connect(cmd: &mut ToolCommand, run: &RunDir, target: &PgTarget<'_>, password: &str, tls: &LibpqTls) -> Result<(), CommandError> {
    let info = conninfo(run, target, tls)?;
    let pgpass = run.pgpass(password)?;
    cmd.flag("--no-password");
    cmd.option("--dbname", info)?;
    cmd.env("PGPASSFILE", pgpass);
    cmd.hide.push(password.to_owned());
    Ok(())
}

/// `psql`'s arguments for running a plain dump that dbee writes on its standard input
/// ([`crate::restrict`]): no `~/.psqlrc`, stop at the first error, the whole file in one
/// transaction, no command tags. Its output is not read. [`connect`] adds the connection.
pub fn psql_args(cmd: &mut ToolCommand) -> Result<(), CommandError> {
    cmd.flag("--no-psqlrc");
    cmd.option("--set", "ON_ERROR_STOP=1")?;
    cmd.flag("--single-transaction");
    cmd.flag("--quiet");
    cmd.option("--file", "-")?;
    cmd.stdin = true;
    cmd.stdout = false;
    Ok(())
}

/// `pg_restore`'s arguments for restoring the archive at `archive` straight into the database
/// [`connect`] names (call it first: the archive comes last): one transaction, stop at the first
/// error, a line per entry on its error output (the progress, [`restore_progress`]); without
/// owners and grants (`--no-owner --no-acl`) unless `keep_owners`; only the entries of the list
/// file `list` when given. Nothing is read from or written to its standard input and output.
pub fn restore_args(cmd: &mut ToolCommand, archive: &Path, keep_owners: bool, list: Option<&Path>) -> Result<(), CommandError> {
    cmd.flag("--single-transaction");
    cmd.flag("--exit-on-error");
    cmd.flag("--verbose");
    if !keep_owners {
        cmd.flag("--no-owner");
        cmd.flag("--no-acl");
    }
    if let Some(list) = list {
        cmd.option("--use-list", list)?;
    }
    if super::has_nul(archive.as_os_str()) {
        return Err(CommandError::Nul);
    }
    cmd.args.push(archive.as_os_str().to_owned());
    cmd.stdin = false;
    cmd.stdout = false;
    Ok(())
}

/// The entry a `pg_restore --verbose` line says it restores, as the progress names it:
/// `creating TABLE "public.t"` → `TABLE public.t`, `processing data for table "public.t"` →
/// `public.t`, `executing SEQUENCE SET s` → `SEQUENCE SET s`; `None` for every other line.
pub fn restore_progress(line: &str) -> Option<String> {
    let text = line.split_once(": ").map_or(line, |(_, rest)| rest);
    let entry = text
        .strip_prefix("processing data for table ")
        .or_else(|| text.strip_prefix("creating "))
        .or_else(|| text.strip_prefix("executing "))?;
    Some(entry.replace('"', ""))
}

/// How many connections libpq opens through an SSH forward under `tls`: one, except under
/// `prefer`, where a login over TLS that fails is tried once more without TLS. Measured with a
/// counting relay in front of the forward: one connection under `require`, `verify-full` and
/// `disable`, and for a successful `pg_dump` under `prefer`; two under `prefer` with a wrong
/// password. Under `prefer` the second one only changes which error the tool reports.
pub fn forward_accepts(tls: &LibpqTls) -> usize {
    if tls.sslmode == "prefer" { 2 } else { 1 }
}

/// The conninfo string: `key='value'` pairs, each value quoted with `\` and `'` escaped.
pub(crate) fn conninfo(run: &RunDir, target: &PgTarget<'_>, tls: &LibpqTls) -> Result<String, CommandError> {
    let path = |p: std::path::PathBuf| p.to_str().map(str::to_owned).ok_or(CommandError::NotUtf8);
    let root = match &tls.root {
        Root::Ca(ca) => path(ca.clone())?,
        Root::System => "system".to_owned(),
        Root::Unused => path(run.unused("root.crt"))?,
    };
    let mut pairs: Vec<(&str, String)> = vec![("host", target.host.to_owned())];
    match target.forward {
        Some(port) => pairs.extend([("hostaddr", "127.0.0.1".to_owned()), ("port", port.to_string())]),
        None => pairs.push(("port", target.port.to_string())),
    }
    pairs.extend([
        ("user", target.user.to_owned()),
        ("dbname", target.database.to_owned()),
        ("application_name", target.application_name.to_owned()),
        ("connect_timeout", CONNECT_TIMEOUT.to_string()),
        ("sslmode", tls.sslmode.to_owned()),
        ("sslrootcert", root),
        ("sslcert", path(run.unused("client.crt"))?),
        ("sslkey", path(run.unused("client.key"))?),
        ("sslcrl", path(run.unused("root.crl"))?),
        ("sslcrldir", path(run.unused("crl"))?),
        // dbee's own connection does no GSSAPI: neither does the tool, whatever tickets the user holds.
        ("gssencmode", "disable".to_owned()),
    ]);
    if tls.cert_mode {
        pairs.push(("sslcertmode", "disable".to_owned()));
    }
    let mut out = String::new();
    for (key, value) in pairs {
        if value.contains('\0') {
            return Err(CommandError::Nul);
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(key);
        out.push_str("='");
        for c in value.chars() {
            if matches!(c, '\\' | '\'') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('\'');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::Via;

    fn target(forward: Option<u16>) -> PgTarget<'static> {
        PgTarget { host: "pgnew", port: 5432, forward, user: "o'neil\\x", database: "shop", application_name: "dbee-export-7" }
    }

    fn tls(sslmode: &'static str, root: Root, cert_mode: bool) -> LibpqTls {
        LibpqTls { sslmode, root, cert_mode, via: Via::Direct }
    }

    /// `--no-password`: a server that asks for a password the file does not hold fails the run
    /// at once instead of the tool asking on the terminal. An empty password is written like any
    /// other.
    #[test]
    fn pg_dump_args_say_no_password() {
        for password in ["", "secret"] {
            let run = RunDir::create(&crate::secrets::test_base()).unwrap();
            let mut cmd = ToolCommand::new("/usr/bin/pg_dump", &run);
            connect(&mut cmd, &run, &target(None), password, &tls("require", Root::Unused, true)).unwrap();
            let args: Vec<String> = cmd.args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            assert!(args.contains(&"--no-password".to_owned()), "{args:?}");
            assert!(cmd.env.iter().any(|(k, _)| k == "PGPASSFILE"), "{password:?}");
        }
    }

    /// libpq connects once whenever its mode has TLS or none at all; only `prefer` retries
    /// (without TLS, after a TLS login failed), so only it gets a second accept.
    #[test]
    fn forward_accepts_once_on_the_tls_path() {
        for (mode, accepts) in [("disable", 1), ("prefer", 2), ("require", 1), ("verify-ca", 1), ("verify-full", 1)] {
            assert_eq!(forward_accepts(&tls(mode, Root::Unused, true)), accepts, "{mode}");
        }
    }

    fn pairs(conninfo: &str) -> Vec<(String, String)> {
        // Enough of libpq's parser for these tests: key='value' with \ escapes, space separated.
        let mut out = Vec::new();
        let mut chars = conninfo.chars().peekable();
        while chars.peek().is_some() {
            let key: String = chars.by_ref().take_while(|c| *c != '=').collect();
            assert_eq!(chars.next(), Some('\''), "{conninfo}");
            let mut value = String::new();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => value.push(chars.next().unwrap()),
                    '\'' => break,
                    c => value.push(c),
                }
            }
            out.push((key.trim().to_owned(), value));
            while chars.peek() == Some(&' ') {
                chars.next();
            }
        }
        out
    }

    fn get<'a>(p: &'a [(String, String)], key: &str) -> Option<&'a str> {
        p.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn libpq_cert_params_always_explicit() {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        for (t, cert_mode) in [
            (tls("disable", Root::Unused, false), false),
            (tls("require", Root::Unused, true), true),
            (tls("verify-ca", Root::Ca("/etc/ca.pem".into()), false), false),
            (tls("verify-full", Root::System, true), true),
        ] {
            let p = pairs(&conninfo(&run, &target(None), &t).unwrap());
            assert_eq!(get(&p, "sslmode"), Some(t.sslmode));
            let root = get(&p, "sslrootcert").unwrap();
            match &t.root {
                Root::Ca(ca) => assert_eq!(root, ca.to_str().unwrap()),
                Root::System => assert_eq!(root, "system"),
                Root::Unused => assert!(root.starts_with(run.path().to_str().unwrap()) && !std::path::Path::new(root).exists()),
            }
            for key in ["sslcert", "sslkey", "sslcrl", "sslcrldir"] {
                let v = get(&p, key).unwrap_or_else(|| panic!("{key} missing"));
                assert!(v.starts_with(run.path().to_str().unwrap()) && !std::path::Path::new(v).exists(), "{key}={v}");
            }
            assert_eq!(get(&p, "sslcertmode"), cert_mode.then_some("disable"));
            assert_eq!(get(&p, "gssencmode"), Some("disable"));
            assert!(get(&p, "password").is_none() && get(&p, "service").is_none() && get(&p, "passfile").is_none());
        }
    }

    #[test]
    fn conninfo_names_the_host_and_through_ssh_the_forward() {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let t = tls("require", Root::Unused, true);
        let direct = pairs(&conninfo(&run, &target(None), &t).unwrap());
        assert_eq!(get(&direct, "host"), Some("pgnew"));
        assert_eq!(get(&direct, "hostaddr"), None);
        assert_eq!(get(&direct, "port"), Some("5432"));
        assert_eq!(get(&direct, "user"), Some("o'neil\\x"));
        assert_eq!(get(&direct, "dbname"), Some("shop"));
        assert_eq!(get(&direct, "application_name"), Some("dbee-export-7"));
        let ssh = pairs(&conninfo(&run, &target(Some(40001)), &t).unwrap());
        assert_eq!(get(&ssh, "host"), Some("pgnew"));
        assert_eq!(get(&ssh, "hostaddr"), Some("127.0.0.1"));
        assert_eq!(get(&ssh, "port"), Some("40001"));
        let mut bad = target(None);
        bad.database = "a\0b";
        assert!(matches!(conninfo(&run, &bad, &t), Err(CommandError::Nul)));
    }

    #[test]
    fn connect_puts_only_paths_on_the_command_line() {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let mut cmd = ToolCommand::new("/usr/lib/postgresql/18/bin/pg_dump", &run);
        connect(&mut cmd, &run, &target(None), "s3cr3t:pw", &tls("require", Root::Unused, true)).unwrap();
        assert_eq!(cmd.args.len(), 2);
        assert_eq!(cmd.args[0].to_str(), Some("--no-password"));
        assert!(cmd.args[1].to_str().unwrap().starts_with("--dbname="));
        let all = format!("{:?} {:?}", cmd.args, cmd.env);
        assert!(!all.contains("s3cr3t"), "{all}");
        let pgpass = cmd.env.iter().find(|(n, _)| n == "PGPASSFILE").map(|(_, v)| std::path::PathBuf::from(v)).unwrap();
        assert_eq!(std::fs::read_to_string(pgpass).unwrap(), "*:*:*:*:s3cr3t\\:pw\n");
        assert_eq!(cmd.hide, ["s3cr3t:pw"]);
    }

    fn args(cmd: &ToolCommand) -> Vec<String> {
        cmd.args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    /// psql reads the file from dbee on its input, stops at its first error, runs it as one
    /// transaction and reads no `~/.psqlrc`; its output is not read.
    #[test]
    fn psql_runs_its_input_in_one_transaction_and_stops_at_the_first_error() {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let mut cmd = ToolCommand::new("/usr/lib/postgresql/18/bin/psql", &run);
        psql_args(&mut cmd).unwrap();
        connect(&mut cmd, &run, &target(None), "pw", &tls("require", Root::Unused, true)).unwrap();
        let a = args(&cmd);
        assert_eq!(a.len(), 7, "{a:?}");
        assert_eq!(a[..6], ["--no-psqlrc", "--set=ON_ERROR_STOP=1", "--single-transaction", "--quiet", "--file=-", "--no-password"]);
        assert!(a[6].starts_with("--dbname="), "{a:?}");
        assert!(cmd.stdin && !cmd.stdout);
    }

    /// pg_restore restores into the database it connects to, in one transaction, stopping at
    /// the first error; owners and grants are left out unless kept; the archive comes last.
    #[test]
    fn pg_restore_restores_into_the_database_it_connects_to() {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let archive = std::path::Path::new("/dumps/--shop.dump");
        let list = std::path::Path::new("/run/picked-0.list");
        for (keep_owners, list) in [(false, None), (true, Some(list))] {
            let mut cmd = ToolCommand::new("/usr/lib/postgresql/18/bin/pg_restore", &run);
            connect(&mut cmd, &run, &target(None), "pw", &tls("require", Root::Unused, true)).unwrap();
            restore_args(&mut cmd, archive, keep_owners, list).unwrap();
            let a = args(&cmd);
            assert_eq!(a.get(..2).map(|a| (a[0].as_str(), a[1].starts_with("--dbname="))), Some(("--no-password", true)), "{a:?}");
            let mut want = vec!["--single-transaction", "--exit-on-error", "--verbose"];
            if !keep_owners {
                want.extend(["--no-owner", "--no-acl"]);
            }
            if list.is_some() {
                want.push("--use-list=/run/picked-0.list");
            }
            want.push("/dumps/--shop.dump");
            assert_eq!(a[2..].to_vec(), want.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>(), "{keep_owners}");
            assert!(!cmd.stdin && !cmd.stdout);
            assert!(!a.iter().any(|a| a == "--file" || a.starts_with("--file=") || a == "-f"), "{a:?}");
        }
        let mut cmd = ToolCommand::new("/usr/lib/postgresql/18/bin/pg_restore", &run);
        assert!(matches!(restore_args(&mut cmd, std::path::Path::new("/a\0b.dump"), false, None), Err(CommandError::Nul)));
    }

    #[test]
    fn restore_progress_names_the_entry_of_each_verbose_line() {
        for (line, entry) in [
            ("pg_restore: creating TABLE \"public.t\"", Some("TABLE public.t")),
            ("pg_restore: processing data for table \"public.t\"", Some("public.t")),
            ("pg_restore: executing SEQUENCE SET s", Some("SEQUENCE SET s")),
            ("pg_restore: creating CONSTRAINT \"public.t t_pkey\"", Some("CONSTRAINT public.t t_pkey")),
            ("pg_restore: connecting to database for restore", None),
            ("pg_restore: error: could not execute query", None),
        ] {
            assert_eq!(restore_progress(line).as_deref(), entry, "{line}");
        }
    }
}
