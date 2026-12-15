//! The update button and About ▸ Check for Updates in the window, in a kittest harness over
//! [`DbeeApp::ui`], on fakes: a fetch that answers from memory and an install step the test
//! steers. Nothing here reaches the network, and no page is opened: each window's browser is a
//! stand-in that keeps the address it is handed, and the tests read that.

mod common;

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use dbee_engine::Updates;
use dbee_ui_egui::browser::{Browser, LateFailure};
use dbee_ui_egui::{Clipboard, DbeeApp};
use dbee_update::{Fetch, Install, InstallKind, Offer, Os, Platform, Progress, Repo, UpdateError, Version};
use serde_json::json;

const HASH: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

/// The manifest of release `v`, with one file.
fn manifest(v: &str) -> Vec<u8> {
    format!("{HASH}  dbee-{v}-linux-x86_64.deb\n").into_bytes()
}

/// Answers with the manifest of one release, or what the test says later; with a gate, each
/// answer waits until the test sends on it.
struct FakeFetch {
    answer: Mutex<Result<Vec<u8>, UpdateError>>,
    gate: Option<Mutex<Receiver<()>>>,
}

impl FakeFetch {
    fn release(v: &str) -> Arc<FakeFetch> {
        Arc::new(FakeFetch { answer: Mutex::new(Ok(manifest(v))), gate: None })
    }

    /// A fetch of release `v` that answers each time the test sends on the sender.
    fn gated(v: &str) -> (Arc<FakeFetch>, Sender<()>) {
        let (tx, rx) = channel();
        (Arc::new(FakeFetch { answer: Mutex::new(Ok(manifest(v))), gate: Some(Mutex::new(rx)) }), tx)
    }

    fn answers(&self, answer: Result<Vec<u8>, UpdateError>) {
        *self.answer.lock().unwrap() = answer;
    }
}

impl Fetch for FakeFetch {
    fn manifest(&self) -> Result<Vec<u8>, UpdateError> {
        if let Some(gate) = &self.gate {
            gate.lock().unwrap().recv().map_err(|_| UpdateError::Fetch("the test went away".into()))?;
        }
        self.answer.lock().unwrap().clone()
    }
}

/// An install step that reports 42 %, then waits for the test to say how it ends.
struct FakeInstall(Mutex<Receiver<Result<(), String>>>);

impl FakeInstall {
    fn new() -> (Arc<FakeInstall>, Sender<Result<(), String>>) {
        let (tx, rx) = channel();
        (Arc::new(FakeInstall(Mutex::new(rx))), tx)
    }
}

impl Install for FakeInstall {
    fn supports(&self, kind: InstallKind) -> bool {
        kind == InstallKind::Deb
    }

    fn install(&self, _: &Offer, progress: &dyn Fn(Progress)) -> Result<(), UpdateError> {
        progress(Progress::Percent(42));
        self.0.lock().unwrap().recv().map_err(|_| UpdateError::Install("the test went away".into()))?.map_err(UpdateError::Install)
    }
}

/// A 0.3.0 copy installed from the `.deb` that checks by itself at once, and finds `latest`.
fn updates(latest: &str) -> Updates {
    Updates {
        fetch: FakeFetch::release(latest),
        installer: None,
        current: Version::new(0, 3, 0),
        kind: InstallKind::Deb,
        platform: Platform { os: Os::Linux, arch: "x86_64" },
        repo: Repo::default(),
        automatic: true,
        first_check: Duration::ZERO,
    }
}

/// The 0.3.0 copy of [`updates`] reading `fetch`, which checks only when asked, so that no
/// automatic check races a click.
fn by_hand(fetch: &Arc<FakeFetch>) -> Updates {
    Updates { fetch: fetch.clone(), automatic: false, ..updates("0.3.0") }
}

fn window(updates: Option<Updates>, size: egui::Vec2) -> Ui {
    Ui::window(Setup { size, updates, ..Setup::default() })
}

const SIZE: egui::Vec2 = egui::vec2(1100.0, 720.0);
/// The harness's room around the window, either side.
const MARGIN: f32 = 8.0;
/// Where the button's right end is in a window `width` wide: 12 from the bar's.
fn right_end(width: f32) -> f32 {
    width - MARGIN - 12.0
}
const PAGE: &str = "https://github.com/KasparRosin/dbee/releases/tag/v0.3.1";

