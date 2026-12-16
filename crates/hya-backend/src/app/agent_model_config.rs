//! Model and reasoning pins in the base TOML configuration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hya_native_v3_wire::domain::ModelRef;
use toml_edit::Item;

use crate::app::config::{read_document, set_value, table_at, write_document};
use crate::app::files::lock_for;
use crate::engine::{AgentModelConfiguration, AgentOrigin};
use crate::provider::ReasoningEffort;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentModelConfigFiles {
    global_file: PathBuf,
}

impl AgentModelConfigFiles {
    #[must_use]
    pub fn new(global_file: PathBuf) -> Self {
        Self { global_file }
    }

    pub(crate) fn global_path(&self) -> &Path {
        &self.global_file
    }

    pub(crate) fn load_with_efforts(
        &self,
        servable: impl Fn(&ModelRef) -> bool,
    ) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
        let s = crate::app::config::EngineSettings::load_at(&self.global_file)?;
        s.agents(&s.categories()?, servable)
    }

    pub fn set_model(
        &self,
        _origin: AgentOrigin<'_>,
        id: &str,
        model: Option<&ModelRef>,
    ) -> anyhow::Result<PathBuf> {
        let (p, _lock) = (&self.global_file, lock_for(&self.global_file)?);
        let mut doc = read_document(p)?;
        if let Some(m) = model {
            let agents = table_at(doc.as_table_mut(), "agents")?;
            set_value(table_at(agents, id)?, "model", m.as_str());
        } else if doc
            .get_mut("agents")
            .and_then(Item::as_table_like_mut)
            .and_then(|a| a.get_mut(id))
            .and_then(Item::as_table_like_mut)
            .and_then(|a| a.remove("model"))
            .is_none()
        {
            return Ok(p.clone());
        }
        write_document(p, &doc)?;
        Ok(p.clone())
    }
}
