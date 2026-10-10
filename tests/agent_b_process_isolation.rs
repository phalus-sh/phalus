//! Exercises the real CLI -> Agent B subprocess boundary with a mock LLM.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use chrono::Utc;
use phalus::{CspDocument, CspSpec};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[derive(Clone)]
struct AgentBResponses {
    calls: Arc<AtomicUsize>,
}

impl Respond for AgentBResponses {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let content = if call == 0 {
            "===FILE: src/index.js===\nmodule.exports = function demo() { return 'ok'; };\n===END_FILE===\n===FILE: LICENSE===\nMIT License\n===END_FILE==="
        } else {
            "Implementation complete."
        };
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": content } }]
        }))
    }
}

#[tokio::test]
async fn build_runs_agent_b_in_a_real_subprocess_with_signed_journal() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(AgentBResponses {
            calls: calls.clone(),
        })
        .mount(&server)
        .await;

    let directory = tempfile::tempdir().unwrap();
    let csp_path = directory.path().join("manifest.json");
    let output_dir = directory.path().join("output");
    let csp = CspSpec {
        package_name: "process-boundary-demo".into(),
        package_version: "1.0.0".into(),
        documents: vec![CspDocument {
            filename: "02-api-surface.json".into(),
            content: r#"{"exports":[]}"#.into(),
            content_hash: "hash".into(),
        }],
        generated_at: Utc::now(),
    };
    std::fs::write(&csp_path, serde_json::to_vec(&csp).unwrap()).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_phalus"))
        .arg("build")
        .arg(&csp_path)
        .arg("--output")
        .arg(&output_dir)
        .arg("--isolation")
        .arg("process")
        .env("PHALUS_LLM__AGENT_B_PROVIDER", "openai")
        .env("PHALUS_LLM__AGENT_B_MODEL", "mock-model")
        .env("PHALUS_LLM__AGENT_B_API_KEY", "worker-only-secret")
        .env("PHALUS_LLM__AGENT_B_BASE_URL", server.uri())
        .env("PHALUS_LLM__AGENT_B_MAX_TOKENS", "2048")
        .env("PHALUS_LLM__RETRY_TIMEOUT_SECS", "10")
        .env("PHALUS_ISOLATION__TIMEOUT_SECS", "30")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "phalus build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let package_dir = output_dir.join("process-boundary-demo");
    assert!(package_dir.join("src/index.js").exists());
    assert!(package_dir.join(".cleanroom/symbiont-audit.json").exists());
    let governed_dir = package_dir.join(".symbiont/governed");
    assert!(std::fs::read_dir(&governed_dir)
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl")));

    let audit = std::fs::read_to_string(output_dir.join("audit.jsonl")).unwrap();
    assert!(audit.contains(r#""isolation_mode":"process""#));
    assert!(audit.contains("symbiont_journal_hash"));
    assert!(!audit.contains("worker-only-secret"));
    phalus::audit::AuditLogger::verify(&output_dir.join("audit.jsonl")).unwrap();
}
