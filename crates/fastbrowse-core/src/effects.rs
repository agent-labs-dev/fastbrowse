//! What an action visibly did, told back to the policy so that a no-op cannot pass for progress.

use std::collections::{HashSet, VecDeque};

use indexmap::IndexMap;
use serde_json::json;

use crate::models::Operation;
use crate::page::{Control, Observation};
use crate::py::{json::dumps, sha256_hex, text};

/// Clicking one of these is choosing a value, so it should leave some value, selection or address changed.
pub const SETTING_ROLES: [&str; 6] = ["option", "checkbox", "radio", "switch", "menuitemradio", "menuitemcheckbox"];

/// What a control holds after a step changed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    /// Its value; none when the page reports it emptied.
    Value(Option<String>),
    Checked(bool),
    Selected(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effect {
    pub summary: String,
    /// The address, or a surviving control's label, value, checked or selected state, changed.
    pub set_something: bool,
    /// Each surviving control whose value, checked or selected state changed, by its id on the page after the step,
    /// with what it holds now: what the step left in the page's fields, as the page reports them.
    pub set: Vec<(String, Setting)>,
    /// The page stayed and its content or controls changed beyond focus, losing no control.
    pub added: bool,
    /// Something a person would see differs: a control, the address or the text in the viewport.
    pub changed: bool,
    /// The ids of the controls the step showed on the page it stayed on. A step that loaded another document or
    /// address showed none: every control there is new, and the step's link to them is the address it went to.
    pub shown: Vec<String>,
    /// The text the step added to the page, piece by piece, as `summary` quotes it.
    pub put: Vec<String>,
}

/// Whether a field can be left: an editable control the browser reports holds keyboard focus. Focus a browser never
/// reported is not guessed, and a control's own operation list is not trusted to say it.
pub fn leavable(control: &Control) -> bool {
    control.focused == Some(true) && control.operations.contains(&Operation::Fill)
}

/// Identify a page state by what can be done on it, ignoring text that changes on its own (clocks, ads).
///
/// A field that can be left is marked, since leaving it is an operation the state offers; every other control keys as
/// it did before focus was observed, so a page whose focus was never reported keeps its state.
pub fn state_key(observation: &Observation) -> String {
    let mut controls: Vec<String> = observation
        .controls
        .iter()
        .map(|c| {
            let mut key = json!([c.role, c.label, c.context, c.value, c.checked, c.selected, c.expanded]);
            if leavable(c) {
                key.as_array_mut().expect("an array").push(true.into());
            }
            // Reordering a list changes where its items sit though no control changes, so a place is part of the state.
            if let Some(place) = c.item_position {
                key.as_array_mut().expect("an array").push(json!({"place": place}));
            }
            // A page whose Save became usable offers something it did not; one that never disables keys as before.
            if c.disabled == Some(true) {
                key.as_array_mut().expect("an array").push("disabled".into());
            }
            dumps(&key)
        })
        .collect();
    controls.sort();
    let mut key = json!([observation.url, controls]);
    // A selection is what the next key or toolbar press acts on, so selecting text reaches a state a run has not been
    // in, and selecting the same text again does not. A page with none keys as before.
    // The same words at another place are another target for the next key, so the place keys the state too.
    if let Some(selection) = &observation.selection {
        key.as_array_mut()
            .expect("an array")
            .push(json!({"selection": selection, "place": observation.selection_place}));
    }
    sha256_hex(dumps(&key).as_bytes())
}

/// A control attribute as `str()` shows it.
#[derive(Debug, Clone, PartialEq)]
enum Shown {
    Missing,
    Text(String),
    Flag(bool),
}

impl Shown {
    fn of_text(value: &Option<String>) -> Shown {
        value.clone().map_or(Shown::Missing, Shown::Text)
    }
    fn of_flag(value: Option<bool>) -> Shown {
        value.map_or(Shown::Missing, Shown::Flag)
    }
    fn str(&self) -> String {
        match self {
            Shown::Missing => "None".into(),
            Shown::Text(text) => text.clone(),
            Shown::Flag(true) => "True".into(),
            Shown::Flag(false) => "False".into(),
        }
    }
}

fn short(value: &Shown) -> String {
    let squashed = if *value == Shown::Missing { String::new() } else { text::squash(&value.str()) };
    if squashed.is_empty() { "empty".to_string() } else { squashed }
}

fn counted(controls: usize) -> String {
    format!("{controls} control{}", if controls == 1 { "" } else { "s" })
}

fn dialog(name: &str) -> String {
    if name.is_empty() { "a dialog".to_string() } else { format!("the dialog {name:?}") }
}

fn listed(controls: &[&Control]) -> String {
    let count = counted(controls.len());
    // Named with the context the page gives it, as the driver's control lines name it: two "Hide N Replies" counters
    // read alike in the account of what a step did until each said which comment it belongs to (#1467).
    let names: Vec<String> = controls
        .iter()
        .map(|c| {
            let name = match c.context.as_deref().filter(|context| !context.is_empty()) {
                Some(context) => format!("{} ({context})", c.label),
                None => c.label.clone(),
            };
            short(&Shown::Text(name))
        })
        .collect();
    format!("{count}: {}", names.join(", "))
}

fn plain(text: &str) -> String {
    text::casefold(&text::squash(text))
}

/// Whether a field now shows `choice`, whole or as its first comma-separated part ("London" for "London, United
/// Kingdom"). A fragment of the choice is only what was typed on the way to it.
fn shows(control: &Control, choice: &str) -> bool {
    let mut shown = Vec::new();
    if let Some(value) = control.value.as_deref().filter(|v| !v.is_empty()) {
        shown.push(plain(value));
    }
    if control.role == "combobox" {
        shown.push(plain(&control.label));
    }
    let first = choice.split(',').next().unwrap_or(choice).trim();
    shown.iter().filter(|t| !t.is_empty()).any(|t| t.contains(choice) || t == first)
}

/// The text the page shows after a step and did not before, each piece once per time it was added, in the order the
/// page lists them.
///
/// The viewport's text and the text outside it are read together, so scrolling a piece into view adds nothing.
pub fn added_text(before: &Observation, after: &Observation) -> Vec<String> {
    shown_text(before, after).into_iter().filter(|piece| piece.added).map(|piece| piece.text).collect()
}

/// One text piece of a page after a step, and whether the step added it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownPiece {
    pub text: String,
    pub added: bool,
    /// Listed after the viewport's text: an observation puts the text outside the viewport last, whatever its place
    /// in the document.
    pub offscreen: bool,
}

