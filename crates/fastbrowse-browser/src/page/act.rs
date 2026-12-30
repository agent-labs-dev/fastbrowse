//! `CdpPage.act` and every action it dispatches, with the hit tests and freshness guards in front of them.

use std::collections::HashSet;
use std::future::Future;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use data_encoding::BASE64;
use fastbrowse_core::keys;
use fastbrowse_core::models::{Attachment, Operation, StepFailure, StepOutcome};
use fastbrowse_core::page::{ActResult, Action, DragPath, FillReceiver, NATIVE_DATE_INPUT_TYPES, Observation};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

use super::scripts::{
    ACTIVATION_KEY_JS, BLUR_JS, COVER_JS, DEEP_HIT_JS, GUARD_HOLDS_JS, HANDED_FOCUS_JS, HIT_TEST_JS,
    LEAVE_SUGGESTING_FIELD_JS, OBSTRUCTIONS, OWNED_JS, PRESENTED_JS, SELECT_TEXT_JS, SUGGESTS_JS, TOP_RECT_JS,
    UNCOVER_JS, py_float,
};
use super::{BackTarget, CdpPage, Target, truthy, value_str};
use crate::cdp::{CDP_REPLY_SECONDS, process_of, secs, split_frame};
use crate::error::{BrowserError, Failure};
use crate::session::{BrowserSession, py_json};
use crate::urlsplit::urlsplit;
use crate::warn;

const TARGET_STABILITY_SECONDS: f64 = 1.0;
/// Points the pointer travels through between a drag's press and its release.
const DRAG_STEPS: u32 = 12;
/// Pause between a drag's moves, so the renderer reads travel and not one teleport to the target.
const DRAG_STEP_SECONDS: f64 = 0.01;
/// Bound on the measuring call that also waits for a drawn frame, out of the page's reach.
const MEASURE_DRAWN_SECONDS: f64 = 2.0;

/// How long a viewport a measurement returned is still taken as true of that frame. A resize between actions is the
/// one thing a kept value gets wrong, so it is kept only this long; past it the size is read again.
const VIEWPORT_FRESH_SECONDS: f64 = 2.0;
/// A deadline, not a wait: focus normally lands in one or two ticks. A loaded CI runner took over 0.3s.
const FOCUS_SETTLE_SECONDS: f64 = 1.0;
/// Long enough for a suggestion request to come back over a slow connection, and paid only by a field that
/// advertises a popup at all.
const SUGGESTION_SECONDS: f64 = 1.2;
/// A lazily built menu or dialog arrived 0.15-0.7s after the click on the pages this was measured on. Paid only by a
/// control that advertised a popup and had not opened one yet.
const POPUP_SECONDS: f64 = 1.2;
/// The longest an editor that took a paste is given to draw it. A deadline, not a wait: the first change it draws ends
/// it, and one that draws nothing is given the text again.
const PASTE_SECONDS: f64 = 1.2;
/// Hold back the new tab a click on `id`'s link would open, when it is a plain http(s) link to a new browsing context.
/// The listener sits on the window, after the page's own handlers: a handler that cancels the click keeps it
/// cancelled, one that stops it propagating leaves it to Chrome, and the link is checked again as the click left it.
/// It handles only the next trusted click, the one the run dispatches, so a step that never reads it back leaves
/// later clicks alone. `releaseNewTab` removes it and answers the address held, if any. A link in a frame that may not
/// open a popup (a sandbox without `allow-popups` on it or an ancestor, or an opaque origin) or in one whose sandbox
/// cannot be read (a cross-origin ancestor) is left to Chrome, which refuses or inherits it as that frame requires: a
/// tab created for it would carry none of those limits.
const HOLD_NEW_TAB_JS: &str = "(id => { \
    const r = window.__fastbrowse; \
    const e = r?.nodes.get(id); \
    const link = e?.closest('a[href],area[href]'); \
    const opens = () => { \
        const name = (link.hasAttribute('target') ? link.getAttribute('target') \
            : link.ownerDocument.querySelector('base[target]')?.getAttribute('target')) ?? ''; \
        return name.trim().toLowerCase() === '_blank' && !link.hasAttribute('download') \
            && ['http:', 'https:'].includes(link.protocol); \
    }; \
    if (!link || !opens()) return false; \
    const view = link.ownerDocument.defaultView; \
    const popups = () => { \
        if (view.origin === 'null') return false; \
        for (let w = view; w !== w.top; w = w.parent) { \
            let frame = null; \
            try { frame = w.frameElement; } catch (_) {} \
            if (!frame || (frame.sandbox && !frame.sandbox.contains('allow-popups'))) return false; \
        } \
        return true; \
    }; \
    if (!popups()) return false; \
    r.releaseNewTab?.(); \
    let url = null; \
    const answer = () => { view.removeEventListener('click', listener); \
        if (r.releaseNewTab === answer) delete r.releaseNewTab; return url; }; \
    const listener = event => { \
        if (!event.isTrusted) return; \
        view.removeEventListener('click', listener); \
        if (event.button !== 0 || event.defaultPrevented || !event.composedPath().includes(link) || !opens()) return; \
        event.preventDefault(); \
        url = link.href; \
    }; \
    view.addEventListener('click', listener); \
    r.releaseNewTab = answer; \
    return true; \
})";
const RELEASE_NEW_TAB_JS: &str = "window.__fastbrowse?.releaseNewTab?.() ?? null";
/// A read the page answers only while its renderer is alive. A press nobody reported is a dropped click only when this
/// was answered: a hung renderer reports nothing either.
const PRESS_LIVE_JS: &str = "typeof window.__fastbrowse";
/// A download's bytes are taken off the paused response in a task of its own, which normally finishes before the
/// click's settle does. Paid only by a click whose own input began a navigation and left the page unchanged.
const DOWNLOAD_SETTLE_SECONDS: f64 = 1.5;
const CHANGED: &str = "control changed before keyboard use";
const UNCHANGED: &str = "the page did not change";
const REPLACED: &str = "control changed since observation";
const OUT_OF_DATE: &str = "observation is out of date";

/// How far an action had got when the document it was working in went away.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Sent {
    /// Only measurements: the page is as the action found it.
    #[default]
    Nothing,
    /// The press that focuses a field, and none of its text.
    Pressed,
    /// The action itself, whose effect only the document that is gone could tell.
    Acted,
}

/// What is known of an action its document did not outlive. It counts as executed, so an irreversible one is not taken
/// for undone and sent again.
fn cut_off(operation: Operation) -> String {
    format!(
        "the {} was sent, but the document it was sent to went away before it could be checked, so whether it took \
         effect is not known; read the page before repeating it",
        operation.as_str()
    )
}
/// How long one evaluation holds a WAIT's watch before arming it again: well inside `CDP_COMMAND_SECONDS`, past which
/// a command the page has not answered counts against it as a hung page. The watch's lease is twice this.
const WAIT_ARM_SECONDS: f64 = CDP_REPLY_SECONDS;
/// The events besides mutations that can change what a WAIT compares: the fingerprint holds the scroll positions,
/// and the players' state is the observation's. Media and scroll events do not bubble, so they are captured on each
/// document walked. A same-document navigation is heard on the window's navigation object.
const WAIT_EVENTS_JS: &str = "['scroll', 'play', 'pause', 'ended', 'volumechange', 'durationchange']";
/// How often a WAIT's watch samples the fingerprint beside the events it hears, in seconds. This is not a bound on
/// the wait: it is the delay before a change that raises no event, such as a `checked` property written by a script,
/// is seen.
const WAIT_SAMPLE_SECONDS: f64 = 0.5;
/// Each WAIT's watch has its own name in the page, so one a cancelled wait left behind is never taken for the next.
static NEXT_WAIT: AtomicU64 = AtomicU64::new(0);

/// Removes a WAIT's watch from every session it was installed in when the wait is dropped before it finished, as
/// when the run's deadline or a stop cancels the step: a watch left installed would sample the page on every mutation
/// until its lease ran out.
struct WaitCleanup {
    session: BrowserSession,
    finish: String,
    sessions: Vec<String>,
}

impl Drop for WaitCleanup {
    fn drop(&mut self) {
        // A dialog freezes the renderer, and a command sent to it then waits out its deadline.
        if self.session.pending_dialog().is_some() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        for session_id in std::mem::take(&mut self.sessions) {
            let (session, finish) = (self.session.clone(), self.finish.clone());
            runtime.spawn(async move {
                let params = json!({"expression": finish, "returnByValue": true});
                let _ = session.evaluate_read(&session_id, params).await;
            });
        }
    }
}

/// Why a drag into or out of such a frame is not made.
const FRAME_DRAG: &str = "dragging is not supported in this embedded frame, so nothing was pressed: use a click or the \
keyboard on its controls instead";

/// Why a frame drawn under perspective is not pressed into.
const FRAME_WARPED: &str = "the control's frame is drawn with a transform that no press can be aimed through";

/// Why a control in a frame read as a session of its own was not pressed, though nothing in the frame covers it.
const FRAME_COVERED: &str = "something the page around the control's frame draws covers it";

/// What a WAIT saw. `semantic` is a change an observation shows: the fingerprint, a player's state, a navigation, a
/// frame or a dialog. `clock` is only a player's clock having moved, which is time passing and not progress, so the
/// two are kept apart and the result never has to be read back out of the step's detail text.
#[derive(Clone, Copy, Default)]
struct Waited {
    semantic: bool,
    clock: bool,
}

/// Whether an action failed because the document its target was in is gone: the page navigated, or the target's `frame`,
/// in a process of its own, left the page. Any other session that is gone is the tab itself.
fn document_lost(error: &BrowserError, frame: Option<&str>) -> bool {
    match error {
        BrowserError::ContextLost(_) => true,
        BrowserError::SessionGone { session, .. } => frame == Some(session),
        _ => false,
    }
}

/// A failure that ends the run's wait instead of counting as the page changing: the browser is gone or the tab hangs.
fn fatal_wait_error(error: &BrowserError) -> bool {
    error.is_unavailable() || matches!(error, BrowserError::PageUnresponsive(_))
}

/// Where a hit test found a control: a point of it, covered, still scrolling, or gone (`None` in Python).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Point {
    At(f64, f64),
    Covered,
    Unsettled,
    Gone,
}

/// A key an action presses.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    Enter,
    Escape,
    Space,
    Chord { modifiers: i64, key: String },
}

impl Key {
    /// Parse a chord by the grammar the agent checks a copied key against ([`keys::chord`]).
    fn chord(value: &str) -> Result<Self, BrowserError> {
        let keys::Chord { modifiers, key } = keys::chord(value).map_err(|error| {
            let reason = match error {
                keys::ChordError::RepeatedModifier => "key/repeated-modifier",
                keys::ChordError::NotAKey(_) => "key/unknown",
            };
            BrowserError::failed(reason, error.to_string())
        })?;
        Ok(Self::Chord { modifiers, key })
    }

    /// Its DOM key, code, text and optional Windows virtual key code, plus the CDP modifier bitmask.
    fn cdp(&self) -> (String, String, String, Option<i64>, i64) {
        let (key, modifiers) = match self {
            Self::Enter => ("Enter", 0),
            Self::Escape => ("Escape", 0),
            Self::Space => (" ", 0),
            Self::Chord { modifiers, key } => (key.as_str(), *modifiers),
        };
        let (code, virtual_key) = match key {
            "Enter" => ("Enter", Some(13)),
            "Escape" => ("Escape", Some(27)),
            " " => ("Space", Some(32)),
            "Backspace" => ("Backspace", Some(8)),
            "Tab" => ("Tab", Some(9)),
            "Delete" => ("Delete", Some(46)),
            "End" => ("End", Some(35)),
            "Home" => ("Home", Some(36)),
            "Insert" => ("Insert", Some(45)),
            "PageDown" => ("PageDown", Some(34)),
            "PageUp" => ("PageUp", Some(33)),
            "ArrowDown" => ("ArrowDown", Some(40)),
            "ArrowLeft" => ("ArrowLeft", Some(37)),
            "ArrowRight" => ("ArrowRight", Some(39)),
            "ArrowUp" => ("ArrowUp", Some(38)),
            value if value.len() == 1 && value.as_bytes()[0].is_ascii_alphabetic() => {
                let upper = value.to_ascii_uppercase();
                return (
                    key.to_string(),
                    format!("Key{upper}"),
                    if modifiers == 0 { key.to_string() } else { String::new() },
                    Some(value.to_ascii_uppercase().as_bytes()[0] as i64),
                    modifiers,
                );
            }
            value if value.len() == 1 && value.as_bytes()[0].is_ascii_digit() => {
                return (
                    key.to_string(),
                    format!("Digit{value}"),
                    if modifiers == 0 { key.to_string() } else { String::new() },
                    Some(value.as_bytes()[0] as i64),
                    modifiers,
                );
            }
            value => (value, None),
        };
        let text = if modifiers != 0 {
            String::new()
        } else {
            match key {
                "Enter" => "\r".into(),
                " " => " ".into(),
                value if value.chars().count() == 1 => value.to_string(),
                _ => String::new(),
            }
        };
        (key.to_string(), code.to_string(), text, virtual_key, modifiers)
    }
}

/// Where a covered control can be acted on: a point scrolled clear of the cover, the keyboard, or why nowhere.
enum Route {
    At(f64, f64),
    Keyboard,
    Refused(Outcome),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cover {
    Obstruction,
    Band,
    Other,
    None,
    Gone,
}

/// Bounds an input event Chrome never answers: a tab can leave it pending, delivered or not, for the whole command
/// deadline. The page is then read: one that answers carries on and shows what the event did, and one that does not
/// is hung and fails the action as `PageUnresponsive`.
const INPUT_REPLY_SECONDS: f64 = 10.0;

type Outcome = (StepOutcome, Option<String>, Option<StepFailure>);
/// A box in viewport CSS pixels: left, top, width, height.
type DragBox = (f64, f64, f64, f64);

const DRAG_BOX_JS: &str = "(e, topRect) => { \
    if (!e?.isConnected || !e.checkVisibility({checkOpacity:true,checkVisibilityCSS:true})) return null; \
    const r = topRect(e); if (!r) return null; \
    const left = Math.max(r.left, 0), top = Math.max(r.top, 0); \
    const right = Math.min(r.right, innerWidth), bottom = Math.min(r.bottom, innerHeight); \
    return right > left && bottom > top ? [left, top, right - left, bottom - top] : null; }";

/// A pressed left button. A drag that ends any way but its own release or cancel, on an error or a cancelled run,
/// lets go where it pressed, or Chrome keeps the button down and the run's next input lands as part of the stale drag.
struct Held {
    session: BrowserSession,
    session_id: String,
    at: (f64, f64),
    modifiers: i64,
    armed: bool,
}

impl Held {
    /// The drag has let go itself.
    fn done(&mut self) {
        self.armed = false;
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let (session, session_id) = (self.session.clone(), self.session_id.clone());
        let params = json!({"type": "mouseReleased", "x": self.at.0, "y": self.at.1, "button": "left", "clickCount": 1, "buttons": 0, "modifiers": self.modifiers});
        runtime.spawn(async move {
            let _ = session.send("Input.dispatchMouseEvent", params, Some(&session_id)).await;
        });
    }
}

pub(super) fn bad(shape: &str) -> BrowserError {
    BrowserError::failed("script/shape", format!("page script returned an unexpected {shape}"))
}

fn parse_point(value: &Value, unsettled: bool) -> Result<Point, BrowserError> {
    match value {
        Value::Null => Ok(Point::Gone),
        Value::String(s) if s == "covered" => Ok(Point::Covered),
        Value::String(s) if s == "unsettled" && unsettled => Ok(Point::Unsettled),
        Value::Array(xy) if xy.len() == 2 => match (xy[0].as_f64(), xy[1].as_f64()) {
            (Some(x), Some(y)) => Ok(Point::At(x, y)),
            _ => Err(bad("point")),
        },
        _ => Err(bad("point")),
    }
}

fn parse_cover(value: &Value) -> Result<Cover, BrowserError> {
    Ok(match value.as_str() {
        Some("obstruction") => Cover::Obstruction,
        Some("band") => Cover::Band,
        Some("other") => Cover::Other,
        Some("none") => Cover::None,
        None if value.is_null() => Cover::Gone,
        _ => return Err(bad("cover")),
    })
}

/// `[fingerprint, live guard, hit-test point, popup announced, opens a window, address, connected]`.
/// The address is the active page's own `location.href`, read in the same evaluation.
/// How `before_action` finds the point to act on: none, a point a press can land on, or a hover's point, where a
/// control nested in the target still lies inside it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hit {
    Skip,
    Press,
    Hover,
}

impl Hit {
    fn of(operation: Operation) -> Self {
        match operation {
            Operation::Hover => Self::Hover,
            op if op.is_targeted() && op != Operation::Blur => Self::Press,
            _ => Self::Skip,
        }
    }
}

/// The last field is whether the input watch acknowledged a ping from the control's own document, which it does only
/// when it has listened there since the document began: a press it then does not report was never received.
type TargetState = (String, Option<String>, Point, bool, bool, String, bool, bool);

fn parse_target_state(value: &Value) -> Result<TargetState, BrowserError> {
    let shape = "tuple[str, str | None, _Point, bool, bool, str, viewport, bool]";
    // The viewport stays at index six; connection is measured beside the guard so hidden controls are not called gone.
    let Some(items) = value.as_array().filter(|items| items.len() >= 8) else {
        return Err(bad(shape));
    };
    let [fingerprint, guard, point, announced, opens, address] = &items[..6] else { return Err(bad(shape)) };
    let fingerprint = fingerprint.as_str().ok_or_else(|| bad(shape))?.to_owned();
    let guard = match guard {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        _ => return Err(bad(shape)),
    };
    let connected = items[7].as_bool().ok_or_else(|| bad(shape))?;
    let point = parse_point(point, false)?;
    Ok((
        fingerprint,
        guard,
        if connected { point } else { Point::Gone },
        announced.as_bool().ok_or_else(|| bad(shape))?,
        opens.as_bool().ok_or_else(|| bad(shape))?,
        address.as_str().ok_or_else(|| bad(shape))?.to_owned(),
        connected,
        items.get(8).and_then(Value::as_bool).unwrap_or(false),
    ))
}

/// A fill whose click moved focus to a field elsewhere, such as one in a dialog the click opened, types nothing: the
/// field asked for sits behind what opened, and what to do with that is the driver's to decide once it sees it.
fn focus_moved() -> Outcome {
    (
        StepOutcome::Failed,
        Some("clicking the field opened something that moved focus to another field, so nothing was typed".into()),
        Some(StepFailure::BrowserError),
    )
}

fn opt_i64(value: &Value) -> Result<Option<i64>, BrowserError> {
    match value {
        Value::Null => Ok(None),
        v => v.as_i64().map(Some).ok_or_else(|| bad("int | None")),
    }
}

fn scroll_detail(scope: &str, axis: &str, before: f64, after: f64, extent: f64) -> String {
    let boundary = match extent {
        0.0 => " (no scroll range)",
        _ if after == 0.0 => " (at start)",
        // Scroll offsets are fractional, but the two sizes whose difference gives the limit each round
        // to a CSS pixel. Their rounding errors together can leave a fraction of a pixel at the end.
        limit if (after.abs() - limit).abs() < 1.0 => " (at end)",
        _ => "",
    };
    format!("{scope} {axis} scroll: {before} -> {after} px{boundary}")
}

