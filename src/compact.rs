use std::{sync::mpsc, thread};

use crate::{
    chat, compaction, credits,
    responses::{self, InputItem, Role},
    tui::Tui,
};

pub fn is_interrupted(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::Interrupted)
}

pub enum CompactionOutcome {
    Compacted { before: u64, after: u64 },
    Nothing,
    Cancelled,
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
pub fn compact(
    chat: &mut chat::Chat,
    client: &reqwest::blocking::Client,
    url: &str,
    tui: &mut Tui,
    settings: &compaction::Settings,
    max_context: Option<u64>,
    output_limit: Option<u64>,
    instructions: &str,
    tool_tokens: u64,
    session: &mut credits::Session,
    mode: compaction::Mode,
    credits_gateway: Option<&str>,
) -> anyhow::Result<CompactionOutcome> {
    let result = (|| {
        let protect_from = chat.session.steer_protect_from.filter(|&start| {
            start <= chat.session.messages.len()
                && !(start..chat.session.messages.len()).any(|index| {
                    matches!(
                        chat.session.messages.get(index),
                        Some(chat::Message::Assistant(_))
                    ) && !chat.session.is_omitted(index)
                })
        });
        let Some(preparation) = compaction::prepare_protected(
            &chat.session,
            settings.keep_recent_tokens,
            mode,
            protect_from,
        ) else {
            return Ok(CompactionOutcome::Nothing);
        };

        tui.accepting_input = false;
        tui.activity = Some("Compacting");
        tui.draw()?;

        let mut previous_summary = preparation.previous_summary.clone();
        let mut usage = None;
        let summary_requests = if settings.cache_aware {
            1
        } else {
            preparation.spans.len()
        };
        for index in 0..summary_requests {
            let (input, request_tokens) = if settings.cache_aware {
                let mut messages = chat.session.active_messages();
                let summarized_messages = preparation.spans.iter().map(Vec::len).sum::<usize>()
                    + usize::from(preparation.previous_summary.is_some());
                messages.truncate(1 + summarized_messages);
                let prompt = compaction::summary_prompt(None, Some(instructions), None);
                let request_tokens = session.estimate_context(
                    messages
                        .iter()
                        .map(chat::Message::estimate_tokens)
                        .sum::<u64>()
                        + tool_tokens,
                ) + compaction::estimate_text_tokens(&prompt)
                    + 64;
                messages.push(chat::Message::User(chat::SimpleMessage::new(&prompt)));
                (chat.input(&messages), request_tokens)
            } else {
                let transcript =
                    compaction::serialize_conversation(&chat.session, &preparation.spans[index]);
                let prompt = compaction::summary_prompt(
                    previous_summary.as_deref(),
                    Some(instructions),
                    Some(&transcript),
                );
                let request_tokens = compaction::estimate_text_tokens(&prompt) + 64;
                (
                    vec![InputItem::Message {
                        role: Role::User,
                        content: prompt,
                    }],
                    request_tokens,
                )
            };
            let mut request = chat.payload(input, false, settings.cache_aware);
            let max_tokens =
                match compaction::summary_budget(max_context, output_limit, request_tokens) {
                    Ok(value) => value,
                    Err(error) => return Ok(CompactionOutcome::Failed(error.to_string())),
                };
            request.max_output_tokens = Some(max_tokens);

            let (tx, rx) = mpsc::channel();
            let request = chat.request(client, url).json(&request);
            thread::spawn(move || {
                let _ = tx.send(compaction::request_summary(request));
            });
            let result = match tui.recv(&rx) {
                Ok(Some(result)) => result,
                Ok(None) => return Ok(CompactionOutcome::Failed("worker disconnected".into())),
                Err(error) if is_interrupted(&error) => {
                    session.pending_summaries.push(rx);
                    tui.queue_paused = true;
                    return Ok(CompactionOutcome::Cancelled);
                }
                Err(error) => return Err(error),
            };
            if let Some(ref reported) = result.usage {
                session.save_usage(reported);
                responses::Usage::accumulate(&mut usage, reported);
            }
            previous_summary = Some(match result.text {
                Ok(text) => text,
                Err(compaction::SummaryFailure::Overflow) => {
                    return Ok(CompactionOutcome::Failed(
                        "context overflow while generating the summary".into(),
                    ));
                }
                Err(compaction::SummaryFailure::Empty) => {
                    return Ok(CompactionOutcome::Failed(
                        "the model returned an empty summary".into(),
                    ));
                }
                Err(compaction::SummaryFailure::Error(message)) => {
                    return Ok(CompactionOutcome::Failed(message));
                }
            });
        }

        let Some(summary) = previous_summary else {
            return Ok(CompactionOutcome::Nothing);
        };
        let summary = compaction::append_file_lists(
            summary,
            &preparation.read_files,
            &preparation.modified_files,
        );

        let mut candidate = chat.session.clone();
        candidate.compactions.push(chat::Compaction {
            summary,
            first_kept_message_index: preparation.first_kept_message_index,
            message_count_at_compaction: chat.session.messages.len(),
            tokens_before: preparation.tokens_before,
            usage,
            read_files: preparation.read_files,
            modified_files: preparation.modified_files,
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_secs()),
        });
        if let Err(error) = candidate.validate() {
            return Ok(CompactionOutcome::Failed(error.to_string()));
        }
        let after = candidate.estimate_active_tokens() + tool_tokens;
        let before = preparation.tokens_before + tool_tokens;
        if after >= before {
            return Ok(CompactionOutcome::Failed(
                "compaction did not reduce the context".into(),
            ));
        }

        if mode == compaction::Mode::Recovery
            && let Some(window) = max_context
            && session.estimate_context(after) > window
        {
            return Ok(CompactionOutcome::Failed(
                "retained input, system prompt, tools, or summary still exceeds the context window"
                    .into(),
            ));
        }

        let previous = std::mem::replace(&mut chat.session, candidate);
        if let Err(error) = chat.save_session() {
            chat.session = previous;
            return Ok(CompactionOutcome::Failed(format!(
                "could not persist the compaction: {error}"
            )));
        }
        Ok(CompactionOutcome::Compacted { before, after })
    })();
    session.collect_summary_usage();
    let mut credits_interrupted = false;
    if session.pending_summaries.is_empty()
        && let Some(gateway) = credits_gateway
    {
        let gateway = gateway.to_owned();
        match tui.run(move |_| credits::get_credits(&gateway)) {
            Ok(Ok(credits)) => session.update(&credits),
            Err(error) if is_interrupted(&error) => {
                credits_interrupted = true;
                tui.queue_paused = true;
            }
            _ => {}
        }
    }
    if credits_interrupted {
        return Ok(CompactionOutcome::Cancelled);
    }
    result
}

