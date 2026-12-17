//! Reading the lines or controls a windowed page left out. Each tool's result reaches the model as a note in its next turn, and nothing it reads is cut.

use fastbrowse_core::page::Observation;

use super::Agent;
use super::driver::{Act, Read, read_key};
use super::notice::Notice;
use super::render::{line, page_text};
use super::state::{RunState, Step};
use crate::memory::latest_page;

impl Agent {
    /// A read changes nothing on the page, so reads planned together all run and are all shown in the next turn. An
    /// action planned behind them was planned without what they show, so it waits for the next turn and the driver is
    /// told, as it is for an action a page change dropped. Everything after the leading reads goes, a read behind
    /// another action included. Cleared whole, five reads planned in one turn ran as one and the driver never learnt the
    /// other four had not.
    fn drop_after_reads(&self, state: &mut RunState) {
        let reads = state
            .chat
            .queue
            .iter()
            .take_while(|act| matches!(act, Act::ReadText { .. } | Act::ReadControls { .. }))
            .count();
        let dropped = state.chat.queue.len() - reads;
        if dropped > 0 {
            state.chat.queue.truncate(reads);
            state.chat.notices.push(
                Notice::new().count(dropped).rule(" planned action(s) were not run because they came after a read in your plan, before you had seen what it shows (a refused read shows nothing); plan them again from what the reads show."),
            );
        }
    }

    /// Shows `lines` lines of a page's text from line `from` (1 is the first): the page in front of the model or a page
    /// it was shown before, by address. With `find`, the lines that hold it, each under its line number, from the
    /// `from`th such line: a page of twelve thousand lines names no section the model can jump to, and it paged
    /// through it by guessed offsets for seven turns.
    pub(super) async fn read_text(
        &self,
        state: &mut RunState,
        observation: &Observation,
        page: Option<&str>,
        from: u64,
        lines: u64,
        find: Option<&str>,
    ) -> Step {
        self.drop_after_reads(state);
        let capture = match page {
            // The page as the model was shown it, unless it has changed since: each read captured it again.
            None if state.chat.planned_on.as_ref() == Some(&read_key(observation))
                && state.chat.shown.last().is_some_and(|shown| shown.url == observation.url) =>
            {
                state.chat.shown.last().cloned().expect("a page was shown")
            }
            None => self.capture(observation).await?,
            Some(wanted) => {
                let held = state.chat.shown.iter().map(|shown| shown.url.as_str());
                match latest_page(held, wanted) {
                    Some(at) => state.chat.shown[at].clone(),
                    None => {
                        state.chat.notices.push(
                            Notice::new()
                                .rule("read_text was refused: no page shown to you in this run has the address ")
                                .quoted(self, &format!("{wanted:?}"))
                                .rule("."),
                        );
                        return Ok(());
                    }
                }
            }
        };
        // Matched and counted over the redacted page, so a count of lines holding a guess cannot probe a secret.
        let text = self.redact(&page_text(&capture));
        let all: Vec<&str> = text.lines().collect();
        // The lines wanted, as indexes into the page: the page's lines in order, or those that hold `find`.
        let (wanted, noun, place) = match find.map(str::trim).filter(|find| !find.is_empty()) {
            Some(find) => {
                let needle = find.to_lowercase();
                let at: Vec<usize> = (0..all.len()).filter(|at| all[*at].to_lowercase().contains(&needle)).collect();
                (at, "matches", format!(" of {} for {find:?}", capture.url))
            }
            None => ((0..all.len()).collect(), "lines", format!(" of {}", capture.url)),
        };
        let first = from.max(1);
        if lines == 0 || first as usize > wanted.len() {
            let refused = Notice::new().rule("read_text was refused: ");
            let why = match (lines, noun) {
                (0, _) => refused.rule("it names no lines"),
                (_, "matches") => refused.rule("the page has ").count(wanted.len()).rule(" lines holding it"),
                _ => refused.rule("the page has ").count(all.len()).rule(" lines"),
            };
            state.chat.notices.push(why.rule("."));
            return Ok(());
        }
        let last = ((first - 1).saturating_add(lines) as usize).min(wanted.len());
        let shown = &wanted[first as usize - 1..last];
        // A match is given under its line number, which `from` and `lines` of a plain read name.
        let lines = shown
            .iter()
            .map(|at| if noun == "matches" { format!("{}: {}", at + 1, all[*at]) } else { all[*at].to_string() })
            .collect();
        state.chat.reads.push(Read {
            tool: "read_text",
            noun,
            first: first as usize,
            total: wanted.len(),
            place,
            lines,
        });
        Ok(())
    }

    /// Lists `count` of the controls further than a screen from the viewport, from the `from`th (1 is the first), under
    /// the numbers the model names them by.
    pub(super) async fn read_controls(
        &self,
        state: &mut RunState,
        observation: &Observation,
        from: u64,
        count: u64,
    ) -> Step {
        self.drop_after_reads(state);
        // Marked as the page's own controls are, so an offscreen link says whether it leads to a page already read.
        let mut marked = observation.clone();
        state.mark_links(&mut marked);
        let outside: Vec<_> = marked.controls.iter().filter(|control| !super::render::in_window(control)).collect();
        let first = from.max(1) as usize;
        if count == 0 || first > outside.len() {
            let refused = Notice::new().rule("read_controls was refused: ");
            let why = if count == 0 {
                refused.rule("it names no controls")
            } else {
                let total = outside.len();
                refused
                    .rule("from counts the ")
                    .count(total)
                    .rule(" controls further than a screen from the viewport, 1 to ")
                    .count(total)
            };
            state.chat.notices.push(why.rule("."));
            return Ok(());
        }
        let last = (first - 1).saturating_add(count as usize).min(outside.len());
        let mut lines = Vec::new();
        for control in &outside[first - 1..last] {
            let mut shown = (*control).clone();
            shown.id = state.chat.number(&observation.document_key, &control.id);
            lines.push(line(&shown, false).trim_end().to_string());
        }
        state.chat.reads.push(Read {
            tool: "read_controls",
            noun: "controls",
            first,
            total: outside.len(),
            place: " further than a screen from the viewport".into(),
            lines,
        });
        Ok(())
    }
}
