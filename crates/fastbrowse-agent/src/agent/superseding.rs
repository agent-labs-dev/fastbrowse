//! The run's clients, which send nothing for a decision the page redrew under ([`fastbrowse_core::superseding`]), and
//! blank every registered secret and address credential in what they do send.
//!
//! Every Jev and LLM request of a run passes through here, so this is where masking cannot be missed: each request
//! builder masked what it took from the page, and one that took a raw value (a control's value in the history of what
//! was typed, an input's value offered as a source) sent it to the model unmasked (#1381). Masking keeps lengths, so
//! an answer's offsets into what was sent stay valid. Only string values are masked: map keys, question and option
//! keys, and the ids the run keeps (`Redactor::keep`) are code-made, and an answer names them, so a password that is
//! one letter of a key or equal to a control id left a choice that no longer resolved. A name a caller chose is never
//! a key here: it reaches a model as a value under a numbered handle that maps back to it.
//!
//! No image goes out once the run holds an address credential (`Redactor::holds_credentials`): a page can paint its
//! own address on a canvas, and pixels cannot be masked. The agent takes no image then (`Agent::image`); a request
//! that carries one anyway is refused here, so an image path added later cannot send one.

use std::sync::{Arc, Mutex};

use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::{
    BoxQuestion, DecisionClient, DecisionError, DecisionProfile, Evaluation, Images, NoulQuestion, Question,
    ScoreQuestion,
};
use fastbrowse_core::llm::{FaultClass, Generation, LLMClient, LLMError, Message, ResponseSchema, Text};
use fastbrowse_core::models::{CostComponent, JevPurpose, LLMPurpose};
use fastbrowse_core::safety::Redactor;
use fastbrowse_core::superseding::superseded;
use fastbrowse_core::telemetry::Ledger;
use indexmap::IndexMap;
use serde_json::Value;

/// `client` as the run's, masking with `redactor`.
pub(super) fn decisions(client: &Arc<dyn DecisionClient>, redactor: &Arc<Mutex<Redactor>>) -> Arc<dyn DecisionClient> {
    Arc::new(Decisions { client: Arc::clone(client), redactor: Arc::clone(redactor) })
}

/// `client` as the run's, masking with `redactor`.
pub(super) fn generations(client: &Arc<dyn LLMClient>, redactor: &Arc<Mutex<Redactor>>) -> Arc<dyn LLMClient> {
    Arc::new(Generations { client: Arc::clone(client), redactor: Arc::clone(redactor) })
}

/// Why a request carrying an image is refused once the run holds an address credential.
const WITHHELD: &str =
    "an image of the page was sent after the run learnt an address credential, which pixels cannot mask";

fn held(redactor: &Mutex<Redactor>) -> bool {
    redactor.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).holds_credentials()
}

/// The run's decision client, sending nothing for a superseded decision.
struct Decisions {
    client: Arc<dyn DecisionClient>,
    redactor: Arc<Mutex<Redactor>>,
}

impl Decisions {
    fn masked(&self, state: &Value, questions: &IndexMap<String, Question>) -> (Value, IndexMap<String, Question>) {
        let redactor = self.redactor.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut state = state.clone();
        redactor.mask_value(&mut state);
        // What code wrote into a question is the same whatever the secret is, so a one-character secret blanks none of
        // it: only the text a page, the task or a model wrote is masked (#1631).
        let masked = |text: &Text| Text::from(redactor.mask_text(text));
        let question = |question: &Question| match question {
            Question::Choice(choice) => {
                let mut choice = choice.map_criteria(|value, written| {
                    let mut value = value.clone();
                    if !written {
                        redactor.mask_value(&mut value);
                    }
                    value
                });
                choice.instructions = masked(&choice.instructions);
                Question::Choice(choice)
            }
            Question::Noul(noul) => Question::Noul(NoulQuestion {
                instructions: masked(&noul.instructions),
                r#true: noul.r#true.as_ref().map(masked),
                r#false: noul.r#false.as_ref().map(masked),
                ..noul.clone()
            }),
            Question::Score(score) => Question::Score(ScoreQuestion {
                instructions: masked(&score.instructions),
                criteria: score.criteria.iter().map(masked).collect(),
                ..score.clone()
            }),
            Question::Box(boxed) => {
                Question::Box(BoxQuestion { instructions: masked(&boxed.instructions), ..boxed.clone() })
            }
        };
        (state, questions.iter().map(|(key, item)| (key.clone(), question(item))).collect())
    }
}

