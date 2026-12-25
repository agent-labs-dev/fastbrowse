//! The chat driver against a scripted page: a date field whose popup opens on click, beside an inline calendar.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedJev, ScriptedLLM};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::{Answer, DecisionClient, DecisionError, DecisionProfile, Edges, Evaluation, Question};
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{
    Artifact, CostBasis, CostComponent, CostLine, LLMPurpose, Limits, RunResult, Status, StepOutcome,
};
use fastbrowse_core::page::{ActResult, Action, CaptchaSolve, Capture, Observation, Page, PageResult};
use fastbrowse_core::telemetry::Ledger;
use indexmap::IndexMap;
use serde_json::{Value, json};

/// A page whose date field opens a popup with its own Next, and that records every action dispatched to it.
#[derive(Default)]
struct DatePage {
    open: std::sync::atomic::AtomicBool,
    /// Fetched over HTTP, so its scripts never ran.
    http: bool,
    /// The page's text below the viewport.
    offscreen: String,
    /// The snapshot gave no viewport text, so the page has no place in its text to window around and goes whole.
    unplaced: bool,
    /// How many "reply" links the page has below the viewport.
    replies: usize,
    /// The CAPTCHA vendor the browser's solver is working on, on this page.
    solving: Option<String>,
    /// A sign-in field in a frame from another origin.
    framed: bool,
    /// The page's text before its date field is opened, when it differs from after.
    before: Option<String>,
    /// The modal open over the page, which lists none of its own controls and whose text is all the snapshot reads.
    modal: Option<String>,
    /// The note belongs to a customer record, and the inline Next shows the next customer in the same row.
    records: bool,
    next_record: std::sync::atomic::AtomicBool,
    /// The inline Next relabels itself to "Remove" once clicked, as an Add to cart button does.
    relabels: bool,
    relabeled: std::sync::atomic::AtomicBool,
    /// A real PNG for a screenshot, in place of none.
    png: bool,
    /// A screenshot of random pixels this wide and high, in place of `png`'s small blank one.
    noise: Option<(u32, u32)>,
    /// Each control sits in the screenshot's lower right quarter, as `edges` measures it, in place of nowhere.
    boxed: bool,
    /// Each measure finds every control a little lower than the one before, as a layout that shifts under the picture.
    shifting: bool,
    measured: std::sync::atomic::AtomicUsize,
    /// No web page is open: the browser shows a blank tab.
    blank: bool,
    /// The text the Date field holds, shown as its value as a browser reads it.
    dated: Mutex<Option<String>>,
    acted: Mutex<Vec<Action>>,
    /// Marks in the trace when a screenshot has been taken, which lands after the reading taken beside it.
    traced: Option<fastbrowse_core::telemetry::Trace>,
}

impl DatePage {
    fn controls(&self) -> Value {
        let mut controls = vec![
            json!({"id": "main:date", "frame_id": null, "frame_origin": "https://example.test", "role": "textbox", "label": "Date", "operations": ["click", "fill"],
                   "sensitive": false, "offscreen": false}),
            json!({"id": "main:inline-next", "frame_id": null, "role": "link", "label": "Next", "operations": ["click"],
                   "sensitive": false, "offscreen": false}),
            json!({"id": "main:note", "frame_id": null, "frame_origin": "https://example.test", "role": "textbox", "label": "Note", "operations": ["fill", "drag"],
                   "sensitive": false, "offscreen": false}),
        ];
        if let Some(dated) = self.dated.lock().unwrap().clone() {
            controls[0]["value"] = json!(dated);
        }
        if self.records {
            let next = self.next_record.load(std::sync::atomic::Ordering::SeqCst);
            controls[2]["context"] = json!(if next { "Customer Bob" } else { "Customer Alice" });
        }
        if self.relabeled.load(std::sync::atomic::Ordering::SeqCst) {
            controls[1]["label"] = json!("Remove");
        }
        if self.relabels {
            controls[1]["item_position"] = json!(1);
        }
        if self.framed {
            controls.push(json!({"id": "auth:password", "frame_id": "auth", "frame_origin": "https://auth.test",
                                 "role": "textbox", "label": "Password", "operations": ["fill"], "sensitive": true,
                                 "offscreen": false}));
        }
        for reply in 0..self.replies {
            controls
                .push(json!({"id": format!("main:reply-{reply}"), "frame_id": null, "role": "link", "label": "reply",
                                 "operations": ["click"], "sensitive": false, "offscreen": true}));
        }
        if self.open.load(std::sync::atomic::Ordering::SeqCst) {
            controls.push(json!({"id": "main:popup-next", "frame_id": null, "role": "link", "label": "Next",
                                 "operations": ["click"], "sensitive": false, "offscreen": false, "layer": 1}));
        }
        Value::Array(controls)
    }
}

impl Page for DatePage {
    fn over_http(&self) -> bool {
        self.http
    }

    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }

    fn captcha_solve(&self) -> Option<CaptchaSolve> {
        let vendor = self.solving.clone()?;
        Some(CaptchaSolve { url: "https://example.test/".into(), vendor, working: true })
    }

    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        let open = self.open.load(std::sync::atomic::Ordering::SeqCst);
        let controls = self.controls();
        let offscreen = if self.modal.is_some() { String::new() } else { self.offscreen.clone() };
        let viewport = if self.unplaced { "" } else { "Pick a date" };
        let modal = self.modal.clone();
        let url = if self.blank { "about:blank" } else { "https://example.test/" };
        Box::pin(async move {
            Ok(serde_json::from_value(json!({
                "modal": modal,
                "url": url, "title": "Pick a date",
                "page_key": if open { "open" } else { "closed" }, "document_key": "doc",
                "captured_at": "2026-11-18T00:00:00Z", "viewport_text": viewport, "offscreen_text": offscreen, "tabs": [],
                "controls": controls
            }))
            .unwrap())
        })
    }

    fn document_changed<'a>(&'a self, _: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn navigate<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
        let text = match &self.before {
            Some(before) if !self.open.load(std::sync::atomic::Ordering::SeqCst) => before.clone(),
            _ => "Pick a date".to_string(),
        };
        // A capture reads the whole page, its text below the viewport too.
        let text = if self.offscreen.is_empty() { text } else { format!("{text}\n\n{}", self.offscreen) };
        Box::pin(async move {
            Ok(serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Pick a date", "captured_at": "2026-11-18T00:00:00Z",
                "sha256": fastbrowse_core::py::sha256_hex(text.as_bytes()), "text": text,
                "blocks": [{"source_id": "p", "frame_id": null, "kind": "paragraph", "start": 0, "end": text.chars().count()}]
            }))
            .unwrap())
        })
    }

    fn act<'a>(&'a self, action: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        self.acted.lock().unwrap().push(action.clone());
        if action.target_id.as_deref() == Some("main:date")
            && let Some(text) = &action.text
        {
            *self.dated.lock().unwrap() = Some(text.clone());
        }
        let opens = action.target_id.as_deref() == Some("main:date")
            && !self.open.swap(true, std::sync::atomic::Ordering::SeqCst);
        let paged = self.records && action.target_id.as_deref() == Some("main:inline-next");
        if paged {
            self.next_record.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let relabels = self.relabels && action.target_id.as_deref() == Some("main:inline-next");
        if relabels {
            self.relabeled.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Box::pin(async move {
            Ok(ActResult {
                outcome: StepOutcome::Executed,
                failure: None,
                // A note taking text changes the page's text but no control on it.
                page_changed: opens || paged || relabels || action.target_id.as_deref() == Some("main:note"),
                detail: None,
                moved: false,
                landed: None,
                no_click: false,
            })
        })
    }

    fn redrawn<'a>(&'a self, _: &'a Observation, _: f64, _: Option<&'a str>) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        let mut png = std::io::Cursor::new(Vec::new());
        if let Some((width, height)) = self.noise {
            // Noise does not compress, so the PNG is as long as a busy page's screenshot of that size.
            let mut seed = 1u32;
            let pixels = image::RgbImage::from_fn(width, height, |_, _| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let [r, g, b, _] = seed.to_le_bytes();
                image::Rgb([r, g, b])
            });
            pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
        } else if self.png {
            image::DynamicImage::new_rgba8(200, 100).write_to(&mut png, image::ImageFormat::Png).unwrap();
        }
        Box::pin(async move {
            if let Some(trace) = &self.traced {
                // Yield so a reading taken at the same time finishes first.
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                trace.event("captured", serde_json::Map::new);
            }
            Ok(png.into_inner())
        })
    }

    fn edges<'a>(&'a self, ids: &'a [String]) -> BoxFuture<'a, PageResult<IndexMap<String, Edges>>> {
        let shift = if self.shifting {
            0.01 * self.measured.fetch_add(1, std::sync::atomic::Ordering::SeqCst) as f64
        } else {
            0.0
        };
        let edges = Edges { left: 0.5, top: 0.5 + shift, right: 0.75, bottom: 0.75 + shift };
        Box::pin(async move { Ok(ids.iter().filter(|_| self.boxed).map(|id| (id.clone(), edges)).collect()) })
    }

    fn withhold_frames(&self, _: bool) {}

    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        Box::pin(async { Ok("https://example.test/".into()) })
    }

    fn response_status(&self) -> BoxFuture<'_, PageResult<Option<i64>>> {
        Box::pin(async { Ok(Some(200)) })
    }

    fn lifecycle_mark(&self) -> u64 {
        0
    }

    fn wait_for_lifecycle(&self, _: u64, _: f64) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

/// A driver model that answers each action turn from a script, keeping the messages each turn was sent; every other
/// purpose goes to the scripted LLM.
struct Driver {
    turns: Mutex<VecDeque<Value>>,
    sent: Mutex<Vec<Vec<Message>>>,
    /// The messages each compose call was sent.
    composed: Mutex<Vec<Vec<Message>>>,
    /// The context window the driver model's provider lists, in tokens.
    context: Option<i64>,
    /// The answer each compose call returns, in place of the scripted LLM's.
    composition: Option<Value>,
}

impl Driver {
    fn new(turns: impl IntoIterator<Item = Value>) -> Arc<Driver> {
        Arc::new(Driver {
            turns: Mutex::new(turns.into_iter().collect()),
            sent: Mutex::new(Vec::new()),
            composed: Mutex::new(Vec::new()),
            context: None,
            composition: None,
        })
    }

    /// The last user message of turn `n`.
    fn told(&self, n: usize) -> String {
        self.sent.lock().unwrap()[n].last().unwrap().content.to_string()
    }
}

impl LLMClient for Driver {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        if purpose == LLMPurpose::Compose {
            self.composed.lock().unwrap().push(messages.to_vec());
            if let Some(answer) = self.composition.clone() {
                return Box::pin(async move {
                    let data = schema.validate_json(&answer.to_string()).map_err(LLMError::schema)?;
                    Ok(Generation { data, cost: CostLine::new(CostComponent::Llm, CostBasis::Metered, Some(0.0)) })
                });
            }
        }
        if purpose != LLMPurpose::Action {
            return ScriptedLLM.generate_value(purpose, messages, schema, ledger);
        }
        self.sent.lock().unwrap().push(messages.to_vec());
        let turn = self.turns.lock().unwrap().pop_front().expect("a scripted turn");
        Box::pin(async move {
            let data = schema.validate_json(&turn.to_string()).map_err(LLMError::schema)?;
            Ok(Generation { data, cost: CostLine::new(CostComponent::Llm, CostBasis::Metered, Some(0.0)) })
        })
    }

    fn context_tokens(&self, _: LLMPurpose) -> BoxFuture<'_, Option<i64>> {
        Box::pin(async move { self.context })
    }
}

async fn run(page: Arc<DatePage>, driver: Arc<Driver>) -> RunResult {
    run_with(page, driver, Arc::new(ScriptedJev::new(Vec::new()))).await
}

async fn run_with(page: Arc<DatePage>, driver: Arc<Driver>, jev: Arc<dyn DecisionClient>) -> RunResult {
    run_task(page, driver, jev, "Open the date field and go to the next month.").await
}

async fn run_task(page: Arc<DatePage>, driver: Arc<Driver>, jev: Arc<dyn DecisionClient>, task: &str) -> RunResult {
    let agent = Agent::new(page, jev, driver);
    agent
        .run(
            task,
            RunOptions {
                start: Some("https://example.test/".into()),
                limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
                ..Default::default()
            },
        )
        .await
        .expect("a result")
}

fn give_up() -> Value {
    json!({"next": "", "actions": [{"tool": "give_up", "status": "refused", "reason": "test over"}]})
}

