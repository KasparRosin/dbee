//! The tool-output dialog: what a failure's DETAILS opens (`ui.showOutput`), for a transfer that
//! ran a tool (`pg_dump`, `mysqldump`).
//!
//! Wide. Its title (`The export failed`); its text, the notice's line; COMMAND, the tool's command
//! line as the engine kept it (paths only, never a password) in one `data` line cut with `…`,
//! whole on hover; OUTPUT, with the count of its lines at the label's right, in a log box that
//! opens at the first line saying `error`, its first line `… 12 lines left out …` when the engine
//! kept only the tool's last lines (`dropped`); then COPY ALL, which copies the command and the
//! output, and CLOSE (Escape).
//!
//! A statement an import stopped at (one the server rejected, or one outside what a dump file
//! may hold) shows instead: LINE (`4,120 of shop.sql`), STATEMENT (its first 120 characters as the
//! engine kept them, in at most two lines), and under it the server's whole error or what to do.
//! COPY ALL then copies the line, the statement and the error.
//!
//! Automation ids: `dialog-text`, `dialog-command` (value: the whole command), `dialog-output`
//! (value: its line count), `dialog-output-count`, `dialog-line` (value: the line number, or null),
//! `dialog-statement`, `dialog-server-error`, `dialog-what-to-do`, `dialog-copy-all`,
//! `dialog-cancel` (CLOSE).

use dbee_engine::{EngineError, Json};
use egui::{Align, Label, Layout, Sense, WidgetInfo, WidgetType};

use crate::automation::Tags;
use crate::components::dialog::{self, Button};
use crate::components::input::label;
use crate::components::log_box::{self, Line, LogBox};
use crate::components::tooltip::Hint;
use crate::export_dialog::SHORT_WINDOW;
use crate::theme::size::DIALOG_BODY_GAP;
use crate::theme::{Text, Words, tokens};
use crate::tree::thousands;

/// The UI-only command a failure's DETAILS runs.
pub(crate) const SHOW_OUTPUT: &str = "ui.showOutput";

/// What the dialog shows: from `ui.showOutput`'s params.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Output {
    title: String,
    text: String,
    command: Option<String>,
    lines: Vec<String>,
    /// How many of the tool's first lines the engine did not keep, when it left some out.
    cut: Option<u64>,
    /// Where the statement is: `4,120 of shop.sql`, or the file alone; and its line number.
    at: Option<(String, Option<u64>)>,
    statement: Option<String>,
    /// The server's whole error, for a statement it rejected.
    server_error: Option<String>,
    /// What to do, for a statement refused before it ran.
    what_to_do: Option<String>,
}

/// What the dialog asked for this frame.
pub(crate) enum Act {
    None,
    Close,
    /// COPY ALL: this text to the clipboard.
    Copy(String),
}

impl Output {
    /// The dialog for `ui.showOutput`'s `{title?, text?, command?, output?, dropped?}`, or a
    /// statement's `{line?, file?, statement, serverError?, whatToDo?}`: a command, an output or a
    /// statement is needed, else there is nothing to show.
    pub(crate) fn from(params: &Json) -> Result<Output, EngineError> {
        let text = |key: &str| params[key].as_str().map(str::to_owned);
        let some = |key: &str| text(key).filter(|t| !t.trim().is_empty());
        let command = some("command");
        let output = text("output");
        let statement = some("statement");
        if command.is_none() && output.is_none() && statement.is_none() {
            return Err(EngineError::BadParams { id: SHOW_OUTPUT.into(), msg: "`command`, `output` or `statement` is required".into() });
        }
        let line = params["line"].as_u64();
        let file = text("file").unwrap_or_default();
        let at = statement.as_ref().map(|_| match line {
            Some(n) => (format!("{} of {file}", thousands(n)), Some(n)),
            None => (file.clone(), None),
        });
        Ok(Output {
            title: text("title").unwrap_or_else(|| "Output".to_owned()),
            text: text("text").unwrap_or_default(),
            command,
            lines: output.map(|o| o.lines().map(str::to_owned).collect()).unwrap_or_default(),
            cut: params["dropped"].as_u64().filter(|n| *n > 0),
            at,
            statement,
            server_error: some("serverError"),
            what_to_do: some("whatToDo"),
        })
    }

