//! What code tells the driver before its next page: a refusal, a stall, a dropped plan.
//!
//! A notice is built from typed parts, so the run's boundary can tell code's own words from the page's. Rule text and
//! counts are code-written and reach the model as written; a name, label, address or reason that came from a page, the
//! task or a model goes through `quoted`, which redacts it. Masking the composed string instead blanked every
//! character a one-character secret matches out of the rules too, `done was refused` among them (#1623).

use fastbrowse_core::llm::Text;
use fastbrowse_core::models::Operation;
use fastbrowse_core::safety::Redactor;

use super::Agent;

#[derive(Debug, Clone, Default)]
pub(super) struct Notice {
    text: Text,
}

impl Notice {
    pub(super) fn new() -> Notice {
        Notice::default()
    }

    /// Words code wrote: a literal, so no run-time text can reach here unredacted.
    pub(super) fn rule(mut self, text: &'static str) -> Notice {
        self.text.push_rule(text);
        self
    }

    pub(super) fn count(mut self, count: usize) -> Notice {
        self.text = self.text.number(count);
        self
    }

    /// An operation's name, which code chose.
    pub(super) fn operation(self, operation: Operation) -> Notice {
        self.rule(operation.as_str())
    }

    /// Text a page, the task, a caller or a model wrote, redacted.
    pub(super) fn quoted(self, agent: &Agent, text: &str) -> Notice {
        self.quoted_by(&agent.redactor(), text)
    }

    /// `quoted`, for code that holds no `Agent`.
    pub(super) fn quoted_by(mut self, redactor: &Redactor, text: &str) -> Notice {
        self.text.push_plain(&redactor.redact(text));
        self
    }

    /// `next` after this notice, each part keeping what it was.
    pub(super) fn then(mut self, next: Notice) -> Notice {
        self.text.push(&next.text);
        self
    }

    /// What the notice says, for a test to read.
    #[cfg(test)]
    pub(super) fn text(&self) -> &str {
        self.text.as_str()
    }

    /// The line the model reads, `Note: ...`, after what `content` holds.
    pub(super) fn write_into(&self, content: &mut Text) {
        content.push_rule("Note: ");
        content.push(&self.text);
        content.push_rule("\n");
    }
}
