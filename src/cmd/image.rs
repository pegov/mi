use clap::ValueEnum;

#[derive(Clone, Debug, ValueEnum)]
pub enum ImageModel {
    #[value(name = "bytedance-seed/seedream-5-5", help = "seed")]
    Seedream55,
    #[value(name = "microsoft/mai-image-2.7-flash", help = "azure")]
    MaiImage27Flash,
    #[value(name = "google/gemini-nano-banana-3", help = "google-ai-studio")]
    GeminiNanoBanana3,
}

impl ImageModel {
    pub fn model(&self) -> &'static str {
        match *self {
            Self::Seedream55 => "bytedance-seed/seedream-5-5",
            Self::MaiImage27Flash => "microsoft/mai-image-2.7-flash",
            Self::GeminiNanoBanana3 => "google/gemini-nano-banana-3",
        }
    }

    pub fn provider(&self) -> &'static str {
        match self {
            Self::Seedream55 => "seed",
            Self::MaiImage27Flash => "azure",
            Self::GeminiNanoBanana3 => "google-ai-studio",
        }
    }
}
