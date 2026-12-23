//! The spans code cuts from a capture.

use std::ops::Range;

use fastbrowse_core::citations::table_blocks;
use fastbrowse_core::effects::ShownPiece;
use fastbrowse_core::models::{Evidence, FactReader, Link, SourceControl};
use fastbrowse_core::page::{Block, BlockKind, Capture};
use fastbrowse_core::py::text;

use super::text::Page;
use crate::memory::Fact;
use crate::support::compute;

/// A page as notes to compose from, one fact per whole block, so a table row stays one record: counted cell by cell,
/// "London" had lost whose office it was, and a table of twelve came back as seven. Every block, not the passages that
/// narrowed a question: a count from those misses the records in the passages left out.
pub(crate) fn whole_page_facts(capture: &Capture) -> Vec<Fact> {
    // Each block's evidence looks at every other block, so a page of many blocks is long work (#1284).
    compute(|| {
        let page = Page::new(capture);
        capture
            .blocks
            .iter()
            .filter(|block| !text::strip(page.slice(block.start, block.end)).is_empty())
            .map(|block| {
                let quote = evidence(&page, block, block.start, block.end);
                Fact::read(text::strip(&quote.quote), quote.clone(), FactReader::Code)
            })
            .collect()
    })
}

/// `_evidence`: the span `start..end` of `block`, as code cut it from the capture.
pub(crate) fn evidence(page: &Page<'_>, block: &Block, start: i64, end: i64) -> Evidence {
    let capture = page.capture;
    Evidence {
        source_id: block.source_id.clone(),
        url: block.source_url.clone().unwrap_or_else(|| capture.url.clone()),
        frame_id: block.frame_id.clone(),
        captured_at: capture.captured_at,
        capture_sha256: capture.sha256.clone(),
        start,
        end,
        quote: page.slice(start, end).to_string(),
        complete_source: block.complete_source
            && block.start <= start
            && start < end
            && end <= block.end
            && text::strip(page.slice(block.start, start)).is_empty()
            && text::strip(page.slice(end, block.end)).is_empty(),
        control_context: block.control_context.clone(),
        rendered_text: !capture.blocks.iter().any(|item| {
            (item.from_control || matches!(item.kind, BlockKind::Observation | BlockKind::DocumentTitle))
                && item.start < end
                && item.end > start
        }),
        heading_path: block.heading_path.clone(),
        // Set when the run ends and keeps the captures it cites.
        capture_artifact: None,
        links: Link::within(&block.links, start, end),
    }
}