#[tokio::test]
async fn test_a_plan_stops_at_the_page_change_and_the_next_turn_sees_the_popups_controls_as_new() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "click", "id": "1"}, {"tool": "click", "id": "2"}]}),
        json!({"next": "", "actions": [{"tool": "click", "id": "*4"}]}),
        give_up(),
    ]);
    let result = run(page.clone(), driver.clone()).await;
    assert_eq!(result.status, Status::Blocked);
    let acted: Vec<_> = page.acted.lock().unwrap().iter().map(|action| action.target_id.clone()).collect();
    assert_eq!(
        acted,
        [Some("main:date".into()), Some("main:popup-next".into())],
        "the inline Next planned after the click never ran"
    );
    let second = driver.told(1);
    assert!(second.contains("planned action(s) were not run"), "{second}");
    // Controls are shown by number, not by the page's frame-qualified ids the model wrote back without their frame.
    assert!(second.contains(r#"*[4] link "Next""#), "{second}");
    assert!(second.contains(r#"[2] link "Next""#) && !second.contains("*[2]") && !second.contains("main:"), "{second}");
}

#[tokio::test]
async fn test_typed_text_reaches_the_field_as_the_driver_wrote_it() {
    let page = Arc::new(DatePage::default());
    let driver =
        Driver::new([json!({"next": "", "actions": [{"tool": "type", "id": "1", "text": "12/01/2026"}]}), give_up()]);
    run(page.clone(), driver).await;
    let acted = page.acted.lock().unwrap();
    let fill =
        acted.iter().find(|action| action.operation == fastbrowse_core::models::Operation::Fill).expect("a fill");
    assert_eq!(fill.text.as_deref(), Some("12/01/2026"));
}

#[tokio::test]
async fn test_text_typed_without_the_tasks_marks_is_held_once_and_then_stands() {
    let message = "**Out now**\nThanks";
    for (task, inputs) in [
        (format!("Enter this:\n{message}"), IndexMap::new()),
        ("Enter the TEXT input".to_string(), IndexMap::from([("TEXT".to_string(), message.to_string())])),
    ] {
        let page = Arc::new(DatePage::default());
        let typed = json!({"next": "", "actions": [
            {"tool": "type", "id": "1", "text": "Out now\nThanks"},
            {"tool": "click", "id": "2"},
        ]});
        let driver = Driver::new([typed.clone(), typed, give_up()]);
        Agent::new(page.clone(), Arc::new(ScriptedJev::new(Vec::new())), driver.clone())
            .run(&task, RunOptions { start: Some("https://example.test/".into()), inputs, ..Default::default() })
            .await
            .expect("a result");
        assert!(driver.told(1).contains("leaves out marks the task writes in `**Out now**`"), "{}", driver.told(1));
        assert!(!driver.told(2).contains("leaves out marks"), "{}", driver.told(2));
        let acted = page.acted.lock().unwrap();
        let fills: Vec<_> =
            acted.iter().filter(|action| action.text.is_some()).map(|action| action.text.clone()).collect();
        assert_eq!(fills, [Some("Out now\nThanks".into())], "held once, then run as sent");
    }
}

#[tokio::test]
async fn test_step_choices_record_the_controls_the_driver_was_shown_and_the_one_it_acted_on() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "click", "id": "1"}]}), give_up()]);
    let agent = Agent::new(page, Arc::new(ScriptedJev::new(Vec::new())), driver)
        .with_config(fastbrowse_core::config::Config { step_choices: true, ..Default::default() });
    let result = agent
        .run(
            "Open the date field and go to the next month.",
            RunOptions { start: Some("https://example.test/".into()), ..Default::default() },
        )
        .await
        .expect("a result");
    let click = result.steps.iter().find(|step| step.target.is_some()).expect("the click's step");
    let chosen: Vec<&str> =
        click.choices.iter().filter(|choice| choice.chosen).map(|choice| choice.id.as_str()).collect();
    assert_eq!(chosen, ["main:date"]);
    assert!(click.choices.len() > 1, "every control shown that turn is recorded: {:?}", click.choices);
}

#[tokio::test]
async fn test_an_id_not_on_the_page_is_told_back_and_not_acted_on() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "click", "id": "4"}]}), give_up()]);
    run(page.clone(), driver.clone()).await;
    assert!(page.acted.lock().unwrap().is_empty());
    assert!(driver.told(1).contains("there is no control [4]"), "{}", driver.told(1));
}

#[tokio::test]
async fn test_a_give_up_ends_the_run_as_its_status() {
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "give_up", "status": "needs_login", "reason": "a wall"}]}),
    ]);
    let result = run(Arc::new(DatePage::default()), driver).await;
    assert_eq!(result.status, Status::NeedsLogin);
}

#[tokio::test]
async fn test_a_blocked_give_up_names_the_bot_check() {
    // A caller routes a blocked run on `wall.kind`, and the driver's give_up left no wall.
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "give_up", "status": "bot_check", "reason": "a CAPTCHA on every route"}]}),
    ]);
    let result = run(Arc::new(DatePage::default()), driver).await;
    assert_eq!(result.status, Status::Blocked);
    assert_eq!(result.wall.map(|wall| wall.kind), Some(fastbrowse_core::models::WallKind::BotCheck));
}

/// With no stall rule, the step limit is what ends a driver repeating an action that changes nothing.
#[tokio::test]
async fn test_actions_that_change_nothing_end_the_run_on_its_step_limit() {
    let page = Arc::new(DatePage::default());
    let clicks = (0..40).map(|_| json!({"next": "", "actions": [{"tool": "click", "id": "2"}]}));
    let driver = Driver::new(clicks);
    let result = run(page, driver.clone()).await;
    assert_eq!(result.status, Status::BudgetExceeded, "{:?}", result.error);
    assert!(driver.sent.lock().unwrap().len() <= 10, "each action spends a step");
}

#[tokio::test]
async fn test_the_first_turn_states_the_task_and_the_system_prompt_is_cached() {
    let driver = Driver::new([give_up()]);
    run(Arc::new(DatePage::default()), driver.clone()).await;
    let sent = driver.sent.lock().unwrap();
    assert!(sent[0][0].cache_through, "the fixed instructions mark the cached prefix");
    assert!(
        sent[0][1].content.contains("<task>\n")
            && sent[0][1].content.contains("\n</task>\nToday, not part of the task: ")
            && sent[0][1].content.contains("next month"),
        "{}",
        sent[0][1].content.as_str()
    );
}

/// A turn stays as it was sent, so the newest one is written to the cache as it is first sent and read from the next
/// request on: the marks sit on it and on the turn before it, where the last request wrote.
#[tokio::test]
async fn test_each_turn_marks_itself_and_the_turn_before_it_for_the_cache() {
    let click = json!({"next": "", "actions": [{"tool": "click", "id": "2"}]});
    let driver = Driver::new([click.clone(), click.clone(), click, give_up()]);
    run(Arc::new(DatePage::default()), driver.clone()).await;
    let sent = driver.sent.lock().unwrap();
    for (turn, messages) in sent.iter().enumerate() {
        assert!(messages[0].cache_through, "turn {turn}");
        let marked: Vec<usize> = (1..messages.len()).filter(|&at| messages[at].cache_through).collect();
        // Turns and replies alternate after the system prompt, so turn `n` is message `2n + 1`.
        let want: Vec<usize> = (turn.saturating_sub(1)..=turn).map(|earlier| 2 * earlier + 1).collect();
        assert_eq!(marked, want, "turn {turn}");
    }
    assert!(sent.len() >= 3, "the run took {} turns", sent.len());
    let written = sent[1].iter().rposition(|message| message.cache_through).unwrap();
    assert!(sent[2][written].cache_through, "the next request reads where the last one wrote");
    assert_eq!(sent[1][written].content.as_str(), sent[2][written].content.as_str(), "the marked turn stays as sent");
}

/// A task that gave no start page left the browser on a blank tab, and the run once chose a page for the driver. The
/// driver is told no page is open and opens one itself.
#[tokio::test]
async fn test_a_task_with_no_start_tells_the_driver_no_page_is_open_and_it_opens_one_with_goto() {
    let driver = Driver::new([give_up()]);
    let page = Arc::new(DatePage { blank: true, ..Default::default() });
    let agent = Agent::new(page, Arc::new(ScriptedJev::new(Vec::new())), driver.clone());
    agent.run("Read the date on example.test", RunOptions::default()).await.expect("a result");
    let first = driver.sent.lock().unwrap()[0][1].content.to_string();
    assert!(
        first.contains(
            "The browser has no web page open (about:blank) and the task gave no start page. Open one with goto(url).\n"
        ),
        "{first}"
    );
    let opened = Driver::new([give_up()]);
    run(Arc::new(DatePage::default()), opened.clone()).await;
    assert!(!opened.sent.lock().unwrap()[0][1].content.contains("no web page open"));
}

/// A comment task named its text "the TEXT input" and ended needs_input on the box the input was for (#1112): the
/// task the driver is given states every input by name and value.
#[tokio::test]
async fn test_the_first_turn_states_every_input_by_name_and_value() {
    let driver = Driver::new([give_up()]);
    let agent = Agent::new(Arc::new(DatePage::default()), Arc::new(ScriptedJev::new(Vec::new())), driver.clone());
    let inputs = IndexMap::from([("TEXT".to_string(), "Version 2.4.1 is out.".to_string())]);
    agent
        .run(
            "Post one comment whose text is exactly the TEXT input.",
            RunOptions { start: Some("https://example.test/".into()), inputs, ..Default::default() },
        )
        .await
        .expect("a result");
    let sent = driver.sent.lock().unwrap();
    let first = sent[0][1].content.as_str();
    assert!(
        first.contains("exactly the TEXT input.\nInputs the user gave, by name: TEXT = 'Version 2.4.1 is out.'"),
        "{first}"
    );
}

#[tokio::test]
async fn test_wait_reaches_the_page_as_a_wait() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "wait", "seconds": 5}]}), give_up()]);
    run(page.clone(), driver.clone()).await;
    assert!(
        page.acted.lock().unwrap().iter().any(|action| action.operation == fastbrowse_core::models::Operation::Wait),
        "{:?}",
        page.acted.lock().unwrap()
    );
}

/// The scripted Jev, except that it answers each named yes/no question in `.1` with its probability.
struct Answering(ScriptedJev, &'static [(&'static str, f64)]);

impl DecisionClient for Answering {
    fn profile(&self) -> DecisionProfile {
        self.0.profile()
    }

    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a indexmap::IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let mut evaluation = self.0.evaluate(state, questions).await?;
            for (key, probability) in self.1 {
                if let Some(Answer::Noul(answer)) = evaluation.answers.get_mut(*key) {
                    answer.probability = *probability;
                }
            }
            Ok(evaluation)
        })
    }
}

#[tokio::test]
async fn test_an_irreversible_click_the_run_is_not_authorized_for_stops_it_unacted() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "click", "id": "1"}]})]);
    let jev = Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("irreversible", 1.0)]));
    let result = run_with(page.clone(), driver, jev).await;
    assert_eq!(result.status, Status::NeedsInput, "{:?}", result.error);
    assert!(page.acted.lock().unwrap().is_empty(), "{:?}", page.acted.lock().unwrap());
}

/// Escape went to whatever held focus as an untargeted step, unasked, so a widget that discards a draft on Escape lost it
/// without the authorization gate.
#[tokio::test]
async fn test_an_irreversible_escape_the_run_is_not_authorized_for_stops_it_unacted() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "key", "id": "1", "key": "Escape"}]})]);
    let jev = Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("irreversible", 1.0)]));
    let result = run_with(page.clone(), driver, jev).await;
    assert_eq!(result.status, Status::NeedsInput, "{:?}", result.error);
    assert!(page.acted.lock().unwrap().is_empty(), "{:?}", page.acted.lock().unwrap());
}

/// The driver ended a flights search complete on the site's "Oops, something went wrong. Reload" panel: a done on a
/// page Jev reads as the site's failure is sent back to retry it, each time, and giving up there keeps the driver's
/// status, with the failure carried as the cause a caller may retry.
#[tokio::test]
async fn test_a_done_on_a_page_reporting_the_site_failed_is_sent_back_and_a_give_up_keeps_its_status() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "done"}]}),
        json!({"next": "", "actions": [done("The page says pick a date.", &["Pick a date"])]}),
        give_up(),
    ]);
    let jev = Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("site_failure", 1.0)]));
    let result = run_with(page, driver.clone(), jev).await;
    assert_eq!((result.status, result.retryable), (Status::Blocked, true), "{:?}", result.error);
    assert_eq!(result.failure_kind.as_deref(), Some("SiteFailure/reported"));
    assert!(driver.told(2).contains("reports that the site failed"), "{}", driver.told(2));
    let told = driver.told(1);
    assert!(told.contains("reports that the site failed") && told.contains("goto(its address)"), "{told}");
}

/// The scripted Jev, except that it reads a page as the site's failure only when it is sent the page's error text.
struct ReadsError(ScriptedJev, &'static str);

impl DecisionClient for ReadsError {
    fn profile(&self) -> DecisionProfile {
        self.0.profile()
    }

    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a indexmap::IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let mut evaluation = self.0.evaluate(state, questions).await?;
            if let Some(Answer::Noul(answer)) = evaluation.answers.get_mut("site_failure") {
                let shown = state["page"]["text"].as_str().is_some_and(|text| text.contains(self.1));
                answer.probability = if shown { 1.0 } else { 0.0 };
            }
            Ok(evaluation)
        })
    }
}

/// An error page with a cookie dialog open over it ended complete: the snapshot reads only the dialog's text while one
/// is open, and the site-failure check was sent that alone, though the driver was shown the whole page (#1876).
#[tokio::test]
async fn test_an_error_behind_an_open_dialog_refuses_the_done() {
    let error = "Something went wrong and the results could not be loaded.";
    let page = Arc::new(DatePage { modal: Some("Cookies".into()), offscreen: error.into(), ..DatePage::default() });
    let driver = Driver::new([
        json!({"next": "", "actions": [done("The page says pick a date.", &["Pick a date"])]}),
        give_up(),
    ]);
    let jev = Arc::new(ReadsError(ScriptedJev::new(Vec::new()), error));
    let result = run_with(page, driver.clone(), jev).await;
    assert_eq!(result.failure_kind.as_deref(), Some("SiteFailure/reported"), "{:?}", result.error);
    assert!(driver.told(1).contains("reports that the site failed"), "{}", driver.told(1));
}

#[tokio::test]
async fn test_a_run_that_gives_up_does_not_complete_on_notes_from_a_page_reporting_the_site_failed() {
    let page = Arc::new(DatePage { offscreen: "No results returned.".into(), ..DatePage::default() });
    let turns = [
        json!({"next": "", "actions": [{"tool": "done", "answer": [
            {"text": "No results returned.", "quotes": ["Pick a date", "No results returned."]}
        ]}]}),
        give_up(),
    ];
    let composition = json!({"claims": [{"text": [{"prose": "No results returned."}], "evidence_ids": ["e0"]}]});
    let driver = Arc::new(Driver { composition: Some(composition), ..Arc::into_inner(Driver::new(turns)).unwrap() });
    let jev = Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("site_failure", 1.0), ("claim0", 1.0)]));
    let result = run_task(page, driver.clone(), jev, "Report what the page says.").await;
    assert!(driver.told(1).contains("reports that the site failed"));
    assert_eq!((result.status, result.retryable), (Status::Blocked, true), "{:?}", result.answer);
}

/// One secret, `pw`, for the test page's origin only.
struct Secret;

impl fastbrowse_core::models::SecretResolver for Secret {
    fn available(&self) -> Vec<fastbrowse_core::models::SecretRef> {
        vec![fastbrowse_core::models::SecretRef { name: "pw".into(), origins: vec!["https://example.test".into()] }]
    }

    fn resolve<'a>(&'a self, name: &'a str, origin: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move { (name == "pw" && origin == "https://example.test").then(|| "hunter2".to_string()) })
    }
}