/// Opens a SQLite file, so the window shows the workspace.
fn open_workspace(ui: &mut Ui) {
    let file = dbee_testkit::sqlite_seeded(&ui.home.home.join("files"));
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    ui.frame();
}

/// The button's box and what it says, when it is drawn.
fn button(ui: &mut Ui) -> Option<(egui::Rect, serde_json::Value, bool)> {
    let tag = ui.tag("update-button")?;
    let f = |i: usize| tag["rect"][i].as_f64().unwrap() as f32;
    let rect = egui::Rect::from_min_size(egui::pos2(f(0), f(1)), egui::vec2(f(2), f(3)));
    Some((rect, tag["value"].clone(), tag["enabled"] != false))
}

/// The words drawn inside `rect`.
fn words_in(ui: &Ui, rect: egui::Rect) -> Vec<String> {
    ui.texts().into_iter().filter(|(at, _)| rect.expand(1.0).contains_rect(*at)).map(|(_, galley)| galley.text().to_owned()).collect()
}

fn right_of(ui: &mut Ui, id: &str) -> f32 {
    let tag = ui.tag(id).unwrap_or_else(|| panic!("no `{id}`"));
    (tag["rect"][0].as_f64().unwrap() + tag["rect"][2].as_f64().unwrap()) as f32
}

#[test]
fn nothing_is_shown_with_no_update() {
    // A session that never checks, on both screens.
    let mut ui = window(None, SIZE);
    assert!(button(&mut ui).is_none());
    assert_eq!(ui.document()["update"], json!({ "state": "none", "checks": "off", "enabled": true }));
    open_workspace(&mut ui);
    assert!(button(&mut ui).is_none());
    // A session that checked and found this copy the newest.
    let mut ui = window(Some(updates("0.3.0")), SIZE);
    ui.until("the check", |ui| {
        !ui.harness.state().session().busy() && ui.harness.state().session().next_update_check().is_some_and(|d| d > Duration::from_secs(60))
    });
    ui.frame();
    assert!(button(&mut ui).is_none());
    assert!(ui.tag("update-retry").is_none());
    assert!(!ui.texts().iter().any(|(_, g)| g.text().contains("DOWNLOAD") || g.text().contains("UPDATE")));
    assert!(ui.toast().is_none(), "the check says nothing");
}

#[test]
fn download_appears_at_the_bars_right_end_on_both_screens() {
    let mut ui = window(Some(updates("0.3.1")), SIZE);
    ui.until("the button", |ui| button(ui).is_some());
    for screen in ["connections", "workspace"] {
        if screen == "workspace" {
            open_workspace(&mut ui);
        }
        assert_eq!(ui.inspect()["screen"], screen);
        let (rect, value, enabled) = button(&mut ui).unwrap();
        assert_eq!(value, json!({ "state": "download", "label": "Download 0.3.1" }), "{screen}");
        assert!(enabled);
        assert_eq!(words_in(&ui, rect), ["DOWNLOAD 0.3.1"], "{screen}");
        assert!((rect.right() - right_end(SIZE.x)).abs() <= 0.5, "{screen}: 12 from the bar's right end: {rect:?}");
        assert!(
            (rect.height() - 24.0).abs() <= 0.5 && rect.top() >= MARGIN && rect.bottom() <= MARGIN + 30.0,
            "{screen}: a 24 box in the 30 bar: {rect:?}"
        );
        let titles = right_of(&mut ui, "menu-About");
        assert!(right_of(&mut ui, "menu-Query") < titles, "{screen}: About is the last title");
        assert!(rect.left() >= titles + 12.0, "{screen}: clear of the titles");
        assert!(ui.tag("update-retry").is_none());
    }
    assert_eq!(ui.document()["update"]["action"], json!({ "type": "openPage", "url": PAGE }));
    assert!(ui.toast().is_none());
}

