use std::{
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use clap::{Parser, ValueEnum};
use crossterm::{ExecutableCommand, event::DisableBracketedPaste, terminal::disable_raw_mode};

mod chat;
mod cmd;
mod compact;
mod compaction;
mod copy;
mod credits;
mod event;
mod fs;
mod fs_watcher;
mod image;
mod jev;
mod log;
mod mcp;
mod model;
mod printer;
mod prompt;
mod responses;
mod skill;
mod tool;
mod tui;
mod xdg;

use crate::{
    cmd::{Cli, OpenCodeReasoning, OpenRouterModel, OpenRouterReasoning},
    compact::{CompactionOutcome, auto_compact, compact, is_interrupted, report_compaction},
    event::{HandleEventsAction, handle_events},
    fs_watcher::FsWatcher,
    mcp::{echo_server::echo_mcp_server, http_server::mcp_http_server, sync::SyncMcpClient},
    model::{DeepSeekModelInfo, LlamaProps, OpenCodeModelInfo, get_model_info},
    printer::Cursor,
    prompt::{STEER_CLOSE, STEER_OPEN, SYSTEM_PROMPT_WEB_TOOLS, build_system_prompt},
    responses::{Event, FunctionOutput, ItemKind, Response, Status},
    skill::{apply_skill, parse_skills},
    tool::{CodeMode, make_tools},
    tui::{
        CMD_COMPACT, CMD_FS_CHANGES_FULL, CMD_FS_CHANGES_SHORT, CMD_MODEL, CMD_MODEL_ALIAS,
        CMD_NEW, CMD_REASONING, CMD_REASONING_ALIAS, CMD_SHOW_REASONING, CMD_SHOW_REASONING_ALIAS,
        CMD_SHOW_TOOL_OUTPUT, CMD_SHOW_TOOL_OUTPUT_ALIAS, CMD_UNMERGE_TOOLS,
        CMD_UNMERGE_TOOLS_ALIAS, QueuedPrompt, Tui, TuiKey, format_elapsed, format_tps,
    },
    xdg::{CompactionConfig, parse_config},
};

struct ChatOptions {
    model: Option<&'static str>,
    opencode: bool,
    resume: Option<String>,
    session_dir: PathBuf,
    disable_default_system_prompt: bool,
    ignore_root_agents_md: bool,
    oneshot: Option<String>,
    show_reasoning: bool,
    show_tool_output: bool,
    unmerge_tools: bool,
    models_url: Option<String>,
    search_base_url: Option<String>,
    image_tool: bool,
    media_marker: Option<String>,
}

fn compact_instructions(prompt: &str) -> Option<&str> {
    let prompt = prompt.trim();
    if prompt == CMD_COMPACT {
        return Some("");
    }
    prompt
        .strip_prefix(CMD_COMPACT)
        .and_then(|rest| rest.strip_prefix(' '))
}

fn update_status(
    tui: &mut Tui,
    cursor: &Cursor,
    session: &mut credits::Session,
    chat: &chat::Chat,
    tool_tokens: u64,
    model_modalities: Option<&str>,
) {
    session.collect_summary_usage();
    session.active_context_tokens =
        session.estimate_context(chat.session.estimate_active_tokens() + tool_tokens);
    tui.status = format!(
        "{} | {} ({}){}{}",
        cursor.to_string(session).trim_end_matches("\n> "),
        chat.model(),
        chat.reasoning(),
        chat.providers()
            .and_then(|providers| providers.order.first())
            .map_or_else(String::new, |provider| format!(" [{provider}]")),
        model_modalities.map_or_else(String::new, |modalities| format!(" ({modalities})")),
    );
    if let Some(service_tier) = chat.service_tier() {
        tui.status
            .push_str(&format!(" | SERVICE TIER: {service_tier}"));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_chat(
    model: OpenRouterModel,
    reasoning_effort: &'static str,
    mut max_context: Option<u64>,
    mut output_limit: Option<u64>,
    compaction_config: Option<CompactionConfig>,
    credits_gateway: Option<&str>,
    responses_url: &str,
    system_prompt_presets: &[String],
    opts: ChatOptions,
) -> anyhow::Result<()> {
    let (resume, disable_default_system_prompt, ignore_root_agents_md, oneshot, session_dir) = (
        opts.resume,
        opts.disable_default_system_prompt,
        opts.ignore_root_agents_md,
        opts.oneshot,
        opts.session_dir,
    );
    let oneshot = if let Some(mut prompt) = oneshot {
        if !std::io::stdin().is_terminal() {
            let mut stdin = String::new();
            std::io::stdin().read_to_string(&mut stdin)?;
            let stdin = stdin.trim_end();

            if !stdin.is_empty() {
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(stdin);
            }
        }

        Some(prompt)
    } else {
        None
    };

    let mut show_reasoning = opts.show_reasoning;
    let mut show_tool_output = opts.show_tool_output;

    let mut session = if let Some(credits_gateway) = credits_gateway {
        match credits::get_credits(credits_gateway) {
            Ok(credits) => credits::Session::from(&credits),
            Err(_) => credits::Session::default(),
        }
    } else {
        credits::Session::default()
    };

    let mut settings = compaction::Settings::resolve(
        compaction_config.as_ref(),
        opts.model.unwrap_or(model.model()),
    )?;
    let mut cursor = Cursor::new(max_context);

    let skills = parse_skills()?;
    let (mut system_prompt, skills_tokens) = build_system_prompt(
        system_prompt_presets,
        disable_default_system_prompt,
        ignore_root_agents_md,
        &skills,
    )?;

    let client = reqwest::blocking::ClientBuilder::default()
        .timeout(Duration::from_secs(600))
        .build()?;

    let mut tool_registry = make_tools![
        tool::BashTool::new(300, 300),
        tool::Read,
        tool::Tail,
        tool::WriteTool,
        tool::EditTool
    ];
    if opts.image_tool {
        tool_registry.push(Box::new(tool::ReadImage));
    }
    if let Some(base_url) = opts.search_base_url {
        tool_registry.push(Box::new(tool::SearchTool {
            base_url: base_url.clone(),
            client: client.clone(),
        }));
        tool_registry.push(Box::new(tool::FetchTool {
            base_url,
            client: client.clone(),
        }));
        system_prompt.push_str("\n\n");
        system_prompt.push_str(SYSTEM_PROMPT_WEB_TOOLS);
    }
    let codemode = Arc::new(CodeMode {
        tools: tool_registry.map.clone(),
    });
    tool_registry.defs.push(codemode.json());
    let tool_tokens = compaction::estimate_tools_tokens(&tool_registry.defs);

    let mut tui = Tui::new(
        cursor
            .to_string(&session)
            .trim_end_matches("\n> ")
            .to_owned(),
        oneshot.is_none(),
    )?;

    tui.model_switching = opts.model.is_none();
    tui.opencode = opts.opencode;
    tui.unmerge_tools = opts.unmerge_tools;
    tui.commands.extend(skills.iter().map(|skill| {
        let mut description = skill
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if let Some((end, _)) = description.char_indices().nth(100) {
            description.truncate(end);
            description.push_str("...");
        }
        (format!("/skill:{}", skill.name), description)
    }));

    let system_prompt_tokens = compaction::estimate_text_tokens(&system_prompt) - skills_tokens;
    let mut rows = vec![
        (2, "system prompt".to_owned(), system_prompt_tokens),
        (2, "skills".to_owned(), skills_tokens),
    ];
    rows.extend(
        skills
            .iter()
            .filter(|skill| !skill.disable_model_invocation)
            .map(|skill| {
                (
                    4,
                    skill.name.clone(),
                    compaction::estimate_text_tokens(&skill.format()),
                )
            }),
    );
    rows.push((2, "tools".to_owned(), tool_tokens));
    rows.extend(tool_registry.defs.iter().map(|def| {
        (
            4,
            def["name"].as_str().unwrap_or_default().to_owned(),
            compaction::estimate_tools_tokens(std::slice::from_ref(def)),
        )
    }));
    rows.push((
        2,
        "total".to_owned(),
        system_prompt_tokens + skills_tokens + tool_tokens,
    ));
    let label_width = rows
        .iter()
        .map(|(_, label, _)| label.len())
        .max()
        .unwrap_or(0);
    let mut context_report = String::from("Context tokens:\n");
    for (indent, label, tokens) in &rows {
        context_report.push_str(&format!(
            "{}{label:<label_width$}{tokens:>6}\n",
            " ".repeat(*indent)
        ));
    }
    tui.write(&context_report)?;
    let mut providers = (!opts.opencode).then(|| model.provider());
    let mut model_modalities = None;
    if let Some(url) = &opts.models_url {
        if let Some(model_id) = opts.model {
            let client = client.clone();
            let url = url.clone();
            let model_data = tui.run(move |_| -> anyhow::Result<serde_json::Value> {
                let response = client.get(&url).send()?;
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
                let value = models
                    .iter()
                    .find(|value| value["id"] == model_id)
                    .ok_or_else(|| anyhow::anyhow!("model '{model_id}' not found"))?;
                Ok(value.clone())
            })??;
            if opts.opencode {
                let info: OpenCodeModelInfo = serde_json::from_value(model_data)?;
                max_context = info.limit.context.filter(|&tokens| tokens > 0);
                output_limit = info.limit.output.filter(|&tokens| tokens > 0);
                if let Some(modalities) = info.modalities {
                    model_modalities = Some(modalities.to_status());
                }
            } else {
                let info: DeepSeekModelInfo = serde_json::from_value(model_data)?;
                max_context = info.context_window.filter(|&tokens| tokens > 0);
                output_limit = info.max_output_tokens.filter(|&tokens| tokens > 0);
                if !info.architecture.input_modalities.is_empty()
                    && !info.architecture.output_modalities.is_empty()
                {
                    model_modalities = Some(info.architecture.to_status());
                }
            }
        } else {
            let (info, selected_providers) = get_model_info(&client, url, &model, &mut tui)?;
            providers = Some(selected_providers);
            max_context = Some(info.limits.context_length);
            output_limit = info.limits.output.max_completion_tokens;
            model_modalities = Some(info.architecture.to_status());
        }
        cursor = Cursor::new(max_context);
    }
    if max_context.is_none() && settings.enabled {
        tui.write("Context capacity is unknown; automatic threshold compaction is disabled.\n")?;
    }

    let mut prompt_history = Vec::new();
    let mut fs_watcher = FsWatcher::new(std::env::current_dir()?);

    let mut chat = chat::Chat::new(
        opts.model.unwrap_or(model.model()),
        providers,
        model.service_tier(),
        reasoning_effort,
        tool_registry.defs.clone(),
        &system_prompt,
        session_dir,
    );
    chat.set_media_marker(opts.media_marker);
    let resumed = resume.is_some();
    if let Some(id) = resume {
        chat.resume((!id.is_empty()).then_some(id.as_str()))?;
    }
    tui.write(&format!(
        "\n{} session: {}\n\n",
        if resumed { "resumed" } else { "new" },
        chat.session_id().unwrap_or_default()
    ))?;
    if resumed {
        let last_user = chat
            .session
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                chat::Message::User(message) => Some(message.content()),
                _ => None,
            });
        let last_assistant = chat
            .session
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                chat::Message::Assistant(message) => message.content(),
                _ => None,
            });
        if let Some(user) = last_user {
            tui.write(&format!("> {user}\n"))?;
        }
        if let Some(assistant) = last_assistant {
            if last_user.is_some() {
                tui.write("...\n")?;
            }
            let text = format!("{assistant}\n\n");
            tui.print(printer::Mode::Content, &text)?;
            tui.finish()?;
        }
    }
    if opts.opencode {
        chat.session
            .opencode_session
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
    }
    macro_rules! status {
        () => {
            update_status(
                &mut tui,
                &cursor,
                &mut session,
                &chat,
                tool_tokens,
                model_modalities.as_deref(),
            )
        };
    }

    status!();

    loop {
        if let TuiKey::Interrupt = tui.poll()? {
            tui.queue_paused = true;
        }
        let mut literal = false;
        let mut queued_images = None;
        let queued = if tui.queue_open || tui.queue_paused {
            None
        } else {
            tui.queued.pop_front()
        };
        let mut user_prompt = if let Some(queued) = queued {
            tui.write(&format!("> {}\n", queued.text))?;
            prompt_history.push(queued.text.clone());
            queued_images = Some(queued.images);
            literal = queued.literal;
            queued.text
        } else if let Some(ref prompt) = oneshot {
            tui.write(&format!("> {prompt}\n"))?;
            prompt.to_owned()
        } else {
            let mut prompt = std::mem::take(&mut tui.prompt);
            match handle_events(&mut tui, &mut prompt, &mut prompt_history)? {
                HandleEventsAction::None => {}
                HandleEventsAction::Queued => continue,
                HandleEventsAction::Exit => break,
            }
            prompt
        };
        let has_images = queued_images
            .as_ref()
            .is_some_and(|images| !images.is_empty())
            || !tui.images.is_empty();

        status!();
        let prompt = user_prompt.trim();
        let (word, arg) = prompt
            .split_once(char::is_whitespace)
            .unwrap_or((prompt, ""));
        let arg = arg.trim();
        if !literal && matches!(word, CMD_MODEL | CMD_MODEL_ALIAS) {
            if let Some(model) = opts.model {
                tui.write(&format!("Model is fixed to {model}.\n"))?;
                if oneshot.is_some() {
                    break;
                }
                continue;
            }
            match arg.parse::<OpenRouterModel>() {
                Ok(new_model) => {
                    let result = (|| -> anyhow::Result<()> {
                        let new_settings = compaction::Settings::resolve(
                            compaction_config.as_ref(),
                            new_model.model(),
                        )?;
                        let providers = if let Some(url) = &opts.models_url {
                            let (info, providers) =
                                get_model_info(&client, url, &new_model, &mut tui)?;
                            max_context = Some(info.limits.context_length);
                            output_limit = info.limits.output.max_completion_tokens;
                            cursor = Cursor::new(max_context);
                            model_modalities = Some(info.architecture.to_status());
                            providers
                        } else {
                            new_model.provider()
                        };
                        chat.set_model(&new_model, Some(providers));
                        settings = new_settings;
                        Ok(())
                    })();
                    match result {
                        Ok(()) => {
                            status!();
                            tui.write(&format!(
                                "model: {} ({})\n",
                                new_model.as_str(),
                                new_model.model(),
                            ))?;
                        }
                        Err(error) => {
                            if is_interrupted(&error) {
                                tui.queue_paused = true;
                            }
                            tui.write(&format!("failed to change model: {error}\n"))?
                        }
                    }
                }
                Err(_) => tui.write(&format!("unknown model: {arg}\n"))?,
            }
            if oneshot.is_some() {
                break;
            }
            continue;
        }
        if !literal && matches!(word, CMD_REASONING | CMD_REASONING_ALIAS) {
            let reasoning = if opts.opencode {
                OpenCodeReasoning::from_str(arg, true).map(|level| level.as_str())
            } else {
                arg.parse::<OpenRouterReasoning>()
                    .map(|level| level.as_str())
            };
            match reasoning {
                Ok(reasoning) => {
                    chat.set_reasoning(reasoning);
                    status!();
                    tui.write(&format!("reasoning: {}\n", chat.reasoning()))?;
                }
                Err(_) => tui.write(&format!("unknown reasoning level: {arg}\n"))?,
            }
            if oneshot.is_some() {
                break;
            }
            continue;
        }
        if !literal && matches!(word, CMD_SHOW_REASONING | CMD_SHOW_REASONING_ALIAS) {
            show_reasoning = !show_reasoning;
            tui.write(&format!("show-reasoning: {show_reasoning}\n"))?;
            if oneshot.is_some() {
                break;
            }
            continue;
        }
        if !literal && matches!(word, CMD_SHOW_TOOL_OUTPUT | CMD_SHOW_TOOL_OUTPUT_ALIAS) {
            show_tool_output = !show_tool_output;
            tui.write(&format!("show-tool-output: {show_tool_output}\n"))?;
            if oneshot.is_some() {
                break;
            }
            continue;
        }
        if !literal && matches!(word, CMD_UNMERGE_TOOLS | CMD_UNMERGE_TOOLS_ALIAS) {
            tui.unmerge_tools = !tui.unmerge_tools;
            tui.write(&format!("unmerge-tools: {}\n", tui.unmerge_tools))?;
            if oneshot.is_some() {
                break;
            }
            continue;
        }
        if !literal {
            let report = match word {
                CMD_FS_CHANGES_SHORT => Some(fs_watcher.handle_short()),
                CMD_FS_CHANGES_FULL => Some(fs_watcher.handle_full()),
                _ => None,
            };
            if let Some(report) = report {
                tui.write_lines(report)?;
                if oneshot.is_some() {
                    break;
                }
                continue;
            }
        }
        if !literal && user_prompt.trim() == CMD_NEW {
            chat.start_new_session(&system_prompt);
            fs_watcher.reset();
            if opts.opencode {
                chat.session.opencode_session = Some(uuid::Uuid::new_v4().to_string());
            }
            chat.save_session()?;
            session = credits::Session {
                currency: session.currency,
                start_balance: session.curr_balance,
                curr_balance: session.curr_balance,
                context_ratio: session.context_ratio,
                pending_summaries: std::mem::take(&mut session.pending_summaries),
                ..Default::default()
            };
            status!();
            tui.write(&format!(
                "\nnew session: {}\n\n",
                chat.session_id().unwrap_or_default()
            ))?;
            if oneshot.is_some() {
                break;
            }
            continue;
        }
        if user_prompt.is_empty() && !has_images {
            if tui.queued.is_empty() {
                break;
            }
            continue;
        }
        if !literal && let Some(instructions) = compact_instructions(&user_prompt) {
            tui.accepting_input = false;
            let outcome = compact(
                &mut chat,
                &client,
                responses_url,
                &mut tui,
                &settings,
                max_context,
                output_limit,
                instructions,
                tool_tokens,
                &mut session,
                compaction::Mode::Normal,
                credits_gateway,
            )?;
            report_compaction(&mut tui, &outcome)?;
            if matches!(
                outcome,
                CompactionOutcome::Cancelled | CompactionOutcome::Failed(_)
            ) {
                tui.queue_paused = true;
            }
            status!();
            if oneshot.is_some() {
                break;
            }
            continue;
        }
        let original_prompt = user_prompt.clone();
        if !literal && let Some(name) = apply_skill(&skills, &mut user_prompt) {
            tui.tool("skill", &name)?;
        }
        let mut message = chat::SimpleMessage::new(&user_prompt);
        message.images = match queued_images {
            Some(images) => images,
            None => std::mem::take(&mut tui.images),
        };
        if !message.images.is_empty() {
            tui.write(&format!("[{} image(s) attached]\n", message.images.len()))?;
        }
        chat.session.messages.push(chat::Message::User(message));
        let prompt_index = chat.session.messages.len() - 1;

        let mut request_sent = false;
        let mut injected_steers = 0usize;
        let query_started = Instant::now();
        tui.query_started = Some(query_started);
        tui.query_tokens = 0;
        tui.query_chars = 0;
        tui.generation_time = Duration::ZERO;
        tui.tool_time = Duration::ZERO;
        tui.wait_time = Duration::ZERO;
        tui.generation_started = None;
        let generation = (|| -> anyhow::Result<()> {
            let mut recovery_used = false;
            let mut responded = false;
            loop {
                if let TuiKey::Interrupt = tui.poll()? {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                if !auto_compact(
                    &mut chat,
                    &client,
                    responses_url,
                    &mut tui,
                    &settings,
                    max_context,
                    output_limit,
                    tool_tokens,
                    &mut session,
                    credits_gateway,
                    responded,
                )? {
                    break;
                }
                if let TuiKey::Interrupt = tui.poll()? {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                if responded && !tui.steer.is_empty() {
                    let steers = std::mem::take(&mut tui.steer);
                    injected_steers = steers.len();
                    chat.session.steer_protect_from = Some(chat.session.messages.len());
                    for steer in steers {
                        tui.write(&format!("> {steer}\n"))?;
                        prompt_history.push(steer.clone());
                        chat.session
                            .messages
                            .push(chat::Message::User(chat::SimpleMessage::new(&format!(
                                "{STEER_OPEN}{steer}{STEER_CLOSE}"
                            ))));
                    }
                    responded = false;
                    status!();
                    chat.save_session()?;
                    continue;
                }
                status!();
                tui.accepting_input = false;
                tui.activity = Some("Thinking");
                tui.draw()?;
                let mut raw_log_writer = log::create_sse_log()?;

                let input = chat.input(&chat.session.active_messages());
                let payload = chat.payload(input, true, true);
                let request = chat
                    .request(&client, responses_url)
                    .json(&payload)
                    .build()?;
                request_sent = true;
                let request_started = Instant::now();
                let thread_client = client.clone();
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let _ = tx.send(thread_client.execute(request));
                });
                let res = tui
                    .recv(&rx)?
                    .ok_or_else(|| anyhow::anyhow!("worker disconnected"))??;

                if res.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    if let Some(retry_after) = res.headers().get(reqwest::header::RETRY_AFTER) {
                        tui.write(&format!("Retry-After: {retry_after:?}\n"))?;
                    } else {
                        tui.write("no header\n")?;
                    }
                }
                if !res.status().is_success() {
                    let status = res.status();
                    let body = res.text().unwrap_or_default();
                    if let Ok(response) = serde_json::from_str::<Response>(&body)
                        && let Some(usage) = response.usage
                    {
                        session.save_usage(&usage);
                    }
                    if !recovery_used && compaction::is_context_overflow(status, &body) {
                        let outcome = compact(
                            &mut chat,
                            &client,
                            responses_url,
                            &mut tui,
                            &settings,
                            max_context,
                            output_limit,
                            "",
                            tool_tokens,
                            &mut session,
                            compaction::Mode::Recovery,
                            credits_gateway,
                        )?;
                        report_compaction(&mut tui, &outcome)?;
                        if matches!(outcome, CompactionOutcome::Compacted { .. }) {
                            recovery_used = true;
                            status!();
                            continue;
                        }
                        tui.queue_paused = true;
                        return Ok(());
                    }
                    anyhow::bail!("API {status} error: {body}");
                }

                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    for line in BufReader::new(res).lines() {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                });

                let mut terminal = None;
                let mut reported_usage = None;
                let mut stream_error = None;
                let mut streamed_text = String::new();
                let mut data = String::new();
                while let Some(line) = tui.recv(&rx)? {
                    let line = match line {
                        Ok(line) => line,
                        Err(error) => {
                            stream_error = Some(error.to_string());
                            break;
                        }
                    };
                    writeln!(raw_log_writer, "{line}")?;
                    raw_log_writer.flush()?;

                    if let Some(part) = line.strip_prefix("data:") {
                        data.push_str(part.strip_prefix(' ').unwrap_or(part));
                        data.push('\n');
                    }
                    if !line.is_empty() || data.is_empty() {
                        continue;
                    }
                    if data.trim() == "[DONE]" {
                        break;
                    }
                    let event: Event = match serde_json::from_str(&data) {
                        Ok(event) => event,
                        Err(error) => {
                            stream_error = Some(format!("invalid stream JSON: {error}"));
                            break;
                        }
                    };
                    data.clear();

                    match event {
                        Event::TextDelta { delta } => {
                            tui.activity = Some("Generating");
                            tui.generation_started.get_or_insert_with(Instant::now);
                            tui.query_chars += delta.len() as u64;
                            tui.print(printer::Mode::Content, &delta)?;
                            streamed_text.push_str(&delta);
                        }
                        Event::ReasoningDelta { delta } => {
                            tui.generation_started.get_or_insert_with(Instant::now);
                            tui.query_chars += delta.len() as u64;
                            if show_reasoning {
                                tui.activity = Some("Thinking");
                                tui.print(printer::Mode::Reasoning, &delta)?;
                            }
                        }
                        Event::FunctionCallArgumentsDelta { delta } => {
                            tui.generation_started.get_or_insert_with(Instant::now);
                            tui.query_chars += delta.len() as u64;
                        }
                        Event::ItemAdded { item }
                            if matches!(item.kind, ItemKind::FunctionCall) =>
                        {
                            tui.activity = Some("Tool-preparing");
                            tui.draw()?;
                        }
                        Event::Finished { mut response } => {
                            reported_usage = response.usage.take();
                            terminal = Some(response);
                            break;
                        }
                        Event::Error {
                            error,
                            details,
                            usage,
                        } => {
                            stream_error = Some(match error {
                                Some(error) => error.to_string(),
                                None => details.to_string(),
                            });
                            reported_usage = usage;
                            break;
                        }
                        _ => {}
                    }
                }
                if let Some(started) = tui.generation_started.take() {
                    tui.wait_time += started.duration_since(request_started);
                    tui.generation_time += started.elapsed();
                } else {
                    tui.wait_time += request_started.elapsed();
                }

                if let Some(usage) = reported_usage {
                    tui.query_tokens += usage.output_tokens;
                    tui.query_chars = 0;
                    session.save_usage(&usage);
                    let estimated = chat.session.estimate_active_tokens() + tool_tokens;
                    if estimated > 0 && usage.input_tokens > 0 {
                        session.context_ratio =
                            (usage.input_tokens as f64 / estimated as f64).max(1.0);
                    }
                }
                let mut truncated = false;
                let items = if let Some(response) = terminal {
                    let reason = response
                        .incomplete_details
                        .as_ref()
                        .map(|details| details.reason.as_str());
                    truncated = response.status == Some(Status::Incomplete)
                        && reason == Some("max_output_tokens");
                    stream_error = if let Some(error) = response.error {
                        Some(error.to_string())
                    } else if response.status == Some(Status::Completed)
                        && response.output.is_none()
                    {
                        Some("completed response did not contain output items".into())
                    } else if response.status != Some(Status::Completed) && !truncated {
                        Some(format!(
                            "response ended with status {:?}: {}",
                            response.status,
                            reason.unwrap_or("no details")
                        ))
                    } else {
                        None
                    };
                    response.output.unwrap_or_default()
                } else {
                    stream_error
                        .get_or_insert_with(|| "stream ended without a terminal response".into());
                    Vec::new()
                };
                if let Some(text) = responses::output_text(&items, true)
                    && let Some(rest) = text.strip_prefix(&streamed_text)
                    && !rest.is_empty()
                {
                    tui.print(printer::Mode::Content, rest)?;
                    streamed_text = text;
                }
                if let Some(credits_gateway) = credits_gateway {
                    session.fetch_credits(credits_gateway);
                }

                status!();

                if let Some(message) = stream_error {
                    tui.finish()?;
                    if !streamed_text.is_empty() {
                        let start = chat.session.messages.len();
                        chat.session.messages.push(chat::Message::Assistant(
                            chat::AssistantMessage::new(Some(streamed_text), vec![]),
                        ));
                        chat.session.omitted.push((start, start + 1));
                        chat.save_session()?;
                    }
                    status!();
                    let overflow = compaction::is_overflow_message(&message);
                    if overflow && !recovery_used {
                        let outcome = compact(
                            &mut chat,
                            &client,
                            responses_url,
                            &mut tui,
                            &settings,
                            max_context,
                            output_limit,
                            "",
                            tool_tokens,
                            &mut session,
                            compaction::Mode::Recovery,
                            credits_gateway,
                        )?;
                        report_compaction(&mut tui, &outcome)?;
                        if matches!(outcome, CompactionOutcome::Compacted { .. }) {
                            recovery_used = true;
                            status!();
                            continue;
                        }
                        tui.queue_paused = true;
                        return Ok(());
                    }
                    anyhow::bail!("API error: {message}");
                }

                let assistant_message = if truncated {
                    let content = (!streamed_text.is_empty()).then_some(streamed_text);
                    chat::AssistantMessage::new(content, vec![])
                } else {
                    chat.assistant_message(items)?
                };
                if !truncated {
                    injected_steers = 0;
                    chat.session.steer_protect_from = None;
                }
                if assistant_message.tool_calls().is_empty() {
                    tui.finish()?;
                }
                let mut tools = Vec::with_capacity(assistant_message.tool_calls().len());
                for tool_call in assistant_message.tool_calls() {
                    tui.activity = Some("Tool-calling");
                    tui.tool_call(tool_call.name(), tool_call.arguments())?;
                    let tool_impl = tool_registry.get(tool_call.name());
                    let code_call = (tool_call.name() == CodeMode::NAME)
                        .then(|| (Arc::clone(&codemode), chat.session.codemode_store.clone()));
                    if code_call.is_some() || tool_impl.is_some() {
                        let arguments = tool_call.arguments().to_owned();
                        let tool_started = Instant::now();
                        let (result, store) = tui
                            .run(move |cancelled| {
                                if let Some((codemode, store)) = code_call {
                                    return codemode.run(&arguments, &cancelled, store);
                                }
                                let tool_impl = tool_impl.unwrap();
                                let mut tool_impl = tool_impl.try_lock().map_err(|_| {
                                    anyhow::anyhow!("tool is still busy from an interrupted call")
                                })?;
                                Ok((tool_impl.call_cancellable(&arguments, &cancelled)?, None))
                            })?
                            .unwrap_or_else(|e| {
                                (
                                    FunctionOutput::Text(format!("failed to call tool: {e}")),
                                    None,
                                )
                            });
                        tui.tool_time += tool_started.elapsed();
                        if let Some(store) = store {
                            chat.session.codemode_store = store;
                        }
                        if show_tool_output && !matches!(tool_call.name(), "search" | "fetch") {
                            let text = result.display_text();
                            if !text.is_empty() {
                                tui.print(printer::Mode::Content, text)?;
                                tui.finish()?;
                            }
                        }
                        tools.push(chat::Tool::new(tool_call.id().to_owned(), result));
                    } else {
                        tools.push(chat::Tool::new(
                            tool_call.id().to_owned(),
                            FunctionOutput::Text("Wrong tool name! Tool not found!".into()),
                        ));
                    }
                }

                let attempt_start = chat.session.messages.len();
                chat.session
                    .messages
                    .push(chat::Message::Assistant(assistant_message));

                let has_tools = !tools.is_empty();
                for tool in tools {
                    chat.session.messages.push(chat::Message::Tool(tool));
                }
                if truncated {
                    chat.session
                        .omitted
                        .push((attempt_start, chat.session.messages.len()));
                }
                chat.save_session()?;
                status!();

                if truncated {
                    if recovery_used {
                        tui.write(
                            "Response was truncated and compaction already made one attempt\n",
                        )?;
                        tui.queue_paused = true;
                        break;
                    }
                    let outcome = compact(
                        &mut chat,
                        &client,
                        responses_url,
                        &mut tui,
                        &settings,
                        max_context,
                        output_limit,
                        "",
                        tool_tokens,
                        &mut session,
                        compaction::Mode::Recovery,
                        credits_gateway,
                    )?;
                    report_compaction(&mut tui, &outcome)?;
                    if matches!(outcome, CompactionOutcome::Compacted { .. }) {
                        recovery_used = true;
                        status!();
                        continue;
                    }
                    tui.queue_paused = true;
                    chat.save_session()?;
                    break;
                }

                responded = true;

                if let TuiKey::Interrupt = tui.poll()? {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                if !has_tools && tui.steer.is_empty() {
                    break;
                }
            }

            Ok(())
        })();
        tui.query_started = None;
        let query_elapsed = query_started.elapsed();
        fs_watcher.save();

        let mut session_trimmed = false;
        let mut restored_prompt = false;
        if !request_sent && oneshot.is_none() {
            let removable = chat.session.messages.len() == prompt_index + 1
                && chat.session.can_trim_tail(prompt_index)
                && matches!(
                    chat.session.messages.get(prompt_index),
                    Some(chat::Message::User(_))
                );
            if removable && let Some(chat::Message::User(message)) = chat.session.messages.pop() {
                chat.session.trim_tail(prompt_index);
                tui.queued.push_front(QueuedPrompt {
                    text: original_prompt,
                    images: message.images,
                    literal,
                });
                tui.queue_paused = true;
                session_trimmed = true;
                restored_prompt = true;
            }
        }

        if injected_steers > 0 {
            let count = injected_steers.min(chat.session.messages.len());
            let start = chat.session.messages.len() - count;
            if count > 0
                && chat.session.can_trim_tail(start)
                && chat.session.messages[start..]
                    .iter()
                    .all(|message| matches!(message, chat::Message::User(_)))
            {
                let mut rolled_back = Vec::new();
                for message in chat.session.messages.split_off(start) {
                    if let chat::Message::User(user) = message {
                        let content = user.content();
                        rolled_back.push(
                            content
                                .strip_prefix(STEER_OPEN)
                                .and_then(|steer| steer.strip_suffix(STEER_CLOSE))
                                .unwrap_or(content)
                                .to_owned(),
                        );
                    }
                }
                chat.session.trim_tail(start);
                chat.session.steer_protect_from = None;
                for steer in rolled_back.into_iter().rev() {
                    tui.steer.push_front(steer);
                }
                session_trimmed = true;
            }
        }
        if session_trimmed && let Err(error) = chat.save_session() {
            let _ = tui.write(&format!("failed to save session: {error}\n"));
        }

        status!();
        if let Err(error) = generation {
            if is_interrupted(&error) {
                tui.activity = None;
                tui.finish()?;
                tui.write("Interrupted\n")?;
                tui.queue_paused = true;
                if let Err(error) = chat.save_session() {
                    let _ = tui.write(&format!("failed to save session: {error}\n"));
                }
            } else if oneshot.is_some() {
                return Err(error);
            } else {
                tui.activity = None;
                tui.finish()?;
                tui.write(&format!("Error: {error}\n"))?;
                tui.queue_paused = true;
            }
        }
        if !tui.steer.is_empty() {
            let index = if restored_prompt {
                1 + tui
                    .queued
                    .iter()
                    .skip(1)
                    .take_while(|queued| queued.literal)
                    .count()
            } else {
                tui.queued
                    .iter()
                    .take_while(|queued| queued.literal)
                    .count()
            };
            for steer in std::mem::take(&mut tui.steer).into_iter().rev() {
                tui.queued.insert(index, QueuedPrompt::literal(steer));
            }
        }
        tui.activity = None;
        if request_sent {
            let pct = |elapsed: Duration| {
                if query_elapsed.is_zero() {
                    0
                } else {
                    (elapsed.as_secs_f64() / query_elapsed.as_secs_f64() * 100.0).round() as u64
                }
            };
            tui.write_faint(&format!(
                "[QUERY] {} | {} | generating {} ({}%) | tools {} ({}%) | waiting {} ({}%)\n",
                format_elapsed(query_elapsed),
                format_tps(
                    tui.query_tokens.max(tui.query_chars / 3),
                    tui.generation_time
                ),
                format_elapsed(tui.generation_time),
                pct(tui.generation_time),
                format_elapsed(tui.tool_time),
                pct(tui.tool_time),
                format_elapsed(tui.wait_time),
                pct(tui.wait_time),
            ))?;
        }
        if oneshot.is_some() {
            break;
        }
    }

    fs_watcher.save();

    if oneshot.is_some() {
        if let Some(content) =
            chat.session
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    chat::Message::Assistant(assistant) => assistant.content(),
                    _ => None,
                })
        {
            println!("{content}");
        }
        return Ok(());
    }

    tui.write("Chat is over!\n")?;
    tui.write(&format!(
        "session: {}\n",
        chat.session_id().unwrap_or_default()
    ))?;
    Ok(())
}