/// The first span of `capture` that is `quote` exactly and lies in blocks of one document, cut as code cuts any quote. A model
/// that saw the page cites its words; code finds them, so a claim rests on page text whatever the model wrote.
///
/// A quote of a table row's cells starts at its block, which the capture opens with the table's header: cut alone,
/// `| Boston Bruins | 1990 | 44 | 24 |` said nothing of which number is wins, and the answer gave the losses.
///
/// A quote may leave out the advice code wrote into the text, such as a link's title beside its label: those are not
/// the page's words. A quote of "Boulenger, 1887" from a row reading "Boulenger (title: George Albert Boulenger), 1887"
/// was refused, and the run answered with another page's date. The evidence still cuts the capture's own text.
///
/// A span `draft` says is the run's own typing is given only when the page has no other: an editor left open above the
/// message it published holds the same words, and only the message shows that the site took them.
///
/// A quote of the document's title is given when the page's text has no such words: the driver is shown the title in
/// the page's line, and refused a quote of it, a run asked for the title answered with the heading (#1857).
pub(crate) fn quoted(capture: &Capture, quote: &str, draft: &dyn Fn(&Evidence) -> bool) -> Option<Evidence> {
    if text::strip(quote).is_empty() {
        return None;
    }
    let page = Page::new(capture);
    let tables = table_blocks(capture);
    let cite = |at: usize, to: usize| {
        let start = capture.text[..at].chars().count() as i64;
        let end = start + capture.text[at..to].chars().count() as i64;
        // A quote may run across blocks of one document, its frame and address: saucedemo draws "Total: $" and "43.18"
        // as two, so the total as the driver read it lay in no single block and done was refused with it on screen.
        // A block's source id names that block alone, so it cannot say which blocks are one document.
        let covered: Vec<&Block> =
            capture.blocks.iter().filter(|block| block.start < end && start < block.end).collect();
        let block = *covered.first()?;
        let one_source = covered.iter().all(|other| {
            !matches!(other.kind, BlockKind::DocumentTitle | BlockKind::Observation)
                && other.frame_id == block.frame_id
                && other.source_url == block.source_url
        });
        if !one_source || block.start > start || covered.last()?.end < end {
            return None;
        }
        let start = tables
            .iter()
            .find(|table| table.start == block.start && table.start < table.row && table.row <= start)
            .map_or(start, |table| table.start);
        let mut cited = evidence(&page, block, start, end);
        // Told only of its first block's fields, a quote from the page's text into a field the run typed into read as
        // the site's throughout (#1854).
        for control in covered[1..].iter().filter_map(|other| other.control_context.as_ref()) {
            if control.held.is_empty() {
                continue;
            }
            let context = cited.control_context.get_or_insert_with(|| SourceControl {
                role: "editable".into(),
                label: String::new(),
                context: None,
                document: None,
                held: Vec::new(),
            });
            if context.document.is_none() {
                context.document.clone_from(&control.document);
            }
            for held in &control.held {
                if !context.held.contains(held) {
                    context.held.push(held.clone());
                }
            }
        }
        Some(cited)
    };
    let first = |mut spans: Box<dyn Iterator<Item = Evidence> + '_>| {
        let first = spans.next()?;
        if !draft(&first) {
            return Some(first);
        }
        Some(spans.find(|span| !draft(span)).unwrap_or(first))
    };
    let title = || {
        let title = capture.blocks.iter().find(|block| block.kind == BlockKind::DocumentTitle)?;
        spans_of(&capture.text, quote).find_map(|(at, to)| {
            let start = capture.text[..at].chars().count() as i64;
            let end = start + capture.text[at..to].chars().count() as i64;
            (title.start <= start && end <= title.end).then(|| evidence(&page, title, start, end))
        })
    };
    first(Box::new(spans_of(&capture.text, quote).filter_map(|(at, to)| cite(at, to))))
        .or_else(|| {
            let (plain, bytes) = without_advice(capture)?;
            first(Box::new(spans_of(&plain, quote).filter_map(|(at, to)| cite(bytes[at], bytes[to - 1] + 1))))
        })
        .or_else(title)
}

/// The capture's text without the advice code wrote into it, with each of its bytes' place in the text; None when
/// code wrote none.
fn without_advice(capture: &Capture) -> Option<(String, Vec<usize>)> {
    if capture.advice.is_empty() {
        return None;
    }
    let mut plain = String::with_capacity(capture.text.len());
    let mut bytes = Vec::with_capacity(capture.text.len());
    for ((at, c), advice) in capture.text.char_indices().zip(advised(capture)) {
        if !advice {
            plain.push(c);
            bytes.extend(at..at + c.len_utf8());
        }
    }
    Some((plain, bytes))
}

/// For each code point of the capture's text, whether it is advice code wrote there (`Capture::advice`) rather than
/// page text.
fn advised(capture: &Capture) -> Vec<bool> {
    let mut advised = vec![false; capture.text.chars().count()];
    for &(start, end) in &capture.advice {
        let (start, end) = (start.clamp(0, advised.len() as i64) as usize, end.clamp(0, advised.len() as i64) as usize);
        advised[start..end.max(start)].fill(true);
    }
    advised
}

