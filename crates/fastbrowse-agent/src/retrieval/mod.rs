//! Answers grounded in immutable capture spans.
//!
//! The parts split by what each does: `chunks` cuts spans from a capture, and `answers` builds the answer from the
//! quotes the driver cited.

mod answers;
#[cfg(test)]
pub(crate) use answers::SCREENSHOT_ATTACHED;
pub(crate) use answers::{Screenshot, WrittenAnswer, WrittenClaim, compose_answer, written_answer};
mod chunks;
mod iso4217;
mod reduction;
mod screenshot;
mod tally;
pub(crate) use tally::{TallyNeed, needs_tally};
pub(crate) mod text;

pub use answers::{Claim, ComposedAnswer, assemble_answer, compose, draft_answer, marked_partial, partial_answer};
pub(crate) use answers::{cited_quote, context_limit, latest_reads, noted_evidence, request_bytes};
pub use chunks::page_quotes;
pub(crate) use chunks::{holds_words, line_quotes, quoted, whole_page_facts};
pub(crate) use screenshot::read_image;

#[cfg(test)]
pub(crate) mod testing {
    use fastbrowse_core::page::{Block, BlockKind, Capture};
    use fastbrowse_core::py::datetime::DateTime;
    use fastbrowse_core::py::{sha256_hex, text};

    /// The parts joined by blank lines, one block each.
    pub fn capture(parts: &[(BlockKind, &str)]) -> Capture {
        let joined = parts.iter().map(|(_, part)| *part).collect::<Vec<_>>().join("\n\n");
        let mut blocks = Vec::new();
        let mut start = 0i64;
        for (index, (kind, part)) in parts.iter().enumerate() {
            let length = text::len(part) as i64;
            blocks.push(Block {
                source_id: format!("s{index}"),
                source_url: None,
                complete_source: false,
                kind: *kind,
                frame_id: None,
                start,
                end: start + length,
                heading_path: Vec::new(),
                control_context: None,
                href: None,
                links: Vec::new(),
                whole_record: false,
                bold: false,
                item_place: None,
                item_path: Vec::new(),
                in_viewport: false,
                fields: Vec::new(),
                between: None,
                from_control: false,
            });
            start += length + 2;
        }
        Capture {
            url: "https://example.test".into(),
            title: "Example".into(),
            captured_at: DateTime::new(2026, 1, 1, 0, 0, 0).utc(),
            sha256: sha256_hex(joined.as_bytes()),
            text: joined,
            blocks,
            inaccessible_frames: 0,
            masked: Vec::new(),
            advice: Vec::new(),
            controls: Vec::new(),
            viewport: None,
        }
    }
}
