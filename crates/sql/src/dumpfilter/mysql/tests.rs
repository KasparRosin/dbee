use proptest::prelude::*;

use super::*;
use crate::splitter::{Piece, Splitter};

/// The pieces of `sql` as the splitter hands them out.
fn pieces(sql: &[u8]) -> Vec<Piece> {
    let mut s = Splitter::new(Dialect::MySql);
    s.push(sql).unwrap();
    s.finish();
    let mut out = Vec::new();
    while let Some(p) = s.next_piece().unwrap() {
        out.push(p);
    }
    out
}

fn st(sql: &str) -> Statement {
    match pieces(format!("{sql};\n").as_bytes()).into_iter().next() {
        Some(Piece::Statement(st)) => st,
        other => panic!("{sql}: {other:?}"),
    }
}

const OTHERS: &[&str] = &["shop", "prod", "Other Db", "a.b", "we`ird", "session"];

fn others() -> Vec<String> {
    OTHERS.iter().map(|s| (*s).to_owned()).collect()
}

fn verdict(sql: &str) -> Verdict {
    let others = others();
    Filter::new().statement(&st(sql), &Target { database: "m4_new", others: &others, own: None })
}

#[track_caller]
fn refused(sql: &str) {
    let v = verdict(sql);
    assert!(matches!(v, Verdict::Refuse { .. }), "{sql}: {v:?}");
}

#[track_caller]
fn passes(sql: &str) {
    assert_eq!(verdict(sql), Verdict::Pass, "{sql}");
}

#[track_caller]
fn dropped(sql: &str) {
    let v = verdict(sql);
    assert!(matches!(v, Verdict::Drop { .. }), "{sql}: {v:?}");
}

/// The statements mysqldump 26.10 and mariadb-dump 13 write for a database of tables and views
/// (seen in their default output from every test server).
#[test]
fn passes_what_the_tools_write() {
    let all = [
        "/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */",
        "/*!50503 SET NAMES utf8mb4 */",
        "/*!40101 SET NAMES utf8mb4 */",
        "/*!40103 SET @OLD_TIME_ZONE=@@TIME_ZONE */",
        "/*!40103 SET TIME_ZONE='+00:00' */",
        "/*!40014 SET @OLD_UNIQUE_CHECKS=@@UNIQUE_CHECKS, UNIQUE_CHECKS=0 */",
        "/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */",
        "/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */",
        "/*!40111 SET @OLD_SQL_NOTES=@@SQL_NOTES, SQL_NOTES=0 */",
        "/*M!100616 SET @OLD_NOTE_VERBOSITY=@@NOTE_VERBOSITY, NOTE_VERBOSITY=0 */",
        "SET @MYSQLDUMP_TEMP_LOG_BIN = @@SESSION.SQL_LOG_BIN",
        "/*!40101 SET @saved_cs_client     = @@character_set_client */",
        "/*!50503 SET character_set_client = utf8mb4 */",
        "/*!40101 SET character_set_client = @saved_cs_client */",
        "SET @OLD_AUTOCOMMIT=@@AUTOCOMMIT, @@AUTOCOMMIT=0",
        "SET AUTOCOMMIT=@OLD_AUTOCOMMIT",
        "COMMIT",
        "/*!50001 SET collation_connection      = utf8mb4_0900_ai_ci */",
        "/*!40101 SET SQL_MODE=@OLD_SQL_MODE */",
        "/*!40111 SET SQL_NOTES=@OLD_SQL_NOTES */",
        "DROP TABLE IF EXISTS `all_types`",
        "CREATE TABLE `t` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `a` varchar(10) DEFAULT 'x',\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB AUTO_INCREMENT=4 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci",
        "CREATE TABLE `audit_log` (`id` int) ENGINE=MyISAM",
        "CREATE TABLE `events` (`at` date) ENGINE=InnoDB\n/*!50500 PARTITION BY RANGE  COLUMNS(`at`)\n(PARTITION p2025 VALUES LESS THAN ('2026-01-01') ENGINE = InnoDB) */",
        "/*!40000 ALTER TABLE `all_types` DISABLE KEYS */",
        "/*!40000 ALTER TABLE `all_types` ENABLE KEYS */",
        "INSERT INTO `t` VALUES (1,'a\\'b',NULL,-1.5,0xA5,_binary 'x\\0',X'00',b'101',1e10),(2,'',DEFAULT,TRUE,FALSE,-0,+3,'2025-06-01 12:34:56.789',_utf8mb4 0x41)",
        "INSERT IGNORE INTO `t` (`a`, `b`) VALUES (1,2)",
        "REPLACE INTO `t` VALUES (1)",
        "/*!50001 DROP VIEW IF EXISTS `customer_counts`*/",
        "/*!50001 CREATE VIEW `customer_counts` AS SELECT \n 1 AS `customer_id`,\n 1 AS `name`*/",
        "/*!50001 CREATE ALGORITHM=UNDEFINED */\n/*!50013 DEFINER=`root`@`localhost` SQL SECURITY DEFINER */\n/*!50001 VIEW `customer_counts` AS select `c`.`id` AS `customer_id`,count(`o`.`id`) AS `orders` from (`customers` `c` left join `orders` `o` on((`o`.`customer_id` = `c`.`id`))) group by `c`.`id` */",
        "/*!50001 CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`localhost` SQL SECURITY DEFINER VIEW `v` AS select `t`.`a` AS `a` from `t` */",
        "START TRANSACTION",
        "SELECT SETVAL(`s`, 1001, 0)",
        "DO SETVAL(`seq`, 1100, 0)",
        "CREATE SEQUENCE `s` start with 1 minvalue 1 maxvalue 9223372036854775806 increment by 1 cache 1000 nocycle ENGINE=InnoDB",
        "/*!80002 ANALYZE TABLE `t` UPDATE HISTOGRAM ON `a`, `b` WITH 100 BUCKETS */",
    ];
    // Through one filter, in this order: a setting is restored from the variable that saved it.
    for (sql, v) in all.iter().zip(verdicts(&all)) {
        assert_eq!(v, Verdict::Pass, "{sql}");
    }
}

#[test]
fn routines_triggers_and_events_pass_with_their_bodies() {
    let file = "DELIMITER ;;\n\
        /*!50003 CREATE*/ /*!50017 DEFINER=`root`@`%`*/ /*!50003 TRIGGER `t_bi` BEFORE INSERT ON `t` FOR EACH ROW BEGIN SET NEW.b = UPPER(NEW.a); SET NEW.c = 1; END */;;\n\
        /*!50003 CREATE*/ /*!50020 DEFINER=`root`@`localhost`*/ /*!50003 PROCEDURE `p`(IN x INT)\nBEGIN\n  SET @s = CONCAT('SELECT ', x);\n  PREPARE q FROM @s;\n  EXECUTE q;\n  DEALLOCATE PREPARE q;\nEND */;;\n\
        /*!50003 CREATE*/ /*!50020 DEFINER=`root`@`localhost`*/ /*!50003 FUNCTION `f`(x INT) RETURNS int\n    DETERMINISTIC\nRETURN x + 1 */;;\n\
        /*!50106 CREATE*/ /*!50117 DEFINER=`root`@`localhost`*/ /*!50106 EVENT `e` ON SCHEDULE EVERY 1 DAY STARTS '2037-01-01 00:00:00' ON COMPLETION NOT PRESERVE ENABLE DO INSERT INTO `t` (a) VALUES ('tick') */ ;;\n\
        DELIMITER ;\n";
    let others = others();
    let t = Target { database: "m4_new", others: &others, own: None };
    let mut f = Filter::new();
    let mut n = 0;
    for p in pieces(file.as_bytes()) {
        let Piece::Statement(s) = p else { panic!("{p:?}") };
        assert_eq!(f.statement(&s, &t), Verdict::Pass, "{}", String::from_utf8_lossy(&s.text));
        n += 1;
    }
    assert_eq!(n, 4);
}

