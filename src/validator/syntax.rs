pub fn syntax_check_command(language: &str) -> Option<(&'static str, Vec<&'static str>)> {
    match language {
        "javascript" | "js" => Some(("node", vec!["--check"])),
        "typescript" | "ts" => Some(("npx", vec!["tsc", "--noEmit"])),
        "rust" => Some(("cargo", vec!["check", "-j2"])),
        "python" | "py" => Some(("python", vec!["-m", "py_compile"])),
        "go" => Some(("go", vec!["build", "."])),
        _ => None,
    }
}

pub async fn run_syntax_check(
    language: &str,
    dir: &std::path::Path,
) -> Result<bool, std::io::Error> {
    let _ = (language, dir);
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "host syntax validation is disabled; use run_syntax_check_in_docker",
    ))
}

/// Run syntax/build validation inside a constrained, networkless container.
/// Returns `None` when Docker or the language is unavailable.
pub async fn run_syntax_check_in_docker(language: &str, dir: &std::path::Path) -> Option<bool> {
    let docker_ready = tokio::process::Command::new("docker")
        .arg("info")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .ok()?
        .success();
    if !docker_ready {
        return None;
    }

    let (image, check): (&str, &str) = match language {
        "javascript" | "js" => (
            "node:22-slim",
            "find . -type f -name '*.js' -exec node --check '{}' ';'",
        ),
        "typescript" | "ts" => (
            "node:22-slim",
            "find . -type f -name '*.ts' -exec node --experimental-strip-types --check '{}' ';'",
        ),
        "python" | "py" => ("python:3.12-slim", "python -m compileall -q ."),
        "rust" => ("rust:1.78-slim", "cargo check -j2"),
        "go" => ("golang:1.22-alpine", "go build ./..."),
        _ => return None,
    };
    let directory = dir.canonicalize().ok()?;
    let mount = format!("{}:/workspace:ro", directory.display());
    let run = tokio::process::Command::new("docker")
        .args([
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
            &mount,
            "-w",
            "/workspace",
            image,
            "sh",
            "-c",
            check,
        ])
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(300), run).await {
        Ok(Ok(output)) => Some(output.status.success()),
        Ok(Err(_)) => None,
        Err(_) => Some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_syntax_command_for_js() {
        let cmd = syntax_check_command("javascript");
        assert!(cmd.is_some());
        let (bin, args) = cmd.unwrap();
        assert_eq!(bin, "node");
        assert_eq!(args, vec!["--check"]);
    }

    #[test]
    fn test_syntax_command_for_rust() {
        let cmd = syntax_check_command("rust");
        assert!(cmd.is_some());
        let (bin, _) = cmd.unwrap();
        assert_eq!(bin, "cargo");
    }

    #[test]
    fn test_syntax_command_for_unknown() {
        assert!(syntax_check_command("brainfuck").is_none());
    }
}
