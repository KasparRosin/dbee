# dbee roadmap

**Stage: alpha** · next: beta. The alpha gate's six rows work end to end (`apps/dbee/tests/m1_day.rs`, `m2_day.rs`, `m4_day.rs`). dbee is released, and `.github/workflows/release.yml` builds installers for macOS, Windows, Linux and FreeBSD and drafts the GitHub Release ([releasing.md](docs/releasing.md)).

> **Last reviewed:** 2026-11-23 · **Last updated:** 2026-12-11 · **Change:** minor (progress log: the update check at every start and every hour, the About menu; the tests measured again; the commands not counted again, parity unchanged) · **Target:** Beekeeper Studio 5.5.7

Why alpha: all six alpha gate rows work end to end, measured in the real window (`apps/dbee/tests/m1_day.rs` on Postgres, `apps/dbee/tests/m2_day.rs` on MySQL, MariaDB and SQLite, `apps/dbee/tests/m4_day.rs` for export and import; all `#[ignore]`: `cargo xtask ci` skips them, and the CI workflow runs them on a virtual screen on every pull request). They are connecting (a server also through an SSH tunnel), browsing and filtering tables, running a query, editing a row, copying results and exporting to a file. The sixth is measured by `m4_day`: a table and a query result exported as CSV, a database exported as plain SQL (not an archive), and a dump and CSV files imported. Beta needs its own gates, which are not defined yet: the table of beta gates in [`docs/roadmap.md`](docs/roadmap.md) is empty, so none of its rows pass; they follow from the ranked list in [`docs/gaps.md`](docs/gaps.md). Detail: [`docs/target-app-parity.md`](docs/target-app-parity.md) (the assessment), [`docs/gaps.md`](docs/gaps.md) (the ranked work list), [`docs/roadmap.md`](docs/roadmap.md) (gates and milestones); every doc is listed in [`docs/README.md`](docs/README.md).

## Headline numbers

| Number | Value | Kind |
|---|---|---|
| Overall parity with Beekeeper Studio | ~30 % | estimated (weighted dimensions, [target-app-parity](docs/target-app-parity.md)) |
| Alpha gate rows that pass | 6 of 6, on all four engines | measured (`m1_day`, `m2_day`, `m4_day` and the test suites, [roadmap](docs/roadmap.md)) |
| Commands registered | 84: 73 engine, 11 UI-only | measured (the command tables counted again on 2026-12-08) |
| Tests | 2,884 `#[test]` attributes in 192,696 lines of Rust in 336 files; the test harness lists 3,220 tests, the ignored ones included | measured (`cargo xtask stats --exact`, 2026-12-11) |

## By dimension

| Dimension | Parity | Remaining (h) | Doc |
|---|---|---|---|
| Features | ~38 % (estimated) | not estimated yet | [target-app-parity](docs/target-app-parity.md) |
| Database engines | 4 of 20: PostgreSQL, MySQL, MariaDB, SQLite (20 %, measured) | not estimated yet | [driver-parity](docs/driver-parity.md) |
| UI | ~45 % (estimated) | not estimated yet | [ui-parity](docs/ui-parity.md) |
| Performance | M1's targets met, again on every engine (measured); ~30 % against Beekeeper (estimated) | — | [target-app-parity](docs/target-app-parity.md) |
| Stability | 20,000-step command fuzz clean (measured on 2026-11-06 with `DBEE_FUZZ_STEPS=20000`; ci runs 300 steps); ~25 % (estimated) | — | [target-app-parity](docs/target-app-parity.md) |
| File formats (import/export) | ~40 % (estimated; set below the 56 % count of grades because nothing was used on real databases and only Linux was run) | not estimated as a whole (gaps 90 to 92, 94 and 95) | [file-format-parity](docs/file-format-parity.md) |
| Localization | 0 % (measured) | not estimated yet | [localization-parity](docs/localization-parity.md) |
| Platforms | Linux x86_64 built, packaged and run; the rest built by the release pipeline, and only Windows ARM64 of them installed and started | — | [hardware-parity](docs/hardware-parity.md) |

