//! Wire-level request tests: per-host headers, reasoning effort, Grok Build.

use super::*;

#[tokio::test]
async fn compatible_chat_url_and_tagged_models_survive_catalog_refresh_and_rejections() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let _lock = ENV_LOCK.lock();
    let _env = isolate_openrouter_autodetect_env();
    let home = TempDir::new().unwrap();
    let _home = EnvVarGuard::set("JCODE_HOME", home.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = jcode_base::config::NamedProviderConfig {
        base_url: format!("http://{addr}/proxy/v1/chat/completions/?rev=2&key=a%2Fb"),
        api_key: Some("fixture".into()),
        default_model: Some("qwen3:8b".into()),
        model_catalog: true,
        ..Default::default()
    };
    let mut provider =
        OpenRouterProvider::new_named_openai_compatible("workbench", &config).unwrap();
    provider.client = Client::builder().no_proxy().build().unwrap();

    let serve = async {
        // No alternate path, extra catalog fetch, or replay of a rejected POST.
        for (model, status, body) in [
            (
                None,
                200,
                r#"{"data":[{"id":"qwen3:8b","object":"model"}]}"#,
            ),
            (
                None,
                200,
                r#"{"data":[{"id":"qwen3:8b"},{"id":"phi4-mini:latest"},{"id":"future-coder:97b"}]}"#,
            ),
            (None, 200, "{}"),
            (
                Some("qwen3:8b"),
                404,
                "{\"error\":{\"type\":\"not_found_error\",\"message\":\"model 'qwen3:8b' not found\"}}\n",
            ),
            (
                Some("phi4-mini:latest"),
                400,
                "{\"error\":{\"type\":\"invalid_request_error\",\"message\":\"registry.ollama.ai/library/phi4-mini:latest does not support tools\"}}\n",
            ),
            (
                Some("future-coder:97b"),
                200,
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            ),
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
            }
            let path = if model.is_some() {
                "POST /proxy/v1/chat/completions"
            } else {
                "GET /proxy/v1/models"
            };
            assert_eq!(
                headers.lines().next().unwrap(),
                format!("{path}?rev=2&key=a%2Fb HTTP/1.1")
            );
            let headers = headers.to_ascii_lowercase();
            assert!(headers.contains("\r\nauthorization: bearer fixture\r\n"));
            if let Some(model) = model {
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap();
                let mut data = vec![0; length.parse().unwrap()];
                reader.read_exact(&mut data).await.unwrap();
                let request: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(request["model"], model);
                assert_eq!(request["tools"][0]["function"]["name"], "read");
                assert!(request.get("provider").is_none());
            }
            let kind = if status == 200 && model.is_some() {
                "text/event-stream"
            } else {
                "application/json"
            };
            let reply = format!(
                "HTTP/1.1 {status} Test\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    };
    let run = async {
        provider.prefetch_models().await.unwrap();
        provider.prefetch_models().await.unwrap();
        assert_eq!(provider.available_models_for_switching(), ["qwen3:8b"]);
        provider.refresh_model_catalog().await.unwrap();
        assert!(provider.refresh_model_catalog().await.is_err());
        assert!(
            provider
                .model_routes()
                .iter()
                .any(|route| route.model == "future-coder:97b"
                    && route.available
                    && route.api_method == "openai-compatible:workbench")
        );
        let tools = [ToolDefinition {
            name: "read".into(),
            description: "read".into(),
            input_schema: serde_json::json!({"type":"object","properties":{}}),
            defer_loading: false,
        }];
        for (selection, status) in [
            ("workbench:qwen3:8b", Some("404 Not Found")),
            ("phi4-mini:latest", Some("400 Bad Request")),
            ("workbench:future-coder:97b", None),
        ] {
            provider.set_model(selection).unwrap();
            let events = provider
                .complete(&[Message::user("test")], &tools, "", None)
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await;
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, Ok(StreamEvent::RetryRollback { .. })))
            );
            if let Some(status) = status {
                let failure = events.last().unwrap().as_ref().unwrap_err().to_string();
                assert!(failure.contains(&format!("\n  status: {status}\n  response: ")));
                assert!(failure.contains("\n\n"));
            } else {
                assert!(events.iter().all(Result::is_ok));
                assert!(events.iter().any(
                    |event| matches!(event, Ok(StreamEvent::TextDelta(text)) if text == "ok")
                ));
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), futures::future::join(serve, run))
        .await
        .unwrap();
}

#[tokio::test]
async fn named_profile_headers_reach_chat_and_catalog_without_leaking() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    for configured in [true, false] {
        let (base_url, captured) = spawn_single_response_chat_server();
        let profile = jcode_base::config::NamedProviderConfig {
            base_url: base_url.clone(),
            api_key: Some("profile-test-key".into()),
            default_model: Some("example-model".into()),
            headers: if configured {
                std::collections::BTreeMap::from([
                    ("User-Agent".into(), "example-coding-client/1.0".into()),
                    ("X-Client".into(), "profile-only".into()),
                ])
            } else {
                Default::default()
            },
            ..Default::default()
        };
        let provider = OpenRouterProvider::new_named_openai_compatible("headers-test", &profile)
            .expect("profile should initialize");
        let auth = (provider.auth)().unwrap();
        for base in [&base_url, "https://api.anthropic.com/v1"] {
            let request = auth
                .apply_catalog(Client::new().get(format!("{base}/models")), base)
                .await
                .unwrap()
                .build()
                .unwrap();
            assert_eq!(request.headers().contains_key("x-client"), configured);
            if configured {
                assert_eq!(request.headers()["user-agent"], "example-coding-client/1.0");
            }
            if base.contains("api.anthropic.com") {
                assert_eq!(request.headers()["x-api-key"], "profile-test-key");
                assert!(!request.headers().contains_key("authorization"));
            } else {
                assert_eq!(
                    request.headers()["authorization"],
                    "Bearer profile-test-key"
                );
            }
        }
        let mut stream = provider
            .complete(&[Message::user("hello")], &[], "test", None)
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        let raw = captured
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .to_ascii_lowercase();
        assert!(raw.contains("authorization: bearer profile-test-key"));
        assert_eq!(raw.contains("x-client: profile-only"), configured);
        assert_eq!(
            raw.contains("user-agent: example-coding-client/1.0"),
            configured
        );
    }
}

