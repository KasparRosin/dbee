//! The check list (`check list`, N1): a label with a count at its right (`TABLES … 3 OF 48`), and
//! under it a bordered list of names to tick, led by an All row.
//!
//! The list sits on `card` in a 1 px `line_strong` edge with corners of 2. Its rows are 26 tall:
//! 12 in, a checkbox's box, 8, the name in `data` as written (a schema before it in `text_muted`).
//! All stays at the top; the names scroll under it past [`CHECK_LIST_ROWS`] rows, or past
//! [`CHECK_LIST_SHORT_ROWS`] in a small window ([`CheckList::rows`]), their scroll handle drawn
//! then even with the pointer away (in `line_strong`), as a sign that more names follow. All is ticked when every name
//! is, off when none is, mixed between; a click on it ticks every name unless every name is
//! ticked, which unticks them all.
//!
//! The keyboard reaches the list as one stop: Tab lands on the row it last left (All at first),
//! ↑ and ↓ move along the rows, Page Up and Page Down a page at a time (the rows in view less
//! one), Home to All and End to the last name, scrolling the one reached into view; Space ticks
//! it. A row's
//! focus is its own edge, 2 px `ink` inside it.
//!
//! A list is a view: it ticks `ticked` and says what it drew ([`Shown`]); the screen tags it
//! ([`tag`]): `<prefix>-all` (value `all`, `none` or `mixed`), `<prefix>-row-<key>` for each row
//! drawn ([`Item::key`]; value: ticked), and `<prefix>-count` (value `3 of 48`).

use egui::{
    Align, Color32, CornerRadius, EventFilter, Id, Key, Layout, Rect, Response, ScrollArea, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
    WidgetInfo, WidgetType, pos2, vec2,
};

use super::checkbox::{Tick, paint_box};
use super::input::label;
use super::{Look, focus, painter, standing_handles};
use crate::automation::Tags;
use crate::theme::size::{CHECK_LIST_ROW_H, CHECK_LIST_ROWS, CHECKBOX_BOX, CHECKBOX_GAP, INSET, RADIUS_CONTROL};
use crate::theme::{Text, one_line, tokens};

/// One name in the list: a table, with its schema where the engine has schemas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item<'a> {
    pub schema: Option<&'a str>,
    pub name: &'a str,
}

impl Item<'_> {
    /// How its row is tagged: `public.orders`, or the name alone. With a schema, a `.` or `\`
    /// inside either name is escaped with `\`, so `a.b` · `c` and `a` · `b.c` stay apart.
    pub fn key(&self) -> String {
        let escaped = |n: &str| n.replace('\\', "\\\\").replace('.', "\\.");
        match self.schema {
            Some(schema) => format!("{}.{}", escaped(schema), escaped(self.name)),
            None => self.name.to_owned(),
        }
    }
}

/// A check list over `items`, `ticked` holding one flag per item.
pub struct CheckList<'a> {
    id: Id,
    label: &'a str,
    items: &'a [Item<'a>],
    ticked: &'a mut [bool],
    rows: usize,
}

/// What a list drew: its count, its All row and each name's row drawn (by index), and whether a
/// tick changed.
pub struct Shown {
    /// The bordered list.
    pub list: Rect,
    pub label: Response,
    pub count: Response,
    pub all: Response,
    pub rows: Vec<(usize, Response)>,
    pub changed: bool,
}

/// What the list keeps between frames: the row the keyboard is on (0 is All, then each name).
#[derive(Clone, Copy, Default)]
struct Kept {
    current: usize,
}

/// Whether every flag of `ticked` is on, none is, or some are: `all`, `none`, `mixed`. No names at
/// all is `none`.
pub fn all_state(ticked: &[bool]) -> &'static str {
    match (ticked.iter().filter(|t| **t).count(), ticked.len()) {
        (0, _) => "none",
        (n, len) if n == len => "all",
        _ => "mixed",
    }
}

/// The count's words, as written: `3 of 48`.
pub fn count_words(ticked: &[bool]) -> String {
    format!("{} of {}", ticked.iter().filter(|t| **t).count(), ticked.len())
}

