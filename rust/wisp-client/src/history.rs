//! Renderer-neutral projection of validated RPC history pages.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use thiserror::Error;

use crate::composer_images;
use crate::tool_cards::{
    BoundedText, INTERRUPTED_TOOL_RESULT_TEXT, TOOL_OUTPUT_MAX_BYTES, TOOL_OUTPUT_MAX_LINES,
    ToolCallInput, ToolResultInput, bounded_identity, bounded_tool_arguments, bounded_tool_name,
    identity_for_display, process_call_identity, proxied_arguments,
};
use crate::tool_detail::{
    DetailUnavailableReason, ToolDetailSource, parse_edit_locations, project_tool_detail_source,
};
use crate::transcript::{SharedTranscript, Transcript, TranscriptEntryId};

pub use wisp_protocol::commands::HISTORY_MESSAGE_LIMIT;
pub const HISTORY_PAGE_LIMIT: usize = 75;
const HISTORY_ENTRY_ID_MAX_BYTES: usize = 4 * 1024;
pub(crate) const CONTENT_TRUNCATED_MARKER: &str = "[content truncated]";
pub(crate) const EMPTY_ASSISTANT_MESSAGE: &str = "(empty assistant message)";
const MISSING_TOOL_RESULT: &str = "No persisted tool result.";

#[derive(Debug, Error)]
pub enum HistoryProjectionError {
    #[error("history page has more than {HISTORY_MESSAGE_LIMIT} messages")]
    TooManyMessages,
    #[error("history message {index} has incomplete tool calls")]
    TooManyToolCalls { index: usize },
    #[error("history message {index} has an invalid {field} field")]
    InvalidField { index: usize, field: &'static str },
    #[error("history page repeats persisted entry {entry_id:?}")]
    DuplicateEntryId { entry_id: String },
    #[error("history exact-detail response did not contain {entry_id:?}")]
    ExactEntryMismatch { entry_id: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectedHistoryPage {
    pub transcript: SharedTranscript,
    pub durable_entry_ids: Vec<String>,
}

/// Show recent conversation text while older pages load, without exposing page-local row IDs.
pub(crate) fn latest_conversation_excerpt(transcript: &SharedTranscript) -> Vec<String> {
    use crate::transcript::TranscriptRole;
    let mut lines: Vec<_> = transcript
        .entries()
        .iter()
        .rev()
        .filter_map(|entry| {
            let role = match entry.role {
                TranscriptRole::User => "User",
                TranscriptRole::Assistant => "Assistant",
                TranscriptRole::Tool => return None,
            };
            if entry.content.is_empty() {
                return None;
            }
            // Keep the latest text even when this page ends with a very long answer.
            let available = 4096 - role.len() - ": ".len();
            let start = entry
                .content
                .char_indices()
                .rev()
                .nth(available - 1)
                .filter(|(start, _)| *start != 0)
                .map_or(0, |(start, first)| start + first.len_utf8());
            let omitted = if start > 0 { "…" } else { "" };
            Some(format!("{role}: {omitted}{}", &entry.content[start..]))
        })
        .take(8)
        .collect();
    lines.reverse();
    lines
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotScope {
    Full,
    Transcript,
}

/// Standalone reports round-trip the wire snapshot. Reducer replay omits backend
/// metadata and only needs timestamps for timed tools and byte counts for results.
/// Always preserve nested nulls, which can be user-supplied arguments.
pub(crate) fn history_snapshot(
    message: &wisp_protocol::events::wire::RpcMessageSnapshot,
    scope: SnapshotScope,
) -> Result<Value, serde_json::Error> {
    use wisp_protocol::events::wire::RpcMessageSnapshotRole;
    let full = scope == SnapshotScope::Full;
    let tool = matches!(message.role, RpcMessageSnapshotRole::Tool);
    let assistant = matches!(message.role, RpcMessageSnapshotRole::Assistant);
    // Destructure exhaustively so a new wire field requires an explicit replay decision.
    macro_rules! snapshot {
        (
            always: [$($key:ident),*],
            optional: [$($opt:ident),*],
            when: [$($field:ident => $keep:expr),*]
        ) => {{
            let wisp_protocol::events::wire::RpcMessageSnapshot {
                $($key,)* $($opt,)* $($field,)*
            } = message;
            let mut fields = Map::new();
            $(fields.insert(stringify!($key).into(), serde_json::to_value($key)?);)*
            $(if let Some(value) = $opt {
                fields.insert(stringify!($opt).into(), serde_json::to_value(value)?);
            })*
            $(if $keep {
                fields.insert(stringify!($field).into(), serde_json::to_value($field)?);
            })*
            Value::Object(fields)
        }};
    }

    Ok(snapshot! {
        always: [
            entry_id, role, content, content_truncated
        ],
        optional: [
            approval_note, cost, is_error, moved_to, run_completed, skill_invocation,
            tool_call_id, tool_name, tool_result
        ],
        when: [
            finish_reason => full && finish_reason.is_some(),
            operation_id => full && operation_id.is_some(),
            parent_id => full && parent_id.is_some(),
            response_id => full && response_id.is_some(),
            usage => full && usage.is_some(),
            created_at => full || (tool && tool_result.as_ref().is_some_and(|r| r.duration_ms.is_some())),
            content_original_bytes => full || tool,
            tool_calls => full || assistant,
            auto_approved => *auto_approved,
            process_wake => *process_wake,
            images => !images.is_empty(),
            web_searches => !web_searches.is_empty(),
            tool_calls_original_count => *tool_calls_original_count != 0,
            tool_calls_truncated => *tool_calls_truncated
        ]
    })
}

/// Project exactly one latest-first RPC page, already validated by the protocol layer.
///
/// The RPC backend returns message snapshots in chronological order. This function deliberately
/// owns no cursor, durable-entry map, or paging state: a caller installs the returned transcript
/// atomically once its matching command succeeds.
pub fn project_rpc_messages(
    messages: &[Value],
) -> Result<SharedTranscript, HistoryProjectionError> {
    project_rpc_message_page(messages, false)
}

pub fn project_rpc_message_page(
    messages: &[Value],
    truncated: bool,
) -> Result<SharedTranscript, HistoryProjectionError> {
    Ok(project_rpc_message_page_with_origins(messages, truncated)?.transcript)
}

pub fn project_rpc_message_page_with_origins(
    messages: &[Value],
    _truncated: bool,
) -> Result<ProjectedHistoryPage, HistoryProjectionError> {
    if messages.len() > HISTORY_MESSAGE_LIMIT {
        return Err(HistoryProjectionError::TooManyMessages);
    }

    project_chronological_history(messages.iter())
}

/// Check the page-local constraints not enforced by the wire types before requesting
/// another page. Only the chronological pass can pair tools across page boundaries.
pub(crate) fn validate_history_page(
    messages: &[Value],
) -> Result<Vec<String>, HistoryProjectionError> {
    if messages.len() > HISTORY_MESSAGE_LIMIT {
        return Err(HistoryProjectionError::TooManyMessages);
    }
    let mut seen = HashSet::with_capacity(messages.len());
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            let id = unique_entry_id(message, index, &mut seen)?;
            if string(message, index, "role")? == "assistant" {
                complete_tool_calls(message, index)?;
            }
            Ok(id.to_owned())
        })
        .collect()
}

fn unique_entry_id<'a>(
    message: &'a Value,
    index: usize,
    seen: &mut HashSet<&'a str>,
) -> Result<&'a str, HistoryProjectionError> {
    let durable_entry_id = string(message, index, "entry_id")?;
    if durable_entry_id.is_empty() || durable_entry_id.len() > HISTORY_ENTRY_ID_MAX_BYTES {
        return Err(HistoryProjectionError::InvalidField {
            index,
            field: "entry_id",
        });
    }
    if !seen.insert(durable_entry_id) {
        return Err(HistoryProjectionError::DuplicateEntryId {
            entry_id: durable_entry_id.to_owned(),
        });
    }
    Ok(durable_entry_id)
}

fn complete_tool_calls(message: &Value, index: usize) -> Result<&[Value], HistoryProjectionError> {
    let tool_calls = array(message, index, "tool_calls")?;
    let original_count = message
        .get("tool_calls_original_count")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| u64::try_from(tool_calls.len()).unwrap_or(u64::MAX));
    let tool_calls_truncated = message
        .get("tool_calls_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if tool_calls_truncated || original_count > u64::try_from(tool_calls.len()).unwrap_or(u64::MAX)
    {
        return Err(HistoryProjectionError::TooManyToolCalls { index });
    }
    Ok(tool_calls)
}

/// Project a complete chronological history in one pass, settling tools only at the end.
/// Incoming RPC pages retain their own wire-size validation before reaching this helper.
pub fn project_chronological_history<'a>(
    messages: impl Iterator<Item = &'a Value>,
) -> Result<ProjectedHistoryPage, HistoryProjectionError> {
    let capacity = messages.size_hint().0;
    project_history_with_capacity(messages, capacity)
}

/// The newest-first page list knows its total size even when its flattened iterator does not.
pub(crate) fn project_history_with_capacity<'a>(
    messages: impl Iterator<Item = &'a Value>,
    count: usize,
) -> Result<ProjectedHistoryPage, HistoryProjectionError> {
    // Limit speculation for unbounded iterators and histories full of invisible rows.
    const MAX_PREALLOCATED_MESSAGES: usize = 65_536;
    let count = count.min(MAX_PREALLOCATED_MESSAGES);
    let mut shared = SharedTranscript::default();
    let transcript: &mut Transcript = &mut shared;
    transcript.begin_history_projection(count);
    let mut durable_entry_ids = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);
    let mut process_ids = HashMap::new();
    let mut proxied_calls = HashMap::new();
    for (index, message) in messages.enumerate() {
        let durable_entry_id = unique_entry_id(message, index, &mut seen)?;
        let start = transcript.entries().len();
        let tool_result_entry = match string(message, index, "role")? {
            "system" => None,
            "user" => {
                let content = user_content(message, index)?;
                let images = composer_images::reported_image_lines(message.get("images"));
                let image_parts =
                    composer_images::reported_transcript_images(message.get("images"));
                if message.get("process_wake").and_then(Value::as_bool) == Some(true) {
                    // Its content, the notices, went to the model only; the backend
                    // sends it empty.
                    transcript.append_prompt(
                        crate::reducer::background_processes::WAKE_PROMPT_LABEL.to_owned(),
                    );
                } else if images.is_empty() {
                    transcript.append_prompt_with_images(content, None, image_parts);
                } else {
                    let display = composer_images::with_image_lines(&content, &images);
                    transcript.append_prompt_with_images(content, Some(display), image_parts);
                }
                None
            }
            "assistant" => {
                project_assistant(
                    transcript,
                    &mut process_ids,
                    &mut proxied_calls,
                    durable_entry_id,
                    message,
                    index,
                )?;
                None
            }
            "tool" => Some(project_tool_result(
                transcript,
                &mut process_ids,
                &mut proxied_calls,
                message,
                index,
            )?),
            _ => {
                return Err(HistoryProjectionError::InvalidField {
                    index,
                    field: "role",
                });
            }
        };
        transcript.mark_history_entries(start, durable_entry_id);
        if let Some((entry_id, pending_result)) = tool_result_entry {
            transcript.add_history_origin(entry_id, durable_entry_id);
            transcript.mark_history_result_projection(
                entry_id,
                bool(message, index, "content_truncated")?,
            );
            if let Some(result) = pending_result {
                transcript.record_history_pending_result(entry_id, result);
            }
        }
        // The run this message closed: rebuild the summary line its live turn ended with,
        // on the same entry the live run chose.
        if let Some(totals) = run_totals(message, index)? {
            transcript.attach_run_summary(totals);
        }
        // A move after this message: the divider the live session drew after it.
        if let Some(folder) = optional_string(message, index, "moved_to")? {
            transcript.attach_directory_change(None, folder.to_owned());
        }
        durable_entry_ids.push(durable_entry_id.to_owned());
    }
    transcript.finish_history_projection(MISSING_TOOL_RESULT);
    Ok(ProjectedHistoryPage {
        transcript: shared,
        durable_entry_ids,
    })
}