    /// The lines the box shows: the cut mark first, when the output was cut, then the output.
    fn shown(&self) -> Vec<Line<'_>> {
        self.cut.map(Line::Cut).into_iter().chain(self.lines.iter().map(|l| Line::Text(l))).collect()
    }

    /// The first shown line that says `error`, where the box opens.
    fn first_error(&self) -> Option<usize> {
        self.shown().iter().position(|l| matches!(l, Line::Text(t) if t.to_lowercase().contains("error")))
    }

    /// What COPY ALL copies: the line, the statement and its error; or the command, then the
    /// output.
    fn all(&self) -> String {
        if let Some(statement) = &self.statement {
            let at = match &self.at {
                Some((at, Some(_))) => format!("Line {at}\n"),
                Some((file, None)) => format!("{file}\n"),
                None => String::new(),
            };
            let error = self.server_error.as_ref().or(self.what_to_do.as_ref()).map(|e| format!("\n\n{e}")).unwrap_or_default();
            return format!("{at}{statement}{error}");
        }
        let mut all = self.command.clone().unwrap_or_default();
        if !self.lines.is_empty() {
            if !all.is_empty() {
                all.push_str("\n\n");
            }
            let lines: Vec<String> = self.cut.map(|n| Line::Cut(n).words()).into_iter().chain(self.lines.iter().cloned()).collect();
            all.push_str(&lines.join("\n"));
        }
        all
    }
}

/// `1 line`, `312 lines`.
fn count(n: usize) -> String {
    if n == 1 { "1 line".to_owned() } else { format!("{} lines", thousands(n as u64)) }
}

/// Draws the dialog for `out`.
pub(crate) fn draw(ctx: &egui::Context, out: &Output, tags: &mut Tags) -> Act {
    let short = ctx.content_rect().height() < SHORT_WINDOW;
    let lines = out.shown();
    let text = Words::from(out.text.as_str());
    let id = egui::Id::new("dbee-dialog").with("output");
    let shown = dialog::Dialog::new(id, &out.title)
        .wide()
        .text(text.clone())
        .body(|ui, _| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let t = tokens(ui.ctx());
            if let Some(statement) = &out.statement {
                statement_part(ui, out, statement, tags);
            }
            if let Some(command) = &out.command {
                label(ui, "Command", |_| {});
                let r = ui.add(Label::new(Text::Data.job_as_written(command, t.text)).truncate()).hint(command.as_str());
                tags.tag_value("dialog-command", &r, command.as_str());
                ui.add_space(DIALOG_BODY_GAP);
            }
            if !lines.is_empty() {
                let said = count(out.lines.len());
                label(ui, "Output", |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let galley = ui.painter().layout_job(Text::Label.job(&said, t.text_muted));
                        let (rect, r) = ui.allocate_exact_size(galley.size(), Sense::hover());
                        ui.painter().galley(rect.min, galley, t.text_muted);
                        r.widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, said.clone()));
                        tags.tag_value("dialog-output-count", &r, said.as_str());
                    });
                });
                let mut b = LogBox::new("transfer-output", &lines);
                if short {
                    b = b.short();
                }
                if let Some(at) = out.first_error() {
                    b = b.open_at(at);
                }
                let shown = b.show(ui);
                log_box::tag(tags, "dialog-output", &shown, &lines);
            }
        })
        .buttons([Button::outline("Copy all", "dialog-copy-all"), Button::outline("Close", "dialog-cancel")])
        .show(ctx);
    match crate::dialogs::tagged(tags, &shown, &text) {
        Some(0) => Act::Copy(out.all()),
        Some(_) => Act::Close,
        None => Act::None,
    }
}