impl<'a> CheckList<'a> {
    /// A list labelled `label` (drawn in capitals) over `items`; `ticked` is as long as `items`
    /// (extra flags are left alone, missing ones read as off). `id_salt` keeps its state apart.
    pub fn new(id_salt: impl std::hash::Hash + std::fmt::Debug, label: &'a str, items: &'a [Item<'a>], ticked: &'a mut [bool]) -> CheckList<'a> {
        CheckList { id: Id::new(("dbee-check-list", id_salt)), label, items, ticked, rows: CHECK_LIST_ROWS }
    }

    /// Shows `rows` rows, All among them, before the names scroll (at least 2).
    pub fn rows(mut self, rows: usize) -> CheckList<'a> {
        self.rows = rows.max(2);
        self
    }

    /// Draws it as wide as `ui`.
    pub fn show(self, ui: &mut Ui) -> Shown {
        let t = tokens(ui.ctx());
        let n = self.items.len().min(self.ticked.len());
        let ticked = self.ticked.get(..n).unwrap_or_default();
        let mut kept: Kept = ui.ctx().data(|d| d.get_temp(self.id)).unwrap_or_default();
        kept.current = kept.current.min(n);

        // The keyboard first: the row it moves to takes the focus this frame, and is scrolled into
        // view as it is drawn.
        let mut moved = false;
        if ui.memory(|m| m.has_focus(row_id(self.id, kept.current))) {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(row_id(self.id, kept.current), EventFilter { vertical_arrows: true, ..EventFilter::default() })
            });
            // A page is the rows in view less one, so the row left stays in view.
            let page = self.rows.saturating_sub(1).max(1);
            let pressed = |key| ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
            let to = if pressed(Key::ArrowDown) {
                (kept.current + 1).min(n)
            } else if pressed(Key::ArrowUp) {
                kept.current.saturating_sub(1)
            } else if pressed(Key::PageDown) {
                kept.current.saturating_add(page).min(n)
            } else if pressed(Key::PageUp) {
                kept.current.saturating_sub(page)
            } else if pressed(Key::Home) {
                0
            } else if pressed(Key::End) {
                n
            } else {
                kept.current
            };
            if to != kept.current {
                kept.current = to;
                ui.memory_mut(|m| m.request_focus(row_id(self.id, to)));
                moved = true;
            }
        }

        let count_text = count_words(ticked);
        let mut count = None;
        let label_r = label(ui, self.label, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let galley = ui.painter().layout_job(Text::Label.job(&count_text, t.text_muted));
                let (rect, r) = ui.allocate_exact_size(galley.size(), Sense::hover());
                painter(ui).galley(rect.min, galley, t.text_muted);
                r.widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, count_text.clone()));
                count = Some(r);
            });
        });
        let count = count.unwrap_or_else(|| label_r.clone());

        let width = ui.available_width();
        let (outer, _) = ui.allocate_exact_size(vec2(width, self.rows as f32 * CHECK_LIST_ROW_H), Sense::hover());
        let radius = CornerRadius::same(RADIUS_CONTROL);
        ui.painter().rect_filled(outer, radius, t.card);
        let inner = outer.shrink(1.0);
        let mut changed = false;
        let mut clicked_row = None;

        // All, pinned at the top.
        let all_tick = match all_state(ticked) {
            "all" => Tick::On,
            "none" => Tick::Off,
            _ => Tick::Mixed,
        };
        let all_rect = Rect::from_min_size(inner.min, vec2(inner.width(), CHECK_LIST_ROW_H - 1.0));
        let all = row(ui, self.id, 0, all_rect, all_tick, None, "All", kept.current);
        if all.clicked() {
            let to = all_tick != Tick::On;
            self.ticked.iter_mut().take(n).for_each(|f| *f = to);
            changed = true;
            clicked_row = Some(0);
        }
        ui.painter().hline(inner.x_range(), all_rect.bottom() + 0.5, Stroke::new(1.0, t.line));

        // The names, scrolling under it.
        let names = Rect::from_min_max(pos2(inner.left(), outer.top() + CHECK_LIST_ROW_H), inner.max);
        let mut rows = Vec::new();
        // Only the rows in view are drawn and take part, and the keyboard's row, so it can take the
        // focus: a list of thousands of names costs only what shows.
        let area = ScrollArea::vertical()
            .id_salt(self.id.with("names"))
            .auto_shrink(false)
            .animated(false)
            .min_scrolled_height(0.0)
            .max_height(names.height());
        let mut child = ui.new_child(UiBuilder::new().max_rect(names).layout(Layout::top_down(Align::Min)));
        child.set_clip_rect(names.intersect(ui.clip_rect()));
        // The handle stays drawn while there are more names than rows.
        standing_handles(&mut child);
        area.show(&mut child, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for i in 0..n {
                let (Some(item), Some(on)) = (self.items.get(i), self.ticked.get(i).copied()) else { continue };
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), CHECK_LIST_ROW_H), Sense::hover());
                if i + 1 != kept.current && !ui.is_rect_visible(rect) {
                    continue;
                }
                let tick = if on { Tick::On } else { Tick::Off };
                let r = row(ui, self.id, i + 1, rect, tick, item.schema, item.name, kept.current);
                if r.clicked() {
                    if let Some(f) = self.ticked.get_mut(i) {
                        *f = !*f;
                    }
                    changed = true;
                    clicked_row = Some(i + 1);
                }
                if moved && i + 1 == kept.current {
                    r.scroll_to_me(None);
                }
                rows.push((i, r));
            }
        });
        ui.painter().rect_stroke(outer, radius, Stroke::new(1.0, t.line_strong), StrokeKind::Inside);

        if let Some(row) = clicked_row {
            kept.current = row;
            if !ui.memory(|m| m.has_focus(row_id(self.id, row))) {
                ui.memory_mut(|m| m.request_focus(row_id(self.id, row)));
            }
        }
        ui.ctx().data_mut(|d| d.insert_temp(self.id, kept));
        Shown { list: outer, label: label_r, count, all, rows, changed }
    }
}