#[test]
fn a_click_opens_the_releases_page() {
    // A hundredth of a second a frame, so that presses a few frames apart are close in time.
    let mut ui = Ui::window(Setup { size: SIZE, updates: Some(updates("0.3.1")), step: Some(0.01), ..Setup::default() });
    ui.until("the button", |ui| button(ui).is_some());
    assert_eq!(ui.inspect()["openedUrl"], json!(null));
    // The command hands the page back and opens nothing.
    assert_eq!(ui.execute("app.update", json!({})), json!({ "action": "openPage", "url": PAGE }));
    ui.frame();
    assert!(ui.opened.is_empty());
    assert_eq!(ui.inspect()["openedUrl"], json!(null));
    // The button opens it.
    ui.click("update-button");
    ui.frame();
    assert_eq!(ui.opened, [PAGE]);
    assert_eq!(ui.inspect()["openedUrl"], PAGE);
    assert_eq!(button(&mut ui).unwrap().1["state"], "download", "the offer stays");
    assert!(ui.toast().is_none());
    // A press this soon after is let go (a key held down is many presses a second)...
    ui.focus("update-button");
    ui.key("Enter");
    ui.click("update-button");
    ui.frame();
    assert_eq!(ui.opened, [PAGE]);
    // ...and so is each press a second after the one before it, however long that goes on...
    for _ in 0..3 {
        let pressed = ui.clock();
        while ui.clock() - pressed < 1.0 {
            ui.frame();
        }
        ui.key("Enter");
        ui.frame();
        assert_eq!(ui.opened, [PAGE]);
    }
    // ...and two seconds after the last press the keyboard presses it too.
    let pressed = ui.clock();
    while ui.clock() - pressed < 2.0 {
        ui.frame();
    }
    ui.key("Enter");
    ui.frame();
    assert_eq!(ui.opened, [PAGE, PAGE]);
    assert!(ui.toast().is_none());
}

/// With the app's clipboard in memory (an isolated run) nothing leaves the app: the page is not
/// opened, and `ui.inspect` says which it would have been.
#[test]
fn a_click_in_an_isolated_window_opens_nothing() {
    let mut ui = Ui::window(Setup {
        size: SIZE,
        updates: Some(updates("0.3.1")),
        app: Some(Box::new(|session, rx| DbeeApp::new(session, Some(rx)).with_clipboard(Clipboard::Memory))),
        ..Setup::default()
    });
    ui.until("the button", |ui| button(ui).is_some());
    ui.click("update-button");
    ui.frame();
    assert!(ui.opened.is_empty());
    assert_eq!(ui.inspect()["openedUrl"], PAGE);
}

/// A page that does not open says so and why, and leaves its address on the clipboard: at once
/// where the opener does not start, and in a later frame where it started and then ended in
/// failure.
#[test]
fn a_page_that_does_not_open_says_so() {
    let said = |why: &str| format!("The browser did not open: {why}. The page's address is on the clipboard: {PAGE}.");
    let clicked = |browser: Browser| {
        let mut ui = Ui::window(Setup { size: SIZE, updates: Some(updates("0.3.1")), browser: Some(browser), ..Setup::default() });
        ui.until("the button", |ui| button(ui).is_some());
        ui.click("update-button");
        ui.frame();
        ui
    };
    let mut ui = clicked(Arc::new(|_, _| Err("`xdg-open` did not start: No such file or directory".into())));
    assert_eq!(ui.value("notice"), said("`xdg-open` did not start: No such file or directory"));
    assert_eq!(ui.copied().as_deref(), Some(PAGE));
    assert_eq!(button(&mut ui).unwrap().1["state"], "download", "the offer stays");
    assert_eq!(ui.inspect()["openedUrl"], PAGE, "the page it was asked to open");

    // The opener started: nothing is said until it ends in failure.
    let handed: Arc<Mutex<Option<LateFailure>>> = Arc::default();
    let keep = Arc::clone(&handed);
    let mut ui = clicked(Arc::new(move |_, failed| {
        *keep.lock().unwrap() = Some(failed);
        Ok(())
    }));
    assert!(ui.tag("notice").is_none(), "{:?}", ui.tag("notice"));
    assert!(ui.copied().is_none());
    let failed = handed.lock().unwrap().take().expect("the browser was handed the page");
    failed("`xdg-open` ended with exit status: 4".into());
    ui.frame();
    assert_eq!(ui.value("notice"), said("`xdg-open` ended with exit status: 4"));
    assert_eq!(ui.copied().as_deref(), Some(PAGE));

    // A failure whose frame comes seconds late (a window that was minimized) is let go: the
    // clipboard may have moved on.
    let handed: Arc<Mutex<Option<LateFailure>>> = Arc::default();
    let keep = Arc::clone(&handed);
    let mut ui = clicked(Arc::new(move |_, failed| {
        *keep.lock().unwrap() = Some(failed);
        Ok(())
    }));
    let failed = handed.lock().unwrap().take().expect("the browser was handed the page");
    failed("`xdg-open` ended with exit status: 4".into());
    std::thread::sleep(Duration::from_millis(3_100));
    ui.frame();
    assert!(ui.tag("notice").is_none(), "{:?}", ui.tag("notice"));
    assert!(ui.copied().is_none());
}

