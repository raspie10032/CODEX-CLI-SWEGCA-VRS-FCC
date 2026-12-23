//! Loads stored agent context and prepares the history a child inherits when it forks.

use crate::agent::control::LocalAgentRuntime;
use crate::agent::types::SpawnAgentForkMode;
use crate::agent::types::SpawnAgentOptions;
use crate::config::Config;
use crate::context::BaseInstructionsFragment;
use crate::context::ContextualUserFragment;
use crate::context::CostBudgetReminder;
use crate::context::CurrentTimeReminder;
use crate::context::CurrentTimeUnavailable;
use crate::context::DeveloperInstructions;
use crate::context::GuardianApprovedAction;
use crate::context::ManagedDeveloperInstructions;
use crate::context::ModelInstructions;
use crate::context::MultiAgentModeInstructions;
use crate::context::MultiAgentRoleInstructions;
use crate::context::MultiAgentUsageHint;
use crate::context::world_state::IncrementalToolsUpdate;
use crate::context::world_state::PersistentModeState;
use crate::rollout::truncation::unfinished_turn;
use crate::session::multi_agents::resolve_usage_hints;
use crate::tasks::InterruptedTurnHistoryMarker;
use crate::thread_manager::ThreadManagerState;
use codex_context_fragments::set_annotated_content;
use codex_context_fragments::to_annotated_content;
use codex_features::Feature;
use codex_history::CodexHarnessMetadata;
use codex_history::InitialHistory;
use codex_history::ResponseItemEnvelope;
use codex_history::RolloutItem;
use codex_prompts::ResolvedMultiAgentMessages;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::ReadThreadParams;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

fn sanitize_forked_rollout_item(
    item: &mut RolloutItem,
    version: MultiAgentVersion,
    preserve_context_baselines: bool,
    preserve_fork_prefix: bool,
    history_mode: ThreadHistoryMode,
    mut retain_response: impl FnMut(&mut ResponseItemEnvelope) -> bool,
) -> bool {
    if !((preserve_fork_prefix && matches!(item, RolloutItem::ResponseItem(_)))
        || keep_forked_rollout_item(item, preserve_context_baselines))
        || history_mode == ThreadHistoryMode::Paginated
            && matches!(
                item,
                RolloutItem::EventMsg {
                    event: EventMsg::ItemCompleted(_)
                        | EventMsg::TokenCount(_)
                        | EventMsg::ThreadGoalUpdated(_)
                        | EventMsg::ThreadSettingsApplied(_),
                    ..
                }
            )
    {
        return false;
    }
    let mut retain_envelope = |envelope: &mut ResponseItemEnvelope| {
        let child_retention = envelope.child_retention();
        if child_retention == Some(false) {
            return false;
        }
        let explicitly_retained = child_retention == Some(true);
        if preserve_fork_prefix
            || explicitly_retained
            || (version.uses_v2_runtime()
                && matches!(&envelope.item, ResponseItem::Message { role, .. } if role == "user" || role == "assistant"))
        {
            envelope
                .metadata
                .get_or_insert_default()
                .inherited_user_message = true;
        }
        if let Some(metadata) = &mut envelope.metadata
            && (metadata.sender_user_messages.take().is_some()
                || !matches!(&envelope.item, ResponseItem::Message { role, .. } if role == "user"))
        {
            metadata.user_input_order = None;
        }
        preserve_fork_prefix || explicitly_retained || retain_response(envelope)
    };
    match item {
        RolloutItem::ResponseItem(envelope) => retain_envelope(envelope),
        // VRS assemblies never contain rollout compaction records.
        RolloutItem::Compacted(_) => false,
        RolloutItem::WorldState(world_state)
            if version.uses_v2_runtime() || preserve_fork_prefix =>
        {
            world_state.state.remove("multi_agent_usage_hint");
            true
        }
        _ => true,
    }
}

