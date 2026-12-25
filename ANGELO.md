# Angelo's Codex fork

The branch `angelo/rust-v0.180.0-4.0.0` carries the Angelo patches and Wave 1–4C
performance/slim optimizations from `274797d5b3477f087e9d002d4e70c0d02738ff3d`
(`angelo/rust-v0.177.3-3.0.0-perf`) onto
[openai/codex](https://github.com/openai/codex) tag `rust-v0.180.0`.
The previous release branch was `angelo/rust-v0.177.3-3.0.0-perf`.

In addition to carrying all Angelo fork patches and Wave 1–4C optimizations onto
`rust-v0.180.0` (including the slim `codex-angelo` binary and `--no-default-features`
`codex-code-mode-host`), this branch maps `ReasoningEffort::XHigh` and above to
`"xhigh"` in `codex-api`'s Gemini wire for `gemini-4-neon` and `gemini-4-hydrogen`
(clamping to `"high"` on models such as `gemini-4-carbon` that max out at `"high"`),
and adapts the single-pass rollout decoder to upstream 0.180.0's image envelopes.
The toolchain stays at Rust 1.99.1, V8 stays at 152.2.0, `rustls-webpki` stays at
0.103.16, and `webpki-roots` stays at `1.0.12`.

### Earlier changes

Carried to 0.177.3 (`angelo/rust-v0.177.3-2.5.0` and `angelo/rust-v0.177.3-3.0.0-perf`):
all Angelo patches from `4e260c4eff40d2988fe481a414c33b2faf0329a9`, GPT-6.3 Astra in the
bundled catalog, Wave 1–2 Rust hot-path optimizations, and Wave 4C slim `codex-angelo` /
`codex-code-mode-host` builds.

Carried to 0.171: every 0.170 patch. Upstream covers none of them yet (the
checks under "Retiring the fork" all still fail on 0.171). 0.171 changes three
things the patches touch, adapted in "core: carry the fork to rust-v0.171.0":

* Image preparation now carries an `ImagePreparation` context (mode, store,
  analytics, the history item's metadata) and its mode is a struct (unified
  budget, decoder, replay), not an enum. The delivery-proof source record sits
  after upstream's new replay-source record, and code mode's image acceptance
  takes `ImagePreparationMode::for_model`, so it judges a tool picture with the
  same mode preparation uses. Upstream's opt-in `safe_image_decoder` (under
  development, off by default) re-prepares a resumed image from its saved
  original; the proof still names the history item's bytes as the source.
* The HTTP transport records each request's exact wire JSON through
  `stream_request_with_observer`. The Gemini wire gets the same observer, so a
  rollout trace records the Gemini JSON actually sent.
* The toolchain moves from Rust 1.95.0 to 1.99.1 (`rust-toolchain.toml`). V8
  (152.2.0) and `webpki-roots` (1.0.11) are unchanged.

The 0.170 carry (from 0.166) dropped "a turn's provider check reuses an
unchanged config", which upstream #59503 made unnecessary, and added
`turn/start.promptCacheTtl` and the code-mode `image()` detail patch.

The fork carries fourteen patches and will be retired as soon as upstream Codex
ships equivalents. Everything else is upstream code, unchanged. The upstream
`LICENSE` (Apache-2.0) and `NOTICE` apply to the whole tree.

## The patch: `cacheAffinityKey`

The ChatGPT backend reuses a cached prompt prefix by session affinity, not by
identical bytes. A fresh `thread/start` routes its requests by its own thread
ID, so its first request never reuses the prefix a previous thread with the
same startup context already cached.

