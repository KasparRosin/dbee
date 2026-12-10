# Importing and exporting

> **Last reviewed:** 2026-12-08 · **Last updated:** 2026-12-10 · **Change:** major (a several-table export that ends early names at most five files, removes a folder it made when none was written, and never replaces a file that appeared at a later table's destination; the MariaDB `--ssl-fp` refusal is quoted as dbee words it and says where it applies; rewritten for developers: short steps; whole databases are exported and imported by each database's own tools; no replacing of the open database)

dbee exports a table, several tables, a query result or a whole database, and imports a CSV, JSON or JSON Lines file into a table or as a new table, and a dump into a new database. Every step below is also a command: [`control-protocol.md`](control-protocol.md) has the shapes, [`agents.md`](agents.md) an example.

## What you can do

| | PostgreSQL | MySQL | MariaDB | SQLite |
|---|---|---|---|---|
| Export a table, several tables, a query result (CSV, JSON, JSON Lines, SQL) | yes | yes | yes | yes |
| Import a CSV, JSON or JSON Lines file into a table or as a new table | yes | yes | yes | yes |
| Export the whole database | `pg_dump` | `mysqldump` | `mariadb-dump` | a copy of the file, made by SQLite |
| Import a dump into a new database | `psql` (an archive: `pg_restore`, then `psql`) | `mysql` | `mariadb` | SQLite runs a `.sql` file, or copies a database file |

Only one export or import runs on a connection at a time. An import needs a connection that may write; exports work on a read-only one.

## Installing the tools

Exporting a table, tables or a query result, and importing a CSV, JSON or JSON Lines file, need nothing. A whole-database export or import on PostgreSQL, MySQL or MariaDB runs the database's own client tools. dbee never installs them. SQLite needs none.

1. Install your system's client package for the database, at the version below.
2. Open **File ▸ Export Database…** or **File ▸ Import Database…**. The dialog names the tool it runs, or says what is missing.
3. If the dialog does not find the tool, press LOOK AGAIN, or CHOOSE TOOL… and pick the folder it is in. SEARCH AGAIN forgets the pick.

| Server | Export runs | Version |
|---|---|---|
| PostgreSQL | `pg_dump` | the server's major, else the lowest newer major found; for plain SQL also 13.22, 14.19, 15.14, 16.10, 17.6 or 18 or newer |
| MySQL | `mysqldump` | at least the server's major.minor, and 8.0.37 or newer in 8.0, or 8.4 or newer |
| MariaDB | `mariadb-dump` | at least the server's major.minor, and 10.5.25, 10.6.18, 10.11.8, 11.0.6, 11.1.5, 11.2.4, 11.4.2 or any 11.5 or newer |

An import runs the client found in the same folder as the dump tool: `psql` and `pg_restore` (PostgreSQL), `mysql`, `mariadb`. A client runs only when its own help lists the switch that turns off its own commands: `\restrict` for `psql`, `--commands` and `--system-command` for `mysql`, `--sandbox` for `mariadb`. A PostgreSQL archive needs a `pg_restore` that reads its format (the dialog names the first release that does) and the `psql` beside it. A file from `pg_dump` 17 or newer needs `pg_restore` 17 or newer.

dbee looks in the folder you chose, then `PATH`, then the system's usual folders. It tries at most 32 programs and runs each for at most 5 seconds. A tool is listed and not run when it is too old, did not answer, or is not trusted: it, or a folder above it, is writable by every user (a group-writable one is accepted, and so is a folder with the sticky bit, such as `/tmp`, above the tool's own folder); or dbee found it by itself in one of the system's usual folders and it, or a folder above it, belongs to an account other than yours and root's (choose its folder yourself to run it). A tool in the folder you chose or on your `PATH` runs whoever owns it. For `mysqldump`, `mariadb-dump`, `mysql` and `mariadb` the same holds for the client plugins in `lib/plugin` beside the tool's folder. On Windows only your pick and the installers' folders under `%ProgramFiles%` are searched. The Flatpak build runs no tools: use the `.deb`, `.rpm` or AppImage build for whole-database export and import on PostgreSQL, MySQL and MariaDB.