impl CdpPage {
    /// Dispatch at most once. Returns STALE or COVERED without dispatching when guards fail. A WAIT dispatched here
    /// lasts one armed watch at most; [`CdpPage::wait`] gives it the run's remaining time.
    pub async fn act(&self, action: &Action, observation: &Observation) -> Result<ActResult, BrowserError> {
        self.act_within(action, observation, f64::INFINITY).await
    }

    /// Dispatch a WAIT that ends when the page changes by itself or `seconds` pass, guarded and reported as `act`.
    pub async fn wait(
        &self,
        action: &Action,
        observation: &Observation,
        seconds: f64,
    ) -> Result<ActResult, BrowserError> {
        self.act_within(action, observation, seconds).await
    }

    /// [`Self::act_guarded`], with an action cut off by a navigation, or by its frame leaving the page, told as a step
    /// that happened to the page, by how far it had got: a page moving under a run is ordinary, and as an error it ended
    /// the run.
    async fn act_within(
        &self,
        action: &Action,
        observation: &Observation,
        wait_seconds: f64,
    ) -> Result<ActResult, BrowserError> {
        {
            let mut state = self.state.lock().unwrap();
            state.sent = Sent::Nothing;
            state.frame_before = None;
        }
        // The session of the target's frame when that is not the tab's own. Read before the action, since a tab it
        // closes leaves another tab active.
        let frame = action
            .target_id
            .as_ref()
            .and_then(|id| self.last()?.controls.get(id).map(|target| target.0.clone()))
            .map(|session| process_of(&session).to_owned())
            .filter(|session| self.session.active_session_id().is_ok_and(|active| active != *session));
        // Boxed, as are `dispatch` and `fill` below, so each caller holds a pointer rather than the whole action, which an
        // unoptimized build copies into every frame between: inline, a run's fill overflowed a 2 MB thread stack.
        let lost = match Box::pin(self.act_guarded(action, observation, wait_seconds, frame.as_deref())).await {
            Err(error) if document_lost(&error, frame.as_deref()) => self.state.lock().unwrap().sent,
            other => return other,
        };
        let (outcome, failure, detail) = match lost {
            Sent::Nothing if action.target_id.is_some() => {
                (StepOutcome::Stale, Some(StepFailure::TargetGone), REPLACED.to_owned())
            }
            Sent::Nothing => (StepOutcome::Stale, None, OUT_OF_DATE.to_owned()),
            Sent::Pressed => (
                StepOutcome::Failed,
                Some(StepFailure::TargetGone),
                "the field was pressed, but its document went away before the text was typed, so nothing was typed"
                    .to_owned(),
            ),
            Sent::Acted => (StepOutcome::Executed, None, cut_off(action.operation)),
        };
        let begun = self.state.lock().unwrap().marked.as_ref().map(|marked| marked.0);
        Ok(ActResult {
            outcome,
            failure,
            page_changed: lost != Sent::Nothing,
            detail: Some(detail),
            moved: lost != Sent::Nothing && self.moved_by_input(begun),
            landed: None,
            no_click: false,
        })
    }

    /// Record what the action is about to send, before it is sent: a reply that never comes proves nothing.
    fn sends(&self, sent: Sent) {
        let mut state = self.state.lock().unwrap();
        state.sent = state.sent.max(sent);
    }

    async fn act_guarded(
        &self,
        action: &Action,
        observation: &Observation,
        wait_seconds: f64,
        frame: Option<&str>,
    ) -> Result<ActResult, BrowserError> {
        self.session.assert_clear().await?;
        let result = |outcome, page_changed, detail: &str, failure| ActResult {
            outcome,
            failure,
            page_changed,
            detail: Some(detail.to_owned()),
            moved: false,
            landed: None,
            no_click: false,
        };
        let Some(last) = self.last().filter(|last| last.page_key == observation.page_key) else {
            return Ok(result(StepOutcome::Stale, false, OUT_OF_DATE, None));
        };
        let mut target: Option<Target> = None;
        if let Some(target_id) = &action.target_id {
            match last.controls.get(target_id) {
                Some(found) => target = Some(found.clone()),
                None => {
                    return Ok(result(
                        StepOutcome::Stale,
                        false,
                        "unknown control id",
                        Some(StepFailure::MissingTarget),
                    ));
                }
            }
        }
        // A pending dialog already blocks the renderer's main thread; evaluating now would hang.
        let mut before_fingerprint = String::new();
        let mut point = Point::Gone;
        let (mut announced, mut opens) = (false, false);
        let mut address = String::new();
        let active = self.session.active_session_id()?;
        // The pointer must move only once the browser has drawn the layout the point was measured in. Waiting for that
        // frame inside the measuring call saves the pointer move a round trip of its own.
        let pointer_first = matches!(action.operation, Operation::Click | Operation::Fill | Operation::Hover);
        let mut drawn = pointer_first && target.as_ref().is_some_and(|t| t.0 == active);
        if self.session.pending_dialog().is_none() {
            let hit = Hit::of(action.operation);
            // The frame wait runs on the page's own timers, which a page can replace with ones that never fire; past
            // this bound the page counts as hung, and the agent reopens it once rather than end the run on one slow frame.
            let measured = if drawn {
                match timeout(
                    secs(MEASURE_DRAWN_SECONDS),
                    self.before_action(target.as_ref(), hit, false, false, true, true),
                )
                .await
                {
                    Ok(measured) => measured,
                    // The renderer may be synchronously blocked. Do not queue a second evaluation behind it.
                    Err(_) => {
                        self.session.client()?.missed_deadline(&active);
                        return Err(BrowserError::PageUnresponsive(Failure::new(
                            "layout/deadline",
                            "page did not draw the measured layout before the deadline",
                        )));
                    }
                }
            } else {
                self.before_action(target.as_ref(), hit, false, false, true, false).await
            };
            let measured = match measured {
                Err(BrowserError::Script(_)) => {
                    // A page can replace those timers with ones that throw while leaving the renderer responsive.
                    drawn = false;
                    self.before_action(target.as_ref(), hit, false, false, true, false).await?
                }
                other => other?,
            };
            let measured = match &target {
                Some(target)
                    if matches!(measured.2, Point::Covered)
                        && matches!(action.operation, Operation::Click | Operation::Fill)
                        && self.left_suggesting_field(target).await? =>
                {
                    drawn = false;
                    self.before_action(Some(target), hit, false, false, true, false).await?
                }
                _ => measured,
            };
            let (live_guard, connected);
            (before_fingerprint, live_guard, point, announced, opens, address, connected, _) = measured;
            if let Some(target) = &target
                && live_guard != target.3
            {
                return Ok(result(
                    StepOutcome::Stale,
                    false,
                    REPLACED,
                    (!connected).then_some(StepFailure::TargetGone),
                ));
            }
        }

        // The cursor carries coordinates, never a field value, and a secret's frames are withheld from every watcher.
        if let (Some(cursor), Point::At(x, y), Some(target)) = (&self.cursor, point, &target)
            && target.0 == active
        {
            cursor.glide(x, y).await;
            // The glide gives the page time to change. Never deliver a click using its earlier measurement.
            let hit = Hit::of(action.operation);
            let fresh = self.before_action(Some(target), hit, false, false, true, false).await?;
            if fresh.1 != target.3 || !matches!(fresh.2, Point::At(fx, fy) if fx == x && fy == y) {
                return Ok(result(
                    StepOutcome::Stale,
                    false,
                    // Every check that finds the control changed says the same: which check caught it depends on how long
                    // the page took, and a request that carried that timing would differ between identical runs.
                    REPLACED,
                    (!fresh.6).then_some(StepFailure::TargetGone),
                ));
            }
            (before_fingerprint, _, point, announced, opens, address, _, _) = fresh;
            drawn = false;
        }
        let popups = self.session.popups();
        // A dialog blocks the page, and an observation taken under it reads no document, so the mark taken before the
        // action that opened it stands: accepting a confirm that navigates is a move the run made, and without a mark
        // it was never reported as one.
        let document = if action.operation == Operation::Dialog {
            let marked = self.state.lock().unwrap().marked.take();
            let opened_here =
                marked.as_ref().is_some_and(|m| self.session.pending_dialog_url().as_deref() == Some(&m.1));
            marked.filter(|_| opened_here).map(|m| m.0)
        } else {
            self.input_mark(&address)
        };
        let window_opens = self.session.window_opens();
        let requests = self.session.requests_mark();
        let mut waited = None;
        // A fill cancelled after its text went in leaves its receiver, which this action did not type into.
        self.state.lock().unwrap().fill_receiver = None;
        // Chrome raises and focuses the window of any tab a page opens, so a background run opens a link's new tab
        // itself, behind the window's current tab.
        let holding = match &target {
            Some(target) if action.operation == Operation::Click && opens && !self.session.connection().foreground => {
                truthy(&self.evaluate(&target.0, &format!("({HOLD_NEW_TAB_JS})({})", target.2)).await?)
            }
            _ => false,
        };
        // A wheel can land on a nested panel. Compare the document itself across the settle and name it explicitly.
        let scroll_before = if matches!(action.operation, Operation::Scroll | Operation::ScrollUp)
            && self.session.pending_dialog().is_none()
        {
            self.scroll_position(&active, target.as_ref()).await
        } else {
            None
        };
        let dispatched = if action.operation == Operation::Wait {
            let seen = self.await_change(wait_seconds).await?;
            waited = Some(seen);
            Ok((StepOutcome::Executed, (!seen.semantic && !seen.clock).then(|| UNCHANGED.into()), None))
        } else {
            Box::pin(self.dispatch(action, target.as_ref(), point, drawn)).await
        };
        // A dialog the click's own handler opened holds the page's renderer, and the listener runs only once it is
        // answered, so the address is read after the dialog step instead.
        let holder = match (&target, holding) {
            (Some(target), true) => Some(target.0.clone()),
            _ if action.operation == Operation::Dialog => self.state.lock().unwrap().held_link.take(),
            _ => None,
        };
        let held = match holder {
            Some(holder) if self.session.pending_dialog().is_some() => {
                self.state.lock().unwrap().held_link = Some(holder);
                None
            }
            Some(holder) => {
                self.evaluate(&holder, RELEASE_NEW_TAB_JS).await.ok().and_then(|url| url.as_str().map(str::to_owned))
            }
            None => None,
        };
        let (outcome, detail, failure) = match dispatched {
            // What cut it off can be the action's own doing, so it is settled and followed as any other is.
            Err(error) if document_lost(&error, frame) && self.state.lock().unwrap().sent == Sent::Acted => {
                (StepOutcome::Executed, Some(cut_off(action.operation)), None)
            }
            other => other?,
        };
        let no_click = std::mem::take(&mut self.state.lock().unwrap().no_click);
        let landed = match action.operation {
            Operation::Fill => self.state.lock().unwrap().fill_receiver.take(),
            _ => None,
        };
        if outcome == StepOutcome::Executed
            // The page's own script can answer for the listener, so the address is checked here too.
            && let Some(url) = held.filter(|url| url.starts_with("http://") || url.starts_with("https://"))
        {
            if self.session.grant().is_some_and(|grant| !grant.allows(&url)) {
                return Err(BrowserError::OriginNotAllowed);
            }
            self.session.open_owned_tab_from("about:blank", Some(self.session.active_target_id())).await?;
            match self.navigate(&url, None).await {
                Err(error @ (BrowserError::OriginNotAllowed | BrowserError::PageUnresponsive(_))) => return Err(error),
                Err(error) if error.is_unavailable() => return Err(error),
                Err(error) => {
                    return Ok(ActResult {
                        outcome: StepOutcome::Failed,
                        failure: Some(StepFailure::NavigationFailed),
                        page_changed: true,
                        detail: Some(format!("opened a new tab, now active, whose page failed to load: {error}")),
                        moved: true,
                        landed: None,
                        no_click: false,
                    });
                }
                Ok(()) => {}
            }
            return Ok(ActResult {
                outcome: StepOutcome::Executed,
                failure: None,
                page_changed: true,
                detail: Some("opened a new tab, now active".into()),
                moved: true,
                landed: None,
                no_click: false,
            });
        }
        if outcome != StepOutcome::Executed {
            return Ok(ActResult {
                outcome,
                failure,
                page_changed: self.session.pending_dialog().is_some(),
                detail,
                moved: false,
                landed,
                no_click: false,
            });
        }
        if action.operation == Operation::Click
            && let Some(target) = &target
            && announced
        {
            self.until_dialog(self.await_popup(&target.0, target.2)).await;
        }
        // A navigation's requests are its load, which holds nothing: an analytics request its new page left open
        // held a settle to the deadline (#1881).
        let requests = (action.operation != Operation::Navigate).then_some(requests);
        let mut changed = self.changed_since(&before_fingerprint, requests).await?;
        // The settle reads only the tab's fingerprint, which holds neither a frame in a process of its own nor a
        // player's state, so a wait ended by either is progress that only the wait itself saw.
        changed |= waited.is_some_and(|seen| seen.semantic);
        // A drag's checks of its destination measure the frame again, after what it changed.
        let framed = self.state.lock().unwrap().frame_before.take().filter(|_| action.operation != Operation::Drag);
        if let Some((session, before)) = framed
            && !changed
            && self.session.pending_dialog().is_none()
        {
            // A frame that no longer answers has left its page or navigated, which is a change too.
            changed = match self.evaluate(&session, &self.fingerprint_js).await {
                Ok(now) => value_str(&now) != before,
                Err(error) if fatal_wait_error(&error) => return Err(error),
                Err(_) => true,
            };
        }
        if matches!(action.operation, Operation::Click | Operation::Enter | Operation::Press)
            && self.session.follow_popup(&popups, opens || self.session.window_opens() != window_opens).await?.is_some()
        {
            return Ok(ActResult {
                outcome: StepOutcome::Executed,
                failure: None,
                page_changed: true,
                detail: Some("opened a new tab, now active".into()),
                moved: true,
                landed: None,
                no_click: false,
            });
        }
        let mut detail = detail;
        if let Some((document_start, horizontal, from, _)) = scroll_before
            && detail.is_none()
            && self.session.pending_dialog().is_none()
            && let Some((current, axis, to, extent)) = self.scroll_position(&active, target.as_ref()).await
            && document_start == current
            && horizontal == axis
        {
            let scope = if target.is_some() { "area" } else { "page" };
            let axis = if horizontal { "horizontal" } else { "vertical" };
            detail = Some(scroll_detail(scope, axis, from, to, extent));
        }
        let moved = self.moved_by_input(document);
        if !changed
            && moved
            && let Some(begun) = document
        {
            // A link whose target is a file downloads it: Chrome aborts the document navigation and the tab keeps
            // the page it was on, so nothing on the page changed. The driver is told of the file by name; here it only
            // counts as progress, and only a new file does: an exports page whose one link was clicked four times,
            // each time rewriting the same CSV, kept the run's click loop going.
            changed = self.session.input_saved(begun, DOWNLOAD_SETTLE_SECONDS).await;
        }
        Ok(ActResult {
            outcome: StepOutcome::Executed,
            failure: None,
            page_changed: changed,
            detail,
            moved,
            landed,
            no_click,
        })
    }

    /// How many moves the run's input had made before an action, as the input watch reports them, marked with the
    /// page's address as the pre-action check read it. The live address, not the observation's: a same-document
    /// navigation in between would leave a dialog the action opens unmatched to its mark.
    fn input_mark(&self, address: &str) -> Option<u32> {
        let mark = self.session.pending_dialog().is_none().then(|| self.session.input_navigations());
        self.state.lock().unwrap().marked = mark.map(|begun| (begun, address.to_owned()));
        mark
    }

    /// Whether the action just taken moved the page: its own input began a navigation, to another document or on the
    /// same one. A new document alone proves nothing, since a page can move itself on a timer; unknown counts as not
    /// moved, which keeps a guessed page guessed, the safe side.
    fn moved_by_input(&self, begun: Option<u32>) -> bool {
        begun.is_some_and(|begun| self.session.input_navigations() > begun)
    }

    async fn dispatch(
        &self,
        action: &Action,
        target: Option<&Target>,
        point: Point,
        drawn: bool,
    ) -> Result<Outcome, BrowserError> {
        let text = action.text.as_deref().unwrap_or_default();
        match action.operation {
            Operation::Navigate => {
                let url = action.url.as_deref().unwrap_or_default();
                if action.url.is_none() || !matches!(urlsplit(url).0.as_str(), "http" | "https") {
                    return Ok((
                        StepOutcome::Failed,
                        Some("navigate requires an HTTP(S) address".into()),
                        Some(StepFailure::NavigationFailed),
                    ));
                }
                match self.navigate(url, None).await {
                    Err(error @ BrowserError::OriginNotAllowed) => Err(error),
                    Err(error) if error.is_unavailable() => Err(error),
                    Err(error @ BrowserError::PageUnresponsive(_)) => Err(error),
                    Err(error) => {
                        Ok((StepOutcome::Failed, Some(error.to_string()), Some(StepFailure::NavigationFailed)))
                    }
                    Ok(()) => Ok((StepOutcome::Executed, None, None)),
                }
            }
            Operation::Click => self.click(target, point, drawn).await,
            Operation::Hover => self.hover(target, point, drawn).await,
            Operation::Blur => {
                // Leaving a field can open validation dialogs before its synchronous handlers return.
                self.until_dialog(self.blur(target)).await.unwrap_or(Ok((StepOutcome::Executed, None, None)))
            }
            Operation::Fill => {
                let secret_origin = action.secret_origin.as_deref();
                let filled = self
                    .until_dialog(Box::pin(self.fill(target, text, point, action.secret, secret_origin, drawn)))
                    .await;
                match filled {
                    Some(filled) => filled,
                    None => Ok((
                        StepOutcome::Failed,
                        Some("dialog interrupted fill before its value was verified".into()),
                        Some(StepFailure::DialogInterrupted),
                    )),
                }
            }
            Operation::Select => self.select(target, text, point).await,
            Operation::Enter => self.key(target, Key::Enter, point).await,
            Operation::Press => self.key(target, Key::chord(text)?, point).await,
            Operation::Drag => {
                self.drag(target, point, action.destination_id.as_deref(), action.drag_path.as_ref()).await
            }
            Operation::Escape => self.key(None, Key::Escape, Point::Gone).await,
            Operation::Scroll | Operation::ScrollUp => self.scroll(action.operation, target).await,
            Operation::Back => self.back().await,
            Operation::Wait => {
                Err(BrowserError::failed("act/wait", "wait is dispatched by act, with the run's time left"))
            }
            Operation::SwitchTab => {
                let Some(tab_id) = &action.tab_id else {
                    return Ok((
                        StepOutcome::Failed,
                        Some("switch_tab requires tab_id".into()),
                        Some(StepFailure::BrowserError),
                    ));
                };
                self.sends(Sent::Acted);
                self.session.switch_tab(tab_id).await?;
                // A tab a click opened can still be loading, and read now it showed a blank page with nothing to use.
                self.await_document().await?;
                Ok((StepOutcome::Executed, None, None))
            }
            Operation::Upload => self.upload(target, &action.files, point).await,
            Operation::Dialog => {
                let Some(accept) = action.accept_dialog else {
                    return Ok((
                        StepOutcome::Failed,
                        Some("dialog requires accept_dialog".into()),
                        Some(StepFailure::BrowserError),
                    ));
                };
                self.sends(Sent::Acted);
                let answered = self.session.handle_dialog(accept, action.text.as_deref()).await?;
                Ok((StepOutcome::Executed, Some(answered.answered(accept)), None))
            }
            Operation::Read | Operation::Done => Err(BrowserError::failed(
                "act/not-dispatched",
                format!("{} does not dispatch through the browser layer", action.operation.as_str()),
            )),
        }
    }

