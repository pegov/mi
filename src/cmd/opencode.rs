use clap::ValueEnum;

#[derive(Clone, Debug, ValueEnum)]
pub enum OpenCodeModel {
    #[value(name = "deepseek-v4.1-flash", alias = "deepseek")]
    DeepSeekFlash,
    #[value(name = "glm-5.3", alias = "glm")]
    Glm,
    #[value(name = "kimi-k3.1-pro", alias = "kimi")]
    Kimi,
    #[value(name = "gpt-6-luna", alias = "luna")]
    Luna,
    #[value(name = "qwen4-max", alias = "qwen")]
    Qwen4,
}

impl OpenCodeModel {
    pub fn model(&self) -> &'static str {
        match self {
            Self::DeepSeekFlash => "deepseek-v4.1-flash",
            Self::Glm => "glm-5.3",
            Self::Kimi => "kimi-k3.1-pro",
            Self::Luna => "gpt-6-luna",
            Self::Qwen4 => "qwen4-max",
        }
    }
}

#[derive(Clone, Debug, Default, ValueEnum)]
pub enum OpenCodeReasoning {
    None,
    #[default]
    Low,
    Medium,
    High,
    Max,
}

impl OpenCodeReasoning {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }
}
