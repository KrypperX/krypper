use super::{
    CloudflareAccountId, CloudflareGatewayId, OpenAiCompatibleCredentials, OpenAiCompatibleParts,
    OpenAiCompatibleProvider,
};

#[test]
fn built_in_provider_selectors_remain_complete_and_case_sensitive() {
    let selectors = [
        "ollama",
        "gemini",
        "openai",
        "xai",
        "anthropic",
        "cloudflare",
        "cloudflare-ai-gateway",
        "groq",
        "openrouter",
        "deepseek",
        "zai",
        "mistral",
        "nvidia_nim",
    ];

    for selector in selectors {
        assert!(
            super::ModelProvider::parse(selector).is_some(),
            "missing existing provider selector {selector}"
        );
    }
    assert!(super::ModelProvider::parse("OpenAI").is_none());
    assert!(super::ModelProvider::parse("unknown-provider").is_none());
}

#[test]
fn decision_source_registry_rejects_duplicate_adapter_ids() {
    use super::{
        AdapterId, ProviderDecisionSource, ProviderDecisionSourceRegistry, ProviderSourceConfig,
    };

    fn unused_factory(
        _config: ProviderSourceConfig,
    ) -> Result<Box<dyn ProviderDecisionSource>, &'static str> {
        Err("duplicate factory must not be called")
    }

    let mut registry = ProviderDecisionSourceRegistry::new();
    registry
        .register(AdapterId::new("fake"), unused_factory)
        .expect("first registration succeeds");

    assert_eq!(
        registry.register(AdapterId::new("fake"), unused_factory),
        Err(super::ProviderDecisionSourceRegistryError::DuplicateAdapter(AdapterId::new("fake")))
    );
}

#[test]
fn decision_source_registry_rejects_missing_adapter_ids() {
    use super::{AdapterId, ProviderDecisionSourceRegistry, ProviderSourceConfig};

    let registry = ProviderDecisionSourceRegistry::new();
    let error = match registry.create_with_adapter(
        AdapterId::new("missing"),
        ProviderSourceConfig::new(
            super::ModelProvider::Ollama,
            "fake-model".to_owned(),
            1,
            "127.0.0.1:11434".parse().expect("socket address"),
            super::ProviderSourceCredentials::None,
        ),
    ) {
        Err(error) => error,
        Ok(_) => panic!("missing adapter is rejected"),
    };

    assert_eq!(
        error,
        super::ProviderDecisionSourceRegistryError::MissingAdapter(AdapterId::new("missing"))
    );
}

#[test]
fn decision_source_registry_builds_and_forwards_a_fake_adapter() {
    use super::{
        AdapterId, ModelDecisionSource, ProviderDecisionSource, ProviderDecisionSourceRegistry,
        ProviderSourceConfig,
    };
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction, WorkspaceObservation};

    struct FakeDecisionSource;

    impl BoundedDecisionSource for FakeDecisionSource {
        fn choose_action(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
        ) -> WorkspaceAction {
            WorkspaceAction::Cancel
        }
    }

    impl ProviderDecisionSource for FakeDecisionSource {
        fn supports_token_usage(&self) -> bool {
            true
        }

        fn take_token_usage(&mut self) -> Option<super::ModelTokenUsage> {
            Some(super::ModelTokenUsage {
                prompt_tokens: Some(3),
                completion_tokens: Some(2),
                total_tokens: Some(5),
                cached_prompt_tokens: None,
                reasoning_completion_tokens: None,
            })
        }
    }

    fn fake_source_factory(
        _config: ProviderSourceConfig,
    ) -> Result<Box<dyn ProviderDecisionSource>, &'static str> {
        Ok(Box::new(FakeDecisionSource))
    }

    let adapter_id = AdapterId::new("fake");
    let mut registry = ProviderDecisionSourceRegistry::new();
    registry
        .register(adapter_id, fake_source_factory)
        .expect("fake adapter registration succeeds");
    let mut source: ModelDecisionSource = registry
        .create_with_adapter(
            adapter_id,
            ProviderSourceConfig::new(
                super::ModelProvider::Ollama,
                "fake-model".to_owned(),
                1,
                "127.0.0.1:11434".parse().expect("socket address"),
                super::ProviderSourceCredentials::None,
            ),
        )
        .expect("fake adapter is built");

    assert_eq!(source.adapter_id(), adapter_id);
    assert_eq!(
        source.choose_action("ignored", &[]),
        WorkspaceAction::Cancel
    );
    assert!(!source.supports_text_deltas());
    assert!(source.supports_token_usage());
    assert_eq!(
        source.take_token_usage(),
        Some(super::ModelTokenUsage {
            prompt_tokens: Some(3),
            completion_tokens: Some(2),
            total_tokens: Some(5),
            cached_prompt_tokens: None,
            reasoning_completion_tokens: None,
        })
    );
}

#[test]
fn model_decision_source_forwards_text_chunks_through_compacted_observations() {
    use super::{AdapterId, ModelDecisionSource, ModelTokenUsage, ProviderDecisionSource};
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction, WorkspaceObservation};
    use crate::brain::ModelError;
    use crate::{DecisionSelection, ToolCallId};
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    let received_observation = Rc::new(RefCell::new(None));
    struct TextDecisionSource {
        received_observation: Rc<RefCell<Option<String>>>,
        usage: Option<ModelTokenUsage>,
    }
    impl BoundedDecisionSource for TextDecisionSource {
        fn choose_action(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
        ) -> WorkspaceAction {
            WorkspaceAction::Cancel
        }
    }
    impl ProviderDecisionSource for TextDecisionSource {
        fn take_token_usage(&mut self) -> Option<ModelTokenUsage> {
            self.usage.take()
        }

        fn supports_text_deltas(&self) -> bool {
            true
        }

        fn choose_action_with_text_deltas(
            &mut self,
            _goal: &str,
            observations: &[WorkspaceObservation],
            _guidance: Option<&str>,
            _cancellation: Option<&std::sync::atomic::AtomicBool>,
            on_text: &mut dyn FnMut(String),
        ) -> Result<DecisionSelection, ModelError> {
            let WorkspaceObservation::FileRead { contents, .. } = &observations[0] else {
                panic!("the provider receives the bounded observation view");
            };
            *self.received_observation.borrow_mut() = Some(contents.clone());
            self.usage = Some(ModelTokenUsage {
                prompt_tokens: Some(10),
                completion_tokens: Some(2),
                total_tokens: Some(12),
                cached_prompt_tokens: None,
                reasoning_completion_tokens: None,
            });
            on_text("first".to_owned());
            on_text(" second".to_owned());
            Ok(DecisionSelection {
                action: WorkspaceAction::Complete {
                    result: "validated result".to_owned(),
                },
                tool_call_id: Some(ToolCallId::parse("call_live_text").unwrap()),
            })
        }
    }

    let mut source = ModelDecisionSource::from_source_for_test(
        AdapterId::new("text-test"),
        TextDecisionSource {
            received_observation: Rc::clone(&received_observation),
            usage: None,
        },
    );
    source
        .set_observation_context_budget(1_024)
        .expect("configure bounded context");
    let observations = [WorkspaceObservation::FileRead {
        path: PathBuf::from("src/evidence.rs"),
        contents: format!("beginning\n{}\nending", "older detail\n".repeat(3_000)),
    }];
    let original = observations.clone();
    let mut chunks = Vec::new();

    assert!(source.supports_text_deltas());
    let selection = source.choose_action_with_text_deltas(
        "keep the task goal",
        &observations,
        Some("retain project guidance"),
        None,
        &mut |text| chunks.push(text),
    );

    assert_eq!(chunks, ["first", " second"]);
    assert_eq!(
        selection.action,
        WorkspaceAction::Complete {
            result: "validated result".to_owned()
        }
    );
    assert_eq!(
        selection.tool_call_id.as_ref().map(ToolCallId::as_str),
        Some("call_live_text")
    );
    assert!(received_observation
        .borrow()
        .as_ref()
        .expect("provider receives observations")
        .contains("Krypper context note: text compacted"));
    assert_eq!(observations, original);
    assert!(source.last_observation_compaction.is_some());

    // An unread report belongs to the previous decision, not a new call
    // cancelled before the adapter receives or compacts any input.
    let cancelled = std::sync::atomic::AtomicBool::new(true);
    let selection = source.choose_action_with_text_deltas(
        "cancelled streamed decision",
        &observations,
        None,
        Some(&cancelled),
        &mut |_| panic!("pre-cancelled decision must not emit text"),
    );
    assert_eq!(selection.action, WorkspaceAction::Cancel);
    assert!(selection.tool_call_id.is_none());
    assert!(source.take_observation_compaction().is_none());
    assert_eq!(source.take_token_usage(), None);

    source.choose_action_with_text_deltas("new decision", &observations, None, None, &mut |_| {});
    assert!(source.last_observation_compaction.is_some());
    assert_eq!(
        source.choose_action_with_cancellation(
            "cancelled decision",
            &observations,
            None,
            Some(&cancelled)
        ),
        WorkspaceAction::Cancel,
    );
    assert!(source.take_observation_compaction().is_none());
    assert_eq!(source.take_token_usage(), None);

    source.choose_action_with_text_deltas("provider usage", &observations, None, None, &mut |_| {});
    assert_eq!(source.take_token_usage().unwrap().total_tokens, Some(12));

    source.choose_action_with_text_deltas(
        "another decision",
        &observations,
        None,
        None,
        &mut |_| {},
    );
    source.set_observation_context_budget(1).unwrap();
    let rejected = source.choose_action_with_text_deltas(
        "context cannot fit",
        &observations,
        None,
        None,
        &mut |_| panic!("decision without a valid context must not emit text"),
    );
    assert!(matches!(
        rejected.action,
        WorkspaceAction::Unsupported { .. }
    ));
    assert_eq!(source.take_token_usage(), None);
}

#[test]
fn model_decision_source_maps_text_stream_provider_errors_to_typed_failures() {
    use super::{AdapterId, ModelDecisionSource, ProviderDecisionSource};
    use crate::agent_loop::{
        BoundedDecisionSource, DecisionFailureCode, WorkspaceAction, WorkspaceObservation,
    };
    use crate::brain::{ModelError, ModelProvider};
    use crate::DecisionSelection;

    struct FailingTextDecisionSource;
    impl BoundedDecisionSource for FailingTextDecisionSource {
        fn choose_action(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
        ) -> WorkspaceAction {
            WorkspaceAction::Cancel
        }
    }
    impl ProviderDecisionSource for FailingTextDecisionSource {
        fn supports_text_deltas(&self) -> bool {
            true
        }

        fn choose_action_with_text_deltas(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
            _guidance: Option<&str>,
            _cancellation: Option<&std::sync::atomic::AtomicBool>,
            _on_text: &mut dyn FnMut(String),
        ) -> Result<DecisionSelection, ModelError> {
            Err(ModelError::ProviderTransport(ModelProvider::OpenAi))
        }
    }

    let mut source = ModelDecisionSource::from_source_for_test(
        AdapterId::new("failing-text"),
        FailingTextDecisionSource,
    );
    let selection = source.choose_action_with_text_deltas("goal", &[], None, None, &mut |_| {});

    assert_eq!(
        selection.action.decision_failure_code(),
        Some(DecisionFailureCode::ProviderUnavailable)
    );
}

