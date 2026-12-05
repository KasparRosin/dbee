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
//! Automation ids: `dialog-text`, `dialog-command` (value: the whole command), `dialog-output`
//! (value: its line count), `dialog-output-count`, `dialog-copy-all`, `dialog-cancel` (CLOSE).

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
    /// `… 12 lines left out …`: the tool's first lines the engine did not keep.
    cut: Option<String>,
}

/// What the dialog asked for this frame.
pub(crate) enum Act {
    None,
    Close,
    /// COPY ALL: this text to the clipboard.
    Copy(String),
}

impl Output {
    /// The dialog for `ui.showOutput`'s `{title?, text?, command?, output?, dropped?}`: a command or an
    /// output is needed, else there is nothing to show.
    pub(crate) fn from(params: &Json) -> Result<Output, EngineError> {
        let text = |key: &str| params[key].as_str().map(str::to_owned);
        let command = text("command").filter(|c| !c.trim().is_empty());
        let output = text("output");
        if command.is_none() && output.is_none() {
            return Err(EngineError::BadParams { id: SHOW_OUTPUT.into(), msg: "`command` or `output` is required".into() });
        }
        Ok(Output {
            title: text("title").unwrap_or_else(|| "Output".to_owned()),
            text: text("text").unwrap_or_default(),
            command,
            lines: output.map(|o| o.lines().map(str::to_owned).collect()).unwrap_or_default(),
            cut: params["dropped"].as_u64().filter(|n| *n > 0).map(|n| format!("… {} left out …", count(usize::try_from(n).unwrap_or(usize::MAX)))),
        })
    }

    /// The lines the box shows: the cut line first, when the output was cut, then the output.
    fn shown(&self) -> impl Iterator<Item = &String> {
        self.cut.iter().chain(&self.lines)
    }

    /// The first shown line that says `error`, where the box opens.
    fn first_error(&self) -> Option<usize> {
        self.shown().position(|l| l.to_lowercase().contains("error"))
    }

    /// What COPY ALL copies: the command, then the output.
    fn all(&self) -> String {
        let mut all = self.command.clone().unwrap_or_default();
        if !self.lines.is_empty() {
            if !all.is_empty() {
                all.push_str("\n\n");
            }
            all.push_str(&self.shown().map(String::as_str).collect::<Vec<_>>().join("\n"));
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
    let lines: Vec<Line<'_>> = out.shown().map(|l| Line::Text(l)).collect();
    let text = Words::from(out.text.as_str());
    let id = egui::Id::new("dbee-dialog").with("output");
    let shown = dialog::Dialog::new(id, &out.title)
        .wide()
        .text(text.clone())
        .body(|ui, _| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let t = tokens(ui.ctx());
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
    if let Some(r) = &shown.text {
        tags.tag_value_as("dialog-text", r, text.to_string(), true);
    }
    for (button, r) in &shown.buttons {
        tags.tag_value_as(button.tag, r, button.label, button.enabled);
    }
    match shown.pressed {
        Some(0) => Act::Copy(out.all()),
        Some(_) => Act::Close,
        None => Act::None,
    }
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

    /// An output the engine cut says so on its first line, which COPY ALL copies too; the
    /// count is the output's own lines.
    #[test]
    fn a_cut_output_says_how_many_lines_were_left_out() {
        let out = Output::from(&json!({ "command": "pg_dump shop", "output": "a\npg_dump: error: b", "dropped": 12 })).unwrap();
        assert_eq!(out.shown().next().map(String::as_str), Some("… 12 lines left out …"));
        assert_eq!(out.first_error(), Some(2), "the cut line first");
        assert_eq!(out.all(), "pg_dump shop\n\n… 12 lines left out …\na\npg_dump: error: b");
        let whole = Output::from(&json!({ "output": "a", "dropped": 0 })).unwrap();
        assert_eq!(whole.shown().count(), 1, "nothing left out: no cut line");
    }
}