    async fn covered_detail(&self, target: &Target) -> String {
        let (session_id, local_id) = (&target.0, target.2);
        // A cart or menu can cover a still-indexed button. Name the drawn obstruction so recovery can dismiss it.
        let script = format!(
            "(() => {{ const e = window.__fastbrowse?.nodes.get({local_id}); \
             if (!e) return null; const rect = e.getBoundingClientRect(); {deep_hit}\
             const hit = deepHit(e.ownerDocument, rect.x + rect.width / 2, rect.y + rect.height / 2); \
             if (hit && hit !== e && holds(hit, e) && \
             e.ownerDocument.defaultView.getComputedStyle(e).pointerEvents === 'none') return 'unpointed'; \
             let cover = null; for (let node = hit; node && !cover; node = up(node)) \
             if (node.matches({obstructions})) cover = node; \
             if (!cover) for (let node = hit; node && node !== e.ownerDocument.body; node = up(node)) {{ \
             if (!holds(node, e) && e.ownerDocument.defaultView.getComputedStyle(node).position === 'fixed' && \
             node.querySelector('button,[role=button],a[href]')) {{ cover = node; break; }} }} \
             cover ||= hit; if (!cover) return null; const label = node => \
             (node.getAttribute('aria-label') || node.getAttribute('title') || node.textContent || '')\
             .trim(); \
             const controls = Array.from(cover.querySelectorAll('button,[role=button],a[href]'))\
             .filter(node => node.checkVisibility({{checkOpacity:true,checkVisibilityCSS:true}}))\
             .map(label).filter(Boolean); \
             return JSON.stringify({{role:cover.getAttribute('role') || cover.tagName.toLowerCase(), \
             label:cover.getAttribute('aria-label') || cover.getAttribute('title') || null, controls}}); }})()",
            deep_hit = DEEP_HIT_JS,
            obstructions = py_json(&Value::from(OBSTRUCTIONS)),
        );
        let mut detail = self.evaluate(session_id, &script).await.ok().filter(truthy);
        // Named as covered by the box it sits in, a control the pointer passes through had the run closing banners
        // that were nowhere near it (#1954).
        if detail.as_ref().is_some_and(|detail| detail == "unpointed") {
            return "Nothing covers the target: the page's style lets no pointer reach it.".into();
        }
        // A frame drawn over the control keeps its controls in its own document, which a cross-origin frame does not
        // share: a full-window ad was reported with no controls, so recovery closed another ad and stayed covered.
        if let Some(Value::String(text)) = &detail
            // Best effort: naming the frame's controls helps recovery, and failing to must not lose the report.
            && let Ok(inside) = self.frame_controls(session_id, local_id).await
            && !inside.is_empty()
            && let Ok(mut described) = serde_json::from_str::<serde_json::Map<String, Value>>(text)
        {
            let mut controls: Vec<String> = described
                .get("controls")
                .and_then(Value::as_array)
                .map(|c| c.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            for label in inside {
                if !controls.contains(&label) {
                    controls.push(label);
                }
            }
            described.insert("controls".into(), json!(controls));
            detail = Some(Value::String(py_json(&Value::Object(described))));
        }
        match detail {
            Some(detail) => format!("Target is covered by {}.", super::value_str(&detail)),
            None => "Target is covered.".into(),
        }
    }

    /// The labels of the controls observed inside the frame drawn over the control's centre, if a frame is.
    async fn frame_controls(&self, session_id: &str, local_id: i64) -> Result<Vec<String>, BrowserError> {
        let expression = format!(
            "(() => {{ const e = window.__fastbrowse?.nodes.get({local_id}); \
             if (!e) return null; const r = e.getBoundingClientRect(); {DEEP_HIT_JS}\
             const hit = deepHit(e.ownerDocument, r.x + r.width / 2, r.y + r.height / 2); \
             return hit?.tagName === 'IFRAME' || hit?.tagName === 'FRAME' ? hit : null; }})()"
        );
        let out =
            self.session.evaluate_read(session_id, json!({"expression": expression, "returnByValue": false})).await?;
        let Some(handle) = out["result"]["objectId"].as_str() else { return Ok(vec![]) };
        let node = self.session.send("DOM.describeNode", json!({"objectId": handle}), Some(session_id)).await;
        let _ = self.session.send("Runtime.releaseObject", json!({"objectId": handle}), Some(session_id)).await;
        let node = node?;
        let Some(frame_id) = node["node"]["frameId"].as_str().filter(|f| !f.is_empty()) else { return Ok(vec![]) };
        let Some(last) = self.last() else { return Ok(vec![]) };
        let mut family: Vec<String> = self.session.frame_family(frame_id).into_iter().collect();
        // A set in Python: the order its labels come out in only names controls, and is kept stable here.
        family.sort();
        Ok(family.iter().flat_map(|key| last.labels.get(key).cloned().unwrap_or_default()).collect())
    }

    /// Where a covered control can still be acted on without touching what covers it.
    ///
    /// Only a band fixed to the window is routed around: it is first scrolled clear of, and a control it still covers
    /// is left to the keyboard. A dialog, a full-window backdrop or a panel over the control in the page's own flow is
    /// reported as covering it, as before.
    ///
    /// This is the one way onto the keyboard route, and it hands that route on only while the control's guard still
    /// holds: a date field's value is set without a key, and that branch returned before a check placed further on
    /// could run. Each key or insertion checks again after focusing.
    async fn route_around(&self, target: &Target, scroll: bool) -> Result<Route, BrowserError> {
        let (session_id, local_id, guard) = (&target.0, target.2, &target.3);
        let refused = |outcome, detail: Option<String>, failure| Ok(Route::Refused((outcome, detail, failure)));
        if self.cover(session_id, local_id).await? != Cover::Band {
            return refused(StepOutcome::Covered, Some(self.covered_detail(target).await), None);
        }
        if scroll {
            // A page in a background tab draws no frames, so its scroll handlers would run only once the keyboard route
            // brought it forward to focus the control, after every check here.
            if self.evaluate(session_id, "document.hidden").await? == Value::Bool(true) {
                self.session.bring_to_front().await?;
            }
            let script = format!("({})({local_id}, {})", *UNCOVER_JS, py_json(&json!(guard)));
            let point = parse_point(&self.evaluate(session_id, &script).await?, true)?;
            // Scroll handlers run at the next frame, and one can repurpose the control; every check after this must see
            // what they did.
            let _ = timeout(secs(0.5), self.evaluate(session_id, PRESENTED_JS)).await;
            match point {
                Point::Gone => {
                    return refused(StepOutcome::Stale, Some("target disconnected".into()), None);
                }
                Point::Unsettled => {
                    return refused(
                        StepOutcome::Stale,
                        Some("page did not finish scrolling the control clear".into()),
                        None,
                    );
                }
                Point::At(x, y) => return Ok(Route::At(x, y)),
                Point::Covered => {}
            }
            // The last alignment can have put the control under something else.
            if self.cover(session_id, local_id).await? != Cover::Band {
                return refused(StepOutcome::Covered, Some(self.covered_detail(target).await), None);
            }
        }
        // Scroll handlers, run by now, can have repurposed the control: an authorized "Save" turned "Delete account"
        // would have had the new action pressed unclassified.
        if !self.guard_holds(target).await? {
            return refused(StepOutcome::Stale, Some(CHANGED.into()), None);
        }
        Ok(Route::Keyboard)
    }

    /// Whether focus left a suggesting field, and the page has drawn what that closed, for a control found covered.
    async fn left_suggesting_field(&self, target: &Target) -> Result<bool, BrowserError> {
        let script = format!("({})({})", *LEAVE_SUGGESTING_FIELD_JS, target.2);
        let left = self.evaluate(&target.0, &script).await? == Value::Bool(true);
        if left {
            let _ = timeout(secs(0.5), self.evaluate(&target.0, PRESENTED_JS)).await;
        }
        Ok(left)
    }

    async fn cover(&self, session_id: &str, local_id: i64) -> Result<Cover, BrowserError> {
        parse_cover(&self.evaluate(session_id, &format!("({})({local_id})", *COVER_JS)).await?)
    }

    async fn click(&self, target: Option<&Target>, point: Point, drawn: bool) -> Result<Outcome, BrowserError> {
        let Some(target) = target else {
            return Ok((StepOutcome::Failed, Some("click requires a target".into()), Some(StepFailure::MissingTarget)));
        };
        self.session.note_click(&target.0, target.2);
        let (x, y) = match point {
            Point::Gone | Point::Unsettled => {
                return Ok((StepOutcome::Stale, Some("target disconnected".into()), None));
            }
            Point::At(x, y) => (x, y),
            Point::Covered => match self.route_around(target, true).await? {
                Route::Refused(refusal) => return Ok(refusal),
                Route::Keyboard => return self.press(target).await,
                Route::At(x, y) => (x, y),
            },
        };
        self.click_point(target, (x, y), false, drawn).await
    }

    /// Activate a control from the keyboard: focus it and press the key its semantics answer to.
    async fn press(&self, target: &Target) -> Result<Outcome, BrowserError> {
        let (session_id, local_id) = (&target.0, target.2);
        let key = self.evaluate(session_id, &format!("({ACTIVATION_KEY_JS})({local_id})")).await?;
        let key = match key.as_str() {
            Some("Enter") => Some(Key::Enter),
            Some(" ") => Some(Key::Space),
            None if key.is_null() => None,
            _ => return Err(bad("Literal['Enter', ' '] | None")),
        };
        let Some(key) = key else { return Ok((StepOutcome::Covered, Some(self.covered_detail(target).await), None)) };
        if !self.focus(session_id, local_id, false, false, false, true).await? {
            return Ok((StepOutcome::Covered, Some(self.covered_detail(target).await), None));
        }
        if let Some(refusal) = self.keys_reach(target, true, None).await? {
            return Ok(refusal);
        }
        self.press_key(session_id, key).await?;
        self.session.choosers_pinned().await;
        Ok((
            StepOutcome::Executed,
            Some("Pressed from the keyboard: a band fixed to the window covers it.".into()),
            None,
        ))
    }

    /// Why a key or text, sent now, would not go to the control as it was authorized, or None if it would.
    ///
    /// Asked after focusing and right before each key or insertion, on every path that sends one. Focus handlers can
    /// repurpose the control as scroll handlers can, and with `guarded` its guard is checked again. They can also open a
    /// dialog, a menu or a popover over it without changing the control at all: keys still reach the focused control,
    /// so an Enter checked only before focus pressed it through the menu the focus had opened. A band over it does not
    /// refuse; that is what the keyboard route is for. `local_id` names the field focus was handed to, when it was.
    async fn keys_reach(
        &self,
        target: &Target,
        guarded: bool,
        local_id: Option<i64>,
    ) -> Result<Option<Outcome>, BrowserError> {
        if guarded && !self.guard_holds(target).await? {
            return Ok(Some((StepOutcome::Stale, Some(CHANGED.into()), None)));
        }
        let node = local_id.unwrap_or(target.2);
        let cover = self.cover(&target.0, node).await?;
        Ok(self.cover_refusal(target, node, cover).await)
    }

    /// The refusal [`Self::keys_reach`] gives a field `node` that `cover` was measured over after focus.
    async fn cover_refusal(&self, target: &Target, node: i64, cover: Cover) -> Option<Outcome> {
        if !matches!(cover, Cover::Obstruction | Cover::Other) {
            return None;
        }
        let handed = (target.0.clone(), target.1.clone(), node, target.3.clone());
        Some((StepOutcome::Covered, Some(self.covered_detail(&handed).await), None))
    }

    async fn guard_holds(&self, target: &Target) -> Result<bool, BrowserError> {
        let script = format!("({GUARD_HOLDS_JS})({}, {})", target.2, py_json(&json!(target.3)));
        Ok(self.evaluate(&target.0, &script).await? == Value::Bool(true))
    }

    async fn hover(&self, target: Option<&Target>, point: Point, drawn: bool) -> Result<Outcome, BrowserError> {
        let Some(target) = target else {
            return Ok((StepOutcome::Failed, Some("hover requires a target".into()), Some(StepFailure::MissingTarget)));
        };
        match point {
            Point::Gone | Point::Unsettled => Ok((StepOutcome::Stale, Some("target disconnected".into()), None)),
            Point::Covered => Ok((StepOutcome::Covered, Some(self.covered_detail(target).await), None)),
            Point::At(x, y) => {
                self.sends(Sent::Acted);
                // The pointer stays where it lands, so what the hover reveals is still shown when the page is next read.
                self.move_to(&target.0, (x, y), drawn).await?;
                if let Err(why) = self.reached(&target.0, (x, y)).await? {
                    return Ok((StepOutcome::Covered, Some(why.into()), None));
                }
                Ok((StepOutcome::Executed, None, None))
            }
        }
    }

    /// Move focus out of the field the run chose, so the page does what it does when that field is left: a change
    /// handler that rewrites or rejects the value runs now rather than when something else is next pressed.
    async fn blur(&self, target: Option<&Target>) -> Result<Outcome, BrowserError> {
        let Some(target) = target else {
            return Ok((StepOutcome::Failed, Some("blur requires a target".into()), Some(StepFailure::MissingTarget)));
        };
        let script = format!("({BLUR_JS})({}, {})", target.2, py_json(&json!(target.3)));
        // A change handler can move the page, and that move is the run's doing though no input event was sent.
        self.sends(Sent::Acted);
        let result = self.session.input_window(&target.0, self.evaluate(&target.0, &script)).await?;
        Ok(match result {
            Value::Bool(true) => (StepOutcome::Executed, None, None),
            Value::Bool(false) => (
                StepOutcome::Failed,
                Some("the field no longer had keyboard focus, so nothing was done".into()),
                Some(StepFailure::BrowserError),
            ),
            _ => (StepOutcome::Stale, Some("control changed since observation".into()), None),
        })
    }

    /// Give a menu, picker or dialog the click opens time to arrive before the page is observed.
    ///
    /// A header that mutates the moment it is clicked settles the fingerprint and quiets the DOM before the dialog's
    /// own bundle has loaded, so the next observation still shows the page as it was and the agent acts on whatever
    /// else is on screen. The wait is bounded, resolves the instant the control reports itself expanded or the element
    /// it controls becomes visible, and is paid only by a control that said a popup was coming. Best effort by
    /// construction: a click that navigates discards the promise.
    async fn await_popup(&self, session_id: &str, local_id: i64) {
        let script = format!(
            "new Promise(resolve => {{ const e = window.__fastbrowse?.nodes.get({local_id}); \
             const owned = () => {OWNED_JS}(e); \
             const open = () => e.getAttribute('aria-expanded') === 'true' \
             || !!owned()?.checkVisibility({{checkOpacity: true, checkVisibilityCSS: true}}); \
             if (!e || open()) {{ resolve(true); return; }} \
             const stop = ok => {{ observer.disconnect(); clearTimeout(timer); resolve(ok); }}; \
             const observer = new MutationObserver(() => {{ if (open()) stop(true); }}); \
             observer.observe(e.ownerDocument.documentElement, {{childList: true, subtree: true, \
             attributes: true}}); \
             const timer = setTimeout(() => stop(false), {}); }})",
            py_float(POPUP_SECONDS * 1000.0)
        );
        let _ = self.evaluate(session_id, &script).await;
    }

    async fn fill(
        &self,
        target: Option<&Target>,
        text: &str,
        point: Point,
        secret: bool,
        secret_origin: Option<&str>,
        drawn: bool,
    ) -> Result<Outcome, BrowserError> {
        let Some(target) = target else {
            return Ok((StepOutcome::Failed, Some("fill requires a target".into()), Some(StepFailure::MissingTarget)));
        };
        let session_id = target.0.as_str();
        let mut local_id = target.2;
        if matches!(point, Point::Gone | Point::Unsettled) {
            return Ok((StepOutcome::Stale, Some("target disconnected".into()), None));
        }
        if secret && secret_origin.is_none_or(str::is_empty) {
            return Ok((
                StepOutcome::Failed,
                Some("secret fill requires an authorized origin".into()),
                Some(StepFailure::UnauthorizedOrigin),
            ));
        }
        let route = match point {
            Point::At(x, y) => Route::At(x, y),
            _ => self.route_around(target, true).await?,
        };
        // A field a band still covers is focused and typed into, as a keyboard user would; there is nothing of its own
        // to click, and a click there lands on the band.
        let keyboard = matches!(route, Route::Keyboard);
        // On the pointer route, the field focus landed on is checked for covers in the same evaluate, once focus took.
        let (handed, native_date, mut focused, mut covered): (Option<i64>, bool, Option<bool>, Option<Cover>) =
            match route {
                Route::Refused(refusal) => return Ok(refusal),
                Route::At(x, y) => {
                    // Ported from browser-use/jev-ultrafast (MIT), browser.py: fill clicks before typing. Focus alone
                    // bypasses pointer handlers that open autocomplete and calendar pickers.
                    let (outcome, detail, failure) = self.click_point(target, (x, y), true, drawn).await?;
                    if outcome != StepOutcome::Executed {
                        return Ok((outcome, detail, failure));
                    }
                    let script = format!(
                        "({handed})({local_id}, {secret}).then(async id => {{ \
                     if (id === 'elsewhere') return [id, false, null, null]; \
                     const native = {types}.includes(window.__fastbrowse?.nodes.get(id)?.type); \
                     const focused = id === null || (native && !{secret}) ? false : \
                     await ({focus})(id, false); \
                     return [id, native, focused, focused === true ? ({cover})(id) : null]; }})",
                        handed = *HANDED_FOCUS_JS,
                        secret = py_json(&json!(secret)),
                        types = py_json(&json!(NATIVE_DATE_INPUT_TYPES)),
                        focus = focus_script(true, secret),
                        cover = *COVER_JS,
                    );
                    let raw = self.evaluate(session_id, &script).await?;
                    let shape = "tuple[int | str | None, bool, bool | None, _Cover | None]";
                    let Some([id, native, focused, cover]) = raw.as_array().map(Vec::as_slice) else {
                        return Err(bad(shape));
                    };
                    if id.as_str() == Some("elsewhere") {
                        return Ok(focus_moved());
                    }
                    if id.as_str() == Some("widened") {
                        let detail = "focus moved to a field that declares more than the one the fill was approved for";
                        return Ok((StepOutcome::Stale, Some(detail.into()), None));
                    }
                    let focused = match focused {
                        Value::Null => None,
                        v => Some(v.as_bool().ok_or_else(|| bad(shape))?),
                    };
                    let covered = if focused == Some(true) { Some(parse_cover(cover)?) } else { None };
                    (opt_i64(id)?, native.as_bool().ok_or_else(|| bad("bool"))?, focused, covered)
                }
                Route::Keyboard => {
                    let script = format!(
                        "{}.includes(window.__fastbrowse?.nodes.get({local_id})?.type)",
                        py_json(&json!(NATIVE_DATE_INPUT_TYPES))
                    );
                    let native = self.evaluate(session_id, &script).await?;
                    (Some(local_id), native == Value::Bool(true), None, None)
                }
            };
        let Some(handed) = handed else {
            return Ok((
                StepOutcome::Failed,
                Some("clicked field has no replacement in the same document and position".into()),
                Some(StepFailure::BrowserError),
            ));
        };
        local_id = handed;
        if !secret && native_date {
            return self.fill_native_date(target, local_id, text).await;
        }
        let mut suggests = false;
        for attempt in 0..2 {
            if attempt > 0 || focused.is_none() {
                let activate = focused.is_none();
                // The pointer route's own focus wait already answered null, so this activated wait is its one retry.
                let retry = keyboard || attempt > 0;
                focused = Some(self.focus(session_id, local_id, true, secret, activate, retry).await?);
                covered = None;
            }
            if focused != Some(true) {
                return Ok((
                    StepOutcome::Failed,
                    Some("target did not receive keyboard focus".into()),
                    Some(StepFailure::BrowserError),
                ));
            }
            // No pointer press rechecked the field on the keyboard route, so the text goes only to the field that was
            // authorized, and on either route only to a field nothing has since been drawn over.
            let refusal = match covered.take() {
                Some(cover) => self.cover_refusal(target, local_id, cover).await,
                None => self.keys_reach(target, keyboard, Some(local_id)).await?,
            };
            if let Some(refusal) = refusal {
                return Ok(refusal);
            }
            // The receiver is read before the text goes in: an input handler that advances focus would otherwise name
            // the next field, not the one that took the text.
            let receiver = self.focused_editable(target).await;
            if secret {
                // Sealed before the renderer can insert, and not earlier: a fill refused before this point typed
                // nothing, so no frame of it can show the secret.
                self.session.seal_frames();
                // A secret must be checked and inserted in one renderer task: CDP insertText would leave a
                // navigation/focus race between checking the origin and dispatching the secret to the page.
                let script = format!(
                    "((id, text, origin) => {{ const e = window.__fastbrowse?.nodes.get(id); \
                     ({watch})(e, text); \
                     const insert = () => {{ if (!e?.isConnected) return 'target_gone'; \
                     if (origin !== null && e.ownerDocument.location.origin !== origin) return 'unauthorized_origin'; \
                     const doc = e.ownerDocument; if (e.getRootNode().activeElement !== e) return 'browser_error'; \
                     {SELECT_TEXT_JS}return doc.execCommand('insertText', false, text) ? null : 'browser_error'; }}; \
                     const refused = insert(); if (refused !== null) ({UNWATCH_INSERT_JS})(); return refused; }})({local_id}, {}, {})",
                    py_json(&json!(text)),
                    py_json(&json!(secret_origin)),
                    watch = *WATCH_INSERT_JS,
                );
                self.sends(Sent::Acted);
                let inserted = self.evaluate(session_id, &script).await?;
                let failure = match inserted.as_str() {
                    Some("target_gone") => Some(StepFailure::TargetGone),
                    Some("unauthorized_origin") => Some(StepFailure::UnauthorizedOrigin),
                    Some("browser_error") => Some(StepFailure::BrowserError),
                    None if inserted.is_null() => None,
                    _ => return Err(bad("secret insertion result")),
                };
                if let Some(failure) = failure {
                    return Ok((
                        StepOutcome::Failed,
                        Some("secret origin or focus changed before insertion".into()),
                        Some(failure),
                    ));
                }
            } else {
                // A document that replaced the field's own has no such field, and its focus is not the run's to type in.
                if self.evaluate(session_id, &watch_insert_js(local_id, text)).await? != Value::Bool(true) {
                    return Err(BrowserError::ContextLost("the field's document is gone".into()));
                }
                self.sends(Sent::Acted);
                self.session.send("Input.insertText", json!({"text": text}), Some(session_id)).await?;
            }
            let mut left = self.fill_left(session_id, local_id, text, receiver.as_ref()).await?;
            if left.unbroken && left.editor && !secret {
                self.paste_lines(target, keyboard, local_id, text).await?;
                left = self.fill_left(session_id, local_id, text, receiver.as_ref()).await?;
            }
            suggests = left.suggests;
            // A fill that failed can still leave its text in the field, which a later read must tell from the site's.
            let left_text =
                receiver.as_ref().is_some_and(|receiver| left.value.is_some() && left.value != receiver.value);
            if left.landed || left_text {
                // A password field can hold more than was typed, its old value beside it, which nothing registered masks.
                let value = left.value.filter(|_| !secret && !left.hidden);
                let element = left.replaced_by.map(|id| format!("{}:{id}", target.1));
                self.state.lock().unwrap().fill_receiver = receiver.map(|receiver| FillReceiver {
                    element: element.unwrap_or(receiver.element),
                    value,
                    ..receiver
                });
            }
            if left.landed {
                break;
            }
            // An editor that took focus after the hand-off looked, and so never got the text, is typed into once more,
            // as a person would on seeing the text had gone nowhere. A keyboard fill never clicked, so no editor was
            // handed focus and a hand-off left by an earlier fill must not be followed.
            let handed = if secret || keyboard {
                Some(local_id)
            } else {
                match self.evaluate(session_id, &format!("({})({local_id}, false)", *HANDED_FOCUS_JS)).await? {
                    Value::String(moved) if moved == "elsewhere" => return Ok(focus_moved()),
                    handed => opt_i64(&handed)?,
                }
            };
            match handed {
                Some(handed) if attempt == 0 && handed != local_id => local_id = handed,
                _ => {
                    let detail = if left.unbroken {
                        "the field holds the supplied text without its line breaks"
                    } else {
                        "field did not retain the supplied text"
                    };
                    return Ok((StepOutcome::Failed, Some(detail.into()), Some(StepFailure::BrowserError)));
                }
            }
        }
        if suggests {
            self.await_suggestions(session_id, local_id).await;
        }
        Ok((StepOutcome::Executed, None, None))
    }

    /// The editable the page holds focus in, named as the observation names a control: the field text inserted now
    /// goes to, which a page that hands focus to another editor makes a different one from the field asked for. It
    /// is looked for through shadow roots and same-origin frames, whose elements the capture numbers in this
    /// document's registry. None when focus is in no such editable, or the page cannot be asked.
    async fn focused_editable(&self, target: &Target) -> Option<FillReceiver> {
        let script = format!(
            "(() => {{ let e = document.activeElement; \
             for (let inner = null; (inner = e?.shadowRoot?.activeElement ?? \
                 (['IFRAME', 'FRAME'].includes(e?.tagName) ? e.contentDocument?.activeElement : null)); ) e = inner; \
             const registry = window.__fastbrowse; \
             if (!registry || !e || !(e.isContentEditable || ['INPUT', 'TEXTAREA'].includes(e.tagName))) return null; \
             if (!registry.ids.has(e)) registry.ids.set(e, registry.next++); \
             registry.nodes.set(registry.ids.get(e), e); \
             return [registry.ids.get(e), String(performance.timeOrigin), ({texts})(e).pop() ?? null]; }})()",
            texts = *FIELD_TEXTS_JS
        );
        let result = self.evaluate(&target.0, &script).await.ok()?;
        let [id, document, value] = result.as_array()?.as_slice() else { return None };
        Some(FillReceiver {
            element: format!("{}:{}", target.1, id.as_i64()?),
            document: document.as_str()?.into(),
            value: value.as_str().map(str::to_owned),
        })
    }

    /// What inserting `text` into the field `local_id` left there and in `receiver`, the editable that had focus, or the
    /// editable that replaced it where the text went in: a framework that redraws a field on input gives the draft a new
    /// identity, and recorded against the old one it was later quoted as the site's text.
    async fn fill_left(
        &self,
        session_id: &str,
        local_id: i64,
        text: &str,
        receiver: Option<&FillReceiver>,
    ) -> Result<FillLeft, BrowserError> {
        let receiver = receiver.and_then(|receiver| receiver.element.rsplit(':').next()).unwrap_or("null");
        // Whether the field asks for suggestions comes back with the check, so an ordinary field's fill does not pay a
        // round trip to learn it has none to wait for.
        let check = format!(
            "'insertWatch' in (window.__fastbrowse ?? {{}}) ? ((ok, e, r, text) => {{ let replaced = null; const reg = window.__fastbrowse, was = reg?.filled, now = was?.doc.activeElement; \
             if (r && !r.isConnected && now && (now.isContentEditable || ['INPUT', 'TEXTAREA'].includes(now.tagName))) {{ \
             const b = now.getBoundingClientRect(); \
             if (was.x >= b.left && was.x <= b.right && was.y >= b.top && was.y <= b.bottom) {{ \
             if (!reg.ids.has(now)) reg.ids.set(now, reg.next++); replaced = reg.ids.get(now); r = now; }} }} \
             return [!!ok, !!ok && !!e && {}(e), \
             !ok && !!e?.isConnected && ({UNBROKEN_JS})(({texts})(e).pop(), text), !!e && {EDITS_TEXT_JS}(e), \
             r?.isConnected ? ({texts})(r).pop() ?? null : null, r?.type === 'password' || r?.dataset?.fastbrowseSecret === '1', replaced]; }})\
             ({}, window.__fastbrowse?.nodes.get({local_id}), window.__fastbrowse?.nodes.get({receiver}), {}) : null",
            *SUGGESTS_JS,
            landed_js(local_id, text),
            py_json(&json!(text)),
            texts = *FIELD_TEXTS_JS,
        );
        let left = self.evaluate(session_id, &check).await?;
        match left.as_array().map(Vec::as_slice) {
            Some(
                [
                    Value::Bool(landed),
                    Value::Bool(suggests),
                    Value::Bool(unbroken),
                    Value::Bool(editor),
                    value,
                    Value::Bool(hidden),
                    replaced,
                ],
            ) => Ok(FillLeft {
                replaced_by: replaced.as_i64(),
                landed: *landed,
                suggests: *suggests,
                unbroken: *unbroken,
                editor: *editor,
                hidden: *hidden,
                value: value.as_str().map(str::to_owned),
            }),
            // Typing can submit the field, and a document that came after the insert says nothing about it.
            None if left.is_null() => Err(BrowserError::ContextLost("the field's document is gone".into())),
            _ => Err(bad("tuple[bool, bool, bool, bool, str | None, bool, int | None]")),
        }
    }

    /// Paste `text` over what the editor `local_id` holds, for an editor that keeps its own lines: it takes inserted
    /// text as one run of a line, breaks and all, and splits only a paste into lines, so a chat message edited in one
    /// was saved with a space for every line break (#1839). Enter is not pressed for a break, since it can send.
    ///
    /// The paste is the page's own event with its own data, so the person's clipboard is neither read nor written. The
    /// editor is given the inserted text back unless the paste changed what it holds, whatever its handler claimed: one
    /// that cancelled and inserted nothing left the message empty, and one that inserted without cancelling got a second
    /// copy.
    async fn paste_lines(
        &self,
        target: &Target,
        keyboard: bool,
        local_id: i64,
        text: &str,
    ) -> Result<(), BrowserError> {
        let session_id = target.0.as_str();
        if !self.focus(session_id, local_id, true, false, false, true).await?
            || self.keys_reach(target, keyboard, Some(local_id)).await?.is_some()
        {
            return Ok(());
        }
        // An editor that refuses inserted text can hold these words from before, and one that also ignores a paste would
        // be left empty by the delete below with nothing able to fill it again. A line of the text is inserted first, and
        // only an editor that takes it is emptied.
        let line = text.lines().find(|line| !line.trim().is_empty()).unwrap_or_default();
        self.session.send("Input.insertText", json!({"text": line}), Some(session_id)).await?;
        let taken = format!(
            "((e, text) => {{ const run = t => t.replace(/\\s+/g, ''); \
             return !!e?.isConnected && ({REDRAWN_JS})(e, () => run(e.innerText) !== run(text), {}); }})\
             (window.__fastbrowse?.nodes.get({local_id}), {})",
            py_float(PASTE_SECONDS * 1000.0),
            py_json(&json!(text))
        );
        if self.evaluate(session_id, &taken).await? != Value::Bool(true)
            || !self.focus(session_id, local_id, true, false, false, true).await?
            || self.keys_reach(target, keyboard, Some(local_id)).await?.is_some()
        {
            return self.restore_text(target, keyboard, local_id, text).await;
        }
        // Such an editor follows the page's selection late, but catches up before it handles an input. Deleting the
        // selected text first makes it do so: pasted straight away, the text joined what the editor still held.
        self.press_key(session_id, Key::Chord { modifiers: 0, key: "Backspace".into() }).await?;
        // An editor renders what it took by the next frame, or later when its handler first awaits something, such as
        // turning the paste into blocks: judged before that, the text was inserted beside the paste still to come. Only
        // an event its handler cancelled can be waited for, since nothing says an ignored one is coming.
        let script = format!(
            "(async (e, text) => {{ if (!e?.isConnected || e.getRootNode().activeElement !== e) return false; \
             const before = e.innerText; const clipboardData = new DataTransfer(); \
             clipboardData.setData('text/plain', text); const ignored = e.dispatchEvent(new ClipboardEvent('paste', \
             {{clipboardData, bubbles: true, cancelable: true, composed: true}})); \
             if (!ignored) await ({REDRAWN_JS})(e, () => e.innerText !== before, {}); await {PRESENTED_JS}; \
             return e.isConnected && e.innerText !== before; }})\
             (window.__fastbrowse?.nodes.get({local_id}), {})",
            py_float(PASTE_SECONDS * 1000.0),
            py_json(&json!(text))
        );
        let pasted = self.evaluate(session_id, &script).await;
        if !matches!(pasted, Ok(Value::Bool(true))) {
            self.restore_text(target, keyboard, local_id, text).await?;
        }
        pasted.map(drop)
    }

    /// Insert `text` over what the editor `local_id`, or the one that took its place, holds. Focusing it selects what is
    /// there, so nothing is typed twice, and takes focus back from wherever a handler moved it.
    async fn restore_text(
        &self,
        target: &Target,
        keyboard: bool,
        local_id: i64,
        text: &str,
    ) -> Result<(), BrowserError> {
        let session_id = target.0.as_str();
        let script = format!(
            "((id) => {{ const r = window.__fastbrowse; if (r?.nodes.get(id)?.isConnected) return id; \
             const was = r?.filled, now = was?.doc.activeElement; if (!now?.isContentEditable) return null; \
             const b = now.getBoundingClientRect(); \
             if (was.x < b.left || was.x > b.right || was.y < b.top || was.y > b.bottom) return null; \
             if (!r.ids.has(now)) r.ids.set(now, r.next++); r.nodes.set(r.ids.get(now), now); \
             return r.ids.get(now); }})({local_id})"
        );
        let Some(id) = self.evaluate(session_id, &script).await?.as_i64() else { return Ok(()) };
        if self.focus(session_id, id, true, false, false, true).await?
            && self.keys_reach(target, keyboard, Some(id)).await?.is_none()
        {
            self.session.send("Input.insertText", json!({"text": text}), Some(session_id)).await?;
        }
        Ok(())
    }

    /// Commit an ISO value to a native date/time input the way its own picker would.
    ///
    /// Typed keystrokes land in whichever locale-formatted segment the picker's shadow UI has focused, so the value the
    /// field writer produces (told the type's form by `native_date_form`) is set directly through the property setter
    /// React and friends also patch over, then the input/change events a form's own handlers expect to see.
    async fn fill_native_date(&self, target: &Target, local_id: i64, value: &str) -> Result<Outcome, BrowserError> {
        let session_id = target.0.as_str();
        let script = format!(
            "((id, value) => {{ const e = window.__fastbrowse?.nodes.get(id); \
             if (!e?.isConnected) return null; \
             const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set; \
             setter.call(e, value); \
             e.dispatchEvent(new Event('input', {{bubbles: true}})); \
             e.dispatchEvent(new Event('change', {{bubbles: true}})); \
             return e.value === value ? String(performance.timeOrigin) : false; }})({local_id}, {})",
            py_json(&json!(value))
        );
        self.sends(Sent::Acted);
        let result = self.session.input_window(session_id, self.evaluate(session_id, &script)).await?;
        Ok(match result {
            Value::Null => (StepOutcome::Stale, Some("target disconnected".into()), Some(StepFailure::TargetGone)),
            Value::String(document) => {
                // The value was set on this field directly, so it is the one that took it.
                self.state.lock().unwrap().fill_receiver = Some(FillReceiver {
                    element: format!("{}:{local_id}", target.1),
                    document,
                    value: Some(value.into()),
                });
                (StepOutcome::Executed, None, None)
            }
            _ => (
                StepOutcome::Failed,
                Some("field did not retain the supplied ISO value".into()),
                Some(StepFailure::BrowserError),
            ),
        })
    }

    /// Give an autocomplete field's suggestions time to arrive before the page is read.
    ///
    /// Typing settles the fingerprint immediately, but the suggestions it asks for arrive over the network afterwards,
    /// so the snapshot caught an empty popup and Jev was asked to choose from a list that had not loaded. The wait is one round
    /// trip, resolves as soon as options appear and returns at once for a field that has no popup to wait for.
    ///
    /// The wait is best effort by construction. Typing into a search box can submit it, and a navigation discards the
    /// renderer promise awaited here, so a fill that worked would fail on the wait that was only there to help it. A
    /// page that moved on has answered the question.
    async fn await_suggestions(&self, session_id: &str, local_id: i64) {
        // A popup that is open is not a popup that is populated, and an empty one is exactly what is waited out, so
        // expansion on its own does not end the wait.
        let script = format!(
            "new Promise(resolve => {{ const e = window.__fastbrowse?.nodes.get({local_id}); \
             const owned = () => {OWNED_JS}(e); const expects = !!e && {suggests}(e); \
             if (!expects) {{ resolve(false); return; }} \
             const listed = () => !!owned()?.querySelector('[role=\"option\"], li, td') \
             || !!e.ownerDocument.querySelector('[role=\"listbox\"] [role=\"option\"]'); \
             if (listed()) {{ resolve(true); return; }} \
             const stop = ok => {{ observer.disconnect(); clearTimeout(timer); resolve(ok); }}; \
             const observer = new MutationObserver(() => {{ if (listed()) stop(true); }}); \
             observer.observe(e.ownerDocument.body, {{childList: true, subtree: true, attributes: true, \
             attributeFilter: ['aria-expanded']}}); \
             const timer = setTimeout(() => stop(false), {}); }})",
            py_float(SUGGESTION_SECONDS * 1000.0),
            suggests = *SUGGESTS_JS
        );
        let _ = self.evaluate(session_id, &script).await;
    }

    async fn select(&self, target: Option<&Target>, option: &str, point: Point) -> Result<Outcome, BrowserError> {
        let Some(target) = target else {
            return Ok((
                StepOutcome::Failed,
                Some("select requires a target".into()),
                Some(StepFailure::MissingTarget),
            ));
        };
        let (session_id, local_id) = (target.0.as_str(), target.2);
        match point {
            Point::Gone | Point::Unsettled => {
                return Ok((StepOutcome::Stale, Some("target disconnected".into()), None));
            }
            // The choice is set without the pointer, so only a cover the page means to be dealt with first refuses it.
            Point::Covered => {
                if let Route::Refused(refusal) = self.route_around(target, false).await? {
                    return Ok(refusal);
                }
            }
            Point::At(..) => {}
        }
        // A list that allows several choices toggles the named option, as a Ctrl-click does: setting `value` kept only
        // that one, and nothing could take one out. Playwright's selectOption sets a whole list instead.
        let script = format!(
            "((id, label) => {{ const e = window.__fastbrowse?.nodes.get(id); \
             if (!e?.isConnected || e.tagName !== 'SELECT') return null; \
             const opt = [...e.options].find(o => o.label === label && !o.disabled); \
             if (!opt) return false; const wanted = !e.multiple || !opt.selected; \
             if (e.multiple) opt.selected = wanted; else e.value = opt.value; \
             e.dispatchEvent(new Event('input', {{bubbles: true}})); \
             e.dispatchEvent(new Event('change', {{bubbles: true}})); \
             return (e.multiple ? opt.selected === wanted : e.value === opt.value) \
               || [...e.selectedOptions].map(o => o.label).join(', '); }})({local_id}, {})",
            py_json(&json!(option))
        );
        // The events are code's own, not trusted, so the window that counts a move as the run's is opened for them.
        self.sends(Sent::Acted);
        let result = self.session.input_window(session_id, self.evaluate(session_id, &script)).await?;
        Ok(match result {
            Value::Null => (StepOutcome::Stale, Some("select target disconnected".into()), None),
            Value::Bool(false) => (
                StepOutcome::Failed,
                Some(format!("no option labelled {}", crate::session::py_repr(option))),
                Some(StepFailure::MissingTarget),
            ),
            Value::Bool(true) => (StepOutcome::Executed, None, None),
            kept => (
                StepOutcome::Failed,
                Some(format!(
                    "the page kept {} instead of {}",
                    match &kept {
                        Value::String(s) => crate::session::py_repr(s),
                        other => other.to_string(),
                    },
                    crate::session::py_repr(option)
                )),
                Some(StepFailure::BrowserError),
            ),
        })
    }

    async fn key(&self, target: Option<&Target>, key: Key, point: Point) -> Result<Outcome, BrowserError> {
        let session_id = match target {
            Some(target) => target.0.clone(),
            None => self.session.active_session_id()?,
        };
        if let Some(target) = target {
            let local_id = target.2;
            match point {
                Point::Gone | Point::Unsettled => {
                    return Ok((StepOutcome::Stale, Some("target disconnected".into()), None));
                }
                // A key needs focus, not the pointer: Enter in a field under a band fixed to the window was refused. A
                // control that takes no pointer hits with nothing drawn over it (a sortable's picked-up card, set to
                // pointer-events: none for the drag) is reached by keys all the same, and the arrows that move it
                // must go to it.
                Point::Covered if self.cover(&session_id, local_id).await? == Cover::None => {}
                Point::Covered => {
                    if let Route::Refused(refusal) = self.route_around(target, false).await? {
                        return Ok(refusal);
                    }
                }
                Point::At(..) => {}
            }
            if !self.focus(&session_id, local_id, false, false, false, true).await? {
                return Ok((
                    StepOutcome::Failed,
                    Some("target did not receive keyboard focus".into()),
                    Some(StepFailure::BrowserError),
                ));
            }
            if let Some(refusal) = self.keys_reach(target, point == Point::Covered, None).await? {
                return Ok(refusal);
            }
        }
        self.press_key(&session_id, key).await?;
        Ok((StepOutcome::Executed, None, None))
    }

    async fn press_key(&self, session_id: &str, key: Key) -> Result<(), BrowserError> {
        self.sends(Sent::Acted);
        let (key, code, text, virtual_key, modifiers) = key.cdp();
        let mut down = json!({"type": "keyDown", "key": key, "code": code, "text": text, "modifiers": modifiers});
        if let Some(virtual_key) = virtual_key {
            down["windowsVirtualKeyCode"] = virtual_key.into();
        }
        self.input(self.session.send("Input.dispatchKeyEvent", down, Some(session_id))).await?;
        let mut up = json!({"type": "keyUp", "key": key, "code": code, "modifiers": modifiers});
        if let Some(virtual_key) = virtual_key {
            up["windowsVirtualKeyCode"] = virtual_key.into();
        }
        self.input(self.session.send("Input.dispatchKeyEvent", up, Some(session_id))).await
    }

    // A handler can move an area again while the page settles. Measure the same document and axis on
    // both sides of the settle and omit the detail if navigation or a redraw removed the scroller.
    async fn scroll_position(&self, active: &str, target: Option<&Target>) -> Option<(f64, bool, f64, f64)> {
        let (session, script) = if let Some((session, _, id, ..)) = target {
            (
                session.as_str(),
                format!(
                    "(() => {{ const r = window.__fastbrowse, e = r?.nodes.get({id}), axis = r?.scrollAxes.get({id}); \
                 if (!e?.isConnected || !axis) return null; const x = axis === 'x'; \
                 return [e.ownerDocument.defaultView.performance.timeOrigin, x, x ? e.scrollLeft : e.scrollTop, \
                 x ? e.scrollWidth - e.clientWidth : e.scrollHeight - e.clientHeight]; }})()"
                ),
            )
        } else {
            (
                active,
                "(() => { const e = document.scrollingElement; return e && \
                [performance.timeOrigin, false, scrollY, e.scrollHeight - e.clientHeight]; })()"
                    .to_owned(),
            )
        };
        serde_json::from_value(self.evaluate(session, &script).await.ok()?).ok()
    }

    async fn scroll(
        &self,
        operation: Operation,
        target: Option<&Target>,
    ) -> Result<(StepOutcome, Option<String>, Option<StepFailure>), BrowserError> {
        if let Some((session_id, _, local_id, ..)) = target {
            let direction = if operation == Operation::ScrollUp { -1 } else { 1 };
            let script = format!(
                "(() => {{ const r = window.__fastbrowse, e = r?.nodes.get({local_id}), \
                 axis = r?.scrollAxes.get({local_id}); if (!e?.isConnected || !axis) return false; \
                 e.scrollBy({{left: axis === 'x' ? e.clientWidth * {direction} : 0, \
                 top: axis === 'y' ? e.clientHeight * {direction} : 0, behavior: 'instant'}}); return true; }})()"
            );
            // A scroll area the page redrew away is a stale target, as a disconnected click target is: raised as an
            // error, it ended the run where a click on the same page was told back and tried again.
            self.sends(Sent::Acted);
            if !truthy(&self.evaluate(session_id, &script).await?) {
                return Ok((
                    StepOutcome::Stale,
                    Some("scroll target is no longer an indexed scroll area".into()),
                    None,
                ));
            }
            return Ok((StepOutcome::Executed, None, None));
        }
        let session_id = self.session.active_session_id()?;
        let delta = if operation == Operation::ScrollUp { -560 } else { 560 };
        // The wheel lands where the page is under the pointer: a point outside the window scrolls nothing. The
        // pre-action measurement this action already made returned the viewport, so the centre costs no command.
        let (width, height) = self.viewport(&session_id).await?;
        let params = json!({"type": "mouseWheel", "x": width / 2.0, "y": height / 2.0, "deltaX": 0, "deltaY": delta});
        self.sends(Sent::Acted);
        self.input(self.session.send("Input.dispatchMouseEvent", params, Some(&session_id))).await?;
        Ok((StepOutcome::Executed, None, None))
    }

    /// Wait for the page to change by itself, for at most `seconds`: the run's remaining time, unbounded for a run
    /// with no time limit.
    ///
    /// This is the step that lets time pass between two reads of a status line. A fixed bound ended it before a page
    /// that updates less often had moved, and the run was told the page did not change. The page's own events say
    /// when to look again (its mutations, its scrolling, a same-document navigation, a player starting, pausing,
    /// ending or muting); the fingerprint, which the settle that follows compares too, says whether what changed is
    /// something an observation shows. A navigation to another document destroys the watch with its context, which is
    /// itself the page changing, and a dialog opening blocks the page, which is too. When `seconds` run out a player's
    /// clock having moved counts as well: the fingerprint leaves it out, and a Wait while a player plays is not told
    /// that the page did not change.
    async fn await_change(&self, seconds: f64) -> Result<Waited, BrowserError> {
        let main = self.session.active_session_id()?;
        let token = NEXT_WAIT.fetch_add(1, Ordering::Relaxed);
        // A run with no time limit gives a wait no deadline. It then ends after one armed watch, so a page that never
        // changes hands the step back as unchanged: the driver can wait again, and the step limit counts each one.
        // A wait too long for a deadline to hold is as unbounded as an infinite one: the driver asked for `wait(1e30)`
        // in a run with no time limit, and the deadline overflowed and panicked.
        let now = Instant::now();
        let deadline = Some(seconds.max(0.0))
            .filter(|seconds| seconds.is_finite())
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .and_then(|wait| now.checked_add(wait))
            .unwrap_or_else(|| now + secs(WAIT_ARM_SECONDS));
        let finish = self.wait_finish_js(token);
        let mut cleanup = WaitCleanup { session: self.session.clone(), finish: finish.clone(), sessions: Vec::new() };
        let dialog = self.session.wait_for_dialog();
        tokio::pin!(dialog);
        let mut installed = HashSet::new();
        let mut first = true;
        let moved = 'wait: loop {
            if Instant::now() >= deadline {
                if first {
                    // No time was left to pass, so the page had none to change in.
                    return Ok(Waited::default());
                }
                break false;
            }
            first = false;
            // One evaluation the page holds past the command deadline counts as a hung page, so a long wait is armed
            // again under it. The watch stays installed between the two, so nothing that happens then is missed.
            let arm_until = Instant::now() + secs(WAIT_ARM_SECONDS);
            let until = deadline.min(arm_until);
            let mut holds = FuturesUnordered::new();
            let mut offered = HashSet::new();
            loop {
                // Taken before the frames are listed, so a frame that attaches in between wakes the next pass.
                let mark = self.lifecycle_mark();
                if self.watch_sessions(token, &main, &mut offered, &mut installed, &mut cleanup, &mut holds).await? {
                    break 'wait true;
                }
                tokio::select! {
                    Some((session_id, held)) = holds.next() => {
                        // A navigation destroys the watch with its context and a frame's removal does the same to
                        // its own, which is itself the page changing.
                        if let Err(error) = held && session_id == main && fatal_wait_error(&error) {
                            cleanup.sessions.clear();
                            return Err(error);
                        }
                        break 'wait true;
                    }
                    // A dialog freezes the renderer, so nothing is sent to it: the watch's lease removes it.
                    () = &mut dialog => {
                        cleanup.sessions.clear();
                        break 'wait true;
                    }
                    () = tokio::time::sleep_until(until) => break,
                    // A frame attached or navigated: watch the sessions that are new, and no others.
                    _ = self.wait_for_lifecycle(mark, f64::INFINITY) => {}
                }
            }
        };
        let mut seen = Waited { semantic: moved, clock: false };
        // Cancellation during a finish evaluation must still remove that watch and the sessions left after it.
        while let Some(session_id) = cleanup.sessions.last().cloned() {
            let bounded = session_id != main;
            match self.wait_evaluate(&session_id, &finish, bounded).await {
                Ok(Value::Array(found)) => {
                    seen.semantic |= found.first().is_some_and(truthy);
                    seen.clock |= found.get(1).is_some_and(truthy);
                }
                Err(error) if session_id == main && fatal_wait_error(&error) => return Err(error),
                // A watch the page no longer has went with its document, or with the frame that held it.
                _ => seen.semantic |= installed.contains(&session_id),
            }
            cleanup.sessions.pop();
        }
        Ok(seen)
    }

