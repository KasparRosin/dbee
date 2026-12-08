//! The log box (`log box`, N3): a tool's output to read, in a box.
//!
//! Its lines in `data` as written, never wrapped, on `card` in a 1 px `line_strong` edge with
//! corners of 2, the text 8 in from the edge across and 4 down. It shows [`LOG_BOX_ROWS`] lines,
//! or [`LOG_BOX_SHORT_ROWS`] when short of room ([`LogBox::short`]), and scrolls both ways, its
//! handles drawn while there is more to see (as the check list's). Its text can be selected. Where
//! the output was cut, one grey line says how many lines were left out. It can open scrolled to a
//! line ([`LogBox::open_at`]): that line second from the top, the one before it for context.
//!
//! Only the lines in view are laid out, so a long output costs what a short one does.

use egui::{Align, CornerRadius, Id, Label, Layout, Margin, Response, ScrollArea, Sense, Stroke, StrokeKind, TextWrapMode, Ui, UiBuilder, vec2};

use super::standing_handles;
use crate::automation::Tags;
use crate::theme::size::{LOG_BOX_PAD_X, LOG_BOX_PAD_Y, LOG_BOX_ROWS, LOG_BOX_SHORT_ROWS, RADIUS_CONTROL};
use crate::theme::{Text, tokens};

/// The box's edge.
const EDGE: f32 = 1.0;
/// A line is drawn up to this many letters, then `…`: an output's lines are the tool's, of any
/// length.
const MOST_LETTERS: usize = 2_000;

/// One line of a log box: a line of the output, or the mark where lines were left out (how many).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line<'a> {
    Text(&'a str),
    Cut(u64),
}

impl Line<'_> {
    /// Its words as drawn: the line cut at [`MOST_LETTERS`], or the cut mark's sentence.
    pub(crate) fn words(&self) -> String {
        match self {
            Line::Text(s) if s.chars().count() > MOST_LETTERS => s.chars().take(MOST_LETTERS).chain(['…']).collect(),
            Line::Text(s) => (*s).to_owned(),
            Line::Cut(1) => "… 1 line left out …".to_owned(),
            Line::Cut(n) => format!("… {} lines left out …", crate::tree::thousands(*n)),
        }
    }
}

/// A log box over `lines`.
pub struct LogBox<'a> {
    id: Id,
    lines: &'a [Line<'a>],
    rows: usize,
    open_at: Option<usize>,
}

/// What a box drew: the box, and each line laid out (by index) with its response.
pub struct Shown {
    pub response: Response,
    pub rows: Vec<(usize, Response)>,
}

impl<'a> LogBox<'a> {
    /// A box over `lines`; `id_salt` keeps its scroll apart (give each output its own).
    pub fn new(id_salt: impl std::hash::Hash + std::fmt::Debug, lines: &'a [Line<'a>]) -> LogBox<'a> {
        LogBox { id: Id::new(("dbee-log-box", id_salt)), lines, rows: LOG_BOX_ROWS, open_at: None }
    }

    /// [`LOG_BOX_SHORT_ROWS`] lines tall: a small window.
    pub fn short(mut self) -> LogBox<'a> {
        self.rows = LOG_BOX_SHORT_ROWS;
        self
    }

    /// Opens scrolled to `lines[line]`, second from the top (its first frame only).
    pub fn open_at(mut self, line: usize) -> LogBox<'a> {
        self.open_at = Some(line);
        self
    }

    /// Draws it as wide as `ui`.
    pub fn show(self, ui: &mut Ui) -> Shown {
        let t = tokens(ui.ctx());
        let line_h = Text::Data.line();
        let height = self.rows as f32 * line_h + 2.0 * (f32::from(LOG_BOX_PAD_Y) + EDGE);
        let (frame, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let radius = CornerRadius::same(RADIUS_CONTROL);
        ui.painter().rect_filled(frame, radius, t.card);
        // The scroll area fills the edge; the text's room is its content's margin, so the handles
        // stand in the margin, never over a line.
        let inner = frame.shrink(EDGE);

        // As wide as its longest line: one galley, the others never laid out (the font is mono).
        let longest = self.lines.iter().max_by_key(|l| if let Line::Text(s) = l { s.chars().count().min(MOST_LETTERS + 1) } else { 0 });
        let wide = longest.map_or(0.0, |l| ui.painter().layout_job(Text::Data.job_as_written(&l.words(), t.text)).size().x);

        let margin = Margin::symmetric(LOG_BOX_PAD_X, LOG_BOX_PAD_Y);
        let mut area = ScrollArea::both().id_salt(self.id).auto_shrink(false).animated(false).content_margin(margin);
        // Opens at its line once: what it last opened at is kept.
        let opened = self.id.with("opened");
        if let Some(at) = self.open_at.filter(|at| ui.data(|d| d.get_temp::<usize>(opened)) != Some(*at)) {
            ui.data_mut(|d| d.insert_temp(opened, at));
            area = area.vertical_scroll_offset(at.saturating_sub(1) as f32 * line_h);
        }
        let mut child = ui.new_child(UiBuilder::new().max_rect(inner).layout(Layout::top_down(Align::Min)));
        child.set_clip_rect(inner.intersect(ui.clip_rect()));
        standing_handles(&mut child);
        let mut rows = Vec::new();
        // Rows touch: `show_rows` counts the spacing between them into each row's height.
        child.spacing_mut().item_spacing.y = 0.0;
        area.show_rows(&mut child, line_h, self.lines.len(), |ui, range| {
            ui.set_min_width(wide);
            for i in range {
                let Some(line) = self.lines.get(i) else { continue };
                let colour = if matches!(line, Line::Cut(_)) { t.text_muted } else { t.text };
                let label = Label::new(Text::Data.job_as_written(&line.words(), colour)).selectable(true).wrap_mode(TextWrapMode::Extend);
                rows.push((i, ui.add(label)));
            }
        });
        ui.painter().rect_stroke(frame, radius, Stroke::new(EDGE, t.line_strong), StrokeKind::Inside);
        Shown { response, rows }
    }
}

