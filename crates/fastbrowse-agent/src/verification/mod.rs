//! What Jev sees when asked about the page beside its notes.

use fastbrowse_core::config::TokenBudget;
use fastbrowse_core::page::{Control, Observation, cut_text};
use fastbrowse_core::py::dump::{Dump, include};
use fastbrowse_core::py::json::{Style, dumps, write};
use fastbrowse_core::py::text;
use serde_json::{Map, Value, json};

use crate::error::{AgentError, Result};
use crate::memory::Notes;

fn controls<'a>(controls: impl IntoIterator<Item = &'a Control>, compact: bool) -> Value {
    let records: Vec<Value> = controls
        .into_iter()
        .map(|control| {
            include(control.dump_exclude_none(), &["label", "context", "role", "value", "checked", "selected"])
        })
        .collect();
    if !compact || records.is_empty() {
        return Value::Array(records);
    }
    // Verdicts need every control's values, but repeating the same field names spends input on their encoding.
    // Every row keeps its control's position; null means that control has no value for the named column.
    let mut columns: Vec<&str> = Vec::new();
    for record in &records {
        for key in record.as_object().expect("a control is an object").keys() {
            if !columns.contains(&key.as_str()) {
                columns.push(key);
            }
        }
    }
    let rows: Vec<Vec<&Value>> =
        records.iter().map(|record| columns.iter().map(|key| &record[*key]).collect()).collect();
    let table = json!({"columns": columns, "rows": rows});
    let records = Value::Array(records);
    // A table header costs more than it removes for a short list. Compare the complete HTTP wire encodings.
    if write(&table, Style::HTTPX).len() < write(&records, Style::HTTPX).len() { table } else { records }
}

/// The controls holding a value, a check or a selection: the state page text does not show.
fn stateful(controls: &[Control]) -> Vec<&Control> {
    controls.iter().filter(|c| c.value.is_some() || c.checked.is_some() || c.selected.is_some()).collect()
}

/// `page_state`: the page, its stateful controls and the notes for a Jev verdict within Jev's documented input limit,
/// the notes' answering evidence kept whole. The page text is cut when the rest leaves it no room, and a state that
/// still does not fit is refused rather than sent.
pub fn page_state(
    observation: &Observation,
    notes: &Notes,
    tokens: &TokenBudget,
    questions: &[String],
    context: Option<&Map<String, Value>>,
    dates: &[crate::dates::DateReference],
) -> Result<Value> {
    page_state_with(observation, notes, tokens, questions, context, dates, false)
}

/// Completion verdicts share a control schema; text extraction keeps each field beside its name.
pub fn page_verdict_state(
    observation: &Observation,
    notes: &Notes,
    tokens: &TokenBudget,
    questions: &[String],
    context: Option<&Map<String, Value>>,
    dates: &[crate::dates::DateReference],
) -> Result<Value> {
    page_state_with(observation, notes, tokens, questions, context, dates, true)
}