pub fn report_compaction(tui: &mut Tui, outcome: &CompactionOutcome) -> anyhow::Result<()> {
    tui.activity = None;
    tui.finish()?;
    match outcome {
        CompactionOutcome::Compacted { before, after } => tui.write(&format!(
            "Compacted context: approximately {before} -> {after} tokens\n"
        )),
        CompactionOutcome::Nothing => tui.write("Nothing to compact\n"),
        CompactionOutcome::Cancelled => tui.write("Compaction cancelled\n"),
        CompactionOutcome::Failed(message) => tui.write(&format!("Compaction failed: {message}\n")),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn auto_compact(
    chat: &mut chat::Chat,
    client: &reqwest::blocking::Client,
    url: &str,
    tui: &mut Tui,
    settings: &compaction::Settings,
    max_context: Option<u64>,
    output_limit: Option<u64>,
    tool_tokens: u64,
    session: &mut credits::Session,
    credits_gateway: Option<&str>,
    responded: bool,
) -> anyhow::Result<bool> {
    if !settings.enabled {
        return Ok(true);
    }
    let Some(max_context) = max_context else {
        return Ok(true);
    };
    let threshold = compaction::threshold(max_context, settings.compact_at_percent);
    let pending_steer_tokens = if responded {
        tui.steer
            .iter()
            .map(|steer| compaction::estimate_text_tokens(steer) + 4)
            .sum::<u64>()
    } else {
        0
    };
    let estimated = session.estimate_context(
        chat.session.estimate_active_tokens() + tool_tokens + pending_steer_tokens,
    );
    if estimated <= threshold {
        return Ok(true);
    }
    let outcome = compact(
        chat,
        client,
        url,
        tui,
        settings,
        Some(max_context),
        output_limit,
        "",
        tool_tokens,
        session,
        compaction::Mode::Normal,
        credits_gateway,
    )?;
    report_compaction(tui, &outcome)?;
    if matches!(
        outcome,
        CompactionOutcome::Cancelled | CompactionOutcome::Failed(_)
    ) {
        tui.queue_paused = true;
        return Ok(false);
    }
    let pending_steer_tokens = if responded {
        tui.steer
            .iter()
            .map(|steer| compaction::estimate_text_tokens(steer) + 4)
            .sum::<u64>()
    } else {
        0
    };
    let after = session.estimate_context(
        chat.session.estimate_active_tokens() + tool_tokens + pending_steer_tokens,
    );
    if after > max_context {
        tui.write("Retained input, system prompt, tools, or summary still exceeds the context budget; reduce the input or retention settings before retrying\n")?;
        tui.queue_paused = true;
        return Ok(false);
    }
    Ok(true)
}