// DeepSeek peak hours are 01:00-04:00 and 06:00-10:00 UTC, Monday through Friday; all other times are off-peak.
fn print_deepseek_peak_status() -> anyhow::Result<()> {
    let now = time::OffsetDateTime::now_utc();
    let offset = xdg::local_utc_offset()?;
    let is_peak = |time: time::OffsetDateTime| {
        matches!(
            time.weekday(),
            time::Weekday::Monday
                | time::Weekday::Tuesday
                | time::Weekday::Wednesday
                | time::Weekday::Thursday
                | time::Weekday::Friday
        ) && matches!(time.hour(), 1..=3 | 6..=9)
    };

    let peak = is_peak(now);
    let minutes_to_flip = (0..)
        .find(|&minutes| is_peak(now + time::Duration::minutes(minutes)) != peak)
        .unwrap();
    let next_flip = now + time::Duration::minutes(minutes_to_flip);

    let format_time = |time: time::OffsetDateTime| {
        let time = time.to_offset(offset);
        let minutes = offset.minutes_past_hour().abs();
        let zone = if minutes == 0 {
            format!("UTC{:+}", offset.whole_hours())
        } else {
            format!("UTC{}:{minutes:02}", offset.whole_hours())
        };
        format!(
            "{} {:04}-{:02}-{:02} {:02}:{:02} ({zone})",
            ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
                [time.weekday().number_days_from_monday() as usize],
            time.year(),
            time.month() as u8,
            time.day(),
            time.hour(),
            time.minute(),
        )
    };

    let (color, status) = if peak {
        (printer::ANSI_RED, "PEAK")
    } else {
        (printer::ANSI_GREEN, "OFF-PEAK")
    };
    let next_status = if peak { "off-peak" } else { "peak" };
    println!(
        "{color}{status}{} | now {} | next {next_status}: {} in {}",
        printer::ANSI_RESET,
        format_time(now),
        format_time(next_flip),
        format_elapsed(std::time::Duration::from_secs(
            (next_flip - now).whole_seconds().max(0) as u64
        )),
    );

    Ok(())
}