    /// An evaluation for a wait. A frame in a process of its own is bounded as every frame read is, so one that
    /// answers nothing is left unwatched rather than holding the page's wait; only the hold itself is not bounded.
    async fn wait_evaluate(&self, session_id: &str, script: &str, frame: bool) -> Result<Value, BrowserError> {
        if frame { self.frame_evaluate(session_id, script).await } else { self.evaluate(session_id, script).await }
    }

    /// The sessions a wait watches: the tab's own and every frame in a process of its own that an observation reads,
    /// ads left out as they are there.
    fn wait_sessions(&self, main: &str) -> Vec<String> {
        let mut sessions = vec![main.to_owned()];
        for (frame, session_id) in self.session.frame_sessions() {
            if !self.session.ad_frame(&frame) && !sessions.contains(&session_id) {
                sessions.push(session_id);
            }
        }
        sessions
    }

    /// Install the watch in each session not yet offered, and start holding on it. True when a session was already
    /// found changed or cannot be watched at all, which for the tab is the page having moved on.
    async fn watch_sessions<'a>(
        &'a self,
        token: u64,
        main: &str,
        offered: &mut HashSet<String>,
        installed: &mut HashSet<String>,
        cleanup: &mut WaitCleanup,
        holds: &mut FuturesUnordered<BoxFuture<'a, (String, Result<Value, BrowserError>)>>,
    ) -> Result<bool, BrowserError> {
        for session_id in self.wait_sessions(main) {
            if !offered.insert(session_id.clone()) {
                continue;
            }
            let is_main = session_id == main;
            if !installed.contains(&session_id) {
                // Recorded before it is sent, so a wait dropped mid-install still removes what it may have put there.
                cleanup.sessions.push(session_id.clone());
                match self.wait_evaluate(&session_id, &self.wait_arm_js(token, true), !is_main).await {
                    Ok(Value::Bool(found)) => {
                        installed.insert(session_id.clone());
                        if found {
                            return Ok(true);
                        }
                    }
                    // The document is not one this run may read, or has no frame left to watch.
                    Ok(_) if is_main => return Ok(true),
                    Ok(_) => continue,
                    Err(error) if is_main && fatal_wait_error(&error) => {
                        cleanup.sessions.clear();
                        return Err(error);
                    }
                    Err(_) if is_main => return Ok(true),
                    // A frame that detached while its watch was installing was removed from the page, as one that
                    // detaches under a hold is. The connection clears a detached session before refusing its calls.
                    Err(_) if !self.wait_sessions(main).contains(&session_id) => return Ok(true),
                    Err(_) => continue,
                }
            }
            let hold = self.wait_arm_js(token, false);
            holds.push(Box::pin(async move {
                let held = self.evaluate(&session_id, &hold).await;
                (session_id, held)
            }));
        }
        Ok(false)
    }

    /// The one read a wait compares before and after: snapshot.js's fingerprint, which holds the semantic hash, the
    /// players' clocks it leaves out, each player's state and the documents it walked, child frames included. A
    /// second reader of the page would drift from what an observation shows.
    fn wait_read_js(&self) -> String {
        format!(
            "const read = () => {{ try {{ return {page}('fingerprint'); }} catch {{ return null; }} }}; \
             const keyOf = f => f ? f.fingerprint + '\\u0000' + f.players : null;",
            page = self.page_js,
        )
    }

    /// Install the watch for wait `token` and report whether it has seen the page change, or with `install` false find
    /// the one installed before and resolve once it has. The page holds the fingerprint of its last observation (snapshot.js), and an install
    /// that finds the page different from it has seen it change: a page that changed between the observation a Wait was
    /// decided on and this install would otherwise become the baseline and never be told apart. A document the run may not read gets no watch. Each arming renews its lease, so a watch whose run went away removes itself.
    ///
    /// The watch hears every document the fingerprint walked, so a granted child frame wakes it as the page does. The
    /// timer samples the fingerprint too, because a script writing `checked` or `selected` as a property raises no
    /// mutation or event for any listener to hear: sampling is the only way to see it, and it stops with the watch.
    fn wait_arm_js(&self, token: u64, install: bool) -> String {
        format!(
            "(() => {{ const r = window.__fastbrowse, home = r ?? window; \
             const waits = (home.__fastbrowseWaits ??= new Map()); \
             const later = r?.nativeSetTimeout ?? setTimeout, clear = r?.nativeClearTimeout ?? clearTimeout; \
             let w = waits.get({token}); \
             if (!w) {{ if (!{install}) return null; {read} const f0 = read(); \
             if (f0 && !f0.granted) return null; \
             w = {{before: keyOf(f0), clocks: f0?.media ?? null, moved: false, wake: [], queued: false, stopped: false, \
             lease: 0, timer: 0, docs: new Map(), read, keyOf}}; \
             const types = {types}; \
             const look = () => {{ w.queued = false; if (w.moved || w.stopped) return; const f = read(); \
             if (keyOf(f) !== w.before) {{ w.moved = true; w.stop(); w.wake.splice(0).forEach(g => g()); }} \
             else hear(f); }}; \
             const nudge = () => {{ if (!w.queued) {{ w.queued = true; later(look, 0); }} }}; \
             const forget = d => {{ w.docs.get(d).disconnect(); \
             for (const type of types) d.removeEventListener(type, nudge, true); w.docs.delete(d); }}; \
             const hear = f => {{ const walked = new Set(f?.documents ?? [document]); \
             if (f) for (const d of [...w.docs.keys()]) if (!walked.has(d)) forget(d); \
             for (const d of walked) {{ if (w.docs.has(d)) continue; \
             const observer = new MutationObserver(nudge); \
             observer.observe(d, {{childList: true, subtree: true, attributes: true, characterData: true}}); \
             for (const type of types) d.addEventListener(type, nudge, true); w.docs.set(d, observer); }} }}; \
             const tick = () => {{ look(); if (!w.moved && !w.stopped) w.timer = later(tick, {sample}); }}; \
             w.stop = () => {{ w.stopped = true; clear(w.timer); for (const d of [...w.docs.keys()]) forget(d); \
             window.navigation?.removeEventListener('currententrychange', nudge); }}; \
             window.navigation?.addEventListener('currententrychange', nudge); hear(f0); \
             w.timer = later(tick, {sample}); waits.set({token}, w); \
             if (f0 && r?.observedFingerprint != null && f0.fingerprint !== r.observedFingerprint) {{ w.moved = true; w.stop(); }} }} \
             clear(w.lease); w.lease = later(() => {{ w.stop(); waits.delete({token}); }}, {lease}); \
             return {install} ? w.moved : w.moved || new Promise(resolve => w.wake.push(() => resolve(true))); }})()",
            read = self.wait_read_js(),
            types = WAIT_EVENTS_JS,
            sample = py_float(WAIT_SAMPLE_SECONDS * 1000.0),
            lease = py_float(WAIT_ARM_SECONDS * 2.0 * 1000.0),
        )
    }

    /// Remove wait `token`'s watch and report `[semantic change, clock moved]` since it was installed: null when the page
    /// no longer has it, as after the document that installed it was replaced.
    fn wait_finish_js(&self, token: u64) -> String {
        format!(
            "(() => {{ const r = window.__fastbrowse, home = r ?? window, waits = home.__fastbrowseWaits; \
             const w = waits?.get({token}); if (!w) return null; waits.delete({token}); w.stop(); \
             (r?.nativeClearTimeout ?? clearTimeout)(w.lease); w.wake.length = 0; const f = w.read(); \
             return [w.moved || w.keyOf(f) !== w.before, (f?.media ?? null) !== w.clocks]; }})()"
        )
    }

    pub(crate) async fn back(&self) -> Result<Outcome, BrowserError> {
        // History can change between the observation that offered BACK and this dispatch, so the predicate that gated
        // it is checked again against the live history rather than trusted from the stale observation.
        let session_id = self.session.active_session_id()?;
        let history = self.session.send("Page.getNavigationHistory", json!({}), Some(&session_id)).await?;
        match self.back_target(&history) {
            None => Ok((
                StepOutcome::Failed,
                Some("no same-origin earlier history entry".into()),
                Some(StepFailure::NavigationFailed),
            )),
            Some(BackTarget::Skipped(url)) => {
                // Loaded once, it is an ordinary entry, and BACK from it returns to the page the run began on.
                self.state.lock().unwrap().back_to.remove(&session_id);
                self.sends(Sent::Acted);
                self.navigate(&url, None).await?;
                Ok((StepOutcome::Executed, None, None))
            }
            Some(BackTarget::Entry(entry)) => {
                self.sends(Sent::Acted);
                self.session.send("Page.navigateToHistoryEntry", json!({"entryId": entry}), Some(&session_id)).await?;
                Ok((StepOutcome::Executed, None, None))
            }
        }
    }

    pub(crate) async fn upload(
        &self,
        target: Option<&Target>,
        files: &[Attachment],
        point: Point,
    ) -> Result<Outcome, BrowserError> {
        let Some(target) = target else {
            return Ok((
                StepOutcome::Failed,
                Some("upload requires a target".into()),
                Some(StepFailure::MissingTarget),
            ));
        };
        if files.is_empty() {
            return Ok((StepOutcome::Failed, Some("no files supplied".into()), Some(StepFailure::BrowserError)));
        }
        let total: i64 = files.iter().map(|f| f.content.0.len() as i64).sum();
        let limit = self.config.max_upload_bytes;
        if total > limit {
            return Ok((
                StepOutcome::Failed,
                Some(format!("{total} bytes exceeds max_upload_bytes ({limit})")),
                Some(StepFailure::BrowserError),
            ));
        }
        match point {
            Point::Gone | Point::Unsettled => {
                return Ok((StepOutcome::Stale, Some("target disconnected".into()), None));
            }
            Point::Covered => return Ok((StepOutcome::Covered, Some(self.covered_detail(target).await), None)),
            Point::At(..) => {}
        }
        // Atomic with the write: the script checks the origin it runs in, so a document that replaced the observed one
        // between the check in `act` and here still gets no file.
        let allowed = self.session.grant_origins().map(<[String]>::to_vec);
        let payload: Vec<Value> = files
            .iter()
            .map(|f| json!({"name": f.name, "type": f.mime_type, "data": BASE64.encode(&f.content.0)}))
            .collect();
        // The snapshot's own `sourceOf` names the input a control stands for, so the upload goes to the input the
        // observation offered, including one a chooser opened that was never on the page.
        let script = format!(
            "((id, files, allowed) => {{ const registry = window.__fastbrowse; const node = registry?.nodes.get(id); \
             if (!node?.isConnected) return 'target_gone'; if (!registry.sourceOf) return 'browser_error'; \
             const e = registry.sourceOf(node); \
             if (e?.type !== 'file' || e.disabled) return 'browser_error'; \
             if (allowed && !allowed.includes(location.origin)) return 'unauthorized_origin'; \
             const dt = new DataTransfer(); \
             for (const f of files) {{ const bin = atob(f.data); \
             const bytes = Uint8Array.from(bin, c => c.charCodeAt(0)); \
             dt.items.add(new File([bytes], f.name, {{type: f.type}})); }} \
             e.files = dt.files; \
             e.dispatchEvent(new Event('input', {{bubbles: true}})); \
             e.dispatchEvent(new Event('change', {{bubbles: true}})); return true; }})({}, {}, {})",
            target.2,
            py_json(&Value::Array(payload)),
            py_json(&json!(allowed))
        );
        self.sends(Sent::Acted);
        let uploaded = self.evaluate(&target.0, &script).await?;
        if uploaded != Value::Bool(true) {
            let failure: StepFailure = serde_json::from_value(uploaded).map_err(|_| bad("upload result"))?;
            return Ok((StepOutcome::Stale, Some("upload target disconnected".into()), Some(failure)));
        }
        Ok((StepOutcome::Executed, None, None))
    }

    /// Move the pointer to a point measured in the DOM, once the browser routes input by the same layout.
    ///
    /// Chrome sends input to a frame by the last frame the page drew, not by the DOM. A fill that scrolled a
    /// cross-origin frame into view left the drawn layout a frame behind, so the click meant for the button below it
    /// went to the old position and the popup it opens never appeared.
    async fn move_to(&self, session_id: &str, (x, y): (f64, f64), drawn: bool) -> Result<(), BrowserError> {
        if !drawn && let Ok(active) = self.session.active_session_id() {
            let _ = timeout(secs(0.5), self.evaluate(&active, PRESENTED_JS)).await;
        }
        let Some((x, y)) = self.aim(session_id, (x, y), true).await? else { return Ok(()) };
        let params = json!({"type": "mouseMoved", "x": x, "y": y});
        self.input(self.session.send("Input.dispatchMouseEvent", params, Some(session_id))).await
    }

    /// Where input for `point` of the session's document is sent, or `None` for a frame it cannot be mapped through. A
    /// frame with no session of its own is measured each time: any move, scroll or script can redraw it. With
    /// `reveal`, the documents around it are scrolled to show the point first.
    async fn aim(&self, session_id: &str, point: (f64, f64), reveal: bool) -> Result<Option<(f64, f64)>, BrowserError> {
        let (process, Some(frame)) = split_frame(session_id) else { return Ok(Some(point)) };
        let size = self.viewport(session_id).await?;
        let placement = self.session.placement(process, frame, size, reveal.then_some(point)).await?;
        Ok(placement.map(|placement| placement.to_process(point)))
    }

    /// Where a press for `point` of the session's document is sent, or why one there would not reach its frame: the
    /// documents around it can draw over it, which no hit test run inside it sees.
    async fn reached(
        &self,
        session_id: &str,
        point: (f64, f64),
    ) -> Result<Result<(f64, f64), &'static str>, BrowserError> {
        let Some(at) = self.aim(session_id, point, false).await? else { return Ok(Err(FRAME_WARPED)) };
        let reaches = split_frame(session_id).1.is_none() || self.session.point_reaches(session_id, at).await?;
        Ok(if reaches { Ok(at) } else { Err(FRAME_COVERED) })
    }

    async fn click_point(
        &self,
        target: &Target,
        point: (f64, f64),
        prepare_fill: bool,
        drawn: bool,
    ) -> Result<Outcome, BrowserError> {
        let mut watched = false;
        let ((outcome, detail, failure), (x, y)) =
            self.stable_point(target, point, prepare_fill, true, drawn, &mut watched).await?;
        if outcome != StepOutcome::Executed {
            return Ok((outcome, detail, failure));
        }
        let at = match self.reached(&target.0, (x, y)).await? {
            Ok(at) => at,
            Err(why) => return Ok((StepOutcome::Covered, Some(why.into()), None)),
        };
        // Every press is shown where and when it is sent, a click's and a fill's alike, at the point the target settled
        // on; an action that stops before pressing shows none. The cursor draws in the active page's viewport only.
        if let Some(cursor) = &self.cursor
            && self.session.active_session_id().is_ok_and(|active| active == target.0)
        {
            cursor.press(x, y).await;
        }
        // Whether the page received the press is read from the input watch, which listens in the capture phase before
        // any page script and reports each trusted press event: `Input.dispatchMouseEvent` is answered once the browser
        // accepted the event, not once the page ran it, and a tab in the background has dropped presses that were
        // answered all the same.
        let mut presses = self.session.watch_presses();
        let clicks = self.session.watch_clicks();
        let mouse = |kind| {
            let params = json!({"type": kind, "x": at.0, "y": at.1, "button": "left", "clickCount": 1});
            self.input(self.session.send("Input.dispatchMouseEvent", params, Some(&target.0)))
        };
        self.sends(if prepare_fill { Sent::Pressed } else { Sent::Acted });
        tokio::try_join!(mouse("mousePressed"), mouse("mouseReleased"))?;
        self.session.choosers_pinned().await;
        // A dialog the press opened was opened by a page that received it, and holds the renderer a read would wait on.
        if self.session.pending_dialog().is_none() {
            // Where the watch answered a ping from the control's document just before the press, it has listened there
            // since the document began, so the wait ends when a press is reported, a dialog opens, or the page has had
            // as long as an input event is given to answer. Elsewhere (a document that was open before the watch,
            // one whose listeners a document.open removed) a missing report proves nothing, so there is nothing to
            // wait for: one read that follows the press says whether it was reported, and the step is unconfirmed
            // when it was not. A page that answers neither is hung.
            let mut released = false;
            let silent = !watched || {
                let arrival = timeout(secs(INPUT_REPLY_SECONDS), presses.changed());
                let arrived = self.until_dialog(arrival).await;
                released = matches!(arrived, Some(Ok(Ok(()))));
                matches!(arrived, Some(Err(_)))
            };
            if silent {
                let live = timeout(secs(INPUT_REPLY_SECONDS), self.evaluate(&target.0, PRESS_LIVE_JS));
                match self.until_dialog(live).await {
                    None | Some(Ok(Err(_))) => {}
                    Some(Ok(Ok(_))) if presses.has_changed().unwrap_or(true) => released = true,
                    Some(Ok(Ok(_))) if watched => {
                        return Ok((
                            StepOutcome::Failed,
                            Some("the click was sent but the page received no mouse event, so it did not land; the control was not pressed".into()),
                            Some(StepFailure::BrowserError),
                        ));
                    }
                    Some(Ok(Ok(_))) => {
                        return Ok((
                            StepOutcome::Executed,
                            Some(
                                "the click was sent, but the page did not confirm it was listening for the press, so whether \
                                 it received the click is not known; read the page before pressing again"
                                    .into(),
                            ),
                            None,
                        ));
                    }
                    Some(Err(_)) => {
                        self.session.client()?.missed_deadline(&target.0);
                        return Err(BrowserError::PageUnresponsive(Failure::new(
                            "click/unconfirmed",
                            "a click was sent and the page answered neither a press report nor a read",
                        )));
                    }
                }
            }
            // Chrome sends the click, when it sends one, in the release's own task, so a read the page answers after
            // the release has seen its report. A release with no click means the pressed element was replaced while
            // held down, and code cannot tell which way: a text box's blur redrew the Post beside it and the press did
            // nothing (#1723), or a menu item acted on mousedown and then removed itself. The step stays executed, so a
            // commit it may have made counts and a second press is checked against the page, and the driver is told
            // to read the page first; reported as failed, a Post that posted on mousedown was sent again.
            if released && self.session.pending_dialog().is_none() && !clicks.has_changed().unwrap_or(true) {
                let read = timeout(secs(INPUT_REPLY_SECONDS), self.evaluate(&target.0, PRESS_LIVE_JS));
                if matches!(self.until_dialog(read).await, Some(Ok(Ok(_)))) && !clicks.has_changed().unwrap_or(true) {
                    self.state.lock().unwrap().no_click = true;
                    return Ok((
                        StepOutcome::Executed,
                        Some(
                            "the page took the press and the release but Chrome sent no click: the pressed element \
                             was replaced while held down. A control that acts on the press may have acted, one that \
                             acts on the click did not; read the page for what it did before pressing again"
                                .into(),
                        ),
                        None,
                    ));
                }
            }
        }
        Ok((StepOutcome::Executed, None, None))
    }

    async fn stable_point(
        &self,
        target: &Target,
        mut point: (f64, f64),
        prepare_fill: bool,
        scroll: bool,
        mut drawn: bool,
        watched_at_press: &mut bool,
    ) -> Result<(Outcome, (f64, f64)), BrowserError> {
        // Pointer entry can move, cover or repurpose a widget. Press only after the same guarded target stays under the
        // pointer across rendered frames; a moving target never earns a speculative click.
        let deadline = Instant::now() + secs(TARGET_STABILITY_SECONDS);
        loop {
            // Only the first point was measured in a call that waited for its frame; a later one may have scrolled.
            self.move_to(&target.0, point, drawn).await?;
            drawn = false;
            let check = self.before_action(Some(target), Hit::Press, prepare_fill, true, scroll, false);
            let checked = tokio::select! {
                checked = check => {
                    if self.session.pending_dialog().is_some() {
                        None
                    } else {
                        Some(checked)
                    }
                }
                () = self.session.wait_for_dialog() => None,
            };
            let Some(checked) = checked else {
                return Ok((
                    (
                        StepOutcome::Failed,
                        Some("pointer movement opened a dialog before press".into()),
                        Some(StepFailure::DialogInterrupted),
                    ),
                    point,
                ));
            };
            let (_, guard, fresh, _, _, _, connected, watched) = checked?;
            if guard != target.3 || fresh == Point::Gone {
                return Ok((
                    (
                        StepOutcome::Stale,
                        Some("control changed since observation".into()),
                        (!connected).then_some(StepFailure::TargetGone),
                    ),
                    point,
                ));
            }
            // Covered at the press, as at the first look: the report names what covers it either way.
            let Point::At(x, y) = fresh else {
                return Ok(((StepOutcome::Covered, Some(self.covered_detail(target).await), None), point));
            };
            if (x, y) == point {
                *watched_at_press = watched;
                return Ok(((StepOutcome::Executed, None, None), point));
            }
            if Instant::now() >= deadline {
                return Ok((
                    (StepOutcome::Stale, Some("target did not stop moving before pointer press".into()), None),
                    point,
                ));
            }
            point = (x, y);
        }
    }

    /// Drag the source onto the drop target with real pointer input: press, a path of moves, release.
    ///
    /// The travel is what makes it a drag and not a click at the source. HTML5 drag-and-drop and a page's own pointer
    /// handlers both start only after the pointer moves with the button held, and a single jump to the target is read
    /// as a teleport rather than a drag. Chrome turns this same held-button path into a native drag when the element is
    /// `draggable`, so one implementation drives both kinds of drag.
    async fn drag(
        &self,
        target: Option<&Target>,
        point: Point,
        destination_id: Option<&str>,
        drag_path: Option<&DragPath>,
    ) -> Result<Outcome, BrowserError> {
        let Some(target) = target else {
            return Ok((StepOutcome::Failed, Some("drag requires a source".into()), Some(StepFailure::MissingTarget)));
        };
        // A drag moves the pointer for long enough for the documents around such a frame to redraw it from under the
        // held button, so none is made there.
        let framed = |control: &Target| split_frame(&control.0).1.is_some();
        let dropped = destination_id.and_then(|id| self.last()?.controls.get(id).map(framed));
        if framed(target) || dropped == Some(true) {
            return Ok((StepOutcome::Failed, Some(FRAME_DRAG.into()), Some(StepFailure::BrowserError)));
        }
        if let Some(path) = drag_path {
            if destination_id.is_some() {
                return Ok((
                    StepOutcome::Failed,
                    Some("a same-control drag cannot have a drop target".into()),
                    Some(StepFailure::BrowserError),
                ));
            }
            return self.drag_path(target, path).await;
        }
        let Some(destination_id) = destination_id else {
            return Ok((
                StepOutcome::Failed,
                Some("drag requires a drop target".into()),
                Some(StepFailure::MissingTarget),
            ));
        };
        let point = match point {
            Point::Gone | Point::Unsettled => {
                return Ok((StepOutcome::Stale, Some("drag source disconnected".into()), None));
            }
            Point::Covered => return Ok((StepOutcome::Covered, Some(self.covered_detail(target).await), None)),
            Point::At(x, y) => (x, y),
        };
        let Some(drop) = self.last().and_then(|last| last.controls.get(destination_id).cloned()) else {
            return Ok((StepOutcome::Stale, Some("unknown drop target id".into()), Some(StepFailure::MissingTarget)));
        };
        if drop.0 != target.0 {
            return Ok((
                StepOutcome::Failed,
                Some("drag across browser frame sessions is not supported".into()),
                Some(StepFailure::BrowserError),
            ));
        }
        // Both ends at one point is a press and release with no travel, which Chrome delivers as a click.
        if drop == *target {
            return Ok((
                StepOutcome::Failed,
                Some("drag source and drop target are the same control".into()),
                Some(StepFailure::BrowserError),
            ));
        }
        // The drop target is hit-tested exactly as the source is: its point is only computed when the live guard still
        // matches the observed one, so a target that moved or was covered since the observation is stale.
        let ((_, _, drop_point, _, _, _, _, _), _) = self.drop_point(&drop, true).await?;
        if !matches!(drop_point, Point::At(..)) {
            return Ok((StepOutcome::Stale, Some("drop target disconnected".into()), None));
        }
        // Finding the destination can scroll the source away. Scrolling back would invalidate the drop point.
        let ((outcome, detail, failure), (start_x, start_y)) =
            self.stable_point(target, point, false, false, false, &mut false).await?;
        if outcome != StepOutcome::Executed {
            return Ok((outcome, detail, failure));
        }
        // Pointer entry on the source can repurpose the destination after its first guard check.
        let ((_, _, drop_point, _, _, _, _, _), _) = self.drop_point(&drop, false).await?;
        let Point::At(end_x, end_y) = drop_point else {
            return Ok((StepOutcome::Stale, Some("drop target changed before pointer press".into()), None));
        };
        let session_id = target.0.as_str();
        let mut points = Vec::with_capacity(DRAG_STEPS as usize + 2);
        points.push((start_x, start_y));
        for step in 1..=DRAG_STEPS {
            let fraction = f64::from(step) / f64::from(DRAG_STEPS);
            points.push((start_x + (end_x - start_x) * fraction, start_y + (end_y - start_y) * fraction));
        }
        points.extend(std::iter::repeat_n((end_x, end_y), 5));
        let duration = Duration::from_secs_f64(DRAG_STEP_SECONDS * f64::from(DRAG_STEPS + 5));
        self.trace_action_cursor(&points, duration).await;
        // A native drag's dragstart handler can repurpose or cover the destination before the pointer arrives, so a
        // native drag checks it again after the first move; a page's own pointer drag is checked when it is released.
        let native = self
            .evaluate(session_id, &format!("window.__fastbrowse?.nodes.get({})?.draggable === true", target.2))
            .await
            .ok()
            .is_some_and(|value| value == Value::Bool(true));
        let press = json!({"type": "mousePressed", "x": start_x, "y": start_y, "button": "left", "clickCount": 1, "buttons": 1});
        self.sends(Sent::Acted);
        self.input(self.session.send("Input.dispatchMouseEvent", press, Some(session_id))).await?;
        let mut held = self.held(session_id, (start_x, start_y), 0);
        // A press with no travel is a click; the drag starts on the first move that clears Chrome's threshold.
        sleep(secs(DRAG_STEP_SECONDS)).await;
        // A drag handler can repurpose or cover the destination once the gesture starts, and again as the pointer
        // arrives, so the drop is made only on the control that was checked; any other change cancels the drag.
        for step in 1..=DRAG_STEPS {
            let fraction = f64::from(step) / f64::from(DRAG_STEPS);
            self.drag_move(
                session_id,
                start_x + (end_x - start_x) * fraction,
                start_y + (end_y - start_y) * fraction,
                0,
            )
            .await?;
            sleep(secs(DRAG_STEP_SECONDS)).await;
            if step == 1 && native {
                let ((_, _, landed, _, _, _, _, _), _) = self.drop_point(&drop, false).await?;
                if !matches!(landed, Point::At(..)) {
                    self.cancel_drag(session_id, (start_x, start_y), 0).await?;
                    held.done();
                    return Ok((StepOutcome::Stale, Some("drop target changed during the drag".into()), None));
                }
            }
        }
        // Hover styling can shift the destination's point (a border, a nudge, a placeholder above it), so the release
        // follows the control to its live point. Whatever moved, the release is made only where a hit test at the exact
        // release point, with the pointer resting on it, finds the destination or the dragged source: a page's release
        // handler and Chrome's drop both act on what holds that point, and any other element there (a cover, an
        // overlay inserted or revealed during the drag) would take a drop that was never chosen.
        let mut at = (end_x, end_y);
        for _ in 0..2 {
            // Chrome drops on the target its last dragover reached, not on what lies under the pointer now, and takes a
            // newly entered target only after the dragover a further move sends. Two moves at rest bring Chrome's target
            // up to date before the hit test, or a control that slid back under the pointer since the last move would
            // pass the check while the drop went to the one hovered before it.
            for _ in 0..2 {
                self.drag_move(session_id, at.0, at.1, 0).await?;
                sleep(secs(DRAG_STEP_SECONDS)).await;
            }
            let ((_, live, landed, _, _, _, connected, _), no_hits) = self.drop_point(&drop, false).await?;
            // A destination the drag renamed or repurposed (a dragover handler, or a pointer script) is no longer the
            // control that was chosen, though the hit test still finds it, for a native drag as for a pointer one.
            if !connected || live != drop.3 {
                break;
            }
            // A target that takes no hits is released where the pointer rests, so what lies under that point decides
            // the drop: an unchanged centre does not show it is still the target, or a container holding it.
            let receives = if no_hits {
                self.receives_drop(&drop, at).await?
            } else {
                self.release_point_holds(session_id, drop.2, target.2, at).await
            };
            if receives {
                self.release(session_id, at.0, at.1, 0).await?;
                held.done();
                return Ok((StepOutcome::Executed, None, None));
            }
            match landed {
                Point::At(x, y) if !no_hits && (x, y) != at => at = (x, y),
                _ => break,
            }
        }
        self.cancel_drag(session_id, (start_x, start_y), 0).await?;
        held.done();
        Ok((StepOutcome::Stale, Some("drop target changed during the drag".into()), None))
    }

    /// Where a drag is released on its drop target, and whether the target takes no pointer hits. A sortable sets
    /// pointer-events: none on its cards while one is held, so the point at a card's centre lands on the list holding
    /// it. A target nothing is drawn over still takes the drop, which the library works out from where the pointer
    /// rests, so its centre is the point and the pointer stays where it is: the card slides aside as the held one
    /// arrives, and following it moves the pointer onto the next slot.
    /// The rest of the target's live state comes back with the point, as `before_action` gives it.
    async fn drop_point(&self, drop: &Target, first: bool) -> Result<(TargetState, bool), BrowserError> {
        let state = self.before_action(Some(drop), Hit::Press, false, false, first, false).await?;
        if state.2 != Point::Covered || self.cover(&drop.0, drop.2).await? != Cover::None {
            return Ok((state, false));
        }
        let script = format!(
            "(() => {{ const e = window.__fastbrowse?.nodes.get({}); if (!e?.isConnected) return null; \
             if (e.ownerDocument.defaultView.getComputedStyle(e).pointerEvents !== 'none') return null; \
             let r = e.getBoundingClientRect(), x = r.left + r.width / 2, y = r.top + r.height / 2, \
                 node = e, view = e.ownerDocument.defaultView; \
             while (view.frameElement) {{ const frame = view.frameElement.getBoundingClientRect(); \
               x = frame.x + (view.frameElement.clientLeft + x) * frame.width / view.frameElement.offsetWidth; \
               y = frame.y + (view.frameElement.clientTop + y) * frame.height / view.frameElement.offsetHeight; \
               node = view.frameElement; view = node.ownerDocument.defaultView; }} return [x, y]; }})()",
            drop.2
        );
        let centre = match self.evaluate(&drop.0, &script).await? {
            Value::Array(xy) => match (xy.first().and_then(Value::as_f64), xy.get(1).and_then(Value::as_f64)) {
                (Some(x), Some(y)) => Point::At(x, y),
                _ => Point::Gone,
            },
            _ => Point::Gone,
        };
        Ok(((state.0, state.1, centre, state.3, state.4, state.5, state.6, state.7), true))
    }

    /// Whether a release at `at` reaches the drop target or a container holding it. A target that takes no pointer hits
    /// still receives a drop through its list, but once it has moved away, or a nested control takes hits inside it,
    /// the pointer rests over a different control and releasing there drops onto that one.
    async fn receives_drop(&self, drop: &Target, at: (f64, f64)) -> Result<bool, BrowserError> {
        let script = format!(
            "(() => {{ const e = window.__fastbrowse?.nodes.get({}); if (!e?.isConnected) return false; \
             const chain = []; let view = e.ownerDocument.defaultView; \
             while (view.frameElement) {{ chain.unshift(view.frameElement); view = view.frameElement.ownerDocument.defaultView; }} \
             let x = {}, y = {}; \
             for (const f of chain) {{ const r = f.getBoundingClientRect(); \
               x = (x - r.x) * f.offsetWidth / r.width - f.clientLeft; \
               y = (y - r.y) * f.offsetHeight / r.height - f.clientTop; }} \
             const hit = e.ownerDocument.elementFromPoint(x, y); return !!hit && hit.contains(e); }})()",
            drop.2, at.0, at.1
        );
        Ok(self.evaluate(&drop.0, &script).await? == Value::Bool(true))
    }

    /// Whether the element at the top-viewport `point` is the destination or the dragged source, or inside one with no
    /// other control between.
    ///
    /// The source counts because a sortable list moves the dragged item into the destination's slot as the pointer
    /// passes it, so the item is what holds the release point. A drag ghost drawn with `pointer-events: none` is never
    /// the hit.
    async fn release_point_holds(&self, session_id: &str, drop_id: i64, source_id: i64, point: (f64, f64)) -> bool {
        let script = format!(
            "(() => {{ const holds = id => Array.isArray(({HIT_TEST_JS})(id, false, {}, {TOP_RECT_JS})); \
             return holds({drop_id}) || holds({source_id}); }})()",
            json!([point.0, point.1])
        );
        self.evaluate(session_id, &script).await.ok() == Some(Value::Bool(true))
    }

    /// Dispatch a complete path on one target, retaining every point the model supplied.
    async fn drag_path(&self, target: &Target, path: &DragPath) -> Result<Outcome, BrowserError> {
        // No scroll: the path was drawn against the target where the screenshot showed it, which `reveal` settled.
        let (_, guard, point, _, _, _, connected, _) =
            self.before_action(Some(target), Hit::Press, false, false, false, false).await?;
        if guard != target.3 || !connected || matches!(point, Point::Gone | Point::Unsettled) {
            return Ok((StepOutcome::Stale, Some("drag target disconnected".into()), None));
        }
        if matches!(point, Point::Covered) {
            return Ok((StepOutcome::Covered, Some(self.covered_detail(target).await), None));
        }
        let Some(target_box) = self.drag_box(target).await? else {
            return Ok((StepOutcome::Stale, Some("drag target is not visible".into()), None));
        };
        if path.points.is_empty() {
            return Ok((
                StepOutcome::Failed,
                Some("drag path requires at least one movement point".into()),
                Some(StepFailure::BrowserError),
            ));
        }
        let mut points = Vec::with_capacity(path.points.len() + 2);
        for point in std::iter::once(&path.press).chain(&path.points).chain(std::iter::once(&path.release)) {
            // A range test is false for NaN and both infinities, so it also rejects a non-finite coordinate.
            if !(0.0..=1.0).contains(&point.x) || !(0.0..=1.0).contains(&point.y) {
                return Ok((
                    StepOutcome::Failed,
                    Some("drag path coordinates must be finite and within the target box".into()),
                    Some(StepFailure::BrowserError),
                ));
            }
            points.push((target_box.0 + point.x * target_box.2, target_box.1 + point.y * target_box.3));
        }
        let (press, release) = (points[0], points[points.len() - 1]);
        let modifiers = if path.shift { 8 } else { 0 };
        let duration = Duration::from_secs_f64(DRAG_STEP_SECONDS * (path.points.len() as f64 + 1.0));
        let session_id = target.0.as_str();
        // The glide to the press point gives the page time to change, so the target is checked again after it.
        if let Some(cursor) = &self.cursor {
            cursor.glide(press.0, press.1).await;
        }
        self.trace_action_cursor(&points, duration).await;
        if !self.drag_destination(target, target_box, press, true).await? {
            return Ok((StepOutcome::Covered, Some("the drag press point is no longer on the target".into()), None));
        }
        let press_event = json!({
            "type": "mousePressed",
            "x": press.0,
            "y": press.1,
            "button": "left",
            "clickCount": 1,
            "buttons": 1,
            "modifiers": modifiers,
        });
        // Chrome can receive the press even if this future is dropped while its reply is pending.
        // A drop guard cannot check where the page moved its controls, so release outside the viewport.
        let outside = (-1.0, -1.0);
        let mut held = self.held(session_id, outside, modifiers);
        self.sends(Sent::Acted);
        self.input(self.session.send("Input.dispatchMouseEvent", press_event, Some(session_id))).await?;
        // A surface that strokes on pointer moves needs a move at the release point too. Its handler can move or
        // cover the surface, so check again before sending the release.
        for &at in &points[1..] {
            sleep(secs(DRAG_STEP_SECONDS)).await;
            if !self.drag_destination(target, target_box, at, false).await? {
                return self.abort_drawn_drag(&mut held).await;
            }
            self.drag_move(session_id, at.0, at.1, modifiers).await?;
        }
        if !self.drag_destination(target, target_box, release, false).await? {
            return self.abort_drawn_drag(&mut held).await;
        }
        self.release(session_id, release.0, release.1, modifiers).await?;
        held.done();
        Ok((StepOutcome::Executed, None, None))
    }

    fn held(&self, session_id: &str, at: (f64, f64), modifiers: i64) -> Held {
        Held { session: self.session.clone(), session_id: session_id.to_owned(), at, modifiers, armed: true }
    }

    /// Validate the live box and the actual recipient in the same renderer task before each pointer event.
    async fn drag_destination(
        &self,
        target: &Target,
        target_box: DragBox,
        at: (f64, f64),
        press: bool,
    ) -> Result<bool, BrowserError> {
        let script = format!(
            r"((id, guard, expected, at, press) => {{
                const r = window.__fastbrowse, e = r?.nodes.get(id);
                if (!e?.isConnected) return false;
                const captures = r.drawnPointers ??= new WeakMap();
                let state = captures.get(e);
                if (press) {{
                    if (!state) {{
                        state = {{pointer: null}};
                        captures.set(e, state);
                        e.addEventListener('pointerdown', event => {{
                            if (event.isTrusted && event.pointerType === 'mouse') state.pointer = event.pointerId;
                        }}, true);
                    }}
                    state.pointer = null;
                }}
                const valid = r.guardKey?.(e, id) === guard
                    && JSON.stringify(({DRAG_BOX_JS})(e, {TOP_RECT_JS})) === JSON.stringify(expected);
                // Pointer capture overrides elementFromPoint, including pending capture set by pointerdown.
                const pointer = press ? null : state?.pointer;
                if (pointer != null && e.hasPointerCapture(pointer)) return valid;
                if (pointer != null) {{
                    const roots = [e.ownerDocument];
                    for (const root of roots) {{
                        for (const node of root.querySelectorAll('*')) {{
                            if (node.hasPointerCapture(pointer)) {{
                                node.releasePointerCapture(pointer);
                                return false;
                            }}
                            if (node.shadowRoot) roots.push(node.shadowRoot);
                        }}
                    }}
                }}
                return valid && Array.isArray(({HIT_TEST_JS})(id, false, at, {TOP_RECT_JS}));
            }})({}, {}, {}, {}, {press})",
            target.2,
            json!(target.3),
            json!(target_box),
            json!(at),
        );
        Ok(self.evaluate(&target.0, &script).await? == Value::Bool(true))
    }

    async fn abort_drawn_drag(&self, held: &mut Held) -> Result<Outcome, BrowserError> {
        self.input(self.session.send("Input.cancelDragging", json!({}), Some(&held.session_id))).await?;
        self.release(&held.session_id, held.at.0, held.at.1, held.modifiers).await?;
        held.done();
        Ok((StepOutcome::Stale, Some("drag path no longer targets the drawing surface".into()), None))
    }

    /// The part of the target in view, measured in the top viewport's CSS pixels like `CdpPage::edges`.
    async fn drag_box(&self, target: &Target) -> Result<Option<DragBox>, BrowserError> {
        let script = format!("({DRAG_BOX_JS})(window.__fastbrowse?.nodes.get({}), {TOP_RECT_JS})", target.2);
        Ok(serde_json::from_value(self.evaluate(&target.0, &script).await?).ok().flatten())
    }

    /// Carry the in-page cursor along a drag's path, from its press point, while the input is sent.
    async fn trace_action_cursor(&self, points: &[(f64, f64)], duration: Duration) {
        if let Some(cursor) = &self.cursor {
            cursor.trace(points, duration).await;
        }
    }

    /// Abandon a drag in progress without dropping it anywhere.
    ///
    /// Chrome cancels a native drag outright, so no drop event fires; a page's own pointer drag has no such cancel, and
    /// Escape before letting go where the card was picked up is the convention those libraries honour.
    async fn cancel_drag(&self, session_id: &str, start: (f64, f64), modifiers: i64) -> Result<(), BrowserError> {
        self.drag_move(session_id, start.0, start.1, modifiers).await?;
        self.input(self.session.send("Input.cancelDragging", json!({}), Some(session_id))).await?;
        self.key(None, Key::Escape, Point::Gone).await?;
        self.release(session_id, start.0, start.1, modifiers).await
    }

    async fn drag_move(&self, session_id: &str, x: f64, y: f64, modifiers: i64) -> Result<(), BrowserError> {
        let params =
            json!({"type": "mouseMoved", "x": x, "y": y, "button": "left", "buttons": 1, "modifiers": modifiers});
        self.input(self.session.send("Input.dispatchMouseEvent", params, Some(session_id))).await
    }

    async fn release(&self, session_id: &str, x: f64, y: f64, modifiers: i64) -> Result<(), BrowserError> {
        let params = json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1, "buttons": 0, "modifiers": modifiers});
        self.input(self.session.send("Input.dispatchMouseEvent", params, Some(session_id))).await
    }

    /// Dispatch an input event without waiting on a handler that a JavaScript dialog is blocking.
    ///
    /// CDP answers an input event only after the page's handlers return, and `confirm()` inside a handler does not
    /// return until the dialog is handled; the event has been delivered either way. Dropping the wait for the answer
    /// does not undo an event already delivered to a dialog handler.
    pub(crate) async fn input(
        &self,
        send: impl Future<Output = Result<Value, BrowserError>>,
    ) -> Result<(), BrowserError> {
        tokio::select! {
            sent = timeout(secs(INPUT_REPLY_SECONDS), send) => match sent {
                Ok(sent) => sent.map(drop),
                // A page that answers the read carries on, and the next observation shows what the event did. One
                // that answers neither is hung: the agent reopens it once rather than drive a dead renderer, and
                // the met deadline has the next navigation open it in a fresh tab.
                Err(_) => match self.report_unanswered().await {
                    Some(hung) => {
                        self.session.client()?.missed_deadline(&hung);
                        Err(BrowserError::PageUnresponsive(Failure::new(
                            "input/unanswered",
                            "an input event went unanswered, and the page did not answer a read either",
                        )))
                    }
                    None => Ok(()),
                },
            },
            () = self.session.wait_for_dialog() => Ok(()),
        }
    }

    /// What state the page was in, as booleans alone: a public log must not carry anything a page can write. Returns
    /// the page's session when it did not answer the read either, so it is hung.
    async fn report_unanswered(&self) -> Option<String> {
        let script =
            "[document.visibilityState === 'visible', document.hasFocus(), document.readyState === 'complete']";
        let started = Instant::now();
        let Ok(id) = self.session.active_session_id() else {
            warn("an input event went unanswered with no active page");
            return None;
        };
        let (page, hung) = match timeout(secs(INPUT_REPLY_SECONDS), self.evaluate(&id, script)).await {
            Ok(Ok(state)) => {
                (format!("visible, focused, loaded {state} after {:.1}s", started.elapsed().as_secs_f64()), false)
            }
            Ok(Err(error)) => {
                (format!("read failed ({})", error.kind()), matches!(error, BrowserError::PageUnresponsive(_)))
            }
            Err(_) => ("did not answer a read either".to_owned(), true),
        };
        warn(&format!("an input event went unanswered; page: {page}"));
        hung.then_some(id)
    }

    async fn focus(
        &self,
        session_id: &str,
        local_id: i64,
        prepare_fill: bool,
        secret: bool,
        activate: bool,
        retry: bool,
    ) -> Result<bool, BrowserError> {
        // A pointer click normally focused the document already; background tabs still need activation. The script
        // answers null for a document without focus, before focusing it or after the wait, and the tab is brought
        // forward once more: focus the window lost after an activation is taken back rather than failing the fill.
        let script = focus_script(prepare_fill, secret);
        if activate {
            self.session.bring_to_front().await?;
        }
        let mut result =
            self.evaluate(session_id, &format!("{script}({local_id}, {})", py_json(&json!(activate)))).await?;
        if result.is_null() && retry {
            self.session.bring_to_front().await?;
            result = self.evaluate(session_id, &format!("{script}({local_id}, true)")).await?;
        }
        Ok(truthy(&result))
    }

    pub(crate) async fn before_action(
        &self,
        target: Option<&Target>,
        hit: Hit,
        prepare_fill: bool,
        after_move: bool,
        scroll: bool,
        present: bool,
    ) -> Result<TargetState, BrowserError> {
        let Some(target) = target else {
            let (fingerprint, address) = self.fingerprint_and_address().await?;
            return Ok((fingerprint, None, Point::Gone, false, false, address, false, false));
        };
        let (session_id, local_id, guard) = (&target.0, target.2, &target.3);
        let active = self.session.active_session_id()?;
        let same_session = *session_id == active;
        // Input routing uses the top frame's drawn layout. An OOPIF cannot wait for that frame in its own renderer, so
        // only that path needs a separate round trip before checking the target.
        if after_move && !same_session {
            self.evaluate(&active, PRESENTED_JS).await?;
        }
        // Guard validation and hit testing share a renderer task, so no page script can swap the verified control
        // between them. Stale controls must never be scrolled into view.
        let mut script = String::from("(async () => { ");
        // The watch ping runs window listeners. Read the guard and point after synchronous updates.
        if after_move {
            script.push_str(&format!(
                "const node = window.__fastbrowse?.nodes.get({local_id}); \
                 const watched = !!node?.isConnected && \
                 !node.ownerDocument.defaultView.dispatchEvent(new Event('fastbrowse-input-ping', {{cancelable: true}})); "
            ));
        } else {
            script.push_str("const watched = false; ");
        }
        if after_move && same_session {
            script.push_str(&format!("await {PRESENTED_JS}; "));
        }
        script.push_str("const r = window.__fastbrowse; ");
        let fingerprint = if after_move { "''" } else { self.fingerprint_js.as_str() };
        script.push_str(&format!("const fingerprint = {fingerprint}; "));
        script
            .push_str(&format!("const guard = r?.guardKey ? r.guardKey(r.nodes.get({local_id}), {local_id}) : null; "));
        script.push_str(&format!(
            "const point = {} && guard === {} ? ({HIT_TEST_JS})({local_id}, {}, null, null, {}) : null; ",
            py_json(&json!(hit != Hit::Skip)),
            py_json(&json!(guard)),
            py_json(&json!(scroll)),
            py_json(&json!(hit == Hit::Hover))
        ));
        if prepare_fill {
            script.push_str(&format!(
                "if (Array.isArray(point)) {{ const e = r.nodes.get({local_id}); \
                 const rect = e.getBoundingClientRect(); \
                 r.handoff = {{doc: e.ownerDocument, root: e.getRootNode(), \
                 x: rect.x + rect.width / 2, y: rect.y + rect.height / 2}}; }} "
            ));
        }
        if present && same_session && !after_move {
            script.push_str(&format!("if (Array.isArray(point)) await {PRESENTED_JS}; "));
        }
        script.push_str(&format!(
            "const e = r?.nodes.get({local_id}); \
             const announced = !!e && e.getAttribute('aria-expanded') !== 'true' && \
             (!!e.getAttribute('aria-haspopup') || e.getAttribute('aria-expanded') === 'false' || \
             !!e.getAttribute('aria-controls') || !!e.getAttribute('aria-owns')); \
             const fresh = name => typeof name === 'string' && name.trim().toLowerCase() === '_blank'; \
             const link = e?.closest('a[href],area[href]'); \
             const formTarget = e?.form ? e.form.getAttribute('target') : e && r.property(e, 'form', 'target'); \
             const opens = !!e && ((!!link && fresh(link.hasAttribute('target') ? link.getAttribute('target') \
             : e.ownerDocument.querySelector('base[target]')?.getAttribute('target'))) || \
             (formTarget !== undefined && ['submit', 'image'].includes(r.property(e, 'type')) && \
             fresh(e.getAttribute('formtarget') ?? formTarget))); \
             const viewport = [innerWidth, innerHeight]; \
             return [fingerprint, guard, point, announced, opens, location.href, viewport, !!e?.isConnected, watched]; }})()"
        ));
        let state = async { self.measure(session_id, &script).await };
        if same_session || after_move {
            return state.await;
        }
        let ((fingerprint, address), (framed, live_guard, point, announced, opens, _, connected, watched)) =
            tokio::try_join!(self.fingerprint_and_address(), state)?;
        self.state.lock().unwrap().frame_before = Some((session_id.clone(), framed));
        Ok((fingerprint, live_guard, point, announced, opens, address, connected, watched))
    }

    /// The active page's fingerprint and `location.href`, in one evaluation, with the viewport beside them.
    async fn fingerprint_and_address(&self) -> Result<(String, String), BrowserError> {
        let script = format!("[{}, location.href, [innerWidth, innerHeight]]", self.fingerprint_js);
        let session_id = self.session.active_session_id()?;
        let value = self.evaluate(&session_id, &script).await?;
        let shape = "tuple[str, str]";
        let Some(items) = value.as_array().filter(|items| items.len() >= 2) else { return Err(bad(shape)) };
        self.keep_viewport(&session_id, items.get(2));
        let (fingerprint, address) = (&items[0], &items[1]);
        Ok((value_str(fingerprint), address.as_str().ok_or_else(|| bad(shape))?.to_owned()))
    }

    /// Run a pre-action measurement, keeping the viewport it read beside its answer.
    async fn measure(&self, session_id: &str, script: &str) -> Result<TargetState, BrowserError> {
        let raw = self.evaluate(session_id, script).await?;
        self.keep_viewport(session_id, raw.as_array().and_then(|items| items.get(6)));
        parse_target_state(&raw)
    }

    /// Keep the viewport a measurement already returned, so the wheel and the pointer marks need not ask again.
    ///
    /// A value the page did not send, or one that is not two positive numbers, keeps nothing: the readers then ask.
    fn keep_viewport(&self, session_id: &str, raw: Option<&Value>) {
        let Some([width, height]) = raw.and_then(Value::as_array).map(Vec::as_slice) else { return };
        let (Some(width), Some(height)) = (width.as_f64(), height.as_f64()) else { return };
        if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        state.viewport = Some((session_id.to_owned(), Instant::now(), (width, height)));
    }

    /// The viewport of `session_id`, from the measurement just made when it is still true of this frame.
    ///
    /// Only a frame's own measurement answers for it, and only while it is fresh: a resize between actions is the one
    /// thing a kept value would get wrong, and the wheel lands by it.
    async fn viewport(&self, session_id: &str) -> Result<(f64, f64), BrowserError> {
        let kept = self.state.lock().unwrap().viewport.clone();
        if let Some((kept_session, at, size)) = kept
            && kept_session == session_id
            && at.elapsed() < secs(VIEWPORT_FRESH_SECONDS)
        {
            return Ok(size);
        }
        let raw = self.evaluate(session_id, "[innerWidth, innerHeight]").await?;
        let shape = "tuple[float, float]";
        let Some([width, height]) = raw.as_array().map(Vec::as_slice) else { return Err(bad(shape)) };
        let (Some(width), Some(height)) = (width.as_f64(), height.as_f64()) else { return Err(bad(shape)) };
        Ok((width, height))
    }
}