#[test]
fn observation_context_compaction_changes_only_the_model_facing_observation_view() {
    use super::{AdapterId, ModelDecisionSource, ProviderDecisionSource};
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction, WorkspaceObservation};
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    struct CapturedModelInput {
        goal: String,
        guidance: Option<String>,
        contents: String,
    }
    type CapturedDecision = Rc<RefCell<Option<CapturedModelInput>>>;

    let captured = Rc::new(RefCell::new(None));
    struct FakeDecisionSource {
        captured: CapturedDecision,
    }
    impl BoundedDecisionSource for FakeDecisionSource {
        fn choose_action(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
        ) -> WorkspaceAction {
            WorkspaceAction::Cancel
        }

        fn needs_root_project_guidance(&self) -> bool {
            true
        }

        fn choose_action_with_root_project_guidance(
            &mut self,
            goal: &str,
            observations: &[WorkspaceObservation],
            guidance: Option<&str>,
        ) -> WorkspaceAction {
            let WorkspaceObservation::FileRead { contents, .. } = &observations[0] else {
                panic!("model receives the same structured observation type");
            };
            *self.captured.borrow_mut() = Some(CapturedModelInput {
                goal: goal.to_owned(),
                guidance: guidance.map(str::to_owned),
                contents: contents.clone(),
            });
            WorkspaceAction::Cancel
        }
    }
    impl ProviderDecisionSource for FakeDecisionSource {}

    let adapter = AdapterId::new("context-compaction-test");
    let mut source: ModelDecisionSource = ModelDecisionSource::from_source_for_test(
        adapter,
        FakeDecisionSource {
            captured: Rc::clone(&captured),
        },
    );
    source
        .set_observation_context_budget(1_024)
        .expect("configure a bounded observation view");

    let observations = [WorkspaceObservation::FileRead {
        path: PathBuf::from("src/evidence.rs"),
        contents: format!("beginning\n{}\nending", "older detail\n".repeat(3_000)),
    }];
    let original = observations.clone();
    assert_eq!(
        source.choose_action_with_root_project_guidance(
            "keep the task goal",
            &observations,
            Some("retain this project guidance"),
        ),
        WorkspaceAction::Cancel
    );

    let captured = captured.borrow();
    let captured = captured.as_ref().expect("fake source receives request");
    assert_eq!(captured.goal, "keep the task goal");
    assert_eq!(
        captured.guidance.as_deref(),
        Some("retain this project guidance")
    );
    assert!(captured
        .contents
        .contains("Krypper context note: text compacted"));
    assert_eq!(
        observations, original,
        "Harness-owned source evidence stays unchanged"
    );
    let report = source
        .take_observation_compaction()
        .expect("compaction is reported for the request");
    assert!(report.original_bytes > report.sent_bytes);
    assert_eq!(report.compacted_fields, 1);
}

#[test]
fn decision_source_registry_builds_each_builtin_protocol_adapter() {
    use super::{
        AdapterId, ModelDecisionSource, ModelProvider, OpenAiCompatibleCredentials,
        OpenAiCompatibleProvider, ProviderDecisionSourceRegistry, ProviderSourceConfig,
        ProviderSourceCredentials,
    };

    let registry = ProviderDecisionSourceRegistry::with_builtins();
    let socket = "127.0.0.1:11434".parse().expect("socket address");
    let cases = [
        (
            ModelProvider::Ollama,
            ProviderSourceCredentials::None,
            AdapterId::OLLAMA,
        ),
        (
            ModelProvider::Gemini,
            ProviderSourceCredentials::HostedApiKey("local-test-key".to_owned()),
            AdapterId::GEMINI,
        ),
        (
            ModelProvider::OpenAi,
            ProviderSourceCredentials::HostedApiKey("local-test-key".to_owned()),
            AdapterId::RESPONSES,
        ),
        (
            ModelProvider::Xai,
            ProviderSourceCredentials::HostedApiKey("local-test-key".to_owned()),
            AdapterId::RESPONSES,
        ),
        (
            ModelProvider::Anthropic,
            ProviderSourceCredentials::HostedApiKey("local-test-key".to_owned()),
            AdapterId::ANTHROPIC,
        ),
        (
            ModelProvider::OpenAiCompatible(OpenAiCompatibleProvider::Groq),
            ProviderSourceCredentials::OpenAiCompatible(OpenAiCompatibleCredentials::Groq {
                api_key: "local-test-key".to_owned(),
            }),
            AdapterId::OPENAI_COMPATIBLE,
        ),
    ];

    for (provider, credentials, expected_adapter) in cases {
        let source: ModelDecisionSource = registry
            .create(ProviderSourceConfig::new(
                provider,
                "test-model".to_owned(),
                2,
                socket,
                credentials,
            ))
            .expect("built-in factory creates its source");
        assert_eq!(source.adapter_id(), expected_adapter);
        assert_eq!(
            source.supports_text_deltas(),
            matches!(
                provider,
                ModelProvider::OpenAi | ModelProvider::Xai | ModelProvider::Anthropic
            ),
            "native text previews follow the built-in endpoint contract: {provider:?}"
        );
    }
}

#[test]
fn decision_source_registry_builds_profiles_for_every_existing_protocol_family() {
    use super::{
        AdapterId, DecisionProtocol, ProviderDecisionSourceRegistry, ProviderSourceConfig,
        ProviderSourceCredentials,
    };

    let registry = ProviderDecisionSourceRegistry::with_builtins();
    let socket = "127.0.0.1:11434".parse().expect("socket address");
    let cases = [
        (
            DecisionProtocol::OllamaChat,
            "http://127.0.0.1:11434/api/chat",
            "qwen3",
            ProviderSourceCredentials::None,
            AdapterId::OLLAMA,
        ),
        (
            DecisionProtocol::GeminiGenerateContent,
            "https://models.example/v1beta/models/gemini-2:generateContent",
            "gemini-2",
            ProviderSourceCredentials::HostedApiKey("test-key".to_owned()),
            AdapterId::GEMINI,
        ),
        (
            DecisionProtocol::Responses,
            "https://models.example/v1/responses",
            "gpt-test",
            ProviderSourceCredentials::HostedApiKey("test-key".to_owned()),
            AdapterId::RESPONSES,
        ),
        (
            DecisionProtocol::AnthropicMessages,
            "https://models.example/v1/messages",
            "claude-test",
            ProviderSourceCredentials::HostedApiKey("test-key".to_owned()),
            AdapterId::ANTHROPIC,
        ),
        (
            DecisionProtocol::CompatibleChat,
            "https://models.example/v1/chat/completions",
            "custom-model",
            ProviderSourceCredentials::HostedApiKey("test-key".to_owned()),
            AdapterId::OPENAI_COMPATIBLE,
        ),
    ];

    for (protocol, endpoint, model, credentials, expected_adapter) in cases {
        let source = registry
            .create(ProviderSourceConfig::for_profile(
                protocol,
                endpoint.to_owned(),
                model.to_owned(),
                1,
                socket,
                credentials,
            ))
            .expect("profile uses registered protocol adapter");
        assert_eq!(source.adapter_id(), expected_adapter);
        assert!(
            !source.supports_text_deltas(),
            "configured profile endpoints keep the non-streaming path: {protocol:?}"
        );
    }
}

#[test]
fn decision_source_registry_rejects_credentials_for_a_different_provider() {
    use super::{
        ModelProvider, OpenAiCompatibleCredentials, OpenAiCompatibleProvider,
        ProviderDecisionSourceRegistry, ProviderDecisionSourceRegistryError, ProviderSourceConfig,
        ProviderSourceCredentials,
    };

    let registry = ProviderDecisionSourceRegistry::with_builtins();
    let error = match registry.create(ProviderSourceConfig::new(
        ModelProvider::OpenAiCompatible(OpenAiCompatibleProvider::Groq),
        "test-model".to_owned(),
        1,
        "127.0.0.1:11434".parse().expect("socket address"),
        ProviderSourceCredentials::OpenAiCompatible(OpenAiCompatibleCredentials::OpenRouter {
            api_key: "local-test-key".to_owned(),
        }),
    )) {
        Err(error) => error,
        Ok(_) => panic!("credentials cannot select a different compatible provider"),
    };

    assert_eq!(
        error,
        ProviderDecisionSourceRegistryError::BuildFailed(
            "compatible provider credentials do not match the selected provider"
        )
    );
}

#[test]
fn cloudflare_ai_gateway_credentials_add_the_gateway_header() {
    let credentials = OpenAiCompatibleCredentials::CloudflareAiGateway {
        account_id: CloudflareAccountId::try_from("account-123").expect("valid account ID"),
        api_token: "local-test-token".to_owned(),
        gateway_id: CloudflareGatewayId::try_from("default").expect("valid gateway ID"),
    };

    let OpenAiCompatibleParts {
        provider,
        endpoint,
        api_key: api_token,
        extra_headers: headers,
    } = credentials.into_parts().expect("valid gateway credentials");

    assert_eq!(provider, OpenAiCompatibleProvider::CloudflareAiGateway);
    assert_eq!(
        endpoint,
        "https://api.cloudflare.com/client/v4/accounts/account-123/ai/v1/chat/completions"
    );
    assert_eq!(api_token, "local-test-token");
    assert_eq!(
        headers,
        vec![("cf-aig-gateway-id".to_owned(), "default".to_owned())]
    );
}

