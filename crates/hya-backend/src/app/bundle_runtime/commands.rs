//! Decode bundle command assets while preparing the runtime catalog.

use serde::Deserialize;

use crate::bundle::Bundle;
use crate::engine::BundleCommandTemplate;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleCommandsManifest {
    schema_version: u32,
    commands: Vec<BundleCommandEntry>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleCommandEntry {
    name: String,
    description: String,
    template: String,
    #[serde(default)]
    hints: Vec<String>,
    #[serde(default)]
    subtask: Option<bool>,
}

pub fn commands_from_bundles<'a>(
    bundles: impl IntoIterator<Item = &'a Bundle>,
) -> Result<Vec<BundleCommandTemplate>, String> {
    let mut out = Vec::new();
    for b in bundles {
        let Some(asset) = b.extensions().iter().find(|a| a.local_id == "commands") else {
            continue;
        };
        let bid = &b.identity().id;
        let m: BundleCommandsManifest = serde_norway::from_str(&asset.content)
            .map_err(|e| format!("{bid} commands asset: {e}"))?;
        if m.schema_version != 1 {
            return Err(format!(
                "{bid}: unsupported commands schema {}",
                m.schema_version
            ));
        }
        for c in m.commands {
            let template = b
                .extensions()
                .iter()
                .find(|a| a.local_id == c.template)
                .map(|a| a.content.clone())
                .ok_or_else(|| format!("{bid}: missing `{}` template asset", c.template))?;
            out.push(BundleCommandTemplate {
                name: c.name,
                description: c.description,
                template,
                hints: c.hints,
                subtask: c.subtask,
            });
        }
    }
    Ok(out)
}
