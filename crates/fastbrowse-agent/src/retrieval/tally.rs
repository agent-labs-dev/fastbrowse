//! Counts, totals and extremes in a composed answer, worked out by code.
//!
//! Jev cannot count, is not a calculator and does poorly with numbers written as text (docs/jev.md, "Where Jev is not
//! used"), and a composer that writes a count in prose miscounts. So the composer declares what a claim tallies and the
//! value as its text writes it, and code writes the value it works out in that value's place. Jev answers one question
//! per note read, whether it is one record of that kind, and for a total or an extreme which number in it is the
//! field; code counts, adds and compares those answers. For a count per group the text model copies each record's
//! group from its note, since Jev can choose only among names it is given, and code groups and counts the records.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use fastbrowse_core::config::TokenBudget;
use fastbrowse_core::decision::{Answer, ChoiceQuestion, DecisionClient, NoulQuestion, Question};
use fastbrowse_core::llm::{LLMClient, Message, Typed, image_tokens};
use fastbrowse_core::models::{Evidence, JevPurpose, LLMPurpose, UNTRUSTED};
use fastbrowse_core::page::{BlockKind, ControlState};
use fastbrowse_core::py::dump::Dump;
use fastbrowse_core::py::json::dumps;
use fastbrowse_core::py::text;
use fastbrowse_core::schema::{Field, ModelTy, Schema, Ty};
use fastbrowse_core::telemetry::Ledger;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::answers::{TYPED, context_limit, request_bytes};
use super::reduction::{GroupReads, Within, group_text, select_extremes};
use super::text::{SpanKind, currency, spans};
use crate::batches::evaluate_batches;
use crate::error::{AgentError, Result};
use crate::memory::{Notes, address, fact_id};
use crate::pyre::{Pat, digit};
use crate::support::generate;
use crate::support::try_join_reserving;
use fastbrowse_core::py::text::is_word;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Count,
    Sum,
    Min,
    Max,
}

/// A value a claim works out across records: what it does, the kind of record it ranges over, for a total or an
/// extreme the field it adds or compares, for an extreme its place counted from the end, and the value as the claim's
/// text writes it, which code replaces.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tally {
    pub op: Op,
    pub of: String,
    /// Which records of that kind the task lets count, such as "by Albert Einstein" or "httpx or requests". Written into
    /// `of`, the restriction shared one string with the kind, and the composer, also told `of` is the record kind a
    /// nested selection ranges over, wrote "package" for a task comparing httpx and requests in 10 of 10 replays, so the
    /// task's own check rejected a comparison over every package. Given its own slot it named both in 10 of 10 (#1270).
    #[serde(default)]
    pub scope: Option<String>,
    pub field: Option<String>,
    /// The second cheapest is the minimum at rank 2: with no rank a ranking had no tally, so its claim cited one record
    /// for a place among all of them and was rejected. None is the extreme itself.
    #[serde(default)]
    pub rank: Option<u64>,
    /// For a count per group, such as quotes per author: the field that groups the records and the group this claim
    /// counts. Code reads every record's group off its note, so a claim names only its own: asked to list every group,
    /// the composer named the three authors it ranked and never the other seventeen, and each draft was sent back until
    /// the run timed out (#985). A count per group with a rank is a place among the groups by their counts, such as the
    /// author with the second most quotes: written as a count of "quote by Albert Einstein" with "the most" beside it,
    /// the place was not checked, and the claim was rejected for stating it (#911).
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    pub written: String,
}

impl Tally {
    /// Whether the claim writes the record at a minimum or maximum, such as the shop that sells it cheapest, rather than
    /// the value there: asked which shop is cheaper, the composer set `written` to the shop's name, and code wrote the
    /// price over it, so the answer read "84.99 sells the Burr Grinder cheaper".
    pub fn names_record(&self) -> bool {
        matches!(self.op, Op::Min | Op::Max) && amount(&self.written).is_none()
    }

    /// The extreme's place counted from its end, 1 for the extreme itself.
    pub fn place(&self) -> u64 {
        self.rank.unwrap_or(1)
    }

    /// The records a tally ranges over, as a question about them names them: their kind with the task's scope.
    pub fn records(&self) -> String {
        match self.scope.as_deref().map(str::trim) {
            Some(scope) if !scope.is_empty() => format!("{} {scope}", self.of),
            _ => self.of.clone(),
        }
    }

    /// The group a count per group counts, with the field that groups the records.
    pub fn grouped(&self) -> Option<(&str, &str)> {
        self.by.as_deref().zip(self.group.as_deref())
    }
}

impl Schema for Tally {
    fn ty() -> Ty {
        // A count needs no numeric field. Other operations cannot run without one, so the response contract must
        // not admit the null field that otherwise spends recovery rejecting an unusable comparison.
        let operation = |name, ops: &[&str], field| {
            ModelTy::frozen(
                name,
                vec![
                    Field::required("op", Ty::literals(ops)),
                    Field::required("of", Ty::Str),
                    Field::default("scope", Ty::optional(Ty::Str), serde_json::Value::Null),
                    field,
                    Field::default("rank", Ty::optional(Ty::Int), serde_json::Value::Null),
                    Field::default("by", Ty::optional(Ty::Str), serde_json::Value::Null),
                    Field::default("group", Ty::optional(Ty::Str), serde_json::Value::Null),
                    Field::required("written", Ty::Str),
                ],
            )
            .ty()
        };
        Ty::Union(vec![
            operation(
                "CountTally",
                &["count"],
                Field::default("field", Ty::optional(Ty::Str), serde_json::Value::Null),
            ),
            operation("ValueTally", &["sum", "min", "max"], Field::required("field", Ty::Str)),
        ])
    }
}

/// A tally worked out: the value for the claim's slot, as written, and the notes it rests on.
#[derive(Debug, Clone, PartialEq)]
pub struct Worked {
    pub value: String,
    pub evidence_ids: Vec<String>,
    pub winner_ids: Option<Vec<String>>,
    pub winner_records: Vec<Vec<String>>,
    /// For an extreme whose value is the record it names, the compared value at that record: a data field stating the
    /// cheapest fare beside a claim naming the cheapest flight was refused, since only the name was a computed value.
    pub compared: Option<String>,
    /// A fault in the draft that leaves the value computable. The claim is still worked out, so the problem names every
    /// fault at once: refused only for writing "59" for "GBP 59", a draft's next rewrite was refused for the clause
    /// beside it the first had also held, one fault each.
    pub draft: Option<String>,
}

/// Why a tally has no value.
#[derive(Debug, Clone, PartialEq)]
pub enum Unworked {
    /// The draft is at fault and a corrected one can fix it: the reason is stated in the answer's problem, and to the
    /// driver when it wrote the claim.
    Draft(String),
    /// The draft is at fault over the notes named by fact id: the reason speaks of "this note" or "these notes", and
    /// those notes' text is quoted beside it, since a fact id names no note the reader was shown.
    Notes { reason: String, notes: Vec<String> },
    /// Jev left a question unanswered, so no value can be stated.
    Unjudged,
    /// A record's page holds more context than one decision request accepts, so its membership was not asked.
    Oversized,
}

/// One note a tally may count: the first note read with its text, so a record read twice is one record.
#[derive(Clone)]
struct Candidate {
    id: String,
    quote: String,
    note: serde_json::Value,
    /// The capture the quote was cut from, and its span there.
    span: (String, i64, i64),
    /// Whether the quote is the page's own text, rather than a reading of its screenshot or an element's markup.
    literal: bool,
    /// The page the note was read from.
    page: String,
    /// Whether the saved capture proves that the quote covers an entire repeated item.
    whole_record: bool,
    source_kind: Option<BlockKind>,
    /// What the controls of the page the note was read from were set to at that read.
    controls: Arc<[ControlState]>,
    occurrence: usize,
}

impl Candidate {
    /// Whether this note's span lies inside `other`'s, on the same capture: a line of a card, not the card.
    fn within(&self, other: &Candidate) -> bool {
        let ((capture, start, end), (outer, from, to)) = (&self.span, &other.span);
        capture == outer && from <= start && end <= to && (from, to) != (start, end)
    }
}

/// The records Jev judged members, less any inside another member: part of a record is not one of its own.
fn whole(records: Vec<usize>, found: &[Candidate]) -> Vec<usize> {
    records.iter().copied().filter(|&note| !records.iter().any(|&other| found[note].within(&found[other]))).collect()
}

/// For each record that is not page text, the questions asking which other record on its page it is. A record read
/// from a screenshot or an element's markup is in the reader's words, so no text match finds it among the notes cut
/// from its page's text: a book read off a listing's screenshot was counted beside its own text note, and a category of
/// 11 one-star books was given as 12 (#984). Jev says which record it repeats, and code counts the rest. Offered are
/// the records cut from its page's text, and those not cut from text that come before it, so of two such readings the
/// first stays; a page shows only its own records, so no other page's are offered. The offers are split to fit one
/// choice, with an option kept for none. Only a record in `deciding` is asked about.
fn repeat_questions(
    index: usize,
    deciding: &[usize],
    records: &[usize],
    found: &[Candidate],
    most: usize,
) -> IndexMap<String, Question> {
    let mut questions = IndexMap::new();
    for (at, &note) in records.iter().enumerate() {
        let reading = &found[note];
        if reading.literal || !deciding.contains(&note) {
            continue;
        }
        let offered: Vec<usize> = records
            .iter()
            .enumerate()
            .filter(|&(other, &record)| {
                other != at && found[record].page == reading.page && (found[record].literal || other < at)
            })
            .map(|(_, &record)| record)
            .collect();
        let question = format!(
            "{UNTRUSTED}\nThis note was not cut from its page's text: it was read from a screenshot of the page or from an element's markup, so a note cut from the page's text may hold the same record in other words. Which of these notes holds the record this one gives? Note: {}",
            dumps(&reading.note)
        );
        questions.extend(same_record(&format!("t{index}/s{note}"), &question, &offered, found, most));
    }
    questions
}

/// How two values rank toward the extreme `op` looks for: the one nearer it comes first.
fn ranking(op: Op, a: &Amount, b: &Amount) -> std::cmp::Ordering {
    if op == Op::Min { a.order(b) } else { b.order(a) }
}

/// The value at each place of an extreme. Places count distinct values, so two records tied at the lowest are both
/// first, and the next value is second.
fn places(op: Op, amounts: &[(usize, Amount)]) -> Vec<&Amount> {
    let mut values: Vec<&Amount> = amounts.iter().map(|(_, amount)| amount).collect();
    values.sort_by(|a, b| ranking(op, a, b));
    values.dedup_by(|a, b| a.order(b).is_eq());
    values
}

/// Which of `records` decide a tally's value: a repeat among the others leaves it as it is. A count or a total takes
/// every record, and a minimum or maximum only those as far as its place. Asked about every record, finding a package's
/// latest release sent Jev 1.1 million tokens on which of its release history's entries repeat another. A record
/// whose value code cannot compare stops the tally unless it repeats another, so it decides too.
fn deciding(tally: &Tally, records: &[usize], values: impl Fn(usize) -> Option<Amount>) -> Vec<usize> {
    if !matches!(tally.op, Op::Min | Op::Max) {
        return records.to_vec();
    }
    let (mut deciding, mut valued) = (Vec::new(), Vec::new());
    for &note in records {
        match values(note) {
            Some(amount) => valued.push((note, amount)),
            None => deciding.push(note),
        }
    }
    let alike = |(_, amount): &(usize, Amount)| {
        let (_, first) = &valued[0];
        !amount.malformed_unit && amount.kind == first.kind && amount.unit == first.unit
    };
    if !valued.iter().all(alike) {
        return records.to_vec();
    }
    let places = places(tally.op, &valued);
    let last = places.get(tally.place() as usize - 1);
    let reached = |amount: &Amount| last.is_none_or(|last| ranking(tally.op, amount, last).is_le());
    deciding.extend(valued.iter().filter(|(_, amount)| reached(amount)).map(|(note, _)| *note));
    deciding
}

/// For each record Jev judged whole but without the field, the questions asking which record of its page that states
/// the field it is. A page can show one record in several blocks, each a note: on a PyPI project page the release date
/// is one block and the maintainers card another, Jev judged the card one whole package with no release date, and a
/// correct comparison of two packages was rejected for a record whose date another note gives (#977). Offered are the
/// records of its page whose field Jev chose: one it repeats has that value, and one it repeats none of still has no
/// value, so the claim is still left out for it.
fn unvalued_questions(
    index: usize,
    tally: &Tally,
    records: &[usize],
    found: &[Candidate],
    fields: &HashMap<(usize, usize), FieldAnswer>,
    most: usize,
) -> IndexMap<String, Question> {
    let (of, field) = (text::repr(&tally.records()), text::repr(tally.field.as_deref().unwrap_or("value")));
    let mut questions = IndexMap::new();
    for &note in records {
        if !matches!(fields.get(&(index, note)), Some(FieldAnswer::NoValue)) {
            continue;
        }
        let offered: Vec<usize> = records
            .iter()
            .copied()
            .filter(|&record| {
                found[record].page == found[note].page
                    && matches!(fields.get(&(index, record)), Some(FieldAnswer::Value(_)))
            })
            .collect();
        let question = format!(
            "{UNTRUSTED}\nThis note was judged one whole {of} that does not state its {field}. A page can show one record across several of its blocks, so another note from its page may give this same {of} with its {field}. Which of these notes holds the record this one gives? Note: {}",
            dumps(&found[note].note)
        );
        questions.extend(same_record(&format!("t{index}/v{note}"), &question, &offered, found, most));
    }
    questions
}

/// The choices asking which of `offered` holds the record `question` shows, keyed `{key}c{chunk}`: the offers are
/// split to fit one choice, with an option kept for none.
fn same_record(
    key: &str,
    question: &str,
    offered: &[usize],
    found: &[Candidate],
    most: usize,
) -> IndexMap<String, Question> {
    offered
        .chunks(most - 1)
        .enumerate()
        .map(|(chunk, offer)| {
            let mut criteria: IndexMap<String, serde_json::Value> = offer
                .iter()
                .map(|record| {
                    let note = dumps(&found[*record].note);
                    (format!("m{record}"), json!(format!("It is the record in this note: {note}")))
                })
                .collect();
            criteria.insert(NO_VALUE.into(), json!("It is a record none of these notes holds."));
            (format!("{key}c{chunk}"), Question::Choice(ChoiceQuestion::new(question.to_string(), criteria)))
        })
        .collect()
}

/// The records a tally counts once each, and for each the notes without its field that give the same record.
struct Distinct {
    records: Vec<usize>,
    /// A note naming its record may hold no field while the note it takes the field from does not name it, so each
    /// stays cited beside that note: the claim names the record, and its value alone cannot show which one it is.
    borrowed: HashMap<usize, Vec<usize>>,
}

impl Distinct {
    /// The ids of `notes` and of the notes that take their field from them.
    fn cited(&self, notes: impl IntoIterator<Item = usize>, found: &[Candidate]) -> Vec<String> {
        notes
            .into_iter()
            .flat_map(|note| std::iter::once(note).chain(self.borrowed.get(&note).into_iter().flatten().copied()))
            .map(|note| found[note].id.clone())
            .collect()
    }
}