#[test]
fn decision_sources_carry_extension_declarations_into_requests() {
    use crate::extensions::{
        authorized_declarations, CapabilityContext, CapabilityGrant, ExtensionAuthority,
        ExtensionDescriptor, ExtensionEffect, ExtensionTool, EXTENSION_CONTRACT_VERSION,
    };
    use uuid::Uuid;

    let task_id = Uuid::new_v4();
    let context = CapabilityContext {
        task_id,
        generation: 1,
        task_authorized: true,
    };
    let grant = CapabilityGrant {
        task_id,
        namespace: "external".into(),
        operation: "read".into(),
        effect: ExtensionEffect::ReadWorkspace,
        generation: 1,
        host_approved: false,
    };
    let tools = [ExtensionTool {
        descriptor: ExtensionDescriptor {
            version: EXTENSION_CONTRACT_VERSION,
            namespace: "external",
            name: "read",
            effect: ExtensionEffect::ReadWorkspace,
            authority: ExtensionAuthority::Task,
        },
        description: "Read approved data",
        parameters: serde_json::json!({"type":"object","properties":{}}),
        grant: &grant,
    }];
    let declarations = authorized_declarations(&tools, context).expect("authorized");
    let endpoint = "http://127.0.0.1:1".to_owned();

    let ollama = super::OllamaDecisionSource::with_endpoint_and_extensions_non_streaming(
        "test-model",
        1,
        "127.0.0.1:1".parse().unwrap(),
        &declarations,
    );
    let gemini = super::GeminiDecisionSource::with_endpoint_and_extensions(
        "test-model",
        "key".to_owned(),
        1,
        endpoint.clone(),
        &declarations,
    );
    let responses = super::ResponsesDecisionSource::with_endpoint_and_extensions(
        "test-model",
        super::ResponsesProvider::OpenAi,
        "key",
        1,
        endpoint.clone(),
        &declarations,
    );
    let anthropic = super::AnthropicDecisionSource::with_endpoint_and_extensions(
        "test-model",
        "key",
        1,
        endpoint.clone(),
        &declarations,
    );
    let compatible = super::OpenAiCompatibleDecisionSource::with_endpoint_and_extensions(
        "test-model",
        OpenAiCompatibleProvider::Groq,
        "key",
        1,
        endpoint,
        &declarations,
    );

    let requests = [
        crate::brain::build_chat_request_with_extensions(
            "test-model",
            "goal",
            &[],
            1,
            None,
            &ollama.extension_declarations,
        ),
        crate::brain::build_gemini_request_with_extensions(
            "test-model",
            "goal",
            &[],
            1,
            None,
            &gemini.core.extension_declarations,
        ),
        crate::brain::build_responses_request_with_extensions(
            "test-model",
            super::ModelProvider::OpenAi,
            "goal",
            &[],
            1,
            None,
            &responses.core.extension_declarations,
        ),
        crate::brain::build_anthropic_request_with_extensions(
            "test-model",
            "goal",
            &[],
            1,
            None,
            &anthropic.core.extension_declarations,
        ),
        super::build_compatible_chat_request_with_extensions(
            "test-model",
            OpenAiCompatibleProvider::Groq,
            "goal",
            &[],
            1,
            None,
            &compatible.core.extension_declarations,
        ),
    ];
    for request in requests {
        let body = String::from_utf8(request.expect("request")).expect("utf8");
        assert!(body.contains("external_read"), "{body}");
    }
}

/// Exercise the real HTTP/SSE transport, assembly and action validator
/// without contacting a provider or executing the returned workspace action.
fn assert_responses_stream_validates_action(provider: super::ResponsesProvider) {
    use super::{ModelTokenUsage, ResponsesDecisionSource, ResponsesProvider};
    use crate::agent_loop::WorkspaceAction;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    let endpoint = format!("http://{}", listener.local_addr().expect("local address"));
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept request");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let mut request = [0_u8; 16384];
        let count = socket.read(&mut request).expect("read request");
        let received = String::from_utf8_lossy(&request[..count]);
        assert!(received.contains("POST "));
        let frames = [
            (
                "response.output_text.delta",
                serde_json::json!({
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "item_id": "message_a",
                    "content_index": 0,
                    "delta": "preview"
                }),
            ),
            (
                "response.output_item.added",
                serde_json::json!({
                    "output_index": 0,
                    "item": {"type": "function_call", "call_id": "call_a", "name": "read_file"}
                }),
            ),
            (
                "response.function_call_arguments.delta",
                serde_json::json!({
                    "output_index": 0, "delta": r#"{"path":"README.md"}"#
                }),
            ),
            (
                "response.function_call_arguments.done",
                serde_json::json!({
                    "output_index": 0
                }),
            ),
            (
                "response.output_item.done",
                serde_json::json!({
                    "output_index": 0,
                    "item": {"type": "function_call", "call_id": "call_a", "name": "read_file"}
                }),
            ),
            (
                "response.completed",
                serde_json::json!({
                    "response": {"status": "completed", "usage": {
                        "input_tokens": 16,
                        "output_tokens": 4,
                        "total_tokens": 20,
                        "input_tokens_details": {"cached_tokens": 0},
                        "output_tokens_details": {"reasoning_tokens": 2}
                    }}
                }),
            ),
        ];
        let mut body = String::new();
        for (event, data) in frames {
            body.push_str(&format!("event: {event}\ndata: {data}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        socket.write_all(response.as_bytes()).expect("send SSE");
    });

    let adapter = ResponsesDecisionSource::with_endpoint(
        "test-model",
        provider,
        "local-test-key",
        2,
        endpoint,
    );
    let mut source =
        super::ModelDecisionSource::from_source_for_test(super::AdapterId::RESPONSES, adapter);
    source.enable_final_token_usage();
    let mut text_chunks = Vec::new();
    assert!(source.supports_text_deltas());
    let selection =
        source.choose_action_with_text_deltas("read README", &[], None, None, &mut |text| {
            text_chunks.push(text)
        });
    assert_eq!(text_chunks, ["preview"]);
    assert!(matches!(selection.action, WorkspaceAction::ReadFile { .. }));
    assert_eq!(
        selection.tool_call_id.as_ref().map(|id| id.as_str()),
        Some("call_a")
    );
    assert_eq!(
        source.take_token_usage(),
        (provider == ResponsesProvider::OpenAi).then_some(ModelTokenUsage {
            prompt_tokens: Some(16),
            completion_tokens: Some(4),
            total_tokens: Some(20),
            cached_prompt_tokens: Some(0),
            reasoning_completion_tokens: Some(2),
        })
    );
    assert_eq!(source.take_token_usage(), None);
    let response = serde_json::json!({
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_a",
            "name": "read_file",
            "arguments": r#"{"path":"README.md"}"#
        }]
    });
    let nonstreamed = super::parse_responses_response(
        response.to_string().as_bytes(),
        provider.model_provider(),
        &super::super::AdvertisedToolNames::all_builtins(),
    )
    .expect("equivalent non-streaming decision");
    assert_eq!(selection.action, nonstreamed);
    server.join().expect("server completed");
}

#[test]
fn anthropic_text_delta_excludes_tool_argument_chunks() {
    use super::streaming::provider_text_delta;
    use crate::contracts::sse::SseFrame;
    let text = SseFrame {
        event: Some("content_block_delta".into()),
        data: serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "hello"}
        })
        .to_string(),
    };
    let tool = SseFrame {
        event: Some("content_block_delta".into()),
        data: serde_json::json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": "secret"}
        })
        .to_string(),
    };
    assert_eq!(provider_text_delta(&text).as_deref(), Some("hello"));
    assert_eq!(provider_text_delta(&tool), None);
}

#[test]
fn openai_responses_stream_validates_completed_action() {
    assert_responses_stream_validates_action(super::ResponsesProvider::OpenAi);
}

#[test]
fn responses_stream_rejects_text_event_with_a_tool_delta_payload() {
    use super::{ResponsesDecisionSource, ResponsesProvider};
    use crate::brain::{ModelError, ModelProvider};

    let body = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"private argument\"}\n\n",
    );
    let (endpoint, server) = serve_local_sse(body);
    let mut source = ResponsesDecisionSource::with_endpoint(
        "test-model",
        ResponsesProvider::OpenAi,
        "local-test-key",
        1,
        endpoint,
    );
    let mut text_chunks = Vec::new();

    let result = source.stream_validated_action("goal", &[], None, None, |text| {
        text_chunks.push(text);
        Ok(())
    });

    assert!(matches!(
        result,
        Err(ModelError::ProviderInvalidJson(ModelProvider::OpenAi))
    ));
    assert!(text_chunks.is_empty());
    server.join().expect("server completed");
}

#[test]
fn groq_opt_in_streaming_builds_one_validated_tool_action_and_propagates_usage() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};

    let _environment_lock = lock_environment();
    let _stream_flag = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "true");
    let frames = [
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_groq_1","type":"function","function":{"name":"complete_","arguments":"{\"result\":\"done"}}]},"finish_reason":null}],"usage":null}),
        ),
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"type":"function","function":{"name":"task","arguments":"\"}"}}]},"finish_reason":null}]}),
        ),
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ),
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[],"usage":{"prompt_tokens":123,"completion_tokens":17,"total_tokens":140}}),
        ),
        "data: [DONE]\n\n".to_owned(),
    ];
    let split_at = frames[0].len() / 2;
    let mut chunks = vec![": keepalive\n\n".to_owned()];
    chunks.push(frames[0][..split_at].to_owned());
    chunks.push(frames[0][split_at..].to_owned());
    chunks.extend(frames.iter().skip(1).cloned());
    let chunks = chunks.iter().map(String::as_str).collect::<Vec<_>>();
    let (endpoint, server) = serve_local_sse_chunks(&chunks, true);
    let mut source = super::OpenAiCompatibleDecisionSource::new(
        "openai/gpt-oss-120b",
        OpenAiCompatibleCredentials::Groq {
            api_key: "local-groq-test-key".to_owned(),
        },
        1,
    )
    .expect("build built-in Groq source");
    source.core.endpoint = endpoint;

    let selection = source.choose_action_with_metadata("complete this task", &[], None, None);
    let request = server.join().expect("Groq SSE request");
    let header_end = request
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .expect("request header terminator");
    let headers = String::from_utf8_lossy(&request[..header_end]);
    let authorization = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_owned())
    });
    let body: serde_json::Value =
        serde_json::from_slice(&request[header_end + 4..]).expect("decode Groq request body");

    assert_eq!(
        selection.action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    assert_eq!(authorization.as_deref(), Some("Bearer local-groq-test-key"));
    assert_eq!(body["stream"], true);
    assert_eq!(body["n"], 1);
    assert!(body.get("stream_options").is_none());
    assert_eq!(
        selection.tool_call_id.as_ref().map(|id| id.as_str()),
        Some("call_groq_1")
    );
    assert_eq!(
        source.take_token_usage(),
        Some(super::ModelTokenUsage {
            prompt_tokens: Some(123),
            completion_tokens: Some(17),
            total_tokens: Some(140),
            cached_prompt_tokens: None,
            reasoning_completion_tokens: None,
        })
    );
}

