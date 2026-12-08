//! The dialog (`dialog`) over the scrim (`scrim`): every dialog in the app is this card, centred
//! near the top of the window over a scrim that covers the window. A click on the scrim does
//! nothing; Escape presses the dialog's cancel button.
//!
//! A dialog is laid out top to bottom: its title (`title`) and, 6 under it, its text (`body`, the
//! names in it in `data`, wrapping); 20 under that its body (a field, a checkbox: whatever the screen puts there, 12
//! apart); 20 under that its buttons, the first on the right, 8 apart, each at least 80 wide.
//! The buttons are drawn from the left, so Tab reaches them in the order they read.
//!
//! A dialog is 440 wide, or wide ([`Dialog::wide`]): 640, or the window less 16 either side when
//! that is narrower. When the card would pass the window's bottom (less 16), its body scrolls
//! between the text and the buttons, which are always drawn; a 1 px `raised_line` marks each end of the
//! scrolling body then, and the control the keyboard reaches is scrolled into view. A scrolling body
//! scrolls by the wheel and by keys: Page Down and Page Up from anywhere in the dialog, and the arrows,
//! Home and End once Tab has reached the body itself (after its last control, before the buttons;
//! a 2 px `ink` box marks it then).

use egui::{
    Align, Align2, Context, CornerRadius, EventFilter, Frame, Id, Key, Label, Layout, Margin, Modal, Modifiers, Response, ScrollArea, Sense, Stroke,
    StrokeKind, Ui, vec2,
};

use super::button::BoxButton;
use crate::theme::size::{
    BUTTON_H, DIALOG_BODY_GAP, DIALOG_BUTTON_GAP, DIALOG_BUTTON_MIN_W, DIALOG_GAP, DIALOG_HEAD_GAP, DIALOG_MARGIN, DIALOG_PAD, DIALOG_W,
    DIALOG_WIDE_W, FOCUS_W, RADIUS_FLOAT,
};
use crate::theme::{Text, Tokens, Words, float_shadow, tokens};

/// The dialog's edge.
const EDGE: f32 = 1.0;
/// How far down the window a dialog's top sits: this share of the window's height, at most `TOP`.
const TOP_SHARE: f32 = 0.18;
const TOP: f32 = 140.0;
/// How far an arrow key scrolls a dialog's body; a page is the body's view less this.
const KEY_STEP: f32 = 40.0;

/// How a dialog's button looks: the main answer (`ink`), a destructive one (`danger`), or the
/// others (an outline: Cancel).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Primary,
    Outline,
    Danger,
}

/// One of a dialog's buttons: its words, its look, whether it is on, and the automation id the
/// screen tags it with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Button {
    pub label: &'static str,
    pub style: Style,
    pub enabled: bool,
    pub tag: &'static str,
}

impl Button {
    pub fn primary(label: &'static str, tag: &'static str) -> Button {
        Button { label, style: Style::Primary, enabled: true, tag }
    }

    pub fn outline(label: &'static str, tag: &'static str) -> Button {
        Button { label, style: Style::Outline, enabled: true, tag }
    }

    pub fn danger(label: &'static str, tag: &'static str) -> Button {
        Button { label, style: Style::Danger, enabled: true, tag }
    }

    /// On, or off.
    pub fn enabled(mut self, on: bool) -> Button {
        self.enabled = on;
        self
    }

    fn boxed(&self) -> BoxButton<'static> {
        let button = match self.style {
            Style::Primary => BoxButton::primary(self.label),
            Style::Outline => BoxButton::outline(self.label),
            Style::Danger => BoxButton::danger(self.label),
        };
        button.min_width(DIALOG_BUTTON_MIN_W)
    }
}

/// What a dialog drew this frame.
pub struct Shown {
    /// The button pressed: clicked, or Enter or Space on it, or Escape for the last one.
    pub pressed: Option<usize>,
    /// Its text, if it has one.
    pub text: Option<Response>,
    /// Each button as drawn (on or off as the body left it), in the order given.
    pub buttons: Vec<(Button, Response)>,
    /// Enter was pressed for the main button ([`Dialog::enter_presses_main`]).
    pub entered: bool,
    /// The scrolling body itself, which the keyboard can reach, while the body scrolls.
    pub body: Option<Response>,
}

type Body<'a> = Box<dyn FnOnce(&mut Ui, &mut [Button]) + 'a>;

/// A dialog: a title, a text, a body (fields, checkboxes) and its buttons.
pub struct Dialog<'a> {
    id: Id,
    title: &'a str,
    text: Option<Words>,
    body: Option<Body<'a>>,
    buttons: Vec<Button>,
    wide: bool,
    enter: bool,
}

impl<'a> Dialog<'a> {
    pub fn new(id: Id, title: &'a str) -> Dialog<'a> {
        Dialog { id, title, text: None, body: None, buttons: Vec::new(), wide: false, enter: false }
    }

    /// Enter presses the main button from anywhere in the dialog but a focused button (which
    /// takes Enter itself) or an open list (which picks with it): [`Shown::entered`]. The body
    /// never sees that Enter, so a choice or a check box does not act on it.
    pub fn enter_presses_main(mut self) -> Dialog<'a> {
        self.enter = true;
        self
    }

