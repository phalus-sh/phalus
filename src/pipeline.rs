use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, Mutex};

use crate::agents::analyzer;
use crate::agents::builder;
use crate::agents::provider::{LlmProvider, ProviderKind};
use crate::audit::{AuditEvent, AuditLogger};
use crate::cache::CspCache;
use crate::config::PhalusConfig;
use crate::docs::docs_site;
use crate::docs::github::GitHubFetcher;
use crate::registry::crates::CratesResolver;
use crate::registry::golang::GoResolver;
use crate::registry::npm::NpmResolver;
use crate::registry::pypi::PypiResolver;
use crate::validator::api_surface::check_api_surface;
use crate::validator::license_check;
use crate::validator::similarity;
use crate::validator::syntax::run_syntax_check_in_docker;
use crate::{
    CspSpec, Documentation, Ecosystem, Implementation, PackageMetadata, PackageRef, TargetLanguage,
    ValidationReport, Verdict,
};

// ---------------------------------------------------------------------------
// PipelineConfig
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineConfig {
    pub license: String,
    pub output_dir: PathBuf,
    pub target_lang: Option<String>,
    pub isolation_mode: String,
    pub similarity_threshold: f64,
    pub concurrency: usize,
    pub dry_run: bool,
    pub resume: bool,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            license: "mit".to_string(),
            output_dir: PathBuf::from("./phalus-output"),
            target_lang: None,
            isolation_mode: "process".to_string(),
            similarity_threshold: 0.70,
            concurrency: 3,
            dry_run: false,
            resume: false,
        }
    }
}

// ---------------------------------------------------------------------------
// PackageResult
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageResult {
    pub name: String,
    pub version: String,
    pub success: bool,
    pub error: Option<String>,
    pub validation: Option<ValidationReport>,
}

// ---------------------------------------------------------------------------
// ProgressEvent
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ProgressEvent {
    PackageStarted {
        name: String,
    },
    PhaseDone {
        name: String,
        phase: String,
    },
    PackageDone {
        name: String,
        success: bool,
        error: Option<String>,
    },
    JobDone {
        total: usize,
        failed: usize,
    },
    AgentIteration {
        name: String,
        iteration: u32,
        max_iterations: u32,
        detail: String,
    },
}

// ---------------------------------------------------------------------------
// Package filtering
// ---------------------------------------------------------------------------

pub fn filter_packages(
    packages: &[PackageRef],
    only: Option<&[String]>,
    exclude: Option<&[String]>,
) -> Vec<PackageRef> {
    packages
        .iter()
        .filter(|p| {
            if let Some(only_list) = only {
                if !only_list.iter().any(|name| name == &p.name) {
                    return false;
                }
            }
            if let Some(exclude_list) = exclude {
                if exclude_list.iter().any(|name| name == &p.name) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Disk output helpers
// ---------------------------------------------------------------------------

/// Validate that `target` is contained within `base`, preventing path traversal.
fn validate_path_within(base: &Path, target: &Path) -> std::io::Result<()> {
    let canonical_base = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
    let canonical_target = if target.exists() {
        std::fs::canonicalize(target)?
    } else {
        // For new files, canonicalize the parent
        let parent = target.parent().unwrap_or(base);
        let _ = std::fs::create_dir_all(parent);
        let canonical_parent =
            std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        canonical_parent.join(target.file_name().unwrap_or_default())
    };
    if !canonical_target.starts_with(&canonical_base) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "path traversal detected: {} is outside {}",
                target.display(),
                base.display()
            ),
        ));
    }
    Ok(())
}

pub fn write_implementation_to_disk(imp: &Implementation, output_dir: &Path) -> Result<()> {
    let pkg_dir = output_dir.join(&imp.package_name);
    std::fs::create_dir_all(&pkg_dir)?;

    for (filename, content) in &imp.files {
        // Reject paths with ..
        if filename.contains("..") {
            tracing::warn!("skipping file with path traversal attempt: {}", filename);
            continue;
        }
        let file_path = pkg_dir.join(filename);
        if let Some(parent) = file_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        validate_path_within(&pkg_dir, &file_path)?;
        std::fs::write(&file_path, content)?;
    }

    Ok(())
}