#[test]
fn dynamic_statements_only_in_a_procedure() {
    refused("CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN PREPARE q FROM @s; EXECUTE q; END");
    refused("CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN PREPARE q FROM @s; EXECUTE q; END");
    refused("PREPARE q FROM 'DROP TABLE keep'");
    refused("EXECUTE q");
}

#[test]
fn binlog_and_gtid_lines_dropped() {
    dropped("SET @@SESSION.SQL_LOG_BIN= 0");
    dropped("SET @@SESSION.SQL_LOG_BIN = @MYSQLDUMP_TEMP_LOG_BIN");
    dropped("SET @@GLOBAL.GTID_PURGED=/*!80000 '+'*/ ''");
    dropped("SET @@GLOBAL.GTID_PURGED='3E11FA47-71CA-11E1-9E33-C80AA9429562:1-5'");
}

#[test]
fn global_persist_and_password_sets_refused_anywhere_in_the_list() {
    for sql in [
        "SET GLOBAL sql_mode = ''",
        "SET @@GLOBAL.sql_mode = ''",
        "SET @a = 1, GLOBAL max_connections = 1",
        "SET @a = 1, @@GLOBAL.read_only = 1",
        "SET PERSIST sql_mode = ''",
        "SET @@PERSIST.max_connections = 1",
        "SET PERSIST_ONLY max_connections = 1",
        "SET PASSWORD = 'x'",
        "SET PASSWORD FOR root = 'x'",
        "SET ROLE ALL",
        "SET DEFAULT ROLE ALL TO root",
        "SET SESSION sql_mode = ''",
        "SET LOCAL sql_mode = ''",
        "SET @@LOCAL.sql_mode = ''",
        "SET max_execution_time = 1",
        "SET sql_log_bin = 0",
        "SET @@SESSION.GTID_NEXT = 'x'",
        "SET @a = (SELECT 1)",
        "SET @a = CONCAT('a', 'b')",
        "SET @a = other.f()",
        "SET sql_mode = DEFAULT",
        "SET time_zone = @@GLOBAL.time_zone",
        "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
        "SET STATEMENT max_statement_time=1 FOR SELECT 1",
        "SET CHARACTER SET gbk",
        "SET NAMES gbk",
        "SET NAMES sjis COLLATE sjis_bin",
        "SET character_set_client = big5",
    ] {
        refused(sql);
    }
}

/// `ANSI_QUOTES` makes `"…"` a name and `NO_BACKSLASH_ESCAPES` makes `\` plain: a file that turns
/// either on would be read differently by the server and the filter, so it is refused, also in
/// the combination modes that hold `ANSI_QUOTES`.
#[test]
fn a_sql_mode_that_changes_quotes_refused() {
    for mode in ["ANSI_QUOTES", "NO_AUTO_VALUE_ON_ZERO,ansi_quotes", "NO_BACKSLASH_ESCAPES", "ANSI", "ORACLE", "postgresql", " MSSQL"] {
        refused(&format!("SET sql_mode = '{mode}'"));
        refused(&format!("/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='{mode}' */"));
    }
    passes("SET sql_mode = 'NO_AUTO_VALUE_ON_ZERO,STRICT_TRANS_TABLES'");
    passes(
        "/*!50003 SET sql_mode              = 'ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION' */",
    );
    let v = verdicts(&["/*!50003 SET @saved_sql_mode       = @@sql_mode */", "/*!50003 SET sql_mode              = @saved_sql_mode */"]);
    assert_eq!(v, [Verdict::Pass, Verdict::Pass]);
    // A "…" string is a name under ANSI_QUOTES: a value written so is refused.
    refused("INSERT INTO t VALUES (\"a\")");
}

#[test]
fn use_and_create_database_of_own_dropped_other_refused() {
    let others = others();
    let t = Target { database: "m4_new", others: &others, own: None };
    let mut f = Filter::new();
    let v = |f: &mut Filter, sql: &str| f.statement(&st(sql), &t);
    assert!(matches!(
        v(
            &mut f,
            "CREATE DATABASE /*!32312 IF NOT EXISTS*/ `shop` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci */ /*!80016 DEFAULT ENCRYPTION='N' */"
        ),
        Verdict::Drop { .. }
    ));
    assert!(matches!(v(&mut f, "USE `shop`"), Verdict::Drop { .. }));
    assert!(matches!(v(&mut f, "USE shop"), Verdict::Drop { .. }));
    assert!(matches!(v(&mut f, "USE `prod`"), Verdict::Refuse { .. }));
    assert!(matches!(v(&mut f, "CREATE DATABASE `prod`"), Verdict::Refuse { .. }));
    // A file whose first statement is `USE <the live database>`: its statements still go into the
    // new database, never into that one.
    let mut f = Filter::new();
    assert!(matches!(v(&mut f, "USE target"), Verdict::Drop { .. }));
    assert_eq!(v(&mut f, "DROP TABLE keep"), Verdict::Pass);
    // `--databases` writes `USE` of its database again before the final views: dropped.
    assert!(matches!(v(&mut f, "USE target"), Verdict::Drop { .. }));
    assert!(matches!(v(&mut f, "USE other"), Verdict::Refuse { .. }));
    let mut f = Filter::new();
    assert_eq!(v(&mut f, "CREATE TABLE t (a int)"), Verdict::Pass);
    assert!(matches!(v(&mut f, "USE target"), Verdict::Refuse { .. }));
    for sql in ["DROP DATABASE shop", "DROP SCHEMA IF EXISTS m4_new", "ALTER DATABASE shop CHARACTER SET latin1"] {
        refused(sql);
    }
}