#[tokio::test]
async fn test_a_secret_is_typed_by_name_and_its_value_never_reaches_the_driver() {
    let page = Arc::new(DatePage::default());
    let driver =
        Driver::new([json!({"next": "", "actions": [{"tool": "type_secret", "id": "1", "name": "pw"}]}), give_up()]);
    let agent = Agent::new(page.clone(), Arc::new(ScriptedJev::new(Vec::new())), driver.clone())
        .with_secrets(Some(Arc::new(Secret)));
    agent
        .run(
            "Sign in with the password.",
            RunOptions { start: Some("https://example.test/".into()), ..Default::default() },
        )
        .await
        .expect("a result");
    let acted = page.acted.lock().unwrap();
    let fill =
        acted.iter().find(|action| action.operation == fastbrowse_core::models::Operation::Fill).expect("a fill");
    assert_eq!((fill.text.as_deref(), fill.secret), (Some("hunter2"), true));
    let sent = driver.sent.lock().unwrap();
    assert!(sent[0].iter().any(|message| message.content.contains("by name: pw")), "{:?}", sent[0]);
    assert!(sent.iter().flatten().all(|message| !message.content.contains("hunter2")));
}

/// A done on a page the driver quoted nothing from is refused, and nothing reads the page for it: an answer is only
/// what the driver quotes.
#[tokio::test]
async fn test_done_with_nothing_quoted_is_refused_and_no_read_is_taken() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "done"}]}), give_up()]);
    let result = run_task(page, driver.clone(), supporting(), "Report what the page says.").await;
    assert_ne!(result.status, Status::Complete, "{:?}", result.error);
    assert!(driver.told(1).contains("Nothing quoted so far answers the task"), "{}", driver.told(1));
    assert!(result.steps.iter().all(|step| step.operation != fastbrowse_core::models::Operation::Read));
}

/// The record the caller's schema asks for is the driver's own, written in done: one that does not fit is refused
/// with the schema's error, a field that cites nothing or text no page shows is refused, and one that fits and cites
/// page text is the result's data.
#[tokio::test]
async fn test_done_data_is_checked_against_the_schema_and_returned() {
    let schema = json!({"type": "object", "properties": {"label": {"type": "string"}}, "required": ["label"]});
    let model = fastbrowse_core::output_schema::output_model(&schema).unwrap();
    let with = |data: Option<Value>| {
        let mut turn = done("The field asks for a date.", &["a date"]);
        if let Some(data) = data {
            turn["data"] = data;
        }
        json!({"next": "", "actions": [turn]})
    };
    // Data cited with no claim written is an answer of its own: its quotes are what the run read.
    let citing = |quote: &str| {
        json!({"next": "", "actions": [{
            "tool": "done", "answer": [], "numbered": false, "data": {"label": "Date"},
            "cites": [{"field": "label", "quotes": [quote]}],
        }]})
    };
    let driver = Driver::new([
        with(None),
        with(Some(json!({"label": 3}))),
        with(Some(json!({"label": "Date"}))),
        citing("a time"),
        citing("a date"),
        give_up(),
    ]);
    let agent = Agent::new(Arc::new(DatePage::default()), supporting(), driver.clone());
    let options = RunOptions {
        start: Some("https://example.test/".into()),
        limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
        output_schema: Some(Arc::new(model)),
        ..Default::default()
    };
    let result = agent.run("Open the date field and go to the next month.", options).await.expect("a result");
    assert!(driver.told(1).contains("done was refused: it has no data"), "{}", driver.told(1));
    assert!(
        driver.told(2).contains("done was refused") && driver.told(2).contains("Rewrite data"),
        "{}",
        driver.told(2)
    );
    assert!(driver.told(3).contains("data's \"label\" cites no page text"), "{}", driver.told(3));
    // A field citing text no page shows is refused as a claim's quote is: the cite is checked, not taken.
    assert!(driver.told(4).contains("shows \"a time\" word for word"), "{}", driver.told(4));
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(result.data, json!({"label": "Date"}));
    assert!(result.evidence.iter().any(|evidence| evidence.quote.contains("a date")), "{:?}", result.evidence);
}

/// One secret, `pw`, of one character: the letter every notice has in it.
struct LetterSecret;

impl fastbrowse_core::models::SecretResolver for LetterSecret {
    fn available(&self) -> Vec<fastbrowse_core::models::SecretRef> {
        Secret.available()
    }

    fn resolve<'a>(&'a self, name: &'a str, origin: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move { (name == "pw" && origin == "https://example.test").then(|| "e".to_string()) })
    }
}

/// A refused done's own words stay readable under a one-character secret: the schema's error is the caller's text and
/// is masked, but "done was refused" and the instruction to rewrite are code's. The schema holds no `e`: a secret
/// the caller's own text holds refuses the run.
#[tokio::test]
async fn test_a_refused_done_keeps_its_rules_readable_under_a_one_character_secret() {
    let schema = json!({"type": "object", "properties": {"stamp": {"type": "string"}}, "required": ["stamp"]});
    let model = fastbrowse_core::output_schema::output_model(&schema).unwrap();
    let mut turn = done("The field asks for a date.", &["a date"]);
    turn["data"] = json!({"stamp": 3});
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "type_secret", "id": "1", "name": "pw"}]}),
        json!({"next": "", "actions": [turn]}),
        give_up(),
    ]);
    let agent = Agent::new(Arc::new(DatePage::default()), supporting(), driver.clone())
        .with_secrets(Some(Arc::new(LetterSecret)));
    let options = RunOptions {
        start: Some("https://example.test/".into()),
        limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
        output_schema: Some(Arc::new(model)),
        ..Default::default()
    };
    agent.run("Open the date field and go to the next month.", options).await.expect("a result");
    let told = driver.told(2);
    assert!(told.contains("done was refused: "), "{told}");
    assert!(told.contains(". Rewrite data to fit the schema; a required field no page shows"), "{told}");
    assert!(told.contains("give_up (refused) naming it."), "{told}");
}

/// A property the caller left optional is the driver's to leave out: its null, the strict schema's way to say so, is
/// the property absent. A record that states no value needs no quote, while a value it states still does.
#[tokio::test]
async fn test_an_optional_property_may_be_null_and_a_record_with_no_value_needs_no_cite() {
    let schema = json!({"type": "object", "properties": {"label": {"type": "string"}, "note": {"type": "string"}}});
    let run_record = |data: Value, cites: Value| {
        let schema = schema.clone();
        async move {
            let model = fastbrowse_core::output_schema::output_model(&schema).unwrap();
            let turn = json!({"tool": "done", "answer": [], "numbered": false, "data": data, "cites": cites});
            let driver = Driver::new([json!({"next": "", "actions": [turn]}), give_up()]);
            let agent = Agent::new(Arc::new(DatePage::default()), supporting(), driver.clone());
            let options = RunOptions {
                start: Some("https://example.test/".into()),
                limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
                output_schema: Some(Arc::new(model)),
                ..Default::default()
            };
            agent.run("Open the date field and go to the next month.", options).await.expect("a result")
        }
    };
    let result =
        run_record(json!({"label": "Date", "note": null}), json!([{"field": "label", "quotes": ["a date"]}])).await;
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(result.data, json!({"label": "Date"}));
    let result = run_record(json!({"label": null, "note": null}), json!([])).await;
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(result.data, json!({}));
    let result = run_record(json!({"label": "Date", "note": null}), json!([])).await;
    assert_ne!(result.status, Status::Complete, "a stated value with no quote completed");
}

/// A plan is made on each action doing what it was meant to: after a click on a dialog row out of view failed, the
/// plan's next action pressed OK and submitted the dialog's default row (#1403).
#[tokio::test]
async fn test_a_plan_stops_after_an_action_that_changed_nothing() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "click", "id": "2"}, {"tool": "type", "id": "3", "text": "x"}]}),
        give_up(),
    ]);
    run(page.clone(), driver.clone()).await;
    let acted: Vec<_> = page.acted.lock().unwrap().iter().map(|action| action.target_id.clone()).collect();
    assert_eq!(acted, [Some("main:inline-next".into())], "the typing planned after it never ran");
    let second = driver.told(1);
    assert!(
        second.contains("1 planned action(s) were not run because") && second.contains("changed nothing"),
        "{second}"
    );
}

#[tokio::test]
async fn test_a_plan_stops_once_a_control_it_named_shows_another_record() {
    let page = Arc::new(DatePage { records: true, ..DatePage::default() });
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "click", "id": "2"}, {"tool": "type", "id": "3", "text": "Alice"}]}),
        give_up(),
    ]);
    run(page.clone(), driver.clone()).await;
    let acted: Vec<_> = page.acted.lock().unwrap().iter().map(|action| action.target_id.clone()).collect();
    assert_eq!(acted, [Some("main:inline-next".into())], "the note planned for Alice now belongs to Bob");
    assert!(driver.told(1).contains("Customer Bob"));
}

/// A click that only relabels the button it hit (Add to cart turning to Remove) left the controls the rest of the plan
/// names as they were, and dropping the plan cost a model turn per click.
#[tokio::test]
async fn test_a_plan_survives_a_clicked_button_relabelling_itself() {
    let page = Arc::new(DatePage { relabels: true, ..DatePage::default() });
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "click", "id": "2"}, {"tool": "type", "id": "3", "text": "hello"}]}),
        give_up(),
    ]);
    run(page.clone(), driver.clone()).await;
    let acted: Vec<_> = page.acted.lock().unwrap().iter().map(|action| action.target_id.clone()).collect();
    assert_eq!(acted, [Some("main:inline-next".into()), Some("main:note".into())]);
    assert_eq!(driver.sent.lock().unwrap().len(), 2, "one turn planned both");
}

/// A list entry that relabelled, named again by the plan, may be another entry of a redrawn list.
#[tokio::test]
async fn test_a_plan_stops_when_a_list_entry_it_names_relabelled() {
    let page = Arc::new(DatePage { relabels: true, ..DatePage::default() });
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "click", "id": "2"}, {"tool": "click", "id": "2"}]}),
        give_up(),
    ]);
    run(page.clone(), driver.clone()).await;
    assert_eq!(page.acted.lock().unwrap().len(), 1);
    assert!(driver.told(1).contains("because the page changed"));
}

#[tokio::test]
async fn test_a_plan_keeps_running_while_a_field_takes_text_and_no_control_appears_or_goes() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([
        json!({"next": "", "actions": [
            {"tool": "type", "id": "3", "text": "hello"}, {"tool": "click", "id": "2"}
        ]}),
        give_up(),
    ]);
    run(page.clone(), driver.clone()).await;
    let acted: Vec<_> = page.acted.lock().unwrap().iter().map(|action| action.target_id.clone()).collect();
    assert_eq!(acted, [Some("main:note".into()), Some("main:inline-next".into())]);
    assert_eq!(driver.sent.lock().unwrap().len(), 2, "both actions ran from one turn");
}

/// Progress and effect are two things: a password typed again into a form already submitted once returned the page to
/// a state seen before, which is no progress, and the Submit planned after it was dropped as if the typing had changed
/// nothing, costing the sign-in two turns.
#[tokio::test]
async fn test_a_plan_keeps_running_after_a_fill_that_changed_a_value_but_no_control() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "type", "id": "1", "text": "1 Dec"}]}),
        json!({"next": "", "actions": [
            {"tool": "type", "id": "1", "text": "2 Dec"}, {"tool": "click", "id": "2"}
        ]}),
        give_up(),
    ]);
    run(page.clone(), driver.clone()).await;
    let acted: Vec<_> = page.acted.lock().unwrap().iter().map(|action| action.target_id.clone()).collect();
    assert_eq!(acted, [Some("main:date".into()), Some("main:date".into()), Some("main:inline-next".into())]);
    assert!(!driver.told(2).contains("were not run"), "{}", driver.told(2));
}

