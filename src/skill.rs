use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use walkdir::WalkDir;

use crate::xdg::get_skills_dir;

#[derive(Clone, Debug)]
pub struct Skill {
    pub base_path: PathBuf,
    pub full: String,
    pub name: String,
    pub description: String,
    pub disable_model_invocation: bool,
    #[allow(dead_code)]
    pub body: String,
}

#[derive(Deserialize)]
struct SkillYaml {
    name: String,
    description: String,
    #[serde(rename = "disable-model-invocation", default)]
    disable_model_invocation: bool,
}

struct SkillParsed {
    full: String,
    yaml: SkillYaml,
    body: String,
}

impl SkillParsed {
    fn new(full: String, yaml: SkillYaml, body: String) -> Self {
        Self { full, yaml, body }
    }
}

const SKILL_MD: &str = "SKILL.md";

impl Skill {
    fn new(skill_parsed: SkillParsed, base_path: PathBuf) -> Self {
        Self {
            base_path,
            full: skill_parsed.full,
            name: skill_parsed.yaml.name,
            description: skill_parsed.yaml.description,
            disable_model_invocation: skill_parsed.yaml.disable_model_invocation,
            body: skill_parsed.body,
        }
    }

    pub fn from_dir(dir_path: &Path) -> anyhow::Result<Skill> {
        let skill_path = dir_path.join(SKILL_MD);

        let content = fs::read_to_string(skill_path)?;
        let skill_parsed = parse_skill_str(&content)?;

        Ok(Skill::new(skill_parsed, dir_path.to_owned()))
    }

    pub fn format(&self) -> String {
        format!(
            "- [{}] {}: {}",
            self.base_path.to_string_lossy(),
            self.name,
            self.description,
        )
    }
}

fn parse_skill_str(skill_str: &str) -> anyhow::Result<SkillParsed> {
    let start = skill_str
        .strip_prefix("---")
        .ok_or(anyhow::anyhow!("wrong md format: first!"))?;

    let end_pos = start
        .find("\n---")
        .ok_or(anyhow::anyhow!("wrong md format: second!"))?;

    let yaml_str = &start[..end_pos];
    let yaml: SkillYaml = serde_yaml::from_str(yaml_str)?;
    let body = &start[end_pos + 4..].trim();

    Ok(SkillParsed::new(
        skill_str.to_owned(),
        yaml,
        body.to_string(),
    ))
}

pub fn parse_skills() -> anyhow::Result<Vec<Skill>> {
    WalkDir::new(get_skills_dir()?)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir())
        .filter(|e| e.path().join(SKILL_MD).is_file())
        .map(|e| Skill::from_dir(e.path()))
        .collect()
}

pub fn format_skills(skills: &[Skill]) -> String {
    assert!(!skills.is_empty());

    let skills_format = skills
        .iter()
        .map(|s| s.format())
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "Available skills:\n\n{skills_format}\n\nIf a user request matches any skill description, load the skill's `<base_path>/SKILL.md` first, unless the user manually invoked it and its full content is already included in the user message. In that case, use the included content and do not reread the `SKILL.md` file."
    )
}

pub fn is_skill_invocation(prompt: &str) -> Option<(&str, &str)> {
    let prompt = prompt.trim();
    let rest = prompt
        .strip_prefix("/skill:")
        .or_else(|| prompt.strip_prefix('/'))?;
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if name.is_empty() {
        return None;
    }
    Some((name, args.trim_start()))
}

pub fn apply_skill(skills: &[Skill], user_prompt: &mut String) -> Option<String> {
    if let Some((name, args)) = is_skill_invocation(&user_prompt.clone()) {
        if let Some(res) = manually_invoke_skill(skills, name, args) {
            *user_prompt = res;
            return Some(name.to_owned());
        }
        user_prompt.push('\n');
        user_prompt.push_str(&format!("Failed to find skill by name: {name}."));
    }
    None
}

pub fn manually_invoke_skill(skills: &[Skill], name: &str, args: &str) -> Option<String> {
    let skill = skills.iter().find(|s| s.name == name)?;

    if args.is_empty() {
        return Some(skill.full.clone());
    }

    Some(format!(
        "[Manual skill invocation]\nAuto-inserting SKILL.md text:\n{}\nARGUMENTS: {}",
        skill.full.trim(),
        args.trim()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_skill_str() {
        let skill_str = "---
name: name
description: desc
---
FULL BODY";

        let skill_yaml = parse_skill_str(skill_str).unwrap();
        assert_eq!(skill_yaml.yaml.name, "name");
        assert_eq!(skill_yaml.yaml.description, "desc");
        assert_eq!(skill_yaml.body, "FULL BODY");
    }
}
