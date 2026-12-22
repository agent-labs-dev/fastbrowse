# Jev: what Typesafe documents, and what fastbrowse assumes

Jev is fastbrowse's default decision model, not its only one: [other decision models](#other-decision-models) and
[the run's own LLM](#the-runs-own-llm) can take its place.

The Jev contract used by fastbrowse, checked against Typesafe's documentation for Jev 1.13. Every route asks Jev 1.14, which keeps 1.13's limits and price. Jev 1.16 keeps them too and can be pinned, but it is
not the default: it answers a count's membership question wrongly more often.
Anything the documentation does not state is marked **ours**: a fastbrowse choice, tuned on the
evals rather than taken from Typesafe.

## The contract

| | Documented | Where fastbrowse relies on it |
|:--|:--|:--|
| OpenRouter | `POST https://openrouter.ai/api/v1/systemone`, bearer key, TypeSafe request and response shapes, plus `usage.cost` in dollars, `id` and `provider`; bare model ids map to `typesafe/` ([SDK guide](https://openrouter.ai/docs/guides/community/typesafe-sdk)) | `crates/fastbrowse-clients/src/system_one.rs` with base URL `https://openrouter.ai/api`; a supported Jev route, images included, when `OPENROUTER_API_KEY` is set and no direct TypeSafe key is supplied. Not recommended |
| Direct API | `POST https://api.typesafe.ai/v1/systemone`, bearer key, body `{model, state, questions}`; response `{model, answers, usage}` ([API](https://docs.typesafe.ai/api), [OpenAPI](https://api.typesafe.ai/openapi.json)) | `crates/fastbrowse-clients/src/system_one.rs`, selected with `FASTBROWSE_DECISION_SOURCE=typesafe`, or when `TYPESAFE_API_KEY` is set and no source override is supplied. The recommended Jev route |
| Gateway | Model `typesafe-ai/jev` via `https://ai-gateway.vercel.sh/v4/ai/evaluation-model`, body `{state, questions}` ([Gateway](https://vercel.com/docs/ai-gateway/modalities/evaluation), [transport source](https://github.com/vercel/ai/blob/main/packages/gateway/src/gateway-evaluation-model.ts)) | `crates/fastbrowse-clients/src/vercel.rs`, used with `AI_GATEWAY_API_KEY` as a backup for an outage or the last resort when no other Jev key is supplied. A last resort rather than the recommended Jev route, and it receives no Jev image input. `FASTBROWSE_DECISION_BASE_URL` retargets the selected source |
| Yes/no (Noul) | Direct returns `{type: "noul", noul: P(yes)}`; the gateway returns `probability`. Optional `true`/`false` criteria define the boundary ([Noul](https://docs.typesafe.ai/primitives/noul), [v1 migration](https://docs.typesafe.ai/migrating-to-v1)) | `crates/fastbrowse-clients/src/validation.rs` decodes each shape separately |
| Choice | The top `choice`, every option's probability, and a `confidence` ([Choice](https://docs.typesafe.ai/primitives/choice)) | `crates/fastbrowse-agent/src/agent/acting.rs` (authorization), `crates/fastbrowse-agent/src/retrieval/tally.rs` (which record a counted note repeats) |
| Score | Ordered levels, returning a probability-weighted index ([Score](https://docs.typesafe.ai/primitives/score)) | Modelled in `crates/fastbrowse-core/src/decision.rs`, not yet called |
| Options | At most 255 per Choice ([Choice](https://docs.typesafe.ai/primitives/choice)) | `DecisionProfile::jev()` in `crates/fastbrowse-core/src/decision.rs` |
| Tokens | 32k for state plus the largest question, 64k in total; 262k for both on a request with the `TypeSafe-Danger-Zone-Long-Context: true` header ([Models](https://docs.typesafe.ai/models#long-context)). OpenRouter ([Jev](https://openrouter.ai/docs/guides/community/jev)) and AIMLAPI ([Jev 1.14](https://docs.aimlapi.com/api-references/decision-models/typesafe/jev-1.14)) list Jev at 262,144 tokens; the gateway's catalog lists 32,000 | `TokenBudget` (`crates/fastbrowse-core/src/config.rs`) holds the documented 32k and 64k. TypeSafe publishes no tokenizer, so tokens are estimated locally: a Jev request is counted at 1.5 characters a token (**ours**; recorded dense JSON used 1.84), and an LLM prompt at `chars_per_token = 3.0` (**ours**). Direct TypeSafe sends the long-context header on every request, and it, OpenRouter and AIMLAPI fit a Jev request to 262k: the budget scales with the route's context, while an LLM prompt keeps the 32k and 64k budget. A route whose context is scaled that far is fitted at `JEV_LONG_CONTEXT_CHARS_PER_TOKEN`, 1.1 characters a token, so a step's state reaches 288,358 characters rather than the 393,216 that assumed 1.5 (**ours**, measured on 2026-11-11 against Jev 1.14: base64 took 1.19 characters a token and hex 1.34, against 2.05 to 2.28 for dense checkout JSON and 2.14 for a cart summary; a base64 state of 393,216 characters was refused with `max_tokens_exceeded`, the failure in [#959](https://github.com/agent-labs-dev/fastbrowse/issues/959), where 288,358 was answered). The gateway keeps 32k and 64k. A request that does not fit is never sent with parts cut: a gate question on a page too large to ask about refuses the action |
| Rate limits | 1,200 requests a minute and 250k tokens a second on the direct API, subject to change ([Models](https://docs.typesafe.ai/models)); no extra gateway limit on paid tiers ([Gateway limits](https://vercel.com/docs/ai-gateway/rate-limits)) | Retries handle 429 responses; concurrent runs share their provider's limits |
| Errors | 400/401/403/404/422/429/5xx, with 529 for overload; retry with backoff, honouring server retry headers ([Exceptions](https://docs.typesafe.ai/sdk/python/api/exceptions)) | `post_with_retry` retries 408, 429, 500, 502, 503, 504, 520 to 524 and 529 (not the 4xx request errors) and honours `retry-after-ms` and `retry-after`, capped at 10s |
| Price | $0.042 per million input tokens; output is free ([Models](https://docs.typesafe.ai/models), [gateway catalog](https://ai-gateway.vercel.sh/v1/models)) | `DecisionProfile::jev()`, and `CostComponent::Jev` on the ledger |
| Latency | Provider timings do not establish end-to-end run time | The retry budget in `crates/fastbrowse-clients/src/validation.rs` is **ours**; published run timings are on the [benchmark page](https://fastbrowse.ai/benchmarks) |
| Streaming | Gateway evaluation does not stream ([AI SDK evaluation](https://ai-sdk.dev/docs/ai-sdk-core/evaluation)) | Not needed: answers are a few numbers |

## Other decision models

Every limit and price above is Jev's, and fastbrowse reads them from the model's `DecisionProfile`
(`crates/fastbrowse-core/src/decision.rs`) rather than from constants. A model's limits bound every request, including
a caller's own `Config`: the choices the policy offers, the token budget, and the questions per request. Its thresholds apply only when the caller passes no `Config`.

A model fastbrowse has no record of, such as one pinned with `FASTBROWSE_DECISION_MODEL`, gets the tightest limits any
documented System One host sets: 26 options a Choice, 64 questions and 64 KiB a request ([System
One](https://pydantic.dev/docs/ai/models/system-one/)). It has no list price, so a call it does not meter is an
unknown cost, which a dollar limit treats as unaffordable. Its thresholds are Jev's, which no eval has checked against
it, and the run's trace says so with a `decision_unvalidated` event. A Jev release other than 1.13, 1.14 or 1.16 keeps Jev's limits
and price but is unvalidated too.

An OpenRouter pin in `FASTBROWSE_DECISION_MODEL` uses the context, price and image support from the
[OpenRouter Models API](https://openrouter.ai/docs/api/api-reference/models/list-all-models-and-their-properties), including for aliases.
If the catalog is unavailable, fastbrowse uses its checked-in profiles. A model missing from both gets the
unknown profile described above. Question keys go out as `[A-Za-z0-9_-]{1,64}`, the
form Google's and Parallel's decision models require, and the answers come back under the keys fastbrowse asked by.

### Other decision hosts

`FASTBROWSE_DECISION_SOURCE` picks one of these instead of a Jev source. Each is sent only its own key, never
`TYPESAFE_API_KEY`, `OPENROUTER_API_KEY` or `AI_GATEWAY_API_KEY`, and none has a backup: an outage past its
retries ends the run. All but `openai` send System One's body through `crates/fastbrowse-clients/src/system_one.rs`,
AIMLAPI and Perplexity at `/v1/decisions`; `openai`, and `gpt-6-luna` on AIMLAPI, speak OpenAI's Decisions API
through `crates/fastbrowse-clients/src/openai_decisions.rs`.

| Source | Host | Key | Model | Limits |
|:--|:--|:--|:--|:--|
| `telnyx` | `https://api.telnyx.com/v2/ai/typesafe` ([Telnyx](https://developers.telnyx.com/api-reference/decision-models/evaluate-decision-models-typesafe-compatible)) | `TELNYX_API_KEY` | `telnyx/decision-flash`, or `telnyx/decision-pro` | 64 questions a request, 64 options a choice or levels a score; no published price |
| `ollama` | `http://localhost:11434` ([Ollama](https://pydantic.dev/docs/ai/models/system-one/#ollama)) | none, or `FASTBROWSE_DECISION_API_KEY` | `FASTBROWSE_DECISION_MODEL`, such as `nimble` or `tev1` | 26 options, 26 levels, 64 questions and 64 KiB a request |
| `openai` | `https://api.openai.com/v1/decisions` ([Decisions](https://developers.openai.com/api/docs/guides/decisions)) | `OPENAI_API_KEY` | `gpt-6-luna` | 400 questions a request, 2 to 10 levels a score, 255 options a choice; $0.10 per million input tokens, estimated since the response states no cost |
| `perplexity` | `https://api.perplexity.ai/v1/decisions` ([Perplexity](https://docs.perplexity.ai/docs/decisions/quickstart)) | `PERPLEXITY_API_KEY` | `pplx-decider-v1.2`, or `pplx-decider-flash-v1.2` | 128 questions a request, 255 options, 10 levels; $0.02 per million input tokens, $0.01 on flash |
| `aimlapi` | `https://api.aimlapi.com/v1/decisions` ([AIMLAPI](https://docs.aimlapi.com/api-references/decision-models.md)) | `AIMLAPI_API_KEY` | `typesafe/jev-1.14`, or `liquid/d1`, `openai/gpt-6-luna` and later Jev releases | The model's own; AIMLAPI's price is not reported, so every call is an unknown cost |
| `custom` | `FASTBROWSE_DECISION_BASE_URL` | `FASTBROWSE_DECISION_API_KEY`, if it takes one | `FASTBROWSE_DECISION_MODEL` | The profile of a model fastbrowse knows, otherwise the unknown model's |

### The run's own LLM

`FASTBROWSE_DECISION_SOURCE=llm` asks every question the gates put to Jev of the LLM the run drives with, through
`crates/fastbrowse-clients/src/llm_decisions.rs`. A run then needs one model and one key, the LLM's, and with the
`ollama`, `lmstudio` or `vllm` LLM presets ([llm-providers.md](llm-providers.md)) it needs no key at all:

```sh
FASTBROWSE_LLM_PROVIDER=ollama FASTBROWSE_LLM_MODEL=qwen4:35b-a3b FASTBROWSE_DECISION_SOURCE=llm fastbrowse "..."
```

The questions of one request go in one call, under the `decision` LLM purpose, with an answer schema of one property
per question: a yes or no, an option key or a level number, each with the confidence the model states. A chat model
states no calibrated probability, so a yes at confidence c is read as P(yes) = c, a no as 1 - c, and a choice or
score gives its pick c and splits the rest evenly over the other options; a confidence is read within 0.5 and 1, so a
pick the model is unsure of stays its pick. Its limits are Jev's 32k and 64k tokens, with no cap on questions a
request, 255 options a choice and 10 levels a score, and it takes no image, so a box is refused. No threshold was
measured on a chat model, so a run on it reports `decision_unvalidated`. Its calls are LLM calls: they count against
`--max-llm-calls`, not `--max-jev-calls`, and their cost is the LLM's own receipt. `FASTBROWSE_DECISION_MODEL` and
`FASTBROWSE_DECISION_BASE_URL` are refused with this source, since the model and host are the LLM's. The evals' judge
stays on Jev whatever source the agent uses, so two arms are judged alike.

`FASTBROWSE_DECISION_BASE_URL` also retargets every source above but `custom`, which needs it. Jev 1.14 through
AIMLAPI keeps Jev's thresholds, but its calls are priced as unknown. The Decisions API names a yes/no
question a predicate and has no true and false descriptions, so a Noul's are appended to its instructions; a choice
criterion that is an object is sent as its JSON text, and a refused question fails the request. Telnyx answers an oversized body with HTTP
413, which fastbrowse reads as input too large rather than as an outage. Telnyx says its scores are relative
preference rather than calibrated probability, so no Jev threshold is known to hold on it.

## Choosing a provider

Use OpenRouter. It is the recommended route: one `OPENROUTER_API_KEY` serves Jev, images included, and the LLM,
so one account meters and bills a run.

Direct TypeSafe remains available and adds no service between fastbrowse and the model. It takes over when
`TYPESAFE_API_KEY` is the only Jev key; `FASTBROWSE_DECISION_SOURCE=typesafe` picks it beside an OpenRouter key.

The Vercel AI Gateway is a last resort rather than a recommended Jev route. `AI_GATEWAY_API_KEY` alone
serves the LLM and also serves Jev as the last resort; beside a direct or OpenRouter key it adds a Jev backup.

Jev images go to OpenRouter and to TypeSafe's own API. On those routes the questions that find a drawn control on the page are sent the viewport
screenshot: the state names it `viewport_screenshot`, and the request carries the PNG in TypeSafe's
`assets` map with the `TypeSafe-Danger-Zone-Images` header. A screenshot outside TypeSafe's documented
sizes, or one taken while a secret shows as page text, is not sent. A Jev request is fitted to TypeSafe's
32 MiB body limit by its bytes as sent, base64 pictures included, before it goes: past it, recent actions'
cards are left out from the oldest, then targets' cards, then the screenshot, before any text or control is cut. A
request Jev still refuses as too large is asked again without a kind of picture, never with the same ones. The
pictures also take room from the request's text before it is sent: Jev counts each image at two tokens for every
28-pixel tile it covers, rounded up on each side, plus 13, and again for each place the request refers to it
(**ours**, measured on 2026-11-22 against Jev 1.14 through OpenRouter, where TypeSafe publishes no rate: 280x280
added 213 tokens, 560x560 813, 1568x882 3,597). A request with eight cards once fitted its text and was refused
with `max_tokens_exceeded` because nothing counted them ([#1303](https://github.com/agent-labs-dev/fastbrowse/issues/1303)).
When pictures overflow the token budget, fastbrowse drops the screenshot first, then cards, before reducing
text or controls. For non-Jev System One routes, the client counts the image items it sends using the published
rules for Gemini Decisions, Liquid D1 and D1.2, Perplexity Decider and Cloudflare Clef where available. A model
without a published image token rule has no local image token estimate. Billing uses the provider's reported
usage when available.

A control that fills the viewport has no card beside the screenshot, which would show it again; a question sent no
screenshot, as the irreversible-action check is, still gets that card. The gateway and every backup
are asked the rest of the state, without the image or its reference. The LLM's own screenshot path is separate; it is governed by the LLM route, not by
this policy.

A click the hit test refuses, because another element is topmost at every point of the control it tried,
is put to Jev's [Box](https://docs.typesafe.ai/primitives/box) on the same route. Jev is shown the viewport and
the control, and asked whether the control is shown with nothing drawn over it, and where it is. Box always
answers with a box, so the click lands at the box's centre only when both answers clear even odds; otherwise the
click stays refused. The step's irreversible-action check
runs on that click as on any other.

## What Jev is asked

The LLM driver picks every action, so Jev answers only the questions code gates on: whether a click, key chord, file or dialog acceptance is irreversible and whether the task asked for it; which notes are records of a tally and which number in each is its field; and, at done, whether each claim written without a tally names a record's place among records by a compared value, or a count or total worked out across records, which code then refuses until it has a tally. Every address the driver or caller writes is.

A question that decides whether an action is harmless sees only the task and the page's origin: the page's own text is what would argue a harmful action is harmless. The questions for a control that saves a form also state what the run changed in that form, from its own steps: each field it filled, the value the field held before and the value typed, and the control the run clicked to open the form. Only the run's steps since it last opened that form count, so a form a page reuses for another record starts clean. Every question about an action is also told the steps the run has taken, in order, each as its operation and quoted target (a secret's value is never named): a task's word for a step ("confirm the dialog", "save") reaches a button labelled OK or Post only through them, and they are the run's records rather than page text.

At startup, one request asks whether the task names dates, what output it asks for, where its evidence can be seen and how much of a list it covers. Each question reads the task alone, with its supplied inputs. If a provider rejects the batch for its input size, dates are asked separately and output stays a later request.

## Provider failover

Provider selection is **ours**: a supplied `OPENROUTER_API_KEY` is primary for Jev, the recommended route.
Otherwise `TYPESAFE_API_KEY` selects direct TypeSafe. The
LLM uses `FASTBROWSE_LLM_BASE_URL` when it is set, otherwise OpenRouter when keyed, otherwise the gateway.
`AI_GATEWAY_API_KEY` adds a Vercel AI Gateway backup, or serves Jev when neither other key is supplied. `FASTBROWSE_DECISION_SOURCE=openrouter`, `typesafe` or `gateway` overrides the first provider.
OpenRouter and direct TypeSafe use the gateway as backup when keyed; the gateway uses OpenRouter
when keyed, otherwise direct TypeSafe. A selected source without its key is a configuration error.

For Jev, if a retryable HTTP status outlasts the first provider's retry budget, the client repeats the evaluation through the backup
provider and stays there for the rest of the run. A second outage raises; providers never alternate.
Concurrent evaluations already in flight may finish on the first provider.

For Jev, request and authentication errors, malformed answers, transport failures without a final retryable HTTP
status, and cancellation do not switch providers. Without a configured backup, exhausted retries raise an error.
`FASTBROWSE_DECISION_BASE_URL` or an explicit `FASTBROWSE_DECISION_MODEL` disables automatic failover: a backup
must not bypass a proxy or silently replace a pinned model. Default backups use their own public endpoint,
key and model (`jev-1.14` on OpenRouter, `jev-1.14.0` on direct TypeSafe, `typesafe-ai/jev-1.14.0` through the gateway).

For the LLM, an automatically selected OpenRouter route with `AI_GATEWAY_API_KEY` beside it switches to the
gateway when OpenRouter refuses its API key, and stays there for the rest of the run. Other errors do not trigger
this switch. An explicit `FASTBROWSE_LLM_PROVIDER` or `FASTBROWSE_LLM_BASE_URL` disables this automatic backup.

OpenRouter's `usage.cost` and the gateway's reported cost are metered dollars. Missing cost, or $0 with
input tokens, uses Jev's list-price estimate. Direct TypeSafe responses without cost keep that estimate.

The call's time includes both providers. HTTP errors add no charge; unanswered requests that may have been
billed are estimated from the successful answer's input tokens at Jev's input price, without multiplying
the backup's own retries. Cancelled requests without usage retain an input estimate from the
serialized text request length divided by `TokenBudget.chars_per_token`, rounded up, at Jev's input price.
For requests carrying images, TypeSafe publishes no image token estimator. Admission reserves the route's
documented maximum request tokens at its input price. A cancelled dispatched image request retains that
upper bound with `bounded` cost basis and no token count, rather than treating base64 as text tokens.
An unpriced route still reports unknown cost. Answered image requests use the provider's reported tokens.
This is estimated spend, not provider-reported billing; output is free. Cancellation before dispatch adds
no charge. All three routes reach Typesafe, so an outage there can affect all three.

A page-state question (site failure, sign-in wall, drawn-control lookup) encodes controls as a table with `columns` and ordered `rows` when its complete HTTP wire encoding
is shorter than the list of objects. Each control keeps its label,
context, role, value, checked state and selection when present; a null cell means that property is absent.
Text extraction and other lists keep their object representation. Page text, notes and action history keep their existing representation.

`python scripts/jev_state_size.py TRACE.jsonl` measures, by question set, the characters of the state by top-level
field and of the questions by key. It counts recorded HTTP exchanges, including retries. Its `input_tokens` are
provider-reported totals for the state and questions together. Providers do not expose per-part token counts, so the
report does not estimate them. To measure what the current build sends on the fixture tasks, run `just bench replay`
and profile the `logs/*.requests.jsonl` files beside its results. A cassette (`.jsonl`) is accepted too, but it
keeps every exchange ever recorded for its task, including requests the agent has since stopped sending.

## Confidence is not correctness

Typesafe says Jev's probabilities are calibrated: across many answers, frequencies match the stated
probability ([primer](https://docs.typesafe.ai/introduction/machine-learning-primer)). A Choice's `confidence`
summarises how concentrated the distribution is; it is not the chosen option's probability
([Confidence](https://docs.typesafe.ai/confidence)). Noul has no separate confidence: its probability is
the answer.

Every threshold in `crates/fastbrowse-core/src/config.rs` (such as `irreversible_above` 0.50) is **ours**. None is a
Typesafe recommendation. Each is set per question on the evals.

## How the questions are written

Typesafe's guidance ([Primitives](https://docs.typesafe.ai/primitives), [Noul](https://docs.typesafe.ai/primitives/noul),
[Choice](https://docs.typesafe.ai/primitives/choice), [Jev 1.13 jaggedness](https://docs.typesafe.ai/model-jaggedness/jev-1.13)),
and where fastbrowse follows it:

- **Narrow, explicit judgments, with true/false descriptions that match the instruction.** Every Noul
  question in `crates/fastbrowse-agent/src/verification/` and `crates/fastbrowse-core/src/safety.rs` carries both descriptions.
- **Concrete option boundaries, plus an escape option when coverage is incomplete.** The question on
  what a task wants offers `carried_out` beside the kinds of answer, for a task that asks only for something done.
- **Question ids are invisible to the model.** Everything the model needs is in the instruction text.
- **Batch independent questions that share one state; answers cannot see each other.** The policy batches
  the irreversible-action checks.
- **A question about the page states the task itself, and an option describes its own word.** TypeSafe's
  [State](https://docs.typesafe.ai/concepts/state) guidance puts content in the state once, and two cuts to
  repeated question text followed it (#903). Two probes each sent 120 recorded requests in the old and the new
  wording, 10 samples of each: the first with both cuts, the second with the task cut alone. Each cut changed
  Jev's choices for the worse, so neither is in the code:
  - *The task's words offered by id, described once in the state* (5.6% of request characters). In
    mock-book-table, where the Date value ends, Jev chose the word `2027-03-04` in 10 of 10 samples with each
    option describing its word, and the word `confirmed` in 8 of 10 with ids. In mock-iframe-note, where the
    note begins moved from `coffee-restock` in 10 of 10 to `Save` in 6 of 10.
  - *Page questions reading `task` from the state in place of an inline `# Task`* (1.59% of request
    characters). Where the contact-form Message begins moved from word 6 `that` in 7 of 10 samples to word 0
    `Tell` in 10 of 10, which is wrong, and contact-needs-confirmation moved the same way, from 8 of 10 to
    none. The Message source in contact-form moved from `task` in 10 of 10 to `write` in 7 of 10, and a
    mock-shadow-dom field's source from `read` in 7 of 10 to `none` in 10 of 10.

  Jev ties a judgment to the text beside it: a word or a task it has to look up elsewhere in the request is
  linked less reliably. A further cut to this text needs the same probe before it ships.
- **Match state to the question.** An authorization check uses the task and the element it gates. Counts, totals and extremes in a composed answer are worked out in code, never verified by Jev ([below](#where-jev-is-not-used)).

## Where Jev is not used

Typesafe lists the jagged edges of Jev ([Model jaggedness](https://docs.typesafe.ai/model-jaggedness/jev-1.13)). Each
row is a place fastbrowse keeps Jev out:

| Jev's limit | What fastbrowse does instead |
|:--|:--|
| It does not count, and errs more as the list grows | A composed count is one Noul per note read, "does this note hold exactly one record of the kind?", summed in code (`retrieval/tally.rs`). A counted note read from a screenshot or markup is also asked, as a choice, which record on its page it repeats. No question asks Jev whether a stated count holds; told once which notes were counted, the driver's own count stands as its reading of its quotes, marked as not checked |
| It is not a calculator, and numeric representations underperform | A composed total or extreme takes the number Jev picks in each record, and code adds or compares them. No question asks Jev whether the claim around the value holds |
| It does not generate | Prose, answers and table rows are the LLM's |

Asked whether a claim of 10 quotes followed from its 10 cited quotes, Jev answered 0.43 to 0.53, about what it gave
a claim of 9: a count is not a question for Jev.

Tally membership questions about a page's notes are asked beside that page's current notes, so a record's date or
price can be read alongside separate page labels. A note proven to be a whole record is left out of that context,
since it is all its item shows and is judged in a question of its own. A passage inside a longer note of the same
page is left out as well: the passages each done quotes are such notes, and listed there they changed every question on
the page, so no answer the run already held was reused. A membership question uses a cited whole
record as its example when the capture proves one, even when the claim cites a name or heading first. Without
that proof, it keeps the first cited evidence as the example. The provider's input limits still apply: a
question whose page context does not fit is not sent with missing notes, and the claim's tally reports that its page
needs more context than the decision model accepts. A heading or link, or a quote that lies within one link's text such as a
list item that is only a link, is never offered as a whole record that lacks the field, since it only names its record. For a total or extreme, one choice qualifies the record and selects its quoted
numeric field together. A whole record with a missing field remains distinct from a note that is not a record,
and withholds the result after deduplication. A question that asks for a lowest or highest the page states also gets what
the page's controls were set to when the note was read, since a stated extreme covers only what those filters leave in;
settings too large for the provider's input limits are left out of it. Questions narrowing large numeric offers receive the same source
context; code computes the total or ordering. Each requested calculation is worked out
independently, so a count and a maximum can both answer one task even when their record descriptions differ.

## Unused primitives

- **Structured instructions** ([Structure](https://docs.typesafe.ai/primitives/advanced)): `crates/fastbrowse-core/src/decision.rs`
  types instructions as strings. No question passes structured criteria yet.
- **Score** for graded judgments such as relevance.
- **Full Choice distributions** for trying a second-best target, rather than only the top pick
  ([hierarchical classification](https://docs.typesafe.ai/cookbooks/hierarchical_classification)).

No faster Jev tier, cross-request cache or logprob access is documented.