## Exporting

### A table

1. Open the table's tab, or right-click the table in the tree.
2. Choose **File ▸ Export Table…**, the table bar's EXPORT, or **Export…** in the tree's menu.
3. Choose FORMAT and press EXPORT.

A tab's export holds the rows the tab shows (its filters and sort, every row, not only the page; staged changes are not in it). From the tree it holds every row in key order.

### Several tables

1. Right-click a schema in the tree and choose **Export tables…**.
2. Tick the tables, choose FORMAT, press EXPORT.

Each table is a file `<schema>.<table>.<extension>` in a new folder `<schema>-YYYY-MM-DD-HHMM`. Each file is written whole or not at all. When the export fails or you cancel, the files already written stay and the notice says which were written and which were not (five names at most, then "and N more"). When no file was written, a folder the export made is removed again; a failure says no file was written, and a cancel says nothing. A file found at a later table's destination that was not there when the export started (another table of this export with the same file name on a folder that ignores case or Unicode normalisation, or a file made meanwhile) is never replaced: the export ends there with an error that says so and names the files written and not written. The files show the database at one moment (one read-only transaction). On PostgreSQL a parent table's file holds only its own rows when its inheritance child is in the same export.

### A query result

1. Run the query in a query tab.
2. Choose **Query ▸ Export Result…** or the result bar's EXPORT.