/// `after`'s text pieces, in the order the page lists them, each marked added or kept.
///
/// Which occurrence of a repeated piece is the added one follows the pieces around it: a save that turned "Not saved"
/// into "Changes saved successfully" above a help line already reading "Changes saved successfully" added the status,
/// yet counting occurrences alone named the help line, and the reply quoted from it was not the site's. A piece that
/// only moved is matched by count, so it is never added.
pub fn shown_text(before: &Observation, after: &Observation) -> Vec<ShownPiece> {
    fn pieces(observation: &Observation) -> Vec<&str> {
        [&observation.viewport_text, &observation.offscreen_text]
            .into_iter()
            .flat_map(|text| text.lines())
            .map(text::strip)
            .filter(|piece| !piece.is_empty())
            .collect()
    }
    let (old, new) = (pieces(before), pieces(after));
    let viewport = after.viewport_text.lines().map(text::strip).filter(|piece| !piece.is_empty()).count();
    let mut surplus: IndexMap<&str, usize> = IndexMap::new();
    for piece in &new {
        *surplus.entry(piece).or_default() += 1;
    }
    for piece in &old {
        if let Some(left) = surplus.get_mut(piece) {
            *left = left.saturating_sub(1);
        }
    }
    let mut kept = vec![false; new.len()];
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, &old, &new) {
        if let similar::DiffOp::Equal { new_index, len, .. } = op {
            kept[new_index..new_index + len].fill(true);
        }
    }
    // The diff leaves at least each piece's surplus unmatched; of those, the last listed are the added ones.
    let mut added = vec![false; new.len()];
    for at in (0..new.len()).rev() {
        if let Some(left) = surplus.get_mut(new[at])
            && !kept[at]
            && *left > 0
        {
            *left -= 1;
            added[at] = true;
        }
    }
    new.into_iter()
        .zip(added)
        .enumerate()
        .map(|(at, (text, added))| ShownPiece { text: text.to_string(), added, offscreen: at >= viewport })
        .collect()
}

/// What changed from `before` to `after`. With `chosen`, the option clicked in between, a field showing it counts as
/// a value set: an autocomplete choice can leave the text that was typed exactly as it was. `waited` is a step that only
/// let time pass, a Wait.
pub fn effect(before: &Observation, after: &Observation, chosen: Option<&Control>, waited: bool) -> Effect {
    told(before, after, chosen, waited, false)
}

/// [`effect`] for a step that committed something, which also names the text the
/// page added in reply.
///
/// A commit cannot be tried again to see what it does, so its record is the only thing that says the step is what
/// put that text there: a comment form that posted showed the new comment, the effect said only that the box
/// emptied, and the run posted the same comment twice more. Told only how many pieces of text were added, Jev still
/// filled the box again; told the text, it did not. Other steps leave their text to the page: a step that loads more
/// of a list or downloads a file adds text every later request would carry.
pub fn effect_of_commit(before: &Observation, after: &Observation, chosen: Option<&Control>, waited: bool) -> Effect {
    told(before, after, chosen, waited, true)
}

/// The controls of `after` that replace one of `before` the page rebuilt, each as the id it had and the control now.
///
/// A page that rebuilds its nodes gives every control a new id, so ids alone report a re-rendered thread as both lost
/// and shown again, and Jev was told a reply the page still showed had been removed. The capture's `retarget_key`
/// hashes what a control is without its node id or mutable state, so a control whose id is gone still survived when a
/// new control keeps its key. Twins pair off one for one in document order, so a real removal among them still counts.
/// A new document starts its ids again and has no control of the last one.
pub fn rebuilt<'a, 'b>(before: &'a Observation, after: &'b Observation) -> Vec<(&'a str, &'b Control)> {
    if before.document_key != after.document_key {
        return Vec::new();
    }
    let ids = |page: &Observation| page.controls.iter().map(|c| c.id.clone()).collect::<HashSet<_>>();
    let (was, now) = (ids(before), ids(after));
    let mut lost: IndexMap<&str, VecDeque<&str>> = IndexMap::new();
    for c in before.controls.iter().filter(|c| !now.contains(&c.id)) {
        if let Some(key) = c.retarget_key.as_deref().filter(|key| !key.is_empty()) {
            lost.entry(key).or_default().push_back(&c.id);
        }
    }
    after
        .controls
        .iter()
        .filter(|c| !was.contains(&c.id))
        .filter_map(|c| Some((c.retarget_key.as_deref().and_then(|key| lost.get_mut(key))?.pop_front()?, c)))
        .collect()
}

