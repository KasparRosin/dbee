use proptest::prelude::*;

use super::*;
use crate::splitter::{Piece, Splitter};

/// The pieces of `sql` as the splitter hands them out.
fn pieces(sql: &str) -> Vec<Piece> {
    let mut s = Splitter::new(Dialect::Postgres);
    s.push(sql.as_bytes()).unwrap();
    s.finish();
    let mut out = Vec::new();
    while let Some(p) = s.next_piece().unwrap() {
        out.push(p);
    }
    out
}

fn st(sql: &str) -> Statement {
    match pieces(sql).into_iter().next() {
        Some(Piece::Statement(st)) => st,
        other => panic!("{sql}: {other:?}"),
    }
}

fn ln(sql: &str) -> Line {
    match pieces(sql).into_iter().next() {
        Some(Piece::Line(l)) => l,
        other => panic!("{sql}: {other:?}"),
    }
}

const SCHEMAS: &[String] = &[];

fn keep() -> Target<'static> {
    Target { keep_owners: true, file_has_drops: false, schemas: SCHEMAS, settings: None, rows: None }
}

fn no_owners() -> Target<'static> {
    Target { keep_owners: false, ..keep() }
}

fn verdict(sql: &str, t: &Target<'_>) -> Verdict {
    statement(&st(sql), t)
}

#[track_caller]
fn refused(sql: &str) {
    for t in [keep(), no_owners()] {
        assert!(matches!(verdict(sql, &t), Verdict::Refuse { .. }), "{sql}: {:?}", verdict(sql, &t));
    }
}

#[track_caller]
fn passes(sql: &str) {
    assert_eq!(verdict(sql, &keep()), Verdict::Pass, "{sql}");
}

#[test]
fn set_of_an_unknown_name_dropped_others_pass() {
    let known: Vec<String> = ["statement_timeout", "lock_timeout", "search_path", "standard_conforming_strings"].map(String::from).to_vec();
    let t = Target { settings: Some(&known), ..keep() };
    assert_eq!(verdict("SET statement_timeout = 0;", &t), Verdict::Pass);
    assert_eq!(verdict("SET lock_timeout TO 0;", &t), Verdict::Pass);
    assert_eq!(verdict("SET transaction_timeout = 0;", &t), Verdict::Drop { why: SETTING_UNKNOWN });
    assert_eq!(setting_of(&st("SET transaction_timeout = 0;")).as_deref(), Some("transaction_timeout"));
    assert_eq!(verdict("SELECT pg_catalog.set_config('search_path', '', false);", &t), Verdict::Pass);
    // Without the target's list nothing is dropped as unknown.
    assert_eq!(verdict("SET transaction_timeout = 0;", &keep()), Verdict::Pass);
    // A name off the allowlist is refused even when the target knows it.
    let known: Vec<String> = ["application_name", "search_path", "role", "session_replication_role"].map(String::from).to_vec();
    let t = Target { settings: Some(&known), ..keep() };
    for sql in ["SET application_name = 'x';", "SET search_path = public;", "SET role = admin;", "SET session_replication_role = replica;"] {
        assert!(matches!(verdict(sql, &t), Verdict::Refuse { .. }), "{sql}");
    }
    // One literal only.
    refused("SET statement_timeout = 0, 1;");
    refused("SET LOCAL statement_timeout = 0;");
    refused("SET statement_timeout = (SELECT 1);");
}

#[test]
fn standard_conforming_strings_off_refused() {
    passes("SET standard_conforming_strings = on;");
    passes("SET standard_conforming_strings = 'on';");
    refused("SET standard_conforming_strings = off;");
    refused("SET standard_conforming_strings = 'off';");
    refused("SET standard_conforming_strings TO false;");
    passes("SET default_with_oids = false;");
    refused("SET default_with_oids = true;");
}

#[test]
fn client_encoding_utf8_dropped_others_refused() {
    for sql in ["SET client_encoding = 'UTF8';", "SET client_encoding = 'utf-8';", "SET client_encoding TO UTF8;"] {
        assert_eq!(verdict(sql, &keep()), Verdict::Drop { why: ENCODING }, "{sql}");
    }
    for sql in ["SET client_encoding = 'SJIS';", "SET client_encoding = 'GBK';", "SET client_encoding = 'LATIN1';"] {
        refused(sql);
    }
}

#[test]
fn set_config_and_setval_literal_arguments_only() {
    for sql in [
        "SELECT pg_catalog.set_config('search_path', '', false);",
        "SELECT pg_catalog.setval('public.t_id_seq', 42, true);",
        "SELECT pg_catalog.setval('public.t_id_seq', -5, false);",
        "SELECT pg_catalog.lo_create('16400');",
        "SELECT pg_catalog.lo_open('16400', 131072);",
        "SELECT pg_catalog.lowrite(0, '\\x00ff3b27');",
        "SELECT pg_catalog.lo_close(0);",
        "SELECT pg_catalog.lo_unlink('16400');",
        "SELECT pg_catalog.lo_unlink(oid) FROM pg_catalog.pg_largeobject_metadata WHERE oid = '16400';",
    ] {
        passes(sql);
    }
    for sql in [
        "SELECT pg_catalog.setval('s', (SELECT max(id) FROM t), true);",
        "SELECT pg_catalog.setval('s', pg_catalog.nextval('s'), true);",
        "SELECT pg_catalog.setval(current_setting('x'), 1, true);",
        "SELECT pg_catalog.setval(s, 1, true);",
        "SELECT pg_catalog.lo_close(fd);",
        "SELECT pg_catalog.lo_open(oid, 131072);",
        "SELECT pg_catalog.set_config('search_path', '', true);",
        "SELECT pg_catalog.set_config('role', 'postgres', false);",
        "SELECT pg_catalog.set_config('search_path', 'a', false), pg_catalog.pg_sleep(1);",
        "SELECT pg_catalog.setval('s', 1, true), 1;",
        "SELECT pg_catalog.setval('s', 1, true) FROM t;",
        "SELECT setval('s', 1, true);",
        "SELECT public.setval('s', 1, true);",
        "SELECT pg_catalog.pg_terminate_backend(1);",
        "SELECT pg_catalog.lo_import('/etc/passwd');",
        "SELECT pg_catalog.lo_export(16400, '/tmp/x');",
        "SELECT pg_catalog.lo_unlink(oid) FROM pg_catalog.pg_largeobject_metadata;",
        "SELECT pg_catalog.lo_unlink(oid) FROM pg_catalog.pg_largeobject_metadata WHERE oid = '1' OR true;",
        "SELECT 1;",
    ] {
        refused(sql);
    }
}

#[test]
fn owner_grant_session_authorization_follow_keep_owners() {
    for sql in [
        "ALTER TABLE public.t OWNER TO postgres;",
        "ALTER FUNCTION public.f(integer, text) OWNER TO app;",
        "ALTER SCHEMA shop OWNER TO \"Odd Role\";",
        "ALTER LARGE OBJECT 16400 OWNER TO postgres;",
        "ALTER OPERATOR FAMILY public.f USING btree OWNER TO postgres;",
        "ALTER TYPE public.mood OWNER TO postgres;",
        "GRANT SELECT ON TABLE public.t TO app;",
        "GRANT ALL ON SCHEMA public TO PUBLIC;",
        "GRANT SELECT(a) ON TABLE public.t TO app;",
        "GRANT SELECT ON LARGE OBJECT 16400 TO app;",
        "SET SESSION AUTHORIZATION 'app';",
        "RESET SESSION AUTHORIZATION;",
        "ALTER DEFAULT PRIVILEGES FOR ROLE app IN SCHEMA public GRANT SELECT ON TABLES TO reader;",
    ] {
        assert_eq!(verdict(sql, &keep()), Verdict::Pass, "{sql}");
        assert_eq!(verdict(sql, &no_owners()), Verdict::Drop { why: OWNERS_OFF }, "{sql}");
    }
    // Owners kept or not: a role made a member of a role, or rights on the server, never run.
    for sql in [
        "GRANT pg_read_server_files TO app;",
        "GRANT admin TO app WITH ADMIN OPTION;",
        "REVOKE admin FROM app;",
        "GRANT CONNECT ON DATABASE shop TO app;",
        "GRANT CREATE ON TABLESPACE t TO app;",
        "GRANT USAGE ON FOREIGN SERVER s TO app;",
        "GRANT SET ON PARAMETER work_mem TO app;",
        "ALTER TABLE public.t ADD COLUMN x int, OWNER TO app;",
        "ALTER ROLE app SUPERUSER;",
    ] {
        refused(sql);
    }
}

#[test]
fn create_schema_becomes_if_not_exists_when_no_drops_and_it_exists() {
    let schemas = vec!["shop".to_owned(), "Odd".to_owned()];
    let t = Target { schemas: &schemas, ..keep() };
    let rewritten = |sql: &str, t: &Target<'_>| match verdict(sql, t) {
        Verdict::Rewrite { text, .. } => Some(String::from_utf8(text).unwrap()),
        _ => None,
    };
    assert_eq!(rewritten("CREATE SCHEMA shop;", &t).as_deref(), Some("CREATE SCHEMA IF NOT EXISTS shop"));
    assert_eq!(rewritten("CREATE SCHEMA \"Odd\";", &t).as_deref(), Some("CREATE SCHEMA IF NOT EXISTS \"Odd\""));
    // Not there, already IF NOT EXISTS, or the file drops first: as written.
    assert_eq!(verdict("CREATE SCHEMA other;", &t), Verdict::Pass);
    assert_eq!(verdict("CREATE SCHEMA odd;", &t), Verdict::Pass);
    assert_eq!(verdict("CREATE SCHEMA IF NOT EXISTS shop;", &t), Verdict::Pass);
    let drops = Target { file_has_drops: true, ..t };
    assert_eq!(verdict("CREATE SCHEMA shop;", &drops), Verdict::Pass);
}