#[test]
fn groq_stream_preserves_x_groq_usage_on_the_terminal_choice_chunk() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};

    let _environment_lock = lock_environment();
    let _stream_flag = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "1");
    let chunks = [
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_groq_usage","type":"function","function":{"name":"complete_task","arguments":"{\"result\":\"done\"}"}}]},"finish_reason":null}]}),
        ),
        format!(
            "data: {}\n\n",
            serde_json::json!({
                "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
                "x_groq":{"usage":{
                    "prompt_tokens":321,"completion_tokens":29,"total_tokens":350,
                    "prompt_tokens_details":{"cached_tokens":23},
                    "completion_tokens_details":{"reasoning_tokens":4}
                }}
            }),
        ),
        "data: [DONE]\n\n".to_owned(),
    ];
    let chunk_refs = chunks.iter().map(String::as_str).collect::<Vec<_>>();
    let (endpoint, server) = serve_local_sse_chunks(&chunk_refs, false);
    let mut source = super::OpenAiCompatibleDecisionSource::new(
        "openai/gpt-oss-120b",
        OpenAiCompatibleCredentials::Groq {
            api_key: "local-groq-test-key".to_owned(),
        },
        1,
    )
    .expect("build built-in Groq source");
    source.core.endpoint = endpoint;

    assert_eq!(
        source.choose_action("complete this task", &[]),
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    let _request = server.join().expect("Groq x_groq usage request");
    assert_eq!(
        source.take_token_usage(),
        Some(super::ModelTokenUsage {
            prompt_tokens: Some(321),
            completion_tokens: Some(29),
            total_tokens: Some(350),
            cached_prompt_tokens: Some(23),
            reasoning_completion_tokens: Some(4),
        })
    );
}

#[test]
fn groq_stream_rejects_a_tool_delta_after_the_terminal_finish_reason() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::contracts::goal_turn::DecisionFailureCode;
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};

    let _environment_lock = lock_environment();
    let _stream_flag = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "1");
    let frames = [
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_late","type":"function","function":{"name":"complete_task","arguments":"{\"result\":\"done\"}"}}]},"finish_reason":null}]}),
        ),
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ),
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":" "}}]},"finish_reason":null}]}),
        ),
        "data: [DONE]\n\n".to_owned(),
    ];
    let chunks = frames.iter().map(String::as_str).collect::<Vec<_>>();
    let (endpoint, server) = serve_local_sse_chunks(&chunks, false);
    let mut source = super::OpenAiCompatibleDecisionSource::new(
        "openai/gpt-oss-120b",
        OpenAiCompatibleCredentials::Groq {
            api_key: "local-groq-test-key".to_owned(),
        },
        1,
    )
    .expect("build built-in Groq source");
    source.core.endpoint = endpoint;

    let action = source.choose_action("complete this task", &[]);
    let _request = server.join().expect("Groq SSE request");

    assert_eq!(
        action,
        WorkspaceAction::Unsupported {
            action: format!(
                "decision_failure:{}",
                DecisionFailureCode::InvalidModelOutput.as_code()
            )
        }
    );
}

#[test]
fn groq_stream_allows_missing_optional_id_and_usage() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};

    let _environment_lock = lock_environment();
    let _stream_flag = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "1");
    let body = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"type\":\"function\",\"function\":{\"name\":\"complete_task\",\"arguments\":\"{\\\"result\\\":\\\"done\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (endpoint, server) = serve_local_sse(body);
    let mut source = super::OpenAiCompatibleDecisionSource::new(
        "openai/gpt-oss-120b",
        OpenAiCompatibleCredentials::Groq {
            api_key: "local-groq-test-key".to_owned(),
        },
        1,
    )
    .expect("build built-in Groq source");
    source.core.endpoint = endpoint;

    let action = source.choose_action("complete this task", &[]);
    let _request = server.join().expect("Groq SSE request");

    assert_eq!(
        action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    assert_eq!(source.take_token_usage(), None);
}

#[test]
fn compatible_stream_pre_cancel_sends_no_http_request() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    let _environment_lock = lock_environment();
    let _groq_flag = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "1");
    let _deepseek_flag = RestoreEnvironmentVariable::set("KRYPPER_DEEPSEEK_STREAM", "1");
    for (model, credentials) in [
        (
            "openai/gpt-oss-120b",
            OpenAiCompatibleCredentials::Groq {
                api_key: "local-groq-test-key".to_owned(),
            },
        ),
        (
            "deepseek-flash",
            OpenAiCompatibleCredentials::DeepSeek {
                api_key: "local-deepseek-test-key".to_owned(),
            },
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local no-request listener");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let endpoint = format!(
            "http://{}/",
            listener.local_addr().expect("listener address")
        );
        let mut source = super::OpenAiCompatibleDecisionSource::new(model, credentials, 1)
            .expect("build built-in compatible source");
        source.core.endpoint = endpoint;
        let cancellation = AtomicBool::new(true);

        let action = source.choose_action_with_cancellation(
            "complete this task",
            &[],
            None,
            Some(&cancellation),
        );

        assert_eq!(action, WorkspaceAction::Cancel, "{model}");
        assert_eq!(source.take_token_usage(), None, "{model}");
        assert!(
            matches!(
                listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            ),
            "{model} unexpectedly connected"
        );
    }
}

#[test]
fn compatible_stream_cancellation_after_a_complete_looking_call_returns_cancel() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let _environment_lock = lock_environment();
    let _groq_flag = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "1");
    let _deepseek_flag = RestoreEnvironmentVariable::set("KRYPPER_DEEPSEEK_STREAM", "1");
    let tool_delta = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_fixture\",\"type\":\"function\",\"function\":{\"name\":\"complete_task\",\"arguments\":\"{\\\"result\\\":\\\"done\\\"}\"}}]},\"finish_reason\":null}]}\n\n";
    let groq_finish =
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n";
    let deepseek_finish = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n";
    for (model, credentials, finish) in [
        (
            "openai/gpt-oss-120b",
            OpenAiCompatibleCredentials::Groq {
                api_key: "local-groq-test-key".to_owned(),
            },
            groq_finish,
        ),
        (
            "deepseek-flash",
            OpenAiCompatibleCredentials::DeepSeek {
                api_key: "local-deepseek-test-key".to_owned(),
            },
            deepseek_finish,
        ),
    ] {
        let prefix = format!("{tool_delta}{finish}");
        let fixture = serve_partial_sse(prefix, "data: [DONE]\n\n");
        let mut source = super::OpenAiCompatibleDecisionSource::new(model, credentials, 1)
            .expect("build built-in compatible source");
        source.core.endpoint = fixture.endpoint.clone();
        let cancellation = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&cancellation);
        let worker = std::thread::spawn(move || {
            source.choose_action_with_cancellation("complete this task", &[], None, Some(&signal))
        });
        fixture
            .request_received
            .recv_timeout(Duration::from_secs(3))
            .expect("one request received");
        fixture
            .prefix_written
            .recv_timeout(Duration::from_secs(3))
            .expect("complete-looking call prefix written");

        cancellation.store(true, Ordering::SeqCst);
        assert_eq!(
            worker.join().expect("join cancelled compatible decision"),
            WorkspaceAction::Cancel
        );
        fixture
            .release_suffix
            .send(())
            .expect("release test server");
        let request = fixture.server.join().expect("join partial SSE server");
        assert!(request.starts_with(b"POST "));
        let body_start = request
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&request[body_start + 4..]).unwrap();
        assert_eq!(body["model"], model);
        assert_eq!(body["stream"], true);
    }
}

#[test]
fn deepseek_flash_offline_stream_round_trip_requires_terminal_marker() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};
    use serde_json::{json, Value};

    let _lock = lock_environment();
    let _flag = RestoreEnvironmentVariable::set("KRYPPER_DEEPSEEK_STREAM", "1");
    assert_eq!(
        OpenAiCompatibleProvider::DeepSeek.endpoint(None).unwrap(),
        "https://api.deepseek.com/chat/completions"
    );
    let tool_delta = json!({
        "choices": [{
            "index": 0, "finish_reason": null,
            "delta": {"role": "assistant", "tool_calls": [{
                "index": 0, "id": "call_flash_fixture", "type": "function",
                "function": {"name": "complete_task", "arguments": "{\"result\":\"done\"}"}
            }]}
        }]
    });
    let usage = json!({"prompt_tokens": 4, "completion_tokens": 3, "total_tokens": 7});
    let terminal = json!({"choices": [{"index":0,"delta":{},"finish_reason":"tool_calls"}],
        "usage": usage});
    let frames = [
        format!("data: {tool_delta}\n\n"),
        format!("data: {terminal}\n\n"),
        "data: [DONE]\n\n".to_owned(),
    ];
    for completed in [true, false] {
        let chunks: Vec<&str> = frames[..if completed { 3 } else { 2 }]
            .iter()
            .map(String::as_str)
            .collect();
        let (endpoint, server) = serve_local_sse_chunks(&chunks, true);
        let mut source = super::OpenAiCompatibleDecisionSource::new(
            "deepseek-flash",
            OpenAiCompatibleCredentials::DeepSeek {
                api_key: "local-fixture-key".to_owned(),
            },
            1,
        )
        .unwrap();
        source.core.endpoint = format!("{endpoint}/chat/completions");
        let selection =
            source.choose_action_with_metadata("complete a synthetic task", &[], None, None);
        let captured = server.join().unwrap();
        assert!(captured.starts_with(b"POST /chat/completions "));
        let end = captured
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        let body: Value = serde_json::from_slice(&captured[end + 4..]).unwrap();
        assert_eq!(body["model"], "deepseek-flash");
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        assert_eq!(body["stream"], true);
        assert_eq!(body["n"], 1);
        assert_eq!(body["parallel_tool_calls"], false);
        assert!(body.get("stream_options").is_none());

        if completed {
            assert_eq!(
                source.take_token_usage(),
                Some(super::ModelTokenUsage {
                    prompt_tokens: Some(4),
                    completion_tokens: Some(3),
                    total_tokens: Some(7),
                    cached_prompt_tokens: None,
                    reasoning_completion_tokens: None,
                })
            );
            assert_eq!(
                selection.action,
                WorkspaceAction::Complete {
                    result: "done".to_owned()
                }
            );
            assert_eq!(
                selection.tool_call_id.unwrap().as_str(),
                "call_flash_fixture"
            );
        } else {
            assert_eq!(
                selection.action.decision_failure_code(),
                Some(crate::contracts::goal_turn::DecisionFailureCode::InvalidModelOutput)
            );
            assert!(source.take_token_usage().is_none());
        }
    }
}

