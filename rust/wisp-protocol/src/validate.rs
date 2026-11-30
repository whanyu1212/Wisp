//! Pure typed Rust schema bounds and cross-field invariant validation.

use std::collections::BTreeSet;

use crate::{ProtocolDecodeError, commands, events, handshake_request, handshake_response};

const MAX_CAPABILITIES: usize = 128;
const MAX_FRAME_BYTES: u64 = 67_108_864;
const MAX_JS_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

fn invariant_err(detail: &str) -> ProtocolDecodeError {
    ProtocolDecodeError(detail.to_owned())
}

fn check(condition: bool, detail: &str) -> Result<(), ProtocolDecodeError> {
    if condition {
        Ok(())
    } else {
        Err(invariant_err(detail))
    }
}

fn all_unique<'a>(items: impl IntoIterator<Item = &'a str>) -> bool {
    let mut seen = BTreeSet::new();
    items.into_iter().all(|item| seen.insert(item))
}

pub(crate) fn validate_handshake_request(
    req: &handshake_request::generated::RpcHandshakeRequest,
) -> Result<(), ProtocolDecodeError> {
    check(
        req.type_ == "rpc.handshake.request",
        "RPC value violates the canonical schema",
    )?;
    check(
        req.supported_capabilities.len() <= MAX_CAPABILITIES
            && req.required_capabilities.len() <= MAX_CAPABILITIES,
        "RPC value violates the canonical schema",
    )?;
    check(
        all_unique(req.supported_capabilities.iter().map(|c| c.as_str()))
            && all_unique(req.required_capabilities.iter().map(|c| c.as_str())),
        "RPC value violates the canonical schema",
    )?;
    check(
        req.required_capabilities
            .iter()
            .all(|req_cap| req.supported_capabilities.contains(req_cap)),
        "RPC value violates a canonical cross-field invariant",
    )
}

pub(crate) fn validate_handshake_response(
    resp: &handshake_response::generated::RpcHandshakeResponse,
) -> Result<(), ProtocolDecodeError> {
    use handshake_response::generated::RpcHandshakeResponse as Resp;
    match resp {
        Resp::Accepted(accepted) => {
            check(
                accepted.capabilities.len() <= MAX_CAPABILITIES
                    && all_unique(accepted.capabilities.iter().map(|c| c.as_str())),
                "RPC value violates the canonical schema",
            )?;
            check(
                accepted.limits.max_client_frame_bytes.get() <= MAX_FRAME_BYTES
                    && accepted.limits.max_server_frame_bytes.get() <= MAX_FRAME_BYTES,
                "RPC value violates the canonical schema",
            )
        }
        Resp::Rejected(_) => Ok(()),
    }
}