/// Project an ancestor prefix as agent context without changing referenced source history.
pub(crate) fn sanitize_agent_fork_prefix(
    items: &mut Vec<RolloutItem>,
    prefix_len: usize,
    version: MultiAgentVersion,
) -> usize {
    let prefix_len = prefix_len.min(items.len());
    let removed = items
        .extract_if(..prefix_len, |item| {
            !sanitize_forked_rollout_item(
                item,
                version,
                /*preserve_context_baselines*/ true,
                /*preserve_fork_prefix*/ true,
                ThreadHistoryMode::Paginated,
                |_| true,
            )
        })
        .count();
    prefix_len - removed
}

/// Project immutable ancestor ranges when reading a referenced agent fork.
pub(crate) fn sanitize_referenced_agent_fork(
    thread_id: ThreadId,
    history: &mut Arc<Vec<RolloutItem>>,
    version: MultiAgentVersion,
) -> CodexResult<()> {
    let Some(RolloutItem::SessionMeta(meta)) = history.first() else {
        return Ok(());
    };
    let Some(history_base) = meta.meta.history_base else {
        return Ok(());
    };
    if meta.meta.id != thread_id
        || meta.meta.forked_from_id.is_none()
        || meta.meta.subagent_history_start_ordinal.is_some()
        || meta.meta.session_id == SessionId::from(thread_id)
    {
        return Ok(());
    }
    let boundary = history
        .iter()
        .position(|item| match item {
            RolloutItem::EventMsg {
                event: EventMsg::ThreadSettingsApplied(event),
                ..
            } => event.thread_id == Some(thread_id),
            _ => false,
        })
        .or_else(|| {
            // Revert can truncate before the child's startup event. If the
            // physical base ends inside the logical parent prefix, all surviving
            // context is inherited.
            meta.meta
                .forked_from_ordinal_exclusive
                .filter(|cutoff| history_base.end_ordinal_exclusive <= *cutoff)
                .map(|_| history.len())
        })
        .ok_or_else(|| {
            CodexErr::InvalidRequest(
                "referenced agent fork history is missing its child boundary".to_string(),
            )
        })?;
    sanitize_agent_fork_prefix(Arc::make_mut(history), boundary, version);
    Ok(())
}

impl LocalAgentRuntime {
    pub(crate) async fn retained_items_for_fresh_child(
        &self,
        initial_history: &InitialHistory,
        session_source: &SessionSource,
    ) -> Vec<ResponseItemEnvelope> {
        // Full-history forks already carry their retained items.
        let (InitialHistory::New, Some(parent_thread_id)) =
            (initial_history, session_source.parent_thread_id())
        else {
            return Vec::new();
        };
        let Ok(manager) = self.upgrade() else {
            return Vec::new();
        };
        let Ok(parent) = manager.get_thread(parent_thread_id).await else {
            return Vec::new();
        };
        let items = parent.session.always_retained().await;
        retained_items_for_fresh_child(items.as_ref())
    }
}

fn retained_items_for_fresh_child(
    parent_items: &[ResponseItemEnvelope],
) -> Vec<ResponseItemEnvelope> {
    let mut items = parent_items.to_vec();
    for item in &mut items {
        let parent_metadata = item.metadata.take().unwrap_or_default();
        // Keep item metadata needed for retention and replay. Checkpoints belong to the child.
        item.metadata = Some(CodexHarnessMetadata {
            retain_across_windows: parent_metadata.retain_across_windows,
            retain_in_children: parent_metadata.retain_in_children,
            retained_source: parent_metadata.retained_source,
            history_truncation_token_limit: parent_metadata.history_truncation_token_limit,
            tool_audio_budget_applied: parent_metadata.tool_audio_budget_applied,
            image_replay_sources: parent_metadata.image_replay_sources,
            file_audio_transcripts: parent_metadata.file_audio_transcripts,
            inline_audio_transcripts: parent_metadata.inline_audio_transcripts,
            omitted_tool_audio_transcripts: parent_metadata.omitted_tool_audio_transcripts,
            inherited_user_message: true,
            ..Default::default()
        });
    }
    items
}