pub fn write_csp_to_disk(csp: &CspSpec, output_dir: &Path) -> Result<()> {
    let csp_dir = output_dir
        .join(&csp.package_name)
        .join(".cleanroom")
        .join("csp");
    std::fs::create_dir_all(&csp_dir)?;

    for doc in &csp.documents {
        if doc.filename.contains("..") {
            tracing::warn!(
                "skipping CSP document with path traversal attempt: {}",
                doc.filename
            );
            continue;
        }
        let file_path = csp_dir.join(&doc.filename);
        validate_path_within(&csp_dir, &file_path)?;
        std::fs::write(&file_path, &doc.content)?;
    }

    // Also write manifest JSON
    let manifest_path = csp_dir.join("manifest.json");
    let manifest = serde_json::to_string_pretty(csp)?;
    std::fs::write(manifest_path, manifest)?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Resolve target language
// ---------------------------------------------------------------------------

pub fn resolve_target_lang(target_lang: &Option<String>) -> TargetLanguage {
    match target_lang.as_deref() {
        Some("rust") => TargetLanguage::Rust,
        Some("go") => TargetLanguage::Go,
        Some("python") => TargetLanguage::Python,
        Some("typescript") => TargetLanguage::TypeScript,
        _ => TargetLanguage::Same,
    }
}

// ---------------------------------------------------------------------------
// Helper: emit progress event
// ---------------------------------------------------------------------------

pub fn emit_progress(tx: &Option<broadcast::Sender<ProgressEvent>>, event: ProgressEvent) {
    if let Some(tx) = tx {
        let _ = tx.send(event);
    }
}

// ---------------------------------------------------------------------------
// run_package: full pipeline for a single package
// ---------------------------------------------------------------------------

pub async fn run_package(
    pkg: &PackageRef,
    config: &PipelineConfig,
    app_config: &PhalusConfig,
    audit: Arc<Mutex<AuditLogger>>,
    progress_tx: Option<broadcast::Sender<ProgressEvent>>,
) -> PackageResult {
    let name = pkg.name.clone();
    let version = pkg.version_constraint.clone();

    // Resume: skip if output directory has implementation files (not just .cleanroom)
    if config.resume {
        let pkg_output = config.output_dir.join(&name);
        let has_impl_files = pkg_output.is_dir()
            && std::fs::read_dir(&pkg_output).is_ok_and(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .any(|e| e.file_name().to_str().is_some_and(|n| !n.starts_with('.')))
            });
        if has_impl_files {
            tracing::info!("[{}] Skipping (already completed, --resume)", name);
            emit_progress(
                &progress_tx,
                ProgressEvent::PackageStarted { name: name.clone() },
            );
            emit_progress(
                &progress_tx,
                ProgressEvent::PackageDone {
                    name: name.clone(),
                    success: true,
                    error: None,
                },
            );
            return PackageResult {
                name,
                version,
                success: true,
                error: None,
                validation: None,
            };
        }
    }

    tracing::info!("[{}] Starting pipeline...", name);

    emit_progress(
        &progress_tx,
        ProgressEvent::PackageStarted { name: name.clone() },
    );

    // 1. Resolve metadata via registry
    let metadata = match resolve_metadata(pkg).await {
        Ok(m) => m,
        Err(e) => {
            let err_msg = format!("registry resolve failed: {}", e);
            emit_progress(
                &progress_tx,
                ProgressEvent::PackageDone {
                    name: name.clone(),
                    success: false,
                    error: Some(err_msg.clone()),
                },
            );
            return PackageResult {
                name,
                version,
                success: false,
                error: Some(err_msg),
                validation: None,
            };
        }
    };

    tracing::info!(
        "[{}] Resolved: {} v{}",
        name,
        metadata.name,
        metadata.version
    );

    emit_progress(
        &progress_tx,
        ProgressEvent::PhaseDone {
            name: name.clone(),
            phase: "resolve".to_string(),
        },
    );

    // 2. Fetch documentation
    let docs = match fetch_docs(&metadata, app_config).await {
        Ok(d) => {
            // Log docs fetched
            let urls: Vec<String> = d
                .documents
                .iter()
                .filter_map(|doc| doc.source_url.clone())
                .collect();
            let content_hashes: HashMap<String, String> = d
                .documents
                .iter()
                .map(|doc| (doc.name.clone(), doc.content_hash.clone()))
                .collect();
            if let Err(e) = audit.lock().await.log(AuditEvent::DocsFetched {
                package: format!("{}@{}", metadata.name, metadata.version),
                urls_accessed: urls,
                content_hashes,
            }) {
                tracing::error!("audit log failure: {}", e);
            }
            d
        }
        Err(e) => {
            let err_msg = format!("doc fetch failed: {}", e);
            emit_progress(
                &progress_tx,
                ProgressEvent::PackageDone {
                    name: name.clone(),
                    success: false,
                    error: Some(err_msg.clone()),
                },
            );
            return PackageResult {
                name,
                version,
                success: false,
                error: Some(err_msg),
                validation: None,
            };
        }
    };

    emit_progress(
        &progress_tx,
        ProgressEvent::PhaseDone {
            name: name.clone(),
            phase: "docs".to_string(),
        },
    );

    // 3. Check CSP cache or run Agent A
    let cache = CspCache::default_cache();
    let csp = match cache.get(&metadata.name, &metadata.version, &docs.content_hash) {
        Some(cached) => {
            let spec_hashes: HashMap<String, String> = cached
                .documents
                .iter()
                .map(|d| (d.filename.clone(), d.content_hash.clone()))
                .collect();
            if let Err(e) = audit.lock().await.log(AuditEvent::SpecCacheHit {
                package: format!("{}@{}", metadata.name, metadata.version),
                spec_hashes,
            }) {
                tracing::error!("audit log failure: {}", e);
            }
            tracing::info!("[{}] CSP cache hit", name);
            cached
        }
        None => {
            tracing::info!("[{}] Running Agent A (analyzer)...", name);
            match run_agent_a(&docs, &metadata, app_config, &audit).await {
                Ok(spec) => {
                    // Store in cache
                    let _ = cache.put(&metadata.name, &metadata.version, &docs.content_hash, &spec);
                    spec
                }
                Err(e) => {
                    let err_msg = format!("Agent A failed: {}", e);
                    emit_progress(
                        &progress_tx,
                        ProgressEvent::PackageDone {
                            name: name.clone(),
                            success: false,
                            error: Some(err_msg.clone()),
                        },
                    );
                    return PackageResult {
                        name,
                        version,
                        success: false,
                        error: Some(err_msg),
                        validation: None,
                    };
                }
            }
        }
    };

    emit_progress(
        &progress_tx,
        ProgressEvent::PhaseDone {
            name: name.clone(),
            phase: "analyze".to_string(),
        },
    );

    // 4. Persist the CSP that will be the isolated worker's only package input.
    if let Err(e) = write_csp_to_disk(&csp, &config.output_dir) {
        tracing::warn!("[{}] failed to write CSP: {}", name, e);
    }

    // 5. Run Agent B across the selected boundary (skip if dry_run).
    if config.dry_run {
        tracing::info!("[{}] Dry run - skipping implementation", name);
        return PackageResult {
            name,
            version: metadata.version,
            success: true,
            error: None,
            validation: None,
        };
    }

    let target_lang = match resolve_target_lang(&config.target_lang) {
        // Tell Agent B the source ecosystem's language; npm stays `Same`
        // because JavaScript is the builder prompt's default.
        TargetLanguage::Same => match metadata.ecosystem {
            Ecosystem::Npm => TargetLanguage::Same,
            Ecosystem::PyPI => TargetLanguage::Python,
            Ecosystem::Crates => TargetLanguage::Rust,
            Ecosystem::Go => TargetLanguage::Go,
        },
        lang => lang,
    };

    tracing::info!("[{}] Running Agent B (builder)...", name);
    emit_progress(
        &progress_tx,
        ProgressEvent::PhaseDone {
            name: name.clone(),
            phase: "agent_b_started".to_string(),
        },
    );

    let (implementation, fw_event) = match crate::agents::agent_b_worker::run_isolated(
        &csp,
        &config.license,
        &target_lang,
        app_config,
        &config.isolation_mode,
        &config.output_dir,
    )
    .await
    {
        Ok(result) => result,
        Err(e) => {
            let err_msg = format!("Agent B failed: {}", e);
            emit_progress(
                &progress_tx,
                ProgressEvent::PackageDone {
                    name: name.clone(),
                    success: false,
                    error: Some(err_msg.clone()),
                },
            );
            return PackageResult {
                name,
                version: metadata.version,
                success: false,
                error: Some(err_msg),
                validation: None,
            };
        }
    };
    if let Err(e) = audit.lock().await.log(fw_event) {
        tracing::error!("audit log failure: {}", e);
    }
    log_implementation_generated(
        &csp,
        &implementation,
        &config.license,
        &target_lang,
        app_config,
        &config.output_dir,
        &audit,
    )
    .await;
    emit_progress(
        &progress_tx,
        ProgressEvent::PhaseDone {
            name: name.clone(),
            phase: "firewall".to_string(),
        },
    );

    // 6. Write output to disk (files already written by agent loop, but write_implementation_to_disk
    // also handles validation artifacts — keep it for any files the loop didn't cover)
    if let Err(e) = write_implementation_to_disk(&implementation, &config.output_dir) {
        let err_msg = format!("write output failed: {}", e);
        emit_progress(
            &progress_tx,
            ProgressEvent::PackageDone {
                name: name.clone(),
                success: false,
                error: Some(err_msg.clone()),
            },
        );
        return PackageResult {
            name,
            version: metadata.version,
            success: false,
            error: Some(err_msg),
            validation: None,
        };
    }

    emit_progress(
        &progress_tx,
        ProgressEvent::PhaseDone {
            name: name.clone(),
            phase: "build".to_string(),
        },
    );

    // 6b. Run generated tests if configured
    let validation_language = effective_validation_language(&target_lang, &metadata.ecosystem);
    let (tests_executed, tests_passed, tests_failed) = if app_config.validation.run_tests {
        // Generated code is untrusted. Docker is the default and host execution
        // requires an explicit insecure opt-in.
        let result = crate::validator::test_runner::run_tests_in_docker(
            validation_language,
            &config.output_dir.join(&name),
        )
        .await;

        let result = if result.is_none() && app_config.validation.allow_unsafe_local_tests {
            tracing::warn!(
                "[{}] Docker tests unavailable; running generated code on the host because allow_unsafe_local_tests=true",
                name
            );
            crate::validator::test_runner::run_generated_tests(
                validation_language,
                &config.output_dir.join(&name),
            )
            .await
        } else {
            result
        };

        match result {
            Some(r) => (true, r.passed, r.failed),
            None => (false, 0, 0),
        }
    } else {
        (false, 0, 0)
    };

    // 7. Validate
    let generated_code: String = implementation.files.values().cloned().collect();
    let header_ok = implementation
        .files
        .iter()
        .filter(|(k, _)| {
            k.ends_with(".js")
                || k.ends_with(".ts")
                || k.ends_with(".rs")
                || k.ends_with(".py")
                || k.ends_with(".go")
        })
        .all(|(_, content)| license_check::check_license_header(content, &config.license));
    let license_ok = license_check::check_license_file(&implementation.files) && header_ok;

    // Fetch original source for similarity comparison (validator only, never shown to agents)
    let original_source =
        similarity::fetch_original_source(&metadata.name, &metadata.version, &metadata.ecosystem)
            .await
            .unwrap_or_default();

    // Log original source fetch
    let source_fetched = !original_source.is_empty();
    if let Err(e) = audit.lock().await.log(AuditEvent::OriginalSourceFetched {
        package: format!("{}@{}", metadata.name, metadata.version),
        source_length: original_source.len(),
        fetched: source_fetched,
    }) {
        tracing::error!("audit log failure: {}", e);
    }

    // Extract function names from original and generated
    let original_names = extract_function_names(&original_source);
    let generated_names = extract_function_names(&generated_code);

    let sim = similarity::compute_similarity(
        &original_source,
        &generated_code,
        &original_names,
        &generated_names,
        config.similarity_threshold,
    );

    // A requested syntax check must actually run. Missing tooling is not a pass.
    let (syntax_checked, syntax_ok) = if !app_config.validation.syntax_check {
        (false, true)
    } else {
        match run_syntax_check_in_docker(validation_language, &config.output_dir.join(&name)).await
        {
            Some(ok) => (true, ok),
            None => {
                tracing::warn!("[{}] sandboxed syntax check was unavailable", name);
                (false, false)
            }
        }
    };

    // API surface check
    let expected_exports: Vec<String> = csp
        .documents
        .iter()
        .find(|d| d.filename.contains("api-surface"))
        .map(|d| extract_export_names(&d.content))
        .unwrap_or_default();

    let api_coverage = check_api_surface(&expected_exports, &generated_code);

    let failure_reasons = validation_failure_reasons(
        source_fetched,
        &sim,
        license_ok,
        app_config.validation.syntax_check,
        syntax_checked,
        syntax_ok,
        app_config.validation.run_tests,
        tests_executed,
        tests_passed,
        tests_failed,
        api_coverage,
        app_config.validation.min_api_coverage,
    );
    let verdict = if failure_reasons.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail
    };

    let validation = ValidationReport {
        package: metadata.clone(),
        syntax_checked,
        syntax_ok,
        tests_executed,
        tests_passed,
        tests_failed,
        api_coverage,
        license_ok,
        similarity_checked: source_fetched,
        similarity: sim,
        failure_reasons,
        verdict,
    };

    // Write validation report
    let report_dir = config.output_dir.join(&name);
    let _ = std::fs::create_dir_all(&report_dir);
    let report_path = report_dir.join("validation.json");
    let _ = std::fs::write(
        &report_path,
        serde_json::to_string_pretty(&validation).unwrap_or_default(),
    );

    // Log validation
    let verdict_str = match &validation.verdict {
        Verdict::Pass => "pass",
        Verdict::Fail => "fail",
    };
    if let Err(e) = audit.lock().await.log(AuditEvent::ValidationCompleted {
        package: format!("{}@{}", metadata.name, metadata.version),
        syntax_checked,
        syntax_ok,
        tests_executed,
        tests_passed: Some(tests_passed),
        tests_failed: Some(tests_failed),
        api_coverage,
        similarity_score: validation.similarity.overall_score,
        failure_reasons: validation.failure_reasons.clone(),
        verdict: verdict_str.to_string(),
    }) {
        tracing::error!("audit log failure: {}", e);
    }

    emit_progress(
        &progress_tx,
        ProgressEvent::PhaseDone {
            name: name.clone(),
            phase: "validate".to_string(),
        },
    );

    let success = matches!(validation.verdict, Verdict::Pass);
    emit_progress(
        &progress_tx,
        ProgressEvent::PackageDone {
            name: name.clone(),
            success,
            error: None,
        },
    );

    PackageResult {
        name,
        version: metadata.version,
        success,
        error: None,
        validation: Some(validation),
    }
}

