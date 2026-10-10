use std::process::Command;

use phalus::{Ecosystem, PackageMetadata, SimilarityReport, ValidationReport, Verdict};

fn report(score: f64, failure_reasons: Vec<String>) -> ValidationReport {
    ValidationReport {
        package: PackageMetadata {
            name: "validation-demo".into(),
            version: "1.0.0".into(),
            ecosystem: Ecosystem::Npm,
            description: None,
            license: Some("MIT".into()),
            repository_url: None,
            homepage_url: None,
            unpacked_size: None,
            registry_url: "https://registry.invalid/validation-demo".into(),
        },
        syntax_checked: true,
        syntax_ok: true,
        tests_executed: true,
        tests_passed: 1,
        tests_failed: 0,
        api_coverage: 1.0,
        license_ok: true,
        similarity_checked: true,
        similarity: SimilarityReport {
            token_similarity: score,
            name_overlap: score,
            string_overlap: score,
            structural_similarity: score,
            overall_score: score,
            threshold: 0.7,
        },
        failure_reasons,
        verdict: Verdict::Fail,
    }
}

fn write_report(root: &std::path::Path, report: &ValidationReport) {
    let package_dir = root.join("validation-demo");
    std::fs::create_dir_all(&package_dir).unwrap();
    std::fs::write(
        package_dir.join("validation.json"),
        serde_json::to_vec_pretty(report).unwrap(),
    )
    .unwrap();
}

#[test]
fn validate_can_relax_only_a_recorded_similarity_failure() {
    let directory = tempfile::tempdir().unwrap();
    write_report(
        directory.path(),
        &report(0.8, vec!["similarity 0.800 exceeds threshold 0.700".into()]),
    );

    let output = Command::new(env!("CARGO_BIN_EXE_phalus"))
        .arg("validate")
        .arg(directory.path())
        .arg("--similarity-threshold")
        .arg("0.9")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "validate failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("PASS validation-demo"));
}

#[test]
fn validate_preserves_recorded_non_similarity_failures() {
    let directory = tempfile::tempdir().unwrap();
    write_report(
        directory.path(),
        &report(0.1, vec!["tests were requested but not executed".into()]),
    );

    let output = Command::new(env!("CARGO_BIN_EXE_phalus"))
        .arg("validate")
        .arg(directory.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("FAIL validation-demo"));
}

#[test]
fn validate_fails_when_validation_evidence_is_missing() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("validation-demo")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_phalus"))
        .arg("validate")
        .arg(directory.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("FAIL validation-demo (missing or invalid validation evidence"));
}