pub fn project_rpc_exact_tool_result(
    messages: &[Value],
    expected_entry_id: &str,
) -> Result<ToolResultInput, HistoryProjectionError> {
    let [message] = messages else {
        return Err(HistoryProjectionError::ExactEntryMismatch {
            entry_id: expected_entry_id.to_owned(),
        });
    };
    if string(message, 0, "entry_id")? != expected_entry_id || string(message, 0, "role")? != "tool"
    {
        return Err(HistoryProjectionError::ExactEntryMismatch {
            entry_id: expected_entry_id.to_owned(),
        });
    }
    tool_result(message, 0)
}

/// Projects one assistant message and its tool calls. `proxied_calls` keeps each
/// `mcp_call`'s arguments until its result names the tool it ran.
fn project_assistant(
    transcript: &mut Transcript,
    process_ids: &mut HashMap<String, String>,
    proxied_calls: &mut HashMap<String, Value>,
    durable_entry_id: &str,
    message: &Value,
    index: usize,
) -> Result<(), HistoryProjectionError> {
    let content = content_for_history(message, index)?;
    let tool_calls = complete_tool_calls(message, index)?;
    let searches = message
        .get("web_searches")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    for search in searches.iter().take(32) {
        transcript.observe_search(turn(index), crate::web_search::search(search));
    }
    let cost = crate::web_search::message_cost(message);
    if !content.is_empty() || !searches.is_empty() || cost.is_some() {
        // Display-only evidence can be the entire reply before local tool calls.
        // Keep its authoritative empty text identical to the live projection.
        transcript.complete_message_with_cost(turn(index), content, cost);
    } else if tool_calls.is_empty() {
        transcript.complete_message(turn(index), EMPTY_ASSISTANT_MESSAGE.into());
    }
    let first_new_card = transcript.entries().len();
    for raw_tool_call in tool_calls {
        let tool_call = tool_call_input(raw_tool_call, index)?;
        if let Some(process) = process_call_identity(&tool_call.name, &tool_call.arguments) {
            process_ids.insert(tool_call.call_id.clone(), process.process_id);
        }
        if tool_call.name == "mcp_call" {
            if let Some(arguments) = raw_tool_call.get("arguments") {
                proxied_calls.insert(tool_call.call_id.clone(), arguments.clone());
            }
        }
        let entry_id = transcript.observe_historical_tool_call(tool_call);
        // New rows get their origins together below. A poll can update a much older card.
        if transcript
            .entry_index(entry_id)
            .is_some_and(|index| index < first_new_card)
        {
            transcript.add_history_origin(entry_id, durable_entry_id);
        }
    }
    Ok(())
}

/// The totals a message's `run_completed` carries; `None` for messages that closed no
/// run, including every message saved before runs kept their totals.
fn run_totals(
    message: &Value,
    index: usize,
) -> Result<Option<crate::transcript::RunTotals>, HistoryProjectionError> {
    let Some(totals) = message
        .get("run_completed")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let u64_of =
        |name: &'static str| optional_u64(totals.get(name).unwrap_or(&Value::Null), index, name);
    let string_of = |name: &'static str| {
        optional_string(totals, index, name).map(|value| value.map(str::to_owned))
    };
    Ok(Some(crate::transcript::RunTotals {
        outcome: string(totals, index, "outcome")?.to_owned(),
        duration_ms: u64_of("duration_ms")?,
        tool_calls: u64_of("tool_calls")?.unwrap_or(0),
        output_tokens: u64_of("output_tokens")?,
        model_ms: u64_of("model_ms")?,
        mode: string_of("mode")?,
        model: string_of("model")?,
        effort: string_of("effort")?,
    }))
}

fn user_content(message: &Value, index: usize) -> Result<String, HistoryProjectionError> {
    let Some(invocation) = message
        .get("skill_invocation")
        .filter(|value| !value.is_null())
    else {
        return content_for_history(message, index);
    };
    let Some(invocation) = invocation.as_object() else {
        return Err(HistoryProjectionError::InvalidField {
            index,
            field: "skill_invocation",
        });
    };
    let name = BoundedText::head(
        object_string(invocation, index, "skill_invocation.name")?,
        129,
        1,
    )
    .text;
    let bounded_request = BoundedText::head(
        object_string(invocation, index, "skill_invocation.request")?,
        TOOL_OUTPUT_MAX_BYTES,
        TOOL_OUTPUT_MAX_LINES,
    );
    let request = bounded_request.text;
    let request_truncated = object_bool(invocation, index, "skill_invocation.request_truncated")?
        || bounded_request.dropped_bytes > 0
        || bounded_request.dropped_lines > 0;
    let instructions_truncated =
        object_bool(invocation, index, "skill_invocation.instructions_truncated")?;
    let is_plugin_command = invocation
        .get("original_content")
        .and_then(Value::as_str)
        .is_some_and(|orig| orig.starts_with('/') && !orig.starts_with("/skill:"));
    let request = request.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut content = if is_plugin_command {
        format!("command /{name}")
    } else {
        format!("skill /skill:{name}")
    };
    if !request.is_empty() {
        content.push(' ');
        content.push_str(&request);
    }
    if request_truncated {
        content.push_str(" [request truncated]");
    }
    if instructions_truncated {
        content.push_str(" [instructions truncated]");
    }
    Ok(bounded_content(&content, false).0)
}

fn tool_call_input(value: &Value, index: usize) -> Result<ToolCallInput, HistoryProjectionError> {
    let name = string(value, index, "name")?;
    let arguments = value
        .get("arguments")
        .ok_or(HistoryProjectionError::InvalidField {
            index,
            field: "tool_call.arguments",
        })?;
    let object = arguments
        .as_object()
        .ok_or(HistoryProjectionError::InvalidField {
            index,
            field: "tool_call.arguments",
        })?;
    let arguments_incomplete = value
        .get("arguments_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || value
            .get("parse_error")
            .is_some_and(|error| !error.is_null());
    Ok(ToolCallInput {
        call_id: bounded_identity(string(value, index, "call_id")?),
        detail_source: if arguments_incomplete {
            ToolDetailSource::Unavailable(DetailUnavailableReason::MalformedSource)
        } else {
            project_tool_detail_source(name, object)
        },
        arguments: bounded_tool_arguments(name, arguments),
        name: bounded_tool_name(name),
    })
}

fn project_tool_result(
    transcript: &mut Transcript,
    process_ids: &mut HashMap<String, String>,
    proxied_calls: &mut HashMap<String, Value>,
    message: &Value,
    index: usize,
) -> Result<(TranscriptEntryId, Option<ToolResultInput>), HistoryProjectionError> {
    let mut result = tool_result(message, index)?;
    let request_missing = !transcript.has_unresolved_tool_call(&result.call_id);
    // A proxied call's card shows the tool it ran, as the live card did. A call on an
    // older page, or whose saved arguments were clipped, keeps showing `mcp_call`.
    let proxied = proxied_calls.remove(&result.call_id);
    if let (Some(target), Some(arguments)) = (result_target(message, index)?, &proxied) {
        if let Some(inner) = proxied_arguments("mcp_call", arguments, target) {
            transcript.observe_tool_target(&ToolCallInput {
                call_id: result.call_id.clone(),
                detail_source: project_tool_detail_source(
                    target,
                    inner.as_object().expect("proxied arguments are an object"),
                ),
                arguments: bounded_tool_arguments(target, inner),
                name: bounded_tool_name(target),
            });
        }
    }
    result.process_id = process_ids.remove(&result.call_id);
    if let Some(process_id) = result.process_id.clone() {
        project_historical_process_result(&mut result, &process_id);
    }
    if tool_result_status(message) == Some("denied") {
        if request_missing {
            transcript.observe_historical_tool_call(ToolCallInput {
                call_id: result.call_id.clone(),
                name: result.name.clone(),
                arguments: Value::Object(Map::new()),
                detail_source: ToolDetailSource::None,
            });
        }
        transcript.observe_approval_resolved(&result.call_id, false, Some("denied"));
    }
    let entry_id = transcript.apply_tool_result(&result);
    if message.get("auto_approved").and_then(Value::as_bool) == Some(true) {
        transcript.observe_auto_approved(&result.call_id);
    }
    transcript.observe_approval_note(
        &result.call_id,
        message.get("approval_note").and_then(Value::as_str),
    );
    Ok((entry_id, request_missing.then_some(result)))
}

/// The MCP tool a saved proxied call ran; None for every other result and for
/// results saved before the target was kept.
fn result_target(message: &Value, index: usize) -> Result<Option<&str>, HistoryProjectionError> {
    message
        .get("tool_result")
        .and_then(|result| result.get("target"))
        .map_or(Ok(None), |value| match value {
            Value::Null => Ok(None),
            Value::String(target) => Ok(Some(target.as_str())),
            _ => Err(HistoryProjectionError::InvalidField {
                index,
                field: "tool_result.target",
            }),
        })
}

fn tool_result(message: &Value, index: usize) -> Result<ToolResultInput, HistoryProjectionError> {
    // Named as the model's call even when a target was saved: a result whose call is
    // on an older page joins that call's card when the page loads, and the card keeps
    // the name it was given then.
    let name = optional_string(message, index, "tool_name")?.unwrap_or("unknown");
    let result = message
        .get("tool_result")
        .filter(|value| !value.is_null())
        .and_then(Value::as_object);
    let status = result
        .and_then(|result| result.get("status"))
        .and_then(Value::as_str);
    let persisted_is_error = optional_bool(message, index, "is_error")?.unwrap_or(false);
    let content = string(message, index, "content")?;
    let content_truncated = bool(message, index, "content_truncated")?;
    let (output, output_locally_truncated, output_source_lines) =
        bounded_content(content, content_truncated);
    let raw_before_text = result
        .and_then(|result| result.get("before_text"))
        .map(|value| optional_value_string(value, index, "tool_result.before_text"))
        .transpose()?
        .flatten();
    let (before_text, before_text_locally_truncated) =
        raw_before_text.map_or((None, false), |value| {
            let retained = BoundedText::head(value, TOOL_OUTPUT_MAX_BYTES, TOOL_OUTPUT_MAX_LINES);
            let truncated = retained.dropped_bytes > 0 || retained.dropped_lines > 0;
            ((!truncated).then_some(retained.text), truncated)
        });
    let summary = result
        .and_then(|result| result.get("summary"))
        .map(|value| optional_value_string(value, index, "tool_result.summary"))
        .transpose()?
        .flatten()
        .map(|value| BoundedText::head(value, 512, 8).text);
    let exit_code = result
        .and_then(|result| result.get("exit_code"))
        .map(|value| optional_i64(value, index, "tool_result.exit_code"))
        .transpose()?
        .flatten();
    // Older snapshots can lack a presentation status. A recorded nonzero shell
    // exit alone also gives the card error styling, independently of tool errors.
    let shell_exit = name == "bash" && exit_code.is_some_and(|code| code != 0);
    let is_error =
        persisted_is_error || status == Some("denied") || (status == Some("error") && !shell_exit);
    let duration_ms = result
        .and_then(|result| result.get("duration_ms"))
        .map(|value| optional_u64(value, index, "tool_result.duration_ms"))
        .transpose()?
        .flatten();
    // History keeps no start time, but the result was saved as the call finished,
    // so the start is that far before it.
    let started_at_ms = message
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(crate::tool_cards::timestamp_ms)
        .zip(duration_ms)
        .map(|(saved, duration)| saved.saturating_sub(i64::try_from(duration).unwrap_or(i64::MAX)));
    let process_time = |field| {
        result
            .and_then(|result| result.get(field))
            .and_then(Value::as_str)
            .and_then(crate::tool_cards::timestamp_ms)
    };
    let call_id = optional_string(message, index, "tool_call_id")?
        .map(bounded_identity)
        .unwrap_or_else(|| format!("s:history-result-boundary-{index}"));
    Ok(ToolResultInput {
        nested: crate::script_card::ScriptResult::from_fields(
            result.and_then(|result| result.get("nested_calls")),
            result.and_then(|result| result.get("nested_calls_omitted")),
        ),
        images: composer_images::reported_image_lines(message.get("images")),
        image_parts: composer_images::reported_transcript_images(message.get("images")),
        call_id,
        name: bounded_tool_name(name),
        output_source_bytes: source_count(message, "content_original_bytes", output.len()),
        output_source_lines,
        output_projection_cut_mid_line: false,
        output,
        output_tail: None,
        is_error,
        failure_code: None,
        retryable: false,
        recovery_hint: None,
        exit_code,
        output_has_exit_status: result
            .and_then(|result| result.get("output_has_exit_status"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        before_text,
        created: result
            .and_then(|result| result.get("created"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        summary,
        truncated: result
            .and_then(|result| result.get("truncated"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || content_truncated
            || output_locally_truncated
            || before_text_locally_truncated,
        process_id: None,
        process_state: (status == Some("cancelled")).then(|| "cancelled".into()),
        process_error: None,
        stdout: None,
        stdout_source_bytes: 0,
        stderr: None,
        stderr_source_bytes: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        stdout_dropped_bytes: 0,
        stderr_dropped_bytes: 0,
        duration_ms,
        started_at_ms,
        process_started_at_ms: process_time("process_started_at"),
        process_ended_at_ms: process_time("process_ended_at"),
        edit_locations: parse_edit_locations(
            result.and_then(|result| result.get("edit_locations")),
        )
        .map_err(|()| HistoryProjectionError::InvalidField {
            index,
            field: "tool_result.edit_locations",
        })?,
    })
}

fn tool_result_status(message: &Value) -> Option<&str> {
    message
        .get("tool_result")
        .and_then(Value::as_object)
        .and_then(|result| result.get("status"))
        .and_then(Value::as_str)
}

pub(crate) fn project_historical_process_result(result: &mut ToolResultInput, process_id: &str) {
    if result.process_state.as_deref() == Some("cancelled")
        && result.output != INTERRUPTED_TOOL_RESULT_TEXT
    {
        result.process_state = None;
    }
    let normalized = result.output.replace("\r\n", "\n").replace('\r', "\n");
    let (header, remainder) = normalized
        .split_once('\n')
        .map_or((normalized.as_str(), ""), |(header, remainder)| {
            (header, remainder)
        });
    let prefix = format!("Process {}", identity_for_display(process_id));
    let (state, exit_code, process_error) = if header == format!("{prefix} is still running") {
        ("running", None, None)
    } else if let Some(exit_code) =
        header.strip_prefix(&format!("{prefix} completed with exit code "))
    {
        let Ok(parsed) = exit_code.parse::<i64>() else {
            return;
        };
        if parsed.to_string() != exit_code
            || result.exit_code.is_some_and(|stored| stored != parsed)
        {
            return;
        }
        ("completed", Some(parsed), None)
    } else if header == format!("{prefix} timed out") {
        ("timed_out", None, None)
    } else if header == format!("{prefix} cancelled") {
        ("cancelled", None, None)
    } else if header == format!("{prefix} failed") {
        ("failed", None, None)
    } else if let Some(error) = header.strip_prefix(&format!("{prefix} failed: ")) {
        ("failed", None, Some(error.to_owned()))
    } else {
        return;
    };
    // With no captured streams Wisp writes the advisory directly under the header.
    // Require corroborating result metadata before accepting that alternate shape.
    let advisory = remainder.starts_with('[')
        && remainder.ends_with(']')
        && !remainder.contains('\n')
        && ((state == "completed"
            && result.exit_code == exit_code
            && result.shell_note().is_some())
            || (state == "timed_out" && remainder.starts_with("[Result inconclusive.")));
    let Some((stdout, stderr)) =
        historical_process_streams(remainder).or_else(|| advisory.then_some((None, None)))
    else {
        return;
    };
    result.process_state = Some(state.into());
    if let Some(exit_code) = exit_code {
        result.exit_code = Some(exit_code);
    }
    result.process_error = process_error;
    result.stdout = stdout.map(str::to_owned);
    result.stdout_source_bytes = stdout
        .map(|output| u64::try_from(output.len()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    result.stderr = stderr.map(str::to_owned);
    result.stderr_source_bytes = stderr
        .map(|output| u64::try_from(output.len()).unwrap_or(u64::MAX))
        .unwrap_or(0);
}

fn historical_process_streams(output: &str) -> Option<(Option<&str>, Option<&str>)> {
    if output.is_empty() {
        return Some((None, None));
    }
    if let Some(stdout_and_stderr) = output.strip_prefix("stdout:\n") {
        if let Some((stdout, stderr)) = stdout_and_stderr.split_once("\nstderr:\n") {
            return Some((Some(stdout), Some(stderr)));
        }
        return Some((Some(stdout_and_stderr), None));
    }
    output
        .strip_prefix("stderr:\n")
        .map(|stderr| (None, Some(stderr)))
}

fn content_for_history(message: &Value, index: usize) -> Result<String, HistoryProjectionError> {
    let mut content = string(message, index, "content")?.to_owned();
    if bool(message, index, "content_truncated")? {
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(CONTENT_TRUNCATED_MARKER);
    }
    Ok(content)
}

fn bounded_content(source: &str, backend_truncated: bool) -> (String, bool, u64) {
    let retained = BoundedText::head(source, TOOL_OUTPUT_MAX_BYTES, TOOL_OUTPUT_MAX_LINES);
    let locally_truncated = retained.dropped_bytes > 0 || retained.dropped_lines > 0;
    if !backend_truncated && !locally_truncated {
        return (retained.text, false, retained.source_lines);
    }
    let separator = if retained.text.is_empty() || retained.text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let suffix = format!("{separator}{CONTENT_TRUNCATED_MARKER}");
    let mut output = retained.text;
    while output.len().saturating_add(suffix.len()) > TOOL_OUTPUT_MAX_BYTES {
        output.pop();
    }
    output.push_str(&suffix);
    let lines = crate::tool_cards::logical_line_count(&output);
    (output, locally_truncated, lines)
}

fn source_count(message: &Value, field: &'static str, fallback: usize) -> u64 {
    message
        .get(field)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| u64::try_from(fallback).unwrap_or(u64::MAX))
}

fn turn(index: usize) -> u64 {
    u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1)
}

fn array<'a>(
    value: &'a Value,
    index: usize,
    field: &'static str,
) -> Result<&'a [Value], HistoryProjectionError> {
    value
        .get(field)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or(HistoryProjectionError::InvalidField { index, field })
}

fn string<'a>(
    value: &'a Value,
    index: usize,
    field: &'static str,
) -> Result<&'a str, HistoryProjectionError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or(HistoryProjectionError::InvalidField { index, field })
}

fn optional_string<'a>(
    value: &'a Value,
    index: usize,
    field: &'static str,
) -> Result<Option<&'a str>, HistoryProjectionError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(HistoryProjectionError::InvalidField { index, field }),
    }
}

