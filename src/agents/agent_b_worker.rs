//! Runs Agent B across an actual process or container boundary.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::audit::AuditEvent;
use crate::config::{PhalusConfig, RetryConfig};
use crate::{CspSpec, Implementation, TargetLanguage};

#[derive(Debug, Serialize, Deserialize)]
pub struct AgentBWorkerRequest {
    pub csp: CspSpec,
    pub license: String,
    pub target_language: TargetLanguage,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub max_tokens: u32,
    pub retry: RetryConfig,
}

#[derive(Debug, Serialize, Deserialize)]
struct AgentBWorkerResponse {
    implementation: Option<Implementation>,
    error: Option<String>,
}

/// Hidden CLI entry point for the isolated Agent B worker.
///
/// The CSP request intentionally contains no API keys. Agent B's credential is
/// supplied in a separate, ephemeral, mode-0600 file and deleted with the
/// worker's temporary directory.
pub async fn run_worker(
    request_path: &Path,
    api_key_path: &Path,
    output_dir: &Path,
    response_path: &Path,
) -> Result<()> {
    let request: AgentBWorkerRequest = serde_json::from_slice(
        &std::fs::read(request_path)
            .with_context(|| format!("failed to read {}", request_path.display()))?,
    )
    .with_context(|| format!("failed to parse {}", request_path.display()))?;
    let api_key = std::fs::read_to_string(api_key_path)
        .with_context(|| format!("failed to read {}", api_key_path.display()))?;

    let mut config = PhalusConfig::default();
    config.llm.agent_b_provider = request.provider;
    config.llm.agent_b_model = request.model;
    config.llm.agent_b_api_key = api_key.trim_end_matches(['\r', '\n']).to_string();
    config.llm.agent_b_base_url = request.base_url;
    config.llm.agent_b_max_tokens = request.max_tokens;
    config.llm.retry = request.retry;

    let result = super::agent_b_loop::run_agent_b_loop(
        &request.csp,
        &request.license,
        &request.target_language,
        &config,
        output_dir,
        None,
    )
    .await;
    config.llm.agent_b_api_key.clear();

    let response = match result {
        Ok(implementation) => AgentBWorkerResponse {
            implementation: Some(implementation),
            error: None,
        },
        Err(error) => AgentBWorkerResponse {
            implementation: None,
            error: Some(format!("{error:#}")),
        },
    };
    write_private(response_path, &serde_json::to_vec(&response)?)?;
    Ok(())
}

/// Execute Agent B in the requested isolation tier.
///
/// Process and container errors are fail-closed. Neither tier silently falls
/// back to context mode or to a weaker isolation boundary.
pub async fn run_isolated(
    csp: &CspSpec,
    license: &str,
    target_language: &TargetLanguage,
    config: &PhalusConfig,
    isolation_mode: &str,
    output_dir: &Path,
) -> Result<(Implementation, AuditEvent)> {
    let implementation = match isolation_mode {
        "process" => run_subprocess(csp, license, target_language, config, output_dir).await?,
        "container" => run_container(csp, license, target_language, config, output_dir).await?,
        "context" if config.isolation.allow_unsafe_context => {
            super::agent_b_loop::run_agent_b_loop(
                csp,
                license,
                target_language,
                config,
                output_dir,
                None,
            )
            .await?
        }
        "context" => bail!(
            "context isolation is disabled; set isolation.allow_unsafe_context=true to acknowledge same-process Agent B execution"
        ),
        other => bail!("unsupported isolation mode: {other}"),
    };

    Ok((
        implementation,
        crate::firewall::audit_event(csp, isolation_mode),
    ))
}

async fn run_subprocess(
    csp: &CspSpec,
    license: &str,
    target_language: &TargetLanguage,
    config: &PhalusConfig,
    output_dir: &Path,
) -> Result<Implementation> {
    std::fs::create_dir_all(output_dir)?;
    let output_dir = output_dir.canonicalize()?;
    let files = WorkerFiles::new(csp, license, target_language, config)?;
    let executable = std::env::current_exe().context("failed to locate phalus executable")?;
    let mut command = tokio::process::Command::new(executable);
    add_worker_args(
        &mut command,
        &files.request,
        &files.api_key,
        &output_dir,
        &files.response,
    );

    let output = run_with_timeout(command, config.isolation.timeout_secs, "process").await?;
    ensure_success("process", &output)?;
    read_response(&files.response)
}

async fn run_container(
    csp: &CspSpec,
    license: &str,
    target_language: &TargetLanguage,
    config: &PhalusConfig,
    output_dir: &Path,
) -> Result<Implementation> {
    let docker_ready = tokio::process::Command::new("docker")
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success());
    if !docker_ready {
        bail!("container isolation requested but Docker is unavailable");
    }

    std::fs::create_dir_all(output_dir)?;
    let output_dir = output_dir.canonicalize()?;
    let files = WorkerFiles::new(csp, license, target_language, config)?;
    let worker_mount = format!(
        "{}:/run/phalus-worker:ro",
        files.input_directory.path().display()
    );
    let response_mount = format!(
        "{}:/run/phalus-response:rw",
        files.response_directory.path().display()
    );
    let output_mount = format!("{}:/output:rw", output_dir.display());
    let pids_limit = config.isolation.pids_limit.to_string();
    let stop_timeout = config.isolation.timeout_secs.to_string();

    let mut command = tokio::process::Command::new("docker");
    command.args([
        "run",
        "--rm",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        &pids_limit,
        "--memory",
        &config.isolation.memory_limit,
        "--cpus",
        &config.isolation.cpu_limit,
        "--network",
        &config.isolation.network_mode,
        "--stop-timeout",
        &stop_timeout,
        "--tmpfs",
        "/tmp:rw,noexec,nosuid,size=64m",
        "-v",
        &worker_mount,
        "-v",
        &response_mount,
        "-v",
        &output_mount,
    ]);
    if let Some(user) = host_user(&output_dir) {
        command.arg("--user").arg(user);
    }
    command.args([
        &config.isolation.docker_image,
        "agent-b-worker",
        "--request",
        "/run/phalus-worker/request.json",
        "--api-key-file",
        "/run/phalus-worker/agent-b.key",
        "--output",
        "/output",
        "--response",
        "/run/phalus-response/response.json",
    ]);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = run_with_timeout(command, config.isolation.timeout_secs, "container").await?;
    ensure_success("container", &output)?;
    read_response(&files.response)
}

