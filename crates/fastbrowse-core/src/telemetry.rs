//! Spend and call accounting against `Limits`, checked before each call rather
//! than discovered after, and the trace a run keeps of why it went the way it did.
//!
//! A `Ledger`'s counters sit behind a mutex so the clients a run calls side by side can reserve against it from any
//! thread. A reservation is checked against the receipts recorded when it is made.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use serde_json::{Map, Value};

use crate::models::{BudgetResource, BudgetStop, CostBreakdown, CostComponent, CostLine, Limits, Status};
use crate::py::json::float_str;
use crate::safety::Redactor;

/// A limit as someone typed it: fixed-point, where `str` would print `1e-05` for a small one. This is
/// `format(Decimal(repr(amount)), "f")`.
pub fn dollars(amount: f64) -> String {
    let written = float_str(amount);
    let Some((mantissa, exponent)) = written.split_once('e') else { return written };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let (whole, fraction) = mantissa.trim_start_matches('-').split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let point = whole.len() as i32 + exponent;
    let body = if point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else if point as usize >= digits.len() {
        format!("{digits}{}", "0".repeat(point as usize - digits.len()))
    } else {
        format!("{}.{}", &digits[..point as usize], &digits[point as usize..])
    };
    format!("{}{body}", if negative { "-" } else { "" })
}

/// A limit was reached; the run ends `budget_exceeded`, naming which.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{reason}")]
pub struct BudgetExceeded {
    pub reason: String,
    pub budget: BudgetStop,
}

impl crate::models::FailureKind for BudgetExceeded {
    fn failure_kind(&self) -> String {
        self.budget.failure_kind()
    }
}

impl BudgetExceeded {
    fn new(reason: String, resource: BudgetResource, limit: f64) -> Self {
        BudgetExceeded { reason, budget: BudgetStop { resource, limit } }
    }

    pub fn status(&self) -> Status {
        Status::BudgetExceeded
    }
}

/// The counters a ledger keeps.
#[derive(Debug, Clone, Default)]
pub struct LedgerState {
    pub lines: Vec<CostLine>,
    pub steps: i64,
    pub jev_calls: i64,
    pub llm_calls: i64,
    /// What the run's cloud browser and its proxy have cost so far, by the service's latest reading. Each reading
    /// replaces the one before, and it is no cost line: the lines the stop reports are the bill, and a line here as
    /// well would count it twice.
    pub browser_dollars: f64,
}

impl LedgerState {
    /// The spend a dollar limit is held against: every priced line and the cloud browser's cost so far.
    fn spent(&self) -> f64 {
        breakdown(self).known_dollars() + self.browser_dollars
    }
}

#[derive(Debug)]
pub struct Ledger {
    /// What the run may still spend, which every check enforces.
    pub limits: Limits,
    /// The limits as the caller set them, which every stop names: a run that carries on after a fetched attempt
    /// enforces what is left of them but stops on the limit the caller chose.
    stated: Limits,
    /// When the run's clock started; None while it has not, so no call can run over a time limit before the run
    /// takes the ledger over.
    started: Arc<Mutex<Option<Instant>>>,
    state: Arc<Mutex<LedgerState>>,
    /// Set by the browser reading that brings the spend to the dollar limit. The limit is otherwise checked only
    /// between actions, so a long step or an approval held for a person let the browser bill on past it.
    browser_reached: Arc<tokio::sync::watch::Sender<Option<BudgetExceeded>>>,
}

impl Ledger {
    pub fn new(limits: Limits) -> Ledger {
        Ledger::continuing(limits.clone(), limits)
    }

    /// A ledger for a run that carries on a budget `stated` of which only `allowance` is left.
    pub fn continuing(stated: Limits, allowance: Limits) -> Ledger {
        Ledger {
            limits: allowance,
            stated,
            started: Arc::new(Mutex::new(Some(Instant::now()))),
            state: Arc::new(Mutex::new(LedgerState::default())),
            browser_reached: Arc::new(tokio::sync::watch::Sender::new(None)),
        }
    }

