//! Model input from the in-process VRS store (design D3, D4, D5).
//!
//! Every request that sends a thread's conversation to a model builds its input here, from the
//! assembly `A(S_t, thread)` of the VRS store. There is no fallback: when the assembly cannot be
//! computed the error is returned to the caller, and the accumulated live history is never sent
//! in its place.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use codex_history::ResponseItemEnvelope;
use codex_history::RolloutItem;
use codex_models_manager::manager::ModelsManager;
use codex_models_manager::manager::RefreshStrategy;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::EventMsg;
use codex_vrs::VrsError;
use tracing::info;
use tracing::warn;

use crate::client_common::Prompt;
use crate::context_manager::ContextManager;
use crate::session::session::Session;
use crate::session::step_context::StepContext;

/// Appends one receipt line to `CODEX_VRS_LOG` when set (evidence independent of tracing setup).
fn receipt(thread_id: &str, outcome: &str, items: usize, tokens: u64, elapsed_us: u128) {
    let Some(path) = std::env::var_os("CODEX_VRS_LOG") else {
        return;
    };
    let line = serde_json::json!({
        "unix_ms": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        "thread": thread_id,
        "outcome": outcome,
        "items": items,
        "tokens": tokens,
        "us": elapsed_us as u64,
    });
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write as _;
        let _ = writeln!(file, "{line}");
    }
}

/// Maps an assembly failure to the error a turn reports (design D5).
pub(crate) fn vrs_error_to_codex(error: VrsError) -> CodexErr {
    match error {
        VrsError::OverWindow => CodexErr::ContextWindowExceeded,
        VrsError::NotReady => CodexErr::Fatal(
            "VRS context store is not ready (still restoring); the request was not sent"
                .to_string(),
        ),
        other => CodexErr::Fatal(format!("VRS context assembly failed: {other}")),
    }
}

/// `A(S_t, thread)`: the response items to send to the model for `sess`.
///
/// Without a request budget the assembly uses the input limit of the session's selected model
/// (V117-06). The store's process default never governs an assembly: a request budget is that
/// limit minus the request overhead, so whenever the request assembly fits, this one fits too.
pub(crate) async fn vrs_input(
    sess: &Session,
    budget: Option<u64>,
) -> Result<Vec<ResponseItem>, VrsError> {
    let budget = match budget {
        Some(budget) => budget,
        None => session_input_limit(sess).await,
    };
    let budget = Some(budget);
    let thread_id = sess.thread_id.to_string();
    let started = Instant::now();
    let result: Result<(Vec<ResponseItem>, u64), VrsError> = async {
        let (items, tokens, cut) = assemble_for(sess, budget).await?;
        // Only the private D4 cache receives concurrent records. Every model-bound caller
        // receives the exact assembly below, even when a newer refresh supersedes this one.
        sess.install_assembled_history(cut, items.clone()).await?;
        Ok((items, tokens))
    }
    .await;
    let elapsed_us = started.elapsed().as_micros();
    match &result {
        Ok((items, tokens)) => {
            info!(items = items.len(), tokens, elapsed_us, "vrs_assembled");
            receipt(&thread_id, "assembled", items.len(), *tokens, elapsed_us);
        }
        Err(err) => {
            warn!(error = %err, elapsed_us, "vrs assembly failed");
            receipt(&thread_id, &format!("failed: {err}"), 0, 0, elapsed_us);
        }
    }
    let (items, _) = result?;
    Ok(items)
}

async fn assemble_for(
    sess: &Session,
    budget: Option<u64>,
) -> Result<(Vec<ResponseItem>, u64, crate::state::VrsCacheCut), VrsError> {
    let cut = sess
        .state
        .lock()
        .await
        .begin_vrs_assembly()
        .map_err(recording_unavailable)?;
    // P-3'': recording callers publish their reserved lines before queuing disk writes.
    // Assembly reads VRS immediately and never waits for the rollout writer.
    let path: PathBuf = match sess.current_rollout_path().await {
        Ok(Some(path)) => path,
        Ok(None) => sess.ephemeral_vrs_path()?,
        Err(err) => return Err(VrsError::Unavailable(format!("no rollout path: {err}"))),
    };
    // D13 (round 6): a store that is still restoring is waited for, then asked again. The wait
    // returns every second so a cancelled turn drops it; a failed store is an error.
    let assembled = loop {
        match codex_vrs::assemble_with_budget(&path, budget) {
            Err(VrsError::NotReady) => {
                let wait_path = path.clone();
                tokio::task::spawn_blocking(move || codex_vrs::wait(&wait_path, 1000))
                    .await
                    .map_err(|err| VrsError::Unavailable(format!("vrs wait task: {err}")))??;
            }
            other => break other?,
        }
    };
    let items = decode_assembled_items(assembled.items)?;
    Ok((items, assembled.tokens, cut))
}