    /// Wide: [`DIALOG_WIDE_W`], or the window less [`DIALOG_MARGIN`] either side when that is
    /// narrower (a tool's output).
    pub fn wide(mut self) -> Dialog<'a> {
        self.wide = true;
        self
    }

    /// Its card's width in a window `window` wide.
    fn width(&self, window: f32) -> f32 {
        if self.wide { DIALOG_WIDE_W.min(window - 2.0 * DIALOG_MARGIN).max(DIALOG_W.min(window)) } else { DIALOG_W }
    }

    /// The words under the title.
    pub fn text(mut self, words: impl Into<Words>) -> Dialog<'a> {
        self.text = Some(words.into());
        self
    }

    /// What goes between the text and the buttons. It gets the buttons too, to turn one on or off
    /// by what was typed this frame.
    pub fn body(mut self, add: impl FnOnce(&mut Ui, &mut [Button]) + 'a) -> Dialog<'a> {
        self.body = Some(Box::new(add));
        self
    }

    /// The buttons, the first on the right; the last one is the cancel (Escape presses it).
    pub fn buttons(mut self, buttons: impl Into<Vec<Button>>) -> Dialog<'a> {
        self.buttons = buttons.into();
        self
    }

    /// Shows it over the scrim, centred near the top of the window.
    pub fn show(self, ctx: &Context) -> Shown {
        // Taken before the body draws, so no field, choice, check box or row in it acts on it.
        let entered = self.enter
            && !egui::Popup::is_any_open(ctx)
            && !super::button::button_has_focus(ctx)
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        let t = tokens(ctx);
        let window = ctx.content_rect();
        // A fixed top left corner: egui's first frame of it (its sizing pass) puts every widget
        // where the frames after it do, so a click on a rect from `ui.inspect` lands.
        let width = self.width(window.width());
        let corner = vec2(((window.width() - width) / 2.0).max(0.0), (window.height() * TOP_SHARE).min(TOP));
        // The sizing pass lays the content out in the default size: all the height below the
        // corner, so no row gets less room than in the frames after it.
        let below = (window.height() - corner.y).max(1.0);
        // The card ends at least this far above the window's bottom; past that its body scrolls.
        let most = (below - DIALOG_MARGIN).max(1.0);
        // No fade-in: a screenshot right after a dialog opens shows it as it is.
        let area = Modal::default_area(self.id).anchor(Align2::LEFT_TOP, corner).default_size(vec2(width, below)).fade_in(false);
        let cancel = self.buttons.len().checked_sub(1);
        let modal = Modal::new(self.id).area(area).frame(frame(t)).backdrop_color(t.scrim).show(ctx, |ui| self.content(ui, width, most));
        let mut shown = modal.inner;
        shown.entered = entered;
        // A click on the scrim (the modal's backdrop) does nothing.
        let escape = || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        if shown.pressed.is_none() && modal.is_top_modal && !modal.any_popup_open && escape() {
            shown.pressed = cancel;
        }
        shown
    }

    /// Draws it where `ui` puts it, with no scrim and room for all of it (the showcase).
    pub fn in_place(self, ui: &mut Ui) -> Shown {
        let t = tokens(ui.ctx());
        let width = self.width(ui.ctx().content_rect().width());
        frame(t).show(ui, |ui| self.content(ui, width, f32::INFINITY)).inner
    }

    /// Its content in a card `card` wide and at most `most` tall: the body scrolls past that.
    fn content(self, ui: &mut Ui, card: f32, most: f32) -> Shown {
        let Dialog { id, title, text, body, mut buttons, .. } = self;
        let width = inside_width(card);
        ui.set_width(width);
        let top = ui.cursor().top();
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add(Label::new(Text::Title.rich_as_written(title)).wrap());
            let text = text.map(|words| {
                ui.add_space(DIALOG_HEAD_GAP);
                ui.add(Label::new(words.job(tokens(ui.ctx()).text)).wrap())
            });
            let mut keys = None;
            if let Some(body) = body {
                ui.add_space(DIALOG_GAP);
                // What is left for the body once the head above it, the buttons and the
                // card's padding and edges have their room.
                let fixed = (ui.cursor().top() - top) + DIALOG_GAP + BUTTON_H + 2.0 * (f32::from(DIALOG_PAD) + EDGE);
                let room = (most - fixed).max(BUTTON_H);
                let t = tokens(ui.ctx());
                // A scroll the body asks for (a control brought into view, a key) shows in the
                // next frame. egui steps an animated one only after it has placed the content,
                // so the controls would stay put for that frame and move in the one after,
                // whatever the animation, `ScrollAnimation::none()` too.
                let mut area = ScrollArea::vertical().id_salt(id.with("body")).max_height(room).auto_shrink([false, true]).animated(false);
                // egui lays the card out in the size it had in the frame before, which would
                // give a body that grows only the gap and the buttons' row more a frame: the
                // body takes its room, or its content when that is shorter, in every frame. In
                // place there is no limit to take.
                if room.is_finite() {
                    area = area.min_scrolled_height(room);
                }
                let scrolled = area.show(ui, |ui| {
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing.y = DIALOG_BODY_GAP;
                    body(ui, &mut buttons);
                    // The body as a stop of Tab, after its controls, while it scrolls (as it did
                    // in the frame before): the arrows, Home and End scroll it then.
                    let scrolls = ui.data(|d| d.get_temp::<bool>(id.with("scrolls"))).unwrap_or(false);
                    keys = scrolls.then(|| {
                        let r = ui.interact(ui.clip_rect(), id.with("body-keys"), Sense::focusable_noninteractive());
                        by_keys(ui, &r);
                        r
                    });
                    // The control the keyboard just reached is scrolled into view (egui leaves it
                    // where it is). Not in a frame with a press: reading a response then gives up
                    // the keyboard (egui's click-elsewhere rule), so a field focused in the frame
                    // of the click that opened the dialog would lose it; and a click lands on
                    // what is in view anyway.
                    let kept = id.with("focus");
                    let focused = ui.memory(|m| m.focused());
                    let pressed = ui.input(|i| i.pointer.any_pressed() || i.pointer.any_click());
                    if ui.data(|d| d.get_temp::<Option<Id>>(kept)) != Some(focused) {
                        ui.data_mut(|d| d.insert_temp(kept, focused));
                        let reached = focused.filter(|_| !pressed).and_then(|f| ui.ctx().read_response(f));
                        if let Some(r) = reached.filter(|r| ui.min_rect().contains_rect(r.rect)) {
                            ui.scroll_to_rect(r.rect, None);
                        }
                    }
                });
                let view = scrolled.inner_rect;
                let scrolls = scrolled.content_size.y > view.height() + 0.5;
                ui.data_mut(|d| d.insert_temp(id.with("scrolls"), scrolls));
                if scrolls {
                    let line = Stroke::new(EDGE, t.raised_line);
                    ui.painter().hline(view.x_range(), view.top() - 0.5, line);
                    ui.painter().hline(view.x_range(), view.bottom() + 0.5, line);
                }
                if keys.as_ref().is_some_and(Response::has_focus) {
                    ui.painter().rect_stroke(view, CornerRadius::ZERO, Stroke::new(FOCUS_W, t.ink), StrokeKind::Outside);
                }
            }
            ui.add_space(DIALOG_GAP);
            let drawn = row(ui, &buttons, width);
            let pressed = drawn.iter().position(Response::clicked);
            Shown { pressed, text, buttons: buttons.into_iter().zip(drawn).collect(), entered: false, body: keys }
        })
        .inner
    }
}