fn told(before: &Observation, after: &Observation, chosen: Option<&Control>, waited: bool, text_too: bool) -> Effect {
    let replaced = before.document_key != after.document_key;
    // Each document starts its control ids again. Matching those ids after navigation invents edits to controls
    // that belonged to the page left behind, even when a reload kept the same address and field labels.
    let old: IndexMap<&str, &Control> =
        before.controls.iter().filter(|_| !replaced).map(|c| (c.id.as_str(), c)).collect();
    let new: IndexMap<&str, &Control> = after.controls.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut parts = Vec::new();
    let navigated = before.url != after.url;
    if navigated {
        parts.push(format!("went to {}", short(&Shown::Text(after.url.clone()))));
    }
    // The status belongs to the document the page holds, so a step that loaded none, such as a fill on the page an
    // error left behind, did not meet it.
    if let Some(status) = after.response_status.filter(|status| *status >= 400 && (navigated || replaced)) {
        parts.push(format!("HTTP {status}: destination did not load successfully"));
    }
    let mut changes = Vec::new();
    let mut content_changed = before.viewport_text != after.viewport_text;
    let mut setting = false;
    let mut set = Vec::new();
    // A picker can open as an overlay with its own copy of the field, so the field the choice fills is a different
    // element before and after. A control unmatched by id is compared with the one earlier control sharing its role
    // and label, if exactly one did.
    let mut by_name: IndexMap<(&str, &str), Vec<&Control>> = IndexMap::new();
    for control in old.values() {
        by_name.entry((control.role.as_str(), text::strip(&control.label))).or_default().push(control);
    }
    // A rebuilt control has a new id, and twins that share a name (two "Name" fields) are paired by what the control
    // is, its `retarget_key`, in document order, so a value set during the redraw is still reported.
    let mut by_retarget: IndexMap<&str, VecDeque<&Control>> = IndexMap::new();
    for control in old.values().filter(|c| !new.contains_key(c.id.as_str())) {
        if let Some(key) = control.retarget_key.as_deref() {
            by_retarget.entry(key).or_default().push_back(control);
        }
    }
    for (key, now) in &new {
        let paired = old.get(key).copied().or_else(|| {
            now.retarget_key.as_deref().and_then(|k| by_retarget.get_mut(k)).and_then(VecDeque::pop_front).or_else(
                || match by_name.get(&(now.role.as_str(), text::strip(&now.label))).map(Vec::as_slice) {
                    Some([namesake]) if !new.contains_key(namesake.id.as_str()) => Some(*namesake),
                    _ => None,
                },
            )
        });
        let Some(was) = paired else { continue };
        let attributes = [
            ("label", Shown::Text(was.label.clone()), Shown::Text(now.label.clone())),
            ("value", Shown::of_text(&was.value), Shown::of_text(&now.value)),
            ("checked", Shown::of_flag(was.checked), Shown::of_flag(now.checked)),
            ("selected", Shown::of_flag(was.selected), Shown::of_flag(now.selected)),
            ("expanded", Shown::of_flag(was.expanded), Shown::of_flag(now.expanded)),
            // How the page took an edit: a field that reads back right while Save stays disabled was not taken.
            ("disabled", Shown::Flag(was.disabled == Some(true)), Shown::Flag(now.disabled == Some(true))),
        ];
        for (name, a, b) in attributes {
            let differs = if name == "label" { plain(&was.label) != plain(&now.label) } else { a != b };
            if differs {
                content_changed = true;
                changes.push(format!(
                    "{} {name}: {} -> {}",
                    short(&Shown::Text(was.label.clone())),
                    short(&a),
                    short(&b)
                ));
                // A menu opening or closing, or a control enabling, is not a value set.
                setting = setting || !matches!(name, "expanded" | "disabled");
            }
        }
        // A flag the page stopped reporting holds nothing it can be said to hold.
        let held = [
            (was.value != now.value).then(|| Setting::Value(now.value.clone())),
            now.checked.filter(|_| was.checked != now.checked).map(Setting::Checked),
            now.selected.filter(|_| was.selected != now.selected).map(Setting::Selected),
        ];
        set.extend(held.into_iter().flatten().map(|held| (now.id.clone(), held)));
        // Focus is told where both readings know it and the control is a field leaving is offered for. Entering or
        // leaving a field is what happened, so it is told and counts as a change, but it sets no value. A reading that
        // never reported focus invents no transition.
        if let (Some(a), Some(b)) = (was.focused, now.focused)
            && a != b
            && now.operations.contains(&Operation::Fill)
        {
            let name = short(&Shown::Text(was.label.clone()));
            changes.push(format!("{name} focused: {} -> {}", Shown::Flag(a).str(), Shown::Flag(b).str()));
        }
    }
    // A player's clock and paused state live outside its controls, and the policy sees only the current reading, so
    // a step can confirm playback started, stopped or was moved only from what each earlier step is told it changed.
    // A playing clock moves by itself, like a page's own clock, so its movement is told only for a step that started or
    // stopped the player, or for a Wait, which is the step that lets time pass. Players pair up by position within one
    // document; a new document's players are new.
    if !replaced && before.media.len() == after.media.len() {
        for (was, now) in before.media.iter().zip(&after.media) {
            let name = match now.label.as_ref().or(now.heading.as_ref()) {
                Some(named) => format!("{} {named}", now.kind),
                None => now.kind.clone(),
            };
            for (attribute, a, b) in
                [("paused", was.paused, now.paused), ("ended", was.ended, now.ended), ("muted", was.muted, now.muted)]
            {
                if a != b {
                    changes.push(format!("{name} {attribute}: {} -> {}", Shown::Flag(a).str(), Shown::Flag(b).str()));
                }
            }
            if was.elapsed_seconds != now.elapsed_seconds && (waited || was.paused || now.paused) {
                changes.push(format!("{name} elapsed: {} s -> {} s", was.elapsed_seconds, now.elapsed_seconds));
            }
        }
    }
    if !changes.is_empty() {
        parts.push(format!("changed {}", changes.join("; ")));
    }
    // A new document starts its control ids again, so it has no control a step showed or lost: every control there is
    // new, and the next step is shown them all. Listing both pages here put two whole pages, 920 controls on a
    // Wikipedia article, into every later request of the run.
    if replaced && !navigated {
        parts.push("loaded a new document at this address".to_string());
    }
    let pairs = rebuilt(before, after);
    let rebuilt: Vec<&str> = pairs.iter().map(|(was, _)| *was).collect();
    let shown: Vec<&Control> = if replaced {
        Vec::new()
    } else {
        new.values()
            .filter(|c| !old.contains_key(c.id.as_str()) && !pairs.iter().any(|(_, now)| now.id == c.id))
            .copied()
            .collect()
    };
    let hidden: Vec<&Control> = if replaced {
        Vec::new()
    } else {
        before
            .controls
            .iter()
            .filter(|c| !new.contains_key(c.id.as_str()) && !rebuilt.contains(&c.id.as_str()))
            .collect()
    };
    let stayed_whole = !navigated && !replaced && hidden.is_empty();
    // A modal hides the page under it and gives it back on closing, so what went behind one or came back from behind
    // it is counted, not named: the page's controls are the current elements once it closes, and cannot be used while
    // it is open. Named, Google Flights' Stops filter put 145 controls into every later request, and 125 more on closing.
    // One modal giving way to another is neither: the page stays behind it, and the controls are named as they change.
    let opened = after.modal.as_ref().filter(|_| !replaced && before.modal.is_none());
    let closed = before.modal.as_ref().filter(|_| !replaced && after.modal.is_none());
    if let Some(name) = closed.filter(|_| !shown.is_empty()) {
        parts.push(format!("closed {}; {} came back from behind it", dialog(name), counted(shown.len())));
    } else if !shown.is_empty() {
        parts.push(format!("showed {}", listed(&shown)));
    }
    if let Some(name) = opened.filter(|_| !hidden.is_empty()) {
        parts.push(format!("opened {} over the page; {} went behind it", dialog(name), counted(hidden.len())));
    } else if !hidden.is_empty() {
        parts.push(format!("removed {}", listed(&hidden)));
    }
    // A selection made with Ctrl+A or a drag changes no control or text, yet it is what the next key or toolbar press
    // acts on: read as "nothing visible changed", an editor's select-all counted toward the stall rule (#1574).
    if !navigated
        && !replaced
        && (before.selection != after.selection || before.selection_place != after.selection_place)
    {
        parts.push(match &after.selection {
            Some(selected) => format!("selected the text {selected:?}"),
            None => "cleared the text selection".to_string(),
        });
    }
    if let Some(chosen) = chosen.filter(|_| !replaced) {
        let choice = plain(&chosen.label);
        setting =
            setting || after.controls.iter().any(|c| !SETTING_ROLES.contains(&c.role.as_str()) && shows(c, &choice));
    }
    // A form that refuses a submit can say why in its text alone, as Sauce Demo's checkout shows "Error: First Name is
    // required" and changes no control.
    let changed = !parts.is_empty() || before.viewport_text != after.viewport_text;
    // Named after `changed` is settled, so text that moved outside the viewport still counts as no visible change.
    // Another document or address is all new, and the page text shows it.
    let mut put = Vec::new();
    if text_too && !navigated && !replaced {
        put = added_text(before, after);
        if !put.is_empty() {
            let quoted: Vec<String> = put.iter().map(|piece| format!("{piece:?}")).collect();
            parts.push(format!("added the text: {}", quoted.join(", ")));
        }
    }
    let summary = if !parts.is_empty() {
        parts.join("; ")
    } else if changed {
        "only the page text changed".to_string()
    } else {
        "nothing visible changed".to_string()
    };
    Effect {
        summary,
        set_something: navigated || setting,
        set,
        added: stayed_whole && (content_changed || !shown.is_empty()),
        changed,
        shown: if navigated || replaced { Vec::new() } else { shown.iter().map(|c| c.id.clone()).collect() },
        put,
    }
}