fn recording_unavailable(error: String) -> VrsError {
    VrsError::Unavailable(format!(
        "rollout recording failed: {error}; reopen the session before sending another request"
    ))
}

fn decode_assembled_items(values: Vec<serde_json::Value>) -> Result<Vec<ResponseItem>, VrsError> {
    values
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            let item = serde_json::from_value::<ResponseItem>(value).map_err(|err| {
                VrsError::Unavailable(format!("invalid assembled item {index}: {err}"))
            })?;
            match item {
                ResponseItem::Other
                | ResponseItem::Compaction { .. }
                | ResponseItem::ContextCompaction { .. }
                | ResponseItem::CompactionTrigger { .. } => Err(VrsError::Unavailable(format!(
                    "unsupported assembled item {index}; the request was not sent"
                ))),
                item => Ok(item),
            }
        })
        .collect()
}

/// Builds `A(S_t, thread)` directly from a rollout path when the owning session is not resident.
///
/// This is the path-based half of D3 A10/A13/A20. It has the same NotReady behavior as the live
/// session entrance and deliberately has no accumulated-history fallback.
///
/// This form has no session to take a limit from and so uses the store default (258,400); it is
/// kept for callers that have none. Callers that know the consuming session or model must use
/// [`vrs_history_for_path_with_limit`] (V117-06b).
pub(crate) async fn vrs_history_for_path(path: &Path) -> Result<ContextManager, VrsError> {
    vrs_history_for_path_with_limit(path, None).await
}

/// [`vrs_history_for_path`] under an explicit input limit: the limit of the session and model
/// that consume the history (see [`Session::model_input_limit`], [`config_input_limit`]).
/// `None` means the store default, as in the plain form.
pub(crate) async fn vrs_history_for_path_with_limit(
    path: &Path,
    limit: Option<u64>,
) -> Result<ContextManager, VrsError> {
    let path = path.to_path_buf();
    let assembled = loop {
        match codex_vrs::assemble_with_budget(&path, limit) {
            Err(VrsError::NotReady) => {
                let wait_path = path.clone();
                tokio::task::spawn_blocking(move || codex_vrs::wait(&wait_path, 1000))
                    .await
                    .map_err(|err| VrsError::Unavailable(format!("vrs wait task: {err}")))??;
            }
            other => break other?,
        }
    };
    let (rejected_audio_file_ids, always_retained) = durable_facts_for_path(&path).await?;
    let mut history = ContextManager::new(
        codex_thread_context_ids::ThreadContextIds::for_thread(),
        /*retention*/ None,
    );
    history.restore_rejected_audio_file_ids(rejected_audio_file_ids);
    history.restore_always_retained(always_retained);
    history.replace_assembled(decode_assembled_items(assembled.items)?);
    Ok(history)
}

/// Restores durable rejection and retention facts while reading the rollout exactly once.
async fn durable_facts_for_path(
    path: &Path,
) -> Result<(BTreeSet<String>, Vec<ResponseItemEnvelope>), VrsError> {
    let mut lines = codex_rollout::open_rollout_line_reader(path)
        .await
        .map_err(|err| VrsError::Unavailable(format!("failed to read rollout facts: {err}")))?;
    let mut rejected = BTreeSet::new();
    let mut retention = crate::context_manager::RetentionReplay::default();
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| VrsError::Unavailable(format!("failed to read rollout facts: {err}")))?
    {
        if line.trim().is_empty() {
            continue;
        }
        let rollout_line = match codex_rollout::parse_rollout_line(&line) {
            Ok(line) => line,
            Err(err) => {
                warn!(
                    error = %err,
                    "skipping malformed rollout line while restoring durable facts"
                );
                continue;
            }
        };
        match rollout_line.item {
            RolloutItem::Compacted(compacted) => {
                if let Some(metadata) = &compacted.resume_metadata {
                    rejected.extend(metadata.rejected_audio_file_ids.iter().cloned());
                }
            }
            RolloutItem::EventMsg {
                metadata: Some(metadata),
                ..
            } => {
                rejected.extend(metadata.rejected_audio_file_ids.iter().cloned());
            }
            RolloutItem::EventMsg {
                event: EventMsg::ThreadRolledBack(rollback),
                ..
            } => {
                retention.rollback(rollback.num_turns);
            }
            RolloutItem::ResponseItem(envelope) => {
                retention.record(&envelope);
            }
            RolloutItem::InterAgentCommunication(communication) => {
                retention.record_item(&communication.to_model_input_item());
            }
            _ => {}
        }
    }
    Ok((rejected, retention.finish()))
}