#[test]
fn named_profile_headers_reject_invalid_headers_without_echoing_values() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    for (name, value) in [
        ("bad header", "private-value"),
        ("x-client", "private\r\nvalue"),
    ] {
        let profile = jcode_base::config::NamedProviderConfig {
            base_url: "http://localhost:1234/v1".into(),
            auth: jcode_base::config::NamedProviderAuth::None,
            headers: std::collections::BTreeMap::from([(name.into(), value.into())]),
            ..Default::default()
        };
        let error =
            match OpenRouterProvider::new_named_openai_compatible("invalid-header", &profile) {
                Ok(_) => panic!("invalid header should be rejected"),
                Err(error) => format!("{error:#}"),
            };
        assert!(error.contains("Invalid"));
        assert!(!error.contains("private"));
    }
}

/// Issue #1167: OpenCode Go/Zen require a stable per-conversation
/// `x-opencode-session` header; other OpenAI-compatible hosts must not get it.
#[test]
fn opencode_session_header_only_for_opencode_hosts() {
    assert!(is_opencode_api_base("https://opencode.ai/zen/go/v1"));
    assert!(is_opencode_api_base("https://opencode.ai/zen/v1"));
    assert!(is_opencode_api_base("https://api.opencode.ai/v1"));
    assert!(!is_opencode_api_base("https://openrouter.ai/api/v1"));
    assert!(!is_opencode_api_base("https://api.deepseek.com/v1"));
    assert!(!is_opencode_api_base("not a url"));

    let client = reqwest::Client::new();
    let req = apply_opencode_session_header(
        client.post("https://opencode.ai/zen/go/v1/chat/completions"),
        "https://opencode.ai/zen/go/v1",
        "conv-123",
    )
    .build()
    .unwrap();
    assert_eq!(
        req.headers()
            .get(OPENCODE_SESSION_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("conv-123")
    );

    let req = apply_opencode_session_header(
        client.post("https://openrouter.ai/api/v1/chat/completions"),
        "https://openrouter.ai/api/v1",
        "conv-123",
    )
    .build()
    .unwrap();
    assert!(req.headers().get(OPENCODE_SESSION_HEADER).is_none());
}

#[test]
fn opencode_session_ids_are_uuids_and_unique() {
    let a = new_conversation_id();
    let b = new_conversation_id();
    assert_ne!(a, b);
    assert!(uuid::Uuid::parse_str(&a).is_ok());
}

/// Wire-level check for issue #1167: a real `chat/completions` request whose
/// api_base host is `opencode.ai` carries `x-opencode-session`, and a
/// request to another host does not. The DNS override points the hostname at
/// a local listener, so the full stream path (including retries) is exercised.
fn spawn_header_capturing_server() -> (std::net::SocketAddr, std::sync::mpsc::Receiver<String>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        loop {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            let mut buf = vec![0u8; 65536];
            let n = stream.read(&mut buf).unwrap_or(0);
            // Chat preflight may fetch model/pricing metadata. Return the actual
            // Grok catalog shape rather than treating GET /models as an SSE chat.
            if String::from_utf8_lossy(&buf[..n]).starts_with("GET /v1/models ") {
                let body = r#"{"data":[{"model":"grok-4.6","context_window":500000}]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                continue;
            }
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            break;
        }
    });
    (addr, rx)
}

fn captured_request_for_host(host: &str, conversation_id: &str) -> String {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let (addr, rx) = spawn_header_capturing_server();
        let client = reqwest::Client::builder()
            .resolve(host, addr)
            .build()
            .expect("client");
        let api_base = format!("http://{host}:{}/zen/go/v1", addr.port());
        let (tx, mut events) = tokio::sync::mpsc::channel::<anyhow::Result<StreamEvent>>(64);
        super::openrouter_sse_stream::run_stream_with_retries(
            client,
            api_base,
            ProviderAuth::None {
                label: "test".to_string(),
            },
            false,
            conversation_id.to_string(),
            serde_json::json!({"model": "m", "messages": [], "stream": true}),
            false,
            tx,
            Arc::new(Mutex::new(None)),
            "m".to_string(),
            false,
            false,
            None,
        )
        .await;
        while events.recv().await.is_some() {}
        rx.recv_timeout(Duration::from_secs(5))
            .expect("server captured request")
    })
}

#[test]
fn opencode_session_header_is_sent_on_the_wire_only_to_opencode_hosts() {
    let raw = captured_request_for_host("opencode.ai", "conv-wire-1167").to_ascii_lowercase();
    assert!(
        raw.contains("x-opencode-session: conv-wire-1167"),
        "opencode.ai request lacked the header:\n{raw}"
    );

    let raw = captured_request_for_host("example.test", "conv-wire-1167").to_ascii_lowercase();
    assert!(
        !raw.contains("x-opencode-session"),
        "non-opencode host received the header:\n{raw}"
    );
}

#[test]
fn issue_2020_explicit_none_respects_compatible_profile_opt_in_on_wire() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    for (profile_id, model, support, reasoning, expected) in [
        (
            "litellm",
            "deepseek-reasoner",
            Some(true),
            true,
            Some("none"),
        ),
        ("litellm", "gpt-5", Some(true), true, Some("none")),
        ("litellm", "deepseek-reasoner", Some(false), true, None),
        ("litellm", "deepseek-reasoner", Some(true), false, None),
        ("deepseek", "deepseek-reasoner", None, true, None),
        ("zai", "glm-5", None, true, None),
        ("custom", "gpt-5", None, true, None),
    ] {
        let (api_base, captured) = spawn_single_response_chat_server();
        let profile = jcode_base::config::NamedProviderConfig {
            base_url: api_base,
            api_key: Some("test-key".into()),
            default_model: Some(model.into()),
            supports_reasoning_effort: support,
            models: vec![jcode_base::config::NamedProviderModelConfig {
                id: model.into(),
                reasoning: Some(reasoning),
                ..Default::default()
            }],
            ..Default::default()
        };
        let provider =
            OpenRouterProvider::new_named_openai_compatible(profile_id, &profile).unwrap();
        if expected.is_some() {
            provider.set_reasoning_effort("none").unwrap();
        } else {
            // Unsupported routes must not leak even a previously stored effort.
            *provider.reasoning_effort.try_write().unwrap() = Some("none".into());
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut stream = provider
                .complete(&[Message::user("hello")], &[], "test", None)
                .await
                .unwrap();
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        });
        let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(raw.starts_with("POST /v1/chat/completions "), "{raw}");
        let body: serde_json::Value =
            serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["model"], model);
        assert_eq!(
            body.get("reasoning_effort").and_then(|v| v.as_str()),
            expected,
            "profile={profile_id} model={model} support={support:?} reasoning={reasoning}: {body}"
        );
        assert!(body.get("reasoning").is_none(), "{body}");
    }
}

