# Importing and exporting

> **Last reviewed:** 2026-12-06 · **Last updated:** 2026-12-08 · **Change:** major (new document; second pass: encodings, MySQL and MariaDB dump import, replacing rows or a whole dump in PostgreSQL, replacing from a SQLite dump, picking tables from an archive)

dbee exports a table, the rows a table tab shows, several tables or a query result to CSV, JSON, JSON Lines or SQL. It exports a whole database as a dump file, and imports a dump into a new database. On PostgreSQL it can also replace rows or objects of the open database from a file, and on SQLite the objects of the open database from a dump. It imports a CSV, JSON or JSON Lines file into a table, or as a new table. Every step below is also a command: [`control-protocol.md`](control-protocol.md) has the shapes, [`agents.md`](agents.md) an example.

What each needs on your machine:

| Task | Needs |
|---|---|
| Export of tables and query results; import of CSV, JSON and JSON Lines files | nothing |
| Export of a PostgreSQL, MySQL or MariaDB database | that engine's own dump tool (see [Installing the database tools](#installing-the-database-tools)) |
| Export of a SQLite database | nothing: dbee writes the dump itself |
| Import of a dump into a new PostgreSQL database, SQLite file, or MySQL or MariaDB database | nothing, except `pg_restore` for a PostgreSQL archive |
| Replacing rows or objects of the open PostgreSQL database from a file | nothing, except `pg_restore` for an archive |
| Replacing the objects of the open SQLite database from a dump | nothing |

Only one export or import runs on a connection at a time. An import needs a connection that may write; every export works on a read-only one.

## Installing the database tools

dbee runs `pg_dump` (PostgreSQL), `mysqldump` (MySQL) or `mariadb-dump` (MariaDB) for a database export, and `pg_restore` to read a PostgreSQL archive at import. dbee never installs them. When none fits, the Export Database dialog says what is needed and shows an install command with COPY.

1. Open **File ▸ Export Database…**. If the dialog shows an install command, copy it and run it in a terminal.
2. Press LOOK AGAIN.

Which tool fits:

| Server | Tool | Version |
|---|---|---|
| PostgreSQL | `pg_dump` | the server's own major, else the lowest newer major found (of that major, its newest) |
| MySQL | `mysqldump` | at least the server's major and minor, and 8.0.37 or newer in the 8.0 series, or 8.4 or newer |
| MariaDB | `mariadb-dump` | at least the server's major and minor, and 10.5.25, 10.6.18, 10.11.8, 11.0.6, 11.1.5, 11.2.4, 11.4.2 or any 11.5 or newer |

- A PostgreSQL export as plain SQL needs `pg_dump` 13.22, 14.19, 15.14, 16.10, 17.6 or any 18. An archive takes any `pg_dump` that fits the server.
- A file from `pg_dump` 17 or newer needs `pg_restore` or `psql` 17 or newer to read. The dialog says so.
- Older MySQL and MariaDB tools are listed and not run: the plain SQL they write can carry client commands from a hostile server.

dbee looks in this order: the folder you chose with CHOOSE TOOL…, the folders in `DBEE_TOOLS_PATH`, `PATH`, then the system's usual folders (on Linux `/usr/lib/postgresql/*/bin`, `/usr/pgsql-*/bin`, `/usr/libexec/postgresql*`, `/usr/local/mysql/bin`, `/usr/bin`). It looks only in absolute folders, tries at most 32 programs and runs each only with `--version`.

A tool the dialog lists but does not run is one of:

- too old for what the export needs;
- not trusted: its file, or a folder holding it, is writable by every user on the machine (group write is not checked). For MySQL and MariaDB the same holds for the tool's plugin folder. The dialog names the path;
- not answering: it did not print its version in 5 seconds. LOOK AGAIN asks it again.

To use a tool dbee does not find, press CHOOSE TOOL… and pick the folder it is in. SEARCH AGAIN forgets the choice.

The commands dbee shows, by system:

| System | PostgreSQL | MySQL | MariaDB |
|---|---|---|---|
| Ubuntu 26.04 and 24.04, Debian 13 and 12 | `sudo apt install postgresql-client`, or `postgresql-client-<major>` from the PostgreSQL Apt Repository when the distribution's is too old | `sudo apt install mysql-client` (Ubuntu), or `mysql-community-client` from the MySQL APT Repository | `sudo apt install mariadb-client`, or from the MariaDB Package Repository when too old |
| macOS | `brew install postgresql@<major>` | a sentence naming what to install | a sentence naming what to install |
| FreeBSD | `su root -c 'pkg install postgresql<major>-client'` | `su root -c 'pkg install mysql<series>-client'` | `su root -c 'pkg install mariadb<series>-client'` |
| Windows, other systems | a sentence naming what to install (on Windows, where dbee looks: `%ProgramFiles%`) | the same | the same |

- On Debian and Ubuntu the MySQL and MariaDB client packages conflict: one or the other is installed. When the other is there, the dialog says the new package replaces it. To have both, unpack MySQL's tarball in `/usr/local/mysql` and keep MariaDB's package.
- A vendor repository's package is installable only after you have set the repository up. For MySQL and MariaDB the repository serves one series, chosen at setup: the dialog says when you must set it up for a newer one.
- The Flatpak build cannot run the tools. Exporting a PostgreSQL, MySQL or MariaDB database, and importing a PostgreSQL archive, need the `.deb`, `.rpm` or AppImage build. A plain SQL dump imports in every build, and SQLite works in every build.

## Exporting a table

One table, from the tree or from a table tab.

1. Open the table's tab, or right-click the table in the tree.
2. Choose **File ▸ Export Table…**, the table bar's EXPORT, or **Export…** in the tree's menu.
3. Choose FORMAT and press EXPORT.