/// Whether a node shows its own text as what is edited. A native field inside an editing host, or in a document in design
/// mode, is content editable as its host is, but shows its value, and its `innerText` is always empty.
const EDITS_TEXT_JS: &str = "(n => n.isContentEditable && !['INPUT', 'TEXTAREA'].includes(n.tagName))";

/// What a field holds, as strings, with what it shows last: an input's value, and for an editing host its text. A custom
/// element's class can define `value` as HTML, as what it held when it was last left, as a number or as a method, so
/// beside an editing host's text a `value` is only a second way of matching, and one that is no string is none.
static FIELD_TEXTS_JS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "n => {{ const texts = [window.__fastbrowse.property(n, 'value')]; \
         if ({EDITS_TEXT_JS}(n) || typeof texts[0] !== 'string') texts.push(n.innerText); \
         return texts.filter(t => typeof t === 'string'); }}"
    )
});

/// Records, before the field's own handlers run, which field the insert reached as the browser made it: the target of
/// the first trusted `input` event that holds exactly the typed text, before any handler of the page can format, cut or
/// replace it, with the field's value at arm time to tell a page that kept the edit from one that reverted it. A
/// document without a window (a detached frame) records no receipt. Every arm starts from a fresh receipt, so one
/// fill's receipt never counts for the next. The listener
/// holds the text, so it is dropped (see [`UNWATCH_INSERT_JS`]) on every exit of a fill and the page keeps neither the
/// text nor the receipt once the fill is judged.
static WATCH_INSERT_JS: LazyLock<String> = LazyLock::new(|| {
    "(e, text) => { const reg = window.__fastbrowse; if (!reg) return; \
     reg.insertWatch?.off(); reg.insertWatch = null; if (!e) return; \
     const view = e.ownerDocument.defaultView; if (!view) return; \
     const seen = {target: null, before: (FIELD_TEXTS_JS)(e).pop()}; \
     const on = ev => { if (!ev.isTrusted || seen.target) return; const n = ev.composedPath()[0]; \
     if (n && (FIELD_TEXTS_JS)(n).includes(text)) seen.target = n; }; \
     view.addEventListener('input', on, true); \
     reg.insertWatch = {seen, off: () => view.removeEventListener('input', on, true)}; }"
        .replace("FIELD_TEXTS_JS", &FIELD_TEXTS_JS)
});

