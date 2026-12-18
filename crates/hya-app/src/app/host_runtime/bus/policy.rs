//! The administrator admits concrete consumer/provider pairs. Publication alone
//! never grants access. A reload replaces the whole immutable rule set.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use arc_swap::ArcSwap;
use serde::Deserialize;

use crate::engine::hya_bus::Spec;
use hya_domain::domain::SessionId;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    discover_only: bool,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    caller: String,
    provider: String,
    namespace: String,
    operation: String,
    major: u32,
    revision: u32,
    schema_sha256: String,
    #[serde(default)]
    session: Option<SessionId>,
}

type SessionGrants = HashMap<Spec, HashSet<Option<SessionId>>>;
type Providers = HashMap<String, SessionGrants>;

#[derive(Default)]
pub(in crate::app) struct Rules {
    pub(in crate::app) discover_only: bool,
    grants: HashMap<String, Providers>,
}

impl Rules {
    fn parse(bytes: &[u8]) -> anyhow::Result<Self> {
        let file: File = serde_json::from_slice(bytes)?;
        let mut rules = Self {
            discover_only: file.discover_only,
            grants: HashMap::new(),
        };
        for rule in file.rules {
            let mut digest = [0; 32];
            hex::decode_to_slice(rule.schema_sha256, &mut digest)?;
            anyhow::ensure!(
                rule.caller != rule.provider
                    && [&rule.caller, &rule.provider]
                        .into_iter()
                        .all(|s| !s.is_empty() && s.len() <= 128 && !s.contains('*')),
                "invalid hya-bus identities"
            );
            let spec = Spec {
                namespace: rule.namespace,
                operation: rule.operation,
                major: rule.major,
                revision: rule.revision,
                schema_sha256: digest,
            };
            spec.validate()?;
            rules
                .grants
                .entry(rule.caller)
                .or_default()
                .entry(rule.provider)
                .or_default()
                .entry(spec)
                .or_default()
                .insert(rule.session);
        }
        Ok(rules)
    }

    pub(in crate::app) fn allows(
        &self,
        caller: &str,
        provider: &str,
        spec: &Spec,
        session: SessionId,
    ) -> bool {
        self.grants
            .get(caller)
            .and_then(|providers| providers.get(provider))
            .and_then(|specs| specs.get(spec))
            .is_some_and(|sessions| sessions.contains(&None) || sessions.contains(&Some(session)))
    }
}

/// Far above any hand-written rule set, and small enough to read at startup.
const MAX_POLICY_BYTES: u64 = 1024 * 1024;

/// Reads a regular file of bounded size. Startup and reload call this
/// synchronously, so a FIFO, a device or a huge file must not be read.
fn read_bounded(path: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;

    // Checked before opening: opening a FIFO blocks until a writer appears.
    anyhow::ensure!(
        std::fs::metadata(path)?.is_file(),
        "expected a regular policy file"
    );
    let mut bytes = Vec::new();
    // The file can grow after the check, so the read itself is bounded.
    std::fs::File::open(path)?
        .take(MAX_POLICY_BYTES + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_POLICY_BYTES,
        "policy file exceeds {MAX_POLICY_BYTES} bytes"
    );
    Ok(bytes)
}

pub(in crate::app) struct Policy {
    path: Option<PathBuf>,
    rules: ArcSwap<Rules>,
}

impl Policy {
    pub(in crate::app) fn enabled(&self) -> bool {
        self.path.as_ref().is_some_and(|p| p.is_absolute())
    }

    pub(in crate::app) fn configured() -> bool {
        std::env::var_os("HYA_BUS_POLICY").is_some_and(|s| std::path::Path::new(&s).is_absolute())
    }

    pub(in crate::app) fn from_env() -> Self {
        let path = std::env::var_os("HYA_BUS_POLICY")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self::from_path(path)
    }

    pub(in crate::app) fn from_path(path: Option<PathBuf>) -> Self {
        let policy = Self {
            path,
            rules: ArcSwap::default(),
        };
        policy.reload();
        policy
    }

    pub(in crate::app) fn reload(&self) {
        let Some(path) = &self.path else { return };
        let parsed = (|| -> anyhow::Result<Rules> {
            anyhow::ensure!(path.is_absolute(), "expected an absolute policy path");
            Rules::parse(&read_bounded(path)?)
        })();
        let rules = parsed.unwrap_or_else(|_| {
            tracing::warn!("invalid or unreadable HYA_BUS_POLICY, all hya-bus routes disabled");
            Rules::default()
        });
        self.rules.store(rules.into());
    }

    pub(in crate::app) fn snapshot(&self) -> std::sync::Arc<Rules> {
        self.rules.load_full()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn policy_reload_is_exact_and_fails_closed() -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let session = SessionId::new();
        let spec = Spec {
            namespace: "demo/text".into(),
            operation: "normalize".into(),
            major: 1,
            revision: 2,
            schema_sha256: [1; 32],
        };
        let rule = json!({"caller":"demo/client","provider":"demo/server","namespace":spec.namespace,
            "operation":spec.operation,"major":1,"revision":2,"schema_sha256":hex::encode(spec.schema_sha256),
            "session":session});
        let policy = Policy {
            path: Some(file.path().to_owned()),
            rules: ArcSwap::default(),
        };
        std::fs::write(file.path(), json!({"rules":[rule]}).to_string())?;
        policy.reload();
        let initial = policy.snapshot();
        let check = |r: &Rules| r.allows("demo/client", "demo/server", &spec, session);
        assert!(check(&initial));
        assert!(!initial.allows("demo/client", "demo/server", &spec, SessionId::new()));
        assert!(!initial.allows("demo/other", "demo/server", &spec, session));
        assert!(!initial.allows("demo/client", "demo/shadow", &spec, session));
        assert!(!initial.allows(
            "demo/client",
            "demo/server",
            &Spec {
                schema_sha256: [2; 32],
                ..spec.clone()
            },
            session
        ));
        std::fs::write(file.path(), b"invalid")?;
        policy.reload();
        assert!(!check(&policy.snapshot()));
        assert!(check(&initial));
        Ok(())
    }

    #[test]
    fn policy_reads_only_a_bounded_regular_file() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("policy.json");
        let body = json!({"rules":[]}).to_string();
        std::fs::write(&path, &body)?;
        assert_eq!(read_bounded(&path)?, body.as_bytes());

        // Valid JSON padded past the limit: only the size can reject it.
        let padding = " ".repeat(MAX_POLICY_BYTES as usize - body.len());
        std::fs::write(&path, format!("{body}{padding}"))?;
        assert_eq!(read_bounded(&path)?.len() as u64, MAX_POLICY_BYTES);
        std::fs::write(&path, format!("{body}{padding} "))?;
        assert!(read_bounded(&path).is_err());

        assert!(read_bounded(dir.path()).is_err());
        #[cfg(unix)]
        {
            // Never opened: reading either would block or never end.
            assert!(read_bounded(std::path::Path::new("/dev/zero")).is_err());
            let fifo = dir.path().join("fifo");
            let status = std::process::Command::new("mkfifo").arg(&fifo).status()?;
            anyhow::ensure!(status.success(), "mkfifo failed");
            assert!(read_bounded(&fifo).is_err());
        }
        Ok(())
    }
}
