# LLM providers

The LLM writes a field value the task asks for without stating it word for word, such as a search query, and writes an answer that has to be composed from more than one fact. By default it goes to OpenRouter when `OPENROUTER_API_KEY` is set, otherwise to
the Vercel AI Gateway, and `FASTBROWSE_LLM_BASE_URL` points it at any other OpenAI-compatible chat completions
endpoint instead. `FASTBROWSE_LLM_PROVIDER` names the provider outright and fills in the rest:

```sh
export FASTBROWSE_LLM_PROVIDER=openai
export OPENAI_API_KEY=...
export FASTBROWSE_LLM_MODEL=...      # the model id the provider serves
```

The decision model is chosen separately ([other decision hosts](jev.md#other-decision-hosts)), and
`FASTBROWSE_DECISION_SOURCE=llm` asks this same LLM its questions, so one provider and one key can serve a whole run.

## What each preset sends

Every preset but `openai` and `anthropic` speaks the provider's OpenAI-compatible chat completions API; `anthropic`
speaks the Messages API ([below](#claude-through-the-messages-api)). `openai`, and a model named `openai/...` through
`openrouter`, speak the Responses API: a newer OpenAI model writes commentary and its final answer as separate messages,
the final answer follows the schema, and chat completions joins their text into one string that is not JSON. The
Responses reply keeps them apart, so the final answer is what is read, unless the commentary already holds an answer to
the schema: a model that writes more than one plays on from each as if it had been carried out, so the first is read. The
answers replayed in later turns carry their `final_answer` phase. A preset fixes the address, the variable its key is read
from, how the schema is asked for and where a reasoning effort goes. The table is
[providers.rs](../crates/fastbrowse-clients/src/providers.rs).

| `FASTBROWSE_LLM_PROVIDER` | Address | Key | Schema | Reasoning effort | Default model |
|:--|:--|:--|:--|:--|:--|
| `openrouter` | `https://openrouter.ai/api/v1` (`/responses` for an `openai/...` model), or a proxy in front of it in `FASTBROWSE_LLM_BASE_URL` | `OPENROUTER_API_KEY`; `FASTBROWSE_LLM_API_KEY` for a proxy | strict `json_schema` | `reasoning.effort`: `low` for GPT-6 Luna and Gemini 3.8 Flash, `none` for DeepSeek, otherwise only when set | `openai/gpt-6-luna` |
| `gateway` | `https://ai-gateway.vercel.sh/v1` | `AI_GATEWAY_API_KEY` | strict `json_schema` | `reasoning.effort`: `low` for GPT-6 Luna and Gemini 3.8 Flash, `none` for DeepSeek, otherwise only when set | `openai/gpt-6-luna` |
| `openai` | `https://api.openai.com/v1 (`/responses`)` | `OPENAI_API_KEY` | strict `json_schema` (`text.format`) | `reasoning.effort` | none |
| `anthropic` | `https://api.anthropic.com/v1/messages` | `ANTHROPIC_API_KEY`, as `x-api-key` | structured outputs (`output_config.format`) | `output_config.effort`, only when set | `claude-haiku-5-5`, `claude-haiku-5-5` for field text and shortcuts |
| `gemini` | `https://generativelanguage.googleapis.com/v1beta/openai` | `GEMINI_API_KEY` | strict `json_schema` | `reasoning_effort` | none |
| `groq` | `https://api.groq.com/openai/v1` | `GROQ_API_KEY` | strict `json_schema` | `reasoning_effort` | `openai/gpt-oss-120b` |
| `together` | `https://api.together.ai/v1` | `TOGETHER_API_KEY` | `json_schema`, not strict | not taken | none |
| `mistral` | `https://api.mistral.ai/v1` | `MISTRAL_API_KEY` | `json_schema`, not strict | `reasoning_effort` | none |
| `deepseek` | `https://api.deepseek.com` | `DEEPSEEK_API_KEY` | `json_object`, schema in the prompt | not taken | none |
| `xai` | `https://api.x.ai/v1` | `XAI_API_KEY` | strict `json_schema` | `reasoning_effort` | none |
| `fireworks` | `https://api.fireworks.ai/inference/v1` | `FIREWORKS_API_KEY` | `json_schema`, not strict | not taken | none |
| `azure` | your resource's `/openai/v1`, in `FASTBROWSE_LLM_BASE_URL` | `AZURE_OPENAI_API_KEY`, as `api-key` | strict `json_schema` | `reasoning_effort` | none: name your deployment |
| `ollama` | `http://localhost:11434/v1` | `FASTBROWSE_LLM_API_KEY`, optional | strict `json_schema` | `reasoning_effort` | none |
| `lmstudio` | `http://localhost:1234/v1` | `FASTBROWSE_LLM_API_KEY`, optional | strict `json_schema` | `reasoning.effort` | none |
| `vllm` | `http://localhost:8000/v1` | `FASTBROWSE_LLM_API_KEY`, optional | strict `json_schema` | `reasoning.effort` | none |
| `custom` | `FASTBROWSE_LLM_BASE_URL`, required | `FASTBROWSE_LLM_API_KEY`, optional | strict `json_schema` | `reasoning.effort` | none |

Rules that hold across the table:

- **A key goes to its own provider's host and nowhere else.** A hosted preset reads only its own variable, so
  `OPENAI_API_KEY` is never sent to Groq, and `OPENROUTER_API_KEY` never leaves OpenRouter. A hosted preset refuses
  `FASTBROWSE_LLM_BASE_URL`, since that would carry its key to another address; use `custom` for a proxy, with
  `FASTBROWSE_LLM_API_KEY`. `openrouter` takes one for a proxy in front of OpenRouter: requests go there as they go
  to OpenRouter, provider routing and the Responses API for OpenAI models included, with `FASTBROWSE_LLM_API_KEY` as
  the key. `azure` takes an address only on `.openai.azure.com` or `.services.ai.azure.com` over
  https.
- **A model is named, or the run does not start.** Without a default, the run stops before its first request and
  asks for `FASTBROWSE_LLM_MODEL`: an OpenRouter id sent elsewhere would fail as a 404 on its first call instead.
- **The reasoning effort is sent only when `FASTBROWSE_LLM_REASONING` is set**, except on OpenRouter and the
  gateway, where GPT-6 Luna and Gemini 3.8 Flash default to `low` and DeepSeek to `none`. Anthropic refuses `none`, since Claude
  takes `low`, `medium` or `high`. A provider whose OpenAI-compatible API takes no effort stops the run with a
  configuration error, rather than drop a setting you asked for.
- **`FASTBROWSE_LLM_STRICT` overrides the preset's strictness, and `FASTBROWSE_LLM_EXTRA_BODY` applies to every
  preset but OpenRouter and the gateway.** The extra body may not set a field fastbrowse sends itself, such as
  `reasoning_effort` where the preset sends it, or an output cap: `max_tokens` and `max_completion_tokens` are never
  sent, so no reply is cut short of the model's own maximum. An OpenAI model on the `openai` preset is asked over the
  Responses API, so its extra body takes Responses fields: a Chat Completions field such as `logit_bias` is refused there.
- **Where the schema is in the prompt, it is not enforced.** fastbrowse validates every reply against the schema
  and asks once for a correction, as it does everywhere, so a reply that drifts costs a second call.
- **The gateway does not hold every provider to the schema.** It has no counterpart to OpenRouter's
  `require_parameters`, so a provider that ignores `response_format` still answers. The reply is validated and
  repaired once, as everywhere.
- **Cost comes from what the provider reports.** OpenRouter and the gateway report dollars. A call of theirs that
  reports none, or is cancelled before its reply, is charged at most what its own request could bill: its text and
  its output cap, or the model's context window when that is smaller, at the dearest listed price. A request that
  carries an image keeps the whole window, since an image can bill prompt tokens at a rate no listing publishes. That
  is a true upper bound. Under `--max-dollars`, the first call to each model reads that model's listing before it
  is sent, so a call cancelled at any point can be bounded. The others
  report tokens, so their calls are recorded with tokens and an unknown cost, never zero, and `--max-dollars` stops the
  run after the first such call.
- **A prompt is fitted to the context window the provider lists.** OpenRouter and the gateway list each model's
  window, and a page the reader cannot take whole is read in even chunks that fit it. The other providers list none,
  so a page and its notes go whole, and a prompt past the model's window is the provider's to refuse.

## Claude through the Messages API

Anthropic's OpenAI-compatible endpoint ignores `response_format`, so a schema sent there is not enforced. The
`anthropic` preset uses the Messages API instead, with the schema as structured output, and reads each reply through
the same retries, schema repair, truncation retry and ledger as every other LLM call.

- The key goes in `x-api-key`, with `anthropic-version: 2023-06-01`. System messages become the top-level `system`,
  and screenshots are base64 image blocks.
- Structured outputs refuse some schema keywords with HTTP 400: numeric bounds, string lengths, `minItems` above 1
  and the rest of [the list](https://platform.claude.com/docs/en/build-with-claude/structured-outputs). They are
  left out of the schema sent, and the reply is still validated against the full schema, so a value outside a
  dropped bound is repaired as any other schema miss is.
- Anthropic compiles the schema to a grammar and answers HTTP 400 when that grammar is too large. The driver's schema
  is on Claude Haiku 5.5 and Sonnet 5.5, and fits on Sonnet 5.6. A Claude request refused with a 400 is sent once more
  with the schema stated in the prompt, which later calls with that schema then do from the start. The reply is
  validated and repaired as any other is. OpenRouter and the gateway pass on the same limit and get the same retry.
- The Messages API requires `max_tokens`, so every request sends 128,000, the documented output maximum of the
  current Claude models.
- Claude 5 models think by default, and thinking counts against that maximum, so the effort is always sent: `low`
  unless `FASTBROWSE_LLM_REASONING` says otherwise. `none` is refused, since not every Claude model can have its
  thinking turned off.
- A refusal (`stop_reason: refusal`) is asked once more and then reported as an LLM failure.
- The response reports tokens, cached input included, but no dollars, so the cost is unknown as on the other direct
  providers.

No other provider has a native adapter. Gemini's and xAI's OpenAI-compatible endpoints take a `json_schema`
`response_format`, and Azure OpenAI's v1 API takes the OpenAI request shape at your resource, so those are presets.
Amazon Bedrock is not supported: its Converse API signs each request with AWS Signature Version 4 from the AWS
credential chain, which this client does not carry. Reach Claude on Bedrock through `custom` and a gateway that
holds the AWS credentials, or use `anthropic`.

## Sources

Each preset was checked against the provider's own documentation on 2026-10-28.

- **OpenAI.** [Responses reference](https://developers.openai.com/api/reference/resources/responses/methods/create):
  `https://api.openai.com/v1/responses` with `Authorization: Bearer`, `text.format` of type `json_schema` with
  `strict`, `reasoning.effort`, `store: false`, and `phase` on each assistant input item. The reply's `output` holds
  one message per phase; the `final_answer` message is the answer, or the first message that follows the schema. OpenRouter's
  [Responses API](https://openrouter.ai/docs/api/api-reference/responses/create-a-response) takes the same fields
  plus `provider` and reports `usage.cost`.
- **Anthropic.** [OpenAI SDK compatibility](https://platform.claude.com/docs/en/api/openai-sdk): base URL
  `https://api.anthropic.com/v1/`, `response_format` and `reasoning_effort` are ignored, and the page points to the
  native API's structured outputs for guaranteed schema conformance.
  [Structured outputs](https://platform.claude.com/docs/en/build-with-claude/structured-outputs):
  `output_config.format` of type `json_schema` with no beta header, `additionalProperties: false` on every object,
  the keywords that answer HTTP 400, and `stop_reason` `max_tokens` and `refusal`.
- **Gemini.** [OpenAI compatibility](https://ai.google.dev/gemini-api/docs/openai): base URL
  `https://generativelanguage.googleapis.com/v1beta/openai/`, `Authorization: Bearer` with the Gemini key,
  structured output through `response_format`, and `reasoning_effort` (`none` only on 2.5 models).
- **Groq.** [Structured outputs](https://console.groq.com/docs/structured-outputs) and
  [reasoning](https://console.groq.com/docs/reasoning): `https://api.groq.com/openai/v1` with
  `Authorization: Bearer`, strict `json_schema` on `openai/gpt-oss-20b`, `openai/gpt-oss-120b` and a few others,
  best-effort on the rest, and `reasoning_effort` per model.
- **Together AI.** [JSON mode](https://docs.together.ai/docs/json-mode): `https://api.together.ai/v1/chat/completions`
  with `Authorization: Bearer`, `response_format` of type `json_schema`, no strict flag or effort documented.
- **Mistral.** [Chat completions reference](https://docs.mistral.ai/api/endpoint/chat):
  `https://api.mistral.ai/v1/chat/completions` with `Authorization: Bearer`, `response_format` of type
  `json_schema`, and `reasoning_effort` from `none` to `xhigh`.
- **DeepSeek.** [JSON output](https://api-docs.deepseek.com/guides/json_mode): base URL `https://api.deepseek.com`
  and `response_format` of type `json_object` only, with the word "json" required in the prompt.
- **xAI.** [Structured outputs](https://docs.x.ai/docs/guides/structured-outputs) and
  [reasoning](https://docs.x.ai/docs/guides/reasoning): `https://api.x.ai/v1`, `json_schema` with `strict: true`,
  and `reasoning_effort` on grok-4.5 and later.
- **Fireworks.** [Structured responses](https://docs.fireworks.ai/structured-responses/structured-response-formatting):
  `https://api.fireworks.ai/inference/v1`, `response_format` of type `json_schema`, no strict flag documented.
- **Azure OpenAI.** [v1 API](https://learn.microsoft.com/en-us/azure/ai-foundry/openai/api-version-lifecycle):
  `https://YOUR-RESOURCE-NAME.openai.azure.com/openai/v1/` or `.services.ai.azure.com`, no `api-version`, and an
  `api-key` header for key authentication. The model is your deployment's name.
- **Ollama.** [OpenAI compatibility](https://docs.ollama.com/api/openai-compatibility):
  `http://localhost:11434/v1/`, a key the server ignores, `response_format`, and `reasoning_effort`.
- **LM Studio.** [Structured output](https://lmstudio.ai/docs/developer/openai-compat/structured-output):
  `http://localhost:1234/v1` and `response_format` of type `json_schema`.
- **vLLM.** [Structured outputs](https://docs.vllm.ai/en/latest/features/structured_outputs.html):
  `http://localhost:8000/v1` and `response_format` of type `json_schema`, on by default.
