//! What one run keeps between steps, and the stops a step can raise.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use fastbrowse_core::decision::{Answer, DecisionError};
use fastbrowse_core::llm::{LLMError, Text};
use fastbrowse_core::models::{Attachment, Authorization, Operation, Status, StepChoice, StepResult, WallKind};
use fastbrowse_core::page::{BrowserError, Capture, Observation};
use fastbrowse_core::py::datetime::DateTime;
use fastbrowse_core::telemetry::{BudgetExceeded, Ledger};
use indexmap::IndexMap;

use crate::error::AgentError;
use crate::memory::{Fact, Notes, address};
use crate::policy::{Decision, Form, Given, HistoryEntry};
use crate::retrieval::whole_page_facts;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputIntent {
    Unknown,
    Text,
    Image,
    TextAndImage,
    CarriedOut,
}

impl OutputIntent {
    /// Whether the run attaches a screenshot of the page it ends on to its answer, as code does when the task asks
    /// for one.
    pub fn attaches_screenshot(self) -> bool {
        matches!(self, Self::Image | Self::TextAndImage)
    }
}

/// A run ends here, as what it is.
#[derive(Debug, Clone)]
pub(crate) struct Stop {
    pub status: Status,
    /// The rule that ended the run, as `RunResult::failure_kind` names it: a fixed name and typed values only, since
    /// the hosted worker logs it where it never logs `error`. Five runs ended in an outage after steps with no kind
    /// at all, so none of them could be told apart in the logs (#1372).
    pub rule: String,
    pub error: Option<String>,
    /// The wall this stop names when the page alone cannot say: a bot check reads like any other page.
    pub wall: Option<WallKind>,
    /// The stop is an outage that can clear by itself, so the same run later may pass if this one changed nothing.
    pub retryable: bool,
}

impl Stop {
    pub fn new(status: Status, rule: impl Into<String>, error: impl Into<String>) -> Stop {
        Stop { status, rule: rule.into(), error: Some(error.into()), wall: None, retryable: false }
    }
}

/// The step cannot go on as the driver named it: the driver is told, not the caller.
#[derive(Debug, Clone)]
pub(crate) struct Unsure {
    pub reason: String,
}

impl Unsure {
    pub fn new(reason: impl Into<String>) -> Unsure {
        Unsure { reason: reason.into() }
    }
}

/// A stop, recovery request or typed failure that interrupts the current step.
#[derive(Debug, Clone)]
pub(crate) enum Flow {
    Stop(Stop),
    Unsure(Unsure),
    Agent(AgentError),
    Browser(BrowserError),
}

impl From<Stop> for Flow {
    fn from(stop: Stop) -> Self {
        Flow::Stop(stop)
    }
}

impl From<Unsure> for Flow {
    fn from(unsure: Unsure) -> Self {
        Flow::Unsure(unsure)
    }
}

impl From<AgentError> for Flow {
    fn from(error: AgentError) -> Self {
        Flow::Agent(error)
    }
}

impl From<BrowserError> for Flow {
    fn from(error: BrowserError) -> Self {
        Flow::Browser(error)
    }
}

impl From<BudgetExceeded> for Flow {
    fn from(error: BudgetExceeded) -> Self {
        Flow::Agent(AgentError::Budget(error))
    }
}

impl From<DecisionError> for Flow {
    fn from(error: DecisionError) -> Self {
        Flow::Agent(error.into())
    }
}

impl From<LLMError> for Flow {
    fn from(error: LLMError) -> Self {
        Flow::Agent(error.into())
    }
}

pub(crate) type Step<T = ()> = Result<T, Flow>;

/// What says the site failed on a page: its HTTP status, the browser's navigation error, or Jev reading the page.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FailureCause {
    Http(i64),
    /// The browser could not open the address, after its own retries: the error it gave.
    Navigation(String),
    /// Jev judged that the page reports the site failed to deliver what was asked, such as an error shown in place
    /// of search results, a maintenance notice or a load that never finished.
    Reported,
}

