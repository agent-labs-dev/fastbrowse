//! Reading a page into the notes: the quotes the driver's done cites, each found on a page it was shown.

use fastbrowse_core::page::{Capture, Observation};
use fastbrowse_core::py::datetime::DateTime;
use fastbrowse_core::py::text;
use serde_json::Map;

use super::Agent;
use super::driver::Source;
use super::state::RunState;
use fastbrowse_core::models::{Evidence, FactReader};

use crate::memory::{Fact, latest_page};

/// What a done's claims cite: their `quotes`, the quotes of a count, total or extreme (`ranging`), and the `pages` such
/// a claim names its records are on.
pub(super) struct Cited<'a> {
    pub quotes: &'a [String],
    pub ranging: &'a [String],
    pub pages: &'a [String],
    /// The latest screenshot the driver was shown of the page in front of it, which a quote no page text holds was read off.
    pub pictured: Option<(DateTime, &'a [u8])>,
}

/// What one quote of a done was read off.
#[derive(Debug, PartialEq)]
pub(super) struct QuoteRead {
    /// The id of the note it was read into.
    pub note: String,
    /// The step that typed it, when it was cut from nothing but what the run typed.
    pub typed_by: Option<usize>,
    /// When the page or screenshot it was cut from was taken, which tells that page from every other the run was shown.
    pub captured_at: DateTime,
}

/// What a done was read off.
#[derive(Debug, PartialEq)]
pub(super) struct DoneRead {
    /// Each quote, in the quotes' order.
    pub quotes: Vec<QuoteRead>,
    /// When each page it names whole was captured, in the pages' order.
    pub pages: Vec<DateTime>,
}

