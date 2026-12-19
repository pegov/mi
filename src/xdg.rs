use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::cmd::{OpenRouterModel, OpenRouterReasoning};

#[derive(Debug, Deserialize)]
pub struct Config {
    pub local: LocalConfig,
    pub openrouter: ApiConfig,
    pub deepseek: Option<ApiConfig>,
    pub opencode: Option<ApiConfig>,
    pub jev: JevConfig,
    #[serde(default)]
    pub profiles: HashMap<String, Profile>,
    #[serde(default)]
    pub projects: HashMap<String, ProjectConfig>,
    #[serde(default)]
    pub compaction: Option<CompactionConfig>,
}

#[derive(Debug, Deserialize)]
pub struct ProjectConfig {
    pub paths: Vec<PathBuf>,
    pub profiles: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CompactionConfig {
    pub enabled: Option<bool>,
    #[serde(alias = "cacheAware")]
    pub cache_aware: Option<bool>,
    #[serde(alias = "compactAtPercent")]
    pub compact_at_percent: Option<u64>,
    #[serde(alias = "keepRecentTokens")]
    pub keep_recent_tokens: Option<u64>,
    #[serde(default, alias = "modelOverrides")]
    pub model_overrides: Option<HashMap<String, ModelOverride>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ModelOverride {
    #[serde(alias = "compactAtPercent")]
    pub compact_at_percent: Option<u64>,
    #[serde(alias = "keepRecentTokens")]
    pub keep_recent_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Profile {
    #[serde(default, alias = "system_prompt_presets")]
    pub spp: Vec<String>,
    pub model: Option<OpenRouterModel>,
    pub reasoning: Option<OpenRouterReasoning>,
}

impl Config {
    pub fn load_profile(
        &self,
        profile: Option<&str>,
        cli_spp: Vec<String>,
        quiet: bool,
    ) -> Result<Profile> {
        let mut profile = match profile {
            Some(name) => {
                let mut available = self.profiles.keys().map(String::as_str).collect::<Vec<_>>();
                available.sort();
                let profile = self.profiles.get(name).ok_or_else(|| {
                    anyhow::anyhow!(
                        "unknown profile {name:?}, available: {}",
                        available.join(", ")
                    )
                })?;
                if !quiet {
                    println!(
                        "Loaded profile {name:?} | spps: {} | model: {} | reasoning: {}",
                        profile.spp.join(", "),
                        profile
                            .model
                            .as_ref()
                            .map_or("default", OpenRouterModel::as_str),
                        profile
                            .reasoning
                            .as_ref()
                            .map_or("default", OpenRouterReasoning::as_str),
                    );
                }

                profile.clone()
            }
            None => {
                let mut merged = Profile::default();
                let cwd = env::current_dir()?;
                for project in self.projects.values().filter(|p| p.paths.contains(&cwd)) {
                    for name in &project.profiles {
                        let profile = self.load_profile(Some(name), Vec::new(), quiet)?;
                        merged.spp.extend(profile.spp);
                        if profile.model.is_some() {
                            merged.model = profile.model;
                        }
                        if profile.reasoning.is_some() {
                            merged.reasoning = profile.reasoning;
                        }
                    }
                }
                merged
            }
        };
        profile.spp.extend(cli_spp);
        Ok(profile)
    }
}

#[derive(Debug, Deserialize)]
pub struct LocalConfig {
    pub base_url: String,
}

#[derive(Debug, Deserialize)]
pub struct ApiConfig {
    pub base_url: String,
}

#[derive(Debug, Deserialize)]
pub struct JevConfig {
    pub url: String,
}

fn get_config_dir() -> Result<PathBuf> {
    let dir = match env::var_os("XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => env::home_dir()
            .ok_or(anyhow::anyhow!("could not find home directory for config"))?
            .join(".config"),
    };
    Ok(dir.join("mi"))
}

pub fn load_system_prompt_preset(name: &str) -> Result<String> {
    let dir = get_config_dir()?.join("sp-presets");

    let mut names = fs::read_dir(&dir)
        .context(format!("reading: {}", dir.display()))?
        .map(|entry| {
            let entry = entry?;
            let path = entry.path();

            if !entry.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "md") {
                return Ok(None);
            }

            Ok(path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_owned))
        })
        .collect::<Result<Vec<Option<String>>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    names.sort();
    if !names.iter().any(|preset| preset == name) {
        anyhow::bail!(
            "unknown system prompt preset {name:?}, available: {}",
            names.join(", ")
        );
    }

    let path = dir.join(format!("{name}.md"));
    fs::read_to_string(&path).context(format!("reading {}", path.display()))
}

pub fn get_skills_dir() -> Result<PathBuf> {
    Ok(env::home_dir()
        .ok_or(anyhow::anyhow!("could not find home directory for skills"))?
        .join(".agents")
        .join("skills"))
}

pub fn session_project(config: &Config) -> Result<String> {
    let cwd = env::current_dir()?;
    let mut best: Option<(usize, &str)> = None;
    for (name, project) in &config.projects {
        for path in &project.paths {
            if cwd.starts_with(path) {
                let depth = path.components().count();
                if best.is_none_or(|(best_depth, _)| depth > best_depth) {
                    best = Some((depth, name));
                }
            }
        }
    }
    Ok(best.map_or("default", |(_, name)| name).to_owned())
}

pub fn get_sessions_dir(project: &str) -> Result<PathBuf> {
    let dir = match env::var_os("XDG_STATE_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => env::home_dir()
            .ok_or(anyhow::anyhow!(
                "could not find home directory for sessions"
            ))?
            .join(".local/state"),
    };
    Ok(dir.join("mi").join("sessions").join(project))
}

pub fn new_session_path(dir: &Path) -> PathBuf {
    let now = time::OffsetDateTime::now_utc();
    let date = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}-{:09}",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.nanosecond()
    );
    dir.join(format!("session-{date}-{}.json", uuid::Uuid::new_v4()))
}