Since 0.164.0 (openai/codex#55587) codex-core has `PromptCacheKey`
(`SessionDerived`, the default; `Custom(key)`; `Omit`) on `StartThreadOptions`,
inherited by child agents, delegates and guardian reviews. Upstream sends a
custom key only in the request body, does not persist it, and does not expose
it over the app-server protocol. The patch adds the rest:

* `thread/start`, `thread/resume` and `thread/fork` accept an optional,
  experimental `cacheAffinityKey` (1-64 visible ASCII characters, validated
  before the thread is looked up). It becomes `PromptCacheKey::Custom`.
* A root thread with a custom key also sends it as the `session-id` header
  (`ModelClient::responses_session_id`). The ChatGPT backend routes cache
  affinity by the header, so the body key alone does not reach a warm cache:
  measured 2026-10-24 (Sol, a ChatGPT Pro account, a ~33-39k-token static
  prefix, each trial a fresh app-server process and thread), the key in the
  body alone reused the prefix on 1 of 15 first requests, no key on 2 of 15,
  and the key in the body and header on 15 of 15 (99.4-99.6% cached, 79% when
  Codex's startup context changed). The thread ID stays the identity everywhere
  else: the `thread-id` header, `client_metadata`, rollouts and telemetry.
* Durable threads record the key in the rollout's session metadata
  (`SessionMeta.cache_affinity_key`, through `ExtraConfig`, the thread store's
  slot for extra per-thread configuration), so `thread/resume` after a restart
  keeps it without being told. A key passed to `thread/resume` replaces it for
  that session and is not written back.
* An ephemeral fork without a key routes by its parent's recorded key (or, as
  upstream, the parent's ID); a prediction fork of a loaded parent takes the key
  the parent runs on now. A durable fork without a key routes by its own thread
  ID. Subagents, guardian reviews and other internal sessions keep
  upstream's routing and record nothing.
* Without the field, behaviour is unchanged.

Upstream request: [openai/codex#21796](https://github.com/openai/codex/issues/21796).
Upstream does not accept external pull requests (`docs/contributing.md`), so
this fork contributes through that issue.

## The patch: provider request compression

Codex zstd-compresses its Responses request bodies (level 3, every request, no
size threshold) only for the built-in OpenAI provider with ChatGPT auth
(`enable_request_compression`, on by default). A custom provider always sends
plain JSON, even when its endpoint could decode it. Angelo's team route is such
a provider: Codex talks to Angelo's own gateway, which decompresses before
forwarding to OpenAI. Its opening request is about 105 KB of JSON and 28 KB
compressed.

The patch adds an optional provider capability:

```toml
[model_providers.angelo_gateway.capabilities]
request_compression = "zstd"   # or "unsupported"
```

* `"zstd"`: Responses request bodies to this provider are compressed exactly as
  upstream compresses them for its own backend (same encoder, level and
  `Content-Encoding: zstd`), whatever the auth. Set it only for an endpoint
  known to decode zstd.
* `"unsupported"`: never compress, even where upstream would.
* Unset: upstream behaviour, unchanged.

The `enable_request_compression` feature still switches compression off for
every provider. WebSocket transport is unaffected.

## The patch: where an exec cell failed

In code mode the model's JavaScript runs in the separate `codex-code-mode-host`,
which reports a failed cell as the error's `stack` text. A runtime error's stack
names the position (`at exec_main.mjs:3:12`), but a syntax error's is only the
message (`SyntaxError: missing ) after argument list`), so the model has to guess
where its typo is; models were seen re-sending the same typo. The position is
found on this side, from the host's text and the cell's source:

* `codex-code-mode-diagnostics` (new crate) takes the host's error text and the
  cell's source. A runtime error uses its first `exec_main.mjs` frame. A syntax
  error without one is located by parsing the cell with tree-sitter's JavaScript
  grammar (`tree-sitter-javascript` 0.25.0, MIT; the only new crate; codex
  already links tree-sitter for bash and PowerShell): the first ERROR or MISSING
  node, with an unclosed `(`, `[` or `{` named when the parser found one.
* The model then sees, after the host's unchanged text, the line and column, the
  source line (cut around the column when long) and a caret under the column,
  like `node --check`. Line numbers are those of the cell as written (the
  `// @exec:` pragma line counts). An error with no position (a thrown string,
  an early error such as a redeclared binding, which the grammar accepts) is left
  as it was, and a successful cell's output never changes.
* The cell's source is kept per live cell (bounded to 32 cells), so a runtime
  error that arrives through `wait` is located too.
* Since 0.169 (#59973) core's local host bounds each observation itself
  (server-side truncation) and writes the "Script error" text into it. Core
  then appends the location block as one short text item of its own, after the
  host's output, which stays as the host wrote it. With client-side truncation
  (another session provider) the block joins the error text, as before.

Upstream has no equivalent; the position could come from the host itself once
it reports V8's message location.

## The patch: an exec cell waiting on a host tool stays open

In code mode the host yields a still-running cell after its `yield_time_ms`,
and the model then polls it with `wait`. Some dynamic tools are answered by the
app-server client only after a wait of their own (Angelo's parallel-edit status
call waits until a worker finishes; others wait for a job or a person). A yield
while such an answer is outstanding gives the model nothing new and costs it
`wait` requests:
in one measured Angelo parallel-edit run, two of them (6.1 s, about 79k input
tokens); in a direct check, a 45 s host tool cost 4 to 7 model requests instead
of 2.

* The client lists those tools in the config, by the name it declared each
  tool with (in whatever namespace, deferred or not), by the name code mode
  gives it (`scene__render`), or by the identifier the model calls:
  `code_mode_hold_dynamic_tools = ["angelo_workers_status"]` (top level,
  so a Codex without this patch ignores it; `-c` works too). Empty by default:
  nothing changes unless a client lists a tool. Other dynamic tools keep
  yielding, so the model keeps its chance to start other work while they run.
* Core counts each cell's unanswered calls to listed dynamic tools (a guard in
  the nested-call delegate, `host_call_hold.rs`).
* When exec or wait gets a timer yield for a cell with one pending, core waits
  on the cell again instead of returning. It returns when the cell finishes, a
  wait brings new output, the cell yields with no host call pending, the step is
  preempted, a wait fails or the cell is missing, or after 35 minutes (core puts
  no timeout on a dynamic tool call; this sits above the longest wait a client is
  expected to hold a call for). Every wait's output comes back in that one
  result.
* Never held: a yield the script asks for (`yield_control()`, which returns well
  before the yield time), built-in tools (shell, MCP, web search) and cells with
  no host call pending.
* A step steering cannot preempt (instant interrupt off, as Angelo launches) is
  held too: its steers are read at the next model request either way, and a
  yield only hands the model a `wait` poll it may end the turn from instead,
  cancelling the unanswered call. Until this fork commit the hold needed the
  instant-interrupt token, so Angelo 1.0.10's launch (`features.instant_interrupt
  = false`) never held: a script approval card was cancelled 31 s after it
  appeared. An interrupt still ends a hold: it aborts the turn and its cells. Each wait while holding lasts at least 1 s, so a zero yield time does
  not poll in a loop.
* The code-mode host is unchanged by this patch.

Upstream has no equivalent.

## The patch: a listed tool's images always reach the model

In code mode a dynamic tool's result reaches the script as one string, its text
and image data URLs joined by "\n", and only a script that calls `image(url)`
puts a picture in the model's input. Scripts lose pictures: across 2,165
recorded Angelo rollouts, 38 pictures from 36 cells never reached the model,
because `imgs.forEach(image)` throws on the index argument ("image detail must
be a string when provided"), `text(view)` sends the base64 as text (about
10k tokens a picture), or the script read only the JSON. Codex itself dropped
nothing a script gave `image()`.

* The client lists the dynamic tools whose pictures must arrive, matched like
  the hold list (by declared name in any namespace, deferred or not, by code-mode
  name, or by the identifier the model calls):
  `code_mode_forward_dynamic_tool_images = ["angelo_view"]` (top level; empty by
  default, and with no list behaviour is exactly upstream's).
* When a nested call to a listed tool completes, before the script sees the
  result, core keeps the result's images for the cell
  (`core/src/tools/code_mode/tool_images.rs`, bounded to 32 cells and forgotten
  when the cell's dispatch finishes).
* Every `exec` or `wait` response for the cell, a yield or the end, appends the
  kept images the turn has not delivered yet (default detail when the tool gave
  none, then the model's detail rules), before truncation, which keeps images.
  A kept image whose detail image preparation would refuse (`low` on a
  detail-based model) is appended at the default detail, so it still arrives.
* Each turn remembers the SHA-256 of the bytes of every listed tool's picture it
  delivered (`core/src/image_digest.rs`; the exact reference when it is not a
  base64 data URL) and the detail the model got it at. A later `image()` of one
  of them is dropped unless it asks for a higher detail than the model got
  (`original` after `high`, where the model takes `original`), so the model gets
  each picture once and can still zoom in. A script that forwards in the same
  response is unchanged byte for byte; one that forwards after a yield finds the
  picture already on the earlier response, and a script's `image()` of a picture
  any cell still keeps delivers it and drops that cell's copy. Pictures that did
  not come from a listed tool are never touched.
* A script's `image()` counts as the delivery only if image preparation keeps it
  (`image_preparation::prepared_image_detail`, the decision preparation itself
  uses): a copy preparation replaces with a placeholder never reached the model.
* The record lasts while the session's history does: it starts over when
  history is rewritten (compaction, rollback; the history version changes),
  because the rewritten history may no longer hold the pictures, so a later
  `image()` of one reaches the model again.
* Nothing changes for a model without image input.
* In the script's text, the data URL of a delivered picture becomes
  `[image delivered]`; the rest of the text is unchanged byte for byte, and only
  a data URL whose bytes hash to a delivered picture is replaced, so no content
  is lost.
* The code-mode host is unchanged by this patch.

Upstream has no equivalent.

## The patch: proof that a picture reached the model (`turn/modelInputImages`)

Angelo returns pictures from its dynamic tools (renders, viewport captures). In code
mode the model's script decides whether to forward one with `image()`, and a model
request can fail before the provider accepts it, so nothing told Angelo which
pictures the model actually received: it recorded Codex pictures as "unconfirmed",
and the release grader could not grade visual answers on Codex.

* On the first event of each sampling request that shows the provider consumed
  its input (model output: an output item, a text, reasoning or tool-call delta;
  or `response.completed`), core walks that request's input, the exact items
  sent after image preparation and normalisation, and reports the inline images
  no earlier consumed request carried: one `ModelInputImages` event, and the v2
  notification `turn/modelInputImages` (always sent; no opt-in, no experimental
  gate). `response.created` alone is not proof, since `response.failed` (for
  example `context_length_exceeded`) can follow it, so a request that fails
  before any output reports nothing and its retry reports the pictures once
  consumed. A stream that breaks after output began still reports: the input
  was consumed. HTTP and websocket streams share this path
  (`event_shows_input_consumed` in `core/src/model_input_images.rs`, an
  exhaustive match over the stream's event kinds).
* Upstream releases a request's prompt once its stream is set up (openai/codex#57618), so
  core takes the request's image digests right after the request goes out, before the prompt
  is dropped, and keeps only the digests until the input is consumed: no image bytes stay
  alive for this, and a new picture's hash cannot delay the request.
* Each image is named by the SHA-256 of the bytes sent, its item ID, the call ID of
  the tool output carrying it (in code mode, the `exec` call) and its content
  position. An image is reported once per session per carrier (call ID, else item
  ID) and digest; an image that stays in history is not hashed again (digests are
  memoized by carrier, position and a fingerprint of the data URL: its length and
  33 sampled 32-byte windows, the first and last included), so a request with no
  new image costs a walk over its items.
* When Codex re-encodes a picture (resized to the prompt-image limits, or a
  format converted), image preparation remembers the source bytes' SHA-256 for
  the exact bytes it placed in the data URL, keyed by where it placed them
  (thread, carrier, content position) and by the prepared bytes alone (two
  bounded, process-wide tables of 4096 entries each), and the event names it as
  `sourceSha256`, so the picture still matches the bytes the tool returned. Two
  different sources can re-encode to the same bytes (same pixels, different
  metadata), so the placement answers first and the prepared bytes only when one
  source ever produced them; an ambiguous answer is never given. `null` means
  the request carried the received bytes unchanged, that this process did not
  prepare the picture (it was prepared before an app-server restart), or that
  the source is ambiguous (the same prepared bytes from two sources, found where
  preparation did not record it, or at a reused position of a message without an
  item ID).
* With the tool-image delivery patch above, the event lists exactly what entered
  the model's input after its append and dedupe: a picture appended to an `exec`
  or `wait` output is reported under that call's ID, once, and a repeat the turn
  dropped never reaches a request, so it is never reported. Both patches name a
  picture by the same digest (`core/src/image_digest.rs`).
* The event is persisted in the rollout so offline graders can read it. It
  carries hashes only, never image bytes.
* Not reported: images sent as file references (`file_id`; the app-server's
  attachment store keeps images inline), and compaction requests, which are not
  sampling requests. After a resume the first consumed request reports the
  pictures in the resumed history again: the record of what was reported lives in
  the session.

Example, as a v2 client receives it:

```json
{"method": "turn/modelInputImages",
 "params": {"threadId": "019a...", "turnId": "019a...", "responseId": "resp_68e...",
            "images": [{"itemId": "ctco_019a...", "callId": "call_Qm3...",
                        "contentIndex": 1,
                        "sha256": "9f2c...e1",
                        "sourceSha256": "41aa...07"}]}}
```

Upstream has no equivalent.


## The patch: which model request wrote a tool call (`item/tool/call` `modelStep`)

A client that answers dynamic tool calls sometimes needs to know whether the model
could have seen a result when it wrote a call. Angelo holds scene edits after a
refused edit that may have run until the model has read what changed, and refuses
an edit written before that read's result reached the model (a code-mode cell that
reads and then edits). Without this patch the client can only count model requests
by their usage reports, which fails twice:

* a code-mode cell that yields (`yield_control()`, its yield pragma or the default
  30 s) keeps running while later requests run, so a call it makes afterwards looks
  like one of the latest request's although the model wrote it earlier;
* app-server sends `thread/tokenUsage/updated` only when the provider reports usage,
  so with a provider that reports none a turn's requests cannot be told apart.

What the patch does:

* A turn numbers its model requests from 0 in the order it sends them
  (`TurnContext::model_requests`, `StepContext::begin_model_request`, called once per
  request in `run_turn`; a request's retries run with the same step and keep its
  number; a same-turn model switch keeps the count).
* Each dynamic tool call's `item/tool/call` request carries `modelStep`:
  `writtenIn`, the request that wrote it (for a call a code-mode cell made, the
  request that wrote the cell, which `CodeModeCellDelegate` keeps across yields);
  `current`, the turn's latest request when the call was made; and `execCellId`,
  the cell (absent for a direct call). `modelStep` is absent for a call made with a
  step no model request ran with. The field is optional and stable (not
  experimental); a client that does not know it ignores it.
* The core item (`DynamicToolCallItem.model_step`) carries it on the started item
  only, so the completed item, the one paginated rollouts keep, is unchanged.
* The turn announces each request as it numbers it, before building its input:
  `turn/modelRequestStarted {threadId, turnId, request}` (core
  `EventMsg::ModelRequestStarted`, not persisted in rollouts; a retry is not
  announced again). A client learns that a step ended even when the provider
  reports no usage, and need not count usage reports, which Codex also sends for
  work that is no model request (a compaction).
* Nothing else changes: no request bytes and no ordering.

Upstream has no equivalent (`main` on 2026-11-04 has the same `DynamicToolCallParams`).

## The patch: dynamic tools that run one call at a time (`serial_dynamic_tools`)

Upstream 0.164 lets dynamic tool calls run in parallel (#54654): a code-mode cell's
`Promise.all` sends several `item/tool/call` requests before any is answered. Up to
0.163 every dynamic call took the tool runtime's write lock, so a client saw one at
a time. A client written for that (Angelo runs its calls one at a time, and any of
them may wait for a person's approval) lists its tools:
`serial_dynamic_tools = ["angelo_scene_program", ...]` (top level, so a Codex without
the patch ignores it; matched like the hold list: declared name in any namespace,
code-mode name, or the identifier the model calls). A listed tool's call takes the
write lock again (`ToolCallRuntime::handle_tool_call_with_source`), exactly as in
0.163; unlisted tools keep upstream's parallel calls. Empty by default: with no list
behaviour is exactly upstream's.

Upstream has no equivalent.

## The patch: a native Gemini wire (`wire_api = "gemini"`)

Angelo offers Google's Gemini 4 Carbon as a coding model. Google serves Gemini
only over its native API and an OpenAI-compatible Chat Completions layer; it has
no Responses API, and Codex removed Chat Completions. So a provider can now say
`wire_api = "gemini"`: Codex builds the same request it always builds, and the wire
sends it to Google's documented `POST {base_url}/models/{model}:streamGenerateContent?alt=sse`
(`base_url` defaults to `https://generativelanguage.googleapis.com/v1beta`) and turns
the reply back into the Responses stream events. The agent loop, tools, approvals,
history and receipts are unchanged; no proxy or extra process is involved.

* **Auth**: Codex's standard provider credentials and nothing of the wire's own:
  a personal Gemini API key as an `x-goog-api-key` header (`env_http_headers`,
  marked sensitive so it never reaches debug output), a gateway's key as
  `Authorization: Bearer` (`env_key`, `experimental_bearer_token` or command `auth`).
  The key is never put in the URL, and the ChatGPT/OpenAI login is never used;
  `aws`, `gateway_oauth`, `requires_openai_auth` and `supports_websockets` are
  refused with this wire. Codex's OpenAI routing headers are not sent to Google.
* **Request** (`codex-api/src/gemini/request.rs`): leading system and developer
  messages become `systemInstruction`; the history becomes alternating `user` /
  `model` `contents` (images as `inlineData`); function calls and their outputs
  become `functionCall` / `functionResponse` parts with the call's ID (a call ID the
  wire made up is never sent), a result's images as `inlineData` parts after its
  response. Images go inline only: a remote URL or file ID fails the request clearly. Effort becomes
  `thinkingConfig.thinkingLevel` (`low`/`medium`/`high`; Gemini cannot turn thinking
  off, so lower efforts are `low`, higher ones `high`), reasoning summaries
  `includeThoughts`, an output schema `responseJsonSchema`. The mapping is a pure
  function of the history, so the prefix stays byte-identical for Gemini's implicit
  cache. Hosted tools Gemini cannot run client-side (web search, tool search, image
  generation, local shell) are not declared; such history items become text.
* **Tools** (`tools.rs`): function tools become `functionDeclarations` with their
  JSON schema as `parametersJsonSchema`; freeform tools (code mode's `exec`,
  `apply_patch`) become functions with one required string argument, `input`,
  described with the tool's grammar, and come back as `custom_tool_call`; namespaced
  tools get a Gemini-valid name (`namespace.name`, or joined when the namespace ends
  in a separator; sanitized and FNV-suffixed past 64 characters) and come back with
  their namespace.
* **Thought signatures** (`signature.rs`): Gemini signs parts of its reply and
  rejects a function-calling step whose signatures are not sent back. Each signature
  is kept in a reasoning item's `encrypted_content` (the one opaque field Codex keeps
  for every provider), marked as signing the next part or the previous one, and is
  put back on that part. A step without one (another model wrote it) gets Google's
  documented `skip_thought_signature_validator`.
* **Stream** (`stream.rs`): thought summaries stream as a reasoning item, text as an
  assistant message, each call as a completed item; `usageMetadata` maps to token
  usage (prompt and tool-use prompt tokens as input, `cachedContentTokenCount` as
  cached input, thinking tokens as output and reasoning output). `MAX_TOKENS` is an
  incomplete response, safety stops a content filter, any other early stop (a
  malformed function call, for example) or a cut stream an error, never a silent
  re-send.
* **Errors** (`error.rs`): Google's statuses become Codex's error kinds. A throttle
  429 keeps Codex's own HTTP 429 form with the server's `RetryInfo` delay, so it is
  reported exactly like a Responses 429 Codex did not retry
  (`responseTooManyFailedAttempts`, status 429); a per-day or billing quota 429 is a
  usage limit; 503
  overloaded, 404 model not found, an over-long prompt context window exceeded.
* **Defaults**: a Gemini provider retries nothing (`request_max_retries = 0`,
  `stream_max_retries = 0`: a resend repeats the whole prompt and its thinking; the
  host decides) and waits 15 minutes of stream silence (`stream_idle_timeout_ms =
  900000`; Gemini thinking models can be silent for minutes and Google recommends
  timeouts of at least 15 minutes). Explicit settings still win.
* **Release check**: `codex -c model_provider="p" -c model_providers.p.name="p" -c
  model_providers.p.wire_api="gemini" debug models` runs offline and prints the
  catalog with `gemini-4-carbon`; a Codex without the wire refuses the value.
* **Catalog** (`model-provider/src/gemini/`): the provider lists the Gemini models
  this wire is verified with, today only `gemini-4-carbon` (1,048,576-token window,
  low/medium/high, medium by default), unless the config supplies a catalog.

Upstream hot spots are kept small: the `WireApi` enum (`model-provider-info`; its
Gemini defaults and checks live in `model-provider-info/src/gemini.rs`) and its
thread-config proto value, one branch in `core/src/client.rs` that picks the Gemini
client inside the existing HTTP executor, and one line in the provider factory.

Upstream has no equivalent.

## The patch: a turn's prompt-cache lifetime (`turn/start.promptCacheTtl`)

Upstream 0.168 (#59480) carries a per-turn `PromptCacheTtl` (`30m`, `12h`)
through core and compaction into `prompt_cache_options.ttl` on Responses HTTP
and WebSocket requests, but app-server always passes none. `turn/start` now
takes an optional, experimental `promptCacheTtl` (`"30m"` or `"12h"`), used for
the turn that request starts; omitted, the request sends no
`prompt_cache_options`, as upstream does. It does not stick to later turns or
change a turn being steered. A 12-hour write costs twice the input rate
(OpenAI's model pages), so a client sets it only where a longer lifetime pays.

* `app-server/tests/suite/v2/turn_start.rs`
  (`turn_start_sends_prompt_cache_ttl_for_that_turn_only`) and the protocol's
  wire test (`turn_start_prompt_cache_ttl_uses_the_responses_wire_values`).

Upstream has the core plumbing only.

## The patch: `image()` ignores a detail that is not a string

Code mode's `image(value, detail)` threw "image detail must be a string when
provided" for any other second argument. `views.forEach(image)` passes each
array index there, so the cell failed after the tool calls it made had already
run, and the pictures were lost (8 of 16 GPT-6.1 Sol one-shot trials in
Angelo, 2026-10-18). A second argument that is not a string is now ignored, as
`undefined` and `null` were; a string is still checked against the details.
The patch is in `codex-rs/code-mode-runtime/src/runtime/callbacks.rs` and runs
in `codex-code-mode-host`, which Angelo builds from this branch. Since 0.170 the
detail is parsed by upstream's `parse_image_detail_value`, which still throws
for any value other than a string, `null` or `undefined`; the patch filters at
the call site (`image_callback`): a second argument that is not a string is
never passed on, so the parser sees none and a string is checked as before.

* `codex-rs/code-mode-runtime/src/service_tests.rs`
  (`image_helper_ignores_a_second_argument_that_is_not_a_string`).

Upstream has no equivalent.

## The patch: `codex app-server --ignore-user-config`

Angelo runs the bundled Codex on the person's own ChatGPT sign-in, which lives in their `CODEX_HOME`. Everything
else in that folder is the person's own Codex setup: `config.toml` (notify, otel, memories, base URLs, prompts,
providers), `.env` and the global `AGENTS.md`. None of it may reach Angelo's turns, and Angelo's runtime must not
edit any of it. The person's instructions reach Angelo through Angelo's own rules.

* `codex app-server --ignore-user-config` sets the loader's `ignore_user_config`, which `codex exec` already
  exposes. Every config the app-server loads (startup, each thread, reloads, `config/read`) gets an empty user
  layer, while `-c` overrides and the sign-in (`auth.json`, or the keyring when
  `-c cli_auth_credentials_store=keyring` says so) still apply. With a daemon subcommand the flag is refused.
* The person's `$CODEX_HOME/AGENTS.md` and `AGENTS.override.md` reach no thread (`NoUserInstructionsProvider`).
* `$CODEX_HOME/.env` is not loaded. It is read before argument parsing, so any argument that is exactly
  `--ignore-user-config` skips it, for `codex exec` too.
* Nothing is written into `$CODEX_HOME` config or instructions. The app-server marks the process
  (`codex_config::user_config_guard`), and every shared writer checks the mark first: core's `ConfigEditsBuilder`
  (project trust, skill MCP dependencies, plugin-install declines, Windows sandbox mode, MCP "always allow",
  skills config), `plugin_edit`, `marketplace_edit` and the external-agent migration. A new writer calls the
  same `ensure_user_config_writable`; a test (`config/tests/user_config_guard.rs`) lists every source file that
  names `config.toml` and writes a file, and fails for one that neither checks the mark nor is listed with a
  reason. The guard also refuses edits of a project's `.codex/config.toml`, on purpose: project layers are
  untrusted under the flag. The requests that exist to change the person's files (external-agent import,
  marketplace add, remove and upgrade, plugin install, uninstall and reconcile, plugin share checkout, save and
  delete, `memory/reset`, Windows sandbox setup) are refused before they start, with `invalid_request` (-32600),
  as is `skills/config/write`. `config/value/write`, `config/batchWrite` and the model-provider writes answer
  `ConfigLayerReadonly`.
* `codex exec --ignore-user-config` marks its process the same way, so its in-process app-server reads no
  `AGENTS.md` and writes nothing into `CODEX_HOME` either.
* The user layer is never re-read from disk: `Session::reload_user_config_layer` (after an MCP "always allow"
  or a plugin install) does nothing, and a writable cwd implies no project trust, persisted or in memory, as
  `codex exec` refuses `--trust` with the flag.

Still read from `CODEX_HOME` under the flag, through the kept, empty user layer (Angelo's launch settings turn
each of these features off, so none applies to Angelo's runtime): user skills (`$CODEX_HOME/skills`),
`$CODEX_HOME/rules/*.rules` (the app-server has no `--ignore-rules`), `$CODEX_HOME/hooks.json`, and
`$CODEX_HOME/agents/*.toml` roles. When plugins are on, the curated plugin sync still reads the plugin ids in
`config.toml` to refresh the person's plugin cache (`core-plugins/src/loader.rs`). `$CODEX_HOME/environments.toml`
is not read (the app-server's environment manager and the connectors listing both use `from_env`). A project's
`AGENTS.md` (from the cwd up to the nearest root marker; only the cwd itself when Angelo pins
`project_root_markers = []`) is still read, as intended for the host's own workspace. Writes that are not
configuration or instructions still happen under `CODEX_HOME`: sessions, the state database, the bundled
`skills/.system`, plugin caches and `.tmp`. The standalone
`codex-app-server` binary does not take the flag; Angelo runs `codex app-server`.

* `codex-rs/cli/tests/app_server.rs`
  (`ignore_user_config_skips_config_toml_but_keeps_auth_and_overrides`): `config.toml`'s `model` and `notify`
  apply only without the flag, a `-c` model override applies with it, `account/read` reports the `auth.json`
  API key either way, and `config/value/write` is refused with `config.toml` unchanged byte for byte.
* `codex-rs/cli/tests/app_server.rs`
  (`ignore_user_config_reads_no_agents_md_and_writes_nothing_into_codex_home`): the same launch with and without
  the flag. `$CODEX_HOME/AGENTS.md` is among `thread/start`'s instruction sources only without it, a
  workspace-write `thread/start` writes project trust into `config.toml` only without it, and
  `skills/config/write` and `marketplace/add` are refused under it.
* `codex-rs/cli/tests/app_server.rs` (`ignore_user_config_is_refused_for_app_server_subcommands`).
* `codex-rs/arg0/src/lib.rs` (`ignore_user_config_skips_the_codex_home_dotenv`).

Upstream has the loader setting and the `codex exec` flag, not the app-server flag, the `.env` and `AGENTS.md`
handling or the write refusal.

## The patch: a scheduled retry names its wait (`retryDelayMs`, `retryWaitKind`)

When a model request fails or goes silent, Codex waits and sends it again. A server can name the wait (a 429's
`Retry-After`): Angelo's 2.1.0 gate saw 576 s. Release builds hid the first retry notice on WebSockets, and no
notice named its wait, so the client saw a frozen turn and could neither show the wait nor keep waiting for it.

* `report_retry()` (core `responses_retry.rs`) reports every retry whose wait the server advised, or that waits
  5 s or more (`REPORTED_RETRY_WAIT`), the first on WebSockets included; a short local first retry stays hidden
  as upstream decides. Which requests are retried, how often and how long Codex waits are unchanged. The
  deadline is fixed before the notice is sent, so reporting never lengthens a wait (a local backoff now counts
  the notice's own time, so it can end a few milliseconds sooner).
* The notice (`StreamErrorEvent`, app-server v2 `ErrorNotification` with `willRetry`) carries `retryDelayMs`,
  the wait in milliseconds, and `retryWaitKind`: `serverAdvised` (`Retry-After`), `backoff` (Codex's own) or
  `network` (`UnboundedConnectionRetries` waiting to reconnect); `unknown` reads a kind a newer server names.
  Both are optional and omitted when unknown, so an older client reads exactly what it did.
* The WebSocket-to-HTTPS fallback, which waits out a server deadline before re-sending, now sends a notice with
  that wait before it waits; upstream only warned after it. Compaction re-sends carry their wait too.

* `codex-rs/core/src/responses_retry_tests.rs`: the release rule (`report_retry`, as a release build decides: cargo
  tests are debug builds, which report everything), the wait kind, and a 576 s server-advised first retry whose
  notice names its wait before it starts (virtual time).
* `codex-rs/app-server-protocol/src/protocol/v2/tests.rs`
  (`error_notification_carries_a_retry_delay_only_when_known`): the fields' names, their omission, an older
  payload and an unknown kind.

## The patch: a streaming response that never starts is bounded

Gemini sends its response headers only with its first output. A request after a tool result that never got them
(Angelo's 2.1.0 Neon gate) waited with no limit: `stream_idle_timeout` bounded only the silence between chunks.

* `EndpointSession::stream_encoded_json_with`, which every HTTP streaming request passes (Responses over HTTP, the
  Gemini wire), bounds each send attempt's wait for its response to start by the provider's
  `stream_idle_timeout`. The bound sits inside the request retry loop, around one `transport.stream(req)`:
  backoff and `Retry-After` sleeps between attempts never count, and an attempt that fails sooner (a refused or
  failed connection, a 5xx) keeps its own error and retry rules. A timed-out attempt is not retried by that loop
  (it travels as `TransportError::Build`, which `RetryOn::should_retry` refuses) and ends as `ApiError::Stream`,
  the retryable kind an idle stream returns: the turn's own retry re-sends it, announcing the wait.
* Responses over WebSockets is bounded already: its handshake by `websocket_connect_timeout`, each frame (the
  first after a request included) by the idle limit.

* `codex-rs/codex-api/tests/clients.rs`: a Responses stream that never starts times out after exactly the limit;
  an attempt that never answers is sent once whatever `max_attempts`; a `Retry-After` longer than the limit is
  honoured; attempts that fail on their own keep their error (all on virtual time).
* `codex-rs/codex-api/src/gemini/client_tests.rs` (`a_response_that_never_starts_times_out`).

## The patch: runtime hot-path optimizations (`angelo/rust-v0.177.3-3.0.0-perf`)

Pure performance optimizations with zero wire-format, rollout-format, or protocol changes, zero new external crates in `Cargo.lock`, and `panic = "unwind"` preserved:

* **Linear-time WHATWG SSE parser & typed Gemini streaming** (`codex-api/src/sse/fast_sse.rs`, `sse/responses.rs`, `gemini/stream.rs`): replaces `eventsource-stream`'s per-line `String::split_off(consumed)` (O(N²) allocations and `memmove` on bursty SSE chunks) with a cursor-based `memchr` byte buffer yielding the same `eventsource_stream::Event` / `EventStreamError` types, and deserializes Gemini SSE chunks into typed borrowed structs instead of intermediate `serde_json::Value` trees.
* **Pipelined, coalesced stdio JSON-RPC writer + 64 KiB buffered stdin reader** (`app-server-transport/src/transport/stdio.rs`): eliminates per-message `oneshot::channel()` allocations and capacity-1 ping-pong, coalescing up to 64 queued lines per `BufWriter::flush()` while preserving barrier and EOF drain semantics.
* **Feedback ring buffer & per-delta trace filtering** (`feedback/src/lib.rs`, `state/src/log_db.rs`): replaces `VecDeque::extend` byte-by-byte writes with a lazy circular `memcpy` buffer and line-buffered `FeedbackWriter`, and caps `codex_app_server::outgoing_message` and `codex_api::gemini::stream` at `DEBUG` in the default `feedback` and `log_db` filters (matching `codex_api::sse`, while keeping explicit `RUST_LOG=trace` intact).
* **Zero-lock non-durable event persistence fast path, chunked rollout writes, and single-pass JSONL decoding** (`rollout/src/policy.rs`, `recorder.rs`, `reverse_jsonl_scanner.rs`, `rollout/src/lib.rs`, `thread-store/src/live_thread.rs`, `thread-store/src/local/model_context.rs`, `thread_history_materialization.rs`, `core/src/realtime_history.rs`): short-circuits non-durable streamed events before cloning or locking `ThreadStore`; coalesces rollout `AddItems` into bounded `<= 1 MiB` flushed chunks with `set_len` rollback on error; borrows single-chunk reverse JSONL lines directly in forward order; decodes rollout lines in a single pass via `serde_json::value::RawValue` with automatic fallback to `decode_rollout_line(Value)` for `arbitrary_precision` edge cases; and skips deserializing non-matching `response_item` lines when scanning forks for `multi_agent_version`.
* **Copy-on-write history normalization, reusable zstd encoder, prompt prefix cache, hardware SHA-256, disabled-analytics short-circuit, and cached system-skills fingerprint** (`core/src/context_manager/{normalize,history}.rs`, `http-client/src/request.rs`, `codex-api/src/endpoint/{responses,responses_websocket}.rs`, `core/src/{client,client_tool_metadata,image_digest}.rs`, `tools/src/output_schema.rs`, `analytics/src/client.rs`, `skills/src/lib.rs`): skips `Arc::make_mut` cloning on clean histories; reuses a thread-local zstd level-3 compressor; caches wire-exact prompt prefixes; uses `aws-lc-rs` hardware-accelerated SHA-256 (ARMv8 crypto / x86 SHA-NI) with a reusable base64 decode scratch buffer; short-circuits disabled `AnalyticsEventsClient` before `serde_json::to_writer(std::io::sink(), response)` and deep clones; and caches `embedded_system_skills_fingerprint()` in a `LazyLock`.

## Tests

* `codex-rs/app-server/tests/suite/v2/thread_cache_affinity_key_tests.rs`:
  routing on start (legacy and paginated history), persistence and replacement
  across app-server restarts, forks, validation and the experimental-API gate.
* `codex-rs/core/tests/suite/prompt_cache_key.rs`
  (`custom_key_is_recorded_and_routes_ephemeral_forks`,
  `prompt_cache_key_policy_applies_across_turns`): request body and headers of a
  keyed root thread, the recorded session metadata, and the routing of ephemeral
  and durable forks made without a key.

* `codex-rs/model-provider-info/src/model_provider_info_tests.rs`
  (`test_deserialize_request_compression_capability`,
  `responses_request_compression_follows_declared_capability`): the setting and
  the decision for every provider, auth and override.
* `codex-rs/core/tests/suite/request_compression.rs`
  (`request_body_is_zstd_compressed_for_custom_provider_that_declares_it`,
  `request_body_is_not_compressed_for_custom_provider_without_declaration`): the
  bytes a custom provider receives.

* `codex-rs/code-mode-diagnostics/src/tests.rs`: unclosed parens, brackets and
  blocks, a missing comma, a bad arrow function, unterminated strings and
  templates, a template substitution, multi-line cells, runtime errors from the
  stack (TypeError, JSON.parse, a frame inside a function, after the pragma),
  UTF-16 columns, long lines, tabs, CRLF, and errors left alone.
* `codex-rs/core/src/tools/code_mode/cell_sources_tests.rs`: the annotated error
  text, the pragma offset and the bounded per-cell store.

* `codex-rs/core/src/tools/code_mode/host_call_hold_tests.rs`: which tools hold
  (only listed dynamic tools), the pending count, holding, release on an answer, on new output,
  on an early (script-asked) yield, without a preempt token, on preemption, at
  the ceiling and on failed waits, the 1 s floor, and merging.
* `codex-rs/core/tests/suite/code_mode_host_call_hold.rs` (the real code-mode
  host): a dynamic tool answering after 1.5 s against a 200 ms yield returns one
  finished exec output, also for a namespaced tool listed by its own name; an
  unlisted slow dynamic tool, and no list at all, still
  yield; a cell with no host call pending still yields; a cell calling
  `yield_control()` with a host call pending yields at once; a steer releases a
  held exec at once and an interrupt ends it. `config_tests.rs`
  (`load_config_resolves_code_mode_hold_dynamic_tools`): the key read from TOML.

* `codex-rs/core/src/tools/code_mode/tool_images_tests.rs` and
  `codex-rs/core/src/image_digest_tests.rs`: appending, keeping a script's own
  forward unchanged, dropping a repeat across responses and cells, other images
  left alone, a new turn, a history rewrite (the record starts over), another
  cell's forward of a kept picture (delivered once), a forward preparation
  refuses (the kept copy still arrives), a kept picture at a refused detail
  (sent at the default), a repeat at a higher detail (passes once), `original`
  on a model without it (a plain repeat), the default detail, the placeholder
  (and that undoing it gives back the text), the bounded store; digests of data
  URLs and other references. `config_tests.rs`
  (`load_config_resolves_code_mode_forward_dynamic_tool_images`): the key.
* `codex-rs/core/tests/suite/code_mode_tool_images.rs` (the real code-mode host)
  replays recorded Angelo exec cells (`code_mode_tool_images_replay.json`: each
  cell's source and its tool calls' recorded answers, each distinct picture
  replaced by a small distinct PNG, machine paths removed) through a fake model
  and a fake client, with the image tools listed and with no list: every cell
  that lost a picture (36; the replay loses the same ones without a list, and
  with it each arrives once, the script's error stays and the text differs only
  by the placeholder; a list naming another tool changes nothing), the 4
  recorded cells that forwarded on a later `wait` (slow answers, short yields:
  each picture once, on the first response after its answer), and 40 of the
  1,328 cells that already forward (every 33rd by rollout path and line: the
  same output item for item, no duplicate); plus a script forwarding after a
  yield (the yield carries the pictures, the later forward is dropped), and a
  model without image input (listing the tool changes nothing).

* `codex-rs/core/src/model_input_images_tests.rs`: once per carrier and digest, positions,
  text-only input, items keyed by call ID or by their picture, per-session sets, the
  source of a re-encoded picture, no entry for unchanged bytes, the bounded source
  tables, two sources of identical prepared bytes each named at its placement (none
  where unrecorded), the unique-source fallback, a placement with two sources naming
  none, same-length pictures told apart by the memo, and which stream events prove
  the input was consumed.
* `codex-rs/core/tests/suite/model_input_images.rs` (the real code-mode host, a dynamic
  tool returning a PNG): a forwarded picture is reported once when the model answers;
  a script that only does `text(r)` reports nothing; a resized picture's `sourceSha256`
  is the returned PNG's hash; a request that fails before `response.created`, or after it
  but before any output, reports nothing and its successful retry reports once; a request
  rejected after `response.created` (`context_length_exceeded`) reports nothing; output
  before a broken stream reports once and the retry nothing; the websocket transport
  reports once; a picture carried by two requests is reported by the first only.
* `codex-rs/app-server/tests/suite/v2/model_input_images.rs`: `turn/modelInputImages`
  reaches a v2 client with the image's hash.

* `codex-rs/core/src/session/step_context_tests.rs`: requests numbered in order, a
  retry keeps its number, a cell's call after later requests names its own request
  and the latest, a step no request ran with names none, each turn numbers its own.
* `codex-rs/core/tests/suite/dynamic_tool_call_step.rs` (the real code-mode host): a
  cell's call before its yield names request 0 as the latest; its call after the
  yield, while request 1 runs, names request 0 with request 1 as the latest and the
  same cell; request 1's own cell names request 1 and another cell; the completed
  item carries no step.
* `codex-rs/app-server/tests/suite/v2/dynamic_tools.rs` and `thread_unsubscribe.rs`:
  a direct call's `item/tool/call` names request 0 and no cell.
  `model_request_started.rs`: a turn of two requests announces 0 and 1, in order.
  The core suite's `each_model_request_is_announced_once_in_order_before_its_calls`:
  request 0's announcement comes before its call, request 1's after it.

* `codex-rs/core/tests/suite/serial_dynamic_tools.rs` (the real code-mode host): a
  `Promise.all` over a listed tool sends its second call only after the first is
  answered; over an unlisted tool both arrive together. `config_tests.rs`
  (`load_config_resolves_serial_dynamic_tools`): the key read from TOML.

* `codex-rs/app-server/src/config_manager_provider_tests.rs`
  (`input_checks_rebuild_the_config_only_when_its_layers_change`,
  `input_check_records_are_per_cwd_and_bounded`): unchanged layers reuse the
  record (no full build), any edit builds again, a provider change is still
  refused, a broken config still refuses input; upstream's own
  `model_provider_enforcement` suite passes unchanged.

* Gemini wire (`codex-rs/codex-api/src/gemini/*_tests.rs`): history, tool, effort and
  schema mapping, signature round trips, stream events and finish reasons, usage,
  Google error kinds, the client's URL, key header and idle timeout.
  `codex-rs/model-provider/src/gemini/gemini_tests.rs`: provider selection by wire,
  key auth, defaults, catalog. `model_provider_info_tests.rs`: the wire's TOML, its
  retry/idle defaults and refused combinations. End to end,
  `codex-rs/core/tests/suite/gemini_wire.rs`: a full tool-calling turn against a
  fake Gemini endpoint (call, host answer, replayed signature, reply, usage) and a
  throttle 429 that ends the turn as Codex's unretried 429 without a resend.

Run them with `RUST_MIN_STACK=8388608`, as upstream CI does. The code-mode suites need
the `codex-code-mode-host` binary: build it, or point `CARGO_BIN_EXE_codex_code_mode_host`
at the upstream release's host.

## Building

Build the CLI as upstream's release workflow does (`.github/workflows/rust-release.yml`):
the `release` profile (thin LTO, `codegen-units = 4`), packed dSYMs on macOS,
then `strip -S -x`.

```sh
cd codex-rs
export STABLE_GIT_COMMIT="$(git rev-parse HEAD)"
CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO=packed CARGO_NET_GIT_FETCH_WITH_CLI=true \
  cargo build --target aarch64-apple-darwin --release --bin codex
strip -S -x target/aarch64-apple-darwin/release/codex
```

Code mode runs in a separate `codex-code-mode-host` executable, found next to
`codex`. Angelo builds it from this branch too (`--bin codex-code-mode-host`;
the `image()` patch runs there), which needs the prebuilt V8 archive that the
`v8` crate downloads (OpenAI's `rusty-v8-v152.2.0` release assets, pinned in
`MODULE.bazel`; the same as 0.166's and 0.170's).

## Retiring the fork

When upstream ships equivalents, Angelo switches back to the upstream Codex
CLI and this branch is no longer maintained. Until then, check each new
release for them: `git grep -n cacheAffinityKey <tag> -- codex-rs/app-server-protocol`,
the `responses_request_compression` function in `codex-rs/core/src/client.rs`,
whether a yield in `codex-rs/core/src/tools/code_mode/` still reaches the model
while a dynamic tool call is unanswered, whether a nested tool's images reach the
model without the script calling `image()`, and whether the app-server protocol has
a notification that reports the images a model request carried, whether
`DynamicToolCallParams` names the model request that wrote a call (and a
notification announces each request), and whether
dynamic tools can be made to run one call at a time again, whether Codex speaks
Gemini's native API or Google serves the Responses API, and whether `codex app-server`
takes `--ignore-user-config` and then reads and writes nothing of the person's
`CODEX_HOME` but the sign-in, whether a retry notice names its wait and the first server-advised WebSocket
retry is reported, and whether a streaming request's wait for its response to start is bounded.