    /// Final reporting spends calls and dollars but performs no further browser steps.
    pub fn for_answer(&self) -> Ledger {
        Ledger {
            limits: Limits { max_steps: None, ..self.limits.clone() },
            stated: self.stated.clone(),
            started: self.started.clone(),
            state: self.state.clone(),
            browser_reached: self.browser_reached.clone(),
        }
    }

    /// The limits as the caller set them, for a stop to name.
    pub fn stated(&self) -> &Limits {
        &self.stated
    }

    pub fn started(&self) -> Option<Instant> {
        *self.started.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Start the clock at `at`, or stop it with None.
    pub fn set_started(&self, at: Option<Instant>) {
        *self.started.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = at;
    }

    /// The counters, for a caller that counts a step or reads a total.
    pub fn state(&self) -> MutexGuard<'_, LedgerState> {
        // A panic while the lock was held leaves counters that are still the best record there is.
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Hold the cloud browser's cost so far, by the service's latest `dollars`, against the dollar limit. A reading
    /// that brings the spend to the limit ends the run at once, through [`Ledger::browser_reached`].
    pub fn meter_browser(&self, dollars: f64) {
        let mut state = self.state();
        state.browser_dollars = dollars;
        if let Some(max) = self.limits.max_dollars
            && state.spent() >= max
        {
            self.browser_reached.send_replace(Some(spend_reached(self.stated.max_dollars.unwrap_or(max), &state)));
        }
    }

    /// The stop for a browser reading that brought the spend to the dollar limit, once one has; pending until then.
    pub async fn browser_reached(&self) -> BudgetExceeded {
        let mut watching = self.browser_reached.subscribe();
        // Cloned out at once: the guard `wait_for` returns cannot be held across an await.
        let reached = watching.wait_for(Option::is_some).await.ok().and_then(|stop| stop.clone());
        match reached {
            Some(stop) => stop,
            // The sender lives as long as this ledger, which the caller borrows, so this is never reached.
            None => std::future::pending().await,
        }
    }

    /// Refuse calls that would break a limit; `record` the actual lines afterwards.
    ///
    /// Calls sent together are reserved together, so a limit reached partway counts none of them.
    ///
    /// A Jev or LLM request for a decision the page redrew under is refused unsent by the run's clients, so it reserves
    /// nothing.
    pub fn reserve(&self, component: CostComponent, estimate_dollars: f64, calls: i64) -> Result<(), BudgetExceeded> {
        let gated = match component {
            CostComponent::Jev | CostComponent::Llm => true,
            CostComponent::Browser | CostComponent::Proxy => false,
        };
        if gated && crate::superseding::superseded() {
            return Ok(());
        }
        let mut state = self.state();
        match component {
            CostComponent::Jev => {
                if let Some(max) = self.limits.max_jev_calls.filter(|max| state.jev_calls + calls > *max) {
                    let max = self.stated.max_jev_calls.unwrap_or(max);
                    return Err(BudgetExceeded::new(
                        format!("Jev call limit {max} reached"),
                        BudgetResource::JevCalls,
                        max as f64,
                    ));
                }
            }
            CostComponent::Llm => {
                if let Some(max) = self.limits.max_llm_calls.filter(|max| state.llm_calls + calls > *max) {
                    let max = self.stated.max_llm_calls.unwrap_or(max);
                    return Err(BudgetExceeded::new(
                        format!("LLM call limit {max} reached"),
                        BudgetResource::LlmCalls,
                        max as f64,
                    ));
                }
            }
            CostComponent::Browser | CostComponent::Proxy => {}
        }
        self.check_state(&state, estimate_dollars)?;
        if let Some(max) = self.limits.max_dollars
            && state.spent() >= max
        {
            return Err(spend_reached(self.stated.max_dollars.unwrap_or(max), &state));
        }
        // Failed requests still consume a call, including retries after an input-size rejection.
        match component {
            CostComponent::Jev => state.jev_calls += calls,
            CostComponent::Llm => state.llm_calls += calls,
            CostComponent::Browser | CostComponent::Proxy => {}
        }
        Ok(())
    }

    /// Whether a dollar or call cap is set. A call is checked against the receipts recorded when it reserves, so two
    /// calls sent side by side each pass before either records: under a cap, a call that waited on a sibling's
    /// receipt must keep waiting, or the sibling's spend goes uncounted.
    pub fn capped(&self) -> bool {
        let limits = &self.limits;
        limits.max_dollars.is_some() || limits.max_llm_calls.is_some() || limits.max_jev_calls.is_some()
    }

    pub fn check(&self, extra_dollars: f64) -> Result<(), BudgetExceeded> {
        self.check_state(&self.state(), extra_dollars)
    }

    fn check_state(&self, state: &LedgerState, extra_dollars: f64) -> Result<(), BudgetExceeded> {
        let limits = &self.limits;
        if let Some(max) = limits.max_seconds
            && self.started().is_some_and(|started| started.elapsed().as_secs_f64() > max)
        {
            let max = self.stated.max_seconds.unwrap_or(max);
            return Err(BudgetExceeded::new(
                format!("time limit {}s reached", float_str(max)),
                BudgetResource::Seconds,
                max,
            ));
        }
        check_spend(limits, &self.stated, state, extra_dollars)?;
        if let Some(max) = limits.max_steps.filter(|max| state.steps >= *max) {
            let max = self.stated.max_steps.unwrap_or(max);
            return Err(BudgetExceeded::new(format!("step limit {max} reached"), BudgetResource::Steps, max as f64));
        }
        Ok(())
    }

    /// Check settled costs without treating a finished step allowance as another operation.
    pub fn check_spend(&self, extra_dollars: f64) -> Result<(), BudgetExceeded> {
        check_spend(&self.limits, &self.stated, &self.state(), extra_dollars)
    }

    /// Keep the lines, then check: a receipt that breaks a limit is still recorded, so the result reports it.
    pub fn record(&self, lines: impl IntoIterator<Item = CostLine>) -> Result<(), BudgetExceeded> {
        let mut state = self.state();
        state.lines.extend(lines);
        self.check_state(&state, 0.0)
    }

    pub fn breakdown(&self) -> CostBreakdown {
        breakdown(&self.state())
    }

    /// What a dollar limit counts as spent so far, or None while a call's cost is unknown.
    pub fn spent(&self) -> Option<f64> {
        let state = self.state();
        (!breakdown(&state).has_unknown()).then(|| state.spent())
    }
}

fn breakdown(state: &LedgerState) -> CostBreakdown {
    CostBreakdown { lines: state.lines.clone() }
}

/// The browser's share is named when it has one: the model calls alone can be far under the limit that ended the run.
fn spend_reached(max: f64, state: &LedgerState) -> BudgetExceeded {
    let mut reason = format!("spend limit ${} reached", dollars(max));
    if state.browser_dollars > 0.0 {
        reason.push_str(&format!("; the cloud browser and its proxy had cost ${:.4}", state.browser_dollars));
    }
    BudgetExceeded::new(reason, BudgetResource::Dollars, max)
}

/// Check `state` against the allowance in `limits`, naming the limit as `stated` when one is reached.
fn check_spend(
    limits: &Limits,
    stated: &Limits,
    state: &LedgerState,
    extra_dollars: f64,
) -> Result<(), BudgetExceeded> {
    if let Some(allowance) = limits.max_dollars {
        let max = stated.max_dollars.unwrap_or(allowance);
        // An unpriced call could have spent anything, so a dollar cap cannot be enforced past it.
        if breakdown(state).has_unknown() {
            return Err(BudgetExceeded::new(
                format!("spend limit ${} cannot be enforced: a call reported no cost", dollars(max)),
                BudgetResource::Dollars,
                max,
            ));
        }
        if state.spent() + extra_dollars > allowance {
            return Err(spend_reached(max, state));
        }
    }
    Ok(())
}

/// Seconds since the first trace in this process: the clock `began` and `ended` are read on, as `monotonic()`.
pub fn monotonic() -> f64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// `TRACE_ENV`: where a run writes its trace as JSON lines: `-` or `1` for stderr, `0` for nowhere, otherwise a file path
/// appended to.
pub const TRACE_ENV: &str = "FASTBROWSE_TRACE";

type Sink = Mutex<Box<dyn std::io::Write + Send>>;

/// The process's trace destination once [`trace_to`] set one.
static SINK: OnceLock<Sink> = OnceLock::new();

/// Write every trace event as one JSON line, to stderr for `-` or `1` and otherwise appended to the file
/// named.
///
/// The events say why a run went the way it did: each model call with its purpose, schema and timing, which reader
/// answered a read and why, every check's scores, recoveries and their reasons. They carry ids, verdicts, redacted
/// addresses, requirement texts and control labels, and the `http` events hold each model request and reply in full,
/// page text and screenshots included, so treat the file as you would the pages. With no destination the `FASTBROWSE_TRACE` environment variable is used, and an unset or empty one changes nothing.
pub fn trace_to(destination: Option<&str>) -> std::io::Result<()> {
    let destination = match destination {
        Some(destination) => destination.to_string(),
        None => std::env::var(TRACE_ENV).unwrap_or_default(),
    };
    if destination.is_empty() || destination == "0" || SINK.get().is_some() {
        return Ok(());
    }
    let stream: Box<dyn std::io::Write + Send> = if destination == "-" || destination == "1" {
        Box::new(std::io::stderr())
    } else {
        Box::new(std::fs::OpenOptions::new().create(true).append(true).open(&destination)?)
    };
    let _ = SINK.set(Mutex::new(stream));
    Ok(())
}

/// One event as a JSON line: when it was made, then the event.
fn write_line(stream: &mut dyn std::io::Write, record: &Map<String, Value>) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |at| at.as_secs_f64());
    let mut line = Map::new();
    line.insert("at".into(), crate::py::round(now, 3).into());
    line.extend(record.iter().map(|(key, value)| (key.clone(), value.clone())));
    // A trace that cannot be written is the trace's loss, never the run's.
    let _ = writeln!(stream, "{}", crate::py::json::dumps(&Value::Object(line))).and_then(|()| stream.flush());
}