/// The prompt input for one model step (design D3 A1/A2, D4, D5).
///
/// Assembles, installs the assembly as the live history, and returns it normalized for the
/// model. The live history is never read back as model input.
pub(crate) async fn vrs_prompt_input(
    sess: &Session,
    step: &StepContext,
    base_instructions: &BaseInstructions,
) -> CodexResult<Vec<ResponseItem>> {
    // Reserve instructions, tools and output schema in their actual wire representation.
    // In Responses Lite those fields become input items; the same estimator counts both forms.
    let incremental_tools = sess.current_window_uses_incremental_tools(step).await;
    let empty_prompt = super::turn::build_prompt(
        Vec::new(),
        step,
        base_instructions.clone(),
        incremental_tools,
    );
    let overhead = estimate_prompt_tokens(sess, step, &empty_prompt).await?;
    let maximum = request_input_limit(step);
    let budget = maximum
        .checked_sub(overhead)
        .filter(|budget| *budget > 0)
        .ok_or(CodexErr::ContextWindowExceeded)?;
    let items = vrs_input(sess, Some(budget as u64))
        .await
        .map_err(vrs_error_to_codex)?;
    if items.is_empty() {
        return Err(CodexErr::Fatal(
            "VRS assembled an empty model input; the request was not sent".to_string(),
        ));
    }
    let mut assembled = ContextManager::new(sess.context_ids.clone(), /*retention*/ None);
    {
        let state = sess.state.lock().await;
        assembled.restore_rejected_audio_file_ids(Arc::unwrap_or_clone(
            state.history.rejected_audio_file_ids(),
        ));
        assembled.file_audio_durations = Arc::clone(&state.history.file_audio_durations);
    }
    Ok(normalize_for_prompt(
        assembled,
        items,
        &step.settings.model_info.input_modalities,
        sess.services.image_store.as_ref(),
    )
    .await)
}

/// Admission of the completed request, including normalized items and all request overhead.
/// This uses the existing model-visible byte estimates, not a tokenizer-exact token count.
/// It rejects overflow without dropping required evidence or retrying with a looser allowance.
pub(crate) async fn check_prompt_window(
    sess: &Session,
    step: &StepContext,
    prompt: &Prompt,
) -> CodexResult<()> {
    if estimate_prompt_tokens(sess, step, prompt).await? > request_input_limit(step) {
        return Err(CodexErr::ContextWindowExceeded);
    }
    Ok(())
}

/// The input limit of the session's selected model under the session's configured window.
async fn session_input_limit(sess: &Session) -> u64 {
    let (settings, overrides, configured_window) = {
        let state = sess.state.lock().await;
        let configuration = &state.session_configuration;
        (
            Arc::clone(&configuration.step_settings),
            configuration.model_info_overrides.clone(),
            configuration
                .original_config_do_not_use
                .model_context_window,
        )
    };
    let model = settings
        .resolve_model_info(sess.services.models_manager.as_ref(), &overrides)
        .await;
    let limit = codex_guardian_context::effective_input_token_limit(&model, configured_window);
    u64::try_from(limit).unwrap_or(u64::MAX)
}

/// The input limit a thread started from `config` will have, for assemblies that run before the
/// thread's session exists (V117-06b). Mirrors [`session_input_limit`]: the model the config
/// selects under the config's window.
pub(crate) async fn config_input_limit(
    models_manager: &dyn ModelsManager,
    config: &crate::config::Config,
    allow_provider_model_fallback: bool,
) -> u64 {
    let model = models_manager
        .get_default_model(
            &config.model,
            allow_provider_model_fallback,
            RefreshStrategy::InMemory,
            config.http_client_factory(),
        )
        .await;
    let info = models_manager
        .get_model_info(model.as_str(), &config.to_models_manager_config())
        .await;
    let limit =
        codex_guardian_context::effective_input_token_limit(&info, config.model_context_window);
    u64::try_from(limit).unwrap_or(u64::MAX)
}

fn request_input_limit(step: &StepContext) -> usize {
    codex_guardian_context::effective_input_token_limit(
        &step.settings.model_info,
        step.turn.config.model_context_window,
    )
}

async fn estimate_prompt_tokens(
    sess: &Session,
    step: &StepContext,
    prompt: &Prompt,
) -> CodexResult<usize> {
    let metadata = sess
        .responses_metadata(
            step,
            crate::responses_metadata::CodexResponsesRequestKind::Turn,
        )
        .await;
    let request = sess.services.model_client.build_responses_request(
        prompt,
        &step.settings.model_info,
        None,
        codex_protocol::config_types::ReasoningSummary::None,
        None,
        &metadata,
        true,
    )?;
    Ok(crate::guardian::estimate_request_tokens(&request))
}

