//! Finalizes a pending reviewer input after tools and turn context are resolved.
//! The thread attachment is a single in-flight request, consumed before history
//! recording. Successful finalization consumes it; budget failures end the request.
//! It is not another retained history.
//! Loss telemetry describes accepted inputs, excluding feasibility checks and failed retries.

use std::collections::BTreeMap;

use codex_features::Feature;
use codex_guardian_context::ComposedContext;
use codex_guardian_context::HistoryTruncation;
use codex_guardian_context::PreparedElasticContext;
use codex_guardian_context::RequestBudget;
use codex_guardian_context::effective_input_token_limit;
use codex_guardian_reviewer::ReviewResponseSelection;
use codex_history::ResponseItemEnvelope;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::user_input::UserInput;
use codex_user_input::ResolvedUserInput;

use crate::context::ContextualUserFragment;
use crate::context::GuardianBudgetOmission;
use crate::guardian_review::OptionalReviewInputs;
use crate::guardian_review::review_input_tokens;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::build_prompt;
use crate::session::turn_context::TurnContext;

#[derive(Clone)]
pub(crate) struct PendingReviewContext {
    pub optional: OptionalReviewInputs,
    pub context: ComposedContext,
    pub elastic: Option<codex_guardian_context::ElasticBudgetConfig>,
}

/// Written once on successful admission, including when only the action fit.
pub(crate) struct AdmittedReviewInputs(pub usize);

impl OptionalReviewInputs {
    fn select(
        &self,
        available: usize,
        truncation: HistoryTruncation,
        context: &ComposedContext,
    ) -> CodexResult<(usize, Option<ResponseItem>)> {
        let fitting_prefix = |mut remaining: usize| {
            for (index, item) in self.items.iter().enumerate() {
                let cost = review_input_tokens(item);
                if cost > remaining {
                    return index;
                }
                remaining -= cost;
            }
            self.items.len()
        };
        if !self.has_more && fitting_prefix(available) == self.items.len() {
            return Ok((self.items.len(), None));
        }
        // The action and inbox share one omission notice for the whole request.
        let notice = (!context.has_budget_omission())
            .then(|| ContextualUserFragment::into(GuardianBudgetOmission));
        let available = available
            .checked_sub(notice.as_ref().map_or(0, review_input_tokens))
            .ok_or(CodexErr::ContextWindowExceeded)?;
        let included = fitting_prefix(available);
        // Retry only if compaction could admit more of the supplied items.
        if included < self.items.len() && truncation == HistoryTruncation::Preserve {
            return Err(CodexErr::ContextWindowExceeded);
        }
        Ok((included, notice))
    }
}

/// Delivery preparation finishes before either budget policy selects evidence.
pub(super) enum PreparedReviewContext<'a> {
    Fixed(ComposedContext),
    Elastic(PreparedElasticContext<'a>),
}

impl<'a> PreparedReviewContext<'a> {
    pub(super) fn prepare(
        mut context: ComposedContext,
        elastic: Option<&'a codex_guardian_context::ElasticBudgetConfig>,
        history: &[ResponseItemEnvelope],
    ) -> Result<Self, codex_guardian_context::SectionError> {
        match elastic {
            Some(config) => Ok(Self::Elastic(
                context
                    .prepare_elastic_entries(config)?
                    .prepare_delivery(history)?,
            )),
            None => {
                codex_guardian_context::prepare_sync_delivery(&mut context, history)?;
                Ok(Self::Fixed(context))
            }
        }
    }

    pub(super) fn enforce_budget(
        self,
        budget: RequestBudget,
        history_truncation: HistoryTruncation,
    ) -> Result<ComposedContext, codex_guardian_context::SectionError> {
        let notice = GuardianBudgetOmission
            .render()
            .into_text()
            .unwrap_or_default();
        match self {
            Self::Fixed(context) => context.enforce_budget(budget, notice, history_truncation),
            Self::Elastic(context) => context.enforce_budget(budget, notice),
        }
    }
}