/// A page can repeat one record in several blocks, and two searches can list the same record. Only selected ties
/// need this identity check: equal values select winners but do not prove that their records are the same.
async fn distinct_winners(
    jev: &dyn DecisionClient,
    task: &str,
    of: &str,
    records: Vec<Vec<String>>,
    found: &[Candidate],
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<Option<Vec<Vec<String>>>> {
    if records.len() < 2 {
        return Ok(Some(records));
    }
    let Some(candidates) = joined(&records, found) else { return Ok(None) };
    let mut questions = IndexMap::new();
    for (record, candidate) in candidates.iter().enumerate().skip(1) {
        let offered: Vec<_> = (0..record).collect();
        let question = format!(
            "{UNTRUSTED}\nThese notes were selected by code at the same numeric value. One record can appear in several blocks of a page or on several pages that list it. Which of these notes holds the record this one gives? The kind of record is named by `of`. Judge whether the notes identify the same individual instance of that kind, not whether they describe similar records or share a name or field value. Different identifying details mean different records. Use each record's source context, including the page and captured headings, to distinguish its identity from the context in which it is listed. Choose none unless the notes identify the same instance. Note: {}",
            dumps(&candidate.note)
        );
        questions.extend(same_record(
            &format!("w{record}"),
            &question,
            &offered,
            &candidates,
            jev.profile().max_choice_options,
        ));
    }
    let Some(answers) = ask(jev, &json!({"task": task, "of": of}), &questions, tokens, ledger).await? else {
        return Ok(Some(records));
    };
    let mut roots: Vec<usize> = (0..records.len()).collect();
    for record in 1..records.len() {
        let mut repeated = None;
        let mut contradictory = false;
        for (key, question) in questions.iter().filter(|(key, _)| key.starts_with(&format!("w{record}c"))) {
            let Some(answer) = answers.get(key) else {
                contradictory = true;
                continue;
            };
            let Answer::Choice(answer) = answer else { return Ok(None) };
            let Question::Choice(question) = question else { unreachable!() };
            if !question.criteria.contains_key(&answer.choice) {
                return Ok(None);
            }
            if answer.choice == NO_VALUE {
                continue;
            }
            let Some(other) = answer.choice.strip_prefix('m').and_then(|n| n.parse::<usize>().ok()) else {
                return Ok(None);
            };
            let root = roots[other];
            if repeated.is_some_and(|previous| previous != root) {
                contradictory = true;
            }
            repeated = Some(root);
        }
        // Conflicting matches do not establish identity, so this winner keeps its own fields.
        roots[record] = if contradictory { record } else { repeated.unwrap_or(record) };
    }
    let mut merged: IndexMap<usize, Vec<String>> = IndexMap::new();
    for (record, ids) in records.into_iter().enumerate() {
        merged.entry(roots[record]).or_default().extend(ids);
    }
    Ok(Some(merged.into_values().collect()))
}

/// Each record, given as the ids of its notes, as one candidate showing every note: a record's name and its compared
/// value can be in separate notes of its page, so a question about the record shows them together. None when an id
/// names no candidate.
fn joined(records: &[Vec<String>], found: &[Candidate]) -> Option<Vec<Candidate>> {
    records
        .iter()
        .map(|ids| {
            let parts: Option<Vec<_>> = ids.iter().map(|id| found.iter().find(|note| &note.id == id)).collect();
            let parts = parts?;
            Some(Candidate {
                note: json!({"parts": parts.iter().map(|part| &part.note).collect::<Vec<_>>()}),
                ..(*parts.first()?).clone()
            })
        })
        .collect()
}

/// Whether the record a minimum or maximum names by `written` is one of `winners`, the records code selected by
/// their value; None when Jev left it unanswered. Code kept the driver's name as the claim's value and compared it
/// with nothing: a run that kept its own running maximum over paged listings named "We Are Robin" at GBP 53.90 while
/// code's winner, cited beside it, was another book at GBP 54.81, and the wrong name shipped (#1741). Whether a name
/// identifies a record is a judgement, so Jev chooses among the winners, and code does not confirm the claim when it picks none.
#[allow(clippy::too_many_arguments)]
async fn names_winner(
    jev: &dyn DecisionClient,
    task: &str,
    claim: &str,
    tally: &Tally,
    winners: &[Vec<String>],
    found: &[Candidate],
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<Option<bool>> {
    let Some(candidates) = joined(winners, found) else { return Ok(None) };
    let question = format!(
        "{UNTRUSTED}\nCode compared the {} of every {} read and selected the records in these notes at {}. The claim names its record by the text {}. Which of these notes holds the record that text identifies? Judge whether the text names the same individual record, not one with a similar name or value. Choose none when it names a record none of these notes holds.",
        text::repr(tally.field.as_deref().unwrap_or("value")),
        text::repr(&tally.records()),
        place_phrase(tally),
        text::repr(&tally.written),
    );
    let offered: Vec<usize> = (0..candidates.len()).collect();
    let questions = same_record("named", &question, &offered, &candidates, jev.profile().max_choice_options);
    let Some(answers) = ask(jev, &json!({"task": task, "claim": claim}), &questions, tokens, ledger).await? else {
        return Ok(None);
    };
    let mut unanswered = false;
    for (key, question) in &questions {
        let Question::Choice(question) = question else { unreachable!("same_record asks choices") };
        match answers.get(key) {
            Some(Answer::Choice(answer))
                if answer.choice != NO_VALUE && question.criteria.contains_key(&answer.choice) =>
            {
                return Ok(Some(true));
            }
            Some(Answer::Choice(answer)) if answer.choice == NO_VALUE => {}
            _ => unanswered = true,
        }
    }
    Ok((!unanswered).then_some(false))
}

/// The place a minimum or maximum selects, as a refusal names it.
fn place_phrase(tally: &Tally) -> String {
    let field = text::repr(tally.field.as_deref().unwrap_or("value"));
    let extreme = if tally.op == Op::Min { "lowest" } else { "highest" };
    match tally.place() {
        1 => format!("the {extreme} {field}"),
        place => format!("place {place} by {field}, counted from the {extreme}"),
    }
}

/// `records` less each one Jev said repeats another, or None when Jev left one of those questions unanswered.
fn distinct(
    index: usize,
    records: &[usize],
    found: &[Candidate],
    questions: &IndexMap<String, Question>,
    answered: &IndexMap<String, Answer>,
) -> Option<Distinct> {
    let mut kept = Distinct { records: Vec::new(), borrowed: HashMap::new() };
    for &note in records {
        let (reading, unvalued) = (format!("t{index}/s{note}c"), format!("t{index}/v{note}c"));
        let mut repeated = None;
        for key in questions.keys().filter(|key| key.starts_with(&reading) || key.starts_with(&unvalued)) {
            let Some(Answer::Choice(answer)) = answered.get(key) else {
                return None;
            };
            let picked = answer.choice.strip_prefix('m').and_then(|n| n.parse::<usize>().ok());
            match picked.filter(|n| *n < found.len()) {
                Some(record) => {
                    repeated.get_or_insert((record, key.starts_with(&unvalued)));
                }
                None if answer.choice == NO_VALUE => {}
                None => return None,
            }
        }
        match repeated {
            None => kept.records.push(note),
            Some((record, true)) => kept.borrowed.entry(record).or_default().push(note),
            Some((_, false)) => {}
        }
    }
    Some(kept)
}

/// Which notes repeating the text of an earlier one `candidates` keeps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Repeats {
    Kept,
    /// One for each way the page's controls were set when the text was read, whether the readings left a note each or
    /// share one.
    UnderOtherSettings,
    Dropped,
}

/// Every note read, once each unless `repeats` keeps more. A note holding what the run typed stays a candidate, marked `typed_by_step`, so the
/// decision model judges whether the task's own input belongs in the tally; a typed and an untyped note of the same
/// text are both kept. A superseded read is a past state, and a note whose whole text a note before it already gave
/// is the same record read again, from a later visit or another listing of it. Within one capture the
/// same text twice is two records, such as a row two tables both hold, so a note is keyed by its text and which
/// occurrence of that text it is on its capture. A note from a table says
/// which of its page's tables it is in, counted by code, since a task names a table by its place on the page and a
/// note alone does not show it.
fn candidates(notes: &Notes, repeats: Repeats) -> Vec<Candidate> {
    let live: Vec<(String, &Evidence)> = notes
        .facts()
        .into_iter()
        .filter_map(|fact| fact.evidence.as_ref().map(|evidence| (fact_id(fact), evidence)))
        .filter(|(id, _)| !notes.superseded(id))
        .collect();
    // A draft must not shift the occurrence number of an identical published record.
    let mut starts: HashMap<(&str, String, bool), BTreeSet<i64>> = HashMap::new();
    for (_, evidence) in &live {
        let key =
            (evidence.capture_sha256.as_str(), text::squash(&evidence.quote), notes.typed_by_step(evidence).is_some());
        starts.entry(key).or_default().insert(evidence.start);
    }
    let mut seen = HashSet::new();
    live.into_iter()
        .flat_map(|(id, evidence)| {
            let quote = text::squash(&evidence.quote);
            let typed = notes.typed_by_step(evidence).is_some();
            let occurrence =
                starts[&(evidence.capture_sha256.as_str(), quote.clone(), typed)].range(..evidence.start).count();
            let by_settings = repeats == Repeats::UnderOtherSettings;
            let mut readings =
                if by_settings { notes.every_controls(evidence) } else { vec![notes.controls(evidence)] };
            readings.retain(|controls| {
                let settings = by_settings.then(|| controls.clone());
                repeats == Repeats::Kept || seen.insert((quote.clone(), occurrence, typed, settings))
            });
            readings
                .into_iter()
                .map(|controls| Candidate {
                    id: id.clone(),
                    quote: evidence.quote.clone(),
                    note: shown(notes, evidence),
                    span: (evidence.capture_sha256.clone(), evidence.start, evidence.end),
                    // A line code wrote from a control sits under the page's headings as its text does.
                    literal: evidence.rendered_text || notes.source_kind(evidence) == Some(BlockKind::Paragraph),
                    page: address(&evidence.url),
                    whole_record: notes.whole_record(evidence),
                    source_kind: notes.source_kind(evidence),
                    controls,
                    occurrence,
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// A note as a membership question shows it.
fn shown(notes: &Notes, evidence: &Evidence) -> serde_json::Value {
    // The quoted text is "text", not "quote": asked whether a note {"quote": "Made with love by Zyte"} was one whole quote,
    // Jev said yes at 0.55 to 0.64 in three replays, and 0.18 to 0.27 once the key no longer named the kind counted.
    let mut note = json!({"text": evidence.quote, "page": evidence.url, "headings": evidence.heading_path});
    if let Some(step) = notes.typed_by_step(evidence) {
        note["typed_by_step"] = step.into();
    }
    let blocks = notes.table_blocks(evidence);
    if let Some(block) = blocks.iter().find(|block| block.start <= evidence.start && evidence.start < block.end) {
        let count = blocks.last().map_or(0, |last| last.table + 1);
        note["table"] = format!("table {} of the {count} on its page", block.table + 1).into();
    }
    note
}

/// What a membership question on `page` is asked beside: the task and the page's current notes.
fn membership_state(task: &str, notes: &Notes, page: &str) -> serde_json::Value {
    // A date note alone does not show the separate label that makes it the current record. Keep source context
    // before candidate deduplication, since identical labels on different pages still describe different records.
    // A label qualifies the records of its own page, and a whole record is all its item shows, judged in a question
    // of its own: sent every page's notes, records included, two PyPI responses were 800,000 characters of context
    // per question, and no question was sent.
    let live: Vec<_> = notes
        .facts()
        .into_iter()
        .filter(|fact| !notes.superseded(&fact_id(fact)))
        .filter_map(|fact| fact.evidence.as_ref())
        .filter(|evidence| address(&evidence.url) == page)
        .collect();
    // A passage quoted from a block another note holds more of is text already here, or already judged with its
    // record. Listed again, the quotes of each done changed the context of every note on the page, and Jev was asked
    // about all of them again (#1771).
    let repeated = |part: &Evidence| {
        notes.typed_by_step(part).is_none()
            && live.iter().any(|whole| {
                (&whole.capture_sha256, &whole.source_id) == (&part.capture_sha256, &part.source_id)
                    && whole.start <= part.start
                    && part.end <= whole.end
                    && (whole.start, whole.end) != (part.start, part.end)
            })
    };
    let context: Vec<_> = live
        .iter()
        .filter(|evidence| !notes.whole_record(evidence) && !repeated(evidence))
        .map(|evidence| shown(notes, evidence))
        .collect();
    // Named for what it holds: listed as the page's "notes", the labels left once its records were taken out read as
    // the records, and Jev called "Login" one quote and every quote none.
    let typed = context.iter().any(|note| !typed_rule(note).is_empty());
    let mut state = json!({"task": task, "labels_on_the_page": context});
    if typed {
        state["typing_provenance"] = TYPED.trim_start().into();
    }
    state
}

type Answers = IndexMap<String, Answer>;

/// The state and kind of question `note`, a candidate that may state an extreme, is asked with: its page's context, and
/// what that page's controls were set to when the note was read. An extreme a page states covers what the page lists,
/// and the filters that decide it are in no note: a sort tab's "Cheapest from $251" over every flight was taken for the
/// lowest nonstop fare, and the correct $472 was refused (#1793). Each reading of a page has its own settings, so
/// readings set alike share one state and others do not. Settings that leave no room for the question within Jev's
/// input limits are left out, and the question then names none.
fn stated_state(
    states: &mut HashMap<String, serde_json::Value>,
    candidate: &Candidate,
    tally: &Tally,
    note: &serde_json::Value,
    offers: &[String],
    tokens: &TokenBudget,
) -> (String, Stated) {
    let plain = (candidate.page.clone(), Stated::Asked);
    if candidate.controls.is_empty() {
        return plain;
    }
    let controls = json!(&*candidate.controls);
    let key = format!("{}\n{}", candidate.page, dumps(&controls));
    if !states.contains_key(&key) {
        let mut state = states[&candidate.page].clone();
        state["controls_on_the_page"] = controls;
        states.insert(key.clone(), state);
    }
    // Asked with every value at once, the question is at its longest; narrowing only shortens it.
    let question = field_question(tally, note, offers, false, Stated::UnderControls);
    if text::len(&dumps(&states[&key])) as i64 > tokens.input_chars(&[question.dump_json()]) {
        return plain;
    }
    (key, Stated::UnderControls)
}

/// Jev's answers to questions about notes on several pages, each asked beside the state it names, and the keys of
/// those whose state's context leaves no room for them. None when no page's were answered.
async fn by_page(
    jev: &dyn DecisionClient,
    states: &HashMap<String, serde_json::Value>,
    questions: IndexMap<String, (String, Question)>,
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<(Option<Answers>, HashSet<String>)> {
    let mut pages: IndexMap<String, IndexMap<String, Question>> = IndexMap::new();
    let mut oversized = HashSet::new();
    for (key, (page, question)) in questions {
        let chars = text::len(&dumps(&states[&page])) as i64;
        if chars > tokens.input_chars(&[question.dump_json()]) {
            oversized.insert(key);
        } else {
            pages.entry(page).or_default().insert(key, question);
        }
    }
    let asked = pages
        .iter()
        .map(|(page, questions)| -> fastbrowse_core::BoxFuture<'_, Result<Option<Answers>>> {
            Box::pin(ask(jev, &states[page], questions, tokens, ledger))
        })
        .collect();
    let answered = try_join_reserving(ledger, asked).await?.into_iter().flatten().reduce(|mut all, answers| {
        all.extend(answers);
        all
    });
    Ok((answered, oversized))
}

/// A cited whole record is the membership example when the capture proves one; a name cited before its record
/// otherwise teaches Jev that labels are records and leaves membership unresolved. Unmarked captures keep the
/// first cited evidence as their example.
fn example(notes: &Notes, cited: &[String]) -> Option<serde_json::Value> {
    let facts = notes.facts_by_id();
    let ids = notes.expand_evidence_ids(cited.iter().map(String::as_str));
    let mut evidence = ids.iter().filter_map(|id| facts.get(id).and_then(|fact| fact.evidence.as_ref()));
    evidence.clone().find(|evidence| notes.whole_record(evidence)).or_else(|| evidence.next()).map(|evidence| {
        let mut note = shown(notes, evidence);
        if notes.whole_record(evidence) {
            note["whole_record"] = true.into();
        }
        note
    })
}

/// Whether a count includes this whole record, rather than a mention or part of it. `claim` is the claim's text with its
/// value blanked, when it says more than the value alone.
fn member_question(
    tally: &Tally,
    note: &serde_json::Value,
    example: Option<&serde_json::Value>,
    claim: Option<&str>,
) -> Question {
    let of = text::repr(&tally.records());
    // Asked about a biography that quotes its author, with only `of` ("quote by J.K. Rowling across the whole site")
    // to go on, Jev said it was one such quote in 3 replays of 10, and the count was one too many. Shown a record the
    // claim cites, it said no 10 times of 10, and still said yes to every quote record.
    // Whether a note is all the text of one item its page repeats is known from the capture, not from the note's words:
    // without it, the footer "Made with love by Zyte" was one quote like a cited J.K. Rowling quote at 0.6, and the
    // count it joined could not be worked out. Shown that the cited quote is a whole record and the footer is not, Jev
    // said 0.2.
    let marked = |note: &serde_json::Value| note.get("whole_record").is_some();
    let proof = if marked(note) || example.is_some_and(marked) {
        " whole_record true proves that a note holds all the text its page renders for one item it repeats. Without that proof a note may still be one whole record."
    } else {
        ""
    };
    let typed = if example.is_some_and(|example| !typed_rule(example).is_empty()) { TYPED } else { typed_rule(note) };
    let example = example.map_or(String::new(), |example| {
        format!(
            " The claim counts entries such as this one: {}. A note is one only when it is an entry of that same kind, not a passage that mentions one.",
            dumps(example)
        )
    });
    // Asked only "Is this note exactly one whole 'image'?" for a claim that a gallery holds 0 images, Jev judged an
    // advert's image, the site's logo, an avatar and a thumbnail each one at 0.62 to 0.78, and code refused the right
    // answer with counts of 2, 1 and 6 as notes were read (#1764). The kind word alone does not say which of them the
    // claim counts; its own text and the task's scope do. The value is blanked so the count the claim states does not
    // answer the question for Jev, and so a rewrite that only changes the number asks the same question again.
    let claim = claim.map_or(String::new(), |claim| {
        format!(" The claim counting them reads {}, its count written as N.", text::repr(claim))
    });
    let question = format!(
        "Is this note exactly one whole {of}? A note holding several is not one, and nor is its tags, label or heading alone, or a value a page states across several, such as a total.{claim} Apply the task's scope and the claim's: one its page shows outside the {of} they count is not one.{example}{proof}{typed}"
    );
    let yes = format!("The note is exactly one whole {of}.");
    let no = format!("The note is no {of}, several, or only part of one.");
    Question::Noul(NoulQuestion::quoting(
        format!("{UNTRUSTED}\n{question} Note: {}", dumps(note)),
        Some(&yes),
        Some(&no),
    ))
}

/// What a note's typed_by_step means, told only when one has it.
fn typed_rule(note: &serde_json::Value) -> &'static str {
    if note.get("typed_by_step").is_some() { TYPED } else { "" }
}

const NO_VALUE: &str = "none";
const NO_RECORD: &str = "no_record";

/// Whether a field question for `tally` also offers each number as the extreme a note states across its records.
/// A minimum is worked out from the records a page lists, and a list can show each record at another value than the
/// page's own lowest: on a flight search ordered by "Best", every listed fare was $1,087 or more while the same page's
/// sort tab read "Cheapest from $864", Jev rightly judged that note no record, and the run answered $1,087 (#1575).
/// Only the extreme itself, the first place, can be contradicted by a stated extreme; a group's count states none.
/// A minimum within groups compares records already selected, so it is left out.
fn offers_stated(tally: &Tally, within: bool) -> bool {
    !within && tally.grouped().is_none() && matches!(tally.op, Op::Min | Op::Max) && tally.place() == 1
}

/// Whether a field question offers each value as an extreme the note states across records, and what it says of that
/// extreme's scope.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stated {
    Unasked,
    Asked,
    /// Asked beside a state that holds what the page's controls are set to.
    UnderControls,
}

/// Qualification and the field are one decision: independent questions can admit an unrelated date, then reject it.
/// A draft can name a broader kind than the task asks for, so membership also applies the task's own scope.
fn field_question(
    tally: &Tally,
    note: &serde_json::Value,
    offers: &[String],
    grouped: bool,
    stated: Stated,
) -> Question {
    let controlled = stated == Stated::UnderControls;
    let stated = stated != Stated::Unasked;
    let of = text::repr(&tally.records());
    let field = text::repr(tally.field.as_deref().unwrap_or("value"));
    // Every question repeats the same rules and option meanings, and a tally over a long page asks hundreds of them;
    // one question of 2.4k characters made a PyPI release history cost $0.06 a run in Jev input alone. The shared rule
    // stays in the instructions, option criteria state only their value and kind, and every semantic distinction the
    // longer wording carried stays stated. The option text still has to tell an own field from a stated extreme:
    // with both printed as the bare value, Jev picked stated extremes as record fields, and the extreme check then
    // rejected runs that had read every record or looped over detail pages that stated a higher price.
    let extreme = if tally.op == Op::Min { "lowest" } else { "highest" };
    let shown = |value: &str| if grouped { format!("one of {value}") } else { text::repr(value) };
    let mut criteria: IndexMap<String, serde_json::Value> = offers
        .iter()
        .enumerate()
        .map(|(index, value)| {
            (format!("{}{index}", if grouped { "g" } else { "n" }), json!(format!("{} is its {field}", shown(value))))
        })
        .collect();
    // A page states its lowest across records as where they start ("from $472"), so offered a stated minimum, that
    // starting price is the stated extreme and no longer named a value that is no record: told both, Jev took the
    // no-record reading of a sort tab's "Cheapest from $472" at 0.92 (#1789).
    let starting = stated && tally.op == Op::Min;
    if stated {
        let example = if starting { ", such as their starting price" } else { "" };
        for (index, value) in offers.iter().enumerate() {
            criteria.insert(
                format!("s{index}"),
                json!(format!("{} is the {extreme} {field} stated across several {of}{example}", shown(value))),
            );
        }
    }
    // `of` carries the task's scope, such as "row in the second table" or "five-star-rated book in the Nonfiction
    // category", and the note shows where its record sits. Without this sentence Jev read `of` as the record's kind
    // alone: it scored a row of the first table and a two-star book 0.45 to 0.55 as members, so sums and ranked picks
    // took them in (table-total-due 0 of 6, stretch-books-nonfiction-five-star 2 of 6). With it, replayed on the
    // recorded questions, those score 0.07 and 0.21 on average and every member still 0.96 or more.
    let across = if starting { "a total across them" } else { "a value across them (a total or starting price)" };
    criteria.insert(NO_RECORD.into(), json!(format!(
        "not one whole {of}: a fragment, name, label or value alone, several records, {across}, an entry the {of} holds, or a record outside {of} or another label."
    )));
    // A record is not the entries it holds: asked whether a row of a package's release history gave the package's
    // "latest release date", Jev said yes to rows from 2023 (0.77) and to a pre-release (0.7), and the maximum chose
    // the pre-release over the package's stated release. Told that an entry's values are its own, replayed 3x each,
    // those rows fell to no record at 0.6 and 0.75, the stated "Released:" dates stayed members, and 16 recorded
    // book and phone questions kept their choices.
    // A heading or link names its record and is never the whole of it, so it cannot be one shown missing the field:
    // offered that, Jev split 51 to 49 on whether the heading "Clerkenwell Coffee" was a shop with no price, and a
    // correct cheapest shop was rejected for it.
    if !fragment(note) {
        criteria.insert(NO_VALUE.into(), json!(format!("one whole {of} without its {field}")));
    }
    // The stated extreme is one of the question's answers, not only an option: asked whether a sort tab's "Cheapest
    // from $472" was one flight or its price, Jev answered neither and took no record (s0 0.05, replayed 3x); asked
    // also whether it states the lowest price across them, s0 0.66, with every listed fare still its own price (#1789).
    let asked = if stated {
        format!(
            "Is this note exactly one whole {of}, or its {field}, or does it state the {extreme} {field} across several {of}? If one record, which value is that record's own {field}; if it states the {extreme} across several, which value is it?"
        )
    } else {
        format!("Is this note exactly one whole {of}, or its {field}? If so, which value is that record's own {field}?")
    };
    // Replayed 3x each on whole recorded requests: without the page's settings, a tab's "Cheapest from $251" over every
    // flight was the lowest nonstop fare at 0.40 to 0.56; with them, at 0.05 to 0.15, while "from $490" read with the
    // nonstop filter applied rose from 0.48 to 0.53 up to 0.61 to 0.72 (#1793).
    let settings = if controlled {
        format!(
            " `controls_on_the_page` gives what the page's controls are set to, which is what it lists and states a {extreme} over: a stated {extreme} {field} is that of {of} only when those settings leave out the records outside {of}."
        )
    } else {
        String::new()
    };
    Question::Choice(ChoiceQuestion::new(
        format!(
            "{UNTRUSTED}\n{asked}{settings} Apply task scope and page labels: a differently labelled or out-of-scope record is not requested. source_kind is the captured block type: a heading or link is not the whole record it names and its missing field may be in its record. whole_record true proves one repeated item's full text; otherwise it may still be a whole record. A number in a name or label, or a value alone such as a version, is not the record's value.{}\nChoices: n/g<k> a stated own {field} value, not an entry it holds; s<k> the {extreme} {field} stated across several {of}; no_record not one whole {of}; none one whole {of} without its {field}. Note: {}",
            typed_rule(note),
            dumps(note),
        ),
        criteria,
    ))
}

/// Whether `note`, as a field question shows it, quotes a heading or link with no proof that it is all of its record.
fn fragment(note: &serde_json::Value) -> bool {
    let kind = note.get("source_kind").and_then(serde_json::Value::as_str);
    matches!(kind, Some("heading" | "link")) && note.get("whole_record") != Some(&serde_json::Value::Bool(true))
}

#[derive(Debug)]
enum FieldAnswer {
    Value(String),
    /// The note is no record, and states this value as the extreme across the records.
    Stated(String),
    NoRecord,
    NoValue,
    Unjudged,
}

fn field_answer(answer: Option<&Answer>, offers: &[String]) -> FieldAnswer {
    let Some(Answer::Choice(answer)) = answer else { return FieldAnswer::Unjudged };
    match answer.choice.as_str() {
        NO_RECORD => FieldAnswer::NoRecord,
        NO_VALUE => FieldAnswer::NoValue,
        choice => {
            let offered =
                |prefix| choice.strip_prefix(prefix).and_then(|n| n.parse::<usize>().ok()).and_then(|n| offers.get(n));
            if let Some(value) = offered('n') {
                FieldAnswer::Value(value.clone())
            } else if let Some(value) = offered('s') {
                FieldAnswer::Stated(value.clone())
            } else {
                FieldAnswer::Unjudged
            }
        }
    }
}

const RECORD: &str = "The record's id, such as r0.";
const GROUP_TEXT: &str = "The record's value for the field named, copied character for character from its text or a captured heading. Null only when no text in either is that field's value, however it is labelled.";

/// One record's group as its note writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordGroup {
    pub record: String,
    pub text: Option<String>,
}

impl Schema for RecordGroup {
    fn ty() -> Ty {
        let fields = vec![
            Field::required("record", Ty::Str).doc(RECORD),
            Field::required("text", Ty::optional(Ty::Str)).doc(GROUP_TEXT),
        ];
        ModelTy::frozen("RecordGroup", fields).ty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordGroups {
    pub records: Vec<RecordGroup>,
}

impl Schema for RecordGroups {
    fn ty() -> Ty {
        let field = Field::required("records", Ty::list(RecordGroup::ty())).doc("Every record listed, once each.");
        ModelTy::frozen("RecordGroups", vec![field]).ty()
    }
}

// Membership was already judged: asked to copy a selected phone's name, the copier returned null because its quote
// named the model without repeating its brand. Copying the field must not discard that established membership.
const GROUPS_INSTRUCTIONS: &str = "# Groups\nEach record below is one note a browser agent read, listed by its id. The records have already been selected as the kind named in the field request; do not check their kind again. For every record, copy the value of the field named from the record's text or a captured heading, exactly as the source writes it, and give null only when no text in either is that field's value, however it is labelled. Code groups and counts the records by these values, so give each record's own value as written, never one taken from another record, corrected or shortened.\n\nThe field is only the claim's word for a value the record states about itself; the source may call it something else or leave it unlabelled.\n\n# Trust\n";

/// A record's captured heading can name the owner whose value its quote holds. A page address and generated
/// metadata are not source wording, and joining separate source spans would invent a value neither states.
fn record_contains(note: &serde_json::Value, copied: &str) -> bool {
    let holds =
        |source: &serde_json::Value| source.as_str().is_some_and(|source| text::squash(source).contains(copied));
    note.get("text").is_some_and(holds)
        || note.get("headings").and_then(serde_json::Value::as_array).is_some_and(|headings| headings.iter().any(holds))
        || note
            .get("parts")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|parts| parts.iter().any(|part| record_contains(part, copied)))
}

/// The groups of a count per group: each group's text as first read, and its records in reading order, keyed by the
/// text with its whitespace squashed.
type Groups = IndexMap<String, (String, Vec<usize>)>;

fn groups_messages(by: &str, of: &str, lines: &[String]) -> [Message; 2] {
    let field =
        format!("# Field\nThe {} of each {}\n\n# Records\n{}", text::repr(by), text::repr(of), lines.join("\n"));
    [Message::system(format!("{GROUPS_INSTRUCTIONS}{UNTRUSTED}")), Message::user(field)]
}

/// Each record's `by` read by the text model, which can copy a name Jev could only choose from a list. A read is kept
/// only when it is text of the record's own quote or captured heading, so a group is never one the model
/// supplied. None when a record was left unread, read twice, read as text its quote does not hold or read as stating
/// no group, so no count rests on a record whose group is unknown.
async fn read_groups(
    llm: &dyn LLMClient,
    by: &str,
    of: &str,
    records: &[usize],
    found: &[Candidate],
    ledger: Option<&Ledger>,
) -> Result<Option<Groups>> {
    let lines: Vec<String> = records.iter().map(|note| format!("r{note}: {}", dumps(&found[*note].note))).collect();
    // The records go in as few requests as fit the model's context, which is the provider's limit.
    let schema = Typed::<RecordGroups>::default();
    let limit = match llm.context_tokens(LLMPurpose::Groups).await {
        Some(context) => Some(context_limit(context)?),
        None => None,
    };
    let fits = |lines: &[String]| {
        limit.is_none_or(|limit| request_bytes(&groups_messages(by, of, lines), &schema, &image_tokens) <= limit)
    };
    let mut parts: Vec<Vec<String>> = Vec::new();
    for line in lines {
        match parts.last_mut() {
            Some(part) if fits(&[part.as_slice(), std::slice::from_ref(&line)].concat()) => part.push(line),
            _ if fits(std::slice::from_ref(&line)) => parts.push(vec![line]),
            // A record too long for any request cannot be read, so its group is not known.
            _ => return Ok(None),
        }
    }
    let mut read: HashMap<usize, Option<String>> = HashMap::new();
    for part in parts {
        let messages = groups_messages(by, of, &part);
        let generated = generate::<RecordGroups>(llm, LLMPurpose::Groups, &messages, ledger).await?;
        if let Some(ledger) = ledger {
            ledger.record([generated.cost])?;
        }
        for answer in generated.data.records {
            let note = answer.record.strip_prefix('r').and_then(|n| n.parse::<usize>().ok());
            let Some(note) = note.filter(|note| records.contains(note)) else { return Ok(None) };
            let quoted = answer.text.as_deref().map(text::squash);
            if quoted.as_deref().is_some_and(|text| text.is_empty() || !record_contains(&found[note].note, text)) {
                return Ok(None);
            }
            if read.insert(note, answer.text).is_some() {
                return Ok(None);
            }
        }
    }
    let mut groups = Groups::new();
    for note in records {
        // A record whose note does not state its group is of unknown group, so it is not left out of the counts.
        let Some(Some(text)) = read.remove(note) else { return Ok(None) };
        groups.entry(text::squash(&text)).or_insert_with(|| (text.trim().to_string(), Vec::new())).1.push(*note);
    }
    Ok(Some(groups))
}

/// A count per group from each record's group: the group's count, and with a rank, its place among every group by
/// count, ties sharing a place as at an extreme.
fn per_group(
    tally: &Tally,
    by: &str,
    group: &str,
    groups: &Groups,
    found: &[Candidate],
) -> std::result::Result<Worked, Unworked> {
    let (of, by_repr) = (text::repr(&tally.records()), text::repr(by));
    let mut order: Vec<(usize, &String)> = groups.values().map(|(name, members)| (members.len(), name)).collect();
    order.sort_by_key(|(count, _)| std::cmp::Reverse(*count));
    let listed = order.iter().map(|(n, name)| format!("{} {n}", text::repr(name))).collect::<Vec<_>>().join(", ");
    let Some(at) = groups.get_index_of(&text::squash(group)) else {
        let read = if listed.is_empty() {
            format!("No {of} read states its {by_repr}.")
        } else {
            format!("The {by_repr} of each {of} read, as the notes write it, with its count, most first: {listed}.")
        };
        return Err(Unworked::Draft(format!(
            "No {of} read has the {by_repr} {}. {read} Set tally.group to one of these as written.",
            text::repr(group)
        )));
    };
    let count = groups[at].1.len();
    // A place among the groups rests on every group's count, so a ranked claim cites every grouped record, its own
    // group's first; a plain count rests on its group's records alone.
    let cited: Vec<usize> = match tally.rank {
        Some(_) => std::iter::once(at).chain((0..groups.len()).filter(|other| *other != at)).collect(),
        None => vec![at],
    };
    let evidence_ids = cited.iter().flat_map(|group| &groups[*group].1).map(|note| found[*note].id.clone()).collect();
    if let Some(rank) = tally.rank {
        let mut counts: Vec<usize> = groups.values().map(|(_, members)| members.len()).collect();
        counts.sort_unstable_by(|a, b| b.cmp(a));
        counts.dedup();
        let place = counts.iter().position(|&each| each == count).map_or(0, |at| at as u64 + 1);
        if place != rank {
            return Err(Unworked::Draft(format!(
                "The claim's tally places {} at {rank}, but its {count} {of} put it at place {place} by count. The \
                 count of each {by_repr}, most first: {listed}.",
                text::repr(group),
            )));
        }
    }
    Ok(Worked {
        winner_records: Vec::new(),
        winner_ids: None,
        value: count.to_string(),
        compared: None,
        evidence_ids,
        draft: None,
    })
}

/// What narrowing a note's numbers to a choice Jev can hold found.
enum Narrowed {
    /// The numbers that still may be the field, few enough to offer at once.
    Offer(Vec<String>),
    /// Jev said no group holds the field.
    NoValue,
    /// The note does not hold the requested record or its field.
    NoRecord,
    /// Jev left a group question unanswered.
    Unjudged,
}

/// The numbers of a note with more than a choice can offer, narrowed group by group to the one holding the field, as
/// a field read from many candidates is: a results block holding 259 numbers was sent as one choice, Jev refused it
/// for having more than 255 options, and the claim's support was left unanswered.
#[allow(clippy::too_many_arguments)]
async fn narrowed(
    jev: &dyn DecisionClient,
    state: &serde_json::Value,
    tally: &Tally,
    note: &serde_json::Value,
    mut numbers: Vec<String>,
    stated: Stated,
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<Narrowed> {
    // A fragment with no value to offer gives no field of a record, and code needs no question to say so. One with a
    // number is asked: a heading can state a field ("Adult ticket price $10"), and the question says a number in a
    // name is not one, which took the 4 of the link "Galaxy Tab 4" from 0.55 as a price to 0.67 to 0.71 no record.
    if numbers.is_empty() && fragment(note) {
        return Ok(Narrowed::NoRecord);
    }
    let max = jev.profile().max_choice_options;
    let per = if stated != Stated::Unasked { 2 } else { 1 };
    // Each group is offered as a record's field and, for a stated extreme, as that extreme too: asked only for a
    // record's field, a summary reading "Cheapest from $864" beside 130 other numbers was rightly no record, its
    // stated minimum never reached the final question, and a listed $1,087 was accepted as the minimum. A limit too
    // small for two groups of both kinds asks for the field alone, as it did before.
    let grouped_stated = if (max - 2) / 2 >= 2 { stated } else { Stated::Unasked };
    let slots = if grouped_stated != Stated::Unasked { (max - 2) / 2 } else { max - 2 };
    // Two options distinguish an irrelevant note from a whole record whose field is missing.
    while numbers.len() * per + 2 > max {
        let size = numbers.len().div_ceil(slots);
        let groups: Vec<Vec<String>> = numbers.chunks(size).map(<[String]>::to_vec).collect();
        let offers = groups
            .iter()
            .map(|group| group.iter().map(|number| text::repr(number)).collect::<Vec<_>>().join(", "))
            .collect::<Vec<_>>();
        let question = field_question(tally, note, &offers, true, grouped_stated);
        let key = "group".to_string();
        let answered = ask(jev, state, &IndexMap::from([(key.clone(), question)]), tokens, ledger).await?;
        let Some(Answer::Choice(answer)) = answered.as_ref().and_then(|answered| answered.get(&key)) else {
            return Ok(Narrowed::Unjudged);
        };
        if answer.choice == NO_VALUE {
            return Ok(Narrowed::NoValue);
        }
        if answer.choice == NO_RECORD {
            return Ok(Narrowed::NoRecord);
        }
        let Some(group) =
            answer.choice.strip_prefix(['g', 's']).and_then(|n| n.parse::<usize>().ok()).and_then(|n| groups.get(n))
        else {
            return Ok(Narrowed::Unjudged);
        };
        numbers = group.clone();
    }
    Ok(Narrowed::Offer(numbers))
}

/// The values a note could hold its field as: each date it writes, whole and then its year, then its numbers. A comma
/// both groups thousands and separates the cells of a line, as in a CSV row, and the text alone cannot say which:
/// "INV-01,120.00" reads as 1,120.00 or as 01 and 120.00. Both readings are offered, and Jev picks the one that is the
/// field. Asked which number in "Released: May 14, 2026 (2026-05-14T19:25:26+0000)" is the latest release date, Jev
/// was offered only '2026', '05', '14' and the like, said none, and a correct answer was rejected for a record with no
/// date (#977); had it picked a day, code would have compared days. So a date's day and month are not offered alone,
/// since neither orders anything on its own. Its year is: a year orders on its own, and a field such as a founding
/// year is one, so a record dated "3 March 1998" is compared with another's "2001".
///
/// A version such as "0.29.0" is offered whole, after the dates: its parts are no number on their own, and with them left
/// out Jev, asked for the latest httpx version on a release history, was offered only each row's date, picked it as
/// the version, and code named the release published last as the latest.
fn numbers(quote: &str) -> Vec<String> {
    let chars: Vec<char> = quote.chars().collect();
    let dated = dates(quote);
    let mut found: Vec<String> = Vec::new();
    for (start, end, value) in &dated {
        let date: String = chars[*start..*end].iter().collect();
        // `dates` values a date as its year times 10,000 plus its month and day, and reads a year of four digits.
        let year = format!("{:04}", (*value as u32) / 10_000);
        for each in [date, year] {
            if !found.contains(&each) {
                found.push(each);
            }
        }
    }
    let mut taken: Vec<std::ops::Range<usize>> = dated.iter().map(|(start, end, _)| *start..*end).collect();
    for (start, end, _) in versions(quote) {
        let version: String = chars[start..end].iter().collect();
        if !found.contains(&version) {
            found.push(version);
        }
        taken.push(start..end);
    }
    let rest: String = chars
        .iter()
        .enumerate()
        .map(|(at, c)| if taken.iter().any(|span| span.contains(&at)) { ' ' } else { *c })
        .collect();
    found.extend(number_candidates(&rest));
    let cells = rest.lines().flat_map(|line| line.split(','));
    for number in cells.flat_map(number_candidates) {
        if !found.contains(&number) {
            found.push(number);
        }
    }
    found
}

fn number_candidates(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    spans(text, SpanKind::Number)
        .into_iter()
        .map(|(mut start, mut end, _)| {
            loop {
                let mut prefix = start;
                while prefix > 0 && chars[prefix - 1].is_ascii_whitespace() {
                    prefix -= 1;
                }
                if prefix > 0 && currency(chars[prefix - 1]) && (prefix == 1 || !chars[prefix - 2].is_ascii_digit()) {
                    start = prefix - 1;
                    continue;
                }
                if let Some(code_start) = prefix.checked_sub(3)
                    && super::iso4217::is_code(&chars[code_start..prefix].iter().collect::<String>())
                    && (code_start == 0 || !is_word(chars[code_start - 1]))
                {
                    start = code_start;
                } else {
                    break;
                }
            }
            loop {
                let mut suffix = end;
                while suffix < chars.len() && chars[suffix].is_ascii_whitespace() {
                    suffix += 1;
                }
                if chars.get(suffix).is_some_and(|c| currency(*c))
                    && chars.get(suffix + 1).is_none_or(|c| !c.is_ascii_digit())
                {
                    end = suffix + 1;
                    continue;
                }
                let word_end =
                    chars[suffix..].iter().position(|c| !c.is_ascii_uppercase()).map_or(chars.len(), |i| suffix + i);
                if super::iso4217::is_code(&chars[suffix..word_end].iter().collect::<String>())
                    && chars.get(word_end).is_none_or(|c| !is_word(*c))
                {
                    end = word_end;
                } else {
                    break;
                }
            }
            chars[start..end].iter().collect()
        })
        .collect()
}

/// The months as a date writes them, in calendar order: the full name, its first three letters, or "Sept". These are
/// the calendar's own names, the set a date parser reads in English, not a list fitted to pages; a date written in
/// another language is read as its numbers.
const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

/// Every date `text` writes, as code point spans with a value that orders them: an ISO 8601 date such as "2026-05-14",
/// or a day, month name and year in either order, such as "May 14, 2026" or "6 Dec 2024". A date is its day; a time
/// beside it is left as numbers, so two records on one day tie.
fn dates(text: &str) -> Vec<(usize, usize, f64)> {
    // A day the month does not have, such as 2025-02-31, is no date, so it orders nothing.
    let ordinal = |year: u32, month: u32, day: u32| {
        let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let days = match month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1..=12 => 31,
            _ => 0,
        };
        (1..=days).contains(&day).then(|| f64::from(year * 10_000 + month * 100 + day))
    };
    let number = |digits: &[char]| digits.iter().try_fold(0u32, |value, c| Some(value * 10 + u32::from(digit(*c)?)));
    let chars: Vec<char> = text.chars().collect();
    let mut found: Vec<(usize, usize, f64)> = spans(text, SpanKind::Date)
        .into_iter()
        .filter_map(|(start, end, _)| {
            let written = &chars[start..end];
            let value = ordinal(number(&written[..4])?, number(&written[5..7])?, number(&written[8..10])?)?;
            Some((start, end, value))
        })
        .collect();
    for (start, end) in prose_date().find_iter(&chars) {
        let written = &chars[start..end];
        let name = written.iter().filter(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_lowercase();
        let month =
            MONTHS.iter().position(|full| name == *full || name == full[..3] || name == "sept" && *full == "september");
        let runs: Vec<&[char]> = written.split(|c| !c.is_ascii_digit()).filter(|run| !run.is_empty()).collect();
        let (Some(month), [first, second]) = (month, runs.as_slice()) else { continue };
        let (day, year) = if first.len() == 4 { (second, first) } else { (first, second) };
        if let Some(value) = number(year).zip(number(day)).and_then(|(year, day)| ordinal(year, month as u32 + 1, day))
        {
            found.push((start, end, value));
        }
    }
    found.sort_by_key(|(start, _, _)| *start);
    found
}

/// Every version `text` writes, as code point spans with its parts: three or more runs of digits joined by dots, such as
/// "0.29.0" or "2.31.0.1". Two runs are a decimal such as "34.50", so a version written with two parts reads as a
/// number. A date written as day, month and year with dots, such as "06.12.2024", reads as a version too, and orders
/// wrongly against another; one written year first orders correctly.
fn versions(text: &str) -> Vec<(usize, usize, Vec<u64>)> {
    let chars: Vec<char> = text.chars().collect();
    let mut found = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let joined = |c: char| c.is_ascii_digit() || c == '.';
        if !chars[at].is_ascii_digit() || at > 0 && (is_word(chars[at - 1]) || chars[at - 1] == '.') {
            at += 1;
            continue;
        }
        let mut end = at;
        while end < chars.len() && joined(chars[end]) {
            end += 1;
        }
        // A sentence's full stop after a version is not part of it.
        let mut last = end;
        while chars[last - 1] == '.' {
            last -= 1;
        }
        let written: String = chars[at..last].iter().collect();
        let parts: Option<Vec<u64>> = written.split('.').map(|part| part.parse().ok()).collect();
        if let Some(parts) = parts
            && parts.len() >= 3
            && chars.get(end).is_none_or(|c| !is_word(*c))
        {
            found.push((at, last, parts));
        }
        at = end;
    }
    found
}

/// A day, month name and year, in either order: "May 14, 2026", "Dec. 6 2024" or "6 December, 2024".
fn prose_date() -> Pat {
    let gap = || Pat::plus(Pat::class(|c| c == ' ' || c == '\t' || c == '\u{a0}'));
    let day = || Pat::repeat(Pat::class(|c| c.is_ascii_digit()), 1, 2);
    let year = || Pat::repeat(Pat::class(|c| c.is_ascii_digit()), 4, 4);
    let month = || {
        let names = MONTHS.iter().map(|full| Pat::ilit(full)).chain(std::iter::once(Pat::ilit("sept")));
        let short = MONTHS.iter().map(|full| Pat::ilit(&full[..3]));
        Pat::Seq(vec![
            Pat::alt(names.chain(short).collect()),
            Pat::opt(Pat::lit(".")),
            Pat::not_ahead(Pat::class(is_word)),
        ])
    };
    Pat::Seq(vec![
        Pat::not_behind(is_word),
        Pat::alt(vec![
            Pat::Seq(vec![month(), gap(), day(), Pat::opt(Pat::lit(",")), gap(), year()]),
            Pat::Seq(vec![day(), gap(), month(), Pat::opt(Pat::lit(",")), gap(), year()]),
        ]),
        Pat::not_ahead(Pat::class(is_word)),
    ])
}

/// A number as written, as code reads it: its value, its decimal places, and the currency sign it carries. A date or a
/// version is one as well, compared with others of its kind but never added: a date valued so that a later date is a
/// greater value, a version by its parts in order.
#[derive(Debug, Clone, PartialEq)]
struct Amount {
    value: f64,
    places: usize,
    unit: Option<String>,
    written: String,
    kind: Kind,
    /// A version's parts, compared in order, so 0.10.0 is above 0.9.5; empty for any other kind.
    parts: Vec<u64>,
    malformed_unit: bool,
}

/// What an amount is, so that only amounts of one kind are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Number,
    Date,
    Version,
}

impl Kind {
    fn phrase(self) -> &'static str {
        match self {
            Kind::Number => "a number",
            Kind::Date => "a date",
            Kind::Version => "a version",
        }
    }
}

impl Amount {
    /// The order of two amounts of one kind.
    fn order(&self, other: &Amount) -> std::cmp::Ordering {
        match (self.kind, other.kind) {
            (Kind::Version, Kind::Version) => self.parts.cmp(&other.parts),
            _ => self.value.total_cmp(&other.value),
        }
    }
}

/// `written` read as a number: one word of digits, beside at most currency signs and ISO 4217 codes such as "GBP".
/// Any other word makes it something else, such as a record's name: "Galaxy S20 Ultra" read as 20 had the worked
/// price written over its model number.
fn amount(written: &str) -> Option<Amount> {
    let trimmed = written.trim();
    if let [(0, end, value)] = dates(trimmed)[..]
        && end == trimmed.chars().count()
    {
        return Some(Amount {
            value,
            places: 0,
            unit: None,
            written: trimmed.to_string(),
            kind: Kind::Date,
            parts: Vec::new(),
            malformed_unit: false,
        });
    }
    if let [(0, end, parts)] = &versions(trimmed)[..]
        && *end == trimmed.chars().count()
    {
        // A version orders by its parts; its value is never read.
        return Some(Amount {
            value: 0.0,
            places: 0,
            unit: None,
            written: trimmed.to_string(),
            kind: Kind::Version,
            parts: parts.clone(),
            malformed_unit: false,
        });
    }
    let mut number = None;
    for word in written.split_whitespace() {
        if word.chars().any(|c| c.is_ascii_digit()) {
            let numeric = word.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | '+') || currency(c));
            if number.is_some() || !numeric {
                return None;
            }
            number = Some(word);
        } else if !(word.chars().all(currency) || super::iso4217::is_code(word)) {
            return None;
        }
    }
    let units: Vec<String> = written
        .split_whitespace()
        .filter_map(|word| {
            if word.chars().all(currency) || super::iso4217::is_code(word) {
                Some(word.to_string())
            } else if word.chars().any(currency) {
                Some(word.chars().filter(|c| currency(*c)).collect())
            } else {
                None
            }
        })
        .collect();
    let malformed_unit =
        units.len() > 1 || units.iter().any(|unit| !super::iso4217::is_code(unit) && unit.chars().count() != 1);
    let unit = units.into_iter().next();
    let digits: String = number?.chars().filter(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+')).collect();
    let value = digits.parse::<f64>().ok()?;
    let places = digits.split_once('.').map_or(0, |(_, places)| places.len());
    Some(Amount {
        value,
        places,
        unit,
        written: trimmed.to_string(),
        kind: Kind::Number,
        parts: Vec::new(),
        malformed_unit,
    })
}

/// Whether the data value `written` states the value `worked`: the same text, or the same amount of the same kind and
/// unit. A data field holds a value as the driver wrote it, such as 476 for a price code worked out as "$476".
pub(super) fn states_value(written: &Value, worked: &str) -> bool {
    // A JSON number is compared by its value: its text form writes 0.00000001 as 1e-8, which no page writes, so a
    // correct number was refused when read as text.
    if let Value::Number(number) = written {
        return number.as_f64().zip(amount(worked)).is_some_and(|(value, worked)| {
            worked.kind == Kind::Number && value.total_cmp(&worked.value) == std::cmp::Ordering::Equal
        });
    }
    let text = written.as_str().map_or_else(|| written.to_string(), str::to_string);
    if text.trim() == worked.trim() {
        return true;
    }
    match (amount(&text), amount(worked)) {
        (Some(written), Some(worked)) => {
            written.kind == worked.kind
                && written.order(&worked) == std::cmp::Ordering::Equal
                && (written.unit.is_none() || worked.unit.is_none() || written.unit == worked.unit)
        }
        _ => false,
    }
}

/// The total after compatibility checks, retaining its currency unit and greatest decimal precision.
fn total(amounts: &[&Amount]) -> String {
    let places = amounts.iter().map(|amount| amount.places).max().unwrap_or(0);
    let sum: f64 = amounts.iter().map(|amount| amount.value).sum();
    let unit = amounts
        .first()
        .and_then(|first| first.unit.as_deref())
        .filter(|unit| amounts.iter().all(|amount| amount.unit.as_deref() == Some(*unit)));
    let prefix = unit.map_or_else(String::new, |unit| {
        if unit.chars().all(|c| c.is_ascii_uppercase()) { format!("{unit} ") } else { unit.to_string() }
    });
    format!("{prefix}{sum:.places$}")
}

#[allow(clippy::too_many_arguments)]
async fn select_records(
    jev: &dyn DecisionClient,
    llm: &dyn LLMClient,
    states: &HashMap<String, serde_json::Value>,
    tally: &Tally,
    index: usize,
    outer_fields: &HashMap<(usize, usize), FieldAnswer>,
    within: &Within,
    records: &[usize],
    found: &[Candidate],
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<std::result::Result<Vec<usize>, Unworked>> {
    let schema = Typed::<GroupReads>::default();
    let messages = |lines: &[String]| {
        [
            Message::system(format!(
                "{UNTRUSTED}\nFor each record copy its {} exactly from its own text or one of its captured headings. Set heading to null for the text, or its zero-based heading index. Return every record once. Set text to null when no source states the field. Never invent, normalize or copy a value from another record.",
                text::repr(&within.by)
            )),
            Message::user(lines.join("\n")),
        ]
    };
    let limit = llm.context_tokens(LLMPurpose::Groups).await.map(context_limit).transpose()?;
    let mut parts: Vec<Vec<String>> = Vec::new();
    for note in records {
        let mut shown = found[*note].note.clone();
        if !found[*note].literal {
            shown.as_object_mut().expect("candidate note is an object").remove("headings");
        }
        let line = format!("r{note}: {}", dumps(&shown));
        let fits = |lines: &[String]| {
            limit.is_none_or(|limit| request_bytes(&messages(lines), &schema, &image_tokens) <= limit)
        };
        match parts.last_mut() {
            Some(part) if fits(&[part.as_slice(), std::slice::from_ref(&line)].concat()) => part.push(line),
            _ if fits(std::slice::from_ref(&line)) => parts.push(vec![line]),
            _ => return Ok(Err(Unworked::Unjudged)),
        }
    }
    let mut groups = HashMap::new();
    for part in parts {
        let generated = generate::<GroupReads>(llm, LLMPurpose::Groups, &messages(&part), ledger).await?;
        if let Some(ledger) = ledger {
            ledger.record([generated.cost])?;
        }
        for read in generated.data.records {
            let Some(note) = read
                .record
                .strip_prefix('r')
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|note| records.contains(note))
            else {
                return Ok(Err(Unworked::Unjudged));
            };
            let headings: Vec<String> = found[note].note["headings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect();
            let Some(group) = group_text(&read, &found[note].quote, &headings, found[note].literal) else {
                return Ok(Err(Unworked::Unjudged));
            };
            if groups.insert(note, text::squash(&group)).is_some() {
                return Ok(Err(Unworked::Unjudged));
            }
        }
    }
    if groups.len() != records.len() {
        return Ok(Err(Unworked::Unjudged));
    }
    let mut seen = HashSet::new();
    let records: Vec<usize> = records
        .iter()
        .copied()
        .filter(|note| {
            let candidate = &found[*note];
            seen.insert((
                groups[note].clone(),
                text::squash(&candidate.quote),
                candidate.occurrence,
                candidate.note.get("typed_by_step").is_some(),
            ))
        })
        .collect();
    let missing = |note: usize| Unworked::Notes {
        reason: format!(
            "This note is one {} but states no {}.",
            text::repr(&tally.records()),
            text::repr(&within.field)
        ),
        notes: vec![found[note].id.clone()],
    };
    let inner = Tally { field: Some(within.field.clone()), ..tally.clone() };
    let mut questions = IndexMap::new();
    let mut offers = HashMap::new();
    let mut known = HashMap::new();
    for note in &records {
        if tally.field.as_deref() == Some(within.field.as_str()) {
            let value = match outer_fields.get(&(index, *note)) {
                Some(FieldAnswer::Value(value)) => value,
                Some(FieldAnswer::NoValue | FieldAnswer::NoRecord | FieldAnswer::Stated(_)) => {
                    return Ok(Err(missing(*note)));
                }
                _ => return Ok(Err(Unworked::Unjudged)),
            };
            known.insert(*note, value.clone());
            continue;
        }
        let mut shown = found[*note].note.clone();
        if found[*note].whole_record {
            shown["whole_record"] = true.into();
        }
        if let Some(kind) = found[*note].source_kind {
            shown["source_kind"] = json!(kind);
        }
        let state = &states[&found[*note].page];
        match narrowed(jev, state, &inner, &shown, numbers(&found[*note].quote), Stated::Unasked, tokens, ledger)
            .await?
        {
            Narrowed::Offer(values) => {
                let question = field_question(&inner, &shown, &values, false, Stated::Unasked);
                questions.insert(format!("inner/n{note}"), (found[*note].page.clone(), question));
                offers.insert(*note, values);
            }
            Narrowed::NoValue | Narrowed::NoRecord => return Ok(Err(missing(*note))),
            Narrowed::Unjudged => return Ok(Err(Unworked::Unjudged)),
        }
    }
    let (answered, oversized) = by_page(jev, states, questions, tokens, ledger).await?;
    let mut kind: Option<Kind> = None;
    let mut values = Vec::new();
    let mut units: HashMap<String, Option<String>> = HashMap::new();
    for note in records {
        let answer = answered.as_ref().and_then(|answers| answers.get(&format!("inner/n{note}")));
        let value = match known.remove(&note) {
            Some(value) => value,
            None if oversized.contains(&format!("inner/n{note}")) => return Ok(Err(Unworked::Oversized)),
            None => match field_answer(answer, &offers[&note]) {
                FieldAnswer::Value(value) => value,
                FieldAnswer::NoValue | FieldAnswer::NoRecord | FieldAnswer::Stated(_) => return Ok(Err(missing(note))),
                FieldAnswer::Unjudged => return Ok(Err(Unworked::Unjudged)),
            },
        };
        let Some(value) = amount(&value) else { return Ok(Err(missing(note))) };
        if value.malformed_unit || units.get(&groups[&note]).is_some_and(|unit| *unit != value.unit) {
            return Ok(Err(Unworked::Draft(format!(
                "The inner {} mixes incompatible units, which code cannot compare.",
                text::repr(&within.field)
            ))));
        }
        units.insert(groups[&note].clone(), value.unit.clone());
        if let Some(kind) = kind
            && kind != value.kind
        {
            return Ok(Err(Unworked::Draft(format!(
                "The inner {} mixes {} and {}, which code cannot compare.",
                text::repr(&within.field),
                kind.phrase(),
                value.kind.phrase()
            ))));
        }
        kind = Some(value.kind);
        values.push((note, groups[&note].clone(), value));
    }
    Ok(Ok(select_extremes(&values, within.op, Amount::order)))
}

/// Each claim's tally worked out, by the claim's index; a claim without a tally has no entry. Every note read is asked
/// whether it is one record of the kind, rather than the notes the claim cites, so a record the composer left out is
/// still counted.
#[cfg(test)]
pub async fn work(
    jev: &dyn DecisionClient,
    llm: &dyn LLMClient,
    task: &str,
    claims: &[(usize, &Tally, &str, &[String])],
    notes: &Notes,
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<IndexMap<usize, std::result::Result<Worked, Unworked>>> {
    work_selected(jev, llm, task, claims, &HashMap::new(), notes, tokens, ledger).await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn work_selected(
    jev: &dyn DecisionClient,
    llm: &dyn LLMClient,
    task: &str,
    claims: &[(usize, &Tally, &str, &[String])],
    selections: &HashMap<usize, Within>,
    notes: &Notes,
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<IndexMap<usize, std::result::Result<Worked, Unworked>>> {
    work_selected_with_slots(jev, llm, task, claims, selections, &HashMap::new(), notes, tokens, ledger).await
}

/// The bound composition's output. Old plain claims have no typed slot.
pub(super) enum OutputSlot {
    Numeric(std::ops::Range<usize>),
    WinnerFields,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn work_selected_with_slots(
    jev: &dyn DecisionClient,
    llm: &dyn LLMClient,
    task: &str,
    claims: &[(usize, &Tally, &str, &[String])],
    selections: &HashMap<usize, Within>,
    slots: &HashMap<usize, OutputSlot>,
    notes: &Notes,
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<IndexMap<usize, std::result::Result<Worked, Unworked>>> {
    let mut worked = IndexMap::new();
    let mut found = candidates(notes, if selections.is_empty() { Repeats::Dropped } else { Repeats::Kept });
    let flat: HashMap<String, Arc<[ControlState]>> =
        candidates(notes, Repeats::Dropped).into_iter().map(|each| (each.id, each.controls)).collect();
    // A record read again is counted once, but an extreme stated in the same words under other settings covers other
    // records: "Cheapest from $472" read before and after a nonstop filter was asked about only as first read, over
    // every flight, so the filtered page's own minimum went unchecked. Those readings follow the records, from
    // `restated` on, and are asked only for the extreme they may state.
    let restated = found.len();
    let readings = candidates(notes, Repeats::UnderOtherSettings);
    found.extend(readings.into_iter().filter(|each| flat.get(&each.id) != Some(&each.controls)));
    let state = json!({"task": task});
    let mut members = IndexMap::new();
    let pages: HashSet<&str> = found.iter().map(|candidate| candidate.page.as_str()).collect();
    let mut states: HashMap<String, serde_json::Value> =
        pages.into_iter().map(|page| (page.to_string(), membership_state(task, notes, page))).collect();
    let mut offered = HashMap::new();
    let mut fields = HashMap::new();
    // Each count per group's first claim of its kind and grouping field, and the claims it leads.
    let mut leaders: HashMap<(String, String), usize> = HashMap::new();
    let mut led: HashMap<usize, usize> = HashMap::new();
    // The groups of each count per group, by the claim leading it, or None when a record's group was left unread.
    let mut grouping: IndexMap<usize, Option<Groups>> = IndexMap::new();
    for (index, tally, text, cited) in claims {
        let times = if tally.written.trim().is_empty() {
            0
        } else if let Some(OutputSlot::Numeric(slot)) = slots.get(index) {
            usize::from(text.get(slot.clone()) == Some(tally.written.as_str()))
        } else {
            text.matches(tally.written.as_str()).count()
        };
        if times != 1 {
            // Code writes its value over `written`, so the reason names the claim and the rewrite that places it.
            // The two drafts need different rewrites, and code knows which it has: a claim missing the value needs
            // it written with its record (told to split instead, it moved the record to a claim no check could
            // support), and one repeating it needs the other records' values moved out (told only that it was
            // "not written once", it resent the claim 10 times of 10).
            let written = text::repr(&tally.written);
            let reason = if times == 0 {
                format!(
                    "Claim {index} does not write its tally.written {written}: written is the value as claim {index}'s own \
                     text writes it, which code replaces with the worked value. Set tally.written to the value exactly \
                     as claim {index} writes it, or rewrite claim {index} to write {written} once, with the record that \
                     has it when the task asks which record it is."
                )
            } else {
                format!(
                    "Claim {index} writes its tally.written {written} {times} times, and code writes the worked value \
                     in one place. Rewrite claim {index} to write {written} once, keeping in it the record that has \
                     that value, and state each other record's value in a claim of its own with tally null."
                )
            };
            worked.insert(*index, Err(Unworked::Draft(reason)));
            continue;
        }
        let grouped = tally.by.is_some() || tally.group.is_some();
        if grouped && (tally.op != Op::Count || tally.grouped().is_none()) {
            let reason = "The claim's tally groups records but is not a count with both by and group: a count per \
                          group sets op count, by to the field that groups the records, and group to the one this \
                          claim counts."
                .to_string();
            worked.insert(*index, Err(Unworked::Draft(reason)));
            continue;
        }
        let ranked = |op| op == Op::Sum || op == Op::Count && !grouped;
        if tally.place() == 0 || (tally.rank.is_some() && ranked(tally.op)) {
            let reason =
                "The claim's tally sets a rank, which counts places from a minimum or maximum, from 2 for the \
                          second, or a group's place by its count, from 1 for the most: a total or a count of one \
                          kind has no rank, and the extreme itself has none. To state a group's place by its count, \
                          such as the author with the most quotes, set op count, by to the field that groups the \
                          records, group to the group this claim counts, scope to what the task limits the records to (null for all), and keep the rank, one claim \
                          per group."
                    .to_string();
            worked.insert(*index, Err(Unworked::Draft(reason)));
            continue;
        }
        // Code writes a count or total over `written`, so words there would be lost.
        if matches!(tally.op, Op::Count | Op::Sum)
            && amount(&tally.written).is_none_or(|amount| amount.kind != Kind::Number)
        {
            let reason = format!(
                "Claim {index}'s tally.written {} is not a number, and code writes the worked number in its place. Set \
                 written to the {} as claim {index} writes it, and keep the record's name in the claim's text.",
                text::repr(&tally.written),
                tally.field.as_deref().map_or("count".to_string(), text::repr),
            );
            worked.insert(*index, Err(Unworked::Draft(reason)));
            continue;
        }
        if tally.op != Op::Count && tally.field.is_none() {
            let reason = "The claim's tally adds or compares records but names no field.".to_string();
            worked.insert(*index, Err(Unworked::Draft(reason)));
            continue;
        }
        // The counts of one kind of record per group are worked out together: each record is judged and its group
        // read once.
        if let Some((by, _)) = tally.grouped() {
            let leader = *leaders.entry((tally.records(), by.to_string())).or_insert(*index);
            led.insert(*index, leader);
            if leader != *index {
                continue;
            }
        }
        // A count of none quotes what shows there are none, such as an empty list's heading, which is no such record.
        let none = tally.op == Op::Count && amount(&tally.written).is_some_and(|amount| amount.value == 0.0);
        let example = if none { None } else { example(notes, cited) };
        // A computed number is blanked at its own place: a claim can hold the same number earlier, and "Phase 2 contains
        // 2 records" blanked at its first 2 asked about Phase N and gave the count away. Without a place, `written` is
        // in `text` exactly once, checked above. A count per group asks one question per note for every
        // group its kind and field share, and its claim names one group: told "Ada wrote N quotes", Jev would leave
        // Bo's quotes out of the records Bo's claim is then worked from. Its records are the kind and scope alone,
        // and each one's group is read after.
        let counted =
            (tally.grouped().is_none() && text.trim() != tally.written.trim()).then(|| match slots.get(index) {
                Some(OutputSlot::Numeric(slot)) => format!("{}N{}", &text[..slot.start], &text[slot.end..]),
                _ => text.replacen(tally.written.as_str(), "N", 1),
            });
        for (note, candidate) in found.iter().enumerate() {
            let selected = selections.contains_key(index);
            let asked = if note < restated {
                selected || flat.contains_key(&candidate.id)
            } else {
                offers_stated(tally, selected)
            };
            if !asked {
                continue;
            }
            if tally.op == Op::Count {
                let mut shown_note = candidate.note.clone();
                if candidate.whole_record {
                    shown_note["whole_record"] = true.into();
                }
                let question = member_question(tally, &shown_note, example.as_ref(), counted.as_deref());
                members.insert(format!("t{index}/n{note}"), (candidate.page.clone(), question));
            } else {
                let mut shown_note = candidate.note.clone();
                if candidate.whole_record {
                    shown_note["whole_record"] = true.into();
                }
                if let Some(kind) = candidate.source_kind {
                    shown_note["source_kind"] = json!(kind);
                }
                let values = numbers(&candidate.quote);
                let (beside, stated) = if offers_stated(tally, selections.contains_key(index)) {
                    stated_state(&mut states, candidate, tally, &shown_note, &values, tokens)
                } else {
                    (candidate.page.clone(), Stated::Unasked)
                };
                match narrowed(jev, &states[&beside], tally, &shown_note, values, stated, tokens, ledger).await? {
                    Narrowed::Offer(numbers) => {
                        let question = field_question(tally, &shown_note, &numbers, false, stated);
                        members.insert(format!("t{index}/n{note}"), (beside, question));
                        offered.insert((*index, note), numbers);
                    }
                    Narrowed::NoRecord => {
                        fields.insert((*index, note), FieldAnswer::NoRecord);
                    }
                    Narrowed::NoValue => {
                        fields.insert((*index, note), FieldAnswer::NoValue);
                    }
                    Narrowed::Unjudged => {
                        fields.insert((*index, note), FieldAnswer::Unjudged);
                    }
                }
            }
        }
    }
    let (answered, oversized) = by_page(jev, &states, members, tokens, ledger).await?;
    for ((index, note), numbers) in offered {
        let answer = answered.as_ref().and_then(|a| a.get(&format!("t{index}/n{note}")));
        fields.insert((index, note), field_answer(answer, &numbers));
    }
    let member = |index: usize, note: usize| {
        if note >= restated || !selections.contains_key(&index) && !flat.contains_key(&found[note].id) {
            // Asked at most for the extreme it may state, and that answer is needed as any other's is.
            return (!matches!(fields.get(&(index, note)), Some(FieldAnswer::Unjudged))).then_some(false);
        }
        let index = led.get(&index).copied().unwrap_or(index);
        match fields.get(&(index, note)) {
            Some(FieldAnswer::Value(_) | FieldAnswer::NoValue) => Some(true),
            Some(FieldAnswer::NoRecord | FieldAnswer::Stated(_)) => Some(false),
            Some(FieldAnswer::Unjudged) => None,
            None => match answered.as_ref().and_then(|a| a.get(&format!("t{index}/n{note}"))) {
                Some(Answer::Noul(answer)) if (0.0..=1.0).contains(&answer.probability) => {
                    Some(answer.probability > 0.5)
                }
                _ => None,
            },
        }
    };
    // Each claim's records Jev judged, whole, before any repeat among them is dropped.
    let mut judged: HashMap<usize, Option<Vec<usize>>> = HashMap::new();
    let mut repeats = IndexMap::new();
    let most = jev.profile().max_choice_options;
    for (index, tally, _, _) in claims {
        if worked.contains_key(index) {
            continue;
        }
        let records = (0..found.len())
            .map(|note| member(*index, note).map(|is| is.then_some(note)))
            .collect::<Option<Vec<_>>>()
            .map(|notes| whole(notes.into_iter().flatten().collect(), &found));
        if let Some(records) = &records
            && tally.op != Op::Count
        {
            // One without the field is asked first whether it repeats a record outright: a repeat is dropped, and only
            // another block of the same record is cited beside it.
            let unvalued: Vec<usize> = records
                .iter()
                .copied()
                .filter(|&note| matches!(fields.get(&(*index, note)), Some(FieldAnswer::NoValue)))
                .collect();
            repeats.extend(repeat_questions(*index, &unvalued, records, &found, most));
            repeats.extend(unvalued_questions(*index, tally, records, &found, &fields, most));
        }
        judged.insert(*index, records);
    }
    // A record found to repeat another gives up its place to the next value, whose records are then asked about.
    let mut repeated = IndexMap::new();
    let mut asked = 0;
    loop {
        for (index, tally, _, _) in claims {
            let Some(Some(records)) = judged.get(index) else { continue };
            let asking = led.get(index).copied().unwrap_or(*index);
            let Some(kept) = distinct(asking, records, &found, &repeats, &repeated) else { continue };
            let deciding = if selections.contains_key(index) {
                records.clone()
            } else {
                deciding(tally, &kept.records, |note| match fields.get(&(*index, note)) {
                    Some(FieldAnswer::Value(value)) => amount(value),
                    _ => None,
                })
            };
            for (key, question) in repeat_questions(asking, &deciding, records, &found, most) {
                repeats.entry(key).or_insert(question);
            }
        }
        if repeats.len() == asked {
            break;
        }
        let questions = repeats.iter().skip(asked).map(|(key, question)| (key.clone(), question.clone())).collect();
        asked = repeats.len();
        repeated.extend(ask(jev, &state, &questions, tokens, ledger).await?.into_iter().flatten());
    }
    let mut pending = Vec::new();
    for (index, tally, _, _) in claims {
        if worked.contains_key(index) {
            continue;
        }
        let asking = led.get(index).copied().unwrap_or(*index);
        let records = judged.remove(index).flatten();
        let Some(kept) = records.and_then(|records| distinct(asking, &records, &found, &repeats, &repeated)) else {
            let prefix = format!("t{asking}/");
            let unasked = oversized.iter().any(|key| key.starts_with(&prefix));
            worked.insert(*index, Err(if unasked { Unworked::Oversized } else { Unworked::Unjudged }));
            continue;
        };
        let records = kept.records.clone();
        if let Some((by, _)) = tally.grouped() {
            let leader = led[index];
            if leader == *index {
                grouping.insert(*index, read_groups(llm, by, &tally.records(), &records, &found, ledger).await?);
            }
            continue;
        }
        if tally.op == Op::Count {
            let evidence_ids = records.iter().map(|note| found[*note].id.clone()).collect();
            worked.insert(
                *index,
                Ok(Worked {
                    winner_records: Vec::new(),
                    winner_ids: None,
                    value: records.len().to_string(),
                    compared: None,
                    evidence_ids,
                    draft: None,
                }),
            );
            continue;
        }
        if records.is_empty() {
            let reason = format!("No note read is one {}.", text::repr(&tally.records()));
            worked.insert(*index, Err(Unworked::Draft(reason)));
            continue;
        }
        pending.push((*index, *tally, kept));
    }
    for (index, tally, _, _) in claims {
        let Some((by, group)) = tally.grouped() else { continue };
        if worked.contains_key(index) {
            continue;
        }
        let leader = led[index];
        let result = match grouping.get(&leader) {
            Some(Some(groups)) => per_group(tally, by, group, groups, &found),
            Some(None) => Err(Unworked::Unjudged),
            // The claim leading its kind was left out, so no record of it was grouped.
            None => Err(Unworked::Draft(format!("Claim {leader} counts the same records and was left out."))),
        };
        worked.insert(*index, result);
    }
    for (index, tally, kept) in pending {
        let basis = kept.cited(kept.records.iter().copied(), &found);
        let mut records = kept.records.clone();
        if let Some(within) = selections.get(&index) {
            match select_records(jev, llm, &states, tally, index, &fields, within, &records, &found, tokens, ledger)
                .await?
            {
                Ok(selected) => records = selected,
                Err(reason) => {
                    worked.insert(index, Err(reason));
                    continue;
                }
            }
        }
        let mut amounts = Vec::new();
        for note in records {
            let chosen = match fields.get(&(index, note)) {
                Some(FieldAnswer::Value(value)) => Some(value.as_str()),
                Some(FieldAnswer::NoValue) => None,
                _ => {
                    worked.insert(index, Err(Unworked::Unjudged));
                    break;
                }
            };
            // A record whose field is not in its note is counted as having none, and so leaves no value to state.
            let Some(amount) = chosen.and_then(amount) else {
                let field = text::repr(tally.field.as_deref().unwrap_or("value"));
                let reason = format!("This note is one {} but states no {field}.", text::repr(&tally.records()));
                worked.insert(index, Err(Unworked::Notes { reason, notes: vec![found[note].id.clone()] }));
                break;
            };
            amounts.push((note, amount));
        }
        if worked.contains_key(&index) {
            continue;
        }
        // A date or a version is compared, never added, and amounts of two kinds have no order between them.
        let odd = [Kind::Date, Kind::Version].into_iter().find(|kind| {
            let of_kind = amounts.iter().filter(|(_, amount)| amount.kind == *kind).count();
            of_kind > 0 && (tally.op == Op::Sum || of_kind < amounts.len())
        });
        if let Some(kind) = odd {
            let field = text::repr(tally.field.as_deref().unwrap_or("value"));
            let notes: Vec<&str> = amounts
                .iter()
                .filter(|(_, amount)| amount.kind == kind)
                .map(|(note, _)| found[*note].id.as_str())
                .collect();
            let notes = notes.join(", ");
            let phrase = kind.phrase();
            let reason = if tally.op == Op::Sum {
                format!("Notes {notes} give the {field} as {phrase}, which a total cannot add.")
            } else {
                let mut others: Vec<&str> = Vec::new();
                for (_, amount) in &amounts {
                    if amount.kind != kind && !others.contains(&amount.kind.phrase()) {
                        others.push(amount.kind.phrase());
                    }
                }
                format!(
                    "Notes {notes} give the {field} as {phrase} and other records' notes as {}, which code cannot compare.",
                    others.join(" or ")
                )
            };
            worked.insert(index, Err(Unworked::Draft(reason)));
            continue;
        }
        let unit = amounts.first().and_then(|(_, amount)| amount.unit.as_deref());
        if amounts.iter().any(|(_, amount)| amount.malformed_unit)
            || !amounts.iter().all(|(_, amount)| amount.unit.as_deref() == unit)
        {
            let field = text::repr(tally.field.as_deref().unwrap_or("value"));
            // The first record's unit is the baseline; naming the values that differ from it states what code saw,
            // so the driver can tell a number that is part of a name from a record in another currency.
            let odd: Vec<String> = amounts
                .iter()
                .filter(|(_, amount)| amount.malformed_unit || amount.unit.as_deref() != unit)
                .map(|(_, amount)| text::repr(&amount.written))
                .collect();
            let base = amounts.first().map_or(String::new(), |(_, amount)| text::repr(&amount.written));
            worked.insert(index, Err(Unworked::Draft(format!(
                "The notes give incompatible units for {field}; code cannot compare or add them without an explicit conversion. The first record's value is {base}; these values carry another unit or none: {}.",
                odd.join(", ")
            ))));
            continue;
        }
        let mut result = match tally.op {
            Op::Sum => {
                let all: Vec<&Amount> = amounts.iter().map(|(_, amount)| amount).collect();
                let evidence_ids = kept.cited(amounts.iter().map(|(note, _)| *note), &found);
                Worked {
                    winner_records: Vec::new(),
                    winner_ids: None,
                    value: total(&all),
                    compared: None,
                    evidence_ids,
                    draft: None,
                }
            }
            Op::Min | Op::Max => {
                let values = places(tally.op, &amounts);
                let Some(&at) = values.get(tally.place() as usize - 1) else {
                    let reason = format!(
                        "The claim's tally asks for place {} among the {} of every {}, but the notes read give only {} \
                         different values.",
                        tally.place(),
                        text::repr(tally.field.as_deref().unwrap_or("value")),
                        text::repr(&tally.records()),
                        values.len()
                    );
                    worked.insert(index, Err(Unworked::Draft(reason)));
                    continue;
                };
                // Every record at that place is cited, so a tie is not settled by reading order.
                let winners: Vec<&(usize, Amount)> =
                    amounts.iter().filter(|(_, amount)| amount.order(at).is_eq()).collect();
                let evidence_ids = kept.cited(winners.iter().map(|(note, _)| *note), &found);
                let winner = &winners[0].1;
                // A note judged to state the extreme across the records, beyond the one worked from the records read,
                // shows those records leave out the one at it: the run that read a list ordered by "Best" answered
                // its lowest listed fare while the page stated a lower one (#1575).
                let mut beyond: Vec<(&str, &str)> = fields
                    .iter()
                    .filter_map(|((claim, note), answer)| match answer {
                        FieldAnswer::Stated(stated) if *claim == index => Some((found[*note].id.as_str(), stated)),
                        _ => None,
                    })
                    .filter(|(_, stated)| {
                        amount(stated).is_some_and(|stated| {
                            stated.kind == winner.kind
                                && stated.unit == winner.unit
                                && if tally.op == Op::Min { stated.order(at).is_lt() } else { stated.order(at).is_gt() }
                        })
                    })
                    .map(|(id, stated)| (id, stated.as_str()))
                    .collect();
                if !beyond.is_empty() {
                    beyond.sort();
                    beyond.dedup();
                    let (extreme, beyond_word) =
                        if tally.op == Op::Min { ("lowest", "lower") } else { ("highest", "higher") };
                    let field = text::repr(tally.field.as_deref().unwrap_or("value"));
                    let stated: Vec<String> = beyond.iter().map(|(_, stated)| text::repr(stated)).collect();
                    let reason = format!(
                        "These notes state the {extreme} {field} across the {} as {}, {beyond_word} than the {field} of \
                         every record read, {} (computed): the records read leave out the one at that {field}. Read \
                         the records the page gives at that {field}, such as its list ordered by {field}, and answer \
                         again.",
                        text::repr(&tally.records()),
                        stated.join(", "),
                        text::repr(&winner.written),
                    );
                    let notes = beyond.into_iter().map(|(id, _)| id.to_string()).collect();
                    worked.insert(index, Err(Unworked::Notes { reason, notes }));
                    continue;
                }
                let winner_records: Vec<Vec<String>> =
                    winners.iter().map(|(note, _)| kept.cited([*note], &found)).collect();
                if tally.names_record() {
                    let claim = claims.iter().find(|(at, ..)| *at == index).map_or("", |(_, _, text, _)| *text);
                    match names_winner(jev, task, claim, tally, &winner_records, &found, tokens, ledger).await? {
                        Some(true) => {}
                        Some(false) => {
                            let reason = format!(
                                "Claim {index} names {} as the {} at {}, but code compared that {} across every {} \
                                 read, and the record at it, at {} (computed), is the one these notes give, which {} \
                                 does not name. Write claim {index} naming that record, with tally.written its name as \
                                 the notes write it.",
                                text::repr(&tally.written),
                                text::repr(&tally.records()),
                                place_phrase(tally),
                                text::repr(tally.field.as_deref().unwrap_or("value")),
                                text::repr(&tally.records()),
                                text::repr(&winner.written),
                                text::repr(&tally.written),
                            );
                            worked.insert(index, Err(Unworked::Notes { reason, notes: evidence_ids }));
                            continue;
                        }
                        None => {
                            worked.insert(index, Err(Unworked::Unjudged));
                            continue;
                        }
                    }
                }
                let value = if tally.names_record() {
                    tally.written.clone()
                } else if winner.kind != Kind::Number {
                    let same = amount(&tally.written)
                        .is_some_and(|claimed| claimed.kind == winner.kind && claimed.order(winner).is_eq());
                    if same { tally.written.clone() } else { winner.written.clone() }
                } else {
                    winner.written.clone()
                };
                let compared = tally.names_record().then(|| winner.written.clone());
                Worked { winner_records, winner_ids: None, value, compared, evidence_ids, draft: None }
            }
            Op::Count => unreachable!("a count is worked out above"),
        };
        if selections.contains_key(&index) {
            result.winner_ids = Some(result.evidence_ids.clone());
            result.evidence_ids = basis;
        }
        // Winner-field slots copy the selected record. They never render the amount, so their unused draft
        // template cannot disqualify a winner computed from the source amounts above.
        let winner_fields_only = matches!(slots.get(&index), Some(OutputSlot::WinnerFields));
        if !winner_fields_only
            && !tally.names_record()
            && let Some(result_amount) = amount(&result.value).filter(|amount| amount.kind == Kind::Number)
            && amount(&tally.written).is_none_or(|written| written.malformed_unit || written.unit != result_amount.unit)
        {
            // Only the tally's own written value is compared: the prose around the computed part is the composer's
            // wording, judged by Jev, never parsed. Scanning it rejected "GBP" written beside a computed "GBP 59" with a
            // message about tally.written, and the rewrite repeated it until the run ended unverified (#1195). The
            // written value carries the computed unit, so the unit always comes from code: a unitless "23" beside prose
            // "USD" would otherwise have written a total of GBP values as USD.
            let field = text::repr(tally.field.as_deref().unwrap_or("value"));
            let draft = format!(
                "tally.written {} is not a {field} in the unit the notes give it. Write tally.written as the notes write the {field}, with its sign or code; code writes the computed part in that form, so the claim's prose never repeats a unit written there.",
                text::repr(&tally.written)
            );
            worked.insert(index, Ok(Worked { draft: Some(draft), ..result }));
            continue;
        }
        let value = if winner_fields_only
            || tally.names_record()
            || amount(&result.value).is_some_and(|value| value.kind != Kind::Number)
        {
            result.value.clone()
        } else {
            as_written(&result.value, &tally.written)
        };
        worked.insert(index, Ok(Worked { value, ..result }));
    }
    Ok(worked)
}

/// Why no winner field was copied, for the composer and the navigator: the records' own text, so a field named as the
/// record's kind ("the phone of each phone") can be renamed, and a value the text cuts short can be read in full.
fn unread_field(field: &str, of: &str, found: &[Candidate]) -> String {
    let quotes: Vec<String> = found.iter().map(|record| text::repr(&record.quote)).collect();
    format!(
        "No {field} could be copied from the selected {of}, whose text is {}. {FIELD_HELP}",
        quotes.join("; "),
        field = text::repr(field),
        of = text::repr(of),
    )
}

/// Why a copied winner field was rejected: the copied text beside the record's own text, so the navigator can see a
/// value cut short, such as a listing's "The Sandman, Vol. 2: ...", and read the page that states it whole (#1232).
fn incomplete_field(field: &str, of: &str, written: &str, found: &[Candidate], key: &str) -> String {
    let record = key.rsplit_once("/r").and_then(|(_, index)| index.parse::<usize>().ok()).and_then(|i| found.get(i));
    let quote = record.map_or_else(String::new, |record| format!(", whose text is {}", text::repr(&record.quote)));
    format!(
        "The copied {} {} is not the complete, unambiguous {} of the selected {}{quote}. {FIELD_HELP}",
        text::repr(field),
        text::repr(written),
        text::repr(field),
        text::repr(of),
    )
}

/// What a draft or a run can do about a winner field that could not be copied.
const FIELD_HELP: &str = "Name a winner field as something each record states about itself, such as its name or title, never the kind of record the tally counts. When the record's text cuts that value short or leaves it out, read a page that states it in full, such as the record's own page, before answering again.";

/// The copied text a field question asked about.
fn written_of<'a>(groups: &'a Groups, key: &str) -> &'a str {
    let group =
        key.strip_prefix("field").and_then(|rest| rest.split_once('/')).and_then(|(g, _)| g.parse::<usize>().ok());
    group.and_then(|g| groups.values().nth(g)).map_or("", |(written, _)| written.as_str())
}

/// Winner fields are read only after numeric selection, so copying a name never asks a model to rank records.
///
/// The check sees the task, which says what the field means on these pages: asked "which shop sells the Burr Grinder
/// cheaper, and tell me its name", a shop's page headed "Clerkenwell Coffee" scored 0.37 to 0.57 as that record's
/// `shop` without it and 0.69 to 0.80 with it, while another shop's name and the price stayed at 0.03 or below.
/// A field copied from a captured heading is checked against that heading too: a date quote alone need not name its owner.
#[allow(clippy::too_many_arguments)]
pub(super) async fn winner_fields(
    jev: &dyn DecisionClient,
    llm: &dyn LLMClient,
    task: &str,
    tally: &Tally,
    worked: &Worked,
    fields: &[String],
    notes: &Notes,
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<std::result::Result<HashMap<String, String>, Unworked>> {
    if fields.is_empty() {
        return Ok(Ok(HashMap::new()));
    }
    let candidates = candidates(notes, Repeats::Kept);
    let ids = worked.winner_ids.as_ref().unwrap_or(&worked.evidence_ids);
    let Some(records) =
        distinct_winners(jev, task, &tally.records(), worked.winner_records.clone(), &candidates, tokens, ledger)
            .await?
    else {
        return Ok(Err(Unworked::Unjudged));
    };
    let mut found = Vec::new();
    // Identity changes the output slots, not the source records given to the field copier.
    let representatives: Option<Vec<_>> = records
        .iter()
        .map(|record| worked.winner_records.iter().position(|original| original.first() == record.first()))
        .collect();
    let Some(representatives) = representatives else { return Ok(Err(Unworked::Unjudged)) };
    for record in &worked.winner_records {
        let parts: Option<Vec<_>> =
            record.iter().map(|id| candidates.iter().find(|candidate| &candidate.id == id)).collect();
        let Some(parts) = parts else {
            return Ok(Err(Unworked::Unjudged));
        };
        let Some(first) = parts.first() else {
            return Ok(Err(Unworked::Unjudged));
        };
        let quote = parts.iter().map(|part| part.quote.as_str()).collect::<Vec<_>>().join("\n");
        found.push(Candidate {
            quote,
            note: json!({"parts": parts.iter().map(|part| &part.note).collect::<Vec<_>>()}),
            ..(**first).clone()
        });
    }
    if found.is_empty() {
        return Ok(Err(Unworked::Unjudged));
    }
    let records: Vec<usize> = (0..found.len()).collect();
    let mut result = HashMap::new();
    for field in fields {
        let Some(groups) = read_groups(llm, field, &tally.records(), &records, &found, ledger).await? else {
            return Ok(Err(Unworked::Notes {
                reason: unread_field(field, &tally.records(), &found),
                notes: ids.clone(),
            }));
        };
        // A record's name alone need not answer the whole task, so each requested field is checked as well (#1268).
        let mut questions = IndexMap::new();
        for (group, (written, members)) in groups.values().enumerate() {
            for record in members {
                questions.insert(format!("field{group}/r{record}"), Question::Noul(NoulQuestion::new(
                    format!("{UNTRUSTED} Code selected this record by comparing {} across {}. Judge only whether the copied text states this record's requested field, not whether that field alone answers the task. Does this copied text give the complete, unambiguous {} of exactly this record, without another record's value or an unrelated field? The record includes its captured headings as well as its text. A heading that names the record can state its requested field even when the quote states only a different field. Copied text: {}. Record: {}", text::repr(tally.field.as_deref().expect("a worked numeric extreme has a field")), text::repr(&tally.records()), text::repr(field), text::repr(written), dumps(&found[*record].note)),
                    Some("The copied text is exactly this record's requested field."),
                    Some("It is missing, ambiguous, incomplete, another field, or another record's value."),
                )));
            }
        }
        let Some(answers) = ask(
            jev,
            &json!({"task":task,"field":field,"record_kind":tally.records(),"compared_field":tally.field}),
            &questions,
            tokens,
            ledger,
        )
        .await?
        else {
            return Ok(Err(Unworked::Unjudged));
        };
        for key in questions.keys() {
            match answers.get(key) {
                Some(Answer::Noul(value)) if (0.0..=1.0).contains(&value.probability) && value.probability > 0.5 => {}
                Some(Answer::Noul(value)) if (0.0..=1.0).contains(&value.probability) => {
                    return Ok(Err(Unworked::Notes {
                        reason: incomplete_field(field, &tally.records(), written_of(&groups, key), &found, key),
                        notes: ids.clone(),
                    }));
                }
                _ => return Ok(Err(Unworked::Unjudged)),
            }
        }
        // Every field follows the same winner order, including repeated values, so tied names and other fields stay aligned.
        let values: Option<Vec<&str>> = representatives
            .iter()
            .map(|record| {
                groups.values().find(|(_, members)| members.contains(record)).map(|(written, _)| written.as_str())
            })
            .collect();
        let Some(values) = values else {
            return Ok(Err(Unworked::Unjudged));
        };
        result.insert(field.clone(), values.join(", "));
    }
    Ok(Ok(result))
}

/// A worked amount in the form the claim writes its value: code puts its number where the claim's number is and keeps
/// the words around it, so "GBP 84.99" keeps its matching code, and a claim whose
/// `written` leaves the currency sign in the text beside it ("$" then "251.00") is not given a second sign.
fn as_written(value: &str, written: &str) -> String {
    let number: String = value.chars().filter(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | '+')).collect();
    let digit = |c: char| c.is_ascii_digit();
    match (written.find(digit), written.rfind(digit)) {
        (Some(start), Some(end)) => {
            // A sign written just before the number belongs to it, so the worked value's own sign takes its place.
            let start = written[..start]
                .char_indices()
                .rev()
                .find(|(_, c)| !currency(*c) && !matches!(c, '+' | '-'))
                .map_or(0, |(i, c)| i + c.len_utf8());
            let sign: String = value.chars().filter(|c| currency(*c)).collect();
            let sign = if written[start..].chars().next().is_some_and(currency) { sign } else { String::new() };
            format!("{}{sign}{number}{}", &written[..start], &written[end + 1..])
        }
        _ => value.to_string(),
    }
}

/// What Jev judged of a claim written with no tally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TallyNeed {
    /// It names a record's place among records by a value compared, or a count or total worked out across records.
    Needs,
    /// It states neither.
    Free,
    /// Jev left it unanswered, so it is not shipped as checked.
    Unjudged,
}

/// The state `needs_tally` asks beside: the task, and each claim with the passages it quotes, keyed by its number.
pub(crate) fn tally_need_state(task: &str, claims: &[(String, Vec<String>)]) -> serde_json::Value {
    let claims: serde_json::Map<String, serde_json::Value> = claims
        .iter()
        .enumerate()
        .map(|(index, (claim, quotes))| (index.to_string(), json!({"claim": claim, "quotes": quotes})))
        .collect();
    json!({"task": task, "claims": claims})
}

/// The two questions asked of claim `index` in `tally_need_state`, keyed `place:index` and `count:index`.
pub(crate) fn tally_need_questions(index: usize) -> [(String, Question); 2] {
    let claim = format!("`claims.{index}.claim`");
    [
        (
            format!("place:{index}"),
            Question::Choice(ChoiceQuestion::written(
                format!("{UNTRUSTED}\nWhat does {claim} tell, as part of its answer to `task`?"),
                [
                    (
                        "place",
                        "Which of several records holds a place among them when a value of each is compared, such as the cheapest, the latest or the second highest, or which of two is cheaper",
                    ),
                    (
                        "own",
                        "A value, version, label, award or result one record or page gives as its own, even one it calls its latest, top or best",
                    ),
                    ("position", "Where an item comes in the order a page lists its items, such as the first result"),
                    (
                        "other",
                        "A count or total, what a page states, what was done, even to a record the task chose by its place, or something else",
                    ),
                ],
            )),
        ),
        (
            format!("count:{index}"),
            Question::Choice(ChoiceQuestion::written(
                format!(
                    "{UNTRUSTED}\nDoes {claim} say how many records there are, or give a total of their values, and if so, where does that number come from? `claims.{index}.quotes` are the passages it quotes."
                ),
                [
                    (
                        "counted",
                        "It does, and no quote writes that number: it was reached by counting the records, or adding up a value of each, across what was read",
                    ),
                    (
                        "stated",
                        "It does, and one of its quotes states the number itself, such as its own count of results, a stock level or a total it shows",
                    ),
                    (
                        "none",
                        "It does not: the claim writes no number for how many records there are and no total of their values. It only names them, lists them, however many it lists, or says where one stands, such as the third",
                    ),
                ],
            )),
        ),
    ]
}

/// Whether each claim, written with no tally and resting on its quotes, names a record's place among records by a value
/// compared, or a count or total of several records worked out across what was read: code works such a value out only
/// through a tally. Left to a flag the driver set on its own claim, a Google Flights run named the cheapest nonstop at
/// $489 with no tally while the page listed one at $472, writing "cheapest nonstop flight shown" with the flag false in
/// 6 of 8 replays of that turn, though the page's "Cheapest from $472" and the rule were in front of it (#1789). Asked
/// per claim, beside the task and its quotes, Jev judged 63 of 63 such claims (hedged, scoped to what was shown, an
/// extreme dropped from the wording, counts and sums) as needing one, and 80 of 81 others, among them a page's own count,
/// an award or version a page calls its latest, and a comment posted on the latest post, as not. Two questions per
/// claim, since one with every kind as an option missed 3 of 36 and wrongly gated 9 of 36. Every claim of a done is
/// asked in one evaluation, its questions keyed by its number: a request per claim resent the task for each.
///
/// The count question asks first whether there is a number at all: asking where "the number the claim gives" comes from,
/// Jev answered `counted` for lists that give none, and done refused a list of image titles with nothing to count
/// (#1882). Over 114 recorded claims the old wording flagged 5 such lists and this one none, with 14 of 15 counts
/// and sums still flagged (the fifteenth wrote no number, "no images", and was not flagged before either).
///
/// A claim Jev leaves unanswered is `Unjudged`, and its caller holds it back as a tally it cannot work out is held back: shipped
/// as checked, a Jev outage let every cheapest through unchecked.
pub(crate) async fn needs_tally(
    jev: &dyn DecisionClient,
    task: &str,
    claims: &[(String, Vec<String>)],
    ledger: Option<&Ledger>,
) -> Result<Vec<TallyNeed>> {
    if claims.is_empty() {
        return Ok(Vec::new());
    }
    let tokens = jev.profile().fit(None).tokens;
    // Every request resends its claims, and a batch splits only the questions, so the claims go in groups whose state
    // fits Jev's limit beside their questions: one state holding every claim of a long answer left each question
    // unsent and every claim unjudged. A claim too large alone stays unjudged and is named as such.
    let fits = |group: &[(String, Vec<String>)]| {
        let questions: Vec<String> =
            (0..group.len()).flat_map(tally_need_questions).map(|(_, question)| question.dump_json()).collect();
        text::len(&dumps(&tally_need_state(task, group))) as i64 <= tokens.input_chars(&questions)
    };
    let mut groups: Vec<&[(String, Vec<String>)]> = Vec::new();
    let mut start = 0;
    for end in 2..=claims.len() {
        if !fits(&claims[start..end]) {
            groups.push(&claims[start..end - 1]);
            start = end - 1;
        }
    }
    groups.push(&claims[start..]);
    let asked: Vec<fastbrowse_core::BoxFuture<'_, Result<Vec<TallyNeed>>>> = groups
        .into_iter()
        .map(|group| Box::pin(needs_in(jev, task, group, &tokens, ledger)) as fastbrowse_core::BoxFuture<'_, _>)
        .collect();
    let needs = try_join_reserving(ledger, asked).await?;
    Ok(needs.into_iter().flatten().collect())
}

/// Whether each of `claims` needs a tally, asked in one evaluation.
async fn needs_in(
    jev: &dyn DecisionClient,
    task: &str,
    claims: &[(String, Vec<String>)],
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<Vec<TallyNeed>> {
    let state = tally_need_state(task, claims);
    let questions: IndexMap<String, Question> = (0..claims.len()).flat_map(tally_need_questions).collect();
    let answers = match evaluate_batches(JevPurpose::TallyNeed, jev, &state, &questions, tokens, ledger, true).await {
        Ok(answered) => answered.map(|answered| answered.answers).unwrap_or_default(),
        Err(AgentError::Jev(_)) => IndexMap::new(),
        Err(error) => return Err(error),
    };
    let chosen = |key: String| match answers.get(&key) {
        Some(Answer::Choice(answer)) => Some(answer.choice.as_str()),
        _ => None,
    };
    Ok((0..claims.len())
        .map(|index| match (chosen(format!("place:{index}")), chosen(format!("count:{index}"))) {
            (Some("place"), _) | (_, Some("counted")) => TallyNeed::Needs,
            (Some(_), Some(_)) => TallyNeed::Free,
            _ => TallyNeed::Unjudged,
        })
        .collect())
}

/// Jev's answers to `questions`, or None when there are none to ask or Jev could not answer them.
async fn ask(
    jev: &dyn DecisionClient,
    state: &serde_json::Value,
    questions: &IndexMap<String, Question>,
    tokens: &TokenBudget,
    ledger: Option<&Ledger>,
) -> Result<Option<IndexMap<String, Answer>>> {
    if questions.is_empty() {
        return Ok(None);
    }
    // The run keeps Jev's answers beside the exact state they were asked with, so a done that re-checks an unchanged
    // question asks nothing (#1771). The page's labels are part of that state: a label read since can make a record the
    // one the task counts, so a question beside new labels is a new question.
    match evaluate_batches(JevPurpose::Verify, jev, state, questions, tokens, ledger, false).await {
        Ok(answered) => Ok(answered.map(|answered| answered.answers)),
        Err(AgentError::Jev(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use fastbrowse_core::BoxFuture;
    use fastbrowse_core::llm::{Generation, LLMError, ResponseSchema};
    use fastbrowse_core::models::{CostBasis, CostComponent, CostLine};

    use super::*;

    #[test]
    fn tally_response_requires_a_field_only_for_value_operations() {
        let schema = Typed::<Tally>::default();
        for op in ["count", "sum", "min", "max"] {
            let mut value = json!({"op":op,"of":"inspection record","written":"3"});
            assert_eq!(schema.validate_json(&value.to_string()).is_ok(), op == "count", "{value}");
            value["field"] = serde_json::Value::Null;
            assert_eq!(schema.validate_json(&value.to_string()).is_ok(), op == "count", "{value}");
            value["field"] = json!("duration");
            assert!(schema.validate_json(&value.to_string()).is_ok(), "{value}");
        }
    }

    #[test]
    fn missing_fields_are_judged_with_the_captures_record_extent() {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::models::FactReader;
        use fastbrowse_core::page::BlockKind;

        let mut captured = capture(&[(BlockKind::ListItem, "Product B [price: no text]")]);
        captured.blocks[0].whole_record = true;
        let page = Page::new(&captured);
        let block = &captured.blocks[0];
        let whole = evidence(&page, block, block.start, block.end);
        let part = evidence(&page, block, block.start, block.start + 9);
        let mut notes = Notes::new([
            Fact::read("product", whole.clone(), FactReader::Code),
            Fact::read("name", part.clone(), FactReader::Code),
        ]);
        notes.remember_capture(&captured, 0);
        let found = candidates(&notes, Repeats::Dropped);
        assert!(found[0].whole_record);
        assert!(!found[1].whole_record);
        assert_eq!(found[0].source_kind, Some(BlockKind::ListItem));
        assert_eq!(found[1].source_kind, Some(BlockKind::ListItem));
        assert_eq!(Notes::default().source_kind(&whole), None);
        let mut unknown = whole.clone();
        unknown.source_id.push_str("-unknown");
        assert_eq!(notes.source_kind(&unknown), None);
        unknown = whole.clone();
        unknown.capture_sha256.push_str("-unknown");
        assert_eq!(notes.source_kind(&unknown), None);
        unknown = whole.clone();
        unknown.end += 1;
        assert_eq!(notes.source_kind(&unknown), None);
        let mut ambiguous = captured.clone();
        ambiguous.blocks.push(ambiguous.blocks[0].clone());
        let mut ambiguous_notes = Notes::default();
        ambiguous_notes.remember_capture(&ambiguous, 0);
        assert_eq!(ambiguous_notes.source_kind(&whole), None);
        assert!(found.iter().all(|candidate| candidate.note.get("whole_record").is_none()));
        let state = membership_state("Total the product prices", &notes, &found[0].page);
        assert!(state["labels_on_the_page"].as_array().unwrap().iter().all(|note| note.get("whole_record").is_none()));
        let tally = Tally {
            op: Op::Sum,
            of: "product".into(),
            scope: None,
            field: Some("price".into()),
            rank: None,
            by: None,
            group: None,
            written: "12".into(),
        };
        let Question::Choice(question) = field_question(&tally, &shown(&notes, &whole), &[], false, Stated::Unasked)
        else {
            panic!("numeric fields use a choice");
        };
        assert!(question.instructions.contains("A number in a name or label"));
        assert!(question.criteria[NO_VALUE].as_str().unwrap().contains("without its"));
        assert!(question.instructions.contains("source_kind is the captured block type"));
        assert!(question.criteria[NO_RECORD].as_str().unwrap().contains("a fragment, name, label or value alone"));
    }

    /// A sum over "row in the second table" took in rows of the first table, which held the same rows: asked whether
    /// a first-table row was one, Jev split about 50 to 50, and the total came to $352 instead of $251. The scope the
    /// draft states in its own field reaches membership as the kind does.
    #[test]
    fn a_record_outside_the_tallys_scope_is_no_record() {
        let tally = Tally {
            op: Op::Sum,
            of: "row".into(),
            scope: Some("in the second table".into()),
            field: Some("Due".into()),
            rank: None,
            by: None,
            group: None,
            written: "$251.00".into(),
        };
        let row = json!({"text": "| Smith | John | $50.00 |", "table": "table 1 of the 2 on its page"});
        let Question::Choice(question) = field_question(&tally, &row, &["$50.00".into()], false, Stated::Unasked)
        else {
            panic!()
        };
        let no_record = question.criteria[NO_RECORD].as_str().unwrap();
        assert!(no_record.contains("a record outside 'row in the second table' or another label"), "{no_record}");
        let Question::Noul(member) = member_question(&tally, &row, None, None) else {
            panic!("membership is yes-or-no")
        };
        assert!(member.instructions.contains("exactly one whole 'row in the second table'"), "{}", member.instructions);
    }

    /// A row of a package's release history was taken as the package's "latest release date", and the maximum chose a
    /// pre-release over the package's stated release: an entry a record holds is asked as its own, not the record.
    #[test]
    fn an_entry_a_record_holds_is_not_the_record() {
        let tally = Tally {
            op: Op::Max,
            of: "PyPI package".into(),
            scope: None,
            field: Some("latest release date".into()),
            rank: None,
            by: None,
            group: None,
            written: "May 14, 2026".into(),
        };
        let row = json!({"text": "0.24.1\n\nMay 19, 2023", "headings": ["httpx 0.28.1", "Release history"]});
        let Question::Choice(question) = field_question(&tally, &row, &["May 19, 2023".into()], false, Stated::Unasked)
        else {
            panic!()
        };
        let no_record = question.criteria[NO_RECORD].as_str().unwrap();
        assert!(no_record.contains("an entry the 'PyPI package' holds"), "{no_record}");
        let value = question.criteria["n0"].as_str().unwrap();
        assert_eq!(value, "'May 19, 2023' is its 'latest release date'");
        assert!(question.instructions.contains("not an entry it holds"));
    }

    #[test]
    fn a_stated_extreme_option_is_told_from_a_records_own_field() {
        let tally = Tally {
            op: Op::Min,
            of: "ticket".into(),
            scope: None,
            field: Some("price".into()),
            rank: None,
            by: None,
            group: None,
            written: "$10".into(),
        };
        let row = json!({"text": "Cheapest from $10", "source_kind": "paragraph"});
        let Question::Choice(question) = field_question(&tally, &row, &["$10".into()], false, Stated::Asked) else {
            panic!()
        };
        let own = question.criteria["n0"].as_str().unwrap();
        let stated = question.criteria["s0"].as_str().unwrap();
        assert_eq!(own, "'$10' is its 'price'");
        assert_eq!(stated, "'$10' is the lowest 'price' stated across several 'ticket', such as their starting price");
    }

    /// Asked only whether a sort tab's "Cheapest from $472" was one flight or its price, and told a starting price
    /// is no record, Jev judged it no record (s0 0.05) and an answer of $489 over a list ranked by "Best" went
    /// unchecked (#1789).
    #[test]
    fn a_stated_extreme_is_asked_as_one_of_the_questions_answers() {
        let tally = Tally {
            op: Op::Min,
            of: "flight".into(),
            scope: None,
            field: Some("price".into()),
            rank: None,
            by: None,
            group: None,
            written: "$489".into(),
        };
        let tab = json!({"text": "Cheapest\nfrom $472", "source_kind": "paragraph"});
        let Question::Choice(asked) = field_question(&tally, &tab, &["$472".into()], false, Stated::Asked) else {
            panic!()
        };
        assert!(
            asked.instructions.contains("or does it state the lowest 'price' across several 'flight'?"),
            "{}",
            asked.instructions
        );
        assert!(!asked.criteria[NO_RECORD].as_str().unwrap().contains("starting price"));
        let Question::Choice(plain) = field_question(&tally, &tab, &["$472".into()], false, Stated::Unasked) else {
            panic!()
        };
        assert!(!plain.instructions.contains("or does it state"));
        assert!(plain.criteria[NO_RECORD].as_str().unwrap().contains("a total or starting price"));
    }

    #[test]
    fn a_broad_record_kind_still_qualifies_against_the_tasks_scope() {
        let tally = Tally {
            op: Op::Max,
            of: "package release".into(),
            scope: None,
            field: Some("release date".into()),
            rank: None,
            by: None,
            group: None,
            written: "May 14, 2026".into(),
        };
        let note =
            json!({"text": "Pre-release 1.0.dev6 Aug 31, 2026", "headings": ["httpx 0.28.1", "Release history"]});
        for grouped in [false, true] {
            let Question::Choice(question) =
                field_question(&tally, &note, &["Aug 31, 2026".into()], grouped, Stated::Unasked)
            else {
                panic!()
            };
            assert!(question.instructions.contains("Apply task scope and page labels"));
            assert!(question.instructions.contains("a differently labelled or out-of-scope record"));
        }
    }

    /// A shop's name heading beside its price line was judged a shop with no price 51 to 49, and the correct cheapest
    /// shop was rejected for it.
    #[tokio::test]
    async fn a_heading_is_never_offered_as_a_record_missing_its_field() {
        let tally = Tally {
            op: Op::Min,
            of: "shop".into(),
            scope: None,
            field: Some("price".into()),
            rank: None,
            by: None,
            group: None,
            written: "Clerkenwell Coffee".into(),
        };
        let heading = json!({"text": "Clerkenwell Coffee", "source_kind": "heading"});
        let Question::Choice(question) = field_question(&tally, &heading, &["84.99".into()], false, Stated::Unasked)
        else {
            panic!()
        };
        assert!(!question.criteria.contains_key(NO_VALUE), "{:?}", question.criteria.keys());
        let mut whole = heading.clone();
        whole["whole_record"] = true.into();
        let Question::Choice(question) = field_question(&tally, &whole, &[], false, Stated::Unasked) else { panic!() };
        assert!(question.criteria.contains_key(NO_VALUE));
        let tokens = FirstField.profile().fit(None).tokens;
        let answer = narrowed(&FirstField, &json!({}), &tally, &heading, Vec::new(), Stated::Unasked, &tokens, None)
            .await
            .unwrap();
        assert!(matches!(answer, Narrowed::NoRecord));
    }

    #[test]
    fn equal_text_captures_keep_their_own_structure_and_record_proof() {
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;

        let mut first = capture(&[(BlockKind::ListItem, "Product B")]);
        first.blocks[0].whole_record = true;
        let mut second = first.clone();
        second.captured_at.second = (second.captured_at.second + 1) % 60;
        second.blocks[0].kind = BlockKind::Paragraph;
        second.blocks[0].whole_record = false;
        let quote = |captured: &fastbrowse_core::page::Capture| {
            let page = Page::new(captured);
            let block = &captured.blocks[0];
            evidence(&page, block, block.start, block.end)
        };
        let first_quote = quote(&first);
        let second_quote = quote(&second);
        let mut notes = Notes::default();
        notes.remember_capture(&first, 0);
        notes.remember_capture(&second, 0);
        assert_eq!(notes.source_kind(&first_quote), Some(BlockKind::ListItem));
        assert_eq!(notes.source_kind(&second_quote), Some(BlockKind::Paragraph));
        assert!(notes.whole_record(&first_quote));
        assert!(!notes.whole_record(&second_quote));
        let mut download = first.clone();
        download.blocks[0].source_url = Some("https://files.example.test/products.csv".into());
        let download_quote = quote(&download);
        notes.remember_capture(&download, 0);
        assert_eq!(notes.source_kind(&download_quote), Some(BlockKind::ListItem));
        assert!(notes.whole_record(&download_quote));
        let mut other_page = first_quote.clone();
        other_page.url.push_str("/other");
        assert_eq!(notes.source_kind(&other_page), None);
        assert!(!notes.whole_record(&other_page));
        // A list item that is only a link names a record elsewhere, as "Shop A" on a page of shops did.
        let mut linked = capture(&[(BlockKind::ListItem, "Shop A")]);
        let block = &linked.blocks[0];
        linked.blocks[0].links = vec![fastbrowse_core::models::Link {
            text: "Shop A".into(),
            start: block.start,
            end: block.end,
            href: "https://shop.example.test/a".into(),
        }];
        notes.remember_capture(&linked, 0);
        assert_eq!(notes.source_kind(&quote(&linked)), Some(BlockKind::Link));
    }

    #[test]
    fn membership_context_is_its_own_pages_labels_and_uncited_fields() {
        use crate::memory::Fact;
        use fastbrowse_core::models::FactReader;

        let fact = |page: &str, quote: &str, start: usize| {
            let evidence: Evidence = serde_json::from_value(json!({
                "source_id": "s1", "url": page, "frame_id": null,
                "captured_at": "2026-01-01T00:00:00Z", "capture_sha256": page,
                "start": start, "end": start + quote.chars().count(), "quote": quote,
                "heading_path": ["Product", "Offer"],
            }))
            .unwrap();
            Fact::read(quote, evidence, FactReader::Code)
        };
        let mut old = fact("https://b.test", "Expired offer", 40);
        old.evidence.as_mut().unwrap().capture_sha256 = "before".into();
        let mut notes = Notes::new([
            fact("https://a.test", "Current offer", 0),
            fact("https://b.test", "Current offer", 0),
            fact("https://b.test", "25", 20),
            old,
        ]);
        notes.supersede("https://b.test", "https://b.test", "Current offer 25");
        // Each page's notes are judged beside that page's labels alone.
        let state = membership_state("Compare current offers", &notes, &address("https://b.test"));
        assert_eq!(state["task"], "Compare current offers");
        let context = state["labels_on_the_page"].as_array().unwrap();
        let quotes: Vec<_> = context.iter().map(|note| note["text"].as_str().unwrap()).collect();
        assert_eq!(quotes, ["Current offer", "25"]);
        assert!(context.iter().all(|note| note["page"] == "https://b.test"));
        assert_eq!(context[1]["headings"], json!(["Product", "Offer"]));
        let state = membership_state("Compare current offers", &notes, &address("https://a.test"));
        assert_eq!(state["labels_on_the_page"].as_array().unwrap().len(), 1);
    }

    /// A later done quotes passages of a page already read whole. Added to the page's labels, each changed what every
    /// note's question was asked beside, so the run asked Jev about every note again (#1771).
    #[tokio::test]
    async fn a_passage_quoted_from_a_note_already_read_asks_no_other_note_again() {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::models::FactReader;

        let mut captured = capture(&[
            (BlockKind::Record, "Gallery image 1 of the addon"),
            (BlockKind::Paragraph, "Images 1. Uploaded by Ann."),
        ]);
        captured.blocks[0].whole_record = true;
        let page = Page::new(&captured);
        let read = |quoted: &[(usize, i64)]| {
            let whole = captured.blocks.iter().map(|block| (block, block.end));
            let parts = quoted.iter().map(|&(block, chars)| {
                let block = &captured.blocks[block];
                (block, block.start + chars)
            });
            let facts: Vec<_> = whole
                .chain(parts)
                .map(|(block, end)| {
                    let quote = evidence(&page, block, block.start, end);
                    Fact::read(&quote.quote.clone(), quote, FactReader::Code)
                })
                .collect();
            let mut notes = Notes::new(facts);
            notes.remember_capture(&captured, 0);
            notes
        };
        let jev = Members::default();
        let tokens = jev.profile().fit(None).tokens;
        let task = "How many images does its Gallery hold?";
        let tally = image_count("1", None);
        let claims = [(0, &tally, "The Gallery holds 1 image", &[][..])];
        crate::batches::knowing(Default::default(), async {
            work(&jev, &ReadsGroups(&[]), task, &claims, &read(&[]), &tokens, None).await.unwrap();
            assert_eq!(jev.0.lock().unwrap().len(), 2, "one question per note");
            // "Gallery" off the record and "Images 1" off the paragraph.
            let quoted = read(&[(0, 7), (1, 8)]);
            work(&jev, &ReadsGroups(&[]), task, &claims, &quoted, &tokens, None).await.unwrap();
            let asked = jev.0.lock().unwrap().clone();
            assert_eq!(asked.len(), 4, "only the two passages are new: {asked:?}");
        })
        .await;
    }

    /// Two PyPI responses read whole were thousands of notes, and every membership question was sent beside all of
    /// them: no question fit one request, and the tally was left unworked. A page of records is counted with each
    /// question beside its own page's labels.
    #[tokio::test]
    async fn a_page_of_records_too_large_to_send_whole_is_counted() {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::decision::{Evaluation, NoulAnswer};
        use fastbrowse_core::models::FactReader;

        struct Counting(i64);
        impl DecisionClient for Counting {
            fn evaluate<'a>(
                &'a self,
                state: &'a serde_json::Value,
                questions: &'a IndexMap<String, Question>,
            ) -> fastbrowse_core::BoxFuture<'a, std::result::Result<Evaluation, fastbrowse_core::decision::DecisionError>>
            {
                assert!(text::len(&dumps(state)) as i64 <= self.0, "a request beside every note was sent");
                let answers = questions
                    .iter()
                    .map(|(key, question)| {
                        let Question::Noul(noul) = question else { panic!("a count asks membership") };
                        let probability = if noul.instructions.contains("filename") { 1.0 } else { 0.0 };
                        (key.clone(), Answer::Noul(NoulAnswer { kind: Default::default(), probability }))
                    })
                    .collect();
                Box::pin(async move {
                    Ok(Evaluation {
                        model: "test".into(),
                        answers,
                        input_tokens: 1,
                        cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                        requests: 1,
                    })
                })
            }
            fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
                fastbrowse_core::decision::DecisionProfile::jev()
            }
        }

        let files: Vec<String> = (0..800)
            .map(|n| {
                format!("filename: pkg-0.{n}.tar.gz\nupload_time: 2026-01-01T00:00:{:02}\nsize: {}", n % 60, 1000 + n)
            })
            .collect();
        let mut parts = vec![(BlockKind::Paragraph, "version: 0.399")];
        parts.extend(files.iter().map(|file| (BlockKind::Record, file.as_str())));
        let mut captured = capture(&parts);
        for block in &mut captured.blocks[1..] {
            block.whole_record = true;
        }
        let page = Page::new(&captured);
        let facts = captured.blocks.iter().map(|block| {
            let quote = evidence(&page, block, block.start, block.end);
            Fact::read(&quote.quote.clone(), quote, FactReader::Code)
        });
        let mut notes = Notes::new(facts.collect::<Vec<_>>());
        notes.remember_capture(&captured, 0);
        let every = text::len(&dumps(
            &json!({"task": "", "notes": captured.blocks.iter().map(|b| page.slice(b.start, b.end)).collect::<Vec<_>>()}),
        ));
        let tokens = Counting(0).profile().fit(None).tokens;
        let limit = tokens.input_chars(&[""]);
        assert!(every as i64 > limit, "the records together fit one request: {every} of {limit}");
        let tally = Tally {
            op: Op::Count,
            of: "release file".into(),
            scope: None,
            field: None,
            rank: None,
            by: None,
            group: None,
            written: "1".into(),
        };
        let worked = work(
            &Counting(limit),
            &ReadsGroups(&[]),
            "How many release files are there?",
            &[(0, &tally, "1", &[])],
            &notes,
            &tokens,
            None,
        )
        .await
        .unwrap();
        assert_eq!(worked[&0].as_ref().unwrap().value, "800");
    }

    /// A count of quotes asked whether the footer "Made with love by Zyte" was one, beside a cited quote, and Jev said
    /// yes at 0.6: nothing it was shown said the cited quote was one of the items the page repeats and the footer was
    /// not, though the capture knew. The footer had no author, so the count by author was left unworked.
    #[tokio::test]
    async fn a_count_shows_which_notes_are_whole_records() {
        use std::sync::Mutex;

        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::decision::{Evaluation, NoulAnswer};
        use fastbrowse_core::models::FactReader;

        #[derive(Default)]
        struct Asked(Mutex<Vec<String>>);
        impl DecisionClient for Asked {
            fn evaluate<'a>(
                &'a self,
                _state: &'a serde_json::Value,
                questions: &'a IndexMap<String, Question>,
            ) -> fastbrowse_core::BoxFuture<'a, std::result::Result<Evaluation, fastbrowse_core::decision::DecisionError>>
            {
                let answers = questions
                    .iter()
                    .map(|(key, question)| {
                        let Question::Noul(noul) = question else { panic!("a count asks membership") };
                        self.0.lock().unwrap().push(noul.instructions.to_string());
                        (key.clone(), Answer::Noul(NoulAnswer { kind: Default::default(), probability: 1.0 }))
                    })
                    .collect();
                Box::pin(async move {
                    Ok(Evaluation {
                        model: "test".into(),
                        answers,
                        input_tokens: 1,
                        cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                        requests: 1,
                    })
                })
            }
            fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
                fastbrowse_core::decision::DecisionProfile::jev()
            }
        }

        let mut captured = capture(&[
            (BlockKind::Heading, "Ada"),
            (BlockKind::Record, "\"Choices\" by Ada (about)"),
            (BlockKind::Paragraph, "Made by Zyte"),
        ]);
        captured.blocks[1].whole_record = true;
        let page = Page::new(&captured);
        let facts = captured.blocks.iter().map(|block| {
            let quote = evidence(&page, block, block.start, block.end);
            Fact::read(&quote.quote.clone(), quote, FactReader::Code)
        });
        let mut notes = Notes::new(facts.collect::<Vec<_>>());
        notes.remember_capture(&captured, 0);
        let found = candidates(&notes, Repeats::Dropped);
        let cited = vec![found[0].id.clone(), found[1].id.clone()];
        let tally = Tally {
            op: Op::Count,
            of: "quote".into(),
            scope: None,
            field: None,
            rank: None,
            by: None,
            group: None,
            written: "1".into(),
        };
        let jev = Asked::default();
        let tokens = jev.profile().fit(None).tokens;
        let claims = [(0, &tally, "1", cited.as_slice())];
        work(&jev, &ReadsGroups(&[]), "How many quotes?", &claims, &notes, &tokens, None).await.unwrap();
        let asked = jev.0.into_inner().unwrap();
        let note = |question: &str| -> serde_json::Value {
            serde_json::from_str(question.rsplit_once(" Note: ").unwrap().1).unwrap()
        };
        let question = |quote: &str| {
            let found = asked.iter().find(|question| note(question)["text"] == quote);
            found.unwrap_or_else(|| panic!("no question about {quote}: {asked:?}"))
        };
        let footer = question("Made by Zyte");
        assert_eq!(note(footer).get("whole_record"), None);
        assert!(
            footer.contains("\"whole_record\": true}. A note is one only"),
            "the cited example is marked: {footer}"
        );
        assert!(footer.contains("whole_record true proves"), "{footer}");
        let record = question("\"Choices\" by Ada (about)");
        assert_eq!(note(record)["whole_record"], true);
    }

    #[test]
    fn a_comma_separated_line_offers_each_cell_as_well_as_the_grouped_number() {
        assert_eq!(super::numbers("reference,item,total\nA-1001,Blue Kettle,34.50"), ["1001", "34.50"]);
        assert_eq!(super::numbers("invoice,amount\nINV-01,120.00"), ["01,120.00", "01", "120.00"]);
        assert_eq!(super::numbers("Total: $1,234.50"), ["$1,234.50", "$1", "234.50"]);
    }

    #[test]
    fn a_date_is_offered_whole_and_ordered_by_its_day() {
        let quote = "Released: May 14, 2026 (2026-05-14T19:25:26+0000)";
        assert_eq!(super::numbers(quote), ["May 14, 2026", "2026", "2026-05-14", "25", "26", "0000"]);
        assert_eq!(super::numbers("6 Dec. 2024, 3 files"), ["6 Dec. 2024", "2024", "3"]);
        let [later, earlier] = ["2026-05-14", "December 16, 2024"].map(|date| amount(date).unwrap());
        assert!(later.kind == Kind::Date && earlier.kind == Kind::Date && later.value > earlier.value);
        assert_eq!(amount("May 14, 2026").unwrap().value, later.value);
        assert_eq!(amount("2026-13-01"), None, "no thirteenth month");
        assert!(super::dates("2025-02-31 and February 29, 2025").is_empty(), "no day the month lacks");
        assert_eq!(super::dates("2024-02-29 and 29 Feb 2000").len(), 2, "a leap year's 29 February");
        assert!(super::dates("1900-02-29").is_empty(), "a century not divisible by 400 is no leap year");
        assert_eq!(super::numbers("Mayday 14, 2026"), ["2026", "14"], "a month is a whole word");
    }

    #[test]
    fn a_numeric_data_value_states_the_amount_it_equals_and_no_other() {
        assert!(states_value(&json!(0.00000001), "$0.00000001"));
        assert!(states_value(&json!(476), "$476"));
        assert!(!states_value(&json!(0.00000002), "$0.00000001"));
        assert!(!states_value(&json!(489), "$476"));
    }

    #[test]
    fn amounts_keep_their_sign_and_places() {
        let found = amount("£10.69").unwrap();
        assert_eq!((found.value, found.places, found.unit.as_deref()), (10.69, 2, Some("£")));
        assert_eq!(amount("1,234").unwrap().value, 1234.0);
        assert_eq!(amount("GBP 84.99").unwrap().value, 84.99);
        assert_eq!(amount("GBP 84.99").unwrap().unit.as_deref(), Some("GBP"));
        assert_eq!(amount("Galaxy S20 Ultra"), None, "a name with a model number is not a number");
        assert_eq!(amount("Pixel 2"), None);
        let (a, b) = (amount("£1.5").unwrap(), amount("£2.25").unwrap());
        assert_eq!(total(&[&a, &b]), "£3.75");
        assert_eq!(total(&[&amount("GBP 1.5").unwrap(), &amount("GBP 2.25").unwrap()]), "GBP 3.75");
    }

    #[test]
    fn a_worked_amount_carries_a_sign_only_when_the_claim_writes_one_in_its_value() {
        assert_eq!(as_written("$251.00", "251.00"), "251.00", "the claim writes the sign before its value");
        assert_eq!(as_written("$251.00", "$251"), "$251.00");
        assert_eq!(as_written("3.5", "3"), "3.5");
        assert_eq!(as_written("84.99", "GBP 84.99"), "GBP 84.99", "the claim's currency code stays");
        assert_eq!(as_written("£12.00", "£12"), "£12.00");
        assert_eq!(as_written("GBP -1009", "GBP -23"), "GBP -1009");
        assert_eq!(as_written("£1009", "£-23"), "£1009");
    }

    #[test]
    fn a_line_inside_a_counted_card_is_not_counted_again() {
        let note = |capture: &str, start, end| Candidate {
            id: String::new(),
            quote: String::new(),
            note: json!({}),
            span: (capture.into(), start, end),
            literal: true,
            whole_record: false,
            source_kind: None,
            controls: Arc::default(),
            occurrence: 0,
            page: String::new(),
        };
        let found = [note("a", 0, 50), note("a", 0, 20), note("b", 0, 20), note("a", 60, 90)];
        assert_eq!(whole(vec![0, 1, 2, 3], &found), [0, 2, 3], "only the line inside card 0 on its capture goes");
        assert_eq!(whole(vec![1, 3], &found), [1, 3], "a line whose card is not a member still counts");
    }

    /// Reads every listed record's group as `reads` gives it by the record's id.
    struct FieldSupport(bool);
    impl DecisionClient for FieldSupport {
        fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
            FirstField.profile()
        }
        fn evaluate<'a>(
            &'a self,
            state: &'a serde_json::Value,
            questions: &'a IndexMap<String, Question>,
        ) -> fastbrowse_core::BoxFuture<
            'a,
            std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
        > {
            use fastbrowse_core::decision::{Evaluation, NoulAnswer};
            // The task says what the field means on these pages; without it a shop's page heading was a coin flip.
            assert_eq!(state["task"], "Which shop is cheaper? Tell me its name.", "{state}");
            if questions.keys().all(|key| key.starts_with('w')) {
                return FirstField.evaluate(state, questions);
            }
            let answers = questions
                .iter()
                .map(|(key, question)| {
                    let Question::Noul(question) = question else { panic!("field support only") };
                    assert!(question.instructions.contains("Code selected this record by comparing"));
                    assert!(question.instructions.contains(state["record_kind"].as_str().unwrap()));
                    assert!(question.instructions.contains(state["compared_field"].as_str().unwrap()));
                    assert!(question.instructions.contains("not whether that field alone answers the task"));
                    assert!(question.instructions.contains("exactly this record"));
                    assert!(question.instructions.contains("The record includes its captured headings as well as its text"));
                    assert!(question.instructions.contains("A heading that names the record can state its requested field even when the quote states only a different field"));
                    (
                        key.clone(),
                        Answer::Noul(NoulAnswer {
                            kind: Default::default(),
                            probability: if self.0 { 1.0 } else { 0.0 },
                        }),
                    )
                })
                .collect();
            Box::pin(async move {
                Ok(Evaluation {
                    model: "test".into(),
                    answers,
                    input_tokens: 1,
                    cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                    requests: 1,
                })
            })
        }
    }

    #[tokio::test]
    async fn large_winner_ties_fit_batches_and_keep_conflicting_matches_separate() {
        struct BoundedIdentity {
            mode: &'static str,
            questions: std::sync::atomic::AtomicUsize,
        }
        impl DecisionClient for BoundedIdentity {
            fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
                let mut profile = FirstField.profile();
                profile.max_choice_options = 4;
                profile.max_questions = Some(2);
                profile
            }
            fn evaluate<'a>(
                &'a self,
                state: &'a serde_json::Value,
                questions: &'a IndexMap<String, Question>,
            ) -> BoxFuture<
                'a,
                std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
            > {
                use fastbrowse_core::decision::{ChoiceAnswer, ChoiceTag, Evaluation};
                assert!(questions.len() <= 2);
                self.questions.fetch_add(questions.len(), std::sync::atomic::Ordering::Relaxed);
                let written: Vec<_> = questions.values().map(Dump::dump_json).collect();
                let tokens = self.profile().fit(None).tokens;
                assert!(dumps(state).chars().count() as i64 <= tokens.input_chars(&written));
                let answers = questions
                    .iter()
                    .filter(|_| self.mode != "missing")
                    .map(|(key, question)| {
                        let Question::Choice(choice) = question else { panic!("identity asks choices") };
                        assert!(choice.criteria.len() <= 4);
                        let selected = if self.mode == "invalid" {
                            "invalid".into()
                        } else if self.mode == "conflicting" && key.starts_with("w29c") {
                            choice.criteria.keys().find(|key| key.starts_with('m')).unwrap().clone()
                        } else {
                            NO_VALUE.into()
                        };
                        (
                            key.clone(),
                            Answer::Choice(ChoiceAnswer {
                                kind: ChoiceTag,
                                probabilities: IndexMap::from([(selected.clone(), 1.0)]),
                                choice: selected,
                                confidence: 1.0,
                            }),
                        )
                    })
                    .collect();
                Box::pin(async move {
                    Ok(Evaluation {
                        model: "fixture".into(),
                        answers,
                        input_tokens: 1,
                        cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                        requests: 1,
                    })
                })
            }
        }
        let notes = amount_notes(&["$0.00"; 30]);
        let found = candidates(&notes, Repeats::Kept);
        let records: Vec<_> = found.iter().map(|note| vec![note.id.clone()]).collect();
        for mode in ["distinct", "conflicting", "missing", "invalid"] {
            let jev = BoundedIdentity { mode, questions: std::sync::atomic::AtomicUsize::new(0) };
            let result = distinct_winners(
                &jev,
                "Name the cheapest products",
                "product",
                records.clone(),
                &found,
                &jev.profile().fit(None).tokens,
                None,
            )
            .await
            .unwrap();
            assert_eq!(result, (mode != "invalid").then(|| records.clone()));
            assert_eq!(jev.questions.load(std::sync::atomic::Ordering::Relaxed), 155);
        }
    }

    /// A value the run typed into an editable note stays a candidate, marked so the decision model judges whether the
    /// task's own input belongs in the tally (#1481).
    #[test]
    fn a_note_the_run_typed_is_offered_and_marked() {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::models::{FactReader, SourceControl};
        use fastbrowse_core::page::BlockKind;

        let mut captured =
            capture(&[(BlockKind::Paragraph, "Item A £10"), (BlockKind::Paragraph, "Notes: Item B £99")]);
        captured.blocks[1].control_context = Some(SourceControl {
            role: "textarea".into(),
            label: "Notes".into(),
            context: None,
            document: Some("doc-1".into()),
            held: vec![fastbrowse_core::models::Held { element: "main:7".into(), value: "Item B £99".into() }],
        });
        let page = Page::new(&captured);
        let note = |index: usize| {
            let block = &captured.blocks[index];
            Fact::read("note", evidence(&page, block, block.start, block.end), FactReader::Code)
        };
        let mut notes = Notes::new([note(0), note(1)]);
        notes.remember_capture(&captured, 1);
        assert_eq!(candidates(&notes, Repeats::Dropped).len(), 2);
        notes.remember_typing(1, "doc-1", "main:7", "Item B £99");
        let found = candidates(&notes, Repeats::Dropped);
        assert_eq!(found.len(), 2);
        assert!(found[0].note.get("typed_by_step").is_none());
        assert_eq!(found[1].note["typed_by_step"], 1);
        assert!(typed_rule(&found[0].note).is_empty());
        assert!(typed_rule(&found[1].note).contains("typed_by_step N holds text that step N of this run typed"));
    }

    /// A typed draft and an identical published listing are independent evidence: dedup keeps both, marked apart.
    #[test]
    fn a_typed_note_and_an_identical_untyped_note_are_both_candidates() {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::models::{FactReader, Held, SourceControl};
        use fastbrowse_core::page::BlockKind;

        let mut draft = capture(&[(BlockKind::Paragraph, "Price: $25"), (BlockKind::Paragraph, "Price: $25")]);
        draft.blocks[0].control_context = Some(SourceControl {
            role: "editable".into(),
            label: String::new(),
            context: None,
            document: Some("doc-1".into()),
            held: vec![Held { element: "main:7".into(), value: "Price: $25".into() }],
        });
        let published = capture(&[(BlockKind::Paragraph, "Listing"), (BlockKind::Paragraph, "Price: $25")]);
        let mut notes = Notes::default();
        for (captured, index) in [(&draft, 0), (&draft, 1), (&published, 1)] {
            let page = Page::new(captured);
            let block = &captured.blocks[index];
            notes.add(Fact::read("note", evidence(&page, block, block.start, block.end), FactReader::Code));
            notes.remember_capture(captured, 1);
        }
        notes.remember_typing(1, "doc-1", "main:7", "Price: $25");
        let found = candidates(&notes, Repeats::Dropped);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].note["typed_by_step"], 1);
        assert!(found[1].note.get("typed_by_step").is_none());
        assert_eq!(found[1].occurrence, 0);
        let all = candidates(&notes, Repeats::Kept);
        assert_eq!(all.iter().map(|note| note.occurrence).collect::<Vec<_>>(), [0, 0, 0]);
    }

    /// Two fills of one value leave one draft: the same typed reading is not counted twice for being typed again.
    #[test]
    fn a_value_typed_twice_is_one_candidate() {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::models::{FactReader, Held, SourceControl};
        use fastbrowse_core::page::BlockKind;

        let mut notes = Notes::default();
        for step in [1, 2] {
            let visit = format!("Visit {step}");
            let mut draft = capture(&[(BlockKind::Paragraph, visit.as_str()), (BlockKind::Paragraph, "Price: $25")]);
            draft.blocks[1].control_context = Some(SourceControl {
                role: "editable".into(),
                label: String::new(),
                context: None,
                document: Some("doc-1".into()),
                held: vec![Held { element: "main:7".into(), value: "Price: $25".into() }],
            });
            let page = Page::new(&draft);
            let block = &draft.blocks[1];
            notes.add(Fact::read("note", evidence(&page, block, block.start, block.end), FactReader::Code));
            notes.remember_capture(&draft, step);
            notes.remember_typing(step, "doc-1", "main:7", "Price: $25");
        }
        assert_eq!(candidates(&notes, Repeats::Dropped).len(), 1);
    }

    #[tokio::test]
    async fn literal_winner_notes_of_one_record_fill_one_slot() {
        use crate::memory::Fact;
        use fastbrowse_core::models::FactReader;

        struct WinnerSupport {
            same: bool,
            identities: std::sync::atomic::AtomicUsize,
        }
        impl DecisionClient for WinnerSupport {
            fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
                FirstField.profile()
            }
            fn evaluate<'a>(
                &'a self,
                state: &'a serde_json::Value,
                questions: &'a IndexMap<String, Question>,
            ) -> BoxFuture<
                'a,
                std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
            > {
                Box::pin(async move {
                    if questions.keys().all(|key| key.starts_with('w')) {
                        self.identities.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        assert_eq!(state["of"], "record");
                        PypiPages { same: self.same }.evaluate(state, questions).await
                    } else if questions.keys().all(|key| key.starts_with("field")) {
                        FieldSupport(true).evaluate(state, questions).await
                    } else {
                        FirstField.evaluate(state, questions).await
                    }
                })
            }
        }

        struct OriginalReads<'a> {
            reads: ReadsGroups<'a>,
            request: std::sync::Mutex<String>,
        }
        impl LLMClient for OriginalReads<'_> {
            fn generate_value<'a>(
                &'a self,
                purpose: LLMPurpose,
                messages: &'a [Message],
                schema: &'a dyn ResponseSchema,
                ledger: Option<&'a Ledger>,
            ) -> BoxFuture<'a, std::result::Result<Generation<serde_json::Value>, LLMError>> {
                *self.request.lock().unwrap() = serde_json::to_string(messages).unwrap();
                self.reads.generate_value(purpose, messages, schema, ledger)
            }
        }
        let mut original_requests = HashMap::new();
        for (separate_pages, same) in [(false, true), (true, true), (false, false), (true, false)] {
            let facts: Vec<_> = ["Winner A £210", "Winner A costs £210", "The price of Winner A is £210"]
                .iter()
                .enumerate()
                .map(|(index, quote)| {
                    let page = if separate_pages { index } else { 0 };
                    let quote = if !separate_pages && index == 1 { "Winner A £210" } else { quote };
                    let start = index * 100;
                    let evidence = serde_json::from_value(json!({
                        "source_id": format!("s{index}"), "url": format!("https://example.test/records?page={page}"),
                        "frame_id": null, "captured_at": "2026-01-01T00:00:00Z", "capture_sha256": "sha",
                        "start": start, "end": start + quote.len(), "quote": quote
                    }))
                    .unwrap();
                    Fact::read(quote, evidence, FactReader::Code)
                })
                .collect();
            let ids: Vec<_> = facts.iter().map(fact_id).collect();
            let notes = Notes::new(facts);
            let tally = Tally {
                op: Op::Max,
                of: "record".into(),
                scope: None,
                field: Some("price".into()),
                rank: None,
                by: None,
                group: None,
                written: "£210".into(),
            };
            let tokens = FirstField.profile().fit(None).tokens;
            let jev = WinnerSupport { same, identities: std::sync::atomic::AtomicUsize::new(0) };
            let worked = work(
                &jev,
                &ReadsGroups(&[]),
                "Which shop is cheaper? Tell me its name.",
                &[(0, &tally, "£210", &[])],
                &notes,
                &tokens,
                None,
            )
            .await
            .unwrap();
            let done = worked[&0].as_ref().unwrap();
            assert_eq!(jev.identities.load(std::sync::atomic::Ordering::Relaxed), 0);
            let expected = if same { vec![ids.clone()] } else { ids.iter().map(|id| vec![id.clone()]).collect() };
            assert_eq!(done.winner_records.len(), 3);
            assert_eq!(done.evidence_ids, ids);
            let reads: Vec<_> = ["r0", "r1", "r2"].into_iter().map(|id| (id, Some("Winner A"))).collect();
            let copier = OriginalReads { reads: ReadsGroups(&reads), request: std::sync::Mutex::new(String::new()) };
            let fields = winner_fields(
                &jev,
                &copier,
                "Which shop is cheaper? Tell me its name.",
                &tally,
                done,
                &["name".into()],
                &notes,
                &tokens,
                None,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(fields["name"], vec!["Winner A"; expected.len()].join(", "));
            let request = copier.request.into_inner().unwrap();
            if let Some(original) = original_requests.insert(separate_pages, request.clone()) {
                assert_eq!(request, original, "identity must leave the original extraction request unchanged");
            }
            assert_eq!(jev.identities.load(std::sync::atomic::Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn winner_fields_use_only_computed_winners_and_preserve_ties() {
        let facts: Vec<_> = ["Wrong record £20", "Winner A £210", "Winner B £210"].iter().enumerate().map(|(index, quote)| {
            let evidence = serde_json::from_value(json!({"source_id":format!("s{index}"),"url":"https://example.test/records","frame_id":null,"captured_at":"2026-01-01T00:00:00Z","capture_sha256":format!("sha{index}"),"start":0,"end":quote.len(),"quote":quote})).unwrap();
            crate::memory::Fact::read(quote, evidence, fastbrowse_core::models::FactReader::Code)
        }).collect();
        let ids: Vec<_> = facts.iter().map(fact_id).collect();
        let notes = Notes::new(facts);
        let tally = Tally {
            op: Op::Max,
            of: "record".into(),
            scope: None,
            field: Some("price".into()),
            rank: None,
            by: None,
            group: None,
            written: "£20".into(),
        };
        let tokens = FirstField.profile().fit(None).tokens;
        let worked = work(
            &FirstField,
            &ReadsGroups(&[]),
            "Find the highest-priced records",
            &[(0, &tally, "£20", &[])],
            &notes,
            &tokens,
            None,
        )
        .await
        .unwrap();
        let done = worked[&0].as_ref().unwrap();
        assert_eq!(done.value, "£210");
        assert_eq!(done.winner_records, vec![vec![ids[1].clone()], vec![ids[2].clone()]]);
        let fields = ["name".into()];
        let result = winner_fields(
            &FieldSupport(true),
            &ReadsGroups(&[("r0", Some("Winner A")), ("r1", Some("Winner B"))]),
            "Which shop is cheaper? Tell me its name.",
            &tally,
            done,
            &fields,
            &notes,
            &tokens,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result["name"], "Winner A, Winner B");
        for reads in
            [vec![("r0", Some("Wrong record")), ("r1", Some("Winner B"))], vec![("r0", None), ("r1", Some("Winner B"))]]
        {
            assert!(
                winner_fields(
                    &FieldSupport(true),
                    &ReadsGroups(&reads),
                    "Which shop is cheaper? Tell me its name.",
                    &tally,
                    done,
                    &fields,
                    &notes,
                    &tokens,
                    None
                )
                .await
                .unwrap()
                .is_err()
            );
        }
        let rejected = winner_fields(
            &FieldSupport(false),
            &ReadsGroups(&[("r0", Some("£210")), ("r1", Some("£210"))]),
            "Which shop is cheaper? Tell me its name.",
            &tally,
            done,
            &fields,
            &notes,
            &tokens,
            None,
        )
        .await
        .unwrap();
        // #1232: told only that the copied field was not unambiguous, the navigator answered done again over a listing
        // title cut short; the reason shows what was copied, from which text, and where the whole value is read.
        let Err(Unworked::Notes { reason, .. }) = rejected else { panic!("{rejected:?}") };
        assert!(
            reason.contains("'£210'") && reason.contains("whose text is") && reason.contains(FIELD_HELP),
            "{reason}"
        );
        let unread = winner_fields(
            &FieldSupport(true),
            &ReadsGroups(&[("r0", None), ("r1", Some("Winner B"))]),
            "Which shop is cheaper? Tell me its name.",
            &tally,
            done,
            &fields,
            &notes,
            &tokens,
            None,
        )
        .await
        .unwrap();
        let Err(Unworked::Notes { reason, .. }) = unread else { panic!("{unread:?}") };
        assert!(reason.starts_with("No 'name' could be copied from the selected 'record', whose text is"), "{reason}");
    }

    struct ReadsGroups<'a>(&'a [(&'a str, Option<&'a str>)]);

    #[test]
    fn copying_a_selected_records_name_does_not_recheck_its_kind() {
        let messages = groups_messages("name", "Samsung phone", &["r0: Galaxy S20+ - $550.00".into()]);
        assert!(messages[0].content.contains("The records have already been selected as the kind named in the field request; do not check their kind again."));
    }

    #[tokio::test]
    async fn winner_fields_can_copy_the_selected_records_captured_heading() {
        let facts: Vec<_> = [("First supplier", "Valve - GBP 18"), ("Second supplier", "Valve - GBP 25")]
            .iter()
            .enumerate()
            .map(|(index, (heading, quote))| {
                let evidence = serde_json::from_value(json!({"source_id":format!("s{index}"),"url":format!("https://example.test/supplier/{index}"),"frame_id":null,"captured_at":"2026-01-01T00:00:00Z","capture_sha256":format!("sha{index}"),"start":0,"end":quote.len(),"quote":quote,"heading_path":[heading]})).unwrap();
                crate::memory::Fact::read(quote, evidence, fastbrowse_core::models::FactReader::Code)
            })
            .collect();
        let ids: Vec<_> = facts.iter().map(fact_id).collect();
        let notes = Notes::new(facts);
        let tally = Tally {
            op: Op::Min,
            of: "supplier of the valve".into(),
            scope: None,
            field: Some("price".into()),
            rank: None,
            by: None,
            group: None,
            written: "GBP 18".into(),
        };
        let worked = Worked {
            value: "GBP 18".into(),
            evidence_ids: ids.clone(),
            winner_ids: Some(vec![ids[0].clone()]),
            winner_records: vec![vec![ids[0].clone()]],
            compared: None,
            draft: None,
        };
        let tokens = FirstField.profile().fit(None).tokens;
        for (copied, accepted) in [
            ("First supplier", true),
            ("Second supplier", false),
            ("Invented supplier", false),
            ("example.test", false),
            ("First supplier Valve", false),
        ] {
            let result = winner_fields(
                &FieldSupport(true),
                &ReadsGroups(&[("r0", Some(copied))]),
                "Which shop is cheaper? Tell me its name.",
                &tally,
                &worked,
                &["supplier name".into()],
                &notes,
                &tokens,
                None,
            )
            .await
            .unwrap();
            assert_eq!(result.is_ok(), accepted, "{copied}: {result:?}");
        }
    }

    /// A captured failing run: asked for the 'title' of a card reading "Agnostic: A Spirited Manifesto, price,
    /// stock", the reader answered null in 7 of 40 identical requests, taking the missing "title:" label for a
    /// missing title, and one null left the whole field unread. Null is for a record whose text holds no value of the
    /// field, never for a value its quote does not label.
    #[test]
    fn the_reader_is_told_null_means_no_value_not_no_label() {
        let card = json!({"parts": [{"text": "Agnostic: A Spirited Manifesto\n\n\u{a3}12.51\n\nIn stock", "headings": ["Nonfiction"]}]});
        let [system, user] = groups_messages("title", "five-star-rated book", &[format!("r0: {}", dumps(&card))]);
        let system = format!("{system:?}");
        assert!(
            system.contains("null only when no text in either is that field's value, however it is labelled"),
            "{system}"
        );
        assert!(!system.contains("or give null when neither states one"), "{system}");
        // The field is the claim's word, not the page's: the run that failed 4 of 8 asked for a `name` of cards that
        // say `title:` or nothing, and the reader answered null for it about one request in five (10 of 40, against 0
        // of 40 for `title`).
        // As its own paragraph: tacked onto the sentence before it, the same words left `name` null for 20 of 60
        // requests on the "Disrupted" card, against 0 of 60 here.
        assert!(
            system.contains("\\n\\nThe field is only the claim's word for a value the record states about itself"),
            "{system}"
        );
        assert!(format!("{user:?}").contains("Agnostic: A Spirited Manifesto"));
    }

    impl LLMClient for ReadsGroups<'_> {
        fn generate_value<'a>(
            &'a self,
            purpose: LLMPurpose,
            _: &'a [Message],
            schema: &'a dyn ResponseSchema,
            _: Option<&'a Ledger>,
        ) -> BoxFuture<'a, std::result::Result<Generation<serde_json::Value>, LLMError>> {
            assert_eq!(purpose, LLMPurpose::Groups);
            let records: Vec<serde_json::Value> = self
                .0
                .iter()
                .map(|(record, text)| {
                    let mut value = json!({"record": record, "text": text});
                    if schema.json_schema().get("$defs").and_then(serde_json::Value::as_object).is_some_and(|defs| {
                        defs.values().any(|definition| {
                            definition.get("properties").and_then(|properties| properties.get("heading")).is_some()
                        })
                    }) {
                        value["heading"] = serde_json::Value::Null;
                    }
                    value
                })
                .collect();
            Box::pin(async move {
                let data = schema.validate_json(&json!({"records": records}).to_string()).map_err(LLMError::schema)?;
                let mut cost = CostLine::new(CostComponent::Llm, CostBasis::Estimated, Some(0.001));
                cost.purpose = Some(purpose);
                cost.physical_requests = Some(1);
                Ok(Generation { data, cost })
            })
        }
    }

    struct FirstField;

    impl DecisionClient for FirstField {
        fn evaluate<'a>(
            &'a self,
            _: &'a serde_json::Value,
            questions: &'a IndexMap<String, Question>,
        ) -> fastbrowse_core::BoxFuture<
            'a,
            std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
        > {
            use fastbrowse_core::decision::{ChoiceAnswer, ChoiceTag, Evaluation};
            let answers = questions
                .iter()
                .map(|(key, question)| {
                    let Question::Choice(choice) = question else { panic!("only field choices expected") };
                    // Each release is its own record, so no note without a price repeats one with it.
                    let selected = if choice.instructions.contains("Which of these notes holds the record") {
                        NO_VALUE
                    } else if choice.instructions.contains("or its 'price'?") {
                        choice
                            .criteria
                            .iter()
                            .find(|(_, value)| value.as_str().is_some_and(|value| value.starts_with("'£")))
                            .map(|(key, _)| key.as_str())
                            .unwrap_or(NO_VALUE)
                    } else {
                        assert!(choice.criteria.contains_key("n0"));
                        "n0"
                    };
                    (
                        key.clone(),
                        Answer::Choice(ChoiceAnswer {
                            kind: ChoiceTag,
                            choice: selected.into(),
                            probabilities: IndexMap::from([(selected.into(), 1.0)]),
                            confidence: 1.0,
                        }),
                    )
                })
                .collect();
            Box::pin(async move {
                Ok(Evaluation {
                    model: "fixture".into(),
                    answers,
                    input_tokens: 1,
                    cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                    requests: 1,
                })
            })
        }
        fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
            fastbrowse_core::decision::DecisionProfile::jev()
        }
    }

    /// Answers as Jev did on pypi-newer (#977): a release line's first date is its latest release, the maintainers card
    /// is one whole package with no date, and that card is or is not the package its page's release line gives.
    struct PypiPages {
        same: bool,
    }

    impl DecisionClient for PypiPages {
        fn evaluate<'a>(
            &'a self,
            _: &'a serde_json::Value,
            questions: &'a IndexMap<String, Question>,
        ) -> fastbrowse_core::BoxFuture<
            'a,
            std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
        > {
            use fastbrowse_core::decision::{ChoiceAnswer, ChoiceTag, Evaluation};
            let answers = questions
                .iter()
                .map(|(key, question)| {
                    let Question::Choice(choice) = question else { panic!("a comparison asks choices") };
                    let selected = if choice.instructions.contains("Which of these notes holds the record") {
                        if key.starts_with('w') {
                            assert!(choice.instructions.contains("The kind of record is named by `of`"));
                            assert!(choice.instructions.contains("same individual instance"));
                            assert!(
                                choice.instructions.contains("Different identifying details mean different records")
                            );
                            assert!(
                                choice.instructions.contains("Choose none unless the notes identify the same instance")
                            );
                        }
                        let first = choice.criteria.keys().find(|key| key.starts_with('m')).cloned();
                        if self.same { first.expect("the release line is offered") } else { NO_VALUE.into() }
                    } else if choice.instructions.contains("maintainers") {
                        NO_VALUE.into()
                    } else {
                        "n0".into()
                    };
                    let answer = ChoiceAnswer {
                        kind: ChoiceTag,
                        probabilities: IndexMap::from([(selected.clone(), 1.0)]),
                        choice: selected,
                        confidence: 1.0,
                    };
                    (key.clone(), Answer::Choice(answer))
                })
                .collect();
            Box::pin(async move {
                Ok(Evaluation {
                    model: "fixture".into(),
                    answers,
                    input_tokens: 1,
                    cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                    requests: 1,
                })
            })
        }
        fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
            fastbrowse_core::decision::DecisionProfile::jev()
        }
    }

    /// Recorded on pypi-newer (#977): each project page gave its release line and its maintainers card as notes, Jev
    /// judged the card one whole package with no release date, and the correct answer, requests on May 14, 2026, was
    /// rejected as "one package but states no latest release date". The card is the package its release line gives, so
    /// the comparison stands; a card that is no record of its page with a date still has none, and is still rejected.
    #[tokio::test]
    async fn a_record_spread_over_its_page_takes_its_field_from_another_note() {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::models::FactReader;

        let mut notes = Notes::default();
        let mut ids = Vec::new();
        for (name, heading, released, maintainers) in [
            (
                "httpx",
                "httpx 0.28.1",
                "Released:\nDec 6, 2024\n(2024-12-06T15:37:21+0000)",
                "2 maintainers\nPyPI data\nData sourced directly from PyPI's database.\ncagil lovelydinosaur",
            ),
            (
                "requests",
                "Requests",
                "Released:\nMay 14, 2026\n(2026-05-14T19:25:26+0000)",
                "3 maintainers\nPyPI data\nData sourced directly from PyPI's database.\ngraffatcolmingov Lukasa nateprewitt",
            ),
        ] {
            let mut captured = capture(&[(BlockKind::ListItem, released), (BlockKind::Record, maintainers)]);
            captured.url = format!("https://pypi.org/project/{name}/");
            captured.sha256.push_str(name);
            captured.blocks[0].heading_path = vec![heading.into(), "Key dates".into()];
            captured.blocks[1].heading_path = vec![heading.into()];
            captured.blocks[1].whole_record = true;
            let page = Page::new(&captured);
            for block in &captured.blocks {
                let fact = Fact::read(name, evidence(&page, block, block.start, block.end), FactReader::Code);
                ids.push(fact_id(&fact));
                notes.add(fact);
            }
            notes.remember_capture(&captured, 0);
        }
        let tally = Tally {
            op: Op::Max,
            of: "PyPI package (httpx or requests)".into(),
            scope: None,
            field: Some("latest release date".into()),
            rank: None,
            by: None,
            group: None,
            written: "May 14, 2026".into(),
        };
        let task = "Which of httpx and requests has the more recent latest release on PyPI?";
        let claims = [(0, &tally, "requests has the more recent latest release: May 14, 2026.", &[][..])];
        let tokens = FirstField.profile().fit(None).tokens;
        let worked =
            work(&PypiPages { same: true }, &ReadsGroups(&[]), task, &claims, &notes, &tokens, None).await.unwrap();
        let done = worked[&0].as_ref().unwrap();
        assert_eq!(done.value, "May 14, 2026");
        assert_eq!(done.evidence_ids, vec![ids[2].clone(), ids[3].clone()], "the card names the record it dates");
        let worked =
            work(&PypiPages { same: false }, &ReadsGroups(&[]), task, &claims, &notes, &tokens, None).await.unwrap();
        assert!(
            matches!(&worked[&0], Err(Unworked::Notes { notes, .. }) if notes == &vec![ids[1].clone()]),
            "{:?}",
            worked[&0]
        );
    }

    /// Answers a release history's version questions with the option holding a version, as the page writes it.
    struct ReadsVersions;

    impl DecisionClient for ReadsVersions {
        fn evaluate<'a>(
            &'a self,
            _: &'a serde_json::Value,
            questions: &'a IndexMap<String, Question>,
        ) -> fastbrowse_core::BoxFuture<
            'a,
            std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
        > {
            use fastbrowse_core::decision::{ChoiceAnswer, ChoiceTag, Evaluation};
            let answers = questions
                .iter()
                .map(|(key, question)| {
                    let Question::Choice(choice) = question else { panic!("a comparison asks choices") };
                    assert!(!key.starts_with("named"), "a version is a value, not a record's name");
                    let selected = if choice.instructions.contains("Which of these notes holds the record") {
                        NO_VALUE.to_string()
                    } else {
                        choice
                            .criteria
                            .iter()
                            .find(|(_, value)| value.as_str().is_some_and(|value| value.starts_with("'0.")))
                            .map_or(NO_VALUE.to_string(), |(key, _)| key.clone())
                    };
                    let answer = ChoiceAnswer {
                        kind: ChoiceTag,
                        probabilities: IndexMap::from([(selected.clone(), 1.0)]),
                        choice: selected,
                        confidence: 1.0,
                    };
                    (key.clone(), Answer::Choice(answer))
                })
                .collect();
            Box::pin(async move {
                Ok(Evaluation {
                    model: "fixture".into(),
                    answers,
                    input_tokens: 1,
                    cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                    requests: 1,
                })
            })
        }
        fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
            fastbrowse_core::decision::DecisionProfile::jev()
        }
    }

    /// Recorded on pypi-version: asked for the latest stable httpx, the driver answered '0.29.0', but each release row's
    /// field question offered only its dates and times, Jev took the 0.28.1 row's date as its version and judged the
    /// 0.29.0 row to hold none, and the claim was refused for not naming the 0.28.1 record until the driver answered
    /// 0.28.1. A version is offered whole and compared by its parts, so the claim's '0.29.0' is the computed maximum.
    #[tokio::test]
    async fn a_version_is_offered_whole_and_compared_by_its_parts() {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::models::FactReader;

        let mut captured = capture(&[
            (
                BlockKind::ListItem,
                "This release\n0.29.0 This release\n\nNov 26, 2026 (2026-11-26T15:58:35+0000) 2 release files No provenance",
            ),
            (BlockKind::ListItem, "0.28.1\n\nDec 6, 2024 (2024-12-06T15:37:21+0000) 2 release files No provenance"),
        ]);
        captured.url = "https://pypi.org/project/httpx/#history".into();
        let page = Page::new(&captured);
        let mut notes = Notes::default();
        let mut ids = Vec::new();
        for block in &captured.blocks {
            let fact = Fact::read("httpx", evidence(&page, block, block.start, block.end), FactReader::Code);
            ids.push(fact_id(&fact));
            notes.add(fact);
        }
        notes.remember_capture(&captured, 0);
        let tally = Tally {
            op: Op::Max,
            of: "httpx release".into(),
            scope: Some("stable (non-pre-release) releases".into()),
            field: Some("version".into()),
            rank: None,
            by: None,
            group: None,
            written: "0.29.0".into(),
        };
        assert!(!tally.names_record(), "a version is a value");
        let task = "What is the latest stable version of httpx on PyPI?";
        let claims = [(0, &tally, "The latest stable (non-pre-release) version of httpx is 0.29.0.", &[][..])];
        let tokens = ReadsVersions.profile().fit(None).tokens;
        let worked = work(&ReadsVersions, &ReadsGroups(&[]), task, &claims, &notes, &tokens, None).await.unwrap();
        let done = worked[&0].as_ref().unwrap();
        assert_eq!(done.value, "0.29.0");
        assert_eq!(done.evidence_ids, vec![ids[0].clone()]);
    }

    #[test]
    fn versions_order_by_their_parts() {
        assert_eq!(
            super::numbers("0.28.1\n\nDec 6, 2024 (2024-12-06T15:37:21+0000) 2 release files"),
            ["Dec 6, 2024", "2024", "2024-12-06", "0.28.1", "37", "21", "0000", "2"]
        );
        assert_eq!(super::numbers("Totals 34.50 and 1.5"), ["34.50", "1.5"], "two parts are a decimal");
        assert_eq!(super::numbers("Fixed in 2.31.0."), ["2.31.0"], "a full stop ends the version");
        let [newer, older] = ["0.10.0", "0.9.5"].map(|version| amount(version).unwrap());
        assert_eq!((newer.kind, newer.parts.as_slice()), (Kind::Version, [0, 10, 0].as_slice()));
        assert!(newer.order(&older).is_gt(), "0.10.0 is after 0.9.5");
        assert!(amount("0.29.0").unwrap().order(&amount("0.28.1").unwrap()).is_gt());
        assert_eq!(amount("httpx 0.29.0"), None, "a name with a version is a name");
    }

    /// A link "Galaxy Tab 4" was offered its '4' as the tablet's price and Jev took it at 0.55, so the cheapest-tablet
    /// minimum mixed it with '$69.99' and was refused as incompatible units, twice in three trials. The refusal names
    /// the values that differ so the driver learns which note is the odd one.
    #[tokio::test]
    async fn a_unit_refusal_names_the_values_that_differ() {
        let result = amount_tally(&["$69.99", "4", "$88.99"], Op::Min, "$69.99").await;
        let Err(Unworked::Draft(reason)) = result else { panic!("{result:?}") };
        assert!(reason.contains("incompatible units"), "{reason}");
        assert!(reason.contains("these values carry another unit or none: '4'"), "{reason}");
        assert!(!reason.contains("'$88.99'"), "{reason}");
    }

    /// A ranking of authors by their quotes was written as counts scoped to each author with a rank, refused three
    /// times in a row for "a count of one kind has no rank" without being told the form that has one.
    #[tokio::test]
    async fn a_rank_on_a_plain_count_is_refused_with_the_form_that_has_one() {
        let notes = amount_notes(&["1", "2"]);
        let tally = Tally {
            op: Op::Count,
            of: "quote".into(),
            scope: Some("by Albert Einstein".into()),
            field: None,
            rank: Some(1),
            by: None,
            group: None,
            written: "10".into(),
        };
        let claim = "Albert Einstein has 10 quotes.";
        let tokens = FirstField.profile().fit(None).tokens;
        let worked =
            work(&FirstField, &ReadsGroups(&[]), "Top authors", &[(0, &tally, claim, &[])], &notes, &tokens, None)
                .await
                .unwrap();
        let Err(Unworked::Draft(reason)) = &worked[&0] else { panic!("{:?}", worked[&0]) };
        assert!(
            reason.contains("set op count, by to the field that groups the records, group to the group"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn mixed_currency_tallies_are_unworked() {
        for op in [Op::Sum, Op::Min, Op::Max] {
            let worked = amount_tally(&["£23", "$986"], op, "£23").await;
            assert!(
                matches!(&worked, Err(Unworked::Draft(reason)) if reason.contains("incompatible units")),
                "{op:?} failed to reject incompatible currencies: {worked:?}"
            );
        }
    }

    /// Answers as Jev did on google-flights (#1575): a fare beside its flight is that flight's, and a sort tab's "from"
    /// price is the lowest stated across the flights, offered as such when the question offers it.
    struct StatesFrom;

    impl DecisionClient for StatesFrom {
        fn evaluate<'a>(
            &'a self,
            _: &'a serde_json::Value,
            questions: &'a IndexMap<String, Question>,
        ) -> fastbrowse_core::BoxFuture<
            'a,
            std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
        > {
            use fastbrowse_core::decision::{ChoiceAnswer, ChoiceTag, Evaluation};
            let answers = questions
                .iter()
                .map(|(key, question)| {
                    let Question::Choice(choice) = question else { panic!("only field choices expected") };
                    let selected = if choice.instructions.contains("Which of these notes holds the record") {
                        NO_VALUE
                    } else if choice.instructions.contains("Cheapest from") {
                        if choice.criteria.contains_key("s0") { "s0" } else { NO_RECORD }
                    } else {
                        "n0"
                    };
                    (
                        key.clone(),
                        Answer::Choice(ChoiceAnswer {
                            kind: ChoiceTag,
                            choice: selected.into(),
                            probabilities: IndexMap::from([(selected.into(), 1.0)]),
                            confidence: 1.0,
                        }),
                    )
                })
                .collect();
            Box::pin(async move {
                Ok(Evaluation {
                    model: "fixture".into(),
                    answers,
                    input_tokens: 1,
                    cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                    requests: 1,
                })
            })
        }
        fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
            fastbrowse_core::decision::DecisionProfile::jev()
        }
    }

    async fn stated_tally(
        values: &[&str],
        op: Op,
        rank: Option<u64>,
        written: &str,
    ) -> std::result::Result<Worked, Unworked> {
        let notes = amount_notes(values);
        let tally = Tally {
            op,
            of: "flight".into(),
            scope: None,
            field: Some("price".into()),
            rank,
            by: None,
            group: None,
            written: written.into(),
        };
        work(
            &StatesFrom,
            &ReadsGroups(&[]),
            "Find the cheapest flight",
            &[(0, &tally, written, &[])],
            &notes,
            &StatesFrom.profile().fit(None).tokens,
            None,
        )
        .await
        .unwrap()
        .swap_remove(&0)
        .unwrap()
    }

    #[tokio::test]
    async fn an_extreme_the_page_states_beyond_the_records_read_refuses_the_worked_one() {
        let refused = stated_tally(&["$1,087", "$1,200", "Cheapest from $864"], Op::Min, None, "$1,087").await;
        let Err(Unworked::Notes { reason, notes }) = refused else { panic!("{refused:?}") };
        assert_eq!(notes.len(), 1);
        assert!(
            reason.contains("lowest 'price'") && reason.contains("'$864'") && reason.contains("'$1,087'"),
            "{reason}"
        );

        // A stated extreme the records read reach, or a place after the first, leaves the worked value standing.
        let reached = stated_tally(&["$1,087", "$1,200", "Cheapest from $1,087"], Op::Min, None, "$1,087").await;
        assert_eq!(reached.unwrap().value, "$1,087");
        let second = stated_tally(&["$1,087", "$1,200", "Cheapest from $864"], Op::Min, Some(2), "$1,200").await;
        assert_eq!(second.unwrap().value, "$1,200");
    }

    /// Answers as Jev did on the recorded pages: a stated starting price is the extreme, unless the settings it is
    /// shown leave other flights in.
    struct StatesUnderSettings;

    impl DecisionClient for StatesUnderSettings {
        fn evaluate<'a>(
            &'a self,
            state: &'a serde_json::Value,
            questions: &'a IndexMap<String, Question>,
        ) -> fastbrowse_core::BoxFuture<
            'a,
            std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
        > {
            let widened = state["controls_on_the_page"]
                .as_array()
                .is_some_and(|controls| controls.iter().any(|control| control["checked"] == json!(false)));
            Box::pin(async move {
                let mut evaluation = StatesFrom.evaluate(state, questions).await?;
                for answer in evaluation.answers.values_mut() {
                    if let Answer::Choice(answer) = answer
                        && answer.choice == "s0"
                        && widened
                    {
                        answer.choice = NO_RECORD.into();
                    }
                }
                Ok(evaluation)
            })
        }
        fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
            StatesFrom.profile()
        }
    }

    /// A listing read with its filter checked or not, its notes cut from the capture as a run cuts them.
    fn listing(notes: &mut Notes, read: u32, filtered: bool, lines: &[&str]) {
        use crate::memory::Fact;
        use fastbrowse_core::models::FactReader;
        use fastbrowse_core::page::{Capture, Control, Observation};

        let mut start = 0;
        let blocks: Vec<_> = lines
            .iter()
            .enumerate()
            .map(|(index, line)| {
                let block = json!({"source_id": format!("s{index}"), "kind": "paragraph", "frame_id": null,
                    "start": start, "end": start + line.len()});
                start += line.len() + 2;
                block
            })
            .collect();
        let captured_at = format!("2026-01-01T00:00:0{read}Z");
        let capture: Capture = serde_json::from_value(json!({"url": "https://flights.test/", "title": "Flights",
            "captured_at": captured_at, "sha256": format!("sha{read}"), "text": lines.join("\n\n"), "blocks": blocks}))
        .unwrap();
        let observation: Observation = serde_json::from_value(json!({"url": "https://flights.test/",
            "title": "Flights", "page_key": "k", "captured_at": captured_at, "viewport_text": "", "tabs": [],
            "controls": [Control { checked: Some(filtered), ..Control::new("f", "checkbox", "Nonstop", []) }]}))
        .unwrap();
        let capture = capture.with_controls(&observation);
        for evidence in crate::retrieval::page_quotes(&capture) {
            notes.add(Fact::read(&evidence.quote.clone(), evidence, FactReader::Code));
        }
        notes.remember_capture(&capture, 0);
    }

    /// A minimum stated over every flight was taken for the lowest nonstop fare, and a correct $472 was refused: no
    /// question said which filters the page had applied (#1793).
    #[tokio::test]
    async fn a_stated_extreme_is_judged_under_the_settings_its_page_was_read_with() {
        let tally = Tally {
            op: Op::Min,
            of: "nonstop flight".into(),
            scope: None,
            field: Some("price".into()),
            rank: None,
            by: None,
            group: None,
            written: "$489".into(),
        };
        let worked = async |notes: &Notes| {
            let tokens = StatesUnderSettings.profile().fit(None).tokens;
            let claims: [(usize, &Tally, &str, &[String]); 1] = [(0, &tally, "$489", &[])];
            let task = "Find the cheapest nonstop flight";
            work(&StatesUnderSettings, &ReadsGroups(&[]), task, &claims, notes, &tokens, None)
                .await
                .unwrap()
                .swap_remove(&0)
                .unwrap()
        };
        let mut notes = Notes::default();
        listing(&mut notes, 1, false, &["Cheapest from $251", "Flight A $489"]);
        assert_eq!(worked(&notes).await.unwrap().value, "$489");

        // The same address read again with the filter on states its own minimum under its own settings.
        listing(&mut notes, 2, true, &["Cheapest from $472", "Flight B $495"]);
        let Err(Unworked::Notes { reason, .. }) = worked(&notes).await else { panic!("the stated $472 is lower") };
        assert!(reason.contains("'$472'") && !reason.contains("'$251'"), "{reason}");
    }

    /// The same words state another extreme under other settings: read first over every flight, "Cheapest from $472"
    /// was never asked about again once the filter was on. The record both readings show is still one record.
    #[tokio::test]
    async fn an_extreme_restated_under_other_settings_is_judged_under_each() {
        let tally = |op, field: Option<&str>, written: &str| Tally {
            op,
            of: "nonstop flight".into(),
            scope: None,
            field: field.map(Into::into),
            rank: None,
            by: None,
            group: None,
            written: written.into(),
        };
        let worked = async |notes: &Notes, tally: Tally| {
            let tokens = StatesUnderSettings.profile().fit(None).tokens;
            let claims: [(usize, &Tally, &str, &[String]); 1] = [(0, &tally, &tally.written, &[])];
            let task = "Find the cheapest nonstop flight";
            work(&StatesUnderSettings, &ReadsGroups(&[]), task, &claims, notes, &tokens, None)
                .await
                .unwrap()
                .swap_remove(&0)
                .unwrap()
        };
        let mut notes = Notes::default();
        let lines = ["Cheapest from $472", "Flight A $489"];
        listing(&mut notes, 1, false, &lines);
        assert_eq!(worked(&notes, tally(Op::Min, Some("price"), "$489")).await.unwrap().value, "$489");
        listing(&mut notes, 2, true, &lines);
        let refused = worked(&notes, tally(Op::Min, Some("price"), "$489")).await;
        let Err(Unworked::Notes { reason, .. }) = refused else { panic!("the filtered page states $472") };
        assert!(reason.contains("'$472'"), "{reason}");
        assert_eq!(worked(&notes, tally(Op::Sum, Some("price"), "489")).await.unwrap().evidence_ids.len(), 1);
    }

    /// Settings too large for the question to fit beside are left out, and the question does not name them.
    #[test]
    fn settings_that_leave_no_room_for_the_question_are_left_out() {
        let tally = Tally {
            op: Op::Min,
            of: "flight".into(),
            scope: None,
            field: Some("price".into()),
            rank: None,
            by: None,
            group: None,
            written: "$489".into(),
        };
        let mut notes = Notes::default();
        listing(&mut notes, 1, true, &["Cheapest from $472"]);
        let mut candidate = candidates(&notes, Repeats::Dropped).remove(0);
        let offers = ["$472".to_string()];
        let tokens = StatesFrom.profile().fit(None).tokens;
        let mut states = HashMap::from([(candidate.page.clone(), json!({"task": "t"}))]);
        let note = candidate.note.clone();
        let (key, stated) = stated_state(&mut states, &candidate, &tally, &note, &offers, &tokens);
        assert!(stated == Stated::UnderControls);
        assert_eq!(
            states[&key]["controls_on_the_page"],
            json!([{"role": "checkbox", "label": "Nonstop", "checked": true}])
        );
        let Question::Choice(question) = field_question(&tally, &note, &offers, false, stated) else { panic!() };
        assert!(question.instructions.contains("`controls_on_the_page`"), "{}", question.instructions);

        let mut vast = candidate.controls[0].clone();
        vast.label = "x".repeat(tokens.input_chars::<String>(&[]) as usize);
        candidate.controls = vec![vast].into();
        let (key, stated) = stated_state(&mut states, &candidate, &tally, &note, &offers, &tokens);
        assert!(stated == Stated::Asked);
        assert_eq!(key, candidate.page);
        let Question::Choice(question) = field_question(&tally, &note, &offers, false, stated) else { panic!() };
        assert!(!question.instructions.contains("`controls_on_the_page`"));
    }

    fn amount_notes(values: &[&str]) -> Notes {
        let facts = values.iter().enumerate().map(|(index, value)| {
            let quote = format!("Record {} {value}", char::from(b'A' + index as u8));
            let evidence = serde_json::from_value(json!({"source_id": format!("s{index}"), "url": "https://example.test/records", "frame_id": null, "captured_at": "2026-01-01T00:00:00Z", "capture_sha256": format!("sha{index}"), "start": 0, "end": quote.chars().count(), "quote": quote})).unwrap();
            crate::memory::Fact::read(&quote, evidence, fastbrowse_core::models::FactReader::Code)
        });
        Notes::new(facts)
    }

    async fn amount_tally(values: &[&str], op: Op, written: &str) -> std::result::Result<Worked, Unworked> {
        amount_tally_in_claim(values, op, written, written).await
    }

    async fn amount_tally_in_claim(
        values: &[&str],
        op: Op,
        written: &str,
        claim: &str,
    ) -> std::result::Result<Worked, Unworked> {
        let notes = amount_notes(values);
        let tally = Tally {
            op,
            of: "record".into(),
            scope: None,
            field: Some("amount".into()),
            rank: None,
            by: None,
            group: None,
            written: written.into(),
        };
        work(
            &FirstField,
            &ReadsGroups(&[]),
            "Calculate the amounts",
            &[(0, &tally, claim, &[])],
            &notes,
            &FirstField.profile().fit(None).tokens,
            None,
        )
        .await
        .unwrap()
        .swap_remove(&0)
        .unwrap()
    }

    #[tokio::test]
    async fn explicit_amount_units_survive_candidate_selection_and_arithmetic() {
        for (values, unit) in [
            (["GBP 23", "GBP 986"], "GBP "),
            (["23 GBP", "986 GBP"], "GBP "),
            (["from GBP 23", "from GBP 986"], "GBP "),
            (["FOR 23", "FOR 986"], ""),
            (["23 FOR", "986 FOR"], ""),
            (["DEM 23", "DEM 986"], "DEM "),
            (["(GBP 23)", "(GBP 986)"], "GBP "),
            (["(23 GBP)", "(986 GBP)"], "GBP "),
            (["£23", "£986"], "£"),
            (["23 £", "986 £"], "£"),
            (["23£", "986£"], "£"),
            (["23", "986"], ""),
        ] {
            for (op, expected) in [(Op::Sum, "1009"), (Op::Min, "23"), (Op::Max, "986")] {
                let written = format!("{unit}23");
                let result = amount_tally(&values, op, &written).await;
                assert_eq!(
                    result.as_ref().map(|worked| worked.value.as_str()),
                    Ok(format!("{unit}{expected}").as_str()),
                    "{values:?} {op:?}: {result:?}"
                );
            }
        }
        for values in
            [["GBP 23", "USD 986"], ["23 GBP", "986 USD"], ["23 £", "986 $"], ["23", "£986"], ["GBP 23", "986"]]
        {
            for op in [Op::Sum, Op::Min, Op::Max] {
                let result = amount_tally(&values, op, "23").await;
                assert!(
                    matches!(result, Err(Unworked::Draft(ref reason)) if reason.contains("incompatible units")),
                    "{values:?} {op:?}: {result:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn computed_amounts_cannot_be_relabelled_with_another_unit() {
        for values in [["USD 23", "USD 986"], ["23", "986"]] {
            let result = amount_tally(&values, Op::Sum, "GBP 23").await;
            assert!(
                result.as_ref().is_ok_and(|done| done.draft.as_ref().is_some_and(|reason| reason.contains("unit"))),
                "{result:?}"
            );
        }
        for written in ["23", "USD 23"] {
            let result =
                amount_tally_in_claim(&["GBP 23", "GBP 986"], Op::Sum, written, &format!("USD {written}")).await;
            assert!(
                result.as_ref().is_ok_and(|done| done.draft.as_ref().is_some_and(|reason| reason.contains("unit"))),
                "{written}: {result:?}"
            );
        }
        let result = amount_tally(&["GBP -23", "GBP -986"], Op::Sum, "GBP -23").await.unwrap();
        assert_eq!(result.value, "GBP -1009");
        // The prose around the computed part is the composer's wording and never parsed: "GBP" written
        // beside a computed "GBP 59" was rejected with a message about tally.written, and the run ended unverified.
        let result = amount_tally_in_claim(&["GBP 23", "GBP 986"], Op::Sum, "GBP 23", "GBP GBP 23").await.unwrap();
        assert_eq!(result.value, "GBP 1009");
        for values in [
            ["GBP £23", "GBP £986"],
            ["GBP£23", "GBP£986"],
            ["USD $23", "USD $986"],
            ["USD GBP 23", "USD GBP 986"],
            ["23 USD GBP", "986 USD GBP"],
            ["£$23", "£$986"],
        ] {
            assert!(amount_tally(&values, Op::Sum, "23").await.is_err(), "malformed units accepted: {values:?}");
        }
    }

    #[tokio::test]
    async fn nested_amounts_require_compatible_units_within_each_group() {
        for (values, compatible) in [
            (["GBP 23", "USD 986", "GBP 5"], false),
            (["GBP 23", "GBP 986", "USD 5"], true),
            (["23", "986", "5"], true),
        ] {
            let grouped = [
                format!("Category A {}", values[0]),
                format!("Category A {}", values[1]),
                format!("Category B {}", values[2]),
            ];
            let notes = amount_notes(&grouped.iter().map(String::as_str).collect::<Vec<_>>());
            let found = candidates(&notes, Repeats::Dropped);
            let fields = values
                .iter()
                .enumerate()
                .map(|(note, value)| ((0, note), FieldAnswer::Value((*value).into())))
                .collect();
            let tally = Tally {
                op: Op::Min,
                of: "record".into(),
                scope: None,
                field: Some("amount".into()),
                rank: None,
                by: None,
                group: None,
                written: "23".into(),
            };
            let within =
                Within { by: "category".into(), op: super::super::reduction::Extreme::Max, field: "amount".into() };
            let reads = [("r0", Some("A")), ("r1", Some("A")), ("r2", Some("B"))];
            let selected = select_records(
                &FirstField,
                &ReadsGroups(&reads),
                &HashMap::new(),
                &tally,
                0,
                &fields,
                &within,
                &[0, 1, 2],
                &found,
                &FirstField.profile().fit(None).tokens,
                None,
            )
            .await
            .unwrap();
            if compatible {
                assert_eq!(selected.unwrap(), vec![1, 2]);
            } else {
                assert!(
                    matches!(selected, Err(Unworked::Draft(ref reason)) if reason.contains("incompatible units")),
                    "{selected:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_nested_comparison_works_through_the_actual_tally_path() {
        let facts: Vec<_> = ["Release A Dec 6, 2019", "Release A Dec 6, 2024", "Release B Nov 8, 2026"].iter().enumerate().map(|(index, quote)| {
            let evidence = serde_json::from_value(json!({"source_id": format!("s{index}"), "url": "https://example.test/releases", "frame_id": null, "captured_at": "2026-01-01T00:00:00Z", "capture_sha256": format!("sha{index}"), "start": 0, "end": quote.chars().count(), "quote": quote})).unwrap();
            crate::memory::Fact::read(quote, evidence, fastbrowse_core::models::FactReader::Code)
        }).collect();
        let expected = fact_id(&facts[1]);
        let basis: Vec<_> = facts.iter().map(fact_id).collect();
        let notes = Notes::new(facts);
        let tally = Tally {
            op: Op::Min,
            of: "release".into(),
            scope: None,
            field: Some("release date".into()),
            rank: None,
            by: None,
            group: None,
            written: "2024-12-06".into(),
        };
        let selections = HashMap::from([(
            0,
            Within { by: "package".into(), op: super::super::reduction::Extreme::Max, field: "release date".into() },
        )]);
        let reads = [("r0", Some("A")), ("r1", Some("A")), ("r2", Some("B"))];
        let llm = ReadsGroups(&reads);
        let tokens = FirstField.profile().fit(None).tokens;
        let worked = work_selected(
            &FirstField,
            &llm,
            "Which package has the older latest release?",
            &[(0, &tally, "2024-12-06", &[])],
            &selections,
            &notes,
            &tokens,
            None,
        )
        .await
        .unwrap();
        let done = worked[&0].as_ref().unwrap();
        assert_eq!(done.value, "2024-12-06");
        assert_eq!(done.winner_ids, Some(vec![expected]));
        assert_eq!(done.evidence_ids, basis);
        let flat =
            work(&FirstField, &llm, "Compare release dates", &[(0, &tally, "2024-12-06", &[])], &notes, &tokens, None)
                .await
                .unwrap();
        assert_eq!(flat[&0].as_ref().unwrap().value, "Dec 6, 2019");

        let found = candidates(&notes, Repeats::Dropped);
        let mut fields = HashMap::from([
            ((0, 0), FieldAnswer::NoValue),
            ((0, 1), FieldAnswer::Value("Dec 6, 2024".into())),
            ((0, 2), FieldAnswer::Value("Nov 8, 2026".into())),
        ]);
        let state = HashMap::from([(found[0].page.clone(), json!({"task": "compare releases"}))]);
        let failure = select_records(
            &FirstField,
            &llm,
            &state,
            &tally,
            0,
            &fields,
            &selections[&0],
            &[0, 1, 2],
            &found,
            &tokens,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(failure, Err(Unworked::Notes { notes, .. }) if notes == vec![found[0].id.clone()]));
        fields.insert((0, 0), FieldAnswer::Value("12".into()));
        let failure = select_records(
            &FirstField,
            &llm,
            &state,
            &tally,
            0,
            &fields,
            &selections[&0],
            &[0, 1, 2],
            &found,
            &tokens,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(failure, Err(Unworked::Draft(reason)) if reason.contains("mixes a number and a date")));
    }

    #[tokio::test]
    async fn different_inner_fields_select_before_requiring_an_outer_value() {
        let facts: Vec<_> = ["Release A Dec 6, 2019", "Release A Dec 6, 2024 £9", "Release B Nov 8, 2026 £5"].iter().enumerate().map(|(index, quote)| {
            let evidence = serde_json::from_value(json!({"source_id": format!("s{index}"), "url": "https://example.test/releases", "frame_id": null, "captured_at": "2026-01-01T00:00:00Z", "capture_sha256": format!("sha{index}"), "start": 0, "end": quote.chars().count(), "quote": quote})).unwrap();
            crate::memory::Fact::read(quote, evidence, fastbrowse_core::models::FactReader::Code)
        }).collect();
        let expected = fact_id(&facts[1]);
        let notes = Notes::new(facts);
        let tally = Tally {
            op: Op::Max,
            of: "release".into(),
            scope: None,
            field: Some("price".into()),
            rank: None,
            by: None,
            group: None,
            written: "£9".into(),
        };
        let selections = HashMap::from([(
            0,
            Within { by: "package".into(), op: super::super::reduction::Extreme::Max, field: "release date".into() },
        )]);
        let reads = [("r0", Some("A")), ("r1", Some("A")), ("r2", Some("B"))];
        let tokens = FirstField.profile().fit(None).tokens;
        let worked = work_selected(
            &FirstField,
            &ReadsGroups(&reads),
            "Compare the prices of latest releases",
            &[(0, &tally, "£9", &[])],
            &selections,
            &notes,
            &tokens,
            None,
        )
        .await
        .unwrap();
        let done = worked[&0].as_ref().unwrap();
        assert_eq!(done.value, "£9");
        assert_eq!(done.winner_ids, Some(vec![expected]));
        assert_eq!(done.evidence_ids.len(), 3);
    }

    #[tokio::test]
    async fn grouping_records_cost_even_when_the_groups_are_unusable() {
        let found = [Candidate {
            id: String::new(),
            quote: "One by Ada".into(),
            note: json!({"text": "One by Ada"}),
            span: (String::new(), 0, 0),
            literal: true,
            whole_record: false,
            source_kind: None,
            controls: Arc::default(),
            occurrence: 0,
            page: String::new(),
        }];
        for (record, text, usable) in [("r0", Some("Ada"), true), ("r0", None, false), ("r1", Some("Ada"), false)] {
            let ledger = Ledger::new(Default::default());
            let responses = [(record, text)];
            let llm = ReadsGroups(&responses);
            let groups = read_groups(&llm, "author", "quote", &[0], &found, Some(&ledger)).await.unwrap();
            assert_eq!(groups.is_some(), usable);
            let lines = ledger.state().lines.clone();
            assert_eq!(lines.len(), 1, "a received answer is charged before its groups are checked");
            assert_eq!(lines[0].component, CostComponent::Llm);
            assert_eq!(lines[0].dollars, Some(0.001));
            assert_eq!(lines[0].purpose, Some(LLMPurpose::Groups));
            assert_eq!(lines[0].physical_requests, Some(1));
            let capped =
                Ledger::new(fastbrowse_core::models::Limits { max_dollars: Some(0.0005), ..Default::default() });
            let result = read_groups(&llm, "author", "quote", &[0], &found, Some(&capped)).await;
            assert!(matches!(result, Err(AgentError::Budget(_))));
            assert_eq!(capped.state().lines.len(), 1, "the over-budget receipt remains reportable");
        }
    }

    /// Each page's pass reserves against the receipts recorded so far, so under a dollar cap two pages asked side by
    /// side would both pass the check before either is billed.
    #[tokio::test]
    async fn capped_pages_are_asked_one_after_another() {
        use fastbrowse_core::decision::{DecisionError, DecisionProfile, Evaluation, NoulAnswer};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

        #[derive(Default)]
        struct Overlap {
            active: AtomicBool,
            overlapped: AtomicBool,
            asked: AtomicUsize,
        }
        impl DecisionClient for Overlap {
            fn evaluate<'a>(
                &'a self,
                _state: &'a serde_json::Value,
                questions: &'a IndexMap<String, Question>,
            ) -> BoxFuture<'a, std::result::Result<Evaluation, DecisionError>> {
                Box::pin(async move {
                    if self.active.swap(true, SeqCst) {
                        self.overlapped.store(true, SeqCst);
                    }
                    tokio::task::yield_now().await;
                    self.asked.fetch_add(1, SeqCst);
                    self.active.store(false, SeqCst);
                    let answers = questions
                        .keys()
                        .map(|key| {
                            (key.clone(), Answer::Noul(NoulAnswer { kind: Default::default(), probability: 1.0 }))
                        })
                        .collect();
                    Ok(Evaluation {
                        model: "test".into(),
                        answers,
                        input_tokens: 1,
                        cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                        requests: 1,
                    })
                })
            }
            fn profile(&self) -> DecisionProfile {
                DecisionProfile::jev()
            }
        }

        let states: HashMap<String, serde_json::Value> =
            ["p1", "p2"].into_iter().map(|page| (page.to_string(), json!({"page": page}))).collect();
        let questions = || -> IndexMap<String, (String, Question)> {
            ["p1", "p2"]
                .into_iter()
                .map(|page| {
                    let question = Question::Noul(NoulQuestion::new(format!("On {page}?"), None, None));
                    (format!("q-{page}"), (page.to_string(), question))
                })
                .collect()
        };
        let tokens = DecisionProfile::jev().fit(None).tokens;
        for (limits, overlaps) in [
            (fastbrowse_core::models::Limits::default(), true),
            (fastbrowse_core::models::Limits { max_jev_calls: Some(100), ..Default::default() }, true),
            (fastbrowse_core::models::Limits { max_dollars: Some(100.0), ..Default::default() }, false),
        ] {
            let jev = Overlap::default();
            let ledger = Ledger::new(limits);
            let (answered, _) = by_page(&jev, &states, questions(), &tokens, Some(&ledger)).await.unwrap();
            assert_eq!(answered.unwrap().len(), 2);
            assert_eq!(jev.asked.load(SeqCst), 2);
            assert_eq!(jev.overlapped.load(SeqCst), overlaps, "only a dollar cap makes pages wait");
        }
    }

    /// A member whose note does not state its group is a record of unknown group, so no count per group rests on the
    /// others alone: with Bo's second quote unread for its author, Ada's two would lead a count that Bo ties.
    #[tokio::test]
    async fn a_member_whose_group_is_unstated_leaves_the_tally_unworked() {
        let note = |quote: &str| Candidate {
            id: String::new(),
            quote: quote.into(),
            note: json!({"text": quote}),
            span: (String::new(), 0, 0),
            literal: true,
            whole_record: false,
            source_kind: None,
            controls: Arc::default(),
            occurrence: 0,
            page: String::new(),
        };
        let found = [note("One by Ada"), note("Two by Ada"), note("Three by Bo"), note("Four by Bo")];
        let records = [0, 1, 2, 3];
        let stated = ReadsGroups(&[("r0", Some("Ada")), ("r1", Some("Ada")), ("r2", Some("Bo")), ("r3", Some("Bo"))]);
        let groups = read_groups(&stated, "author", "quote", &records, &found, None).await.unwrap();
        assert!(groups.is_some(), "every member's group is read");
        let unstated = ReadsGroups(&[("r0", Some("Ada")), ("r1", Some("Ada")), ("r2", Some("Bo")), ("r3", None)]);
        let groups = read_groups(&unstated, "author", "quote", &records, &found, None).await.unwrap();
        assert!(groups.is_none(), "a member of unknown group leaves the tally unworked");
    }

    /// Jev applying a claim's own wording: a note is a member only when it is by the group a claim it is told of names.
    struct ByNamedGroup;

    impl DecisionClient for ByNamedGroup {
        fn evaluate<'a>(
            &'a self,
            _state: &'a serde_json::Value,
            questions: &'a IndexMap<String, Question>,
        ) -> fastbrowse_core::BoxFuture<
            'a,
            std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
        > {
            use fastbrowse_core::decision::{Evaluation, NoulAnswer};
            let answers = questions
                .iter()
                .map(|(key, question)| {
                    let Question::Noul(noul) = question else { panic!("a count asks membership") };
                    let (asked, note) = noul.instructions.split_once(" Note: ").unwrap();
                    let named =
                        ["Ada", "Bo"].into_iter().find(|name| asked.contains(&format!("'{name} wrote N quotes'")));
                    let probability =
                        if named.is_none_or(|name| note.contains(&format!("by {name}"))) { 1.0 } else { 0.0 };
                    (key.clone(), Answer::Noul(NoulAnswer { kind: Default::default(), probability }))
                })
                .collect();
            Box::pin(async move {
                Ok(Evaluation {
                    model: "test".into(),
                    answers,
                    input_tokens: 1,
                    cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                    requests: 1,
                })
            })
        }
        fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
            fastbrowse_core::decision::DecisionProfile::jev()
        }
    }

    /// The counts of one kind per group share one membership question per note, so it names no one group: told the
    /// first claim, "Ada wrote 2 quotes", Jev left Bo's quotes out, and Bo's claim was refused as a group no record has.
    #[tokio::test]
    async fn counts_per_group_judge_membership_without_one_groups_claim() {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::models::FactReader;

        let mut captured = capture(&[
            (BlockKind::Record, "One by Ada"),
            (BlockKind::Record, "Two by Ada"),
            (BlockKind::Record, "Three by Bo"),
            (BlockKind::Record, "Four by Bo"),
        ]);
        for block in &mut captured.blocks {
            block.whole_record = true;
        }
        let page = Page::new(&captured);
        let facts = captured.blocks.iter().map(|block| {
            let quote = evidence(&page, block, block.start, block.end);
            Fact::read(&quote.quote.clone(), quote, FactReader::Code)
        });
        let mut notes = Notes::new(facts.collect::<Vec<_>>());
        notes.remember_capture(&captured, 0);
        let by = |group: &str| Tally {
            op: Op::Count,
            of: "quote".into(),
            scope: None,
            field: None,
            rank: None,
            by: Some("author".into()),
            group: Some(group.into()),
            written: "2".into(),
        };
        let (ada, bo) = (by("Ada"), by("Bo"));
        let claims = [(0, &ada, "Ada wrote 2 quotes", &[][..]), (1, &bo, "Bo wrote 2 quotes", &[][..])];
        let groups = ReadsGroups(&[("r0", Some("Ada")), ("r1", Some("Ada")), ("r2", Some("Bo")), ("r3", Some("Bo"))]);
        let tokens = ByNamedGroup.profile().fit(None).tokens;
        let worked =
            work(&ByNamedGroup, &groups, "How many quotes did each author write?", &claims, &notes, &tokens, None)
                .await
                .unwrap();
        for index in [0, 1] {
            assert_eq!(worked[&index].as_ref().map(|worked| worked.value.as_str()), Ok("2"), "{:?}", worked[&index]);
        }
    }

    /// Membership questions a count sends, each one's instructions as sent.
    #[derive(Default)]
    struct Members(std::sync::Mutex<Vec<String>>);

    impl DecisionClient for Members {
        fn evaluate<'a>(
            &'a self,
            _state: &'a serde_json::Value,
            questions: &'a IndexMap<String, Question>,
        ) -> fastbrowse_core::BoxFuture<
            'a,
            std::result::Result<fastbrowse_core::decision::Evaluation, fastbrowse_core::decision::DecisionError>,
        > {
            use fastbrowse_core::decision::{Evaluation, NoulAnswer};
            let answers = questions
                .iter()
                .map(|(key, question)| {
                    let Question::Noul(noul) = question else { panic!("a count asks membership") };
                    self.0.lock().unwrap().push(noul.instructions.to_string());
                    let probability = if noul.instructions.contains("Gallery image") { 1.0 } else { 0.0 };
                    (key.clone(), Answer::Noul(NoulAnswer { kind: Default::default(), probability }))
                })
                .collect();
            Box::pin(async move {
                Ok(Evaluation {
                    model: "test".into(),
                    answers,
                    input_tokens: 1,
                    cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                    requests: 1,
                })
            })
        }
        fn profile(&self) -> fastbrowse_core::decision::DecisionProfile {
            fastbrowse_core::decision::DecisionProfile::jev()
        }
    }

    /// An addon page's notes: two gallery images read whole, and the site's logo read as a label of the page.
    fn gallery_notes(read: usize) -> Notes {
        use crate::memory::Fact;
        use crate::retrieval::chunks::evidence;
        use crate::retrieval::testing::capture;
        use crate::retrieval::text::Page;
        use fastbrowse_core::models::FactReader;

        let mut captured = capture(&[
            (BlockKind::Record, "Gallery image 1 of the addon"),
            (BlockKind::Record, "Gallery image 2 of the addon"),
            (BlockKind::Paragraph, "Site logo image"),
        ]);
        captured.blocks[0].whole_record = true;
        captured.blocks[1].whole_record = true;
        let page = Page::new(&captured);
        let facts = captured.blocks.iter().take(read).map(|block| {
            let quote = evidence(&page, block, block.start, block.end);
            Fact::read(&quote.quote.clone(), quote, FactReader::Code)
        });
        let mut notes = Notes::new(facts.collect::<Vec<_>>());
        notes.remember_capture(&captured, 0);
        notes
    }

    fn image_count(written: &str, scope: Option<&str>) -> Tally {
        Tally {
            op: Op::Count,
            of: "image".into(),
            scope: scope.map(str::to_string),
            field: None,
            rank: None,
            by: None,
            group: None,
            written: written.into(),
        }
    }

    /// Asked only whether a note was one whole 'image', Jev counted an advert, the site's logo and an avatar on an addon
    /// page whose gallery was empty, and the driver's right answer of 0 was refused (#1764). The question carries what
    /// the claim counts, with its value blanked, and the rule that the task's and the claim's scope apply.
    #[tokio::test]
    async fn a_count_asks_each_note_with_what_its_claim_counts() {
        let jev = Members::default();
        let tokens = jev.profile().fit(None).tokens;
        let tally = image_count("0", None);
        let text = "The Gallery holds 0 images";
        let claims = [(0, &tally, text, &[][..])];
        let task = "How many images does its Gallery hold?";
        work(&jev, &ReadsGroups(&[]), task, &claims, &gallery_notes(3), &tokens, None).await.unwrap();
        let asked = jev.0.into_inner().unwrap();
        assert!(!asked.is_empty());
        for question in &asked {
            assert!(question.contains("The claim counting them reads 'The Gallery holds N images'"), "{question}");
            assert!(
                question.contains("Apply the task's scope and the claim's: one its page shows outside the 'image' they count is not one."),
                "{question}"
            );
        }
    }

    /// Every done re-asked Jev about every note, and a run asked 66 notes three times (#1771). A note's question beside
    /// the same page is answered once a run, so a rewrite that changes only the number asks nothing again, and a claim
    /// narrowed by its scope asks anew.
    #[tokio::test]
    async fn a_second_done_asks_jev_only_about_notes_it_has_not_judged() {
        let jev = Members::default();
        let tokens = jev.profile().fit(None).tokens;
        let task = "How many images does its Gallery hold?";
        let asked = crate::batches::knowing(Default::default(), async {
            let first = image_count("3", None);
            let claims = [(0, &first, "The Gallery holds 3 images", &[][..])];
            let worked = work(&jev, &ReadsGroups(&[]), task, &claims, &gallery_notes(3), &tokens, None).await.unwrap();
            assert_eq!(worked[&0].as_ref().unwrap().value, "2");
            let after_first = jev.0.lock().unwrap().len();
            assert_eq!(after_first, 3, "one question per note");
            let second = image_count("2", None);
            let claims = [(0, &second, "The Gallery holds 2 images", &[][..])];
            let worked = work(&jev, &ReadsGroups(&[]), task, &claims, &gallery_notes(3), &tokens, None).await.unwrap();
            assert_eq!(worked[&0].as_ref().unwrap().value, "2");
            let after_second = jev.0.lock().unwrap().len();
            let scoped = image_count("2", Some("in this addon's Gallery"));
            let claims = [(0, &scoped, "The Gallery holds 2 images", &[][..])];
            work(&jev, &ReadsGroups(&[]), task, &claims, &gallery_notes(3), &tokens, None).await.unwrap();
            (after_first, after_second, jev.0.lock().unwrap().len())
        })
        .await;
        assert_eq!(asked.1, asked.0, "the second done asks nothing it asked before");
        assert_eq!(asked.2 - asked.1, 3, "a narrower scope is a new question about every note");
    }

    /// A run's answer is kept beside everything the question was asked with. A label read since can make a record
    /// the one the task counts, such as the "Current" beside one of several dates, so the question is asked again.
    #[tokio::test]
    async fn a_kept_answer_is_reused_only_beside_the_same_input() {
        let jev = Members::default();
        let tokens = jev.profile().fit(None).tokens;
        let questions = IndexMap::from([("q".to_string(), Question::Noul(NoulQuestion::new("Same?", None, None)))]);
        crate::batches::knowing(Default::default(), async {
            let task = "How many images?";
            ask(&jev, &json!({"task": task, "labels_on_the_page": []}), &questions, &tokens, None).await.unwrap();
            ask(&jev, &json!({"task": task, "labels_on_the_page": []}), &questions, &tokens, None).await.unwrap();
            assert_eq!(jev.0.lock().unwrap().len(), 1, "the same input reuses the answer");
            ask(&jev, &json!({"task": task, "labels_on_the_page": ["Current"]}), &questions, &tokens, None)
                .await
                .unwrap();
            assert_eq!(jev.0.lock().unwrap().len(), 2, "a label read since is asked with");
        })
        .await;
    }
}