pub(crate) fn validate_command(
    cmd: &commands::generated::WispTypedClientRpcCommands,
) -> Result<(), ProtocolDecodeError> {
    use commands::generated::WispTypedClientRpcCommands as Cmd;
    match cmd {
        Cmd::ApprovalCommand(c) => {
            check(
                c.approved || c.scope.is_none(),
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::ConfigureCommand(c) => {
            let has_model_change =
                c.provider.is_some() || c.model.is_some() || c.effort.is_some() || c.clear_effort;
            check(
                has_model_change
                    || c.auto_compaction_enabled.is_some()
                    || c.web_search.is_some()
                    || c.mode.is_some(),
                "RPC value violates the canonical schema",
            )?;
            if c.persist_model_selection {
                check(has_model_change, "RPC value violates the canonical schema")?;
            }
            check(
                !(c.clear_effort && c.effort.is_some()),
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::FollowUpCommand(c) => {
            check(
                c.images.len() <= 6,
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::PromptCommand(c) => {
            check(
                c.images.len() <= 6,
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::SteerCommand(c) => {
            check(
                c.images.len() <= 6,
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::GetMessagesCommand(c) => {
            check(
                !(c.before_entry_id.is_some() && c.after_entry_id.is_some()),
                "RPC value violates the canonical schema",
            )?;
            if !c.entry_ids.is_empty() {
                check(
                    c.before_entry_id.is_none() && c.after_entry_id.is_none(),
                    "RPC value violates the canonical schema",
                )?;
                check(
                    c.entry_ids.len() <= 16 && all_unique(c.entry_ids.iter().map(|id| id.as_str())),
                    "RPC value violates the canonical schema",
                )?;
            }
            if c.full_content == Some(true) {
                check(
                    c.entry_ids.len() == 1,
                    "RPC value violates the canonical schema",
                )?;
            }
            check(
                c.limit.get() <= 500,
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::GetProjectFilesCommand(c) => {
            check(
                !(c.progressive == Some(true) && c.directory.is_some()),
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::GetSessionTreeCommand(c) => {
            check(
                c.limit.get() <= 500,
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::GetSessionsCommand(c) => {
            check(
                (0..=200).contains(&c.limit),
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::MarkMcpToolsReadOnlyCommand(c) => {
            check(
                (1..=256).contains(&c.tool_names.len()),
                "RPC value violates the canonical schema",
            )?;
        }
        Cmd::RunShellCommand(c) => {
            if let Some(timeout) = c.timeout {
                check(
                    timeout.get() <= 3600,
                    "RPC value violates the canonical schema",
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn validate_event(
    event: &events::wire::WispCurrentLiveEventOutput,
) -> Result<(), ProtocolDecodeError> {
    use events::wire::{
        CompactionCompletedOutcome, CompactionCompletedReason, CompactionStartedReason,
        QueueItemsRemovedKind, QueueItemsRemovedOperation, RpcMessageSnapshotRole,
        RpcSessionTreeNodeKind, WispCurrentLiveEventOutput as Ev,
    };

    match event {
        Ev::AgentStarted(e) => {
            if let Some(setup) = &e.setup {
                check(
                    setup.tool_names.len() <= 4_096,
                    "RPC value violates the canonical schema",
                )?;
            }
        }
        Ev::CompactionCompleted(e) => {
            if matches!(e.reason, CompactionCompletedReason::Overflow)
                && matches!(e.outcome, CompactionCompletedOutcome::Completed)
            {
                if !e.will_retry {
                    let has_non_ws = e
                        .error
                        .as_deref()
                        .is_some_and(|msg| msg.chars().any(|c| !c.is_whitespace()));
                    check(has_non_ws, "RPC value violates the canonical schema")?;
                }
            } else {
                check(!e.will_retry, "RPC value violates the canonical schema")?;
            }
            if let Some(cost) = &e.cost {
                validate_usage_cost(cost)?;
            }
        }
        Ev::CompactionStarted(e) => {
            if matches!(e.reason, CompactionStartedReason::Manual) {
                check(
                    e.trigger_budget.is_none(),
                    "RPC value violates the canonical schema",
                )?;
            } else {
                let budget = e
                    .trigger_budget
                    .as_ref()
                    .ok_or_else(|| invariant_err("RPC value violates the canonical schema"))?;
                validate_context_budget(budget)?;
            }
        }
        Ev::ContextEstimated(e) => {
            validate_context_budget(&e.budget)?;
        }
        Ev::ContextPressure(e) => {
            check(
                e.pressure_ratio.is_finite() && e.pressure_ratio >= 0.0,
                "RPC value violates the canonical schema",
            )?;
        }
        Ev::McpStatusUpdated(e) => {
            validate_mcp_status(&e.status)?;
        }
        Ev::MessageCompleted(e) => {
            if let Some(cost) = &e.cost {
                validate_usage_cost(cost)?;
            }
        }
        Ev::ProjectFilesInvalidated(e) => {
            check(
                e.generation.get() <= MAX_JS_SAFE_INTEGER,
                "RPC value violates the canonical schema",
            )?;
        }
        Ev::ProviderRetrying(e) => {
            check(
                e.delay_seconds.is_finite() && e.delay_seconds >= 0.0,
                "RPC value violates the canonical schema",
            )?;
        }
        Ev::QueueItemsRemoved(e) => {
            if matches!(e.operation, QueueItemsRemovedOperation::Pop) {
                check(
                    e.kind.is_some()
                        && e.steering.len() <= 1
                        && e.follow_up.len() <= 1
                        && e.steering_images.len() <= 1
                        && e.follow_up_images.len() <= 1
                        && (e.steering.is_empty() || e.follow_up.is_empty()),
                    "RPC value violates the canonical schema",
                )?;
            }
            match e.kind {
                Some(QueueItemsRemovedKind::Steering) => {
                    check(
                        e.follow_up.is_empty() && e.follow_up_images.is_empty(),
                        "RPC value violates the canonical schema",
                    )?;
                }
                Some(QueueItemsRemovedKind::FollowUp) => {
                    check(
                        e.steering.is_empty() && e.steering_images.is_empty(),
                        "RPC value violates the canonical schema",
                    )?;
                }
                None => {}
            }
        }
        Ev::RpcCommandsReported(e) => {
            for desc in &e.commands {
                check(
                    desc.slash_command.strip_prefix('/') == Some(desc.name.as_str()),
                    "RPC value violates a canonical cross-field invariant",
                )?;
            }
        }
        Ev::RpcConnectionCatalogReported(e) => {
            check(
                e.catalog.providers.len() <= 32,
                "RPC value violates the canonical schema",
            )?;
            for provider in &e.catalog.providers {
                check(
                    (1..=8).contains(&provider.methods.len()),
                    "RPC value violates the canonical schema",
                )?;
            }
        }
        Ev::RpcDeviceCodeProgressReported(e) => {
            check(
                e.attempt.get() <= 10_000,
                "RPC value violates the canonical schema",
            )?;
        }
        Ev::RpcGitDiffReported(e) => {
            check(
                e.generation.get() <= MAX_JS_SAFE_INTEGER && e.files.len() <= 256,
                "RPC value violates the canonical schema",
            )?;
            for file in &e.files {
                check(
                    file.edits.len() <= 16,
                    "RPC value violates the canonical schema",
                )?;
            }
        }
        Ev::RpcMcpStatusReported(e) => {
            validate_mcp_status(&e.status)?;
        }
        Ev::RpcMessagesReported(e) => {
            if !e.truncated {
                check(
                    e.next_after_entry_id.is_none() && e.next_before_entry_id.is_none(),
                    "RPC value violates the canonical schema",
                )?;
            }
            check(
                !(e.next_after_entry_id.is_some() && e.next_before_entry_id.is_some()),
                "RPC value violates the canonical schema",
            )?;
            for msg in &e.messages {
                if !matches!(msg.role, RpcMessageSnapshotRole::Tool) {
                    check(
                        msg.tool_result.is_none(),
                        "RPC value violates the canonical schema",
                    )?;
                }
                if let Some(cost) = &msg.cost {
                    validate_usage_cost(cost)?;
                }
                if let Some(tr) = &msg.tool_result {
                    if let Some(locs) = &tr.edit_locations {
                        check(locs.len() <= 256, "RPC value violates the canonical schema")?;
                        validate_edit_locations(locs)?;
                    }
                    if let Some(calls) = &tr.nested_calls {
                        check(
                            calls.len() <= 200,
                            "RPC value violates the canonical schema",
                        )?;
                    }
                }
            }
        }
        Ev::RpcModelCatalogReported(e) => {
            check(
                e.catalog.providers.len() <= 128,
                "RPC value violates the canonical schema",
            )?;
            let mut total_models: usize = 0;
            for provider in &e.catalog.providers {
                check(
                    provider.models.len() <= 512,
                    "RPC value violates the canonical schema",
                )?;
                total_models = total_models.saturating_add(provider.models.len());
                for model in &provider.models {
                    check(
                        model.effort_levels.len() <= 16,
                        "RPC value violates the canonical schema",
                    )?;
                }
            }
            check(
                total_models <= 4_096,
                "RPC model catalog exceeds the total model limit",
            )?;
        }
        Ev::RpcProjectFilesReported(e) => {
            check(
                e.generation.get() <= MAX_JS_SAFE_INTEGER && e.entries.len() <= 10_000,
                "RPC value violates the canonical schema",
            )?;
            if e.in_progress {
                check(
                    e.directory.is_none(),
                    "RPC value violates the canonical schema",
                )?;
            }
        }
        Ev::RpcSessionCloned(e) => {
            check(
                e.active_leaf_id.is_some() && e.entry_count >= 1,
                "RPC value violates the canonical schema",
            )?;
            check(
                e.source_session_id.as_str() != e.session_id.as_str(),
                "RPC value violates a canonical cross-field invariant",
            )?;
        }
        Ev::RpcSessionForked(e) => {
            check(
                e.source_session_id.as_str() != e.session_id.as_str(),
                "RPC value violates a canonical cross-field invariant",
            )?;
        }
        Ev::RpcSessionTreeNavigated(e) => {
            let differs = e.previous_active_leaf_id.as_deref().map(String::as_str)
                != e.active_leaf_id.as_deref().map(String::as_str);
            check(
                e.changed == differs,
                "RPC value violates a canonical cross-field invariant",
            )?;
        }
        Ev::RpcSessionTreeReported(e) => {
            if e.session_id.is_none() {
                check(
                    e.session_path.is_none()
                        && e.active_leaf_id.is_none()
                        && e.total_node_count == 0
                        && e.nodes.is_empty()
                        && !e.truncated,
                    "RPC value violates the canonical schema",
                )?;
            } else {
                check(
                    e.session_path.is_some(),
                    "RPC value violates the canonical schema",
                )?;
            }
            if e.truncated {
                check(
                    e.next_after_entry_id.is_some() && !e.nodes.is_empty(),
                    "RPC value violates the canonical schema",
                )?;
                check(
                    e.nodes.last().is_some_and(|node| {
                        Some(node.entry_id.as_str())
                            == e.next_after_entry_id.as_deref().map(String::as_str)
                    }),
                    "RPC value violates a canonical cross-field invariant",
                )?;
            } else {
                check(
                    e.next_after_entry_id.is_none(),
                    "RPC value violates the canonical schema",
                )?;
            }
            check(
                (e.nodes.len() as u64) <= e.total_node_count,
                "RPC value violates a canonical cross-field invariant",
            )?;
            check(
                all_unique(e.nodes.iter().map(|node| node.entry_id.as_str())),
                "RPC value violates a canonical cross-field invariant",
            )?;
            for node in &e.nodes {
                check(
                    matches!(node.kind, RpcSessionTreeNodeKind::Message) == node.role.is_some(),
                    "RPC value violates the canonical schema",
                )?;
            }
        }
        Ev::RpcSessionTreeUnreverted(e) => {
            let differs = e.previous_active_leaf_id.as_deref().map(String::as_str)
                != e.active_leaf_id.as_deref().map(String::as_str);
            check(
                differs,
                "RPC value violates a canonical cross-field invariant",
            )?;
        }
        Ev::RpcSessionsReported(e) => {
            check(
                e.selected_session_id.is_none() == e.selected_session_path.is_none(),
                "RPC value violates the canonical schema",
            )?;
        }
        Ev::RpcSettingsReloaded(e) => {
            check(
                e.applied.len() <= 32
                    && e.overridden.len() <= 32
                    && e.restart_required.len() <= 32
                    && e.unchanged.len() <= 32,
                "RPC value violates the canonical schema",
            )?;
        }
        Ev::RpcStartupHistoryPreview(e) => {
            check(
                (1..=8).contains(&e.lines.len()),
                "RPC value violates the canonical schema",
            )?;
        }
        Ev::SessionStatsReported(e) => {
            check(
                e.stats.cost.currency == "USD",
                "RPC value violates the canonical schema",
            )?;
            validate_context_budget(&e.stats.context)?;
        }
        Ev::ToolApprovalResolved(e) => {
            check(
                e.source.as_deref().is_none_or(|source| source == "auto"),
                "RPC value violates the canonical schema",
            )?;
        }
        Ev::ToolApprovalReviewed(e) => {
            check(
                e.rule_id == "command_review_v1",
                "RPC value violates the canonical schema",
            )?;
            if let Some(cost) = &e.cost {
                validate_usage_cost(cost)?;
            }
        }
        Ev::ToolExecutionEnded(e) => {
            if !e.is_error || e.failure_code.is_none() {
                check(
                    e.failure_code.is_none() && e.recovery_hint.is_none() && !e.retryable,
                    "RPC value violates the canonical schema",
                )?;
            }
            check(
                e.edit_locations.len() <= 256
                    && e.images.len() <= 6
                    && e.model_usage.len() <= 512
                    && e.nested_calls.len() <= 200,
                "RPC value violates the canonical schema",
            )?;
            validate_edit_locations(&e.edit_locations)?;
            for usage in &e.model_usage {
                if let Some(cost) = &usage.cost {
                    validate_usage_cost(cost)?;
                }
            }
        }
        Ev::ToolResultReady(e) => {
            if !e.is_error || e.failure_code.is_none() {
                check(
                    e.failure_code.is_none() && e.recovery_hint.is_none() && !e.retryable,
                    "RPC value violates the canonical schema",
                )?;
            }
            check(
                e.edit_locations.len() <= 256
                    && e.images.len() <= 6
                    && e.model_usage.len() <= 512
                    && e.nested_calls.len() <= 200,
                "RPC value violates the canonical schema",
            )?;
            validate_edit_locations(&e.edit_locations)?;
            for usage in &e.model_usage {
                if let Some(cost) = &usage.cost {
                    validate_usage_cost(cost)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_context_budget(
    budget: &events::wire::ContextBudget,
) -> Result<(), ProtocolDecodeError> {
    use events::wire::ContextBudgetAccountingMethod;
    check(
        budget
            .estimated_percent
            .is_none_or(|pct| pct.is_finite() && pct >= 0.0),
        "RPC value violates the canonical schema",
    )?;
    check(
        !(matches!(
            budget.accounting_method,
            ContextBudgetAccountingMethod::FullyEstimated
        ) && budget.observed_is_current
            && budget.observed_tokens.is_some()),
        "RPC value violates the canonical schema",
    )
}

fn validate_usage_cost(cost: &events::wire::UsageCost) -> Result<(), ProtocolDecodeError> {
    check(
        cost.currency == "USD" && cost.schema_version == 1,
        "RPC value violates the canonical schema",
    )?;
    if cost.estimated_usd.is_none() {
        check(
            cost.unavailable_reason.is_some(),
            "RPC value violates the canonical schema",
        )
    } else {
        check(
            cost.billable.is_some() && cost.rates.is_some() && cost.unavailable_reason.is_none(),
            "RPC value violates the canonical schema",
        )
    }
}

fn validate_mcp_status(
    status: &events::wire::RpcMcpStatusSnapshot,
) -> Result<(), ProtocolDecodeError> {
    use events::wire::RpcMcpServerSnapshotStatus;
    for server in &status.servers {
        check(
            matches!(server.status, RpcMcpServerSnapshotStatus::Unavailable)
                == server.error.is_some(),
            "RPC value violates the canonical schema",
        )?;
    }
    Ok(())
}

fn validate_edit_locations(
    locations: &[events::wire::EditLocation],
) -> Result<(), ProtocolDecodeError> {
    for location in locations {
        check(
            location.old_line.get() <= i64::MAX as u64
                && location.new_line.get() <= i64::MAX as u64,
            "RPC value violates the canonical schema",
        )?;
    }
    Ok(())
}