/// Why a run went the way it did, one record per judgement, for evals to keep beside each result: ids, verdicts,
/// scores and redacted addresses. The `http` events hold each model request and reply in full, page text included.
///
/// A run owns its `Trace` and hands it to what it calls, so runs that overlap keep separate traces. A disabled one
/// builds nothing unless [`trace_to`] set a destination for the process, which every trace writes to.
#[derive(Debug, Clone, Default)]
pub struct Trace {
    events: Option<Arc<Mutex<Vec<Value>>>>,
    /// This run's own file, written as events are made, beside the process's destination if it has one. Every clone
    /// shares the one handle, so [`Trace::close`] shuts it for all of them.
    file: Option<Arc<Mutex<Option<std::fs::File>>>>,
    /// The run's secrets. Every clone of a run's trace shares them, so an event made anywhere in the run, by the loop,
    /// a reader or a check, is redacted as it is written rather than wherever its fields were built.
    redactor: Option<Arc<Mutex<Redactor>>>,
}

impl Trace {
    /// A trace that keeps nothing.
    pub fn disabled() -> Trace {
        Trace { events: None, file: None, redactor: None }
    }

    /// `traced()`: a trace that keeps every record made through it or a clone of it.
    pub fn collecting() -> Trace {
        Trace { events: Some(Arc::new(Mutex::new(Vec::new()))), file: None, redactor: None }
    }