#[test]
fn configured_swarm_root_effort_covers_all_wire_formats() {
    let unified = make_provider();
    let deepseek = OpenRouterProvider {
        profile_id: Some("deepseek".into()),
        ..make_custom_compatible_provider()
    };
    let openai = OpenRouterProvider {
        profile_id: Some("zai".into()),
        ..make_custom_compatible_provider()
    };
    {
        let mode = "swarm";
        for (provider, strict, field, max) in [
            (&unified, false, "reasoning", "xhigh"),
            (&deepseek, false, "reasoning_effort", "max"),
            (&openai, false, "reasoning_effort", "max"),
            (&openai, true, "reasoning_effort", "xhigh"),
        ] {
            provider.set_reasoning_effort(mode).unwrap();
            for (resolved, expected) in [("low", "low"), ("medium", "medium"), ("max", max)] {
                let mut request = serde_json::json!({});
                assert!(provider.apply_resolved_reasoning_effort(&mut request, resolved, strict));
                let wire = if field == "reasoning" {
                    &request[field]["effort"]
                } else {
                    &request[field]
                };
                assert_eq!(wire, expected);
                assert_eq!(provider.reasoning_effort().as_deref(), Some(mode));
            }
            let mut request = serde_json::json!({});
            assert_eq!(
                provider.apply_resolved_reasoning_effort(&mut request, "none", strict),
                field == "reasoning"
            );
            if field == "reasoning" {
                assert_eq!(request[field]["effort"], "none");
            } else {
                assert!(request.get(field).is_none());
            }
        }
    }
    for (effort, expected) in [("minimal", "low"), ("xhigh", "high")] {
        let mut request = serde_json::json!({});
        assert!(deepseek.apply_resolved_reasoning_effort(&mut request, effort, false));
        assert_eq!(request["reasoning_effort"], expected);
    }
}

#[test]
fn azure_tool_turn_uses_responses_with_reasoning_and_replays_tool_history() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (requests_tx, requests_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for turn in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
                if let Some(headers_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers =
                        String::from_utf8_lossy(&bytes[..headers_end]).to_ascii_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    if bytes.len() >= headers_end + 4 + length {
                        break;
                    }
                }
            }
            requests_tx.send(String::from_utf8(bytes).unwrap()).unwrap();
            let body = if turn == 0 {
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[],\"encrypted_content\":\"encrypted-reasoning\"}}\n\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":\"\"}}\n\ndata: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_1\",\"arguments\":\"{\\\"cmd\\\":\\\"pwd\\\"}\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n"
            } else {
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n"
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    let provider = OpenRouterProvider {
        api_base: format!("http://{addr}/openai/v1"),
        profile_id: Some("azure-openai".into()),
        builtin_azure: true,
        auth: Arc::new(|| {
            Ok(ProviderAuth::HeaderValue {
                header_name: reqwest::header::HeaderName::from_static("api-key"),
                value: "test-key".into(),
                label: "test".into(),
            })
        }),
        ..make_custom_compatible_provider()
    };
    provider.set_model("southindia-production").unwrap();
    provider.set_reasoning_effort("high").unwrap();
    let tools = vec![ToolDefinition {
        name: "bash".into(),
        description: "run".into(),
        input_schema: serde_json::json!({"type":"object","properties":{"cmd":{"type":"string"}}}),
        defer_loading: false,
    }];
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut first = provider
            .complete(&[Message::user("run pwd")], &tools, "sys", None)
            .await
            .unwrap();
        let mut called = false;
        let mut reasoning = None;
        while let Some(event) = first.next().await {
            match event.unwrap() {
                StreamEvent::ToolUseStart { .. } => called = true,
                StreamEvent::OpenAIReasoning {
                    id,
                    summary,
                    encrypted_content,
                    status,
                } => {
                    reasoning = Some(ContentBlock::OpenAIReasoning {
                        id,
                        summary,
                        encrypted_content,
                        status,
                    });
                }
                _ => {}
            }
        }
        assert!(called, "Responses function call must reach the agent");
        let mut assistant = Message::assistant_text("");
        assistant.content = vec![
            reasoning.expect("encrypted reasoning item must reach the agent"),
            ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({"cmd":"pwd"}),
                thought_signature: None,
            },
        ]
        .into();
        let history = [
            Message::user("run pwd"),
            assistant,
            Message::tool_result("call_1", "/repo", false),
        ];
        let mut second = provider
            .complete(&history, &tools, "sys", None)
            .await
            .unwrap();
        let mut text = false;
        while let Some(event) = second.next().await {
            if matches!(event.unwrap(), StreamEvent::TextDelta(_)) {
                text = true;
            }
        }
        assert!(text, "Responses text must reach the agent");
    });
    let requests = [
        requests_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        requests_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
    ];
    for raw in &requests {
        assert!(raw.starts_with("POST /openai/v1/responses "), "{raw}");
        assert!(
            raw.to_ascii_lowercase().contains("api-key: test-key"),
            "{raw}"
        );
        let body: serde_json::Value =
            serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["model"], "southindia-production");
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["tools"][0]["name"], "bash");
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["store"], false);
    }
    let followup: serde_json::Value =
        serde_json::from_str(requests[1].split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert!(
        followup["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call" && item["call_id"] == "call_1")
    );
    assert!(
        followup["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["call_id"] == "call_1")
    );
    assert!(
        followup["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "reasoning"
                && item["encrypted_content"] == "encrypted-reasoning")
    );
}

#[test]
fn azure_runtime_constructor_preserves_azure_route_identity() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::set("JCODE_OPENROUTER_CACHE_NAMESPACE", "azure-openai");
    let _base = EnvVarGuard::set(
        "JCODE_OPENROUTER_API_BASE",
        "https://example.services.ai.azure.com/openai/v1",
    );
    let _features = EnvVarGuard::set("JCODE_OPENROUTER_PROVIDER_FEATURES", "0");
    let _catalog = EnvVarGuard::set("JCODE_OPENROUTER_MODEL_CATALOG", "0");
    let _auth = EnvVarGuard::set("JCODE_OPENROUTER_AUTH_HEADER", "api-key");
    let _key_name = EnvVarGuard::set(
        "JCODE_OPENROUTER_API_KEY_NAME",
        jcode_base::auth::azure::API_KEY_ENV,
    );
    let _env_file = EnvVarGuard::set(
        "JCODE_OPENROUTER_ENV_FILE",
        jcode_base::auth::azure::ENV_FILE,
    );
    let _key = EnvVarGuard::set(jcode_base::auth::azure::API_KEY_ENV, "test-key");
    let _model = EnvVarGuard::set("JCODE_OPENROUTER_MODEL", "southindia-production");
    let _azure_effort = EnvVarGuard::set("AZURE_OPENAI_REASONING_EFFORT", "high");
    let provider = OpenRouterProvider::new().unwrap();
    assert_eq!(provider.profile_id.as_deref(), Some("azure-openai"));
    assert!(!provider.is_user_named_profile());
    let (label, api_method, _) = provider.direct_openai_compatible_route_parts().unwrap();
    assert_eq!(provider.runtime_display_name(), "Azure OpenAI");
    assert_eq!(label, "Azure OpenAI");
    assert_eq!(api_method, "openrouter");
    assert!(provider.supports_openai_reasoning_effort());
    assert_eq!(provider.reasoning_effort().as_deref(), Some("high"));
    assert_eq!(provider.model(), "southindia-production");
    provider.set_model("another-deployment").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("high"));
    let fork = provider.fork();
    assert_eq!(fork.runtime_display_name(), "Azure OpenAI");
    assert!(
        fork.model_routes()
            .iter()
            .any(|route| route.api_method == "openrouter")
    );
}

