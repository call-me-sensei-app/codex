# Angelo's Codex fork

This branch (`angelo/rust-v0.164.0`) is a minimal fork of
[openai/codex](https://github.com/openai/codex) at tag `rust-v0.164.0`, the
latest stable Codex CLI release. Angelo, a Blender-based 3D app, bundles a
build of it and drives `codex app-server` over stdio. Angelo ships on the
latest stable release: each new one gets a branch `angelo/<tag>` with these
patches carried over. The previous base, `rust-v0.163.0`, is on
`angelo/rust-v0.163.0-roots`.

The fork carries three patches and will be retired as soon as upstream Codex
ships equivalents. Everything else is upstream code, unchanged. The upstream
`LICENSE` (Apache-2.0) and `NOTICE` apply to the whole tree.

## The patch: `cacheAffinityKey`

The ChatGPT backend reuses a cached prompt prefix by session affinity, not by
identical bytes. A fresh `thread/start` routes its requests by its own thread
ID, so its first request never reuses the prefix a previous thread with the
same startup context already cached.

Since 0.164.0 (openai/codex#55587) codex-core has the policy this needs:
`StartThreadOptions::prompt_cache_key` (`PromptCacheKey::SessionDerived`, the
default; `Custom(key)`; or `Omit`), inherited by child agents, delegates and
guardian reviews, and not persisted, so a host reapplies it on a cold resume.
The app-server protocol does not expose it. This patch does, and nothing more:

* `thread/start`, `thread/resume` and `thread/fork` accept an optional,
  experimental `cacheAffinityKey` (1-64 visible ASCII characters, validated
  before the thread is looked up). It becomes `PromptCacheKey::Custom`: the
  Responses `prompt_cache_key` and, below, the `session-id` header. The thread
  ID stays the identity everywhere else: the `thread-id` header,
  `client_metadata`, rollouts and telemetry.
* A resume without a key routes by the thread's own ID: pass the key on every
  `thread/resume` that should keep it. A key is ignored when the thread is
  already loaded.
* A fork without a key keeps the options it would have used (an ephemeral
  prediction fork routes by its parent's ID, as upstream).
* Without the field, behaviour is unchanged.

The one line of core this patch changes: a root thread with a custom key also
sends it as the `session-id` header (`ModelClient::responses_session_id`).
Upstream keeps that header the thread's own session ID under every policy, but
the ChatGPT backend routes cache affinity by the header (as the comment on that
function says), so the body key alone does not reach a warm cache. Measured on
2026-10-24 (this branch's base plus an opt-in switch for the header; Sol, a
ChatGPT Pro account, a ~33-39k-token static prefix, each trial a fresh
app-server process and a fresh thread): with the key in the body only, 1 of 15
first requests reused the prefix, no better than without a key (2 of 15); with
the key in the header too, 15 of 15 did (99.4-99.6% cached; 79% when Codex's
own startup context changed between trials). Subagents, guardian reviews and
other internal sessions keep their own session ID.

Upstream request: [openai/codex#21796](https://github.com/openai/codex/issues/21796).
Upstream does not accept external pull requests (`docs/contributing.md`), so
this fork contributes through that issue.

The 0.163 fork persisted the key in the rollout's session metadata
(`SessionMeta.cache_affinity_key`). This one does not, as upstream's policy
does not: threads created by the 0.163 build resume without their key unless the
host passes it.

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

## Tests

* `codex-rs/app-server/tests/suite/v2/thread_cache_affinity_key_tests.rs`:
  routing on start (legacy and paginated history), on resume after app-server
  restarts with, without and with another key, forks, validation of all three
  requests against an unknown thread, and the experimental-API gate.
* `codex-rs/core/tests/suite/prompt_cache_key.rs`
  (`prompt_cache_key_policy_applies_across_turns`): upstream's test of the three
  policies, with the `session-id` header expected to be the custom key.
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
release for them: `git grep -n -i "prompt_cache_key\|cacheAffinityKey" <tag> -- codex-rs/app-server-protocol codex-rs/app-server/src`,
whether a custom key also sets the `session-id` header
(`responses_session_id` in `codex-rs/core/src/client.rs`),
and the `responses_request_compression` function in `codex-rs/core/src/client.rs`.