#[test]
fn deepseek_stream_flag_leaves_defaults_other_models_and_profiles_nonstreaming() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};
    use serde_json::{json, Value};

    let _lock = lock_environment();
    let _flag = RestoreEnvironmentVariable::remove("KRYPPER_DEEPSEEK_STREAM");
    let _groq = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "1");
    let response = json!({"choices":[{"finish_reason":"tool_calls","message":{
    "role":"assistant","tool_calls":[{"type":"function","function":{
        "name":"complete_task","arguments":"{\"result\":\"done\"}"
    }}]}}]})
    .to_string();
    for (model, enabled, profile) in [
        ("deepseek-flash", false, false),
        ("deepseek-v4-pro", true, false),
        ("deepseek-v4-flash", true, false),
        ("deepseek-flash", true, true),
    ] {
        let _enable =
            enabled.then(|| RestoreEnvironmentVariable::set("KRYPPER_DEEPSEEK_STREAM", "true"));
        let (endpoint, server) = serve_local_sse(&response);
        let mut source = if profile {
            super::OpenAiCompatibleDecisionSource::with_profile_endpoint(
                model,
                "local-fixture-key".to_owned(),
                1,
                endpoint,
            )
        } else {
            let mut source = super::OpenAiCompatibleDecisionSource::new(
                model,
                OpenAiCompatibleCredentials::DeepSeek {
                    api_key: "local-fixture-key".to_owned(),
                },
                1,
            )
            .unwrap();
            source.core.endpoint = endpoint;
            source
        };
        assert_eq!(
            source.choose_action("complete a synthetic task", &[]),
            WorkspaceAction::Complete {
                result: "done".to_owned()
            }
        );
        let request = server.join().unwrap();
        let end = request
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        let body: Value = serde_json::from_slice(&request[end + 4..]).unwrap();
        assert_eq!(body["stream"], false, "{model}, profile={profile}");
        assert!(body.get("thinking").is_none());
    }
}

#[test]
fn groq_stream_flag_is_opt_in_and_does_not_enable_other_compatible_providers() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};

    let _environment_lock = lock_environment();
    let _original_stream_flag = RestoreEnvironmentVariable::remove("KRYPPER_GROQ_STREAM");
    let response = serde_json::json!({
        "choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{
            "type":"function",
            "function":{"name":"complete_task","arguments":"{\"result\":\"done\"}"}
        }]}}]
    })
    .to_string();

    let (endpoint, server) = serve_local_sse(&response);
    let mut groq = super::OpenAiCompatibleDecisionSource::new(
        "openai/gpt-oss-120b",
        OpenAiCompatibleCredentials::Groq {
            api_key: "local-groq-test-key".to_owned(),
        },
        1,
    )
    .expect("build built-in Groq source");
    groq.core.endpoint = endpoint;
    assert_eq!(
        groq.choose_action("complete this task", &[]),
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    let groq_request = server.join().expect("Groq non-streaming request");
    assert_request_stream_false(&groq_request);

    let _stream_flag = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "true");
    let (endpoint, server) = serve_local_sse(&response);
    let mut mistral = super::OpenAiCompatibleDecisionSource::new(
        "mistral-large-latest",
        OpenAiCompatibleCredentials::Mistral {
            api_key: "local-mistral-test-key".to_owned(),
        },
        1,
    )
    .expect("build built-in Mistral source");
    mistral.core.endpoint = endpoint;
    assert_eq!(
        mistral.choose_action("complete this task", &[]),
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    let mistral_request = server.join().expect("Mistral non-streaming request");
    assert_request_stream_false(&mistral_request);
}

#[test]
fn groq_stream_flag_falls_back_to_non_streaming_for_unverified_models() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};

    let _environment_lock = lock_environment();
    let _stream_flag = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "1");
    let response = serde_json::json!({
        "choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{
            "type":"function",
            "function":{"name":"complete_task","arguments":"{\"result\":\"non-streaming fallback\"}"}
        }]}}]
    })
    .to_string();
    let (endpoint, server) = serve_local_sse(&response);
    let mut source = super::OpenAiCompatibleDecisionSource::new(
        "another-groq-model",
        OpenAiCompatibleCredentials::Groq {
            api_key: "local-groq-test-key".to_owned(),
        },
        1,
    )
    .expect("build Groq source for an unverified model");
    source.core.endpoint = endpoint;

    assert_eq!(
        source.choose_action("complete this task", &[]),
        WorkspaceAction::Complete {
            result: "non-streaming fallback".to_owned()
        }
    );
    let request = server.join().expect("Groq non-streaming fallback request");
    assert_request_stream_false(&request);
}

#[test]
fn groq_stream_http_status_and_truncated_transport_keep_stable_failure_codes() {
    use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable};

    let _environment_lock = lock_environment();
    let _stream_flag = RestoreEnvironmentVariable::set("KRYPPER_GROQ_STREAM", "1");
    let (endpoint, server) = serve_local_response(429, "quota", 5);
    let mut source = super::OpenAiCompatibleDecisionSource::new(
        "openai/gpt-oss-120b",
        OpenAiCompatibleCredentials::Groq {
            api_key: "local-groq-test-key".to_owned(),
        },
        1,
    )
    .expect("build built-in Groq source");
    source.core.endpoint = endpoint;
    let action = source.choose_action("complete this task", &[]);
    let _request = server.join().expect("Groq HTTP status request");
    assert_eq!(
        action,
        WorkspaceAction::Unsupported {
            action: "decision_failure:provider_rate_limited:429".to_owned()
        }
    );

    let body = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"type\":\"function\",\"function\":{\"name\":\"complete_task\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (endpoint, server) = serve_local_response(200, body, body.len() + 16);
    let mut source = super::OpenAiCompatibleDecisionSource::new(
        "openai/gpt-oss-120b",
        OpenAiCompatibleCredentials::Groq {
            api_key: "local-groq-test-key".to_owned(),
        },
        1,
    )
    .expect("build built-in Groq source");
    source.core.endpoint = endpoint;
    let action = source.choose_action("complete this task", &[]);
    let _request = server.join().expect("Groq truncated stream request");
    assert_eq!(
        action,
        WorkspaceAction::Unsupported {
            action: "decision_failure:provider_unavailable".to_owned()
        }
    );
}

fn assert_request_stream_false(request: &[u8]) {
    let header_end = request
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .expect("request header terminator");
    let body: serde_json::Value =
        serde_json::from_slice(&request[header_end + 4..]).expect("decode provider request");
    assert_eq!(body["stream"], false);
}

fn serve_local_sse(body: &str) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    serve_local_sse_chunks(&[body], false)
}

fn serve_local_response(
    status: u16,
    body: &str,
    declared_length: usize,
) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local response server");
    let endpoint = format!("http://{}", listener.local_addr().expect("local address"));
    let body = body.to_owned();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept request");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set request read timeout");
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let count = socket.read(&mut chunk).expect("read request");
            assert_ne!(count, 0, "client closed before completing its request");
            request.extend_from_slice(&chunk[..count]);
            let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .expect("request content length");
            if request.len() >= header_end + 4 + content_length {
                break;
            }
        }
        let reason = match status {
            200 => "OK",
            429 => "Too Many Requests",
            _ => "Failure",
        };
        let response_headers = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/event-stream\r\nContent-Length: {declared_length}\r\nConnection: close\r\n\r\n"
        );
        socket
            .write_all(response_headers.as_bytes())
            .expect("write local response headers");
        socket
            .write_all(body.as_bytes())
            .expect("write local response body");
        request
    });
    (endpoint, server)
}

struct PartialSseServer {
    endpoint: String,
    request_received: std::sync::mpsc::Receiver<()>,
    prefix_written: std::sync::mpsc::Receiver<()>,
    release_suffix: std::sync::mpsc::Sender<()>,
    server: std::thread::JoinHandle<Vec<u8>>,
}

fn serve_partial_sse(prefix: impl Into<String>, suffix: &'static str) -> PartialSseServer {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind partial SSE server");
    let endpoint = format!("http://{}", listener.local_addr().expect("local address"));
    let (request_received_tx, request_received) = mpsc::sync_channel(0);
    let (prefix_written_tx, prefix_written) = mpsc::sync_channel(0);
    let (release_suffix, release_suffix_rx) = mpsc::channel();
    let prefix = prefix.into();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept request");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set request read timeout");
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let count = socket.read(&mut chunk).expect("read request");
            assert_ne!(count, 0, "client closed before completing its request");
            request.extend_from_slice(&chunk[..count]);
            let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .expect("request content length");
            if request.len() >= header_end + 4 + content_length {
                break;
            }
        }
        request_received_tx
            .send(())
            .expect("notify request received");
        let body_length = prefix.len() + suffix.len();
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {body_length}\r\nConnection: close\r\n\r\n"
        );
        socket
            .write_all(headers.as_bytes())
            .expect("send partial SSE headers");
        socket
            .write_all(prefix.as_bytes())
            .expect("send SSE prefix");
        socket.flush().expect("flush SSE prefix");
        prefix_written_tx.send(()).expect("notify prefix written");
        if release_suffix_rx.recv().is_ok() {
            let _ = socket.write_all(suffix.as_bytes());
        }
        request
    });
    PartialSseServer {
        endpoint,
        request_received,
        prefix_written,
        release_suffix,
        server,
    }
}

fn serve_local_sse_chunks(
    chunks: &[&str],
    pause_between_chunks: bool,
) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    let endpoint = format!("http://{}", listener.local_addr().expect("local address"));
    let chunks = chunks
        .iter()
        .map(|chunk| (*chunk).to_owned())
        .collect::<Vec<_>>();
    let body = chunks.concat();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept request");
        socket.set_nodelay(true).expect("disable Nagle buffering");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let mut request = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let count = socket.read(&mut chunk).expect("read request");
            assert_ne!(count, 0, "client closed before completing its request");
            request.extend_from_slice(&chunk[..count]);
            let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .expect("request content length");
            if request.len() >= header_end + 4 + content_length {
                break;
            }
        }
        assert!(String::from_utf8_lossy(&request).starts_with("POST "));
        let response_headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket
            .write_all(response_headers.as_bytes())
            .expect("send SSE response headers");
        for chunk in chunks {
            socket
                .write_all(chunk.as_bytes())
                .expect("send SSE frame chunk");
            socket.flush().expect("flush SSE frame chunk");
            if pause_between_chunks {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        request
    });

    (endpoint, server)
}

struct ControlledSseServer {
    endpoint: String,
    request_received: std::sync::mpsc::Receiver<()>,
    send_headers: std::sync::mpsc::Sender<()>,
    headers_sent: std::sync::mpsc::Receiver<()>,
    send_body: std::sync::mpsc::Sender<()>,
    body_write_succeeded: std::sync::mpsc::Receiver<bool>,
    server: std::thread::JoinHandle<()>,
}

