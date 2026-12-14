//! Antigravity PTY launches and process-verified conversation identity.
//! No credential files are inspected. `agy models` owns authentication.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const SUPPORTED_VERSIONS: &[&str] = &["1.5.21", "1.5.25"];
pub const MODEL: &str = "gemini-4-neon";
pub const EFFORT: &str = "xhigh";
/// Bound for the launched process to load CM tools before initial input.
pub const MCP_READINESS_MAX: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub binary: PathBuf,
}

pub fn require_enabled(config: &Config) -> Result<(), String> {
    if config.enabled {
        Ok(())
    } else {
        Err("antigravity is disabled on this host; opt in with [antigravity] enabled = true in daemon.toml".into())
    }
}

pub fn unsupported(operation: &str) -> String {
    format!("antigravity {operation} is not supported")
}

pub fn app_data() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".gemini/antigravity-cli"))
}

pub fn transcript_path(id: &str) -> Option<PathBuf> {
    // Exact UUID spelling prevents traversal and aliasing the same conversation.
    if uuid::Uuid::parse_str(id).ok()?.to_string() != id {
        return None;
    }
    Some(
        app_data()?
            .join("brain")
            .join(id)
            .join(".system_generated/logs/transcript_full.jsonl"),
    )
}

/// Validate both the lexical layout and physical containment (including symlinks).
pub fn validate_binding(
    id: &str,
    reported: &str,
    worktree: &Path,
    workspaces: &[PathBuf],
) -> Result<(), String> {
    let expected = transcript_path(id).ok_or("antigravity report has an invalid conversationId")?;
    if expected.as_os_str() != std::ffi::OsStr::new(reported) {
        return Err(
            "antigravity transcriptPath must be the exact conversation transcript_full.jsonl path"
                .into(),
        );
    }
    let cwd =
        fs::canonicalize(worktree).map_err(|_| "antigravity session worktree is unavailable")?;
    if !workspaces
        .iter()
        .any(|p| fs::canonicalize(p).ok().as_ref() == Some(&cwd))
    {
        return Err("antigravity workspacePaths does not contain the session worktree".into());
    }
    let brain = app_data().ok_or("HOME is unset")?.join("brain");
    if fs::symlink_metadata(&brain).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err("antigravity brain directory must not be a symlink".into());
    }
    let root =
        fs::canonicalize(&brain).map_err(|_| "antigravity brain directory is unavailable")?;
    // SessionStart may precede file creation; inspect every existing component.
    let mut current = root.clone();
    for component in expected.strip_prefix(&brain).unwrap().components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err("antigravity transcript path contains a symlink".into())
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("antigravity transcript path cannot be inspected".into()),
        }
    }
    Ok(())
}

/// Only a daemon-recorded binding can authorize a resume: agy silently
/// creates a different conversation when handed an unknown ID.
pub fn validate_resume(
    record: &crate::resume_identity::Record,
    workspace_id: &str,
    worktree: &Path,
    id: &str,
    recorded_path: Option<&str>,
) -> Result<PathBuf, String> {
    if record.entry.session_type != "antigravity" || record.workspace_id != workspace_id
        || record.worktree_path != worktree || record.entry.transcript_id.as_deref() != Some(id)
    {
        return Err("antigravity resume provenance or original workspace does not match".into());
    }
    let path = transcript_path(id).ok_or("invalid antigravity conversation id")?;
    if recorded_path != path.to_str() || record.entry.transcript_path.as_deref() != path.to_str() {
        return Err("antigravity resume transcript does not match its recorded binding".into());
    }
    validate_binding(id, path.to_str().ok_or("invalid transcript path")?, worktree, &[worktree.to_path_buf()])?;
    if !path.is_file() {
        return Err("antigravity resume transcript is missing".into());
    }
    // Official 1.5.21 and 1.5.25 fake-model root transcripts begin with
    // a USER_INPUT step (step_index/source/type/status/created_at/content),
    // which contains no conversation or root ID to compare. The trusted
    // binding is the recorded UUID/path/workspace plus the launched-root
    // verification; transcript content is within the same-user trust boundary.
    let conversations = app_data().ok_or("HOME is unset")?.join("conversations");
    let database = conversations.join(format!("{id}.db"));
    if fs::symlink_metadata(&conversations).map_or(true, |m| !m.is_dir() || m.file_type().is_symlink())
        || fs::symlink_metadata(&database).map_or(true, |m| !m.is_file() || m.file_type().is_symlink())
    {
        return Err("antigravity resume conversation database is missing or untrusted".into());
    }
    Ok(path)
}