/// A site failure on one address, stated to Jev and the done check while the run is on it, and the kind a run that
/// gives up there carries.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SiteFailure {
    pub url: String,
    pub cause: FailureCause,
    /// The run's step count when the failure was first seen, so how long it has stood is stated in steps.
    pub since: usize,
    /// The failure is the site's reply to a commit the run sent. Loading the address again shows the page afresh, not
    /// whether what was sent went through, so only a later commit's reply clears it, wherever it lands: cleared by a
    /// reload of the form a message was posted from, a run that got HTTP 503 for its send lost the failure and
    /// was no longer told the send may have gone through. It stands when the run leaves the address too, since the driver is sent to look for the result.
    pub sent: bool,
}

impl SiteFailure {
    pub fn http(url: &str, status: i64, since: usize) -> SiteFailure {
        SiteFailure { url: url.to_string(), cause: FailureCause::Http(status), since, sent: false }
    }

    pub fn message(&self) -> String {
        match &self.cause {
            // A 403 is a refusal of access, and "the cause is unknown" says less than the status does. The status alone
            // does not say whether it is a bot check or a sign-in that credentials pass, so it names no wall: the page's
            // own classification names a bot check. Every other status keeps the recorded wording, so replaying
            // recorded Python traffic still matches byte for byte.
            FailureCause::Http(403) => format!(
                "HTTP 403 at {}: the site refused this browser session, which may be an access or bot check or a sign-in it requires.",
                self.url
            ),
            // A 404 or 410 says what happened as plainly: runs on a project page awaiting moderation ended "the cause is
            // unknown" (#931), though the site had said the page does not exist.
            FailureCause::Http(status @ (404 | 410)) => {
                format!("HTTP {status} at {}: the page does not exist.", self.url)
            }
            FailureCause::Http(status) => {
                format!("HTTP {status} at {} in this browser session; the cause is unknown.", self.url)
            }
            FailureCause::Navigation(error) => {
                format!("opening {} failed in this browser session: {error}.", self.url)
            }
            FailureCause::Reported => {
                format!("the page at {} reported that the site failed to deliver what was asked.", self.url)
            }
        }
    }

    /// Whether the failure can clear by itself, so trying the address again is worth offering.
    pub fn transient(&self) -> bool {
        self.stop().retryable
    }

    /// A status that can clear with time, a navigation the browser could not complete and a failure the page reports
    /// all leave the site down for now: an `error` the same run later may pass.
    pub fn stop(&self) -> Stop {
        let (status, retryable) = match self.cause {
            FailureCause::Http(401) => (Status::NeedsLogin, false),
            FailureCause::Http(403) => (Status::Blocked, false),
            FailureCause::Http(status) if matches!(status, 408 | 419 | 429) || status >= 500 => (Status::Error, true),
            FailureCause::Http(_) => (Status::Error, false),
            FailureCause::Navigation(_) | FailureCause::Reported => (Status::Error, true),
        };
        let rule = match &self.cause {
            FailureCause::Http(status) => format!("SiteFailure/http-{status}"),
            FailureCause::Navigation(_) => "SiteFailure/navigation".into(),
            FailureCause::Reported => "SiteFailure/reported".into(),
        };
        Stop { retryable, ..Stop::new(status, rule, format!("Could not complete the task after {}", self.message())) }
    }
}

impl RunState {
    /// Whether a send stands that the site answered with a 5xx.
    pub fn send_failed(&self) -> bool {
        self.site_failure.as_ref().is_some_and(|failure| failure.sent)
    }

    /// Whether the page in front of the run is a 5xx answer met while such a send stood: what it says is not what became
    /// of the send. The document stays one whatever the run does next, since a later send that goes through says nothing
    /// of what the failed one's page claimed.
    pub fn on_failed_reply(&self, observation: &Observation) -> bool {
        self.chat.failed_documents.contains(&observation.document_key)
            || (self.send_failed() && observation.response_status.is_some_and(|status| status >= 500))
    }

    /// Marks what was taken of the page `observation` is at `captured_at`, a capture or a screenshot, as showing a failed
    /// reply when that page is one, and its document with it.
    pub fn mark_failed_reply(&mut self, observation: &Observation, captured_at: DateTime) {
        if self.on_failed_reply(observation) {
            self.chat.failed_replies.push(captured_at);
            // A page the browser gave no document identity is known only by when it was read.
            if !observation.document_key.is_empty() {
                self.chat.failed_documents.insert(observation.document_key.clone());
            }
        }
    }

