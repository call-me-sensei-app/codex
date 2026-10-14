# Angelo's Codex fork

This branch (`angelo/cache-affinity-key`) is a minimal fork of
[openai/codex](https://github.com/openai/codex) at tag `rust-v0.162.0-alpha.17.2`,
the Codex CLI release Angelo's release gates verified. Angelo, a Blender-based
3D app, bundles a build of it and drives `codex app-server` over stdio.

The fork exists for one feature and will be retired as soon as upstream Codex
ships an equivalent. Everything else is upstream code, unchanged. The upstream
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

## Tests

* `codex-rs/app-server/tests/suite/v2/thread_cache_affinity_key_tests.rs`:
  routing on start (legacy and paginated history), persistence and replacement
  across app-server restarts, forks, validation and the experimental-API gate.
* `codex-rs/core/src/session/tests.rs`
  (`cache_affinity_key_routes_root_and_ephemeral_fork_requests`): request body
  and headers of a keyed root thread, the persisted session metadata, and the
  routing of ephemeral and durable forks made without a key.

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
`codex`. The patch does not touch it, so the upstream build of the same release
works unchanged; building it here also needs the prebuilt V8 archive that the
`v8` crate downloads.

## Retiring the fork

When upstream ships an equivalent, Angelo switches back to the upstream Codex
CLI and this branch is no longer maintained.