pub fn session_id(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("session-")?.strip_suffix(".json")?;
    if !stem.is_ascii() || stem.len() < 37 {
        return None;
    }
    let (stamp, id) = stem.split_at(stem.len() - 36);
    stamp.strip_suffix('-')?;
    Some(id)
}

pub fn session_timestamp(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("session-")?.strip_suffix(".json")?;
    if !stem.is_ascii() || stem.len() < 15 {
        return None;
    }
    Some(&stem[..15])
}

pub fn local_utc_offset() -> Result<time::UtcOffset> {
    let output = Command::new("date").arg("+%z").output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    let sign = if text.starts_with('-') { -1 } else { 1 };
    anyhow::ensure!(text.len() == 5, "unexpected date offset: {text:?}");
    let hours = sign * text[1..3].parse::<i8>()?;
    let minutes = sign * text[3..5].parse::<i8>()?;
    Ok(time::UtcOffset::from_hms(hours, minutes, 0)?)
}

pub fn format_session_time(timestamp: &str, offset: time::UtcOffset) -> Option<String> {
    if !timestamp.is_ascii() || timestamp.len() < 15 {
        return None;
    }
    let date = time::Date::from_calendar_date(
        timestamp[0..4].parse().ok()?,
        time::Month::try_from(timestamp[4..6].parse::<u8>().ok()?).ok()?,
        timestamp[6..8].parse().ok()?,
    )
    .ok()?;
    let clock = time::Time::from_hms(
        timestamp[9..11].parse().ok()?,
        timestamp[11..13].parse().ok()?,
        timestamp[13..15].parse().ok()?,
    )
    .ok()?;
    let local = time::PrimitiveDateTime::new(date, clock)
        .assume_utc()
        .to_offset(offset);
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        local.year(),
        local.month() as u8,
        local.day(),
        local.hour(),
        local.minute(),
        local.second()
    ))
}

pub fn session_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error.into()),
    };
    let mut files = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file() && session_id(path).is_some())
        .collect::<Vec<_>>();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    Ok(files)
}

pub fn resolve_session_path(dir: &Path, id: Option<&str>) -> Result<PathBuf> {
    let files = session_files(dir)?;
    let Some(id) = id else {
        return files
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no sessions found in {}", dir.display()));
    };
    let mut matches = files
        .into_iter()
        .filter(|path| session_id(path).is_some_and(|session| session.starts_with(id)));
    let path = matches
        .next()
        .ok_or_else(|| anyhow::anyhow!("no session found with id {id}"))?;
    anyhow::ensure!(matches.next().is_none(), "session id {id} is ambiguous");
    Ok(path)
}

pub fn parse_config() -> Result<Config> {
    let config_path = get_config_dir()?.join("config.json");
    let config_str = fs::read_to_string(&config_path)?;
    Ok(serde_json::from_str(&config_str)?)
}

pub fn open_editor(user_prompt: &str) -> anyhow::Result<String> {
    let temp_file = tempfile::NamedTempFile::new()?;
    let temp_file_path = temp_file.path();

    fs::write(temp_file_path, user_prompt)?;

    let status = Command::new("nvim")
        .args(["-c", "normal! G$", &temp_file_path.to_string_lossy()])
        .status()?;

    if !status.success() {
        anyhow::bail!("failed to write file");
    }

    Ok(fs::read_to_string(temp_file_path)?.trim().to_string())
}

pub fn get_root_agents_md() -> Result<Option<String>> {
    match fs::read_to_string("AGENTS.md") {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