/// A note names an action as the driver writes one, not in Rust's debug form.
#[tokio::test]
async fn test_a_dropped_plan_names_the_action_as_the_driver_wrote_it() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "click", "id": "2"}, {"tool": "type", "id": "3", "text": "x"}]}),
        give_up(),
    ]);
    run(page, driver.clone()).await;
    let told = driver.told(1);
    assert!(told.contains(r#"because {"tool":"click","id":"2"} changed nothing"#), "{told}");
}

#[tokio::test]
async fn test_a_done_cites_its_quotes_and_each_found_on_the_page_is_evidence() {
    let page = Arc::new(DatePage::default());
    let driver =
        Driver::new([json!({"next": "", "actions": [done("The field asks for a date.", &["a date"])]}), give_up()]);
    let result = run_with(page, driver.clone(), supporting()).await;
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(driver.sent.lock().unwrap().len(), 1);
    let quotes: Vec<&str> = result.evidence.iter().map(|evidence| evidence.quote.as_str()).collect();
    assert_eq!(quotes, ["a date"]);
}

#[tokio::test]
async fn test_a_done_quoting_words_the_page_does_not_show_is_refused_and_told_back() {
    let page = Arc::new(DatePage::default());
    let driver =
        Driver::new([json!({"next": "", "actions": [done("The page says pick a day.", &["Pick a day"])]}), give_up()]);
    let result = run(page, driver.clone()).await;
    assert_eq!(result.status, Status::Blocked);
    let told = driver.told(1);
    assert!(told.contains(r#"no page shown to you in this run shows "Pick a day" word for word"#), "{told}");
    assert!(told.contains("leave that claim out of the answer"), "{told}");
    assert!(told.contains("a step already carried out has happened and is not repeated to get a quote"), "{told}");
}

/// A driver sent the same refused done 63 times on one page until its time ran out (#1875). Told why and sending it
/// again with nothing done in between, it has no other answer, so the run ends there with what it read. A read is no
/// step, and a step taken in between is a new state to judge the done in.
#[tokio::test]
async fn test_the_same_refused_done_on_the_same_page_ends_the_run_with_what_it_read() {
    let refused = || json!({"next": "", "actions": [done("The page says pick a day.", &["Pick a day"])]});
    let other = json!({"next": "", "actions": [done("The page says choose a day.", &["Choose a day"])]});
    let read =
        json!({"next": "", "actions": [{"tool": "read_text", "page": null, "from": 1, "lines": 1, "find": null}]});
    let step = json!({"next": "", "actions": [{"tool": "click", "id": "2"}]});
    let page = || Arc::new(DatePage::default());

    let turns = [refused(), other.clone(), read, refused()];
    let composition = json!({"claims": [{"text": [{"prose": "It asks for a date."}], "evidence_ids": ["e0"]}]});
    let driver = Arc::new(Driver { composition: Some(composition), ..Arc::into_inner(Driver::new(turns)).unwrap() });
    let result = run(page(), driver).await;
    assert_eq!((result.status, result.retryable), (Status::Error, false), "{:?}", result.error);
    assert_eq!(result.failure_kind.as_deref(), Some("Chat/repeated-done"));
    assert!(result.error.as_deref().is_some_and(|error| error.contains(r#"shows "Pick a day" word for word"#)));
    assert!(result.evidence.iter().any(|evidence| evidence.quote.contains("Pick a date")), "{:?}", result.evidence);

    let driver = Driver::new([refused(), step, refused(), other, give_up()]);
    let result = run(page(), driver).await;
    assert_eq!(result.failure_kind.as_deref(), Some("Chat/give-up"), "{:?}", result.error);
}

/// A screenshot is no step, yet it clears a quote only the picture shows: the same done, then refused for the first time
/// because the site failed, ended the run on a reason the driver was never told.
#[tokio::test]
async fn test_the_same_done_refused_for_a_new_reason_is_told_it_and_the_run_goes_on() {
    let charted = || json!({"next": "", "actions": [done("Week 3 was 12 kg.", &["Week 3: 12 kg"])]});
    let look = json!({"next": "", "actions": [{"tool": "screenshot"}]});
    let page = Arc::new(DatePage { png: true, ..DatePage::default() });
    let driver = Driver::new([charted(), look, charted(), give_up()]);
    let jev = Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("site_failure", 1.0)]));
    let result = run_with(page, driver.clone(), jev).await;
    assert_eq!(result.status, Status::Blocked, "{:?}", result.error);
    assert!(driver.told(1).contains(r#"shows "Week 3: 12 kg" word for word"#), "{}", driver.told(1));
    assert!(driver.told(3).contains("reports that the site failed"), "{}", driver.told(3));
}

/// A repeated done on a page Jev reads as the site's failure ends as that failure, which a caller may retry.
#[tokio::test]
async fn test_a_repeated_done_on_a_page_reporting_the_site_failed_ends_as_the_sites_failure() {
    let turn = || json!({"next": "", "actions": [{"tool": "done"}]});
    let jev = Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("site_failure", 1.0)]));
    let result = run_with(Arc::new(DatePage::default()), Driver::new([turn(), turn()]), jev).await;
    assert_eq!((result.status, result.retryable), (Status::Error, true), "{:?}", result.error);
    assert_eq!(result.failure_kind.as_deref(), Some("SiteFailure/reported"));
}

#[tokio::test]
async fn test_a_fetched_page_the_driver_waits_on_or_names_a_bot_check_on_goes_to_a_browser() {
    for act in [
        json!({"tool": "wait", "seconds": 5}),
        json!({"tool": "give_up", "status": "bot_check", "reason": "Checking your browser..."}),
    ] {
        let page = Arc::new(DatePage { http: true, ..Default::default() });
        let driver = Driver::new([json!({"next": "", "actions": [act]})]);
        let result = run(page, driver).await;
        assert_eq!(result.failure_kind.as_deref(), Some("NeedsBrowser"), "{:?}", result);
    }
}

/// A refusal is the driver's own judgement of the task, not a page that needs its scripts, so no browser run is opened
/// to resume it (BU Bench bu2-008).
#[tokio::test]
async fn test_a_refusal_over_a_fetched_page_ends_the_run_without_a_browser() {
    let page = Arc::new(DatePage { http: true, ..Default::default() });
    let result = run(page, Driver::new([give_up()])).await;
    assert_eq!((result.status, result.failure_kind.as_deref()), (Status::Blocked, Some("Chat/give-up")), "{result:?}");
    assert!(result.wall.is_none(), "{result:?}");
}

/// A sign-in wall is no different: a browser run would resume the same give-up from the conversation it inherits, so
/// the run ends `needs_login` and no browser opens.
#[tokio::test]
async fn test_a_needs_login_give_up_over_a_fetched_page_ends_the_run_without_a_browser() {
    let page = Arc::new(DatePage { http: true, ..Default::default() });
    let login =
        json!({"next": "", "actions": [{"tool": "give_up", "status": "needs_login", "reason": "sign in first"}]});
    let agent = Agent::new(page, Arc::new(ScriptedJev::new(Vec::new())), Driver::new([login]));
    let options = RunOptions { start: Some("https://example.test/".into()), ..Default::default() };
    let result = agent.run("Open the date field.", options).await.unwrap();
    // A handoff to a browser ends as `NeedsBrowser`; the give-up itself is the result.
    assert_eq!(
        (result.status, result.failure_kind.as_deref()),
        (Status::NeedsLogin, Some("Chat/give-up")),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_a_plan_made_on_a_fetched_page_is_told_it_never_ran_once_a_browser_opens() {
    let fetched = Arc::new(DatePage { http: true, ..Default::default() });
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "wait", "seconds": 5}, {"tool": "click", "id": "1"}]}),
        give_up(),
    ]);
    let agent = Agent::new(fetched, Arc::new(ScriptedJev::new(Vec::new())), driver.clone());
    let options = || RunOptions {
        start: Some("https://example.test/".into()),
        limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
        ..Default::default()
    };
    let _ = agent.run("Open the date field.", options()).await;
    let resume = agent.resume().expect("a browser handoff");
    let browser = Agent::new(Arc::new(DatePage::default()), Arc::new(ScriptedJev::new(Vec::new())), driver.clone());
    let result = browser.run("Open the date field.", RunOptions { resume: Some(resume), ..options() }).await.unwrap();
    assert_eq!(result.status, Status::Blocked);
    assert!(driver.told(1).contains("none of your last actions ran"), "{}", driver.told(1));
    assert!(!driver.told(1).contains("page changed"), "{}", driver.told(1));
}

#[tokio::test]
async fn test_the_driver_opens_an_address_it_wrote_itself() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "goto", "url": "https://example.test/item/42"}]}),
        give_up(),
    ]);
    let result = run(page, driver).await;
    assert_ne!(result.failure_kind.as_deref(), Some("Navigate/unsupplied-address"), "{:?}", result.error);
    assert_eq!(result.status, Status::Blocked, "{:?}", result.error);
    assert_eq!(
        result.steps.first().map(|step| step.operation),
        Some(fastbrowse_core::models::Operation::Navigate),
        "{:?}",
        result.steps
    );
}

#[tokio::test]
async fn test_an_address_written_as_a_link_on_the_page_opens_against_its_url() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "goto", "url": "/item/42"}]}), give_up()]);
    let result = run(page.clone(), driver).await;
    assert_eq!(result.status, Status::Blocked, "{:?}", result.error);
    let acted = page.acted.lock().unwrap();
    assert!(acted.iter().any(|action| action.url.as_deref() == Some("https://example.test/item/42")), "{acted:?}");
}

#[tokio::test]
async fn test_an_address_goto_cannot_open_is_told_back_and_the_run_goes_on() {
    let driver =
        Driver::new([json!({"next": "", "actions": [{"tool": "goto", "url": "mailto:a@example.test"}]}), give_up()]);
    let result = run(Arc::new(DatePage::default()), driver.clone()).await;
    assert_eq!(result.error.as_deref().map(|error| error.contains("test over")), Some(true), "{:?}", result.error);
    assert!(driver.told(1).contains("goto opens only an http or https address"), "{}", driver.told(1));
}

#[tokio::test]
async fn test_naming_ids_the_page_lacks_turn_after_turn_ends_the_run_on_its_step_limit() {
    let turns = (0..40).map(|_| json!({"next": "", "actions": [{"tool": "click", "id": "99"}]}));
    let driver = Driver::new(turns);
    let result = run(Arc::new(DatePage::default()), driver.clone()).await;
    assert_eq!(result.status, Status::BudgetExceeded, "{:?}", result.error);
    assert!(driver.sent.lock().unwrap().len() <= 10, "each refused action spends a step");
}

#[tokio::test]
async fn test_an_operation_the_control_does_not_take_is_refused_and_told_back() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "type", "id": "2", "text": "x"}]}), give_up()]);
    run(page.clone(), driver.clone()).await;
    assert!(page.acted.lock().unwrap().is_empty());
    assert!(driver.told(1).contains("does not take fill"), "{}", driver.told(1));
}

/// The first request's messages as JSON bytes, on `page`.
async fn first_request_bytes(page: DatePage) -> i64 {
    let page = Arc::new(page);
    let driver = Driver::new([give_up()]);
    run(page, driver.clone()).await;
    serde_json::to_vec(&driver.sent.lock().unwrap()[0]).unwrap().len() as i64
}

/// A screenshot counted at its base64 length weighed millions of tokens, so one ended a run with a 1.05M-token context
/// `budget_exceeded` (#1767): it is counted at what the provider bills for its pixels.
#[tokio::test]
async fn test_a_screenshot_is_counted_at_the_tokens_its_pixels_cost() {
    let page = Arc::new(DatePage { noise: Some((1568, 922)), ..DatePage::default() });
    let turns = [json!({"next": "", "actions": [{"tool": "screenshot"}]}), give_up()];
    let driver = Arc::new(Driver { context: Some(200_000), ..Arc::into_inner(Driver::new(turns)).unwrap() });
    let result = run(page, driver.clone()).await;
    assert_eq!(result.status, Status::Blocked, "{:?}", result.error);
    let sent = driver.sent.lock().unwrap();
    let image = sent[1].iter().find_map(|message| message.images.first()).expect("the screenshot is attached");
    assert!(image.0.len() > 4_000_000, "the screenshot is as long as a busy page's: {}", image.0.len());
}

/// Each earlier screenshot stayed in the request for the rest of the run, so one more turn past the context could only
/// end it (#1767): the oldest goes first, and the turn it was in says so.
#[tokio::test]
async fn test_an_earlier_screenshot_leaves_the_request_when_the_next_does_not_fit() {
    let page = Arc::new(DatePage { noise: Some((2800, 2800)), ..DatePage::default() });
    let turns = [
        json!({"next": "", "actions": [{"tool": "screenshot"}]}),
        json!({"next": "", "actions": [{"tool": "screenshot"}]}),
        give_up(),
    ];
    // Each screenshot costs 25,501 tokens or more and the rest of the request about 19,000: one fits, two do not.
    let driver = Arc::new(Driver { context: Some(60_000), ..Arc::into_inner(Driver::new(turns)).unwrap() });
    let result = run(page, driver.clone()).await;
    assert_eq!(result.status, Status::Blocked, "{:?}", result.error);
    let sent = driver.sent.lock().unwrap();
    let with_images: Vec<_> = sent[2].iter().filter(|message| !message.images.is_empty()).collect();
    assert_eq!(with_images.len(), 1, "only the latest screenshot is sent");
    assert!(sent[2].last().unwrap().images.len() == 1, "the latest is the turn's own");
    assert!(sent[2].iter().any(|message| message.content.contains("(the screenshot sent with this turn was removed)")));
}

#[tokio::test]
async fn test_a_screenshot_kept_in_the_conversation_is_counted_against_the_models_context() {
    let page = Arc::new(DatePage { png: true, ..DatePage::default() });
    let turns = [
        json!({"next": "", "actions": [{"tool": "screenshot"}]}),
        json!({"next": "", "actions": [{"tool": "wait", "seconds": 0}]}),
        give_up(),
    ];
    let driver = Arc::new(Driver { context: Some(128_000), ..Arc::into_inner(Driver::new(turns)).unwrap() });
    let result = run(page, driver.clone()).await;
    assert_eq!(result.status, Status::Blocked, "{:?}", result.error);
    assert!(!driver.sent.lock().unwrap()[2].iter().all(|message| message.images.is_empty()));
}

/// The driver's screenshot carries the number of each listed control the page could measure, and its notice says so;
/// with none measured, the screenshot goes as taken (#1574).
#[tokio::test]
async fn test_a_screenshot_numbers_the_listed_controls_it_shows() {
    for boxed in [true, false] {
        let page = Arc::new(DatePage { png: true, boxed, ..DatePage::default() });
        let turns = [json!({"next": "", "actions": [{"tool": "screenshot"}]}), give_up()];
        let driver = Driver::new(turns);
        run(page, driver.clone()).await;
        let told = driver.told(1);
        assert_eq!(told.contains("its number drawn in a magenta tag"), boxed, "{told}");
        let sent = driver.sent.lock().unwrap();
        let image = sent[1].iter().find_map(|message| message.images.first()).expect("the screenshot is attached");
        let png = image::load_from_memory(&image.0).unwrap().to_rgba8();
        let tagged = png.pixels().any(|pixel| *pixel == image::Rgba([255, 0, 255, 255]));
        assert_eq!(tagged, boxed);
    }
}

/// Boxes read before the picture and again after it must agree to be drawn: a layout that shifts between the two sends
/// the picture unnumbered, instead of a number over another control than the one the listing names.
#[tokio::test]
async fn test_a_screenshot_draws_no_number_where_the_layout_moved_under_it() {
    let page = Arc::new(DatePage { png: true, boxed: true, shifting: true, ..DatePage::default() });
    let turns = [json!({"next": "", "actions": [{"tool": "screenshot"}]}), give_up()];
    let driver = Driver::new(turns);
    run(page, driver.clone()).await;
    assert!(!driver.told(1).contains("its number drawn in a magenta tag"));
    let sent = driver.sent.lock().unwrap();
    let image = sent[1].iter().find_map(|message| message.images.first()).expect("the screenshot is attached");
    let png = image::load_from_memory(&image.0).unwrap().to_rgba8();
    assert!(!png.pixels().any(|pixel| *pixel == image::Rgba([255, 0, 255, 255])));
}

/// Cut to its title and address at the very next turn, a page was lost to a driver walking a list of 20, which took
/// later pages for repeats and went back to earlier ones instead of answering (#1871): a page stays as it was shown
/// while the conversation fits, and only then are the oldest named by address, read again by `read_text`.
#[tokio::test]
async fn test_an_earlier_page_stays_whole_until_the_next_turn_does_not_fit() {
    let offscreen = "comment ".repeat(4000);
    let turns = || {
        [
            json!({"next": "", "actions": [{"tool": "click", "id": "1"}]}),
            json!({"next": "", "actions": [{"tool": "click", "id": "1"}]}),
            give_up(),
        ]
    };
    let page = || Arc::new(DatePage { offscreen: offscreen.clone(), unplaced: true, ..DatePage::default() });
    let driver = Driver::new(turns());
    run(page(), driver.clone()).await;
    let second = {
        let sent = driver.sent.lock().unwrap();
        assert!(sent[2][1].content.contains(&offscreen), "the first page is still whole two turns on");
        assert_eq!(sent[2][1].content, sent[0][1].content, "an earlier turn is sent as it was");
        serde_json::to_vec(&sent[1]).unwrap().len() as i64
    };

    // Two such pages fit beside the rest of the request and three do not.
    let driver = Arc::new(Driver { context: Some(second + 20_000), ..Arc::into_inner(Driver::new(turns())).unwrap() });
    run(page(), driver.clone()).await;
    let sent = driver.sent.lock().unwrap();
    let oldest = sent[2][1].content.as_str();
    assert!(
        !oldest.contains("comment comment")
            && oldest.ends_with(
                "(earlier page \"Pick a date\" at https://example.test/: its text is no longer shown here. read_text with that address reads it again without navigating, whatever page is in front of you)"
            ),
        "{oldest}"
    );
    let kept = sent[2].iter().filter(|message| message.content.contains(&offscreen)).count();
    assert_eq!(kept, 2, "only the oldest page goes, and the page in front of the model stays whole");
}