fn serve_controlled_sse(body: &'static str) -> ControlledSseServer {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    let endpoint = format!("http://{}", listener.local_addr().expect("local address"));
    let (request_received_tx, request_received_rx) = mpsc::sync_channel(0);
    let (send_headers_tx, send_headers_rx) = mpsc::channel();
    let (headers_sent_tx, headers_sent_rx) = mpsc::sync_channel(0);
    let (send_body_tx, send_body_rx) = mpsc::channel();
    let (body_write_succeeded_tx, body_write_succeeded_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept request");
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let count = socket.read(&mut chunk).expect("read request");
            assert_ne!(count, 0, "client closed before completing its request");
            request.extend_from_slice(&chunk[..count]);
            let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                continue;
            };
            let request_headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = request_headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .expect("request content length");
            if request.len() >= header_end + 4 + content_length {
                break;
            }
        }
        request_received_tx.send(()).expect("test observes request");
        if send_headers_rx.recv().is_ok() {
            let response_headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket
                .write_all(response_headers.as_bytes())
                .expect("send SSE response headers");
            headers_sent_tx
                .send(())
                .expect("test observes response headers");
            if send_body_rx.recv().is_ok() {
                let succeeded = socket.write_all(body.as_bytes()).is_ok();
                body_write_succeeded_tx
                    .send(succeeded)
                    .expect("test observes body write result");
            }
        }
    });

    ControlledSseServer {
        endpoint,
        request_received: request_received_rx,
        send_headers: send_headers_tx,
        headers_sent: headers_sent_rx,
        send_body: send_body_tx,
        body_write_succeeded: body_write_succeeded_rx,
        server,
    }
}

struct ControlledSseClient {
    cancellation: std::sync::Arc<std::sync::atomic::AtomicBool>,
    received_frames: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    finished: std::sync::mpsc::Receiver<bool>,
    thread: std::thread::JoinHandle<()>,
}

fn start_controlled_sse_client(endpoint: String) -> ControlledSseClient {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};

    let cancellation = Arc::new(AtomicBool::new(false));
    let received_frames = Arc::new(AtomicUsize::new(0));
    let (finished_tx, finished) = mpsc::channel();
    let client_cancellation = Arc::clone(&cancellation);
    let client_received_frames = Arc::clone(&received_frames);
    let thread = std::thread::spawn(move || {
        let result = super::post_hosted_sse_with_headers_cancellation(
            &super::hosted_model_agent(),
            super::ModelProvider::OpenAi,
            &endpoint,
            "local-test-key",
            &[],
            b"{}",
            Some(&client_cancellation),
            |_| {
                client_received_frames.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        );
        finished_tx
            .send(result.is_ok())
            .expect("test receives completion");
    });

    ControlledSseClient {
        cancellation,
        received_frames,
        finished,
        thread,
    }
}

#[test]
fn cancellable_hosted_sse_survives_multiple_idle_read_poll_intervals() {
    use std::time::Duration;

    let fixture = serve_controlled_sse("data: alive\n\n");
    let client = start_controlled_sse_client(fixture.endpoint.clone());

    fixture
        .request_received
        .recv_timeout(Duration::from_secs(2))
        .expect("server received request");
    fixture
        .send_headers
        .send(())
        .expect("allow response headers");
    fixture
        .headers_sent
        .recv_timeout(Duration::from_secs(2))
        .expect("server sent headers");
    std::thread::sleep(Duration::from_millis(2_200));
    assert!(
        client.finished.try_recv().is_err(),
        "idle stream ended before data"
    );
    fixture.send_body.send(()).expect("allow the delayed event");

    assert!(client
        .finished
        .recv_timeout(Duration::from_secs(2))
        .expect("stream completes after delayed event"));
    assert!(fixture
        .body_write_succeeded
        .recv_timeout(Duration::from_secs(2))
        .expect("server body write completed"));
    drop(fixture.send_body);
    fixture.server.join().expect("server completed");
    client.thread.join().expect("client completed");
    assert_eq!(
        client
            .received_frames
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[test]
fn cancellation_stops_a_blocked_hosted_sse_body_read_within_two_seconds() {
    use std::sync::mpsc::TryRecvError;
    use std::time::Duration;

    let fixture = serve_controlled_sse("data: must-not-be-processed\n\n");
    let client = start_controlled_sse_client(fixture.endpoint.clone());

    fixture
        .request_received
        .recv_timeout(Duration::from_secs(2))
        .expect("server received request");
    fixture
        .send_headers
        .send(())
        .expect("allow response headers");
    fixture
        .headers_sent
        .recv_timeout(Duration::from_secs(2))
        .expect("server sent headers");
    std::thread::sleep(Duration::from_millis(1_200));
    assert_eq!(client.finished.try_recv(), Err(TryRecvError::Empty));

    client
        .cancellation
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let responsive_result = client.finished.recv_timeout(Duration::from_secs(2));
    let cancellation_was_responsive = responsive_result.is_ok();
    drop(fixture.send_body);
    fixture.server.join().expect("server completed");
    let final_result = match responsive_result {
        Ok(result) => Ok(result),
        Err(_) => client.finished.recv_timeout(Duration::from_secs(2)),
    };
    client.thread.join().expect("client completed");

    assert!(
        cancellation_was_responsive,
        "cancellation exceeded two seconds"
    );
    assert!(final_result.expect("cancelled client completed"));
    assert_eq!(
        client
            .received_frames
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[test]
fn hosted_sse_does_not_dispatch_a_frame_arriving_after_cancellation() {
    use std::sync::mpsc::TryRecvError;
    use std::time::Duration;

    let fixture = serve_controlled_sse("data: must-not-be-processed\n\n");
    let client = start_controlled_sse_client(fixture.endpoint.clone());

    fixture
        .request_received
        .recv_timeout(Duration::from_secs(2))
        .expect("server received request");
    fixture
        .send_headers
        .send(())
        .expect("allow response headers");
    fixture
        .headers_sent
        .recv_timeout(Duration::from_secs(2))
        .expect("server sent headers");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(client.finished.try_recv(), Err(TryRecvError::Empty));

    client
        .cancellation
        .store(true, std::sync::atomic::Ordering::SeqCst);
    fixture.send_body.send(()).expect("send later SSE frame");
    assert!(fixture
        .body_write_succeeded
        .recv_timeout(Duration::from_secs(2))
        .expect("server attempted later frame"));
    assert!(client
        .finished
        .recv_timeout(Duration::from_secs(2))
        .expect("cancelled client completed"));

    drop(fixture.send_body);
    fixture.server.join().expect("server completed");
    client.thread.join().expect("client completed");
    assert_eq!(
        client
            .received_frames
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[test]
fn cancellation_stops_a_blocked_hosted_sse_response_header_read() {
    use std::sync::mpsc::TryRecvError;
    use std::time::Duration;

    let fixture = serve_controlled_sse("data: must-not-be-processed\n\n");
    let client = start_controlled_sse_client(fixture.endpoint.clone());

    fixture
        .request_received
        .recv_timeout(Duration::from_secs(2))
        .expect("server received request");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(client.finished.try_recv(), Err(TryRecvError::Empty));

    client
        .cancellation
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let responsive_result = client.finished.recv_timeout(Duration::from_secs(2));
    let cancellation_was_responsive = responsive_result.is_ok();
    drop(fixture.send_headers);
    drop(fixture.send_body);
    fixture.server.join().expect("server completed");
    let final_result = match responsive_result {
        Ok(result) => Ok(result),
        Err(_) => client.finished.recv_timeout(Duration::from_secs(2)),
    };
    client.thread.join().expect("client completed");

    assert!(
        cancellation_was_responsive,
        "cancellation exceeded two seconds"
    );
    assert!(final_result.expect("cancelled client completed"));
    assert_eq!(
        client
            .received_frames
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[test]
fn pre_cancelled_native_text_streams_do_not_spend_decision_budget() {
    use super::{
        AnthropicDecisionSource, ProviderDecisionSource, ResponsesDecisionSource, ResponsesProvider,
    };
    use crate::agent_loop::WorkspaceAction;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let cancellation = AtomicBool::new(true);
    // Two cancelled calls with a one-decision budget also exercise the
    // path that would otherwise surface a budget error on the second call.
    let assert_cancelled = |source: &mut dyn ProviderDecisionSource| {
        let mut emitted = Vec::new();
        for _ in 0..2 {
            let selection = source
                .choose_action_with_text_deltas(
                    "goal",
                    &[],
                    None,
                    Some(&cancellation),
                    &mut |text| {
                        emitted.push(text);
                    },
                )
                .unwrap();
            assert_eq!(selection.action, WorkspaceAction::Cancel);
            assert_eq!(selection.tool_call_id, None);
        }
        assert!(emitted.is_empty());
    };
    for provider in [ResponsesProvider::OpenAi, ResponsesProvider::Xai] {
        let mut source = ResponsesDecisionSource::with_endpoint(
            "test-model",
            provider,
            "local-test-key",
            1,
            endpoint.clone(),
        );
        assert_cancelled(&mut source);
        assert_eq!(source.core.remaining_decisions, 1);
    }

    let mut source =
        AnthropicDecisionSource::with_endpoint("test-model", "local-test-key", 1, endpoint);
    assert_cancelled(&mut source);
    assert_eq!(source.core.remaining_decisions, 1);
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[test]
fn responses_stream_stops_processing_frames_after_task_cancellation() {
    use super::{ResponsesDecisionSource, ResponsesProvider};
    use crate::agent_loop::WorkspaceAction;
    use std::sync::atomic::{AtomicBool, Ordering};

    let body = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"first\"}\n\n",
        "event: response.output_text.delta\n",
        "data: malformed-json\n\n",
    );
    let (endpoint, server) = serve_local_sse(body);

    let mut source = ResponsesDecisionSource::with_endpoint(
        "test-model",
        ResponsesProvider::OpenAi,
        "local-test-key",
        2,
        endpoint,
    );
    let cancellation = AtomicBool::new(false);
    let mut forwarded_text = Vec::new();
    let action = source
        .stream_validated_action("goal", &[], None, Some(&cancellation), |text| {
            forwarded_text.push(text);
            cancellation.store(true, Ordering::SeqCst);
            Ok(())
        })
        .expect("cancellation returns a task-control action");

    assert_eq!(action.action, WorkspaceAction::Cancel);
    assert_eq!(forwarded_text, ["first"]);
    server.join().expect("server completed");
}

#[test]
fn gemini_native_stream_uses_fixed_builtin_endpoint_only() {
    use super::GeminiDecisionSource;
    let source = GeminiDecisionSource::new("test-model", "key".to_owned(), 1).unwrap();
    assert_eq!(
        source.configured_stream_endpoint(),
        Some("https://generativelanguage.googleapis.com/v1beta/models/test-model:streamGenerateContent?alt=sse")
    );
    let profile = GeminiDecisionSource::with_profile_endpoint(
        "test-model",
        "key".to_owned(),
        1,
        "https://models.example/sample:generateContent".to_owned(),
    )
    .unwrap();
    assert_eq!(profile.configured_stream_endpoint(), None);
}

#[test]
fn gemini_native_stream_uses_generate_content_request_on_exact_stream_route() {
    use super::{build_gemini_request_with_extensions, GeminiDecisionSource};
    use serde_json::json;

    let response = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{
            "functionCall":{"name":"complete_task","args":{"result":"done"}}
        }]}}]}),
        json!({"candidates":[{"index":0,"finishReason":"STOP"}]})
    );
    let (base_endpoint, server) = serve_local_sse(&response);
    let mut source = GeminiDecisionSource::with_stream_endpoint_for_test(
        "http://127.0.0.1:1/not-used".to_owned(),
        format!("{base_endpoint}/v1beta/models/test-model:streamGenerateContent?alt=sse"),
    );
    let selection = source
        .choose_with_streaming("goal", &[], None, None, true)
        .expect("streamed action is complete");
    assert!(matches!(
        selection.action,
        crate::agent_loop::WorkspaceAction::Complete { .. }
    ));

    let request = server.join().expect("server completed");
    let header_end = request
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .expect("request headers ended");
    let headers = String::from_utf8_lossy(&request[..header_end]);
    let request_line = headers.lines().next().expect("request line");
    assert!(
        request_line.starts_with("POST /v1beta/models/test-model:streamGenerateContent?alt=sse ")
    );
    let header = |wanted: &str| {
        headers.lines().skip(1).find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(wanted)
                .then(|| value.trim().to_owned())
        })
    };
    assert_eq!(header("accept").as_deref(), Some("text/event-stream"));
    assert_eq!(header("content-type").as_deref(), Some("application/json"));
    assert_eq!(
        header("x-goog-api-key").as_deref(),
        Some("local-gemini-key")
    );
    assert_eq!(header("authorization"), None);

    let body_start = header_end + 4;
    let body: serde_json::Value =
        serde_json::from_slice(&request[body_start..]).expect("request body JSON");
    let expected = build_gemini_request_with_extensions("test-model", "goal", &[], 1, None, &[])
        .expect("build ordinary GenerateContent request");
    let expected: serde_json::Value =
        serde_json::from_slice(&expected).expect("ordinary request JSON");
    assert_eq!(body, expected);
}