/// Stops watching for the insert and forgets what it saw, returning the receipt it held (or `undefined`): the field
/// the insert reached and the value the armed field held before it.
const UNWATCH_INSERT_JS: &str = "() => { const reg = window.__fastbrowse; const watch = reg?.insertWatch; \
     if (reg) reg.insertWatch = null; watch?.off(); return watch?.seen; }";

/// Whether a field's value `v` holds every character of `text` on fewer lines than it has. Blank lines are not counted,
/// since an editor's margins read as them.
const UNBROKEN_JS: &str = "(v, text) => { v = String(v); const run = t => t.replace(/\\s+/g, ''); \
     const lines = t => t.split('\\n').filter(l => l.trim()).length; \
     return run(text) !== '' && run(v) === run(text) && lines(v) < lines(text); }";

/// Resolves once `changed` holds of the editor `e`, looked at as the page redraws, or after `ms`, with whether it does.
const REDRAWN_JS: &str = "(e, changed, ms) => new Promise(done => { const r = window.__fastbrowse; \
     const stop = () => { observer.disconnect(); r.nativeClearTimeout(timer); done(changed()); }; \
     const observer = new MutationObserver(() => { if (!e.isConnected || changed()) stop(); }); \
     observer.observe(e.getRootNode(), {childList: true, subtree: true, characterData: true}); \
     const timer = r.nativeSetTimeout(stop, ms); if (changed()) stop(); })";

