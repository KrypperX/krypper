use super::*;
use crate::brain::parse::{parse_responses_decision, responses_token_usage};

/// Provider families that use the OpenAI Responses protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponsesProvider {
    /// OpenAI Responses.
    OpenAi,
    /// xAI Responses.
    Xai,
}

impl ResponsesProvider {
    pub(super) fn model_provider(self) -> ModelProvider {
        match self {
            Self::OpenAi => ModelProvider::OpenAi,
            Self::Xai => ModelProvider::Xai,
        }
    }

    pub(in crate::brain) fn endpoint(self) -> &'static str {
        match provider_descriptor(self.model_provider()).endpoint {
            ProviderEndpoint::Fixed(url) => url,
            _ => unreachable!("Responses provider descriptors use fixed endpoints"),
        }
    }
}

/// Bounded OpenAI-compatible Responses decision source with extensions.
pub struct ResponsesDecisionSource {
    provider: ResponsesProvider,
    text_deltas_supported: bool,
    final_usage_enabled: bool,
    last_token_usage: Option<ModelTokenUsage>,
    pub(super) core: HostedSourceCore,
}

impl ResponsesDecisionSource {
    pub(super) fn supports_builtin_final_usage(&self) -> bool {
        self.provider == ResponsesProvider::OpenAi
            && self.core.endpoint == ResponsesProvider::OpenAi.endpoint()
    }

    pub(super) fn enable_reported_usage(&mut self) {
        self.final_usage_enabled = true;
    }

    pub(super) fn take_reported_usage(&mut self) -> Option<ModelTokenUsage> {
        self.last_token_usage.take()
    }

    pub(super) fn supports_cli_text_deltas(&self) -> bool {
        self.text_deltas_supported
    }

    /// Opt-in provider SSE text delivery. No action is selected or executed here.
    /// The normal bounded decision path remains authoritative.
    #[allow(dead_code)] // reserved for an opt-in text-only SSE caller; no CLI surface yet
    pub(crate) fn stream_text_deltas<F>(
        &self,
        goal: &str,
        observations: &[WorkspaceObservation],
        project_guidance: Option<&str>,
        on_text: F,
    ) -> Result<(), ModelError>
    where
        F: FnMut(String) -> Result<(), ModelError>,
    {
        let provider = self.provider.model_provider();
        let request = build_responses_request_with_extensions(
            &self.core.model,
            provider,
            goal,
            observations,
            self.core.remaining_decisions,
            project_guidance,
            &self.core.extension_declarations,
        )?;
        post_responses_text_stream(
            &self.core.agent,
            provider,
            &self.core.endpoint,
            &self.core.api_key,
            &request,
            on_text,
        )
    }

    /// Opt-in native SSE decision. Provider calls are assembled before the
    /// existing schema validator selects an action; no tool is executed here.
    /// This does not replace the default bounded decision path.
    pub(crate) fn stream_validated_action<F>(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        project_guidance: Option<&str>,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
        mut on_text: F,
    ) -> Result<DecisionSelection, ModelError>
    where
        F: FnMut(String) -> Result<(), ModelError>,
    {
        self.last_token_usage = None;
        if task_cancellation_requested(cancellation) {
            return Ok(DecisionSelection {
                action: WorkspaceAction::Cancel,
                tool_call_id: None,
            });
        }
        let remaining = self.core.consume_decision_budget()?;
        let provider = self.provider.model_provider();
        let request = build_responses_request_with_extensions(
            &self.core.model,
            provider,
            goal,
            observations,
            remaining,
            project_guidance,
            &self.core.extension_declarations,
        )?;
        let request = super::enable_responses_streaming(&request)?;
        let advertised_tools = AdvertisedToolNames::from_request(&request)?;
        if task_cancellation_requested(cancellation) {
            return Ok(DecisionSelection {
                action: WorkspaceAction::Cancel,
                tool_call_id: None,
            });
        }
        let mut assembly =
            super::streaming::ResponsesFinalActions::new(1, MAX_STREAMED_TOOL_ARGUMENT_BYTES);
        let mut final_calls = None;
        let mut final_usage = None;
        let collect_usage = self.final_usage_enabled && provider == ModelProvider::OpenAi;
        let mut transport_done = false;
        super::post_hosted_sse_with_headers_cancellation(
            &self.core.agent,
            provider,
            &self.core.endpoint,
            &self.core.api_key,
            &[],
            &request,
            cancellation,
            |frame| {
                // The optional transport sentinel is only valid after the
                // response has completed; it must never hide truncation.
                if frame.data.trim() == "[DONE]" {
                    if final_calls.is_none() || transport_done {
                        return Err(ModelError::ProviderInvalidToolCall(
                            provider,
                            "unexpected streaming transport sentinel",
                        ));
                    }
                    transport_done = true;
                    return Ok(());
                }
                // A transport sentinel is terminal. Reject any subsequent
                // event, including an additional sentinel or text delta.
                // Never forward text after response completion either.
                if transport_done || final_calls.is_some() {
                    return Err(ModelError::ProviderInvalidToolCall(
                        provider,
                        "event received after response completion",
                    ));
                }
                let completed_calls = assembly.consume_with_metadata(&frame).map_err(|_| {
                    ModelError::ProviderInvalidToolCall(provider, "invalid streaming tool call")
                })?;
                let text = super::streaming::provider_text_delta(&frame);
                if frame.event.as_deref() == Some("response.output_text.delta") && text.is_none() {
                    return Err(ModelError::ProviderInvalidJson(provider));
                }
                if let Some(text) = text {
                    on_text(text)?;
                }
                if let Some(calls) = completed_calls {
                    if collect_usage {
                        final_usage = serde_json::from_str::<Value>(&frame.data)
                            .ok()
                            .and_then(|event| responses_token_usage(&event["response"]));
                    }
                    final_calls = Some(calls);
                }
                Ok(())
            },
        )?;
        if task_cancellation_requested(cancellation) {
            return Ok(DecisionSelection {
                action: WorkspaceAction::Cancel,
                tool_call_id: None,
            });
        }
        let calls = final_calls.ok_or(ModelError::ProviderInvalidToolCall(
            provider,
            "stream ended before response completion",
        ))?;
        if calls.len() != 1 {
            return Err(ModelError::ProviderInvalidToolCall(
                provider,
                "expected exactly one tool call",
            ));
        }
        let (tool_call_id, name, arguments) =
            calls
                .into_iter()
                .next()
                .ok_or(ModelError::ProviderInvalidToolCall(
                    provider,
                    "missing tool call",
                ))?;
        let action = action_from_provider_call(provider, &name, &arguments, &advertised_tools)?;
        self.last_token_usage = final_usage;
        Ok(DecisionSelection {
            action,
            tool_call_id,
        })
    }