From a table tab the file holds the rows the tab shows: its filters and its sort, every row (not only the page). From the tree it holds every row in the table's key order. Columns the engine keeps hidden (a SQLite hidden column) are left out either way. The dialog's first line says which.

When the file is there already, the dialog says **Replaces the file there.** and EXPORT replaces it.

### Several tables

1. Right-click a schema in the tree and choose **Export tables…**.
2. Tick the tables, choose FORMAT, press EXPORT.

Each table is a file named `<schema>.<table>.<extension>` in a folder. By default the folder is new: `<schema>-YYYY-MM-DD-HHMM`. A character a file name cannot hold is written as `%XX`. The files appear all together: until every table is written there is none.

### A query result

1. Run the query in a query tab.
2. Choose **Query ▸ Export Result…** or the result bar's EXPORT.

A result that fits in the grid is written from the rows on screen. A result cut at 10,000 rows (`FIRST 10,000 OF …`) is run again in full when the dialog says so: on a second connection, in a read-only transaction, only for a statement that reads (`SELECT`, `VALUES`, `TABLE`, `WITH … SELECT`; on MySQL and MariaDB also `SHOW`, `DESCRIBE`, `EXPLAIN`). The dialog lists what the second connection lacks, such as an open transaction's changes or a temporary table. When the statement may write or lock rows, or cannot be run again, the dialog says why and saves only the rows shown.

Good to know:

- A cancelled or failed export leaves no file. dbee writes a hidden file `.dbee-<pid>-<n>.dbee-part` beside the destination and renames it when it is whole; only a crash of dbee can leave one, and you can delete it.
- dbee replaces a file only when the dialog said **Replaces the file there.** and you pressed EXPORT (or the command has `force`). It never overwrites one that appeared while the export ran.
- CSV is UTF-8 without a byte order mark. The delimiter is comma, semicolon or tab; the header row can be off. NULL is an empty field, the empty string is `""`. A table with one column whose value is NULL gets an empty line, which many CSV readers skip.
- dbee writes CSV values as they are. A cell that starts with `=`, `+`, `-`, `@`, a tab or a carriage return is read as a formula when you open the file in a spreadsheet program.
- JSON is one array of objects, JSON Lines one object per line. NULL is `null`. A number column's value is a JSON number, written digit for digit. A boolean column's value is `true` or `false`. A JSON column's value is nested as JSON. Everything else, and any value that is not valid as its column's kind, is a string.
- A column name a result has twice is written as `name_2` in JSON, JSON Lines and SQL, with a warning. CSV keeps the header as it is.
- A table exported as SQL holds its rows only: `INSERT` statements, up to 100 rows and about 1 MiB each, with TABLE NAME as the table they write into. Computed columns are left out. It holds no `CREATE TABLE`. To export structure too, use Export Database with the tables picked.
- A SQL file starts with `-- dbee rows export (<engine>)` and ends with `-- dbee rows export complete`; a file without the last line was cut. A table's file from MySQL or MariaDB also sets `time_zone` to `+00:00`. A query result that was run again sets the tab's own time zone instead (PostgreSQL: its `DateStyle` and `IntervalStyle`); when the tab's zone is the server's `SYSTEM`, the file names none and a warning says to load it in that zone.
- Text in a MySQL or MariaDB column that is not valid UTF-8 is written with the replacement character, without a warning.
- A table's export reads it on a connection of its own, in a transaction that changes nothing, and memory does not grow with the table: at most 16 MiB of rows wait between the database and the file. One row is read whole, up to 256 MiB, and a larger row fails the export. One measurement, on a development build against a server on the same machine: 1,000,000 rows (21.8 MB of CSV) took 0.6 to 1.0 s, depending on the engine (the tests `million_rows_memory_sample`, `million_rows_memory_sample_pgnew` and the SQLite one beside them in `crates/engine/tests/export.rs`, run by hand).
- The dialog counts the tab's staged changes: they are not in the file.
- A query result exported as SQL from MySQL or MariaDB holds each `TIMESTAMP` as the server printed it, in the tab's time zone. In a zone with daylight saving, the two instants of the hour the clocks repeat print alike, and the file loads both as one of them. dbee does not repair this; it warns (`localTimeTwice`), naming the column, how many values fall in such an hour and the first, and says what to do: run the query on a session whose time zone is `'+00:00'` and export again. When the result is run again for the file, dbee cannot see the values: it warns for every `TIMESTAMP` column when the zone changes its offset in any year from 1970 to 2037. A table exported from the tree or a table tab is written in `'+00:00'` and keeps every instant.

## Exporting a database

1. Choose **File ▸ Export Database…**. On MySQL and MariaDB you can also right-click a database in the tree and choose **Export database…**.
2. On MySQL and MariaDB with no default database, choose the database first.
3. Choose WHAT (structure and data, structure, data), SCOPE (whole database or picked tables) and, on PostgreSQL, FORMAT.
4. Press EXPORT.

Which format to choose on PostgreSQL:

- **Archive** (`.dump`) is compressed and read by `pg_restore`, and by dbee's Import Database.
- **SQL** (`.sql`) is plain text. Owners and grants are left out, so it loads anywhere, unless you tick "Keep owners and grants".

Good to know:

- A MySQL or MariaDB export is plain SQL. It holds no `CREATE DATABASE` or `USE`, so it loads into any database. A whole database includes routines, events and triggers. If the account may not read some of them, the file leaves them out and a warning names the missing right; a right that reaches the account only through a role is not seen, so such an account gets the warnings too. InnoDB tables are read in one snapshot; tables of other storage engines are not.
- A SQLite export needs no tool and ends with the line `-- dbee SQLite dump complete`. It keeps the schema, the rows, rowids, AUTOINCREMENT counters, `sqlite_stat1` and virtual tables, and, for a whole database, `user_version` and `application_id`. It does not keep `sqlite_stat4`, the stored values of generated columns (SQLite computes them on load), the database's text encoding (the file is UTF-8) or the rows of a contentless FTS5 table (a warning names it). The `sqlite3` shell reads the file.
- A SQLite export of picked tables holds those tables with their rows, all their indexes and triggers, and their statistics, and the AUTOINCREMENT counters of the picked tables that have AUTOINCREMENT (each as it was), and no other table, no view, and neither `user_version` nor `application_id`. A picked virtual table brings its shadow tables (its `CREATE VIRTUAL TABLE` makes them when the file is loaded); a picked shadow table writes its virtual table.
- The password never goes on the tool's command line or into its environment. dbee gives it in a file only you can read, which it removes after the run. The tool does not read your `~/.pgpass`, `~/.my.cnf` or `PG*` variables.
- `mysqldump` and `mariadb-dump` always connect to a port dbee opens on `127.0.0.1` for that one connection (dbee's TLS bridge), and `pg_dump` does when it goes through SSH. On Linux dbee checks that the connection comes from the tool it started; elsewhere it cannot, and another local process could take it first.
- A MySQL 5.7 server that offers only TLS ciphers dbee does not support cannot be reached over TLS. With the connection's SSL mode `prefer`, dbee connects without TLS, and the export runs without it too. With `require`, `verify-ca` or `verify-full`, dbee cannot connect at all: it says the server offers only TLS ciphers dbee does not support. Set the mode to `prefer` or `disable`.
- A failed export says why in its notice and that no file was written. DETAILS shows the tool's command (with no password) and its output; COPY ALL copies both.
- Cancel ends the tool and leaves no file. If dbee itself is killed (`kill -9`), the tool can run on until it next writes, and keeps its server session and locks until then.

## Importing a file into a table

Reads a CSV file with a header row, a JSON array of objects, or JSON Lines. The file can be UTF-8 (with or without a byte order mark), UTF-16 (either byte order, with or without a mark), Windows-1252 or Windows-1257.

1. Open the table's tab and choose **File ▸ Import into Table…** or the table bar's IMPORT; or right-click the table in the tree and choose **Import…**. A tab `Import into <table>` opens; asking again for the same table brings the open one forward.
2. Type the file's path into FILE and press Enter, or press CHOOSE.
3. Check DELIMITER (CSV only), DECIMAL and DATES. If the file is not UTF-8, also choose its ENCODING (see [The file's encoding](#the-files-encoding)).
4. Where a table column found no file column by name, choose one in its FROM dropdown, or `default` to use the column's default. MATCH BY NAME goes back to matching by name.
5. If the table has a key, choose STOP, UPDATE or SKIP for a row whose key is in the table already. Nothing is chosen until you choose, and IMPORT stays off until then.
6. Press IMPORT.

The grid shows the first rows as the database will store them. Fix what the note line or the red band under the bar names: a column that needs a value, or a row and cell that cannot be stored.

### The file's encoding

dbee tells UTF-8 and UTF-16 by itself: from the byte order mark, or, in UTF-16 without one, from the pattern of zero bytes in the first 4,096 bytes. It never guesses Windows-1252 or Windows-1257, because nearly every byte sequence is valid in both.

1. If the page says the file isn't UTF-8, open ENCODING and choose the file's encoding.
2. Look at the first rows in the grid: they are read in the encoding you chose. If an accent is wrong, choose another.

A file that ends in the middle of a character, or inside a quoted CSV value, is called cut: the message says "it was cut" and names the line where that character or value starts, instead of asking for another encoding. Export the file again or copy it whole.

A character the chosen encoding does not define stops the read: the page names its line and the byte in that line, and nothing is imported. Windows-1252 leaves bytes 0x81, 0x8D, 0x8F, 0x90 and 0x9D undefined, Windows-1257 more. An unpaired UTF-16 surrogate and a character cut by the end of the file are refused the same way.

Good to know:

- If the file changed after its preview (it was replaced or saved again), nothing is imported: the band says "The file changed since it was previewed. Look at it again.", and the page reads the file again. When its header has the same column names in the same order, the columns you matched by hand keep their matching. Otherwise they are matched afresh, and the band says "The file changed since it was previewed: its columns were matched again. Check them, then import." Press IMPORT again to import the file as it is now.
- The import is all or nothing. A failed import says `Nothing was imported` and names the row and the column; a cancelled one leaves the table as it was. CANCEL does not work while the import commits.
- A NUL character in a value is refused on PostgreSQL and SQLite and named by row and column. MySQL stores it.
- A file that holds the same key twice: UPDATE keeps the last row, SKIP the first, STOP stops at the second and names it.
- `1.234,50` is read as `1234.50` with a decimal comma. `01.02.2026` is read as `2026-02-01` with day first. A date that does not exist is refused. dbee says when the date order is only a guess, because every day in the file is 12 or less.
- A CSV row with a different number of fields from the header is refused with its row and line. An empty line is skipped when the file has several columns.
- Limits: one value or row at most 256 MiB, at most 10,000 columns, JSON nested at most 128 levels.
- A view cannot be imported into. On PostgreSQL, if your account may not change a sequence, the import succeeds and a warning says the sequence was not moved past the imported values.
- When it is done the tab closes, the table opens, and a notice says how many rows were added, updated and skipped. Closing the tab while it imports asks once and stops the import with nothing imported.

## Importing a file as a new table

1. Right-click a schema in the tree and choose **Import as new table…**, or choose **File ▸ Import as New Table…**.
2. Type the file's path into FILE and press Enter, or press CHOOSE. Choose ENCODING if the file is not UTF-8, as above.
3. Check the table name, and for each file column INCLUDE, NAME and TYPE. The gold key marks the key column.
4. Fix any column the page marks, then press IMPORT.

dbee suggests the table's name from the file's name, the column names from the header or the JSON keys, and each type from the values:

| Engine | Types it suggests |
|---|---|
| PostgreSQL | bigint, numeric, boolean, date, timestamp (`timestamptz` when the values carry `Z` or an offset), jsonb, text |
| MySQL and MariaDB | BIGINT, DECIMAL(65,30), TINYINT(1), DATE, DATETIME(6), JSON, VARCHAR (as long as the longest value; the widest become TEXT until a row fits; when the file was not read to its end: a key column `VARCHAR(768)` and any other text column `TEXT`) |
| SQLite | INTEGER, NUMERIC, BOOLEAN, DATE, DATETIME, TEXT |

Good to know:

- A column named `id` whose values are all present and all different becomes the key. Otherwise dbee adds a key column `id` (`dbee_id` when the file has its own `id`): identity on PostgreSQL, AUTO_INCREMENT on MySQL and MariaDB, INTEGER PRIMARY KEY on SQLite. To have no key, untick that column.
- A column of numbers with leading zeros or a plus sign (a postal code, an account number) stays text.
- A header that repeats a name gives each column its own values; in the command, `newColumns[].index` says which is which.
- dbee reads only the first part of a big file (up to 64 MiB or 5 seconds) to suggest the types. A value further on that its type does not take fails the import, and the message says the type came from the first part of the file: give the column a type every value fits (text takes any) and import again. A JSON key that first appears after that part also fails the import, naming the record and the key: give the key a value or `null` in the file's first object. A missing value in the key column fails it without that sentence. A time with an offset first met past that part, or imported into an existing `timestamp` column, is stored without its offset, and no warning says so.
- A JSON string goes into a JSON column as a JSON string (`"123"` stays text); a JSON `null` is SQL NULL.
- Every row needs a value in the key column. A row without one stops the import and is named.
- Two names the database treats as one, or a key whose values repeat, are marked on the column, and IMPORT stays off until you fix it. A table name that is in the schema already is refused.
- A table name is at most 63 bytes on PostgreSQL and 64 characters on MySQL and MariaDB.
- A failed or cancelled import leaves no table. On MySQL and MariaDB dbee creates the table first and drops it again; if dbee is killed in between, the table stays, and so it does when dbee cannot drop it: the message then names the table and says to drop it by hand.
- Changing DELIMITER or ENCODING reads the file again and suggests the columns afresh: TYPEs, KEY, the columns left out and the added id go back to what dbee suggests, and NAMEs you typed stay only if the header still reads as the same column names. Set them after. A header with letters outside ASCII in Windows-1252 or Windows-1257 first shows ENCODING as "Choose", with no columns and IMPORT off, until you choose it.
- A file that changed after its preview is refused as for a table, and the columns are suggested afresh as after a new DELIMITER: TYPEs, KEY, the columns left out and the added id go back to what dbee suggests, and NAMEs you typed stay only if the file's header still has the same column names. Press IMPORT again to import the file as it is now.
- On MySQL and MariaDB a text column you tick as KEY keeps the type dbee suggested for it. That is TEXT when the file is larger than dbee reads to suggest the types, or when the row would otherwise be too wide, and the server refuses TEXT as a key (error 1170). It is `VARCHAR(n)` of the longest value otherwise, and over 768 characters the server refuses the key as too long (error 1071). Pick `VARCHAR(255)` in its TYPE list.

## Importing a dump into a new database

Reads a dump into a new PostgreSQL database, a new SQLite file, or a new MySQL or MariaDB database. The open database is not touched.

1. Choose **File ▸ Import Database…**.
2. Press CHOOSE and pick the file. dbee reads it and says what it is, who made it, when, from which database and whether it is complete. It reads gzip files (`.gz`) the same way, by content.
3. Under INTO choose NEW DATABASE, check NAME (SQLite: choose the NEW FILE to make), and press IMPORT.
4. When it is done on PostgreSQL or SQLite, press OPEN on the notice to switch to the new database. The new connection is not saved: SAVE CONNECTION keeps it beside the original. On MySQL and MariaDB the notice has no OPEN: the window reads the connection's tree again, and the new database is in it, unless the connection's settings name a database: then the tree lists only that one, and you open the connection without a database to see the others.

What is accepted:

- PostgreSQL: plain SQL from `pg_dump` (with or without gzip), and a custom-format archive. An archive needs a `pg_restore` that reads its format; it only converts the file and never connects to the server. Both need no `psql`: dbee runs the statements itself.
- SQLite: files from the `sqlite3` shell's `.dump` and from dbee's own SQLite export, plain or gzipped.
- MySQL and MariaDB: files from `mysqldump` and `mariadb-dump` (which is what dbee's own export runs), plain or gzipped, that end with the line `-- Dump completed`. No tool is needed: dbee runs the statements itself. A file made from one database (`--databases`) loads into the new one under your NAME; its `CREATE DATABASE` and `USE` lines are skipped.
- A file from a newer PostgreSQL is tried on an older server. Settings the older server does not know are left out, each named once as a warning.
- Only UTF-8 (PostgreSQL: with `standard_conforming_strings` on).
- PostgreSQL: without "Keep owners and grants", the owners, grants and session authorization in the file are skipped. Every GRANT on an object is left out (a grant of a role, or one on a database, tablespace, parameter, foreign data wrapper or server, or `ALL … IN SCHEMA`, refuses the file, ticked or not), and so is a statement that names PUBLIC together with a role. A `REVOKE … FROM PUBLIC` that names no other role still runs on anything but a schema (a function, procedure, type, domain or language; a table or sequence too; in a new database also on an object the file does not make, such as the language `plpgsql` of the new database), so what the file closes to everyone (a SECURITY DEFINER function, say) stays closed. On a schema it is left out like a grant, so the schema `public` of a new database keeps that database's own default rights. With "Keep owners and grants" ticked, into a new database, the file's owners, grants and revokes run as written; a role the server lacks fails the import, and the message names it.

What is refused, before anything changes:

- a file without the last line its tool writes (it was cut), or one that changes or is cut while it is read;
- a file from another engine;
- plain SQL whose maker dbee cannot tell, because it cannot check that it is complete. On MySQL, MariaDB and SQLite so is any file no known tool made (other SQL, a picture, an empty file): the dialog says "No known tool made this file, so dbee cannot tell whether it is complete." and, under it, to export the database again with `mysqldump`, `mariadb-dump` or dbee (on SQLite: dbee or the `sqlite3` shell's `.dump`), and IMPORT stays off;
- a file of rows only (a table exported as SQL, or `pg_dump --data-only`): it makes no tables, so it cannot go into a new database (to load it into tables that exist, see [Replacing rows from a file](#a-file-of-rows-postgresql));
- a file made with `--create` or by `pg_dumpall`: export the database on its own;
- any statement not on the list of what the tool writes: `DO`, `CALL`, changing roles or the database itself, `COPY` to or from a server file or program, `ALTER SYSTEM`, other `SET`s, transaction control other than a bare `BEGIN` and `COMMIT`, psql commands other than `\restrict`, functions written in C or `internal`, and on SQLite `ATTACH`, `VACUUM`, other `PRAGMA`s and shell dot-commands;
- on PostgreSQL, an object named with three parts, or in `pg_catalog`, `information_schema` or another `pg_` schema; a name without its schema;
- on SQLite, a new file name that has a `-journal`, `-wal` or `-shm` file beside it, or a file that already exists;
- on MySQL and MariaDB (when a statement is refused after the load began, the new database is dropped), a NAME that already exists as a database, that is empty or longer than 64 characters, ends in a space or holds `/`, `\` or `.`; a statement outside what the two tools write (`GRANT`, `KILL`, `LOAD`, `INTO OUTFILE`, `CREATE USER`, a second database, a `SET` of a global setting, and others); a table made with `DATA DIRECTORY`, `CONNECTION=`, or an engine outside the list of what the tools write (InnoDB, MyISAM, Memory, Aria, Archive, CSV, BLACKHOLE, MERGE, RocksDB, SEQUENCE); a session whose `sql_mode` or character set the checks cannot read as the server does, which the message names so that you can reset the account's or server's default.

Good to know:

- PostgreSQL and SQLite imports run in one transaction. After a failure or a cancel dbee drops the new database or removes the new file. If dbee is killed during the import, the new PostgreSQL database stays: drop it yourself. If dbee cannot drop it (it cannot reach the server, or the drop fails), the notice names the database and says what to do with it; it says "No database was left behind." only when none was. If the server's answer to the final commit is lost, the import may have committed whole: dbee keeps the new database, names it, and you look at it, then use it or drop it. A new PostgreSQL database is made from `template0`, so it takes nothing along from `template1`.
- MySQL and MariaDB commit each statement as it runs, so the new database is the safeguard: dbee makes it first, loads the file through a second connection, and drops it after a failure or a cancel (a cancel ends the load connection first, so no statement of the file runs after it). If dbee is killed, or cannot reach the server, the new database stays with part of the file in it, under the name you gave: drop it yourself (the notice names it, as on PostgreSQL). dbee does not look for it later.
- A new MySQL or MariaDB database's NAME can be up to 64 characters, letters with accents included.
- A MySQL or MariaDB file whose column defaults read a sequence of its own database gets the new database's sequence of that name, and a warning says how many.
- A routine, trigger or event that the file defines keeps its `DEFINER`, and a body may not change `sql_mode` or the character sets. A `DEFINER` naming another account than yours needs an account allowed to set it (SET_USER_ID or SUPER); otherwise the import stops at it and nothing is kept: import as such an account, or remove the `DEFINER=` clauses.
- When the file comes from another server version, a statement the server refuses stops the import and the notice names both versions.
- A SQLite dump whose rows reference nothing through their foreign keys imports into a new file as the file has them, and the notice warns (`foreignKeyDamagedInFile`) with how many rows and the first table pair.
- On failure, DETAILS shows the line number, the statement and the server's full error. COPY ALL copies all three.
- A statement over 256 MiB in a dump is refused.

### What a dump import does not do

- **Picking tables.** Tables can be picked when importing only from a PostgreSQL archive (see [Picking tables](#picking-tables-from-an-archive)). On MySQL, MariaDB and SQLite, and from a plain SQL file, a dump is imported whole: pick the tables when exporting (**File ▸ Export Database…** with the tables ticked).
- **Replacing a MySQL or MariaDB database.** A MySQL or MariaDB dump is imported into a new database. Replacing a live MySQL or MariaDB database is not available yet: the dialog says so and REPLACE stays off (see [Replacing the open database from a file](#replacing-the-open-database-from-a-file)).

### Picking tables from an archive

Only a PostgreSQL archive (the default **Archive** format of Export Database…) lets you pick tables, and only for a new database.

1. Choose **File ▸ Import Database…**, pick the archive, and under INTO choose NEW DATABASE.
2. In TABLES, untick the tables you do not want. Every table is ticked at first, and at least one must stay ticked.
3. Check NAME and press IMPORT.

Each picked table brings its rows, key and other constraints, indexes, triggers (and the functions they call), rules, policies, column defaults, comments, grants, the sequences its columns own, and its partitions at every level, and what they need that is not a table (schemas, types, functions, extensions). A foreign key comes only when the table it references is picked too. Views and other objects are left out. What a picked table would bring but that needs a table that is not picked (a foreign key, a policy, a rule) is left out, not refused: the notice at the end says what was left out, for example " 1 left out: policy public.orders by_customer (it needs the table public.customers, which is not picked).", with ", and N more" past the entries it lists, and the command's answer names it in `pickLeftOut`. A view or materialized view on a picked table is named there too, as left out because only the picked tables are imported. On SQLite, MySQL and MariaDB `tables` is refused before anything starts. As a command it is `database.import {path, into: "new", name, tables: [{schema, table}]}`.

dbee refuses before it makes anything, naming each, a table the archive does not hold, a view (only tables are picked), a partition picked without its partitioned table, and a table that needs another table that is not picked. Pick those too, or import the whole archive. At most 10,000 tables can be picked. `database.inspectFile {path, tables}` says the same before you import.

### Import only a dump you would trust as a program

dbee checks every statement against a list of what the dump tool writes. Each is sent to the server as one message that the server refuses to read as two commands. So a file cannot run a hidden second command, commit before dbee has seen its end, run client commands (`\!`, `.shell`, `source`), or attach other SQLite files.

dbee does not prevent this: a dump can define functions, views, triggers, defaults, checks, indexes on expressions, materialized views, extensions and casts, and their code runs with the importing account's rights when later statements use them: an insert into a table with a default or a trigger, `REFRESH MATERIALIZED VIEW`, building an index, validating a check over the imported rows. Imported by a superuser, such a file can read files on the server and create roles. On MySQL and MariaDB a procedure may build a statement from a string, which dbee cannot read; it runs only when someone calls it, with its definer's or the caller's rights. When the file is not your own, import as an account that owns only the target database.

## Replacing the open database from a file

REPLACE in **File ▸ Import Database…** replaces what a file holds in the open database and leaves everything else as it is. It works on PostgreSQL (a file of rows; a whole dump as plain SQL made with `pg_dump --clean`, or as an archive) and on SQLite (a dump). The commands are in [`control-protocol.md`](control-protocol.md#dumps).

**There is no undo.** A replace is one transaction: a failure or a cancel changes nothing, but once it commits the old rows and objects are gone, and dbee keeps no copy. Export what you want to keep first.

When the confirmation does not fit the dialog's view (in a small window, or when ROWS DELETED lists more than six tables), the line under the buttons says "Scroll through what is replaced first." until every part has been whole in view: the sentence, then for a file of rows ROWS DELETED down to its last row, and each line under it. When REPLACE is off for a refusal whose line is out of view, that line says which one and which way: "Other tables' foreign keys keep Replace off: scroll down.", "A rule keeps Replace off: scroll down.", "Objects outside the file keep Replace off: scroll down." or "Rows that reference nothing keep Replace off: scroll down." ("scroll up." when the line is above).

**On MySQL and MariaDB a live database cannot be replaced yet.** The dialog says "Replacing a database is not available on MySQL yet. Import into a new database instead." (MariaDB likewise), and REPLACE stays off. Import the dump into a new database.

1. Commit or roll back any open transaction on the connection, and apply or discard the changes staged in table tabs. dbee refuses to start otherwise and says which.
2. Choose **File ▸ Import Database…** and pick the file with CHOOSE.
3. Under INTO choose REPLACE. On PostgreSQL, for a file of rows, also choose SCHEMA: the schema the rows go into.
4. Read the confirmation. REPLACE can be pressed only after every part of it has been whole in view, and it goes off again when the file, INTO or SCHEMA change. In a small window, Page Down and Page Up step through the parts. In a very small window a part taller than the dialog's scrolling area (a long list of triggers or policies, or of one kind of what goes away) can never be whole in view, and then the window has to be made larger before REPLACE can be pressed. While a list or menu (SCHEMA's, INTO's) is open over the dialog, nothing counts as seen: rows you scrolled past under it must be scrolled through again with it closed.
5. Press REPLACE.

What the confirmation lists:

- for a file of rows: ROWS DELETED · N, every table whose rows go (a partitioned table's partitions included; the list shows six at a time, so scroll it to see the rest), then your triggers on them (they run for every row deleted and added) and your policies (they do not apply: row security is off for the import);
- for a whole dump, on PostgreSQL and SQLite: what is dropped and made again with its rows, what is made new, and the triggers, rules and policies the database has on the replaced tables (after the replace only what the file makes is there). On PostgreSQL it also lists the objects that lose their owner and grants, since each is made again as you, and everything else that goes away with the replaced tables and the file does not make again, each entry in the engine's own sentence, one part per kind in this order: constraints, triggers, rules, policies, comments, column comments, row security, forced row security, replica identity, then any other kind; past the engine's list of 100, a last line "…, and N more.". The lines of what is dropped, made new or loses its owner name at most six objects, then "and N more"; the triggers, rules and policies lines name up to 100.

When the database changed since the dialog read the file, REPLACE is refused with nothing changed, the dialog comes back and reads the file again (on PostgreSQL it also names what is new or gone, when dbee still holds the earlier reading): look at the new confirmation, then press REPLACE again. REPLACE is also off, with its reason on the screen, when dbee refuses what it would replace (a rule on a replaced table; objects outside the file that depend on what it replaces, named) or cannot read what it would replace (a data-only archive, a gzipped archive: "dbee could not read what this file would replace…").

On PostgreSQL "Keep owners and grants" is not offered for a replace: what the file makes is made again as you, without its owners and grants. A `REVOKE … FROM PUBLIC` on what it makes again still runs, so a function the file closes to everyone stays closed; every GRANT on an object is left out. A schema the database has is kept with its rights: the file's GRANT and REVOKE on it are left out, so what other roles may do with `public` is the same after the replace. A replace takes the whole archive: under REPLACE the TABLES list is fixed, every table ticked, and says so.

### A file of rows (PostgreSQL)

Replaces every row of the tables a file fills, in one schema. The tables, their keys, indexes and everything else stay. The file is a table exported as SQL (**File ▸ Export Table…**) or made by `pg_dump --data-only`, and must end with its tool's last line.

What happens:

- dbee first locks the tables, in `EXCLUSIVE` mode (other sessions can still read the old rows), or `ACCESS EXCLUSIVE` when foreign keys among them are set aside. While another session holds a lock the replace needs, the footer says `waiting for another session to release <schema.table>`, and it waits until that session's transaction ends (or the session does). CANCEL ends the wait with nothing changed.
- It deletes the rows of the tables the file fills (a plain table without its inheritance children), then runs the file. Any error or cancel rolls everything back.
- Your triggers on those tables run for every row deleted and every row added. Policies do not apply: row security is off for the import, so a policy that would hide rows from the delete fails the import instead of leaving those rows beside the file's.
- Foreign keys among the tables the file fills are dropped for the run and added again, checked, before COMMIT. So tables that reference each other in a circle are replaced together. This needs you to own those tables.
- A sequence value the file sets runs once every row is in, just before COMMIT, and needs you to own the sequence. dbee first restarts each such sequence inside the transaction, so a failure, a cancel or a lost connection leaves every sequence and every row as it was.
- While it runs, loads, counts and Apply on that connection's table tabs wait until it ends.

What dbee refuses, before anything changes:

- a table that another table's foreign key references, when the other table is not one the file fills: the delete would fail or cascade into it. The dialog names the keys (six, then "and N more") and what to do (export the referencing tables' rows into the same file and import them together, or drop those foreign keys first), and keeps REPLACE off. If you changed the database since, press Enter in FILE to read the file again;
- a rule on a table whose rows go (the dialog says: drop the rule, or import into a new database);
- a table the file names that is not in SCHEMA, is not a table, or has a name starting `pg_`; a schema of the server's own;
- a sequence the file sets that SCHEMA does not have;
- large objects in the file;
- a file exported from an empty table, which names no table to replace;
- more than 1,000 tables.

A trigger or rule that keeps a row the delete meant to remove fails the import after the delete, which rolls back, so the table is never left with old and new rows together. When dbee refuses before changing anything, the dialog comes back with the reason above the buttons, and you can pick another SCHEMA.

If the new rows leave a foreign key among the replaced tables pointing at nothing, the import fails naming the key and one value, and nothing changes.

When it is done, the notice says how many tables' rows were replaced in which schema, and how many rows were added. Afterwards dbee reloads the open table tabs of the connection; a tab with changes not applied, or showing STRUCTURE, keeps what it shows.

### A whole dump (PostgreSQL)

Replaces the objects a dump makes, with their rows. The dump is an archive (the default **Archive** format of Export Database…, read through `pg_restore`; see [Installing the database tools](#installing-the-database-tools)) or plain SQL, with or without drop statements (see below). Everything the file does not make stays: other tables, other schemas, and the schemas themselves (a replace never drops a schema: the file's `DROP SCHEMA` is left out, and its `CREATE SCHEMA` gets `IF NOT EXISTS`). **Owners and grants of the replaced objects are lost**: each is made again as your login, without them.

A UNIQUE, CHECK, EXCLUDE or FOREIGN KEY constraint that the database has on a replaced table and the file does not make again goes away with the table, and so does a trigger, rule, policy, comment, column comment, row security, forced row security or replica identity the file does not make again. The confirmation lists each (see above), and `database.inspectFile` lists them in `replaces.gone` with the statement that makes each again.

A plain SQL file without `DROP` statements (`pg_dump`'s default output, and dbee's own plain SQL export) replaces too: dbee writes the drop of exactly what the file makes and runs each through the same checks as the file's own statements. It refuses, with the reason on the screen, when it cannot write the exact drop of one of the file's objects (an operator, for one), or when that drop is refused. Then export the database again as an archive (the default), or with `pg_dump --clean`, or import the file into a new database.

A partitioned table with a primary key replaces: the file's drop of each partition's copy of its parent's key is left out, since the drop of the parent takes it along, and the result lists it in `replaced.leftOut`. A table the file makes that is, in the database, a partition or an inheriting child of a table the file does not make is refused by name (detach it first), and so is an index of the file's name on another table (rename or drop it).

An archive is read by running `pg_restore` twice, once to read what it makes and once inside the replace's transaction, held to those objects. A gzipped archive must be unzipped first, and an archive of rows only (`--data-only`) does not replace tables.

Refused before anything changes, each object named in the dialog and in `replaces.refused` (up to 100):

- anything outside the file that depends on an object the file replaces, because the file's `DROP` would fail on it: a view, a rule, a foreign key from another table, a column default, a trigger, a policy, a routine with an SQL-standard body, an event trigger that runs a replaced function;
- anything a `DROP` would take along without a word: a partition in another schema, a sequence owned by one of the replaced columns, an index or statistics object the file does not make, a publication that lists a replaced table by name, an extension that owns a replaced object, and an object of a kind dbee does not know. A publication `FOR ALL TABLES`, or `FOR TABLES IN SCHEMA`, is not a reason: the table is in it again afterwards.

To go on, drop what blocks, or include it in the dump.

Refused when dbee reaches the statement, as `dumpRefused`, and rolled back, so nothing changes: `DROP … CASCADE` in the file; a statement that names an object the file does not make, or a sequence value set on a sequence the file does not make; large objects in the file.

When another session holds a lock: dbee locks the tables the file replaces (`ACCESS EXCLUSIVE`) before the first `DROP`. While another session holds one, the footer says `waiting for another session to release <schema.table>`. It waits until that session's transaction ends (or the session does); CANCEL ends it with nothing changed. dbee tries each lock for 100 ms before it says so.

"The database changed since the file was inspected" means: what dbee reads again inside its transaction, after the locks, no longer matches what the dialog showed (a table, trigger, rule, policy, what exists, what refuses, who owns what). The replace is refused and nothing changes. The same holds when the file itself was touched or rewritten after the dialog read it, which dbee checks by its content and by which file it is (device, inode, size, modification and change times), once it holds the locks and again after the file's last statement, before it commits. Read the new confirmation and press REPLACE again.

A replace that fails on a statement the server refuses ends with the server's error and nothing changed. The file may make at most 100,000 objects. Afterwards dbee reads the database's structure again and reloads the open table tabs of the connection; a tab with staged edits, or showing STRUCTURE, is left as it is.

### A dump (SQLite)

Replaces the tables, views, indexes and triggers a SQLite dump makes (from the `sqlite3` shell's `.dump` or dbee's own SQLite export, plain or gzipped), with their rows. Everything else in the database stays, with its rows and its AUTOINCREMENT counters, exactly as they were.

The replace is one `BEGIN IMMEDIATE` transaction on a connection of its own: a failure, a cancel, a killed dbee or a lost machine leaves the database as it was, since SQLite rolls an unfinished transaction back when the file is next opened. Other connections of dbee to the file read the old database until the commit. An open transaction of dbee's own on the file, or changes staged in a table tab, refuse the replace at once. Another program's write lock makes it wait, then fail with nothing changed.

Refused before anything changes, each named:

- an index or trigger of the database on a replaced table or view that the file does not make again, and one of the same name that the file makes on another table: the file replaces an object only together with the table it is on;
- an object of the file's name but another kind (a view where the database has a table, and so on);
- a file that fills a table it does not make, or makes an index or trigger on one (`dumpRefused`), and a file whose trigger on one of its own tables comes before that table's rows (the `sqlite3` shell and dbee write triggers after the rows). A name written `main.x` is read as `x`; another schema is refused.

The replace fails, with nothing changed, if it would:

- leave rows of another table, or of the file's tables, pointing at nothing through a foreign key that did not before (`foreignKeyFails`, naming the table, its parent and one row; a `WITHOUT ROWID` table's row by its key). Rows that already pointed at nothing are kept and warned about (`foreignKeyDamagedBefore`); rows of the file's own tables that point at nothing among themselves are warned about too (`foreignKeyDamagedInFile`);
- break a view that read before (`viewBroken`); a view that was broken already is warned about (`viewBrokenBefore`);
- break a trigger of a table or view the file does not make, by reading a column or table the replace no longer has (`triggerBroken`).

More than 10,000 rows that point at nothing in the database make dbee refuse the replace before it starts, because it compares them before and after: correct them (`PRAGMA foreign_key_check` lists them) or import into a new file.

**A limit:** the `sqlite3` shell's `.dump` of a database with a virtual table (FTS5, R-Tree) cannot be imported, into a new file or as a replace. The shell writes that table into `sqlite_schema` under `PRAGMA writable_schema`, which dbee does not run. Into a new file the import stops at that `PRAGMA` and nothing is made; removing the statement, as the message says, does not help, since the file then still writes into `sqlite_schema`. A replace is refused before it starts, because the file fills `sqlite_schema`, a table it does not make; nothing changes, and its advice to import into a new file does not help either. What works is to export the database with dbee's own **File ▸ Export Database…**: its file holds the virtual table, and imports and replaces.

A dump that makes every table of the database also sets the database's `user_version` and `application_id`; a dump of some tables keeps the database's values. The result says which, and a `settingDropped` warning names a value that was not applied. When it is done, dbee reads the catalog again.

## While a transfer runs

- The footer shows EXPORTING or IMPORTING with how far it is (`12 OF 48` when tables are counted, else a percentage), the object it works on and a timer, once it has run 300 ms. The table bar's EXPORT cell and the result bar's EXPORT show the same share. Click the footer's word to go to the tab it started from.
- CANCEL in the footer (or in the table bar, or on the import page) stops it; the footer says STOPPING until it has. A cancelled transfer leaves what it found: no file, no table, nothing imported. An import's CANCEL is off while it commits, and a cancel pressed just then lets the commit finish: the import is reported as done, or as the commit's own failure, not as cancelled.
- When an export or import ends, a notice says how. A success that needs reading stays until you close it. After an export, OPEN FOLDER shows the file.
- If exporting a query result fails because dbee could not run the query again, the notice offers EXPORT ROWS SHOWN, which saves the rows you can see to the same file. It goes away when the tab runs again.
- Disconnecting, quitting or closing a connection asks one question that names everything it would cost: a running export or import, an open transaction, unsaved query text, staged changes. Nothing is stopped before you answer. If something new comes up before you confirm, you are asked again. After you confirm, dbee stops the transfer and waits up to 10 seconds. If it is still stopping, dbee stays connected and says so; when the question also ended a transaction, the notice first says `Committed on <connection>` or `Rolled back on <connection>`.
- A transfer is stopped when its connection closes. Disconnecting one connection stops only that connection's work.
