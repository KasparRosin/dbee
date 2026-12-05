//! libpq's part of a Postgres tool's command line (`pg_dump`): the connection as one conninfo in
//! `--dbname=`, every TLS and certificate parameter explicit, and the password in `PGPASSFILE`.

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
    /// `dbee-export-<job>`, by which a cancel finds the tool's backend.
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
}
