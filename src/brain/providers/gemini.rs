use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GeminiModelName(String);

impl GeminiModelName {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for GeminiModelName {
    type Error = &'static str;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if value.is_empty()
            || value.len() > 256
            || matches!(value, "." | "..")
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err("Gemini model name must be one safe path component");
        }
        Ok(Self(value.to_owned()))
    }
}

/// Bounded Gemini decision source with optional extension declarations.
pub struct GeminiDecisionSource {
    pub(super) core: HostedSourceCore,
    stream_endpoint: Option<String>,
}

impl GeminiDecisionSource {
    pub(crate) fn new(
        model: impl Into<String>,
        api_key: String,
        action_budget: usize,
    ) -> Result<Self, &'static str> {
        let model = model.into();
        let endpoint = super::gemini_generate_content_endpoint(&model)?;
        let stream_endpoint = format!(
            "{}:streamGenerateContent?alt=sse",
            endpoint
                .strip_suffix(":generateContent")
                .ok_or("invalid Gemini endpoint")?
        );
        let mut source = Self::with_url(model, api_key, action_budget, endpoint, &[]);
        source.stream_endpoint = Some(stream_endpoint);
        Ok(source)
    }

    pub(crate) fn with_profile_endpoint(
        model: impl Into<String>,
        api_key: String,
        action_budget: usize,
        endpoint: String,
    ) -> Result<Self, &'static str> {
        let model = model.into();
        GeminiModelName::try_from(model.as_str())?;
        super::validate_endpoint(&endpoint).map_err(|_| "invalid Gemini profile endpoint")?;
        Ok(Self::with_url(model, api_key, action_budget, endpoint, &[]))
    }

    #[cfg(test)]
    pub(crate) fn with_endpoint(
        model: impl Into<String>,
        api_key: impl Into<String>,
        action_budget: usize,
        endpoint: String,
    ) -> Self {
        Self::with_url(model, api_key.into(), action_budget, endpoint, &[])
    }

    #[cfg(test)]
    pub(crate) fn with_stream_endpoint_for_test(endpoint: String, stream_endpoint: String) -> Self {
        let mut source = Self::with_endpoint("test-model", "local-gemini-key", 1, endpoint);
        source.stream_endpoint = Some(stream_endpoint);
        source
    }

    #[cfg(test)]
    pub(crate) fn with_stream_endpoint_and_extensions_for_test(
        endpoint: String,
        stream_endpoint: String,
        extension_declarations: &[Value],
    ) -> Self {
        let mut source = Self::with_endpoint_and_extensions(
            "test-model",
            "local-gemini-key",
            1,
            endpoint,
            extension_declarations,
        );
        source.stream_endpoint = Some(stream_endpoint);
        source
    }

    #[cfg(test)]
    pub(super) fn configured_stream_endpoint(&self) -> Option<&str> {
        self.stream_endpoint.as_deref()
    }

    /// Create a source that advertises host-authorized extension declarations.
    pub fn with_endpoint_and_extensions(
        model: impl Into<String>,
        api_key: impl Into<String>,
        action_budget: usize,
        endpoint: String,
        extension_declarations: &[Value],
    ) -> Self {
        Self::with_url(
            model,
            api_key.into(),
            action_budget,
            endpoint,
            extension_declarations,
        )
    }

    fn with_url(
        model: impl Into<String>,
        api_key: String,
        action_budget: usize,
        endpoint: String,
        extension_declarations: &[Value],
    ) -> Self {
        Self {
            stream_endpoint: None,
            core: HostedSourceCore::new(
                model,
                api_key,
                action_budget,
                endpoint,
                extension_declarations,
            ),
        }
    }

    pub(super) fn choose_with_streaming(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        project_guidance: Option<&str>,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
        streaming: bool,
    ) -> Result<DecisionSelection, ModelError> {
        if task_cancellation_requested(cancellation) {
            return Ok(DecisionSelection {
                action: WorkspaceAction::Cancel,
                tool_call_id: None,
            });
        }
        let remaining = self.core.consume_decision_budget()?;
        let request = super::build_gemini_request_with_extensions(
            &self.core.model,
            goal,
            observations,
            remaining,
            project_guidance,
            &self.core.extension_declarations,
        )?;
        let advertised_tools = AdvertisedToolNames::from_request(&request)?;
        if let Some(endpoint) = self.stream_endpoint.as_deref().filter(|_| streaming) {
            let mut assembled = super::streaming::GeminiStream::default();
            super::post_hosted_sse_with_headers_cancellation(
                &self.core.agent,
                ModelProvider::Gemini,
                endpoint,
                &self.core.api_key,
                &[],
                &request,
                cancellation,
                |frame| assembled.push(frame),
            )?;
            if task_cancellation_requested(cancellation) {
                return Ok(DecisionSelection {
                    action: WorkspaceAction::Cancel,
                    tool_call_id: None,
                });
            }
            return super::parse_gemini_response_with_metadata(
                &assembled.finish()?,
                &advertised_tools,
            );
        }
        let response = super::post_hosted(
            &self.core.agent,
            ModelProvider::Gemini,
            &self.core.endpoint,
            &self.core.api_key,
            None,
            &request,
        )?;
        super::parse_gemini_response_with_metadata(&response, &advertised_tools)
    }

    #[cfg(test)]
    pub(crate) fn choose_action_streaming_for_test(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        project_guidance: Option<&str>,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
    ) -> WorkspaceAction {
        self.choose_with_streaming(goal, observations, project_guidance, cancellation, true)
            .map(|selection| selection.action)
            .unwrap_or_else(super::action_from_error)
    }

    fn choose_with_cancellation(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        project_guidance: Option<&str>,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<DecisionSelection, ModelError> {
        self.choose_with_streaming(
            goal,
            observations,
            project_guidance,
            cancellation,
            stream_flag_enabled(std::env::var_os("REJENTT_GEMINI_STREAM").as_deref()),
        )
    }
}

super::impl_hosted_bounded_decision_source!(GeminiDecisionSource);
