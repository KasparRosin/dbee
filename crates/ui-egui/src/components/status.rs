//! The status bar along the window's bottom (`status bar`), with the connection's block
//! (`status/connection`) and one activity at its right (`status/activity`).
//!
//! From the left: the connection's name on a block of its colour, under an edge of that colour
//! along the bar's top (a connection with no colour keeps a quiet bar: a `line` edge and the name
//! in `text`); then the facts in grey: the connection's address as typed, the server's version as
//! written, the link's security while it is weaker than fully checked, and READ-ONLY; then SAVE
//! CONNECTION while the saved list doesn't hold the connection. At the right end, what the screen
//! puts there (nothing today: the value panel's toggle moved into the tabs' bars), and before it
//! one activity.
//!
//! When the bar is too narrow, the facts give way in this order: the server version, the link's
//! security, the address (a file's path is first cut in the middle, and reads whole on hover),
//! READ-ONLY; then the name is cut (whole on hover). SAVE CONNECTION, the activity and its button
//! stay. The activity takes at most what is left once the block keeps a few letters: a job's name
//! is cut with `…` past that, and its words read whole on hover; a transfer's object goes, then
//! its share.
//!
//! A transfer (EXPORTING, IMPORTING) reads: its icon and word, its share (`12 OF 48`, `41%`), the
//! object it works on as the engine names it, or the words of the step it is in (COMMITTING,
//! SWAPPING TABLES, UNDOING, CLEANING UP), its timer, then CANCEL. CANCEL is off while it commits,
//! saying why on hover, and absent while it undoes; once a cancel is under way, it becomes the
//! grey fact STOPPING, which never blocks the window. Its word reads, on hover, the whole sentence
//! the screen gives.
//!
//! A bar is a view: it takes what to show and says what was clicked ([`Shown`]); the screen tags
//! what it drew and acts.

use std::sync::Arc;
use std::time::Duration;

use dbee_config::ConnectionColor;
use egui::text::{LayoutJob, TextWrapping};
use egui::{Align, Color32, CornerRadius, Galley, Id, Layout, Rect, Response, Sense, Ui, UiBuilder, WidgetInfo, WidgetType, pos2, vec2};

use super::button::TextButton;
use super::icon::Icon;
use super::tooltip::Hint;
use crate::theme::size::{
    SLIM_BAR_H, STATUS_AFTER_BLOCK, STATUS_BLOCK_H, STATUS_BLOCK_PAD_X, STATUS_EDGE, STATUS_FACT_GAP, STATUS_GAP, STATUS_NAME_MAX, STATUS_PAD_X,
    TEXT_BUTTON_PAD_X, TRANSACTION_MARK,
};
use crate::theme::{Text, Tokens, Words, connection_color, on_connection_color, tokens};

/// A connection with no colour: a `line` edge this thick.
const QUIET_EDGE: f32 = 1.0;
/// The facts by place, left to right: the address first.
const ADDRESS: usize = 0;
/// The order the facts give way in: the server version, the link's security, the address,
/// READ-ONLY.
const GIVE_WAY: [usize; 4] = [1, 2, ADDRESS, 3];
/// A path cut in the middle keeps at least this many letters at either end, or goes.
const CUT_KEEP: usize = 6;
/// The connection's name keeps at least this many letters when a long activity takes the room.
const NAME_KEEP: usize = 4;

/// The connection the bar is about: its name and its colour.
#[derive(Clone, Copy, Debug)]
pub struct Connection<'a> {
    pub name: &'a str,
    pub colour: ConnectionColor,
    /// The user gave the name, so it may be drawn in capitals; a name dbee made from the user,
    /// host, database or file is drawn as written.
    pub own: bool,
}

/// Where the connection goes, as typed in its form; drawn as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    /// `user@host:port/database`, and through a tunnel ` via ` its SSH host: it goes whole when
    /// short of room.
    Server(String),
    /// A file's path: cut in the middle when short of room, whole on hover.
    File(String),
}

impl Address {
    pub fn text(&self) -> &str {
        match self {
            Address::Server(s) | Address::File(s) => s,
        }
    }
}

/// The facts after the name.
#[derive(Clone, Copy, Debug, Default)]
pub struct Facts<'a> {
    pub address: Option<&'a Address>,
    /// The server's product and version, as it reports them.
    pub server: Option<&'a str>,
    /// What protects the link, and its longer text for the hover, while it is weaker than fully
    /// checked.
    pub link: Option<(&'a str, &'a str)>,
    pub read_only: bool,
    /// The saved list doesn't hold the connection: SAVE CONNECTION.
    pub unsaved: bool,
}

/// What goes on in the background: one at a time, at the bar's right.
#[derive(Clone, Debug, PartialEq)]
pub enum Activity {
    /// The connection's session has a transaction open (or failed, waiting for a ROLLBACK).
    InTransaction,
    /// The connection is lost: RECONNECT.
    Disconnected,
    /// A reconnect runs: the words at once, the timer once it has gone 300 ms (`None` before).
    Reconnecting { elapsed: Option<Duration> },
    /// A transfer that writes a file.
    Exporting(Transfer),
    /// A transfer that reads one.
    Importing(Transfer),
    /// What runs, for `elapsed` so far, and whether it can be cancelled: CANCEL. The window shows
    /// a job only once it has gone 300 ms, so it always has its timer.
    Job { text: Words, elapsed: Duration, cancel: bool },
}

/// A transfer, as the footer says it: [`Activity::Exporting`] or [`Activity::Importing`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transfer {
    /// How long it has run, once it has gone 300 ms (`None` before: no timer yet).
    pub elapsed: Option<Duration>,
    /// How far it is, when that is known.
    pub share: Option<Share>,
    /// What it works on now, as the engine names it (`public.orders`, a statement's first words),
    /// drawn as written, while there is no `step`. A table's own transfer has none.
    pub object: Option<String>,
    /// The step it is in, worded in the object's place.
    pub step: Option<Step>,
    /// A cancel is under way: STOPPING in CANCEL's place until it ends.
    pub stopping: bool,
    /// The whole sentence its word reads on hover: `Exporting `shop` to `shop.dump` …`; none when
    /// empty.
    pub sentence: String,
    /// What the step's words read on hover (`Putting `app-db-1` back as it was.`); none when
    /// empty.
    pub step_hover: String,
}

/// How far a transfer is: items counted (`12 OF 48`) or a share of the whole (`41%`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Share {
    Items {
        done: u64,
        total: u64,
    },
    /// From 0 to 1.
    Part(f32),
}

impl Share {
    /// Its words as written, before `label` puts them in capitals: `12 of 48`, `41%` (whole per
    /// cents, rounded down, so it says 100% only when done).
    pub fn words(&self) -> String {
        match *self {
            Share::Items { done, total } => format!("{done} of {total}"),
            Share::Part(part) => {
                let part = if part.is_finite() { part.clamp(0.0, 1.0) } else { 0.0 };
                format!("{}%", (part * 100.0).floor() as u32)
            }
        }
    }
}

/// The step a transfer is in, as the engine names it (its `step`); the footer words it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The COMMIT: it can't be stopped now, so CANCEL is off.
    Committing,
    /// MySQL / MariaDB's swap: CANCEL stays on (a cancel now is an undo).
    Swapping,
    /// A MySQL undo: no CANCEL (STOPPING after a cancel).
    Undoing,
    /// Helper databases being dropped: CANCEL stays on.
    Cleaning,
}

impl Step {
    /// The engine's code for it, as tagged.
    pub fn code(self) -> &'static str {
        match self {
            Step::Committing => "committing",
            Step::Swapping => "swapping",
            Step::Undoing => "undoing",
            Step::Cleaning => "cleaning",
        }
    }

    /// Its words in the footer, before `label` puts them in capitals.
    pub fn words(self) -> &'static str {
        match self {
            Step::Committing => "committing",
            Step::Swapping => "swapping tables",
            Step::Undoing => "undoing",
            Step::Cleaning => "cleaning up",
        }
    }
}

/// CANCEL's hover while an import commits.
pub const COMMITTING_IMPORT: &str = "Nearly done: the import is being committed.";
/// The same while an export finishes its file.
pub const COMMITTING_EXPORT: &str = "Nearly done: the export is being finished.";

/// What a click in the bar asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    SaveConnection,
    Reconnect,
    Cancel,
    /// A click on a transfer's word (EXPORTING, IMPORTING): show where it runs from.
    ShowTransfer,
}

/// The bar as drawn: each part shown, and what a click asked for.
pub struct Shown {
    pub connection: Response,
    pub address: Option<Response>,
    pub server: Option<Response>,
    pub link: Option<Response>,
    pub read_only: Option<Response>,
    pub save: Option<Response>,
    /// The activity's words.
    pub activity: Option<Response>,
    /// Its timer, when one is drawn.
    pub timer: Option<Response>,
    /// Its button: RECONNECT or CANCEL.
    pub button: Option<Response>,
    /// A transfer's share, its object (or `committing`) and STOPPING, when drawn.
    pub share: Option<Response>,
    pub object: Option<Response>,
    pub step: Option<Response>,
    pub stopping: Option<Response>,
    pub act: Option<Act>,
}

