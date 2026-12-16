use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use thiserror::Error;

pub const MAX_SKILL_NAME_CHARS: usize = 64;
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedSkill {
    pub name: String,
    pub description: String,
    pub content: String,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    pub disable_model_invocation: bool,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillCatalogEntry {
    pub name: String,
    pub description: String,
    pub content: String,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    pub path: PathBuf,
    pub dir: PathBuf,
    pub origin: SkillCatalogOrigin,
    pub disable_model_invocation: bool,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillDiagnostic {
    pub path: PathBuf,
    pub kind: SkillDiagnosticKind,
    pub message: String,
}
#[derive(Clone, Debug, Default)]
pub struct SkillDiscovery {
    pub skills: Vec<SkillCatalogEntry>,
    pub diagnostics: Vec<SkillDiagnostic>,
}
#[derive(Clone, Default)]
pub struct SkillPlane {
    skills: Arc<Vec<SkillCatalogEntry>>,
}
pub struct SkillInfo {
    pub name: String,
    pub dir: Option<PathBuf>,
    pub origin: SkillCatalogOrigin,
    pub content: String,
}

str_enum! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum SkillDiagnosticKind { Invalid => "invalid", MissingName => "missing_name", MissingDescription => "missing_description", Collision => "collision", Name => "name", DescriptionLength => "description_length" }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SkillParseError {
    NoFrontmatter,
    UnclosedFrontmatter,
    Yaml(String),
    MissingName,
    MissingDescription,
    Disabled,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkillCatalogOrigin {
    Filesystem,
    Embedded,
    Virtual,
}
#[derive(Debug, Error)]
pub enum SkillError {
    #[error("skill not found: {0}")]
    NotFound(String),
}

pub fn skill_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("is empty")
    } else if name.chars().count() > MAX_SKILL_NAME_CHARS {
        Some("is longer than 64 characters")
    } else if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        Some("may use only lowercase letters, digits, and hyphens")
    } else if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
        Some("may not start or end with a hyphen or repeat one")
    } else {
        None
    }
}

pub fn is_embedded_skill(skill: &SkillCatalogEntry) -> bool {
    skill.origin == SkillCatalogOrigin::Embedded
}

pub fn skills_section(skills: &[SkillCatalogEntry]) -> Option<String> {
    let mut vis = skills
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .peekable();
    vis.peek()?;
    let mut out =
        "These skills are available on demand; read the named SKILL.md when relevant:".to_string();
    for s in vis {
        out.extend(["\n- ", &s.name, ": ", &s.description]);
    }
    Some(out)
}

impl SkillPlane {
    pub fn from_snapshot(skills: Arc<Vec<SkillCatalogEntry>>) -> Self {
        Self { skills }
    }
    pub(crate) fn body(&self, wd: &Path, name: &str) -> Option<String> {
        self.require(wd, name).ok().map(|i| i.content)
    }
    pub fn require(&self, _: &Path, name: &str) -> Result<SkillInfo, SkillError> {
        let s = self
            .skills
            .iter()
            .find(|s| s.name == name)
            .cloned()
            .ok_or_else(|| SkillError::NotFound(name.into()))?;
        let dir = (s.origin != SkillCatalogOrigin::Embedded)
            .then(|| std::fs::canonicalize(&s.dir).unwrap_or(s.dir));
        Ok(SkillInfo {
            name: s.name,
            dir,
            origin: s.origin,
            content: s.content,
        })
    }
}