#[test]
fn gemini_native_stream_accepts_split_frames_and_keepalive_comments() {
    use super::GeminiDecisionSource;
    use crate::agent_loop::WorkspaceAction;
    use serde_json::json;

    let call = format!(
        "data: {}\n\n",
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{
            "functionCall":{"id":"split-call","name":"complete_task","args":{"result":"done"}}
        }]}}]})
    );
    let terminal = format!(
        "data: {}\n\n",
        json!({"candidates":[{"index":0,"finishReason":"STOP"}]})
    );
    let split_at = call.len() / 2;
    let chunks = [
        &call[..split_at],
        &call[split_at..],
        ": keepalive\n\n",
        &terminal[..terminal.len() / 2],
        &terminal[terminal.len() / 2..],
    ];
    let (endpoint, server) = serve_local_sse_chunks(&chunks, true);
    let mut source = GeminiDecisionSource::with_stream_endpoint_for_test(
        "http://127.0.0.1:1/not-used".to_owned(),
        format!("{endpoint}/v1beta/models/test-model:streamGenerateContent?alt=sse"),
    );

    let selection = source
        .choose_with_streaming("goal", &[], None, None, true)
        .expect("split SSE frames with a comment heartbeat are valid");
    assert_eq!(
        selection.action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    assert_eq!(
        selection.tool_call_id.as_ref().map(|id| id.as_str()),
        Some("split-call")
    );
    server.join().expect("server completed");
}

#[test]
fn gemini_native_stream_rejects_multiple_candidates() {
    use super::GeminiDecisionSource;
    use serde_json::json;

    let response = format!(
        "data: {}\n\n",
        json!({"candidates":[
            {"index":0,"finishReason":"STOP","content":{"parts":[{
                "functionCall":{"name":"complete_task","args":{"result":"done"}}
            }]}},
            {"index":1,"finishReason":"STOP","content":{"parts":[{
                "functionCall":{"name":"complete_task","args":{"result":"alternate"}}
            }]}}
        ]})
    );
    let (base_endpoint, server) = serve_local_sse(&response);
    let mut source = GeminiDecisionSource::with_stream_endpoint_for_test(
        "http://127.0.0.1:1/not-used".to_owned(),
        format!("{base_endpoint}/v1beta/models/test-model:streamGenerateContent?alt=sse"),
    );

    assert!(matches!(
        source.choose_with_streaming("goal", &[], None, None, true),
        Err(super::ModelError::ProviderInvalidToolCall(
            super::ModelProvider::Gemini,
            _
        ))
    ));
    server.join().expect("server completed");
}

#[test]
fn gemini_native_stream_rejects_duplicate_function_call_ids() {
    use super::GeminiDecisionSource;
    use serde_json::json;

    let response = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"candidates":[{"index":0,"content":{"parts":[
            {"functionCall":{"id":"duplicate-call","name":"complete_task","args":{"result":"first"}}},
            {"functionCall":{"id":"duplicate-call","name":"complete_task","args":{"result":"second"}}}
        ]}}]}),
        json!({"candidates":[{"index":0,"finishReason":"STOP"}]})
    );
    let (base_endpoint, server) = serve_local_sse(&response);
    let mut source = GeminiDecisionSource::with_stream_endpoint_for_test(
        "http://127.0.0.1:1/not-used".to_owned(),
        format!("{base_endpoint}/v1beta/models/test-model:streamGenerateContent?alt=sse"),
    );

    assert!(matches!(
        source.choose_with_streaming("goal", &[], None, None, true),
        Err(super::ModelError::ProviderInvalidToolCall(
            super::ModelProvider::Gemini,
            _
        ))
    ));
    server.join().expect("server completed");
}

#[test]
fn gemini_native_stream_preserves_missing_function_call_id_parity() {
    use super::GeminiDecisionSource;
    use crate::agent_loop::WorkspaceAction;
    use serde_json::json;

    let response = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{
            "functionCall":{"name":"complete_task","args":{"result":"done"}}
        }]}}]}),
        json!({"candidates":[{"index":0,"finishReason":"STOP"}]})
    );
    let (endpoint, server) = serve_local_sse(&response);
    let mut source = GeminiDecisionSource::with_stream_endpoint_for_test(
        "http://127.0.0.1:1/not-used".to_owned(),
        endpoint,
    );
    let streamed = source
        .choose_with_streaming("goal", &[], None, None, true)
        .expect("completed call without an optional ID");
    server.join().expect("server completed");

    let nonstreamed = super::parse_gemini_response_with_metadata(
        json!({"candidates":[{"finishReason":"STOP","content":{"role":"model","parts":[{
            "functionCall":{"name":"complete_task","args":{"result":"done"}}
        }]}}]})
        .to_string()
        .as_bytes(),
        &super::super::AdvertisedToolNames::all_builtins(),
    )
    .expect("equivalent non-streaming decision");
    assert_eq!(
        streamed.action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    assert_eq!(streamed.action, nonstreamed.action);
    assert_eq!(streamed.tool_call_id, None);
    assert_eq!(streamed.tool_call_id, nonstreamed.tool_call_id);
}

#[test]
fn gemini_native_stream_rejects_oversized_function_arguments() {
    use super::GeminiDecisionSource;
    use serde_json::json;

    let response = format!(
        "data: {}\n\n",
        json!({"candidates":[{"index":0,"content":{"parts":[{
            "functionCall":{"name":"create_file","args":{
                "path":"large.txt","contents":"x".repeat(256 * 1024)
            }}
        }]}}]})
    );
    let (base_endpoint, server) = serve_local_sse(&response);
    let mut source = GeminiDecisionSource::with_stream_endpoint_for_test(
        "http://127.0.0.1:1/not-used".to_owned(),
        format!("{base_endpoint}/v1beta/models/test-model:streamGenerateContent?alt=sse"),
    );

    assert!(matches!(
        source.choose_with_streaming("goal", &[], None, None, true),
        Err(super::ModelError::ProviderResponseTooLarge(
            super::ModelProvider::Gemini
        ))
    ));
    server.join().expect("server completed");
}

#[test]
fn gemini_native_stream_preserves_declared_extension_calls() {
    use super::GeminiDecisionSource;
    use serde_json::json;

    let declaration = json!({
        "type":"function",
        "function":{
            "name":"external_read",
            "description":"Read an external path",
            "parameters":{
                "type":"object",
                "properties":{"path":{"type":"string"}},
                "required":["path"],
                "additionalProperties":false
            }
        }
    });
    let response = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"candidates":[{"index":0,"content":{"parts":[{
            "functionCall":{"name":"external_read","args":{"path":"gemini.txt"}}
        }]}}]}),
        json!({"candidates":[{"index":0,"finishReason":"STOP"}]})
    );
    let (base_endpoint, server) = serve_local_sse(&response);
    let stream_endpoint =
        format!("{base_endpoint}/v1beta/models/test-model:streamGenerateContent?alt=sse");
    let mut source = GeminiDecisionSource::with_stream_endpoint_and_extensions_for_test(
        "http://127.0.0.1:1/not-used".to_owned(),
        stream_endpoint,
        &[declaration],
    );
    let result = source.choose_with_streaming("goal", &[], None, None, true);
    assert!(matches!(
        result,
        Err(super::ModelError::ProviderUnsupportedTool {
            provider: super::ModelProvider::Gemini,
            name,
            arguments,
        }) if name == "external_read" && arguments == json!({"path":"gemini.txt"})
    ));
    let request = server.join().expect("server completed");
    assert!(String::from_utf8_lossy(&request).contains("external_read"));
}