/// One text of a bar: laid out, with what it reads as written.
pub(super) struct Piece {
    pub(super) galley: Arc<Galley>,
    says: String,
    /// The letter spacing egui puts after the last letter too; the words' width counts none there.
    trail: f32,
}

impl Piece {
    pub(super) fn new(ui: &Ui, job: LayoutJob, says: impl Into<String>) -> Piece {
        let trail = job.sections.last().map_or(0.0, |s| s.format.extra_letter_spacing);
        Piece { galley: ui.painter().layout_job(job), says: says.into(), trail }
    }

    pub(super) fn width(&self) -> f32 {
        self.galley.size().x - self.trail
    }

    /// What it reads out as.
    pub(super) fn says(&self) -> &str {
        &self.says
    }
}

/// The bar, [`SLIM_BAR_H`] tall and as wide as `ui`: `connection`, its `facts`, then `activity` and
/// what `right` draws at the right end.
pub fn bar(ui: &mut Ui, connection: &Connection<'_>, facts: &Facts<'_>, activity: Option<&Activity>, right: impl FnOnce(&mut Ui)) -> Shown {
    let t = tokens(ui.ctx());
    let id = ui.id().with("dbee-status");
    let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), SLIM_BAR_H), Sense::hover());
    let colour = connection_color(connection.colour).zip(on_connection_color(connection.colour));
    let edge = if colour.is_some() { STATUS_EDGE } else { QUIET_EDGE };
    let p = ui.painter();
    p.rect_filled(bar, CornerRadius::ZERO, t.bg);
    p.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width(), edge)), CornerRadius::ZERO, colour.map_or(t.line, |(fill, _)| fill));
    // What is under the edge: everything is centred in it.
    let under = Rect::from_min_max(pos2(bar.left(), bar.top() + edge), bar.max);
    let mid = under.center().y;

    // The right end first: what stays there, then the activity before it.
    let end = Rect::from_min_max(under.min, pos2(under.right() - STATUS_PAD_X, under.bottom()));
    let drawn = ui.scope_builder(UiBuilder::new().max_rect(end).layout(Layout::right_to_left(Align::Center)), right).response.rect;
    let mut x = if drawn.width() > 0.0 { drawn.left() - STATUS_GAP } else { end.right() };

    // The left's pieces, laid out first: the activity leaves the block its fewest letters.
    let (text_colour, block_fill) = match colour {
        Some((fill, on)) => (on, Some(fill)),
        None => (t.text, None),
    };
    let named = |name: &str| if connection.own { Text::Label.job(name, text_colour) } else { Text::Label.job_as_written(name, text_colour) };
    let name_job = |width: f32| {
        let mut job = named(connection.name);
        job.wrap = TextWrapping::truncate_at_width(width.max(1.0));
        job
    };
    let mut name = Piece::new(ui, name_job(STATUS_NAME_MAX), connection.name);
    let address = facts.address.map(|a| Piece::new(ui, Text::Data.job_as_written(a.text(), t.text_muted), a.text()));
    let server = facts.server.map(|s| Piece::new(ui, Text::Data.job_as_written(s, t.text_muted), s));
    let link = facts.link.map(|(words, _)| Piece::new(ui, Text::Label.job(words, t.text_muted), words));
    let read_only = facts.read_only.then(|| Piece::new(ui, Text::Label.job("Read-only", t.text_muted), "Read-only"));
    let save = facts.unsaved.then(|| TextButton::new("Save connection"));
    let save_w = save.as_ref().map_or(0.0, |b| b.width(ui));
    // Left to right: the address, the server version, the link's security, READ-ONLY.
    let mut pieces = [address, server, link, read_only];
    let mut kept = pieces.each_ref().map(Option::is_some);
    // The block, 20, the facts 12 apart, then 8 and SAVE CONNECTION.
    let used = |pieces: &[Option<Piece>; 4], kept: &[bool; 4], name_w: f32| {
        let facts: Vec<f32> = pieces.iter().zip(kept).filter(|(_, k)| **k).map(|(p, _)| p.as_ref().map_or(0.0, Piece::width)).collect();
        let facts_w = facts.iter().sum::<f32>() + STATUS_FACT_GAP * facts.len().saturating_sub(1) as f32;
        let save_w = if save_w > 0.0 && !facts.is_empty() { STATUS_GAP + save_w } else { save_w };
        name_w + 2.0 * STATUS_BLOCK_PAD_X + STATUS_AFTER_BLOCK + facts_w + save_w
    };

    // The activity, in the room left once the block keeps its fewest letters and SAVE CONNECTION
    // stays.
    let mut drawn_activity = None;
    let mut act = None;
    if let Some(activity) = activity {
        let fewest: String = connection.name.chars().take(NAME_KEEP).chain(['…']).collect();
        let fewest_w = Piece::new(ui, named(&fewest), "").width().min(name.width());
        let most = x - under.left() - used(&pieces, &[false; 4], fewest_w) - STATUS_GAP;
        let whole = x - under.left() - used(&pieces, &[false; 4], name.width()) - STATUS_GAP;
        let drawn = show_activity(ui, t, id, activity, x, (whole, most), mid);
        if drawn.button.as_ref().is_some_and(Response::clicked) {
            act = drawn.asked;
        } else if matches!(activity, Activity::Exporting(_) | Activity::Importing(_)) && drawn.words.as_ref().is_some_and(Response::clicked) {
            act = Some(Act::ShowTransfer);
        }
        x = drawn.left - STATUS_GAP;
        drawn_activity = Some(drawn);
    }
    let room = x - under.left();
    // The facts give way one by one (a path is cut first), then the name is cut.
    let data = |text: &str| Piece::new(ui, Text::Data.job_as_written(text, t.text_muted), text);
    let mut cut = false;
    for i in GIVE_WAY {
        let over = used(&pieces, &kept, name.width()) - room;
        if over <= 0.0 {
            break;
        }
        if let (Some(Address::File(path)), Some(whole)) = (facts.address.filter(|_| i == ADDRESS), &pieces[ADDRESS])
            && let Some(shorter) = cut_middle(path, |cut| data(cut).width() <= whole.width() - over)
        {
            pieces[ADDRESS] = Some(Piece::new(ui, Text::Data.job_as_written(&shorter, t.text_muted), path.as_str()));
            cut = true;
            continue;
        }
        kept[i] = false;
    }
    let over = used(&pieces, &kept, name.width()) - room;
    if over > 0.0 {
        name = Piece::new(ui, name_job(name.width() - over), connection.name);
    }

    let block = Rect::from_min_size(pos2(under.left(), mid - STATUS_BLOCK_H / 2.0), vec2(name.width() + 2.0 * STATUS_BLOCK_PAD_X, STATUS_BLOCK_H));
    if let Some(fill) = block_fill {
        ui.painter().rect_filled(block, CornerRadius::ZERO, fill);
    }
    let shown_connection = piece(ui, id.with("connection"), &name, pos2(block.left() + STATUS_BLOCK_PAD_X, mid), text_colour);
    let shown_connection = if name.galley.elided { shown_connection.hint(connection.name) } else { shown_connection };
    let mut x = block.right() + STATUS_AFTER_BLOCK;
    let mut any = false;
    let mut fact = |f: Option<Piece>, keep: bool, salt: &str| {
        f.filter(|_| keep).map(|f| {
            if any {
                x += STATUS_FACT_GAP;
            }
            let r = piece(ui, id.with(salt), &f, pos2(x, mid), t.text_muted);
            x += f.width();
            any = true;
            r
        })
    };
    let [address, server, link, read_only] = pieces;
    let address = fact(address, kept[ADDRESS], "address");
    let server = fact(server, kept[1], "server");
    let link = fact(link, kept[2], "link");
    let read_only = fact(read_only, kept[3], "read-only");
    let address = address.map(|r| match facts.address {
        Some(whole) if cut => r.hint(whole.text()),
        _ => r,
    });
    let link = link.zip(facts.link).map(|(r, (_, hover))| r.hint(hover));
    if any {
        x += STATUS_GAP;
    }
    let save = save.map(|b| {
        let r = ui.put(Rect::from_min_size(pos2(x, mid - STATUS_BLOCK_H / 2.0), vec2(save_w, STATUS_BLOCK_H)), b);
        if r.clicked() {
            act = Some(Act::SaveConnection);
        }
        r
    });
    let ActivityDrawn { words, timer, button, share, object, step, stopping, .. } = drawn_activity.unwrap_or_default();
    Shown { connection: shown_connection, address, server, link, read_only, save, activity: words, timer, button, share, object, step, stopping, act }
}