    /// Drops what was read off failed replies, which only the done quoting it is judged on. Left in the notes by a
    /// refused done, "Your message has been sent" was the whole answer of the next done that quoted nothing, and the
    /// partial answer of a run that ended on that very failure.
    pub fn forget_failed_replies(&mut self) {
        let failed = &self.chat.failed_replies;
        self.notes.retain(|_, fact| !fact.evidence.as_ref().is_some_and(|read| failed.contains(&read.captured_at)));
        self.read_whole.retain(|page| !failed.contains(&page.captured_at));
    }

    /// `stop`, the driver's own ending on the page at `url`, with a failure the site reported there or on a send carried
    /// as information: its kind and whether it can clear, which a harness reads to judge an interruption. An `error`
    /// over a status that cannot clear, such as a 404, reports no outage, so it keeps the driver's own rule.
    pub fn with_site_failure(&self, url: &str, mut stop: Stop) -> Stop {
        if let Some(failure) = self.site_failure.as_ref().filter(|failure| failure.sent || failure.url == url) {
            let site = failure.stop();
            stop.retryable = site.retryable;
            if site.retryable || stop.status != Status::Error {
                stop.rule = site.rule;
            }
        }
        stop
    }
}

/// A step the gate holds, by what it acts on: the operation, the page, and the control's label with the context that
/// tells it from another of that label (its form, its frame's origin, its section, where it links). Two "Delete"
/// controls on one page or on two pages are two steps, so declining one says nothing about the other.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Held {
    pub operation: Operation,
    pub page: String,
    pub label: String,
    pub context: Option<String>,
    pub form: Option<String>,
    pub frame_origin: Option<String>,
    pub href: Option<String>,
    pub address: Option<String>,
    /// The key chord of a press: declining Enter in a field says nothing about Tab in it.
    pub chord: Option<String>,
}

impl Held {
    pub fn new(observation: &Observation, decision: &Decision, label: &str) -> Held {
        let target = decision.target.as_ref();
        Held {
            operation: decision.operation,
            page: observation.url.clone(),
            label: label.to_string(),
            context: target.and_then(|control| control.context.clone()),
            form: target.and_then(|control| control.form_id.clone()),
            frame_origin: target.and_then(|control| control.frame_origin.clone()),
            href: target.and_then(|control| control.href.clone()),
            address: decision.url.clone(),
            chord: match &decision.given {
                Some(Given::Text(chord)) if decision.operation == Operation::Press => Some(chord.clone()),
                _ => None,
            },
        }
    }

    /// Whether `other` is this step under the same name, wherever it stands: a form that asks each question on a page of
    /// its own has a Continue on every one, and each is judged as itself.
    pub fn same_step(&self, other: &Held) -> bool {
        self.operation == other.operation
            && self.label == other.label
            && self.address == other.address
            && self.chord == other.chord
    }
}

/// A file the run saved or refused, as a record beside its steps.
pub(crate) fn download_record(line: &str) -> serde_json::Value {
    serde_json::json!({"operation": "download", "effect": line})
}

/// A step the gate refused, with the page it was on and what it would have done, as the gate states a step to Jev.
#[derive(Debug, Clone)]
pub(crate) struct RefusedStep {
    pub held: Held,
    pub page: String,
    pub step: Text,
}

