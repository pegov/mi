use std::{process::Stdio, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::cmd::SttModel;

const MAX_AUDIO_BYTES: usize = 25_000_000;
const MAX_BODY_BYTES: usize = MAX_AUDIO_BYTES.div_ceil(3) * 4 + 8192;
const MAX_RETRIES: u32 = 4;
const TRANSCRIPTION_PATH: &str = "/audio/transcriptions";

type RequestError = (StatusCode, &'static str);

#[derive(Clone)]
struct Gateway {
    client: reqwest::Client,
    url: reqwest::Url,
    model: &'static str,
    provider: &'static str,
}

#[derive(Serialize)]
struct TranscriptionRequest {
    model: &'static str,
    input_audio: Audio,
    provider: Provider,
}

#[derive(Deserialize)]
struct AudioUpload {
    input_audio: Audio,
}

#[derive(Deserialize, Serialize)]
struct Audio {
    data: String,
    format: String,
}

#[derive(Serialize)]
struct Provider {
    only: [&'static str; 1],
}

#[derive(Deserialize, Serialize)]
struct Transcript {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<Usage>,
}

#[derive(Deserialize, Serialize)]
struct Usage {
    #[serde(skip_serializing_if = "Option::is_none")]
    seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_tokens: Option<u64>,
}

pub fn serve(host: &str, port: u16, model: SttModel, base_url: &str) -> anyhow::Result<()> {
    let (model, provider) = match model {
        SttModel::Mai => ("microsoft/mai-transcribe-2.5", "azure"),
    };

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let gateway = Gateway {
                client: reqwest::Client::builder()
                    .timeout(Duration::from_secs(75))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?,
                url: format!("{}{TRANSCRIPTION_PATH}", base_url.trim_end_matches('/')).parse()?,
                model,
                provider,
            };
            let router = Router::new()
                .route(TRANSCRIPTION_PATH, post(transcribe))
                .layer(DefaultBodyLimit::max(MAX_BODY_BYTES));
            let listener = tokio::net::TcpListener::bind((host, port)).await?;
            eprintln!(
                "STT server listening on http://{}{TRANSCRIPTION_PATH} | model: {model} | provider: {provider}",
                listener.local_addr()?
            );

            axum::serve(listener, router.with_state(gateway))
                .with_graceful_shutdown(async {
                    tokio::signal::ctrl_c().await.ok();
                })
                .await?;
            Ok(())
        })
}

async fn transcribe(
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Transcript>, RequestError> {
    if headers
        .get("sec-fetch-site")
        .is_some_and(|site| site == "cross-site")
    {
        return Err((StatusCode::FORBIDDEN, "cross-site uploads are not allowed"));
    }

    let AudioUpload { input_audio } = serde_json::from_slice(&body).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "expected input_audio with data and format",
        )
    })?;
    let mut format = input_audio.format.to_ascii_lowercase();
    if !matches!(format.as_str(), "wav" | "mp3" | "m4a" | "flac" | "webm") {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected WAV, MP3, M4A, FLAC, or WebM audio",
        ));
    }
    let decoded = STANDARD.decode(input_audio.data).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "input_audio.data must be base64 audio",
        )
    })?;
    let audio = decoded.as_slice();
    if audio.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "audio is empty"));
    }
    if audio.len() > MAX_AUDIO_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "audio exceeds 25 MB"));
    }

    let converted;
    let audio = if matches!(format.as_str(), "m4a" | "webm") {
        converted = convert_audio(audio, &format).await?;
        format = "flac".to_owned();
        converted.as_slice()
    } else {
        audio
    };

    let payload = TranscriptionRequest {
        model: gateway.model,
        input_audio: Audio {
            data: STANDARD.encode(audio),
            format,
        },
        provider: Provider {
            only: [gateway.provider],
        },
    };
    let mut delay = Duration::from_secs(1);
    let mut attempt = 0;
    let response = loop {
        let response = gateway
            .client
            .post(gateway.url.clone())
            .json(&payload)
            .send()
            .await
            .map_err(|err| {
                eprintln!("STT gateway request failed: {}", err.without_url());
                (
                    StatusCode::BAD_GATEWAY,
                    "transcription gateway request failed",
                )
            })?;
        if response.status() != StatusCode::TOO_MANY_REQUESTS || attempt == MAX_RETRIES {
            break response;
        }
        if let Some(retry_after) = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
        {
            delay = delay.max(Duration::from_secs(retry_after));
        }
        eprintln!(
            "STT gateway returned 429, retrying in {}s (retry {}/{MAX_RETRIES})",
            delay.as_secs_f64(),
            attempt + 1,
        );
        tokio::time::sleep(delay).await;
        delay *= 2;
        attempt += 1;
    };
    let status = response.status();
    if !status.is_success() {
        let status = if status.is_client_error() || status.is_server_error() {
            status
        } else {
            StatusCode::BAD_GATEWAY
        };
        return Err((status, "transcription gateway rejected the request"));
    }

    response.json().await.map(Json).map_err(|_| {
        (
            StatusCode::BAD_GATEWAY,
            "transcription gateway returned an invalid response",
        )
    })
}

async fn convert_audio(audio: &[u8], format: &str) -> Result<Vec<u8>, RequestError> {
    let temp_error = |_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not stage audio for conversion",
        )
    };
    let input = tempfile::NamedTempFile::new().map_err(temp_error)?;
    tokio::fs::write(input.path(), audio)
        .await
        .map_err(temp_error)?;

    let mut command = tokio::process::Command::new("ffmpeg");
    command.args([
        "-loglevel",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-f",
    ]);
    if format == "m4a" {
        command.args(["mov", "-enable_drefs", "0"]);
    } else {
        command.arg("matroska");
    }

    let mut child = command
        .arg("-i")
        .arg(input.path())
        .args([
            "-map", "0:a:0", "-ac", "1", "-ar", "16000", "-f", "flac", "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| {
            eprintln!("could not start ffmpeg: {err}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "M4A and WebM uploads require ffmpeg",
            )
        })?;
    let mut stdout = child
        .stdout
        .take()
        .unwrap()
        .take((MAX_AUDIO_BYTES + 1) as u64);
    let mut flac = Vec::new();

    let status = tokio::time::timeout(Duration::from_secs(60), async {
        stdout.read_to_end(&mut flac).await?;
        drop(stdout);
        child.wait().await
    })
    .await
    .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "audio conversion timed out"))?;
    if flac.len() > MAX_AUDIO_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "converted audio exceeds 25 MB",
        ));
    }
    if !status.is_ok_and(|status| status.success()) || flac.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "could not convert audio to FLAC",
        ));
    }
    Ok(flac)
}