fn restore_retention_metadata(target: &mut ResponseItemEnvelope, retained: &ResponseItemEnvelope) {
    let retained = retained.metadata.as_ref().cloned().unwrap_or_default();
    let target = target.metadata.get_or_insert_default();
    target.retain_across_windows = retained.retain_across_windows;
    target.retain_in_children = retained.retain_in_children;
    target.retained_source = retained.retained_source;
    target.history_truncation_token_limit = retained.history_truncation_token_limit;
    target.tool_audio_budget_applied = retained.tool_audio_budget_applied;
    target.image_replay_sources = retained.image_replay_sources;
    target.file_audio_transcripts = retained.file_audio_transcripts;
    target.inline_audio_transcripts = retained.inline_audio_transcripts;
    target.omitted_tool_audio_transcripts = retained.omitted_tool_audio_transcripts;
}

/// Places retained parent facts missing from the VRS assembly before that assembly and restores
/// retention/replay metadata on matching IDs without replacing VRS payloads.
fn merge_retained_with_assembled(
    retained: &[ResponseItemEnvelope],
    mut assembled: Vec<ResponseItemEnvelope>,
) -> Vec<ResponseItemEnvelope> {
    let retained_by_id: HashMap<String, &ResponseItemEnvelope> = retained
        .iter()
        .filter_map(|item| item.id().map(|id| (id.as_str().to_owned(), item)))
        .collect();
    let mut assembled_ids = HashSet::with_capacity(assembled.len());
    for item in &mut assembled {
        if let Some(id) = item.id().map(|id| id.as_str().to_owned()) {
            assembled_ids.insert(id.clone());
            if let Some(retained) = retained_by_id.get(&id) {
                restore_retention_metadata(item, retained);
            }
        }
    }

    let mut merged = Vec::with_capacity(retained.len().saturating_add(assembled.len()));
    merged.extend(retained.iter().filter_map(|item| {
        let id = item.id()?.as_str();
        (!assembled_ids.contains(id)).then(|| item.clone())
    }));
    merged.extend(assembled);
    merged
}

pub(crate) fn prepare_parent_items_for_fork(
    retained: &[ResponseItemEnvelope],
    assembled: Vec<ResponseItemEnvelope>,
    _parent_store: Option<&codex_extension_api::ExtensionData>,
) -> Vec<ResponseItemEnvelope> {
    merge_retained_with_assembled(retained, assembled)
}