pub(crate) struct RunState {
    /// The task with its inputs written in, as the caller gave it: for code that opens, types or compares what it
    /// writes. A model or an output is shown it through `Agent::model_task` or `Agent::caller_task`, masked: written
    /// out raw, an address in it carried its credentials to every model shown the task (#1381).
    pub raw_task: String,
    /// Each input's value as the caller gave it, which the task holds quoted, its line breaks escaped.
    pub raw_inputs: Vec<String>,
    /// The caller's background: shown beside the task, never read as what it asks for. A model is shown it through
    /// `Agent::model_context`, masked, as the task is.
    pub raw_context: Option<String>,
    pub attachments: Vec<Attachment>,
    pub authorization: Authorization,
    pub ledger: Arc<Ledger>,
    pub notes: Notes,
    pub steps: Vec<StepResult>,
    /// What Jev was offered for the latest decision, for the next step recorded, which is the one that decision led to.
    pub choices: Vec<StepChoice>,
    pub history: Vec<HistoryEntry>,
    /// Each file the run saved or refused, as it was told of them. Kept apart from the steps: a file can land before the
    /// first one, or during a wait, which the steps that could change the site leave out.
    pub downloads: Vec<String>,
    /// The run's own opening of its first page, made before any step and kept out of `history`, which counts the
    /// steps. Asked to open example.com, follow its link and report the heading there, a run that had read the heading
    /// was judged never to have opened example.com, shown only the click and the read, and ended stuck (#1373). It
    /// holds the addresses as they were, and is masked where a model is shown it: a value typed as a secret later in
    /// the run can sit in either address, and masked at the opening it would not yet have been known.
    pub opened: Option<HistoryEntry>,
    pub site_failure: Option<SiteFailure>,
    /// The conversation the chat driver holds with the LLM, when it picks the run's actions.
    pub(super) chat: super::driver::Chat,
    /// The one renderer hang this run may recover without risking a replay of the action.
    pub hung_page_reopened: bool,
    /// Each page state reached, keyed by its controls: a failure the site reported is cleared once the run reaches one
    /// it has not been in.
    pub reached: HashSet<String>,
    /// Actions the browser refused because something covered their target, named again once the page changes.
    pub(super) covered: Vec<super::covered::Covered>,
    /// The page the last action was taken on, until the next observation says what it did.
    pub acted_from: Option<Observation>,
    /// The drawn control the last action was taken on, with the page it was on and the picture of its box taken
    /// before it, or why none was: the after picture is compared with it once the page is observed again.
    pub(super) drawn_from: Option<DrawnFrom>,
    /// What that comparison found, for the step's effect and for whether the step changed nothing.
    pub(super) drew: Option<(String, fastbrowse_core::effects::Drawing)>,
    /// The decision chose a pictured control, for its history entry.
    pub pictured: bool,
    /// The gate let the step go as a change the site keeps, such as a save, so the text the page adds in reply is what
    /// records it: an editor's "Saved." read as "only the page text changed", and the save was judged never made.
    pub keeping: bool,
    /// The page's text after a sent commit, piece by piece, with the pieces its reply added (such as "Changes saved
    /// successfully") marked, for the loop to cut as quotes from a capture of that page. Held only in the step's effect,
    /// a CurseForge save's own notice could not be cited, and the true answer "the site said the changes were saved"
    /// failed its citation check at 0.23 (#1483).
    pub sent_text: Vec<fastbrowse_core::effects::ShownPiece>,
    /// Jev's word that the task rules out downloading, asked once a control the page says downloads is in play.
    pub downloads_forbidden: Option<bool>,
    /// Jev's word that the task tells the agent not to take some action, asked once the gate first asks about one.
    pub prohibits: Option<bool>,
    /// The steps the gate refused, whatever refused them, so another step that would do the same is told from the rest.
    pub refused: Vec<RefusedStep>,
    /// Jev's word on which changes to the page's fields and settings the task allows, asked once an edit is in play.
    pub edits: Option<Edits>,
    /// Pages read, by `read_key`, each with whether an action changed it since it was last read.
    pub read_documents: HashMap<(String, String), bool>,
    /// Screenshots that a successful image read found held no answer for this run's task.
    pub unanswered_images: HashSet<String>,
    /// The page the last action changed, until the next observation shows it is still the page in view.
    pub changed_page: Option<(String, String)>,
    /// Jev said a read's answer must be composed, so the run ends on the LLM's writing of the notes.
    pub compose: bool,
    /// Pages read for one fact, whole: Jev can pick one fact from a list's first page and only see on the next that
    /// the answer is composed. They join the notes for the composer alone, since steps deciding on them stopped early.
    pub read_whole: Vec<Capture>,
    /// The task asks for a step besides opening and reading pages, whatever it wants reported.
    pub asks_steps: bool,
    pub output_intent: OutputIntent,
    /// Startup judgments are applied when first needed. Kept behind a pointer because growing the run state
    /// overflowed a debug worker stack during a fill.
    pub output_answers: Option<Box<IndexMap<String, Answer>>>,
    /// The dates the task names, as the parts it states, read once before the first page. Code works out the date
    /// each means against the page's capture date.
    pub dates: Vec<crate::dates::DateReference>,
    /// Jev's judgement, asked with `output_intent`, that the task asks how the page looks, which only its pixels show.
    pub appearance: bool,
    /// Addresses read before the run moved from fetching to a browser, and not read in the browser yet.
    pub fetched: HashSet<String>,
    /// The action being taken commits, by Jev's judgement, so a failure it lands on must not be retried.
    pub committing: bool,
    /// The commit being taken goes ahead on the person's word, not the task's. Set with `committing`, for its history
    /// entry.
    pub approved: bool,
    /// The steps the person declined, by what they act on: a repeat is refused without asking again.
    pub declined: HashSet<Held>,
    /// A dialog has no target control, so its acceptance needs the form of the action that opened it.
    pub dialog_form: Option<Form>,
    /// Commits this run has carried out, each counted once the page after it did not fail. A later commit is checked
    /// against the page and the run's own steps, so one the task asks for once is not sent again (#882).
    pub commits: usize,
    /// The addresses of pages read, so Jev can be told which links lead back to one.
    pub read_urls: HashSet<String>,
    /// The addresses the site gave the run, as links on the pages the model was shown or by moving the browser there,
    /// each as a browser reads it with no fragment.
    pub offered: HashSet<String>,
    /// What the latest page to link each address called it, by the address in full: an app that keeps its place in the
    /// fragment gives each item its own.
    pub link_labels: HashMap<String, Vec<String>>,
    /// The addresses the driver opened with goto that nothing gave it: not written in the task or its context, not
    /// the start, and not a link any page it was shown offered. Such an address, and where it redirects, is the driver's
    /// own construction.
    pub built: HashSet<String>,
    /// Whether the driver's last goto was to a built address, until the page it led to is seen.
    pub opened_built: bool,
    /// The address of the link the last click followed, until the next observation shows where it landed.
    pub followed: Option<String>,
    /// The page a followed link landed on, by `read_key`, with that link's address. A site can redirect a link to
    /// another address, and the link still leads to that page once it is read.
    pub arrived_by: Option<((String, String), String)>,
    /// The initial address, retained even when an HTTP failure removes it from completion evidence.
    pub started_url: Option<String>,
    pub caller_start: Option<String>,
    pub start_landing_url: Option<String>,
    /// A decision was dropped because the page redrew under it, so nothing is watched until an action is taken.
    pub redecided: bool,
}