#[tokio::test]
async fn test_a_page_longer_than_the_models_context_is_shown_without_its_text_outside_the_viewport() {
    let offscreen = "comment ".repeat(4000);
    let first =
        first_request_bytes(DatePage { offscreen: offscreen.clone(), unplaced: true, ..DatePage::default() }).await;
    let page = Arc::new(DatePage { offscreen, unplaced: true, ..DatePage::default() });
    let driver =
        Arc::new(Driver { context: Some(first - 20_000), ..Arc::into_inner(Driver::new([give_up()])).unwrap() });
    run(page, driver.clone()).await;
    let told = driver.told(0);
    assert!(
        !told.contains("comment comment") && told.contains("The controls and text outside the viewport are left out"),
        "{told}"
    );
    assert!(told.contains("Pick a date"), "{told}");
}

#[tokio::test]
async fn test_done_may_quote_a_page_the_driver_was_shown_before_an_action_replaced_it() {
    let page = Arc::new(DatePage { before: Some("Total: $43.18".into()), ..DatePage::default() });
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "click", "id": "1"}]}),
        json!({"next": "", "actions": [done("The total is $43.18.", &["Total: $43.18"])]}),
        give_up(),
    ]);
    let result = run(page, driver.clone()).await;
    assert_eq!(result.status, Status::Complete, "the earlier page's total was refused: {:?}", result.error);
    assert!(result.answer.unwrap_or_default().contains("$43.18"));
}

/// The image can take longer than the reading it is taken beside, and a span around the reading alone left that time
/// in no phase (#1887).
#[tokio::test]
async fn test_the_screenshot_phase_covers_the_capture_of_the_image() {
    let trace = fastbrowse_core::telemetry::Trace::collecting();
    let page = Arc::new(DatePage { png: true, traced: Some(trace.clone()), ..DatePage::default() });
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "screenshot"}]}), give_up()]);
    let agent = Agent::new(page, Arc::new(ScriptedJev::new(Vec::new())), driver).with_trace(trace.clone());
    let options = RunOptions { start: Some("https://example.test/".into()), ..Default::default() };
    agent.run("Say what the page looks like.", options).await.expect("a result");
    let events = trace.events();
    let captured = events.iter().position(|event| event["event"] == "captured").expect("an image was taken");
    let spanned = events.iter().position(|event| event["phase"] == "screenshot").expect("a screenshot phase");
    assert!(captured < spanned, "the phase ended before the image was taken");
}

#[tokio::test]
async fn test_a_done_quoting_a_page_shown_before_traces_what_it_read_there() {
    let page = Arc::new(DatePage { before: Some("Total: $43.18".into()), ..DatePage::default() });
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "click", "id": "1"}]}),
        json!({"next": "", "actions": [done("The total is $43.18.", &["Total: $43.18"])]}),
        give_up(),
        give_up(),
    ]);
    let trace = fastbrowse_core::telemetry::Trace::collecting();
    let agent = Agent::new(page, Arc::new(ScriptedJev::new(Vec::new())), driver).with_trace(trace.clone());
    let options = RunOptions {
        start: Some("https://example.test/".into()),
        limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
        ..Default::default()
    };
    agent.run("Open the date field and go to the next month.", options).await.expect("a result");
    // A replay rebuilds the notes from the trace's reads, so the earlier page's quote must be among them.
    let read = trace.events().into_iter().filter(|event| event["event"] == "read").any(|event| {
        event["facts"].as_array().is_some_and(|facts| facts.iter().any(|fact| fact["text"] == "Total: $43.18"))
    });
    assert!(read, "the quote from the earlier page was not traced as read");
}

#[tokio::test]
async fn test_a_page_whose_controls_outrun_the_models_context_is_shown_without_those_outside_the_viewport() {
    let first = first_request_bytes(DatePage { replies: 2000, ..DatePage::default() }).await;
    let page = Arc::new(DatePage { replies: 2000, ..DatePage::default() });
    let driver =
        Arc::new(Driver { context: Some(first - 20_000), ..Arc::into_inner(Driver::new([give_up()])).unwrap() });
    run(page, driver.clone()).await;
    let told = driver.told(0);
    assert!(!told.contains(r#"link "reply""#) && told.contains("outside the viewport are left out"), "{told}");
    assert!(told.contains(r#"textbox "Date""#), "{told}");
}

#[tokio::test]
async fn test_the_driver_is_told_the_browser_is_solving_a_captcha_on_the_page() {
    let page = Arc::new(DatePage { solving: Some("cloudflare".into()), ..DatePage::default() });
    let driver = Driver::new([give_up()]);
    run(page, driver.clone()).await;
    let told = driver.told(0);
    assert!(told.contains("CAPTCHA solver is working on this page's cloudflare CAPTCHA; wait(seconds)"), "{told}");
}

#[tokio::test]
async fn test_a_fetched_page_longer_than_the_models_context_goes_to_a_browser() {
    let first = first_request_bytes(DatePage { replies: 2000, http: true, ..DatePage::default() }).await;
    let page = Arc::new(DatePage { replies: 2000, http: true, ..DatePage::default() });
    let driver =
        Arc::new(Driver { context: Some(first - 20_000), ..Arc::into_inner(Driver::new([give_up()])).unwrap() });
    let result = run(page, driver.clone()).await;
    assert_eq!(result.failure_kind.as_deref(), Some("NeedsBrowser"), "{result:?}");
    assert!(driver.sent.lock().unwrap().is_empty(), "the page too long for the model was never sent");
}

#[tokio::test]
async fn test_the_browser_a_fetched_page_was_handed_to_is_told_the_task() {
    let first = first_request_bytes(DatePage { replies: 2000, http: true, ..DatePage::default() }).await;
    let fetched = Arc::new(DatePage { replies: 2000, http: true, ..DatePage::default() });
    let driver =
        Arc::new(Driver { context: Some(first - 20_000), ..Arc::into_inner(Driver::new([give_up()])).unwrap() });
    let agent = Agent::new(fetched, Arc::new(ScriptedJev::new(Vec::new())), driver.clone());
    let options = || RunOptions {
        start: Some("https://example.test/".into()),
        limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
        ..Default::default()
    };
    let result = agent.run("Open the date field and go to the next month.", options()).await.expect("a result");
    assert_eq!(result.failure_kind.as_deref(), Some("NeedsBrowser"), "{result:?}");
    let resume = agent.resume().expect("the fetched run hands its state on");
    let browser = Agent::new(Arc::new(DatePage::default()), Arc::new(ScriptedJev::new(Vec::new())), driver.clone());
    browser
        .run("Open the date field and go to the next month.", RunOptions { resume: Some(resume), ..options() })
        .await
        .expect("a result");
    let sent = driver.sent.lock().unwrap();
    assert!(sent[0].iter().any(|message| message.content.contains("<task>\n")), "{:?}", sent[0]);
}

#[tokio::test]
async fn test_the_driver_is_told_a_check_that_bars_one_way_leaves_the_others() {
    let driver = Driver::new([give_up()]);
    run(Arc::new(DatePage::default()), driver.clone()).await;
    let system = driver.sent.lock().unwrap()[0][0].content.to_string();
    assert!(system.contains("a check that bars one way, such as a search, leaves the others"), "{system}");
}

/// A Jev that holds the answer's one claim supported by the quotes it cites.
fn supporting() -> Arc<dyn DecisionClient> {
    Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("claim0", 0.9)]))
}

/// A done whose answer is one claim, `text`, resting on `quotes`.
fn done(text: &str, quotes: &[&str]) -> Value {
    json!({"tool": "done", "answer": [{"text": text, "quotes": quotes, "tally": null, "within": null}], "numbered": false})
}

#[tokio::test]
async fn test_the_answer_the_driver_writes_in_done_is_reviewed_without_a_composer() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [done("The field asks for a date.", &["a date"])]})]);
    let result = run_with(page, driver.clone(), supporting()).await;
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(
        result.answer.as_deref(),
        Some("The field asks for a date. [1](<https://example.test/#:~:text=a%20date>)")
    );
    assert!(driver.composed.lock().unwrap().is_empty(), "a composer was asked to write the answer again");
}

#[tokio::test]
async fn test_a_tally_whose_value_the_claim_text_does_not_write_is_refused_and_told_back() {
    let page = Arc::new(DatePage::default());
    let tally = json!({"op": "count", "of": "date", "scope": null, "field": null, "rank": null, "by": null,
        "group": null, "written": "3"});
    let claim = json!({"text": "The page asks for one date.", "quotes": ["a date"], "tally": tally, "within": null});
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "done", "answer": [claim], "numbered": false}]}),
        give_up(),
    ]);
    run(page, driver.clone()).await;
    let told = driver.told(1);
    assert!(told.contains(r#"written value "3" must appear exactly once in its text"#), "{told}");
}

/// The scripted Jev, except that it judges every claim or data field it is asked about as needing a tally: `Placing` as
/// naming a record's place among records by a compared value, `Counting` as a number of records counted across those read.
struct Placing(ScriptedJev);
struct Counted(ScriptedJev);

/// Sets the answer to every tally-need question keyed `question:i` to `choice`.
fn judged(evaluation: &mut Evaluation, question: &str, choice: &str) {
    for (key, answer) in &mut evaluation.answers {
        if let (true, Answer::Choice(answer)) = (key.starts_with(&format!("{question}:")), answer) {
            answer.choice = choice.into();
        }
    }
}

impl DecisionClient for Placing {
    fn profile(&self) -> DecisionProfile {
        self.0.profile()
    }

    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a indexmap::IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let mut evaluation = self.0.evaluate(state, questions).await?;
            judged(&mut evaluation, "place", "place");
            Ok(evaluation)
        })
    }
}

impl DecisionClient for Counted {
    fn profile(&self) -> DecisionProfile {
        self.0.profile()
    }

    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a indexmap::IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let mut evaluation = self.0.evaluate(state, questions).await?;
            judged(&mut evaluation, "count", "counted");
            Ok(evaluation)
        })
    }
}

/// An addon's gallery held no images, and the driver answered "The Gallery holds 0 images" with no tally. Refused, it
/// was told only that a count of several records has a tally and that an answer no page's records back can be given up
/// as partial, so it gave the count up as unsupported (#1764). It is now told once that code checks a count only through
/// a tally, and the count written with one completes.
#[tokio::test]
async fn test_a_count_of_none_without_a_tally_is_told_its_tally_and_completes_with_one() {
    let page = "https://quotes.test/page/1/";
    let claim = |tally: Value| {
        json!({"text": "The gallery holds 0 images.", "quotes": ["Quote 1a by Ann"], "pages": [page],
            "tally": tally, "within": null})
    };
    let tally = json!({"op": "count", "of": "gallery image", "scope": null, "field": null, "rank": null,
        "by": null, "group": null, "written": "0"});
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "done", "answer": [claim(Value::Null)], "numbered": false}]}),
        json!({"next": "", "actions": [{"tool": "done", "answer": [claim(tally)], "numbered": false}]}),
        give_up(),
    ]);
    let agent = Agent::new(QuotesPage::new(0), Arc::new(Counted(ScriptedJev::new(Vec::new()))), driver.clone());
    let options = RunOptions {
        start: Some(page.into()),
        limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
        ..Default::default()
    };
    let result = agent.run("How many images does the gallery hold?", options).await.expect("a result");
    let told = driver.told(1);
    assert!(told.contains("'The gallery holds 0 images.'"), "{told}");
    assert!(told.contains("only through a tally, and these have none"), "{told}");
    assert!(!told.contains("partial answer"), "{told}");
    assert_eq!(result.status, Status::Complete, "{:?} {:?}", result.error, result.answer);
    assert!(result.answer.unwrap_or_default().contains("The gallery holds 0 images"));
}

/// The driver answered "the cheapest nonstop is British Airways at $1,087" with no tally, quoting that one flight,
/// while the page listed one at $872: with no tally, nothing compared it with the other records (#1584). Told to flag
/// such a claim itself, it wrote "the cheapest nonstop flight shown" and flagged it as one record's own value (#1789),
/// so Jev judges each claim, and the driver's wording or word does not decide it. The finding only advises: refused for
/// it, a comparison of two quoted dates took a tally over 532 records (#1885).
#[tokio::test]
async fn test_a_claim_jev_judges_names_a_place_across_records_without_a_tally_is_told_once_and_then_stands() {
    let claim =
        json!({"text": "The earliest date shown is a date.", "quotes": ["a date"], "tally": null, "within": null});
    for (jev, advised) in [
        (Arc::new(Placing(ScriptedJev::new(Vec::new()))) as Arc<dyn DecisionClient>, true),
        (Arc::new(ScriptedJev::new(Vec::new())), false),
    ] {
        let done = json!({"next": "", "actions": [{"tool": "done", "answer": [claim.clone()], "numbered": false}]});
        let driver = Driver::new([done.clone(), done]);
        let result = run_with(Arc::new(DatePage::default()), driver.clone(), jev).await;
        if advised {
            let told = driver.told(1);
            assert!(told.contains("done is not refused"), "{told}");
            assert!(told.contains("these have none"), "{told}");
            assert!(told.contains("'The earliest date shown is a date.'"), "{told}");
            // Told it could give up beside a count of none, the driver gave the count up as unsupported (#1764).
            assert!(!told.contains("partial answer"), "{told}");
        }
        assert_eq!(result.status, Status::Complete, "{:?}", result.error);
        assert!(result.answer.unwrap_or_default().contains("The earliest date shown is a date."));
        assert!(driver.composed.lock().unwrap().is_empty(), "a composer was asked to write the answer instead");
    }
}

