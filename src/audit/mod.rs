use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AuditError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("audit integrity error: {0}")]
    Integrity(String),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuditEvent {
    ManifestParsed {
        manifest_hash: String,
        package_count: usize,
    },
    DocsFetched {
        package: String,
        urls_accessed: Vec<String>,
        content_hashes: HashMap<String, String>,
    },
    SourceCodeBlocked {
        package: String,
        path: String,
        reason: String,
    },
    SpecGenerated {
        package: String,
        document_hashes: HashMap<String, String>,
        model: String,
        prompt_hash: String,
        symbiont_journal_hash: Option<String>,
    },
    FirewallCrossing {
        package: String,
        documents_transferred: Vec<String>,
        sha256_checksums: HashMap<String, String>,
        isolation_mode: String,
        source_code_accessed: bool,
    },
    ImplementationGenerated {
        package: String,
        file_hashes: HashMap<String, String>,
        model: String,
        prompt_hash: String,
        symbiont_journal_hash: Option<String>,
    },
    ValidationCompleted {
        package: String,
        syntax_checked: bool,
        syntax_ok: bool,
        tests_executed: bool,
        tests_passed: Option<u32>,
        tests_failed: Option<u32>,
        api_coverage: f64,
        similarity_score: f64,
        failure_reasons: Vec<String>,
        verdict: String,
    },
    OriginalSourceFetched {
        package: String,
        source_length: usize,
        fetched: bool,
    },
    SpecCacheHit {
        package: String,
        spec_hashes: HashMap<String, String>,
    },
    JobCompleted {
        packages_processed: usize,
        packages_failed: usize,
        total_elapsed_secs: f64,
        audit_log_hash: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AuditEntry {
    pub version: u8,
    pub run_id: String,
    pub timestamp: String,
    pub seq: u64,
    pub previous_hash: String,
    pub event: AuditEvent,
    pub entry_hash: String,
}

pub struct AuditLogger {
    path: PathBuf,
    writer: BufWriter<File>,
    seq: u64,
    run_id: String,
    previous_hash: String,
}

#[derive(Serialize)]
struct AuditHashPayload<'a> {
    version: u8,
    run_id: &'a str,
    timestamp: &'a str,
    seq: u64,
    previous_hash: &'a str,
    event: &'a AuditEvent,
}

const AUDIT_VERSION: u8 = 1;

fn hash_payload(payload: &AuditHashPayload<'_>) -> Result<String, AuditError> {
    // Hash a Value representation so map-like event fields are ordered by
    // serde_json::Map rather than by HashMap's randomized iteration order.
    // This makes verification stable after parsing the persisted record.
    let bytes = serde_json::to_vec(&serde_json::to_value(payload)?)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

impl AuditLogger {
    pub fn new(path: PathBuf) -> Result<Self, AuditError> {
        let (seq, previous_hash) = if path.exists() && path.metadata()?.len() > 0 {
            Self::verify(&path)?;
            let file = File::open(&path)?;
            let last_line = BufReader::new(file)
                .lines()
                .last()
                .transpose()?
                .ok_or_else(|| AuditError::Integrity("audit file is unexpectedly empty".into()))?;
            let last: AuditEntry = serde_json::from_str(&last_line)?;
            (last.seq.saturating_add(1), last.entry_hash)
        } else {
            (0, "0".repeat(64))
        };
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let writer = BufWriter::new(file);
        Ok(Self {
            path,
            writer,
            seq,
            run_id: uuid::Uuid::new_v4().to_string(),
            previous_hash,
        })
    }

    pub fn log(&mut self, event: AuditEvent) -> Result<(), AuditError> {
        let timestamp = Utc::now().to_rfc3339();
        let entry_hash = hash_payload(&AuditHashPayload {
            version: AUDIT_VERSION,
            run_id: &self.run_id,
            timestamp: &timestamp,
            seq: self.seq,
            previous_hash: &self.previous_hash,
            event: &event,
        })?;
        let entry = AuditEntry {
            version: AUDIT_VERSION,
            run_id: self.run_id.clone(),
            timestamp,
            seq: self.seq,
            previous_hash: self.previous_hash.clone(),
            event,
            entry_hash: entry_hash.clone(),
        };
        let line = serde_json::to_string(&entry)?;
        writeln!(self.writer, "{}", line)?;
        self.writer.flush()?;
        self.seq += 1;
        self.previous_hash = entry_hash;
        Ok(())
    }

    /// Verify sequence numbers, the SHA-256 chain, and each entry hash.
    pub fn verify(path: &Path) -> Result<(), AuditError> {
        let file = File::open(path)?;
        let mut expected_seq = 0_u64;
        let mut previous_hash = "0".repeat(64);

        for (line_number, line) in BufReader::new(file).lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                return Err(AuditError::Integrity(format!(
                    "empty line at {}",
                    line_number + 1
                )));
            }
            let entry: AuditEntry = serde_json::from_str(&line)?;
            if entry.version != AUDIT_VERSION {
                return Err(AuditError::Integrity(format!(
                    "unsupported version {} at line {}",
                    entry.version,
                    line_number + 1
                )));
            }
            if entry.seq != expected_seq {
                return Err(AuditError::Integrity(format!(
                    "expected sequence {expected_seq}, found {} at line {}",
                    entry.seq,
                    line_number + 1
                )));
            }
            if entry.previous_hash != previous_hash {
                return Err(AuditError::Integrity(format!(
                    "broken hash chain at line {}",
                    line_number + 1
                )));
            }
            let expected_hash = hash_payload(&AuditHashPayload {
                version: entry.version,
                run_id: &entry.run_id,
                timestamp: &entry.timestamp,
                seq: entry.seq,
                previous_hash: &entry.previous_hash,
                event: &entry.event,
            })?;
            if entry.entry_hash != expected_hash {
                return Err(AuditError::Integrity(format!(
                    "entry hash mismatch at line {}",
                    line_number + 1
                )));
            }
            expected_seq = expected_seq.saturating_add(1);
            previous_hash = entry.entry_hash;
        }
        Ok(())
    }

    pub fn finalize(&mut self) -> Result<String, AuditError> {
        self.writer.flush()?;
        Self::verify(&self.path)?;
        let contents = std::fs::read(&self.path)?;
        let mut hasher = Sha256::new();
        hasher.update(&contents);
        let result = hasher.finalize();
        Ok(format!("{:x}", result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn test_log_event_writes_jsonl() {
        let file = NamedTempFile::new().unwrap();
        let mut logger = AuditLogger::new(file.path().to_path_buf()).unwrap();
        logger
            .log(AuditEvent::ManifestParsed {
                manifest_hash: "abc123".into(),
                package_count: 3,
            })
            .unwrap();

        let content = std::fs::read_to_string(file.path()).unwrap();
        let entry: serde_json::Value = serde_json::from_str(content.trim()).unwrap();
        assert_eq!(entry["event"]["type"], "manifest_parsed");
        assert_eq!(entry["event"]["package_count"], 3);
        assert!(entry["timestamp"].is_string());
        assert_eq!(entry["seq"], 0);
        assert_eq!(entry["previous_hash"].as_str().unwrap().len(), 64);
        assert_eq!(entry["entry_hash"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn test_sequence_numbers_increment() {
        let file = NamedTempFile::new().unwrap();
        let mut logger = AuditLogger::new(file.path().to_path_buf()).unwrap();
        logger
            .log(AuditEvent::ManifestParsed {
                manifest_hash: "a".into(),
                package_count: 1,
            })
            .unwrap();
        logger
            .log(AuditEvent::ManifestParsed {
                manifest_hash: "b".into(),
                package_count: 2,
            })
            .unwrap();

        let content = std::fs::read_to_string(file.path()).unwrap();
        let lines: Vec<&str> = content.trim().lines().collect();
        assert_eq!(lines.len(), 2);
        let e0: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let e1: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(e0["seq"], 0);
        assert_eq!(e1["seq"], 1);
    }

    #[test]
    fn test_finalize_produces_hash() {
        let file = NamedTempFile::new().unwrap();
        let mut logger = AuditLogger::new(file.path().to_path_buf()).unwrap();
        logger
            .log(AuditEvent::ManifestParsed {
                manifest_hash: "abc".into(),
                package_count: 1,
            })
            .unwrap();
        let hash = logger.finalize().unwrap();
        assert!(!hash.is_empty());
        assert_eq!(hash.len(), 64); // SHA-256 hex
    }

    #[test]
    fn test_reopen_continues_chain_and_sequence() {
        let file = NamedTempFile::new().unwrap();
        {
            let mut logger = AuditLogger::new(file.path().to_path_buf()).unwrap();
            logger
                .log(AuditEvent::ManifestParsed {
                    manifest_hash: "first".into(),
                    package_count: 1,
                })
                .unwrap();
        }
        let mut logger = AuditLogger::new(file.path().to_path_buf()).unwrap();
        logger
            .log(AuditEvent::ManifestParsed {
                manifest_hash: "second".into(),
                package_count: 2,
            })
            .unwrap();
        AuditLogger::verify(file.path()).unwrap();

        let content = std::fs::read_to_string(file.path()).unwrap();
        let second: serde_json::Value =
            serde_json::from_str(content.lines().nth(1).unwrap()).unwrap();
        assert_eq!(second["seq"], 1);
    }

    #[test]
    fn test_verify_detects_tampering() {
        let file = NamedTempFile::new().unwrap();
        let mut logger = AuditLogger::new(file.path().to_path_buf()).unwrap();
        logger
            .log(AuditEvent::ManifestParsed {
                manifest_hash: "original".into(),
                package_count: 1,
            })
            .unwrap();
        drop(logger);

        let content = std::fs::read_to_string(file.path()).unwrap();
        std::fs::write(file.path(), content.replace("original", "tampered")).unwrap();
        assert!(matches!(
            AuditLogger::verify(file.path()),
            Err(AuditError::Integrity(_))
        ));
    }
}