/// Scrolls the body `ui` by keys: Page Down and Page Up while no list is open; the arrows, Home
/// and End while `keys`, the body itself, has the keyboard (the arrows then scroll, not move the
/// keyboard to another control).
fn by_keys(ui: &Ui, keys: &Response) {
    let page = (ui.clip_rect().height() - KEY_STEP).max(KEY_STEP);
    let focused = keys.has_focus();
    if focused {
        ui.memory_mut(|m| m.set_focus_lock_filter(keys.id, EventFilter { vertical_arrows: true, ..EventFilter::default() }));
    }
    let open = egui::Popup::is_any_open(ui.ctx());
    let dy = ui.input_mut(|i| {
        let mut dy = 0.0;
        let mut take = |key: Key, by: f32| {
            if i.consume_key(Modifiers::NONE, key) {
                dy += by;
            }
        };
        if !open {
            take(Key::PageDown, -page);
            take(Key::PageUp, page);
        }
        if focused {
            take(Key::ArrowDown, -KEY_STEP);
            take(Key::ArrowUp, KEY_STEP);
            take(Key::End, f32::NEG_INFINITY);
            take(Key::Home, f32::INFINITY);
        }
        dy
    });
    if dy != 0.0 {
        // Home and End: as far as the body goes.
        let far = ui.min_rect().height().max(page) * 2.0;
        ui.scroll_with_delta_animation(vec2(0.0, dy.clamp(-far, far)), egui::style::ScrollAnimation::none());
    }
}

/// The width inside a card `card` wide, inside its edge and padding.
fn inside_width(card: f32) -> f32 {
    card - 2.0 * (f32::from(DIALOG_PAD) + EDGE)
}

/// The dialog's card: `raised`, a 1 px `line` edge, corners 4, the shadow; its content 20 inside
/// the edge. egui counts the edge into the card's size, outside the padding.
fn frame(t: &Tokens) -> Frame {
    Frame::new()
        .fill(t.raised)
        .stroke(Stroke::new(EDGE, t.line))
        .shadow(float_shadow(t))
        .corner_radius(CornerRadius::same(RADIUS_FLOAT))
        .inner_margin(Margin::same(DIALOG_PAD))
}

/// The buttons on one row `width` wide, the first on the right; their responses in the order
/// given. Drawn from the left, so Tab reaches them as they read.
fn row(ui: &mut Ui, buttons: &[Button], width: f32) -> Vec<Response> {
    let boxed: Vec<BoxButton<'_>> = buttons.iter().map(Button::boxed).collect();
    let widths: f32 = boxed.iter().map(|b| b.width(ui)).sum();
    let gaps = DIALOG_BUTTON_GAP * buttons.len().saturating_sub(1) as f32;
    // Top-aligned: egui centres nothing in a dialog's first frame (its sizing pass), so a centred
    // row would sit a pixel off there.
    ui.allocate_ui_with_layout(vec2(width, BUTTON_H), Layout::left_to_right(Align::Min), |ui| {
        ui.spacing_mut().item_spacing.x = DIALOG_BUTTON_GAP;
        ui.add_space((width - widths - gaps).max(0.0));
        let mut drawn: Vec<Option<Response>> = vec![None; buttons.len()];
        for (i, (b, button)) in buttons.iter().zip(boxed).enumerate().rev() {
            drawn[i] = Some(ui.add_enabled(b.enabled, button));
        }
        drawn.into_iter().flatten().collect()
    })
    .inner
}

#[cfg(test)]
mod tests {
    use egui::epaint::RectShape;
    use egui::{Color32, CornerRadius, Key, Pos2, Rect, Shape, Theme, Vec2, pos2, vec2};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;
    use crate::components::button::BoxButton;
    use crate::components::checkbox::Checkbox;
    use crate::components::input::{Field, Input};
    use crate::components::{Edge, both, edges, flat, showcase, texts};
    use crate::theme::Text;

