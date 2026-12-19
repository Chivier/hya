//! The administrator admits concrete consumer/provider pairs. Publication alone
//! never grants access. A reload replaces the whole immutable rule set.
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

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

const MAX_POLICY_BYTES: u64 = 1024 * 1024;

fn read_policy(path: &Path) -> anyhow::Result<Vec<u8>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // A FIFO or device must not block the reload or feed unbounded data.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "policy path must be a regular file");
    anyhow::ensure!(
        meta.len() <= MAX_POLICY_BYTES,
        "policy file exceeds {MAX_POLICY_BYTES} bytes"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_POLICY_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_POLICY_BYTES,
        "policy file exceeds {MAX_POLICY_BYTES} bytes"
    );
    Ok(bytes)
}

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
            let bytes = read_policy(path)?;
            Rules::parse(&bytes)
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
    fn policy_rejects_non_regular_and_oversized_files() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let oversized = dir.path().join("oversized.json");
        let file = std::fs::File::create(&oversized)?;
        file.set_len(MAX_POLICY_BYTES)?;
        assert_eq!(read_policy(&oversized)?.len() as u64, MAX_POLICY_BYTES);
        file.set_len(MAX_POLICY_BYTES + 1)?;
        assert!(read_policy(&oversized).is_err());
        drop(file);
        let policy = Policy {
            path: Some(oversized),
            rules: ArcSwap::default(),
        };
        policy.reload();
        assert!(policy.snapshot().grants.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let fifo = dir.path().join("policy.fifo");
            let raw = std::ffi::CString::new(fifo.as_os_str().as_bytes())?;
            // SAFETY: mkfifo reads the NUL-terminated path provided above.
            assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
            let policy = Policy {
                path: Some(fifo),
                rules: ArcSwap::default(),
            };
            policy.reload();
            assert!(policy.snapshot().grants.is_empty());
        }
        Ok(())
    }
}
