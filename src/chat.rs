use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, fs, path::PathBuf};

use crate::{
    compaction,
    responses::{self, InputItem, Item, ProviderPreferences, Role, Status},
    tool::CodeModeStore,
    xdg::{new_session_path, resolve_session_path},
};

const SESSION_VERSION: u32 = 1;

pub struct Chat {
    model: String,
    providers: Option<ProviderPreferences>,
    service_tier: Option<&'static str>,
    reasoning_effort: &'static str,
    tools: Vec<Value>,
    media_marker: Option<String>,
    session_dir: PathBuf,
    session_path: PathBuf,
    pub session: Session,
}

impl Chat {
    pub fn new(
        model: &str,
        providers: Option<ProviderPreferences>,
        service_tier: Option<&'static str>,
        reasoning_effort: &'static str,
        tools: Vec<Value>,
        system: &str,
        session_dir: PathBuf,
    ) -> Self {
        let session_path = new_session_path(&session_dir);
        Self {
            model: model.into(),
            providers,
            service_tier,
            reasoning_effort,
            tools,
            media_marker: None,
            session_dir,
            session_path,
            session: Session::new_system(system),
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        crate::xdg::session_id(&self.session_path)
    }

    pub fn set_media_marker(&mut self, media_marker: Option<String>) {
        self.media_marker = media_marker;
    }

    // llama.cpp's multimodal tokenizer reads this marker as an image placeholder and
    // rejects the whole prompt unless media follows, so text must never carry it.
    fn scrub(&self, input: &mut [InputItem]) {
        let Some(marker) = &self.media_marker else {
            return;
        };
        let scrub = |text: &mut String| {
            if text.contains(marker.as_str()) {
                *text = text.replace(marker.as_str(), "");
            }
        };
        let scrub_output = |output: &mut responses::FunctionOutput| match output {
            responses::FunctionOutput::Text(text) => scrub(text),
            responses::FunctionOutput::Parts(parts) => {
                for part in parts {
                    if let responses::FunctionOutputPart::InputText { text } = part {
                        scrub(text);
                    }
                }
            }
        };
        let scrub_part = |part: &mut responses::MessagePart| match part {
            responses::MessagePart::InputText { text }
            | responses::MessagePart::OutputText { text, .. } => scrub(text),
            responses::MessagePart::Refusal { refusal } => scrub(refusal),
            responses::MessagePart::InputImage { .. } => {}
        };
        let scrub_reasoning = |part: &mut responses::ReasoningPart| match part {
            responses::ReasoningPart::ReasoningText { text }
            | responses::ReasoningPart::SummaryText { text } => scrub(text),
        };
        for item in input {
            match item {
                InputItem::Message { content, .. } => scrub(content),
                InputItem::Item(Item::Message { content, .. }) => {
                    content.iter_mut().for_each(&scrub_part)
                }
                InputItem::Item(Item::FunctionCall(call)) => scrub(&mut call.arguments),
                InputItem::Item(Item::FunctionCallOutput { output, .. }) => scrub_output(output),
                InputItem::Item(Item::Reasoning {
                    content, summary, ..
                }) => content
                    .iter_mut()
                    .flatten()
                    .chain(summary.iter_mut().flatten())
                    .for_each(&scrub_reasoning),
            }
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn set_model(
        &mut self,
        model: &crate::cmd::OpenRouterModel,
        providers: Option<ProviderPreferences>,
    ) {
        self.model = model.model().into();
        self.providers = providers;
        self.service_tier = model.service_tier();
    }

    pub fn reasoning(&self) -> &str {
        self.reasoning_effort
    }

    pub fn set_reasoning(&mut self, effort: &'static str) {
        self.reasoning_effort = effort;
    }

    pub fn providers(&self) -> Option<&ProviderPreferences> {
        self.providers.as_ref()
    }

    pub fn service_tier(&self) -> Option<&'static str> {
        self.service_tier
    }

    pub fn input(&self, messages: &[Message]) -> Vec<InputItem> {
        let mut input = Vec::new();
        for message in messages {
            match message {
                Message::System(message) => input.push(InputItem::Message {
                    role: Role::System,
                    content: message.content.clone(),
                }),
                Message::User(message) if !message.images.is_empty() => {
                    let mut content = Vec::new();
                    if !message.content.is_empty() {
                        content.push(responses::MessagePart::InputText {
                            text: message.content.clone(),
                        });
                    }
                    content.extend(message.images.iter().map(|url| {
                        responses::MessagePart::InputImage {
                            image_url: url.clone(),
                            detail: "auto".into(),
                        }
                    }));
                    input.push(InputItem::Item(Item::Message {
                        id: None,
                        role: Role::User,
                        status: None,
                        phase: None,
                        content,
                    }));
                }
                Message::User(message) => input.push(InputItem::Message {
                    role: Role::User,
                    content: message.content.clone(),
                }),
                Message::Assistant(assistant) => {
                    if let Some(output) = &assistant.output
                        && output.model == self.model
                        && output.provider == self.providers
                    {
                        input.extend(output.items.iter().cloned().map(InputItem::Item));
                    } else {
                        if let Some(content) = &assistant.content {
                            input.push(InputItem::Message {
                                role: Role::Assistant,
                                content: content.clone(),
                            });
                        }
                        for call in &assistant.tool_calls {
                            input.push(InputItem::Item(Item::FunctionCall(
                                responses::FunctionCall {
                                    id: None,
                                    status: None,
                                    call_id: call.id.clone(),
                                    name: call.name().to_owned(),
                                    arguments: call.arguments().to_owned(),
                                },
                            )));
                        }
                    }
                }
                Message::Tool(tool) => input.push(InputItem::Item(Item::FunctionCallOutput {
                    call_id: tool.tool_call_id.clone(),
                    output: tool.content.clone(),
                })),
            }
        }
        input
    }

    pub fn payload(
        &self,
        mut input: Vec<InputItem>,
        stream: bool,
        with_tools: bool,
    ) -> responses::Request<'_> {
        self.scrub(&mut input);
        let tools = (with_tools && !self.tools.is_empty()).then_some(self.tools.as_slice());
        responses::Request {
            model: &self.model,
            input,
            stream,
            store: false,
            include: ["reasoning.encrypted_content"],
            reasoning: responses::ReasoningSettings {
                effort: self.reasoning_effort,
                summary: (stream && self.reasoning_effort != "none").then_some("auto"),
            },
            provider: self.providers().filter(|p| !p.order.is_empty()),
            service_tier: self.service_tier,
            cache_control: self
                .model
                .starts_with("anthropic/")
                .then_some(responses::CacheControl::Ephemeral),
            tools,
            tool_choice: tools.map(|_| {
                if stream {
                    responses::ToolChoice::Auto
                } else {
                    responses::ToolChoice::None
                }
            }),
            max_output_tokens: None,
        }
    }

    pub fn assistant_message(&self, items: Vec<Item>) -> anyhow::Result<AssistantMessage> {
        let mut ids = BTreeSet::new();
        let mut calls = Vec::new();
        for item in &items {
            let Item::FunctionCall(call) = item else {
                continue;
            };
            let id = call.call_id.as_str();
            anyhow::ensure!(!id.is_empty(), "missing function call ID");
            anyhow::ensure!(!call.name.is_empty(), "missing function name");
            anyhow::ensure!(ids.insert(id), "duplicate function call ID {id}");
            anyhow::ensure!(
                call.status.is_none_or(|status| status == Status::Completed),
                "unfinished function call {id}"
            );
            calls.push(ToolCall {
                id: id.into(),
                function: ToolCallFunction {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                },
            });
        }
        let mut message = AssistantMessage::new(responses::output_text(&items, true), calls);
        message.output = Some(ResponseOutput {
            model: self.model.clone(),
            provider: self.providers.clone(),
            items,
        });
        Ok(message)
    }

    pub fn request(
        &self,
        client: &reqwest::blocking::Client,
        url: &str,
    ) -> reqwest::blocking::RequestBuilder {
        let request = client.post(url);
        if self.providers.is_none()
            && let Some(id) = &self.session.opencode_session
        {
            request.header("X-Opencode-Session", id)
        } else {
            request
        }
    }

    pub fn save_session(&self) -> anyhow::Result<()> {
        let path = &self.session_path;
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(file.as_file_mut(), &self.session)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }

    pub fn resume(&mut self, id: Option<&str>) -> anyhow::Result<()> {
        let path = resolve_session_path(&self.session_dir, id)?;
        let bytes = fs::read(&path)?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        let session = if value.is_array() {
            Session {
                version: SESSION_VERSION,
                messages: serde_json::from_value(value)?,
                compactions: vec![],
                omitted: vec![],
                opencode_session: None,
                steer_protect_from: None,
                codemode_store: CodeModeStore::new(),
            }
        } else {
            serde_json::from_value(value)?
        };
        session.validate()?;
        self.session = session;
        self.session_path = path;
        Ok(())
    }

    pub fn start_new_session(&mut self, system: &str) {
        self.session = Session::new_system(system);
        self.session_path = new_session_path(&self.session_dir);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    version: u32,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compactions: Vec<Compaction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<(usize, usize)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_protect_from: Option<usize>,
    #[serde(default, skip_serializing_if = "CodeModeStore::is_empty")]
    pub codemode_store: CodeModeStore,
}

impl Session {
    pub fn can_trim_tail(&self, start: usize) -> bool {
        self.omitted.last().is_none_or(|&(_, end)| end <= start)
            && self
                .compactions
                .last()
                .is_none_or(|compaction| compaction.first_kept_message_index <= start)
    }

    pub fn trim_tail(&mut self, start: usize) {
        for compaction in &mut self.compactions {
            compaction.message_count_at_compaction =
                compaction.message_count_at_compaction.min(start);
        }
        if self.steer_protect_from.is_some_and(|from| from > start) {
            self.steer_protect_from = None;
        }
    }

    pub fn new_system(system: &str) -> Self {
        Self {
            version: SESSION_VERSION,
            messages: vec![Message::System(SimpleMessage::new(system))],
            compactions: vec![],
            steer_protect_from: None,
            omitted: vec![],
            opencode_session: None,
            codemode_store: CodeModeStore::new(),
        }
    }

    pub fn first_kept(&self) -> usize {
        self.compactions
            .last()
            .map_or(1, |compaction| compaction.first_kept_message_index)
    }

    pub fn is_omitted(&self, index: usize) -> bool {
        self.omitted
            .iter()
            .any(|&(start, end)| index >= start && index < end)
    }

    pub fn active_messages(&self) -> Vec<Message> {
        let Some(system) = self.messages.first() else {
            return vec![];
        };
        let mut messages = vec![system.clone()];
        let first_kept = self.first_kept();
        if let Some(compaction) = self.compactions.last() {
            let summary = format!(
                "This is a summary of the earlier conversation. Use it as context; the messages \
                 that follow continue the conversation.\n\n<context_summary>\n{}\n</context_summary>",
                compaction.summary
            );
            messages.push(Message::User(SimpleMessage::new(&summary)));
        }
        for (index, message) in self.messages.iter().enumerate().skip(first_kept) {
            if self.is_omitted(index) {
                continue;
            }
            messages.push(message.clone());
        }
        messages
    }

    pub fn estimate_active_tokens(&self) -> u64 {
        self.active_messages()
            .iter()
            .map(Message::estimate_tokens)
            .sum()
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.version == SESSION_VERSION,
            "unsupported session version {}; supported version is {SESSION_VERSION}",
            self.version
        );
        anyhow::ensure!(!self.messages.is_empty(), "session has no messages");
        anyhow::ensure!(
            matches!(self.messages[0], Message::System(_)),
            "session must start with a system message"
        );

        let mut previous_boundary = 0;
        let mut previous_extent = 0;
        for compaction in &self.compactions {
            anyhow::ensure!(
                !compaction.summary.trim().is_empty(),
                "compaction has an empty summary"
            );
            anyhow::ensure!(
                compaction.first_kept_message_index > 0
                    && compaction.first_kept_message_index <= self.messages.len(),
                "compaction boundary {} is outside the session transcript ({} messages)",
                compaction.first_kept_message_index,
                self.messages.len()
            );
            anyhow::ensure!(
                compaction.message_count_at_compaction <= self.messages.len(),
                "compaction transcript extent {} exceeds the saved transcript ({} messages)",
                compaction.message_count_at_compaction,
                self.messages.len()
            );
            anyhow::ensure!(
                compaction.first_kept_message_index <= compaction.message_count_at_compaction,
                "compaction boundary exceeds its recorded transcript extent"
            );
            anyhow::ensure!(
                compaction.first_kept_message_index > previous_boundary
                    && compaction.message_count_at_compaction >= previous_extent,
                "compaction boundaries and transcript extents must advance chronologically"
            );
            previous_boundary = compaction.first_kept_message_index;
            previous_extent = compaction.message_count_at_compaction;
        }

        for &(start, end) in &self.omitted {
            anyhow::ensure!(
                start < end && end <= self.messages.len(),
                "invalid omitted message range {start}..{end}"
            );
        }

        for boundary in std::iter::once(1).chain(
            self.compactions
                .iter()
                .map(|compaction| compaction.first_kept_message_index),
        ) {
            let mut pending = BTreeSet::new();
            for (index, message) in self.messages.iter().enumerate().skip(boundary) {
                if self.is_omitted(index) {
                    continue;
                }
                if let Message::Tool(tool) = message {
                    anyhow::ensure!(
                        pending.remove(tool.tool_call_id.as_str()),
                        "orphaned or duplicate tool result at message {index}"
                    );
                    continue;
                }
                anyhow::ensure!(
                    pending.is_empty(),
                    "missing tool results before message {index}"
                );
                if let Message::Assistant(assistant) = message {
                    for call in assistant.tool_calls() {
                        anyhow::ensure!(
                            pending.insert(call.id()),
                            "duplicate tool call ID at message {index}"
                        );
                    }
                }
            }
            anyhow::ensure!(pending.is_empty(), "session ends with missing tool results");
        }

        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Compaction {
    pub summary: String,
    pub first_kept_message_index: usize,
    pub message_count_at_compaction: usize,
    pub tokens_before: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<responses::Usage>,
    #[serde(default)]
    pub read_files: BTreeSet<String>,
    #[serde(default)]
    pub modified_files: BTreeSet<String>,
    pub timestamp: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System(SimpleMessage),
    User(SimpleMessage),
    Assistant(AssistantMessage),
    Tool(Tool),
}

impl Message {
    pub fn estimate_tokens(&self) -> u64 {
        const OVERHEAD: u64 = 4;
        match self {
            Self::System(message) | Self::User(message) => {
                OVERHEAD
                    + compaction::estimate_text_tokens(&message.content)
                    + 1024 * message.images.len() as u64
            }
            Self::Assistant(message) => {
                let mut tokens = OVERHEAD;
                if let Some(content) = &message.content {
                    tokens += compaction::estimate_text_tokens(content);
                }
                if let Some(output) = &message.output {
                    tokens += output
                        .items
                        .iter()
                        .filter_map(|item| match item {
                            Item::Reasoning { content, .. } => content.as_ref(),
                            _ => None,
                        })
                        .flatten()
                        .map(|part| match part {
                            responses::ReasoningPart::ReasoningText { text }
                            | responses::ReasoningPart::SummaryText { text } => {
                                compaction::estimate_text_tokens(text)
                            }
                        })
                        .sum::<u64>();
                }
                for call in &message.tool_calls {
                    tokens += 8
                        + compaction::estimate_text_tokens(&call.function.name)
                        + compaction::estimate_text_tokens(&call.function.arguments);
                }
                tokens
            }
            Self::Tool(tool) => {
                OVERHEAD
                    + 8
                    + match &tool.content {
                        responses::FunctionOutput::Text(text) => {
                            compaction::estimate_text_tokens(text)
                        }
                        responses::FunctionOutput::Parts(parts) => parts
                            .iter()
                            .map(|part| match part {
                                responses::FunctionOutputPart::InputText { text } => {
                                    compaction::estimate_text_tokens(text)
                                }
                                responses::FunctionOutputPart::InputImage { .. } => 1024,
                            })
                            .sum(),
                    }
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimpleMessage {
    content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
}

impl SimpleMessage {
    pub fn new(content: &str) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
        }
    }

    pub fn content(&self) -> &str {
        &self.content
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AssistantMessage {
    content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<ResponseOutput>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResponseOutput {
    model: String,
    provider: Option<ProviderPreferences>,
    items: Vec<Item>,
}

impl AssistantMessage {
    pub fn new(content: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            content,
            tool_calls,
            output: None,
        }
    }

    pub fn content(&self) -> Option<&str> {
        self.content.as_deref()
    }

    pub fn tool_calls(&self) -> &[ToolCall] {
        &self.tool_calls
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    id: String,
    function: ToolCallFunction,
}

impl ToolCall {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn name(&self) -> &str {
        &self.function.name
    }

    pub fn arguments(&self) -> &str {
        &self.function.arguments
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCallFunction {
    name: String,
    arguments: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tool {
    tool_call_id: String,
    content: responses::FunctionOutput,
}

impl Tool {
    pub fn new(tool_call_id: String, content: responses::FunctionOutput) -> Self {
        Self {
            tool_call_id,
            content,
        }
    }

    pub fn content(&self) -> &str {
        self.content.display_text()
    }
}