/// LINE, STATEMENT (two lines at most, cut with `…`, whole on hover), and the server's error or
/// what to do under it.
fn statement_part(ui: &mut egui::Ui, out: &Output, statement: &str, tags: &mut Tags) {
    let t = tokens(ui.ctx());
    if let Some((at, line)) = &out.at {
        label(ui, if line.is_some() { "Line" } else { "File" }, |_| {});
        let r = ui.add(Label::new(Text::Data.job_as_written(at, t.text)).truncate());
        tags.tag_value("dialog-line", &r, Json::from(*line));
        ui.add_space(DIALOG_BODY_GAP);
    }
    label(ui, "Statement", |_| {});
    let mut job = Text::Data.job_as_written(statement, t.text);
    job.wrap.max_rows = 2;
    job.wrap.break_anywhere = true;
    let r = ui.add(Label::new(job)).hint(statement);
    tags.tag_value("dialog-statement", &r, statement);
    for (said, heading, id) in [(&out.server_error, "Server error", "dialog-server-error"), (&out.what_to_do, "What to do", "dialog-what-to-do")] {
        if let Some(said) = said {
            ui.add_space(DIALOG_BODY_GAP);
            label(ui, heading, |_| {});
            let r = ui.add(Label::new(Text::Body.rich(said.as_str()).color(t.text)).wrap());
            tags.tag_value(id, &r, said.as_str());
        }
    }
    ui.add_space(DIALOG_BODY_GAP);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// It opens at the first line saying `error`; COPY ALL copies the command and the output;
    /// without a command or an output there is nothing to open.
    #[test]
    fn the_output_opens_at_its_first_error_and_copies_whole() {
        let out = Output::from(&json!({ "text": "t", "command": "pg_dump shop", "output": "pg_dump: a\npg_dump: error: b\nc" })).unwrap();
        assert_eq!((out.title.as_str(), out.first_error()), ("Output", Some(1)));
        assert_eq!(out.all(), "pg_dump shop\n\npg_dump: a\npg_dump: error: b\nc");
        assert_eq!(count(1), "1 line");
        assert_eq!(count(1_204), "1,204 lines");
        assert!(Output::from(&json!({ "text": "t" })).is_err());
        assert!(Output::from(&json!({ "command": " " })).is_err(), "a blank command is none");
    }

    /// A statement an import stopped at: its line in the file, the statement and the server's
    /// error, which COPY ALL copies; without a line, the file alone.
    #[test]
    fn a_rejected_statement_shows_where_it_is_and_why() {
        let out = Output::from(&json!({ "title": "The import failed", "line": 4120, "file": "shop.sql",
            "statement": "ALTER TABLE public.orders OWNER TO app_owner", "serverError": "role \"app_owner\" does not exist" }))
        .unwrap();
        assert_eq!(out.at, Some(("4,120 of shop.sql".to_owned(), Some(4120))));
        assert_eq!(out.all(), "Line 4,120 of shop.sql\nALTER TABLE public.orders OWNER TO app_owner\n\nrole \"app_owner\" does not exist");
        let refused =
            Output::from(&json!({ "file": "shop.sql", "statement": "ALTER SYSTEM SET x = 1", "whatToDo": "Use a file a dump tool made." })).unwrap();
        assert_eq!(refused.at, Some(("shop.sql".to_owned(), None)));
        assert_eq!(refused.all(), "shop.sql\nALTER SYSTEM SET x = 1\n\nUse a file a dump tool made.");
    }

    /// An output the engine cut says so on its first line, which COPY ALL copies too; the
    /// count is the output's own lines.
    #[test]
    fn a_cut_output_says_how_many_lines_were_left_out() {
        let out = Output::from(&json!({ "command": "pg_dump shop", "output": "a\npg_dump: error: b", "dropped": 12 })).unwrap();
        assert_eq!(out.shown().first(), Some(&Line::Cut(12)));
        assert_eq!(out.first_error(), Some(2), "the cut line first");
        assert_eq!(out.all(), "pg_dump shop\n\n… 12 lines left out …\na\npg_dump: error: b");
        let whole = Output::from(&json!({ "output": "a", "dropped": 0 })).unwrap();
        assert_eq!(whole.shown().len(), 1, "nothing left out: no cut line");
    }

    /// The cut line is the log box's cut mark: grey, and not one of the output's lines, which
    /// `dialog-output` counts as OUTPUT's label does.
    #[test]
    fn the_cut_line_is_grey_and_not_an_output_line() {
        use crate::components::{both, showcase, texts};
        for (theme, t) in both() {
            let out = Output::from(&json!({ "command": "pg_dump shop", "output": "a\npg_dump: error: b", "dropped": 12 })).unwrap();
            let mut ready = false;
            let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(1000.0, 700.0)).build_ui_state(
                move |ui, tags: &mut Tags| {
                    if !ready {
                        showcase::prepare(ui.ctx(), theme);
                        ready = true;
                        ui.ctx().request_repaint();
                        return;
                    }
                    tags.begin_frame();
                    draw(ui.ctx(), &out, tags);
                },
                Tags::default(),
            );
            h.run();
            assert_eq!(h.state().value("dialog-output"), Some(&json!(2)), "{theme:?}: the output's two lines");
            let drawn = texts(&h.output().shapes);
            let cut = drawn.iter().find(|(w, _, _)| w == "… 12 lines left out …").map(|(_, _, c)| *c);
            assert_eq!(cut, Some(t.text_muted), "{theme:?}: grey: {drawn:?}");
        }
    }
}
