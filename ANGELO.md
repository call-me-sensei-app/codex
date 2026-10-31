# Angelo's Codex fork

This branch (`angelo/rust-v0.163.0-hold`) is a minimal fork of
[openai/codex](https://github.com/openai/codex) at tag `rust-v0.163.0`, the
latest stable Codex CLI release. Angelo, a Blender-based 3D app, bundles a
build of it and drives `codex app-server` over stdio. Angelo ships on the
latest stable release: each new one gets a branch `angelo/<tag>` with these
patches carried over. The previous base, `rust-v0.162.0-alpha.17.2`, is on
`angelo/cache-affinity-key`.

The fork carries five patches and will be retired as soon as upstream Codex
ships equivalents. Everything else is upstream code, unchanged. The upstream
`LICENSE` (Apache-2.0) and `NOTICE` apply to the whole tree.

## The patch: `cacheAffinityKey`

The ChatGPT backend reuses a cached prompt prefix by session affinity, not by
identical bytes. A fresh `thread/start` sends its own thread ID as both
`prompt_cache_key` and the `session-id` header, so its first request never
reuses the prefix a previous thread with the same startup context already
cached. Ephemeral prediction-mode forks (`thread/fork` with
`experimentalPredictionMode`) send their parent's ID and do hit the cache, but
they cannot be resumed after an app-server restart, need a billed warm-up turn,
and depend on an experimental parameter.

The patch adds an optional, experimental `cacheAffinityKey` (1-64 visible ASCII
characters) to the app-server v2 `thread/start`, `thread/resume` and
`thread/fork` params:

* When set, it is sent as the Responses `prompt_cache_key` and the `session-id`
  header. The thread ID stays the identity everywhere else: the `thread-id`
  header, `client_metadata`, rollouts, telemetry and resume.
* Durable threads persist it in the rollout's session metadata
  (`SessionMeta.cache_affinity_key`), so `thread/resume` after a restart keeps
  it. A key passed to `thread/resume` replaces it for that session and is not
  written back.
* An ephemeral fork without a key routes by its parent's key (or, as before, the
  parent's ID). Subagents, guardian reviews and other internal sessions keep
  their existing cache routing.
* Without the field, behaviour is unchanged.

The key travels in `ExtraConfig`, the thread-store's existing slot for extra
per-thread configuration, so the plumbing stays small: the app-server sets it on
the thread `Config`, session startup turns it into the model client's existing
`prompt_cache_key` override, and the local thread store writes it to the
session metadata.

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
where its typo is; models were seen re-sending the same typo. Angelo ships
OpenAI's signed host unchanged, so the position is found on this side:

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
  before the yield time), a step steering cannot preempt (no instant-interrupt
  token), built-in tools (shell, MCP, web search) and cells with no host call
  pending. Each wait while holding lasts at least 1 s, so a zero yield time does
  not poll in a loop.
* The code-mode host is unchanged.

Upstream has no equivalent.

## The patch: proof that a picture reached the model (`turn/modelInputImages`)

Angelo returns pictures from its dynamic tools (renders, viewport captures). In code
mode the model's script decides whether to forward one with `image()`, and a model
request can fail before the provider accepts it, so nothing told Angelo which
pictures the model actually received: it recorded Codex pictures as "unconfirmed",
and the release grader could not grade visual answers on Codex.

* On the first `response.created` or `response.completed` of each sampling request
  (the provider accepted it), core walks that request's input, the exact items
  sent after image preparation and normalisation, and reports the inline images
  no earlier accepted request carried: one `ModelInputImages` event, and the v2
  notification `turn/modelInputImages` (always sent; no opt-in, no experimental
  gate). A request that fails before either event reports nothing; its retry
  reports the pictures once accepted.
* Each image is named by the SHA-256 of the bytes sent, its item ID, the call ID of
  the tool output carrying it (in code mode, the `exec` call) and its content
  position. An image is reported once per session per carrier (call ID, else item
  ID) and digest; an image that stays in history is not hashed again (digests are
  memoized by carrier, position and data-URL length), so a request with no new
  image costs a walk over its items.
* When Codex re-encodes a picture (resized to the prompt-image limits, or a
  format converted), image preparation remembers the source bytes' SHA-256 by the
  prepared bytes' (a bounded, process-wide table of 4096 entries; the mapping is a
  fact about content), and the event names it as `sourceSha256`, so the picture
  still matches the bytes the tool returned. `null` means the request carried the
  received bytes unchanged, or that this process did not prepare the picture (it
  was prepared before an app-server restart).
* The event is persisted in the rollout so offline graders can read it. It
  carries hashes only, never image bytes.
* Not reported: images sent as file references (`file_id`; the app-server's
  attachment store keeps images inline), and compaction requests, which are not
  sampling requests. After a resume the first accepted request reports the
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


## Tests

* `codex-rs/app-server/tests/suite/v2/thread_cache_affinity_key_tests.rs`:
  routing on start (legacy and paginated history), persistence and replacement
  across app-server restarts, forks, validation and the experimental-API gate.
* `codex-rs/core/src/session/tests.rs`
  (`cache_affinity_key_routes_root_and_ephemeral_fork_requests`): request body
  and headers of a keyed root thread, the persisted session metadata, and the
  routing of ephemeral and durable forks made without a key.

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

* `codex-rs/core/src/model_input_images_tests.rs`: once per carrier and digest, positions,
  text-only input, items keyed by call ID or by their picture, per-session sets, the
  source of a re-encoded picture, no entry for unchanged bytes, the bounded source
  table, and data-URL decoding.
* `codex-rs/core/tests/suite/model_input_images.rs` (the real code-mode host, a dynamic
  tool returning a PNG): a forwarded picture is reported once after `response.created`;
  a script that only does `text(r)` reports nothing; a resized picture's `sourceSha256`
  is the returned PNG's hash; a request that fails before `response.created` reports
  nothing and its successful retry reports once; a picture carried by two requests is
  reported by the first only.
* `codex-rs/app-server/tests/suite/v2/model_input_images.rs`: `turn/modelInputImages`
  reaches a v2 client with the image's hash.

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
`codex`. The patches do not touch it, so the upstream build of the same release
works unchanged; building it here also needs the prebuilt V8 archive that the
`v8` crate downloads.

## Retiring the fork

When upstream ships equivalents, Angelo switches back to the upstream Codex
CLI and this branch is no longer maintained. Until then, check each new
release for them: `git grep -n cacheAffinityKey <tag> -- codex-rs/app-server-protocol`,
the `responses_request_compression` function in `codex-rs/core/src/client.rs`,
whether a yield in `codex-rs/core/src/tools/code_mode/` still reaches the model
while a dynamic tool call is unanswered, and whether the app-server protocol has a
notification that reports the images a model request carried.