/// Row `row`'s id in the list `list` (0 is All).
fn row_id(list: Id, row: usize) -> Id {
    list.with(("row", row))
}

/// Row `row` (0 is All) of the list `list` in `rect`: its box showing `tick`, then `schema.` and
/// `name`. Only the keyboard's row, `current`, takes focus.
fn row(ui: &Ui, list: Id, row: usize, rect: Rect, tick: Tick, schema: Option<&str>, name: &str, current: usize) -> Response {
    let sense = if row == current { Sense::click() } else { Sense::CLICK };
    let r = ui.interact(rect, row_id(list, row), sense);
    let says = match schema {
        Some(schema) => format!("{schema}.{name}"),
        None => name.to_owned(),
    };
    let on = tick == Tick::On;
    r.widget_info(|| WidgetInfo::selected(WidgetType::Checkbox, ui.is_enabled(), on, &says));
    if !ui.is_rect_visible(rect) {
        return r;
    }
    let t = tokens(ui.ctx());
    let look = Look::of(ui, &r);
    let p = painter(ui).with_clip_rect(rect.intersect(ui.clip_rect()));
    if look.hovered && !look.disabled {
        p.rect_filled(rect, CornerRadius::ZERO, t.hover);
    }
    let boxed = Rect::from_min_size(pos2(rect.left() + INSET - 1.0, rect.center().y - CHECKBOX_BOX / 2.0), Vec2::splat(CHECKBOX_BOX));
    paint_box(&p, t, boxed, tick, look.disabled);
    let colour = if look.disabled { t.text_faint } else { t.text };
    let mut job = egui::text::LayoutJob::default();
    if row == 0 {
        job = Text::Body.job_as_written(name, colour);
    } else {
        if let Some(schema) = schema {
            job.append(&format!("{}.", one_line(schema)), 0.0, Text::Data.format(if look.disabled { t.text_faint } else { t.text_muted }));
        }
        job.append(&one_line(name), 0.0, Text::Data.format(colour));
    }
    job.wrap = egui::text::TextWrapping::truncate_at_width((rect.right() - boxed.right() - CHECKBOX_GAP - INSET).max(1.0));
    let galley = p.layout_job(job);
    p.galley(pos2(boxed.right() + CHECKBOX_GAP, rect.center().y - galley.size().y / 2.0), galley, Color32::PLACEHOLDER);
    if look.focused {
        focus::own_edge(&p, rect, 0);
    }
    r
}