impl RunState {
    /// What the run has done, as a model judging that is shown it: the opening of its first page, then its steps.
    pub fn actions_taken(&self) -> impl Iterator<Item = &HistoryEntry> {
        self.opened.iter().chain(&self.history)
    }

    /// The address of the page at `url` when a site failure that can clear stands on it: opening it again reloads it.
    pub fn reload_target(&self, url: &str) -> Option<String> {
        self.site_failure.as_ref().filter(|failure| failure.url == url && failure.transient()).map(|f| f.url.clone())
    }

    /// The steps this run carried out that act on a page, as the models deciding steps are shown them, then the files
    /// it was told of.
    pub fn executed_steps(&self) -> Vec<serde_json::Value> {
        let steps = self.history.iter().filter(|entry| entry.changed_site()).map(HistoryEntry::shown);
        steps.chain(self.download_records()).collect()
    }

    /// The files the run was told of, as records beside its steps.
    pub fn download_records(&self) -> impl Iterator<Item = serde_json::Value> {
        self.downloads.iter().map(|line| download_record(line))
    }

    /// Counts the step just sent as a commit the run made when it sent one and was executed: only a commit opens the
    /// conditions later commits are checked against. Returns whether a commit was taken.
    pub fn record_commit(&mut self, committed: bool) -> bool {
        let taken = committed
            && self.history.last().is_some_and(|entry| entry.outcome == fastbrowse_core::models::StepOutcome::Executed);
        if taken {
            self.commits += 1;
        }
        taken
    }