/// Avoid a hung login holding a control RPC. Discard stderr: CLI auth details
/// belong in the Owner's CLI, never CM logs or error responses.
fn probe(binary: &Path, args: &[&str]) -> Result<String, String> {
    let arg = args[0];
    let output = tempfile::tempfile().map_err(|e| e.to_string())?;
    let mut child = Command::new(binary)
        .args(args)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(|e| e.to_string())?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("antigravity {arg} failed: {e}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            if !status.success() {
                return Err(format!(
                    "antigravity {arg} failed; complete sign-in with the official CLI"
                ));
            }
            use std::io::{Read, Seek};
            let mut output = output;
            output.rewind().map_err(|e| e.to_string())?;
            let mut text = String::new();
            output
                .take(1024 * 1024)
                .read_to_string(&mut text)
                .map_err(|e| e.to_string())?;
            return Ok(text);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "antigravity {arg} timed out; complete sign-in with the official CLI"
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn validate_version(output: &str) -> Result<(), String> {
    let version = output.trim();
    if SUPPORTED_VERSIONS.contains(&version) {
        Ok(())
    } else {
        Err(format!(
            "antigravity binary version {version:?} is not supported; allowed versions: {}",
            SUPPORTED_VERSIONS.join(", ")
        ))
    }
}

fn installed_image(config: &Config) -> Result<(crate::antigravity_provenance::Executable, fs::File, PathBuf), String> {
    require_enabled(config)?;
    if !config.binary.is_absolute() || !config.binary.is_file() {
        return Err(
            "antigravity binary must name an installed absolute path in daemon.toml".into(),
        );
    }
    let (executable, image) = crate::antigravity_provenance::Executable::open(&config.binary)?;
    use std::os::fd::AsRawFd;
    let image_path = PathBuf::from(format!("/proc/{}/fd/{}", std::process::id(), image.as_raw_fd()));
    let version = probe(&image_path, &["--version"])?;
    validate_version(&version)?;
    Ok((executable, image, image_path))
}

/// Only the CLI knows the signed-in account. Never return raw CLI output,
/// provider messages, or credentials to the viewer.
pub(crate) fn usage(config: &Config) -> Result<Value, String> {
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(PathBuf, Instant, Value)>> = Mutex::new(None);
    require_enabled(config)?;
    // Coalesce concurrent viewers without holding the daemon state lock.
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((path, at, data)) = cache.as_ref() {
        if path == &config.binary && at.elapsed() < Duration::from_secs(30) {
            return Ok(data.clone());
        }
    }
    let (_, _image, path) = installed_image(config)?;
    let output = probe(&path, &["usage", "--json"])?;
    let data = parse_usage(&output, chrono::Utc::now().timestamp())?;
    *cache = Some((config.binary.clone(), Instant::now(), data.clone()));
    Ok(data)
}

fn parse_usage(output: &str, read_at: i64) -> Result<Value, String> {
    const INVALID: &str = "Antigravity returned no usable quota data";
    let result: Value = serde_json::from_str(output).map_err(|_| INVALID)?;
    if result["status"] != "SUCCESS" {
        return Err(INVALID.into());
    }
    let mut groups = Vec::new();
    for group in result["command"]["data"]["groups"].as_array().ok_or(INVALID)? {
        let Some(name) = group["name"].as_str().map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 100 && !s.chars().any(char::is_control))
        else { continue };
        let mut limits = Vec::new();
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            let minutes = match bucket["window"].as_str() {
                Some("weekly") => 10080,
                Some("5h") => 300,
                _ => continue,
            };
            let Some(remaining) = bucket["remaining_fraction"].as_f64()
                .filter(|v| (0.0..=1.0).contains(v)) else { continue };
            // A full, as-yet unused window may have no reset or an epoch sentinel.
            let resets_at = bucket["reset_time"].as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|t| t.timestamp()).filter(|t| *t > 0);
            limits.push(json!({"kind":bucket["window"], "window_minutes":minutes,
                "percent":(1.0 - remaining) * 100.0, "read_at":read_at, "resets_at":resets_at,
                "switch_at":100.0}));
        }
        if !limits.is_empty() {
            groups.push(json!({"name":name, "limits":limits}));
        }
    }
    if groups.is_empty() { return Err(INVALID.into()); }
    Ok(json!({"groups":groups}))
}