/// Tags `shown` as `id`, its value the number of output lines `lines` holds (a cut mark is not
/// one).
pub fn tag(tags: &mut Tags, id: &str, shown: &Shown, lines: &[Line<'_>]) {
    tags.tag_value(id, &shown.response, lines.iter().filter(|l| matches!(l, Line::Text(_))).count());
}

#[cfg(test)]
mod tests {
    use egui::{Color32, Rect, Theme, vec2};

    use super::*;
    use crate::components::{ROOM, both, flat, harness_in, texts};
    use crate::theme::Text;

    /// What a test's box drew: the box, and each line laid out with its rect and whether it can
    /// be selected (it senses a drag).
    struct Seen {
        frame: Rect,
        rows: Vec<(usize, Rect, bool)>,
        tag: Option<serde_json::Value>,
    }

    /// `n` lines `line 0` …, the `long`th 300 letters long.
    fn numbered(n: usize, long: Option<usize>) -> Vec<String> {
        (0..n).map(|i| if Some(i) == long { format!("line {i} {}", "x".repeat(300)) } else { format!("line {i}") }).collect()
    }

    /// A harness drawing a box 400 wide over `text` (each a line; `cut` puts a cut mark after
    /// that many), short or not, opened at `at`.
    fn boxed(theme: Theme, text: Vec<String>, cut: Option<(usize, u64)>, short: bool, at: Option<usize>) -> egui_kittest::Harness<'static, Seen> {
        harness_in(vec2(600.0, 400.0), theme, Seen { frame: Rect::NOTHING, rows: Vec::new(), tag: None }, move |ui, s| {
            let mut lines: Vec<Line<'_>> = text.iter().map(|t| Line::Text(t.as_str())).collect();
            if let Some((after, left_out)) = cut {
                lines.insert(after, Line::Cut(left_out));
            }
            ui.add_space(ROOM);
            ui.horizontal(|ui| {
                ui.add_space(ROOM);
                ui.vertical(|ui| {
                    ui.set_width(400.0);
                    let mut b = LogBox::new("test", &lines);
                    if short {
                        b = b.short();
                    }
                    if let Some(at) = at {
                        b = b.open_at(at);
                    }
                    let shown = b.show(ui);
                    let mut tags = Tags::default();
                    tags.begin_frame();
                    tag(&mut tags, "dialog-output", &shown, &lines);
                    s.tag = tags.value("dialog-output").cloned();
                    s.frame = shown.response.rect;
                    s.rows = shown.rows.iter().map(|(i, r)| (*i, r.rect, r.sense.senses_drag())).collect();
                });
            });
        })
    }

    fn run(mut h: egui_kittest::Harness<'static, Seen>) -> egui_kittest::Harness<'static, Seen> {
        h.run_steps(3);
        h
    }

    #[test]
    fn it_shows_twelve_lines_or_six_short_in_its_edge() {
        // 12 lines of `data`'s 16, 4 above and below, the 1 px edge: 202; short, 6 lines: 106. On
        // `card`, a 1 px `line_strong` edge, corners 2; the text 8 in from the edge.
        for (theme, t) in both() {
            for (short, tall) in [(false, 202.0), (true, 106.0)] {
                let h = run(boxed(theme, numbered(40, None), None, short, None));
                let frame = h.state().frame;
                assert!((frame.height() - tall).abs() < 0.5, "{theme:?} short {short}: {frame:?}");
                let edge = flat(&h.output().shapes).into_iter().find_map(|s| match s {
                    egui::Shape::Rect(r) if r.rect == frame && r.stroke.width > 0.0 => Some(r),
                    _ => None,
                });
                let edge = edge.unwrap_or_else(|| panic!("{theme:?}: the edge"));
                assert_eq!(
                    (edge.stroke.width, edge.stroke.color, edge.corner_radius),
                    (1.0, t.line_strong, egui::CornerRadius::same(2)),
                    "{theme:?}"
                );
                let ground = flat(&h.output().shapes).into_iter().any(|s| matches!(s, egui::Shape::Rect(r) if r.rect == frame && r.fill == t.card));
                assert!(ground, "{theme:?}: on card");
                let drawn = texts(&h.output().shapes);
                let (_, first, colour) =
                    drawn.iter().find(|(w, _, _)| w == "line 0").cloned().unwrap_or_else(|| panic!("{theme:?}: line 0: {drawn:?}"));
                assert_eq!(colour, t.text, "{theme:?}: in text");
                assert!(
                    (first.left() - frame.left() - 9.0).abs() < 0.5 && (first.top() - frame.top() - 5.0).abs() < 0.5,
                    "{theme:?}: 8 and 4 in: {first:?}"
                );
            }
        }
    }

    #[test]
    fn long_lines_keep_one_row_and_it_scrolls_both_ways() {
        // A 300-letter line stays one 16 row, wider than the box; with more lines than rows too,
        // both handles stay drawn, the pointer away.
        for (theme, t) in both() {
            let h = run(boxed(theme, numbered(40, Some(1)), None, false, None));
            let frame = h.state().frame;
            let row = h.state().rows.iter().find(|(i, _, _)| *i == 1).map(|(_, r, _)| *r).unwrap_or_else(|| panic!("{theme:?}: line 1 laid out"));
            assert!((row.height() - 16.0).abs() < 0.5, "{theme:?}: one row: {row:?}");
            assert!(row.width() > frame.width(), "{theme:?}: wider than the box: {row:?}");
            let handles: Vec<_> = flat(&h.output().shapes)
                .into_iter()
                .filter_map(|s| match s {
                    egui::Shape::Rect(r) if r.fill == t.line_strong && frame.contains_rect(r.rect) => Some(r.rect),
                    _ => None,
                })
                .collect();
            let (tall, wide) = (handles.iter().filter(|r| r.height() > r.width()).count(), handles.iter().filter(|r| r.width() > r.height()).count());
            assert_eq!((tall, wide), (1, 1), "{theme:?}: a handle each way: {handles:?}");
            let h = run(boxed(theme, numbered(3, None), None, false, None));
            let frame = h.state().frame;
            let none = flat(&h.output().shapes)
                .into_iter()
                .all(|s| !matches!(s, egui::Shape::Rect(r) if r.fill == t.line_strong && frame.contains_rect(r.rect)));
            assert!(none, "{theme:?}: three short lines, no handle");
        }
    }

    #[test]
    fn its_text_can_be_selected() {
        let h = run(boxed(Theme::Light, numbered(5, None), None, false, None));
        assert!(!h.state().rows.is_empty() && h.state().rows.iter().all(|(_, _, drag)| *drag), "every line selectable: {:?}", h.state().rows);
    }

    #[test]
    fn it_opens_at_a_line_with_the_one_before_above_it() {
        let mut h = run(boxed(Theme::Light, numbered(100, None), None, false, Some(40)));
        let frame = h.state().frame;
        let at = |h: &egui_kittest::Harness<'static, Seen>, i: usize| h.state().rows.iter().find(|(n, _, _)| *n == i).map(|(_, r, _)| *r);
        let row = at(&h, 40).unwrap_or_else(|| panic!("line 40 laid out: {:?}", h.state().rows));
        assert!((row.top() - (frame.top() + 1.0 + 4.0 + 16.0)).abs() < 0.5, "second from the top: {row:?} in {frame:?}");
        h.run_steps(3);
        assert_eq!(at(&h, 40), Some(row), "it stays there: it opens there once");
    }

    #[test]
    fn a_cut_says_how_many_lines_were_left_out_in_grey() {
        for (theme, t) in both() {
            let h = run(boxed(theme, numbered(10, None), Some((3, 9312)), false, None));
            let drawn = texts(&h.output().shapes);
            let cut = drawn.iter().find(|(w, _, _)| w == "… 9,312 lines left out …").cloned();
            let (_, _, colour) = cut.unwrap_or_else(|| panic!("{theme:?}: the cut line: {drawn:?}"));
            assert_eq!(colour, t.text_muted, "{theme:?}: grey");
            let font = h.output().shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(x) if x.galley.text() == "… 9,312 lines left out …" => {
                    x.galley.job.sections.first().map(|s| s.format.font_id.clone())
                }
                _ => None,
            });
            assert_eq!(font, Some(Text::Data.font()), "{theme:?}: in data");
            assert_eq!(h.state().tag, Some(serde_json::json!(10)), "{theme:?}: tagged with the output's lines, the cut mark not one of them");
        }
    }

    #[test]
    fn ten_thousand_lines_lay_out_only_what_shows() {
        let h = run(boxed(Theme::Light, numbered(10_000, None), None, false, Some(9_000)));
        let laid = h.state().rows.len();
        assert!((12..=14).contains(&laid), "only the lines in view: {laid}");
        let drawn = texts(&h.output().shapes).len();
        assert!(drawn <= 14, "only they drawn: {drawn}");
        let _ = Color32::PLACEHOLDER;
    }
}