    /// How many of the run's steps so far could change the site, which dates each capture against its typing.
    pub(super) fn steps_changing_site(&self) -> usize {
        self.history.iter().filter(|entry| entry.changed_site()).count()
    }

    /// What one read leaves in the notes: its facts, the page kept whole when one fact was picked from it, and the
    /// earlier reads of that address it supersedes.
    /// Record a read in the notes, returning the steps that could change the site taken before it.
    pub fn record_read(&mut self, capture: &Capture, facts: Vec<Fact>, compose: bool) -> usize {
        let added = facts.len();
        let steps_taken = self.steps_changing_site();
        let ids: Vec<String> = facts.iter().map(crate::memory::fact_id).collect();
        self.notes.record(capture, steps_taken, facts);
        let read = ids.iter().map(|id| self.notes.note_id(id)).collect();
        self.chat.read_off(capture, read);
        // A fragment names a view of the same page: an earlier view kept whole would come back as current notes when
        // composing, beside the read that superseded it.
        let page = address(&capture.url);
        self.read_whole.retain(|read| address(&read.url) != page);
        if !compose && added > 0 {
            self.read_whole.push(capture.clone());
        }
        steps_taken
    }

    /// The site's reply to a sent commit, quoted from the capture it shows on: notes a claim can cite, kept as context
    /// rather than as a read of the page, so it neither supersedes nor keeps whole what was read there.
    pub fn record_sent_notice(&mut self, capture: &Capture, shown: &[fastbrowse_core::effects::ShownPiece]) -> bool {
        let quotes = crate::retrieval::line_quotes(capture, shown);
        if quotes.is_empty() {
            return false;
        }
        self.notes.remember_capture(capture, self.steps_changing_site());
        let mut added = Vec::new();
        for quote in quotes {
            let text = quote.quote.clone();
            let fact = Fact::read(&text, quote, fastbrowse_core::models::FactReader::Code);
            let id = crate::memory::fact_id(&fact);
            self.notes.add(fact);
            added.push(self.notes.note_id(&id));
        }
        self.chat.sources.push(super::driver::Source::Added(added));
        true
    }

    /// The notes with the pages read for one fact whole. A task over some pages of a list leaves out what was read on
    /// its other pages; a page that is not one of the list's, such as a record's own, keeps its notes.
    pub fn notes_to_compose(&self) -> Notes {
        let mut notes = self.notes.clone();
        for fact in self.read_whole.iter().flat_map(whole_page_facts) {
            notes.add(fact);
        }
        notes
    }

    /// An action changed the page it was taken on. Leaving that page leaves what was read of it as it was: going back
    /// shows it again, not a change to it.
    pub fn settle_change(&mut self, landed: &Observation) {
        if let Some(page) = self.changed_page.take()
            && page == read_key(landed)
        {
            self.page_changed(page);
        }
    }

    /// An action changed this page, so what was read of it is out of date.
    pub fn page_changed(&mut self, page: (String, String)) {
        if let Some(read) = self.read_documents.get_mut(&page) {
            *read = true;
        }
    }

    /// Keep `refused` once, as it was last tried.
    pub fn note_refused(&mut self, refused: RefusedStep) {
        self.forget_refused(&refused.held);
        self.refused.push(refused);
    }

    /// Drop the refusal of a step now allowed on the same page: kept, the dialog that asks to confirm it would be refused
    /// as another way to do it.
    pub fn forget_refused(&mut self, held: &Held) {
        self.refused.retain(|step| step.held.page != held.page || !step.held.same_step(held));
    }

    /// The page is read now: the notes hold what it shows. Every link known to
    /// lead to it leads to a read page.
    pub fn mark_read(&mut self, observation: &Observation) {
        let page = read_key(observation);
        if let Some((landed, href)) = &self.arrived_by
            && *landed == page
        {
            self.read_urls.insert(href.clone());
        }
        self.read_documents.insert(page, false);
        self.read_urls.insert(observation.url.clone());
    }

