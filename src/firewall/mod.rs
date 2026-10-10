//! Clean-room boundary helpers.
//!
//! Agent B execution is isolated by `agents::agent_b_worker`. The crossing
//! helper remains available for callers that only need to transfer a CSP, but
//! all modes are fail-closed and never downgrade silently.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use crate::audit::AuditEvent;
use crate::CspSpec;

#[derive(Debug, Clone)]
pub struct ContainerConfig {
    pub image: String,
    pub memory_limit: String,
    pub cpu_limit: String,
    pub timeout_secs: u64,
    pub network_mode: String,
    pub pids_limit: u32,
}

impl Default for ContainerConfig {
    fn default() -> Self {
        Self {
            image: "ghcr.io/phalus-sh/phalus:latest".to_string(),
            memory_limit: "256m".to_string(),
            cpu_limit: "1.0".to_string(),
            timeout_secs: 7200,
            network_mode: "bridge".to_string(),
            pids_limit: 64,
        }
    }
}

/// Transfer a CSP through the selected boundary without running Agent B.
/// Prefer `agents::agent_b_worker::run_isolated` for the full clean-room flow.
pub async fn cross_firewall(
    csp: CspSpec,
    isolation_mode: &str,
    container_config: &ContainerConfig,
) -> Result<(CspSpec, AuditEvent)> {
    let transferred = match isolation_mode {
        "context" => csp,
        "process" => process_roundtrip(csp)?,
        "container" => container_roundtrip(csp, container_config).await?,
        other => bail!("unsupported isolation mode: {other}"),
    };
    let event = audit_event(&transferred, isolation_mode);
    Ok((transferred, event))
}

/// Create the audit record only after the requested boundary has succeeded.
pub fn audit_event(csp: &CspSpec, isolation_mode: &str) -> AuditEvent {
    let (checksums, documents_transferred) = compute_checksums(csp);
    AuditEvent::FirewallCrossing {
        package: format!("{}@{}", csp.package_name, csp.package_version),
        documents_transferred,
        sha256_checksums: checksums,
        isolation_mode: isolation_mode.to_string(),
        source_code_accessed: false,
    }
}

fn process_roundtrip(csp: CspSpec) -> Result<CspSpec> {
    let directory = tempfile::Builder::new()
        .prefix("phalus-firewall-")
        .tempdir()?;
    let path = directory.path().join("csp.json");
    let serialized = serde_json::to_vec(&csp)?;
    write_private(&path, &serialized)?;
    let read_back = std::fs::read(&path)?;
    if Sha256::digest(&serialized) != Sha256::digest(&read_back) {
        bail!("CSP changed while crossing the process boundary");
    }
    serde_json::from_slice(&read_back).context("failed to deserialize CSP after process crossing")
}

async fn container_roundtrip(csp: CspSpec, config: &ContainerConfig) -> Result<CspSpec> {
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

    let directory = tempfile::Builder::new()
        .prefix("phalus-firewall-")
        .tempdir()?;
    let input = directory.path().join("input");
    let output = directory.path().join("output");
    std::fs::create_dir(&input)?;
    std::fs::create_dir(&output)?;
    let input_path = input.join("csp.json");
    let output_path = output.join("csp.json");
    let serialized = serde_json::to_vec(&csp)?;
    write_private(&input_path, &serialized)?;

    let input_mount = format!("{}:/input:ro", input.display());
    let output_mount = format!("{}:/output:rw", output.display());
    let pids_limit = config.pids_limit.to_string();
    let stop_timeout = config.timeout_secs.to_string();
    let run = tokio::process::Command::new("docker")
        .args([
            "run",
            "--rm",
            "--read-only",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--network",
            &config.network_mode,
            "--memory",
            &config.memory_limit,
            "--cpus",
            &config.cpu_limit,
            "--pids-limit",
            &pids_limit,
            "--stop-timeout",
            &stop_timeout,
            "-v",
            &input_mount,
            "-v",
            &output_mount,
            "--entrypoint",
            "cp",
            &config.image,
            "/input/csp.json",
            "/output/csp.json",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output_result = tokio::time::timeout(Duration::from_secs(config.timeout_secs), run)
        .await
        .with_context(|| {
            format!(
                "container firewall timed out after {}s",
                config.timeout_secs
            )
        })??;
    if !output_result.status.success() {
        bail!(
            "container firewall exited with {}: {}",
            output_result.status,
            String::from_utf8_lossy(&output_result.stderr).trim()
        );
    }

    let read_back = std::fs::read(&output_path)
        .with_context(|| format!("container did not produce {}", output_path.display()))?;
    if Sha256::digest(&serialized) != Sha256::digest(&read_back) {
        bail!("CSP changed while crossing the container boundary");
    }
    serde_json::from_slice(&read_back).context("failed to deserialize CSP after container crossing")
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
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

fn compute_checksums(csp: &CspSpec) -> (HashMap<String, String>, Vec<String>) {
    let mut checksums = HashMap::new();
    let mut document_names = Vec::new();
    for document in &csp.documents {
        checksums.insert(
            document.filename.clone(),
            format!("{:x}", Sha256::digest(document.content.as_bytes())),
        );
        document_names.push(document.filename.clone());
    }
    (checksums, document_names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CspDocument;

    fn sample_csp() -> CspSpec {
        CspSpec {
            package_name: "lodash".into(),
            package_version: "4.17.21".into(),
            documents: vec![CspDocument {
                filename: "02-api-surface.json".into(),
                content: "{}".into(),
                content_hash: "hash".into(),
            }],
            generated_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn process_crossing_roundtrips_and_records_requested_mode() {
        let (result, event) = cross_firewall(sample_csp(), "process", &Default::default())
            .await
            .unwrap();
        assert_eq!(result.package_name, "lodash");
        let AuditEvent::FirewallCrossing { isolation_mode, .. } = event else {
            panic!("expected firewall event");
        };
        assert_eq!(isolation_mode, "process");
    }

    #[tokio::test]
    async fn unknown_mode_is_rejected() {
        let error = cross_firewall(sample_csp(), "typo", &Default::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unsupported isolation mode"));
    }

    #[tokio::test]
    async fn container_failure_never_downgrades() {
        let config = ContainerConfig {
            image: "invalid.example/phalus/definitely-not-a-real-image:never".into(),
            timeout_secs: 1,
            ..Default::default()
        };
        let result = cross_firewall(sample_csp(), "container", &config).await;
        assert!(result.is_err());
    }
}