/// What a fill left on the page.
struct FillLeft {
    /// The field holds the text, by [`landed_js`].
    landed: bool,
    suggests: bool,
    /// The field took every character of the text but not its lines, by [`UNBROKEN_JS`].
    unbroken: bool,
    /// The field is an editing host, which can be given its lines by a paste.
    editor: bool,
    /// The receiver masks what it holds, as a password field does, so its value is not reported.
    hidden: bool,
    /// The value of the editable that had focus as the text went in, or of its replacement.
    value: Option<String>,
    /// The number of the editable that took its place, when the page redrew it.
    replaced_by: Option<i64>,
}

/// The script that starts watching for the insert of `text` into the field `local_id`, and says whether the document
/// has that field.
fn watch_insert_js(local_id: i64, text: &str) -> String {
    format!(
        "(e => {{ ({watch})(e, {}); return !!e; }})(window.__fastbrowse?.nodes.get({local_id}))",
        py_json(&json!(text)),
        watch = *WATCH_INSERT_JS,
    )
}

/// `_landed_js`. The text can land in another field than ours: a framework may swap ours for a hydrated copy while the
/// text is inserted, or focusing ours opens an editor over it that takes focus, a moment too late for the hand-off to
/// see. That field is accepted only when it is focused in the same document and covers the point ours occupied: a field
/// elsewhere holding the same text is not evidence that ours took it.
///
/// A field holds the text when it holds it exactly, or when it is the field the insert reached as typed (the target of
/// the browser's own `input` event that saw exactly the text, see [`WATCH_INSERT_JS`]) and the page kept the edit: the
/// field now holds a value other than the one it held before the insert. An input mask (a card number's groups, an
/// expiry's `12 / 34`) rewrites the value after the insert, so comparing the string alone reported a failed fill for a
/// field that took the number (#1604). A controlled input whose handler rejects the edit and restores the previous
/// value saw the receipt too, but holds what it held before, so it did not take the fill; a clear is judged by the
/// exact comparison alone, so a field that restores its old value after being emptied fails. A field that kept stale
/// content, appended to it or ignored the insert saw no such event, and text that landed in another field than the one
/// checked is no evidence for this one, so a value that happens to contain the typed characters is not taken for the
/// fill. A handler that joins the lines of what was typed kept the characters but not the text, so a value holding them
/// all on fewer lines is not taken either (#1855). The receipt is read once.
///
/// An editing host is compared line by line without its blank lines. `innerText` writes one line break between `<div>`
/// lines and two between `<p>` lines, so it cannot tell a paragraph's margin from a blank line that was typed. Text of
/// blank lines alone leaves nothing to compare, so only an exact match holds it.
fn landed_js(local_id: i64, text: &str) -> String {
    format!(
        "((e, text) => {{ const reached = ({UNWATCH_INSERT_JS})(); \
         const holds = n => {{ if (!n) return false; \
         const held = ({texts})(n), shown = held.at(-1) ?? ''; \
         const lines = t => t.split(/\\r?\\n/).filter(l => l.trim()).join('\\n'); \
         return held.includes(text) || ({EDITS_TEXT_JS}(n) && lines(text) !== '' && lines(shown) === lines(text)) || \
         (text !== '' && reached?.target === n && shown !== '' && shown !== reached.before && \
         !({UNBROKEN_JS})(shown, text)); }}; \
         if (e?.isConnected && holds(e)) return true; \
         const was = window.__fastbrowse?.filled; if (!was) return false; \
         const now = was.doc.activeElement; if (!now || now === e) return false; \
         const r = now.getBoundingClientRect(); \
         const inPlace = was.x >= r.left && was.x <= r.right && was.y >= r.top && was.y <= r.bottom; \
         return inPlace && holds(now); }})(window.__fastbrowse?.nodes.get({local_id}), {})",
        py_json(&json!(text)),
        texts = *FIELD_TEXTS_JS,
    )
}