A result that fits in the grid is written from the rows on screen. A result cut at 10,000 rows is run again in full when the dialog says so: on a connection of its own, in a read-only transaction, for a statement that reads. Functions the statement calls run again: one with effects outside the database (a file, an HTTP call) acts a second time. The dialog lists what the second connection lacks (an open transaction's changes, a temporary table); when the statement cannot be run again it says why and saves the rows shown. On PostgreSQL the export is refused when the tab's session reads as another role than a new login would, or its `search_path` cannot be copied. EXPORT ROWS SHOWN saves what you see.

### Good to know

- A failed or cancelled export leaves no file (an export of several tables keeps the files already written). dbee replaces a file only when the dialog says **Replaces the file there.**
- CSV is UTF-8 without a byte order mark. NULL is an empty field, the empty string is `""`. A cell that starts with `=`, `+`, `-`, `@`, a tab or a carriage return is read as a formula by a spreadsheet.
- JSON is one array of objects, JSON Lines one object per line. A column name a result has twice is written as `name_2`, with a warning.
- A table exported as SQL holds `INSERT` statements only, no `CREATE TABLE`. Its file starts with `-- dbee rows export (<engine>)`. Load it with `psql` or in a query tab of a database that has the table.
- On PostgreSQL, CSV, JSON and JSON Lines print dates as ISO with their offset and floats with every digit, whatever the login's settings. A MySQL or MariaDB `TIMESTAMP` in CSV or JSON is in the server's time zone, with no offset.
- Memory does not grow with the table. One row is read whole, up to 256 MiB.

### A database

1. Choose **File ▸ Export Database…** (MySQL and MariaDB: or right-click a database and choose **Export database…**).
2. On PostgreSQL, MySQL and MariaDB choose WHAT (structure and data, structure, data) and SCOPE (whole database or picked tables). On PostgreSQL choose FORMAT: **Archive** (`.dump`, compressed, for `pg_restore` and Import Database…) or **SQL** (`.sql`; owners and grants are left out unless you tick "Keep owners and grants").
3. Press EXPORT.

SQLite has none of these choices: the file is a copy of the whole database, made by SQLite's `VACUUM INTO`. It holds what is committed when the copy starts, with rowids, AUTOINCREMENT counters, `user_version`, `application_id`, views, triggers, indexes and virtual tables, and is not in WAL mode. For SQL text of a SQLite database use the `sqlite3` shell's `.dump`.

A MySQL or MariaDB export is plain SQL without `CREATE DATABASE` or `USE`. The file holds what the connection's account may read: the dump tool leaves out triggers and routines the server hides from it, and does not say so. Events the server refuses to list are left out with a warning, and so are all routines when the account may not read the code of one. The password never goes on the tool's command line. Cancel ends the tool and leaves no file.

## Importing a file into a table

Reads a CSV file with a header row, a JSON array of objects, or JSON Lines.

1. Open the table's tab and choose **File ▸ Import into Table…**, or right-click the table in the tree and choose **Import…**.
2. Type the file's path into FILE and press Enter, or press CHOOSE.
3. Check DELIMITER (CSV), DECIMAL and DATES. If the file is not UTF-8, choose its ENCODING.
4. For a table column that found no file column by name, choose one in its FROM list, or `default`. MATCH BY NAME goes back to matching by name.
5. If the table has a key, choose STOP, UPDATE or SKIP for a row whose key is in the table already. IMPORT stays off until you choose.
6. Press IMPORT.

The grid shows the first rows as the database will store them. Fix what the note line or the red band names.

- Names match as the engine compares them: ASCII case is ignored on MySQL, MariaDB and SQLite, not on PostgreSQL. A header that repeats a name matches neither column: the note line says so, IMPORT is off, and you choose the column under FROM.
- The import is all or nothing. A failed one says `Nothing was imported` and names the row and column. When the connection is lost after the COMMIT was sent, the page says the rows may or may not be stored: look at the table before importing again. CANCEL does not work while the import commits.
- A key twice in the file: UPDATE keeps the last row, SKIP the first, STOP stops and names both rows.
- `1.234,50` is read as `1234.50` with a decimal comma, `01.02.2026` as `2026-02-01` with day first. A date the chosen order does not read, or that does not exist, is refused with its row, line and column.
- A CSV row with a different number of fields is refused. In a file of one column an empty line is a NULL row, also the last: remove a trailing empty line from a hand-made file. In a file of several columns an empty line is skipped.
- A NUL in a value is refused on PostgreSQL and SQLite. A view, a materialized view or a foreign table cannot be imported into: IMPORT is off with the reason. On PostgreSQL a sequence the import cannot move is named in a warning.
- Limits: a value or row at most 256 MiB, at most 10,000 columns, JSON nested at most 128 levels.
- When it ends, the page closes and the table's tab loads its rows again.

### The file's encoding

dbee tells UTF-8 and UTF-16 by itself (byte order mark, or the zero bytes of UTF-16 without one). It never guesses Windows-1252 or Windows-1257.

1. If the page says the file isn't UTF-8, open ENCODING and choose the file's encoding.
2. Look at the first rows: an accent that is wrong means another encoding.

A character the encoding does not define stops the read and the page names its line. A file that ends inside a character or a quoted value is called cut: export it again or copy it whole. A file changed after its preview is not imported: IMPORT again reads it as it is now.

## Importing a file as a new table

1. Right-click a schema in the tree and choose **Import as new table…**, or choose **File ▸ Import as New Table…**.
2. Type the file's path into FILE, or press CHOOSE. Choose ENCODING if needed.
3. Check the table name, and for each file column INCLUDE, NAME and TYPE. The gold key marks the key column.
4. Fix any column the page marks, then press IMPORT.

dbee suggests each type from the values:

| Engine | Types it suggests |
|---|---|
| PostgreSQL | bigint, numeric, double precision, boolean, date, timestamp (`timestamptz` with `Z` or an offset), jsonb, text |
| MySQL and MariaDB | BIGINT, DECIMAL(65,30), DOUBLE, TINYINT(1), DATE, DATETIME(6), JSON, VARCHAR, TEXT |
| SQLite | INTEGER, NUMERIC, REAL, BOOLEAN, DATE, DATETIME, JSON_TEXT (JSON kept as text), TEXT |

- A column `id` whose values are all present and different becomes the key. Otherwise dbee adds a key column (`id`, or `dbee_id`); untick it for no key.
- A number column is the engine's exact type when it keeps every value as written, else a double, else text (on MySQL and MariaDB also when it holds `NaN` or `Infinity`). A column of numbers with leading zeros or a plus sign stays text.
- dbee reads the first 64 MiB or 5 seconds of a big file to suggest types. A later value its type does not take fails the import, and the message says so: give the column a type every value fits (text takes any).
- A JSON or JSON Lines column that holds an object or an array is a JSON column.
- A failed or cancelled import leaves no table. On MySQL and MariaDB dbee creates the table first and drops it again; when it cannot, the message names the table.
- A table name is at most 63 bytes on PostgreSQL and 64 characters on MySQL and MariaDB.

## Importing a dump into a new database

A dump always goes into a new database, or on SQLite a new file. The open database is not touched. Each database's own tool runs the file: dbee does not read its statements.

1. Choose **File ▸ Import Database…**.
2. Press CHOOSE and pick the file. The dialog says what it is and whether it fits this connection.
3. Check NAME (SQLite: the NEW FILE to make) and press IMPORT.
4. On PostgreSQL and SQLite press OPEN on the notice to switch to the new database. On MySQL and MariaDB the tree shows it, unless the connection's settings name a database.

**A dump runs like a script, with your connection's rights. Import only a file you trust.** It can change anything the role may change: objects, roles and other databases it may manage, and with a superuser's rights run programs and read files on the server.

What runs, per database:

- **PostgreSQL:** `psql --single-transaction`, stopping at the first error. dbee writes psql's input: `\restrict <key>` first, so psql runs none of the file's own `\` commands (each stops the import at its line), then the file. A plain file (`.sql`, `.sql.gz`) is read as it is. An archive is turned into a script by `pg_restore`, which connects nowhere, and `psql` runs the script. A server older than 17 does not know the line `SET transaction_timeout = 0;` that `pg_dump` and `pg_restore` 17 and newer write at the top: dbee leaves out that one line.
- **MySQL and MariaDB:** `mysql` or `mariadb` runs the file as SQL in the new database, with `--binary-mode`, local files refused, and the client's own commands (`system`, `source`, `tee`, `connect`) off. `DEFINER=` clauses run as written. A file that makes or switches to a database of its own is refused before anything runs (see below).
- **SQLite:** a SQLite database file (known by its first 16 bytes) is copied whole into the new file. Any other file is SQL that SQLite runs statement by statement into the new file, as the `sqlite3` shell reads it, and stops at the first statement SQLite refuses. The file cannot attach files, write a copy elsewhere (`VACUUM INTO`), load extensions or move SQLite's own folders. A new file made from a `.sql` file takes its name only after SQLite's `integrity_check` passes.

SQL that no known tool made runs as written. A file does not fit when it is another engine's dump, an archive or a SQLite database file on another engine, a file of rows only (a table exported as SQL: run it in a query tab), or empty. A PostgreSQL, MySQL or MariaDB dump without its last line, or a SQLite file whose transaction does not end, is refused as cut.

A failed import or CANCEL drops the new database or removes the new file, even when the file ran its own `COMMIT`. If the drop fails, the notice names the database, which stays on the server with whatever had loaded into it: look at it, then drop it. If dbee itself is killed during an import, the new PostgreSQL, MySQL or MariaDB database stays, possibly partly filled. A new PostgreSQL database is made from `template0`. There are no row or statement counts. A failed export's DETAILS shows the tool's command (no password) and output; a failed import's notice gives the client's error line.

### Picking tables from a PostgreSQL archive

1. Choose **File ▸ Import Database…** and pick the archive.
2. In TABLES, untick the tables you do not want. At least one stays ticked.
3. Check NAME and press IMPORT.

Each picked table brings its rows, constraints, indexes, triggers, defaults, comments, grants, its sequences and partitions, and what they need (schemas, types, functions, extensions). Something that needs a table you did not pick is left out and the notice says what. dbee refuses, naming each, a table the archive lacks, a view, a partition without its partitioned table, and a table that needs a table not picked. At most 10,000 tables.

"Keep owners and grants" (archives only) applies owners and grants as the source had them; the roles must exist. Off, every owner, `GRANT` and `REVOKE` is left out, so a function the source closed to PUBLIC is open to everyone in the new database. A plain file's owners and grants run as written.

## Through SSH

The tools connect through dbee's tunnel; there is nothing to set up. The tunnel's end for the tool is a port on loopback: on Linux only the process dbee started may use it; on macOS and Windows any local program can connect while the tool runs, but it still needs the database's password. On MySQL and MariaDB with TLS mode verify-full through SSH, the dialog says the tool cannot check the server's name (`mysql`, `mysqldump`) or accepts only the certificate dbee checked (`mariadb`, `mariadb-dump`). MySQL's tools check a certificate only against a CA file: verify-full without one is refused.

## While it runs

- The footer shows EXPORTING or IMPORTING, how far it is and a timer. CANCEL (footer, table bar, import page) stops it; a cancelled transfer leaves no file (several tables: the files already written stay), no table and no new database. A table import's CANCEL is off while it commits.
- When it ends a notice says how. After an export, OPEN FOLDER shows the file.
- Disconnecting, quitting or closing a tab asks first when an export or import runs, and says what stopping it leaves. Nothing is stopped before you answer; dbee then waits up to 10 seconds for the transfer. A transfer stops when its connection closes.
- The question's words can be out of date if the transfer ends while it is on screen. Nothing is lost.

## Limits

PostgreSQL:
- Every import runs through `psql`. A dump with a function named `begin` (unquoted) stops `psql`: the import fails and nothing is left.

MySQL and MariaDB:
- A file made with `--databases` or `--all-databases`, or with a `CREATE DATABASE` or `USE` line, is refused: dump one database without `--databases`. Only the file's first 64 KiB are looked at, line by line, by a line's first word: a `USE` further down, after a comment or another statement on its line, or in a file whose lines end in CR only runs as written.
- A `DEFINER=` of another account needs the server's privilege for it; else the import fails in the server's words.
- MariaDB: a dump of a table whose default reads a sequence does not import (error 1100).
- MariaDB client tools without `--ssl-fp`: the export or import is refused with "Install newer MariaDB client tools" wherever dbee would give it the certificate its own connection accepted (SSL mode require or verify-ca with a CA file, directly or through SSH; verify-full without a CA file, or through SSH). The message goes on to name the other ways: SSL mode verify-full with a CA file (without SSH), or SSL mode require with no CA file.

SQLite:
- A `.sql` file that is not UTF-8 (UTF-16 as Windows PowerShell 5's `>` writes it, Latin-1) or holds a NUL byte passes the dialog's first look and is refused at IMPORT, in plain words; nothing is made.
- A `.sql` import refuses a gzipped file (unpack it first) and files over 1 GiB (use the `sqlite3` shell). It reads the text into memory: a file that is one huge statement can need about four times its size.
- CANCEL while another program holds the file locked takes effect when SQLite's 5-second wait ends.

All:
- Import from a regular file: dbee reads it twice, so a named pipe hangs, and a file on a network mount that stalls holds the import (CANCEL then ends the client, but the import stays at "cleaning" until the read returns or dbee quits).
- A new table's types are guessed from text, so a round trip can change some: bytes become text, a PostgreSQL boolean `t` and `f`, a JSON column from CSV text (see [`gaps.md`](gaps.md) entry 90).
- Windows has not been run for this.