#[test]
fn an_install_shows_update_updating_and_restart() {
    let (installer, end) = FakeInstall::new();
    let mut ui = window(Some(Updates { installer: Some(installer), ..updates("0.4.0") }), SIZE);
    ui.until("the button", |ui| button(ui).is_some());
    let (rect, value, enabled) = button(&mut ui).unwrap();
    assert_eq!(value, json!({ "state": "update", "label": "Update 0.3.0 → 0.4.0" }));
    assert!(enabled);
    assert_eq!(words_in(&ui, rect), ["UPDATE 0.3.0 → 0.4.0"]);
    assert!((rect.right() - right_end(SIZE.x)).abs() <= 0.5);

    ui.click("update-button");
    ui.until("the percent", |ui| button(ui).is_some_and(|(_, value, _)| value["label"] == "Updating 42%"));
    let (rect, value, enabled) = button(&mut ui).unwrap();
    assert_eq!(value, json!({ "state": "updating", "label": "Updating 42%" }));
    assert!(!enabled, "no button while it installs");
    assert_eq!(words_in(&ui, rect), ["UPDATING 42%"]);
    assert!((rect.right() - right_end(SIZE.x)).abs() <= 0.5, "still 12 from the end");
    assert!(ui.opened.is_empty());

    end.send(Ok(())).unwrap();
    ui.until("the restart", |ui| button(ui).is_some_and(|(_, value, _)| value["state"] == "restart"));
    let (rect, value, enabled) = button(&mut ui).unwrap();
    assert_eq!(value, json!({ "state": "restart", "label": "Restart to update" }));
    assert!(enabled);
    assert_eq!(words_in(&ui, rect), ["RESTART TO UPDATE"]);
    assert!(ui.toast().is_none());
}

#[test]
fn a_failed_install_shows_update_failed_its_reason_and_retry() {
    let (installer, end) = FakeInstall::new();
    let mut ui = window(Some(Updates { installer: Some(installer), ..updates("0.4.0") }), SIZE);
    ui.until("the button", |ui| button(ui).is_some());
    ui.click("update-button");
    ui.until("the percent", |ui| button(ui).is_some_and(|(_, value, _)| value["label"] == "Updating 42%"));
    end.send(Err("the download's checksum is wrong".into())).unwrap();
    ui.until("the failure", |ui| button(ui).is_some_and(|(_, value, _)| value["state"] == "failed"));
    let reason = "the update could not be installed: the download's checksum is wrong";
    let (rect, value, enabled) = button(&mut ui).unwrap();
    assert_eq!(value, json!({ "state": "failed", "label": "Update failed", "reason": reason }));
    assert!(!enabled, "the words are no button");
    assert_eq!(words_in(&ui, rect), ["UPDATE FAILED"]);
    let danger = if ui.inspect()["theme"]["mode"] == "dark" { dbee_ui_egui::theme::DARK.danger } else { dbee_ui_egui::theme::LIGHT.danger };
    let said: Vec<_> =
        ui.shapes().into_iter().filter(|(_, shape)| matches!(shape, egui::Shape::Text(t) if t.galley.text() == "UPDATE FAILED")).collect();
    assert_eq!(text_colours(&said), [danger], "in the danger colour");
    let retry = ui.tag("update-retry").unwrap();
    assert_eq!(retry["value"], "Retry");
    let retry_right = right_of(&mut ui, "update-retry");
    assert!((retry_right - right_end(SIZE.x)).abs() <= 0.5, "RETRY ends 12 from the bar's end");
    assert!(retry["rect"][0].as_f64().unwrap() as f32 >= rect.right(), "RETRY after the words");
    assert!(ui.toast().is_none(), "the button says it, no toast");
    // The reason on hover.
    ui.rest(rect.center());
    assert!(ui.texts().iter().any(|(_, g)| g.text() == reason), "the reason on hover");
    ui.hover_away();
    // RETRY runs the install again.
    ui.click("update-retry");
    ui.until("the percent", |ui| button(ui).is_some_and(|(_, value, _)| value["label"] == "Updating 42%"));
    assert!(ui.tag("update-retry").is_none());
    end.send(Ok(())).unwrap();
    ui.until("the restart", |ui| button(ui).is_some_and(|(_, value, _)| value["state"] == "restart"));
}