async fn normalize_for_prompt(
    mut assembled: ContextManager,
    items: Vec<ResponseItem>,
    input_modalities: &[InputModality],
    image_store: &dyn codex_attachment_store::AttachmentStore,
) -> Vec<ResponseItem> {
    assembled.replace_assembled(items);
    assembled.for_prompt(input_modalities, image_store).await
}

impl Session {
    /// Installs A plus overlapping records into the private D4 cache, without awaiting a writer.
    pub(crate) async fn install_assembled_history(
        &self,
        cut: crate::state::VrsCacheCut,
        items: Vec<ResponseItem>,
    ) -> Result<(), VrsError> {
        let mut state = self.state.lock().await;
        state
            .install_vrs_history(cut, items)
            .map(|_| ())
            .map_err(recording_unavailable)
    }

    /// The live history's (length, usage generation) for the usage of a request whose input was
    /// just assembled. Usage indexes this list, never the assembled prompt (V114-01).
    pub(crate) async fn live_history_usage_cut(&self) -> (usize, u64) {
        self.state.lock().await.history.usage_cut()
    }

    /// Installs the stored assembly as the live history of a resumed or forked thread (design D4).
    ///
    /// When the store cannot assemble yet the history stays empty. Model input never reads it:
    /// the next step assembles again and reports the failure if it persists.
    pub(crate) async fn restore_history_from_vrs(&self) {
        if let Err(err) = vrs_input(self, None).await {
            warn!("VRS history not installed on resume: {err}");
        }
    }

    /// A history snapshot whose items are `A(S_t, thread)`, for consumers that read a
    /// `ContextManager` (guardian budgets and reviewer parents, design D3 A8-A10, A13).
    pub(crate) async fn vrs_history(&self) -> Result<ContextManager, VrsError> {
        let items = vrs_input(self, None).await?;
        let state = self.state.lock().await;
        let always_retained = Arc::unwrap_or_clone(state.history.always_retained());
        let mut history = state.history.with_assembled_items(items);
        history.restore_always_retained(always_retained);
        Ok(history)
    }

    /// The input limit of this session's selected model (V117-06b), for assemblies that read a
    /// history by path on this session's behalf.
    pub(crate) async fn model_input_limit(&self) -> u64 {
        session_input_limit(self).await
    }

    /// One immutable generation per live Session; insertion and assembly share this identity,
    /// the path of the Session's virtual rollout.
    pub(super) fn ephemeral_vrs_path(&self) -> Result<PathBuf, VrsError> {
        match &self.ephemeral_vrs {
            Some(rollout) => Ok(rollout.path().to_path_buf()),
            None => codex_vrs::ephemeral_path(
                &self.ephemeral_vrs_generation.to_string(),
                &self.thread_id.to_string(),
            ),
        }
    }

    /// Ingests the original supplied non-local history into this Session's new S (design D1).
    /// The backend already owns these records, so do not append a duplicate copy there.
    pub(super) async fn seed_non_local_vrs_history(&self, items: &[RolloutItem]) {
        let result = match self.current_rollout_path().await {
            Ok(Some(_)) => return,
            Ok(None) => self.insert_ephemeral_vrs_lines(items).await,
            Err(error) => Err(VrsError::Unavailable(format!("no rollout path: {error}"))),
        };
        if let Err(error) = result {
            warn!("failed to ingest resumed non-local VRS history: {error}");
            self.state
                .lock()
                .await
                .vrs_recording_error
                .get_or_insert_with(|| error.to_string());
        }
    }

    /// The latest started turn of an idle session, or `None` while a turn runs.
    ///
    /// Read under the active-turn lock, where every turn records its id before it runs, so
    /// equal markers at two moments show that no turn started between them (theorem 8-2).
    pub(crate) async fn idle_turn_marker(&self) -> Option<Option<String>> {
        let active_turn = self.active_turn.lock().await;
        if active_turn.is_some() {
            return None;
        }
        let latest_turn = self.state.lock().await.last_started_turn_id.clone();
        drop(active_turn);
        Some(latest_turn)
    }

    /// Design §12 D4'': an unused thread holds no assembled history. Checked under the
    /// active-turn lock, where every turn registers before it runs, so a running turn keeps its
    /// history (theorem 8-7). The next assembly fills the history again. False if a turn runs.
    pub(crate) async fn release_live_history(&self) -> bool {
        let active_turn = self.active_turn.lock().await;
        if active_turn.is_some() {
            return false;
        }
        self.state.lock().await.release_vrs_history();
        drop(active_turn);
        true
    }