/// Draws `piece` from `left`, centred on `mid`, in `colour`; it answers to hover as a label.
pub(super) fn piece(ui: &Ui, id: Id, piece: &Piece, at: egui::Pos2, colour: Color32) -> Response {
    let rect = Rect::from_min_size(pos2(at.x, at.y - piece.galley.size().y / 2.0), piece.galley.size());
    if !piece.galley.text().is_empty() {
        ui.painter().galley(rect.min, Arc::clone(&piece.galley), colour);
    }
    let r = ui.interact(rect, id, Sense::hover());
    let says = piece.says.clone();
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, says.clone()));
    r
}

/// A file's path, `whole`, cut in the middle with `…`: the most letters for which `fits` holds.
/// First its folders are cut, as many letters kept from its start as from its end, but the end
/// keeps the file's name (with the `/` before it) whole while the start keeps [`CUT_KEEP`]. Past
/// that the folders go: the name alone, then the name cut in its own middle. `None` when that
/// would keep fewer than [`CUT_KEEP`] at either end. The status bar's address and a connection
/// row's line and the connection form's file boxes cut a path so.
pub(crate) fn cut_middle(whole: &str, fits: impl Fn(&str) -> bool) -> Option<String> {
    let letters: Vec<char> = whole.chars().collect();
    // Where the file's name starts, after its folder's mark.
    let start = letters.iter().rposition(|c| matches!(c, '/' | '\\')).map_or(0, |i| i + 1);
    let name = letters.get(start..).unwrap_or_default();
    // `letters` cut to `keep` of them, `tail` from the end, with `…` between.
    let cut = |letters: &[char], keep: usize, tail: usize| -> String {
        letters.iter().take(keep.saturating_sub(tail)).chain(['…'].iter()).chain(letters.iter().skip(letters.len().saturating_sub(tail))).collect()
    };
    // The most letters in `lo..=hi` that `fits` takes, by their cut; a cut is only as wide as the
    // letters it keeps.
    let most = |lo: usize, hi: usize, cut: &dyn Fn(usize) -> String| -> Option<String> {
        if lo > hi || !fits(&cut(lo)) {
            return None;
        }
        let (mut lo, mut hi) = (lo, hi);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if fits(&cut(mid)) { lo = mid } else { hi = mid - 1 }
        }
        Some(cut(lo))
    };
    // The folders cut, the name whole with its mark.
    let marked = letters.len() - start.saturating_sub(1);
    let folders = (start > 0)
        .then(|| most(CUT_KEEP + marked, letters.len().saturating_sub(1), &|keep| cut(&letters, keep, (keep - keep / 2).max(marked))))
        .flatten();
    // The name alone, then cut in its own middle, its start keeping the odd letter.
    folders.or_else(|| {
        let alone: String = name.iter().collect();
        if start > 0 && fits(&alone) {
            return Some(alone);
        }
        most(2 * CUT_KEEP, name.len().checked_sub(1)?, &|keep| cut(name, keep, keep / 2))
    })
}