fn page_state_with(
    observation: &Observation,
    notes: &Notes,
    tokens: &TokenBudget,
    questions: &[String],
    context: Option<&Map<String, Value>>,
    dates: &[crate::dates::DateReference],
    compact: bool,
) -> Result<Value> {
    let mut state: Map<String, Value> = context.cloned().unwrap_or_default();
    // The dropdown choice runs apart from the action choice; it also needs today's date for relative months.
    state.insert("date".into(), crate::dates::dated(observation.captured_at, dates).into());
    state.insert(
        "page".into(),
        json!({"url": observation.url, "title": observation.title, "text": observation.viewport_text}),
    );
    if !observation.media.is_empty() {
        state["page"]["media"] = json!(observation.media);
    }
    // Apart from the page's text: written into it, a step's effect told the driver the count as text its click added.
    if let Some(frames) = observation.unread_frames() {
        state["page"]["unread_frames"] = frames.into();
    }
    // Inputs and ARIA selection states are absent from innerText; without them a preview can pass completion even
    // though the requested filters were never applied.
    state.insert("controls".into(), controls(&observation.controls, compact));
    state.insert("notes".into(), "".into());
    let budget = tokens.input_chars(questions);
    let size = |state: &Map<String, Value>| text::len(&dumps(&Value::Object(state.clone()))) as i64;
    let room = |state: &Map<String, Value>| (budget - size(state)).max(0);
    let mut cut_page = false;
    match notes.render(room(&state), true, true) {
        Ok(rendered) => {
            state.insert("notes".into(), rendered.into());
        }
        Err(AgentError::NotesTooLarge(_)) => {
            // Preserve the answer's evidence by cutting page text, then stateless controls, before refusing a verdict.
            cut_page = true;
            state["page"]["text"] = "".into();
            match notes.render(room(&state), true, true) {
                Ok(rendered) => {
                    state.insert("notes".into(), rendered.into());
                }
                Err(AgentError::NotesTooLarge(_)) => {
                    let kept = stateful(&observation.controls);
                    state.insert("controls_omitted".into(), (observation.controls.len() - kept.len()).into());
                    state.insert("controls".into(), controls(kept, compact));
                    let rendered = notes.render(room(&state), true, true)?;
                    state.insert("notes".into(), rendered.into());
                }
                Err(other) => return Err(other),
            }
        }
        Err(other) => return Err(other),
    }
    if cut_page || size(&state) > budget {
        state["page"]["text"] = "".into();
        // The page's links alone can outgrow the budget (5442 on an RFC's table of contents): they say less of it than
        // its text does, and cut first the text went and a verdict on a site failure was asked of an empty page. What
        // is kept of the controls is the inputs and selections, which text does not show.
        if size(&state) > budget && !state.contains_key("controls_omitted") {
            let kept = stateful(&observation.controls);
            state.insert("controls_omitted".into(), (observation.controls.len() - kept.len()).into());
            state.insert("controls".into(), controls(kept, compact));
        }
        state["page"]["text"] = cut_text(&observation.viewport_text, room(&state) as usize, true).into();
    }
    if size(&state) > budget {
        return Err(AgentError::ObservationTooLarge(format!(
            "the state on {} exceeds Jev's input limits with no page text",
            observation.url
        )));
    }
    Ok(Value::Object(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> Observation {
        serde_json::from_value(json!({
            "url": "https://example.test/encode/httpx", "title": "encode/httpx", "page_key": "k",
            "captured_at": "2026-01-01T00:00:00Z", "controls": [],
            "viewport_text": "encode/httpx", "tabs": [],
        }))
        .expect("observation")
    }

    #[test]
    fn control_rows_keep_false_empty_values_and_duplicate_labels() {
        let controls = vec![
            Control {
                checked: Some(false),
                context: Some("First".into()),
                ..Control::new("a", "checkbox", "Choice", [])
            },
            Control {
                checked: Some(true),
                context: Some("Second".into()),
                ..Control::new("b", "checkbox", "Choice", [])
            },
            Control { value: Some(String::new()), ..Control::new("c", "textbox", "Name", []) },
        ];
        let table = super::controls(&controls, true);
        let columns = table["columns"].as_array().unwrap();
        let restored: Vec<Value> = table["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                Value::Object(
                    columns
                        .iter()
                        .zip(row.as_array().unwrap())
                        .filter(|(_, value)| !value.is_null())
                        .map(|(key, value)| (key.as_str().unwrap().to_string(), value.clone()))
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            restored,
            controls
                .iter()
                .map(|control| {
                    include(control.dump_exclude_none(), &["label", "context", "role", "value", "checked", "selected"])
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn extraction_keeps_named_control_fields_and_short_verdicts_keep_objects() {
        let mut page = page();
        page.controls = (0..4)
            .map(|id| Control {
                value: Some(format!("value {id}")),
                ..Control::new(&id.to_string(), "textbox", &format!("Field {id}"), [])
            })
            .collect();
        let original = page_state(&page, &Notes::default(), &TokenBudget::default(), &[], None, &[]).unwrap();
        let verdict = page_verdict_state(&page, &Notes::default(), &TokenBudget::default(), &[], None, &[]).unwrap();
        assert!(original["controls"].is_array());
        assert!(verdict["controls"]["rows"].is_array());
        let single = &page.controls[..1];
        assert_eq!(super::controls(single, true), super::controls(single, false));
    }

    /// Jev read the unread frames from a note in the page's text; the note left the text, as the driver took it for
    /// text a click added (#1764), so the state names them apart.
    #[test]
    fn the_verifier_is_told_the_unread_frames_apart_from_the_pages_text() {
        let mut page = page();
        page.inaccessible_frames = 2;
        page.inaccessible_frame_origins = vec!["https://ads.test".into(), "https://ads.test".into()];
        let state = page_state(&page, &Notes::default(), &TokenBudget::default(), &[], None, &[]).unwrap();
        assert_eq!(state["page"]["text"], "encode/httpx");
        assert_eq!(
            state["page"]["unread_frames"],
            "frames of this page whose content was not read, so is not shown: 2, from https://ads.test (2)"
        );
        assert!(
            page_state(&self::page(), &Notes::default(), &TokenBudget::default(), &[], None, &[]).unwrap()["page"]
                .get("unread_frames")
                .is_none()
        );
    }

    #[test]
    fn the_verifier_sees_each_players_state() {
        let mut page = page();
        page.media = vec![
            serde_json::from_value(json!({"kind": "video", "paused": true, "ended": true,
            "muted": false, "elapsed_seconds": 30.0, "duration_seconds": 30.0}))
            .unwrap(),
        ];
        let state = page_state(&page, &Notes::default(), &TokenBudget::default(), &[], None, &[]).unwrap();
        assert_eq!(state["page"]["media"][0]["ended"], true);
    }

    #[test]
    fn a_long_articles_links_give_way_before_its_verdict_is_refused() {
        let mut page = page();
        let page_text = page.viewport_text.clone();
        assert!(!page_text.is_empty());
        page.controls = (0..400)
            .map(|n| {
                fastbrowse_core::page::Control::new(&format!("a:{n}"), "link", &format!("Article link number {n}"), [])
            })
            .collect();
        let tokens =
            TokenBudget { state_plus_largest_question: 2000, state_plus_all_questions: 4000, ..TokenBudget::default() };
        let state = page_state(&page, &Notes::default(), &tokens, &["q".to_string()], None, &[]).unwrap();
        assert_eq!(state["controls_omitted"], 400);
        assert_eq!(state["page"]["text"], page_text, "the page's text is kept when its links go");
        page.controls.extend((0..3).map(|n| Control {
            value: Some(format!("value {n}")),
            ..Control::new(&format!("field:{n}"), "textbox", &format!("Field {n}"), [])
        }));
        let verdict = page_verdict_state(&page, &Notes::default(), &tokens, &["q".to_string()], None, &[]).unwrap();
        assert_eq!(verdict["controls_omitted"], 400);
        assert_eq!(verdict["controls"]["rows"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_state_that_cannot_fit_is_refused_rather_than_sent() {
        let context = Map::from_iter([("task".to_string(), Value::from("word ".repeat(2000)))]);
        let tokens =
            TokenBudget { state_plus_largest_question: 2000, state_plus_all_questions: 4000, ..TokenBudget::default() };
        let error = page_state(&page(), &Notes::default(), &tokens, &["q".to_string()], Some(&context), &[]);
        assert!(matches!(error, Err(AgentError::ObservationTooLarge(_))), "{error:?}");
    }
}