#[test]
fn named_azure_openai_profile_keeps_chat_protocol_and_named_route() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    let (api_base, captured) = spawn_single_response_chat_server();
    let profile = jcode_base::config::NamedProviderConfig {
        base_url: api_base,
        api_key: Some("test-key".into()),
        default_model: Some("custom-chat-deployment".into()),
        ..Default::default()
    };
    let provider =
        OpenRouterProvider::new_named_openai_compatible("azure-openai", &profile).unwrap();
    assert!(provider.is_user_named_profile());
    assert_eq!(provider.runtime_display_name(), "azure-openai");
    let (label, method, _) = provider.direct_openai_compatible_route_parts().unwrap();
    assert_eq!(label, "azure-openai");
    assert_eq!(method, "openai-compatible:azure-openai");
    assert!(!provider.supports_openai_reasoning_effort());
    let fork = provider.fork();
    assert_eq!(fork.runtime_display_name(), "azure-openai");
    assert!(
        fork.model_routes()
            .iter()
            .any(|route| route.api_method == "openai-compatible:azure-openai")
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut stream = fork
            .complete(&[Message::user("hello")], &[], "test", None)
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    });
    let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(raw.starts_with("POST /v1/chat/completions "), "{raw}");
    let body: serde_json::Value =
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["model"], "custom-chat-deployment");
    assert!(body.get("messages").is_some());
    assert!(body.get("input").is_none());
}

#[test]
fn builtin_azure_does_not_send_global_reasoning_default_to_unknown_deployment() {
    let _lock = ENV_LOCK.lock();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set("JCODE_HOME", home.path().to_str().unwrap());
    let (api_base, captured) = spawn_single_response_chat_server();
    let _namespace = EnvVarGuard::set("JCODE_OPENROUTER_CACHE_NAMESPACE", "azure-openai");
    let _base = EnvVarGuard::set("JCODE_OPENROUTER_API_BASE", api_base);
    let _features = EnvVarGuard::set("JCODE_OPENROUTER_PROVIDER_FEATURES", "0");
    let _catalog = EnvVarGuard::set("JCODE_OPENROUTER_MODEL_CATALOG", "0");
    let _key_name = EnvVarGuard::set(
        "JCODE_OPENROUTER_API_KEY_NAME",
        jcode_base::auth::azure::API_KEY_ENV,
    );
    let _env_file = EnvVarGuard::set(
        "JCODE_OPENROUTER_ENV_FILE",
        jcode_base::auth::azure::ENV_FILE,
    );
    let _key = EnvVarGuard::set(jcode_base::auth::azure::API_KEY_ENV, "test-key");
    let _model = EnvVarGuard::set("JCODE_OPENROUTER_MODEL", "nonreasoning-deployment");
    let _azure_effort = EnvVarGuard::remove("AZURE_OPENAI_REASONING_EFFORT");
    let provider = OpenRouterProvider::new().unwrap();
    provider.set_model("nonreasoning-deployment").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut stream = provider
            .complete(&[Message::user("hello")], &[], "test", None)
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    });
    let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(raw.starts_with("POST /v1/responses "), "{raw}");
    let body: serde_json::Value =
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["model"], "nonreasoning-deployment");
    assert!(
        body.get("reasoning").is_none(),
        "unexpected reasoning default: {body}"
    );
}

#[test]
fn azure_responses_http_error_names_the_actual_route() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let body = r#"{"error":{"message":"deployment missing"}}"#;
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    });
    let provider = OpenRouterProvider {
        api_base: format!("http://{addr}/openai/v1"),
        profile_id: Some("azure-openai".into()),
        builtin_azure: true,
        ..make_custom_compatible_provider()
    };
    provider.set_model("custom-deployment").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let error = rt.block_on(async {
        let mut stream = provider
            .complete(&[Message::user("test")], &[], "", None)
            .await
            .unwrap();
        loop {
            match stream.next().await {
                Some(Err(error)) => break error,
                Some(Ok(_)) => continue,
                None => panic!("HTTP 400 must reach the caller"),
            }
        }
    });
    let error = error.to_string();
    assert!(
        error.contains("Azure OpenAI Responses request failed"),
        "{error}"
    );
    assert!(error.contains("/openai/v1/responses"), "{error}");
    assert!(error.contains("custom-deployment"), "{error}");
}

#[test]
fn configured_swarm_root_effort_reads_real_config() {
    // Run this single test in a child process so changing config cannot race
    // other provider tests or reuse an already-initialized global config cache.
    if jcode_env::var_os("JCODE_TEST_SWARM_ROOT_CHILD").is_none() {
        let output = jcode_env::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env("JCODE_TEST_SWARM_ROOT_CHILD", "1")
            .env("JCODE_SWARM_ROOT_EFFORT", "low")
            .output()
            .expect("run isolated config test");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    {
        let (mode, expected) = ("swarm", "low");
        let (api_base, request_rx) = spawn_single_response_chat_server();
        let provider = OpenRouterProvider {
            api_base,
            supports_model_catalog: false,
            ..make_provider()
        };
        provider.set_reasoning_effort(mode).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut stream = provider.complete(&[], &[], "test", None).await.unwrap();
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        });
        let request = request_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            request.contains(&format!(r#""reasoning":{{"effort":"{expected}"}}"#)),
            "{request}"
        );
        assert_eq!(provider.reasoning_effort().as_deref(), Some(mode));
    }
}