#[test]
fn gemini_native_stream_preserves_action_parity_and_requires_one_terminal_call() {
    use super::GeminiDecisionSource;
    use crate::agent_loop::WorkspaceAction;
    use serde_json::json;

    fn frame(value: serde_json::Value) -> String {
        format!("data: {value}\n\n")
    }

    let preview = frame(json!({"candidates":[{
        "content":{"role":"model","parts":[{"text":"provisional"}]}
    }]}));
    let call = frame(json!({"candidates":[{
        "index":0,"content":{"parts":[{"functionCall":{
            "id":"fixture-id","name":"complete_task","args":{"result":"done"}
        }}]}
    }]}));
    let unfinished = frame(json!({"candidates":[{"index":0,"finishReason":""}]}));
    let terminal = frame(json!({"candidates":[{"index":0,"finishReason":"STOP"}]}));
    let usage = frame(json!({"usageMetadata":{"totalTokenCount":12}}));
    let valid = format!("{preview}{unfinished}{call}{terminal}{usage}");

    let validate = |body: &str| {
        let (endpoint, server) = serve_local_sse(body);
        let mut source = GeminiDecisionSource::with_stream_endpoint_for_test(
            "http://127.0.0.1:1/not-the-stream".to_owned(),
            endpoint,
        );
        let result = source.choose_with_streaming("goal", &[], None, None, true);
        server.join().expect("Gemini stream fixture completed");
        result
    };
    let streamed = validate(&valid).expect("completed Gemini call");
    let nonstreamed = super::parse_gemini_response_with_metadata(
        json!({"candidates":[{
            "finishReason":"STOP","content":{"role":"model","parts":[{"functionCall":{
                "id":"fixture-id","name":"complete_task","args":{"result":"done"}
            }}]}
        }]})
        .to_string()
        .as_bytes(),
        &super::super::AdvertisedToolNames::all_builtins(),
    )
    .expect("equivalent complete Gemini call");
    assert_eq!(
        streamed.action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    assert_eq!(streamed.action, nonstreamed.action);
    assert_eq!(streamed.tool_call_id, nonstreamed.tool_call_id);

    for body in [
        format!("{preview}{call}"),
        format!("{call}{call}{terminal}"),
        format!(
            "{call}{}",
            frame(json!({"candidates":[{"finishReason":"MAX_TOKENS"}]}))
        ),
        format!(
            "{call}{terminal}{}",
            frame(json!({"error":{"status":"UNAVAILABLE"}}))
        ),
        format!("{call}{terminal}{call}"),
        format!(
            "{}{}",
            frame(json!({"candidates":[{"index":0,"content":{"parts":[{
                "functionCall":{"name":"complete_task","args":{"result":"done"},"partialArgs":{"result":"do"}}
            }]}}]})),
            terminal
        ),
        format!(
            "{}{}",
            frame(json!({"candidates":[{"index":0,"content":{"parts":[{
                "functionCall":{"name":"complete_task","args":{"result":"done"},"willContinue":true}
            }]}}]})),
            terminal
        ),
        format!("event: unexpected\n{call}{terminal}"),
        format!("{preview}data: malformed-json\n\n{terminal}"),
    ] {
        assert!(
            validate(&body).is_err(),
            "unexpected usable action for {body}"
        );
    }
}

#[test]
fn gemini_native_stream_does_not_accept_a_call_arriving_after_cancellation() {
    use super::GeminiDecisionSource;
    use crate::agent_loop::WorkspaceAction;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let fixture = serve_controlled_sse(
        "data: {\"candidates\":[{\"finishReason\":\"STOP\",\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"complete_task\",\"args\":{\"result\":\"done\"}}}]}}]}\n\n"
    );
    let mut source = GeminiDecisionSource::with_stream_endpoint_for_test(
        "http://127.0.0.1:1/not-the-stream".to_owned(),
        fixture.endpoint.clone(),
    );
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&cancelled);
    let worker = std::thread::spawn(move || {
        source.choose_with_streaming("goal", &[], None, Some(&signal), true)
    });
    fixture
        .request_received
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    fixture.send_headers.send(()).unwrap();
    fixture
        .headers_sent
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    cancelled.store(true, Ordering::SeqCst);
    fixture.send_body.send(()).unwrap();
    let _ = fixture
        .body_write_succeeded
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    let selection = worker.join().unwrap().expect("cancelled decision");
    assert_eq!(selection.action, WorkspaceAction::Cancel);
    assert!(selection.tool_call_id.is_none());
    fixture.server.join().unwrap();
}

#[test]
fn anthropic_stream_stops_processing_frames_after_task_cancellation() {
    use super::AnthropicDecisionSource;
    use crate::agent_loop::WorkspaceAction;
    use std::sync::atomic::{AtomicBool, Ordering};

    let body = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"first\"}}\n\n",
        "event: content_block_delta\n",
        "data: malformed-json\n\n",
    );
    let (endpoint, server) = serve_local_sse(body);

    let mut source =
        AnthropicDecisionSource::with_endpoint("test-model", "local-test-key", 2, endpoint);
    let cancellation = AtomicBool::new(false);
    let mut forwarded_text = Vec::new();
    let action = source
        .stream_validated_action_with_text("goal", &[], None, Some(&cancellation), |text| {
            forwarded_text.push(text);
            cancellation.store(true, Ordering::SeqCst);
            Ok(())
        })
        .expect("cancellation returns a task-control action");

    assert_eq!(action.action, WorkspaceAction::Cancel);
    assert_eq!(forwarded_text, ["first"]);
    server.join().expect("server completed");
}

#[test]
fn anthropic_stream_selection_preserves_the_provider_call_id() {
    use super::AnthropicDecisionSource;
    use crate::agent_loop::WorkspaceAction;

    let body = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"preview\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"private reasoning\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"private signature\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"anthropic-stream-call\",\"name\":\"complete_task\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"result\\\":\\\"done\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let (endpoint, server) = serve_local_sse(body);
    let adapter =
        AnthropicDecisionSource::with_endpoint("test-model", "local-test-key", 1, endpoint);
    let mut source =
        super::ModelDecisionSource::from_source_for_test(super::AdapterId::ANTHROPIC, adapter);
    let mut text_chunks = Vec::new();

    assert!(source.supports_text_deltas());
    let selection = source.choose_action_with_text_deltas("goal", &[], None, None, &mut |text| {
        text_chunks.push(text)
    });

    assert_eq!(text_chunks, ["preview"]);
    assert_eq!(
        selection.action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    assert_eq!(
        selection.tool_call_id.as_ref().map(|id| id.as_str()),
        Some("anthropic-stream-call")
    );
    server.join().expect("server completed");
}

#[test]
fn xai_responses_stream_validates_completed_action() {
    assert_responses_stream_validates_action(super::ResponsesProvider::Xai);
}

/// A transport that closes before response.completed must never yield an action.
fn assert_responses_stream_rejects_truncated_tool_call(provider: super::ResponsesProvider) {
    use super::ResponsesDecisionSource;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local server");
    let endpoint = format!("http://{}", listener.local_addr().expect("local address"));
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept request");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set timeout");
        let mut request = [0_u8; 16384];
        let _read = socket.read(&mut request).expect("read request");
        let body = format!(
            "event: response.output_item.added\ndata: {}\n\n",
            serde_json::json!({
                "output_index": 0,
                "item": {"type": "function_call", "call_id": "call_a", "name": "read_file"}
            })
        );
        let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        socket
            .write_all(response.as_bytes())
            .expect("send partial SSE");
    });
    let mut source = ResponsesDecisionSource::with_endpoint(
        "test-model",
        provider,
        "local-test-key",
        2,
        endpoint,
    );
    assert!(source
        .choose_with_streaming_for_test("read README", &[], None, true)
        .is_err());
    server.join().expect("server completed");
}

#[test]
fn openai_responses_stream_rejects_truncated_tool_call() {
    assert_responses_stream_rejects_truncated_tool_call(super::ResponsesProvider::OpenAi);
}

#[test]
fn xai_responses_stream_rejects_truncated_tool_call() {
    assert_responses_stream_rejects_truncated_tool_call(super::ResponsesProvider::Xai);
}

#[test]
fn provider_capability_registry_covers_every_cli_provider() {
    use super::{DecisionProtocol, ProviderDecisionSourceRegistry};
    let source_registry = ProviderDecisionSourceRegistry::with_builtins();
    for descriptor in super::provider_descriptors() {
        let capabilities = descriptor.provider.capabilities();
        assert!(
            source_registry.contains(descriptor.adapter_id),
            "{} has a source factory",
            descriptor.selector
        );
        assert_eq!(
            capabilities.protocol, descriptor.protocol,
            "{} protocol",
            descriptor.selector
        );
        assert_eq!(
            capabilities.native_decision_streaming, descriptor.native_decision_streaming,
            "{} native decision-streaming metadata",
            descriptor.selector
        );
        assert_eq!(
            descriptor.native_decision_streaming,
            matches!(
                descriptor.protocol,
                DecisionProtocol::OllamaChat
                    | DecisionProtocol::GeminiGenerateContent
                    | DecisionProtocol::Responses
                    | DecisionProtocol::AnthropicMessages
            ) || matches!(descriptor.selector, "groq" | "deepseek"),
            "{} protocol feature",
            descriptor.selector
        );
    }
    assert!(super::ModelProvider::parse("unknown-provider").is_none());
}

#[test]
fn mistral_credentials_bind_to_the_fixed_endpoint() {
    let key = "local-mistral-test-key";
    let OpenAiCompatibleParts {
        provider,
        endpoint,
        api_key,
        extra_headers: headers,
    } = OpenAiCompatibleCredentials::Mistral {
        api_key: key.to_owned(),
    }
    .into_parts()
    .expect("Mistral credentials use a fixed endpoint");

    assert_eq!(provider, OpenAiCompatibleProvider::Mistral);
    assert_eq!(endpoint, "https://api.mistral.ai/v1/chat/completions");
    assert_eq!(api_key, key);
    assert!(headers.is_empty());
}

#[test]
fn nvidia_nim_binds_authorization_to_the_fixed_host_and_disables_native_streaming() {
    let key = "synthetic-nvidia-key".to_owned();
    let parts = OpenAiCompatibleCredentials::NvidiaNim {
        api_key: key.clone(),
    }
    .into_parts()
    .unwrap();
    assert_eq!(parts.provider, OpenAiCompatibleProvider::NvidiaNim);
    assert_eq!(
        parts.endpoint,
        "https://integrate.api.nvidia.com/v1/chat/completions"
    );
    assert_eq!(parts.api_key, key);
    assert!(parts.extra_headers.is_empty());
    let source = super::OpenAiCompatibleDecisionSource::new(
        "nvidia/nemotron-3-nano-30b-a3b",
        OpenAiCompatibleCredentials::NvidiaNim { api_key: key },
        1,
    )
    .unwrap();
    assert!(!super::ProviderDecisionSource::supports_text_deltas(
        &source
    ));
}