    const WINDOW: Vec2 = vec2(900.0, 600.0);
    /// Where a 440 dialog goes in this window: centred, 18 % of the height down (at most
    /// 140), as today's dialogs sit.
    const AT: Pos2 = pos2(230.0, 108.0);
    const CLOSE: &str = "Close Query 1? Its query text will be lost.";
    const PASSWORD: &str = "Enter the password of shop on pg14.internal.";
    const URL: &str = "Paste a database URL to fill in the form.";
    const COMMIT: &str = "Query 1 has changes that aren't committed.";
    const LONG: &str = "Connection lost during Apply: the server closed the connection unexpectedly. This probably \
                        means the server terminated abnormally before or while processing the request. Reset and \
                        reload to check what was written, or Apply again to retry.";

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= 0.5
    }

    /// An engine's reason a URL didn't parse: three lines at the field's width.
    const LONG_ERROR: &str = "invalid connection URL: expected a postgres://, postgresql://, mysql:// or mariadb:// URL, but this one \
                              starts with shop@pg14. Paste the whole URL your provider gave you, its scheme and two slashes first.";

    /// The five contents, a confirm with a long message and a field with a
    /// long error.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Content {
        Confirm,
        Field,
        FieldAndCheckbox,
        FieldWithError,
        ThreeButtons,
        Long,
        LongError,
        /// Ten fields and a checkbox: taller than a small window.
        Tall,
        /// A wide dialog.
        Wide,
        /// One field, and three more under it once [`Seen::more`] is set.
        Growing,
    }

    const FIVE: [Content; 5] = [Content::Confirm, Content::Field, Content::FieldAndCheckbox, Content::FieldWithError, Content::ThreeButtons];

    /// What the harness keeps: the dialog's content, what its body holds, and what it drew.
    #[derive(Default)]
    struct Seen {
        content: Option<Content>,
        typed: String,
        save: bool,
        /// The body's input, checkbox and error line.
        field: Option<Rect>,
        checkbox: Option<Rect>,
        line: Option<Rect>,
        text: Option<Rect>,
        buttons: Vec<(Button, Rect)>,
        pressed: Vec<usize>,
        /// Clicks on a button behind the scrim.
        behind: usize,
        /// The tall body's fields: what they hold, and where they are drawn.
        many: Vec<String>,
        fields: Vec<Rect>,
        /// The growing body has its three more fields.
        more: bool,
    }

    fn dialog(ctx: &Context, content: Content, s: &mut Seen) -> Shown {
        let Seen { typed, save, field, checkbox, line, many, fields, more, .. } = s;
        let id = Id::new("dialog-test");
        let two = |main: Button| [main, Button::outline("Cancel", "dialog-cancel")];
        let d = match content {
            Content::Confirm => Dialog::new(id, "Close anyway?").text(CLOSE).buttons(two(Button::danger("Close anyway", "dialog-ok"))),
            Content::Long => Dialog::new(id, "Apply again?").text(LONG).buttons(two(Button::danger("Apply again", "dialog-ok"))),
            // Connect is on once something is typed.
            Content::Field => Dialog::new(id, "Database password")
                .text(PASSWORD)
                .body(|ui, buttons| {
                    *field = Some(ui.add(Input::body(typed).password(true)).rect);
                    buttons[0].enabled = !typed.is_empty();
                })
                .buttons(two(Button::primary("Connect", "dialog-ok").enabled(false))),
            Content::FieldAndCheckbox => Dialog::new(id, "Database password")
                .text(PASSWORD)
                .body(|ui, _| {
                    *field = Some(ui.add(Input::body(typed).password(true)).rect);
                    *checkbox = Some(ui.add(Checkbox::new(save, "Save in keyring")).rect);
                })
                .buttons(two(Button::primary("Connect", "dialog-ok"))),
            Content::FieldWithError | Content::LongError => Dialog::new(id, "Fill from URL")
                .text(URL)
                .body(move |ui, _| {
                    let error = if content == Content::LongError { LONG_ERROR } else { "Not a database URL" };
                    let shown = Field::unlabelled(Input::data(typed).error(true)).error(Some(error)).keep_error_room(true).show(ui);
                    *field = Some(shown.input.rect);
                    *line = shown.error.map(|r| r.rect);
                })
                .buttons(two(Button::primary("Fill", "dialog-ok"))),
            Content::Tall => Dialog::new(id, "Export table")
                .text(URL)
                .body(|ui, _| {
                    many.resize(10, String::new());
                    fields.clear();
                    for (i, typed) in many.iter_mut().enumerate() {
                        fields.push(
                            Field::new(
                                ["Format", "Delimiter", "Header", "Quote", "Escape", "Null", "Dates", "Decimal", "Encoding", "File"][i],
                                Input::data(typed),
                            )
                            .show(ui)
                            .input
                            .rect,
                        );
                    }
                    *checkbox = Some(ui.add(Checkbox::new(save, "Open the folder after")).rect);
                })
                .buttons(two(Button::primary("Export", "dialog-ok"))),
            Content::Wide => Dialog::new(id, "pg_dump failed").text(LONG).wide().buttons(two(Button::primary("Copy all", "dialog-ok"))),
            Content::Growing => Dialog::new(id, "Import database")
                .text(URL)
                .body(|ui, _| {
                    many.resize(if *more { 4 } else { 1 }, String::new());
                    fields.clear();
                    for (label, typed) in ["File", "Name", "Owners", "Tool"].into_iter().zip(many.iter_mut()) {
                        fields.push(Field::new(label, Input::data(typed)).show(ui).input.rect);
                    }
                })
                .buttons(two(Button::primary("Import", "dialog-ok"))),
            Content::ThreeButtons => Dialog::new(id, "Commit the transaction?").text(COMMIT).buttons([
                Button::primary("Commit", "commit"),
                Button::outline("Rollback", "rollback"),
                Button::outline("Cancel", "cancel"),
            ]),
        };
        d.show(ctx)
    }

    /// A window drawing `content`'s dialog in `theme` over a button ("Behind") at its top left,
    /// its field holding `typed`.
    fn open(theme: Theme, content: Content) -> Harness<'static, Seen> {
        open_with(theme, content, if matches!(content, Content::FieldWithError | Content::LongError) { "shop@pg14:5432" } else { "secretpass" })
    }

    fn open_with(theme: Theme, content: Content, typed: &str) -> Harness<'static, Seen> {
        open_in(WINDOW, theme, content, typed)
    }

    fn open_in(window: Vec2, theme: Theme, content: Content, typed: &str) -> Harness<'static, Seen> {
        let mut ready = false;
        let mut h = Harness::builder().with_size(window).build_ui_state(
            move |ui, s: &mut Seen| {
                if !ready {
                    showcase::prepare(ui.ctx(), theme);
                    ready = true;
                    ui.ctx().request_repaint();
                    return;
                }
                if ui.add(BoxButton::outline("Behind")).clicked() {
                    s.behind += 1;
                }
                let Some(content) = s.content else { return };
                let ctx = ui.ctx().clone();
                let shown = dialog(&ctx, content, s);
                s.text = shown.text.map(|r| r.rect);
                s.buttons = shown.buttons.iter().map(|(b, r)| (*b, r.rect)).collect();
                s.pressed.extend(shown.pressed);
            },
            Seen { content: Some(content), typed: typed.to_owned(), ..Seen::default() },
        );
        h.run();
        h
    }

    /// The rect drawn with `fill` and a `width` px edge in `colour`: the dialog's frame.
    fn frame(shapes: &[Shape], fill: Color32, colour: Color32) -> Option<RectShape> {
        shapes.iter().find_map(|s| match s {
            Shape::Rect(r) if r.fill == fill && r.stroke.width == 1.0 && r.stroke.color == colour && r.blur_width == 0.0 => Some(r.clone()),
            _ => None,
        })
    }

    #[test]
    fn each_dialog_has_its_look() {
        // 440 wide, `raised`, a 1 px `line` edge, corners 4, the shadow (0 6, the
        // blur's radius 18 is egui's 36); 20 inside the edge; the title (`title`) and 6 under it the
        // text (`body`), both `text`; 20 to the body (a field, 12 to a checkbox; a field's error
        // line under it), 20 to the buttons: 28 tall, at least 80 wide, 8 apart, the first on the
        // right. Over a `scrim` covering the window, the dialog centred near the top.
        for (theme, t) in both() {
            for content in FIVE {
                let at = format!("{theme:?} {content:?}");
                let h = open(theme, content);
                let shapes = flat(&h.output().shapes);
                let s = h.state();
                let window = Rect::from_min_size(Pos2::ZERO, WINDOW);
                assert!(
                    shapes.iter().any(|sh| matches!(sh, Shape::Rect(r) if r.rect == window && r.fill == t.scrim)),
                    "{at}: the scrim over the window"
                );
                let edge = edges(&h.output().shapes)
                    .into_iter()
                    .find(|e| e.colour == t.line && e.width == 1.0 && e.radius == CornerRadius::same(4))
                    .unwrap_or_else(|| panic!("{at}: the dialog's 1 px line edge, corners 4"));
                let outer = edge.outer;
                assert!(frame(&shapes, t.raised, t.line).is_some(), "{at}: on raised");
                assert_eq!(outer.min, AT, "{at}: centred near the top: {outer:?}");
                assert_eq!(outer.width(), 440.0, "{at}: 440 wide");
                let shadow = shapes.iter().find_map(|sh| match sh {
                    Shape::Rect(r) if r.blur_width > 0.0 && r.fill == t.shadow => Some(r.clone()),
                    _ => None,
                });
                let shadow = shadow.unwrap_or_else(|| panic!("{at}: the shadow"));
                assert_eq!(shadow.blur_width, f32::from(float_shadow(&t).blur), "{at}: the one shadow's blur");
                assert!(close(shadow.rect.top(), outer.top() + 6.0) && close(shadow.rect.left(), outer.left()), "{at}: 6 down: {:?}", shadow.rect);
                let inside = outer.shrink(21.0);
                // The title and the text.
                let drawn = texts(&h.output().shapes);
                let title = match content {
                    Content::Confirm | Content::Long => "Close anyway?",
                    Content::Field | Content::FieldAndCheckbox => "Database password",
                    Content::FieldWithError | Content::LongError => "Fill from URL",
                    Content::ThreeButtons => "Commit the transaction?",
                    Content::Tall | Content::Wide | Content::Growing => "",
                };
                let (_, title_at, colour) = drawn.iter().find(|(w, _, _)| w == title).cloned().unwrap_or_else(|| panic!("{at}: the title"));
                assert_eq!(colour, t.text, "{at}: the title in text");
                assert!(close(title_at.left(), inside.left()) && close(title_at.top(), inside.top()), "{at}: the title 21 in: {title_at:?}");
                assert!(close(title_at.height(), Text::Title.line()), "{at}: the title's 24 line");
                let fonts = font_of(&h, title);
                assert_eq!(fonts, Some(Text::Title.font()), "{at}: the title in title");
                let text = s.text.unwrap_or_else(|| panic!("{at}: the text"));
                assert!(close(text.top(), title_at.top() + 30.0) && close(text.left(), inside.left()), "{at}: the text 6 under the title: {text:?}");
                assert!(close(text.height(), Text::Body.line()), "{at}: one 18 line: {text:?}");
                let words = match content {
                    Content::Confirm | Content::Long => CLOSE,
                    Content::Field | Content::FieldAndCheckbox => PASSWORD,
                    Content::FieldWithError | Content::LongError => URL,
                    Content::ThreeButtons => COMMIT,
                    Content::Tall | Content::Wide | Content::Growing => "",
                };
                assert_eq!(font_of(&h, words), Some(Text::Body.font()), "{at}: the text in body");
                assert_eq!(drawn.iter().find(|(w, _, _)| w == words).map(|(_, _, c)| *c), Some(t.text), "{at}: the text in text");
                // The body.
                let mut bottom = text.bottom();
                if let Some(field) = s.field {
                    assert!(close(field.top(), bottom + 20.0), "{at}: the field 20 under the text: {field:?}");
                    assert!(
                        close(field.left(), inside.left()) && close(field.width(), 398.0),
                        "{at}: the field as wide as the dialog's inside: {field:?}"
                    );
                    bottom = field.bottom();
                }
                if let Some(checkbox) = s.checkbox {
                    assert!(close(checkbox.top(), bottom + 12.0), "{at}: the checkbox 12 under the field: {checkbox:?}");
                    bottom = checkbox.bottom();
                }
                if content == Content::FieldWithError {
                    let line = s.line.unwrap_or_else(|| panic!("{at}: the error line"));
                    assert!(close(line.top(), bottom + 4.0), "{at}: the field's error line under it: {line:?}");
                    bottom = line.bottom();
                }
                // The buttons, the first on the right.
                let mut right = inside.right();
                for (b, r) in &s.buttons {
                    let at = format!("{at} {}", b.label);
                    assert!(close(r.right(), right), "{at}: {r:?} ends at {right}");
                    assert!(close(r.top(), bottom + 20.0) && close(r.bottom(), inside.bottom()), "{at}: 20 under the body, 20 above the edge: {r:?}");
                    assert_eq!(r.height(), 28.0, "{at}: 28 tall");
                    assert!(r.width() >= 80.0, "{at}: at least 80 wide: {r:?}");
                    if ["Cancel", "Connect", "Fill", "Commit"].contains(&b.label) {
                        assert_eq!(r.width(), 80.0, "{at}: 80 wide");
                    }
                    let fills: Vec<Color32> = shapes
                        .iter()
                        .filter_map(|sh| match sh {
                            Shape::Rect(x) if x.rect == *r && x.fill.a() > 0 => Some(x.fill),
                            _ => None,
                        })
                        .collect();
                    let (ground, on) = match b.style {
                        Style::Primary => (Some(t.ink), t.on_ink),
                        Style::Danger => (Some(t.danger), t.on_danger),
                        Style::Outline => (None, t.text),
                    };
                    assert_eq!(fills, ground.into_iter().collect::<Vec<_>>(), "{at}: its ground");
                    if ground.is_none() {
                        let line = Edge { outer: *r, width: 1.0, colour: t.line_strong, radius: CornerRadius::same(2) };
                        assert!(edges(&h.output().shapes).contains(&line), "{at}: an outline");
                    }
                    let caps = b.label.to_uppercase();
                    assert_eq!(drawn.iter().find(|(w, _, _)| *w == caps).map(|(_, _, c)| *c), Some(on), "{at}: its words");
                    assert_eq!(font_of(&h, &caps), Some(Text::ButtonCaps.font()), "{at}: in button caps");
                    h.get_by_label(b.label);
                    right = r.left() - 8.0;
                }
                assert!(!s.buttons.is_empty(), "{at}: the buttons");
                let height = match content {
                    Content::Confirm | Content::ThreeButtons => 138.0,
                    Content::Field => 186.0,
                    Content::FieldAndCheckbox => 216.0,
                    Content::FieldWithError => 206.0,
                    Content::Long | Content::LongError | Content::Tall | Content::Wide | Content::Growing => 0.0,
                };
                assert_eq!(outer.height(), height, "{at}: its height");
            }
        }
    }

    /// The font `words` were drawn in, in the last frame.
    fn font_of(h: &Harness<'_, Seen>, words: &str) -> Option<egui::FontId> {
        flat(&h.output().shapes).into_iter().find_map(|s| match s {
            Shape::Text(t) if t.galley.text() == words => Some(t.galley.job.sections[0].format.font_id.clone()),
            _ => None,
        })
    }

    #[test]
    fn a_click_on_the_scrim_presses_nothing() {
        // A click on the scrim does nothing for a dialog, and what is under it gets
        // nothing either.
        let mut h = open(Theme::Light, Content::Confirm);
        let behind = h.get_by_label("Behind").rect().center();
        h.hover_at(behind);
        h.drag_at(behind);
        h.drop_at(behind);
        h.run();
        h.run();
        let s = h.state();
        assert_eq!((s.pressed.clone(), s.behind), (vec![], 0), "nothing pressed, nothing under it clicked");
        assert_eq!(s.buttons.len(), 2, "the dialog is still drawn");
    }

    #[test]
    fn escape_presses_the_last_button() {
        for content in [Content::Confirm, Content::ThreeButtons, Content::Field] {
            let mut h = open(Theme::Light, content);
            h.key_press(Key::Escape);
            h.run();
            let last = h.state().buttons.len() - 1;
            assert_eq!(h.state().pressed, [last], "{content:?}: Escape presses Cancel");
        }
    }

    #[test]
    fn a_click_on_a_button_presses_it() {
        let mut h = open(Theme::Light, Content::ThreeButtons);
        for (label, i) in [("Rollback", 1), ("Commit", 0), ("Cancel", 2)] {
            h.get_by_label(label).click();
            h.run();
            assert_eq!(h.state_mut().pressed.pop(), Some(i), "{label}");
        }
    }

    #[test]
    fn a_long_message_wraps_inside() {
        // Review Focus 3: an engine's long message wraps inside the dialog, which stays 440 wide
        // and grows to hold it, its buttons 20 under it.
        for (theme, t) in both() {
            let h = open(theme, Content::Long);
            let s = h.state();
            let rows = flat(&h.output().shapes).into_iter().find_map(|sh| match sh {
                Shape::Text(x) if x.galley.text() == LONG => Some(x.galley.rows.len()),
                _ => None,
            });
            assert!(rows.is_some_and(|n| n >= 3), "{theme:?}: wrapped: {rows:?} rows");
            let edge = edges(&h.output().shapes).into_iter().find(|e| e.colour == t.line && e.radius == CornerRadius::same(4));
            let outer = edge.unwrap_or_else(|| panic!("{theme:?}: the frame")).outer;
            assert_eq!(outer.width(), 440.0, "{theme:?}: still 440 wide");
            let text = s.text.unwrap_or_else(|| panic!("{theme:?}: the text"));
            assert!(outer.shrink(21.0).contains_rect(text), "{theme:?}: inside: {text:?} in {outer:?}");
            assert!(close(text.width(), 398.0) || text.width() < 398.0, "{theme:?}: within 398: {text:?}");
            let button = s.buttons.first().map(|(_, r)| *r).unwrap_or(Rect::NOTHING);
            assert!(close(button.top(), text.bottom() + 20.0), "{theme:?}: the buttons 20 under it: {button:?}");
        }
    }

    #[test]
    fn a_long_field_error_wraps_and_the_dialog_grows() {
        // A long error wraps under the field, at the field's width, and the dialog
        // grows by its lines; it is never cut, since the reason is what the user needs.
        for (theme, t) in both() {
            let one = open(theme, Content::FieldWithError);
            let height = |h: &Harness<'_, Seen>| {
                let edge = edges(&h.output().shapes).into_iter().find(|e| e.colour == t.line && e.radius == CornerRadius::same(4));
                edge.unwrap_or_else(|| panic!("{theme:?}: the frame")).outer.height()
            };
            let h = open(theme, Content::LongError);
            let drawn = flat(&h.output().shapes).into_iter().find_map(|sh| match sh {
                Shape::Text(x) if x.galley.text() == LONG_ERROR => Some(x),
                _ => None,
            });
            let drawn = drawn.unwrap_or_else(|| panic!("{theme:?}: the error drawn"));
            let rows: Vec<String> = drawn.galley.rows.iter().map(|r| r.text()).collect();
            assert_eq!(rows.len(), 3, "{theme:?}: three lines: {rows:?}");
            assert!(!drawn.galley.elided, "{theme:?}: not cut");
            let shown: String = rows.concat();
            for word in LONG_ERROR.split_whitespace() {
                assert!(shown.contains(word), "{theme:?}: `{word}` drawn: {rows:?}");
            }
            let s = h.state();
            let (field, line) = (s.field.unwrap_or(Rect::NOTHING), s.line.unwrap_or(Rect::NOTHING));
            let at = drawn.galley.rect.translate(drawn.pos.to_vec2());
            assert!(close(at.top(), field.bottom() + 4.0) && close(at.left(), field.left()), "{theme:?}: 4 under the field: {at:?}");
            assert!(at.width() <= field.width() + 0.5, "{theme:?}: at the field's width: {at:?} under {field:?}");
            assert!(line.contains_rect(at), "{theme:?}: its line holds it: {at:?} in {line:?}");
            assert_eq!(height(&h), height(&one) + 2.0 * Text::Small.line(), "{theme:?}: the dialog grew by two lines");
            for (b, r) in &s.buttons {
                assert!(close(r.top(), at.bottom() + 20.0), "{theme:?} {}: 20 under the error, not over it: {r:?}", b.label);
            }
            let words = texts(&h.output().shapes).into_iter().find(|(w, _, _)| w == LONG_ERROR).map(|(_, _, c)| c);
            assert_eq!(words, Some(t.danger), "{theme:?}: in danger");
        }
    }

    #[test]
    fn the_body_can_turn_a_button_on() {
        // A field dialog's main button is on once something is typed, in the frame it is typed,
        // as it was when the field was drawn before the buttons.
        let mut h = open_with(Theme::Light, Content::Field, "");
        let ok = |h: &Harness<'_, Seen>| h.state().buttons.first().map(|(b, _)| b.enabled);
        assert_eq!(ok(&h), Some(false), "nothing typed: Connect is off");
        let field = h.state().field.unwrap_or(Rect::NOTHING);
        h.hover_at(field.center());
        h.drag_at(field.center());
        h.drop_at(field.center());
        h.run();
        h.event(egui::Event::Text("x".into()));
        h.step();
        assert_eq!(ok(&h), Some(true), "typed: Connect is on in that frame");
        let t = crate::theme::LIGHT;
        let drawn = flat(&h.output().shapes);
        let r = h.state().buttons[0].1;
        assert!(drawn.iter().any(|sh| matches!(sh, Shape::Rect(x) if x.rect == r && x.fill == t.ink)), "and drawn on: {r:?}");
    }

    /// The dialog's card as drawn: its 1 px `line` edge with corners 4.
    fn card(h: &Harness<'_, Seen>, t: &Tokens) -> Rect {
        let edge = edges(&h.output().shapes).into_iter().find(|e| e.colour == t.line && e.radius == CornerRadius::same(4) && e.width == 1.0);
        edge.unwrap_or_else(|| panic!("the card")).outer
    }

    #[test]
    fn a_tall_body_scrolls_between_the_text_and_the_buttons() {
        const SMALL: Vec2 = vec2(640.0, 420.0);
        for (theme, t) in both() {
            let mut h = open_in(SMALL, theme, Content::Tall, "");
            h.run();
            let card = card(&h, &t);
            assert!(card.bottom() <= SMALL.y - 16.0 + 0.5, "{theme:?}: the card ends 16 above the bottom: {card:?}");
            assert!(close(card.top(), (SMALL.y * 0.18).min(140.0)), "{theme:?}: its top where it always is: {card:?}");
            let s = h.state();
            assert_eq!(s.buttons.len(), 2);
            for (b, r) in &s.buttons {
                assert!(card.contains_rect(*r) && close(r.bottom(), card.bottom() - 21.0), "{theme:?}: {} drawn, 20 in: {r:?} in {card:?}", b.label);
            }
            let buttons_top = s.buttons[0].1.top();
            let first = s.fields[0];
            let last = *s.fields.last().unwrap_or(&Rect::NOTHING);
            assert!(first.top() > card.top() && first.bottom() < buttons_top, "{theme:?}: the first field shows: {first:?}");
            assert!(last.top() > buttons_top, "{theme:?}: the last is scrolled out of sight: {last:?}");
            // Two lines mark the scrolling body's ends.
            let lines = flat(&h.output().shapes)
                .into_iter()
                .filter(
                    |sh| matches!(sh, Shape::LineSegment { stroke, points } if stroke.color == t.raised_line && (points[0].y - points[1].y).abs() < 0.01),
                )
                .count();
            assert_eq!(lines, 2, "{theme:?}: a line at each end of the body");
            // Tab through the fields: the one reached is scrolled into view, above the buttons.
            for _ in 0..12 {
                h.key_press(Key::Tab);
                h.run();
                h.run();
            }
            let s = h.state();
            let focused = h.ctx.memory(|m| m.focused());
            assert!(focused.is_some(), "{theme:?}: something has the keyboard");
            let last = *s.fields.last().unwrap_or(&Rect::NOTHING);
            assert!(
                last.top() >= first.top() - 0.5 && last.bottom() <= s.buttons[0].1.top() - 20.0 + 0.5,
                "{theme:?}: the last field scrolled into view: {last:?}"
            );
            for (b, r) in &s.buttons {
                assert!(card.contains_rect(*r), "{theme:?}: {} still drawn", b.label);
            }
        }
    }

    #[test]
    fn todays_dialogs_keep_their_size_and_no_lines() {
        for (theme, t) in both() {
            for content in FIVE {
                let h = open(theme, content);
                let card = card(&h, &t);
                assert!(close(card.width(), 440.0) && close(card.left(), AT.x) && close(card.top(), AT.y), "{theme:?} {content:?}: {card:?}");
                let lines = flat(&h.output().shapes)
                    .into_iter()
                    .filter(|sh| matches!(sh, Shape::LineSegment { stroke, .. } if stroke.color == t.raised_line))
                    .count();
                assert_eq!(lines, 0, "{theme:?} {content:?}: no scroll lines when it fits");
            }
        }
    }

    #[test]
    fn a_body_that_grows_shows_whole_in_the_frame_it_grows() {
        // egui lays an area out in the size it had in the frame before. Fields that come after
        // the dialog opened still show whole in the frame they come in, the buttons 20 under
        // them and no line marking a scrolling body, and nothing moves in the frames after: a
        // body that fits never scrolls, not even for a frame.
        const BIG: Vec2 = vec2(1280.0, 800.0);
        for (theme, t) in both() {
            let mut h = open_in(BIG, theme, Content::Growing, "");
            assert_eq!(h.state().fields.len(), 1, "{theme:?}: one field at first");
            h.state_mut().more = true;
            h.step();
            let s = h.state();
            assert_eq!(s.fields.len(), 4, "{theme:?}: four fields");
            let (first, last) = (s.fields[0], *s.fields.last().unwrap_or(&Rect::NOTHING));
            let buttons_top = s.buttons.first().map_or(f32::NAN, |(_, r)| r.top());
            assert!(
                close(buttons_top, last.bottom() + 20.0),
                "{theme:?}: the buttons 20 under the last field in its first frame: {last:?}, {buttons_top}"
            );
            let lines = flat(&h.output().shapes)
                .into_iter()
                .filter(|sh| matches!(sh, Shape::LineSegment { stroke, .. } if stroke.color == t.raised_line))
                .count();
            assert_eq!(lines, 0, "{theme:?}: no scroll lines when it fits");
            for _ in 0..3 {
                h.step();
                let now = h.state().fields.first().copied();
                assert_eq!(now, Some(first), "{theme:?}: the first field stays where it was");
            }
        }
    }

    #[test]
    fn a_wide_dialog_is_640_or_the_window_less_32() {
        for (window, want) in [(vec2(1280.0, 800.0), 640.0), (vec2(640.0, 420.0), 608.0), (vec2(900.0, 600.0), 640.0)] {
            let h = open_in(window, Theme::Light, Content::Wide, "");
            let card = card(&h, &crate::theme::LIGHT);
            assert!(close(card.width(), want), "{window:?}: {want} wide: {card:?}");
            assert!(close(card.center().x, window.x / 2.0), "{window:?}: centred: {card:?}");
        }
    }

    /// A dialog opened by a click (press and release in one frame, as the control channel clicks)
    /// whose field asks for the keyboard in that frame keeps it: what is typed next arrives.
    /// egui gives the keyboard up for a press elsewhere whenever a widget's response is read in
    /// the press's frame, so the body must not read the field's response then.
    #[test]
    fn a_field_focused_in_the_opening_clicks_frame_takes_what_is_typed() {
        #[derive(Default)]
        struct S {
            open: bool,
            asked: bool,
            typed: String,
        }
        let mut ready = false;
        let mut h = Harness::builder().with_size(WINDOW).build_ui_state(
            move |ui, s: &mut S| {
                if !ready {
                    showcase::prepare(ui.ctx(), Theme::Light);
                    ready = true;
                    return;
                }
                if ui.add(BoxButton::outline("Fill from URL")).clicked() {
                    s.open = true;
                }
                if !s.open {
                    return;
                }
                let S { asked, typed, .. } = s;
                Dialog::new(Id::new("dialog-test"), "Fill from URL")
                    .body(|ui, _| {
                        let field = ui.add(Input::data(typed).id(Id::new("dialog-url")));
                        if !*asked {
                            field.request_focus();
                            *asked = true;
                        }
                    })
                    .buttons([Button::primary("Fill", "dialog-ok"), Button::outline("Cancel", "dialog-cancel")])
                    .show(ui.ctx());
            },
            S::default(),
        );
        h.run();
        let at = h.get_by_label("Fill from URL").rect().center();
        h.event(egui::Event::PointerMoved(at));
        h.run();
        for pressed in [true, false] {
            h.event(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE });
        }
        h.step();
        assert!(h.state().open, "the click opened it");
        h.step();
        h.event(egui::Event::Text("postgres://db/shop".into()));
        h.run();
        assert_eq!(h.state().typed, "postgres://db/shop");
    }
}
