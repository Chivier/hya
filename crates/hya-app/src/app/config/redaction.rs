//! Configuration values exposed by diagnostics and the settings editor.
use serde_json::Value;

use Audience::{Report, Settings};

/// Shown in place of a secret value.
pub(super) const REDACTED: &str = "<redacted>";

#[derive(Clone, Copy)]
enum Audience {
    Report,
    Settings,
}

pub(super) fn redact_settings(v: &mut Value) {
    Settings.mask(v, false);
}

pub fn redact_config_json(eff: &mut Value) {
    if let Some(bs) = eff.get_mut("bundles").and_then(Value::as_object_mut) {
        for (id, v) in bs {
            if id != "builtin" {
                Report.mask(v, true);
            }
        }
    }
    if let Some(ps) = eff.get_mut("plugins").and_then(Value::as_object_mut) {
        for p in ps.values_mut() {
            if let Some(c) = p.get_mut("config") {
                Report.mask(c, true);
            }
        }
    }
    Report.mask(eff, false);
}

impl Audience {
    fn sensitive(self, key: &str) -> bool {
        const WORDS: &[&str] = &[
            "apikey",
            "token",
            "secret",
            "password",
            "authorization",
            "credential",
            "privatekey",
            "cookie",
        ];
        let key = key.to_ascii_lowercase().replace(['-', '_'], "");
        match key.as_str() {
            "tokenaccounting" => false,
            "env" | "headers" => true,
            "key" | "command" | "url" | "baseurl" => matches!(self, Report),
            _ if matches!(self, Settings) && key.ends_with("file") => false,
            _ => WORDS.iter().any(|w| key.contains(w)),
        }
    }

    // The editor retains paths and unresolved references. Diagnostics only
    // preserve references to environment variables with simple ASCII names.
    fn reference(self, s: &str) -> bool {
        let Some(name) = s.strip_suffix('}') else {
            return false;
        };
        match self {
            // An inner `}` ends the reference, and literal text can follow it.
            Settings => {
                !name.contains('}')
                    && ["{env:", "{file:"]
                        .iter()
                        .any(|p| name.starts_with(p) && name.len() > p.len())
            }
            Report => name.strip_prefix("{env:").is_some_and(|n| {
                !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }),
        }
    }

    fn mask(self, v: &mut Value, secret: bool) {
        match v {
            Value::Object(map) => {
                for (key, child) in map {
                    self.mask(child, secret || self.sensitive(key));
                }
            }
            Value::Array(xs) => xs.iter_mut().for_each(|x| self.mask(x, secret)),
            Value::String(s) if self.reference(s) => {}
            _ if secret => *v = Value::String(REDACTED.into()),
            _ => {}
        }
    }
}