Hours are not estimated yet: M1's and M2's agent hours were not logged, so there is nothing to calibrate on.

## Features

Breadth grades Beekeeper's observed feature list row by row: done 1, partial 0.5 (estimated). Ready is lower until dbee has been used on real databases.

| Area | Breadth | Ready | Hours | Doc |
|---|---|---|---|---|
| Connections | 62 % | ~45 % | not estimated yet | [target-app-parity](docs/target-app-parity.md) |
| Navigation | 50 % | ~40 % | not estimated yet | [target-app-parity](docs/target-app-parity.md) |
| Query | 32 % | ~25 % | not estimated yet | [target-app-parity](docs/target-app-parity.md) |
| Results | 33 % | ~30 % | M4 | [target-app-parity](docs/target-app-parity.md) |
| Data | 59 % | ~45 % | not estimated yet | [target-app-parity](docs/target-app-parity.md) |
| Structure | 40 % | ~30 % | not estimated yet | [target-app-parity](docs/target-app-parity.md) |
| Import/export | 0 % (not regraded: its catalog rows are in the notes outside the repository) | 0 % | M4 | [file-format-parity](docs/file-format-parity.md) |
| Tools, App | 5 % | ~4 % | not estimated yet | [target-app-parity](docs/target-app-parity.md) |

## Languages

| Language | UI | Docs |
|---|---|---|
| English | yes (the only one) | yes |

## Upcoming

1. The last check of M1 and M2: a day of real use of a Linux release build on the maintainer's own Postgres, MySQL, MariaDB and SQLite databases. Only the maintainer does this step; agents never connect to those databases.
2. M3 Redesign: a new look and layout for every screen, with dark mode. Its screens are built (2026-11-20), and the fixes from looking at them are in up to 2026-11-23 (the grid's header and row selection, the cell editor, STRUCTURE's columns, the view switch, selected text); its last checks and the day pictures come next.
3. M4 Import and export, for all four engines: file export and import, the last alpha gate row, and dump and restore with each engine's own tools. It is built; what is left of it is [gaps.md](docs/gaps.md) entries 90 to 92, 94 and 95, and it waits for a day of real use.

## Progress log