fn reset_terminal() {
    print!("\x1b[0m");
    print!("\x1b[?25h");
    print!("\x1b[<u");
    disable_raw_mode().unwrap();
    let mut stdout = std::io::stdout();
    stdout.execute(DisableBracketedPaste).unwrap();
    stdout.flush().unwrap();
}

fn main() -> anyhow::Result<()> {
    let cli = cmd::Cli::parse();
    let reset = match &cli.command {
        cmd::Command::McpServer | cmd::Command::ImageGen { .. } | cmd::Command::Session { .. } => {
            return start(cli);
        }
        cmd::Command::Local { chat, .. }
        | cmd::Command::OpenRouter { chat, .. }
        | cmd::Command::DeepSeek { chat, .. }
        | cmd::Command::OpenCode { chat, .. } => chat.oneshot.is_none(),
        _ => true,
    };
    if reset {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            reset_terminal();
            default_hook(panic_info);
        }));
    }
    ctrlc::set_handler(move || {
        if reset {
            reset_terminal();
            println!();
        }
        std::process::exit(130);
    })
    .expect("failed to set ctrlc");

    let result = start(cli);
    if reset {
        reset_terminal();
    }
    result
}

fn start(cli: Cli) -> anyhow::Result<()> {
    let mut config = parse_config()?;
    let project = xdg::session_project(&config)?;
    let session_dir = xdg::get_sessions_dir(&project)?;
    let chat = match &cli.command {
        cmd::Command::Local { chat, .. }
        | cmd::Command::OpenRouter { chat, .. }
        | cmd::Command::DeepSeek { chat, .. }
        | cmd::Command::OpenCode { chat, .. } => Some(chat),
        _ => None,
    };
    if let Some(chat) = chat {
        if let Some(cache_aware) = chat.cache_aware_compaction {
            config
                .compaction
                .get_or_insert_with(CompactionConfig::default)
                .cache_aware = Some(cache_aware);
        }
        if let Some(percent) = chat.compaction_at_percent {
            let compaction = config
                .compaction
                .get_or_insert_with(CompactionConfig::default);
            compaction.compact_at_percent = Some(percent);
            if let Some(overrides) = &mut compaction.model_overrides {
                for override_ in overrides.values_mut() {
                    override_.compact_at_percent = Some(percent);
                }
            }
        }
    }

    match cli.command {
        cmd::Command::Session {
            n,
            search,
            no_header,
        } => {
            let search = search.map(|search| search.to_lowercase());
            let offset = xdg::local_utc_offset()?;
            let offset_minutes = offset.minutes_past_hour().abs();
            let time_label = if offset_minutes == 0 {
                format!("TIME (UTC{:+})", offset.whole_hours())
            } else {
                format!("TIME (UTC{}:{offset_minutes:02})", offset.whole_hours())
            };
            let mut rows = Vec::with_capacity(n);
            for path in xdg::session_files(&session_dir)? {
                if rows.len() == n {
                    break;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(session) = serde_json::from_str::<chat::Session>(&text) else {
                    continue;
                };
                let id = xdg::session_id(&path).unwrap_or_default();
                if let Some(search) = &search {
                    let matched = id.to_lowercase().contains(search)
                        || session.messages.iter().any(|message| {
                            let text = match message {
                                chat::Message::System(message) | chat::Message::User(message) => {
                                    message.content()
                                }
                                chat::Message::Assistant(message) => {
                                    message.content().unwrap_or_default()
                                }
                                chat::Message::Tool(tool) => tool.content(),
                            };
                            text.to_lowercase().contains(search)
                        });
                    if !matched {
                        continue;
                    }
                }
                let time = xdg::session_timestamp(&path)
                    .and_then(|timestamp| xdg::format_session_time(timestamp, offset))
                    .unwrap_or_default();
                let first = session
                    .messages
                    .iter()
                    .find_map(|message| match message {
                        chat::Message::User(user) => Some(user.content()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let text = first.split_whitespace().collect::<Vec<_>>().join(" ");
                let preview = match text.char_indices().nth(100) {
                    Some((end, _)) => format!("{}...", &text[..end]),
                    None => text,
                };
                rows.push((time, id.to_owned(), preview));
            }
            if !no_header && !rows.is_empty() {
                println!("Project: {project}");
                println!("{time_label:<19}  {:<36}  FIRST MESSAGE", "ID");
            }
            for (time, id, preview) in rows {
                println!("{time:<19}  {id:<36}  {preview}");
            }
        }
        cmd::Command::Local { chat } => {
            let profile = config.load_profile(
                chat.profile.as_deref(),
                chat.system_prompt_preset,
                chat.oneshot.is_some(),
            )?;
            let base_url = config.local.base_url;
            let responses_url = format!("{}/responses", base_url.trim_end_matches('/'));
            let props_url = format!(
                "{}/props",
                base_url.trim_end_matches('/').trim_end_matches("/v1")
            );
            let props = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(2))
                .build()?
                .get(&props_url)
                .send()
                .and_then(|res| res.json::<LlamaProps>())
                .ok();
            let ctx_size = props
                .as_ref()
                .and_then(|props| props.default_generation_settings.n_ctx);

            let opts = ChatOptions {
                opencode: false,
                model: None,
                resume: chat.resume,
                session_dir: session_dir.clone(),
                disable_default_system_prompt: chat.disable_default_system_prompt,
                ignore_root_agents_md: chat.ignore_root_agents_md,
                oneshot: chat.oneshot,
                show_reasoning: chat.show_reasoning,
                show_tool_output: chat.show_tool_output,
                unmerge_tools: chat.unmerge_tools,
                image_tool: chat.image_tool,
                search_base_url: if chat.with_search {
                    Some(
                        match chat.search_provider {
                            cmd::SearchProvider::Deepseek => config.deepseek,
                        }
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "--with-search requires deepseek.base_url in config.json"
                            )
                        })?
                        .base_url,
                    )
                } else {
                    None
                },
                models_url: None,
                media_marker: props.and_then(|props| props.media_marker),
            };

            run_chat(
                OpenRouterModel::None,
                OpenRouterReasoning::None.as_str(),
                ctx_size,
                None,
                config.compaction,
                None,
                &responses_url,
                &profile.spp,
                opts,
            )?;
        }
        cmd::Command::OpenCode {
            model,
            reasoning,
            chat,
        } => {
            let profile = config.load_profile(
                chat.profile.as_deref(),
                chat.system_prompt_preset,
                chat.oneshot.is_some(),
            )?;
            let base_url = config
                .opencode
                .ok_or_else(|| {
                    anyhow::anyhow!("opencode requires opencode.base_url in config.json")
                })?
                .base_url;
            let base_url = format!("{}/inference/go/openai/v1", base_url.trim_end_matches('/'));
            let responses_url = format!("{base_url}/responses");
            let model = model.model();
            let reasoning = match reasoning {
                Some(level) => level,
                None => profile
                    .reasoning
                    .map(|level| OpenCodeReasoning::from_str(level.as_str(), true))
                    .transpose()
                    .map_err(|error| {
                        anyhow::anyhow!("invalid OpenCode profile reasoning: {error}")
                    })?
                    .unwrap_or_default(),
            };
            if chat.oneshot.is_none() {
                println!(
                    "OpenCode Go | model: {model} | reasoning: {}",
                    reasoning.as_str()
                );
            }

            let opts = ChatOptions {
                opencode: true,
                model: Some(model),
                resume: chat.resume,
                session_dir: session_dir.clone(),
                disable_default_system_prompt: chat.disable_default_system_prompt,
                ignore_root_agents_md: chat.ignore_root_agents_md,
                oneshot: chat.oneshot,
                show_reasoning: chat.show_reasoning,
                show_tool_output: chat.show_tool_output,
                unmerge_tools: chat.unmerge_tools,
                image_tool: chat.image_tool,
                media_marker: None,
                search_base_url: if chat.with_search {
                    Some(
                        match chat.search_provider {
                            cmd::SearchProvider::Deepseek => config.deepseek,
                        }
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "--with-search requires deepseek.base_url in config.json"
                            )
                        })?
                        .base_url,
                    )
                } else {
                    None
                },
                models_url: Some(format!("{base_url}/models")),
            };

            run_chat(
                OpenRouterModel::None,
                reasoning.as_str(),
                None,
                None,
                config.compaction,
                None,
                &responses_url,
                &profile.spp,
                opts,
            )?;
        }
        cmd::Command::DeepSeek { reasoning, chat } => {
            let profile = config.load_profile(
                chat.profile.as_deref(),
                chat.system_prompt_preset,
                chat.oneshot.is_some(),
            )?;
            let reasoning = reasoning
                .or(profile.reasoning)
                .unwrap_or(OpenRouterReasoning::Low);
            let base_url = config
                .deepseek
                .ok_or_else(|| {
                    anyhow::anyhow!("deepseek requires deepseek.base_url in config.json")
                })?
                .base_url;
            let responses_url = format!("{}/responses", base_url.trim_end_matches('/'));
            let credits_url = format!("{base_url}/user/balance");
            if chat.oneshot.is_none() {
                println!(
                    "DeepSeek | model: deepseek-flash | reasoning: {}",
                    reasoning.as_str(),
                );
                print_deepseek_peak_status()?;
                println!();
            }

            let opts = ChatOptions {
                opencode: false,
                model: Some("deepseek-flash"),
                resume: chat.resume,
                session_dir: session_dir.clone(),
                disable_default_system_prompt: chat.disable_default_system_prompt,
                ignore_root_agents_md: chat.ignore_root_agents_md,
                oneshot: chat.oneshot,
                show_reasoning: chat.show_reasoning,
                show_tool_output: chat.show_tool_output,
                unmerge_tools: chat.unmerge_tools,
                image_tool: chat.image_tool,
                media_marker: None,
                models_url: Some(format!("{base_url}/models")),
                search_base_url: chat.with_search.then_some(base_url),
            };

            run_chat(
                OpenRouterModel::None,
                reasoning.as_str(),
                None,
                None,
                config.compaction,
                Some(&credits_url),
                &responses_url,
                &profile.spp,
                opts,
            )?;
        }
        cmd::Command::OpenRouter {
            model,
            reasoning,
            chat,
        } => {
            let profile = config.load_profile(
                chat.profile.as_deref(),
                chat.system_prompt_preset,
                chat.oneshot.is_some(),
            )?;
            let model = model.or(profile.model).unwrap_or(OpenRouterModel::DeepSeek);
            let reasoning = reasoning
                .or(profile.reasoning)
                .unwrap_or(OpenRouterReasoning::Low);
            if chat.oneshot.is_none() {
                println!(
                    "OpenRouter | model: {} ({}) | reasoning: {} | service_tier: {}",
                    model.as_str(),
                    model.model(),
                    reasoning.as_str(),
                    model.service_tier().unwrap_or("default"),
                );
            }

            let base_url = config.openrouter.base_url;
            let responses_url = format!("{}/responses", base_url.trim_end_matches('/'));
            let credits_url = format!("{base_url}/credits");

            if matches!(model, OpenRouterModel::None) {
                eprintln!("choose model");
                return Ok(());
            }

            let opts = ChatOptions {
                opencode: false,
                model: None,
                resume: chat.resume,
                session_dir: session_dir.clone(),
                disable_default_system_prompt: chat.disable_default_system_prompt,
                ignore_root_agents_md: chat.ignore_root_agents_md,
                oneshot: chat.oneshot,
                show_reasoning: chat.show_reasoning,
                show_tool_output: chat.show_tool_output,
                unmerge_tools: chat.unmerge_tools,
                image_tool: chat.image_tool,
                media_marker: None,
                search_base_url: if chat.with_search {
                    Some(
                        match chat.search_provider {
                            cmd::SearchProvider::Deepseek => config.deepseek,
                        }
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "--with-search requires deepseek.base_url in config.json"
                            )
                        })?
                        .base_url,
                    )
                } else {
                    None
                },
                models_url: Some(format!("{base_url}/models")),
            };

            run_chat(
                model,
                reasoning.as_str(),
                None,
                None,
                config.compaction,
                Some(&credits_url),
                &responses_url,
                &profile.spp,
                opts,
            )?
        }
        cmd::Command::ImageGen {
            model,
            prompt,
            resolution,
            aspect_ratio,
            output,
            output_name,
            input_reference_path,
        } => {
            let base_url = config.openrouter.base_url;
            let image_url = format!("{base_url}/images");
            image::generate_image(
                &image_url,
                model.model(),
                model.provider(),
                prompt,
                resolution,
                aspect_ratio,
                &output,
                &output_name,
                &input_reference_path,
            )?;
        }
        cmd::Command::Jev => {
            let url = config.jev.url;
            jev::jev(&url)?;
        }
        cmd::Command::McpServer => {
            echo_mcp_server()?;
        }
        cmd::Command::McpHttpServer => {
            mcp_http_server("127.0.0.1:8090", "/mcp")?;
        }
        cmd::Command::McpClient => {
            let client = SyncMcpClient::connect("tmp/mcp-server.sh")?;

            let remote = Arc::new(SyncMcpClient::connect_http("http://localhost:8090/mcp")?);

            for client in [&client, &remote] {
                let tools = client.list_tools()?;
                println!(
                    "tools: {:?}",
                    tools.iter().map(|t| &t.name).collect::<Vec<_>>()
                );
            }
            let r = remote.call_tool("echo", serde_json::json!({ "text": "hello http" }))?;
            println!("{r:?}");
            let r = remote.call_tool("stream_countdown", serde_json::json!({ "count": 3 }))?;
            println!("{r:?}");

            let c = Arc::clone(&remote);
            let call = thread::spawn(move || {
                c.call_tool("stream_countdown", serde_json::json!({ "count": 5 }))
            });

            loop {
                while let Some(p) = remote.try_recv_progress() {
                    println!(
                        "progress {}/{}: {}",
                        p.progress,
                        p.total.unwrap_or(0.0),
                        p.message.as_deref().unwrap_or("")
                    );
                }

                if call.is_finished() {
                    // drain (?)
                    while let Some(p) = remote.try_recv_progress() {
                        println!(
                            "progress {}/{}: {}",
                            p.progress,
                            p.total.unwrap_or(0.0),
                            p.message.as_deref().unwrap_or("")
                        );
                    }
                    break;
                }

                thread::sleep(Duration::from_millis(20));
            }

            let result = call.join().expect("worker panicked")?;
            for item in &result.content {
                if let Some(text) = item.as_text() {
                    println!("final: {}", text.text);
                }
            }
        }
    }

    Ok(())
}
