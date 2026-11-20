//! Angelo fork: `codex_config::user_config_guard` in a process of its own. The marker is process-wide, so these tests
//! live in their own test binary (a separate process) instead of beside the crate's unit tests.

use std::path::Path;
use std::path::PathBuf;

use codex_config::MarketplaceConfigUpdate;
use codex_config::mark_user_config_ignored;
use codex_config::record_user_marketplace;
use codex_config::remove_user_marketplace_config;
use codex_config::set_user_plugin_enabled;
use pretty_assertions::assert_eq;

const PERSON_CONFIG: &str = "model = \"the-person's\"\n\n[marketplaces.theirs]\nsource_type = \"git\"\nsource = \"https://example.invalid/theirs.git\"\n";

fn assert_refused(result: std::io::Result<impl std::fmt::Debug>, home: &Path, what: &str) {
    let err = match result {
        Ok(value) => panic!("{what} wrote under the marker: {value:?}"),
        Err(err) => err,
    };
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{what}");
    assert!(
        err.to_string().contains("--ignore-user-config"),
        "{what}: {err}"
    );
    let config = std::fs::read_to_string(home.join("config.toml"))
        .unwrap_or_else(|err| panic!("{what}: read config.toml: {err}"));
    assert_eq!(config, PERSON_CONFIG, "{what}");
}

#[tokio::test]
async fn marked_process_writes_no_plugin_or_marketplace_entry() {
    mark_user_config_ignored();
    let home = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(home.path().join("config.toml"), PERSON_CONFIG).expect("write config.toml");

    assert_refused(
        set_user_plugin_enabled(home.path(), "x@y".to_string(), /*enabled*/ true).await,
        home.path(),
        "set_user_plugin_enabled",
    );
    assert_refused(
        record_user_marketplace(
            home.path(),
            "added",
            &MarketplaceConfigUpdate {
                source_type: "git",
                source: "https://example.invalid/added.git",
                ref_name: None,
                sparse_paths: &[],
            },
        ),
        home.path(),
        "record_user_marketplace",
    );
    assert_refused(
        remove_user_marketplace_config(home.path(), "theirs"),
        home.path(),
        "remove_user_marketplace_config",
    );
}

/// Every non-test source file that refers to the user's `config.toml` (by name, `CONFIG_TOML_FILE`,
/// `get_user_config_file` or `user_config_path(`) and writes a file (`write_atomically(`, `fs::write(`,
/// `File::create(`, `OpenOptions::new(`, `persist(`) either checks the marker somewhere in the file or is listed here
/// with the reason it needs no check. The check is per file: a file that checks the marker once passes for all its
/// writes, so this catches a new writer file, not a new unguarded write inside a guarded one. Listed files that no
/// longer match fail too, so the list cannot go stale.
#[test]
fn every_config_toml_writer_checks_the_marker() {
    if std::env::var_os("TEST_SRCDIR").is_some() {
        // Bazel runs tests from its runfiles, without the workspace sources this scan reads (CARGO_MANIFEST_DIR
        // names the build worker): the cargo run of this test covers it.
        eprintln!("skipped under Bazel: the workspace sources are not in the runfiles");
        return;
    }
    const ALLOWED: &[(&str, &str)] = &[
        (
            "cli/src/main.rs",
            "names CONFIG_TOML_FILE only to print its path in a warning; its write is a debug trace's JSON output",
        ),
        (
            "tui/src/screen_reader.rs",
            "the interactive TUI's screen-reader detection; the TUI never runs in a process the flag marks \
             (codex app-server and codex exec)",
        ),
    ];
    const NAMES: &[&str] = &[
        "CONFIG_TOML_FILE",
        "\"config.toml\"",
        "get_user_config_file",
        "user_config_path(",
    ];
    const WRITES: &[&str] = &[
        "write_atomically(",
        "fs::write(",
        "File::create(",
        "OpenOptions::new(",
        "persist(",
    ];
    const MARKER_CHECKS: &[&str] = &[
        "ensure_user_config_writable",
        "user_config_ignored",
        "refuse_ignored_user_config",
    ];
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut unguarded = Vec::new();
    let mut matched_allowed = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if path.is_dir() {
                if !matches!(
                    name,
                    "target" | "tests" | "vendor" | "node_modules" | ".git"
                ) && !name.ends_with("_tests")
                {
                    stack.push(path);
                }
                continue;
            }
            if !name.ends_with(".rs")
                || name.ends_with("_tests.rs")
                || name.ends_with("_test.rs")
                || name == "tests.rs"
                || name.contains("test_support")
            {
                continue;
            }
            // A CRLF checkout (Windows, core.autocrlf) reads the same; only an inline test module is cut, never
            // the code after a `mod tests;` declaration.
            let source = std::fs::read_to_string(&path)
                .expect("read source")
                .replace("\r\n", "\n");
            let source = source
                .split("#[cfg(test)]\nmod tests {")
                .next()
                .unwrap_or_default();
            let names = NAMES.iter().any(|token| source.contains(token));
            let writes = WRITES.iter().any(|token| source.contains(token));
            if !(names && writes) {
                continue;
            }
            let relative = path
                .strip_prefix(&root)
                .expect("under the workspace")
                .to_string_lossy()
                .replace('\\', "/");
            if ALLOWED.iter().any(|(file, _reason)| *file == relative) {
                matched_allowed.push(relative);
            } else if !MARKER_CHECKS.iter().any(|check| source.contains(check)) {
                unguarded.push(relative);
            }
        }
    }
    unguarded.sort();
    assert_eq!(
        unguarded,
        Vec::<String>::new(),
        "writers without a marker check"
    );
    let mut stale: Vec<&str> = ALLOWED
        .iter()
        .map(|(file, _reason)| *file)
        .filter(|file| !matched_allowed.iter().any(|matched| matched == file))
        .collect();
    stale.sort();
    assert_eq!(
        stale,
        Vec::<&str>::new(),
        "allowlist entries that no longer match"
    );
}