impl DecisionClient for Decisions {
    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            if superseded() {
                return Err(DecisionError::Superseded);
            }
            let (state, questions) = self.masked(state, questions);
            self.client.evaluate(&state, &questions).await
        })
    }

    fn evaluate_images<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a IndexMap<String, Question>,
        images: &'a Images,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            if superseded() {
                return Err(DecisionError::Superseded);
            }
            if !images.is_empty() && held(&self.redactor) {
                return Err(DecisionError::failed(WITHHELD));
            }
            let (state, questions) = self.masked(state, questions);
            self.client.evaluate_images(&state, &questions, images).await
        })
    }

    fn profile(&self) -> DecisionProfile {
        self.client.profile()
    }

    fn image_tokens(&self, state: &Value, questions: &IndexMap<String, Question>, images: &Images) -> i64 {
        self.client.image_tokens(state, questions, images)
    }

    fn reserves(&self, purpose: JevPurpose) -> Option<CostComponent> {
        self.client.reserves(purpose)
    }
}

/// The run's LLM client, sending nothing for a superseded decision.
struct Generations {
    client: Arc<dyn LLMClient>,
    redactor: Arc<Mutex<Redactor>>,
}

impl LLMClient for Generations {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        Box::pin(async move {
            if superseded() {
                return Err(LLMError::Superseded);
            }
            if messages.iter().any(|message| !message.images.is_empty()) && held(&self.redactor) {
                return Err(LLMError::failed(FaultClass::Request, WITHHELD));
            }
            let messages: Vec<Message> = {
                let redactor = self.redactor.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                messages
                    .iter()
                    .map(|message| Message { content: redactor.mask_text(&message.content).into(), ..message.clone() })
                    .collect()
            };
            self.client.generate_value(purpose, &messages, schema, ledger).await
        })
    }

    fn context_tokens(&self, purpose: LLMPurpose) -> BoxFuture<'_, Option<i64>> {
        self.client.context_tokens(purpose)
    }

    fn image_tokens(&self, purpose: LLMPurpose, width: u64, height: u64) -> u64 {
        self.client.image_tokens(purpose, width, height)
    }
}

#[cfg(test)]
mod tests {
    use fastbrowse_core::decision::ChoiceQuestion;
    use fastbrowse_core::llm::Text;
    use serde_json::json;

    use super::*;

    const CANARY: &str = "Bound4ry9w";

    /// Every request as the provider would be sent it.
    #[derive(Default)]
    struct Sent(Mutex<Vec<String>>);

    impl DecisionClient for Sent {
        fn profile(&self) -> DecisionProfile {
            DecisionProfile::jev()
        }

        fn evaluate<'a>(
            &'a self,
            state: &'a Value,
            questions: &'a IndexMap<String, Question>,
        ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
            self.0.lock().unwrap().push(format!("{state}{}", serde_json::to_string(questions).unwrap()));
            Box::pin(async { Err(DecisionError::Superseded) })
        }

