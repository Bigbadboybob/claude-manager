//! Standalone Rust-only probe. Run via cm-test-isolated, never the live HOME.
use std::{fs, path::Path, process::Command};
fn config_size(home: &Path, name: &str) -> Option<u64> {
    fs::metadata(home.join(".gemini/config").join(name))
        .ok()
        .map(|m| m.len())
}
#[test]
fn official_cli_preflight_creates_an_empty_mcp_config() {
    let binary = std::env::var("CM_AGY_REAL_BINARY").expect("explicit pinned binary required");
    let home = std::env::temp_dir().join(format!("agy-preflight-only-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(home.clone());
    fs::create_dir_all(home.join(".gemini/antigravity-cli/cache")).unwrap();
    fs::write(
        home.join(".gemini/antigravity-cli/settings.json"),
        r#"{"modelProvider":"gemini"}"#,
    )
    .unwrap();
    fs::write(home.join(".gemini/antigravity-cli/cache/onboarding.json"), r#"{"onboardingComplete":true,"consumerOnboardingComplete":true,"enterpriseOnboardingComplete":true}"#).unwrap();
    assert_eq!(config_size(&home, "mcp_config.json"), None);
    for arg in ["--version", "models"] {
        let output = Command::new(&binary)
            .arg(arg)
            .env_clear()
            .env("HOME", &home)
            .env("TMPDIR", &home)
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("GEMINI_API_KEY", "fake-offline-key")
            .env("GOOGLE_GEMINI_BASE_URL", "http://127.0.0.1:9")
            .output()
            .unwrap();
        assert!(output.status.success(), "official preflight {arg} failed");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains(if arg == "--version" {
            "1.5.21"
        } else {
            "gemini-4-neon"
        }));
        println!(
            "after {arg}: mcp_config.json={:?} bytes, hooks.json={:?} bytes",
            config_size(&home, "mcp_config.json"),
            config_size(&home, "hooks.json")
        );
    }
    assert_eq!(config_size(&home, "mcp_config.json"), Some(0));
}