/// Every name is checked whole, wherever it stands: another database of the server, the
/// server's own, a three-part name, a name in a list, in a body, in an executable comment.
#[test]
fn other_database_names_refused_in_every_position() {
    for sql in [
        "INSERT INTO shop.t VALUES (1)",
        "INSERT INTO `shop`.`t` VALUES (1)",
        "INSERT INTO `Other Db`.t VALUES (1)",
        "INSERT INTO `a.b`.t VALUES (1)",
        "INSERT INTO `we``ird`.t VALUES (1)",
        "INSERT INTO SHOP.t VALUES (1)",
        "INSERT INTO shop . t VALUES (1)",
        "INSERT INTO shop/**/.t VALUES (1)",
        "INSERT INTO shop.1t VALUES (1)",
        "INSERT INTO t /*!40000 , shop.x */ VALUES (1)",
        "INSERT INTO mysql.user VALUES (1)",
        "INSERT INTO sys.sys_config VALUES (1)",
        "INSERT INTO performance_schema.setup_instruments VALUES (1)",
        "INSERT INTO a.b.c VALUES (1)",
        "INSERT INTO m4_new.t.x VALUES (1)",
        "DROP TABLE a, shop.b",
        "DROP TABLE IF EXISTS `t`, `prod`.`users`",
        "DROP VIEW v, mysql.v",
        "CREATE TABLE shop.t (a int)",
        "CREATE TABLE t (a int, FOREIGN KEY (a) REFERENCES shop.p (id))",
        "CREATE TABLE t (a int) ENGINE=MERGE UNION=(t1, shop.t2)",
        "CREATE TABLE t (a int DEFAULT nextval(shop.s))",
        "CREATE VIEW v AS SELECT * FROM shop.customers",
        "CREATE VIEW v AS SELECT (SELECT max(x) FROM prod.t) AS m",
        "CREATE VIEW v AS SELECT * FROM t JOIN shop.u ON t.a = u.a",
        "CREATE TRIGGER tr BEFORE INSERT ON shop.t FOR EACH ROW SET NEW.a = 1",
        "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW DELETE FROM shop.keep",
        "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW BEGIN UPDATE `prod`.`users` SET a = 1; END",
        "CREATE PROCEDURE p() BEGIN DROP TABLE shop.keep; END",
        "CREATE PROCEDURE shop.p() SELECT 1",
        "CREATE FUNCTION f() RETURNS int RETURN (SELECT count(*) FROM shop.t)",
        "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO DELETE FROM shop.keep",
        "CREATE EVENT shop.e ON SCHEDULE EVERY 1 DAY DO SELECT 1",
        "ALTER TABLE shop.t DISABLE KEYS",
        "ANALYZE TABLE shop.t UPDATE HISTOGRAM ON a",
        "SELECT SETVAL(shop.s, 1, 0)",
        "CREATE TABLE t (a int) /*!50100 PARTITION BY HASH (a) */ COMMENT 'x' ENGINE=InnoDB, shop.x",
        "CREATE PROCEDURE p() CALL shop.p2()",
        "CREATE VIEW v AS SELECT session.t.a FROM t",
    ] {
        refused(sql);
    }
    // The new database's own name inside a definition, and information_schema read by one, pass.
    passes("CREATE VIEW v AS SELECT a FROM m4_new.t");
    passes("CREATE VIEW v AS SELECT table_name FROM information_schema.tables");
    refused("INSERT INTO information_schema.t VALUES (1)");
    // Table and alias names that are no database of the server pass.
    passes("CREATE VIEW v AS SELECT orders.a, o.b FROM orders JOIN orders o ON o.a = orders.a");
}

/// A comment inside a name, a quote inside a backquoted name, and dots inside one: the name the
/// server reads is the one checked.
#[test]
fn quoted_names_with_dots_and_backquotes_are_one_part() {
    passes("INSERT INTO `shop.t` VALUES (1)");
    passes("INSERT INTO `shop``.t` VALUES (1)");
    refused("INSERT INTO `shop`.`t``x` VALUES (1)");
}