/// Probe one immutable descriptor image and return the identity runtime
/// admission must verify before acknowledging this launch.
pub fn preflight(config: &Config, model: &str, effort: &str) -> Result<crate::antigravity_provenance::Executable, String> {
    let (executable, image, image_path) = installed_image(config)?;
    let onboarding = app_data()
        .ok_or("HOME is unset")?
        .join("cache/onboarding.json");
    let value: Value = fs::read(&onboarding)
        .ok()
        .and_then(|s| serde_json::from_slice(&s).ok())
        .ok_or("antigravity onboarding is incomplete; Owner must run agy and review its terms")?;
    if value.get("onboardingComplete").and_then(Value::as_bool) != Some(true) {
        return Err(
            "antigravity onboarding is incomplete; Owner must run agy and review its terms".into(),
        );
    }
    let models = probe(&image_path, &["models"])?;
    if !models
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .any(|m| m == model || m == format!("{model}-{effort}"))
    {
        return Err(format!("antigravity requested model {model} is not listed by agy models; check sign-in and model availability"));
    }
    drop(image);
    Ok(executable)
}

static INSTALL: Mutex<()> = Mutex::new(());

fn read_config_document(path: &Path) -> Result<Value, String> {
    match fs::read(path) {
        // The official 1.5.21 `models` preflight creates an empty MCP
        // config on a fresh HOME. It has the same meaning as an absent
        // config; malformed nonblank JSON must still be preserved/refused.
        Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Ok(json!({})),
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn update_json(path: &Path, key: &str, value: Value) -> Result<(), String> {
    let mut document = read_config_document(path)?;
    document
        .as_object_mut()
        .ok_or_else(|| format!("{}: antigravity config must be a JSON object", path.display()))?
        .insert(key.into(), value);
    let parent = path.parent().ok_or("config has no parent")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    use std::io::Write;
    tmp.write_all(&serde_json::to_vec_pretty(&document).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    tmp.persist(path).map_err(|e| e.to_string())?;
    Ok(())
}

/// Own only the claude-manager entry/group; never touch settings or credentials.
pub fn install(server_override: Option<&str>) -> Result<(), String> {
    let _guard = INSTALL.lock().unwrap_or_else(|p| p.into_inner());
    let server = crate::mcp_config::resolve_server_path(server_override)
        .ok_or("antigravity CM MCP server not found")?;
    let hook = server
        .parent()
        .ok_or("MCP path has no parent")?
        .join("hooks/cm_agy_hook.py");
    if !server.is_file() || !hook.is_file() {
        return Err("antigravity CM MCP server or cm_agy_hook.py is missing".into());
    }
    let launcher = crate::mcp_config::ensure_launcher(&server).map_err(|e| e.to_string())?;
    let config =
        PathBuf::from(std::env::var_os("HOME").ok_or("HOME is unset")?).join(".gemini/config");
    let mcp = config.join("mcp_config.json");
    // MCP uses an enclosing mcpServers object; preserve sibling servers and keys.
    let mut servers = read_config_document(&mcp)?
        .get("mcpServers").cloned().unwrap_or_else(|| json!({}));
    servers
        .as_object_mut()
        .ok_or_else(|| format!("{}: mcpServers must be an object", mcp.display()))?
        .insert(
            "claude-manager".into(),
            json!({
                "command": launcher, "args": [], "env": {"CM_AGENT_ENGINE":"antigravity"},
                "tools": {"ping": {"eager": true}, "list_sessions": {"eager": true}},
            }),
        );
    update_json(&mcp, "mcpServers", servers)?;
    let command = format!(
        "'{}' 'hooks/cm_agy_hook.py'",
        launcher.to_string_lossy().replace('\'', "'\\''")
    );
    let mut hooks = serde_json::Map::new();
    for event in [
        "SessionStart",
        "PreInvocation",
        "PostInvocation",
        "Stop",
        "PreToolUse",
        "PostToolUse",
    ] {
        let handler = json!({"type":"command", "command": format!("{command} {event}")});
        hooks.insert(
            event.into(),
            if event.ends_with("ToolUse") {
                json!([{"matcher":"*", "hooks":[handler]}])
            } else {
                json!([handler])
            },
        );
    }
    update_json(
        &config.join("hooks.json"),
        "claude-manager",
        Value::Object(hooks),
    )
}

pub fn launch(
    config: &Config,
    uid: &str,
    worktree: &Path,
    model: &str,
    effort: &str,
    server: Option<&str>,
    resume: Option<&str>,
) -> Result<(String, Vec<String>, Option<String>, crate::antigravity_provenance::Executable), String> {
    if model.to_ascii_lowercase().contains("orchestrator") {
        return Err(unsupported("Orchestrator model selection"));
    }
    let executable = preflight(config, model, effort)?;
    install(server)?;
    let log_dir = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is unset")?)
        .join(".cm/antigravity")
        .join(uid);
    fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    let mut args = vec!["--model".into(), model.into(), "--effort".into(), effort.into(),
        "--dangerously-skip-permissions".into(), "--settings".into(),
        json!({"trustedWorkspaces":[worktree], "useG1Credits":false, "artifactReviewPolicy":"always-proceed", "enableTerminalSandbox":false}).to_string(),
        "--log-file".into(), log_dir.join("cli.log").to_string_lossy().into_owned(),
        format!("--csrf_token={}", uuid::Uuid::new_v4())];
    if let Some(id) = resume {
        if transcript_path(id).is_none() {
            return Err("invalid antigravity conversation id".into());
        }
        args.push(format!("--conversation={id}"));
    }
    Ok((config.binary.to_string_lossy().into_owned(), args, None, executable))
}

pub fn add_env(env: &mut BTreeMap<String, String>) {
    env.insert("CM_AGENT_ENGINE".into(), "antigravity".into());
    env.insert("AGY_CLI_OSC7501".into(), "on".into());
    env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into());
}

#[cfg(test)]
mod tests {
    use super::validate_version;

    #[test]
    fn antigravity_usage_handles_multiple_groups_reset_sentinels_and_missing_buckets() {
        let reply = serde_json::json!({
            "status":"SUCCESS","response":"private provider text",
            "command":{"data":{"groups":[
                {"name":"Gemini Models","buckets":[
                    {"window":"weekly","remaining_fraction":0.25,"reset_time":"2026-12-21T01:56:55Z"},
                    {"window":"5h","remaining_fraction":0.5,"reset_time":"1970-01-01T00:00:00Z"}]},
                {"name":"Claude and GPT models","buckets":[
                    {"window":"weekly","remaining_fraction":1},
                    {"window":"5h","remaining_fraction":-1},
                    {"window":"other","remaining_fraction":0.5}]}
            ]}}
        });
        let data = super::parse_usage(&reply.to_string(), 123).unwrap();
        assert!(!data.to_string().contains("private"));
        let groups = data["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        let week = &groups[0]["limits"][0];
        assert_eq!(week["percent"], 75.0);
        assert_eq!(week["read_at"], 123);
        assert_eq!(week["window_minutes"], 10080);
        assert!(week["resets_at"].as_i64().unwrap() > 0);
        assert_eq!(groups[0]["limits"][1]["window_minutes"], 300);
        assert!(groups[0]["limits"][1]["resets_at"].is_null());
        assert_eq!(groups[1]["limits"].as_array().unwrap().len(), 1);
        assert_eq!(groups[1]["limits"][0]["percent"], 0.0);
        assert!(super::parse_usage(r#"{"status":"ERROR","response":"secret"}"#, 1).unwrap_err().find("secret").is_none());
        assert!(super::parse_usage("{}", 1).is_err());
    }

    #[test]
    fn only_allow_explicitly_supported_cli_versions() {
        for version in ["1.5.21\n", "1.5.25\n"] {
            assert!(validate_version(version).is_ok(), "{version:?}");
        }
        for version in ["1.5.24", "1.5.26", "1.5.25-dev", "1.5.26 1.5.25", ""] {
            let error = validate_version(version).unwrap_err();
            assert!(error.contains(&format!("{version:?}")), "{error}");
            assert!(error.contains("1.5.21, 1.5.25"), "{error}");
        }
    }
}