struct WorkerFiles {
    input_directory: tempfile::TempDir,
    response_directory: tempfile::TempDir,
    request: PathBuf,
    api_key: PathBuf,
    response: PathBuf,
}

impl WorkerFiles {
    fn new(
        csp: &CspSpec,
        license: &str,
        target_language: &TargetLanguage,
        config: &PhalusConfig,
    ) -> Result<Self> {
        let input_directory = tempfile::Builder::new()
            .prefix("phalus-agent-b-")
            .tempdir()?;
        let response_directory = tempfile::Builder::new()
            .prefix("phalus-agent-b-response-")
            .tempdir()?;
        let request = input_directory.path().join("request.json");
        let api_key = input_directory.path().join("agent-b.key");
        let response = response_directory.path().join("response.json");
        let request_body = AgentBWorkerRequest {
            csp: csp.clone(),
            license: license.to_string(),
            target_language: target_language.clone(),
            provider: config.llm.agent_b_provider.clone(),
            model: config.llm.agent_b_model.clone(),
            base_url: config.llm.agent_b_base_url.clone(),
            max_tokens: config.llm.agent_b_max_tokens,
            retry: config.llm.retry.clone(),
        };
        write_private(&request, &serde_json::to_vec(&request_body)?)?;
        write_private(&api_key, config.llm.agent_b_api_key.as_bytes())?;
        Ok(Self {
            input_directory,
            response_directory,
            request,
            api_key,
            response,
        })
    }
}

fn add_worker_args(
    command: &mut tokio::process::Command,
    request: &Path,
    api_key: &Path,
    output: &Path,
    response: &Path,
) {
    command
        .arg("agent-b-worker")
        .arg("--request")
        .arg(request)
        .arg("--api-key-file")
        .arg(api_key)
        .arg("--output")
        .arg(output)
        .arg("--response")
        .arg(response)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
}

async fn run_with_timeout(
    mut command: tokio::process::Command,
    timeout_secs: u64,
    mode: &str,
) -> Result<std::process::Output> {
    tokio::time::timeout(Duration::from_secs(timeout_secs), command.output())
        .await
        .with_context(|| format!("Agent B {mode} timed out after {timeout_secs}s"))?
        .with_context(|| format!("failed to start Agent B {mode}"))
}

fn ensure_success(mode: &str, output: &std::process::Output) -> Result<()> {
    if !output.status.success() {
        bail!(
            "Agent B {mode} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn read_response(path: &Path) -> Result<Implementation> {
    let response: AgentBWorkerResponse = serde_json::from_slice(
        &std::fs::read(path)
            .with_context(|| format!("Agent B did not write {}", path.display()))?,
    )?;
    match (response.implementation, response.error) {
        (Some(implementation), None) => Ok(implementation),
        (_, Some(error)) => bail!("Agent B worker failed: {error}"),
        _ => bail!("Agent B worker returned an invalid response"),
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(unix)]
fn host_user(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = path.metadata().ok()?;
    Some(format!("{}:{}", metadata.uid(), metadata.gid()))
}

#[cfg(not(unix))]
fn host_user(_path: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CspDocument;

    fn sample_csp() -> CspSpec {
        CspSpec {
            package_name: "demo".into(),
            package_version: "1.0.0".into(),
            documents: vec![CspDocument {
                filename: "01-overview.md".into(),
                content: "API".into(),
                content_hash: "hash".into(),
            }],
            generated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn request_file_excludes_all_api_keys() {
        let mut config = PhalusConfig::default();
        config.llm.agent_a_api_key = "agent-a-secret".into();
        config.llm.agent_b_api_key = "agent-b-secret".into();
        let files = WorkerFiles::new(&sample_csp(), "MIT", &TargetLanguage::Rust, &config).unwrap();
        let request = std::fs::read_to_string(&files.request).unwrap();
        assert!(!request.contains("agent-a-secret"));
        assert!(!request.contains("agent-b-secret"));
        assert_eq!(
            std::fs::read_to_string(&files.api_key).unwrap(),
            "agent-b-secret"
        );
    }

    #[tokio::test]
    async fn context_mode_is_rejected_without_explicit_opt_in() {
        let config = PhalusConfig::default();
        let directory = tempfile::tempdir().unwrap();
        let error = run_isolated(
            &sample_csp(),
            "MIT",
            &TargetLanguage::Rust,
            &config,
            "context",
            directory.path(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("context isolation is disabled"));
    }
}