/// The byte spans of `text` that hold `quote`'s words in order, each gap between them any run of whitespace. The
/// driver is shown a page one block per line and writes the words back as it read them: it quoted "Total: $\n43.18"
/// as "Total: $ 43.18", and done was refused twice with the total on screen. Whitespace is layout, not the words a
/// quote cites, so this is the comparison a quote needs; the evidence keeps the page's own text.
///
/// The span holds whole words, as `memory::shows` judges them: cut from inside one, "verified" was the evidence of a
/// page reading "unverified", and the claim it cited was judged supported.
fn spans_of<'a>(text: &'a str, quote: &'a str) -> impl Iterator<Item = (usize, usize)> + 'a {
    let words: Vec<&str> = quote.split_whitespace().collect();
    let first = words.first().copied().unwrap_or_default();
    text.match_indices(first).filter(|_| !first.is_empty()).filter_map(move |(at, _)| {
        if text[..at].chars().next_back().is_some_and(text::is_word) && first.chars().next().is_some_and(text::is_word)
        {
            return None;
        }
        let mut to = at + first.len();
        for word in &words[1..] {
            let rest = &text[to..];
            let gap = rest.len() - rest.trim_start().len();
            if gap == 0 || !rest[gap..].starts_with(word) {
                return None;
            }
            to += gap + word.len();
        }
        let last = words.last().copied().unwrap_or_default();
        (!(text[to..].chars().next().is_some_and(text::is_word) && last.chars().next_back().is_some_and(text::is_word)))
            .then_some((at, to))
    })
}

/// The lines of the capture's rendered text that hold text a step added, each quoted once. `shown` is the page's text
/// after the step, piece by piece in the order the page lists them, each marked added or kept.
///
/// An observation lists each DOM text node on its own line while a capture joins the inline content around it, so a
/// captured line reads as a run of consecutive pieces: "Status: <strong>Changes saved successfully</strong>" is two. A
/// line is quoted when the run it reads as holds an added piece. Lines are matched to runs longest first, and among
/// lines alike in the order both list them, so a line repeating the added text elsewhere takes its own kept piece:
/// matched on text alone, a help line reading "Changes saved successfully" took the status's added piece, and the
/// site's reply went uncited. A line found only in a typed observation, a document title or a kept download is not
/// quoted: none of them is text the page showed.
pub(crate) fn line_quotes(capture: &Capture, shown: &[ShownPiece]) -> Vec<Evidence> {
    let page = Page::new(capture);
    let advised = advised(capture);
    let pieces: Vec<(String, bool)> =
        shown.iter().map(|piece| (squeezed(&piece.text), piece.added)).filter(|(text, _)| !text.is_empty()).collect();
    let viewport =
        shown.iter().filter(|piece| !squeezed(&piece.text).is_empty()).take_while(|piece| !piece.offscreen).count();
    // Every line takes part in the alignment, so the text around an added piece places it; only a line whose run holds
    // an added piece is quoted.
    let lines: Vec<(i64, i64, String, &Block)> = super::text::splitlines(&page.chars)
        .into_iter()
        .filter_map(|(start, end)| {
            let (mut start, mut end) = (start as i64, end as i64);
            while start < end && page.chars[start as usize].is_whitespace() {
                start += 1;
            }
            while end > start && page.chars[end as usize - 1].is_whitespace() {
                end -= 1;
            }
            // The observation reads a tooltip's host as its words joined, so a notice with the capture's advice in
            // its middle matches only once the advice is out; the quote is still cut from the capture, advice included.
            let line: String =
                (start..end).filter(|&at| !advised[at as usize]).map(|at| page.chars[at as usize]).collect();
            let line = squeezed(&line);
            if line.is_empty() {
                return None;
            }
            let block = capture.blocks.iter().find(|block| {
                block.start <= start
                    && end <= block.end
                    && !matches!(block.kind, BlockKind::Observation | BlockKind::DocumentTitle)
                    && !block.from_control
                    && block.source_url.is_none()
            })?;
            Some((start, end, line, block))
        })
        .collect();
    // A capture keeps the newlines a text node had in the page's source, where the observation reads the node as one
    // piece, so the lines of one block that hold a piece across their breaks are one more candidate beside each line,
    // from the line the piece starts on to the line it ends on, whatever the capture appends around it (a tooltip). A
    // piece within one line is that line's: several lines that read as several pieces are separate text nodes, and the
    // quote stays on the line that holds the reply.
    let longest = pieces.iter().map(|(text, _)| text.chars().count()).max().unwrap_or(0);
    let mut spans = Vec::new();
    for first in 0..lines.len() {
        let mut joined = lines[first].2.clone();
        let mut inside = 0;
        for last in first + 1..lines.len() {
            if !std::ptr::eq(lines[first].3, lines[last].3) || inside > longest {
                break;
            }
            let before = joined.len();
            joined.push_str(&lines[last].2);
            let crossing = pieces.iter().any(|(text, _)| {
                joined.match_indices(text.as_str()).any(|(at, _)| at < lines[first].2.len() && at + text.len() > before)
            });
            if crossing {
                spans.push((lines[first].0, lines[last].1, joined.clone(), lines[first].3));
                break;
            }
            inside += lines[last].2.chars().count();
        }
    }
    let mut lines = lines;
    lines.extend(spans);
    lines.sort_by_key(|(start, end, _, _)| (*start, std::cmp::Reverse(*end)));
    let mut used = vec![false; pieces.len()];
    let mut matched = vec![false; lines.len()];
    let mut quotes = Vec::new();
    // The capture and the observation list the page in one order, so the lines are matched to runs of pieces in that
    // order, for the most text the pairs explain. A capture line can hold text the observation lacks (a tooltip the
    // capture appends), so an unchanged help line reading the added words and more fits the added piece as well as the
    // status does; the order and the text each line explains put each line on its own piece.
    // The viewport's pieces keep the document's order among themselves, as do the pieces outside it, but an
    // observation lists all of the first before any of the second. So each is aligned on its own, the viewport's
    // first, over the lines it left: a line above the viewport repeating the new text can no longer take its piece.
    for (offset, section) in [(0, &pieces[..viewport]), (viewport, &pieces[viewport..])] {
        let open: Vec<usize> = (0..lines.len()).filter(|at| !matched[*at]).collect();
        for (line, run) in aligned(section, open.iter().map(|at| lines[*at].2.as_str())) {
            let at = open[line];
            let run = run.start + offset..run.end + offset;
            if matched[at] {
                continue;
            }
            claim(&lines, &mut matched, at);
            used[run.clone()].fill(true);
            if pieces[run].iter().any(|(_, added)| *added) {
                let (start, end, _, block) = &lines[at];
                quotes.push(evidence(&page, block, *start, *end));
            }
        }
    }
    // A line the order left unmatched takes what no other line did. A line that reads as a whole run takes it first, then
    // the part of it a run reads as, so a short piece never claims an unrelated longer line while a line that is its
    // own exists.
    for whole in [true, false] {
        for (at, (start, end, line, block)) in lines.iter().enumerate() {
            if matched[at] {
                continue;
            }
            let Some(run) = (0..pieces.len()).find_map(|from| run_in(&pieces, &used, from, line, whole)) else {
                continue;
            };
            claim(&lines, &mut matched, at);
            used[run.clone()].fill(true);
            if pieces[run].iter().any(|(_, added)| *added) {
                quotes.push(evidence(&page, block, *start, *end));
            }
        }
    }
    quotes.sort_by_key(|quote| quote.start);
    quotes
}

