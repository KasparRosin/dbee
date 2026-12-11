# Security policy

dbee holds database passwords and SSH keys and connects to your servers, so reports of vulnerabilities are welcome.

## Reporting a vulnerability

Report it privately, in either of these ways:

- through GitHub's private vulnerability reporting on this repository (the **Security** tab, **Report a vulnerability**);
- by email to kaspar@rosin.dev.

Please don't open a public issue, pull request or discussion for a vulnerability. Say what you found, how to reproduce it, and which commit or version you tested. You'll get a reply in private, and the fix and its disclosure are agreed with you.

## Supported versions

dbee is alpha, so there is no table of supported versions: fixes land on `main`.

## What dbee sends by itself

One thing: a check for a newer release. An installed copy asks GitHub for the newest release's checksum file (`https://github.com/KasparRosin/dbee/releases/latest/download/SHA256SUMS.txt`) a few seconds after every start, every hour while it is open, five minutes after the first of a row of checks that got no answer, after a wake from sleep when an hour has passed, and whenever About ▸ Check for Updates is chosen. GitHub sees the machine's network address, as with any request, and `User-Agent: dbee/<version>`. Nothing else is sent: no id, no cookie, nothing about the machine, its connections or its databases.

The timing shows more than the request does. GitHub, and anyone who can see the machine's network traffic (the names looked up, the servers connected to), can tell when dbee was started and, to within the hour, how long it stayed open. Within one run dbee by itself asks at most once in five minutes, and while checks keep failing, once an hour after the first retry (a wall clock set forward can bring one sooner, never within five minutes of the last); turning the setting off and on again starts a check soon after, and so does every start. Every check also counts as one download of `SHA256SUMS.txt` in the release's public download count. Each check opens a new TLS session, so no session is carried from one check to the next. Nothing is kept between runs, so every start asks again: no answer is written to disk, and an `update-check.json` that dbee 0.3.1 to 0.4.0 left in the settings folder is removed at every start that has a settings folder (not under `DBEE_NO_PREFS`, which has none). 0.3.1 to 0.4.0 ask at a start unless they had an answer from the last six hours, then every 24 hours while open, and keep that answer in `update-check.json`; earlier versions never ask; none has an About menu.

dbee installs nothing by itself: the button the check can show opens the release's page in the browser. For that, and only on a click, dbee starts the desktop's own opener (`xdg-open`, macOS's `open` or Windows' `rundll32`) with that page's address and nothing else.

To turn the check off, set `DBEE_NO_UPDATE_CHECK=1` in dbee's environment: that stops the automatic check and About ▸ Check for Updates alike. `"checkForUpdates": false` in `settings.json` in the settings folder (the command `app.setUpdateCheck` writes it) stops only the automatic check; About ▸ Check for Updates still asks when chosen. A copy run from a build folder, with `DBEE_NO_PREFS`, or by `cargo xtask run-isolated` never checks.