fn keep_forked_rollout_item(item: &RolloutItem, preserve_context_baselines: bool) -> bool {
    match item {
        RolloutItem::ResponseItem(envelope) if envelope.child_retention() == Some(true) => true,
        RolloutItem::ResponseItem(envelope) => match &envelope.item {
            ResponseItem::Message { role, phase, .. } => match role.as_str() {
                "system" | "developer" | "user" => true,
                "assistant" => matches!(
                    phase,
                    Some(MessagePhase::PartialAnswer | MessagePhase::FinalAnswer)
                ),
                _ => false,
            },
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::FunctionCallOutput { call_id: None, .. }
            | ResponseItem::ConfigurationUpdate { .. } => true,
            ResponseItem::AgentMessage { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::FunctionCallOutput {
                call_id: Some(_), ..
            }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::CustomToolCallOutput { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::Other => false,
        },
        RolloutItem::RealtimeItem(_)
        | RolloutItem::InterAgentCommunication(_)
        | RolloutItem::InterAgentCommunicationMetadata { .. }
        | RolloutItem::RetainedContext(_)
        | RolloutItem::Compacted(_)
        | RolloutItem::SecurityRiskScore(_) => false,
        // Full-history forks preserve the cached prompt prefix and can keep diffing
        // from the parent's durable baseline.
        RolloutItem::TurnContext(_) | RolloutItem::WorldState(_) => preserve_context_baselines,
        // Child threads inherit model context, not the parent's cumulative usage state.
        RolloutItem::TokenUsageRecord(_)
        | RolloutItem::EventMsg {
            event: EventMsg::RawResponseCompleted(_),
            ..
        } => false,
        RolloutItem::DynamicToolsUpdated { .. }
        | RolloutItem::EventMsg { .. }
        | RolloutItem::SessionMeta(_) => true,
    }
}

fn retain_forked_developer_message(item: &mut ResponseItem, usage_hint_texts: &[String]) -> bool {
    if !matches!(item, ResponseItem::Message { role, .. } if role == "developer") {
        return true;
    }

    let Some(mut content) = to_annotated_content(item) else {
        return false;
    };
    content.retain(|content_item| {
        // Leave base instructions for the later context-baseline retention check.
        if content_item.kind().as_str() == BaseInstructionsFragment::KIND {
            return true;
        }
        // Persisted role hints can predate the current bundled wording and lack markers.
        if matches!(
            content_item.kind().as_str(),
            GuardianApprovedAction::KIND
                | MultiAgentRoleInstructions::KIND
                | MultiAgentUsageHint::KIND
        ) {
            return false;
        }
        let ContentItem::InputText { text } = content_item.content() else {
            return true;
        };

        !(MultiAgentRoleInstructions::matches_text(text)
            || text
                .starts_with(crate::guardian::AUTO_REVIEW_DENIED_ACTION_APPROVAL_DEVELOPER_PREFIX)
            || MultiAgentModeInstructions::matches_text(text)
            || CurrentTimeReminder::matches_text(text)
            || CostBudgetReminder::matches_text(text)
            || CurrentTimeUnavailable::matches_text(text)
            || usage_hint_texts
                .iter()
                .any(|usage_hint_text| usage_hint_text == text))
    });
    !content.is_empty() && set_annotated_content(item, content).is_some()
}

pub(super) async fn load_agent_model_context(
    state: &ThreadManagerState,
    thread_id: ThreadId,
    history_mode: ThreadHistoryMode,
) -> CodexResult<codex_thread_store::StoredModelContext> {
    let params = LoadThreadHistoryParams {
        thread_id,
        include_archived: true,
    };
    let mut stored = match history_mode {
        ThreadHistoryMode::Legacy => state.load_legacy_model_context(params).await?,
        ThreadHistoryMode::Paginated => state.load_latest_model_context(params).await?,
    };
    let parent_thread = match state.get_thread(thread_id).await {
        Ok(thread) => Some(thread),
        Err(error) if matches!(error.details(), CodexErrorDetails::ThreadNotFound(_)) => None,
        Err(error) => return Err(error),
    };
    let history = match parent_thread.as_ref() {
        Some(thread) => thread
            .session
            .vrs_history()
            .await
            .map_err(crate::session::vrs_input::vrs_error_to_codex)?,
        None => {
            let stored_thread = state
                .read_stored_thread(ReadThreadParams {
                    thread_id,
                    include_archived: true,
                    include_history: false,
                })
                .await?;
            let rollout_path = stored_thread.rollout_path.ok_or_else(|| {
                CodexErr::Fatal(format!(
                    "agent history source {thread_id} has no local rollout path"
                ))
            })?;
            crate::session::vrs_input::vrs_history_for_path(&rollout_path)
                .await
                .map_err(crate::session::vrs_input::vrs_error_to_codex)?
        }
    };
    // Preserve only host resume metadata from storage. Model-visible items come solely
    // from A(S_t, thread); accumulated rollout records are not a fallback.
    stored.items.retain(|item| {
        matches!(
            item,
            RolloutItem::SessionMeta(_)
                | RolloutItem::TurnContext(_)
                | RolloutItem::WorldState(_)
                | RolloutItem::DynamicToolsUpdated { .. }
        )
    });
    let retained = history.always_retained();
    stored.items.extend(
        prepare_parent_items_for_fork(
            retained.as_ref(),
            history.into_annotated_items(),
            parent_thread
                .as_ref()
                .map(|parent| parent.thread_extension_data()),
        )
        .into_iter()
        .map(RolloutItem::ResponseItem),
    );
    Ok(stored)
}

/// Prepare copied history while leaving startup settings and timing with the caller.
#[tracing::instrument(name = "agent.spawn.prepare_forked_history", skip_all)]
pub(super) async fn prepare_forked_history(
    state: &ThreadManagerState,
    session_source: &SessionSource,
    options: &SpawnAgentOptions,
    config: &Config,
    multi_agent_version: MultiAgentVersion,
) -> CodexResult<(InitialHistory, Option<ThreadHistoryMode>)> {
    if options.fork_parent_spawn_call_id.is_none() {
        return Err(CodexErr::Fatal(
            "spawn_agent fork requires a parent spawn call id".to_string(),
        ));
    }
    let Some(fork_mode) = options.fork_mode.as_ref() else {
        return Err(CodexErr::Fatal(
            "spawn_agent fork requires a fork mode".to_string(),
        ));
    };
    let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id, ..
    }) = session_source
    else {
        return Err(CodexErr::Fatal(
            "spawn_agent fork requires a thread-spawn session source".to_string(),
        ));
    };

    let parent_thread_id = *parent_thread_id;
    let parent_thread = match state.get_thread(parent_thread_id).await {
        Ok(thread) => Some(thread),
        Err(error) if matches!(error.details(), CodexErrorDetails::ThreadNotFound(_)) => None,
        Err(error) => return Err(error),
    };
    let (subagent_developer_instructions, parent_developer_instructions) = match (
        multi_agent_version,
        config
            .multi_agent_v2
            .subagent_developer_instructions
            .as_ref(),
    ) {
        (MultiAgentVersion::V2 | MultiAgentVersion::V3, override_instructions)
            if override_instructions.is_some() || session_source.get_agent_role().is_some() =>
        {
            let parent_developer_instructions = if let Some(parent_thread) = &parent_thread {
                match parent_thread
                    .session
                    .new_default_turn()
                    .await
                    .developer_instructions
                    .clone()
                {
                    Some(instructions) if !instructions.is_empty() => Some(instructions),
                    Some(_) | None => None,
                }
            } else {
                None
            };
            (
                Some(config.developer_instructions.clone().unwrap_or_default()),
                parent_developer_instructions,
            )
        }
        (MultiAgentVersion::Disabled | MultiAgentVersion::V1, _)
        | (MultiAgentVersion::V2 | MultiAgentVersion::V3, _) => (None, None),
    };
    let (parent_history_mode, parent_history) = if let Some(parent_thread) = &parent_thread {
        (
            parent_thread.config_snapshot().await.history_mode,
            parent_thread
                .session
                .vrs_history()
                .await
                .map_err(crate::session::vrs_input::vrs_error_to_codex)?,
        )
    } else {
        let stored_thread = state
            .read_stored_thread(ReadThreadParams {
                thread_id: parent_thread_id,
                include_archived: true,
                include_history: false,
            })
            .await?;
        let rollout_path = stored_thread.rollout_path.ok_or_else(|| {
            CodexErr::Fatal(format!(
                "parent thread {parent_thread_id} has no local rollout path for fork"
            ))
        })?;
        // The history feeds the child, so it is assembled under the child's limit (V117-06b);
        // spawned agents start with `allow_provider_model_fallback: false`.
        let limit = state
            .model_input_limit_for_config(config, /*allow_provider_model_fallback*/ false)
            .await;
        (
            stored_thread.history_mode,
            crate::session::vrs_input::vrs_history_for_path_with_limit(&rollout_path, Some(limit))
                .await
                .map_err(crate::session::vrs_input::vrs_error_to_codex)?,
        )
    };
    let destination_history_mode = matches!(parent_history_mode, ThreadHistoryMode::Paginated)
        .then_some(ThreadHistoryMode::Paginated);
    let retained = parent_history.always_retained();
    let world_state = parent_history.world_state_checkpoint();
    let inherited_items = prepare_parent_items_for_fork(
        retained.as_ref(),
        parent_history.into_annotated_items(),
        parent_thread
            .as_ref()
            .map(|parent| parent.thread_extension_data()),
    );
    let mut forked_rollout_items = inherited_items
        .into_iter()
        .map(RolloutItem::ResponseItem)
        .collect::<Vec<_>>();
    if matches!(fork_mode, SpawnAgentForkMode::FullHistory) {
        if let Some(parent_thread) = &parent_thread
            && let Some(reference_context) = parent_thread.session.reference_context_item().await
        {
            forked_rollout_items.push(RolloutItem::TurnContext(reference_context));
        }
        if let Some(world_state) = world_state {
            forked_rollout_items.push(RolloutItem::WorldState(world_state));
        }
    }

    let multi_agent_v2_usage_hint_texts_to_filter: Vec<String> = if multi_agent_version
        .uses_v2_runtime()
        && let Some(parent_thread) = &parent_thread
    {
        let parent_config = parent_thread.session.get_config().await;
        let parent_usage_hints = resolve_usage_hints(
            &parent_config.multi_agent_v2,
            ResolvedMultiAgentMessages::for_roles(multi_agent_version, /*model*/ None),
            !parent_config.update_plan_enabled,
            parent_thread
                .session
                .services
                .local_agent_runtime
                .subagent_limit_override(),
            parent_config.features.enabled(Feature::ConfigTools),
        );
        [parent_usage_hints.root, parent_usage_hints.subagent]
            .into_iter()
            .flatten()
            .map(|instructions| instructions.body().into_text().unwrap_or_default())
            .collect()
    } else {
        Vec::new()
    };
    let preserve_context_baselines = matches!(fork_mode, SpawnAgentForkMode::FullHistory);
    let mut replaced_parent_developer_instructions = false;
    let preserve_fork_prefix = multi_agent_version.uses_v2_runtime()
        && config.multi_agent_v2.preserve_fork_prefix
        && preserve_context_baselines;
    if preserve_fork_prefix && let Some(turn) = unfinished_turn(&forked_rollout_items) {
        turn.close(
            &mut forked_rollout_items,
            InterruptedTurnHistoryMarker::Disabled,
        );
    }
    let retain_forked_item = |envelope: &mut ResponseItemEnvelope, replaced: &mut bool| {
        let response_item = &mut envelope.item;
        // Tool declarations and their comparison baseline must survive or be rebuilt together.
        if matches!(response_item, ResponseItem::AdditionalTools { .. }) {
            return preserve_context_baselines;
        }
        if matches!(response_item, ResponseItem::AgentMessage { .. }) {
            return false;
        }
        if !retain_forked_developer_message(
            response_item,
            &multi_agent_v2_usage_hint_texts_to_filter,
        ) {
            return false;
        }

        if matches!(response_item, ResponseItem::Message { role, .. } if role == "developer") {
            let Some(mut content) = to_annotated_content(response_item) else {
                return false;
            };
            content.retain_mut(|content_item| {
                if matches!(
                    content_item.kind().as_str(),
                    BaseInstructionsFragment::KIND | IncrementalToolsUpdate::KIND
                ) {
                    return preserve_context_baselines;
                }
                let ContentItem::InputText { text } = content_item.content_mut() else {
                    return true;
                };
                if ManagedDeveloperInstructions::matches_text(text)
                    || ModelInstructions::matches_text(text)
                    || PersistentModeState::matches_text(text)
                {
                    // If the child will rebuild its initial context, drop the inherited
                    // instructions; startup will add the current requirements and effort
                    // instructions once.
                    return preserve_context_baselines;
                }
                let (Some(parent_developer_instructions), Some(subagent_developer_instructions)) = (
                    parent_developer_instructions.as_ref(),
                    subagent_developer_instructions.as_ref(),
                ) else {
                    return true;
                };
                // TODO(anp) track better message fragment provenance in rollouts.
                if !text.contains(parent_developer_instructions) {
                    return true;
                }

                *replaced = true;
                let replacement = if preserve_context_baselines {
                    subagent_developer_instructions.as_str()
                } else {
                    ""
                };
                *text = text.replace(parent_developer_instructions, replacement);
                !text.is_empty()
            });
            return !content.is_empty() && set_annotated_content(response_item, content).is_some();
        }

        true
    };
    forked_rollout_items.retain_mut(|item| {
        sanitize_forked_rollout_item(
            item,
            multi_agent_version,
            preserve_context_baselines,
            preserve_fork_prefix,
            parent_history_mode,
            |response| retain_forked_item(response, &mut replaced_parent_developer_instructions),
        )
    });
    if preserve_fork_prefix {
        forked_rollout_items.push(RolloutItem::ResponseItem(
            ContextualUserFragment::into(MultiAgentUsageHint::new(
                "You are now a newly spawned child agent. The preceding conversation is inherited parent context. Follow your own role, identity, and task below; earlier identities, tasks, and action-specific approvals belong to your ancestors. Inherited tool calls are historical records; live tool sessions and process handles are not inherited. Report your result to your parent.",
            )).into(),
        ));
    }
    // Full forks reuse the parent's reference context instead of rebuilding it. If that
    // context omitted the parent's developer fragment, append the child's override so its
    // instructions still reach the model exactly once.
    if let Some(subagent_developer_instructions) = subagent_developer_instructions.as_ref()
        && preserve_context_baselines
        && !replaced_parent_developer_instructions
        && !subagent_developer_instructions.is_empty()
        && let Some(parent_thread) = &parent_thread
        && parent_thread
            .session
            .reference_context_item()
            .await
            .is_some()
    {
        let developer_message = ContextualUserFragment::into(DeveloperInstructions::new(
            subagent_developer_instructions,
        ));
        forked_rollout_items.push(RolloutItem::ResponseItem(developer_message.into()));
    }
    if preserve_context_baselines
        && multi_agent_version.uses_v2_runtime()
        && let Some(subagent_usage_hint) = options
            .multi_agent_v2_usage_hints
            .as_ref()
            .map(|hints| hints.subagent.clone())
            .unwrap_or_else(|| {
                resolve_usage_hints(
                    &config.multi_agent_v2,
                    ResolvedMultiAgentMessages::for_roles(multi_agent_version, /*model*/ None),
                    !config.update_plan_enabled,
                    parent_thread.as_ref().and_then(|parent| {
                        parent
                            .session
                            .services
                            .local_agent_runtime
                            .subagent_limit_override()
                    }),
                    config.features.enabled(Feature::ConfigTools),
                )
                .subagent
            })
    {
        let subagent_usage_hint_message = ContextualUserFragment::into(subagent_usage_hint);
        forked_rollout_items.push(RolloutItem::ResponseItem(
            subagent_usage_hint_message.into(),
        ));
    }
    Ok((
        InitialHistory::Forked(forked_rollout_items),
        destination_history_mode,
    ))
}