fn optional_value_string<'a>(
    value: &'a Value,
    index: usize,
    field: &'static str,
) -> Result<Option<&'a str>, HistoryProjectionError> {
    match value {
        Value::Null => Ok(None),
        Value::String(value) => Ok(Some(value)),
        _ => Err(HistoryProjectionError::InvalidField { index, field }),
    }
}

fn bool(value: &Value, index: usize, field: &'static str) -> Result<bool, HistoryProjectionError> {
    value
        .get(field)
        .and_then(Value::as_bool)
        .ok_or(HistoryProjectionError::InvalidField { index, field })
}

fn optional_bool(
    value: &Value,
    index: usize,
    field: &'static str,
) -> Result<Option<bool>, HistoryProjectionError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        _ => Err(HistoryProjectionError::InvalidField { index, field }),
    }
}

fn object_string<'a>(
    object: &'a Map<String, Value>,
    index: usize,
    field: &'static str,
) -> Result<&'a str, HistoryProjectionError> {
    object
        .get(field.rsplit('.').next().expect("field has a member"))
        .and_then(Value::as_str)
        .ok_or(HistoryProjectionError::InvalidField { index, field })
}

fn object_bool(
    object: &Map<String, Value>,
    index: usize,
    field: &'static str,
) -> Result<bool, HistoryProjectionError> {
    object
        .get(field.rsplit('.').next().expect("field has a member"))
        .and_then(Value::as_bool)
        .ok_or(HistoryProjectionError::InvalidField { index, field })
}

fn optional_u64(
    value: &Value,
    index: usize,
    field: &'static str,
) -> Result<Option<u64>, HistoryProjectionError> {
    match value {
        Value::Null => Ok(None),
        value => value
            .as_u64()
            .map(Some)
            .ok_or(HistoryProjectionError::InvalidField { index, field }),
    }
}