    /// A browser's reading of an address, with no fragment: the form addresses are compared in.
    fn read_address(address: &str) -> String {
        url::Url::parse(address).map_or_else(
            |_| address.to_string(),
            |mut parsed| {
                parsed.set_fragment(None);
                String::from(parsed)
            },
        )
    }

    /// Note the address the site brought the browser to and the links `observation` offers, so a later goto to one is
    /// told from an address the driver built itself.
    pub fn note_offered(&mut self, observation: &Observation) {
        let Ok(here) = url::Url::parse(&observation.url) else { return };
        let address = Self::read_address(here.as_str());
        // Where a redirect from a built address leads is as much the driver's construction as that address.
        let from_built = std::mem::take(&mut self.opened_built);
        if from_built && !self.offered.contains(&address) {
            self.built.insert(address);
        } else if !self.built.contains(&address) {
            self.offered.insert(address);
        }
        let mut labels: HashMap<String, Vec<String>> = HashMap::new();
        for control in &observation.controls {
            if let Some(Ok(leads_to)) = control.href.as_deref().map(|href| here.join(href)) {
                let called = labels.entry(leads_to.to_string()).or_default();
                if !control.label.is_empty() && !called.contains(&control.label) {
                    called.push(control.label.clone());
                }
                // A page that offers an address the driver first built has since confirmed it.
                let address = Self::read_address(leads_to.as_str());
                self.built.remove(&address);
                self.offered.insert(address);
            }
        }
        self.link_labels.extend(labels);
    }

    /// What the page that links `address` calls it, when a page the model was shown does.
    pub fn labels_of(&self, address: &str) -> &[String] {
        let read = url::Url::parse(address).ok();
        read.and_then(|address| self.link_labels.get(address.as_str())).map_or(&[], Vec::as_slice)
    }

    /// Note that the driver opened `address` with goto, and keep it as built when nothing gave it to the driver.
    pub fn note_opened(&mut self, address: &str) {
        let address = Self::read_address(address);
        let written = std::iter::once(self.raw_task.as_str()).chain(self.raw_context.as_deref()).any(|text| {
            fastbrowse_core::navigation::task_urls(text, self.caller_start.as_deref())
                .iter()
                .any(|given| Self::read_address(given) == address)
        });
        let start = [&self.started_url, &self.caller_start, &self.start_landing_url]
            .into_iter()
            .flatten()
            .any(|start| Self::read_address(start) == address);
        self.opened_built = !written && !start && !self.offered.contains(&address);
        if self.opened_built {
            self.built.insert(address);
        }
    }

    /// Whether the driver built `address` itself, as `note_opened` tells.
    pub fn built_address(&self, address: &str) -> bool {
        self.built.contains(&Self::read_address(address))
    }

    /// Mark each link that leads to a page already read, and each that leads to another site than the one the browser
    /// opened for the task. A mark on the link itself tells apart links that share a label, as every quote's "(about)"
    /// does, where a list of labels could not. Shown only hrefs, a run checking a page followed its store button off
    /// the site and ended at that store's security check (#1137).
    pub fn mark_links(&self, observation: &mut Observation) {
        let here = url::Url::parse(&observation.url).ok();
        let start = self.start_landing_url.as_deref().or(self.caller_start.as_deref());
        let home = start.and_then(fastbrowse_core::origins::site_of);
        for control in &mut observation.controls {
            let Some(mut leads_to) = control.href.as_ref().and_then(|href| here.as_ref()?.join(href).ok()) else {
                continue;
            };
            // A section's fragment is on a page read whole, so the page's address is what was read.
            leads_to.set_fragment(None);
            if self.read_urls.contains(leads_to.as_str()) {
                control.already_read = Some(true);
            }
            let site = fastbrowse_core::origins::site_of(leads_to.as_str());
            if home.is_some() && site.is_some() && site != home {
                control.other_site = Some(true);
            }
        }
    }

    pub fn carried_on(self, ledger: Arc<Ledger>) -> RunState {
        RunState {
            ledger,
            fetched: self.read_urls.clone(),
            covered: Vec::new(),
            acted_from: None,
            drawn_from: None,
            drew: None,
            followed: None,
            changed_page: None,
            committing: false,
            approved: false,
            declined: HashSet::new(),
            dialog_form: None,
            commits: 0,
            redecided: false,
            ..self
        }
    }

