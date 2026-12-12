//! Angelo fork: a process that runs with `--ignore-user-config` neither reads nor writes the person's
//! `$CODEX_HOME` configuration or instructions.
//!
//! The app-server marks the process once, when it applies the flag. Every shared writer of `$CODEX_HOME/config.toml`
//! (core's `ConfigEditsBuilder`, the plugin and marketplace edits here, the external-agent migration) checks
//! [`ensure_user_config_writable`] before it writes, so a writer added later is covered by calling the same check,
//! and a reload that re-reads the user layer from disk checks [`user_config_ignored`] first.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

static USER_CONFIG_IGNORED: AtomicBool = AtomicBool::new(false);

/// Why a write is refused while the process ignores the user config.
pub const USER_CONFIG_IGNORED_MESSAGE: &str = "this process runs with --ignore-user-config: it neither reads nor writes $CODEX_HOME/config.toml or AGENTS.md";

/// Marks this process as ignoring the person's `$CODEX_HOME` configuration and instructions. There is no way back:
/// the flag is a property of the process's launch.
pub fn mark_user_config_ignored() {
    USER_CONFIG_IGNORED.store(true, Ordering::SeqCst);
}

/// Whether this process ignores the person's `$CODEX_HOME` configuration and instructions.
pub fn user_config_ignored() -> bool {
    USER_CONFIG_IGNORED.load(Ordering::SeqCst)
}

/// `Err(PermissionDenied)` while the process ignores the user config; every writer of the person's
/// `$CODEX_HOME/config.toml` or instructions calls this first.
pub fn ensure_user_config_writable() -> std::io::Result<()> {
    if user_config_ignored() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            USER_CONFIG_IGNORED_MESSAGE,
        ));
    }
    Ok(())
}