#[test]
fn client_words_and_backslash_lines_refused() {
    for sql in ["source /etc/passwd", "system rm -rf /", "charset gbk", "connect other", "ego", "\\! rm -rf /", "\\. evil.sql"] {
        match pieces(format!("{sql};\n").as_bytes()).into_iter().next() {
            Some(Piece::Statement(s)) => {
                let others = others();
                let v = Filter::new().statement(&s, &Target { database: "m4_new", others: &others, own: None });
                assert!(matches!(v, Verdict::Refuse { .. }), "{sql}: {v:?}");
            }
            Some(Piece::Line(l)) => assert!(matches!(line(&l), Verdict::Refuse { .. }), "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
    let sandbox = pieces(b"/*M!999999\\- enable the sandbox mode */ \nSELECT 1;\n");
    let Some(Piece::Line(l)) = sandbox.first() else { panic!("{sandbox:?}") };
    assert!(matches!(line(l), Verdict::Drop { .. }));
}

#[test]
fn lock_and_unlock_tables_dropped() {
    dropped("LOCK TABLES `t` WRITE");
    dropped("LOCK TABLES `t` READ /*!32311 LOCAL */, `u` WRITE");
    dropped("UNLOCK TABLES");
    refused("LOCK TABLES `t` WRITE, `u` WRITE (SELECT 1)");
    refused("LOCK INSTANCE FOR BACKUP");
}

#[test]
fn refuses_each_named_example() {
    for sql in [
        "GRANT ALL ON *.* TO 'evil'@'%'",
        "GRANT SELECT ON t TO root",
        "REVOKE ALL ON *.* FROM root",
        "CREATE USER evil IDENTIFIED BY 'x'",
        "DROP USER root",
        "ALTER USER root IDENTIFIED BY 'x'",
        "RENAME USER a TO b",
        "CREATE ROLE r",
        "INSTALL PLUGIN x SONAME 'x.so'",
        "UNINSTALL PLUGIN x",
        "INSTALL COMPONENT 'file://x'",
        "CREATE FUNCTION f RETURNS STRING SONAME 'evil.so'",
        "CREATE AGGREGATE FUNCTION f RETURNS STRING SONAME 'evil.so'",
        "FLUSH PRIVILEGES",
        "KILL 1",
        "KILL QUERY 1",
        "SHUTDOWN",
        "LOAD DATA INFILE '/etc/passwd' INTO TABLE t",
        "LOAD DATA LOCAL INFILE '/etc/passwd' INTO TABLE t",
        "LOAD XML INFILE 'x' INTO TABLE t",
        "SELECT * FROM t INTO OUTFILE '/tmp/x'",
        "SELECT * FROM t INTO DUMPFILE '/tmp/x'",
        "SELECT 1 INTO @x",
        "SELECT sleep(10)",
        "SELECT SETVAL(s, (SELECT 1), 0)",
        "SELECT SETVAL(s, 1, 0), 2",
        "CHANGE MASTER TO MASTER_HOST='x'",
        "CHANGE REPLICATION SOURCE TO SOURCE_HOST='x'",
        "START SLAVE",
        "START REPLICA",
        "PURGE BINARY LOGS BEFORE NOW()",
        "RESET MASTER",
        "CLONE INSTANCE FROM root@h:3306 IDENTIFIED BY 'x'",
        "HANDLER t OPEN",
        "CALL p()",
        "DO sleep(1)",
        "DELETE FROM t",
        "UPDATE t SET a = 1",
        "TRUNCATE TABLE t",
        "RENAME TABLE t TO shop.t",
        "RENAME TABLE t TO u",
        "ALTER TABLE t ADD COLUMN x int",
        "ALTER TABLE t RENAME TO shop.t",
        "ALTER EVENT e ENABLE",
        "CREATE SERVER s FOREIGN DATA WRAPPER mysql OPTIONS (HOST 'x')",
        "CREATE TABLE t (a int) DATA DIRECTORY = '/tmp'",
        "CREATE TABLE t (a int) INDEX DIRECTORY = '/tmp'",
        "CREATE TABLE t (a int) ENGINE=FEDERATED CONNECTION='mysql://u@h/db/t'",
        "CREATE TABLE t (a int) ENGINE=CONNECT TABLE_TYPE=DOS FILE_NAME='/etc/passwd'",
        "CREATE TABLE t (a int) ENGINE=SPIDER COMMENT='host \"x\"'",
        "CREATE TABLE t (a int) ENGINE = 'FEDERATED'",
        "CREATE TABLE t LIKE u",
        "CREATE TABLE t SELECT * FROM u",
        "CREATE TABLE t AS SELECT 1",
        "CREATE TEMPORARY TABLE t (a int)",
        "CREATE TABLESPACE ts ADD DATAFILE 'x'",
        "CREATE INDEX i ON t (a)",
        "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW BEGIN GRANT ALL ON *.* TO evil; END",
        "CREATE EVENT e ON SCHEDULE AT CURRENT_TIMESTAMP DO DROP DATABASE shop",
        "CREATE EVENT e ON SCHEDULE AT CURRENT_TIMESTAMP DO CREATE USER evil",
        "CREATE PROCEDURE p() BEGIN SET GLOBAL read_only = 1; END",
        "CREATE PROCEDURE p() BEGIN SELECT * FROM t INTO OUTFILE '/tmp/x'; END",
        "CREATE PROCEDURE p() BEGIN KILL 1; END",
        "CREATE PROCEDURE p() BEGIN SET sql_log_bin = 0; END",
        "BEGIN",
        "ROLLBACK",
        "XA START 'x'",
        "SAVEPOINT a",
        "/*!40101 SET @a = 1; DROP TABLE keep */",
    ] {
        refused(sql);
    }
}

#[test]
fn insert_values_literals_only() {
    for sql in [
        "INSERT INTO t VALUES (sleep(10))",
        "INSERT INTO t VALUES ((SELECT 1))",
        "INSERT INTO t VALUES (1 + 1)",
        "INSERT INTO t VALUES (a)",
        "INSERT INTO t VALUES (@x)",
        "INSERT INTO t VALUES (@@version)",
        "INSERT INTO t VALUES ('a' 'b')",
        "INSERT INTO t VALUES (CONVERT('a' USING utf8mb4))",
        "INSERT INTO t VALUES (_binary)",
        "INSERT INTO t VALUES (_binary f())",
        "INSERT INTO t VALUES (1) ON DUPLICATE KEY UPDATE a = sleep(1)",
        "INSERT INTO t SELECT * FROM u",
        "INSERT INTO t SET a = 1",
        "INSERT INTO t (a) VALUES (1) AS n",
        "INSERT INTO t (f()) VALUES (1)",
        "INSERT INTO t VALUES (load_file('/etc/passwd'))",
        "INSERT LOW_PRIORITY INTO t VALUES (1)",
    ] {
        refused(sql);
    }
}

/// A statement the tools write that holds bytes that are not UTF-8 (a binary column without
/// `--hex-blob`) is read as the server reads it.
#[test]
fn bytes_that_are_not_utf8_inside_strings_pass() {
    let mut sql = b"INSERT INTO `t` VALUES (1,'".to_vec();
    sql.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef, b'\\', b'\'', 0xff]);
    sql.extend_from_slice(b"');\n");
    let others = others();
    let s = match pieces(&sql).into_iter().next() {
        Some(Piece::Statement(s)) => s,
        other => panic!("{other:?}"),
    };
    assert_eq!(Filter::new().statement(&s, &Target { database: "m4_new", others: &others, own: None }), Verdict::Pass);
}

proptest! {
    #[test]
    fn never_panics(text in proptest::collection::vec(any::<u8>(), 0..200)) {
        let others = others();
        let t = Target { database: "m4_new", others: &others, own: None };
        let st = Statement { text: text.clone(), line: 1, offset: 0, keywords: Vec::new(), names: Vec::new(), inner_semicolon: false, copy_from_stdin: false };
        let _ = Filter::new().statement(&st, &t);
        let _ = line(&Line { text, line: 1, offset: 0 });
    }

    /// Whatever words a statement is made of, one that names another database of the server
    /// with a dot never passes.
    #[test]
    fn never_passes_a_name_in_another_database(words in proptest::collection::vec(prop_oneof![
        Just("INSERT"), Just("INTO"), Just("VALUES"), Just("("), Just(")"), Just(","), Just("'x'"), Just("1"), Just("CREATE"),
        Just("TABLE"), Just("VIEW"), Just("TRIGGER"), Just("DROP"), Just("IF"), Just("EXISTS"), Just("SELECT"), Just("FROM"),
        Just("t"), Just("`t`"), Just("SET"), Just("@a"), Just("="), Just("/*!50003"), Just("*/"), Just("ON"), Just("FOR"),
        Just("EACH"), Just("ROW"), Just("BEGIN"), Just("END"), Just("SETVAL"), Just("LOCK"), Just("TABLES"), Just("WRITE"),
        Just("ALTER"), Just("DISABLE"), Just("KEYS"), Just("USE"), Just("DEFINER"), Just("`root`@`h`")
    ], 0..14), at in 0usize..15, spelling in 0usize..5) {
        let name = ["shop.t", "`shop`.`t`", "SHOP . t", "prod.`x`", "mysql.user"][spelling];
        let mut words: Vec<&str> = words;
        let at = at.min(words.len());
        words.insert(at, name);
        let sql = words.join(" ");
        let others = others();
        let t = Target { database: "m4_new", others: &others, own: None };
        let st = Statement { text: sql.clone().into_bytes(), line: 1, offset: 0, keywords: Vec::new(), names: Vec::new(), inner_semicolon: false, copy_from_stdin: false };
        let v = Filter::new().statement(&st, &t);
        prop_assert!(!matches!(v, Verdict::Pass), "{sql}: {v:?}");
    }
}

/// A `DELIMITER` that makes `;` ordinary, and an executable comment holding a `;`: two statements
/// in one text, refused (the server would refuse the text too: one statement per message).
#[test]
fn a_statement_hidden_after_a_delimiter_or_in_a_comment_refused() {
    let others = others();
    let t = Target { database: "m4_new", others: &others, own: None };
    for file in [
        &b"DELIMITER //\nINSERT INTO t VALUES (1); DROP TABLE keep//\n"[..],
        b"DELIMITER //\nCOMMIT; DROP DATABASE shop//\n",
        b"/*!40101 SET @a = 1; DROP TABLE keep */;\n",
        b"DELIMITER ;;\nUSE m4_new; DROP TABLE keep;;\n",
    ] {
        let Some(Piece::Statement(s)) = pieces(file).into_iter().next() else { panic!() };
        let v = Filter::new().statement(&s, &t);
        assert!(matches!(v, Verdict::Refuse { .. }), "{}: {v:?}", String::from_utf8_lossy(file));
    }
}

/// What every test server's dump of [`SOURCE`] is made with: options, and whether `--databases`
/// names the database (so the file holds `CREATE DATABASE` and `USE`).
const OPTIONS: &[(&[&str], bool)] = &[
    (&[], false),
    (&["--routines", "--events", "--triggers"], false),
    (&["--single-transaction", "--routines", "--events"], false),
    (&["--skip-extended-insert", "--hex-blob", "--routines"], false),
    (&["--routines", "--events"], true),
];

/// A database with what a dump writes: tables with every kind of value (bytes that are not UTF-8
/// among them), a view, a trigger, a procedure that builds a statement, a function and an event;
/// on MariaDB also a sequence that a table's default reads.
fn source(name: &str, mariadb: bool) -> String {
    let sequence = if mariadb {
        "CREATE SEQUENCE seq START WITH 100; CREATE TABLE numbered (id INT NOT NULL DEFAULT nextval(seq) PRIMARY KEY, v TEXT); \
         INSERT INTO numbered (v) VALUES ('a'), ('b');"
    } else {
        ""
    };
    format!(
        "CREATE DATABASE `{name}` CHARACTER SET utf8mb4; USE `{name}`; \
         CREATE TABLE items (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(40), note TEXT, bin VARBINARY(16), j JSON, d DECIMAL(10,2), at DATETIME(3), up VARCHAR(40)) ENGINE=InnoDB; \
         INSERT INTO items (name, note, bin, j, d, at) VALUES ('a''b', 'back\\\\slash \"q\" ;', UNHEX('00DEADBEEF5C27FF'), '{{\"k\": [1, 2]}}', -12.5, '2025-06-01 12:34:56.789'), (NULL, NULL, NULL, NULL, NULL, NULL); \
         CREATE TABLE logs (id INT PRIMARY KEY, msg TEXT) ENGINE=MyISAM; \
         CREATE VIEW item_names AS SELECT i.id, i.name, (SELECT count(*) FROM logs l WHERE l.id = i.id) AS n FROM items i; \
         {sequence} \
         \nDELIMITER //\n\
         CREATE TRIGGER items_bi BEFORE INSERT ON items FOR EACH ROW BEGIN SET NEW.up = UPPER(NEW.name); SET NEW.d = IFNULL(NEW.d, 0); END // \n\
         CREATE PROCEDURE count_of(IN t VARCHAR(64)) BEGIN SET @s = CONCAT('SELECT count(*) FROM ', t); PREPARE q FROM @s; EXECUTE q; DEALLOCATE PREPARE q; END // \n\
         CREATE FUNCTION plus_one(x INT) RETURNS INT DETERMINISTIC RETURN x + 1 // \n\
         CREATE EVENT tidy ON SCHEDULE EVERY 1 DAY STARTS '2037-01-01 00:00:00' DO DELETE FROM logs WHERE id < 0 // \n\
         \nDELIMITER ;\n"
    )
}

/// Every file each dump tool of the machine writes of [`source`], from every MySQL-family test
/// server, with each of [`OPTIONS`]: every statement passes or is dropped, nothing is refused. A
/// tool that cannot dump from a server of the other family is said so, not counted; each tool
/// dumps every server of its own family.
#[test]
fn default_files_pass() {
    let db = dbee_testkit::require_testdb!();
    let tools = [
        ("mysqldump", dbee_testkit::require_tool!(dbee_testkit::on_path("mysqldump"), "mysqldump 26.10"), "--ssl-mode=DISABLED"),
        ("mariadb-dump", dbee_testkit::require_tool!(dbee_testkit::on_path("mariadb-dump"), "mariadb-dump 13"), "--skip-ssl"),
    ];
    let out = dbee_testkit::repo_root().join("target/mysql-dumps");
    std::fs::create_dir_all(&out).unwrap();
    let mut checked = 0;
    for server in db.servers_of(&[dbee_testkit::Kind::MySql, dbee_testkit::Kind::MariaDb]) {
        let mariadb = server.kind == dbee_testkit::Kind::MariaDb;
        let name = dbee_testkit::unique("m4_src");
        let _drop = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS `{name}`")]);
        dbee_testkit::mysql(server, &source(&name, mariadb)).unwrap();
        let list = dbee_testkit::mysql(server, "SHOW DATABASES").unwrap();
        let others: Vec<String> = list.lines().map(str::to_owned).collect();
        for (tool, path, tls) in &tools {
            let own_family = (*tool == "mariadb-dump") == mariadb;
            for (n, (options, databases)) in OPTIONS.iter().enumerate() {
                let mut c = dbee_testkit::dump_command(path, server).unwrap();
                c.arg(tls);
                c.args(*options);
                if *databases {
                    c.arg("--databases");
                }
                c.arg(&name);
                let made = c.output().unwrap();
                if !made.status.success() {
                    assert!(!own_family, "{tool} {options:?} on {}: {}", server.name, String::from_utf8_lossy(&made.stderr));
                    eprintln!(
                        "{tool} {options:?} cannot dump {}: {}",
                        server.name,
                        String::from_utf8_lossy(&made.stderr).lines().next().unwrap_or("")
                    );
                    continue;
                }
                let file = out.join(format!("{}-{tool}-{n}.sql", server.name));
                std::fs::write(&file, &made.stdout).unwrap();
                assert!(super::super::trailer::complete(super::super::trailer::Maker::MysqlDump, &made.stdout), "{}", file.display());
                let t = Target { database: "m4_new", others: &others, own: Some(&name) };
                let mut f = Filter::new();
                for p in pieces(&made.stdout) {
                    let v = match &p {
                        Piece::Statement(s) => f.statement(s, &t),
                        Piece::Line(l) => f.line(l),
                        other => panic!("{other:?}"),
                    };
                    if let Verdict::Refuse { why } = &v {
                        let text = match &p {
                            Piece::Statement(s) => String::from_utf8_lossy(&s.text).chars().take(300).collect::<String>(),
                            Piece::Line(l) => String::from_utf8_lossy(&l.text).into_owned(),
                            _ => String::new(),
                        };
                        panic!("{}: refused ({why}): {text}", file.display());
                    }
                }
                checked += 1;
            }
        }
    }
    assert!(checked >= 25, "{checked} files");
}

/// Where a statement names its object at its top level, a database-qualified name is refused
/// whatever the server holds, the new database's own name and the file's included.
#[test]
fn a_qualified_object_name_at_the_top_level_refused_whatever_the_server_lists() {
    let t = Target { database: "m4_new", others: &[], own: None };
    for sql in [
        "INSERT INTO own.t VALUES (1)",
        "INSERT INTO m4_new.t VALUES (1)",
        "REPLACE INTO own.t VALUES (1)",
        "CREATE TABLE own.t (a int)",
        "CREATE TABLE t (a int, FOREIGN KEY (a) REFERENCES own.p (id))",
        "CREATE TABLE t (a int) ENGINE=MERGE UNION=(t1, own.t2)",
        "CREATE VIEW own.v AS SELECT 1",
        "CREATE OR REPLACE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW own.v AS SELECT 1",
        "CREATE SEQUENCE own.s",
        "CREATE PROCEDURE own.p() SELECT 1",
        "CREATE FUNCTION own.f() RETURNS int RETURN 1",
        "CREATE EVENT own.e ON SCHEDULE EVERY 1 DAY DO SELECT 1",
        "CREATE TRIGGER own.tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = 1",
        "CREATE TRIGGER tr BEFORE INSERT ON own.t FOR EACH ROW SET NEW.a = 1",
        "DROP TABLE IF EXISTS a, own.b",
        "DROP VIEW own.v",
        "DROP TRIGGER own.tr",
        "ALTER TABLE own.t DISABLE KEYS",
        "ANALYZE TABLE own.t UPDATE HISTOGRAM ON a",
        "SELECT SETVAL(own.s, 1, 0)",
        "LOCK TABLES t WRITE, own.u WRITE",
    ] {
        let v = Filter::new().statement(&st(sql), &t);
        assert!(matches!(v, Verdict::Refuse { .. }), "{sql}: {v:?}");
    }
}

proptest! {
    /// For any list of the server's databases: a text naming an object with a database
    /// qualifier at its top level never passes, nor one with a dotted name whose first part is
    /// in the list.
    #[test]
    fn no_qualified_object_and_no_listed_database_passes(
        list in proptest::collection::vec(prop_oneof![Just("shop"), Just("prod"), Just("x y"), Just("n")], 0..4),
        form in 0usize..10,
        db in prop_oneof![Just("own"), Just("shop"), Just("prod"), Just("x y"), Just("n")],
    ) {
        let others: Vec<String> = list.iter().map(|d| (*d).to_owned()).collect();
        let t = Target { database: "m4_new", others: &others, own: None };
        let q = format!("`{db}`.`t`");
        let top = [
            format!("INSERT INTO {q} VALUES (1)"),
            format!("CREATE TABLE {q} (a int)"),
            format!("DROP TABLE IF EXISTS a, {q}"),
            format!("CREATE VIEW {q} AS SELECT 1"),
            format!("CREATE TRIGGER tr BEFORE INSERT ON {q} FOR EACH ROW SET NEW.a = 1"),
            format!("ALTER TABLE {q} ENABLE KEYS"),
            format!("CREATE TABLE t (a int REFERENCES {q} (a))"),
            format!("SELECT SETVAL({q}, 1, 0)"),
            format!("REPLACE INTO {q} VALUES (1)"),
            format!("CREATE PROCEDURE {q}() SELECT 1"),
        ];
        let sql = top[form].clone();
        let v = Filter::new().statement(&st(&sql), &t);
        prop_assert!(!matches!(v, Verdict::Pass), "{sql}: {v:?}");
        // Inside a definition, where `a.b` may be a table's column: refused when `a` is listed.
        let inner = [
            format!("CREATE VIEW v AS SELECT {q}.a FROM t"),
            format!("CREATE VIEW v AS SELECT * FROM {q}"),
            format!("CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW DELETE FROM {q}"),
            format!("CREATE PROCEDURE p() SELECT * FROM {q}"),
        ];
        for sql in inner {
            let v = Filter::new().statement(&st(&sql), &t);
            if list.contains(&db) {
                prop_assert!(!matches!(v, Verdict::Pass), "{sql}: {v:?}");
            }
        }
    }
}

/// MariaDB's tools write a default that reads a sequence with the file's own database before the
/// sequence's name: it is made to read the new database's sequence, that one token changed; any
/// other database there is refused.
#[test]
fn a_sequence_default_of_the_files_own_database_reads_the_new_ones() {
    let others = others();
    let sql = "CREATE TABLE `numbered` (\n  `id` int(11) NOT NULL DEFAULT nextval(`shop`.`seq`),\n  `v` text DEFAULT NULL\n) ENGINE=InnoDB";
    let t = Target { database: "m4 new`x", others: &others, own: Some("shop") };
    let mut f = Filter::new();
    let want = sql.replace("`shop`.`seq`", "`m4 new``x`.`seq`").into_bytes();
    assert_eq!(f.statement(&st(sql), &t), Verdict::Rewrite { text: want, why: REPOINTED });
    assert_eq!(f.repointed(), (1, Some("numbered")));
    // The file's own database from its `CREATE DATABASE`, without a header.
    let t = Target { own: None, ..t };
    let mut f = Filter::new();
    assert!(matches!(f.statement(&st("CREATE DATABASE `shop`"), &t), Verdict::Drop { .. }));
    assert!(matches!(f.statement(&st(sql), &t), Verdict::Rewrite { .. }));
    // A file that names no database of its own, or another one: refused.
    let v = Filter::new().statement(&st(sql), &t);
    assert!(matches!(&v, Verdict::Refuse { why } if why.contains("sequence shop.seq")), "{v:?}");
    let t = Target { own: Some("prod"), ..t };
    assert!(matches!(Filter::new().statement(&st(sql), &t), Verdict::Refuse { .. }));
    // Only that shape: another place of the same name stays under the other rules.
    let t = Target { own: Some("shop"), ..t };
    for other in [
        "CREATE TABLE t (a int DEFAULT lastval(`shop`.`seq`))",
        "CREATE TABLE t (a int DEFAULT (nextval(`shop`.`seq`) + 1))",
        "CREATE TABLE t (a int) COMMENT 'x' , shop.x",
        "CREATE VIEW v AS SELECT nextval(`shop`.`seq`)",
        "INSERT INTO t VALUES (nextval(`shop`.`seq`))",
    ] {
        assert!(matches!(Filter::new().statement(&st(other), &t), Verdict::Refuse { .. }), "{other}");
    }
    // A header that names a server database only makes its name the new database's.
    let t = Target { own: Some("mysql"), others: &[], database: "m4_new" };
    let v = Filter::new().statement(&st("CREATE TABLE t (a int DEFAULT nextval(`mysql`.`user`))"), &t);
    assert_eq!(v, Verdict::Rewrite { text: b"CREATE TABLE t (a int DEFAULT nextval(`m4_new`.`user`))".to_vec(), why: REPOINTED });
}

/// A word of a statement a dump may not run is refused where a statement can start inside a body,
/// whatever leads there: the body's start, `;`, `BEGIN`, `THEN`, `ELSE`, `DO`, `LOOP`, `REPEAT`, a
/// label, a handler's conditions, a routine's or trigger's header.
#[test]
fn a_statement_word_at_any_statement_start_of_a_body_refused() {
    for head in [
        "RESET MASTER",
        "RESET REPLICA",
        "KILL 1",
        "KILL QUERY 1",
        "FLUSH PRIVILEGES",
        "PURGE BINARY LOGS TO 'x'",
        "GRANT ALL ON *.* TO evil",
        "REVOKE ALL ON *.* FROM root",
        "INSTALL PLUGIN x SONAME 'x.so'",
        "CLONE LOCAL DATA DIRECTORY = '/tmp/x'",
        "CHANGE MASTER TO MASTER_HOST = 'x'",
        "START SLAVE",
        "START REPLICA",
        "STOP SLAVE",
        "SHUTDOWN",
        "SET PASSWORD = 'x'",
        "SET password = 'x'",
        "SET PASSWORD FOR root = 'x'",
        "SET GLOBAL read_only = 1",
        "SET @@global.read_only = 1",
        "SET @a = 1, @@GLOBAL.read_only = 1",
        "SET PERSIST max_connections = 1",
        "SET sql_log_bin = 0",
    ] {
        for sql in [
            format!("CREATE PROCEDURE p() BEGIN {head}; END"),
            format!("CREATE PROCEDURE p() BEGIN SELECT 1; {head}; END"),
            format!("CREATE PROCEDURE p() {head}"),
            format!("CREATE PROCEDURE p(IN x INT) COMMENT 'c' MODIFIES SQL DATA SQL SECURITY INVOKER {head}"),
            format!("CREATE FUNCTION f() RETURNS INT DETERMINISTIC BEGIN {head}; RETURN 1; END"),
            format!("CREATE PROCEDURE p() BEGIN IF 1 THEN {head}; ELSE {head}; END IF; END"),
            format!("CREATE PROCEDURE p() BEGIN IF 1 THEN SELECT 1; ELSEIF 2 THEN {head}; END IF; END"),
            format!("CREATE PROCEDURE p() BEGIN WHILE 1 DO {head}; END WHILE; END"),
            format!("CREATE PROCEDURE p() BEGIN l: LOOP {head}; END LOOP; END"),
            format!("CREATE PROCEDURE p() BEGIN REPEAT {head}; UNTIL 1 END REPEAT; END"),
            format!("CREATE PROCEDURE p() BEGIN l: {head}; END"),
            format!("CREATE PROCEDURE p() BEGIN CASE 1 WHEN 1 THEN {head}; END CASE; END"),
            format!("CREATE PROCEDURE p() BEGIN DECLARE CONTINUE HANDLER FOR SQLEXCEPTION {head}; SELECT 1; END"),
            format!(
                "CREATE PROCEDURE p() BEGIN DECLARE c CONDITION FOR 1062; DECLARE EXIT HANDLER FOR c, SQLSTATE VALUE '42000', NOT FOUND {head}; END"
            ),
            format!("CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR 1062 BEGIN {head}; END; END"),
            format!("CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW {head}"),
            format!("CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW FOLLOWS other {head}"),
            format!("CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN {head}; END"),
            format!("CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO {head}"),
            format!("CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN {head}; END"),
            format!("/*!50003 CREATE*/ /*!50020 DEFINER=`root`@`localhost`*/ /*!50003 PROCEDURE `p`()\nBEGIN\n  {head};\nEND */"),
        ] {
            refused(&sql);
        }
    }
}

/// Names people give columns and variables that are also words of statements a dump may not run
/// (`password`, `reset`, `master`, `global`, `kill`, `flush`), unquoted inside a body where only a
/// name or a value can stand: they pass.
#[test]
fn unquoted_names_like_reset_and_password_in_bodies_pass() {
    for sql in [
        "CREATE PROCEDURE p(IN who INT, IN pw VARCHAR(40)) BEGIN DECLARE reset INT DEFAULT 1; UPDATE users SET password = pw, reset = reset + 1, master = 1, global = 2 WHERE id = who; IF reset > 0 THEN UPDATE users SET kill = 3, flush = 4 WHERE id = who; END IF; END",
        "CREATE FUNCTION f(who INT) RETURNS VARCHAR(40) READS SQL DATA RETURN (SELECT password FROM users WHERE id = who)",
        "CREATE PROCEDURE p() BEGIN SELECT password, reset, master, global FROM users WHERE kill = 0 AND flush = 1; END",
        "CREATE PROCEDURE p() BEGIN INSERT INTO users (password, reset) VALUES ('x', 0); END",
        "CREATE PROCEDURE p() BEGIN SELECT CASE WHEN 1 THEN password ELSE master END FROM users; END",
        "CREATE PROCEDURE p() BEGIN SET @x = (SELECT reset FROM users LIMIT 1); END",
        "CREATE TRIGGER tr BEFORE UPDATE ON users FOR EACH ROW BEGIN SET NEW.reset = NEW.reset + 10; SET NEW.password = UPPER(NEW.password); END",
        "CREATE TRIGGER tr BEFORE UPDATE ON users FOR EACH ROW SET NEW.reset = OLD.reset",
        "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO UPDATE users SET reset = 0, password = NULL",
        "CREATE PROCEDURE p() BEGIN SELECT @@global.max_connections; END",
        "CREATE VIEW v AS SELECT password, reset FROM users",
    ] {
        passes(sql);
    }
}

/// The verdicts of `sqls` through one filter, in order.
fn verdicts(sqls: &[&str]) -> Vec<Verdict> {
    let others = others();
    let t = Target { database: "m4_new", others: &others, own: None };
    let mut f = Filter::new();
    sqls.iter().map(|sql| f.statement(&st(sql), &t)).collect()
}

/// A setting of how text is read (`sql_mode`, the character sets, the collation) is set only from
/// a literal the filter reads, or from a user variable that saved that same setting
/// (`SET @OLD_SQL_MODE=@@SQL_MODE` … `SET SQL_MODE=@OLD_SQL_MODE`), as the tools write; a variable
/// given anything else is no source for it.
#[test]
fn a_reading_setting_comes_only_from_a_literal_or_its_own_saved_value() {
    for sqls in [
        &["SET @X='ANSI_QUOTES'", "SET SQL_MODE=@X"][..],
        &["SET @X='ANSI_QUOTES'", "SET @@SESSION.sql_mode=@X"],
        &["SET @X='ANSI_QUOTES'", "SET @a = 1, sql_mode = @X"],
        &["/*!40101 SET @X='ANSI_QUOTES' */", "/*!40101 SET SQL_MODE=@X */"],
        &["SET @OLD_SQL_MODE='ANSI_QUOTES'", "SET SQL_MODE=@OLD_SQL_MODE"],
        &["SET @OLD_SQL_MODE=@@SQL_MODE", "SET @OLD_SQL_MODE='ANSI_QUOTES'", "SET SQL_MODE=@OLD_SQL_MODE"],
        &["SET @OLD_SQL_MODE=@@SQL_MODE", "SET @OLD_SQL_MODE=@X", "SET SQL_MODE=@OLD_SQL_MODE"],
        &["SET @c=@@character_set_results", "SET character_set_client=@c"],
        &["SET @c='gbk'", "SET character_set_client=@c"],
        &["SET @c='gbk'", "SET collation_connection=@c"],
        &["SET SQL_MODE=@never_set"],
    ] {
        let v = verdicts(sqls);
        assert!(matches!(v.last(), Some(Verdict::Refuse { .. })), "{sqls:?}: {v:?}");
    }
    for sqls in [
        &["/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */", "/*!40101 SET SQL_MODE=@OLD_SQL_MODE */"][..],
        &[
            "/*!40101 SET @saved_cs_client     = @@character_set_client */",
            "/*!50503 SET character_set_client = utf8mb4 */",
            "/*!40101 SET character_set_client = @saved_cs_client */",
        ],
        &[
            "/*!50003 SET @saved_sql_mode       = @@sql_mode */",
            "/*!50003 SET sql_mode              = 'ONLY_FULL_GROUP_BY' */",
            "/*!50003 SET sql_mode              = @saved_sql_mode */",
        ],
        &[
            "/*!50003 SET @saved_col_connection = @@collation_connection */",
            "/*!50003 SET collation_connection  = utf8mb4_0900_ai_ci */",
            "/*!50003 SET collation_connection  = @saved_col_connection */",
        ],
        &["/*!40101 SET @OLD_CHARACTER_SET_RESULTS=@@CHARACTER_SET_RESULTS */", "/*!40101 SET CHARACTER_SET_RESULTS=@OLD_CHARACTER_SET_RESULTS */"],
        &["/*!40103 SET @OLD_TIME_ZONE=@@TIME_ZONE */", "/*!40103 SET TIME_ZONE=@OLD_TIME_ZONE */"],
    ] {
        let v = verdicts(sqls);
        assert!(v.iter().all(|v| *v == Verdict::Pass), "{sqls:?}: {v:?}");
    }
}

/// A double-quoted string where only a name can stand (`FROM "x"."y"`, `INTO "x"`, `UPDATE "x"`)
/// is refused whatever the mode: the tools write names in backquotes, and under `ANSI_QUOTES`
/// the server reads it as a name the filter never saw.
#[test]
fn a_double_quoted_name_refused() {
    for sql in [
        "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW DELETE FROM \"shop\".\"keep\"",
        "CREATE PROCEDURE p() BEGIN DELETE FROM \"keep\"; END",
        "CREATE PROCEDURE p() BEGIN INSERT INTO \"keep\" VALUES (1); END",
        "CREATE PROCEDURE p() BEGIN UPDATE \"keep\" SET a = 1; END",
        "CREATE PROCEDURE p() BEGIN SELECT a FROM t JOIN \"keep\" ON 1; END",
        "CREATE VIEW v AS SELECT \"x\".a FROM t AS x",
        "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO DELETE FROM \"keep\"",
    ] {
        refused(sql);
    }
    passes("CREATE PROCEDURE p() BEGIN SELECT \"a string\", CONCAT(\"x\", 'y'); END");
}

/// A version-gated comment whose text the server skips (its version above the server's) ends at
/// its first `*/` for the server, whatever quotes it holds: a quote or comment in it that the
/// filter would read past that `*/` is refused.
#[test]
fn a_quote_inside_a_version_gated_comment_that_runs_past_its_end_refused() {
    for sql in [
        "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN SET @a = 1 /*!99999 ' */; DELETE FROM shop.keep; -- ' */;\nEND",
        "CREATE PROCEDURE p() BEGIN SELECT 1 /*!99999 \" */; DELETE FROM shop.keep; -- \" */;\nEND",
        "CREATE PROCEDURE p() BEGIN SELECT 1 /*!99999 ` */; DELETE FROM shop.keep; -- ` */;\nEND",
        "INSERT INTO t VALUES (1) /*!99999 -- */",
        "INSERT INTO t VALUES (1) /*!99999 # */",
    ] {
        assert!(gated_comment_misread(sql), "{sql}");
    }
    refused("CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET @a = 1 /*!99999 ' */, @b = (SELECT a FROM shop.keep) -- ' */");
    for sql in [
        "/*!50003 CREATE*/ /*!50003 PROCEDURE `p`() BEGIN /* a comment */ SELECT 'a */ b'; END */",
        "/*!40101 SET NAMES utf8mb4 */",
        "INSERT INTO t VALUES ('*/')",
    ] {
        assert!(!gated_comment_misread(sql), "{sql}");
    }
}

/// MariaDB's `BEGIN NOT ATOMIC` opens a block as `BEGIN` does: the statement after it is a
/// statement start, also after a label and with comments or line breaks between the words.
#[test]
fn a_statement_word_after_begin_not_atomic_refused() {
    for sql in [
        "CREATE PROCEDURE p() BEGIN NOT ATOMIC GRANT ALL ON *.* TO u; END",
        "CREATE PROCEDURE p() BEGIN NOT ATOMIC KILL 1; END",
        "CREATE PROCEDURE p() BEGIN NOT ATOMIC SET GLOBAL general_log = 1; END",
        "CREATE EVENT e ON SCHEDULE EVERY 1 HOUR DO BEGIN NOT ATOMIC SET GLOBAL general_log = 1; END",
        "CREATE PROCEDURE p() lbl: BEGIN NOT ATOMIC KILL 1; END",
        "CREATE PROCEDURE p() BEGIN lbl: BEGIN NOT ATOMIC KILL 1; END; END",
        "CREATE PROCEDURE p() BEGIN /* c */ NOT -- c\n ATOMIC\n\tKILL 1; END",
        "CREATE PROCEDURE p() BEGIN  NOT  /*!100000 ATOMIC */ KILL 1; END",
        "CREATE PROCEDURE p() BEGIN IF 1 THEN BEGIN NOT ATOMIC KILL 1; END; END IF; END",
        "CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR SQLEXCEPTION BEGIN NOT ATOMIC KILL 1; END; SELECT 1; END",
        "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN NOT ATOMIC KILL 1; END",
        "CREATE FUNCTION f() RETURNS INT BEGIN NOT ATOMIC KILL 1; RETURN 1; END",
        "BEGIN NOT ATOMIC KILL 1; END",
    ] {
        refused(sql);
    }
    passes("CREATE PROCEDURE p() BEGIN NOT ATOMIC SELECT 1; END");
}

/// A body may not set how text is read in any spelling: `@@SESSION.` and `@@LOCAL.` before the
/// setting's name are the same setting.
#[test]
fn a_body_setting_a_reading_setting_by_its_scope_refused() {
    for set in [
        "SET @@session.sql_mode = 'ANSI_QUOTES'",
        "SET @@local.sql_mode = 'ANSI_QUOTES'",
        "SET @@SESSION.SQL_MODE = 'ANSI_QUOTES'",
        "SET @@session.character_set_client = 'gbk'",
        "SET @@local.character_set_client = 'gbk'",
        "SET @@session.collation_connection = 'gbk_bin'",
        "SET @@session.character_set_connection = 'gbk'",
        "SET @a = 1, @@session.sql_mode = 'ANSI_QUOTES'",
        "SET SESSION sql_mode = 'ANSI_QUOTES'",
        "SET LOCAL sql_mode = 'ANSI_QUOTES'",
    ] {
        refused(&format!("CREATE PROCEDURE p() BEGIN {set}; END"));
        refused(&format!("CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW {set}"));
    }
    passes("CREATE TRIGGER tr BEFORE UPDATE ON t FOR EACH ROW SET NEW.sql_mode = OLD.sql_mode");
}

/// The tokens of a statement are counted before any is kept, each operator character as one (the
/// splitter reads a run of them as one token): past the cap none is kept, and the statement is
/// refused in words.
#[test]
fn a_statement_of_more_tokens_than_dbee_checks_is_refused() {
    // SELECT, space, 1, then `+`, `-`, `+`, `-` one token each, and 1.
    assert!(!Toks::at_most(b"SELECT 1+-+-1", 8).over);
    let over = Toks::at_most(b"SELECT 1+-+-1", 7);
    assert!(over.over && over.t.is_empty());
    let text = [b"INSERT INTO t VALUES (1".as_slice(), &b"+-".repeat(9 << 20), b"1)"].concat();
    let st = match pieces(&[text.as_slice(), b";"].concat()).into_iter().next() {
        Some(Piece::Statement(st)) => st,
        other => panic!("{other:?}"),
    };
    match Filter::new().statement(&st, &Target { database: "m4_new", others: &[], own: None }) {
        Verdict::Refuse { why } => assert!(why.starts_with("the statement has more than 17825792 words"), "{why}"),
        other => panic!("{other:?}"),
    }
}
