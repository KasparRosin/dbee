//! The connection part of a MySQL or MariaDB tool's command line (`mysqldump`, `mariadb-dump`):
//! the option file with the password first, `--user`, the bridge's address and the TLS arguments
//! of [`crate::tls::tls_plan`]. The tool always connects to dbee's bridge
//! ([`crate::tls::bridge`]) on `127.0.0.1`, over TCP.

use super::{CommandError, ToolCommand, os};
use crate::secrets::RunDir;
use crate::tls::BridgeTls;
use crate::tools::ToolFamily;

/// Starts `cmd`'s arguments: `--defaults-file=<my.cnf>` (written now; MySQL reads it only as the
/// first argument), `--user=<user>`, `--host=127.0.0.1`, `--port=<bridge>`, `--protocol=TCP`,
/// the TLS arguments; and `MYSQL_TEST_LOGIN_FILE=<empty file>` in its environment. `cmd` must have
/// no arguments yet. The database and table names come after, through [`ToolCommand::names`].
pub fn connect(
    cmd: &mut ToolCommand,
    run: &RunDir,
    family: ToolFamily,
    user: &str,
    password: &str,
    bridge_port: u16,
    tls: &BridgeTls,
) -> Result<(), CommandError> {
    if !cmd.args.is_empty() {
        return Err(CommandError::NotFirst);
    }
    let my_cnf = run.my_cnf(password)?;
    let login = run.empty_login_file()?;
    cmd.args.push(os("--defaults-file", &my_cnf));
    cmd.option("--user", user)?;
    cmd.flag("--host=127.0.0.1");
    cmd.option("--port", bridge_port.to_string())?;
    cmd.flag("--protocol=TCP");
    cmd.args.extend(tls.tool.args(family, &run.bridge_ca()));
    cmd.env("MYSQL_TEST_LOGIN_FILE", login);
    cmd.hide.push(password.to_owned());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::ToolSide;

    /// The MySQL-family tools ask for a password only when `-p`/`--password` comes without a
    /// value; dbee never passes either, and the option file holds a `password=` line always, an
    /// empty one too, so the tool never falls back to another source or a prompt.
    #[test]
    fn mysql_family_args_can_never_prompt() {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let tls = BridgeTls { upstream: None, tool: ToolSide::Plain { public_key: true } };
        for (family, password) in [(ToolFamily::Mysql, ""), (ToolFamily::Mariadb, ""), (ToolFamily::Mysql, "pw")] {
            let run = RunDir::create(run.path().parent().unwrap()).unwrap();
            let mut cmd = ToolCommand::new("/usr/bin/mysqldump", &run);
            connect(&mut cmd, &run, family, "u", password, 1, &tls).unwrap();
            for a in &cmd.args {
                let a = a.to_string_lossy();
                assert!(!(a == "-p" || a.starts_with("--password") || (a.starts_with("-p") && !a.starts_with("--"))), "{a}");
            }
            let my_cnf = std::fs::read_to_string(run.path().join("my.cnf")).unwrap();
            assert_eq!(my_cnf, format!("[client]\npassword=\"{password}\"\n"));
        }
    }

    #[test]
    fn mysql_args_have_user_login_file_and_double_dash() {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let tls = BridgeTls { upstream: Some((dbee_config::SslMode::VerifyFull, None)), tool: ToolSide::Verify };
        let mut cmd = ToolCommand::new("/usr/bin/mysqldump", &run);
        connect(&mut cmd, &run, ToolFamily::Mysql, "-root", "pa\"ss", 40002, &tls).unwrap();
        cmd.names(&["--xml", "orders"]).unwrap();
        let args: Vec<String> = cmd.args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let my_cnf = run.path().join("my.cnf");
        assert_eq!(
            args,
            [
                format!("--defaults-file={}", my_cnf.display()),
                "--user=-root".into(),
                "--host=127.0.0.1".into(),
                "--port=40002".into(),
                "--protocol=TCP".into(),
                "--ssl-mode=VERIFY_IDENTITY".into(),
                format!("--ssl-ca={}", run.bridge_ca().display()),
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

        let mut late = ToolCommand::new("/usr/bin/mariadb-dump", &run);
        late.flag("--no-data");
        assert!(matches!(connect(&mut late, &run, ToolFamily::Mariadb, "u", "p", 1, &tls), Err(CommandError::NotFirst)));
    }
}