fn optional_i64(
    value: &Value,
    index: usize,
    field: &'static str,
) -> Result<Option<i64>, HistoryProjectionError> {
    match value {
        Value::Null => Ok(None),
        value => value
            .as_i64()
            .map(Some)
            .ok_or(HistoryProjectionError::InvalidField { index, field }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_cards::ProcessDisplayState;
    use crate::transcript::{TranscriptEntryKind, TranscriptRole};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn excerpt_adds_an_ellipsis_only_when_text_was_omitted() {
        let available = 4096 - "User: ".len();
        let mut transcript = SharedTranscript::default();
        let exact = "界".repeat(available);
        transcript.append_prompt(exact.clone());
        assert_eq!(
            latest_conversation_excerpt(&transcript),
            [format!("User: {exact}")]
        );
        transcript.append_prompt(format!("x{exact}"));
        assert_eq!(
            latest_conversation_excerpt(&transcript).last().unwrap(),
            &format!("User: …{}", "界".repeat(available - 1))
        );
    }

    fn message(role: &str, content: &str) -> Value {
        static NEXT_ENTRY_ID: AtomicUsize = AtomicUsize::new(0);
        let entry_id = NEXT_ENTRY_ID.fetch_add(1, Ordering::Relaxed);
        json!({
            "entry_id": format!("entry-{entry_id}"),
            "role": role,
            "content": content,
            "content_truncated": false,
            "tool_calls": [],
            "is_error": null,
            "tool_name": null,
            "tool_call_id": null,
            "tool_result": null,
        })
    }

    #[test]
    fn history_page_limit_is_inclusive() {
        let mut messages: Vec<_> = (0..500).map(|_| message("user", "hello")).collect();
        assert_eq!(
            project_rpc_messages(&messages).unwrap().entries().len(),
            500
        );
        assert_eq!(validate_history_page(&messages).unwrap().len(), 500);
        messages.push(message("user", "one too many"));
        assert!(matches!(
            validate_history_page(&messages),
            Err(HistoryProjectionError::TooManyMessages)
        ));
        assert!(matches!(
            project_rpc_messages(&messages),
            Err(HistoryProjectionError::TooManyMessages)
        ));
    }

    #[test]
    fn retained_snapshots_round_trip_defaults_and_nested_tool_arguments() {
        use wisp_protocol::events::wire::RpcMessageSnapshot;
        let mut call = message("assistant", "");
        call["tool_calls"] = json!([{
            "name": "test", "call_id": "call-1", "arguments_original_bytes": 15,
            "arguments": {"option": null}
        }]);
        call["tool_calls_original_count"] = json!(1);
        let mut result = message("tool", "done");
        result["tool_call_id"] = json!("call-1");
        result["tool_name"] = json!("test");
        result["auto_approved"] = json!(true);
        result["is_error"] = json!(false);
        result["tool_result"] = json!({"exit_code": 0, "duration_ms": 0});
        let mut full = Vec::new();
        let mut compact = Vec::new();
        for mut value in [message("user", "hello"), call, result] {
            value["parent_id"] = json!("parent");
            value["created_at"] = json!("2026-01-02T03:04:05Z");
            value["content_original_bytes"] = json!(value["content"].as_str().unwrap().len());
            let wire: RpcMessageSnapshot = serde_json::from_value(value).unwrap();
            let retained = history_snapshot(&wire, SnapshotScope::Full).unwrap();
            compact.push(history_snapshot(&wire, SnapshotScope::Transcript).unwrap());
            full.push(retained.clone());
            let restored: RpcMessageSnapshot = serde_json::from_value(retained).unwrap();
            assert_eq!(
                serde_json::to_value(restored).unwrap(),
                serde_json::to_value(wire).unwrap()
            );
        }
        assert!(compact[0].get("created_at").is_none());
        assert!(compact[1].get("parent_id").is_none());
        assert_eq!(compact[1]["tool_calls"], full[1]["tool_calls"]);
        assert_eq!(
            project_rpc_messages(&compact).unwrap(),
            project_rpc_messages(&full).unwrap()
        );
        assert_eq!(
            project_rpc_exact_tool_result(&compact[2..], full[2]["entry_id"].as_str().unwrap())
                .unwrap(),
            project_rpc_exact_tool_result(&full[2..], full[2]["entry_id"].as_str().unwrap())
                .unwrap()
        );
    }

    #[test]
    fn wake_prompt_labelled_on_reopen() {
        let mut wake = message("user", "");
        wake["process_wake"] = json!(true);
        let restored = project_rpc_messages(&[message("user", "run CI"), wake]).unwrap();

        let prompts: Vec<_> = restored
            .entries()
            .iter()
            .filter(|entry| entry.role == crate::transcript::TranscriptRole::User)
            .map(|entry| entry.display_content().to_owned())
            .collect();

        assert_eq!(
            prompts,
            [
                "run CI",
                crate::reducer::background_processes::WAKE_PROMPT_LABEL
            ]
        );
    }

    #[test]
    fn search_metadata_matches_live_and_hydrated_replies() {
        let search = json!({"action":"search", "query":"docs", "sources":[{"title":"Docs", "url":"https://example.com/docs"}]});
        let cost = json!({"estimated_usd":"0.02", "web_searches":1});
        let mut reply = message("assistant", "answer");
        reply["web_searches"] = json!([search.clone()]);
        reply["cost"] = cost;
        let cost_label = crate::web_search::message_cost(&reply);
        let restored = project_rpc_messages(&[reply]).unwrap();
        let mut live = SharedTranscript::default();
        live.begin_message(1);
        live.observe_search(1, crate::web_search::search(&search));
        live.append_message_delta(1, "ans");
        live.complete_message_with_cost(1, "answer".into(), cost_label);
        assert_eq!(
            live.entries()[0].searches(),
            restored.entries()[0].searches()
        );
        assert_eq!(live.entries()[0].cost(), restored.entries()[0].cost());
        assert_eq!(live.entries()[0].display_content(), "answer");
    }

    #[test]
    fn tool_reply_costs_match_live_and_hydrated_messages() {
        use crate::reducer::BackendEvent;

        for content in ["", "Checking the file."] {
            for (cost, expected_label) in [
                (Value::Null, None),
                (json!({"estimated_usd":"0.02"}), Some("cost $0.020")),
                (
                    json!({"estimated_usd":"0.02", "web_searches":1}),
                    Some("cost ≥$0.020"),
                ),
                (
                    json!({"estimated_usd":null, "unavailable_reason":"pricing_unavailable"}),
                    Some("cost unknown"),
                ),
                (
                    json!({"estimated_usd":null, "unavailable_reason":"usage_incomplete"}),
                    Some("cost unknown"),
                ),
                (
                    json!({"estimated_usd":null, "unavailable_reason":"estimation_failed"}),
                    Some("cost unknown"),
                ),
            ] {
                let mut reply = message("assistant", content);
                reply["cost"] = cost;
                reply["tool_calls"] =
                    json!([{"call_id":"read-1", "name":"read", "arguments":{"path":"README.md"}}]);
                let restored = project_rpc_messages(&[reply.clone()]).unwrap();

                reply["type"] = json!("message.completed");
                reply["turn"] = json!(1);
                let BackendEvent::MessageCompleted {
                    turn,
                    content,
                    cost,
                    ..
                } = BackendEvent::from_projection_value(&reply).unwrap()
                else {
                    panic!("expected a completed message");
                };
                let expected_label = if content.is_empty() && expected_label == Some("cost unknown")
                {
                    None
                } else {
                    expected_label
                };
                assert_eq!(
                    cost.as_ref().map(|cost| cost.label.as_str()),
                    expected_label
                );
                let mut live = SharedTranscript::default();
                live.begin_message(turn);
                live.complete_message_with_cost(turn, content.clone(), cost);
                let has_message = !content.is_empty() || expected_label.is_some();
                assert_eq!(live.entries().len(), usize::from(has_message));
                assert_eq!(restored.entries().len(), usize::from(has_message) + 1);
                assert!(restored.entries().last().unwrap().tool_card().is_some());
                if has_message {
                    assert_eq!(
                        live.entries()[0].display_content(),
                        restored.entries()[0].display_content()
                    );
                }
            }
        }
    }

    #[test]
    fn empty_searched_replies_match_live_before_tool_calls() {
        for with_tool in [false, true] {
            let search = json!({"action":"search", "query":"docs", "sources":[]});
            let mut reply = message("assistant", "");
            reply["web_searches"] = json!([search.clone()]);
            reply["cost"] = json!({"estimated_usd":null, "web_searches":1,
                "unavailable_reason":"pricing_unavailable"});
            if with_tool {
                reply["tool_calls"] =
                    json!([{"call_id":"read-1", "name":"read", "arguments":{"path":"README.md"}}]);
            }
            let cost_label = crate::web_search::message_cost(&reply);
            assert_eq!(cost_label.is_some(), !with_tool);
            let restored = project_rpc_messages(&[reply]).unwrap();
            let mut live = SharedTranscript::default();
            live.begin_message(1);
            live.observe_search(1, crate::web_search::search(&search));
            live.complete_message_with_cost(1, String::new(), cost_label);
            assert_eq!(
                live.entries()[0].display_content(),
                restored.entries()[0].display_content()
            );
            assert_eq!(
                live.entries()[0].searches(),
                restored.entries()[0].searches()
            );
            assert!(restored.entries()[0].content.is_empty());
            assert_eq!(
                restored.entries()[0].searches()[0].argument,
                "the web for “docs”"
            );
        }
    }

    #[test]
    fn history_restores_auto_approval_even_when_the_call_is_on_another_page() {
        for (name, arguments, note) in [
            ("write", json!({"path":"file.txt","content":"new"}), None),
            (
                "bash",
                json!({"command":"pytest tests -q"}),
                Some("Auto-approved: command review — requested tests"),
            ),
        ] {
            let mut result = message("tool", "done");
            result["tool_call_id"] = json!("automatic-call");
            result["tool_name"] = json!(name);
            result["auto_approved"] = json!(true);
            if let Some(note) = note {
                result["approval_note"] = json!(note);
            }
            result["tool_result"] = json!({"status": "done"});
            let mut restored = project_rpc_messages(&[result]).unwrap();
            let card = restored.entries()[0].tool_card().unwrap();
            assert!(card.auto_approved);
            assert_eq!(card.approval_note.as_deref(), note);
            assert_eq!(card.status, crate::tool_cards::ToolStatus::Done);
            let mut assistant = message("assistant", "");
            assistant["tool_calls"] = json!([{
                "call_id": "automatic-call", "name": name, "arguments": arguments,
            }]);
            let older = project_rpc_messages(&[assistant]).unwrap();
            assert!(restored.prepend_history_page(&older));
            let cards: Vec<_> = restored
                .entries()
                .iter()
                .filter_map(|entry| entry.tool_card())
                .collect();
            assert_eq!(cards.len(), 1);
            assert!(cards[0].auto_approved && cards[0].arguments_available);
            assert_eq!(cards[0].approval_note.as_deref(), note);
        }
    }

    #[test]
    fn reopened_writes_use_result_evidence() {
        for (metadata, verb) in [
            (json!({"created": true}), "Created"),
            (json!({"before_text":"old"}), "Edited"),
            (json!({"before_text":"new"}), "Wrote"),
            (json!({}), "Wrote"),
        ] {
            let mut call = message("assistant", "");
            call["tool_calls"] = json!([{"call_id":"w","name":"write","arguments":{"path":"file.txt","content":"new"}}]);
            let mut result = message("tool", "done");
            result["tool_call_id"] = json!("w");
            result["tool_name"] = json!("write");
            result["tool_result"] = metadata;
            let history = project_rpc_messages(&[call, result]).unwrap();
            let card = history
                .entries()
                .iter()
                .find_map(|entry| entry.tool_card())
                .unwrap();
            assert_eq!(card.action_verb(), verb);
        }
    }

    #[test]
    fn reopened_server_proposal_names_the_proposed_change() {
        let mut call = message("assistant", "");
        call["tool_calls"] = json!([{"call_id":"p","name":"propose_mcp_server_change","arguments":{"name":"linear","action":"disable"}}]);
        let mut result = message("tool", "confirmed");
        result["tool_call_id"] = json!("p");
        result["tool_name"] = json!("propose_mcp_server_change");
        result["tool_result"] = json!({"status":"done"});
        let history = project_rpc_messages(&[call, result]).unwrap();
        let card = history
            .entries()
            .iter()
            .find_map(|entry| entry.tool_card())
            .unwrap();
        assert_eq!(card.action_verb(), "Proposed");
        assert_eq!(card.action_line_arguments(), "disabling MCP server linear");
        assert!(card.action_arguments.contains("action=disable"));
    }

    #[test]
    fn history_restores_script_calls() {
        let mut result = message("tool", "12");
        let entry_id = result["entry_id"].as_str().unwrap().to_owned();
        result["tool_call_id"] = json!("script-1");
        result["tool_name"] = json!("codemode");
        // As a page carries them when its budget is short: no arguments, one omitted.
        result["tool_result"] = json!({
            "status": "done",
            "nested_calls": [
                {"call_id": "n1", "name": "read", "arguments": null, "is_error": false,
                 "started_at": "2026-01-02T03:04:05Z", "duration_ms": 3},
                {"call_id": "n2", "name": "grep", "arguments": null, "is_error": true,
                 "error": "invalid pattern", "started_at": "2026-01-02T03:04:05Z",
                 "duration_ms": 1},
            ],
            "nested_calls_omitted": 1,
        });

        let projected = project_rpc_exact_tool_result(&[result], &entry_id).unwrap();

        let tools: Vec<_> = projected
            .nested
            .calls
            .iter()
            .map(|call| call.tool.as_str())
            .collect();
        assert_eq!(tools, ["read", "grep"]);
        assert_eq!(projected.nested.omitted, 1);
        assert_eq!(
            projected.nested.calls[1].error.as_deref(),
            Some("invalid pattern")
        );
    }

    #[test]
    fn exact_tool_projection_rejects_the_wrong_persisted_entry() {
        let result = message("tool", "result");
        assert!(matches!(
            project_rpc_exact_tool_result(&[result], "other-entry"),
            Err(HistoryProjectionError::ExactEntryMismatch { .. })
        ));
    }

    #[test]
    fn exact_tool_projection_rejects_oversized_before_snapshots() {
        let oversized = "x".repeat(TOOL_OUTPUT_MAX_BYTES + 1);
        let mut result = message("tool", "wrote file");
        let entry_id = result["entry_id"].as_str().unwrap().to_owned();
        result["tool_call_id"] = json!("write-1");
        result["tool_name"] = json!("write");
        result["tool_result"] = json!({
            "before_text": oversized,
            "created": false,
            "truncated": false,
        });

        let projected = project_rpc_exact_tool_result(&[result], &entry_id).unwrap();

        assert!(projected.before_text.is_none());
        assert!(projected.truncated);
        let arguments = json!({"path": "large.txt", "content": "replacement"});
        let mut transcript = SharedTranscript::default();
        let target = transcript.observe_tool_call(ToolCallInput {
            call_id: projected.call_id.clone(),
            name: "write".into(),
            arguments: arguments.clone(),
            detail_source: project_tool_detail_source("write", arguments.as_object().unwrap()),
        });
        transcript.mark_history_entries(0, "call-entry");
        let mut bounded_page_result = projected.clone();
        bounded_page_result.before_text = None;
        transcript.observe_tool_result(bounded_page_result);
        transcript.add_history_origin(target, "result-entry");
        transcript.mark_history_result_projection(target, true);
        assert!(
            transcript
                .exact_historical_detail(target, &projected)
                .is_none()
        );
    }

    #[test]
    fn exact_tool_projection_rejects_locally_clipped_output() {
        let oversized = "x".repeat(TOOL_OUTPUT_MAX_BYTES + 1);
        let mut result = message("tool", &oversized);
        let entry_id = result["entry_id"].as_str().unwrap().to_owned();
        result["tool_call_id"] = json!("read-1");
        result["tool_name"] = json!("read");
        result["tool_result"] = json!({"truncated": false});

        let projected = project_rpc_exact_tool_result(&[result], &entry_id).unwrap();

        assert!(projected.output.contains(CONTENT_TRUNCATED_MARKER));
        assert_eq!(projected.output_source_lines, 2);
        assert!(projected.truncated);
        let arguments = json!({"path": "large.txt"});
        let mut transcript = SharedTranscript::default();
        let target = transcript.observe_tool_call(ToolCallInput {
            call_id: projected.call_id.clone(),
            name: "read".into(),
            arguments: arguments.clone(),
            detail_source: project_tool_detail_source("read", arguments.as_object().unwrap()),
        });
        transcript.mark_history_entries(0, "call-entry");
        transcript.observe_tool_result(projected.clone());
        transcript.add_history_origin(target, "result-entry");
        transcript.mark_history_result_projection(target, true);
        assert!(
            transcript
                .exact_historical_detail(target, &projected)
                .is_none()
        );
    }

    #[test]
    fn omits_system_marks_truncation_and_keeps_empty_assistant() {
        let mut system = message("system", "hidden");
        let mut assistant = message("assistant", "");
        assistant["content_truncated"] = json!(true);
        let empty = message("assistant", "");
        let transcript =
            project_rpc_messages(&[system.take(), message("user", "hello"), assistant, empty])
                .unwrap();
        assert_eq!(transcript.entries().len(), 3);
        assert_eq!(transcript.entries()[0].role, TranscriptRole::User);
        assert!(
            transcript.entries()[1]
                .content
                .contains(CONTENT_TRUNCATED_MARKER)
        );
        assert_eq!(transcript.entries()[2].content, EMPTY_ASSISTANT_MESSAGE);
    }

    #[test]
    fn conversation_history_preserves_large_and_multiline_messages() {
        let content = format!(
            "HEAD\n{}TAIL",
            "界".repeat(80_000) + &"\nline".repeat(1_000)
        );
        let transcript =
            project_rpc_messages(&[message("user", &content), message("assistant", &content)])
                .unwrap();
        assert_eq!(transcript.entries()[0].content, content);
        assert_eq!(transcript.entries()[1].content, content);
    }

    #[test]
    fn page_truncation_does_not_create_an_omission_marker() {
        let transcript = project_rpc_message_page(&[message("user", "retained")], true).unwrap();

        assert_eq!(transcript.entries().len(), 1);
        assert_eq!(transcript.entries()[0].role, TranscriptRole::User);
        assert_eq!(transcript.entries()[0].content, "retained");
    }

    #[test]
    fn resumed_tool_card_names_images() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] =
            json!([{"call_id": "one", "name": "read", "arguments": {"path": "shot.png"}}]);
        let mut result = message("tool", "Image file shot.png");
        result["tool_call_id"] = json!("one");
        result["tool_name"] = json!("read");
        result["images"] = json!([{"media_type": "image/jpeg", "sha256": "0".repeat(64),
                                   "byte_size": 10, "width": 640, "height": 480}]);

        let transcript = project_rpc_messages(&[assistant, result]).unwrap();

        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| entry.tool_card())
            .unwrap();
        assert_eq!(card.images, ["[image 640×480 jpeg]"]);
    }

    #[test]
    fn pairs_multiple_calls_and_settles_call_only_boundaries() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([
            {"call_id": "one", "name": "read", "arguments": {"path": "a"}},
            {"call_id": "two", "name": "read", "arguments": {"path": "b"}}
        ]);
        let mut result = message("tool", "contents");
        result["tool_call_id"] = json!("two");
        result["tool_name"] = json!("read");
        let transcript = project_rpc_messages(&[assistant, result]).unwrap();
        let cards = transcript
            .entries()
            .iter()
            .filter_map(|entry| entry.tool_card())
            .collect::<Vec<_>>();
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[1].status.as_str(), "done");
        assert_eq!(cards[0].status.as_str(), "cancelled");
    }

    #[test]
    fn replays_saved_proxy_target() {
        // A result saved with its target shows the tool the call ran; one saved before
        // the target was kept shows the call as the model made it.
        for (target, action) in [
            (
                json!("mcp__devhub__get_issue"),
                "MCP      devhub/get_issue  issue_id=412",
            ),
            (
                Value::Null,
                "mcp_call  arguments={1 fields} name=mcp__devhub__get_issue",
            ),
        ] {
            let mut assistant = message("assistant", "");
            assistant["tool_calls"] = json!([{
                "call_id": "issue",
                "name": "mcp_call",
                "arguments": {"name": "mcp__devhub__get_issue", "arguments": {"issue_id": 412}}
            }]);
            let mut result = message("tool", "Issue 412");
            result["tool_call_id"] = json!("issue");
            result["tool_name"] = json!("mcp_call");
            result["tool_result"] = json!({"status": "done", "target": target});
            let transcript = project_rpc_messages(&[assistant, result]).unwrap();
            let card = transcript.entries()[0].tool_card().unwrap();
            assert_eq!(card.status.as_str(), "done");
            assert_eq!(card.action(), action);
        }
    }

    #[test]
    fn replays_saved_proxy_target_with_friendly_mcp_label_and_exact_fallback() {
        for (target, inner_args, expected_verb, expected_subject, expected_friendly) in [
            (
                "mcp__linear__list_issues",
                json!({"query": "visual refresh"}),
                "Searched",
                "Linear issues for “visual refresh”",
                true,
            ),
            (
                "mcp__linear__save_issue",
                json!({"id": "HY-489"}),
                "Called",
                "HY-489",
                false,
            ),
        ] {
            let mut assistant = message("assistant", "");
            assistant["tool_calls"] = json!([{
                "call_id": "issue",
                "name": "mcp_call",
                "arguments": {"name": target, "arguments": inner_args}
            }]);
            let mut result = message("tool", "ok");
            result["tool_call_id"] = json!("issue");
            result["tool_name"] = json!("mcp_call");
            result["tool_result"] = json!({"status": "done", "target": target});
            let transcript = project_rpc_messages(&[assistant, result]).unwrap();
            let card = transcript.entries()[0].tool_card().unwrap();
            assert_eq!(card.has_friendly_action_label(), expected_friendly);
            assert_eq!(card.action_verb(), expected_verb);
            assert_eq!(card.action_line_arguments(), expected_subject);
        }
    }

    #[test]
    fn replays_saved_edit_lines() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([{
            "call_id": "edit",
            "name": "edit",
            "arguments": {"path": "/repo/a.txt", "edits": [{"oldText": "old\n", "newText": "new\n"}]}
        }]);
        let mut result = message("tool", "Applied 1 edit(s) to a.txt");
        result["tool_call_id"] = json!("edit");
        result["tool_name"] = json!("edit");
        result["tool_result"] =
            json!({"status": "done", "edit_locations": [{"old_line": 7, "new_line": 7}]});
        let transcript = project_rpc_messages(&[assistant, result]).unwrap();
        let card = transcript.entries()[0].tool_card().unwrap();
        let crate::tool_detail::DetailAvailability::LiveRetained(detail) = &card.structured_detail
        else {
            panic!("edit detail expected");
        };
        assert_eq!(detail.rows[0].text, "@@ edit 1 · line 7 @@");
        assert_eq!(detail.rows[1].old_line, Some(7));
    }

    #[test]
    fn adjacent_pages_reconcile_split_tool_lifecycles() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([{
            "call_id": "read-boundary",
            "name": "read",
            "arguments": {"path": "README.md"},
        }]);
        let mut result = message("tool", "alpha\nbeta\n");
        result["tool_call_id"] = json!("read-boundary");
        result["tool_name"] = json!("read");
        result["tool_result"] = json!({"summary": "read 2 lines from README.md"});
        let older = project_rpc_messages(&[assistant]).unwrap();
        let mut newer = project_rpc_messages(&[result]).unwrap();
        let mut appended = older.clone();

        assert!(appended.append_history_page(&newer));
        assert_eq!(
            appended
                .entries()
                .iter()
                .filter_map(|entry| entry.tool_card())
                .count(),
            1
        );
        assert!(newer.prepend_history_page(&older));

        let cards = newer
            .entries()
            .iter()
            .filter_map(|entry| entry.tool_card())
            .collect::<Vec<_>>();
        assert_eq!(cards.len(), 1);
        assert!(cards[0].arguments_available);
        assert_eq!(cards[0].status.as_str(), "done");
        assert!(cards[0].has_retained_detail());
    }

    #[test]
    fn adjacent_pages_reconcile_split_process_lifecycles() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([
            {
                "call_id": "poll-boundary-1",
                "name": "bash",
                "arguments": {"operation": "poll", "process_id": "process-1"},
            },
            {
                "call_id": "poll-boundary-2",
                "name": "bash",
                "arguments": {"operation": "poll", "process_id": "process-1"},
            }
        ]);
        let mut first_result = message(
            "tool",
            "Process process-1 is still running\nstdout:\nfirst output",
        );
        first_result["tool_call_id"] = json!("poll-boundary-1");
        first_result["tool_name"] = json!("bash");
        first_result["tool_result"] = json!({"status": "running"});
        let mut second_result = message(
            "tool",
            "Process process-1 is still running\nstdout:\nsecond output",
        );
        second_result["tool_call_id"] = json!("poll-boundary-2");
        second_result["tool_name"] = json!("bash");
        second_result["tool_result"] = json!({"status": "running"});
        let older = project_rpc_messages(&[assistant]).unwrap();
        let mut newer = project_rpc_messages(&[first_result, second_result]).unwrap();

        assert!(
            newer.prepend_history_page(&older),
            "older={:?} newer={:?}",
            older.entries(),
            newer.entries()
        );

        assert_eq!(newer.entries().len(), 1);
        let card = newer.entries()[0].process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::Running);
        let first = card.retained_output.text.find("first output").unwrap();
        let second = card.retained_output.text.find("second output").unwrap();
        assert!(first < second);
    }

    #[test]
    fn adjacent_pages_coalesce_completed_process_operations() {
        let mut older_call = message("assistant", "");
        older_call["tool_calls"] = json!([{
            "call_id": "poll-older",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-1"},
        }]);
        let mut older_result = message(
            "tool",
            "Process process-1 is still running\nstdout:\nolder output",
        );
        older_result["tool_call_id"] = json!("poll-older");
        older_result["tool_name"] = json!("bash");
        older_result["tool_result"] = json!({"status": "done"});
        let mut newer_call = message("assistant", "");
        newer_call["tool_calls"] = json!([{
            "call_id": "poll-newer",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-1"},
        }]);
        let mut newer_result = message(
            "tool",
            "Process process-1 completed with exit code 0\nstdout:\nnewer output",
        );
        newer_result["tool_call_id"] = json!("poll-newer");
        newer_result["tool_name"] = json!("bash");
        newer_result["tool_result"] = json!({"status": "done"});
        let older = project_rpc_messages(&[older_call, older_result]).unwrap();
        let newer = project_rpc_messages(&[newer_call, newer_result]).unwrap();
        let older_id = older.entries()[0].id;
        let newer_id = newer.entries()[0].id;
        let mut appended = older.clone();
        let mut prepended = newer.clone();

        assert!(appended.append_history_page(&newer));
        assert_eq!(appended.entries()[0].id, older_id);
        assert!(prepended.prepend_history_page(&older));
        assert_eq!(prepended.entries()[0].id, newer_id);

        for transcript in [&appended, &prepended] {
            assert_eq!(transcript.entries().len(), 1);
            let card = transcript.entries()[0].process_card().unwrap();
            assert_eq!(card.display_state, ProcessDisplayState::Completed);
            assert_eq!(card.call_count, 2);
            assert_eq!(card.poll_count, 2);
            let older_output = card.retained_output.text.find("older output").unwrap();
            let newer_output = card.retained_output.text.find("newer output").unwrap();
            assert!(older_output < newer_output);
        }
    }

    #[test]
    fn coalesced_process_preserves_newer_unresolved_operation_order() {
        let mut older_call = message("assistant", "");
        older_call["tool_calls"] = json!([{
            "call_id": "poll-complete",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-1"},
        }]);
        let mut older_result = message(
            "tool",
            "Process process-1 is still running\nstdout:\nolder output",
        );
        older_result["tool_call_id"] = json!("poll-complete");
        older_result["tool_name"] = json!("bash");
        older_result["tool_result"] = json!({"status": "done"});
        let mut unresolved = message("assistant", "");
        unresolved["tool_calls"] = json!([
            {
                "call_id": "poll-first",
                "name": "bash",
                "arguments": {"operation": "poll", "process_id": "process-1"},
            },
            {
                "call_id": "poll-second",
                "name": "bash",
                "arguments": {"operation": "poll", "process_id": "process-1"},
            }
        ]);
        let mut first_result = message(
            "tool",
            "Process process-1 is still running\nstdout:\nfirst result",
        );
        first_result["tool_call_id"] = json!("poll-first");
        first_result["tool_name"] = json!("bash");
        first_result["tool_result"] = json!({"status": "done"});
        let mut transcript = project_rpc_messages(&[older_call, older_result]).unwrap();
        let unresolved = project_rpc_messages(&[unresolved]).unwrap();
        let first_result = project_rpc_messages(&[first_result]).unwrap();

        assert!(transcript.append_history_page(&unresolved));
        assert!(transcript.append_history_page(&first_result));

        assert_eq!(transcript.entries().len(), 1);
        let card = transcript.entries()[0].process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::PollInterrupted);
        assert_eq!(card.call_count, 3);
        assert!(card.retained_output.text.contains("first result"));
    }

    #[test]
    fn delayed_older_process_result_cannot_regress_newer_state() {
        let mut older_call = message("assistant", "");
        older_call["tool_calls"] = json!([{
            "call_id": "poll-delayed",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-delayed"},
        }]);
        let mut newer_call = message("assistant", "");
        newer_call["tool_calls"] = json!([{
            "call_id": "poll-completed",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-delayed"},
        }]);
        let mut newer_result = message(
            "tool",
            "Process process-delayed completed with exit code 0\nstdout:\nnewer output",
        );
        newer_result["tool_call_id"] = json!("poll-completed");
        newer_result["tool_name"] = json!("bash");
        newer_result["tool_result"] = json!({"status": "done"});
        let mut delayed_result = message(
            "tool",
            "Process process-delayed is still running\nstdout:\nolder output",
        );
        delayed_result["tool_call_id"] = json!("poll-delayed");
        delayed_result["tool_name"] = json!("bash");
        delayed_result["tool_result"] = json!({"status": "done"});
        let older = project_rpc_messages(&[older_call]).unwrap();
        let mut transcript = project_rpc_messages(&[newer_call, newer_result]).unwrap();
        let delayed_result = project_rpc_messages(&[delayed_result]).unwrap();
        let survivor = transcript.entries()[0].id;

        assert!(transcript.prepend_history_page(&older));
        assert_eq!(transcript.entries()[0].id, survivor);
        assert_eq!(
            transcript.entries()[0]
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::Completed
        );
        assert!(transcript.append_history_page(&delayed_result));

        let card = transcript.entries()[0].process_card().unwrap();
        assert_eq!(transcript.entries()[0].id, survivor);
        assert_eq!(transcript.entries().len(), 1);
        assert_eq!(card.display_state, ProcessDisplayState::Completed);
        assert!(card.retained_output.text.contains("older output"));
    }

    #[test]
    fn older_process_history_merges_into_the_promoted_live_card() {
        let mut newer_call = message("assistant", "");
        newer_call["tool_calls"] = json!([{
            "call_id": "poll-newer-promoted",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-promoted"},
        }]);
        let mut newer_result = message(
            "tool",
            "Process process-promoted completed with exit code 0\nstdout:\nnewer history",
        );
        newer_result["tool_call_id"] = json!("poll-newer-promoted");
        newer_result["tool_name"] = json!("bash");
        newer_result["tool_result"] = json!({"status": "done"});
        let mut transcript = project_rpc_messages(&[newer_call, newer_result]).unwrap();
        let survivor = transcript.entries()[0].id;
        let live_arguments = json!({"operation": "poll", "process_id": "process-promoted"});
        let live_call = ToolCallInput {
            call_id: "poll-live-promoted".into(),
            name: "bash".into(),
            arguments: bounded_tool_arguments("bash", &live_arguments),
            detail_source: ToolDetailSource::None,
        };
        let live = transcript.observe_tool_call(live_call.clone());
        assert_eq!(live, survivor);
        assert!(transcript.has_unresolved_tool_call("poll-live-promoted"));

        let mut older_call = message("assistant", "");
        older_call["tool_calls"] = json!([{
            "call_id": "poll-older-promoted",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-promoted"},
        }]);
        let mut older_result = message(
            "tool",
            "Process process-promoted is still running\nstdout:\nolder history",
        );
        older_result["tool_call_id"] = json!("poll-older-promoted");
        older_result["tool_name"] = json!("bash");
        older_result["tool_result"] = json!({"status": "done"});
        let older = project_rpc_messages(&[older_call, older_result]).unwrap();
        let older_origins = older.represented_durable_entry_ids();
        assert!(transcript.prepend_history_page(&older));
        assert!(older_origins.is_subset(&transcript.represented_durable_entry_ids()));
        assert!(transcript.has_unresolved_tool_call("poll-live-promoted"));

        assert_eq!(transcript.entries().len(), 1);
        assert_eq!(transcript.entries()[0].id, survivor);
        let card = transcript.entries()[0].process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::Polling);
        assert_eq!(card.call_count, 3);
        let older_output = card.retained_output.text.find("older history").unwrap();
        let newer_output = card.retained_output.text.find("newer history").unwrap();
        assert!(older_output < newer_output);

        assert_eq!(transcript.observe_approval_requested(live_call), survivor);
        assert_eq!(
            transcript.entries()[0]
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::PollAwaitingApproval
        );
        assert_eq!(
            transcript.observe_approval_resolved("poll-live-promoted", true, None),
            Some(survivor)
        );

        let mut live_result = message(
            "tool",
            "Process process-promoted completed with exit code 0\nstdout:\nlive output",
        );
        live_result["tool_call_id"] = json!("poll-live-promoted");
        live_result["tool_name"] = json!("bash");
        live_result["tool_result"] = json!({"status": "done"});
        let mut live_result = tool_result(&live_result, 0).unwrap();
        live_result.call_id = "poll-live-promoted".into();
        let process_id = transcript.entries()[0]
            .process_card()
            .unwrap()
            .process_id
            .clone();
        live_result.process_id = Some(process_id.clone());
        project_historical_process_result(&mut live_result, &process_id);
        assert_eq!(transcript.observe_tool_result(live_result), survivor);
        let card = transcript.entries()[0].process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::Completed);
        assert!(card.retained_output.text.contains("live output"));
    }

    #[test]
    fn migrated_live_process_reconciles_a_delayed_historical_result() {
        let mut historical_call = message("assistant", "");
        historical_call["tool_calls"] = json!([{
            "call_id": "poll-delayed-live",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-delayed-live"},
        }]);
        let older = project_rpc_messages(&[historical_call]).unwrap();
        let mut transcript = SharedTranscript::default();
        transcript.append_prompt("newer history".into());
        transcript.mark_history_entries(0, "newer-history");
        assert!(transcript.prepend_history_page(&older));
        let survivor = transcript.entries()[0].id;

        let live_arguments = json!({"operation": "poll", "process_id": "process-delayed-live"});
        let live = transcript.observe_tool_call(ToolCallInput {
            call_id: "poll-current-live".into(),
            name: "bash".into(),
            arguments: bounded_tool_arguments("bash", &live_arguments),
            detail_source: ToolDetailSource::None,
        });
        assert_eq!(live, survivor);
        assert_eq!(transcript.entries().last().unwrap().id, survivor);

        let mut delayed_result = message(
            "tool",
            "Process process-delayed-live completed with exit code 0\nstdout:\ndelayed output",
        );
        delayed_result["tool_call_id"] = json!("poll-delayed-live");
        delayed_result["tool_name"] = json!("bash");
        delayed_result["tool_result"] = json!({"status": "done"});
        let delayed = project_rpc_messages(&[delayed_result]).unwrap();
        assert!(transcript.append_history_page(&delayed));

        let card = transcript.entries().last().unwrap().process_card().unwrap();
        assert_eq!(transcript.entries().len(), 2);
        assert_eq!(transcript.entries().last().unwrap().id, survivor);
        assert_eq!(card.display_state, ProcessDisplayState::Polling);
        assert!(card.retained_output.text.contains("delayed output"));
    }

    #[test]
    fn appended_process_history_reuses_the_survivor_for_live_updates() {
        let mut older_call = message("assistant", "");
        older_call["tool_calls"] = json!([{
            "call_id": "poll-older-live",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-live"},
        }]);
        let mut older_result = message(
            "tool",
            "Process process-live is still running\nstdout:\nolder output",
        );
        older_result["tool_call_id"] = json!("poll-older-live");
        older_result["tool_name"] = json!("bash");
        older_result["tool_result"] = json!({"status": "done"});
        let older =
            project_rpc_message_page_with_origins(&[older_call, older_result], false).unwrap();
        let mut transcript = SharedTranscript::default();
        transcript.append_prompt("newest".into());
        transcript.mark_history_entries(0, "newest-entry");
        assert!(transcript.prepend_history_page(&older.transcript));
        let survivor = transcript.entries()[0].id;
        let mut retained_order = older.durable_entry_ids;
        retained_order.push("newest-entry".into());
        assert_eq!(
            transcript.retain_historical_entries_in_order(2, true, &retained_order),
            Some(vec!["newest-entry".into()])
        );

        let mut newer_call = message("assistant", "");
        newer_call["tool_calls"] = json!([
            {
                "call_id": "poll-newer-live-1",
                "name": "bash",
                "arguments": {"operation": "poll", "process_id": "process-live"},
            },
            {
                "call_id": "poll-newer-live-2",
                "name": "bash",
                "arguments": {"operation": "poll", "process_id": "process-live"},
            }
        ]);
        let mut newer_result = message(
            "tool",
            "Process process-live is still running\nstdout:\nnewer output",
        );
        newer_result["tool_call_id"] = json!("poll-newer-live-1");
        newer_result["tool_name"] = json!("bash");
        newer_result["tool_result"] = json!({"status": "done"});
        let mut newest_result = message(
            "tool",
            "Process process-live completed with exit code 0\nstdout:\nnewest output",
        );
        newest_result["tool_call_id"] = json!("poll-newer-live-2");
        newest_result["tool_name"] = json!("bash");
        newest_result["tool_result"] = json!({"status": "done"});
        let newer = project_rpc_messages(&[newer_call, newer_result, newest_result]).unwrap();
        assert!(transcript.append_history_page(&newer));
        assert_eq!(transcript.entries()[0].id, survivor);

        let live_arguments = json!({"operation": "poll", "process_id": "process-live"});
        let live = transcript.observe_tool_call(ToolCallInput {
            call_id: "poll-live".into(),
            name: "bash".into(),
            arguments: bounded_tool_arguments("bash", &live_arguments),
            detail_source: ToolDetailSource::None,
        });

        assert_eq!(live, survivor);
        assert_eq!(transcript.entries().len(), 1);
        let card = transcript.entries()[0].process_card().unwrap();
        assert_eq!(card.call_count, 4);
        assert_eq!(card.display_state, ProcessDisplayState::Polling);
    }

    #[test]
    fn merged_unresolved_history_advances_the_live_sequence() {
        let mut older_call = message("assistant", "");
        older_call["tool_calls"] = json!([{
            "call_id": "poll-sequence-older",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-sequence"},
        }]);
        let mut older_result = message(
            "tool",
            "Process process-sequence is still running\nstdout:\nolder output",
        );
        older_result["tool_call_id"] = json!("poll-sequence-older");
        older_result["tool_name"] = json!("bash");
        older_result["tool_result"] = json!({"status": "done"});
        let mut transcript = project_rpc_messages(&[older_call, older_result]).unwrap();

        let mut newer_calls = message("assistant", "");
        newer_calls["tool_calls"] = json!([
            {
                "call_id": "poll-sequence-newer-1",
                "name": "bash",
                "arguments": {"operation": "poll", "process_id": "process-sequence"},
            },
            {
                "call_id": "poll-sequence-newer-2",
                "name": "bash",
                "arguments": {"operation": "poll", "process_id": "process-sequence"},
            }
        ]);
        let newer = project_rpc_messages(&[newer_calls]).unwrap();
        assert!(transcript.append_history_page(&newer));
        let survivor = transcript.entries()[0].id;

        let live_arguments = json!({"operation": "poll", "process_id": "process-sequence"});
        let live = transcript.observe_tool_call(ToolCallInput {
            call_id: "poll-sequence-live".into(),
            name: "bash".into(),
            arguments: bounded_tool_arguments("bash", &live_arguments),
            detail_source: ToolDetailSource::None,
        });

        assert_eq!(live, survivor);
        assert_eq!(transcript.entries().len(), 1);
        let card = transcript.entries()[0].process_card().unwrap();
        assert_eq!(card.call_count, 4);
        assert_eq!(card.display_state, ProcessDisplayState::Polling);
    }

    #[test]
    fn adjacent_pages_preserve_denied_process_states() {
        for (operation, expected) in [
            ("poll", ProcessDisplayState::PollDenied),
            ("cancel", ProcessDisplayState::CancelDenied),
        ] {
            let call_id = format!("{operation}-denied-boundary");
            let mut assistant = message("assistant", "");
            assistant["tool_calls"] = json!([{
                "call_id": call_id,
                "name": "bash",
                "arguments": {"operation": operation, "process_id": "process-1"},
            }]);
            let mut result = message("tool", "denied");
            result["tool_call_id"] = json!(call_id);
            result["tool_name"] = json!("bash");
            result["tool_result"] = json!({"status": "denied"});
            let older = project_rpc_messages(&[assistant]).unwrap();
            let mut newer = project_rpc_messages(&[result]).unwrap();

            assert!(newer.prepend_history_page(&older));

            assert_eq!(newer.entries().len(), 1);
            assert_eq!(
                newer.entries()[0].process_card().unwrap().display_state,
                expected
            );
        }
    }

    #[test]
    fn keeps_result_only_boundaries_and_skill_fallbacks() {
        let mut user = message("user", "expanded provider prompt");
        user["skill_invocation"] = json!({
            "name": "dsa", "request": "  explain   heap ",
            "request_truncated": true, "instructions_truncated": true
        });
        let mut result = message("tool", "late result");
        result["tool_call_id"] = json!("missing");
        result["tool_name"] = json!("read");
        let transcript = project_rpc_messages(&[user, result]).unwrap();
        assert!(
            transcript.entries()[0]
                .content
                .contains("skill /skill:dsa explain heap")
        );

        let mut cmd_user = message("user", "expanded plugin command");
        cmd_user["skill_invocation"] = json!({
            "name": "pack:review",
            "original_content": "/pack:review foo.rs",
            "request": "foo.rs",
            "request_truncated": false,
            "instructions_truncated": false
        });
        let cmd_transcript = project_rpc_messages(&[cmd_user]).unwrap();
        assert_eq!(
            cmd_transcript.entries()[0].content,
            "command /pack:review foo.rs"
        );
        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| match &entry.kind {
                TranscriptEntryKind::Tool(card) => Some(card),
                TranscriptEntryKind::Message | TranscriptEntryKind::Process(_) => None,
            })
            .unwrap();
        assert!(!card.arguments_available);
        assert_eq!(card.status.as_str(), "done");
    }

    fn finished_run() -> Value {
        json!({"type": "agent.completed", "session_id": "s", "turns": 2,
            "outcome": "completed", "duration_ms": 401_000, "tool_calls": 14,
            "output_tokens": 3_100, "model_ms": 100_000,
            "mode": "build", "model": "gpt-6-astra", "effort": "high"})
    }

    #[test]
    fn reopened_run_keeps_summary() {
        let mut reply = message("assistant", "Pushed.");
        reply["run_completed"] = finished_run();
        let restored = project_rpc_messages(&[message("user", "push it"), reply]).unwrap();
        let line = "Build · gpt-6-astra · high · 6m 41s · 14 tools · 31 tok/s";
        assert_eq!(restored.entries()[1].run_summary(), Some(line));
        // The live run builds its line from the same totals.
        let crate::reducer::BackendEvent::RunCompleted(live) =
            crate::reducer::BackendEvent::from_projection_value(&finished_run()).unwrap()
        else {
            panic!("expected a finished run");
        };
        assert_eq!(live.summary_line(true), line);
    }

    #[test]
    fn reopened_move_keeps_divider() {
        let mut reply = message("assistant", "Pushed.");
        reply["run_completed"] = finished_run();
        reply["moved_to"] = json!("/work/app");
        let mut prompt = message("user", "next");
        prompt["moved_to"] = json!("/work/ignored");
        let restored = project_rpc_messages(&[message("user", "push it"), reply, prompt]).unwrap();
        // The divider sits on the entry the live move chose; none splits a prompt.
        let mut live = crate::transcript::Transcript::default();
        live.append_prompt("push it".into());
        live.complete_message(1, "Pushed.".into());
        live.attach_directory_change(Some("/work".into()), "/work/app".into());
        let moves = |transcript: &crate::transcript::Transcript| {
            transcript
                .entries()
                .iter()
                .map(|entry| entry.moved_to().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        assert_eq!(moves(&restored)[..2], moves(&live)[..]);
        assert_eq!(moves(&restored), [None, Some("/work/app".into()), None]);
    }

    /// The totals line of [`finished_run`] without its settings.
    const RUN_STATS: &str = "6m 41s · 14 tools · 31 tok/s";

    /// A prompt and the reply that closed its run on `model`.
    fn finished_turn(prompt: &str, model: &str) -> [Value; 2] {
        let mut run = finished_run();
        run["model"] = json!(model);
        let mut reply = message("assistant", "Done.");
        reply["run_completed"] = run;
        [message("user", prompt), reply]
    }

    fn summaries(transcript: &crate::transcript::Transcript) -> Vec<&str> {
        transcript
            .entries()
            .iter()
            .filter_map(|entry| entry.run_summary())
            .collect()
    }

    #[test]
    fn summaries_name_switches_only() {
        let mut turns = [
            finished_turn("a", "gpt-6-astra"),
            finished_turn("b", "gpt-6-astra"),
            finished_turn("c", "gpt-6-mini"),
            finished_turn("d", "gpt-6-mini"),
            finished_turn("e", "gpt-6-mini"),
        ]
        .concat();
        // Effort alone switches on the last turn.
        turns[9]["run_completed"]["effort"] = json!("low");
        let restored = project_rpc_messages(&turns).unwrap();
        // Each row compares with the one before it, not with the first.
        assert_eq!(
            summaries(&restored),
            [
                format!("Build · gpt-6-astra · high · {RUN_STATS}"),
                RUN_STATS.to_owned(),
                format!("Build · gpt-6-mini · high · {RUN_STATS}"),
                RUN_STATS.to_owned(),
                format!("Build · gpt-6-mini · low · {RUN_STATS}"),
            ]
        );
    }

    #[test]
    fn older_page_trims_first_summary() {
        let older = project_rpc_messages(&finished_turn("a", "gpt-6-astra")).unwrap();
        let mut newer = project_rpc_messages(
            &[
                finished_turn("b", "gpt-6-astra"),
                finished_turn("c", "gpt-6-astra"),
            ]
            .concat(),
        )
        .unwrap();
        let revisions = |transcript: &crate::transcript::Transcript| {
            transcript
                .entries()
                .iter()
                .filter(|entry| entry.run_summary().is_some())
                .map(|entry| entry.revision())
                .collect::<Vec<_>>()
        };
        let before = revisions(&newer);
        assert!(newer.prepend_history_page(&older));
        let named = format!("Build · gpt-6-astra · high · {RUN_STATS}");
        assert_eq!(summaries(&newer), [named.as_str(), RUN_STATS, RUN_STATS]);
        // Only the newer page's first row changed, so only its cached layout rebuilds.
        let after = revisions(&newer);
        assert_ne!(after[1], before[0]);
        assert_eq!(after[2], before[1]);

        // An older page on another model leaves the newer page's rows as they were.
        let older = project_rpc_messages(&finished_turn("a", "gpt-6-mini")).unwrap();
        let mut newer = project_rpc_messages(&finished_turn("b", "gpt-6-astra")).unwrap();
        let before = revisions(&newer);
        assert!(newer.prepend_history_page(&older));
        assert_eq!(summaries(&newer)[1], named);
        assert_eq!(revisions(&newer)[1], before[0]);
    }

    #[test]
    fn bare_summary_keeps_settings() {
        let totals = crate::transcript::RunTotals {
            outcome: "completed".into(),
            model: Some("gpt-6-astra".into()),
            ..Default::default()
        };
        assert_eq!(totals.summary_line(false), "gpt-6-astra");
    }

    #[test]
    fn card_closes_reopened_run() {
        let mut call = message("assistant", "");
        call["tool_calls"] = json!([{"call_id": "c1", "name": "bash",
            "arguments": {"command": "ls"}, "arguments_original_bytes": 15}]);
        let mut result = message("tool", "done");
        result["tool_call_id"] = json!("c1");
        result["tool_name"] = json!("bash");
        result["run_completed"] = finished_run();
        let restored = project_rpc_messages(&[message("user", "list"), call, result]).unwrap();
        let card = restored.entries().last().unwrap();
        assert!(card.tool_card().is_some());
        assert!(card.run_summary().is_some());
    }

    #[test]
    fn older_pages_have_no_summary() {
        let restored =
            project_rpc_messages(&[message("user", "hi"), message("assistant", "hello")]).unwrap();
        assert!(
            restored
                .entries()
                .iter()
                .all(|entry| entry.run_summary().is_none())
        );
    }

    #[test]
    fn history_keeps_tool_duration() {
        let mut result = message("tool", "done");
        result["tool_call_id"] = json!("timed");
        result["tool_name"] = json!("bash");
        result["tool_result"] = json!({"status": "done", "duration_ms": 252_000});
        result["created_at"] = json!("2026-01-02T03:08:17Z");
        let transcript = project_rpc_messages(&[result]).unwrap();
        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| match &entry.kind {
                TranscriptEntryKind::Tool(card) => Some(card),
                TranscriptEntryKind::Message | TranscriptEntryKind::Process(_) => None,
            })
            .unwrap();
        assert_eq!(card.duration_ms, Some(252_000));
        assert_eq!(card.duration_label().as_deref(), Some("4m 12s"));
        // The result was saved as the call ended, so it started that long before.
        assert_eq!(
            card.started_at_ms,
            crate::tool_cards::timestamp_ms("2026-01-02T03:04:05Z")
        );
    }

    #[test]
    fn process_header_cannot_overwrite_an_explicit_exit() {
        for suffix in ["", "\nstdout:\ntext", "\n[No matches.]"] {
            let mut row = message(
                "tool",
                &format!("Process p completed with exit code 0{suffix}"),
            );
            row["tool_name"] = json!("bash");
            row["tool_call_id"] = json!("poll");
            row["is_error"] = json!(false);
            row["tool_result"] = json!({"status":"error","exit_code":1,"summary":"No matches"});
            let mut input = tool_result(&row, 0).unwrap();
            project_historical_process_result(&mut input, "p");
            assert_eq!(input.exit_code, Some(1));
            assert!(input.process_state.is_none());
        }
    }

    #[test]
    fn history_preserves_nonzero_shell_notes() {
        for managed in [false, true] {
            let mut call = message("assistant", "");
            let args = if managed {
                json!({"operation":"poll","process_id":"process-1"})
            } else {
                json!({"command":"grep x f"})
            };
            call["tool_calls"] = json!([{"call_id":"shell","name":"bash","arguments":args}]);
            let mut result = message(
                "tool",
                if managed {
                    "Process process-1 completed with exit code 1\n[No matches.]"
                } else {
                    "Command exited with code 1"
                },
            );
            result["tool_call_id"] = json!("shell");
            result["tool_name"] = json!("bash");
            result["is_error"] = json!(false);
            result["tool_result"] = json!({"status":"error","exit_code":1,"summary":"No matches"});
            let transcript = project_rpc_messages(&[call, result]).unwrap();
            let row = &transcript.entries()[0];
            if managed {
                let card = row.process_card().unwrap();
                assert_eq!(card.exit_code, Some(1));
                assert_eq!(card.status_note(), Some("no matches"));
            } else {
                assert_eq!(
                    row.tool_card().unwrap().status_note(),
                    Some("no matches · exit 1")
                );
            }
        }
    }

    #[test]
    fn history_keeps_process_elapsed() {
        let mut call = message("assistant", "");
        call["tool_calls"] = json!([{
            "call_id": "poll-1",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-1"},
        }]);
        let mut result = message("tool", "Process process-1 completed with exit code 2");
        result["tool_call_id"] = json!("poll-1");
        result["tool_name"] = json!("bash");
        result["tool_result"] = json!({
            "status": "error",
            "process_started_at": "2026-01-02T03:04:05Z",
            "process_ended_at": "2026-01-02T03:08:17Z",
        });
        let transcript = project_rpc_messages(&[call, result]).unwrap();
        let card = transcript.entries()[0].process_card().unwrap();
        assert_eq!(card.exit_code, Some(2));
        assert_eq!(card.elapsed_label().as_deref(), Some("4m 12s"));
    }

    #[test]
    fn incomplete_arguments_disable_structured_history_detail() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([{
            "call_id": "write-1",
            "name": "write",
            "arguments": {"path": "file.txt", "content": "partial"},
            "arguments_truncated": true,
            "parse_error": null,
        }]);
        let mut result = message("tool", "ok");
        result["tool_call_id"] = json!("write-1");
        result["tool_name"] = json!("write");

        let transcript = project_rpc_messages(&[assistant, result]).unwrap();
        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| entry.tool_card())
            .unwrap();
        assert!(matches!(
            card.structured_detail,
            crate::tool_detail::DetailAvailability::Unavailable(
                DetailUnavailableReason::MalformedSource
            )
        ));
    }

    #[test]
    fn exact_detail_requires_backend_projection_truncation() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([{
            "call_id": "read-1",
            "name": "read",
            "arguments": {"path": "large.txt"},
        }]);
        let mut tool_truncated = message("tool", "partial");
        tool_truncated["tool_call_id"] = json!("read-1");
        tool_truncated["tool_name"] = json!("read");
        tool_truncated["tool_result"] = json!({"truncated": true});

        let transcript = project_rpc_messages(&[assistant.clone(), tool_truncated]).unwrap();
        let target = transcript
            .entries()
            .iter()
            .find(|entry| entry.tool_card().is_some())
            .unwrap()
            .id;
        assert_eq!(transcript.exact_historical_detail_target(target), None);

        let mut projection_truncated = message("tool", "partial");
        projection_truncated["tool_call_id"] = json!("read-1");
        projection_truncated["tool_name"] = json!("read");
        projection_truncated["content_truncated"] = json!(true);
        let transcript = project_rpc_messages(&[assistant, projection_truncated]).unwrap();
        let target = transcript
            .entries()
            .iter()
            .find(|entry| entry.tool_card().is_some())
            .unwrap()
            .id;
        assert_eq!(
            transcript.exact_historical_detail_target(target),
            Some(target)
        );
    }

    #[test]
    fn result_only_boundaries_cannot_collide_and_preserve_denial_and_source_counts() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([{
            "call_id": "history-result-boundary-1",
            "name": "read",
            "arguments": {"path": "real.txt"},
        }]);
        let mut result = message("tool", "denied");
        result["tool_name"] = json!("read");
        result["tool_result"] = json!({"status": "denied"});
        let mut large_result = message("tool", "retained head");
        large_result["tool_name"] = json!("read");
        large_result["tool_result"] = json!({"status": "done"});
        large_result["content_original_bytes"] = json!(u64::MAX);

        let transcript = project_rpc_messages(&[assistant, result, large_result]).unwrap();
        let cards = transcript
            .entries()
            .iter()
            .filter_map(|entry| entry.tool_card())
            .collect::<Vec<_>>();
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0].status.as_str(), "cancelled");
        assert_eq!(cards[1].status.as_str(), "denied");
        assert_eq!(cards[2].status.as_str(), "done");
        assert_eq!(cards[2].retained_output.source_bytes, u64::MAX);
    }

    #[test]
    fn retains_process_identity_for_historical_poll_and_cancel_results() {
        let mut poll = message("assistant", "");
        poll["tool_calls"] = json!([
            {"call_id": "poll", "name": "bash", "arguments": {"operation": "poll", "process_id": "process-1"}}
        ]);
        let mut poll_result = message("tool", "still running");
        poll_result["tool_call_id"] = json!("poll");
        poll_result["tool_name"] = json!("bash");
        poll_result["tool_result"] = json!({"status": "running"});
        let mut cancel = message("assistant", "");
        cancel["tool_calls"] = json!([
            {"call_id": "cancel", "name": "bash", "arguments": {"operation": "cancel", "process_id": "process-1"}}
        ]);
        let mut cancel_result = message("tool", "Process process-1 cancelled");
        cancel_result["tool_call_id"] = json!("cancel");
        cancel_result["tool_name"] = json!("bash");
        cancel_result["tool_result"] = json!({"status": "cancelled"});

        let transcript = project_rpc_messages(&[poll, poll_result, cancel, cancel_result]).unwrap();
        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| entry.process_card())
            .unwrap();
        assert_eq!(card.process_id, bounded_identity("process-1"));
        assert_eq!(card.call_count, 2);
        assert_eq!(card.poll_count, 1);
        assert_eq!(card.display_state.status().as_str(), "cancelled");
    }

    #[test]
    fn repeated_running_polls_remain_complete_historical_page_entries() {
        let mut messages = Vec::new();
        for index in 0..40 {
            let call_id = format!("poll-{index}");
            let mut poll = message("assistant", "");
            poll["tool_calls"] = json!([{
                "call_id": call_id,
                "name": "bash",
                "arguments": {"operation": "poll", "process_id": "process-running"},
            }]);
            let mut result = message(
                "tool",
                "Process process-running is still running\nstdout:\nprogress",
            );
            result["tool_call_id"] = json!(call_id);
            result["tool_name"] = json!("bash");
            result["tool_result"] = json!({"status": "done"});
            messages.extend([poll, result]);
        }

        let page = project_rpc_messages(&messages).unwrap();

        assert!(
            page.entries()
                .iter()
                .all(|entry| entry.state == crate::transcript::TranscriptEntryState::Complete)
        );
        assert_eq!(page.entries().len(), 1);
        assert_eq!(page.entries()[0].process_card().unwrap().poll_count, 40);

        let mut current = project_rpc_messages(&[message("user", "current")]).unwrap();
        assert!(current.prepend_history_page(&page));
    }

    #[test]
    fn successful_process_envelopes_restore_state_and_streams() {
        let mut first_poll = message("assistant", "");
        first_poll["tool_calls"] = json!([{
            "call_id": "poll-running",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-success"},
        }]);
        let mut running = message(
            "tool",
            "Process process-success is still running\nstdout:\nfirst chunk",
        );
        running["tool_call_id"] = json!("poll-running");
        running["tool_name"] = json!("bash");
        running["tool_result"] = json!({"status": "done"});
        let mut second_poll = message("assistant", "");
        second_poll["tool_calls"] = json!([{
            "call_id": "poll-completed",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-success"},
        }]);
        let mut completed = message(
            "tool",
            "Process process-success completed with exit code 0\nstdout:\nlast chunk\nstderr:\nwarning",
        );
        completed["tool_call_id"] = json!("poll-completed");
        completed["tool_name"] = json!("bash");
        completed["tool_result"] = json!({"status": "done"});

        let transcript =
            project_rpc_messages(&[first_poll, running, second_poll, completed]).unwrap();
        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| entry.process_card())
            .unwrap();
        assert_eq!(
            card.display_state,
            crate::tool_cards::ProcessDisplayState::Completed
        );
        assert!(card.retained_output.text.contains("stdout:\nfirst chunk"));
        assert!(card.retained_output.text.contains("last chunk"));
        assert!(card.retained_output.text.contains("stderr:\nwarning"));
    }

    #[test]
    fn cancelled_process_envelopes_restore_streams() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([{
            "call_id": "cancel-result",
            "name": "bash",
            "arguments": {"operation": "cancel", "process_id": "process-cancelled"},
        }]);
        let mut result = message(
            "tool",
            "Process process-cancelled cancelled\nstderr:\nterminated cleanly",
        );
        result["tool_call_id"] = json!("cancel-result");
        result["tool_name"] = json!("bash");
        result["tool_result"] = json!({"status": "cancelled"});

        let transcript = project_rpc_messages(&[assistant, result]).unwrap();
        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| entry.process_card())
            .unwrap();
        assert_eq!(
            card.display_state,
            crate::tool_cards::ProcessDisplayState::Cancelled
        );
        assert!(
            card.retained_output
                .text
                .contains("stderr:\nterminated cleanly")
        );
    }

    #[test]
    fn mismatched_cancelled_envelopes_fall_back_without_guessing_state() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([{
            "call_id": "cancel-mismatch",
            "name": "bash",
            "arguments": {"operation": "cancel", "process_id": "process-expected"},
        }]);
        let mut result = message(
            "tool",
            "Process process-foreign cancelled\nstderr:\nforeign diagnostic",
        );
        result["tool_call_id"] = json!("cancel-mismatch");
        result["tool_name"] = json!("bash");
        result["tool_result"] = json!({"status": "cancelled"});

        let transcript = project_rpc_messages(&[assistant, result]).unwrap();
        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| entry.process_card())
            .unwrap();
        assert_eq!(
            card.display_state,
            crate::tool_cards::ProcessDisplayState::Observed
        );
        assert!(
            card.retained_output
                .text
                .contains("Process process-foreign cancelled")
        );
        assert!(card.retained_output.text.contains("foreign diagnostic"));
    }

    #[test]
    fn denied_process_results_preserve_the_matching_call_identity() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([{
            "call_id": "poll-denied",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-denied"},
        }]);
        let mut result = message("tool", "denied");
        result["tool_call_id"] = json!("poll-denied");
        result["tool_name"] = json!("bash");
        result["tool_result"] = json!({"status": "denied"});

        let transcript = project_rpc_messages(&[assistant, result]).unwrap();
        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| entry.process_card())
            .unwrap();
        assert_eq!(card.process_id, bounded_identity("process-denied"));
        assert_eq!(card.call_count, 1);
        assert_eq!(
            card.display_state,
            crate::tool_cards::ProcessDisplayState::PollDenied
        );
    }

    #[test]
    fn interrupted_process_results_project_as_cancelled() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = json!([{
            "call_id": "poll-interrupted",
            "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-interrupted"},
        }]);
        let mut result = message("tool", INTERRUPTED_TOOL_RESULT_TEXT);
        result["tool_call_id"] = json!("poll-interrupted");
        result["tool_name"] = json!("bash");
        result["is_error"] = json!(true);
        result["tool_result"] = json!({"status": "cancelled"});

        let transcript = project_rpc_messages(&[assistant, result]).unwrap();
        let card = transcript
            .entries()
            .iter()
            .find_map(|entry| entry.process_card())
            .unwrap();
        assert_eq!(card.process_id, bounded_identity("process-interrupted"));
        assert_eq!(card.display_state.status().as_str(), "cancelled");
    }

    #[test]
    fn projects_every_tool_call_in_a_large_message() {
        let mut assistant = message("assistant", "");
        assistant["tool_calls"] = Value::Array(
            (0..129)
                .map(|index| {
                    json!({
                        "call_id": format!("call-{index}"),
                        "name": "read",
                        "arguments": {"path": format!("file-{index}")},
                    })
                })
                .collect(),
        );

        let transcript = project_rpc_messages(&[assistant]).unwrap();
        assert_eq!(transcript.entries().len(), 129);
    }
}