impl Agent {
    /// Read `quotes` as the facts that answer the task, each off `capture` or else the latest of `earlier`, the pages
    /// the driver was shown before, returning the note each was read into, or else those no page holds verbatim. The
    /// driver saw the page and names what answers.
    ///
    /// The page each of `ranging` is read off, the quotes of a count, total or extreme, is kept whole as well: code works
    /// one out from every record read, Jev judging which are in its scope, so a record the driver left unquoted is still
    /// counted. Read only as quoted, the driver's two rows of a four-row table were the total. `pages`, by address, are
    /// the pages such a claim names its records are on, kept whole the same way. Errs with the quotes no page holds and
    /// the pages the driver was never shown.
    pub(super) fn read_quoted(
        &self,
        state: &mut RunState,
        capture: Capture,
        earlier: &[Capture],
        observation: &Observation,
        cited: Cited<'_>,
    ) -> std::result::Result<DoneRead, (Vec<String>, Vec<String>)> {
        let Cited { quotes, ranging, pages, pictured } = cited;
        let mut missing = Vec::new();
        // The pages kept whole: the current one, and the earlier ones by their place in `earlier`.
        let (mut whole_current, mut whole_before) = (false, std::collections::BTreeSet::new());
        let mut unshown = Vec::new();
        // The current page is last, so it wins a tie among the captures of one address.
        let held: Vec<&str> = earlier.iter().map(|shown| shown.url.as_str()).chain([capture.url.as_str()]).collect();
        let mut named = Vec::new();
        for page in pages {
            match latest_page(held.iter().copied(), page) {
                Some(at) if at == earlier.len() => {
                    named.push(capture.captured_at);
                    whole_current = true;
                }
                Some(at) => {
                    named.push(earlier[at].captured_at);
                    whole_before.insert(at);
                }
                None => unshown.push(page.clone()),
            }
        }
        // What each quote is read off, in the quotes' order, for the claims that cite them.
        let mut read = Vec::new();
        let mut current = Vec::new();
        let mut before: Vec<(usize, Vec<Fact>)> = Vec::new();
        // The fact is the evidence's text, which for a table row is the row under its header.
        let fact = |evidence: Evidence| Fact::read(&evidence.quote.clone(), evidence, FactReader::LlmQuote).answering();
        let notes = &state.notes;
        for quote in quotes {
            let typed_by = |evidence: &Evidence| notes.drafted_by_step(evidence, quote);
            let draft = |evidence: &Evidence| typed_by(evidence).is_some();
            let mut found = std::iter::once((earlier.len(), &capture))
                .chain(earlier.iter().enumerate().rev())
                .filter_map(|(at, page)| super::render::quoted_in(page, quote, &draft).map(|evidence| (at, evidence)));
            let mut latest = found.next();
            // An editor opened again on a saved text holds the words as the run typed them, but the page that published
            // them was already shown. Only a page shown since the typing can show that the site took it: one from before
            // it held the same words for another reason.
            if let Some(step) = latest.as_ref().and_then(|(_, evidence)| typed_by(evidence)) {
                let published = found.find(|(_, evidence)| {
                    !draft(evidence) && notes.steps_taken(evidence).is_some_and(|taken| taken >= step)
                });
                latest = published.or(latest);
            }
            if let Some((at, evidence)) = latest {
                let (typed_by, captured_at) = (typed_by(&evidence), evidence.captured_at);
                let fact = fact(evidence);
                read.push(QuoteRead { note: crate::memory::fact_id(&fact), typed_by, captured_at });
                if at == earlier.len() {
                    whole_current |= ranging.contains(quote);
                    current.push(fact);
                    continue;
                }
                if ranging.contains(quote) {
                    whole_before.insert(at);
                }
                match before.iter_mut().find(|(page, _)| *page == at) {
                    Some((_, facts)) => facts.push(fact),
                    None => before.push((at, vec![fact])),
                }
            } else if let Some((captured_at, png)) = pictured {
                // A chart's bars and a product drawn as an image are in no text layer: the driver read the value off the
                // screenshot it took, as the invariant allows, and the evidence says so.
                let fact = Fact::read_from_image(&self.mask(quote), &capture.url, captured_at, png);
                read.push(QuoteRead { note: crate::memory::fact_id(&fact), typed_by: None, captured_at });
                current.push(fact);
            } else {
                missing.push(quote.clone());
            }
        }
        if !missing.is_empty() || !unshown.is_empty() {
            return Err((missing, unshown));
        }
        // A page kept whole is read: its records are in the evidence, so one whose view was windowed to its viewport is
        // not read again.
        if whole_current {
            state.read_urls.insert(capture.url.clone());
        }
        state.read_urls.extend(whole_before.iter().map(|at| earlier[*at].url.clone()));
        // Several quotes are parts of one answer, written up together, as is one a count, total or extreme ranges over:
        // a single quote picked as the whole answer ended a whole-list count on its first page.
        let compose = quotes.len() > 1 || !ranging.is_empty() || !pages.is_empty();
        // A page kept whole with none of its quotes cited is recorded too: unrecorded, its capture was unknown to the
        // notes, so no quote card on it was proved a whole record and Jev counted the footer "Made with love by Zyte"
        // as one quote, which left the count by author unworked.
        for at in &whole_before {
            if !before.iter().any(|(page, _)| page == at) {
                before.push((*at, Vec::new()));
            }
        }
        before.sort_by_key(|(at, _)| *at);
        // A page kept whole is read with its quotes, as one read: added after it, a done citing only `pages` read no
        // facts, so it kept no capture artifact and traced none of the records it counted.
        for (at, facts) in &mut before {
            if whole_before.contains(at) {
                facts.extend(crate::retrieval::whole_page_facts(&earlier[*at]));
            }
        }
        if whole_current {
            current.extend(crate::retrieval::whole_page_facts(&capture));
        }
        for (at, facts) in before {
            let page = &earlier[at];
            self.seen().read_captures.entry(page.sha256.clone()).or_insert_with(|| page.text.clone());
            self.record_read(state, page, facts, compose);
        }
        state.mark_read(observation);
        self.end_read(state, capture, current, compose);
        state.compose |= compose;
        Ok(DoneRead { quotes: read, pages: named })
    }