        fn evaluate_images<'a>(
            &'a self,
            state: &'a Value,
            questions: &'a IndexMap<String, Question>,
            _: &'a Images,
        ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
            self.evaluate(state, questions)
        }
    }

    impl LLMClient for Sent {
        fn generate_value<'a>(
            &'a self,
            _: LLMPurpose,
            messages: &'a [Message],
            _: &'a dyn ResponseSchema,
            _: Option<&'a Ledger>,
        ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
            self.0.lock().unwrap().extend(messages.iter().map(|message| message.content.to_string()));
            Box::pin(async { Err(LLMError::Superseded) })
        }
    }

    struct Anything;

    impl ResponseSchema for Anything {
        fn name(&self) -> String {
            "Anything".into()
        }

        fn json_schema(&self) -> Value {
            json!({})
        }

        fn validate_json(&self, text: &str) -> Result<Value, String> {
            serde_json::from_str(text).map_err(|error| error.to_string())
        }
    }

    /// A request builder that takes a raw value (what was typed, an input's value offered as a source) still sends it
    /// masked: the history of typed text and an input's value went to Jev unmasked (#1381).
    #[tokio::test]
    async fn test_a_request_built_from_raw_text_reaches_jev_and_the_llm_masked() {
        let redactor = Arc::new(Mutex::new(Redactor::new()));
        redactor.lock().unwrap().register_address(&format!("https://ops:{CANARY}@shop.test/"));
        let sent = Arc::new(Sent::default());
        let jev = decisions(&(sent.clone() as Arc<dyn DecisionClient>), &redactor);
        let llm = generations(&(sent.clone() as Arc<dyn LLMClient>), &redactor);
        let raw = format!("typed {CANARY} into Password");
        let state = json!({"history": [raw], "sources": {"input:0": raw}});
        let questions = IndexMap::from([(
            "next".to_string(),
            Question::Noul(NoulQuestion::quoting(format!("Was {CANARY} typed?"), Some(&raw), None)),
        )]);
        let _ = jev.evaluate(&state, &questions).await;
        let _ = llm.generate_value(LLMPurpose::Compose, &[Message::user(raw.clone())], &Anything, None).await;
        let sent = sent.0.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent.iter().all(|request| !request.contains(CANARY)), "{sent:?}");
    }

    /// A one-character secret blanks the page's text in a message and leaves the words code wrote in it: a notice's
    /// quoted label is masked, its rules read whole. A message that makes no claim is masked whole, and a secret
    /// running from plain text into code's words is blanked up to their edge (#1623).
    #[tokio::test]
    async fn test_a_request_leaves_what_code_wrote_readable_under_a_one_character_secret() {
        let redactor = Arc::new(Mutex::new(Redactor::new()));
        redactor.lock().unwrap().register("pin", "e", None);
        redactor.lock().unwrap().register("word", "hello", None);
        let sent = Arc::new(Sent::default());
        let llm = generations(&(sent.clone() as Arc<dyn LLMClient>), &redactor);
        let mut built = Text::default().rule("Note: ");
        built.push_plain("click(\"Save\")");
        built.push_rule(" was refused; the page said ");
        built.push_plain("héllo hello, say he");
        built.push_rule("llo");
        let messages = [
            Message::user(built),
            Message::user("done was refused"),
            // A message read back from the wire makes no claim either.
            serde_json::from_str(r#"{"role":"user","content":"see here"}"#).unwrap(),
        ];
        let _ = llm.generate_value(LLMPurpose::Action, &messages, &Anything, None).await;
        let sent = sent.0.lock().unwrap();
        assert_eq!(sent[0], "Note: click(\"Sav•\") was refused; the page said héllo •••••, say ••llo");
        assert_eq!(sent[1], "don• was r•fus•d");
        assert_eq!(sent[2], "s•• h•r•");
    }

    /// A one-character secret blanks the page's text in a Jev question and leaves the words code wrote in it, the
    /// instructions and the answer meanings both (#1631).
    #[tokio::test]
    async fn test_a_question_leaves_what_code_wrote_readable_under_a_one_character_secret() {
        let redactor = Arc::new(Mutex::new(Redactor::new()));
        redactor.lock().unwrap().register("pin", "e", None);
        let sent = Arc::new(Sent::default());
        let jev = decisions(&(sent.clone() as Arc<dyn DecisionClient>), &redactor);
        let instructions = Text::default().rule("The agent is about to click ").quoting("Delete").rule(".");
        let noul = NoulQuestion {
            instructions,
            r#true: Some(Text::default().rule("it is fine")),
            ..NoulQuestion::new("", None, None)
        };
        let questions = IndexMap::from([("ok".to_string(), Question::Noul(noul))]);
        let _ = jev.evaluate(&json!({}), &questions).await;
        let sent = sent.0.lock().unwrap();
        assert!(sent[0].contains("The agent is about to click D•l•t•."), "{sent:?}");
        assert!(sent[0].contains("it is fine"), "{sent:?}");
    }

    /// A one-character secret blanks the page's text in a Choice or Score option and leaves the descriptions code
    /// wrote, whether the question was built with `ChoiceQuestion::written`, noted on, or scored per level (#1631).
    #[tokio::test]
    async fn test_choice_and_score_criteria_code_wrote_stay_readable_under_a_one_character_secret() {
        let redactor = Arc::new(Mutex::new(Redactor::new()));
        redactor.lock().unwrap().register("pin", "e", None);
        let sent = Arc::new(Sent::default());
        let jev = decisions(&(sent.clone() as Arc<dyn DecisionClient>), &redactor);
        let met = fastbrowse_core::safety::met_question(&Text::default().rule("click"), true);
        let mut page = ChoiceQuestion::new("Which?", IndexMap::from([("a".to_string(), json!("Delete"))]));
        page.instructions = Text::default().rule("Which one?");
        let score = ScoreQuestion {
            kind: Default::default(),
            instructions: Text::default().rule("How much?"),
            criteria: vec![Text::default().rule("none of it"), Text::plain("Delete")],
        };
        let questions = IndexMap::from([
            ("met".to_string(), Question::Choice(met)),
            ("page".to_string(), Question::Choice(page)),
            ("score".to_string(), Question::Score(score)),
        ]);
        let _ = jev.evaluate(&json!({}), &questions).await;
        let sent = sent.0.lock().unwrap();
        assert!(
            sent[0].contains("Yes: in the state the page shows, the task says to do this with these values"),
            "{sent:?}"
        );
        assert!(
            sent[0].contains("A covered or stale attempt of the action now being checked does not prevent it."),
            "{sent:?}"
        );
        assert!(sent[0].contains(r#""a":"D•l•t•""#), "{sent:?}");
        assert!(sent[0].contains(r#""none of it","D•l•t•""#), "{sent:?}");
    }

    /// A password that is one letter, or equal to a control id, bulleted the keys and ids an answer names, so the
    /// choice no longer resolved and the run stalled: only values are masked, and kept ids are left whole.
    #[tokio::test]
    async fn test_keys_and_kept_ids_reach_jev_whole_whatever_the_password() {
        for password in ["p", "e1"] {
            let redactor = Arc::new(Mutex::new(Redactor::new()));
            redactor.lock().unwrap().register_address(&format!("https://ops:{password}@shop.test/"));
            redactor.lock().unwrap().keep("e1");
            let sent = Arc::new(Sent::default());
            let jev = decisions(&(sent.clone() as Arc<dyn DecisionClient>), &redactor);
            let state = json!({"page": {"controls": [{"id": "e1", "label": "Open"}]}});
            let criteria = IndexMap::from([("e1".to_string(), json!("the control labelled Open"))]);
            let choice = ChoiceQuestion::new("Which control?", criteria);
            let questions = IndexMap::from([("pick".to_string(), Question::Choice(choice))]);
            let _ = jev.evaluate(&state, &questions).await;
            let sent = sent.0.lock().unwrap();
            assert!(sent[0].contains(r#"{"page":{"controls":[{"id":"e1","#), "{password}: {sent:?}");
            assert!(sent[0].contains(r#""criteria":{"e1":"#), "{password}: {sent:?}");
        }
    }

    /// A page can paint its address, credentials and all, on a canvas: once the run holds one, a request carrying an
    /// image is refused, whichever path built it.
    #[tokio::test]
    async fn test_no_image_reaches_jev_or_the_llm_once_the_run_holds_a_credential() {
        let redactor = Arc::new(Mutex::new(Redactor::new()));
        let sent = Arc::new(Sent::default());
        let jev = decisions(&(sent.clone() as Arc<dyn DecisionClient>), &redactor);
        let llm = generations(&(sent.clone() as Arc<dyn LLMClient>), &redactor);
        let images: Images = IndexMap::from([("page".to_string(), b"png".to_vec())]);
        let message =
            Message { images: vec![fastbrowse_core::models::Bytes(b"png".to_vec())], ..Message::user("Read it") };
        let questions = IndexMap::new();
        let _ = jev.evaluate_images(&json!({}), &questions, &images).await;
        let _ = llm.generate_value(LLMPurpose::ImageRead, std::slice::from_ref(&message), &Anything, None).await;
        assert_eq!(sent.0.lock().unwrap().len(), 2, "refused before any credential");
        redactor.lock().unwrap().register_address(&format!("https://ops:{CANARY}@shop.test/"));
        let refused = jev.evaluate_images(&json!({}), &questions, &images).await.unwrap_err();
        assert!(refused.to_string().contains("pixels cannot mask"), "{refused}");
        let refused = llm.generate_value(LLMPurpose::ImageRead, &[message], &Anything, None).await.unwrap_err();
        assert!(refused.to_string().contains("pixels cannot mask"), "{refused}");
        assert_eq!(sent.0.lock().unwrap().len(), 2, "an image went out");
    }
}