/// Mark the candidate at `at`, and every other that overlaps it, as taken: a line and the span it is part of are one
/// stretch of the page.
fn claim(lines: &[(i64, i64, String, &Block)], matched: &mut [bool], at: usize) {
    for (other, (start, end, _, _)) in lines.iter().enumerate() {
        matched[other] |= *start < lines[at].1 && lines[at].0 < *end;
    }
}

/// The runs of consecutive pieces the lines read as, one per line at most, both in order, chosen for the most text
/// explained: a run is a line's when the line holds all of it.
fn aligned<'a>(pieces: &[(String, bool)], lines: impl Iterator<Item = &'a str>) -> Vec<(usize, Range<usize>)> {
    let lines: Vec<&str> = lines.collect();
    let (n, m) = (lines.len(), pieces.len());
    // runs[i][s] lists the ends e with pieces[s..e] a part of lines[i], and the length of what they read.
    let runs: Vec<Vec<Vec<(usize, usize)>>> = lines
        .iter()
        .map(|line| {
            (0..m)
                .map(|from| {
                    let mut joined = String::new();
                    let mut found = Vec::new();
                    for (at, (piece, _)) in pieces.iter().enumerate().skip(from) {
                        joined.push_str(piece);
                        if !line.contains(&joined) {
                            break;
                        }
                        found.push((at + 1, joined.chars().count()));
                    }
                    found
                })
                .collect()
        })
        .collect();
    // best[i][j]: the most text lines[..i] explain with pieces[..j]. Each line either explains nothing, or reads one
    // run, and pieces it passes over carry the score forward, so a line costs its runs once rather than a scan of every
    // start for every end.
    let mut best = vec![vec![0usize; m + 1]; n + 1];
    for i in 0..n {
        let mut row = best[i].clone();
        for (s, ends) in runs[i].iter().enumerate() {
            for &(end, len) in ends {
                row[end] = row[end].max(best[i][s] + len);
            }
        }
        for j in 1..=m {
            row[j] = row[j].max(row[j - 1]);
        }
        best[i + 1] = row;
    }
    let mut found = Vec::new();
    let (mut i, mut j) = (n, m);
    while i > 0 {
        if best[i][j] == best[i - 1][j] {
            i -= 1;
        } else if j > 0 && best[i][j] == best[i][j - 1] {
            j -= 1;
        } else {
            let (s, _) = runs[i - 1]
                .iter()
                .enumerate()
                .find_map(|(s, ends)| {
                    ends.iter().find(|&&(end, len)| end == j && best[i - 1][s] + len == best[i][j]).map(|_| (s, ()))
                })
                .expect("a best score is reached by some run");
            found.push((i - 1, s..j));
            i -= 1;
            j = s;
        }
    }
    found.reverse();
    found
}

