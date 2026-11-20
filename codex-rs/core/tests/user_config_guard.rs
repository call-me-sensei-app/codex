//! Angelo fork: core's ConfigEditsBuilder writers in a process marked by `codex_config::mark_user_config_ignored`
//! (`--ignore-user-config`). The marker is process-wide, so this is a test binary of its own.

use codex_core::config::set_project_trust_level;
use codex_protocol::config_types::TrustLevel;
use pretty_assertions::assert_eq;

#[test]
fn marked_process_records_no_project_trust() {
    codex_config::mark_user_config_ignored();
    let home = tempfile::TempDir::new().expect("temp dir");
    let project = tempfile::TempDir::new().expect("temp dir");
    let person_config = "model = \"the-person's\"\n";
    std::fs::write(home.path().join("config.toml"), person_config).expect("write config.toml");

    let err = set_project_trust_level(home.path(), project.path(), TrustLevel::Trusted)
        .expect_err("a marked process writes no project trust");
    assert!(
        format!("{err:#}").contains("--ignore-user-config"),
        "{err:#}"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("config.toml")).expect("read config.toml"),
        person_config
    );
}