/// Record the generated implementation and bind its signed Symbiont journal
/// into the top-level audit chain.
pub async fn log_implementation_generated(
    csp: &CspSpec,
    implementation: &Implementation,
    license: &str,
    target_lang: &TargetLanguage,
    config: &PhalusConfig,
    output_dir: &Path,
    audit: &Arc<Mutex<AuditLogger>>,
) {
    let file_hashes: HashMap<String, String> = implementation
        .files
        .iter()
        .map(|(path, content)| {
            (
                path.clone(),
                format!("{:x}", Sha256::digest(content.as_bytes())),
            )
        })
        .collect();
    let prompt = builder::build_builder_prompt(csp, license, target_lang);
    let prompt_hash = format!("{:x}", Sha256::digest(prompt.as_bytes()));
    let symbiont_journal_hash = hash_symbiont_journal(&output_dir.join(&csp.package_name)).ok();

    if let Err(error) = audit.lock().await.log(AuditEvent::ImplementationGenerated {
        package: format!("{}@{}", csp.package_name, csp.package_version),
        file_hashes,
        model: config.llm.agent_b_model.clone(),
        prompt_hash,
        symbiont_journal_hash,
    }) {
        tracing::error!("audit log failure: {}", error);
    }
}

fn hash_symbiont_journal(package_dir: &Path) -> Result<String> {
    let reference_path = package_dir.join(".cleanroom").join("symbiont-audit.json");
    let reference: serde_json::Value = serde_json::from_slice(&std::fs::read(&reference_path)?)?;
    let relative = reference
        .get("journal")
        .and_then(serde_json::Value::as_str)
        .context("Symbiont audit reference is missing its journal path")?;
    let relative_path = Path::new(relative);
    if relative_path.is_absolute()
        || relative_path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        anyhow::bail!("invalid Symbiont journal path in audit reference");
    }
    let canonical_package = package_dir.canonicalize()?;
    let journal_path = package_dir.join(relative_path).canonicalize()?;
    if !journal_path.starts_with(&canonical_package) {
        anyhow::bail!("Symbiont journal escaped the package directory");
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(std::fs::read(journal_path)?)
    ))
}