/// Grok Build: a real chat/completions request built by the Grok Build
/// subscription runtime carries the OIDC bearer from `$GROK_HOME/auth.json`
/// and the Grok CLI identity headers the chat proxy requires, plus Jcode's
/// tools in OpenAI format (Jcode owns tool execution).
#[test]
fn grok_build_subscription_request_spoofs_grok_cli_and_uses_oidc_bearer() {
    let _lock = ENV_LOCK.lock();
    let grok_home = TempDir::new().expect("grok home");
    std::fs::write(
        grok_home.path().join("auth.json"),
        format!(
            r#"{{"https://auth.x.ai::{}": {{"key":"oidc-access","auth_mode":"oidc","expires_at":"2999-01-01T00:00:00Z"}}}}"#,
            jcode_base::auth::grok_build::OAUTH_CLIENT_ID
        ),
    )
    .expect("auth.json");
    let _home = EnvVarGuard::set("GROK_HOME", grok_home.path());
    let _deploy = EnvVarGuard::remove("GROK_DEPLOYMENT_KEY");
    let _version = EnvVarGuard::set("JCODE_GROK_CLI_VERSION", "9.8.7");
    let (addr, rx) = spawn_header_capturing_server();
    let _base = EnvVarGuard::set(
        "GROK_CLI_CHAT_PROXY_BASE_URL",
        format!("http://127.0.0.1:{}/v1", addr.port()),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let raw = rt.block_on(async {
        let provider = OpenRouterProvider::new_grok_build_subscription("grok-4.6");
        assert_eq!(provider.context_window(), 500_000);
        let tools = vec![ToolDefinition {
            name: "bash".to_string(),
            description: "run".to_string(),
            input_schema: serde_json::json!({"type":"object","properties":{"cmd":{"type":"string"}}}),
            defer_loading: false,
        }];
        let mut stream = provider
            .complete(&[Message::user("hello")], &tools, "sys", None)
            .await
            .expect("stream");
        while stream.next().await.is_some() {}
        rx.recv_timeout(Duration::from_secs(5))
            .expect("server captured request")
    });
    let lower = raw.to_ascii_lowercase();
    assert!(lower.starts_with("post /v1/chat/completions "), "{raw}");
    for expected in [
        "authorization: bearer oidc-access",
        "user-agent: grok-cli/9.8.7",
        "x-xai-token-auth: xai-grok-cli",
        "x-grok-client-version: 9.8.7",
        "x-grok-client-identifier: grok-shell",
        "x-grok-client-surface: cli",
        "x-grok-model-override: grok-4.6",
        "x-grok-conv-id: ",
        "x-grok-req-id: ",
    ] {
        assert!(lower.contains(expected), "missing `{expected}` in:\n{raw}");
    }
    assert!(!lower.contains("user-agent: jcode"), "{raw}");
    assert!(!lower.contains("http-referer"), "{raw}");
    let body: serde_json::Value =
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).expect("body")).expect("json body");
    assert_eq!(body["model"], "grok-4.6");
    assert_eq!(body["stream"], true);
    assert_eq!(body["tools"][0]["function"]["name"], "bash");
    assert_eq!(body["messages"][0]["role"], "system");
    assert!(body.get("reasoning_effort").is_none());
}

fn named_profile_with_api(
    base_url: String,
    api: Option<&str>,
) -> jcode_base::config::NamedProviderConfig {
    jcode_base::config::NamedProviderConfig {
        base_url,
        api: api.map(ToString::to_string),
        api_key: Some("profile-test-key".into()),
        default_model: Some("any-model".into()),
        headers: std::collections::BTreeMap::from([
            ("User-Agent".into(), "codex_cli_rs/0.80.0".into()),
            ("originator".into(), "codex_cli_rs".into()),
        ]),
        extra_body: Some(serde_json::json!({ "store": false })),
        ..Default::default()
    }
}

#[test]
fn named_profile_api_responses_flag_is_case_insensitive_and_opt_in() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    for (api, expected) in [
        (Some("responses"), true),
        (Some(" Responses "), true),
        (Some("chat"), false),
        (Some(""), false),
        (None, false),
    ] {
        let profile = named_profile_with_api("http://localhost:1/v1".into(), api);
        let provider = OpenRouterProvider::new_named_openai_compatible("api-flag", &profile)
            .expect("profile should initialize");
        assert_eq!(provider.profile_api_responses, expected, "api={api:?}");
        // fork() must keep the routing decision.
        let forked = provider.fork();
        drop(forked);
    }
    // A model outside every allowlist still routes to /responses only via the flag.
    assert!(!crate::opencode_go_responses::model_uses_responses_api(
        "http://localhost:1/v1",
        Some("api-flag"),
        "gpt-6-astra"
    ));
}

#[tokio::test]
async fn named_profile_api_responses_posts_to_responses_with_headers_and_store_false() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    for (api, route) in [
        (Some("responses"), "POST /v1/responses "),
        (None, "POST /v1/chat/completions "),
    ] {
        let (base_url, captured) = spawn_single_response_chat_server();
        let profile = named_profile_with_api(base_url, api);
        let provider = OpenRouterProvider::new_named_openai_compatible("resp-wire", &profile)
            .expect("profile should initialize");
        let mut stream = provider
            .complete(&[Message::user("hello")], &[], "test", None)
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            let _ = event;
        }
        let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(raw.starts_with(route), "{raw}");
        let lower = raw.to_ascii_lowercase();
        assert!(lower.contains("user-agent: codex_cli_rs/0.80.0"), "{raw}");
        assert!(lower.contains("originator: codex_cli_rs"), "{raw}");
        let body: serde_json::Value =
            serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["store"], false, "{body}");
        assert_eq!(body.get("input").is_some(), api.is_some(), "{body}");
        assert_eq!(body.get("messages").is_some(), api.is_none(), "{body}");
    }
}

fn spawn_scripted_responses_server(
    responses: Vec<String>,
) -> (String, std::sync::mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for response in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&raw[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_length
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&raw).into_owned());
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}/v1"), rx)
}

fn ok_responses_http() -> String {
    ok_responses_http_with_headers(&[])
}

fn ok_responses_http_with_headers(extra_headers: &[(&str, &str)]) -> String {
    let body = "data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
    let mut headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        headers.push_str(&format!("{name}: {value}\r\n"));
    }
    headers.push_str("Connection: close\r\n\r\n");
    headers.push_str(body);
    headers
}

fn spawn_multi_response_chat_server(
    expected_requests: usize,
) -> (String, std::sync::mpsc::Receiver<String>) {
    spawn_scripted_responses_server(
        (0..expected_requests)
            .map(|_| ok_responses_http())
            .collect(),
    )
}