/// A window too narrow for the titles and the button draws the titles alone; with room again
/// the button is back.
#[test]
fn a_narrow_window_keeps_the_titles_and_drops_the_button() {
    let (installer, _end) = FakeInstall::new();
    for (width, shown) in [(1100.0, true), (640.0, true), (300.0, false), (220.0, false)] {
        let mut ui = window(Some(Updates { installer: Some(installer.clone()), ..updates("0.4.0") }), egui::vec2(width, 420.0));
        ui.until("the offer", |ui| ui.document()["update"]["state"] == "available");
        ui.frame();
        let titles = right_of(&mut ui, "menu-About");
        match button(&mut ui) {
            Some((rect, ..)) => {
                assert!(shown, "{width}: drawn at {rect:?}");
                assert!(rect.left() >= titles + 12.0, "{width}: clear of the titles: {rect:?} after {titles}");
                assert!((rect.right() - right_end(width)).abs() <= 0.5, "{width}");
            }
            None => {
                assert!(!shown, "{width}: not drawn");
                assert!(!ui.texts().iter().any(|(_, g)| g.text().starts_with("UPDATE")), "{width}: none of its words either");
            }
        }
    }
}

/// This build's version, as the About menu names it.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Opens About from its title and draws its rows (a menu's first frame only sizes it).
fn open_about(ui: &mut Ui) {
    ui.click("menu-About");
    ui.frame();
    ui.frame();
}

/// Check for Updates as the open About menu draws it: whether it is on, and its reason when off.
fn check_entry(ui: &mut Ui) -> (bool, serde_json::Value) {
    let entry = ui.tag("menu-app.checkForUpdates").unwrap_or_else(|| panic!("About lists Check for Updates"));
    (entry.get("enabled").is_none(), entry["value"]["why"].clone())
}

/// Clicks About ▸ Check for Updates, waits for the toast it ends in, and returns its words.
fn check_from_about(ui: &mut Ui) -> String {
    open_about(ui);
    ui.click("menu-app.checkForUpdates");
    ui.until("the check's toast", |ui| ui.tag("notice").is_some());
    ui.value("notice").as_str().unwrap_or_default().to_owned()
}

/// The toast is drawn as a success's (`ink`), or with `failed` as a failure's (`danger`).
fn assert_toast(ui: &mut Ui, failed: bool) {
    let t = dbee_ui_egui::theme::LIGHT;
    let (ground, fg, at) = if failed { (t.danger, t.on_danger, "a failure") } else { (t.ink, t.on_ink, "a success") };
    ui.toast().unwrap_or_else(|| panic!("the toast")).assert_in(ground, fg, at);
}