fn squeezed(text: &str) -> String {
    text.split_whitespace().collect()
}

/// The run of unused pieces from `from` that reads as `line` once whitespace is left out, or with `whole` unset the
/// longest such run that reads as a part of it and holds an added piece.
fn run_in(pieces: &[(String, bool)], used: &[bool], from: usize, line: &str, whole: bool) -> Option<Range<usize>> {
    let mut joined = String::new();
    let mut found = None;
    for at in from..pieces.len() {
        if used[at] {
            break;
        }
        joined.push_str(&pieces[at].0);
        if whole && joined == line {
            return Some(from..at + 1);
        }
        if !(if whole { line.starts_with(&joined) } else { line.contains(&joined) }) {
            break;
        }
        if !whole && pieces[from..=at].iter().any(|(_, added)| *added) {
            found = Some(from..at + 1);
        }
    }
    found
}

/// The page's rendered text, quoted block by block, for a page the run stops on without reading.
pub fn page_quotes(capture: &Capture) -> Vec<Evidence> {
    // Each block's evidence looks at every other block, so a page of many blocks is long work (#1284).
    compute(|| {
        let page = Page::new(capture);
        capture
            .blocks
            .iter()
            // A typed observation is a description code wrote, not words the page showed, and a download the session
            // kept is an earlier file appended after the page, not the page itself.
            .filter(|block| {
                !matches!(block.kind, BlockKind::Observation | BlockKind::DocumentTitle)
                    && !block.from_control
                    && block.source_url.is_none()
                    && !text::strip(page.slice(block.start, block.end)).is_empty()
            })
            .map(|block| evidence(&page, block, block.start, block.end))
            .collect()
    })
}

