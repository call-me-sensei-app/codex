# Angelo's Codex fork

This branch (`angelo/rust-v0.163.0-tool-referenced`, on `angelo/rust-v0.163.0-hold`) is a minimal fork of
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


## The patch: tools an exec cell names, reported while it streams

In code mode the model writes a JavaScript cell (the `exec` custom tool), and a
call in it reaches the client only once the whole cell has been written and
runs. A client that needs time to prepare for one of its tools (Angelo launches
a worker Blender, 1.5 to 3.9 s, before its parallel-edit start tool can use it)
cannot begin until then, although the model may name the tool tens of seconds
earlier (one Angelo lead wrote its start cell for about 60 s). The app-server
sends nothing while a tool's input streams.

* The client opts in with `code_mode_report_tool_references = true` (top
  level, so a Codex without this patch ignores it; `-c` works too). Off by
  default: nothing is scanned or sent.
* Core's existing tool-argument diff hook (`ToolArgumentDiffConsumer`, the one
  apply_patch uses for `item/fileChange/patchUpdated`) gets a consumer for
  `exec` (`core/src/tools/code_mode/tool_references.rs`). It scans the streamed
  source as it arrives, and the first time the cell names a tool as a call,
  `tools.<name>(` or `tools["<name>"](` (whitespace allowed between the tokens),
  it emits `EventMsg::CodeModeToolReferenced { call_id, tools }`.
* The app-server sends it as the experimental v2 notification
  `item/codeMode/toolReferenced`
  `{threadId, turnId, itemId (the exec call id), tools}` (so only to a client
  with `experimentalApi`; `optOutNotificationMethods` applies). It is
  transient: never written to the rollout.
* Each name comes at most once per call, exactly as written (a namespaced or
  deferred tool keeps its code-mode prefix, `more__job_status`); `tools` lists
  the names first seen in one streamed chunk, in order, and is usually one.
  Names are not checked against the tools the cell can reach: Codex knows no
  client tool here, and the client decides what a name means to it.
* The scan is lexical, not a parse: a call written inside a string or comment
  is reported too, and a call through another name (`const t = tools`), an
  optional call (`tools.x?.()`) or a computed name (`tools[result.name](...)`,
  the form code mode's own tool-search guidance teaches for a deferred tool it
  found) is not; a string-literal name (`tools["x"](`) is. A report is a hint
  that the cell may call the tool, never that it will, and its absence proves
  nothing. A client that needs the hint for a tool should declare that tool, so
  the model calls it by name (Angelo declares its worker tools on Codex).
* Cheap and bounded: one pass over each byte as it arrives (the stream may cut a
  name anywhere), no source kept, at most one name being read (128 bytes) and
  the names already reported (256 per call).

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

* `codex-rs/core/src/tools/code_mode/tool_references_tests.rs`: a call found
  however the stream cuts it (every two-chunk split and char by char), the
  dotted, bracketed and namespaced (`more__`) forms, each name once in order,
  names not called (a reference, a member call, another object, a member chain,
  computed or non-identifier names, non-ASCII identifiers), a call in a string
  or comment reported, a failed candidate not hiding the next, the name and
  per-call bounds, and nothing sent unless enabled.
* `codex-rs/core/tests/suite/code_mode_tool_references.rs` (real code-mode
  host): a streamed exec reports its tools before the cell runs and its call
  reaches the client, once each, the `more__` name as written; with the setting
  off, nothing. `config_tests.rs`
  (`load_config_resolves_code_mode_report_tool_references`) reads the key, and
  `event_mapping.rs`
  (`code_mode_tool_referenced_maps_to_an_experimental_notification`) pins the
  notification and its experimental gate.

Run them with `RUST_MIN_STACK=8388608`, as upstream CI does.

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
while a dynamic tool call is unanswered, and whether the app-server reports an
`exec` cell's tool calls while its input streams.