/// Data cited with no claim has no tally for code to work a place or count out by, so the driver is told of a field Jev
/// judges to name one (#1789), and its data then stands.
#[tokio::test]
async fn test_data_jev_judges_names_a_place_across_records_with_no_claim_is_told_once_and_then_stands() {
    let schema = json!({"type": "object", "properties": {"label": {"type": "string"}}, "required": ["label"]});
    let model = fastbrowse_core::output_schema::output_model(&schema).unwrap();
    let done = json!({"next": "", "actions": [{
        "tool": "done", "answer": [], "numbered": false, "data": {"label": "Date"},
        "cites": [{"field": "label", "quotes": ["a date"]}],
    }]});
    let driver = Driver::new([done.clone(), done]);
    let agent =
        Agent::new(Arc::new(DatePage::default()), Arc::new(Placing(ScriptedJev::new(Vec::new()))), driver.clone());
    let options = RunOptions {
        start: Some("https://example.test/".into()),
        limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
        output_schema: Some(Arc::new(model)),
        ..Default::default()
    };
    let result = agent.run("Open the date field and go to the next month.", options).await.expect("a result");
    let told = driver.told(1);
    assert!(told.contains("done is not refused"), "{told}");
    assert!(told.contains("data's \"label\" names a record's place among records"), "{told}");
    assert!(!told.contains("partial answer"), "{told}");
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(result.data, json!({"label": "Date"}));
}

#[tokio::test]
async fn test_the_driver_is_told_to_name_the_pages_a_count_ranges_over() {
    // Told to quote every record, the driver copied all 26 quotes of a site's top three authors into one reply, and the
    // provider's filter stopped it; code already reads each quoted page whole.
    let driver = Driver::new([give_up()]);
    run(Arc::new(DatePage::default()), driver.clone()).await;
    let system = driver.sent.lock().unwrap()[0][0].content.to_string();
    assert!(
        system.contains(
            "Set pages to the address of every page shown to you that its records are on, including the page of each \
             record a comparison rules out, since code compares only the records of the pages named, and quote no record"
        ),
        "{system}"
    );
}

#[tokio::test]
async fn test_a_drag_reaches_the_page_with_its_drop_target() {
    // With no drag tool, a task that moves a card between board columns had nothing to move it with and ended stuck.
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "drag", "id": "3", "to": "2"}]}), give_up()]);
    run(page.clone(), driver.clone()).await;
    let acted = page.acted.lock().unwrap().clone();
    let drag = acted.iter().find(|action| action.operation == fastbrowse_core::models::Operation::Drag);
    let drag = drag.unwrap_or_else(|| panic!("{acted:?}"));
    assert_eq!(
        (drag.target_id.as_deref(), drag.destination_id.as_deref()),
        (Some("main:note"), Some("main:inline-next"))
    );
}

#[tokio::test]
async fn test_a_drag_onto_a_control_not_on_the_page_names_the_missing_drop_target() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "drag", "id": "3", "to": "99"}]}), give_up()]);
    run(page.clone(), driver.clone()).await;
    let told = driver.told(1);
    assert!(told.contains("there is no control [99]"), "{told}");
}

/// A drag with no drop target on a control not drawn on is the driver's to finish: ended as needs_input, a run asked a
/// person for a target the page had.
#[tokio::test]
async fn test_a_drag_with_no_drop_target_off_a_drawn_surface_is_told_back() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "drag", "id": "3", "to": null}]}), give_up()]);
    let result = run(page.clone(), driver.clone()).await;
    assert_ne!(result.status, Status::NeedsInput, "{:?}", result.error);
    let told = driver.told(1);
    assert!(told.contains("is not drawn on, so a drag needs to"), "{told}");
    assert!(
        page.acted.lock().unwrap().iter().all(|action| action.operation != fastbrowse_core::models::Operation::Drag)
    );
}

#[tokio::test]
async fn test_an_operation_its_control_does_not_list_is_refused_before_the_browser() {
    // Only click, type and select were checked, so a hover on a control that lists none reached the browser.
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "hover", "id": "2"}]}), give_up()]);
    run(page.clone(), driver.clone()).await;
    assert!(page.acted.lock().unwrap().is_empty(), "{:?}", page.acted.lock().unwrap());
    let told = driver.told(1);
    assert!(told.contains("that control does not take hover"), "{told}");
}

#[tokio::test]
async fn test_a_tab_that_is_not_open_is_told_as_missing() {
    // An unchecked tab id reached the browser, which refused it, and the run ended in error.
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "switch_tab", "tab": "9"}]}), give_up()]);
    run(page.clone(), driver.clone()).await;
    assert!(page.acted.lock().unwrap().is_empty(), "{:?}", page.acted.lock().unwrap());
    let told = driver.told(1);
    assert!(told.contains("there is no open tab [9]"), "{told}");
}

/// One secret, `sso`, for an embedded sign-in's origin only.
struct FramedSecret;

impl fastbrowse_core::models::SecretResolver for FramedSecret {
    fn available(&self) -> Vec<fastbrowse_core::models::SecretRef> {
        vec![fastbrowse_core::models::SecretRef { name: "sso".into(), origins: vec!["https://auth.test".into()] }]
    }

    fn resolve<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

#[tokio::test]
async fn test_a_framed_sign_in_from_another_origin_names_its_secrets() {
    // Told only the page's own origin, a run whose sign-in sat in a frame from another site had no secret name to type.
    let page = Arc::new(DatePage { framed: true, ..Default::default() });
    let driver = Driver::new([give_up()]);
    Agent::new(page, Arc::new(ScriptedJev::new(Vec::new())), driver.clone())
        .with_secrets(Some(Arc::new(FramedSecret)))
        .run("Sign in.", RunOptions { start: Some("https://example.test/".into()), ..Default::default() })
        .await
        .expect("a result");
    let told = driver.told(0);
    assert!(told.contains("Secrets you may type on https://auth.test, by name: sso"), "{told}");
}

/// An action planned beside a secret was written before it resolved, so it may carry the value, and the next gate
/// question about it would send it to Jev.
#[tokio::test]
async fn test_an_action_planned_with_the_secret_value_is_not_taken() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([
        json!({"next": "", "actions": [
            {"tool": "type_secret", "id": "3", "name": "pw"},
            {"tool": "type", "id": "3", "text": "hunter2"}
        ]}),
        give_up(),
    ]);
    Agent::new(page.clone(), Arc::new(ScriptedJev::new(Vec::new())), driver)
        .with_secrets(Some(Arc::new(Secret)))
        .run(
            "Sign in with the password.",
            RunOptions { start: Some("https://example.test/".into()), ..Default::default() },
        )
        .await
        .expect("a result");
    let acted = page.acted.lock().unwrap();
    let fills: Vec<_> =
        acted.iter().filter(|action| action.operation == fastbrowse_core::models::Operation::Fill).collect();
    assert_eq!(fills.len(), 1, "{acted:?}");
    assert!(fills[0].secret);
}

#[tokio::test]
async fn test_a_value_shown_before_its_secret_resolved_is_not_sent_again() {
    // Turns are sent whole each time, so a reply that repeated the value before the run typed it carried it on.
    let page = Arc::new(DatePage { offscreen: "Demo password: hunter2".into(), unplaced: true, ..Default::default() });
    let driver = Driver::new([
        json!({"next": "The page shows hunter2", "actions": [{"tool": "type_secret", "id": "1", "name": "pw"}]}),
        give_up(),
    ]);
    Agent::new(page, Arc::new(ScriptedJev::new(Vec::new())), driver.clone())
        .with_secrets(Some(Arc::new(Secret)))
        .run(
            "Sign in with the password.",
            RunOptions { start: Some("https://example.test/".into()), ..Default::default() },
        )
        .await
        .expect("a result");
    let sent = driver.sent.lock().unwrap();
    assert!(sent[0].iter().any(|message| message.content.contains("hunter2")), "{:?}", sent[0]);
    assert!(sent[1].iter().all(|message| !message.content.contains("hunter2")), "{:?}", sent[1]);
    assert!(sent[1].iter().any(|message| message.content.contains("[secret:pw]")), "{:?}", sent[1]);
}

/// Pixels cannot be checked for a value learnt after they were taken, and a screenshot of a page showing a demo
/// password was sent again on every turn after the run typed it as a secret.
#[tokio::test]
async fn test_a_screenshot_taken_before_a_secret_resolved_is_not_sent_again() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "screenshot"}]}),
        json!({"next": "", "actions": [{"tool": "type_secret", "id": "1", "name": "pw"}]}),
        give_up(),
    ]);
    Agent::new(page, Arc::new(ScriptedJev::new(Vec::new())), driver.clone())
        .with_secrets(Some(Arc::new(Secret)))
        .run(
            "Sign in with the password.",
            RunOptions { start: Some("https://example.test/".into()), ..Default::default() },
        )
        .await
        .expect("a result");
    let sent = driver.sent.lock().unwrap();
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(sent[1].iter().any(|message| !message.images.is_empty()), "the screenshot was sent");
    assert!(sent[2].iter().all(|message| message.images.is_empty()), "{:?}", sent[2]);
}

/// Controls behind a modal are not listed, so a modal listing none of its own left the driver nothing to press Escape
/// in. close() presses it, asked about as any key press is.
#[tokio::test]
async fn test_close_presses_escape_on_a_modal_only_once_authorization_allows_it() {
    let modal = || DatePage { modal: Some("Subscribe to our newsletter".into()), ..Default::default() };
    let close = || json!({"next": "", "actions": [{"tool": "close"}]});

    let page = Arc::new(modal());
    let jev = Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("irreversible", 1.0)]));
    let result = run_with(page.clone(), Driver::new([close()]), jev).await;
    assert_eq!(result.status, Status::NeedsInput, "{:?}", result.error);
    assert!(page.acted.lock().unwrap().is_empty(), "{:?}", page.acted.lock().unwrap());

    let page = Arc::new(modal());
    let jev = Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("irreversible", 0.0)]));
    run_with(page.clone(), Driver::new([close(), give_up()]), jev).await;
    let acted = page.acted.lock().unwrap();
    assert_eq!(acted.len(), 1, "{acted:?}");
    assert_eq!((acted[0].operation, acted[0].target_id.as_deref()), (fastbrowse_core::models::Operation::Escape, None));
}

#[tokio::test]
async fn test_close_with_no_modal_open_is_told_back() {
    let page = Arc::new(DatePage::default());
    let driver = Driver::new([json!({"next": "", "actions": [{"tool": "close"}]}), give_up()]);
    run(page.clone(), driver.clone()).await;
    assert!(page.acted.lock().unwrap().is_empty());
    assert!(driver.told(1).contains("close() was refused: no modal is open."), "{}", driver.told(1));
}

/// A list of quotes over three pages, each with its own next-page link, and a page-per-url capture.
struct QuotesPage {
    at: std::sync::atomic::AtomicUsize,
    /// Lines of text each page holds, so a long page can be windowed.
    filler: usize,
    /// The capture also reads an image apart from the text, placed between the page's two blocks.
    image: bool,
    /// The origin of each frame the page holds that the browser could not read.
    frames: Vec<&'static str>,
}

/// The image `QuotesPage::with_image` reads apart from its text, as the capture script writes one.
const THUMBNAIL: &str = r#"Image element DOM metadata: {"alt":"Thumbnail","src":"https://quotes.test/thumb.png","pixels_described":false,"near":null}"#;

impl QuotesPage {
    fn new(filler: usize) -> Arc<QuotesPage> {
        Arc::new(QuotesPage { at: std::sync::atomic::AtomicUsize::new(1), filler, image: false, frames: Vec::new() })
    }

    fn with_image(filler: usize) -> Arc<QuotesPage> {
        Arc::new(QuotesPage { at: std::sync::atomic::AtomicUsize::new(1), filler, image: true, frames: Vec::new() })
    }

    fn with_frames(frames: &[&'static str]) -> Arc<QuotesPage> {
        Arc::new(QuotesPage {
            at: std::sync::atomic::AtomicUsize::new(1),
            filler: 0,
            image: false,
            frames: frames.to_vec(),
        })
    }

    fn page(&self) -> usize {
        self.at.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn text(&self) -> String {
        let n = self.page();
        let mut lines = vec![format!("Quote {n}a by Ann"), format!("Quote {n}b by Bob")];
        lines.extend((0..self.filler).map(|line| format!("Filler line {line} of page {n}")));
        lines.join("\n")
    }
}

impl Page for QuotesPage {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }

    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        let n = self.page();
        let mut controls = vec![json!({"id": "main:about", "frame_id": null, "role": "link", "label": "about",
            "operations": ["click"], "sensitive": false, "offscreen": false, "href": "/about/"})];
        if n < 3 {
            controls.push(json!({"id": "main:next", "frame_id": null, "role": "link", "label": "Next",
                "operations": ["click"], "sensitive": false, "offscreen": false, "next_page": true,
                "href": format!("/page/{}/", n + 1)}));
        }
        controls.push(json!({"id": "main:footer", "frame_id": null, "role": "link", "label": "Terms",
            "operations": ["click"], "sensitive": false, "offscreen": self.filler > 0, "screen": if self.filler > 0 { 60 } else { 0 },
            "href": "/terms/"}));
        let text = self.text();
        let viewport = text.lines().take(3).collect::<Vec<_>>().join("\n");
        let rest = text.lines().skip(3).collect::<Vec<_>>().join("\n");
        let frames = self.frames.clone();
        Box::pin(async move {
            Ok(serde_json::from_value(json!({
                "url": format!("https://quotes.test/page/{n}/"), "title": "Quotes",
                "page_key": format!("k{n}"), "document_key": format!("d{n}"),
                "captured_at": "2026-11-18T00:00:00Z", "viewport_text": viewport, "offscreen_text": rest,
                "tabs": [], "controls": controls, "inaccessible_frames": frames.len(),
                "inaccessible_frame_origins": frames
            }))
            .unwrap())
        })
    }