/// Reject evidence that cannot fit before constructing a reviewer request.
pub(crate) async fn check_pending(session: &Session, turn: &TurnContext) -> CodexResult<()> {
    let Some(pending) = session
        .services
        .thread_extension_data
        .get::<PendingReviewContext>()
    else {
        return Ok(());
    };
    let base = session.get_prompt_base_instructions().await;
    let minimum_prefix =
        codex_protocol::protocol::TruncationPolicy::Bytes(base.text.len()).token_budget();
    let maximum = effective_input_token_limit(turn.model_info(), turn.config.model_context_window)
        .saturating_sub(super::request_budget::INPUT_TOKEN_MARGIN);
    let context = pending.context.clone();
    let history = session
        .vrs_history()
        .await
        .map_err(crate::session::vrs_input::vrs_error_to_codex)?
        .for_prompt_annotated(
            &turn.model_info().input_modalities,
            session.services.image_store.as_ref(),
        )
        .await;
    let context = PreparedReviewContext::prepare(context, pending.elastic.as_ref(), &history)
        .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
    let context_tokens = match &context {
        PreparedReviewContext::Fixed(context) => context.estimated_tokens(),
        PreparedReviewContext::Elastic(context) => context.estimated_tokens(),
    };
    if context_tokens.saturating_add(minimum_prefix) > maximum {
        context
            .enforce_budget(
                RequestBudget {
                    max_input_tokens: maximum,
                    existing_context_tokens: minimum_prefix,
                },
                HistoryTruncation::Allow,
            )
            .map_err(|_error| {
                session
                    .services
                    .thread_extension_data
                    .insert(super::request_budget::ExhaustedReviewBudget::Detected);
                CodexErr::ContextWindowExceeded
            })?;
    }
    Ok(())
}