/// Whether `text` holds the words of `quote`, as [`quoted`] finds them on a page.
pub(crate) fn holds_words(text: &str, quote: &str) -> bool {
    spans_of(text, quote).next().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(text: &str, blocks: &[(i64, i64)]) -> Capture {
        let blocks: Vec<_> = blocks
            .iter()
            .enumerate()
            .map(|(i, (start, end))| {
                serde_json::json!({"source_id": format!("b{i}"), "frame_id": null, "kind": "paragraph",
                                   "start": start, "end": end})
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "url": "https://example.test/", "title": "t", "captured_at": "2026-11-18T00:00:00Z",
            "sha256": "s", "text": text, "blocks": blocks
        }))
        .unwrap()
    }

    #[test]
    fn a_quote_is_cut_from_the_block_that_holds_it() {
        let page = capture("Date: 12/04/2026\n\nDay: Friday", &[(0, 16), (18, 29)]);
        let day = quoted(&page, "Day: Friday", &|_| false).expect("on the page");
        assert_eq!((day.start, day.end, day.quote.as_str(), day.source_id.as_str()), (18, 29, "Day: Friday", "b1"));
    }

    #[test]
    fn a_quote_of_a_line_code_wrote_links_no_text_on_the_page() {
        // #1845: a text fragment of "Customer name: Test Person" matched nothing, since a value is no page text.
        let mut page = capture("Customer name: Test Person\n\nThank you", &[(0, 26), (28, 37)]);
        page.blocks[0].from_control = true;
        let cited = quoted(&page, "Customer name: Test Person", &|_| false).expect("the capture's own line");
        assert!(!cited.rendered_text);
        let link = crate::retrieval::cited_quote(&cited, &Default::default(), str::to_owned).1;
        assert_eq!(link, "https://example.test/");
        assert!(quoted(&page, "Thank you", &|_| false).expect("page text").rendered_text);
    }

    #[test]
    fn a_quote_is_cut_from_the_runs_own_draft_only_when_nothing_else_holds_it() {
        let page = capture("Ship Friday\n\nShip Friday\n\nBring snacks", &[(0, 11), (13, 24), (26, 38)]);
        let draft = |evidence: &Evidence| evidence.source_id != "b1";
        assert_eq!(quoted(&page, "Ship Friday", &draft).expect("on the page").source_id, "b1");
        assert_eq!(quoted(&page, "Bring snacks", &draft).expect("on the page").source_id, "b2");
    }

    /// "Thank you" above a field the run typed 17 into was the whole of what "Thank you Amount: 17" was known to hold, so
    /// the figure counted as one the site stated (#1854).
    #[test]
    fn a_quote_running_into_a_field_carries_what_the_field_holds() {
        use fastbrowse_core::models::Held;

        let mut page = capture("Thank you\n\nAmount: 17\n\nTip: 2", &[(0, 9), (11, 21), (23, 29)]);
        for (block, label, element, value) in [(1, "Amount", "main:7", "17"), (2, "Tip", "main:8", "2")] {
            page.blocks[block].control_context = Some(SourceControl {
                role: "textbox".into(),
                label: label.into(),
                context: None,
                document: Some("doc-1".into()),
                held: vec![Held { element: element.into(), value: value.into() }],
            });
        }
        let mut notes = crate::memory::Notes::default();
        notes.remember_capture(&page, 1);
        notes.remember_typing(1, "doc-1", "main:8", "2");
        let quote = |words: &str| quoted(&page, words, &|_| false).expect("on the page");
        assert_eq!(notes.typed_by_step(&quote("Thank you Amount: 17 Tip: 2")), Some(1));
        assert_eq!(notes.typed_by_step(&quote("Amount: 17 Tip: 2")), Some(1));
        assert_eq!(notes.typed_by_step(&quote("Thank you Amount: 17")), None, "the site filled this field");
        assert_eq!(quote("Thank you").control_context, None);
    }

    /// The driver quoted the title it was shown in the page's line and was refused, so a run asked for the title
    /// answered with the heading (#1857). The page's own text still comes first, even where only the run typed it.
    #[test]
    fn a_quote_of_the_title_is_cut_from_it_only_when_the_text_has_no_such_words() {
        let mut page = capture("Welcome aboard\n\nOnboarding check", &[(0, 14), (16, 32)]);
        page.blocks[1].kind = BlockKind::DocumentTitle;
        let title = quoted(&page, "Onboarding check", &|_| false).expect("the title");
        assert_eq!((title.source_id.as_str(), title.quote.as_str()), ("b1", "Onboarding check"));
        assert!(quoted(&page, "Welcome aboard Onboarding check", &|_| false).is_none(), "text and title are not one");
        let mut page = capture("Onboarding check\n\nOnboarding check", &[(0, 16), (18, 34)]);
        page.blocks[1].kind = BlockKind::DocumentTitle;
        assert_eq!(quoted(&page, "Onboarding check", &|_| true).expect("on the page").source_id, "b0");
    }

    #[test]
    fn a_quote_the_page_does_not_hold_is_not_found() {
        let page = capture("Date: 12/04/2026\n\nDay: Friday", &[(0, 16), (18, 29)]);
        assert!(quoted(&page, "Day: Monday", &|_| false).is_none());
        assert!(quoted(&page, "  ", &|_| false).is_none());
    }

    /// A row read "Boulenger (title: George Albert Boulenger), 1887", the title being code's advice, and the driver's
    /// quote of "Boulenger, 1887" was refused, so the run answered with another page's date.
    #[test]
    fn a_quote_that_leaves_out_code_advice_is_cut_with_it() {
        let (text, advice) = fastbrowse_core::page::unmark_advice(
            "| Carettochelyidae\nBoulenger\u{FDD0} (title: George Albert Boulenger)\u{FDD1}, 1887 | Pig-nosed turtle |",
            |_| true,
        );
        let mut page = capture(&text, &[(0, text.chars().count() as i64)]);
        assert!(
            quoted(&page, "Carettochelyidae\nBoulenger, 1887", &|_| false).is_none(),
            "advice code did not mark is page text"
        );
        page.advice = advice;
        let cited = quoted(&page, "Carettochelyidae\nBoulenger, 1887", &|_| false).expect("the page's own words");
        assert_eq!(cited.quote, "Carettochelyidae\nBoulenger (title: George Albert Boulenger), 1887");
        assert!(
            quoted(&page, "Boulenger (title: George Albert Boulenger), 1887", &|_| false).is_some(),
            "quoted with the advice"
        );
        assert!(quoted(&page, "Boulenger, 1888", &|_| false).is_none());
    }

    #[test]
    fn a_quote_is_whole_words_of_the_page() {
        let page = capture("Status: unverified", &[(0, 18)]);
        assert!(quoted(&page, "verified", &|_| false).is_none(), "a word cut from inside another");
        assert!(quoted(&page, "Status: unver", &|_| false).is_none(), "a word cut short");
        assert!(quoted(&page, "unverified", &|_| false).is_some());
    }

    #[test]
    fn a_quote_of_a_table_row_carries_the_header_its_block_opens_with() {
        let text = "| Team | Year | Wins | Losses |\n| --- | --- | --- | --- |\n| Boston Bruins | 1990 | 44 | 24 |";
        let page: Capture = serde_json::from_value(serde_json::json!({
            "url": "https://example.test/", "title": "t", "captured_at": "2026-11-18T00:00:00Z", "sha256": "s",
            "text": text, "blocks": [{"source_id": "r", "frame_id": null, "kind": "table", "start": 0,
                                      "end": text.chars().count()}]
        }))
        .unwrap();
        let row = quoted(&page, "| Boston Bruins | 1990 | 44 | 24 |", &|_| false).expect("on the page");
        assert_eq!((row.start, row.quote.as_str()), (0, text));
        let header = quoted(&page, "| Team | Year |", &|_| false).expect("on the page");
        assert_eq!(header.quote, "| Team | Year |", "a quote of the header itself is cut as written");
    }

    #[test]
    fn a_quote_may_run_across_blocks_of_one_document_but_not_into_another() {
        let text = "Total: $\n43.18\nAd";
        let page: Capture = serde_json::from_value(serde_json::json!({
            "url": "https://example.test/", "title": "t", "captured_at": "2026-11-18T00:00:00Z", "sha256": "s",
            "text": text, "blocks": [
                {"source_id": "main/div:0", "frame_id": null, "kind": "paragraph", "start": 0, "end": 8},
                {"source_id": "main/div:1", "frame_id": null, "kind": "paragraph", "start": 9, "end": 14},
                {"source_id": "f/div:2", "frame_id": "f", "kind": "paragraph", "start": 15, "end": 17}]
        }))
        .unwrap();
        let total = quoted(&page, "Total: $\n43.18", &|_| false).expect("one document's blocks");
        assert_eq!((total.start, total.end), (0, 14));
        let spaced = quoted(&page, "Total: $ 43.18", &|_| false).expect("the words, whatever whitespace joins them");
        assert_eq!((spaced.start, spaced.end, spaced.quote.as_str()), (0, 14, "Total: $\n43.18"));
        assert!(quoted(&page, "Total: $43.18", &|_| false).is_none(), "words the page keeps apart are not one word");
        assert!(
            quoted(&page, "43.18\nAd", &|_| false).is_none(),
            "a quote into another frame's block is not one passage"
        );
    }
}