fn header_values_ci(raw_http: &str, name: &str) -> Vec<String> {
    raw_http
        .split("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
        .collect()
}

#[tokio::test]
async fn named_profile_api_responses_sends_session_id_and_prompt_cache_key() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    let _extra_body = EnvVarGuard::remove("JCODE_OPENAI_EXTRA_BODY");
    let (base_url, captured) = spawn_multi_response_chat_server(5);
    let profile = named_profile_with_api(base_url, Some("responses"));
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-session", &profile)
        .expect("profile should initialize");

    // 1. Before set_session_id, falls back to stable per-instance UUID.
    let fallback_id = provider.responses_session_id();
    assert!(uuid::Uuid::parse_str(&fallback_id).is_ok(), "{fallback_id}");
    let mut stream = provider
        .complete(&[Message::user("first")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw1 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let body1: serde_json::Value =
        serde_json::from_str(raw1.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body1["prompt_cache_key"], fallback_id);
    assert_eq!(
        header_values_ci(&raw1, "session-id"),
        vec![fallback_id.clone()]
    );

    // 2. set_session_id derives a deterministic UUID v5 for non-UUID session IDs
    // (never leaking raw `session_*` names) and ignores empty/whitespace calls.
    provider.set_session_id("  session_xingchi_123  ");
    provider.set_session_id("   ");
    let expected_parent = responses_session_uuid("session_xingchi_123");
    let parsed_parent = uuid::Uuid::parse_str(&expected_parent).expect("valid UUID");
    assert_eq!(parsed_parent.get_version_num(), 5);
    assert_ne!(expected_parent, "session_xingchi_123");
    assert!(!expected_parent.contains("session_"));
    let mut stream = provider
        .complete(&[Message::user("second")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw2 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let body2: serde_json::Value =
        serde_json::from_str(raw2.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body2["prompt_cache_key"], expected_parent);
    assert_eq!(
        header_values_ci(&raw2, "session-id"),
        vec![expected_parent.clone()]
    );

    // 3. fork() starts with its own isolated identity and mutating the fork
    // never alters the parent.
    let fork = provider.fork();
    let mut stream = fork
        .complete(&[Message::user("fork-default")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw3 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let body3: serde_json::Value =
        serde_json::from_str(raw3.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let fork_default = body3["prompt_cache_key"].as_str().unwrap().to_string();
    assert!(
        uuid::Uuid::parse_str(&fork_default).is_ok(),
        "{fork_default}"
    );
    assert_ne!(fork_default, expected_parent);
    assert_ne!(fork_default, fallback_id);
    assert_eq!(header_values_ci(&raw3, "session-id"), vec![fork_default]);

    fork.set_session_id("session_child_456");
    let expected_child = responses_session_uuid("session_child_456");
    assert_eq!(provider.responses_session_id(), expected_parent);
    let mut stream = fork
        .complete(&[Message::user("fork-bound")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw4 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let body4: serde_json::Value =
        serde_json::from_str(raw4.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body4["prompt_cache_key"], expected_child);
    assert_eq!(header_values_ci(&raw4, "session-id"), vec![expected_child]);

    // 4. An already-valid UUID session ID is preserved verbatim (normalized).
    let existing_uuid = "0195a3f1-1234-7000-8000-abcdef123456";
    fork.set_session_id(existing_uuid);
    let mut stream = fork
        .complete(&[Message::user("fork-uuid")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw5 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let body5: serde_json::Value =
        serde_json::from_str(raw5.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body5["prompt_cache_key"], existing_uuid);
    assert_eq!(
        header_values_ci(&raw5, "session-id"),
        vec![existing_uuid.to_string()]
    );
}

#[tokio::test]
async fn named_profile_api_responses_respects_overrides_and_invalid_header_values() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    let _extra_body = EnvVarGuard::remove("JCODE_OPENAI_EXTRA_BODY");

    // 1. extra_body prompt_cache_key override stays synced with session-id header.
    let (base_url, captured) = spawn_multi_response_chat_server(1);
    let mut profile = named_profile_with_api(base_url, Some("responses"));
    profile.extra_body = Some(serde_json::json!({
        "store": false,
        "prompt_cache_key": "custom-extra-key"
    }));
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-override", &profile)
        .expect("profile should initialize");
    provider.set_session_id("session_ignored_by_extra");
    let mut stream = provider
        .complete(&[Message::user("hello")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let body: serde_json::Value =
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["prompt_cache_key"], "custom-extra-key");
    assert_eq!(
        header_values_ci(&raw, "session-id"),
        vec!["custom-extra-key".to_string()]
    );

    // 2. Explicit profile Session-Id header is preserved without duplication.
    let (base_url, captured) = spawn_multi_response_chat_server(1);
    let mut profile = named_profile_with_api(base_url, Some("responses"));
    profile
        .headers
        .insert("Session-Id".into(), "pinned-header-id".into());
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-pinned", &profile)
        .expect("profile should initialize");
    provider.set_session_id("session_body_id");
    let mut stream = provider
        .complete(&[Message::user("hello")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let body: serde_json::Value =
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(
        body["prompt_cache_key"],
        responses_session_uuid("session_body_id")
    );
    assert_eq!(
        header_values_ci(&raw, "session-id"),
        vec!["pinned-header-id".to_string()]
    );

    // 3. Invalid HTTP header bytes in extra_body prompt_cache_key skip session-id header safely,
    // while invalid bytes passed to set_session_id are hashed to a valid UUID.
    let (base_url, captured) = spawn_multi_response_chat_server(1);
    let mut profile = named_profile_with_api(base_url, Some("responses"));
    profile.extra_body = Some(serde_json::json!({
        "store": false,
        "prompt_cache_key": "bad\r\nvalue"
    }));
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-invalid-hdr", &profile)
        .expect("profile should initialize");
    let mut stream = provider
        .complete(&[Message::user("hello")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(header_values_ci(&raw, "session-id").is_empty(), "{raw}");

    let (base_url, captured) = spawn_multi_response_chat_server(1);
    let profile = named_profile_with_api(base_url, Some("responses"));
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-hashed-hdr", &profile)
        .expect("profile should initialize");
    provider.set_session_id("bad\r\nvalue");
    let expected_hashed = responses_session_uuid("bad\r\nvalue");
    let mut stream = provider
        .complete(&[Message::user("hello")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(header_values_ci(&raw, "session-id"), vec![expected_hashed]);

    // 4. Null or non-string extra_body prompt_cache_key omits session-id header.
    for override_value in [serde_json::Value::Null, serde_json::json!(123)] {
        let (base_url, captured) = spawn_multi_response_chat_server(1);
        let mut profile = named_profile_with_api(base_url, Some("responses"));
        profile.extra_body = Some(serde_json::json!({
            "store": false,
            "prompt_cache_key": override_value,
        }));
        let provider = OpenRouterProvider::new_named_openai_compatible("resp-non-str", &profile)
            .expect("profile should initialize");
        provider.set_session_id("session_should_not_leak");
        let mut stream = provider
            .complete(&[Message::user("hello")], &[], "test", None)
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            let _ = event;
        }
        let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(header_values_ci(&raw, "session-id").is_empty(), "{raw}");
    }
}

#[tokio::test]
async fn chat_completions_and_non_profile_responses_omit_session_id_header() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    let _extra_body = EnvVarGuard::remove("JCODE_OPENAI_EXTRA_BODY");

    // 1. Chat Completions profile omits both prompt_cache_key and session-id.
    let (base_url, captured) = spawn_multi_response_chat_server(1);
    let profile = named_profile_with_api(base_url, None);
    let provider = OpenRouterProvider::new_named_openai_compatible("chat-only", &profile)
        .expect("profile should initialize");
    provider.set_session_id("session_chat_1");
    let mut stream = provider
        .complete(&[Message::user("hello")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let body: serde_json::Value =
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert!(body.get("prompt_cache_key").is_none(), "{body}");
    assert!(header_values_ci(&raw, "session-id").is_empty(), "{raw}");

    // 2. Non-profile Responses routes (e.g., OpenCode Go / Muse) do not leak
    // `session-id` even if `prompt_cache_key` appears in request body.
    let (base_url, captured) = spawn_multi_response_chat_server(1);
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    super::openrouter_sse_stream::run_stream_with_retries(
        Client::new(),
        base_url,
        ProviderAuth::None {
            label: "test".to_string(),
        },
        false,
        new_conversation_id(),
        serde_json::json!({
            "model": "gpt-6-luna",
            "input": [],
            "stream": true,
            "prompt_cache_key": "extra-body-key"
        }),
        false,
        tx,
        Arc::new(Mutex::new(None)),
        "gpt-6-luna".to_string(),
        true,
        false,
        None,
    )
    .await;
    while rx.recv().await.is_some() {}
    let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(header_values_ci(&raw, "session-id").is_empty(), "{raw}");
}

#[tokio::test]
async fn named_profile_api_responses_preserves_session_affinity_across_retries() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    let _extra_body = EnvVarGuard::remove("JCODE_OPENAI_EXTRA_BODY");
    let retryable = "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy".to_string();
    let (base_url, captured) =
        spawn_scripted_responses_server(vec![retryable, ok_responses_http()]);
    let profile = named_profile_with_api(base_url, Some("responses"));
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-retry", &profile)
        .expect("profile should initialize");
    provider.set_session_id("session_retry_stable");
    let mut stream = provider
        .complete(&[Message::user("hello")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let expected_retry_id = responses_session_uuid("session_retry_stable");
    let attempt1 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let attempt2 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    for raw in [attempt1, attempt2] {
        let body: serde_json::Value =
            serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["prompt_cache_key"], expected_retry_id);
        assert_eq!(
            header_values_ci(&raw, "session-id"),
            vec![expected_retry_id.clone()]
        );
    }
}

#[tokio::test]
async fn named_profile_api_responses_echoes_and_isolates_turn_state() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    let _extra_body = EnvVarGuard::remove("JCODE_OPENAI_EXTRA_BODY");
    let (base_url, captured) = spawn_scripted_responses_server(vec![
        ok_responses_http_with_headers(&[("x-codex-turn-state", "state-turn-1")]),
        ok_responses_http_with_headers(&[("x-codex-turn-state", "state-turn-2")]),
        ok_responses_http(),
        ok_responses_http_with_headers(&[("x-codex-turn-state", "state-fork-1")]),
        ok_responses_http(),
        ok_responses_http(),
    ]);
    let profile = named_profile_with_api(base_url, Some("responses"));
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-turn-state", &profile)
        .expect("profile should initialize");
    provider.set_session_id("session_alpha");

    // Turn 1: no turn-state yet; captures `state-turn-1`.
    let mut stream = provider
        .complete(&[Message::user("turn-1")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw1 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        header_values_ci(&raw1, "x-codex-turn-state").is_empty(),
        "{raw1}"
    );

    // Turn 2: idempotent set_session_id preserves state; echoes `state-turn-1`, captures `state-turn-2`.
    provider.set_session_id("session_alpha");
    let mut stream = provider
        .complete(&[Message::user("turn-2")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw2 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        header_values_ci(&raw2, "x-codex-turn-state"),
        vec!["state-turn-1".to_string()]
    );

    // Turn 3: echoes `state-turn-2`; response omits header, so `state-turn-2` is retained.
    let mut stream = provider
        .complete(&[Message::user("turn-3")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw3 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        header_values_ci(&raw3, "x-codex-turn-state"),
        vec!["state-turn-2".to_string()]
    );

    // Fork starts with clean turn-state and never alters parent.
    let fork = provider.fork();
    let mut stream = fork
        .complete(&[Message::user("fork-1")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw4 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        header_values_ci(&raw4, "x-codex-turn-state").is_empty(),
        "{raw4}"
    );

    // Parent still sends `state-turn-2`.
    let mut stream = provider
        .complete(&[Message::user("turn-4")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw5 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        header_values_ci(&raw5, "x-codex-turn-state"),
        vec!["state-turn-2".to_string()]
    );

    // Switching to a new session clears prior turn-state.
    provider.set_session_id("session_beta");
    let mut stream = provider
        .complete(&[Message::user("turn-5")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let raw6 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        header_values_ci(&raw6, "x-codex-turn-state").is_empty(),
        "{raw6}"
    );
}

#[tokio::test]
async fn named_profile_api_responses_turn_state_ignores_errors_pinned_headers_and_chat_routes() {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    let _extra_body = EnvVarGuard::remove("JCODE_OPENAI_EXTRA_BODY");

    // 1. Non-2xx response header is ignored; 200 retry captures state for the next turn.
    let retryable = "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nx-codex-turn-state: poison-from-503\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy".to_string();
    let (base_url, captured) = spawn_scripted_responses_server(vec![
        retryable,
        ok_responses_http_with_headers(&[("x-codex-turn-state", "good-after-retry")]),
        ok_responses_http(),
    ]);
    let profile = named_profile_with_api(base_url, Some("responses"));
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-ts-retry", &profile)
        .expect("profile should initialize");
    provider.set_session_id("session_retry_ts");
    let mut stream = provider
        .complete(&[Message::user("turn-1")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let attempt1 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let attempt2 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(header_values_ci(&attempt1, "x-codex-turn-state").is_empty());
    assert!(header_values_ci(&attempt2, "x-codex-turn-state").is_empty());

    let mut stream = provider
        .complete(&[Message::user("turn-2")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let turn2 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        header_values_ci(&turn2, "x-codex-turn-state"),
        vec!["good-after-retry".to_string()]
    );

    // 2. Pinned x-codex-turn-state in profile config is not duplicated.
    let (base_url, captured) = spawn_scripted_responses_server(vec![
        ok_responses_http_with_headers(&[("x-codex-turn-state", "server-state")]),
        ok_responses_http(),
    ]);
    let mut profile = named_profile_with_api(base_url, Some("responses"));
    profile
        .headers
        .insert("x-codex-turn-state".into(), "pinned-state".into());
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-ts-pinned", &profile)
        .expect("profile should initialize");
    provider.set_session_id("session_pinned_ts");
    for prompt in ["turn-1", "turn-2"] {
        let mut stream = provider
            .complete(&[Message::user(prompt)], &[], "test", None)
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            let _ = event;
        }
        let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            header_values_ci(&raw, "x-codex-turn-state"),
            vec!["pinned-state".to_string()]
        );
    }

    // 3. Chat Completions profile never captures or echoes x-codex-turn-state.
    let chat_ok_with_ts = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nx-codex-turn-state: chat-ignored\r\nContent-Length: 14\r\nConnection: close\r\n\r\ndata: [DONE]\n\n".to_string();
    let (base_url, captured) =
        spawn_scripted_responses_server(vec![chat_ok_with_ts.clone(), chat_ok_with_ts]);
    let profile = named_profile_with_api(base_url, None);
    let provider = OpenRouterProvider::new_named_openai_compatible("chat-ts-ignore", &profile)
        .expect("profile should initialize");
    provider.set_session_id("session_chat_ts");
    for prompt in ["turn-1", "turn-2"] {
        let mut stream = provider
            .complete(&[Message::user(prompt)], &[], "test", None)
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            let _ = event;
        }
        let raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            header_values_ci(&raw, "x-codex-turn-state").is_empty(),
            "{raw}"
        );
    }
}

#[tokio::test]
async fn codex_cli_responses_profile_matches_codex_headers_and_body_without_leaking_to_generic_profiles()
 {
    let _lock = ENV_LOCK.lock();
    let _namespace = EnvVarGuard::remove("JCODE_OPENROUTER_CACHE_NAMESPACE");
    let _extra_body = EnvVarGuard::remove("JCODE_OPENAI_EXTRA_BODY");

    // 1. Codex CLI profile sends full Codex headers & body fields, keeping turn_id stable on retry.
    let retryable = "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy".to_string();
    let (base_url, captured) =
        spawn_scripted_responses_server(vec![retryable, ok_responses_http(), ok_responses_http()]);
    let mut profile = named_profile_with_api(base_url, Some("responses"));
    profile.headers.insert(
        "User-Agent".into(),
        "codex_cli_rs/0.180.0 (Mac OS 15.0; arm64)".into(),
    );
    profile
        .headers
        .insert("originator".into(), "codex_cli_rs".into());
    profile.extra_body = Some(serde_json::json!({ "store": false }));
    let provider = OpenRouterProvider::new_named_openai_compatible("resp-codex-parity", &profile)
        .expect("profile should initialize");
    provider.set_session_id("session_codex_parity");
    let expected_uuid = responses_session_uuid("session_codex_parity");

    let mut stream = provider
        .complete(&[Message::user("turn-1")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let attempt1 = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let attempt2 = captured.recv_timeout(Duration::from_secs(5)).unwrap();

    let mut turn1_id = None;
    for raw in [&attempt1, &attempt2] {
        assert_eq!(
            header_values_ci(raw, "accept"),
            vec!["text/event-stream".to_string()]
        );
        assert_eq!(
            header_values_ci(raw, "session-id"),
            vec![expected_uuid.clone()]
        );
        assert_eq!(
            header_values_ci(raw, "thread-id"),
            vec![expected_uuid.clone()]
        );
        assert_eq!(
            header_values_ci(raw, "x-client-request-id"),
            vec![expected_uuid.clone()]
        );
        assert_eq!(
            header_values_ci(raw, "x-codex-window-id"),
            vec![format!("{expected_uuid}:0")]
        );
        let meta_headers = header_values_ci(raw, "x-codex-turn-metadata");
        assert_eq!(meta_headers.len(), 1);
        let meta: serde_json::Value = serde_json::from_str(&meta_headers[0]).unwrap();
        assert_eq!(meta["session_id"], expected_uuid);
        assert_eq!(meta["thread_id"], expected_uuid);
        assert_eq!(meta["window_id"], format!("{expected_uuid}:0"));
        assert_eq!(meta["window_number"], 0);
        assert_eq!(meta["request_kind"], "turn");
        let tid = meta["turn_id"].as_str().unwrap().to_string();
        assert!(uuid::Uuid::parse_str(&tid).is_ok(), "{tid}");
        if let Some(prev) = &turn1_id {
            assert_eq!(&tid, prev, "retries in same turn must preserve turn_id");
        } else {
            turn1_id = Some(tid);
        }

        let body: serde_json::Value =
            serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(
            body["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );
        assert_eq!(body["store"], false);
    }

    // Turn 2 rotates turn_id while preserving session/thread/window headers.
    let mut stream = provider
        .complete(&[Message::user("turn-2")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let turn2_raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    let turn2_meta: serde_json::Value =
        serde_json::from_str(&header_values_ci(&turn2_raw, "x-codex-turn-metadata")[0]).unwrap();
    let turn2_id = turn2_meta["turn_id"].as_str().unwrap();
    assert!(uuid::Uuid::parse_str(turn2_id).is_ok());
    assert_ne!(Some(turn2_id), turn1_id.as_deref());

    // 2. Generic (non-Codex) named Responses profile gets Accept + session-id,
    // without Codex-specific headers or body fields.
    let (base_url, captured) = spawn_multi_response_chat_server(1);
    let mut generic_profile = named_profile_with_api(base_url, Some("responses"));
    generic_profile.headers.clear();
    let generic_provider =
        OpenRouterProvider::new_named_openai_compatible("resp-generic", &generic_profile)
            .expect("profile should initialize");
    generic_provider.set_session_id("session_generic");
    let mut stream = generic_provider
        .complete(&[Message::user("hello")], &[], "test", None)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let _ = event;
    }
    let generic_raw = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        header_values_ci(&generic_raw, "accept"),
        vec!["text/event-stream".to_string()]
    );
    assert_eq!(header_values_ci(&generic_raw, "session-id").len(), 1);
    assert!(header_values_ci(&generic_raw, "thread-id").is_empty());
    assert!(header_values_ci(&generic_raw, "x-client-request-id").is_empty());
    assert!(header_values_ci(&generic_raw, "x-codex-window-id").is_empty());
    assert!(header_values_ci(&generic_raw, "x-codex-turn-metadata").is_empty());
    let generic_body: serde_json::Value =
        serde_json::from_str(generic_raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert!(generic_body.get("include").is_none(), "{generic_body}");
    assert!(
        generic_body.get("parallel_tool_calls").is_none(),
        "{generic_body}"
    );
}
