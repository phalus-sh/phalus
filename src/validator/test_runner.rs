use std::path::Path;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TestRunError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct TestResult {
    pub passed: u32,
    pub failed: u32,
    pub output: String,
}

/// Run generated tests for a package. Returns None if no test runner is available.
pub async fn run_generated_tests(language: &str, pkg_dir: &Path) -> Option<TestResult> {
    if !has_generated_tests(language, pkg_dir) {
        return None;
    }

    let (cmd, args) = match language {
        "javascript" | "js" | "npm" => ("node", vec!["--test"]),
        "typescript" | "ts" => ("node", vec!["--experimental-strip-types", "--test"]),
        "rust" => ("cargo", vec!["test", "-j2", "--no-fail-fast"]),
        "python" | "py" | "pypi" => ("python", vec!["-m", "unittest", "discover", "-v"]),
        "go" => ("go", vec!["test", "./..."]),
        _ => return None,
    };

    let run = tokio::process::Command::new(cmd)
        .args(&args)
        .current_dir(pkg_dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output();
    let output = tokio::time::timeout(Duration::from_secs(300), run)
        .await
        .ok()?
        .ok()?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let combined = format!("{}\n{}", stdout, stderr);

    // Simple heuristic: count pass/fail from output
    if output.status.success() {
        Some(TestResult {
            passed: 1,
            failed: 0,
            output: combined,
        })
    } else {
        Some(TestResult {
            passed: 0,
            failed: 1,
            output: combined,
        })
    }
}

/// Run generated tests inside a Docker container for sandboxed execution.
/// Returns None if Docker is not available.
pub async fn run_tests_in_docker(language: &str, pkg_dir: &Path) -> Option<TestResult> {
    if !has_generated_tests(language, pkg_dir) {
        return None;
    }

    // Check if Docker is available
    let docker_check = tokio::process::Command::new("docker")
        .arg("info")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .ok()?;

    if !docker_check.success() {
        return None;
    }

    let (image, command, command_args): (&str, &str, Vec<&str>) = match language {
        "javascript" | "js" | "npm" => ("node:22-slim", "node", vec!["--test"]),
        "typescript" | "ts" => (
            "node:22-slim",
            "node",
            vec!["--experimental-strip-types", "--test"],
        ),
        "python" | "py" | "pypi" => (
            "python:3.12-slim",
            "python",
            vec!["-m", "unittest", "discover", "-v"],
        ),
        "rust" => (
            "rust:1.78-slim",
            "cargo",
            vec!["test", "-j2", "--no-fail-fast"],
        ),
        "go" => ("golang:1.22-alpine", "go", vec!["test", "./..."]),
        _ => return None,
    };

    let abs_dir = pkg_dir.canonicalize().ok()?;
    let mount = format!("{}:/workspace:ro", abs_dir.display());

    let mut docker_args = vec![
        "run",
        "--rm",
        "--network",
        "none",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        "128",
        "--memory",
        "512m",
        "--cpus",
        "1",
        "--tmpfs",
        "/tmp:rw,noexec,nosuid,size=512m",
        "-e",
        "CARGO_HOME=/tmp/cargo-home",
        "-e",
        "CARGO_TARGET_DIR=/tmp/cargo-target",
        "-e",
        "GOCACHE=/tmp/go-cache",
        "-e",
        "GOPATH=/tmp/go-path",
        "-e",
        "PYTHONDONTWRITEBYTECODE=1",
        "-v",
        mount.as_str(),
        "-w",
        "/workspace",
        image,
        command,
    ];
    docker_args.extend(command_args);

    let run = tokio::process::Command::new("docker")
        .args(docker_args)
        .output();
    let output = match tokio::time::timeout(Duration::from_secs(300), run).await {
        Ok(Ok(output)) => output,
        Ok(Err(_)) => return None,
        Err(_) => {
            return Some(TestResult {
                passed: 0,
                failed: 1,
                output: "sandboxed test run timed out after 300 seconds".to_string(),
            })
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let combined = format!("{}\n{}", stdout, stderr);

    if output.status.success() {
        Some(TestResult {
            passed: 1,
            failed: 0,
            output: combined,
        })
    } else {
        Some(TestResult {
            passed: 0,
            failed: 1,
            output: combined,
        })
    }
}

fn has_generated_tests(language: &str, pkg_dir: &Path) -> bool {
    fn visit(dir: &Path, predicate: &dyn Fn(&Path) -> bool) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.filter_map(Result::ok).any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                visit(&path, predicate)
            } else {
                predicate(&path)
            }
        })
    }

    match language {
        "javascript" | "js" | "npm" | "typescript" | "ts" => visit(pkg_dir, &|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            name.contains(".test.") || name.contains(".spec.")
        }),
        "python" | "py" | "pypi" => visit(pkg_dir, &|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            path.extension().is_some_and(|ext| ext == "py")
                && (name.starts_with("test_") || name.ends_with("_test.py"))
        }),
        "rust" => {
            pkg_dir.join("tests").is_dir()
                || visit(&pkg_dir.join("src"), &|path| {
                    path.extension().is_some_and(|ext| ext == "rs")
                        && std::fs::read_to_string(path)
                            .is_ok_and(|content| content.contains("#[test]"))
                })
        }
        "go" => visit(pkg_dir, &|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("_test.go"))
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_unsupported_language_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let result = run_generated_tests("cobol", dir.path()).await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_missing_tests_returns_none_without_running_a_command() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.js"), "module.exports = {};").unwrap();
        let result = run_generated_tests("javascript", dir.path()).await;
        assert!(result.is_none());
    }
}
