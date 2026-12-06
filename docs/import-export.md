# Importing and exporting

> **Last reviewed:** 2026-12-06 · **Last updated:** 2026-12-06 · **Change:** major (new document)

dbee exports a table, the rows a table tab shows, several tables or a query result to CSV, JSON, JSON Lines or SQL. It exports a whole database as a dump file, and imports a dump into a new database. It imports a CSV, JSON or JSON Lines file into a table, or as a new table. Every step below is also a command: [`control-protocol.md`](control-protocol.md) has the shapes, [`agents.md`](agents.md) an example.

What each needs on your machine:

| Task | Needs |
|---|---|
| Export of tables and query results; import of CSV, JSON and JSON Lines files | nothing |
| Export of a PostgreSQL, MySQL or MariaDB database | that engine's own dump tool (see [Installing the database tools](#installing-the-database-tools)) |
| Export of a SQLite database | nothing: dbee writes the dump itself |
| Import of a dump into a new PostgreSQL database or SQLite file | nothing, except `pg_restore` for a PostgreSQL archive |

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
- A table's export reads it on a connection of its own, in a transaction that changes nothing, and holds at most 16 MiB of rows in memory however big the table is. One measurement, on a development build against a server on the same machine: 1,000,000 rows (21.8 MB of CSV) took 0.6 to 1.0 s, depending on the engine.
- The dialog counts the tab's staged changes: they are not in the file.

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
- A SQLite export needs no tool and ends with the line `-- dbee SQLite dump complete`. It keeps the schema, the rows, rowids, AUTOINCREMENT counters, `sqlite_stat1`, `user_version`, `application_id` and virtual tables. It does not keep `sqlite_stat4`, the stored values of generated columns (SQLite computes them on load), the database's text encoding (the file is UTF-8) or the rows of a contentless FTS5 table (a warning names it). The `sqlite3` shell reads the file.
- The password never goes on the tool's command line or into its environment. dbee gives it in a file only you can read, which it removes after the run. The tool does not read your `~/.pgpass`, `~/.my.cnf` or `PG*` variables.
- `mysqldump` and `mariadb-dump` always connect to a port dbee opens on `127.0.0.1` for that one connection (dbee's TLS bridge), and `pg_dump` does when it goes through SSH. On Linux dbee checks that the connection comes from the tool it started; elsewhere it cannot, and another local process could take it first.
- A MySQL 5.7 server that offers only TLS ciphers dbee does not support cannot be reached over TLS, by browsing or by export. With the connection's SSL mode `prefer`, dbee connects without TLS and the export runs without it. With `require`, `verify-ca` or `verify-full`, the export stops and says the server offers only ciphers dbee does not support. Set the mode to `prefer` or `disable` for it.
- A failed export says why in its notice and that no file was written. DETAILS shows the tool's command (with no password) and its output; COPY ALL copies both.
- Cancel ends the tool and leaves no file. If dbee itself is killed (`kill -9`), the tool can run on until it next writes, and keeps its server session and locks until then.

## Importing a file into a table

Reads a CSV file with a header row, a JSON array of objects, or JSON Lines, in UTF-8 with or without a byte order mark. Save a file in another encoding as UTF-8 first.

1. Open the table's tab and choose **File ▸ Import into Table…** or the table bar's IMPORT; or right-click the table in the tree and choose **Import…**. A tab `Import into <table>` opens; asking again for the same table brings the open one forward.
2. Type the file's path into FILE and press Enter, or press CHOOSE.
3. Check DELIMITER (CSV only), DECIMAL and DATES.
4. Where a table column found no file column by name, choose one in its FROM dropdown, or `default` to use the column's default. MATCH BY NAME goes back to matching by name.
5. If the table has a key, choose STOP, UPDATE or SKIP for a row whose key is in the table already. Nothing is chosen until you choose.
6. Press IMPORT.

The grid shows the first rows as the database will store them. Fix what the note line or the red band under the bar names: a column that needs a value, or a row and cell that cannot be stored.

Good to know:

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
2. Type the file's path into FILE and press Enter, or press CHOOSE.
3. Check the table name, and for each file column INCLUDE, NAME and TYPE. The gold key marks the key column.
4. Fix any column the page marks, then press IMPORT.

dbee suggests the table's name from the file's name, the column names from the header or the JSON keys, and each type from the values:

| Engine | Types it suggests |
|---|---|
| PostgreSQL | bigint, numeric, boolean, date, timestamp, jsonb, text |
| MySQL and MariaDB | BIGINT, DECIMAL(65,30), TINYINT(1), DATE, DATETIME(6), JSON, VARCHAR (as long as the longest value; the widest become TEXT until a row fits) |
| SQLite | INTEGER, NUMERIC, BOOLEAN, DATE, DATETIME, TEXT |

Good to know:

- A column named `id` whose values are all present and all different becomes the key. Otherwise dbee adds a key column `id` (`dbee_id` when the file has its own `id`): identity on PostgreSQL, AUTO_INCREMENT on MySQL and MariaDB, INTEGER PRIMARY KEY on SQLite. To have no key, untick that column.
- Every row needs a value in the key column. A row without one stops the import and is named.
- Two names the database treats as one, or a key whose values repeat, are marked on the column, and IMPORT stays off until you fix it. A table name that is in the schema already is refused.
- A table name is at most 63 bytes on PostgreSQL and 64 characters on MySQL and MariaDB.
- A failed or cancelled import leaves no table. On MySQL and MariaDB dbee creates the table first and drops it again; if dbee is killed in between, the table stays.

## Importing a dump into a new database

Reads a dump into a new PostgreSQL database or a new SQLite file. The open database is not touched.

1. Choose **File ▸ Import Database…**.
2. Press CHOOSE and pick the file. dbee reads it and says what it is, who made it, when, from which database and whether it is complete. It reads gzip files (`.gz`) the same way, by content.
3. Under INTO choose NEW DATABASE, check NAME (SQLite: choose the NEW FILE to make), and press IMPORT.
4. When it is done, press OPEN on the notice to switch to the new database. The new connection is not saved: SAVE CONNECTION keeps it beside the original.

What is accepted:

- PostgreSQL: plain SQL from `pg_dump` (with or without gzip), and a custom-format archive. An archive needs a `pg_restore` that reads its format; it only converts the file and never connects to the server. Both need no `psql`: dbee runs the statements itself.
- SQLite: files from the `sqlite3` shell's `.dump` and from dbee's own SQLite export, plain or gzipped.
- A file from a newer PostgreSQL is tried on an older server. Settings the older server does not know are left out, each named once as a warning.
- Only UTF-8, with `standard_conforming_strings` on.
- Without "Keep owners and grants", the owners, grants and session authorization in the file are skipped.

What is refused, before anything changes:

- a file without the last line its tool writes (it was cut), or one that changes or is cut while it is read;
- a file from another engine;
- plain SQL whose maker dbee cannot tell, because it cannot check that it is complete;
- a file of rows only (a table exported as SQL, or `pg_dump --data-only`): it makes no tables;
- a file made with `--create` or by `pg_dumpall`: export the database on its own;
- any statement not on the list of what the tool writes: `DO`, `CALL`, changing roles or the database itself, `COPY` to or from a server file or program, `ALTER SYSTEM`, other `SET`s, transaction control other than a bare `BEGIN` and `COMMIT`, psql commands other than `\restrict`, functions written in C or `internal`, and on SQLite `ATTACH`, `VACUUM`, other `PRAGMA`s and shell dot-commands;
- on PostgreSQL, an object named with three parts, or in `pg_catalog`, `information_schema` or another `pg_` schema; a name without its schema;
- on SQLite, a new file name that has a `-journal`, `-wal` or `-shm` file beside it, or a file that already exists.

Good to know:

- PostgreSQL and SQLite imports run in one transaction. After a failure or a cancel dbee drops the new database or removes the new file. If dbee is killed during the import, or cannot reach the server to drop the database, the new PostgreSQL database stays: drop it yourself.
- On failure, DETAILS shows the line number, the statement and the server's full error. COPY ALL copies all three.
- A statement over 256 MiB in a dump is refused.

### Import only a dump you would trust as a program

dbee checks every statement against a list of what the dump tool writes. Each is sent to the server as one message that the server refuses to read as two commands. So a file cannot run a hidden second command, commit before dbee has seen its end, run client commands (`\!`, `.shell`, `source`), or attach other SQLite files.

dbee does not prevent this: a dump can define functions, views, triggers, defaults, checks, indexes on expressions, materialized views, extensions and casts, and their code runs with the importing account's rights when later statements use them: an insert into a table with a default or a trigger, `REFRESH MATERIALIZED VIEW`, building an index, validating a check over the imported rows. Imported by a superuser, such a file can read files on the server and create roles. When the file is not your own, import as an account that owns only the target database.

## While a transfer runs

- The footer shows EXPORTING or IMPORTING with how far it is (`12 OF 48` when tables are counted, else a percentage), the object it works on and a timer, once it has run 300 ms. The table bar's EXPORT cell and the result bar's EXPORT show the same share. Click the footer's word to go to the tab it started from.
- CANCEL in the footer (or in the table bar, or on the import page) stops it; the footer says STOPPING until it has. A cancelled transfer leaves what it found: no file, no table, nothing imported. An import's CANCEL is off while it commits.
- When an export or import ends, a notice says how. A success that needs reading stays until you close it. After an export, OPEN FOLDER shows the file.
- If exporting a query result fails because dbee could not run the query again, the notice offers EXPORT ROWS SHOWN, which saves the rows you can see to the same file. It goes away when the tab runs again.
- Disconnecting, quitting or closing a connection asks one question that names everything it would cost: a running export or import, an open transaction, unsaved query text, staged changes. Nothing is stopped before you answer. If something new comes up before you confirm, you are asked again. After you confirm, dbee stops the transfer and waits up to 10 seconds. If it is still stopping, dbee stays connected and says so.
- A transfer is stopped when its connection closes. Disconnecting one connection stops only that connection's work.
