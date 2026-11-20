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

/// Every non-test source file that names `config.toml` and writes a file either checks the marker or is listed here
/// with the reason it needs no check. A new writer of `$CODEX_HOME/config.toml` fails this test until it calls
/// `codex_config::ensure_user_config_writable` (or is listed with a reason).
#[test]
fn every_config_toml_writer_checks_the_marker() {
    const ALLOWED: &[(&str, &str)] = &[
        (
            "cli/src/main.rs",
            "names config.toml in help text only; its one write is a debug JSON output file",
        ),
        (
            "config/src/schema.rs",
            "writes the generated config.schema.json fixture, not a config.toml",
        ),
    ];
    const MARKER_CHECKS: &[&str] = &[
        "ensure_user_config_writable",
        "user_config_ignored",
        "refuse_ignored_user_config",
    ];
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut unguarded = Vec::new();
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
            let source = std::fs::read_to_string(&path).expect("read source");
            let source = source
                .split("#[cfg(test)]\nmod tests")
                .next()
                .unwrap_or_default();
            let names_config_toml =
                source.contains("CONFIG_TOML_FILE") || source.contains("\"config.toml\"");
            let writes = [
                "write_atomically(",
                "fs::write(",
                "File::create(",
                "OpenOptions::new(",
            ]
            .iter()
            .any(|call| source.contains(call));
            if !(names_config_toml && writes) {
                continue;
            }
            let relative = path
                .strip_prefix(&root)
                .expect("under the workspace")
                .to_string_lossy()
                .replace('\\', "/");
            let guarded = MARKER_CHECKS.iter().any(|check| source.contains(check));
            let allowed = ALLOWED.iter().any(|(file, _reason)| *file == relative);
            if !guarded && !allowed {
                unguarded.push(relative);
            }
        }
    }
    unguarded.sort();
    assert_eq!(unguarded, Vec::<String>::new());
}
