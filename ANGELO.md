# Angelo's Codex fork

This branch (`angelo/rust-v0.163.0`) is a minimal fork of
[openai/codex](https://github.com/openai/codex) at tag `rust-v0.163.0`, the
latest stable Codex CLI release. Angelo, a Blender-based 3D app, bundles a
build of it and drives `codex app-server` over stdio. Angelo ships on the
latest stable release: each new one gets a branch `angelo/<tag>` with these
patches carried over. The previous base, `rust-v0.162.0-alpha.17.2`, is on
`angelo/cache-affinity-key`.

The fork carries four patches and will be retired as soon as upstream Codex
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

## The patch: prompt-cache miss diagnostics

OpenAI's Responses API (GPT-5.6 and later) can say why a request missed the
prompt cache: a request that sets `prompt_cache_options.comparison_response_id`
to an earlier response gets a top-level `prompt_cache_diagnostics` object on
its own response (`type` `cache_hit`, `cache_miss` with a `reason` such as
`tools_changed` or `input_changed` and `cache_missed_tokens`,
`comparison_response_not_found` or `unavailable`). It is best effort, free, and
never changes caching, the input or the output. Angelo records the counts in
its receipts and uses them beside its cache-read floors, so a prefix break is
explained, not only detected.

The patch:

* adds an optional provider capability, `capabilities.prompt_cache_diagnostics`
  (bool). Unset, only the built-in OpenAI provider on the platform Responses API
  (API-key auth) asks; ChatGPT (Codex-backend) auth and custom providers do not.
  A declared value wins, so a gateway that forwards to the Responses API (as
  Angelo's team route does) declares `true`:

  ```toml
  [model_providers.angelo_gateway.capabilities]
  prompt_cache_diagnostics = true
  ```

* where it asks, sends `prompt_cache_options.comparison_response_id` with the
  ID of the last response the session completed, on HTTP and WebSocket requests
  alike; the first request of a session sends nothing. The field is not a
  WebSocket reuse property, so incremental requests are unaffected;
* copies a completed response's `prompt_cache_diagnostics` object, as received,
  into its `ResponseUsageMetadata`, so it reaches `rawResponse/completed`
  (`usageMetadata.promptCacheDiagnostics`, raw-event clients only) and, for every
  client, the `thread/tokenUsage/updated` that follows that response
  (`promptCacheDiagnostics`): the app-server keeps the last response's object and
  attaches it to the next token-usage update, so no client needs raw events;
* never asks on a WebSocket warm-up (`generate: false`).

Without the capability and on the ChatGPT backend, requests are byte-identical
to upstream.

## The patch: a longer-lived static opening (12-hour prompt cache)

OpenAI's Responses API (GPT-5.6 and later; changelog 2026-10-20) lets a request
choose each cache write's minimum lifetime: the default `"30m"` (writes 1.25x
input) or `"12h"` (writes 2.5x input); reads cost the same. A token is billed
once, at the longest lifetime of the writes that cover it. An agent's opening
(tools and developer instructions) is the same for every chat of a build, so a
12-hour write there is read across gaps longer than 30 minutes, while the
conversation, which changes every turn, stays on the cheaper 30-minute writes.

The patch:

* adds an optional provider capability, `capabilities.prompt_cache_static_ttl`
  (`"30m"` or `"12h"`). There is no default (it changes what writes cost), and it
  is never used with ChatGPT (Codex-backend) auth, whose endpoint documents no
  breakpoint field:

  ```toml
  [model_providers.angelo_gateway.capabilities]
  prompt_cache_static_ttl = "12h"
  ```

* where declared, puts `prompt_cache_breakpoint: {"mode": "explicit", "ttl": ...}`
  on the last content block of the request's leading run of developer items
  (`additional_tools` and developer messages, before the environment context
  and the first user message), on HTTP and WebSocket requests and on a WebSocket
  warm-up (it writes the opening that continuations reuse). The request keeps
  the implicit breakpoint and its default lifetime. A WebSocket continuation
  (`previous_response_id`) carries no breakpoint. The placement is computed from
  the items when the request is serialized (`static_prefix_breakpoint_index`);
* serializes the HTTP body through the same wire struct as the WebSocket
  request; without a breakpoint the bytes are those of the former derive
  (pinned by a test).

The write split arrives in the response's `usage`
(`cache_write_tokens_details.ttl_30m_tokens` / `ttl_12h_tokens`), which
`rawResponse/completed` already carries as `usageMetadata.metadata`.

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

* `codex-rs/model-provider-info/src/model_provider_info_tests.rs`
  (`prompt_cache_diagnostics_follow_declared_capability`), `codex-rs/codex-api/src/sse/responses.rs`
  (`completed_carries_prompt_cache_diagnostics_as_received`) and
  `codex-rs/core/tests/suite/prompt_cache_diagnostics.rs`: the decision for every
  provider and auth, the comparison ID each request sends, and the diagnostics
  reaching the raw completed event.

* `codex-rs/model-provider-info/src/model_provider_info_tests.rs`
  (`static_prefix_cache_ttl_follows_declared_capability_never_on_codex_backend`) and
  `codex-rs/codex-api/src/common_prompt_cache_breakpoint_tests.rs`: no default, never on the
  Codex backend, the breakpoint's placement, byte parity without one, and continuations.

* `codex-rs/code-mode-diagnostics/src/tests.rs`: unclosed parens, brackets and
  blocks, a missing comma, a bad arrow function, unterminated strings and
  templates, a template substitution, multi-line cells, runtime errors from the
  stack (TypeError, JSON.parse, a frame inside a function, after the pragma),
  UTF-16 columns, long lines, tabs, CRLF, and errors left alone.
* `codex-rs/core/src/tools/code_mode/cell_sources_tests.rs`: the annotated error
  text, the pragma offset and the bounded per-cell store.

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
release for them: `git grep -n cacheAffinityKey <tag> -- codex-rs/app-server-protocol`
and the `responses_request_compression` function in `codex-rs/core/src/client.rs`;
drop the prompt-cache diagnostics patch once upstream sends `prompt_cache_options`
and forwards `prompt_cache_diagnostics` (`git grep -n prompt_cache_diagnostics <tag> -- codex-rs`),
and the static-opening patch once upstream places a lifetime-bearing breakpoint on the opening
(`git grep -n prompt_cache_breakpoint <tag> -- codex-rs`).