/// About, after Query, has no heading: Check for Updates is its first row, the running version
/// alone in one keycap at its right end, where a shortcut's keys go, and in its value as
/// `version`, never as its shortcut. On in a run that checks; off with its reason in one that
/// never does, the keycap faint as a disabled entry's keys are.
#[test]
fn about_offers_check_for_updates_with_the_version_in_a_keycap() {
    let t = dbee_ui_egui::theme::LIGHT;
    for (updates, why) in [(Some(by_hand(&FakeFetch::release("0.3.0"))), None), (None, Some("update checks are off in this run"))] {
        let at = if why.is_some() { "a run that never checks" } else { "a run that checks" };
        let mut ui = window(updates, SIZE);
        assert!(right_of(&mut ui, "menu-Query") < right_of(&mut ui, "menu-About"), "{at}: About after Query");
        open_about(&mut ui);
        assert!(ui.tag("menu-About-version").is_none(), "{at}: no heading");
        let mut value = json!({ "label": "Check for Updates", "shortcut": null, "version": VERSION });
        if let Some(why) = why {
            value["why"] = json!(why);
        }
        assert_eq!(ui.value("menu-app.checkForUpdates"), value, "{at}");
        assert_eq!(check_entry(&mut ui), (why.is_none(), why.map_or(json!(null), |w| json!(w))), "{at}");
        let entry = ui.drawn("menu-app.checkForUpdates");
        let shapes = ui.shapes();
        let frame = shapes.iter().enumerate().rev().find_map(|(n, (_, s))| match s {
            egui::Shape::Rect(r) if r.fill == t.raised && r.stroke.color == t.line && r.rect.contains_rect(entry) => Some((n, r.rect)),
            _ => None,
        });
        let (frame, menu) = frame.unwrap_or_else(|| panic!("{at}: the menu's frame round {entry:?}"));
        assert!((entry.top() - menu.top() - 5.0).abs() <= 0.5, "{at}: the first row, 4 inside the edge: {entry:?} in {menu:?}");
        // What the menu draws over the window, inside the entry.
        let on_entry: Vec<(egui::Rect, egui::Shape)> =
            shapes[frame + 1..].iter().filter(|(_, s)| entry.contains_rect(s.visual_bounding_rect())).cloned().collect();
        let caps: Vec<_> = on_entry
            .iter()
            .filter_map(|(_, s)| match s {
                egui::Shape::Rect(r) if r.stroke.width > 0.0 => Some(r),
                _ => None,
            })
            .collect();
        let [cap] = caps[..] else { panic!("{at}: one keycap in {entry:?}: {caps:?}") };
        let look = (cap.fill, cap.stroke, cap.corner_radius);
        assert_eq!(look, (t.raised, egui::Stroke::new(1.0, t.raised_line), egui::CornerRadius::same(2)), "{at}: a keycap's look");
        let (right, middle) = (entry.right() - cap.rect.right(), entry.center().y - cap.rect.center().y);
        assert!(
            (cap.rect.height() - 18.0).abs() <= 0.5 && (right - 8.0).abs() <= 0.5 && middle.abs() <= 0.5,
            "{at}: 18 tall, ending 8 in from the entry's right, as a shortcut's keys: {cap:?} in {entry:?}"
        );
        let words: Vec<String> = on_entry
            .iter()
            .filter_map(|(_, s)| match s {
                egui::Shape::Text(x) => Some(x.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        // A keycap draws in capitals.
        assert_eq!(words, ["Check for Updates".to_owned(), VERSION.to_uppercase()], "{at}: the label, then the version alone");
        let inside: Vec<_> =
            on_entry.iter().filter(|(_, s)| matches!(s, egui::Shape::Text(_)) && cap.rect.contains_rect(s.visual_bounding_rect())).cloned().collect();
        assert_eq!(
            text_colours(&inside),
            [if why.is_some() { t.text_faint } else { t.text_muted }],
            "{at}: the version in its keycap, as a key's colour"
        );
        if let Some(why) = why {
            ui.rest(entry.center());
            assert!(ui.texts().iter().any(|(_, g)| g.text() == why), "{at}: the reason on hover");
        } else {
            // Down on the open title lands on the entry.
            ui.key("Escape");
            ui.frame();
            ui.focus("menu-About");
            ui.key("Enter");
            ui.frame();
            ui.frame();
            ui.key("ArrowDown");
            ui.frame();
            assert!(ui.focused("menu-app.checkForUpdates"), "{at}: Down lands on the entry");
        }
    }
}

/// A check from About that finds a release this copy downloads names it and DOWNLOAD in a
/// success toast, and the button shows. The toast opens nothing; the button is the one place
/// that acts.
#[test]
fn a_check_from_about_that_finds_a_download_names_download() {
    let fetch = FakeFetch::release("0.3.1");
    let mut ui = window(Some(by_hand(&fetch)), SIZE);
    assert!(button(&mut ui).is_none());
    assert_eq!(check_from_about(&mut ui), "dbee 0.3.1 is available: DOWNLOAD opens its page.");
    assert_toast(&mut ui, false);
    let (rect, ..) = button(&mut ui).unwrap_or_else(|| panic!("the button"));
    assert_eq!(words_in(&ui, rect), ["DOWNLOAD 0.3.1"]);
    assert!(ui.opened.is_empty(), "the toast opens nothing");
}

/// A check from About that finds a release this copy installs names it and UPDATE.
#[test]
fn a_check_from_about_that_finds_an_install_names_update() {
    let (installer, _end) = FakeInstall::new();
    let fetch = FakeFetch::release("0.4.0");
    let mut ui = window(Some(Updates { installer: Some(installer), ..by_hand(&fetch) }), SIZE);
    assert_eq!(check_from_about(&mut ui), "dbee 0.4.0 is available: UPDATE installs it.");
    assert_toast(&mut ui, false);
    let (rect, ..) = button(&mut ui).unwrap_or_else(|| panic!("the button"));
    assert_eq!(words_in(&ui, rect), ["UPDATE 0.3.0 → 0.4.0"]);
}

/// A check from About that finds nothing newer names this copy's version as up to date, and the
/// button an earlier check showed goes.
#[test]
fn a_check_from_about_that_finds_nothing_newer_says_up_to_date() {
    let fetch = FakeFetch::release("0.3.1");
    let mut ui = window(Some(by_hand(&fetch)), SIZE);
    ui.execute("app.checkForUpdates", json!({}));
    ui.until("the button", |ui| button(ui).is_some());
    fetch.answers(Ok(manifest("0.3.0")));
    assert_eq!(check_from_about(&mut ui), "dbee 0.3.0 is up to date.");
    assert_toast(&mut ui, false);
    assert!(button(&mut ui).is_none(), "the offer is gone");
}

/// The same answer again shows the one toast and starts its time again: a second check that
/// answers near the end of the first toast's time keeps the toast shown past that end, for a
/// whole toast's time.
#[test]
fn the_same_answer_again_starts_the_toasts_time_again() {
    /// How long a result's toast shows, on egui's clock.
    const SHOWS: f64 = 4.0;
    let words = "dbee 0.3.1 is available: DOWNLOAD opens its page.";
    let (fetch, gate) = FakeFetch::gated("0.3.1");
    let mut ui = Ui::window(Setup { size: SIZE, updates: Some(by_hand(&fetch)), step: Some(0.05), ..Setup::default() });
    gate.send(()).unwrap();
    open_about(&mut ui);
    ui.click("menu-app.checkForUpdates");
    // The frame that first draws the toast starts its time.
    ui.until("the first answer's toast", |ui| ui.harness.state().tags().rect("notice").is_some());
    let first_end = ui.clock() + SHOWS;
    // The second check waits at the gate while the toast's time runs on to near its end.
    open_about(&mut ui);
    ui.click("menu-app.checkForUpdates");
    while ui.clock() < first_end - 0.5 {
        ui.frame();
    }
    assert_eq!(ui.value("notice"), words);
    // Its answer comes in with egui's clock standing still, however long the job takes.
    let answered = ui.clock();
    ui.harness.input_mut().time = Some(answered);
    gate.send(()).unwrap();
    ui.until("the second answer", |ui| !ui.harness.state().session().running("app.checkForUpdates"));
    ui.harness.input_mut().time = None;
    while ui.clock() < first_end + 0.5 {
        ui.frame();
    }
    assert_eq!(ui.value("notice"), words, "shown past the first answer's end");
    assert!(ui.tag("notice-2").is_none(), "one toast");
    while ui.clock() < answered + SHOWS + 0.5 {
        ui.frame();
    }
    assert!(ui.tag("notice").is_none(), "gone a toast's time after the second answer");
}

/// A check from About that finds a newer release while an install runs names the release alone:
/// the button keeps showing the install.
#[test]
fn a_check_from_about_during_an_install_names_the_release_and_leaves_the_button() {
    let (installer, end) = FakeInstall::new();
    let fetch = FakeFetch::release("0.4.0");
    let mut ui = window(Some(Updates { installer: Some(installer), ..by_hand(&fetch) }), SIZE);
    ui.execute("app.checkForUpdates", json!({}));
    ui.until("the button", |ui| button(ui).is_some());
    ui.click("update-button");
    ui.until("the percent", |ui| button(ui).is_some_and(|(_, value, _)| value["label"] == "Updating 42%"));
    fetch.answers(Ok(manifest("0.4.1")));
    assert_eq!(check_from_about(&mut ui), "dbee 0.4.1 is available.");
    assert_toast(&mut ui, false);
    assert_eq!(button(&mut ui).unwrap_or_else(|| panic!("the button")).1["label"], "Updating 42%", "the button stays as it is");
    end.send(Ok(())).unwrap();
}

/// A check from About that fails says why in a failure toast and leaves the offer an earlier check
/// found. A check over the control channel answers its caller and shows nothing.
#[test]
fn a_failed_check_from_about_says_why_and_keeps_the_offer() {
    let fetch = FakeFetch::release("0.3.1");
    let mut ui = window(Some(by_hand(&fetch)), SIZE);
    assert_eq!(ui.execute("app.checkForUpdates", json!({}))["available"], true);
    ui.until("the button", |ui| button(ui).is_some());
    ui.frame();
    assert!(ui.tag("notice").is_none(), "the control channel's check says nothing in the window");
    fetch.answers(Err(UpdateError::Fetch("it took too long".into())));
    assert_eq!(check_from_about(&mut ui), "The update check could not reach the releases: it took too long.");
    assert_toast(&mut ui, true);
    assert_eq!(
        button(&mut ui).unwrap_or_else(|| panic!("the button")).1,
        json!({ "state": "download", "label": "Download 0.3.1" }),
        "the offer stays"
    );
}

/// While a check runs the entry is off, with the engine's reason on hover, and nothing is said
/// until the answer comes; then the entry is on again.
#[test]
fn check_for_updates_is_off_while_a_check_runs() {
    let (fetch, gate) = FakeFetch::gated("0.3.1");
    let mut ui = window(Some(by_hand(&fetch)), SIZE);
    open_about(&mut ui);
    assert_eq!(check_entry(&mut ui), (true, json!(null)));
    ui.click("menu-app.checkForUpdates");
    ui.frame();
    assert!(ui.tag("menu-app.checkForUpdates").is_none(), "the menu closes on the click");
    open_about(&mut ui);
    assert_eq!(check_entry(&mut ui), (false, json!("an update check is running")));
    ui.rest(ui.drawn("menu-app.checkForUpdates").center());
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "an update check is running"), "the reason on hover");
    assert!(ui.tag("notice").is_none(), "nothing is said meanwhile");
    ui.key("Escape");
    ui.frame();
    gate.send(()).unwrap();
    ui.until("the answer", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), "dbee 0.3.1 is available: DOWNLOAD opens its page.");
    open_about(&mut ui);
    assert_eq!(check_entry(&mut ui), (true, json!(null)), "on again once the answer is in");
}

/// The automatic check switches the entry off too while it runs, with the same reason.
#[test]
fn check_for_updates_is_off_while_the_automatic_check_runs() {
    let (fetch, gate) = FakeFetch::gated("0.3.0");
    let mut ui = window(Some(Updates { fetch: fetch.clone(), ..updates("0.3.0") }), SIZE);
    ui.until("the automatic check", |ui| ui.harness.state().session().running("app.checkForUpdates"));
    open_about(&mut ui);
    assert_eq!(check_entry(&mut ui), (false, json!("an update check is running")));
    ui.key("Escape");
    ui.frame();
    gate.send(()).unwrap();
    ui.until("the answer", |ui| !ui.harness.state().session().running("app.checkForUpdates"));
    open_about(&mut ui);
    assert_eq!(check_entry(&mut ui), (true, json!(null)), "on again once the answer is in");
}
