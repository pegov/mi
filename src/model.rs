use reqwest::Url;
use serde::Deserialize;

use crate::{cmd::OpenRouterModel, responses::ProviderPreferences, tui::Tui};

#[derive(Deserialize)]
pub struct OpenCodeModelInfo {
    pub limit: OpenCodeModelLimits,
    pub modalities: Option<ModelArchitecture>,
}

#[derive(Deserialize)]
pub struct LlamaProps {
    pub default_generation_settings: LlamaGenerationSettings,
    pub media_marker: Option<String>,
}

#[derive(Deserialize)]
pub struct LlamaGenerationSettings {
    pub n_ctx: Option<u64>,
}

#[derive(Deserialize)]
pub struct OpenCodeModelLimits {
    pub context: Option<u64>,
    pub output: Option<u64>,
}

#[derive(Deserialize)]
pub struct DeepSeekModelInfo {
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    #[serde(flatten)]
    pub architecture: ModelArchitecture,
}

#[derive(Debug, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub architecture: ModelArchitecture,
    #[serde(flatten)]
    pub limits: ModelLimits,
}

#[derive(Debug, Deserialize)]
pub struct ModelArchitecture {
    #[serde(default, alias = "input")]
    pub input_modalities: Vec<String>,
    #[serde(default, alias = "output")]
    pub output_modalities: Vec<String>,
}

impl ModelArchitecture {
    pub fn to_status(&self) -> String {
        let badge = |modalities: &[String]| {
            let mut badge = String::new();
            if modalities
                .iter()
                .any(|value| value == "image" || value.starts_with("image/"))
            {
                badge.push('I');
            }
            if modalities.iter().any(|value| value == "text") {
                badge.push('T');
            }
            badge
        };
        format!(
            "{} -> {}",
            badge(&self.input_modalities),
            badge(&self.output_modalities)
        )
    }
}

#[derive(Debug, Deserialize)]
pub struct ModelLimits {
    pub context_length: u64,
    #[serde(alias = "top_provider")]
    pub output: ModelTopProvider,
}

#[derive(Debug, Deserialize)]
pub struct ModelTopProvider {
    #[serde(alias = "max_output_tokens")]
    pub max_completion_tokens: Option<u64>,
}

#[derive(Deserialize)]
pub struct EndpointsResponse {
    pub data: ModelEndpoints,
}

#[derive(Deserialize)]
pub struct ModelEndpoints {
    pub endpoints: Vec<Endpoint>,
}

#[derive(Deserialize)]
pub struct Endpoint {
    pub tag: Option<String>,
}

pub fn get_model_info(
    client: &reqwest::blocking::Client,
    url: &str,
    model: &OpenRouterModel,
    tui: &mut Tui,
) -> anyhow::Result<(ModelInfo, ProviderPreferences)> {
    let model_id = model.model();
    let client = client.clone();
    let url = url.to_owned();
    let query_model_id = model_id.to_owned();
    let skip_endpoints = matches!(model, OpenRouterModel::DeepSeek);
    let (info, endpoints) = tui.run(move |_| {
        let query_url = Url::parse_with_params(&url, &[("q", &query_model_id)])?;
        let response = client.get(query_url).send()?;
        let status = response.status();
        let body_text = response.text()?;
        if !status.is_success() {
            anyhow::bail!("API {status} error: {body_text}");
        }
        let body: serde_json::Value = serde_json::from_str(&body_text)
            .map_err(|e| anyhow::anyhow!("invalid JSON: {e} — body: {body_text}"))?;
        let models = body["data"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("missing data array in response"))?;
        let model_value = models
            .iter()
            .find(|value| value["id"] == query_model_id)
            .ok_or_else(|| anyhow::anyhow!("model '{query_model_id}' not found"))?;
        let info: ModelInfo = serde_json::from_value(model_value.clone())?;
        if skip_endpoints {
            return Ok((info, None));
        }

        let mut endpoints_url = Url::parse(&url)?;
        {
            let mut segments = endpoints_url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid models URL"))?;
            segments.pop_if_empty();
            for part in info.id.split('/') {
                segments.push(part);
            }
            segments.push("endpoints");
        }
        let response = client.get(endpoints_url).send()?;
        let status = response.status();
        let body_text = response.text()?;
        if !status.is_success() {
            anyhow::bail!("API {status} error: {body_text}");
        }
        let body: EndpointsResponse = serde_json::from_str(&body_text)
            .map_err(|e| anyhow::anyhow!("invalid endpoints response: {e} — body: {body_text}"))?;
        Ok((info, Some(body.data.endpoints)))
    })??;

    let Some(endpoints) = endpoints else {
        return Ok((info, model.provider()));
    };

    for &provider in model.provider_order() {
        if endpoints
            .iter()
            .any(|endpoint| endpoint.tag.as_deref() == Some(provider))
        {
            let mut providers = model.provider();
            providers.order = vec![provider.to_owned()];
            return Ok((info, providers));
        }
        tui.write(&format!(
            "Provider '{provider}' is currently unavailable.\n"
        ))?;
    }

    anyhow::bail!("no available provider for model '{model_id}'");
}