pub(crate) async fn finalize(
    session: &Session,
    step: &StepContext,
    input: &mut Vec<TurnInput>,
    history_truncation: HistoryTruncation,
) -> CodexResult<()> {
    let Some(pending) = session
        .services
        .thread_extension_data
        .get::<PendingReviewContext>()
    else {
        return Ok(());
    };
    let [TurnInput::UserInput { content, .. }] = input.as_slice() else {
        return Err(CodexErr::InvalidRequest(
            "Guardian expects one review input".to_owned(),
        ));
    };
    let context = pending.context.clone();
    let model = &step.settings.model_info;
    let history = session
        .vrs_history()
        .await
        .map_err(crate::session::vrs_input::vrs_error_to_codex)?
        .for_prompt_annotated(
            &model.input_modalities,
            session.services.image_store.as_ref(),
        )
        .await;
    // Use the history that will actually reach the model.
    let context = PreparedReviewContext::prepare(context, pending.elastic.as_ref(), &history)
        .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
    let prompt = build_prompt(
        history
            .into_iter()
            .map(codex_history::ResponseItemEnvelope::into_item)
            .collect(),
        step,
        session.top_level_instructions(step).await,
    );
    let metadata = session
        .responses_metadata(step, CodexResponsesRequestKind::Turn)
        .await;
    let mut request = session.services.model_client.build_responses_request(
        &prompt,
        model,
        /*effort*/ None,
        ReasoningSummary::None,
        /*service_tier*/ None,
        &metadata,
        /*include_internal*/ true,
    )?;
    // The pending call is budgeted as evidence. Reserve only its replay schema here.
    if let Some(declaration) = &metadata.guardian_replay_tool
        && let Some(call) = pending.context.pending_tool_call()
    {
        request.tools = Some(crate::client::guardian_replay_tools(
            declaration,
            request.input.iter().chain([call]),
        )?);
    }
    let mut existing = super::request_budget::estimate_request_tokens(&request)
        .max(usize::try_from(session.get_total_token_usage().await).unwrap_or(usize::MAX));
    // These reminders are appended after the accepted input. Reserve their full
    // serialized cost before choosing optional evidence, even if the time
    // reminder's interval ultimately suppresses it.
    if step
        .turn
        .config
        .features
        .enabled(Feature::CurrentTimeReminder)
        && step.turn.config.current_time_reminder.is_some()
    {
        let reminder = session.current_time_reminder_message(chrono::Utc::now(), step)?;
        existing = existing.saturating_add(review_input_tokens(&reminder));
    }
    if matches!(
        &session.agent_runtime,
        crate::agent::host::AgentRuntimeServices::Controller
    ) && let Some(reminder) = session
        .services
        .agent_control
        .pending_budget_reminder(session.thread_id(), &session.current_window_id().await)
        .await
    {
        let reminder = session.budget_reminder_item(&reminder);
        existing = existing.saturating_add(review_input_tokens(&reminder));
    }
    // Reserve the real input annotations as well as the shared content cost.
    // Removing optional items can only reduce this metadata. The remaining
    // margin covers IDs and timestamps assigned when recording the message.
    let mut framing = session.response_item_from_user_input(content);
    if let ResponseItem::Message { content, .. } = &mut framing {
        content.clear();
    }
    let budget = RequestBudget {
        max_input_tokens: effective_input_token_limit(model, step.turn.config.model_context_window)
            .saturating_sub(super::request_budget::INPUT_TOKEN_MARGIN),
        existing_context_tokens: existing.saturating_add(review_input_tokens(&framing)),
    };
    let mut context = context
        .enforce_budget(budget, history_truncation)
        .map_err(|error| {
            session
                .services
                .thread_extension_data
                .insert(super::request_budget::ExhaustedReviewBudget::Detected);
            match error {
                codex_guardian_context::SectionError::EvidenceLimitExceeded { .. } => {
                    CodexErr::ContextWindowExceeded
                }
                error => CodexErr::InvalidRequest(error.to_string()),
            }
        })?;
    // FCC: there is no compaction pass that could admit more, so optional evidence takes the
    // fitting prefix now; the rest stays unread for a later review.
    let attachments = &session.services.thread_extension_data;
    let optional = &pending.optional;
    let (included, notice) = if optional.items.is_empty() && !optional.has_more {
        (0, None)
    } else {
        let available = budget
            .max_input_tokens
            .saturating_sub(budget.existing_context_tokens)
            .saturating_sub(context.estimated_tokens());
        optional
            .select(available, HistoryTruncation::Allow, &context)
            .inspect_err(|_| {
                attachments.insert(super::request_budget::ExhaustedReviewBudget::Detected);
            })?
    };
    for (section, cost) in context.section_costs() {
        for (measurement, value) in cost.measurements() {
            session
                .services
                .session_telemetry
                .histogram_with_boundaries(
                    codex_guardian_context::SECTION_COST_METRIC,
                    i64::try_from(value).unwrap_or(i64::MAX),
                    codex_guardian_context::SECTION_COST_BOUNDARIES,
                    &[
                        ("target", "sync"),
                        ("section", section),
                        ("measurement", measurement),
                    ],
                );
        }
    }
    let truncated = std::mem::take(&mut context.truncated);
    let observations = std::mem::take(&mut context.truncations);
    match context.clone().into_annotated_user_inputs() {
        Ok((user_input, metadata)) => {
            let user_input = user_input
                .into_iter()
                .map(|item| match item {
                    UserInput::Text {
                        text,
                        text_elements,
                    } => Ok(ResolvedUserInput::Text {
                        text,
                        text_elements,
                    }),
                    UserInput::Image { image, detail } => Ok(ResolvedUserInput::Image {
                        image: image.into(),
                        detail,
                    }),
                    _ => Err(CodexErr::InvalidRequest(
                        "Unsupported Guardian input content".to_owned(),
                    )),
                })
                .collect::<CodexResult<Vec<_>>>()?;
            if metadata.is_some() {
                input[0] = TurnInput::ResponseItem(codex_history::ResponseItemEnvelope {
                    item: session.response_item_from_user_input(&user_input),
                    metadata,
                });
            } else if let TurnInput::UserInput { content, .. } = &mut input[0] {
                *content = user_input;
            }
        }
        Err(codex_guardian_context::SectionError::UnsupportedDelivery {
            section: "conversation_transcript" | "planned_action",
        }) => {
            *input = context
                .into_annotated_messages()
                .into_iter()
                .map(|mut envelope| {
                    // Preserve the ordinary user-content annotations on each text segment;
                    // native evidence retains its original identity and ciphertext.
                    if let ResponseItem::Message { role, content, .. } = &envelope.item
                        && role == "user"
                    {
                        let user_input = content
                            .iter()
                            .map(|item| match item {
                                ContentItem::InputText { text } => {
                                    Ok(ResolvedUserInput::text(text.clone()))
                                }
                                ContentItem::InputImage { image, detail } => {
                                    Ok(ResolvedUserInput::Image {
                                        image: std::sync::Arc::new(image.clone()),
                                        detail: *detail,
                                    })
                                }
                                ContentItem::OutputText { .. } | ContentItem::InputAudio { .. } => {
                                    Err(CodexErr::InvalidRequest(
                                        "Unsupported Guardian input content".to_owned(),
                                    ))
                                }
                            })
                            .collect::<CodexResult<Vec<_>>>()?;
                        envelope.item = session.response_item_from_user_input(&user_input);
                    }
                    Ok(TurnInput::ResponseItem(envelope))
                })
                .collect::<CodexResult<Vec<_>>>()?;
        }
        Err(error) => return Err(CodexErr::InvalidRequest(error.to_string())),
    }
    if let Some(selection) = session
        .services
        .thread_extension_data
        .get::<ReviewResponseSelection>()
    {
        selection.record_truncation(truncated);
    }
    // Match async classification accounting: one count per component/disposition
    // for this accepted input, with byte totals across all reduction stages.
    let mut truncations: BTreeMap<(&str, &str), (usize, usize)> = BTreeMap::new();
    for observation in observations {
        let disposition = if observation.retained_bytes == 0 {
            "omitted"
        } else {
            "truncated"
        };
        let totals = truncations
            .entry((observation.component, disposition))
            .or_default();
        totals.0 = totals.0.saturating_add(observation.original_bytes);
        totals.1 = totals.1.saturating_add(observation.retained_bytes);
    }
    for ((component, disposition), (original_bytes, retained_bytes)) in truncations {
        session.services.session_telemetry.counter(
            codex_otel::GUARDIAN_REVIEW_TRUNCATION_METRIC,
            /*inc*/ 1,
            &[("component", component), ("disposition", disposition)],
        );
        for (measurement, bytes) in [
            ("original", original_bytes),
            ("retained", retained_bytes),
            ("omitted", original_bytes.saturating_sub(retained_bytes)),
        ] {
            session
                .services
                .session_telemetry
                .histogram_with_boundaries(
                    codex_otel::GUARDIAN_REVIEW_TRUNCATION_BYTES_METRIC,
                    i64::try_from(bytes).unwrap_or(i64::MAX),
                    codex_guardian_context::SECTION_COST_BOUNDARIES,
                    &[
                        ("component", component),
                        ("disposition", disposition),
                        ("measurement", measurement),
                    ],
                );
        }
    }
    let evidence = optional.items[..included]
        .iter()
        .cloned()
        .chain(notice)
        .map(|item| TurnInput::ResponseItem(ResponseItemEnvelope::new(item)));
    input.splice(..0, evidence);
    attachments.insert(AdmittedReviewInputs(included));
    attachments.remove::<PendingReviewContext>();
    attachments.remove::<super::request_budget::ExhaustedReviewBudget>();
    Ok(())
}

#[cfg(test)]
#[path = "input_budget_tests.rs"]
mod tests;
