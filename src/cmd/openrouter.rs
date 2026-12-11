use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, ValueEnum)]
pub enum OpenRouterModel {
    #[default]
    #[serde(rename = "none")]
    #[value(name = "none")]
    None,
    #[serde(rename = "deepseek")]
    #[value(name = "deepseek")]
    DeepSeek,
    #[serde(rename = "hy4-flash")]
    #[value(name = "hy4-flash")]
    Hy4Flash,
    #[serde(rename = "glm-flash")]
    #[value(name = "glm-flash")]
    GlmFlash,
    #[serde(rename = "luna/flex")]
    #[value(name = "luna/flex")]
    OpenAILunaFlex,
    #[serde(rename = "terra/flex")]
    #[value(name = "terra/flex")]
    OpenAITerraFlex,
    #[serde(rename = "luna")]
    #[value(name = "luna")]
    OpenAILuna,
    #[serde(rename = "terra")]
    #[value(name = "terra")]
    OpenAITerra,
    #[serde(rename = "sol")]
    #[value(name = "sol")]
    OpenAISol,
    #[serde(rename = "kimi")]
    #[value(name = "kimi")]
    Kimi,
    #[serde(rename = "muse-ember")]
    #[value(name = "muse-ember")]
    MuseEmber,
    #[serde(rename = "neon")]
    #[value(name = "neon")]
    Gemini4Neon,
    #[serde(rename = "opus")]
    #[value(name = "opus")]
    AnthropicOpus,
}

impl OpenRouterModel {
    pub fn as_str(&self) -> &str {
        match *self {
            Self::None => "none",
            Self::DeepSeek => "deepseek",
            Self::Hy4Flash => "hy4-flash",
            Self::GlmFlash => "glm-flash",
            Self::OpenAILunaFlex => "luna/flex",
            Self::OpenAITerraFlex => "terra/flex",
            Self::OpenAILuna => "luna",
            Self::OpenAITerra => "terra",
            Self::OpenAISol => "sol",
            Self::Kimi => "kimi",
            Self::MuseEmber => "muse-ember",
            Self::Gemini4Neon => "neon",
            Self::AnthropicOpus => "opus",
        }
    }

    pub fn model(&self) -> &str {
        match *self {
            Self::None => "none",
            Self::DeepSeek => "deepseek/deepseek-v4.1-flash-1017",
            Self::Hy4Flash => "tencent/hy4-flash",
            Self::GlmFlash => "z-ai/glm-5.3-flash",
            Self::OpenAILunaFlex | Self::OpenAILuna => "openai/gpt-6-luna",
            Self::OpenAITerraFlex | Self::OpenAITerra => "openai/gpt-6.1-terra",
            Self::OpenAISol => "openai/gpt-6.2-sol",
            Self::Kimi => "moonshotai/kimi-k3.1-pro",
            Self::MuseEmber => "meta/muse-ember",
            Self::Gemini4Neon => "google/gemini-4-neon",
            Self::AnthropicOpus => "anthropic/claude-opus-5.5",
        }
    }

    pub fn provider_order(&self) -> &'static [&'static str] {
        match self {
            Self::None => &[],
            Self::DeepSeek => &["deepseek"],
            Self::Hy4Flash => &["tencent/fp8"],
            Self::GlmFlash => &["z-ai/fp8"],
            Self::OpenAILunaFlex | Self::OpenAITerraFlex => &["openai/flex"],
            Self::OpenAILuna | Self::OpenAITerra | Self::OpenAISol => &["openai"],
            Self::Kimi => &["moonshotai/mxfp4"],
            Self::MuseEmber => &["meta"],
            Self::Gemini4Neon => &["google-vertex/global"],
            Self::AnthropicOpus => &["anthropic"],
        }
    }

    pub fn provider(&self) -> crate::responses::ProviderPreferences {
        crate::responses::ProviderPreferences {
            order: self
                .provider_order()
                .iter()
                .map(|&name| name.to_owned())
                .collect(),
            allow_fallbacks: false,
        }
    }

    pub fn service_tier(&self) -> Option<&'static str> {
        match *self {
            Self::OpenAILunaFlex | Self::OpenAITerraFlex => Some("flex"),
            Self::None
            | Self::DeepSeek
            | Self::Hy4Flash
            | Self::GlmFlash
            | Self::OpenAILuna
            | Self::OpenAITerra
            | Self::OpenAISol
            | Self::Kimi
            | Self::MuseEmber
            | Self::Gemini4Neon
            | Self::AnthropicOpus => None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, ValueEnum)]
pub enum OpenRouterReasoning {
    #[serde(rename = "none")]
    #[value(name = "none")]
    None,
    #[default]
    #[serde(rename = "low")]
    #[value(name = "low")]
    Low,
    #[serde(rename = "medium")]
    #[value(name = "medium")]
    Medium,
    #[serde(rename = "high")]
    #[value(name = "high")]
    High,
}

impl OpenRouterReasoning {
    pub fn as_str(&self) -> &'static str {
        match *self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

impl std::str::FromStr for OpenRouterModel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        clap::ValueEnum::from_str(s, true)
    }
}

impl std::str::FromStr for OpenRouterReasoning {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        clap::ValueEnum::from_str(s, true)
    }
}
