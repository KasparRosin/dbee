//! The connection part of a MySQL-family program's command line (`mysqldump`, `mariadb-dump`, and
//! the `mysql` or `mariadb` client): the option file with the password first, `--user`, the
//! server's address (the configured host and port, or the SSH forward's on `127.0.0.1`), TCP, and
//! the TLS arguments of [`crate::tls::tls_plan`].

use super::{CommandError, ToolCommand, os};
use crate::secrets::RunDir;
use crate::tls::MyTls;

/// Where and as whom the program connects.
#[derive(Clone, Copy, Debug)]
pub struct MyTarget<'a> {
    /// The configured host: the name `--ssl-mode=VERIFY_IDENTITY` checks.
    pub host: &'a str,
    /// The configured port.
    pub port: u16,
    /// The SSH forward's port on `127.0.0.1`: then `--host=127.0.0.1` and this port.
    pub forward: Option<u16>,
    pub user: &'a str,
}

/// How many connections a MySQL-family program opens through an SSH forward: the dump tools and
/// the clients open one.
pub const FORWARD_ACCEPTS: usize = 1;

/// Starts `cmd`'s arguments: `--defaults-file=<my.cnf>` (written now; MySQL reads it only as the
/// first argument), `--user=<user>`, `--host`, `--port`, `--protocol=TCP` (so `localhost` is not
/// the server's socket), the TLS arguments; and `MYSQL_TEST_LOGIN_FILE=<empty file>` in its
/// environment. `cmd` must have no arguments yet. The database and table names come after,
/// through [`ToolCommand::names`].
pub fn connect(cmd: &mut ToolCommand, run: &RunDir, target: &MyTarget<'_>, password: &str, tls: &MyTls) -> Result<(), CommandError> {
    if !cmd.args.is_empty() {
        return Err(CommandError::NotFirst);
    }
    let my_cnf = run.my_cnf(password)?;
    let login = run.empty_login_file()?;
    cmd.args.push(os("--defaults-file", &my_cnf));
    cmd.option("--user", target.user)?;
    match target.forward {
        Some(port) => cmd.flag("--host=127.0.0.1").option("--port", port.to_string())?,
        None => cmd.option("--host", target.host)?.option("--port", target.port.to_string())?,
    };
    cmd.flag("--protocol=TCP");
    cmd.args.extend(tls.args.iter().cloned());
    cmd.env("MYSQL_TEST_LOGIN_FILE", login);
    cmd.hide.push(password.to_owned());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(forward: Option<u16>) -> MyTarget<'static> {
        MyTarget { host: "db.example.org", port: 3307, forward, user: "-root" }
    }

    fn plain() -> MyTls {
        MyTls { args: vec!["--ssl-mode=DISABLED".into()], note: None }
    }

    /// The MySQL-family tools ask for a password only when `-p`/`--password` comes without a
    /// value; dbee never passes either, and the option file holds a `password=` line always, an
    /// empty one too, so the tool never falls back to another source or a prompt.
    #[test]
    fn mysql_family_args_can_never_prompt() {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        for password in ["", "pw"] {
            let run = RunDir::create(run.path().parent().unwrap()).unwrap();
            let mut cmd = ToolCommand::new("/usr/bin/mysqldump", &run);
            connect(&mut cmd, &run, &target(None), password, &plain()).unwrap();
            for a in &cmd.args {
                let a = a.to_string_lossy();
                assert!(!(a == "-p" || a.starts_with("--password") || (a.starts_with("-p") && !a.starts_with("--"))), "{a}");
            }
            let my_cnf = std::fs::read_to_string(run.path().join("my.cnf")).unwrap();
            assert_eq!(my_cnf, format!("[client]\npassword=\"{password}\"\n"));
        }
    }

    /// Directly the configured host and port; through SSH the forward's port on `127.0.0.1`; the
    /// TLS arguments as planned, then `--` and the names.
    #[test]
    fn mysql_args_have_user_target_tls_login_file_and_double_dash() {
        let base = RunDir::create(&crate::secrets::test_base()).unwrap();
        let tls = MyTls { args: vec!["--ssl-mode=VERIFY_CA".into(), "--ssl-ca=/etc/db/ca.pem".into()], note: None };
        for (forward, host, port) in [(None, "db.example.org", "3307"), (Some(40002), "127.0.0.1", "40002")] {
            // A run folder each: the option file is made once per run and never written over.
            let run = RunDir::create(base.path().parent().unwrap()).unwrap();
            let mut cmd = ToolCommand::new("/usr/bin/mysqldump", &run);
            connect(&mut cmd, &run, &target(forward), "pa\"ss", &tls).unwrap();
            cmd.names(&["--xml", "orders"]).unwrap();
            let args: Vec<String> = cmd.args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let my_cnf = run.path().join("my.cnf");
            assert_eq!(
                args,
                [
                    format!("--defaults-file={}", my_cnf.display()),
                    "--user=-root".into(),
                    format!("--host={host}"),
                    format!("--port={port}"),
                    "--protocol=TCP".into(),
                    "--ssl-mode=VERIFY_CA".into(),
                    "--ssl-ca=/etc/db/ca.pem".into(),
                    "--".into(),
                    "--xml".into(),
                    "orders".into(),
                ]
            );
            assert_eq!(std::fs::read_to_string(&my_cnf).unwrap(), "[client]\npassword=\"pa\\\"ss\"\n");
            let login = cmd.env.iter().find(|(n, _)| n == "MYSQL_TEST_LOGIN_FILE").map(|(_, v)| std::path::PathBuf::from(v)).unwrap();
            assert_eq!(std::fs::read(&login).unwrap(), b"");
            assert!(!format!("{:?} {:?}", cmd.args, cmd.env).contains("pa\\\"ss") && !format!("{:?}", cmd.env).contains("MYSQL_PWD"));
            assert_eq!(cmd.hide, ["pa\"ss"]);
        }

        let mut late = ToolCommand::new("/usr/bin/mariadb-dump", &base);
        late.flag("--no-data");
        assert!(matches!(connect(&mut late, &base, &target(None), "p", &tls), Err(CommandError::NotFirst)));
    }
}