#[cfg(test)]
mod tests {
    use super::merge_retained_with_assembled;
    use codex_history::CodexHarnessMetadata;
    use codex_history::ImageReplaySource;
    use codex_history::ResponseItemEnvelope;
    use codex_history::RetainedSource;
    use codex_history::RetainedSourceId;
    use codex_history::RetainedSourceRole;
    use codex_protocol::ResponseItemId;
    use codex_protocol::models::ContentItem;
    use codex_protocol::models::ImageDetail;
    use codex_protocol::models::ResponseItem;
    use std::sync::Arc;

    fn user_item(id: &str, text: &str, retained: bool) -> ResponseItemEnvelope {
        let mut item: ResponseItemEnvelope = ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_owned(),
            content: vec![ContentItem::InputText {
                text: text.to_owned(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
        .into();
        item.item
            .set_id(Some(ResponseItemId::from_server(id.to_owned())));
        item.metadata = Some(CodexHarnessMetadata {
            image_replay_sources: retained
                .then(|| {
                    vec![ImageReplaySource {
                        prepared_url_digest: id.as_bytes().to_vec(),
                        detail: Some(ImageDetail::Low),
                        original_data_url: Arc::new(format!("data:image/test;id={id}")),
                    }]
                })
                .unwrap_or_default(),
            retained_source: retained.then(|| RetainedSource {
                id: RetainedSourceId {
                    message_id: id.to_owned(),
                    turn_id: "retained-turn".to_owned(),
                    role: RetainedSourceRole::User,
                },
                revision: ResponseItemId::from_server(format!("{id}-revision")),
                complete: true,
            }),
            retain_across_windows: retained.then_some(true),
            history_truncation_token_limit: retained.then_some(123),
            ..Default::default()
        });
        item
    }

    #[test]
    fn retained_items_precede_assembly_without_replacing_matching_payloads() {
        let retained = vec![
            user_item("r1", "retained one", true),
            user_item("r2", "old retained payload", true),
            user_item("r3", "retained three", true),
        ];
        let assembled_r2 = user_item("r2", "assembled payload", false);
        let assembled = vec![
            assembled_r2.clone(),
            user_item("f", "assembled fact", false),
        ];

        let merged = merge_retained_with_assembled(&retained, assembled);

        assert_eq!(
            merged
                .iter()
                .map(|item| item.id().unwrap().as_str())
                .collect::<Vec<_>>(),
            vec!["r1", "r3", "r2", "f"]
        );
        assert_eq!(merged[2].item, assembled_r2.item);
        let r2_metadata = merged[2].metadata.as_ref().unwrap();
        assert_eq!(r2_metadata.retain_across_windows, Some(true));
        assert_eq!(r2_metadata.history_truncation_token_limit, Some(123));
        assert_eq!(
            r2_metadata
                .retained_source
                .as_ref()
                .map(|source| source.id.message_id.as_str()),
            Some("r2")
        );
        assert_eq!(r2_metadata.image_replay_sources.len(), 1);
    }

    #[test]
    fn fresh_child_gets_every_retained_item_in_parent_source_order() {
        let mut first = user_item("r1", "first retained", true);
        first.metadata.as_mut().unwrap().user_input_order = Some(7);
        let second = user_item("r2", "second retained", true);

        let inherited = super::retained_items_for_fresh_child(&[first, second]);

        assert_eq!(
            inherited
                .iter()
                .map(|item| item.id().unwrap().as_str())
                .collect::<Vec<_>>(),
            vec!["r1", "r2"]
        );
        assert!(inherited.iter().all(|item| {
            let metadata = item.metadata.as_ref().unwrap();
            metadata.inherited_user_message
                && metadata.retain_across_windows == Some(true)
                && metadata.history_truncation_token_limit == Some(123)
                && metadata.retained_source.is_some()
                && metadata.image_replay_sources.len() == 1
                && metadata.user_input_order.is_none()
        }));
    }

    #[test]
    fn live_and_stored_forks_preserve_the_same_retained_items() {
        let retained = vec![
            user_item("r1", "first retained", true),
            user_item("r2", "second retained", true),
        ];
        let assembled = vec![user_item("f1", "assembled", false)];
        let live = super::prepare_parent_items_for_fork(&retained, assembled.clone(), None);
        let stored = super::prepare_parent_items_for_fork(&retained, assembled, None);
        let ids = |items: &[ResponseItemEnvelope]| {
            items
                .iter()
                .map(|item| item.id().unwrap().as_str().to_owned())
                .collect::<Vec<_>>()
        };

        assert_eq!(ids(&live), vec!["r1", "r2", "f1"]);
        assert_eq!(ids(&stored), ids(&live));
    }
}