    /// A trace that writes every record made through it or a clone of it to `file` as a JSON line when it is made, so a
    /// run that dies part way still leaves what it had done.
    pub fn writing_to(file: std::fs::File) -> Trace {
        Trace { events: None, file: Some(Arc::new(Mutex::new(Some(file)))), redactor: None }
    }

    /// Close this trace's file for every clone of it; events made afterwards are not written. Parts of a run, such as
    /// the extension relay's reader, can outlive the run with a clone in hand, and Windows refuses to delete a file
    /// still open, so a run's file is closed before it is removed.
    pub fn close(&self) {
        if let Some(file) = &self.file {
            file.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        }
    }

    /// This trace, redacting with `redactor` from now on.
    pub fn redacting(self, redactor: Arc<Mutex<Redactor>>) -> Trace {
        Trace { redactor: Some(redactor), ..self }
    }

    /// The secrets this trace redacts, for whatever else in the run holds them.
    pub fn redactor(&self) -> Option<Arc<Mutex<Redactor>>> {
        self.redactor.clone()
    }

    pub fn enabled(&self) -> bool {
        self.events.is_some() || self.file.is_some() || SINK.get().is_some()
    }

    /// Record one event. The fields are built only when the trace keeps or writes them.
    pub fn event(&self, event: &str, fields: impl FnOnce() -> Map<String, Value>) {
        let sink = SINK.get();
        if self.events.is_none() && self.file.is_none() && sink.is_none() {
            return;
        }
        let mut record = Map::new();
        record.insert("event".into(), event.into());
        record.extend(fields());
        if let Some(redactor) = &self.redactor {
            let redactor = redactor.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            record.values_mut().for_each(|value| redactor.redact_value(value));
        }
        if let Some(sink) = sink {
            write_line(&mut **sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()), &record);
        }
        if let Some(file) = &self.file
            && let Some(file) = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_mut()
        {
            write_line(file, &record);
        }
        if let Some(events) = &self.events {
            events.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(Value::Object(record));
        }
    }

    /// Every record kept so far.
    pub fn events(&self) -> Vec<Value> {
        self.events
            .as_ref()
            .map_or_else(Vec::new, |events| events.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone())
    }

    /// Trace one model call's span on every exit, with how it ended.
    ///
    /// Calls overlap, so summed seconds per kind of call cannot say which of them a run was waiting on; each span can.
    /// A failed or cancelled call is billed too, and left out of the trace it made the time look free. A future
    /// dropped before it finished is the cancelled one.
    pub async fn call_span<T, E, F>(&self, call: &str, fields: Map<String, Value>, future: F) -> Result<T, E>
    where
        F: Future<Output = Result<T, E>>,
    {
        let mut span = Span { trace: self, call, fields: Some(fields), began: monotonic(), outcome: "cancelled" };
        let result = future.await;
        span.outcome = if result.is_ok() { "ok" } else { "error" };
        result
    }

    /// Trace how long the run waited on one phase of a step, on the clock `call` spans use, so a run's time can be
    /// split into what it waited on: a browser round trip is in no model call's span. A phase dropped before it
    /// finished is traced too, as a redraw drops one.
    pub async fn phase<F: Future>(&self, phase: &'static str, future: F) -> F::Output {
        let _phase = Phase { trace: self, phase, began: monotonic() };
        future.await
    }
}