    fn document_changed<'a>(&'a self, _: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn navigate<'a>(&'a self, url: &'a str, _: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
        let n: usize = url.trim_end_matches('/').rsplit('/').next().and_then(|n| n.parse().ok()).unwrap_or(1);
        self.at.store(n, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
        let (n, text) = (self.page(), self.text());
        // The first three lines are the viewport's, as the observation's `viewport_text` is; the rest is one block.
        let viewport = text.lines().take(3).collect::<Vec<_>>().join("\n").chars().count();
        let total = text.chars().count();
        let mut blocks = vec![json!({"source_id": "p", "frame_id": null, "kind": "paragraph", "start": 0,
            "end": viewport, "in_viewport": true})];
        if total > viewport {
            blocks.push(json!({"source_id": "q", "frame_id": null, "kind": "paragraph", "start": viewport + 1,
                "end": total}));
        }
        let mut text = text;
        if self.image {
            let start = text.chars().count() + 2;
            text = format!("{text}\n\n{THUMBNAIL}");
            blocks.push(json!({"source_id": "i", "frame_id": null, "kind": "observation", "start": start,
                "end": start + THUMBNAIL.chars().count(), "between": {"before": "p", "after": "q"}}));
        }
        Box::pin(async move {
            Ok(serde_json::from_value(json!({
                "url": format!("https://quotes.test/page/{n}/"), "title": "Quotes", "captured_at": "2026-11-18T00:00:00Z",
                "sha256": fastbrowse_core::py::sha256_hex(text.as_bytes()), "text": text,
                "blocks": blocks
            }))
            .unwrap())
        })
    }

    fn act<'a>(&'a self, action: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        let to = action.url.as_deref().and_then(|url| url.trim_end_matches('/').rsplit('/').next()?.parse().ok());
        if let Some(n) = to {
            self.at.store(n, std::sync::atomic::Ordering::SeqCst);
        }
        Box::pin(async move {
            Ok(ActResult {
                outcome: StepOutcome::Executed,
                failure: None,
                page_changed: to.is_some(),
                detail: None,
                moved: false,
                landed: None,
                no_click: false,
            })
        })
    }

    fn redrawn<'a>(&'a self, _: &'a Observation, _: f64, _: Option<&'a str>) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn withhold_frames(&self, _: bool) {}

    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        let n = self.page();
        Box::pin(async move { Ok(format!("https://quotes.test/page/{n}/")) })
    }

    fn response_status(&self) -> BoxFuture<'_, PageResult<Option<i64>>> {
        Box::pin(async { Ok(Some(200)) })
    }

    fn lifecycle_mark(&self) -> u64 {
        0
    }

    fn wait_for_lifecycle(&self, _: u64, _: f64) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

/// The supporting Jev, which also answers a count's questions yes: each quote line is one whole quote.
struct Counting(Arc<dyn DecisionClient>);

impl DecisionClient for Counting {
    fn profile(&self) -> DecisionProfile {
        self.0.profile()
    }

    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a indexmap::IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let mut evaluation = self.0.evaluate(state, questions).await?;
            for (key, question) in questions {
                if let (Question::Noul(noul), Some(Answer::Noul(answer))) = (question, evaluation.answers.get_mut(key))
                    && noul.instructions.contains("exactly one whole")
                {
                    answer.probability = 1.0;
                }
            }
            Ok(evaluation)
        })
    }
}

async fn run_quotes(page: Arc<QuotesPage>, driver: Arc<Driver>, task: &str) -> RunResult {
    let agent = Agent::new(page, Arc::new(Counting(supporting())), driver);
    agent
        .run(
            task,
            RunOptions {
                start: Some("https://quotes.test/page/1/".into()),
                limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
                ..Default::default()
            },
        )
        .await
        .expect("a result")
}

/// A done counting the quotes over `pages`, written as `written` and quoting `quotes`: this capture reads each page as
/// one note, which `Counting` judges one whole quote.
fn count_as(pages: &[&str], written: &str, quotes: &[&str]) -> Value {
    let tally = json!({"op": "count", "of": "quote", "scope": null, "field": null, "rank": null,
        "by": null, "group": null, "written": written});
    let claim = json!({"text": format!("There are {written} quotes on the site."), "quotes": quotes, "pages": pages, "tally": tally, "within": null});
    json!({"next": "", "actions": [{"tool": "done", "answer": [claim], "numbered": false}]})
}

/// Which notes are records is Jev's leaning from each note's text, so code's count only advises: the driver is told it
/// once, and the count it sends again stands as written (#1764).
#[tokio::test]
async fn test_a_count_that_differs_from_codes_is_told_once_and_then_stands() {
    let pages = ["https://quotes.test/page/1/", "https://quotes.test/page/2/", "https://quotes.test/page/3/"];
    let six = || count_as(&pages, "6", &["Quote 1b by Bob"]);
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "goto", "url": "https://quotes.test/page/2/"}]}),
        json!({"next": "", "actions": [{"tool": "goto", "url": "https://quotes.test/page/3/"}]}),
        six(),
        six(),
        give_up(),
    ]);
    let result = run_quotes(QuotesPage::new(0), driver.clone(), "How many quotes are there on the whole site?").await;
    let told = driver.told(3);
    assert!(
        told.contains(
            "done is not refused, and its answer stands. Code checked it and found: Code could not confirm a claim's \
             value: the claim 'There are 6 quotes on the site.' writes '6', while code took these notes for records: \
             'Quote 1a by Ann"
        ),
        "{told}"
    );
    // Told to send its done again as it is, the driver resent a miscount without looking at the page (a list of 11
    // books it counted as 12).
    assert!(
        told.contains(
            "Check each claim named here against the page text you saw, then send done, quoting the passages each \
             claim rests on: as it is where the page bears it out, corrected where it does not."
        ),
        "{told}"
    );
    assert!(!told.contains("done was refused"), "{told}");
    assert_eq!(result.status, Status::Complete, "{:?} {:?}", result.error, result.answer);
    let answer = result.answer.unwrap_or_default();
    assert!(answer.contains("There are 6 quotes on the site. [1]"), "{answer}");
    assert!(!answer.contains("'3'"), "{answer}");
    assert_eq!(result.citations.len(), 1, "{:?}", result.citations);
    assert_eq!(result.citations[0].quote, "Quote 1b by Bob");
}

/// Told its count differed, a driver sent back another wrong one, and with one notice a run nothing checked it: three of
/// 20 runs asked for a site's top three authors shipped a wrong third that way. Changed values are checked again.
#[tokio::test]
async fn test_a_count_changed_after_the_advice_is_checked_again() {
    let page = "https://quotes.test/page/1/";
    let done = |written| count_as(&[page], written, &["Quote 1b by Bob"]);
    let driver = Driver::new([done("6"), done("7"), done("6"), give_up()]);
    let result = run_quotes(QuotesPage::new(0), driver.clone(), "How many quotes are there on the page?").await;
    assert!(driver.told(1).contains("writes '6'"), "{}", driver.told(1));
    assert!(driver.told(2).contains("writes '7'"), "{}", driver.told(2));
    assert_eq!(result.status, Status::Complete, "{:?} {:?}", result.error, result.answer);
    assert!(result.answer.unwrap_or_default().contains("There are 6 quotes"), "values already told of stand");
}

/// A tally claim is told to quote none of its records, so when code takes another count than the driver's, the claim
/// quoting nothing is advised on and not refused (#1764).
#[tokio::test]
async fn test_a_count_quoting_nothing_that_code_disputes_is_advised_not_refused() {
    let page = "https://quotes.test/page/1/";
    let driver = Driver::new([count_as(&[page], "0", &[]), count_as(&[page], "0", &[]), give_up()]);
    let result = run_quotes(QuotesPage::new(0), driver.clone(), "How many quotes by Zed are there?").await;
    let told = driver.told(1);
    assert!(!told.contains("done was refused"), "{told}");
    assert!(told.contains("writes '0', while code took this note for a record: 'Quote 1a by Ann"), "{told}");
    assert_eq!(result.status, Status::Complete, "{:?} {:?}", result.error, result.answer);
    let answer = result.answer.unwrap_or_default();
    assert!(answer.contains("There are 0 quotes"), "{answer}");
}

/// Jev judged an addon header's thumbnail a gallery image from its metadata alone, and the driver, told nothing of
/// where that image sat, copied code's count of 1 over its right count of 0 (#1764). The advice names where each record
/// read apart from the page's text sits on its page, and says code judged it without the page, so the driver's count sent
/// again stands.
#[tokio::test]
async fn test_a_counted_image_is_named_with_its_place_and_the_drivers_zero_stands() {
    let page = "https://quotes.test/page/1/";
    let none = || {
        let tally = json!({"op": "count", "of": "gallery image", "scope": null, "field": null, "rank": null,
            "by": null, "group": null, "written": "0"});
        let claim = json!({"text": "The gallery holds 0 images.", "quotes": ["Filler line 0 of page 1"],
            "pages": [page], "tally": tally, "within": null});
        json!({"next": "", "actions": [{"tool": "done", "answer": [claim], "numbered": false}]})
    };
    let driver = Driver::new([none(), none(), give_up()]);
    let agent = Agent::new(QuotesPage::with_image(4), Arc::new(ImagesCounted(supporting())), driver.clone());
    let options = RunOptions {
        start: Some(page.into()),
        limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
        ..Default::default()
    };
    let result = agent.run("How many images does the gallery hold?", options).await.expect("a result");
    let told = driver.told(1);
    assert!(
        told.contains(&format!(
            "code took this note for a record: {} (an element the page shows between 'Quote 1a by Ann Quote 1b by Bob Filler line 0 of page 1' \
             and 'Filler line 1 of page 1",
            fastbrowse_core::py::text::repr(THUMBNAIL)
        )),
        "{told}"
    );
    assert!(told.contains("where your reading of the page differs, yours is right"), "{told}");
    assert_eq!(result.status, Status::Complete, "{:?} {:?}", result.error, result.answer);
    let answer = result.answer.unwrap_or_default();
    assert!(answer.contains("The gallery holds 0 images"), "{answer}");
}

/// Told only how many of a page's frames went unread, a driver on an addon page with an empty gallery took its 16
/// advert frames for what the gallery might hold and answered that its image count could not be determined (#1764).
/// Each turn names where the unread frames come from, apart from the page's text.
#[tokio::test]
async fn test_the_unread_frames_are_told_by_where_they_come_from() {
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "goto", "url": "https://quotes.test/page/2/"}]}),
        give_up(),
    ]);
    let page = QuotesPage::with_frames(&["https://ads.test", "https://ads.test", ""]);
    run_quotes(page, driver.clone(), "How many images does the gallery hold?").await;
    let line = "(not the page's text: frames of this page whose content was not read, so is not shown: 3, from \
                https://ads.test (2), no address of their own (1))";
    for turn in [0, 1] {
        let told = driver.told(turn);
        assert!(told.contains(line), "{told}");
        assert!(!told.contains("added the text"), "{told}");
    }
}

/// A Jev that takes only the page's image for a record a count counts, as Jev took an addon header's thumbnail for a
/// gallery image (#1764).
struct ImagesCounted(Arc<dyn DecisionClient>);

impl DecisionClient for ImagesCounted {
    fn profile(&self) -> DecisionProfile {
        self.0.profile()
    }

    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a indexmap::IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let mut evaluation = self.0.evaluate(state, questions).await?;
            for (key, question) in questions {
                if let (Question::Noul(noul), Some(Answer::Noul(answer))) = (question, evaluation.answers.get_mut(key))
                    && noul.instructions.contains("exactly one whole")
                {
                    answer.probability = if noul.instructions.contains("Image element") { 1.0 } else { 0.0 };
                }
            }
            Ok(evaluation)
        })
    }
}

/// A refused done is one action that changed nothing: spent as a recovery instead, two refused drafts ended the run
/// `unverified` under the default stall budget before the corrected third one ran.
#[tokio::test]
async fn test_two_refused_dones_stay_under_the_stall_budget_and_the_third_completes() {
    let page = "https://quotes.test/page/1/";
    let driver = Driver::new([
        count_as(&[page], "1", &[]),
        count_as(&[page], "1", &["a quote no page shows"]),
        count_as(&[page], "1", &["Quote 1b by Bob"]),
        give_up(),
    ]);
    let result = run_quotes(QuotesPage::new(0), driver, "How many quotes are there on this page?").await;
    assert_eq!(result.status, Status::Complete, "{:?} {:?}", result.error, result.answer);
    assert!(result.answer.unwrap_or_default().contains("There are 1 quotes"));
}

#[tokio::test]
async fn test_read_text_naming_no_lines_is_refused_as_no_progress() {
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "read_text", "page": null, "from": 5, "lines": 0}]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(told.contains("read_text was refused: it names no lines"), "{told}");
    assert!(!told.contains("lines 5 to 4"), "{told}");
}