    /// Rebuild the notes a stopped run's composer is given by replaying every page the run met, in the order it met
    /// them: each page's notes are recorded off it again, and a page the driver was shown that no note came from, or one a
    /// single picked note kept whole for the composer, is read whole there, as a done naming it in `pages` reads it. Notes come only from a done's quotes, so a driver that read a fare
    /// and gave up as site_failed before any done returned an empty answer (#1800). `Notes::record` supersedes as it did
    /// live, at every address a page holds, its frames' included, so the newest page met stands. Every note read off a
    /// page is recorded again, retired or not, since the replay works out what supersedes what itself: kept to the notes
    /// standing at the stop, a fare shown again after a later one retired it stayed retired, though it was shown last.
    pub(super) fn replay_sources(&self, state: &mut RunState) {
        let mut sources = state.chat.sources.clone();
        // A failed reply's words are not what became of the send, so an answer written at a stop is not given them.
        sources.retain(|source| {
            !matches!(source, Source::Page { capture, .. } if state.chat.failed_replies.contains(&capture.captured_at))
        });
        let notes = |state: &RunState, ids: &[String]| -> Vec<Fact> {
            ids.iter().filter_map(|id| state.notes.facts_by_id().get(id).cloned()).collect()
        };
        let unread =
            |state: &RunState, read: &[String]| !read.iter().any(|id| state.notes.facts_by_id().contains_key(id));
        // A page a single picked fact kept whole for the composer is read whole where it was met when the stop composes:
        // kept aside and added at composing, its facts superseded nothing, so a frame fare it showed unquoted left the
        // older fare it replaced standing beside it. A stop that does not compose answers from the notes alone, as a
        // done does, and a composer it never needed was asked to write the answer.
        let composing = state.compose
            || sources
                .iter()
                .any(|source| matches!(source, Source::Page { shown: true, read, .. } if unread(state, read)));
        let whole = state.read_whole.clone();
        for source in &sources {
            match source {
                Source::Page { capture, shown, read } => {
                    let unread = unread(state, read);
                    if unread && !shown {
                        continue;
                    }
                    let kept = whole.iter().any(|page| page.sha256 == capture.sha256 && page.url == capture.url);
                    let mut facts = notes(state, read);
                    let read_whole = unread || (kept && composing);
                    if read_whole {
                        facts.extend(crate::retrieval::whole_page_facts(capture));
                        if !facts.is_empty() {
                            self.seen()
                                .read_captures
                                .entry(capture.sha256.clone())
                                .or_insert_with(|| capture.text.clone());
                        }
                        state.compose = true;
                    }
                    self.record_read(state, capture, facts, read_whole || !kept);
                }
                // Added beside a page, such a note supersedes nothing; added again, it stands again if a page replayed
                // before it retired it.
                Source::Added(ids) => {
                    for fact in notes(state, ids) {
                        state.notes.add(fact);
                    }
                }
            }
        }
    }

    /// Record the facts read off the page in front.
    fn end_read(&self, state: &mut RunState, capture: Capture, facts: Vec<Fact>, compose: bool) {
        let added = facts.len();
        if added > 0 {
            self.seen().read_captures.entry(capture.sha256.clone()).or_insert_with(|| capture.text.clone());
        }
        self.record_read(state, &capture, facts, compose);
        state.fetched.remove(&capture.url);
    }

    /// Record `facts` read off `capture` into the notes, and trace them: the trace keeps the typed capture and each
    /// fact's evidence, so `Notes::record` rebuilds these notes from it. A page quoted from the pages shown before was
    /// recorded untraced, and a replay lost what the answer cited.
    fn record_read(&self, state: &mut RunState, capture: &Capture, facts: Vec<Fact>, compose: bool) {
        let added = facts.len();
        let read_facts = facts.clone();
        let steps_taken = state.record_read(capture, facts, compose);
        self.event("read", || {
            Map::from_iter([
                ("step".into(), state.steps.len().into()),
                ("url".into(), capture.url.clone().into()),
                ("title".into(), capture.title.clone().into()),
                ("sha256".into(), capture.sha256.clone().into()),
                ("chars".into(), text::len(&capture.text).into()),
                ("facts_added".into(), added.into()),
                ("capture".into(), serde_json::to_value(capture).unwrap_or_default()),
                ("facts".into(), serde_json::to_value(&read_facts).unwrap_or_default()),
                ("steps_taken".into(), steps_taken.into()),
                ("compose".into(), compose.into()),
            ])
        });
    }
}