/// What a step did to the pixels of the drawn control it acted on (`Control::drawn`), whose state lives in its drawing
/// rather than in any control or text: a canvas switch that turned on changed neither, so its click was told "nothing
/// visible changed", and the driver reloaded the page, losing the switch's state, and pressed it again (#1811).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drawing {
    /// The picture of its box after the step differs from the one before.
    Changed,
    /// The two pictures are the same, byte for byte.
    Unchanged,
    /// No pair of pictures was taken, for the reason given.
    Unknown(String),
}

/// `done` with what the step did to the drawing of `name`, the drawn control it acted on. Controls and text cannot see
/// a repaint, so the summary says only what they measured and adds what the pictures did, or that they were not taken.
pub fn drew(done: &mut Effect, name: &str, drawing: &Drawing) {
    let name = short(&Shown::Text(name.to_string()));
    let told = match drawing {
        Drawing::Changed => format!("the drawing of {name:?} changed"),
        Drawing::Unchanged => format!("the drawing of {name:?} did not change"),
        Drawing::Unknown(why) => format!("whether the drawing of {name:?} changed is unknown: {why}"),
    };
    if done.summary == "nothing visible changed" {
        done.summary = format!("no control or page text changed; {told}");
    } else {
        done.summary = format!("{}; {told}", done.summary);
    }
    // A repaint is something a person sees.
    done.changed = done.changed || *drawing == Drawing::Changed;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Operation;
    use crate::page::Media;
    use crate::py::datetime::DateTime;

    #[test]
    fn test_a_fragment_of_the_choice_does_not_count_as_showing_it() {
        let mut field = Control::new("f", "combobox", "City", [Operation::Fill]);
        field.value = Some("Lon".into());
        assert!(!shows(&field, "london, united kingdom"));
        field.value = Some("London".into());
        assert!(shows(&field, "london, united kingdom"));
        field.value = Some("London, United Kingdom".into());
        assert!(shows(&field, "london"));
    }

    fn observation(controls: Vec<Control>) -> Observation {
        Observation {
            url: "https://example.test/".into(),
            title: "t".into(),
            page_key: "k".into(),
            captured_at: DateTime::now_utc(),
            response_status: None,
            document_key: String::new(),
            controls,
            viewport_text: String::new(),
            viewport_key: String::new(),
            offscreen_text: String::new(),
            visual_content: false,
            media: Vec::new(),
            tabs: vec![],
            dialog: None,
            inaccessible_frames: 0,
            inaccessible_frame_origins: Vec::new(),
            can_go_back: false,
            modal: None,
            selection: None,
            selection_place: None,
            history_entry: None,
        }
    }

    fn control(id: &str, label: &str, role: &str) -> Control {
        Control::new(id, role, label, [Operation::Click])
    }

    fn trigger() -> Control {
        let mut c = control("trip", "Ticket type", "combobox");
        c.value = Some("Round trip".into());
        c.expanded = Some(true);
        c
    }

    fn options() -> Vec<Control> {
        vec![control("one", "One way", "option"), control("round", "Round trip", "option")]
    }

    fn with<F: FnOnce(&mut Control)>(c: &Control, change: F) -> Control {
        let mut c = c.clone();
        change(&mut c);
        c
    }

    /// A save turned "Not saved" into the notice above a help line already reading it: the status is the added piece,
    /// not the help line, and a piece repeated after the page's own copy is the later one.
    #[test]
    fn test_the_added_occurrence_of_a_repeated_piece_is_the_one_that_was_not_there() {
        let page = |text: &str| Observation { viewport_text: text.into(), ..observation(vec![]) };
        let added = |before: &str, after: &str| -> Vec<usize> {
            let shown = shown_text(&page(before), &page(after));
            shown.iter().enumerate().filter(|(_, piece)| piece.added).map(|(at, _)| at).collect()
        };
        assert_eq!(added("Status:\nNot saved\nHelp:\nSaved", "Status:\nSaved\nHelp:\nSaved"), [1]);
        assert_eq!(added("Saved\nEdited", "Saved\nEdited\nSaved"), [2]);
        assert_eq!(added("A\nB", "B\nA"), Vec::<usize>::new());
    }

    #[test]
    fn a_fill_that_enables_save_says_so_and_one_that_leaves_it_disabled_does_not() {
        let field = Control::new("d", "textbox", "Description", [Operation::Fill]);
        let mut save = Control::new("s", "button", "Save", []);
        save.disabled = Some(true);
        let before = observation(vec![field.clone(), save.clone()]);
        let filled = with(&field, |c| c.value = Some("new".into()));
        let enabled = with(&save, |c| {
            c.disabled = None;
            c.operations = [Operation::Click].into();
        });
        let took = effect(&before, &observation(vec![filled.clone(), enabled]), None, false);
        assert!(took.summary.contains("Save disabled: True -> False"), "{}", took.summary);
        let refused = effect(&before, &observation(vec![filled.clone(), save.clone()]), None, false);
        assert!(!refused.summary.contains("Save"), "{}", refused.summary);
        // Enabling offers an action the page did not, so the page is in another state.
        let still = observation(vec![filled.clone(), save]);
        let usable = observation(vec![filled, with(&before.controls[1], |c| c.disabled = None)]);
        assert_ne!(state_key(&still), state_key(&usable));
    }

    #[test]
    fn test_an_error_status_is_reported_only_by_the_step_that_loaded_it() {
        let mut before = observation(vec![control("p", "Postcode", "textbox")]);
        before.document_key = "error".into();
        before.response_status = Some(400);
        let mut after = observation(vec![with(&before.controls[0], |c| c.value = Some("SW1A 1AA".into()))]);
        after.document_key = "error".into();
        after.response_status = Some(400);
        assert!(!effect(&before, &after, None, false).summary.contains("HTTP 400"));
        before.document_key = "form".into();
        assert!(effect(&before, &after, None, false).summary.contains("HTTP 400"));
    }

    #[test]
    fn test_controls_a_step_showed_are_named_only_on_the_page_it_stayed_on() {
        let before = observation(vec![trigger()]);
        let after = observation([vec![trigger()], options()].concat());
        let ids: Vec<String> = options().iter().map(|c| c.id.clone()).collect();
        assert_eq!(effect(&before, &after, None, false).shown, ids);
        let replaced = Observation { document_key: "next".into(), ..after.clone() };
        assert!(effect(&before, &replaced, None, false).shown.is_empty());
        let moved = Observation { url: "https://example.test/next".into(), ..after };
        assert!(effect(&before, &moved, None, false).shown.is_empty());
    }

    /// A signed-in run replied in a nested CurseForge thread and was asked which replies sit under one reply. The
    /// Post step's effect listed "Hide 3 Replies, Hide 4 Replies" with no comment named, so a counter of another
    /// comment read as the one asked about (#1467). An effect names a control with the context it has.
    #[test]
    fn test_a_control_a_step_showed_or_removed_is_named_with_the_comment_it_belongs_to() {
        let counter = |id: &str, label: &str, context: Option<&str>| Control {
            context: context.map(str::to_string),
            ..control(id, label, "button")
        };
        let toggles = vec![
            counter("a", "Hide 3 Replies", Some("cjber / Author / 11 hours ago")),
            counter("b", "Hide 4 Replies", Some("Kal66 / 7 days ago")),
            counter("c", "Close Notification", None),
            counter("d", "Quote", Some("")),
        ];
        let shown = effect(&observation(vec![]), &observation(toggles.clone()), None, false);
        let named = "4 controls: Hide 3 Replies (cjber / Author / 11 hours ago), Hide 4 Replies (Kal66 / 7 days ago), \
                     Close Notification, Quote";
        assert_eq!(shown.summary, format!("showed {named}"));
        let removed = effect(&observation(toggles), &observation(vec![]), None, false);
        assert_eq!(removed.summary, format!("removed {named}"));
    }

    #[test]
    fn test_a_modal_counts_the_page_behind_it_and_names_its_own_controls() {
        let page: Vec<Control> = (0..3).map(|i| control(&format!("p{i}"), &format!("Page {i}"), "link")).collect();
        let dialog = vec![control("close", "Close dialog", "button"), control("nonstop", "Nonstop only", "radio")];
        let open = Observation { modal: Some("Stops".into()), ..observation(dialog.clone()) };
        let opened = effect(&observation(page.clone()), &open, None, false);
        assert_eq!(
            opened.summary,
            "showed 2 controls: Close dialog, Nonstop only; opened the dialog \"Stops\" over the page; 3 controls went behind it"
        );
        let closed = effect(&open, &observation(page), None, false);
        assert_eq!(
            closed.summary,
            "closed the dialog \"Stops\"; 3 controls came back from behind it; removed 2 controls: Close dialog, Nonstop only"
        );
        let unnamed = Observation { modal: Some(String::new()), ..observation(dialog) };
        let shown = effect(&observation(vec![control("p0", "Page 0", "link")]), &unnamed, None, false);
        assert!(shown.summary.ends_with("opened a dialog over the page; 1 control went behind it"));
        // One modal giving way to another opens and closes nothing: the page stayed behind.
        let sort = vec![control("close", "Close dialog", "button"), control("price", "Price", "radio")];
        let renamed = effect(&open, &Observation { modal: Some("Sort".into()), ..observation(sort) }, None, false);
        assert_eq!(renamed.summary, "showed 1 control: Price; removed 1 control: Nonstop only");
    }

    #[test]
    fn test_a_page_that_rebuilds_its_controls_neither_loses_nor_shows_them() {
        let keyed =
            |id: &str, label: &str, key: &str| with(&control(id, label, "link"), |c| c.retarget_key = Some(key.into()));
        let before = observation(vec![
            keyed("a1", "Kal66", "k1"),
            keyed("a2", "Glad it helps", "k2"),
            keyed("a3", "Twin", "k3"),
        ]);
        let rebuilt = observation(vec![
            keyed("b1", "Kal66", "k1"),
            keyed("b2", "Glad it helps", "k2"),
            keyed("b3", "Twin", "k3"),
        ]);
        let done = effect(&before, &rebuilt, None, false);
        assert!(done.shown.is_empty(), "{}", done.summary);
        assert_eq!(done.summary, "nothing visible changed");
        // A control the rebuilt page really lacks is still removed, and a new one still shown.
        let changed =
            observation(vec![keyed("b1", "Kal66", "k1"), keyed("b3", "Twin", "k3"), keyed("b4", "New", "k4")]);
        let done = effect(&before, &changed, None, false);
        assert!(
            done.summary.contains("showed 1 control: New") && done.summary.contains("removed 1 control: Glad it helps"),
            "{}",
            done.summary
        );
        assert!(!done.summary.contains("Kal66"), "{}", done.summary);
        // Twins pair off one for one: two identical controls become one, so one is gone.
        let twins = observation(vec![keyed("t1", "Like", "kk"), keyed("t2", "Like", "kk")]);
        let one = observation(vec![keyed("u1", "Like", "kk")]);
        assert!(effect(&twins, &one, None, false).summary.contains("removed 1 control: Like"));
        // Without a key the id is all there is, as before.
        let bare = observation(vec![control("c1", "Kal66", "link")]);
        let moved = observation(vec![control("c2", "Kal66", "link")]);
        assert!(effect(&bare, &moved, None, false).summary.contains("removed 1 control: Kal66"));
    }

    #[test]
    fn test_duplicate_rebuilt_fields_pair_when_identity_key_is_stable() {
        let field = |id: &str, value: Option<&str>, key: &str| {
            with(&control(id, "Name", "textbox"), |c| {
                c.value = value.map(str::to_string);
                c.retarget_key = Some(key.into());
            })
        };
        let before = observation(vec![field("old-1", None, "same-1"), field("old-2", None, "same-2")]);
        let after = observation(vec![field("new-1", Some("Ada"), "same-1"), field("new-2", None, "same-2")]);

        let done = effect(&before, &after, None, false);

        assert_eq!(done.set, [("new-1".into(), Setting::Value(Some("Ada".into())))]);
        assert!(done.summary.contains("Name value: empty -> Ada"), "{}", done.summary);
        assert!(done.shown.is_empty(), "{}", done.summary);
        assert!(!done.summary.contains("removed"), "{}", done.summary);
    }

    #[test]
    fn test_a_menu_closing_without_a_new_value_set_nothing() {
        let before = observation([vec![trigger()], options()].concat());
        let after = observation(vec![with(&trigger(), |c| c.expanded = Some(false))]);
        let done = effect(&before, &after, None, false);
        assert!(!done.set_something);
        assert!(done.summary.contains("Ticket type expanded: True -> False"));
        assert!(done.summary.contains("removed 2 controls: One way, Round trip"));
    }

    #[test]
    fn test_a_value_transition_is_named_and_counts() {
        let before = observation([vec![trigger()], options()].concat());
        let after = observation(vec![with(&trigger(), |c| {
            c.value = Some("One way".into());
            c.expanded = Some(false);
        })]);
        let done = effect(&before, &after, None, false);
        assert!(done.set_something);
        assert!(done.summary.contains("Ticket type value: Round trip -> One way"));
        assert_eq!(done.set, [(trigger().id, Setting::Value(Some("One way".into())))]);
    }

    #[test]
    fn test_control_ids_do_not_survive_a_new_document_at_the_same_address() {
        let mut before = observation(vec![trigger()]);
        before.document_key = "first".into();
        let mut after = observation(vec![with(&trigger(), |c| c.value = Some("One way".into()))]);
        after.document_key = "second".into();
        let done = effect(&before, &after, None, false);
        assert!(!done.set_something, "a different document did not edit the old field");
        assert!(!done.added);
        assert!(done.changed);
        assert!(!done.summary.contains("changed Ticket type"), "{}", done.summary);
        assert_eq!(done.summary, "loaded a new document at this address");
        assert!(!effect(&before, &after, Some(&options()[0]), false).set_something);
        let mut away = after.clone();
        away.url = "https://example.test/next".into();
        assert_eq!(effect(&before, &away, None, false).summary, "went to https://example.test/next");
    }

    #[test]
    fn test_new_documents_do_not_match_fields_by_name() {
        let mut before = observation(vec![trigger()]);
        before.document_key = "first".into();
        let mut after = observation(vec![with(&trigger(), |c| {
            c.id = "another".into();
            c.value = Some("One way".into());
        })]);
        after.document_key = "second".into();
        let done = effect(&before, &after, None, false);
        assert!(!done.set_something);
        assert!(!done.summary.contains("changed Ticket type"), "{}", done.summary);
    }

    #[test]
    fn test_new_controls_and_a_new_address_are_reported() {
        let before = observation(vec![trigger()]);
        let mut after = observation([vec![trigger()], options()].concat());
        after.url = "https://example.test/b".into();
        let done = effect(&before, &after, None, false);
        assert!(done.set_something);
        assert!(done.summary.starts_with("went to https://example.test/b; showed 2 controls: One way, Round trip"));
        assert_eq!(effect(&before, &before, None, false).summary, "nothing visible changed");
    }

    /// An editor's select-all changes no control or text, yet it is what the next press acts on: read as "nothing
    /// visible changed", it counted toward the stall rule (#1574).
    #[test]
    fn test_a_selection_is_an_effect_and_a_page_state() {
        let page = observation(vec![control("doc", "Document", "textbox")]);
        let selected = Observation { selection: Some("The quick brown fox".into()), ..page.clone() };
        let done = effect(&page, &selected, None, false);
        assert_eq!(done.summary, r#"selected the text "The quick brown fox""#);
        assert!(done.changed);
        assert_eq!(effect(&selected, &page, None, false).summary, "cleared the text selection");
        assert_eq!(effect(&selected, &selected, None, false).summary, "nothing visible changed");
        assert_ne!(state_key(&page), state_key(&selected));
        assert_eq!(state_key(&selected), state_key(&selected.clone()));
        // The same words at another place are another target for the next key.
        let placed = |place: &str| Observation { selection_place: Some(place.into()), ..selected.clone() };
        let (first, second) = (placed("[1]"), placed("[2]"));
        assert_eq!(effect(&first, &second, None, false).summary, r#"selected the text "The quick brown fox""#);
        assert!(effect(&first, &second, None, false).changed);
        assert_ne!(state_key(&first), state_key(&second));
        assert_eq!(effect(&first, &first, None, false).summary, "nothing visible changed");
    }

    #[test]
    fn test_a_page_state_ignores_text_but_not_values() {
        let page = observation(vec![trigger()]);
        let mut ticking = page.clone();
        ticking.viewport_text = "12:01".into();
        assert_eq!(state_key(&page), state_key(&ticking));
        assert_ne!(
            state_key(&page),
            state_key(&observation(vec![with(&trigger(), |c| c.value = Some("One way".into()))]))
        );
    }

    #[test]
    fn test_a_value_set_on_the_field_an_overlay_stood_in_for_counts() {
        let editor = with(&control("editor", "Where from? ", "combobox"), |c| c.value = Some("Lond".into()));
        let choice = control("london", "London, United Kingdom", "option");
        let field = with(&control("field", "Where from?", "combobox"), |c| c.value = Some("London".into()));
        let done = effect(&observation(vec![editor, choice]), &observation(vec![field]), None, false);
        assert!(done.set_something);
        // The label differs only in spacing, which is not a change.
        assert!(done.summary.starts_with("changed Where from? value: Lond -> London;"), "{}", done.summary);
    }

    #[test]
    fn test_a_chosen_suggestion_that_leaves_the_typed_text_counts() {
        let editor = with(&control("editor", "Where from?", "combobox"), |c| c.value = Some("London".into()));
        let choice = control("london", "London, United Kingdom", "option");
        let field = with(&control("field", "Where from?", "combobox"), |c| c.value = Some("London".into()));
        let done = effect(&observation(vec![editor, choice.clone()]), &observation(vec![field]), Some(&choice), false);
        assert!(done.set_something);
    }

    #[test]
    fn test_an_option_no_field_shows_afterwards_set_nothing() {
        let after = observation(vec![with(&trigger(), |c| {
            c.label = "Ticket type. Round trip".into();
            c.expanded = Some(false);
        })]);
        assert!(!effect(&observation(options()), &after, Some(&options()[0]), false).set_something);
    }

    #[test]
    fn test_an_action_that_changed_only_the_text_says_so() {
        let form = observation(vec![Control::new("s", "button", "Continue", [Operation::Click])]);
        let refused = Observation { viewport_text: "Error: First Name is required".into(), ..form.clone() };
        let done = effect(&form, &refused, None, false);
        assert_eq!(done.summary, "only the page text changed");
        assert!(!done.set_something);
        assert!(done.added, "text-only changes remain observable without claiming added records");
    }

    #[test]
    fn text_only_appended_rows_remain_observable() {
        let before = Observation {
            viewport_text: "Record A".into(),
            ..observation(vec![Control::new("m", "button", "More", [Operation::Click])])
        };
        let after = Observation { viewport_text: "Record A\nRecord B".into(), ..before.clone() };
        let done = effect(&before, &after, before.controls.first(), false);
        assert!(done.changed);
        assert!(done.added);
        assert_eq!(done.summary, "only the page text changed");
    }

    #[test]
    fn test_a_commit_that_stays_on_its_page_names_the_text_it_added() {
        let reply = Control::new("r1", "button", "Reply", [Operation::Click]);
        let before = Observation {
            viewport_text: "Comments\nPost".into(),
            offscreen_text: "Serzath\nWorks great.\nReply".into(),
            ..observation(vec![with(&reply, |c| c.id = "r0".into())])
        };
        // The older comment only moved out of view. The new Reply button's text is named with the rest: a control's
        // label need not be text the page shows, so it cannot stand in for a piece of it.
        let after = Observation {
            viewport_text: "Comments\nPost\ncjber\njust now\nVersion 2.4.1 is out.\nReply".into(),
            offscreen_text: "Serzath\nWorks great.\nReply".into(),
            controls: vec![reply.clone(), with(&reply, |c| c.id = "r0".into())],
            ..before.clone()
        };
        assert_eq!(
            effect_of_commit(&before, &after, None, false).summary,
            "showed 1 control: Reply; added the text: \"cjber\", \"just now\", \"Version 2.4.1 is out.\", \"Reply\""
        );
        // Any other step leaves the text to the page: a list that loads more would put it in every later request.
        assert_eq!(effect(&before, &after, None, false).summary, "showed 1 control: Reply");
        // Text scrolled into view was on the page already.
        let scrolled = Observation {
            viewport_text: "Serzath\nWorks great.\nReply".into(),
            offscreen_text: "Comments\nPost".into(),
            ..before.clone()
        };
        assert_eq!(effect_of_commit(&before, &scrolled, None, false).summary, "only the page text changed");
        // A second copy of a line already there is still added, and text added outside the viewport is no visible change.
        let again =
            Observation { offscreen_text: "Serzath\nWorks great.\nReply\nWorks great.".into(), ..before.clone() };
        let unseen = effect_of_commit(&before, &again, None, false);
        assert_eq!(unseen.summary, "added the text: \"Works great.\"");
        assert!(!unseen.changed);
        // Another document is all new: the page text shows it, and the step's effect is the address.
        let moved = Observation { url: "https://example.test/next".into(), ..after.clone() };
        assert!(!effect_of_commit(&before, &moved, None, false).summary.contains("added the text"));
        let replaced = Observation { document_key: "next".into(), ..after };
        assert!(!effect_of_commit(&before, &replaced, None, false).summary.contains("added the text"));
    }

    fn field(focused: Option<bool>) -> Control {
        let mut c = Control::new("ref", "textbox", "Reference", [Operation::Fill, Operation::Enter]);
        c.value = Some("Alpha-17".into());
        c.focused = focused;
        c
    }

    #[test]
    fn test_leaving_a_field_is_told_and_is_a_new_state_but_sets_nothing() {
        let typing = observation(vec![field(Some(true))]);
        let left = observation(vec![field(Some(false))]);
        let done = effect(&typing, &left, None, false);
        assert_eq!(done.summary, "changed Reference focused: True -> False");
        assert!(done.changed && !done.set_something);
        assert!(!done.added, "leaving a field adds no controls or records");
        let entered = effect(&left, &typing, None, false);
        assert_eq!(entered.summary, "changed Reference focused: False -> True");
        assert!(!entered.set_something);
        assert_ne!(state_key(&typing), state_key(&left));
    }

    #[test]
    fn test_focus_a_reading_never_reported_is_no_transition() {
        let unknown = observation(vec![field(None)]);
        for known in [Some(false), Some(true)] {
            let known = observation(vec![field(known)]);
            assert_eq!(effect(&unknown, &known, None, false).summary, "nothing visible changed");
            assert_eq!(effect(&known, &unknown, None, false).summary, "nothing visible changed");
        }
        // An unfocused field offers nothing an unknown one does not, so the page state is the same one.
        assert_eq!(state_key(&unknown), state_key(&observation(vec![field(Some(false))])));
        // A button's focus offers no way to leave it, and is not told.
        let button = |focused| Control { focused, ..control("go", "Go", "button") };
        let done = effect(&observation(vec![button(Some(false))]), &observation(vec![button(Some(true))]), None, false);
        assert_eq!(done.summary, "nothing visible changed");
    }

    #[test]
    fn every_name_is_told_whole() {
        let long = "x".repeat(70);
        assert_eq!(short(&Shown::Text(long.clone())), long);
        assert_eq!(short(&Shown::Missing), "empty");
        let many: Vec<Control> = (0..6).map(|i| control(&format!("c{i}"), &format!("Item {i}"), "link")).collect();
        let done = effect(&observation(vec![]), &observation(many), None, false);
        assert_eq!(done.summary, "showed 6 controls: Item 0, Item 1, Item 2, Item 3, Item 4, Item 5");
    }

    fn player(paused: bool, elapsed_seconds: f64) -> Media {
        Media {
            kind: "audio".into(),
            label: None,
            heading: Some("Gymnopedie No. 1".into()),
            paused,
            ended: false,
            muted: false,
            elapsed_seconds,
            duration_seconds: Some(204.8),
        }
    }

    #[test]
    fn test_a_players_change_is_told_so_a_later_step_can_confirm_it() {
        let page = observation(vec![Control::new("p", "button", "Pause", [Operation::Click])]);
        let playing = Observation { media: vec![player(false, 12.0)], ..page.clone() };
        let later = Observation { media: vec![player(false, 15.5)], ..page.clone() };
        let paused = Observation { media: vec![player(true, 15.6)], ..page.clone() };
        let sought = Observation { media: vec![player(true, 90.0)], ..page.clone() };
        let resumed = Observation { media: vec![player(false, 16.0)], ..page.clone() };
        // A playing clock moves by itself: a step that left it playing changed nothing about it.
        assert_eq!(effect(&playing, &later, None, false).summary, "nothing visible changed");
        // A Wait is the step that lets time pass, so how far a playing clock moved is what it did.
        assert_eq!(
            effect(&playing, &later, None, true).summary,
            "changed audio Gymnopedie No. 1 elapsed: 12 s -> 15.5 s"
        );
        assert_eq!(effect(&paused, &paused, None, true).summary, "nothing visible changed");
        assert_eq!(
            effect(&later, &paused, None, false).summary,
            "changed audio Gymnopedie No. 1 paused: False -> True; audio Gymnopedie No. 1 elapsed: 15.5 s -> 15.6 s"
        );
        assert_eq!(
            effect(&paused, &resumed, None, false).summary,
            "changed audio Gymnopedie No. 1 paused: True -> False; audio Gymnopedie No. 1 elapsed: 15.6 s -> 16 s"
        );
        assert_eq!(
            effect(&paused, &sought, None, false).summary,
            "changed audio Gymnopedie No. 1 elapsed: 15.6 s -> 90 s"
        );
        assert_eq!(effect(&paused, &paused, None, false).summary, "nothing visible changed");
        let unnamed = |media: &Observation| Observation {
            media: media.media.iter().map(|m| Media { heading: None, ..m.clone() }).collect(),
            ..media.clone()
        };
        assert_eq!(
            effect(&unnamed(&later), &unnamed(&paused), None, false).summary,
            "changed audio paused: False -> True; audio elapsed: 15.5 s -> 15.6 s"
        );
    }

    /// Controls and text cannot see a repaint, so a step on a drawn control says what its pictures showed, or that
    /// none were compared, and never "nothing visible changed" from controls and text alone (#1811).
    #[test]
    fn test_a_drawn_control_is_told_what_its_drawing_did() {
        let page = observation(vec![control("c", "Email alerts", "canvas")]);
        let told = |drawing: Drawing| {
            let mut done = effect(&page, &page, None, false);
            drew(&mut done, "canvas \"Email alerts\"", &drawing);
            done
        };
        let changed = told(Drawing::Changed);
        assert_eq!(
            changed.summary,
            r#"no control or page text changed; the drawing of "canvas \"Email alerts\"" changed"#
        );
        assert!(changed.changed);
        let unchanged = told(Drawing::Unchanged);
        assert_eq!(
            unchanged.summary,
            r#"no control or page text changed; the drawing of "canvas \"Email alerts\"" did not change"#
        );
        assert!(!unchanged.changed);
        let unknown = told(Drawing::Unknown("no picture of the page is taken while it may show a secret".into()));
        assert_eq!(
            unknown.summary,
            r#"no control or page text changed; whether the drawing of "canvas \"Email alerts\"" changed is unknown: no picture of the page is taken while it may show a secret"#
        );
        assert!(!unknown.changed);
        // What controls and text did is kept, and the drawing is told after it.
        let mut text = page.clone();
        text.viewport_text = "Saved".into();
        let mut done = effect(&page, &text, None, false);
        drew(&mut done, "Board", &Drawing::Changed);
        assert_eq!(done.summary, r#"only the page text changed; the drawing of "Board" changed"#);
    }
}