/// The timer's words: minutes, seconds and tenths, `00:04.1`.
pub fn timer(elapsed: Duration) -> String {
    let tenths = elapsed.as_millis() / 100;
    format!("{:02}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

/// An activity as drawn: its words, its timer, its button and what a click on that asks for, a
/// transfer's share, object and STOPPING, and where it starts.
#[derive(Default)]
struct ActivityDrawn {
    words: Option<Response>,
    timer: Option<Response>,
    button: Option<Response>,
    asked: Option<Act>,
    share: Option<Response>,
    object: Option<Response>,
    step: Option<Response>,
    stopping: Option<Response>,
    left: f32,
}

/// Draws `activity` ending at `right`, centred on `mid`, in `room`: the most it may take with the
/// connection's name whole, and once the name is cut to its fewest letters. A job wider than the
/// second has its name cut, and reads whole on hover; a transfer leaves out its object, then its
/// share, before the connection's name is cut.
fn show_activity(ui: &mut Ui, t: &Tokens, id: Id, activity: &Activity, right: f32, room: (f32, f32), mid: f32) -> ActivityDrawn {
    let (whole, most) = room;
    // Each part, left to right: a mark, words, a timer, a fact, a button; with the gap before each.
    // No timer yet takes no room.
    enum Part<'w> {
        Mark,
        Icon(Icon),
        Words(Piece, Color32),
        Timer(Piece),
        /// A grey fact (a transfer's share, its object or step), its tag's salt and its hover.
        Fact(Piece, &'static str, Option<&'w str>),
        /// STOPPING in CANCEL's place: its words end where CANCEL's did, 10 in from the slot's end.
        Stopping(Piece),
        /// Its label, what a click asks for, and why it is off (`None`: on).
        Button(&'static str, Act, Option<&'static str>),
    }
    fn width_of(ui: &Ui, part: &Part<'_>) -> f32 {
        match part {
            Part::Mark => TRANSACTION_MARK,
            Part::Icon(icon) => icon.size().x,
            Part::Words(p, _) | Part::Timer(p) | Part::Fact(p, _, _) => p.width(),
            Part::Stopping(p) => p.width() + 2.0 * TEXT_BUTTON_PAD_X,
            Part::Button(label, _, _) => TextButton::new(label).width(ui),
        }
    }
    fn total_of(ui: &Ui, parts: &[(f32, Part<'_>)]) -> f32 {
        parts.iter().map(|(gap, part)| gap + width_of(ui, part)).sum()
    }
    let mut cut = false;
    let words = |ui: &Ui, s: &str, c: Color32| Part::Words(Piece::new(ui, Text::Label.job(s, c), s), c);
    let clock = |ui: &Ui, e: Duration| Part::Timer(Piece::new(ui, Text::Data.job_as_written(&timer(e), t.text_muted), timer(e)));
    // The timer and the gap before it, once there is one.
    let timed = |ui: &Ui, gap: f32, e: &Option<Duration>| e.map(|e| (gap, clock(ui, e)));
    let parts: Vec<(f32, Part<'_>)> = match activity {
        Activity::InTransaction => vec![(0.0, Part::Mark), (STATUS_GAP, words(ui, "In transaction", t.text))],
        Activity::Disconnected => vec![(0.0, words(ui, "Disconnected", t.danger)), (STATUS_GAP, Part::Button("Reconnect", Act::Reconnect, None))],
        Activity::Reconnecting { elapsed } => {
            [(0.0, words(ui, "Reconnecting", t.text_muted))].into_iter().chain(timed(ui, STATUS_FACT_GAP, elapsed)).collect()
        }
        Activity::Exporting(transfer) | Activity::Importing(transfer) => {
            let export = matches!(activity, Activity::Exporting(_));
            let (icon, says, committing) =
                if export { (Icon::Export, "Exporting", COMMITTING_EXPORT) } else { (Icon::Import, "Importing", COMMITTING_IMPORT) };
            // The icon, 8, the word, [8, the share], [12, the step's words or the object], 8 after
            // the word or 12 after a fact, the timer, [12, CANCEL or STOPPING].
            let parts = |share: bool, object: bool| {
                let mut parts = vec![(0.0, Part::Icon(icon)), (STATUS_GAP, words(ui, says, t.text))];
                if let Some(s) = transfer.share.filter(|_| share) {
                    let w = s.words();
                    parts.push((STATUS_GAP, Part::Fact(Piece::new(ui, Text::Label.job(&w, t.text_muted), w), "share", None)));
                }
                if object {
                    match (transfer.step, transfer.object.as_deref()) {
                        (Some(step), _) => {
                            let fact = Piece::new(ui, Text::Label.job(step.words(), t.text_muted), step.words());
                            let hover = Some(transfer.step_hover.as_str()).filter(|h| !h.is_empty());
                            parts.push((STATUS_FACT_GAP, Part::Fact(fact, "step", hover)));
                        }
                        (None, Some(thing)) => {
                            let fact = Piece::new(ui, Text::Data.job_as_written(thing, t.text_muted), thing);
                            parts.push((STATUS_FACT_GAP, Part::Fact(fact, "object", None)));
                        }
                        (None, None) => {}
                    }
                }
                let after = if parts.len() > 2 { STATUS_FACT_GAP } else { STATUS_GAP };
                parts.extend(timed(ui, after, &transfer.elapsed));
                let end = match transfer.step {
                    _ if transfer.stopping => Some(Part::Stopping(Piece::new(ui, Text::Label.job("Stopping", t.text_muted), "Stopping"))),
                    Some(Step::Committing) => Some(Part::Button("Cancel", Act::Cancel, Some(committing))),
                    Some(Step::Undoing) => None,
                    Some(Step::Swapping | Step::Cleaning) | None => Some(Part::Button("Cancel", Act::Cancel, None)),
                };
                parts.extend(end.map(|part| (STATUS_FACT_GAP, part)));
                parts
            };
            match [(true, true), (true, false)].into_iter().map(|(share, object)| parts(share, object)).find(|p| total_of(ui, p) <= whole) {
                Some(parts) => parts,
                None => parts(false, false),
            }
        }
        Activity::Job { text, elapsed, cancel } => {
            let job = |words: &Words| {
                let mut parts = vec![(0.0, Part::Words(Piece::new(ui, words.caps_job(t.text_muted), text.to_string()), t.text_muted))];
                parts.push((STATUS_FACT_GAP, clock(ui, *elapsed)));
                if *cancel {
                    parts.push((STATUS_FACT_GAP, Part::Button("Cancel", Act::Cancel, None)));
                }
                parts
            };
            let parts = job(text);
            if total_of(ui, &parts) > most && text.name_letters() > 1 {
                // The most of the name's letters that fit, at least one.
                let (mut lo, mut hi) = (1, text.name_letters() - 1);
                while lo < hi {
                    let mid = (lo + hi).div_ceil(2);
                    if total_of(ui, &job(&text.cut_name(mid))) <= most { lo = mid } else { hi = mid - 1 }
                }
                cut = true;
                job(&text.cut_name(lo))
            } else {
                parts
            }
        }
    };
    let total = total_of(ui, &parts);
    let left = right - total;
    let mut x = left;
    let mut drawn = ActivityDrawn { left, ..ActivityDrawn::default() };
    for (gap, part) in parts {
        x += gap;
        let w = width_of(ui, &part);
        match part {
            Part::Mark => {
                let mark = Rect::from_center_size(pos2(x + w / 2.0, mid), egui::Vec2::splat(TRANSACTION_MARK));
                ui.painter().rect_filled(mark, CornerRadius::ZERO, t.staged_strong);
            }
            Part::Icon(icon) => icon.paint(ui.painter(), pos2(x + w / 2.0, mid), t.text),
            Part::Words(p, c) => drawn.words = Some(piece(ui, id.with("activity"), &p, pos2(x, mid), c)),
            Part::Timer(p) => drawn.timer = Some(piece(ui, id.with("timer"), &p, pos2(x, mid), t.text_muted)),
            Part::Fact(p, salt, hover) => {
                let r = piece(ui, id.with(salt), &p, pos2(x, mid), t.text_muted);
                let r = Some(match hover {
                    Some(words) => r.hint(words),
                    None => r,
                });
                match salt {
                    "share" => drawn.share = r,
                    "step" => drawn.step = r,
                    _ => drawn.object = r,
                }
            }
            Part::Stopping(p) => drawn.stopping = Some(piece(ui, id.with("stopping"), &p, pos2(x + TEXT_BUTTON_PAD_X, mid), t.text_muted)),
            Part::Button(label, a, off) => {
                let at = Rect::from_min_size(pos2(x, mid - STATUS_BLOCK_H / 2.0), vec2(w, STATUS_BLOCK_H));
                let r = ui.add_enabled_ui(off.is_none(), |ui| ui.put(at, TextButton::new(label))).inner;
                drawn.button = Some(match off {
                    Some(why) => r.hint_disabled(why),
                    None => r,
                });
                drawn.asked = Some(a);
            }
        }
        x += w;
    }
    let said = drawn.words.take().unwrap_or_else(|| ui.interact(Rect::NOTHING, id.with("activity"), Sense::hover()));
    drawn.words = Some(match activity {
        Activity::Job { text, .. } if cut => said.hint(text.to_string()),
        Activity::Exporting(transfer) | Activity::Importing(transfer) => {
            // The word takes you to the tab the transfer runs from.
            let said = said.interact(Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            if transfer.sentence.is_empty() { said } else { said.hint(transfer.sentence.clone()) }
        }
        _ => said,
    });
    drawn
}

#[cfg(test)]
mod tests {
    use egui::Theme;
    use egui_kittest::kittest::Queryable;

    use super::*;
    use crate::components::{ROOM, both, fills_in, icon_in, painted, painted_in, texts};

    /// The showcase's bar is 1100 wide; the harness holds this much.
    const W: f32 = 760.0;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= 0.6
    }

    /// One frame of a bar `W` wide: its shapes and where it lay.
    fn drawn(theme: Theme, connection: Connection<'_>, facts: Facts<'_>, activity: Option<Activity>) -> (Vec<egui::epaint::ClippedShape>, Rect) {
        let mut at = Rect::NOTHING;
        let shapes = painted(theme, |ui| {
            ui.add_space(ROOM);
            ui.allocate_ui(vec2(W, SLIM_BAR_H), |ui| {
                at = Rect::from_min_size(ui.cursor().min, vec2(W, SLIM_BAR_H));
                bar(ui, &connection, &facts, activity.as_ref(), |_| {});
            });
        });
        (shapes, at)
    }

    /// The words `words` drawn: where, and in what colour.
    fn word(shapes: &[egui::epaint::ClippedShape], words: &str) -> (Rect, Color32) {
        let all = texts(shapes);
        all.iter().find(|(w, _, _)| w == words).map(|(_, r, c)| (*r, *c)).unwrap_or_else(|| panic!("`{words}` drawn: {all:?}"))
    }

    const COLOURS: [ConnectionColor; 8] = [
        ConnectionColor::Red,
        ConnectionColor::Orange,
        ConnectionColor::Yellow,
        ConnectionColor::Green,
        ConnectionColor::Blue,
        ConnectionColor::Purple,
        ConnectionColor::Gray,
        ConnectionColor::None,
    ];

    #[test]
    fn each_connection_block_has_its_look() {
        // The connection's block in the status bar: a 30 tall bar on `bg`, the colour as a 2 px edge
        // along its top and as the block under it, from the bar's left end, 28 tall, its name in
        // `label` capitals 12 in from either end, in the colour's own text colour. No colour: a
        // 1 px `line` edge, no block, the name in `text`.
        for (theme, t) in both() {
            for colour in COLOURS {
                let at_ = format!("{theme:?} {colour:?}");
                let (shapes, at) = drawn(theme, Connection { name: "Shop live", colour, own: true }, Facts::default(), None);
                let fills = fills_in(&shapes, at);
                assert_eq!(fills.first(), Some(&(at, t.bg)), "{at_}: the bar on bg");
                let (name, c) = word(&shapes, "SHOP LIVE");
                assert!(texts(&shapes).iter().all(|(w, _, _)| w != "Shop live"), "{at_}: the user's own name in capitals");
                match connection_color(colour).zip(on_connection_color(colour)) {
                    Some((fill, on)) => {
                        assert_eq!(fills.get(1), Some(&(Rect::from_min_size(at.min, vec2(W, 2.0)), fill)), "{at_}: the 2 px edge");
                        let (b, f) = fills.get(2).copied().unwrap_or_else(|| panic!("{at_}: the block: {fills:?}"));
                        assert_eq!(f, fill, "{at_}: the block in the colour");
                        assert!(close(b.left(), at.left()) && close(b.top(), at.top() + 2.0) && close(b.height(), 28.0), "{at_}: the block {b:?}");
                        assert!(close(b.width(), name.width() + 24.0), "{at_}: the block {b:?} 12 either side of {name:?}");
                        assert_eq!(c, on, "{at_}: the name in the colour's text colour");
                        assert!(close(name.left(), b.left() + 12.0) && close(name.center().y, b.center().y), "{at_}: the name {name:?} in {b:?}");
                    }
                    None => {
                        assert_eq!(fills.get(1), Some(&(Rect::from_min_size(at.min, vec2(W, 1.0)), t.line)), "{at_}: the 1 px line edge");
                        assert_eq!(fills.len(), 2, "{at_}: no block: {fills:?}");
                        assert_eq!(c, t.text, "{at_}: the name in text");
                        assert!(close(name.left(), at.left() + 12.0) && close(name.center().y, at.top() + 15.5), "{at_}: the name {name:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn each_activity_has_its_look() {
        // The state, at the bar's right, 12 from its end, centred under the edge. In
        // transaction: an 8 px `staged_strong` square, 8, the words in `text`. Disconnected: the
        // words in `danger`, 8, RECONNECT (`button/text`). Reconnecting: the words in `text_muted`,
        // 12, the timer in `data`. Exporting and importing: the icon and the words in `text`, 8
        // apart, 8, the timer, 12, CANCEL. A job: the words in `text_muted`, 12, the timer, 12,
        // CANCEL.
        let s = Duration::from_millis;
        for (theme, t) in both() {
            let rows: Vec<(Activity, Vec<(&str, Color32)>, Vec<f32>)> = vec![
                (Activity::InTransaction, vec![("IN TRANSACTION", t.text)], vec![]),
                (Activity::Disconnected, vec![("DISCONNECTED", t.danger), ("RECONNECT", t.text)], vec![8.0 + 10.0]),
                (Activity::Reconnecting { elapsed: Some(s(4100)) }, vec![("RECONNECTING", t.text_muted), ("00:04.1", t.text_muted)], vec![12.0]),
                (
                    Activity::Exporting(Transfer { elapsed: Some(s(12_400)), ..Transfer::default() }),
                    vec![("EXPORTING", t.text), ("00:12.4", t.text_muted), ("CANCEL", t.text)],
                    vec![8.0, 12.0 + 10.0],
                ),
                (
                    Activity::Importing(Transfer { elapsed: Some(s(3900)), ..Transfer::default() }),
                    vec![("IMPORTING", t.text), ("00:03.9", t.text_muted), ("CANCEL", t.text)],
                    vec![8.0, 12.0 + 10.0],
                ),
                (
                    Activity::Job { text: Words::from("Counting rows"), elapsed: s(1200), cancel: true },
                    vec![("COUNTING ROWS", t.text_muted), ("00:01.2", t.text_muted), ("CANCEL", t.text)],
                    vec![12.0, 12.0 + 10.0],
                ),
            ];
            for (activity, words, gaps) in rows {
                let at_ = format!("{theme:?} {activity:?}");
                let (shapes, at) =
                    drawn(theme, Connection { name: "Shop live", colour: ConnectionColor::Red, own: true }, Facts::default(), Some(activity.clone()));
                let mid = at.top() + 2.0 + 14.0;
                let drawn: Vec<(Rect, Color32)> = words.iter().map(|(w, _)| word(&shapes, w)).collect();
                for ((w, colour), (r, c)) in words.iter().zip(&drawn) {
                    assert_eq!(c, colour, "{at_}: `{w}`'s colour");
                    assert!(close(r.center().y, mid), "{at_}: `{w}` {r:?} centred under the edge");
                }
                for (k, gap) in gaps.iter().enumerate() {
                    assert!(close(drawn[k + 1].0.left() - drawn[k].0.right(), *gap), "{at_}: {gap} between part {k} and the next: {drawn:?}");
                }
                // The last part ends 12 from the bar's end: a button's words 10 inside it.
                let last = drawn.last().map_or(0.0, |(r, _)| r.right());
                let inset = if words.last().is_some_and(|(w, _)| *w == "RECONNECT" || *w == "CANCEL") { 22.0 } else { 12.0 };
                assert!(close(at.right() - last, inset), "{at_}: ends {inset} from the end: {last} in {at:?}");
                let first = drawn[0].0;
                match activity {
                    Activity::InTransaction => {
                        let mark = Rect::from_center_size(pos2(first.left() - 8.0 - 4.0, mid), egui::Vec2::splat(8.0));
                        assert!(fills_in(&shapes, at).contains(&(mark, t.staged_strong)), "{at_}: the mark {mark:?}");
                    }
                    Activity::Exporting(_) | Activity::Importing(_) => {
                        let icon = Rect::from_min_max(pos2(first.left() - 8.0 - 10.0, mid - 4.5), pos2(first.left() - 8.0, mid + 4.5));
                        let (colours, bounds) = icon_in(&shapes, icon.expand(1.0));
                        assert_eq!(colours, [t.text], "{at_}: the icon in text, at {icon:?}");
                        assert!((bounds.center() - icon.center()).length() <= 1.0, "{at_}: the icon {bounds:?} at {icon:?}");
                    }
                    _ => {}
                }
            }
        }
    }

    /// The paths drawn (a spinner's arc is one; nothing else in the bar is).
    fn arcs(shapes: &[egui::epaint::ClippedShape]) -> usize {
        crate::components::flat(shapes).iter().filter(|s| matches!(s, egui::Shape::Path(_))).count()
    }

    #[test]
    fn a_job_draws_its_timer_and_no_spinner() {
        // A job: its words, 12, its timer in `data` `text_muted`, 12, CANCEL (its words 10 inside
        // the button). Reconnecting before its 300 ms: the words alone; after, the timer 12 after
        // them. No spinner anywhere in the bar.
        let s = Duration::from_millis;
        let red = || Connection { name: "Shop live", colour: ConnectionColor::Red, own: true };
        for (theme, t) in both() {
            let job = Activity::Job { text: Words::from("Counting the rows of ").name("orders").plain("…"), elapsed: s(1200), cancel: true };
            let (shapes, _) = drawn(theme, red(), Facts::default(), Some(job));
            let all = texts(&shapes);
            let words: Vec<&str> = all.iter().map(|(w, _, _)| w.as_str()).collect();
            assert!(words.contains(&"COUNTING THE ROWS OF ") && words.contains(&"orders"), "{theme:?}: the name as written: {words:?}");
            let (dots, _) = word(&shapes, "…");
            let (clock, c) = word(&shapes, "00:01.2");
            let (cancel, _) = word(&shapes, "CANCEL");
            assert_eq!(c, t.text_muted, "{theme:?}: the timer in text_muted");
            assert!(close(clock.left() - dots.right(), 12.0), "{theme:?}: the timer {clock:?} 12 after the words {dots:?}");
            assert!(close(cancel.left() - clock.right(), 12.0 + 10.0), "{theme:?}: CANCEL {cancel:?} 12 after the timer {clock:?}");
            assert_eq!(arcs(&shapes), 0, "{theme:?}: no spinner");

            let (shapes, at) = drawn(theme, red(), Facts::default(), Some(Activity::Reconnecting { elapsed: None }));
            let (words, c) = word(&shapes, "RECONNECTING");
            assert_eq!(c, t.text_muted, "{theme:?}: RECONNECTING in text_muted");
            assert!(close(at.right() - words.right(), 12.0), "{theme:?}: the words alone, at the end: {words:?}");
            assert_eq!(arcs(&shapes), 0, "{theme:?}: no spinner before the timer");
            assert_eq!(texts(&shapes).len(), 2, "{theme:?}: the name and RECONNECTING: {:?}", texts(&shapes));

            let (shapes, _) = drawn(theme, red(), Facts::default(), Some(Activity::Reconnecting { elapsed: Some(s(4100)) }));
            let (words, _) = word(&shapes, "RECONNECTING");
            let (clock, _) = word(&shapes, "00:04.1");
            assert!(close(clock.left() - words.right(), 12.0), "{theme:?}: the timer {clock:?} 12 after {words:?}");
            assert_eq!(arcs(&shapes), 0, "{theme:?}: no spinner");
        }
    }

    #[test]
    fn the_timer_is_read_out_on_its_own() {
        // The window tags the timer by the response the bar gives for it.
        let job = Activity::Job { text: Words::from("Running ").name("Query 1").plain("…"), elapsed: Duration::from_millis(2400), cancel: true };
        let mut h = crate::components::harness(Theme::Light, (), move |ui, _| {
            ui.allocate_ui(vec2(W, SLIM_BAR_H), |ui| {
                let shown =
                    bar(ui, &Connection { name: "Shop live", colour: ConnectionColor::Red, own: true }, &Facts::default(), Some(&job), |_| {});
                assert!(shown.timer.is_some_and(|r| r.rect.width() > 0.0), "the timer's piece");
            });
        });
        h.run();
        assert!(h.query_by_label("00:02.4").is_some(), "the timer reads out as its words");
    }

    #[test]
    fn the_facts_give_way_in_order_then_the_name_is_cut() {
        // Narrower and narrower: the server version goes first, then the link's security, then
        // the address, then READ-ONLY; then the name is cut. SAVE CONNECTION and the activity
        // stay.
        let address = Address::Server("postgres@pg14:5432/dbee".into());
        let facts =
            Facts { address: Some(&address), server: Some("PostgreSQL 14.24"), link: Some(("Not encrypted", "")), read_only: true, unsaved: true };
        let job = Activity::Job { text: Words::from("Counting rows"), elapsed: Duration::from_millis(1200), cancel: true };
        let shown_at = |width: f32| {
            let mut seen = Vec::new();
            let shapes = painted_in(vec2(1200.0, 100.0), Theme::Light, |ui| {
                ui.allocate_ui(vec2(width, SLIM_BAR_H), |ui| {
                    bar(ui, &Connection { name: "Shop live replica", colour: ConnectionColor::Red, own: true }, &facts, Some(&job), |_| {});
                });
            });
            for (w, r, _) in texts(&shapes) {
                seen.push((w, r));
            }
            seen
        };
        let has = |seen: &[(String, Rect)], w: &str| seen.iter().any(|(s, _)| s == w);
        let name_w = |seen: &[(String, Rect)]| seen.iter().find(|(s, _)| s == "SHOP LIVE REPLICA").map_or(0.0, |(_, r)| r.width());
        let widest = shown_at(1100.0);
        assert!(["postgres@pg14:5432/dbee", "PostgreSQL 14.24", "NOT ENCRYPTED", "READ-ONLY"].iter().all(|w| has(&widest, w)), "{widest:?}");
        let whole = name_w(&widest);
        let mut gone = Vec::new();
        let mut cut = false;
        // Down to where the name has a few letters left.
        for width in (440..=1100).rev().step_by(10) {
            let seen = shown_at(width as f32);
            for (w, r) in &seen {
                assert!(r.right() <= width as f32 + 0.5, "{width}: `{w}` {r:?} inside the bar");
            }
            let mut sorted: Vec<Rect> = seen.iter().map(|(_, r)| *r).collect();
            sorted.sort_by(|a, b| a.left().total_cmp(&b.left()));
            for pair in sorted.windows(2) {
                assert!(pair[0].right() <= pair[1].left() + 0.5, "{width}: nothing drawn over another: {seen:?}");
            }
            for w in ["SAVE CONNECTION", "COUNTING ROWS", "CANCEL"] {
                assert!(has(&seen, w), "{width}: `{w}` stays: {seen:?}");
            }
            assert!(!has(&seen, "POSTGRESQL 14.24") && !has(&seen, "POSTGRES@PG14:5432/DBEE"), "{width}: data as written");
            let facts = ["PostgreSQL 14.24", "NOT ENCRYPTED", "postgres@pg14:5432/dbee", "READ-ONLY"];
            let now: Vec<&str> = facts.into_iter().filter(|w| !has(&seen, w)).collect();
            for w in now {
                if !gone.contains(&w) {
                    gone.push(w);
                }
            }
            if name_w(&seen) < whole - 0.5 {
                cut = true;
                assert_eq!(gone.len(), 4, "{width}: the name is cut only once every fact has gone: {gone:?}");
            }
        }
        assert!(cut, "the name was cut at last");
        assert_eq!(gone, ["PostgreSQL 14.24", "NOT ENCRYPTED", "postgres@pg14:5432/dbee", "READ-ONLY"], "in that order");
    }

    /// A bar `width` wide in a harness, with the facts `facts` and nothing at its right.
    fn facts_bar(width: f32, facts: Facts<'static>) -> egui_kittest::Harness<'static, ()> {
        let mut h = crate::components::harness(Theme::Light, (), move |ui, _| {
            ui.allocate_ui(vec2(width, SLIM_BAR_H), |ui| {
                bar(ui, &Connection { name: "Shop live", colour: ConnectionColor::Red, own: true }, &facts, None, |_| {});
            });
        });
        h.run();
        h
    }

    #[test]
    fn a_long_sqlite_path_is_cut_in_the_middle() {
        // A file's path with `~`, cut in the middle with … when
        // short of room, the whole path on hover; READ-ONLY outlasts it.
        const PATH: &str = "~/Projects/clients/northwind-traders/archive/2026/exports/nightly/shop.sqlite";
        let path: &'static Address = Box::leak(Box::new(Address::File(PATH.into())));
        let facts = Facts { address: Some(path), read_only: true, ..Facts::default() };
        // Room enough: whole, as written.
        let shapes = painted_in(vec2(1200.0, 100.0), Theme::Light, |ui| {
            ui.allocate_ui(vec2(1100.0, SLIM_BAR_H), |ui| {
                bar(ui, &Connection { name: "Shop live", colour: ConnectionColor::Red, own: true }, &facts, None, |_| {});
            });
        });
        let all = texts(&shapes);
        assert!(all.iter().any(|(w, _, c)| w == PATH && *c == crate::theme::LIGHT.text_muted), "whole and grey: {all:?}");
        // Short of room: cut in the middle, the start and the file's name kept, READ-ONLY 12 after.
        let mut h = facts_bar(560.0, facts);
        let all = texts(&h.output().shapes);
        let (cut, at) =
            all.iter().find(|(w, _, _)| w.contains('…')).map(|(w, r, _)| (w.clone(), *r)).unwrap_or_else(|| panic!("a cut path: {all:?}"));
        let (head, tail) = cut.split_once('…').unwrap_or_default();
        assert!(PATH.starts_with(head) && PATH.ends_with(tail) && head.len() >= 6 && tail.ends_with("shop.sqlite"), "`{cut}`");
        assert!((head.chars().count() as i64 - tail.chars().count() as i64).abs() <= 1, "cut in the middle: `{cut}`");
        let (read_only, _) = word(&h.output().shapes, "READ-ONLY");
        assert!(close(read_only.left() - at.right(), 12.0) && read_only.right() <= 560.0 + 0.5, "READ-ONLY 12 after {at:?}: {read_only:?}");
        // Read out whole; whole on hover.
        assert!(h.query_by_label(PATH).is_some(), "read out whole");
        h.get_by_label(PATH).hover();
        h.run();
        h.run();
        assert!(texts(&h.output().shapes).iter().any(|(w, _, _)| w == PATH), "whole on hover");
        // Shorter still: the path goes before READ-ONLY.
        let h = facts_bar(200.0, facts);
        let all = texts(&h.output().shapes);
        assert!(all.iter().all(|(w, _, _)| !w.contains("sqlite")) && all.iter().any(|(w, _, _)| w == "READ-ONLY"), "{all:?}");

        // A file's name longer than its room (a long example): narrower and
        // narrower, the path is whole, then its folders are cut with the file's name whole, then
        // the folders go and the name shows alone, then the name is cut in its own middle (no
        // folder, one `…`), then it goes. It reads whole all along.
        const NAME: &str = "Orders-and-Invoices-Backup.sqlite";
        const LONG: &str = "~/Projects/clients/acme-corp/Orders-and-Invoices-Backup.sqlite";
        let path: &'static Address = Box::leak(Box::new(Address::File(LONG.into())));
        let facts = Facts { address: Some(path), read_only: true, ..Facts::default() };
        let mut seen = Vec::new();
        for width in (200..=700).rev().step_by(4) {
            let h = facts_bar(width as f32, facts);
            let all = texts(&h.output().shapes);
            let shown = all.iter().find(|(w, _, _)| w.contains("sqlite") || w.contains("Orders")).map(|(w, _, _)| w.clone());
            let stage = match shown.as_deref() {
                Some(LONG) => 0,
                Some(w) if w.contains('/') => {
                    let (head, tail) = w.split_once('…').unwrap_or_else(|| panic!("{width}: `{w}`"));
                    assert!(
                        LONG.starts_with(head) && head.chars().count() >= 6 && tail.ends_with(&format!("/{NAME}")),
                        "{width}: the name whole: `{w}`"
                    );
                    1
                }
                Some(NAME) => 2,
                Some(w) => {
                    let (head, tail) = w.split_once('…').unwrap_or_else(|| panic!("{width}: `{w}`"));
                    assert!(NAME.starts_with(head) && NAME.ends_with(tail) && !tail.contains('…'), "{width}: the name cut in its middle: `{w}`");
                    assert!(head.chars().count().abs_diff(tail.chars().count()) <= 1 && tail.chars().count() >= 6, "{width}: in its middle: `{w}`");
                    3
                }
                None => 4,
            };
            if seen.last() != Some(&stage) {
                assert!(seen.last().is_none_or(|last| *last < stage), "{width}: `{shown:?}` after stages {seen:?}");
                seen.push(stage);
            }
            if (1..=3).contains(&stage) {
                assert!(h.query_by_label(LONG).is_some(), "{width}: read out whole");
            }
        }
        assert_eq!(seen, [0, 1, 2, 3, 4], "every stage in order");
    }

    #[test]
    fn a_cut_keeps_the_files_name() {
        // As many letters from the start as from the end, while the file's name fits in that end;
        // a longer name keeps its whole self, with the mark before it, and the start its 6. Once
        // that doesn't fit, the folders go: the name alone, then the name cut in its own middle,
        // with no folder and one `…`.
        let fits = |n: usize| move |cut: &str| cut.chars().count() <= n;
        let path = "~/Projects/clients/northwind/archive/shop.sqlite";
        assert_eq!(cut_middle(path, fits(31)).as_deref(), Some("~/Projects/clie…ive/shop.sqlite"));
        let long = "~/Projects/clients/northwind/archive/northwind-traders-nightly.sqlite";
        assert_eq!(cut_middle(long, fits(40)).as_deref(), Some("~/Proj…/northwind-traders-nightly.sqlite"));
        assert_eq!(cut_middle(long, fits(39)).as_deref(), Some("northwind-traders-nightly.sqlite"), "the folders go");
        assert_eq!(cut_middle(long, fits(25)).as_deref(), Some("northwind-tr…ghtly.sqlite"), "then the name is cut in its middle");
        assert_eq!(cut_middle(long, fits(12)), None, "fewer than 6 at either end");
        let long = "~/Projects/clients/acme-corp/Orders-and-Invoices-Backup.sqlite";
        assert_eq!(cut_middle(long, fits(32)).as_deref(), Some("Orders-and-Invoi…s-Backup.sqlite"), "the long example");
        assert_eq!(cut_middle("C:\\data\\clients\\a-long-file-name.db", fits(20)).as_deref(), Some("a-long-file-name.db"));
        assert_eq!(cut_middle("a-long-file-name-without-folders.db", fits(20)).as_deref(), Some("a-long-fil…olders.db"), "no folders");
    }

    /// What each text in `shapes` shows, as drawn (a cut one ends in `…`), and where.
    fn shown(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect)> {
        crate::components::flat(shapes)
            .into_iter()
            .filter_map(|s| match s {
                egui::Shape::Text(t) => Some((t.galley.rows.iter().map(|r| r.text()).collect(), t.galley.rect.translate(t.pos.to_vec2()))),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_long_job_leaves_the_connection_its_name() {
        // In a small window a job on a table with a 63-letter name ran over the
        // block, and the name went. The job's name is cut instead, keeping dbee's words and
        // CANCEL; its whole words on hover. The block keeps a few letters.
        const TABLE: &str = "rev1_customer_success_quarterly_revenue_reconciliation_2026_abc";
        const WIDTH: f32 = 600.0;
        assert_eq!(TABLE.len(), 63);
        let words = Words::from("Counting the rows of ").name(TABLE).plain("…");
        let whole = words.to_string();
        let job = Activity::Job { text: words, elapsed: Duration::from_millis(1200), cancel: true };
        let facts = Facts { unsaved: true, ..Facts::default() };
        let mut h = crate::components::harness_in(vec2(WIDTH + 100.0, 120.0), Theme::Light, (), move |ui, _| {
            ui.allocate_ui(vec2(WIDTH, SLIM_BAR_H), |ui| {
                bar(ui, &Connection { name: "Shop live", colour: ConnectionColor::Red, own: true }, &facts, Some(&job), |_| {});
            });
        });
        h.run_steps(2);
        let seen = shown(&h.output().shapes);
        let mut sorted: Vec<Rect> = seen.iter().map(|(_, r)| *r).collect();
        sorted.sort_by(|a, b| a.left().total_cmp(&b.left()));
        for pair in sorted.windows(2) {
            assert!(pair[0].right() <= pair[1].left() + 0.5, "nothing drawn over another: {seen:?}");
        }
        for (w, r) in &seen {
            assert!(r.left() >= -0.5 && r.right() <= WIDTH + 0.5, "`{w}` {r:?} inside the bar");
        }
        let text =
            |start: &str| seen.iter().find(|(w, _)| w.starts_with(start)).map(|(w, _)| w.clone()).unwrap_or_else(|| panic!("`{start}…`: {seen:?}"));
        let name = text("SHO");
        assert!(name.trim_end_matches('…').len() >= 3, "the name keeps letters: `{name}`");
        let cut = text("COUNTING THE ROWS OF ");
        assert!(
            cut.ends_with('…') && cut.len() < "COUNTING THE ROWS OF ".len() + TABLE.len() && cut.contains("rev1_"),
            "the job's name cut: `{cut}`"
        );
        for w in ["SAVE CONNECTION", "CANCEL"] {
            assert!(seen.iter().any(|(s, _)| s == w), "`{w}` stays: {seen:?}");
        }
        // Read out whole; whole on hover.
        assert!(h.query_by_label(&whole).is_some(), "read out whole");
        h.get_by_label(&whole).hover();
        h.run_steps(2);
        assert!(shown(&h.output().shapes).iter().any(|(w, _)| *w == whole), "whole on hover");
    }

    #[test]
    fn a_cut_name_reads_whole_on_hover() {
        // A name cut at its most, or short of room, reads whole on hover, as
        // written; a name drawn whole has no hover.
        const LONG: &str = "Reporting replica for the Customer Success team (read-only, EU)";
        for (name, cut) in [(LONG, true), ("Shop live", false)] {
            let mut h = crate::components::harness_in(vec2(1200.0, 120.0), Theme::Light, (), move |ui, _| {
                ui.allocate_ui(vec2(1100.0, SLIM_BAR_H), |ui| {
                    bar(ui, &Connection { name, colour: ConnectionColor::Red, own: true }, &Facts::default(), None, |_| {});
                });
            });
            h.run();
            let drawn = shown(&h.output().shapes);
            assert_eq!(drawn.iter().any(|(w, _)| w.ends_with('…')), cut, "`{name}` cut: {drawn:?}");
            h.get_by_label(name).hover();
            h.run();
            h.run();
            let hover = shown(&h.output().shapes).iter().any(|(w, _)| w == name);
            assert_eq!(hover, cut, "`{name}` whole on hover only when cut");
        }
    }

    #[test]
    fn a_server_version_keeps_its_case() {
        let facts = Facts { server: Some("PostgreSQL 14.24"), ..Facts::default() };
        let made = Connection { name: "postgres@pg14.internal/Shop", colour: ConnectionColor::Red, own: false };
        let (shapes, _) = drawn(Theme::Light, made, facts, None);
        let words: Vec<String> = texts(&shapes).into_iter().map(|(w, _, _)| w).collect();
        assert_eq!(words, ["postgres@pg14.internal/Shop", "PostgreSQL 14.24"], "as written");
    }

    /// A transfer: `share`, `object` and `stage`, 72.4 s in, with its sentence.
    fn transfer(share: Option<Share>, object: Option<&str>, step: Option<Step>, stopping: bool) -> Transfer {
        Transfer {
            elapsed: Some(Duration::from_millis(72_400)),
            share,
            object: object.map(str::to_owned),
            step,
            stopping,
            step_hover: String::new(),
            sentence: "Exporting `shop` to `shop.dump` with `pg_dump` 18.7: `public.orders`, 12 of 48.".into(),
        }
    }

    #[test]
    fn a_transfer_says_its_parts_in_order() {
        // The icon, 8, the word in `text`, 8, the share in `label` `text_muted`, 12, the object
        // in `data` `text_muted` as written, 12, the timer, 12, CANCEL ending 12 from the bar's
        // end (its words 10 inside it). Items counted read `12 OF 48`; a share `41%`, rounded down.
        for (theme, t) in both() {
            for (activity, says, share) in [
                (
                    Activity::Exporting(transfer(Some(Share::Items { done: 12, total: 48 }), Some("public.Orders"), None, false)),
                    "EXPORTING",
                    "12 OF 48",
                ),
                (Activity::Importing(transfer(Some(Share::Part(0.416)), Some("public.Orders"), None, false)), "IMPORTING", "41%"),
            ] {
                let at_ = format!("{theme:?} {says}");
                let (shapes, at) =
                    drawn(theme, Connection { name: "Shop live", colour: ConnectionColor::Red, own: true }, Facts::default(), Some(activity));
                let parts = [(says, t.text), (share, t.text_muted), ("public.Orders", t.text_muted), ("01:12.4", t.text_muted), ("CANCEL", t.text)];
                let drawn: Vec<(Rect, Color32)> = parts.iter().map(|(w, _)| word(&shapes, w)).collect();
                for ((w, colour), (_, c)) in parts.iter().zip(&drawn) {
                    assert_eq!(c, colour, "{at_}: `{w}`'s colour");
                }
                // A `label` text's box takes the letter spacing after its last letter (0.6) too.
                for (k, gap) in [8.0 - 0.6, 12.0 - 0.6, 12.0, 12.0 + 10.0].iter().enumerate() {
                    assert!(close(drawn[k + 1].0.left() - drawn[k].0.right(), *gap), "{at_}: {gap} after part {k}: {drawn:?}");
                }
                assert!(close(at.right() - drawn[4].0.right(), 22.0), "{at_}: CANCEL at the end: {drawn:?}");
                let icon = Rect::from_min_max(pos2(drawn[0].0.left() - 18.0, at.top()), pos2(drawn[0].0.left() - 8.0, at.bottom()));
                assert_eq!(icon_in(&shapes, icon).0, [t.text], "{at_}: the icon 8 before the word");
            }
        }
        assert_eq!(Share::Part(0.999).words(), "99%");
        assert_eq!(Share::Part(f32::NAN).words(), "0%");
        assert_eq!(Share::Part(1.0).words(), "100%");
    }

    /// The texts a bar `width` wide draws with `activity` and the facts of a server connection.
    fn transfer_texts(width: f32, activity: &Activity) -> Vec<String> {
        let address = Address::Server("postgres@pg14:5432/dbee".into());
        let facts = Facts { address: Some(&address), server: Some("PostgreSQL 14.24"), ..Facts::default() };
        let shapes = painted_in(vec2(1200.0, 100.0), Theme::Light, |ui| {
            ui.allocate_ui(vec2(width, SLIM_BAR_H), |ui| {
                bar(ui, &Connection { name: "Shop live", colour: ConnectionColor::Red, own: true }, &facts, Some(activity), |_| {});
            });
        });
        texts(&shapes).into_iter().map(|(w, _, _)| w).collect()
    }

    #[test]
    fn a_narrow_footer_loses_the_facts_then_the_object_then_the_share() {
        let activity = Activity::Exporting(transfer(Some(Share::Items { done: 12, total: 48 }), Some("public.customer_orders"), None, false));
        let mut gone: Vec<&str> = Vec::new();
        for width in (240..=1100).rev().step_by(10) {
            let seen = transfer_texts(width as f32, &activity);
            for w in ["EXPORTING", "01:12.4", "CANCEL"] {
                assert!(seen.iter().any(|s| s == w), "{width}: `{w}` stays: {seen:?}");
            }
            for w in ["PostgreSQL 14.24", "postgres@pg14:5432/dbee", "public.customer_orders", "12 OF 48"] {
                if !seen.iter().any(|s| s == w) && !gone.contains(&w) {
                    gone.push(w);
                }
            }
        }
        assert_eq!(gone, ["PostgreSQL 14.24", "postgres@pg14:5432/dbee", "public.customer_orders", "12 OF 48"], "in that order");
        // The app's smallest window: the sidebar's 260 is the footer's too, so 640 wide.
        let seen = transfer_texts(640.0, &activity);
        assert!(seen.iter().any(|s| s == "12 OF 48") && seen.iter().any(|s| s == "public.customer_orders"), "both fit at 640: {seen:?}");
    }

    #[test]
    fn a_long_object_gives_way_before_the_name_is_cut() {
        let activity = Activity::Exporting(transfer(Some(Share::Part(0.41)), Some("select o.id, c.name from shop.orders o"), None, false));
        let seen = transfer_texts(640.0, &activity);
        assert!(seen.iter().any(|w| w == "SHOP LIVE"), "the name whole: {seen:?}");
        assert!(seen.iter().all(|w| !w.starts_with("select")), "the statement gave way: {seen:?}");
        assert!(seen.iter().any(|w| w == "41%"), "the share stays while it fits: {seen:?}");
    }

    /// What a bar with a transfer showed: whether its button is on, whether STOPPING takes a
    /// click, whether the object is drawn, and what a click asked for.
    #[derive(Default)]
    struct Seen {
        act: Option<Act>,
        button: Option<bool>,
        stopping_clicks: Option<bool>,
        object: bool,
        step: bool,
    }

    fn transfer_harness(activity: Activity) -> egui_kittest::Harness<'static, Seen> {
        let mut h = crate::components::harness_in(vec2(W + 40.0, 200.0), Theme::Light, Seen::default(), move |ui, seen| {
            ui.add_space(ROOM);
            ui.allocate_ui(vec2(W, SLIM_BAR_H), |ui| {
                let shown =
                    bar(ui, &Connection { name: "Shop live", colour: ConnectionColor::Red, own: true }, &Facts::default(), Some(&activity), |_| {});
                if shown.act.is_some() {
                    seen.act = shown.act;
                }
                seen.button = shown.button.as_ref().map(Response::enabled);
                seen.stopping_clicks = shown.stopping.as_ref().map(|r| r.sense.senses_click());
                seen.object = shown.object.is_some();
                seen.step = shown.step.is_some();
            });
        });
        h.run_steps(2);
        h
    }

    #[test]
    fn each_step_has_its_words_and_its_cancel() {
        // The step's words in `label` `text_muted` where the object goes (the object not drawn);
        // CANCEL off while committing, on while swapping or cleaning up, none while undoing.
        let red = || Connection { name: "Shop live", colour: ConnectionColor::Red, own: true };
        let t = crate::theme::LIGHT;
        for (step, words, cancel) in [
            (Step::Committing, "COMMITTING", Some(false)),
            (Step::Swapping, "SWAPPING TABLES", Some(true)),
            (Step::Undoing, "UNDOING", None),
            (Step::Cleaning, "CLEANING UP", Some(true)),
        ] {
            let activity = Activity::Importing(transfer(Some(Share::Part(0.9)), Some("public.orders"), Some(step), false));
            let (shapes, _) = drawn(Theme::Light, red(), Facts::default(), Some(activity.clone()));
            let (_, c) = word(&shapes, words);
            assert_eq!(c, t.text_muted, "{step:?}: its words, grey");
            assert!(texts(&shapes).iter().all(|(w, _, _)| w != "public.orders"), "{step:?}: no object beside a step");
            let mut h = transfer_harness(activity);
            assert!(h.state().step && !h.state().object, "{step:?}: drawn as the step");
            assert_eq!(h.state().button, cancel, "{step:?}: CANCEL");
            match cancel {
                Some(false) => {
                    assert_eq!(word(&shapes, "CANCEL").1, t.text_faint, "{step:?}: CANCEL off");
                    h.get_by_label("Cancel").click();
                    h.run_steps(2);
                    assert_eq!(h.state().act, None, "{step:?}: a click asks nothing");
                    h.get_by_label("Cancel").hover();
                    h.run_steps(3);
                    assert!(texts(&h.output().shapes).iter().any(|(w, _, _)| w == COMMITTING_IMPORT), "{step:?}: why, on hover");
                }
                Some(true) => {
                    h.get_by_label("Cancel").click();
                    h.run_steps(2);
                    assert_eq!(h.state().act, Some(Act::Cancel), "{step:?}: a click cancels");
                }
                None => assert!(texts(&shapes).iter().all(|(w, _, _)| w != "CANCEL" && w != "STOPPING"), "{step:?}: no CANCEL"),
            }
        }
        assert_eq!(
            [Step::Committing, Step::Swapping, Step::Undoing, Step::Cleaning].map(Step::code),
            ["committing", "swapping", "undoing", "cleaning"],
            "the engine's codes"
        );
    }

    #[test]
    fn an_object_that_reads_committing_stays_an_object() {
        let activity = Activity::Importing(transfer(Some(Share::Part(0.5)), Some("committing"), None, false));
        let (shapes, _) =
            drawn(Theme::Light, Connection { name: "Shop live", colour: ConnectionColor::Red, own: true }, Facts::default(), Some(activity.clone()));
        word(&shapes, "committing");
        assert!(texts(&shapes).iter().all(|(w, _, _)| w != "COMMITTING"), "as written, in data, not a step's caps");
        assert_eq!(word(&shapes, "CANCEL").1, crate::theme::LIGHT.text, "CANCEL on");
        let h = transfer_harness(activity);
        assert!(h.state().object && !h.state().step, "tagged as the object");
    }

    #[test]
    fn stopping_takes_cancels_place_and_never_blocks() {
        const WHY: &str = "Putting `app-db-1` back as it was.";
        let red = || Connection { name: "Shop live", colour: ConnectionColor::Red, own: true };
        let stopping = Activity::Importing(transfer(None, Some("public.orders"), None, true));
        let (shapes, at) = drawn(Theme::Light, red(), Facts::default(), Some(stopping.clone()));
        let (stop, c) = word(&shapes, "STOPPING");
        assert_eq!(c, crate::theme::LIGHT.text_muted, "a grey fact");
        assert!(texts(&shapes).iter().all(|(w, _, _)| w != "CANCEL"), "no CANCEL");
        // Its words end where CANCEL's did.
        let running = Activity::Importing(transfer(None, Some("public.orders"), None, false));
        let (before, _) = drawn(Theme::Light, red(), Facts::default(), Some(running));
        let (cancel, _) = word(&before, "CANCEL");
        // Within a point: CANCEL's button is a whole number of points wide, its words centred.
        assert!((stop.right() - cancel.right()).abs() <= 1.0, "STOPPING {stop:?} ends where CANCEL {cancel:?} did");
        let (clock, _) = word(&shapes, "01:12.4");
        assert!(close(stop.left() - clock.right(), 12.0 + 10.0), "22 after the timer: {clock:?} {stop:?}");
        assert!(stop.right() <= at.right() - 12.0, "inside the bar's inset: {stop:?}");
        let h = transfer_harness(stopping);
        assert_eq!(h.state().button, None, "no button");
        assert_eq!(h.state().stopping_clicks, Some(false), "STOPPING takes no click: nothing waits on it");
        // A cancel during a MySQL swap: UNDOING, STOPPING, and the step's hover.
        let mut undo = transfer(None, None, Some(Step::Undoing), true);
        undo.step_hover = WHY.into();
        let (shapes, _) = drawn(Theme::Light, red(), Facts::default(), Some(Activity::Importing(undo.clone())));
        word(&shapes, "UNDOING");
        word(&shapes, "STOPPING");
        let mut h = transfer_harness(Activity::Importing(undo));
        h.get_by_label("undoing").hover();
        h.run_steps(3);
        assert!(texts(&h.output().shapes).iter().any(|(w, _, _)| w == WHY), "the step's hover");
    }

    #[test]
    fn a_transfers_word_reads_its_sentence_on_hover() {
        let t = transfer(Some(Share::Items { done: 12, total: 48 }), Some("public.orders"), None, false);
        let sentence = t.sentence.clone();
        let mut h = transfer_harness(Activity::Exporting(t));
        h.get_by_label("Exporting").hover();
        h.run_steps(3);
        assert!(texts(&h.output().shapes).iter().any(|(w, _, _)| *w == sentence), "the whole sentence on hover");
    }

    #[test]
    fn the_timer_reads_minutes_seconds_and_tenths() {
        assert_eq!(timer(Duration::from_millis(4100)), "00:04.1");
        assert_eq!(timer(Duration::from_millis(754_960)), "12:34.9");
    }
}