struct Phase<'a> {
    trace: &'a Trace,
    phase: &'static str,
    began: f64,
}

impl Drop for Phase<'_> {
    fn drop(&mut self) {
        self.trace.event("phase", || {
            let mut record = Map::new();
            record.insert("phase".into(), self.phase.into());
            record.insert("began".into(), self.began.into());
            record.insert("ended".into(), monotonic().into());
            record
        });
    }
}

struct Span<'a> {
    trace: &'a Trace,
    call: &'a str,
    fields: Option<Map<String, Value>>,
    began: f64,
    outcome: &'static str,
}

impl Drop for Span<'_> {
    fn drop(&mut self) {
        let fields = self.fields.take().unwrap_or_default();
        self.trace.event("call", || {
            let mut record = Map::new();
            record.insert("call".into(), self.call.into());
            record.extend(fields);
            record.insert("began".into(), self.began.into());
            record.insert("ended".into(), monotonic().into());
            record.insert("outcome".into(), self.outcome.into());
            record
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::CostBasis;
    use crate::testing::block_on;
    use serde_json::json;

    #[test]
    fn test_the_spend_limit_is_printed_as_a_currency_amount() {
        for (limit, shown) in [(0.00001, "0.00001"), (0.25, "0.25"), (1.0, "1.0"), (0.5, "0.5"), (12.5, "12.5")] {
            let ledger = Ledger::new(Limits { max_dollars: Some(limit), ..Limits::default() });
            let error =
                ledger.record([CostLine::new(CostComponent::Llm, CostBasis::Metered, Some(limit + 1.0))]).unwrap_err();
            assert_eq!(error.to_string(), format!("spend limit ${shown} reached"));
        }
        assert_eq!(dollars(1e16), "10000000000000000");
        assert_eq!(dollars(1.5e-7), "0.00000015");
    }

    #[test]
    fn test_budget_stop_names_the_exhausted_limit() {
        let ledger = Ledger::new(Limits { max_steps: Some(1), ..Limits::default() });
        ledger.state().steps = 1;
        let error = ledger.check(0.0).unwrap_err();
        assert_eq!(error.budget.resource, BudgetResource::Steps);
        assert_eq!(error.budget.limit, 1.0);
        assert_eq!(error.status(), Status::BudgetExceeded);
    }

    #[test]
    fn final_reporting_shares_receipts_and_keeps_spend_and_call_limits() {
        let ledger = Ledger::new(Limits {
            max_steps: Some(1),
            max_dollars: Some(1.0),
            max_llm_calls: Some(1),
            ..Limits::default()
        });
        ledger.state().steps = 1;
        let reporting = ledger.for_answer();
        reporting.reserve(CostComponent::Llm, 0.25, 1).unwrap();
        reporting.record([CostLine::new(CostComponent::Llm, CostBasis::Metered, Some(0.25))]).unwrap();
        assert_eq!(ledger.breakdown().known_dollars(), 0.25);
        assert_eq!(ledger.state().llm_calls, 1);
        assert_eq!(
            reporting.reserve(CostComponent::Llm, 0.0, 1).unwrap_err().budget.resource,
            BudgetResource::LlmCalls
        );
        assert_eq!(reporting.reserve(CostComponent::Jev, 1.0, 1).unwrap_err().budget.resource, BudgetResource::Dollars);
        assert_eq!(ledger.check(0.0).unwrap_err().budget.resource, BudgetResource::Steps);
    }

    /// A recent.design run spent $0.05 on models and $1.40 on proxy traffic under a $0.05 limit (#1797).
    #[test]
    fn a_cloud_browsers_cost_so_far_counts_against_the_spend_limit_and_is_no_cost_line() {
        let ledger = Ledger::new(Limits { max_dollars: Some(0.10), ..Limits::default() });
        ledger.record([CostLine::new(CostComponent::Llm, CostBasis::Metered, Some(0.02))]).unwrap();
        ledger.meter_browser(0.05);
        ledger.check(0.0).unwrap();
        // The next reading replaces the last: 0.02 + 0.07, not 0.02 + 0.05 + 0.07.
        ledger.meter_browser(0.07);
        ledger.check(0.0).unwrap();
        assert!(ledger.browser_reached.borrow().is_none());
        assert!((ledger.spent().unwrap() - 0.09).abs() < 1e-12);
        assert_eq!(ledger.breakdown().known_dollars(), 0.02);
        // The calls that write the answer are held to it too.
        let reporting = ledger.for_answer();
        ledger.meter_browser(0.09);
        // The reading that reaches the limit ends the run without waiting for the next step's check.
        let reached = block_on(reporting.browser_reached());
        for error in [
            reached,
            ledger.check(0.0).unwrap_err(),
            ledger.check_spend(0.0).unwrap_err(),
            reporting.reserve(CostComponent::Llm, 0.0, 1).unwrap_err(),
        ] {
            assert_eq!(error.budget, BudgetStop { resource: BudgetResource::Dollars, limit: 0.10 });
            assert_eq!(error.to_string(), "spend limit $0.1 reached; the cloud browser and its proxy had cost $0.0900");
        }
        // With no dollar limit a reading stops nothing.
        let unlimited = Ledger::new(Limits::default());
        unlimited.meter_browser(50.0);
        unlimited.check(0.0).unwrap();
        assert!(unlimited.browser_reached.borrow().is_none());
        let _ = unlimited.record([CostLine::new(CostComponent::Llm, CostBasis::Unknown, None)]);
        assert_eq!(unlimited.spent(), None);
    }

    #[test]
    fn calls_sent_together_are_reserved_together() {
        let ledger = Ledger::new(Limits { max_jev_calls: Some(3), ..Limits::default() });
        ledger.reserve(CostComponent::Jev, 0.0, 2).unwrap();
        let error = ledger.reserve(CostComponent::Jev, 0.0, 2).unwrap_err();
        assert_eq!(error.to_string(), "Jev call limit 3 reached");
        assert_eq!(ledger.state().jev_calls, 2);
        assert!(ledger.capped());
    }

    #[test]
    fn an_unpriced_call_makes_a_dollar_cap_unenforceable() {
        let ledger = Ledger::new(Limits { max_dollars: Some(1.0), ..Limits::default() });
        let error = ledger.record([CostLine::new(CostComponent::Llm, CostBasis::Unknown, None)]).unwrap_err();
        assert_eq!(error.to_string(), "spend limit $1.0 cannot be enforced: a call reported no cost");
        assert_eq!(ledger.breakdown().lines.len(), 1, "the receipt is kept");
    }

    #[test]
    fn a_span_records_how_the_call_ended() {
        let trace = Trace::collecting();
        let ok: Result<u8, ()> = block_on(trace.call_span("llm:read", Map::new(), async { Ok(1) }));
        assert_eq!(ok, Ok(1));
        let _: Result<u8, &str> = block_on(trace.call_span("jev", Map::new(), async { Err("no") }));
        drop(trace.call_span("jev", Map::new(), async { Ok::<u8, ()>(1) }));
        let outcomes: Vec<Value> = trace.events().iter().map(|e| e["outcome"].clone()).collect();
        assert_eq!(outcomes, [json!("ok"), json!("error")], "a span never polled was never begun");
        assert!(Trace::disabled().events().is_empty());
    }

    /// A model request's body carries map keys the caller chose (an input's name, a field of its output schema), and
    /// a trace redacted only values, so a password learnt from such a key was written whole as the key (#1381).
    #[test]
    fn a_traced_event_redacts_its_keys_as_well_as_its_values() {
        let mut redactor = Redactor::default();
        redactor.register_address("https://ops:tr4ce-pw@h.test/");
        let trace = Trace::collecting().redacting(Arc::new(Mutex::new(redactor)));
        trace.event("http", || {
            let mut fields = Map::new();
            fields.insert("request".into(), json!({"inputs": {"https://ops:tr4ce-pw@h.test/": "v", "tr4ce-pw": 1}}));
            fields
        });
        let written = trace.events()[0].to_string();
        assert!(!written.contains("tr4ce-pw"), "{written}");
    }

    #[test]
    fn a_file_trace_writes_each_event_as_it_is_made() {
        let path = std::env::temp_dir().join(format!("fastbrowse-trace-test-{}.jsonl", std::process::id()));
        let trace = Trace::writing_to(std::fs::File::create(&path).unwrap());
        assert!(trace.enabled());
        trace.clone().event("first", || Map::from_iter([("n".into(), json!(1))]));
        let written = std::fs::read_to_string(&path).unwrap();
        // Closing one handle closes the file for a clone that outlives the run, which then writes nothing.
        let late = trace.clone();
        trace.close();
        late.event("late", Map::new);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
        std::fs::remove_file(&path).unwrap();
        let line: Value = serde_json::from_str(written.lines().next().unwrap()).unwrap();
        assert_eq!(
            (line["event"].clone(), line["n"].clone()),
            (json!("first"), json!(1)),
            "a clone writes to the same file"
        );
        assert!(trace.events().is_empty(), "nothing is held in memory");
    }

    #[test]
    fn a_dropped_call_is_cancelled() {
        let trace = Trace::collecting();
        let mut future = Box::pin(trace.call_span("jev", Map::new(), std::future::pending::<Result<(), ()>>()));
        let waker = std::task::Waker::noop();
        assert!(future.as_mut().poll(&mut std::task::Context::from_waker(waker)).is_pending());
        drop(future);
        assert_eq!(trace.events()[0]["outcome"], "cancelled");
    }
}