    /// The non-model state a referenced fork inherits from this live parent (design D19): the
    /// newest TurnContext and the world-state baseline, as the items a replay reads them from.
    pub(crate) async fn reference_fork_state(&self) -> Vec<RolloutItem> {
        let state = self.state.lock().await;
        state
            .reference_context_item()
            .map(RolloutItem::TurnContext)
            .into_iter()
            .chain(
                state
                    .history
                    .world_state_checkpoint()
                    .map(RolloutItem::WorldState),
            )
            .collect()
    }

    /// Records rollout items of a thread that has no rollout file into the store (design D1),
    /// as lines of its virtual rollout (D18).
    pub(crate) async fn insert_ephemeral_vrs_lines(
        &self,
        items: &[RolloutItem],
    ) -> Result<(), VrsError> {
        let history_mode = self.state.lock().await.session_configuration.history_mode;
        let rollout = self
            .ephemeral_vrs
            .as_ref()
            .ok_or_else(|| VrsError::Unavailable("thread has a rollout file".into()))?;
        for item in items {
            let Some(item) = codex_rollout::persisted_rollout_item(item, history_mode) else {
                continue;
            };
            rollout.insert(item.as_ref()).map_err(|err| {
                VrsError::Unavailable(format!("virtual rollout line failed: {err}"))
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::decode_assembled_items;
    use codex_protocol::models::AudioReference;
    use codex_protocol::models::ContentItem;
    use codex_protocol::models::ResponseItem;
    use serde_json::json;

    fn file_audio(file_id: &str) -> ContentItem {
        ContentItem::InputAudio {
            audio: AudioReference::File {
                file_id: file_id.to_string(),
            },
        }
    }

    fn message(role: &str, content: Vec<ContentItem>) -> ResponseItem {
        ResponseItem::Message {
            id: None,
            role: role.to_string(),
            content,
            status: None,
            phase: None,
            encrypted_content: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    #[test]
    fn malformed_assembly_does_not_keep_the_valid_prefix() {
        let valid = json!({"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "keep my complete request"}
        ]});
        assert!(decode_assembled_items(vec![valid.clone()]).is_ok());
        assert!(decode_assembled_items(vec![valid, json!({"type": "message"})]).is_err());
    }

    #[test]
    fn unsupported_assembly_is_an_error_instead_of_an_omission() {
        for kind in [
            "future_item",
            "compaction",
            "context_compaction",
            "compaction_trigger",
        ] {
            assert!(
                decode_assembled_items(vec![json!({
                    "type": kind, "encrypted_content": "obsolete summary"
                })])
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn normalize_for_prompt_projects_live_rejected_audio() {
        use codex_attachment_store::InlineAttachmentStore;
        use codex_protocol::openai_models::InputModality;
        use std::collections::BTreeSet;

        let mixed = message(
            "user",
            vec![
                ContentItem::InputText {
                    text: "keep this text".to_string(),
                },
                file_audio("file_rejected"),
                file_audio("file_kept"),
            ],
        );
        let rejected_only = message("user", vec![file_audio("file_rejected")]);
        let unchanged = message(
            "assistant",
            vec![ContentItem::OutputText {
                text: "unchanged answer".to_string(),
                annotations: None,
                logprobs: None,
            }],
        );
        let expected_mixed = message(
            "user",
            vec![
                ContentItem::InputText {
                    text: "keep this text".to_string(),
                },
                file_audio("file_kept"),
            ],
        );
        let mut history = crate::context_manager::ContextManager::new(
            codex_thread_context_ids::ThreadContextIds::for_thread(),
            /*retention*/ None,
        );
        history.restore_rejected_audio_file_ids(BTreeSet::from(["file_rejected".to_string()]));

        let mut normalized = super::normalize_for_prompt(
            history,
            vec![mixed, rejected_only, unchanged.clone()],
            &[InputModality::Text, InputModality::Audio],
            &InlineAttachmentStore,
        )
        .await;
        for item in &mut normalized {
            if let ResponseItem::Message {
                internal_chat_message_metadata_passthrough,
                ..
            } = item
            {
                *internal_chat_message_metadata_passthrough = None;
            }
        }
        assert_eq!(normalized, vec![expected_mixed, unchanged]);
    }

    #[tokio::test]
    async fn path_history_restores_rejected_audio_from_turn_complete() {
        use codex_attachment_store::InlineAttachmentStore;
        use codex_history::RolloutItem;
        use codex_protocol::openai_models::InputModality;
        use codex_protocol::protocol::ErrorEvent;
        use codex_protocol::protocol::EventMsg;
        use codex_protocol::protocol::TurnCompleteEvent;

        let rejected_only = message("user", vec![file_audio("file_rejected")]);
        let later_rejected_only = message("user", vec![file_audio("file_later_rejected")]);
        let unchanged = message(
            "assistant",
            vec![ContentItem::OutputText {
                text: "surviving answer".to_string(),
                annotations: None,
                logprobs: None,
            }],
        );
        let items = vec![
            RolloutItem::ResponseItem(rejected_only.into()),
            RolloutItem::ResponseItem(later_rejected_only.into()),
            RolloutItem::ResponseItem(unchanged.clone().into()),
            RolloutItem::EventMsg {
                event: EventMsg::TurnComplete(TurnCompleteEvent {
                    root_turn_id: None,
                    client_turn_id: None,
                    turn_id: "turn-audio-rejection".to_string(),
                    last_agent_message: None,
                    error: Some(ErrorEvent {
                        message: "invalid recording".to_string(),
                        codex_error_info: None,
                        misalignment: None,
                    }),
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                    time_to_first_token_ms: None,
                }),
                metadata: Some(codex_history::RolloutEventMetadata {
                    rejected_audio_file_ids: vec!["file_rejected".to_string()],
                }),
            },
            RolloutItem::EventMsg {
                event: EventMsg::TurnComplete(TurnCompleteEvent {
                    root_turn_id: None,
                    client_turn_id: None,
                    turn_id: "turn-later-audio-rejection".to_string(),
                    last_agent_message: None,
                    error: Some(ErrorEvent {
                        message: "second invalid recording".to_string(),
                        codex_error_info: None,
                        misalignment: None,
                    }),
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                    time_to_first_token_ms: None,
                }),
                metadata: Some(codex_history::RolloutEventMetadata {
                    rejected_audio_file_ids: vec!["file_later_rejected".to_string()],
                }),
            },
        ];
        let file = tempfile::NamedTempFile::new().expect("rollout file");
        let path = file.path().to_path_buf();
        let mut encoded = Vec::new();
        let mut lines = Vec::new();
        for (ordinal, item) in items.iter().enumerate() {
            let line = codex_rollout::encode_rollout_line(item, Some(ordinal as u64))
                .expect("encode rollout line")
                .into_bytes();
            let offset = encoded.len() as u64;
            encoded.extend_from_slice(&line);
            lines.push((offset, line));
        }
        std::fs::write(&path, encoded).expect("write rollout file");
        for (offset, line) in lines {
            codex_vrs::insert(&path, offset, &line).expect("insert rollout line into VRS");
        }

        let history = super::vrs_history_for_path(&path)
            .await
            .expect("assemble path history");
        let mut normalized = history
            .for_prompt(
                &[InputModality::Text, InputModality::Audio],
                &InlineAttachmentStore,
            )
            .await;
        for item in &mut normalized {
            if let ResponseItem::Message {
                internal_chat_message_metadata_passthrough,
                ..
            } = item
            {
                *internal_chat_message_metadata_passthrough = None;
            }
        }
        assert_eq!(normalized, vec![unchanged]);
    }

    #[tokio::test]
    async fn path_history_with_limit_overflows_below_the_store_default() {
        use codex_history::RolloutItem;

        // About 8,000 estimated tokens of required direct user input: above a 3,891 limit, far
        // below the store default of 258,400 that the plain path form uses.
        let item = message(
            "user",
            vec![ContentItem::InputText {
                text: "required direct user input ".repeat(1200),
            }],
        );
        let file = tempfile::NamedTempFile::new().expect("rollout file");
        let path = file.path().to_path_buf();
        let line =
            codex_rollout::encode_rollout_line(&RolloutItem::ResponseItem(item.into()), Some(0))
                .expect("encode rollout line")
                .into_bytes();
        std::fs::write(&path, &line).expect("write rollout file");
        codex_vrs::insert(&path, 0, &line).expect("insert rollout line into VRS");

        assert!(super::vrs_history_for_path(&path).await.is_ok());
        assert!(matches!(
            super::vrs_history_for_path_with_limit(&path, Some(3_891)).await,
            Err(codex_vrs::VrsError::OverWindow)
        ));
        assert!(
            super::vrs_history_for_path_with_limit(&path, Some(272_000))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn path_durable_facts_restore_retention_and_apply_rollbacks() {
        use codex_history::CodexHarnessMetadata;
        use codex_history::ResponseItemEnvelope;
        use codex_history::RolloutItem;
        use codex_protocol::ResponseItemId;
        use codex_protocol::protocol::ErrorEvent;
        use codex_protocol::protocol::EventMsg;
        use codex_protocol::protocol::ThreadRolledBackEvent;
        use codex_protocol::protocol::TurnCompleteEvent;

        let retained = |id: &str, turn_id: &str, text: &str| {
            let mut item = message(
                "user",
                vec![ContentItem::InputText {
                    text: text.to_string(),
                }],
            );
            item.set_id(Some(ResponseItemId::with_suffix("msg", id)));
            item.set_turn_id_if_missing(turn_id);
            ResponseItemEnvelope {
                item,
                metadata: Some(CodexHarnessMetadata {
                    retain_across_windows: Some(true),
                    ..Default::default()
                }),
            }
        };
        let first = retained("retained-first", "turn-first", "keep first");
        let rolled_back = retained("retained-rolled-back", "turn-second", "remove second");
        let items = vec![
            RolloutItem::ResponseItem(first.clone()),
            RolloutItem::ResponseItem(rolled_back),
            RolloutItem::EventMsg(EventMsg::ThreadRolledBack(ThreadRolledBackEvent {
                num_turns: 1,
            })),
            RolloutItem::EventMsg {
                event: EventMsg::TurnComplete(TurnCompleteEvent {
                    root_turn_id: None,
                    client_turn_id: None,
                    turn_id: "turn-audio-rejection".to_string(),
                    last_agent_message: None,
                    error: Some(ErrorEvent {
                        message: "invalid recording".to_string(),
                        codex_error_info: None,
                        misalignment: None,
                    }),
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                    time_to_first_token_ms: None,
                }),
                metadata: Some(codex_history::RolloutEventMetadata {
                    rejected_audio_file_ids: vec!["file_rejected".to_string()],
                }),
            },
        ];
        let file = tempfile::NamedTempFile::new().expect("rollout file");
        let path = file.path().to_path_buf();
        let encoded = items
            .iter()
            .enumerate()
            .map(|(ordinal, item)| {
                codex_rollout::encode_rollout_line(item, Some(ordinal as u64))
                    .expect("encode rollout line")
            })
            .collect::<Vec<_>>()
            .concat();
        std::fs::write(&path, encoded).expect("write rollout file");

        let (rejected, always_retained) = super::durable_facts_for_path(&path)
            .await
            .expect("restore durable facts");

        assert_eq!(
            rejected,
            std::collections::BTreeSet::from(["file_rejected".to_string()])
        );
        assert_eq!(always_retained, vec![first]);
    }

    #[tokio::test]
    async fn recording_failure_prevents_assembly_before_any_model_request() {
        let (session, turn) = crate::session::tests::make_session_and_context().await;
        session.state.lock().await.vrs_recording_error = Some("injected insert failure".into());
        let error = super::vrs_prompt_input(
            &session,
            &crate::session::step_context::StepContext::for_test(std::sync::Arc::new(turn)),
            &codex_protocol::models::BaseInstructions::default(),
        )
        .await
        .expect_err("incomplete store must not produce a prompt");
        assert!(error.to_string().contains("injected insert failure"));
        assert!(error.to_string().contains("reopen the session"));
    }

    #[tokio::test]
    async fn assembly_without_request_budget_uses_the_session_window() {
        use codex_history::RolloutItem;
        use codex_protocol::models::ResponseItem;
        use std::sync::Arc;

        let (session, _turn) = crate::session::tests::make_session_and_context().await;
        // About 8,000 estimated tokens of required direct user input: above a 4,096 window,
        // far below the store's process default of 258,400.
        let item = serde_json::from_value::<ResponseItem>(json!({
            "type": "message", "role": "user", "content": [{
                "type": "input_text", "text": "required direct user input ".repeat(1200)
            }]
        }))
        .unwrap();
        session
            .insert_ephemeral_vrs_lines(&[RolloutItem::ResponseItem(item.into())])
            .await
            .unwrap();

        // The default test model window admits it.
        assert!(super::vrs_input(&session, None).await.is_ok());

        // Expected by hand: limit = min(4,096, 272,000) * 95 / 100 = 3,891 < 8,000.
        {
            let mut state = session.state.lock().await;
            let mut config = (*state.session_configuration.original_config_do_not_use).clone();
            config.model_context_window = Some(4_096);
            state.session_configuration.original_config_do_not_use = Arc::new(config);
        }
        assert_eq!(super::session_input_limit(&session).await, 3_891);
        assert!(matches!(
            super::vrs_input(&session, None).await,
            Err(codex_vrs::VrsError::OverWindow)
        ));
        assert!(session.vrs_history().await.is_err());
    }

    fn set_window(
        step: &mut std::sync::Arc<crate::session::step_context::StepContext>,
        window: i64,
        lite: bool,
    ) {
        let settings =
            std::sync::Arc::make_mut(&mut std::sync::Arc::get_mut(step).unwrap().settings);
        let model = std::sync::Arc::make_mut(&mut settings.model_info);
        model.context_window = Some(window);
        model.max_context_window = Some(window);
        model.effective_context_window_percent = 100;
        model.origin = codex_protocol::openai_models::ModelOrigin::Provider;
        model.use_responses_lite = lite;
    }

    #[tokio::test]
    async fn request_window_is_per_call_and_preserves_required_input() {
        use codex_history::RolloutItem;
        use codex_protocol::error::CodexErrorDetails;
        use codex_protocol::models::BaseInstructions;
        use codex_protocol::models::ResponseItem;
        use std::sync::Arc;

        let (session, turn) = crate::session::tests::make_session_and_context().await;
        let item = serde_json::from_value::<ResponseItem>(json!({
            "type": "message", "role": "user", "content": [{
                "type": "input_text", "text": "required direct user input ".repeat(512)
            }]
        }))
        .unwrap();
        session
            .insert_ephemeral_vrs_lines(&[RolloutItem::ResponseItem(item.clone().into())])
            .await
            .expect("publish required user input");
        let turn = Arc::new(turn);
        let mut large = crate::session::step_context::StepContext::for_test(Arc::clone(&turn));
        let mut small = crate::session::step_context::StepContext::for_test(turn);
        set_window(&mut large, 16_000, false);
        set_window(&mut small, 512, false);
        let base = BaseInstructions::default();
        let original = super::vrs_prompt_input(&session, &large, &base)
            .await
            .unwrap();
        assert_eq!(
            original,
            super::normalize_for_prompt(
                crate::context_manager::ContextManager::new(
                    session.context_ids.clone(),
                    /*retention*/ None,
                ),
                vec![item],
                &large.settings.model_info.input_modalities,
                session.services.image_store.as_ref(),
            )
            .await
        );
        assert!(matches!(
            super::vrs_prompt_input(&session, &small, &base).await,
            Err(err) if matches!(err.details(), CodexErrorDetails::ContextWindowExceeded)
        ));
        // A rejected smaller model must not truncate the store or mutate another request's budget.
        assert_eq!(
            super::vrs_prompt_input(&session, &large, &base)
                .await
                .unwrap(),
            original
        );
    }

    #[tokio::test]
    async fn request_window_reserves_base_instructions_before_assembly() {
        use codex_protocol::error::CodexErrorDetails;
        use codex_protocol::models::BaseInstructions;
        use std::sync::Arc;

        let (session, turn) = crate::session::tests::make_session_and_context().await;
        let turn = Arc::new(turn);
        for lite in [false, true] {
            let mut step = crate::session::step_context::StepContext::for_test(Arc::clone(&turn));
            set_window(&mut step, 128, lite);
            let base = BaseInstructions {
                text: "required instructions ".repeat(128),
                provenance: None,
            };
            // Even an empty S cannot make room for this fixed request overhead.
            assert!(matches!(
                super::vrs_prompt_input(&session, &step, &base).await,
                Err(err) if matches!(err.details(), CodexErrorDetails::ContextWindowExceeded)
            ));
        }
    }

    #[tokio::test]
    async fn final_admission_counts_tools_and_schema_in_both_wire_formats() {
        use codex_protocol::error::CodexErrorDetails;
        use std::sync::Arc;

        let (session, turn) = crate::session::tests::make_session_and_context().await;
        let turn = Arc::new(turn);
        for lite in [false, true] {
            let mut step = crate::session::step_context::StepContext::for_test(Arc::clone(&turn));
            set_window(&mut step, 128, lite);
            let mut prompt = crate::client_common::Prompt::default();
            // This fixture measures tool/schema overhead from an actually empty prompt.
            // Prompt::default() otherwise includes the full bundled base instructions.
            prompt.base_instructions.text.clear();
            super::check_prompt_window(&session, &step, &prompt)
                .await
                .unwrap();
            prompt.tools = vec![codex_tools::ToolSpec::Function(
                codex_tools::ResponsesApiTool {
                    name: "large_tool".into(),
                    description: "required tool description ".repeat(128),
                    strict: false,
                    defer_loading: None,
                    parameters: serde_json::from_value(json!({"type": "object", "properties": {}}))
                        .unwrap(),
                    output_schema: None,
                },
            )]
            .into();
            assert!(matches!(
                super::check_prompt_window(&session, &step, &prompt).await,
                Err(err) if matches!(err.details(), CodexErrorDetails::ContextWindowExceeded)
            ));
            prompt.tools = Arc::default();
            prompt.output_schema = Some(
                json!({"type": "string", "description": "required output schema ".repeat(128)}),
            );
            assert!(matches!(
                super::check_prompt_window(&session, &step, &prompt).await,
                Err(err) if matches!(err.details(), CodexErrorDetails::ContextWindowExceeded)
            ));
        }
    }
}