/// Tags what `shown` drew under `prefix`: `<prefix>-all` (`all`, `none`, `mixed`), each drawn row
/// `<prefix>-row-<schema.name>` (ticked or not) and `<prefix>-count` (`3 of 48`). The rows have
/// their own part of the id, so a table named `all` or `count` does not take All's or the
/// count's.
pub(crate) fn tag(tags: &mut Tags, prefix: &str, items: &[Item<'_>], ticked: &[bool], shown: &Shown) {
    tags.tag_value(&format!("{prefix}-all"), &shown.all, all_state(ticked));
    tags.tag_value(&format!("{prefix}-count"), &shown.count, count_words(ticked));
    for (i, r) in &shown.rows {
        if let (Some(item), Some(on)) = (items.get(*i), ticked.get(*i)) {
            tags.tag_value(&format!("{prefix}-row-{}", item.key()), r, *on);
        }
    }
}

#[cfg(test)]
mod tests {
    use egui::{Key, Theme};
    use egui_kittest::kittest::Queryable;

    use super::*;
    use crate::components::{ROOM, both, fills_in, harness_in, texts};

    const NAMES: [&str; 20] = [
        "Orders",
        "customers",
        "dealers",
        "events",
        "invoices",
        "line_items",
        "payments",
        "prices",
        "products",
        "refunds",
        "regions",
        "returns",
        "reviews",
        "shipments",
        "stock",
        "suppliers",
        "taxes",
        "users",
        "vendors",
        "zones",
    ];

    struct State {
        ticked: Vec<bool>,
        rows: usize,
        list: Rect,
        all: Rect,
        drawn: Vec<(usize, Rect)>,
        view: Rect,
        changed: bool,
    }

    fn list(theme: Theme, ticked: Vec<bool>, rows: usize) -> egui_kittest::Harness<'static, State> {
        let state = State { ticked, rows, list: Rect::NOTHING, all: Rect::NOTHING, drawn: Vec::new(), view: Rect::NOTHING, changed: false };
        let mut h = harness_in(vec2(500.0, 400.0), theme, state, |ui, s| {
            ui.add_space(ROOM);
            ui.horizontal(|ui| {
                ui.add_space(ROOM);
                ui.vertical(|ui| {
                    ui.set_width(360.0);
                    ui.add(crate::components::button::TextButton::new("Before"));
                    let items: Vec<Item<'_>> = NAMES.iter().map(|n| Item { schema: Some("public"), name: n }).collect();
                    let rows = s.rows;
                    let shown = CheckList::new("tables", "Tables", &items, &mut s.ticked).rows(rows).show(ui);
                    s.list = shown.list;
                    s.all = shown.all.rect;
                    s.view = Rect::from_min_max(pos2(shown.list.left(), shown.list.top() + CHECK_LIST_ROW_H), shown.list.max);
                    s.drawn = shown.rows.iter().map(|(i, r)| (*i, r.rect)).collect();
                    s.changed |= shown.changed;
                });
            });
        });
        h.run_steps(2);
        h
    }

    /// Only the rows in view take part (a list of thousands costs what shows): All aside, the
    /// first five names of twenty at six rows.
    #[test]
    fn only_the_rows_in_view_are_drawn() {
        let h = list(Theme::Light, vec![false; 20], CHECK_LIST_ROWS);
        let drawn: Vec<usize> = h.state().drawn.iter().map(|(i, _)| *i).collect();
        assert_eq!(drawn, (0..CHECK_LIST_ROWS - 1).collect::<Vec<_>>());
    }

    /// A dot inside a schema or a table name does not make two rows one id: `a.b` · `c` and `a`
    /// · `b.c` are tagged apart; a name without one reads as before.
    #[test]
    fn a_dot_in_a_name_does_not_join_two_rows() {
        let one = Item { schema: Some("a.b"), name: "c" }.key();
        let other = Item { schema: Some("a"), name: "b.c" }.key();
        assert_ne!(one, other);
        assert_eq!(Item { schema: Some("public"), name: "orders" }.key(), "public.orders");
        assert_eq!(Item { schema: None, name: "a.b" }.key(), "a.b", "without a schema nothing can join");
    }

    #[test]
    fn all_reads_and_cycles() {
        assert_eq!(all_state(&[true, true]), "all");
        assert_eq!(all_state(&[false, false]), "none");
        assert_eq!(all_state(&[true, false]), "mixed");
        assert_eq!(all_state(&[]), "none");
        assert_eq!(count_words(&[true, false, true]), "2 of 3");
        // Ticked → none; mixed → all; none → all.
        for (from, to) in [(vec![true; 20], false), ([vec![true; 3], vec![false; 17]].concat(), true), (vec![false; 20], true)] {
            let mut h = list(Theme::Light, from.clone(), CHECK_LIST_ROWS);
            h.get_by_label("All").click();
            h.run_steps(2);
            assert_eq!(h.state().ticked, vec![to; 20], "from {}", all_state(&from));
            assert!(h.state().changed);
        }
    }

    #[test]
    fn it_is_tagged_under_its_prefix() {
        struct S {
            ticked: Vec<bool>,
            tags: Tags,
        }
        let mut h = harness_in(vec2(500.0, 400.0), Theme::Light, S { ticked: vec![true, false, false], tags: Tags::default() }, |ui, s| {
            let items = [
                Item { schema: Some("public"), name: "Orders" },
                Item { schema: Some("public"), name: "events" },
                Item { schema: None, name: "notes" },
            ];
            s.tags.begin_frame();
            let shown = CheckList::new("t", "Tables", &items, &mut s.ticked).show(ui);
            tag(&mut s.tags, "dialog-tables", &items, &s.ticked, &shown);
        });
        h.run_steps(2);
        let tags = &h.state().tags;
        assert_eq!(tags.value("dialog-tables-all"), Some(&serde_json::json!("mixed")));
        assert_eq!(tags.value("dialog-tables-count"), Some(&serde_json::json!("1 of 3")));
        assert_eq!(tags.value("dialog-tables-row-public.Orders"), Some(&serde_json::json!(true)), "the name as written");
        assert_eq!(tags.value("dialog-tables-row-notes"), Some(&serde_json::json!(false)), "no schema: the name alone");
    }

    #[test]
    fn a_table_named_all_or_count_gets_its_own_row_id() {
        struct S {
            ticked: Vec<bool>,
            tags: Tags,
        }
        let mut h = harness_in(vec2(500.0, 400.0), Theme::Light, S { ticked: vec![true, false], tags: Tags::default() }, |ui, s| {
            let items = [Item { schema: None, name: "all" }, Item { schema: None, name: "count" }];
            s.tags.begin_frame();
            let shown = CheckList::new("t", "Tables", &items, &mut s.ticked).show(ui);
            tag(&mut s.tags, "dialog-tables", &items, &s.ticked, &shown);
        });
        h.run_steps(2);
        let tags = &h.state().tags;
        assert_eq!(tags.value("dialog-tables-all"), Some(&serde_json::json!("mixed")), "the All box keeps its id");
        assert_eq!(tags.value("dialog-tables-count"), Some(&serde_json::json!("1 of 2")), "the count keeps its id");
        assert_eq!(tags.value("dialog-tables-row-all"), Some(&serde_json::json!(true)), "the table named all");
        assert_eq!(tags.value("dialog-tables-row-count"), Some(&serde_json::json!(false)), "the table named count");
    }

    #[test]
    fn the_mixed_all_has_its_look() {
        for (theme, t) in both() {
            let h = list(theme, [vec![true; 3], vec![false; 17]].concat(), CHECK_LIST_ROWS);
            let all = h.state().all;
            let boxed = Rect::from_min_size(pos2(all.left() + 11.0, all.center().y - 7.0), Vec2::splat(14.0));
            assert!(fills_in(&h.output().shapes, all).contains(&(boxed, t.ink)), "{theme:?}: the mixed box in ink at {boxed:?}");
            let dash = crate::components::flat(&h.output().shapes).into_iter().any(|s| match s {
                egui::Shape::LineSegment { points, stroke } => {
                    stroke.color == t.on_ink && (points[1].x - points[0].x - 8.0).abs() < 0.01 && (points[0].y - boxed.center().y).abs() < 0.01
                }
                _ => false,
            });
            assert!(dash, "{theme:?}: the 8 wide dash in on_ink");
        }
    }

    #[test]
    fn its_parts_sit_on_the_grid_and_names_keep_their_case() {
        for (theme, t) in both() {
            let h = list(theme, vec![false; 20], CHECK_LIST_ROWS);
            let s = h.state();
            assert_eq!(s.list.height(), 156.0, "{theme:?}: six rows of 26");
            assert_eq!(s.all.height(), 25.0, "{theme:?}: All 26 with its line under it, inside the edge");
            let drawn = texts(&h.output().shapes);
            let find = |w: &str| drawn.iter().find(|(s, _, _)| s == w).map(|(_, r, c)| (*r, *c));
            let (tables, c) = find("TABLES").unwrap_or_else(|| panic!("{theme:?}: the label: {drawn:?}"));
            assert_eq!(c, t.text_muted);
            let (count, _) = find("0 OF 20").unwrap_or_else(|| panic!("{theme:?}: the count: {drawn:?}"));
            assert!((count.right() - s.list.right()).abs() <= 1.0 && tables.left() == s.list.left(), "{theme:?}: label left, count right");
            assert!((s.list.top() - tables.bottom() - 4.0).abs() <= 1.0, "{theme:?}: 4 above the list");
            let (schema, c) = find("public.").unwrap_or_else(|| panic!("{theme:?}: the schema: {drawn:?}"));
            assert_eq!(c, t.text_muted, "{theme:?}: the schema in text_muted");
            let (_, c) = find("Orders").unwrap_or_else(|| panic!("{theme:?}: the name as written: {drawn:?}"));
            assert_eq!(c, t.text, "{theme:?}: the name in text");
            assert!((schema.left() - (s.list.left() + 12.0 + 14.0 + 8.0)).abs() <= 0.5, "{theme:?}: 12, the box, 8, the name");
            assert!(!drawn.iter().any(|(w, _, _)| w.contains("ORDERS") || w.contains("PUBLIC")), "{theme:?}: never in capitals");
        }
    }

    #[test]
    fn the_short_form_is_all_and_three_names() {
        let h = list(Theme::Light, vec![true; 20], CHECK_LIST_SHORT_ROWS_FOR_TEST);
        assert_eq!(h.state().list.height(), 104.0, "four rows of 26");
        let view = h.state().view;
        assert!(h.state().drawn.iter().all(|(_, r)| r.top() >= view.top() - 0.5), "nothing above the names' view");
        let seen = h.state().drawn.iter().filter(|(_, r)| r.bottom() <= view.bottom() + 0.5 && r.top() >= view.top() - 0.5).count();
        assert_eq!(seen, 3, "three names show under All, the rest scroll: {:?}", h.state().drawn);
        // What scrolls is cut at the list's edge: no name shows under it.
        let list = h.state().list;
        for c in &h.output().shapes {
            if let egui::Shape::Text(t) = &c.shape
                && t.galley.text().starts_with("public.")
            {
                assert!(c.clip_rect.bottom() <= list.bottom(), "`{}` clipped at {:?}, past the list {list:?}", t.galley.text(), c.clip_rect);
            }
        }
    }

    const CHECK_LIST_SHORT_ROWS_FOR_TEST: usize = crate::theme::size::CHECK_LIST_SHORT_ROWS;

    #[test]
    fn the_keyboard_moves_along_ticks_and_scrolls() {
        let mut h = list(Theme::Light, vec![false; 20], CHECK_LIST_ROWS);
        h.key_press(Key::Tab);
        h.run();
        h.key_press(Key::Tab);
        h.run();
        h.key_press(Key::ArrowDown);
        h.run();
        h.key_press(Key::ArrowDown);
        h.run();
        h.key_press(Key::Space);
        h.run_steps(2);
        assert_eq!(h.state().ticked.iter().position(|t| *t), Some(1), "↓↓ Space ticks the second name: {:?}", h.state().ticked);
        h.key_press(Key::ArrowUp);
        h.run();
        h.key_press(Key::ArrowUp);
        h.run();
        h.key_press(Key::Space);
        h.run_steps(2);
        assert!(h.state().ticked.iter().all(|t| *t), "↑↑ to All, Space ticks every name");
        for _ in 0..12 {
            h.key_press(Key::ArrowDown);
            h.run();
        }
        h.run_steps(2);
        let s = h.state();
        let row = s.drawn.iter().find(|(i, _)| *i == 11).map(|(_, r)| *r).unwrap_or_else(|| panic!("row 12 drawn: {:?}", s.drawn));
        assert!(row.top() >= s.view.top() - 0.5 && row.bottom() <= s.view.bottom() + 0.5, "scrolled into view: {row:?} in {:?}", s.view);
        h.key_press(Key::Space);
        h.run_steps(2);
        assert!(!h.state().ticked[11], "Space on the twelfth unticks it");
        assert!(h.state().ticked.iter().filter(|t| **t).count() == 19);
    }

    /// Page Down and Page Up move a page at a time (the rows in view less one), Home to All and
    /// End to the last name, which is scrolled into view.
    #[test]
    fn page_keys_home_and_end_move_the_keyboard() {
        let mut h = list(Theme::Light, vec![false; 20], CHECK_LIST_ROWS);
        let press = |h: &mut egui_kittest::Harness<'static, State>, key: Key| {
            h.key_press(key);
            h.run();
        };
        let ticked = |h: &egui_kittest::Harness<'static, State>| -> Vec<usize> {
            h.state().ticked.iter().enumerate().filter(|(_, t)| **t).map(|(i, _)| i).collect()
        };
        press(&mut h, Key::Tab);
        press(&mut h, Key::Tab);
        let page = CHECK_LIST_ROWS - 1;
        press(&mut h, Key::PageDown);
        press(&mut h, Key::Space);
        assert_eq!(ticked(&h), [page - 1], "Page Down from All: a page down");
        press(&mut h, Key::End);
        press(&mut h, Key::Space);
        h.run_steps(2);
        assert_eq!(ticked(&h), [page - 1, 19], "End: the last name");
        let s = h.state();
        let row = s.drawn.iter().find(|(i, _)| *i == 19).map(|(_, r)| *r).unwrap_or_else(|| panic!("the last row drawn: {:?}", s.drawn));
        assert!(row.top() >= s.view.top() - 0.5 && row.bottom() <= s.view.bottom() + 0.5, "scrolled into view: {row:?} in {:?}", s.view);
        press(&mut h, Key::PageUp);
        press(&mut h, Key::Space);
        assert_eq!(ticked(&h), [page - 1, 19 - page, 19], "Page Up: a page up");
        press(&mut h, Key::Home);
        press(&mut h, Key::Space);
        assert_eq!(ticked(&h).len(), 20, "Home: All, whose Space ticks every name");
    }

    /// The handles drawn at the names' right edge (within 12 of it), seen (filled and not clear),
    /// and their colours.
    fn handles(h: &egui_kittest::Harness<'static, State>) -> Vec<(Rect, egui::Color32)> {
        let view = h.state().view;
        crate::components::flat(&h.output().shapes)
            .into_iter()
            .filter_map(|s| match s {
                egui::Shape::Rect(r)
                    if r.fill.a() > 0 && view.contains_rect(r.rect) && r.rect.left() > view.right() - 12.0 && r.rect.width() < 12.0 =>
                {
                    Some((r.rect, r.fill))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn more_names_than_rows_show_a_standing_handle() {
        // Rows that fit exactly give no sign that more names follow, and egui's floating bar
        // shows only under the pointer: past its rows the list keeps its handle drawn in
        // `line_strong`, as tall as the share of the names in view; a list that fits draws none.
        for (theme, t) in both() {
            let h = list(theme, vec![false; 20], CHECK_LIST_ROWS);
            let view = h.state().view;
            let drawn = handles(&h);
            assert_eq!(drawn.len(), 1, "{theme:?}: one handle, the pointer away: {drawn:?}");
            let (handle, colour) = drawn[0];
            assert_eq!(colour, t.line_strong, "{theme:?}: in line_strong");
            let share = handle.height() / view.height();
            assert!((0.15..0.4).contains(&share), "{theme:?}: about 5 of 20 names tall: {share}");
            assert!(handles(&list(theme, vec![false; 3], CHECK_LIST_ROWS)).is_empty(), "{theme:?}: three names fit, no handle");
        }
    }
}
