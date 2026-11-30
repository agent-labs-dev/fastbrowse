//! A capture's text indexed as Python indexes a `str`, and the patterns retrieval matches against it.
//!
//! Block offsets are code points, so every slice here takes code point offsets and clamps them the way a Python slice
//! does: a quote cut one character apart from Python's is another citation id.

use fastbrowse_core::page::Capture;
use fastbrowse_core::py::text::{is_space, is_word};

use crate::pyre::{Pat, byte_offsets, is_digit};

/// A capture with its text indexed by code point.
pub(crate) struct Page<'a> {
    pub capture: &'a Capture,
    pub chars: Vec<char>,
    bytes: Vec<usize>,
}

impl<'a> Page<'a> {
    pub fn new(capture: &'a Capture) -> Page<'a> {
        Page { capture, chars: capture.text.chars().collect(), bytes: byte_offsets(&capture.text) }
    }

    pub fn len(&self) -> i64 {
        self.chars.len() as i64
    }

    fn clamp(&self, at: i64) -> usize {
        at.clamp(0, self.len()) as usize
    }

    /// `capture.text[start:end]`.
    pub fn slice(&self, start: i64, end: i64) -> &'a str {
        let (start, end) = (self.clamp(start), self.clamp(end));
        if start >= end {
            return "";
        }
        &self.capture.text[self.bytes[start]..self.bytes[end]]
    }
}

/// Whether a character ends a line for `str.splitlines`.
fn line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// `str.splitlines(keepends=True)` as code point spans: `\r\n` is one break, and so are the other separators Python
/// splits on, the vertical tab and the Unicode line and paragraph separators among them.
pub(crate) fn splitlines(chars: &[char]) -> Vec<(usize, usize)> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while at < chars.len() {
        if line_break(chars[at]) {
            let end = if chars[at] == '\r' && chars.get(at + 1) == Some(&'\n') { at + 2 } else { at + 1 };
            lines.push((start, end));
            start = end;
            at = end;
        } else {
            at += 1;
        }
    }
    if start < chars.len() {
        lines.push((start, chars.len()));
    }
    lines
}

/// The shapes of value `_spans` finds, by the field's annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpanKind {
    Str,
    Date,
    Number,
}

/// `$` without MULTILINE at `at`.
fn at_end(chars: &[char], at: usize) -> bool {
    at == chars.len() || (at + 1 == chars.len() && chars[at] == '\n')
}

/// `r"\S[^\n]*?(?:[.!?](?=[ \t]|$)|(?=\n|$))"`: a sentence or the rest of a line. Written out because its lazy run
/// can cover a whole line of a long block, which a recursive matcher would walk one frame per character.
fn sentences(chars: &[char]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(start) = (at..chars.len()).find(|i| !is_space(chars[*i])) {
        let mut end = start + 1;
        loop {
            if chars.get(end).is_some_and(|c| matches!(c, '.' | '!' | '?'))
                && (matches!(chars.get(end + 1), Some(' ' | '\t')) || at_end(chars, end + 1))
            {
                end += 1;
                break;
            }
            if chars.get(end) == Some(&'\n') || at_end(chars, end) {
                break;
            }
            end += 1;
        }
        found.push((start, end));
        at = end;
    }
    found
}

pub(crate) fn currency(c: char) -> bool {
    matches!(c, '$' | '\u{a3}' | '\u{20ac}' | '\u{a5}')
}

fn sign(c: char) -> bool {
    matches!(c, '+' | '-')
}

/// The pattern `_spans` uses for one annotation.
fn span_pattern(kind: SpanKind) -> Pat {
    let digit = || Pat::class(is_digit);
    match kind {
        SpanKind::Str => unreachable!("sentences are matched by `sentences`"),
        SpanKind::Date => Pat::Seq(vec![
            Pat::not_behind(is_digit),
            Pat::repeat(digit(), 4, 4),
            Pat::lit("-"),
            Pat::repeat(digit(), 2, 2),
            Pat::lit("-"),
            Pat::repeat(digit(), 2, 2),
            Pat::not_ahead(digit()),
        ]),
        SpanKind::Number => Pat::Seq(vec![
            Pat::not_behind(|c| is_word(c) || c == '.' || c == ','),
            Pat::alt(vec![
                Pat::Seq(vec![
                    Pat::alt(vec![
                        Pat::Seq(vec![Pat::opt(Pat::class(sign)), Pat::class(currency)]),
                        Pat::Seq(vec![Pat::class(currency), Pat::opt(Pat::class(sign))]),
                    ]),
                    Pat::star(Pat::class(|c| c == ' ' || c == '\t')),
                ]),
                Pat::opt(Pat::class(sign)),
            ]),
            Pat::alt(vec![
                Pat::Seq(vec![
                    Pat::repeat(digit(), 1, 3),
                    Pat::plus(Pat::Seq(vec![Pat::lit(","), Pat::repeat(digit(), 3, 3)])),
                ]),
                Pat::plus(digit()),
            ]),
            Pat::opt(Pat::Seq(vec![Pat::lit("."), Pat::plus(digit())])),
            Pat::not_ahead(Pat::alt(vec![
                Pat::class(|c| is_word(c) || c == ','),
                Pat::Seq(vec![Pat::lit("."), digit()]),
            ])),
        ]),
    }
}

/// `_spans(text, annotation)`: every value of the annotation's shape, as code point spans with their text.
pub(crate) fn spans(value: &str, kind: SpanKind) -> Vec<(usize, usize, String)> {
    let chars: Vec<char> = value.chars().collect();
    let found = match kind {
        SpanKind::Str => sentences(&chars),
        other => span_pattern(other).find_iter(&chars),
    };
    found.into_iter().map(|(start, end)| (start, end, chars[start..end].iter().collect())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_end_at_a_stop_or_a_line() {
        let found: Vec<String> = spans("One. Two!\nthree", SpanKind::Str).into_iter().map(|s| s.2).collect();
        assert_eq!(found, ["One.", "Two!", "three"]);
    }

    #[test]
    fn numbers_take_currency_and_thousands() {
        let found: Vec<String> =
            spans("$1,234.50 and -\u{20ac} 3 but 1234,567 x9", SpanKind::Number).into_iter().map(|s| s.2).collect();
        assert_eq!(found, ["$1,234.50", "-\u{20ac} 3"]);
    }
}