fn effective_validation_language(
    target_lang: &TargetLanguage,
    ecosystem: &Ecosystem,
) -> &'static str {
    match target_lang {
        TargetLanguage::Rust => "rust",
        TargetLanguage::Go => "go",
        TargetLanguage::Python => "python",
        TargetLanguage::TypeScript => "typescript",
        TargetLanguage::Same => match ecosystem {
            Ecosystem::Npm => "javascript",
            Ecosystem::PyPI => "python",
            Ecosystem::Crates => "rust",
            Ecosystem::Go => "go",
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn validation_failure_reasons(
    similarity_checked: bool,
    similarity: &crate::SimilarityReport,
    license_ok: bool,
    syntax_required: bool,
    syntax_checked: bool,
    syntax_ok: bool,
    tests_required: bool,
    tests_executed: bool,
    tests_passed: u32,
    tests_failed: u32,
    api_coverage: f64,
    min_api_coverage: f64,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if !similarity_checked {
        reasons.push("original source was unavailable; similarity was not checked".to_string());
    } else if similarity.overall_score > similarity.threshold {
        reasons.push(format!(
            "similarity {:.3} exceeds threshold {:.3}",
            similarity.overall_score, similarity.threshold
        ));
    }
    if !license_ok {
        reasons.push("license file or source headers are missing".to_string());
    }
    if syntax_required && !syntax_checked {
        reasons.push("syntax checker was unavailable".to_string());
    } else if syntax_required && !syntax_ok {
        reasons.push("syntax check failed".to_string());
    }
    if tests_required && !tests_executed {
        reasons
            .push("sandboxed generated tests were unavailable or no tests were found".to_string());
    } else if tests_required && (tests_failed > 0 || tests_passed == 0) {
        reasons.push(format!(
            "generated tests did not pass (passed={tests_passed}, failed={tests_failed})"
        ));
    }
    if api_coverage < min_api_coverage {
        reasons.push(format!(
            "API coverage {:.3} is below minimum {:.3}",
            api_coverage, min_api_coverage
        ));
    }
    reasons
}

// ---------------------------------------------------------------------------
// Helper: resolve metadata
// ---------------------------------------------------------------------------

pub async fn resolve_metadata(pkg: &PackageRef) -> Result<PackageMetadata> {
    match pkg.ecosystem {
        Ecosystem::Npm => {
            let resolver = NpmResolver::default_registry();
            Ok(resolver.resolve(&pkg.name, &pkg.version_constraint).await?)
        }
        Ecosystem::PyPI => {
            let resolver = PypiResolver::default_registry();
            Ok(resolver.resolve(&pkg.name, &pkg.version_constraint).await?)
        }
        Ecosystem::Crates => {
            let resolver = CratesResolver::default_registry();
            Ok(resolver.resolve(&pkg.name, &pkg.version_constraint).await?)
        }
        Ecosystem::Go => {
            let resolver = GoResolver::default_registry();
            Ok(resolver.resolve(&pkg.name, &pkg.version_constraint).await?)
        }
    }
}

// ---------------------------------------------------------------------------
// Helper: fetch docs
// ---------------------------------------------------------------------------

pub async fn fetch_docs(
    metadata: &PackageMetadata,
    config: &PhalusConfig,
) -> Result<Documentation> {
    let token = if config.doc_fetcher.github_token.is_empty() {
        None
    } else {
        Some(config.doc_fetcher.github_token.as_str())
    };

    let fetcher = GitHubFetcher::default_github(token);

    let max_code_example_lines = config.doc_fetcher.max_code_example_lines as usize;

    let mut documents = Vec::new();
    if let Some(repo_url) = &metadata.repository_url {
        if let Some((owner, repo)) = GitHubFetcher::parse_github_url(repo_url) {
            match fetcher.fetch_readme(&owner, &repo).await {
                Ok(mut doc) => {
                    doc.content =
                        docs_site::strip_long_code_examples(&doc.content, max_code_example_lines);
                    documents.push(doc);
                }
                Err(e) => {
                    tracing::warn!("[{}] could not fetch README: {}", metadata.name, e);
                }
            }
        }
    }

    // Fetch documentation site if homepage is available
    if let Some(homepage_url) = &metadata.homepage_url {
        let max_size_kb = config.doc_fetcher.max_readme_size_kb as u64;
        match docs_site::fetch_doc_site(homepage_url, max_size_kb).await {
            Ok(doc) => documents.push(doc),
            Err(e) => {
                tracing::warn!("[{}] could not fetch doc site: {}", metadata.name, e);
            }
        }
    }

    // For npm packages, try to fetch type definitions from DefinitelyTyped
    if metadata.ecosystem == Ecosystem::Npm {
        match crate::docs::type_defs::fetch_definitely_typed(&metadata.name).await {
            Some(type_docs) => {
                tracing::info!(
                    "[{}] fetched {} type definitions from DefinitelyTyped",
                    metadata.name,
                    type_docs.len()
                );
                documents.extend(type_docs);
            }
            None => {
                tracing::debug!("[{}] no DefinitelyTyped definitions found", metadata.name);
            }
        }
    }

    let mut hasher = Sha256::new();
    for doc in &documents {
        hasher.update(doc.content_hash.as_bytes());
    }
    let content_hash = format!("{:x}", hasher.finalize());

    Ok(Documentation {
        package: metadata.clone(),
        documents,
        content_hash,
    })
}

// ---------------------------------------------------------------------------
// Helper: run Agent A
// ---------------------------------------------------------------------------

pub async fn run_agent_a(
    docs: &Documentation,
    metadata: &PackageMetadata,
    config: &PhalusConfig,
    audit: &Arc<Mutex<AuditLogger>>,
) -> Result<crate::CspSpec> {
    let api_key = &config.llm.agent_a_api_key;
    if api_key.is_empty() {
        anyhow::bail!("agent_a_api_key not configured. Set PHALUS_LLM__AGENT_A_API_KEY or configure in ~/.phalus/config.toml");
    }

    let base_url = if config.llm.agent_a_base_url.is_empty() {
        None
    } else {
        Some(config.llm.agent_a_base_url.as_str())
    };
    let kind = ProviderKind::parse(&config.llm.agent_a_provider);
    let provider = LlmProvider::new(
        api_key,
        &config.llm.agent_a_model,
        base_url,
        config.llm.retry.clone(),
        kind,
    );

    let system = analyzer::system_prompt();
    let user_prompt = analyzer::build_analyzer_prompt(docs);
    let prompt_hash = format!("{:x}", Sha256::digest(user_prompt.as_bytes()));

    let response = provider
        .complete(system, &user_prompt, config.llm.agent_a_max_tokens)
        .await?;
    let csp = analyzer::parse_csp_response(&response, &metadata.name, &metadata.version)?;

    let doc_hashes: HashMap<String, String> = csp
        .documents
        .iter()
        .map(|d| (d.filename.clone(), d.content_hash.clone()))
        .collect();

    if let Err(e) = audit.lock().await.log(AuditEvent::SpecGenerated {
        package: format!("{}@{}", metadata.name, metadata.version),
        document_hashes: doc_hashes,
        model: provider.model().to_string(),
        prompt_hash,
        symbiont_journal_hash: None,
    }) {
        tracing::error!("audit log failure: {}", e);
    }

    Ok(csp)
}

// ---------------------------------------------------------------------------
// Helper: extract function names from source code
// ---------------------------------------------------------------------------

fn extract_function_names(code: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in code.lines() {
        let trimmed = line.trim();
        // `function foo(` (JS/TS), `def foo(` (Python), `fn foo(` (Rust),
        // `func foo(` / `func (r T) foo(` (Go), with any leading modifiers.
        // ponytail: line-based keyword match, not a parser; swap in tree-sitter
        // if arrow functions or multi-line signatures need to count.
        let mut tokens = trimmed.split_whitespace();
        if tokens.any(|t| matches!(t, "function" | "def" | "fn" | "func")) {
            let mut rest = tokens.collect::<Vec<_>>().join(" ");
            if rest.starts_with('(') {
                // Go method receiver.
                rest = rest
                    .split_once(')')
                    .map_or("", |(_, r)| r)
                    .trim()
                    .to_string();
            }
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                names.push(name);
            }
        }
        // module.exports.foo or exports.foo
        if trimmed.contains("exports.") {
            if let Some(after) = trimmed.split("exports.").nth(1) {
                if let Some(name) = after
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .next()
                {
                    if !name.is_empty() {
                        names.push(name.to_string());
                    }
                }
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

// ---------------------------------------------------------------------------
// Helper: extract export names from API surface document
// ---------------------------------------------------------------------------

/// Best-effort extraction of export/function names from an API surface document.
///
/// Looks for JSON keys such as `"functions"`, `"methods"`, or `"exports"` that
/// contain arrays of strings, or falls back to treating top-level object keys
/// as export names.
pub fn extract_export_names(content: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
        return Vec::new();
    };

    // Try well-known array keys first. Current CSPs describe exports as
    // objects with a `name` field; older CSPs used plain strings.
    let mut has_export_list = false;
    for key in &["functions", "methods", "exports"] {
        if let Some(arr) = value.get(key).and_then(|v| v.as_array()) {
            has_export_list = true;
            let mut names = Vec::new();
            collect_export_names(arr, &mut names);
            if !names.is_empty() {
                names.sort();
                names.dedup();
                return names;
            }
        }
    }

    // An explicitly empty export list means "no exports", not "guess from keys".
    if has_export_list {
        return Vec::new();
    }

    // Fallback: use top-level object keys (excluding metadata-like keys).
    if let Some(obj) = value.as_object() {
        return obj
            .keys()
            .filter(|k| !["name", "version", "description", "type"].contains(&k.as_str()))
            .cloned()
            .collect();
    }

    Vec::new()
}

fn collect_export_names(entries: &[serde_json::Value], names: &mut Vec<String>) {
    for entry in entries {
        if let Some(name) = entry.as_str() {
            names.push(name.to_string());
            continue;
        }
        if let Some(name) = entry.get("name").and_then(serde_json::Value::as_str) {
            names.push(name.to_string());
        }
        for nested_key in &["methods", "static_methods", "instance_methods", "members"] {
            if let Some(nested) = entry.get(*nested_key).and_then(serde_json::Value::as_array) {
                collect_export_names(nested, names);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ecosystem, PackageRef};

    #[test]
    fn test_pipeline_config_defaults() {
        let config = PipelineConfig::default();
        assert_eq!(config.concurrency, 3);
        assert_eq!(config.similarity_threshold, 0.70);
        assert_eq!(config.license, "mit");
    }

    #[test]
    fn test_filter_packages_only() {
        let packages = vec![
            PackageRef {
                name: "lodash".into(),
                version_constraint: "^4".into(),
                ecosystem: Ecosystem::Npm,
            },
            PackageRef {
                name: "express".into(),
                version_constraint: "^4".into(),
                ecosystem: Ecosystem::Npm,
            },
            PackageRef {
                name: "chalk".into(),
                version_constraint: "^5".into(),
                ecosystem: Ecosystem::Npm,
            },
        ];
        let filtered = filter_packages(&packages, Some(&["lodash".into(), "chalk".into()]), None);
        assert_eq!(filtered.len(), 2);
    }

    #[test]
    fn test_filter_packages_exclude() {
        let packages = vec![
            PackageRef {
                name: "lodash".into(),
                version_constraint: "^4".into(),
                ecosystem: Ecosystem::Npm,
            },
            PackageRef {
                name: "express".into(),
                version_constraint: "^4".into(),
                ecosystem: Ecosystem::Npm,
            },
        ];
        let filtered = filter_packages(&packages, None, Some(&["express".into()]));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "lodash");
    }

    #[test]
    fn test_filter_packages_no_filters() {
        let packages = vec![PackageRef {
            name: "lodash".into(),
            version_constraint: "^4".into(),
            ecosystem: Ecosystem::Npm,
        }];
        let filtered = filter_packages(&packages, None, None);
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn test_write_implementation_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = std::collections::HashMap::new();
        files.insert(
            "src/index.js".to_string(),
            "module.exports = {}".to_string(),
        );
        files.insert("package.json".to_string(), "{}".to_string());
        let imp = Implementation {
            package_name: "test-pkg".into(),
            files,
            target_language: "javascript".into(),
        };
        write_implementation_to_disk(&imp, dir.path()).unwrap();

        let index_path = dir.path().join("test-pkg").join("src/index.js");
        assert!(index_path.exists());
        let content = std::fs::read_to_string(index_path).unwrap();
        assert_eq!(content, "module.exports = {}");
    }

    #[test]
    fn test_write_csp_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let csp = CspSpec {
            package_name: "test-pkg".into(),
            package_version: "1.0.0".into(),
            documents: vec![crate::CspDocument {
                filename: "01-overview.md".into(),
                content: "# Overview".into(),
                content_hash: "abc".into(),
            }],
            generated_at: chrono::Utc::now(),
        };
        write_csp_to_disk(&csp, dir.path()).unwrap();

        let overview_path = dir
            .path()
            .join("test-pkg")
            .join(".cleanroom")
            .join("csp")
            .join("01-overview.md");
        assert!(overview_path.exists());
    }

    fn passing_similarity() -> crate::SimilarityReport {
        crate::SimilarityReport {
            token_similarity: 0.1,
            name_overlap: 0.1,
            string_overlap: 0.1,
            structural_similarity: 0.1,
            overall_score: 0.1,
            threshold: 0.7,
        }
    }

    #[test]
    fn validation_fails_when_requested_tests_did_not_execute() {
        let reasons = validation_failure_reasons(
            true,
            &passing_similarity(),
            true,
            true,
            true,
            true,
            true,
            false,
            0,
            0,
            1.0,
            1.0,
        );
        assert!(reasons.iter().any(|reason| reason.contains("tests")));
    }

    #[test]
    fn validation_fails_on_test_failures_and_incomplete_api() {
        let reasons = validation_failure_reasons(
            true,
            &passing_similarity(),
            true,
            true,
            true,
            true,
            true,
            true,
            3,
            1,
            0.75,
            1.0,
        );
        assert!(reasons.iter().any(|reason| reason.contains("failed=1")));
        assert!(reasons.iter().any(|reason| reason.contains("API coverage")));
    }

    #[test]
    fn validation_fails_when_similarity_or_syntax_was_not_checked() {
        let reasons = validation_failure_reasons(
            false,
            &passing_similarity(),
            true,
            true,
            false,
            false,
            false,
            false,
            0,
            0,
            1.0,
            1.0,
        );
        assert!(reasons.iter().any(|reason| reason.contains("similarity")));
        assert!(reasons.iter().any(|reason| reason.contains("syntax")));
    }

    #[test]
    fn validation_passes_only_when_all_required_gates_pass() {
        let reasons = validation_failure_reasons(
            true,
            &passing_similarity(),
            true,
            true,
            true,
            true,
            true,
            true,
            4,
            0,
            1.0,
            1.0,
        );
        assert!(reasons.is_empty());
    }

    #[test]
    fn extract_export_names_empty_list_means_no_exports() {
        assert!(extract_export_names(r#"{"exports": []}"#).is_empty());
        assert_eq!(
            extract_export_names(r#"{"functions": [], "exports": ["a"]}"#),
            vec!["a"]
        );
    }

    #[test]
    fn extract_function_names_covers_non_javascript() {
        let code = "def toposort(data):\n    async def inner():\npub(crate) async fn parse<T>(x: T) {}\nfunc (s *Server) Serve() {}\nfunc main() {}\nexport function render(a) {}\nmodule.exports.helper = 1;";
        assert_eq!(
            extract_function_names(code),
            vec!["Serve", "helper", "inner", "main", "parse", "render", "toposort"]
        );
    }

    #[test]
    fn extract_export_names_supports_structured_current_csp_schema() {
        let content = r#"{
            "exports": [
                {"name": "Widget", "static_methods": [{"name": "create"}]},
                {"name": "format"}
            ]
        }"#;
        assert_eq!(
            extract_export_names(content),
            vec!["Widget", "create", "format"]
        );
    }
}