    pub(crate) fn new(
        model: impl Into<String>,
        provider: ResponsesProvider,
        api_key: String,
        action_budget: usize,
    ) -> Self {
        Self::with_url(
            model,
            provider,
            api_key,
            action_budget,
            provider.endpoint().to_owned(),
            &[],
            true,
        )
    }

    pub(crate) fn with_profile_endpoint(
        model: impl Into<String>,
        api_key: String,
        action_budget: usize,
        endpoint: String,
    ) -> Self {
        Self::with_url(
            model,
            ResponsesProvider::OpenAi,
            api_key,
            action_budget,
            endpoint,
            &[],
            false,
        )
    }

    #[cfg(test)]
    pub(crate) fn with_endpoint(
        model: impl Into<String>,
        provider: ResponsesProvider,
        api_key: impl Into<String>,
        action_budget: usize,
        endpoint: String,
    ) -> Self {
        Self::with_url(model, provider, api_key, action_budget, endpoint, &[], true)
    }

    /// Create a source that advertises host-authorized extension declarations.
    pub fn with_endpoint_and_extensions(
        model: impl Into<String>,
        provider: ResponsesProvider,
        api_key: impl Into<String>,
        action_budget: usize,
        endpoint: String,
        extension_declarations: &[Value],
    ) -> Self {
        Self::with_url(
            model,
            provider,
            api_key,
            action_budget,
            endpoint,
            extension_declarations,
            true,
        )
    }

    fn with_url(
        model: impl Into<String>,
        provider: ResponsesProvider,
        api_key: impl Into<String>,
        action_budget: usize,
        endpoint: String,
        extension_declarations: &[Value],
        text_deltas_supported: bool,
    ) -> Self {
        Self {
            provider,
            text_deltas_supported,
            final_usage_enabled: false,
            last_token_usage: None,
            core: HostedSourceCore::new(
                model,
                api_key,
                action_budget,
                endpoint,
                extension_declarations,
            ),
        }
    }

    fn choose(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        project_guidance: Option<&str>,
    ) -> Result<DecisionSelection, ModelError> {
        self.choose_with_streaming(
            goal,
            observations,
            project_guidance,
            self.provider
                .model_provider()
                .capabilities()
                .native_decision_streaming
                && stream_flag_enabled(std::env::var_os("REJENTT_RESPONSES_STREAM").as_deref()),
        )
    }

    fn choose_with_streaming(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        project_guidance: Option<&str>,
        streaming: bool,
    ) -> Result<DecisionSelection, ModelError> {
        self.last_token_usage = None;
        if streaming {
            return self.stream_validated_action(
                goal,
                observations,
                project_guidance,
                None,
                |_| Ok(()),
            );
        }
        let remaining = self.core.consume_decision_budget()?;
        let provider = self.provider.model_provider();
        let request = build_responses_request_with_extensions(
            &self.core.model,
            provider,
            goal,
            observations,
            remaining,
            project_guidance,
            &self.core.extension_declarations,
        )?;
        let advertised_tools = AdvertisedToolNames::from_request(&request)?;
        let response = post_hosted(
            &self.core.agent,
            provider,
            &self.core.endpoint,
            &self.core.api_key,
            None,
            &request,
        )?;
        let (selection, usage) = parse_responses_decision(&response, provider, &advertised_tools)?;
        if self.final_usage_enabled {
            self.last_token_usage = usage;
        }
        Ok(selection)
    }

    fn choose_with_cancellation(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        project_guidance: Option<&str>,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<DecisionSelection, ModelError> {
        if task_cancellation_requested(cancellation) {
            return Ok(DecisionSelection {
                action: WorkspaceAction::Cancel,
                tool_call_id: None,
            });
        }
        if cancellation.is_none() {
            return self.choose(goal, observations, project_guidance);
        }
        let streaming = self
            .provider
            .model_provider()
            .capabilities()
            .native_decision_streaming
            && stream_flag_enabled(std::env::var_os("REJENTT_RESPONSES_STREAM").as_deref());
        if streaming {
            self.stream_validated_action(goal, observations, project_guidance, cancellation, |_| {
                Ok(())
            })
        } else {
            self.choose_with_streaming(goal, observations, project_guidance, false)
        }
    }

    #[cfg(test)]
    pub(crate) fn choose_with_streaming_for_test(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        project_guidance: Option<&str>,
        streaming: bool,
    ) -> Result<WorkspaceAction, ModelError> {
        self.choose_with_streaming(goal, observations, project_guidance, streaming)
            .map(|selection| selection.action)
    }
}

super::impl_hosted_bounded_decision_source!(ResponsesDecisionSource);