    pub fn new(
        task: String,
        inputs: IndexMap<String, String>,
        attachments: Vec<Attachment>,
        authorization: Authorization,
        ledger: Arc<Ledger>,
    ) -> RunState {
        RunState {
            raw_task: with_inputs(&task, &inputs),
            raw_inputs: inputs.into_values().collect(),
            raw_context: None,
            attachments,
            authorization,
            ledger,
            notes: Notes::default(),
            steps: Vec::new(),
            choices: Vec::new(),
            history: Vec::new(),
            downloads: Vec::new(),
            opened: None,
            site_failure: None,
            chat: Default::default(),
            hung_page_reopened: false,
            reached: HashSet::new(),
            covered: Vec::new(),
            acted_from: None,
            drawn_from: None,
            drew: None,
            keeping: false,
            pictured: false,
            sent_text: Vec::new(),
            downloads_forbidden: None,
            prohibits: None,
            refused: Vec::new(),
            edits: None,
            read_documents: HashMap::new(),
            unanswered_images: HashSet::new(),
            changed_page: None,
            compose: false,
            read_whole: Vec::new(),
            asks_steps: false,
            output_intent: OutputIntent::Unknown,
            output_answers: None,
            dates: Vec::new(),
            appearance: false,
            fetched: HashSet::new(),
            committing: false,
            approved: false,
            declined: HashSet::new(),
            dialog_form: None,
            commits: 0,
            read_urls: HashSet::new(),
            offered: HashSet::new(),
            link_labels: HashMap::new(),
            built: HashSet::new(),
            opened_built: false,
            followed: None,
            arrived_by: None,
            started_url: None,
            caller_start: None,
            start_landing_url: None,
            redecided: false,
        }
    }
}

/// What a read is filed under: the document, and its address within it. A single-page app routes between addresses
/// in one document, and each address shows its own page.
pub(crate) fn read_key(observation: &Observation) -> (String, String) {
    (observation.document_key.clone(), observation.url.clone())
}

/// The task, then every input by name and value. Matched only where the task wrote `input <name>`, a task naming its
/// input "the TEXT input" left Jev unable to tie the comment box's value to the task, so it judged the Post click
/// unrequested (0.25 to 0.39, 0.90 to 0.92 once stated) and the run stopped for confirmation (#1112). A value in the
/// task is one Jev copies, where an input offered as a separate source for a field was judged to give it nothing.
pub(crate) fn with_inputs(task: &str, inputs: &IndexMap<String, String>) -> String {
    if inputs.is_empty() {
        return task.to_string();
    }
    let given: Vec<String> =
        inputs.iter().map(|(name, value)| format!("{name} = {}", fastbrowse_core::py::text::repr(value))).collect();
    format!("{task}\nInputs the user gave, by name: {}", given.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_states_every_input_by_name_and_value() {
        let inputs = IndexMap::from([
            ("TEXT".to_string(), "Version 2.4.1 is out.".to_string()),
            ("term".to_string(), "asyncio".to_string()),
        ]);
        assert_eq!(
            with_inputs("Post the TEXT input, then search input term", &inputs),
            "Post the TEXT input, then search input term\nInputs the user gave, by name: TEXT = 'Version 2.4.1 is out.', term = 'asyncio'"
        );
        assert_eq!(with_inputs("No inputs", &IndexMap::new()), "No inputs");
    }
}

/// Which changes to what the page's fields and settings hold a task allows, as Jev reads the task alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edits {
    Allowed,
    /// The task asks for some changes and rules out the rest, so each edit goes ahead only if the task asks for it.
    RequestedOnly,
    /// The task is read-only, so an edit goes ahead only as a choice that shows what it asks for.
    ReadOnly,
    /// The task rules out every change, authorized or not (#838).
    Forbidden,
}

/// A drawn control a step acts on, as it was before the step.
pub(super) struct DrawnFrom {
    /// The page the step was taken on, to follow the control to the node that replaced it if the page rebuilt it.
    pub page: Observation,
    pub id: String,
    pub name: String,
    pub picture: Result<Vec<u8>, String>,
}