| Date | Entry |
|---|---|
| 2026-12-11 | The update check runs a few seconds after every start and then every hour, and keeps no answer between runs (a copy restarted within six hours of its last answer missed a release published in between). A new About menu after Query names the running version and has Check for Updates, which shows what it found as a toast. 0.3.1 to 0.4.0 check at a start unless they had an answer from the last six hours, then every 24 hours while open; none has an About menu. |
| 2026-12-07 | M4 "Import and export" built: a table, the rows a table tab shows, several tables or a query result to CSV, JSON, JSON Lines or SQL (a result cut at 10,000 rows is run again in full when it only reads); a whole database as a dump (`pg_dump`, `mysqldump`, `mariadb-dump`; SQLite as a copy of its file); a CSV, JSON or JSON Lines file into a table or as a new table (UTF-8, UTF-16, Windows-1252 or -1257); a dump into a new database, run by each database's own client; progress and CANCEL in the footer. Nothing replaces an open database. The M4 day runs in the real window (`apps/dbee/tests/m4_day.rs`); the rest in the tests listed in [file-format-parity](docs/file-format-parity.md). Not run for this entry. The alpha gate's sixth row, export to a file, now works end to end: six of six. Stage unchanged. |
| 2026-11-26 | A click on `DOWNLOAD <version>` starts the desktop's opener with the release's page (run on Linux with a stand-in opener; a real browser, macOS and Windows were not run). In 0.3.1 and 0.3.2 the click opens nothing, so those two are updated by hand ([decisions.md](docs/decisions.md), 2026-11-26; [gaps.md](docs/gaps.md) entry 59). Releases carry a signed checksum file from 0.3.1 on. |
| 2026-11-25 | A click on a column header of a query tab's result sorts it (asc, desc, then as the server sent it), as it does in a table tab. The result is sorted in memory, among the rows it holds, by dbee's own rules, not the database's `ORDER BY` ([decisions.md](docs/decisions.md), 2026-11-25; [gaps.md](docs/gaps.md) entries 7 and 89). |
| 2026-11-23 | The update check: an installed copy asks GitHub for the newest release once a day, and when one is newer the right end of the menu bar reads `DOWNLOAD <version>`, which opens the release's page. Each package now says how it was installed. dbee installs nothing by itself yet, and releases are not signed ([gaps.md](docs/gaps.md) entry 59). |
| 2026-11-23 | M3, the fixes from looking at the screens (2026-11-22 and 2026-11-23): several whole rows are selected by a drag over the row numbers or by Shift with the arrow keys, which also move the selection, and are copied whole; every cell editor opens in its cell, one line whatever the type, while the value panel shows the same draft; a grid header cuts its words with `…`, draws long type names in their short spelling and says the whole on hover; STRUCTURE's columns take the page's spare room where their content is cut and are resized at their edges; the DATA / STRUCTURE switch stands in the table tab's bottom bar in both views; selected text has a colour of its own, stronger than a selected row's. Parity numbers unchanged. |
| 2026-11-20 | M3's screens built: the table tab's bars, the query tab (result bar, error band with ROLLBACK), the value panel inside the tab (WRAP, editing several lines), the schema tree's menu and count, the connection screen (one list, a two-column form, CONNECT saves), the quick search grouped by connection, the empty and loading states on one 300 ms clock, and a read-only STRUCTURE page; light and dark. |
| 2026-11-08 | Milestones renumbered: M3 is the Redesign, and import and export move to M4. Alpha waits for M4's file export. |
| 2026-11-08 | Bugs fixed: two dbee windows no longer lose each other's saved connections (each change re-reads the file under a lock); a newer dbee's connections file is read and never overwritten, and fields an older build does not know survive; a table tab's stopped load stops no other tab; the Postgres cancel and the MySQL KILL go to the server the connection reached; every wall-clock bound in a test is in an ignored timing twin. |
| 2026-11-06 | M2 fixes: a stopped statement's cancel is sent again until it ends and never reaches a later one; a stored password is not used with another CA file or an option that protects it less; the filter bar's `like` escapes with `\` on every engine; a file dropped while connected opens through the disconnect question, and one a saved connection names opens as saved (read-only kept); each engine's fixed facts in its own file. The engine differences that stay are in gaps.md. |
| 2026-11-05 | M2 "Three databases" built: one driver interface with Postgres behind it, and MySQL, MariaDB and SQLite with the whole M1 workflow: connect (a server also through SSH; a SQLite file from the command line or a drop), browse, filter, query, edit and copy. The Database field lists the server's databases (#1), and Ctrl+P finds saved connections and switches to one (#3). The M2 day runs end to end in the real window on all three. |
| 2026-10-28 | Milestones renumbered: M2 is "Three databases" (a driver interface, MySQL/MariaDB and SQLite), and import and export move to M3. SQLite's public-domain code is allowed. |
| 2026-10-27 | M1 fixes: a value longer than a `varchar(n)`, `char(n)` or `bit(n)` column fails the Apply instead of being written cut; a running Apply can be cancelled until it commits; generated columns are refused; notices read as sentences; the UI tests share one harness, and ci fails a skipped driver test once the servers are up. |
| 2026-10-26 | M1 "Daily Postgres workflow" built: connect (SSH tunnel, TLS, read-only), browse and filter, foreign keys, staged edits with all-or-nothing Apply, the value panel, query tabs, copying. The M1 day runs end to end in the real window. Linux tarball and AppImage built for the day of real use. |
| 2026-10-19 | M1 "Daily Postgres workflow" started: licence check (`cargo xtask licenses`) and roadmap. |
| 2026-10-15 | Scaffold: rules, docs, tooling, packaging and release pipeline in place; placeholder app. |

## Revision history

| Date | Change | Summary |
|---|---|---|
| 2026-12-11 | minor | Progress log: the update check runs at every start and every hour and keeps no answer; an About menu with Check for Updates. Tests measured again with `cargo xtask stats --exact`: 2,884 `#[test]` attributes in 192,696 lines of Rust in 336 files, 3,220 tests listed by the harness. Parity numbers unchanged; the commands were not counted again. |
| 2026-12-10 | minor | Tests measured again with `cargo xtask stats --exact`: 2,870 `#[test]` attributes in 192,321 lines of Rust in 337 files, 3,206 tests listed by the harness. Parity numbers unchanged; the commands were not counted again. |
| 2026-12-08 | minor | Commands counted again from the command tables: 84 (73 engine, 11 UI-only). Tests measured again with `cargo xtask stats --exact`: 2,858 `#[test]` attributes in 191,888 lines of Rust in 337 files, 3,194 tests listed by the harness. Parity numbers unchanged. |
| 2026-12-08 | major | The stage is alpha, next beta, set by the maintainer: dbee is released (0.3.4 in the workspace) and the alpha gate's six rows work end to end. The stage no longer waits for a day of real use. The overall parity and every dimension are unchanged. |
| 2026-12-07 | minor | Progress log and upcoming list: M4 built. File formats dimension ~40 % (estimated; the count of grades in file-format-parity is 10 of 18, 56 %) from 0 %; Import/export breadth not regraded; overall parity ~30 % kept (31.6 % with the dimension); alpha gate 6 of 6. The commands and tests counts were not counted again, so they do not include M4. |
| 2026-11-26 | minor | Progress log: the update button's click opens the release's page; releases signed from 0.3.1 on. Parity numbers unchanged. |
| 2026-11-25 | minor | Progress log: a query result sorted by a header click. Commands: 68 (59 engine, 9 UI-only), `query.sortResult` added to the count of 2026-11-23; the tests were not counted again. Parity numbers unchanged. |
| 2026-11-23 | minor | Progress log: the update check and its button. Headline numbers counted again: 67 commands (58 engine, 9 UI-only), 1,848 `#[test]` attributes in 126,484 lines, 2,132 tests listed by the harness. Parity numbers unchanged. |
| 2026-11-23 | minor | Platforms: the other platforms are built by the release pipeline ([hardware-parity](docs/hardware-parity.md)); the row said they were not built yet. |
| 2026-11-23 | minor | Headline numbers counted again: 64 commands (55 engine, 9 UI-only), 1,769 `#[test]` attributes in 122,785 lines, 2,053 tests listed by the harness. The progress log and this table say what was fixed without naming reviews. Parity numbers unchanged. |
| 2026-11-23 | minor | Progress log and upcoming list to 2026-11-23 (the grid, the cell editor, STRUCTURE's columns, the view switch, selected text); the day tests run in the CI workflow; numbers unchanged. |
| 2026-11-20 | minor | M3's screens: Structure 40 %, Tools and App 5 %, features ~38 %, overall ~30 % (estimated); upcoming list and progress log. |
| 2026-11-08 | minor | M3 is the Redesign; import and export are M4; upcoming list and progress log updated. |
| 2026-11-08 | minor | Progress log: the bugs fixed on 2026-11-08. |
| 2026-11-06 | minor | Progress log: M2's fixes; test numbers measured again. |
| 2026-11-06 | minor | The 20,000-step fuzz run again and dated. |
| 2026-11-05 | major | M2 built: stage line, headline numbers (parity, engines, commands, tests), dimensions, upcoming list and progress log. |
| 2026-10-29 | trivial | Stability and alpha gate: how the fuzz and `m1_day` were run. |
| 2026-10-28 | minor | M2 is "Three databases"; import and export are M3; upcoming list and progress log updated. |
| 2026-10-27 | trivial | The detail docs say what they hold, and link the docs index. |
| 2026-10-27 | minor | Wording: the day of real use on the maintainer's own databases; M1 fixes. |
| 2026-10-27 | minor | Progress log: M1 fixes. |
| 2026-10-26 | major | M1 built: stage line, headline numbers, dimensions and feature areas assessed (measured and estimated marked), upcoming list, progress log. |
| 2026-10-19 | minor | M1 started: next line, upcoming list and progress log. |
| 2026-10-15 | major | First version (scaffold). |
