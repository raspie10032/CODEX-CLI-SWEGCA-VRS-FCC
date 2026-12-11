//! Reads Guardian history lifetimes and captures a completed Guardian VRS assembly as
//! original fork response items. Both operate on live state; the fork snapshot is in memory
//! only, transcript durability remains part of turn completion.

use super::session::Session;
use crate::state::SessionState;
use codex_history::GuardianHistoryCheckpoint;
use codex_history::RolloutItem;
use codex_protocol::ThreadId;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::TokenCountEvent;

pub(super) fn guardian_history_checkpoint(
    state: &SessionState,
) -> Option<GuardianHistoryCheckpoint> {
    // A private reviewer has no reviewer of its own. Its model window
    // is already saved in replacement_history.
    if state.session_configuration.trusted_guardian_reviewer {
        return None;
    }
    state.history.guardian_history_checkpoint()
}

impl Session {
    /// Only MultiAgent V2 workers use a separate root history for review.
    pub(crate) async fn guardian_root_history_version(&self) -> Option<(ThreadId, u64)> {
        if !self
            .multi_agent_version()
            .is_some_and(MultiAgentVersion::uses_v2_runtime)
        {
            return None;
        }
        let version = self.state.lock().await.history.reset_version;
        Some((self.thread_id, version))
    }

    pub(crate) async fn guardian_fork_history(&self) -> CodexResult<Vec<RolloutItem>> {
        let history = self
            .vrs_history()
            .await
            .map_err(super::vrs_input::vrs_error_to_codex)?;
        let mut items: Vec<RolloutItem> = history
            .annotated_items()
            .iter()
            .cloned()
            .map(RolloutItem::ResponseItem)
            .collect();
        if let Some(world_state) = history.world_state_checkpoint() {
            items.push(RolloutItem::WorldState(world_state));
        }
        if let Some(context) = history.reference_context_item() {
            items.push(RolloutItem::TurnContext(context));
        }
        if let Some(record) = self.state.lock().await.latest_token_usage_record.clone() {
            items.push(RolloutItem::TokenUsageRecord(record));
        }
        items.push(RolloutItem::EventMsg(EventMsg::TokenCount(
            TokenCountEvent {
                info: history.token_info(),
                rate_limits: None,
            },
        )));
        Ok(items)
    }
}

#[cfg(test)]
#[path = "guardian_checkpoint_tests.rs"]
mod tests;