#[tokio::test]
async fn test_read_controls_naming_no_controls_is_refused() {
    let driver =
        Driver::new([json!({"next": "", "actions": [{"tool": "read_controls", "from": 1, "count": 0}]}), give_up()]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(told.contains("read_controls was refused"), "{told}");
}

#[tokio::test]
async fn test_read_controls_from_past_the_controls_left_out_is_refused_with_their_range() {
    // An id passed as `from` was refused with only the count, and the driver asked again from another id.
    let driver =
        Driver::new([json!({"next": "", "actions": [{"tool": "read_controls", "from": 110, "count": 5}]}), give_up()]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(
        told.contains(
            "read_controls was refused: from counts the 1 controls further than a screen from the viewport, 1 to 1"
        ),
        "{told}"
    );
}

#[tokio::test]
async fn test_a_read_too_long_for_the_context_is_cut_and_the_driver_told_where_to_resume() {
    let first = {
        let driver = Driver::new([give_up()]);
        run_quotes(QuotesPage::new(3000), driver.clone(), "Read the quotes.").await;
        serde_json::to_vec(&driver.sent.lock().unwrap()[0]).unwrap().len() as i64
    };
    let driver = Arc::new(Driver {
        context: Some(first + 12_000),
        ..Arc::into_inner(Driver::new([
            json!({"next": "", "actions": [{"tool": "read_text", "page": null, "from": 10, "lines": 2500}]}),
            give_up(),
        ]))
        .unwrap()
    });
    run_quotes(QuotesPage::new(3000), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(told.contains("does not fit your context: read it again from the line after the last one shown"), "{told}");
    assert!(told.contains("Filler line 6 of page 1") && !told.contains("Filler line 2000 of page 1"), "{told}");
    // The header names the lines still shown, not the range asked for.
    let header = told.split("read_text shows lines 10 to ").nth(1).expect("the header keeps its first line");
    let last: usize = header.split(" of ").next().unwrap().parse().unwrap();
    let body = header.split_once(":\n").unwrap().1.split("\n(the rest").next().unwrap();
    assert_eq!(last, 10 + body.lines().count() - 1, "{told}");
    assert!(last < 2509, "{told}");
}

#[tokio::test]
async fn test_a_long_page_goes_as_its_window_with_the_rest_named_and_readable() {
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "read_text", "page": null, "from": 40, "lines": 2}]}),
        json!({"next": "", "actions": [{"tool": "read_controls", "from": 1, "count": 5}]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let first = driver.told(0);
    assert!(first.contains("Page text, lines 1 to 6 of 203"), "{first}");
    assert!(first.contains("The last 197 lines are not shown: read_text(null, from, lines, null)"), "{first}");
    assert!(!first.contains("Filler line 100"), "{first}");
    assert!(
        first.contains("1 more controls are further than a screen from the viewport: read_controls(from, count) lists them in reading order, from the `from`th of them (1 to 1)"),
        "{first}"
    );
    assert!(!first.contains("Terms"), "{first}");
    let second = driver.told(1);
    assert!(second.contains("read_text shows lines 40 to 41 of 203 of https://quotes.test/page/1/:\nFiller line 36 of page 1\nFiller line 37"), "{second}");
    let third = driver.told(2);
    assert!(third.contains("read_controls shows controls 1 to 1 of 1") && third.contains("link \"Terms\""), "{third}");
}

/// The trace is what a run is judged on, so it holds what the driver was sent of each page: the text past the viewport
/// and what it read, not the viewport alone.
#[tokio::test]
async fn test_the_trace_holds_the_page_text_and_reads_the_driver_was_sent() {
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "read_text", "page": null, "from": 40, "lines": 2}]}),
        give_up(),
    ]);
    let trace = fastbrowse_core::telemetry::Trace::collecting();
    let agent =
        Agent::new(QuotesPage::new(200), Arc::new(Counting(supporting())), driver.clone()).with_trace(trace.clone());
    let options = RunOptions { start: Some("https://quotes.test/page/1/".into()), ..Default::default() };
    agent.run("Read the quotes.", options).await.expect("a result");
    let events = trace.events();
    let text = |name: &str| -> Vec<String> {
        let named = events.iter().filter(|event| event["event"] == name);
        named.map(|event| event["text"].as_str().unwrap().to_string()).collect()
    };
    let (viewport, shown) = (text("page"), text("shown"));
    assert!(!viewport[0].contains("Filler line 2"), "{viewport:?}");
    assert!(shown[0].contains("Filler line 2") && !shown[0].contains("read_text shows"), "{shown:?}");
    assert!(shown[1].contains("read_text shows lines 40 to 41") && shown[1].contains("Filler line 37"), "{shown:?}");
    for (turn, shown) in shown.iter().enumerate() {
        assert!(driver.told(turn).contains(shown.split("\nread_text shows").next().unwrap()), "{shown}");
    }
}

/// What the driver read stays in the turn it was read in, beside that turn's page: cut at the next turn, the driver
/// was shown none of the About text it had read, read it again, and went back and forth until its steps ran out (#1796).
#[tokio::test]
async fn test_what_the_driver_read_stays_in_later_turns() {
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "read_text", "page": null, "from": 40, "lines": 2}]}),
        json!({"next": "", "actions": [{"tool": "scroll", "id": null, "down": true}]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let sent = driver.sent.lock().unwrap();
    let earlier = sent[2].iter().rev().nth(2).unwrap().content.as_str();
    assert!(
        earlier.contains("Page text, lines 1 to 6 of 203")
            && earlier.contains("read_text shows lines 40 to 41 of 203 of https://quotes.test/page/1/:\nFiller line 36 of page 1\nFiller line 37"),
        "{earlier}"
    );
}

/// `read_text` takes the address of a page shown before and reads it without navigating, which is what the line naming a
/// cut page tells the driver: told less, it went back to a page it had seen to quote it, and switched between two (#1796).
#[tokio::test]
async fn test_an_earlier_page_is_read_by_its_address_without_navigating() {
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "goto", "url": "https://quotes.test/page/2/"}]}),
        json!({"next": "", "actions": [{"tool": "read_text", "page": "https://quotes.test/page/1/", "from": 1, "lines": 2}]}),
        give_up(),
    ]);
    let page = QuotesPage::new(0);
    run_quotes(page.clone(), driver.clone(), "Read the quotes.").await;
    let sent = driver.sent.lock().unwrap();
    let earlier = sent[1].iter().rev().nth(2).unwrap().content.as_str();
    assert!(earlier.contains("Quote 1a by Ann"), "{earlier}");
    let read = sent[2].last().unwrap().content.as_str();
    assert!(read.contains("of https://quotes.test/page/1/:\nQuote 1a by Ann\nQuote 1b by Bob"), "{read}");
    assert_eq!(page.page(), 2, "the page in front stays page 2");
}

/// Kept reads leave the request, oldest first, when the next turn would not fit: each is named so it can be read again,
/// a newer read stays whole, and the page in front of the model keeps its window.
#[tokio::test]
async fn test_an_earlier_read_that_no_longer_fits_is_named_and_a_newer_one_stays() {
    let turns = || {
        [
            json!({"next": "", "actions": [{"tool": "read_text", "page": null, "from": 1, "lines": 2000}]}),
            json!({"next": "", "actions": [{"tool": "read_text", "page": null, "from": 2001, "lines": 2000}]}),
            json!({"next": "", "actions": [{"tool": "scroll", "id": null, "down": true}]}),
            give_up(),
        ]
    };
    // The first read fits its own turn; with the second beside it, the next turn would not.
    let first = {
        let driver = Driver::new(turns());
        run_quotes(QuotesPage::new(4500), driver.clone(), "Read the quotes.").await;
        serde_json::to_vec(&driver.sent.lock().unwrap()[1]).unwrap().len() as i64
    };
    let driver = Arc::new(Driver { context: Some(first + 25_000), ..Arc::into_inner(Driver::new(turns())).unwrap() });
    run_quotes(QuotesPage::new(4500), driver.clone(), "Read the quotes.").await;
    let sent = driver.sent.lock().unwrap();
    let named = "(read_text showed lines 1 to 2000 of 4503 of https://quotes.test/page/1/ here; they are left out to \
                 fit your context: read_text reads them again)";
    let second = sent[2].iter().rev().nth(2).unwrap().content.as_str();
    assert!(second.contains(named) && !second.contains("Filler line 100 of page 1"), "{second}");
    let current = sent[2].last().unwrap().content.as_str();
    assert!(
        current.contains("read_text shows lines 2001 to 4000 of 4503") && !current.contains("does not fit"),
        "{current}"
    );
    assert!(current.contains("Page text, lines 1 to 6 of 4503"), "the page keeps its window: {current}");
    let third = sent[3].iter().rev().nth(2).unwrap().content.as_str();
    assert!(
        third.contains("read_text shows lines 2001 to 4000 of 4503") && third.contains("Filler line 3000 of page 1"),
        "{third}"
    );
}

#[tokio::test]
async fn test_read_text_with_find_lists_the_lines_holding_it_under_their_numbers() {
    let driver = Driver::new([
        json!({"next": "", "actions": [{"tool": "read_text", "page": null, "from": 1, "lines": 3, "find": "FILLER line 15 of"}]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(
        told.contains("read_text shows matches 1 to 1 of 1 of https://quotes.test/page/1/ for \"FILLER line 15 of\""),
        "{told}"
    );
    assert!(told.contains("\n19: Filler line 15 of page 1\n"), "{told}");
}

#[tokio::test]
async fn test_reads_planned_together_are_all_run_and_shown() {
    // Five read_text calls planned in one turn ran as one: the first cleared the rest, which were never told dropped,
    // so a driver comparing prices over six pages never saw four of them and answered from the two it had read.
    let driver = Driver::new([
        json!({"next": "", "actions": [
            {"tool": "read_text", "page": null, "from": 1, "lines": 3, "find": "FILLER line 15 of"},
            {"tool": "read_text", "page": null, "from": 1, "lines": 3, "find": "FILLER line 30 of"},
            {"tool": "read_controls", "from": 1, "count": 5},
        ]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(told.contains("\n19: Filler line 15 of page 1\n"), "{told}");
    assert!(told.contains("\n34: Filler line 30 of page 1\n"), "{told}");
    assert!(told.contains("read_controls shows controls 1 to 1 of 1"), "{told}");
}

#[tokio::test]
async fn test_an_action_planned_behind_a_read_is_dropped_and_the_driver_told() {
    // What follows a read was planned without its result, so it waits for the next turn, and the driver is told.
    let driver = Driver::new([
        json!({"next": "", "actions": [
            {"tool": "read_text", "page": null, "from": 1, "lines": 3, "find": "FILLER line 15 of"},
            {"tool": "scroll", "id": null, "down": true},
        ]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(told.contains("\n19: Filler line 15 of page 1\n"), "{told}");
    assert!(told.contains("1 planned action(s) were not run because"), "{told}");
}

#[tokio::test]
async fn test_every_action_behind_the_leading_reads_is_dropped_and_counted() {
    // [read, scroll, read, done]: the leading read runs; the scroll, the read behind it and the done are three drops.
    let driver = Driver::new([
        json!({"next": "", "actions": [
            {"tool": "read_text", "page": null, "from": 1, "lines": 3, "find": "FILLER line 15 of"},
            {"tool": "scroll", "id": null, "down": true},
            {"tool": "read_text", "page": null, "from": 1, "lines": 3, "find": "FILLER line 30 of"},
            {"tool": "done"},
        ]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(told.contains("\n19: Filler line 15 of page 1\n"), "{told}");
    assert!(!told.contains("Filler line 30 of"), "{told}");
    assert!(told.contains("3 planned action(s) were not run because"), "{told}");
}

#[tokio::test]
async fn test_a_done_planned_behind_reads_is_dropped_and_the_reads_are_shown() {
    let driver = Driver::new([
        json!({"next": "", "actions": [
            {"tool": "read_text", "page": null, "from": 1, "lines": 3, "find": "FILLER line 15 of"},
            {"tool": "read_controls", "from": 1, "count": 5},
            {"tool": "done"},
        ]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(
        told.contains("19: Filler line 15 of page 1") && told.contains("read_controls shows controls 1 to 1 of 1"),
        "{told}"
    );
    assert!(told.contains("1 planned action(s) were not run because"), "{told}");
}

#[tokio::test]
async fn test_a_refused_read_does_not_stop_the_read_after_it() {
    let driver = Driver::new([
        json!({"next": "", "actions": [
            {"tool": "read_text", "page": null, "from": 1, "lines": 0},
            {"tool": "read_text", "page": null, "from": 1, "lines": 3, "find": "FILLER line 15 of"},
        ]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(told.contains("read_text was refused: it names no lines"), "{told}");
    assert!(told.contains("19: Filler line 15 of page 1"), "{told}");
    assert!(!told.contains("planned action(s) were not run"), "{told}");
}

#[tokio::test]
async fn test_a_drop_notice_does_not_say_a_refused_read_showed_text() {
    let driver = Driver::new([
        json!({"next": "", "actions": [
            {"tool": "read_text", "page": null, "from": 1, "lines": 0},
            {"tool": "scroll", "id": null, "down": true},
        ]}),
        give_up(),
    ]);
    run_quotes(QuotesPage::new(200), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(told.contains("read_text was refused"), "{told}");
    assert!(!told.contains("showed their text"), "{told}");
    assert!(told.contains("a refused read shows nothing"), "{told}");
}

#[tokio::test]
async fn test_reads_cut_to_nothing_for_the_context_are_named_so_the_driver_reads_them_again() {
    let first = {
        let driver = Driver::new([give_up()]);
        run_quotes(QuotesPage::new(3000), driver.clone(), "Read the quotes.").await;
        serde_json::to_vec(&driver.sent.lock().unwrap()[0]).unwrap().len() as i64
    };
    let driver = Arc::new(Driver {
        context: Some(first + 12_000),
        ..Arc::into_inner(Driver::new([
            json!({"next": "", "actions": [
                {"tool": "read_text", "page": null, "from": 10, "lines": 2500},
                {"tool": "read_text", "page": null, "from": 2600, "lines": 300},
            ]}),
            give_up(),
        ]))
        .unwrap()
    });
    run_quotes(QuotesPage::new(3000), driver.clone(), "Read the quotes.").await;
    let told = driver.told(1);
    assert!(told.contains("read_text shows no lines of 3003 of https://quotes.test/page/1/: none fit your context; read them again from 2600"), "{told}");
    assert!(told.contains("does not fit your context"), "{told}");
}

#[tokio::test]
async fn test_the_driver_is_told_how_to_read_a_list_and_a_long_page() {
    let driver = Driver::new([give_up()]);
    run(Arc::new(DatePage::default()), driver.clone()).await;
    let system = driver.sent.lock().unwrap()[0][0].content.to_string();
    for told in [
        "read_text(page, from, lines, find) shows lines of a page's text",
        "read_controls(from, count) lists controls further than a screen from the viewport",
        "A long page is shown as its viewport and the screen above and below it",
    ] {
        assert!(system.contains(told), "{told}\n{system}");
    }
}

/// A credential reaches a page only by opening the address the caller wrote. Typed into a field, the masked form of
/// that address stays masked, whatever origin the field is on, so a page cannot get the password typed into it.
#[tokio::test]
async fn test_a_masked_credentialed_address_typed_into_a_field_stays_masked() {
    // The bullets are what the old mapping restored; the marker is what the driver reads in its task.
    let masked = "https://[secret:address_credentials]@crm.test/";
    for typed in [
        "https://\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}@crm.test/",
        masked,
        "https://[secret:address_credentials]@crm.test.evil.example/",
    ] {
        let page = Arc::new(DatePage::default());
        let driver =
            Driver::new([json!({"next": "", "actions": [{"tool": "type", "id": "1", "text": typed}]}), give_up()]);
        let jev = Arc::new(ScriptedJev::new(Vec::new()));
        run_task(page.clone(), driver.clone(), jev, "Open https://ops:K3y9pw@crm.test/ then stop.").await;
        assert!(driver.told(0).contains(masked), "the driver reads the address masked");
        let acted = page.acted.lock().unwrap();
        let fill =
            acted.iter().find(|action| action.operation == fastbrowse_core::models::Operation::Fill).expect("a fill");
        assert_eq!(fill.text.as_deref(), Some(typed));
        assert!(!format!("{acted:?}").contains("K3y9pw"), "the credential reached the browser");
    }
}