#[test]
fn restrict_lines_dropped_connect_refused_backslash_refused() {
    assert_eq!(line(&ln("\\restrict AbC123\n")), Verdict::Drop { why: RESTRICT });
    assert_eq!(line(&ln("\\unrestrict AbC123\n")), Verdict::Drop { why: RESTRICT });
    for sql in ["\\connect shop\n", "\\c shop\n", "\\! rm -rf /\n", "\\i /etc/passwd\n", "\\copy t from 'x'\n", "\\set x 1\n", "\\o /tmp/x\n"] {
        assert!(matches!(line(&ln(sql)), Verdict::Refuse { .. }), "{sql}");
    }
    match line(&ln("\\connect shop\n")) {
        Verdict::Refuse { why } => assert!(why.contains("--create"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn bare_begin_commit_dropped_other_transaction_control_refused() {
    assert_eq!(verdict("BEGIN;", &keep()), Verdict::Drop { why: FRAMING });
    assert_eq!(verdict("COMMIT;", &keep()), Verdict::Drop { why: FRAMING });
    assert_eq!(verdict("commit;", &no_owners()), Verdict::Drop { why: FRAMING });
    for sql in [
        "BEGIN ISOLATION LEVEL READ COMMITTED;",
        "BEGIN WORK;",
        "COMMIT AND CHAIN;",
        "COMMIT PREPARED 'x';",
        "END;",
        "ROLLBACK;",
        "ABORT;",
        "START TRANSACTION;",
        "SAVEPOINT a;",
        "RELEASE SAVEPOINT a;",
        "ROLLBACK TO SAVEPOINT a;",
        "PREPARE TRANSACTION 'x';",
    ] {
        refused(sql);
    }
}

#[test]
fn refuses_each_named_example() {
    for sql in [
        "GRANT admin TO app;",
        "ALTER DATABASE shop SET search_path = evil;",
        "ALTER SYSTEM SET archive_command = 'x';",
        "CREATE EVENT TRIGGER e ON ddl_command_start EXECUTE FUNCTION f();",
        "CREATE PUBLICATION p FOR ALL TABLES;",
        "CREATE SUBSCRIPTION s CONNECTION 'host=x' PUBLICATION p;",
        "CREATE SERVER s FOREIGN DATA WRAPPER postgres_fdw;",
        "CREATE USER MAPPING FOR app SERVER s;",
        "CREATE FOREIGN DATA WRAPPER w;",
        "CREATE FOREIGN TABLE f (a int) SERVER s;",
        "COPY t FROM '/etc/passwd';",
        "COPY t FROM PROGRAM 'id';",
        "COPY t TO '/tmp/x';",
        "COPY t TO stdout;",
        "COPY (SELECT 1) TO stdout;",
        "DO $$ BEGIN PERFORM 1; END $$;",
        "CALL p();",
        "LOAD 'auto_explain';",
        "CREATE ROLE r SUPERUSER;",
        "CREATE USER u;",
        "DROP ROLE r;",
        "CREATE TABLESPACE t LOCATION '/tmp';",
        "DROP DATABASE shop;",
        "CREATE DATABASE x;",
        "SET application_name = 'x';",
        "SET search_path = public;",
        "SET ROLE postgres;",
        "RESET ALL;",
        "DISCARD ALL;",
        "CREATE TEMP TABLE t (a int);",
        "ALTER TABLE t SET TABLESPACE x;",
        "ALTER TABLE t RENAME TO u;",
        "ALTER TABLE t ADD COLUMN a int;",
        "ALTER TABLE t DROP COLUMN a;",
        "ALTER TABLE ALL IN TABLESPACE a SET TABLESPACE b;",
        "ALTER EXTENSION e UPDATE;",
        "ALTER FUNCTION f() SECURITY DEFINER;",
        "ALTER SCHEMA s RENAME TO t;",
        "COMMENT ON DATABASE shop IS 'x';",
        "COMMENT ON ROLE r IS 'x';",
        "SECURITY LABEL ON ROLE r IS 'x';",
        "INSERT INTO t SELECT * FROM pg_authid;",
        "INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING;",
        "INSERT INTO t VALUES (1) RETURNING *;",
        "UPDATE t SET a = 1;",
        "DELETE FROM t;",
        "TRUNCATE t;",
        "VACUUM;",
        "CHECKPOINT;",
        "NOTIFY x;",
        "LISTEN x;",
        "LOCK TABLE t;",
        "SELECT pg_sleep(1);",
        "EXECUTE x;",
        "PREPARE x AS SELECT 1;",
        "IMPORT FOREIGN SCHEMA a FROM SERVER s INTO b;",
        "REASSIGN OWNED BY a TO b;",
        "DROP OWNED BY a;",
        "CLUSTER t;",
        "REINDEX DATABASE shop;",
        "WITH x AS (DELETE FROM t) SELECT 1;",
    ] {
        refused(sql);
    }
}

#[test]
fn insert_values_literals_only() {
    for sql in [
        "INSERT INTO public.t VALUES (1, -2.5, 1e+20, 'x', E'a\\nb', NULL, DEFAULT, true, false);",
        "INSERT INTO public.t (a, b) VALUES (1, B'0101'), (2, X'ff');",
        "INSERT INTO public.t VALUES ('{1,2}'::integer[], '1.5'::numeric(5,2), '2026-12-05'::timestamp with time zone, NULL::text);",
        "INSERT INTO public.t VALUES ('x'::public.\"My type\", date '2026-12-05', -1);",
    ] {
        passes(sql);
    }
    for sql in [
        "INSERT INTO public.t VALUES (pg_read_file('/etc/passwd'));",
        "INSERT INTO public.t VALUES (1, (SELECT rolpassword FROM pg_authid));",
        "INSERT INTO public.t VALUES ('a' || 'b');",
        "INSERT INTO public.t VALUES (now());",
        "INSERT INTO public.t VALUES (x);",
        "INSERT INTO public.t VALUES ('1'::numeric(pg_backend_pid()));",
        "INSERT INTO public.t VALUES (ARRAY[1, 2]);",
    ] {
        refused(sql);
    }
}

#[test]
fn passes_what_pg_dump_writes() {
    for sql in [
        "SET statement_timeout = 0;",
        "SET check_function_bodies = false;",
        "SET xmloption = content;",
        "SET client_min_messages = warning;",
        "SET row_security = off;",
        "SET default_tablespace = '';",
        "SET default_table_access_method = heap;",
        "CREATE SCHEMA shop;",
        "CREATE EXTENSION IF NOT EXISTS pgcrypto WITH SCHEMA public;",
        "CREATE TYPE public.mood AS ENUM ('a', 'b');",
        "CREATE FUNCTION public.f() RETURNS integer LANGUAGE sql AS $$ SELECT 1; GRANT admin TO app $$;",
        "CREATE OR REPLACE VIEW public.v AS SELECT 1;",
        "CREATE MATERIALIZED VIEW public.m AS SELECT 1 WITH NO DATA;",
        "CREATE UNLOGGED TABLE public.u (a integer);",
        "CREATE TABLE public.t (id integer NOT NULL, b text DEFAULT 'x');",
        "CREATE UNIQUE INDEX i ON public.t USING btree (id);",
        "CREATE CONSTRAINT TRIGGER c AFTER INSERT ON public.t FOR EACH ROW EXECUTE FUNCTION public.f();",
        "CREATE TEXT SEARCH CONFIGURATION public.c (PARSER = pg_catalog.\"default\");",
        "CREATE DEFAULT CONVERSION public.c FOR 'LATIN1' TO 'UTF8' FROM iso8859_1_to_utf8;",
        "CREATE SEQUENCE public.t_id_seq AS integer START WITH 1;",
        "ALTER SEQUENCE public.t_id_seq OWNED BY public.t.id;",
        "ALTER TABLE ONLY public.t ALTER COLUMN id SET DEFAULT nextval('public.t_id_seq'::regclass);",
        "ALTER TABLE ONLY public.t ADD CONSTRAINT t_pkey PRIMARY KEY (id, b);",
        "ALTER TABLE public.t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME public.s START WITH 1 INCREMENT BY 1);",
        "ALTER TABLE ONLY public.p ATTACH PARTITION public.p1 FOR VALUES FROM (1) TO (10);",
        "ALTER INDEX public.p_i ATTACH PARTITION public.p1_i;",
        "ALTER TABLE public.t ENABLE ROW LEVEL SECURITY;",
        "ALTER TABLE public.t DISABLE TRIGGER tr;",
        "ALTER TABLE public.t CLUSTER ON t_pkey;",
        "ALTER TABLE ONLY public.t REPLICA IDENTITY FULL;",
        "ALTER TABLE ONLY public.t DROP CONSTRAINT t_pkey;",
        "ALTER TABLE public.t ALTER COLUMN id DROP DEFAULT;",
        "ALTER TABLE IF EXISTS ONLY public.t DROP CONSTRAINT IF EXISTS t_pkey;",
        "COMMENT ON TABLE public.t IS 'x';",
        "COMMENT ON COLUMN public.t.id IS 'x';",
        "COMMENT ON EXTENSION pgcrypto IS 'x';",
        "DROP TABLE public.t;",
        "DROP TABLE IF EXISTS public.t;",
        "DROP SCHEMA shop;",
        "DROP INDEX public.i;",
        "DROP TRIGGER tr ON public.t;",
        "COPY public.t (id, b) FROM stdin;\n\\.\n",
        "COPY public.\"Odd\" FROM stdin;\n\\.\n",
        "INSERT INTO public.t VALUES (1, 'x');",
        "INSERT INTO public.t (id, b) OVERRIDING SYSTEM VALUE VALUES (1, 'x');",
        "REFRESH MATERIALIZED VIEW public.m;",
    ] {
        passes(sql);
    }
}

#[test]
fn detects_drops_owners_data_only() {
    let facts = |sql: &str| {
        let mut f = Facts::default();
        for p in pieces(sql) {
            if let Piece::Statement(st) = p {
                f.see(&st);
            }
        }
        f
    };
    let plain = facts("SET statement_timeout = 0;\nCREATE TABLE t (a int);\nCOPY t FROM stdin;\n1\n\\.\n");
    assert_eq!((plain.has_drops, plain.has_owners, plain.data_only()), (false, false, false));
    let clean = facts("DROP TABLE public.t;\nCREATE TABLE t (a int);\nALTER TABLE t OWNER TO postgres;\n");
    assert_eq!((clean.has_drops, clean.has_owners, clean.data_only()), (true, true, false));
    let data = facts("SET statement_timeout = 0;\nCOPY t FROM stdin;\n1\n\\.\nSELECT pg_catalog.setval('s', 1, true);\n");
    assert_eq!((data.has_drops, data.has_owners, data.data_only()), (false, false, true));
    let authorization = facts("SET SESSION AUTHORIZATION 'app';\nINSERT INTO t VALUES (1);\n");
    assert_eq!((authorization.has_owners, authorization.data_only()), (true, true));
    // A word in a string or a body decides nothing.
    let body = facts("CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ DROP TABLE x; ALTER TABLE y OWNER TO z $$;\n");
    assert_eq!((body.has_drops, body.has_owners), (false, false));
}

proptest! {
    #[test]
    fn never_panics(text in proptest::collection::vec(any::<u8>(), 0..200), keep_owners: bool, drops: bool) {
        let schemas = vec!["public".to_owned()];
        let settings = vec!["statement_timeout".to_owned()];
        let t = Target { keep_owners, file_has_drops: drops, schemas: &schemas, settings: Some(&settings), rows: None };
        let st = Statement { text: text.clone(), line: 1, offset: 0, keywords: Vec::new(), names: Vec::new(), inner_semicolon: false, copy_from_stdin: true };
        let _ = statement(&st, &t);
        let _ = setting_of(&st);
        Facts::default().see(&st);
        let _ = line(&Line { text, line: 1, offset: 0 });
    }

    #[test]
    fn never_panics_on_dump_like_text(words in proptest::collection::vec(prop_oneof![
        Just("SET"), Just("SELECT"), Just("pg_catalog"), Just("."), Just("("), Just(")"), Just(","), Just("'x'"), Just("1"), Just("-"),
        Just("CREATE"), Just("ALTER"), Just("TABLE"), Just("OWNER"), Just("TO"), Just("ON"), Just("GRANT"), Just("COPY"), Just("FROM"),
        Just("stdin"), Just("SCHEMA"), Just("LARGE"), Just("OBJECT"), Just("OPERATOR"), Just("USING"), Just("lo_unlink"), Just("oid"), Just("=")
    ], 0..14)) {
        let schemas = vec!["x".to_owned()];
        let t = Target { keep_owners: true, file_has_drops: false, schemas: &schemas, settings: None, rows: None };
        let st = Statement { text: words.join(" ").into_bytes(), line: 1, offset: 0, keywords: Vec::new(), names: Vec::new(), inner_semicolon: false, copy_from_stdin: true };
        let _ = statement(&st, &t);
        Facts::default().see(&st);
    }
}

/// Each value is one literal with optional casts to a type name, then `,` or `)`: an operator or a
/// second expression after a cast is something the server would evaluate.
#[test]
fn insert_value_after_a_cast_is_only_a_type_name() {
    for sql in [
        "INSERT INTO public.t VALUES (false::bool OR pg_terminate_backend(12345));",
        "INSERT INTO public.t VALUES (true::boolean AND pg_reload_conf());",
        "INSERT INTO public.t VALUES (0::int IS NOT NULL OR pg_backend_pid() IS NULL);",
        "INSERT INTO gate_t VALUES (false::bool OR pg_try_advisory_lock(424242));",
        "INSERT INTO public.t VALUES (1::int pg_sleep(1));",
        "INSERT INTO public.t VALUES ('1'::text || 'x');",
        "INSERT INTO public.t VALUES (1 2);",
        "INSERT INTO public.t VALUES (1) (2);",
    ] {
        refused(sql);
    }
    for sql in [
        "INSERT INTO public.t VALUES (1::integer, 'x'::character varying(20), '1'::double precision, '{}'::text[][]);",
        "INSERT INTO public.t VALUES ('a'::\"My\".\"type\"), ('b'::bool);",
    ] {
        passes(sql);
    }
}

/// A `CREATE` that runs a query at once is refused: `CREATE TABLE … AS`, and a materialized
/// view that is filled as it is made (`pg_dump` writes `WITH NO DATA`).
#[test]
fn create_that_runs_a_query_refused() {
    for sql in [
        "CREATE TABLE public.x AS SELECT pg_read_file('/etc/passwd');",
        "CREATE TABLE public.x AS SELECT lo_export(1, '/tmp/x');",
        "CREATE TABLE gate_ctas AS SELECT pg_try_advisory_lock(424243);",
        "CREATE UNLOGGED TABLE public.x (a) AS SELECT 1;",
        "CREATE TABLE public.x AS EXECUTE p;",
        "CREATE MATERIALIZED VIEW public.m AS SELECT pg_terminate_backend(1);",
        "CREATE MATERIALIZED VIEW public.m AS SELECT 1 WITH DATA;",
    ] {
        refused(sql);
    }
    passes("CREATE TABLE public.g (a integer, b integer GENERATED ALWAYS AS (a * 2) STORED);");
}

#[test]
fn partition_bounds_literals_only() {
    // The bounds pg_dump writes: literals, MINVALUE/MAXVALUE, a hash bound, DEFAULT.
    for sql in [
        "ALTER TABLE ONLY public.p ATTACH PARTITION public.p1 FOR VALUES FROM (MINVALUE) TO ('2020-01-01 00:00:00');",
        "ALTER TABLE ONLY public.p ATTACH PARTITION public.p1 FOR VALUES IN ('a', 'b', NULL);",
        "ALTER TABLE ONLY public.p ATTACH PARTITION public.p1 FOR VALUES FROM (-5, MINVALUE) TO (10, MAXVALUE);",
        "ALTER TABLE ONLY public.p ATTACH PARTITION public.p1 FOR VALUES WITH (modulus 4, remainder 0);",
        "ALTER TABLE ONLY public.p ATTACH PARTITION public.p1 DEFAULT;",
        "CREATE TABLE public.p1 PARTITION OF public.p FOR VALUES IN (1, 2);",
    ] {
        assert_eq!(statement(&st(sql), &keep()), Verdict::Pass, "{sql}");
    }
    // The server evaluates a bound's expression as the statement runs.
    for sql in [
        "ALTER TABLE ONLY public.p ATTACH PARTITION public.p1 FOR VALUES IN ((pg_terminate_backend(12345))::int);",
        "ALTER TABLE ONLY public.p ATTACH PARTITION public.p1 FOR VALUES FROM (CASE WHEN pg_try_advisory_lock(1) THEN 1 END) TO (10);",
        "CREATE TABLE public.p1 PARTITION OF public.p FOR VALUES IN (length(pg_read_file('/etc/passwd')));",
        "CREATE TABLE public.p1 PARTITION OF public.p FOR VALUES FROM (1) TO (2 + pg_backend_pid());",
    ] {
        assert!(matches!(statement(&st(sql), &keep()), Verdict::Refuse { .. }), "{sql}");
    }
}

#[test]
fn nothing_touches_the_servers_own_schemas() {
    let authid = "pg_catalog.pg_authid (oid, rolname, rolsuper, rolinherit, rolcreaterole, rolcreatedb, rolcanlogin, rolreplication, rolbypassrls, rolconnlimit, rolpassword, rolvaliduntil)";
    let insert = format!("INSERT INTO {authid} VALUES ('987654', 'evil', true, true, true, true, true, true, true, -1, NULL, NULL);");
    let copy = format!("COPY {authid} FROM stdin;\n987654\tevil\tt\tt\tt\tt\tt\tt\tt\t-1\t\\N\t\\N\n\\.\n");
    for sql in [
        insert.as_str(),
        copy.as_str(),
        // The server finds an unqualified catalog first in pg_catalog.
        "INSERT INTO pg_authid (oid, rolname) VALUES ('987654', 'evil');",
        "INSERT INTO pg_catalog.pg_largeobject_metadata (oid, lomowner, lomacl) VALUES ('987655', '10', NULL);",
        "INSERT INTO information_schema.sql_features VALUES ('x');",
        "INSERT INTO pg_toast.pg_toast_1 VALUES (1);",
        "CREATE OR REPLACE FUNCTION pg_catalog.setval(regclass, bigint) RETURNS bigint LANGUAGE sql AS 'SELECT 1::bigint';",
        "CREATE TABLE pg_catalog.x (a int);",
        "CREATE INDEX i ON pg_catalog.pg_authid (rolname);",
        "CREATE TRIGGER t AFTER INSERT ON pg_catalog.pg_class FOR EACH ROW EXECUTE FUNCTION public.f();",
        "CREATE RULE r AS ON INSERT TO pg_catalog.pg_class DO INSTEAD NOTHING;",
        "CREATE POLICY p ON pg_catalog.pg_class;",
        "ALTER TABLE pg_catalog.pg_authid ALTER COLUMN rolname SET STATISTICS 1;",
        "COMMENT ON TABLE pg_catalog.pg_class IS 'x';",
        "COMMENT ON COLUMN pg_catalog.pg_class.relname IS 'x';",
        "COMMENT ON CONSTRAINT c ON pg_catalog.pg_class IS 'x';",
        "DROP TABLE pg_catalog.pg_class;",
        "DROP TRIGGER t ON pg_catalog.pg_class;",
        "REFRESH MATERIALIZED VIEW pg_catalog.m;",
        "SECURITY LABEL ON TABLE pg_catalog.pg_class IS 'x';",
        // Names written without their schema, which pg_dump never does.
        "INSERT INTO t VALUES (1);",
        "COPY t FROM stdin;\n\\.\n",
        "CREATE TABLE t (a int);",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1';",
        "ALTER TABLE ONLY t ADD CONSTRAINT c CHECK (true);",
    ] {
        refused(sql);
    }
    // Grants run only with Keep owners, and then not on the server's own objects.
    for sql in [
        "GRANT SELECT ON pg_catalog.pg_authid TO PUBLIC;",
        "GRANT SELECT ON TABLE pg_catalog.pg_authid TO PUBLIC;",
        "GRANT EXECUTE ON FUNCTION pg_catalog.pg_read_file(text) TO PUBLIC;",
        "GRANT EXECUTE ON FUNCTION pg_read_file(text) TO PUBLIC;",
        "GRANT CREATE ON SCHEMA pg_catalog TO PUBLIC;",
        "GRANT USAGE ON SCHEMA information_schema TO PUBLIC;",
    ] {
        assert!(matches!(verdict(sql, &keep()), Verdict::Refuse { .. }), "{sql}: {:?}", verdict(sql, &keep()));
        assert_eq!(verdict(sql, &no_owners()), Verdict::Drop { why: OWNERS_OFF }, "{sql}");
    }
    // What pg_dump writes about the server's own objects and kinds that live in no schema.
    for sql in [
        "CREATE EXTENSION IF NOT EXISTS plpgsql WITH SCHEMA pg_catalog;",
        "COMMENT ON EXTENSION plpgsql IS 'PL/pgSQL procedural language';",
        "CREATE TABLE public.t (a text COLLATE pg_catalog.\"default\");",
        "CREATE TRIGGER tr AFTER INSERT ON public.t FOR EACH ROW EXECUTE FUNCTION public.f();",
        "CREATE RULE r AS ON INSERT TO public.t DO INSTEAD NOTHING;",
        "CREATE POLICY p ON public.t USING (true);",
        "CREATE INDEX t_a ON ONLY public.t USING btree (a);",
        "COMMENT ON CONSTRAINT c ON public.t IS 'x';",
        "COMMENT ON CONSTRAINT c ON DOMAIN public.d IS 'x';",
        "COMMENT ON TRIGGER tr ON public.t IS 'x';",
        "COMMENT ON SCHEMA public IS 'standard public schema';",
        "COMMENT ON LARGE OBJECT 16400 IS 'x';",
        "GRANT SELECT ON TABLE public.t TO app;",
        "GRANT USAGE ON SCHEMA public TO app;",
        "REFRESH MATERIALIZED VIEW public.m;",
        "DROP POLICY IF EXISTS p ON public.t;",
        "DROP FUNCTION IF EXISTS public.f(integer);",
        "DROP EXTENSION IF EXISTS pgcrypto;",
    ] {
        passes(sql);
    }
}

#[test]
fn search_path_set_only_empty() {
    passes("SELECT pg_catalog.set_config('search_path', '', false);");
    refused("SELECT pg_catalog.set_config('search_path', 'evil, pg_catalog', false);");
    refused("SELECT pg_catalog.set_config('search_path', 'public', false);");
}

#[test]
fn create_schema_only_bare() {
    passes("CREATE SCHEMA shop;");
    passes("CREATE SCHEMA IF NOT EXISTS shop;");
    assert_eq!(verdict("CREATE SCHEMA shop AUTHORIZATION app;", &keep()), Verdict::Pass);
    assert!(matches!(verdict("CREATE SCHEMA shop AUTHORIZATION app;", &no_owners()), Verdict::Refuse { .. }));
    for sql in [
        "CREATE SCHEMA gate_sc GRANT SELECT ON TABLE public.gate_t TO PUBLIC;",
        "CREATE SCHEMA gate_sc CREATE TABLE x AS SELECT 1;",
        "CREATE SCHEMA gate_sc CREATE VIEW v AS SELECT 1;",
        "CREATE SCHEMA pg_evil;",
    ] {
        refused(sql);
    }
}

#[test]
fn functions_in_c_refused() {
    for sql in [
        "CREATE FUNCTION public.gate_c() RETURNS int LANGUAGE c AS '$libdir/auto_explain', 'gate_none';",
        "CREATE FUNCTION public.gate_c() RETURNS int AS '$libdir/x', 'y' LANGUAGE C STRICT;",
        "CREATE OR REPLACE FUNCTION public.gate_i() RETURNS int LANGUAGE internal AS 'int4in';",
        "CREATE FUNCTION public.gate_c() RETURNS int LANGUAGE 'c' AS '$libdir/x';",
        "CREATE PROCEDURE public.gate_p() LANGUAGE c AS '$libdir/x', 'y';",
    ] {
        refused(sql);
    }
    passes("CREATE FUNCTION public.f() RETURNS integer LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$;");
}

/// pg_dump never writes `UESCAPE`: after a quoted name it changes what the name reads, so every
/// statement with one after a quoted name or a string is refused.
#[test]
fn uescape_refused() {
    for sql in [
        "CREATE FUNCTION dbee.U&\"pg_catalog\" UESCAPE '!'.gate13_fn() RETURNS int LANGUAGE sql AS 'SELECT 1';",
        "CREATE OR REPLACE FUNCTION dbee.U&\"pg_catalog\" UESCAPE '!'.setval(regclass, bigint) RETURNS bigint LANGUAGE sql AS 'SELECT 1::bigint';",
        "CREATE TABLE dbee.U&\"information_schema\" UESCAPE '!'.gate13_x (a int);",
        "CREATE TABLE dbee.U&\"pg_catalog\" UESCAPE '!'.gate13_x (a int);",
        "GRANT SELECT ON TABLE dbee.U&\"pg_catalog\" UESCAPE '!'.pg_authid TO PUBLIC;",
        "GRANT EXECUTE ON FUNCTION dbee.U&\"pg_catalog\" UESCAPE '!'.pg_read_file(text) TO PUBLIC;",
        "COMMENT ON TABLE dbee.U&\"pg_catalog\" UESCAPE '!'.pg_authid IS 'gate13';",
        "CREATE INDEX gate13_ci ON dbee.U&\"pg_catalog\" UESCAPE '!'.pg_authid (rolname);",
        "COMMENT ON COLUMN dbee.U&\"pg_catalog\" UESCAPE '!'.pg_authid.rolname IS 'gate13';",
        "REFRESH MATERIALIZED VIEW dbee.U&\"pg_catalog\" UESCAPE '!'.gate_none;",
        "GRANT SELECT ON TABLE public.U&\"gate_t\" UESCAPE '!', pg_catalog.pg_authid TO PUBLIC;",
        "GRANT EXECUTE ON FUNCTION public.U&\"gate_fn\" UESCAPE '!'(), pg_catalog.pg_read_file(text) TO PUBLIC;",
        "GRANT CREATE ON SCHEMA U&\"public\" UESCAPE '!', pg_catalog TO PUBLIC;",
        "DROP TABLE IF EXISTS public.U&\"gate_x\" UESCAPE '!', information_schema.sql_features;",
        "DROP VIEW public.U&\"gate_v\" UESCAPE '!', information_schema.tables;",
        "DROP FUNCTION public.U&\"gate_fn\" UESCAPE '!'(), pg_catalog.pg_read_file(text);",
        "CREATE TABLE public.gate13_c () INHERITS (public.U&\"gate_t\" UESCAPE '!', pg_catalog.pg_authid);",
        "SELECT pg_catalog.set_config(U&'search_path' UESCAPE '!', '', false);",
    ] {
        assert!(matches!(verdict(sql, &keep()), Verdict::Refuse { .. }), "{sql}: {:?}", verdict(sql, &keep()));
        if !sql.starts_with("GRANT") {
            refused(sql);
        }
    }
    // A column named uescape, as pg_dump writes it, is a name like any other.
    passes("CREATE TABLE public.t (uescape integer);");
}

/// A function and a procedure with an SQL-standard body, as pg_dump writes them, pass whole: the
/// statements of the body are its definition, run only when it is called.
#[test]
fn sql_standard_bodies_pass_as_definitions() {
    for sql in [
        "CREATE FUNCTION public.f(x integer) RETURNS integer\n    LANGUAGE sql\n    BEGIN ATOMIC\n SELECT CASE WHEN (x > 0) THEN (x + 1) ELSE 0 END AS \"case\";\nEND;",
        "CREATE PROCEDURE public.p(IN x integer)\n    LANGUAGE sql\n    BEGIN ATOMIC\n INSERT INTO public.t (a, note)\n   VALUES (x, 'END;');\n INSERT INTO public.t (a)\n   VALUES (CASE x WHEN 1 THEN 10 ELSE 20 END);\nEND;",
    ] {
        assert_eq!(pieces(sql).len(), 1, "{sql}: split into {:?}", pieces(sql));
    }
    passes(
        "CREATE FUNCTION public.f(x integer) RETURNS integer\n    LANGUAGE sql\n    BEGIN ATOMIC\n SELECT CASE WHEN (x > 0) THEN (x + 1) ELSE 0 END AS \"case\";\nEND;",
    );
    passes(
        "CREATE PROCEDURE public.p(IN x integer)\n    LANGUAGE sql\n    BEGIN ATOMIC\n INSERT INTO public.t (a, note)\n   VALUES (x, 'END;');\n INSERT INTO public.t (a)\n   VALUES (CASE x WHEN 1 THEN 10 ELSE 20 END);\nEND;",
    );
    // Its own target is judged as any function's.
    refused("CREATE FUNCTION pg_catalog.f() RETURNS integer LANGUAGE sql BEGIN ATOMIC SELECT 1; END;");
}

/// An SQL-standard body as long as pg_dump 14 writes one of 250,000 statements (about 2.5 MiB)
/// is one statement and passes whole.
#[test]
fn a_long_sql_standard_body_passes_whole() {
    let sql =
        format!("CREATE FUNCTION public.f() RETURNS integer\n    LANGUAGE sql\n    BEGIN ATOMIC\n{} SELECT 7;\nEND;", " SELECT 1;\n".repeat(250_000));
    assert_eq!(pieces(&sql).len(), 1);
    passes(&sql);
}

/// A name of three parts (`<database>.<schema>.<object>`, which the server takes for the current
/// database) is refused: a dump never writes one.
#[test]
fn three_part_names_refused() {
    let authid = "dbee.pg_catalog.pg_authid (oid, rolname, rolsuper, rolinherit, rolcreaterole, rolcreatedb, rolcanlogin, rolreplication, rolbypassrls, rolconnlimit, rolpassword, rolvaliduntil)";
    let insert = format!("INSERT INTO {authid} VALUES ('987654', 'gate10_evil', true, true, true, true, true, true, true, -1, NULL, NULL);");
    let copy = format!("COPY {authid} FROM stdin;\n987654\tgate10_copy\tt\tt\tt\tt\tt\tt\tt\t-1\t\\N\t\\N\n\\.\n");
    for sql in [
        insert.as_str(),
        copy.as_str(),
        "CREATE OR REPLACE FUNCTION dbee.pg_catalog.setval(regclass, bigint) RETURNS bigint LANGUAGE sql AS 'SELECT 1::bigint';",
        "CREATE FUNCTION dbee.pg_catalog.gate_fn() RETURNS int LANGUAGE sql AS 'SELECT 1';",
        "CREATE TABLE dbee.pg_catalog.gate_x (a int);",
        "CREATE TABLE dbee.information_schema.gate_x (a int);",
        "ALTER TABLE dbee.pg_catalog.pg_authid ALTER COLUMN rolname SET STATISTICS 1;",
        "ALTER TABLE ONLY dbee.pg_catalog.pg_class ENABLE ROW LEVEL SECURITY;",
        "ALTER FUNCTION dbee.pg_catalog.pg_read_file(text) OWNER TO postgres;",
        "GRANT EXECUTE ON FUNCTION dbee.pg_catalog.pg_read_file(text) TO PUBLIC;",
        "GRANT SELECT ON TABLE dbee.pg_catalog.pg_authid TO PUBLIC;",
        "COMMENT ON TABLE dbee.pg_catalog.pg_authid IS 'x';",
        "COMMENT ON COLUMN dbee.pg_catalog.pg_authid.rolname IS 'x';",
        "DROP FUNCTION dbee.pg_catalog.pg_read_file(text);",
        "CREATE INDEX gate_ci ON dbee.pg_catalog.pg_authid (rolname);",
        "CREATE TRIGGER gate_tr AFTER INSERT ON dbee.pg_catalog.pg_authid FOR EACH ROW EXECUTE FUNCTION public.gate_tf();",
        "CREATE POLICY gate_pol ON dbee.pg_catalog.pg_authid USING (true);",
        "CREATE RULE gate_r AS ON INSERT TO dbee.pg_catalog.pg_authid DO INSTEAD NOTHING;",
        "REFRESH MATERIALIZED VIEW dbee.pg_catalog.gate_none;",
        "CREATE TABLE public.\"x\".\"y\".z (a int);",
    ] {
        if sql.starts_with("GRANT") || sql.starts_with("ALTER FUNCTION") {
            assert!(matches!(verdict(sql, &keep()), Verdict::Refuse { .. }), "{sql}: {:?}", verdict(sql, &keep()));
        } else {
            refused(sql);
        }
    }
    // A column is named `schema.table.column`.
    passes("COMMENT ON COLUMN public.t.a IS 'x';");
}

/// Every object of a statement that names several is checked, as is a table a new table
/// inherits from or is a partition of.
#[test]
fn every_object_named_is_checked() {
    for sql in [
        "GRANT SELECT ON TABLE public.gate_t, pg_catalog.pg_authid TO PUBLIC;",
        "GRANT EXECUTE ON FUNCTION public.gate_tf(), pg_catalog.pg_read_file(text) TO PUBLIC;",
        "GRANT CREATE ON SCHEMA public, pg_catalog TO PUBLIC;",
        "REVOKE ALL ON TABLE public.gate_t, pg_catalog.pg_class FROM PUBLIC;",
    ] {
        assert!(matches!(verdict(sql, &keep()), Verdict::Refuse { .. }), "{sql}: {:?}", verdict(sql, &keep()));
    }
    for sql in [
        "DROP TABLE public.gate_t, pg_catalog.pg_authid;",
        "DROP FUNCTION public.gate_tf(), pg_catalog.pg_read_file(text);",
        "CREATE TABLE public.gate_i (a int) INHERITS (pg_catalog.pg_authid);",
        "CREATE TABLE public.gate_i2 (a int) INHERITS (public.p, pg_catalog.pg_class);",
        "CREATE TABLE public.gate_p PARTITION OF pg_catalog.pg_class FOR VALUES IN (1);",
    ] {
        refused(sql);
    }
    passes("GRANT SELECT ON TABLE public.a, public.b TO PUBLIC;");
    passes("DROP TABLE public.a, public.b;");
    passes("CREATE TABLE public.c (a int) INHERITS (public.p);");
}

/// A language is a plain word or a plain quoted string, as pg_dump writes it; C and internal are
/// refused however they are spelled.
#[test]
fn a_language_spelled_otherwise_refused() {
    for sql in [
        "CREATE FUNCTION public.gate_c() RETURNS language_handler AS '$libdir/plpgsql', 'plpgsql_call_handler' LANGUAGE E'c';",
        "CREATE FUNCTION public.gate_c() RETURNS language_handler AS '$libdir/plpgsql', 'plpgsql_call_handler' LANGUAGE $$c$$;",
        "CREATE FUNCTION public.gate_c() RETURNS language_handler AS '$libdir/plpgsql', 'plpgsql_call_handler' LANGUAGE $q$c$q$;",
        "CREATE FUNCTION public.gate_c() RETURNS language_handler AS '$libdir/plpgsql', 'plpgsql_call_handler' LANGUAGE U&'c';",
        "CREATE FUNCTION public.gate_c() RETURNS language_handler AS '$libdir/plpgsql', 'plpgsql_call_handler' LANGUAGE e'c';",
        "CREATE FUNCTION public.gate_i(int4, int4) RETURNS int4 AS 'int4pl' LANGUAGE $$internal$$;",
        "CREATE FUNCTION public.gate_i(int4, int4) RETURNS int4 AS 'int4pl' LANGUAGE E'internal';",
        "CREATE PROCEDURE public.gate_cp() AS '$libdir/plpgsql', 'plpgsql_call_handler' LANGUAGE $$c$$;",
        "CREATE OR REPLACE FUNCTION public.gate_c2() RETURNS int AS 'int4pl' LANGUAGE E'internal';",
        "CREATE FUNCTION public.gate_q() RETURNS int LANGUAGE \"c\" AS '$libdir/x', 'y';",
        "CREATE FUNCTION public.gate_s() RETURNS int LANGUAGE E'sql' AS 'SELECT 1';",
    ] {
        refused(sql);
    }
    passes("CREATE FUNCTION public.f() RETURNS integer LANGUAGE 'plpgsql' AS $$ BEGIN RETURN 1; END $$;");
    passes("CREATE FUNCTION public.f() RETURNS integer LANGUAGE sql AS 'SELECT 1';");
}

/// Every object a statement ties its subject to goes through the same check as the subject:
/// the table a table inherits from or becomes a partition of, a partition index, the column that
/// owns a sequence, a referenced table, a constraint trigger's other table, the table statistics
/// are on, a table copied with `LIKE` or a type a table is `OF`, the table a rule's action writes
/// to, the schemas of default privileges, and a commented column's table.
#[test]
fn every_object_a_statement_ties_to_is_checked() {
    for sql in [
        "ALTER TABLE public.gate_t INHERIT pg_catalog.pg_authid;",
        "ALTER TABLE public.gate_t INHERIT gate_p;",
        "ALTER TABLE public.gate_p ATTACH PARTITION pg_catalog.pg_authid FOR VALUES IN (1);",
        "ALTER TABLE public.gate_p ATTACH PARTITION dbee.pg_catalog.pg_authid FOR VALUES IN (1);",
        "ALTER TABLE ONLY public.gate_p ATTACH PARTITION gate_x FOR VALUES IN (1);",
        "ALTER INDEX public.gate_i ATTACH PARTITION pg_catalog.pg_authid_oid_index;",
        "ALTER SEQUENCE public.gate_s OWNED BY pg_catalog.pg_authid.oid;",
        "ALTER SEQUENCE public.gate_s OWNED BY dbee.pg_catalog.pg_authid.oid;",
        "ALTER SEQUENCE public.gate_s OWNED BY gate_t.a;",
        "ALTER TABLE ONLY public.gate_t ADD CONSTRAINT gate_fk FOREIGN KEY (a) REFERENCES pg_catalog.pg_authid(oid);",
        "ALTER TABLE ONLY public.gate_t ADD CONSTRAINT gate_fk FOREIGN KEY (a) REFERENCES dbee.pg_catalog.pg_authid(oid);",
        "CREATE TABLE public.gate_r (o oid REFERENCES pg_catalog.pg_authid(oid));",
        "CREATE TABLE public.gate_r (o oid, FOREIGN KEY (o) REFERENCES pg_catalog.pg_authid (oid));",
        "CREATE CONSTRAINT TRIGGER gate_tr AFTER INSERT ON public.gate_t FROM pg_catalog.pg_authid FOR EACH ROW EXECUTE FUNCTION public.gate_tf();",
        "CREATE STATISTICS public.gate_st ON relname, relkind FROM pg_catalog.pg_class;",
        "CREATE STATISTICS public.gate_st (ndistinct) ON a, b FROM dbee.pg_catalog.pg_class;",
        "CREATE TABLE public.gate_c (LIKE pg_catalog.pg_authid INCLUDING ALL);",
        "CREATE TABLE public.gate_c (a int, LIKE pg_catalog.pg_authid);",
        "CREATE TABLE public.gate_c OF pg_catalog.gate_none;",
        "CREATE RULE gate_r AS ON INSERT TO public.gate_t DO INSTEAD INSERT INTO pg_catalog.pg_authid (oid, rolname) VALUES ('987654', 'gate_evil');",
        "CREATE RULE gate_r AS ON INSERT TO public.gate_t DO ALSO UPDATE pg_catalog.pg_class SET relname = 'x';",
        "CREATE RULE gate_r AS ON INSERT TO public.gate_t DO ALSO DELETE FROM ONLY pg_catalog.pg_authid;",
        "CREATE RULE gate_r AS ON INSERT TO public.gate_t DO ALSO (INSERT INTO public.u VALUES (1); DELETE FROM pg_catalog.pg_authid);",
        "COMMENT ON COLUMN gate_t.a IS 'x';",
        "ALTER DEFAULT PRIVILEGES IN SCHEMA pg_catalog GRANT SELECT ON TABLES TO PUBLIC;",
        "ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public, information_schema GRANT SELECT ON TABLES TO PUBLIC;",
    ] {
        refused(sql);
    }
    for sql in [
        "ALTER TABLE ONLY public.c INHERIT public.p;",
        "ALTER TABLE ONLY public.gate_p ATTACH PARTITION public.gate_x FOR VALUES IN (1);",
        "ALTER INDEX public.i ATTACH PARTITION public.i_1;",
        "ALTER SEQUENCE public.s OWNED BY public.\"gate_t\".a;",
        "ALTER TABLE ONLY public.t ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES public.p(id) ON DELETE CASCADE;",
        "CREATE CONSTRAINT TRIGGER tr AFTER INSERT ON public.t FROM public.o DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION public.f();",
        "CREATE STATISTICS public.st ON a, b FROM public.t;",
        "CREATE TABLE public.t OF public.typ;",
        "CREATE TABLE public.t (a text, b text, CONSTRAINT c CHECK ((a ~~ b)), CHECK (a LIKE b));",
        "CREATE RULE r AS ON INSERT TO public.t DO INSTEAD INSERT INTO public.u (a) VALUES (new.a);",
        "CREATE RULE r AS ON UPDATE TO public.t DO INSTEAD NOTHING;",
        "CREATE RULE \"_RETURN\" AS ON SELECT TO public.v DO INSTEAD SELECT t.a FROM public.t FOR UPDATE OF t;",
        "COMMENT ON COLUMN public.t.a IS 'x';",
        "ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public GRANT SELECT ON TABLES TO PUBLIC;",
        "DROP OPERATOR public.=== (integer, integer);",
    ] {
        passes(sql);
    }
}

/// A list whose item is not a plain name (an operator, a large object's number) stops being read
/// there: such a list is refused, since a dump names one object in each `DROP` and `GRANT`.
#[test]
fn a_list_item_that_is_not_a_name_ends_the_check_by_refusing() {
    refused("DROP OPERATOR public.=== (integer, integer), pg_catalog.+ (integer, integer);");
    refused("DROP OPERATOR public.===, pg_catalog.+;");
    let grant = "GRANT SELECT ON LARGE OBJECT 1, 2 TO PUBLIC;";
    assert!(matches!(verdict(grant, &keep()), Verdict::Refuse { .. }), "{grant}: {:?}", verdict(grant, &keep()));
    passes("GRANT SELECT ON LARGE OBJECT 1 TO PUBLIC;");
}

/// The verdict on `sql` in a file of rows going into the tables `t` and `Odd Name` of `shop`.
fn rows_verdict(sql: &str) -> Verdict {
    let tables = ["t".to_owned(), "Odd Name".to_owned()];
    let sequences = ["t_a_seq".to_owned(), "T \"a\" seq".to_owned(), "s".to_owned()];
    let t = Target { rows: Some(Rows { schema: "shop", tables: &tables, sequences: &sequences }), ..keep() };
    statement(&st(sql), &t)
}

/// A file of rows: the INSERTs dbee's writer writes (a table named alone, values cast to a type
/// name as the writer writes it) and what `pg_dump --data-only` writes pass, into the checked
/// tables of the one schema only.
#[test]
fn rows_pass_into_the_checked_tables_of_one_schema() {
    for sql in [
        "INSERT INTO \"t\" (\"a\", \"b\") VALUES\n  (CAST('1' AS integer), CAST($v$a\\b$v$ AS text)),\n  (NULL, CAST('x' AS character varying(20)[]));",
        "INSERT INTO \"Odd Name\" (\"a\") VALUES (CAST('2026-12-06 05:00:00+00' AS timestamp(3) with time zone));",
        "INSERT INTO \"t\" (\"a\") VALUES (CAST(-1 AS \"My Schema\".\"my type\")), (CAST(TRUE AS boolean));",
        "INSERT INTO shop.t (a) VALUES (1, 'x');",
        "INSERT INTO t VALUES (1);",
        "SELECT pg_catalog.set_config('search_path', '', false);",
        "SET DateStyle = 'ISO, MDY';",
        "SET IntervalStyle = 'postgres';",
    ] {
        assert_eq!(rows_verdict(sql), Verdict::Pass, "{sql}");
    }
    let copy = "COPY shop.t (a) FROM stdin;\n1\n\\.\n";
    assert_eq!(rows_verdict(copy), Verdict::Pass);
    // A sequence of the schema, named in two parts: its value is held for the end.
    for sql in [
        "SELECT pg_catalog.setval('shop.t_a_seq', 3, true);",
        "SELECT pg_catalog.setval('\"shop\".\"T \"\"a\"\" seq\"', 3, false);",
        "SELECT pg_catalog.setval('SHOP.s', 1);",
    ] {
        assert_eq!(rows_verdict(sql), Verdict::Drop { why: SEQUENCE_AT_END }, "{sql}");
    }
    // A timeout of the file's is not run: the replace waits, and the user cancels it.
    for sql in ["SET statement_timeout = 0;", "SET lock_timeout = '1s';", "SET idle_in_transaction_session_timeout = 0;"] {
        assert_eq!(rows_verdict(sql), Verdict::Drop { why: TIMEOUT_DROPPED }, "{sql}");
    }
    assert_eq!(rows_verdict("SET row_security = off;"), Verdict::Drop { why: ROW_SECURITY_OFF });
    // Row security set by the file to anything else; a sequence the import did not check.
    for sql in
        ["SET row_security = on;", "SET row_security = 'on';", "SET row_security TO DEFAULT;", "SELECT pg_catalog.setval('shop.other_seq', 3, true);"]
    {
        assert!(matches!(rows_verdict(sql), Verdict::Refuse { .. }), "{sql}: {:?}", rows_verdict(sql));
    }
}

/// In a file of rows, everything but rows into the checked tables is refused: another table,
/// another schema, a catalog, a value the server would compute, a second statement, a COPY
/// that is not FROM stdin, a structure statement, a sequence outside the schema.
#[test]
fn rows_refuse_everything_else() {
    for sql in [
        "INSERT INTO \"u\" (\"a\") VALUES (1);",
        "INSERT INTO \"pg_authid\" (\"rolname\") VALUES ('x');",
        "INSERT INTO pg_catalog.pg_authid (rolname) VALUES ('x');",
        "INSERT INTO public.t (a) VALUES (1);",
        "INSERT INTO x.shop.t (a) VALUES (1);",
        "INSERT INTO \"t\" (\"a\") VALUES (CAST(pg_catalog.pg_read_file('/etc/passwd') AS text));",
        "INSERT INTO \"t\" (\"a\") VALUES (CAST((SELECT rolpassword FROM pg_catalog.pg_authid LIMIT 1) AS text));",
        "INSERT INTO \"t\" (\"a\") VALUES (CAST(CAST('1' AS integer) AS integer));",
        "INSERT INTO \"t\" (\"a\") VALUES (CAST('1' AS integer) + 1);",
        "INSERT INTO \"t\" (\"a\") VALUES (CAST('1' AS integer /* x */));",
        "INSERT INTO \"t\" (\"a\") VALUES (CAST('1' AS text COLLATE \"C\"));",
        "INSERT INTO \"t\" (\"a\") VALUES (CAST('1' AS int) ), (lower('X'));",
        "INSERT INTO \"t\" (\"a\") SELECT 1;",
        "INSERT INTO \"t\" (\"a\") VALUES (1) RETURNING (SELECT 1);",
        "INSERT INTO \"t\" (\"a\") VALUES (1) ON CONFLICT DO NOTHING;",
        "COPY shop.t (a) FROM PROGRAM 'touch /tmp/x';",
        "COPY \"u\" FROM stdin;\n1\n\\.\n",
        "CREATE TABLE shop.t2 (a int);",
        "DELETE FROM shop.t;",
        "TRUNCATE shop.t;",
        "SELECT pg_catalog.setval('public.s', 3, true);",
        "SELECT pg_catalog.setval('\"shop\".s', 3, true), pg_catalog.setval('public.s', 1);",
        "SELECT pg_catalog.lo_unlink(1);",
        "SELECT pg_catalog.setval('s', 3, true);",
        "SELECT pg_catalog.setval('x.shop.s', 3, true);",
        "SELECT pg_catalog.setval('shop.s.x', 3, true);",
        "SELECT pg_catalog.setval('shop.', 3, true);",
        "SELECT pg_catalog.setval('\"shop\"x.s', 3, true);",
        "SELECT pg_catalog.setval('\"shop.s', 3, true);",
        "SELECT pg_catalog.setval('shop.s', (SELECT 3), true);",
        "ALTER TABLE shop.t DISABLE TRIGGER ALL;",
        "SET search_path = public;",
        "SET DateStyle = pg_catalog.x;",
    ] {
        assert!(matches!(rows_verdict(sql), Verdict::Refuse { .. }), "{sql}: {:?}", rows_verdict(sql));
    }
    // A dump's own rules are unchanged: a CAST value is still refused there.
    refused("INSERT INTO shop.t (a) VALUES (CAST('1' AS integer));");
}

/// What a `CREATE` makes, as a replace lists it: schema and name folded as the server folds them,
/// an index in its table's schema; nothing for what lives in no schema or goes with its table.
#[test]
fn the_object_a_create_makes() {
    let o = |schema: &str, name: &str| Some((schema.to_owned(), name.to_owned()));
    assert_eq!(made(&st("CREATE TABLE Sc.\"Odd T\" (a int);")), o("sc", "Odd T"));
    assert_eq!(made(&st("CREATE OR REPLACE VIEW sc.v AS SELECT 1;")), o("sc", "v"));
    assert_eq!(made(&st("CREATE FUNCTION sc.f(x integer) RETURNS integer LANGUAGE sql AS 'SELECT x';")), o("sc", "f"));
    assert_eq!(made(&st("CREATE UNIQUE INDEX p_name ON ONLY sc.p USING btree (name);")), o("sc", "p_name"));
    assert_eq!(made(&st("CREATE SEQUENCE sc.s START WITH 1;")), o("sc", "s"));
    assert_eq!(made(&st("CREATE MATERIALIZED VIEW sc.m AS SELECT 1 WITH NO DATA;")), o("sc", "m"));
    for none in [
        "CREATE SCHEMA sc;",
        "CREATE EXTENSION IF NOT EXISTS hstore WITH SCHEMA public;",
        "CREATE TRIGGER t BEFORE INSERT ON sc.p FOR EACH ROW EXECUTE FUNCTION sc.f();",
        "CREATE POLICY p ON sc.p USING (true);",
        "INSERT INTO sc.p VALUES (1);",
    ] {
        assert_eq!(made(&st(none)), None, "{none}");
    }
}

/// A replace of the open database runs only what touches the objects the file makes: a name
/// outside them (as subject, column, referenced table, sequence) is refused; a schema is never
/// dropped and is made only if it is not there; a drop is of what exists.
#[test]
fn a_replace_touches_only_what_the_file_makes() {
    let objects = made_by(&[
        "CREATE TABLE sc.p (id integer, name text);",
        "CREATE SEQUENCE sc.p_id_seq;",
        "CREATE INDEX p_name ON sc.p USING btree (name);",
        "CREATE SCHEMA other;",
    ]);
    let schemas = vec!["sc".to_owned()];
    let t = Target { keep_owners: false, file_has_drops: true, schemas: &schemas, settings: None, rows: None };
    let v = |sql: &str| replace_statement(&st(sql), &t, &objects);
    for pass in [
        "CREATE TABLE sc.p (id integer, name text);",
        "ALTER TABLE ONLY sc.p ADD CONSTRAINT p_pkey PRIMARY KEY (id);",
        "ALTER SEQUENCE sc.p_id_seq OWNED BY sc.p.id;",
        "COPY sc.p (id, name) FROM stdin;\n\\.\n",
        "SELECT pg_catalog.setval('sc.p_id_seq', 2, true);",
        "CREATE INDEX p_name ON sc.p USING btree (name);",
        "DROP INDEX IF EXISTS sc.p_name;",
        "COMMENT ON COLUMN sc.p.name IS 'x';",
    ] {
        assert_eq!(v(pass), Verdict::Pass, "{pass}");
    }
    for refused in [
        "DROP TABLE keep.k;",
        "DROP TABLE IF EXISTS sc.mine;",
        "INSERT INTO keep.k VALUES (1);",
        "COMMENT ON TABLE keep.k IS 'x';",
        "COMMENT ON COLUMN keep.k.x IS 'x';",
        "ALTER TABLE ONLY sc.p ADD CONSTRAINT f FOREIGN KEY (id) REFERENCES keep.k(x);",
        "ALTER TABLE ONLY keep.k ADD CONSTRAINT f FOREIGN KEY (x) REFERENCES sc.p(id);",
        "SELECT pg_catalog.setval('keep.s', 2, true);",
        "SELECT pg_catalog.lo_create('16397');",
        "CREATE TRIGGER t BEFORE INSERT ON keep.k FOR EACH ROW EXECUTE FUNCTION sc.f();",
    ] {
        assert!(matches!(v(refused), Verdict::Refuse { .. }), "{refused}: {:?}", v(refused));
    }
    assert_eq!(v("DROP SCHEMA sc;"), Verdict::Drop { why: SCHEMA_KEPT });
    assert_eq!(v("DROP SCHEMA IF EXISTS sc;"), Verdict::Drop { why: SCHEMA_KEPT });
    assert!(
        matches!(v("CREATE SCHEMA sc;"), Verdict::Rewrite { text, .. } if text.starts_with(b"CREATE SCHEMA IF NOT EXISTS sc")),
        "{:?}",
        v("CREATE SCHEMA sc;")
    );
    assert_eq!(v("CREATE SCHEMA other;"), Verdict::Pass);
    assert!(
        matches!(v("DROP TABLE sc.p;"), Verdict::Rewrite { text, .. } if text.starts_with(b"DROP TABLE IF EXISTS sc.p")),
        "{:?}",
        v("DROP TABLE sc.p;")
    );
    assert_eq!(v("DROP TABLE IF EXISTS sc.p;"), Verdict::Pass);
}

/// What a file's statements make, as [`makes`] lists it.
fn made_by(file: &[&str]) -> Vec<Made> {
    file.iter().filter_map(|sql| makes(&st(sql))).collect()
}

/// A replace matches a statement's subject by its class and a routine's by its argument types;
/// an object of no schema only when the file makes it; a schema only when the file makes it or
/// makes objects in it; and refuses CASCADE, which takes along what the file does not make.
#[test]
fn a_replace_matches_kind_and_signature_and_refuses_cascade() {
    let made = made_by(&[
        "CREATE SCHEMA sc;",
        "CREATE TABLE sc.p (id integer, name text);",
        "CREATE FUNCTION sc.f(x integer, y text DEFAULT 'a,b') RETURNS integer LANGUAGE sql AS 'SELECT x';",
        "CREATE FUNCTION sc.g(a integer, OUT b integer) RETURNS integer LANGUAGE sql AS 'SELECT a';",
        "CREATE COLLATION sc.coll (provider = libc, locale = 'C');",
        "CREATE TABLE sc.idt (id integer NOT NULL);",
        "ALTER TABLE sc.idt ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (\n    SEQUENCE NAME sc.idt_id_seq\n    START WITH 1\n);",
        "CREATE EXTENSION IF NOT EXISTS hstore WITH SCHEMA sc;",
    ]);
    assert!(made.contains(&Made { class: "relation".into(), schema: "sc".into(), name: "idt_id_seq".into(), args: None, on: None }), "{made:?}");
    let schemas = vec!["sc".to_owned(), "keep".to_owned()];
    let t = Target { keep_owners: false, file_has_drops: true, schemas: &schemas, settings: None, rows: None };
    let v = |sql: &str| replace_statement(&st(sql), &t, &made);
    for pass in [
        "DROP FUNCTION sc.f(x integer, y text);",
        "DROP FUNCTION IF EXISTS sc.f(integer, text);",
        "COMMENT ON FUNCTION sc.f(x integer, y text) IS 'x';",
        "DROP FUNCTION sc.g(a integer);",
        "SELECT pg_catalog.setval('sc.idt_id_seq', 3, true);",
        "COMMENT ON EXTENSION hstore IS 'x';",
        "COMMENT ON SCHEMA sc IS 'x';",
        "DROP COLLATION sc.coll;",
        "DROP TABLE sc.p;",
        "ALTER TABLE ONLY sc.p ADD CONSTRAINT f FOREIGN KEY (id) REFERENCES sc.p(id) ON DELETE CASCADE ON UPDATE CASCADE;",
    ] {
        assert!(!matches!(v(pass), Verdict::Refuse { .. }), "{pass}: {:?}", v(pass));
    }
    for refused in [
        "DROP FUNCTION sc.f(text);",
        "DROP FUNCTION sc.f(integer);",
        "DROP FUNCTION sc.f;",
        "DROP TABLE sc.f;",
        "DROP VIEW sc.f;",
        "DROP FUNCTION sc.p(integer);",
        "DROP COLLATION sc.coll CASCADE;",
        "DROP TABLE sc.p CASCADE;",
        "DROP EXTENSION citext;",
        "COMMENT ON EXTENSION citext IS 'x';",
        "COMMENT ON SCHEMA keep IS 'x';",
        "DROP CAST (text AS keep.d);",
        "DROP LANGUAGE plperl;",
    ] {
        assert!(matches!(v(refused), Verdict::Refuse { .. }), "{refused}: {:?}", v(refused));
    }
}

/// A REVOKE from PUBLIC names no role and only narrows what everyone may do with an object the
/// file makes (a SECURITY DEFINER function closed to PUBLIC stays closed): it runs with owners
/// kept or not. A REVOKE that names a role, every GRANT, and a REVOKE from PUBLIC on a schema
/// follow Keep owners.
#[test]
fn a_revoke_from_public_runs_without_keep_owners() {
    for sql in ["REVOKE ALL ON FUNCTION public.f(integer, text) FROM PUBLIC;", "REVOKE USAGE ON TYPE public.mood FROM PUBLIC CASCADE;"] {
        assert_eq!(verdict(sql, &keep()), Verdict::Pass, "{sql}");
        assert_eq!(verdict(sql, &no_owners()), Verdict::Pass, "{sql}");
    }
    for sql in [
        "REVOKE ALL ON FUNCTION public.f(integer) FROM app;",
        "REVOKE ALL ON FUNCTION public.f(integer) FROM PUBLIC, app;",
        "GRANT ALL ON FUNCTION public.f(integer) TO PUBLIC;",
        "REVOKE ALL ON SCHEMA public FROM PUBLIC;",
    ] {
        assert_eq!(verdict(sql, &keep()), Verdict::Pass, "{sql}");
        assert_eq!(verdict(sql, &no_owners()), Verdict::Drop { why: OWNERS_OFF }, "{sql}");
    }
    // Its object is checked as any statement's: another schema's is refused.
    assert!(matches!(verdict("REVOKE ALL ON FUNCTION pg_catalog.f() FROM PUBLIC;", &no_owners()), Verdict::Refuse { .. }));
}

/// pg_dump writes what PUBLIC may do with a schema that gives PUBLIC rights by default
/// (`public`) as a pair, a REVOKE from PUBLIC of the default and a GRANT to PUBLIC of what the
/// schema has: with Keep owners both halves run, without it both are left out, so the target's
/// own rights stay. A REVOKE from PUBLIC alone on a routine runs either way, also in a replace
/// of a routine the file makes again.
#[test]
fn rights_of_public_on_a_schema_run_as_a_pair_or_not_at_all() {
    let pairs = [
        ["REVOKE USAGE ON SCHEMA public FROM PUBLIC;", "GRANT ALL ON SCHEMA public TO PUBLIC;"],
        ["REVOKE ALL ON SCHEMA public FROM PUBLIC;", "GRANT USAGE ON SCHEMA public TO PUBLIC;"],
    ];
    for sql in pairs.iter().flatten() {
        assert_eq!(verdict(sql, &keep()), Verdict::Pass, "{sql}");
        assert_eq!(verdict(sql, &no_owners()), Verdict::Drop { why: OWNERS_OFF }, "{sql}");
    }
    let closed = "REVOKE ALL ON FUNCTION sc.f(integer) FROM PUBLIC;";
    for t in [keep(), no_owners()] {
        assert_eq!(verdict(closed, &t), Verdict::Pass, "Keep owners {}", t.keep_owners);
    }
    let made = made_by(&["CREATE FUNCTION sc.f(integer) RETURNS integer LANGUAGE sql AS 'SELECT 1';"]);
    let schemas = vec!["sc".to_owned()];
    let t = Target { keep_owners: false, file_has_drops: true, schemas: &schemas, settings: None, rows: None };
    assert_eq!(replace_statement(&st(closed), &t, &made), Verdict::Pass);
}

/// A replace keeps every schema the database has, and so the rights on it: the file's GRANT and
/// REVOKE on such a schema are left out, both halves of PUBLIC's pair and a role's alike, with
/// owners kept or not; also on a schema in which the file makes nothing, and, before the
/// database's schemas are read, on one the file does not make. A schema the file makes, which
/// the database lacks, gets the file's rights as any object the file makes.
#[test]
fn rights_on_a_schema_a_replace_keeps_are_left_out() {
    let made = made_by(&["CREATE TABLE public.t (a integer);", "CREATE SCHEMA sc;", "CREATE TABLE sc.p (a integer);"]);
    let schemas = vec!["public".to_owned(), "sc".to_owned(), "keep".to_owned()];
    for keep_owners in [false, true] {
        let t = Target { keep_owners, file_has_drops: true, schemas: &schemas, settings: None, rows: None };
        for sql in [
            "REVOKE USAGE ON SCHEMA public FROM PUBLIC;",
            "GRANT ALL ON SCHEMA public TO PUBLIC;",
            "REVOKE ALL ON SCHEMA sc FROM PUBLIC;",
            "GRANT USAGE ON SCHEMA sc TO app;",
            "GRANT USAGE ON SCHEMA keep TO PUBLIC;",
        ] {
            let v = replace_statement(&st(sql), &t, &made);
            assert!(matches!(v, Verdict::Drop { .. }), "{sql}: Keep owners {keep_owners}: {v:?}");
        }
        let owners = if keep_owners { Verdict::Pass } else { Verdict::Drop { why: OWNERS_OFF } };
        assert_eq!(replace_statement(&st("GRANT SELECT ON TABLE public.t TO app;"), &t, &made), owners);
        if keep_owners {
            assert!(matches!(replace_statement(&st("GRANT USAGE ON SCHEMA pg_catalog TO PUBLIC;"), &t, &made), Verdict::Refuse { .. }));
        }
        let lacking = vec!["public".to_owned()];
        let new = Target { schemas: &lacking, ..t };
        assert_eq!(replace_statement(&st("GRANT USAGE ON SCHEMA sc TO app;"), &new, &made), owners);
    }
    let unread = Target { keep_owners: false, file_has_drops: true, schemas: &[], settings: None, rows: None };
    let v = replace_statement(&st("REVOKE USAGE ON SCHEMA public FROM PUBLIC;"), &unread, &made);
    assert!(matches!(v, Verdict::Drop { .. }), "{v:?}");
}

/// A statement of more tokens than the cap keeps none of them, and is refused.
#[test]
fn a_statement_of_more_tokens_than_dbee_checks_keeps_none() {
    // SELECT, space, 1, comma, space, 2.
    assert_eq!(Toks::at_most("SELECT 1, 2", 6).t.len(), 4);
    let over = Toks::at_most("SELECT 1, 2", 5);
    assert!(over.over && over.t.is_empty() && over.depths.is_empty());
    assert!(matches!(too_many_tokens(), Verdict::Refuse { why } if why.starts_with("the statement has more than 17825792 words")));
}

/// A replace keeps the extension the database has, as it keeps a schema: the file's drop of an
/// extension it makes is left out (its `CREATE EXTENSION IF NOT EXISTS` then leaves it as it is);
/// the drop of one it does not make is refused.
#[test]
fn a_replace_leaves_out_the_drop_of_an_extension() {
    let made = made_by(&["CREATE EXTENSION IF NOT EXISTS hstore WITH SCHEMA sc;", "CREATE TABLE sc.p (id integer);"]);
    let schemas = vec!["sc".to_owned()];
    let t = Target { keep_owners: false, file_has_drops: true, schemas: &schemas, settings: None, rows: None };
    for kept in ["DROP EXTENSION IF EXISTS hstore;", "DROP EXTENSION hstore;"] {
        let v = replace_statement(&st(kept), &t, &made);
        assert!(matches!(v, Verdict::Drop { .. }), "{kept}: {v:?}");
    }
    assert!(matches!(replace_statement(&st("DROP EXTENSION IF EXISTS citext;"), &t, &made), Verdict::Refuse { .. }));
    assert!(matches!(replace_statement(&st("DROP EXTENSION IF EXISTS hstore, citext;"), &t, &made), Verdict::Refuse { .. }));
}

/// A routine's array arguments are read as the catalog writes them (`integer[]`), a VARIADIC one
/// too, and a type without its modifier, which the server ignores in a signature, so that the routine's own DROP passes and a refusal names its types as the server does.
#[test]
fn a_routine_s_array_arguments_read_as_the_catalog_writes_them() {
    let made = made_by(&[
        "CREATE FUNCTION sc.arr(integer[], timestamp with time zone, character varying) RETURNS integer LANGUAGE sql AS 'SELECT 1';",
        "CREATE FUNCTION sc.vf(a integer, b integer DEFAULT 3, VARIADIC c integer[] DEFAULT '{}'::integer[]) RETURNS integer LANGUAGE sql AS 'SELECT a';",
        "CREATE FUNCTION sc.n(x numeric(10,2), y timestamp(3) with time zone, z integer[][]) RETURNS integer LANGUAGE sql AS 'SELECT 1';",
    ]);
    let args: Vec<Option<&str>> = made.iter().map(|m| m.args.as_deref()).collect();
    assert_eq!(
        args,
        [
            Some("integer[], timestamp with time zone, character varying"),
            Some("integer, integer, integer[]"),
            Some("numeric, timestamp with time zone, integer[]"),
        ],
        "{made:?}"
    );
    let schemas = vec!["sc".to_owned()];
    let t = Target { keep_owners: false, file_has_drops: true, schemas: &schemas, settings: None, rows: None };
    let v = |sql: &str| replace_statement(&st(sql), &t, &made);
    for pass in [
        "DROP FUNCTION IF EXISTS sc.arr(integer[], timestamp with time zone, character varying);",
        "DROP FUNCTION sc.vf(a integer, b integer, VARIADIC c integer[]);",
    ] {
        assert!(!matches!(v(pass), Verdict::Refuse { .. }), "{pass}: {:?}", v(pass));
    }
    match v("DROP FUNCTION sc.arr(text[]);") {
        Verdict::Refuse { why } => assert!(why.starts_with("the routine sc.arr(text[]),"), "{why}"),
        other => panic!("not refused: {other:?}"),
    }
}

/// The drop dbee writes for what a statement of a dump without `--clean` makes is exact: the
/// object's kind, its quoted schema and name, a routine's argument types, a trigger, rule or
/// policy on its table, a constraint the file adds and a default it sets, each `IF EXISTS`;
/// nothing for what makes nothing to drop; the kind's words for an object whose drop is not
/// written.
#[test]
fn the_drop_of_what_a_dump_without_clean_makes() {
    let d = |sql: &str| drop_of(&st(sql));
    let some = |sql: &str| Ok(Some(sql.to_owned()));
    assert_eq!(d("CREATE TABLE sc.\"T\" (id integer);"), some("DROP TABLE IF EXISTS \"sc\".\"T\";"));
    assert_eq!(d("CREATE UNLOGGED TABLE Sc.t (id integer);"), some("DROP TABLE IF EXISTS \"sc\".\"t\";"));
    assert_eq!(d("CREATE MATERIALIZED VIEW sc.mv AS SELECT 1 WITH NO DATA;"), some("DROP MATERIALIZED VIEW IF EXISTS \"sc\".\"mv\";"));
    assert_eq!(d("CREATE OR REPLACE VIEW sc.v AS SELECT 1;"), some("DROP VIEW IF EXISTS \"sc\".\"v\";"));
    assert_eq!(d("CREATE UNIQUE INDEX i ON sc.t USING btree (id);"), some("DROP INDEX IF EXISTS \"sc\".\"i\";"));
    assert_eq!(d("CREATE SEQUENCE sc.s START WITH 1;"), some("DROP SEQUENCE IF EXISTS \"sc\".\"s\";"));
    assert_eq!(d("CREATE TYPE sc.mood AS ENUM ('a');"), some("DROP TYPE IF EXISTS \"sc\".\"mood\";"));
    assert_eq!(d("CREATE DOMAIN sc.pos AS integer;"), some("DROP DOMAIN IF EXISTS \"sc\".\"pos\";"));
    assert_eq!(d("CREATE STATISTICS sc.st ON id, name FROM sc.t;"), some("DROP STATISTICS IF EXISTS \"sc\".\"st\";"));
    assert_eq!(d("CREATE SCHEMA sc;"), some("DROP SCHEMA IF EXISTS \"sc\";"));
    assert_eq!(d("CREATE EXTENSION IF NOT EXISTS hstore WITH SCHEMA sc;"), some("DROP EXTENSION IF EXISTS \"hstore\";"));
    assert_eq!(
        d("CREATE FUNCTION sc.f(x integer[], VARIADIC y text[] DEFAULT '{}') RETURNS integer LANGUAGE sql AS 'SELECT 1';"),
        some("DROP FUNCTION IF EXISTS \"sc\".\"f\"(integer[], text[]);")
    );
    assert_eq!(d("CREATE PROCEDURE sc.p(IN a integer) LANGUAGE sql AS 'SELECT 1';"), some("DROP PROCEDURE IF EXISTS \"sc\".\"p\"(integer);"));
    assert_eq!(d("CREATE AGGREGATE sc.ag(integer) (SFUNC = int4pl, STYPE = integer);"), some("DROP AGGREGATE IF EXISTS \"sc\".\"ag\"(integer);"));
    assert_eq!(
        d("CREATE TRIGGER tg BEFORE INSERT ON sc.t FOR EACH ROW EXECUTE FUNCTION sc.f();"),
        some("DROP TRIGGER IF EXISTS \"tg\" ON \"sc\".\"t\";")
    );
    assert_eq!(d("CREATE POLICY own ON sc.t USING (true);"), some("DROP POLICY IF EXISTS \"own\" ON \"sc\".\"t\";"));
    assert_eq!(d("CREATE RULE r AS ON UPDATE TO sc.t DO ALSO NOTIFY x;"), some("DROP RULE IF EXISTS \"r\" ON \"sc\".\"t\";"));
    assert_eq!(
        d("ALTER TABLE ONLY sc.t ADD CONSTRAINT t_pkey PRIMARY KEY (id);"),
        some("ALTER TABLE IF EXISTS ONLY \"sc\".\"t\" DROP CONSTRAINT IF EXISTS \"t_pkey\";")
    );
    assert_eq!(
        d("ALTER TABLE sc.t ADD CONSTRAINT c CHECK (id > 0) NOT VALID;"),
        some("ALTER TABLE IF EXISTS \"sc\".\"t\" DROP CONSTRAINT IF EXISTS \"c\";")
    );
    assert_eq!(
        d("ALTER TABLE ONLY sc.t ALTER COLUMN id SET DEFAULT nextval('sc.s'::regclass);"),
        some("ALTER TABLE IF EXISTS ONLY \"sc\".\"t\" ALTER COLUMN \"id\" DROP DEFAULT;")
    );
    for none in [
        "ALTER SEQUENCE sc.s OWNED BY sc.t.id;",
        "ALTER TABLE sc.t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME sc.t_id_seq START WITH 1);",
        "ALTER TABLE ONLY sc.p ATTACH PARTITION sc.p1 FOR VALUES IN (1);",
        "ALTER INDEX sc.p_pkey ATTACH PARTITION sc.p1_pkey;",
        "ALTER TABLE sc.t OWNER TO x;",
        "COMMENT ON TABLE sc.t IS 'x';",
        "SELECT pg_catalog.setval('sc.s', 1, true);",
        "GRANT SELECT ON TABLE sc.t TO PUBLIC;",
    ] {
        assert_eq!(d(none), Ok(None), "{none}");
    }
    // A quoted type name with a percent sign is a type of that name, not a type read from a table.
    let quoted = d("CREATE FUNCTION sc.f(x a.\"p%c\") RETURNS integer LANGUAGE sql AS 'SELECT 1';");
    assert!(quoted.as_ref().is_ok_and(|q| q.as_deref().is_some_and(|q| q.starts_with("DROP FUNCTION IF EXISTS") && q.contains("p%c"))), "{quoted:?}");
    for (sql, kind) in [
        ("CREATE OPERATOR sc.=== (LEFTARG = integer, RIGHTARG = integer, FUNCTION = int4eq);", "operator"),
        ("CREATE CAST (text AS sc.d) WITH FUNCTION sc.cf(text);", "cast"),
        ("CREATE EVENT TRIGGER e ON ddl_command_start EXECUTE FUNCTION sc.f();", "event trigger"),
        ("CREATE OPERATOR FAMILY sc.fam USING btree;", "operator family"),
        ("CREATE FOREIGN TABLE sc.ft (x integer) SERVER s;", "foreign table"),
        ("CREATE AGGREGATE sc.pct(double precision ORDER BY double precision) (SFUNC = f, STYPE = internal);", "ordered-set aggregate"),
        (
            "CREATE AGGREGATE sc.osa(ORDER BY integer) (SFUNC = array_append, STYPE = integer[], FINALFUNC = sc.osf, FINALFUNC_EXTRA);",
            "ordered-set aggregate",
        ),
    ] {
        assert_eq!(d(sql), Err(kind.to_owned()), "{sql}");
    }
}

/// The part of a table a `--clean` dump drops on its own is read as pg_dump writes it, with and
/// without `--if-exists`, quoted names folded as the server folds them; any other form is not
/// one.
#[test]
fn a_part_a_clean_dump_drops_on_its_own() {
    let p = |schema: &str, table: &str, name: &str| Some(Part { schema: schema.into(), table: table.into(), name: name.into() });
    assert_eq!(dropped_part(&st("ALTER TABLE ONLY sc.pt1 DROP CONSTRAINT pt1_pkey;")), p("sc", "pt1", "pt1_pkey"));
    assert_eq!(dropped_part(&st("ALTER TABLE IF EXISTS ONLY \"S c\".\"P\" DROP CONSTRAINT IF EXISTS \"K\";")), p("S c", "P", "K"));
    assert_eq!(dropped_part(&st("ALTER TABLE sc.pt1 DROP CONSTRAINT pt1_pkey;")), p("sc", "pt1", "pt1_pkey"));
    assert_eq!(dropped_part(&st("DROP INDEX sc.pt1_k_v_idx;")), p("sc", "", "pt1_k_v_idx"));
    assert_eq!(dropped_part(&st("DROP INDEX IF EXISTS Sc.I;")), p("sc", "", "i"));
    for none in [
        "DROP INDEX i;",
        "DROP INDEX sc.i, sc.j;",
        "DROP INDEX sc.i CASCADE;",
        "DROP INDEX CONCURRENTLY sc.i;",
        "ALTER TABLE ONLY sc.p DROP CONSTRAINT k CASCADE;",
        "ALTER TABLE ONLY sc.p DROP CONSTRAINT k, DROP CONSTRAINT j;",
        "ALTER TABLE ONLY p DROP CONSTRAINT k;",
        "ALTER TABLE ONLY a.sc.p DROP CONSTRAINT k;",
        "ALTER TABLE ONLY sc.p ADD CONSTRAINT k PRIMARY KEY (id);",
        "ALTER TABLE ONLY sc.p DROP COLUMN k;",
        "DROP TABLE sc.p;",
    ] {
        assert_eq!(dropped_part(&st(none)), None, "{none}");
    }
}

/// A key pg_dump adds to a table makes an index of the constraint's name in the table's schema
/// (`ALTER INDEX <parent key> ATTACH PARTITION <partition key>` names it); a foreign key or a
/// check makes none.
#[test]
fn a_key_makes_an_index_of_its_name() {
    let index = |schema: &str, name: &str, on: &str| {
        Some(Made { class: "relation".into(), schema: schema.into(), name: name.into(), args: None, on: Some(on.into()) })
    };
    assert_eq!(makes(&st("ALTER TABLE ONLY sc.pt ADD CONSTRAINT pt_pkey PRIMARY KEY (k);")), index("sc", "pt_pkey", "pt"));
    assert_eq!(makes(&st("ALTER TABLE ONLY sc2.pt3 ADD CONSTRAINT \"Pt3 Key\" UNIQUE (k, v);")), index("sc2", "Pt3 Key", "pt3"));
    assert_eq!(makes(&st("ALTER TABLE sc.r ADD CONSTRAINT r_ex EXCLUDE USING gist (p WITH &&);")), index("sc", "r_ex", "r"));
    assert_eq!(makes(&st("CREATE UNIQUE INDEX pidx ON sc.\"P q\" USING btree (name);")), index("sc", "pidx", "P q"));
    assert_eq!(makes(&st("CREATE INDEX pp_k ON ONLY sc.pp USING btree (k);")), index("sc", "pp_k", "pp"));
    for none in [
        "ALTER TABLE ONLY sc.c ADD CONSTRAINT c_p FOREIGN KEY (p) REFERENCES sc.p(id);",
        "ALTER TABLE sc.c ADD CONSTRAINT c_chk CHECK (p > 0) NOT VALID;",
        "ALTER TABLE ONLY sc.p ALTER COLUMN id SET DEFAULT 1;",
        "ALTER TABLE ONLY p ADD CONSTRAINT p_pkey PRIMARY KEY (id);",
    ] {
        assert_eq!(makes(&st(none)), None, "{none}");
    }
}

/// The parts of a table a dump makes after the table: each with its table and name; a comment set
/// to NULL, a name without its schema and any other statement make none.
#[test]
fn what_a_dump_makes_on_a_table() {
    let part = |sql: &str| on_table(&st(sql)).map(|p| (p.kind, p.schema, p.table, p.name));
    let of = |kind: &'static str, table: &str, name: &str| Some((kind, "sc".to_owned(), table.to_owned(), name.to_owned()));
    assert_eq!(part("CREATE TRIGGER kt BEFORE UPDATE ON sc.p FOR EACH ROW EXECUTE FUNCTION keep.tf();"), of("trigger", "p", "kt"));
    assert_eq!(part("CREATE CONSTRAINT TRIGGER \"Ct\" AFTER INSERT ON sc.\"P q\" FOR EACH ROW EXECUTE FUNCTION sc.f();"), of("trigger", "P q", "Ct"));
    assert_eq!(part("CREATE RULE kr AS ON UPDATE TO sc.c DO ALSO NOTIFY m4;"), of("rule", "c", "kr"));
    assert_eq!(part("CREATE POLICY kp ON sc.p USING ((id > 0));"), of("policy", "p", "kp"));
    assert_eq!(part("COMMENT ON TABLE sc.p IS 'it''s p';"), of("comment", "p", ""));
    assert_eq!(part("COMMENT ON COLUMN sc.p.name IS 'the name';"), of("column comment", "p", "name"));
    assert_eq!(part("ALTER TABLE sc.p ENABLE ROW LEVEL SECURITY;"), of("row security", "p", ""));
    assert_eq!(part("ALTER TABLE ONLY sc.p FORCE ROW LEVEL SECURITY;"), of("forced row security", "p", ""));
    assert_eq!(part("ALTER TABLE ONLY sc.c REPLICA IDENTITY FULL;"), of("replica identity", "c", ""));
    for none in [
        "COMMENT ON TABLE sc.p IS NULL;",
        "COMMENT ON VIEW sc.v IS 'x';",
        "CREATE TRIGGER kt BEFORE UPDATE ON p FOR EACH ROW EXECUTE FUNCTION f();",
        "ALTER TABLE ONLY sc.p ADD CONSTRAINT p_pkey PRIMARY KEY (id);",
        "CREATE TABLE sc.p (id integer);",
    ] {
        assert_eq!(part(none), None, "{none}");
    }
}

/// A routine whose argument's type is read from a table (`%TYPE`, `%ROWTYPE`) has no drop dbee
/// writes: the server would resolve that type when the drop runs, before the file makes the table.
#[test]
fn no_drop_is_written_for_an_argument_typed_from_a_table() {
    for sql in [
        "CREATE OR REPLACE FUNCTION a.g(x a.t.c%TYPE) RETURNS integer LANGUAGE sql AS 'SELECT 3';",
        "CREATE FUNCTION a.g(x a.t%ROWTYPE, y integer) RETURNS integer LANGUAGE sql AS 'SELECT 3';",
        "CREATE PROCEDURE a.p(IN x a.t.c % type) LANGUAGE sql AS 'SELECT 3';",
    ] {
        let d = drop_of(&st(sql));
        assert!(d.as_ref().is_err_and(|kind| kind.contains("a.g") || kind.contains("a.p")), "{sql}: {d:?}");
    }
    assert_eq!(
        drop_of(&st("CREATE FUNCTION a.g(x integer) RETURNS integer LANGUAGE sql AS 'SELECT 3';")).ok().flatten().as_deref(),
        Some("DROP FUNCTION IF EXISTS \"a\".\"g\"(integer);")
    );
}