/// `_focus_script`. Hydration can replace the field during insertion, so its position is kept to verify that the
/// replacement occupies the same place, rather than accepting a different field with the same text.
fn focus_script(prepare_fill: bool, secret: bool) -> String {
    let mask = if secret {
        "e.dataset.fastbrowseSecret = '1'; e.style.setProperty('-webkit-text-security', 'disc', 'important'); "
    } else {
        ""
    };
    let prepare = if prepare_fill {
        format!(
            "const r = e.getBoundingClientRect(); window.__fastbrowse.filled = \
             {{doc: e.ownerDocument, x: r.x + r.width / 2, y: r.y + r.height / 2}}; {}",
            if secret { "" } else { SELECT_TEXT_JS }
        )
    } else {
        String::new()
    };
    // activeElement is set by focus() before it returns, but hasFocus() is answered by the browser's focus controller,
    // which does not run inside the task that called focus(). For a field inside an iframe it therefore reads false for
    // a tick or two, so judging it here in the same task rejects a field that is in fact focused. Poll instead of
    // guessing. Every condition is rechecked on the tick that succeeds: waiting for the focus signal means focus can
    // move meanwhile, and reporting success on a stale activeElement would authorize keystrokes to whatever holds focus.
    // A field that holds focus in a document the browser never focused within the wait answers null, as a document
    // without focus does up front: the window, not the field, is what lacks focus, and activating it is the remedy.
    format!(
        "((id, activated) => {{ const target = window.__fastbrowse?.nodes.get(id); if (!target?.isConnected) return false; \
         const root = target.getRootNode(), owner = root.activeElement; \
         const virtual = {virtual_focus} && owner && root.getElementById?.(owner.getAttribute('aria-activedescendant')) === target; \
         const e = virtual ? owner : target; \
         const valid = () => target.isConnected && e.isConnected && e.getRootNode().activeElement === e && \
         (!virtual || root.getElementById?.(e.getAttribute('aria-activedescendant')) === target); \
         if (!activated && !e.ownerDocument.hasFocus()) return null; \
         {mask}e.ownerDocument.defaultView.focus(); e.focus({{preventScroll: true}}); \
         if (!valid()) return false; \
         return new Promise(resolve => {{ \
         const view = e.ownerDocument.defaultView; \
         const stop = done => {{ view.removeEventListener('focus', check); clearTimeout(timer); resolve(done); }}; \
         const check = () => {{ if (!valid()) \
         {{ stop(false); return; }} \
         if (e.ownerDocument.hasFocus()) {{ {prepare}stop(true); }} }}; \
         view.addEventListener('focus', check); \
         const timer = setTimeout(() => stop(null), {deadline}); check(); }}); }})",
        virtual_focus = !prepare_fill,
        deadline = py_float(FOCUS_SETTLE_SECONDS * 1000.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_feedback_distinguishes_an_unmoved_scroller_from_a_boundary() {
        assert_eq!(scroll_detail("page", "vertical", 50.0, 50.0, 100.0), "page vertical scroll: 50 -> 50 px");
        assert_eq!(
            scroll_detail("area", "horizontal", 50.0, 100.0, 100.0),
            "area horizontal scroll: 50 -> 100 px (at end)"
        );
        assert_eq!(scroll_detail("page", "vertical", 10.0, 0.0, 100.0), "page vertical scroll: 10 -> 0 px (at start)");
        assert_eq!(
            scroll_detail("area", "horizontal", -50.0, -99.75, 100.0),
            "area horizontal scroll: -50 -> -99.75 px (at end)"
        );
        assert_eq!(scroll_detail("page", "vertical", 50.0, 99.0, 100.0), "page vertical scroll: 50 -> 99 px");
        assert_eq!(
            scroll_detail("page", "vertical", 0.0, 0.0, 0.0),
            "page vertical scroll: 0 -> 0 px (no scroll range)"
        );
    }

    #[test]
    fn a_chord_may_press_the_plus_key() {
        let chord = |value| Key::chord(value).unwrap();
        assert_eq!(chord("+"), Key::Chord { modifiers: 0, key: "+".into() });
        assert_eq!(chord("Ctrl++"), Key::Chord { modifiers: 2, key: "+".into() });
        assert_eq!(chord("ctrl + shift + end"), Key::Chord { modifiers: 10, key: "End".into() });
        assert!(Key::chord("Ctrl+Ctrl+a").is_err());
        assert!(Key::chord("Ctrl+").is_err());
        assert!(Key::chord("a+b").is_err());
    }

    #[test]
    fn disconnected_control_loses_its_measured_point() {
        let state = json!(["", "button", [10, 20], false, false, "", [800, 600], false, true]);
        assert_eq!(parse_target_state(&state).unwrap().2, Point::Gone);
    }

    #[test]
    fn points_parse_as_the_type_adapters_do() {
        assert_eq!(parse_point(&json!([1, 2.5]), false).unwrap(), Point::At(1.0, 2.5));
        assert_eq!(parse_point(&json!("covered"), false).unwrap(), Point::Covered);
        assert!(parse_point(&json!("unsettled"), false).is_err());
        assert_eq!(parse_point(&json!("unsettled"), true).unwrap(), Point::Unsettled);
        assert_eq!(parse_point(&Value::Null, false).unwrap(), Point::Gone);
    }
}
