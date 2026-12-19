//! 多协议 LLM 客户端离线 HTTP 测试（本地 mock server，不访问真实网络）。
//!
//! 覆盖：DeepSeek 优化保留、通用 OpenAI 兼容 Chat Completions（不发 thinking）、
//! OpenAI Responses API（input/instructions/function_call/usage 解析）、
//! Anthropic Messages API（x-api-key/system/tool_use/tool_result/usage/模型列表）。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use sekai_router::http::{HttpsHelper, StdHttpClient};
use sekai_router::json::Json;
use sekai_router::llm::{
    ChatClient, ChatRequest, LlmApi, LlmClient, LlmConfig, LlmError, Message, MessageImage,
    ToolCall, ToolChoice, ToolDef,
};

const OPENAI_ANSWER: &str = r#"{"id":"chatcmpl-1","model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"hello from mock"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;

const RESPONSES_ANSWER: &str = r#"{"id":"resp_1","object":"response","model":"gpt-4o-mini","status":"completed","output":[{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"先想一想"}]},{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hello "},{"type":"output_text","text":"responses"}]}],"usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18}}"#;

const RESPONSES_TOOL_CALL: &str = r#"{"id":"resp_2","object":"response","model":"gpt-4o-mini","status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"call_9","name":"worker_tool","arguments":"{\"worker_id\":\"w1\"}","status":"completed"}],"usage":{"input_tokens":20,"output_tokens":30,"total_tokens":50}}"#;

const ANTHROPIC_ANSWER: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-test","content":[{"type":"text","text":"hello "},{"type":"text","text":"anthropic"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":5}}"#;

const ANTHROPIC_TOOL_CALL: &str = r#"{"id":"msg_2","type":"message","role":"assistant","model":"claude-test","content":[{"type":"text","text":"调用工具"},{"type":"tool_use","id":"toolu_abc","name":"worker_tool","input":{"worker_id":"host-gpio","tool":"gpio.info"}}],"stop_reason":"tool_use","usage":{"input_tokens":20,"output_tokens":10}}"#;

/// 顺序返回预设响应的本地 HTTP server。
struct MockServer {
    url: String,
    requests: mpsc::Receiver<String>,
    stop: mpsc::Sender<()>,
    handle: thread::JoinHandle<()>,
}

impl MockServer {
    fn start(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let (request_tx, request_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            let mut served = 0usize;
            let deadline = Instant::now() + Duration::from_secs(10);
            while served < responses.len() && Instant::now() < deadline {
                if stop_rx.try_recv().is_ok() {
                    return;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                        stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
                        let request = read_request(&mut stream);
                        let _ = request_tx.send(request);
                        let response = &responses[served];
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                        served += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}"),
            requests: request_rx,
            stop: stop_tx,
            handle,
        }
    }

    fn take_request(&self) -> String {
        self.requests
            .recv_timeout(Duration::from_secs(10))
            .expect("mock server 未收到请求")
    }

    fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.handle.join();
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut raw: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
        if let Some(index) = find_header_end(&raw) {
            let head = String::from_utf8_lossy(&raw[..index]).to_string();
            let content_length = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            if raw.len() >= index + 4 + content_length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&raw).to_string()
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn json_response(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn client_with(
    api: LlmApi,
    base_url: &str,
    model: &str,
    key: &str,
    reasoning_effort: Option<&str>,
) -> LlmClient {
    let mut config = LlmConfig::new(base_url, model, key);
    config.api = api;
    config.retry_base_ms = 0;
    config.max_retries = 0;
    config.reasoning_effort = reasoning_effort.map(String::from);
    LlmClient::new(
        Box::new(StdHttpClient::with_helper(HttpsHelper::Disabled)),
        config,
    )
}

fn tool_def(name: &str) -> ToolDef {
    ToolDef {
        name: String::from(name),
        description: String::from("desc"),
        parameters: Json::object(vec![("type", Json::string("object"))]),
    }
}

fn request_with_history() -> ChatRequest {
    ChatRequest {
        model: String::new(),
        messages: vec![
            Message::system("sys prompt"),
            Message::user("user goal"),
            Message::assistant(
                Some(String::from("using tool")),
                vec![ToolCall {
                    id: String::from("call_1"),
                    name: String::from("worker_tool"),
                    arguments: String::from("{\"worker_id\":\"w1\"}"),
                }],
                Some(String::from("secret thought")),
            ),
            Message::tool("call_1", "{\"ok\":true}"),
        ],
        tools: vec![tool_def("list_workers"), tool_def("worker_tool")],
        tool_choice: ToolChoice::Function(String::from("worker_tool")),
        temperature: 0.0,
        max_tokens: 4096,
        disable_thinking: true,
    }
}

fn split_request(request: &str) -> (String, Json) {
    let index = request.find("\r\n\r\n").expect("请求缺少头部结束标记");
    let head = String::from(&request[..index]);
    let body = &request[index + 4..];
    let value = Json::parse(body).expect("请求体不是合法 JSON");
    (head, value)
}

#[test]
fn deepseek_keeps_thinking_and_reasoning_roundtrip() {
    let server = MockServer::start(vec![json_response(200, OPENAI_ANSWER)]);
    let mut client = client_with(
        LlmApi::DeepSeek,
        &format!("{}/v1", server.url),
        "deepseek-flash",
        "sk-deepseek",
        Some("high"),
    );
    client.chat(&request_with_history()).unwrap();
    let (head, body) = split_request(&server.take_request());
    server.stop();
    assert!(
        head.starts_with("POST /v1/chat/completions HTTP/1.1"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer sk-deepseek"),
        "{head}"
    );
    assert_eq!(
        body.get_path(&["thinking", "type"]).and_then(Json::as_str),
        Some("enabled")
    );
    assert_eq!(
        body.get("reasoning_effort").and_then(Json::as_str),
        Some("high")
    );
    let messages = body.get("messages").and_then(Json::as_array).unwrap();
    assert_eq!(
        messages[2].get("reasoning_content").and_then(Json::as_str),
        Some("secret thought")
    );
}

#[test]
fn openai_chat_omits_deepseek_fields_and_forwards_reasoning_effort() {
    let server = MockServer::start(vec![
        json_response(200, OPENAI_ANSWER),
        json_response(200, OPENAI_ANSWER),
    ]);
    let base = format!("{}/v1", server.url);
    let mut plain = client_with(LlmApi::OpenAi, &base, "gpt-4o-mini", "sk-openai", None);
    plain.chat(&request_with_history()).unwrap();
    let (head, body) = split_request(&server.take_request());
    assert!(
        head.starts_with("POST /v1/chat/completions HTTP/1.1"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer sk-openai"),
        "{head}"
    );
    assert!(body.get("thinking").is_none());
    assert!(body.get("reasoning_effort").is_none());
    let messages = body.get("messages").and_then(Json::as_array).unwrap();
    assert!(messages[2].get("reasoning_content").is_none());

    let mut reasoning = client_with(
        LlmApi::OpenAi,
        &base,
        "gpt-4o-mini",
        "sk-openai",
        Some("medium"),
    );
    reasoning.chat(&request_with_history()).unwrap();
    let (_, body) = split_request(&server.take_request());
    server.stop();
    assert!(body.get("thinking").is_none());
    assert_eq!(
        body.get("reasoning_effort").and_then(Json::as_str),
        Some("medium")
    );
}

#[test]
fn openai_responses_request_shape_and_plain_parse() {
    let server = MockServer::start(vec![json_response(200, RESPONSES_ANSWER)]);
    let mut client = client_with(
        LlmApi::OpenAiResponses,
        &format!("{}/v1", server.url),
        "gpt-4o-mini",
        "sk-responses",
        Some("high"),
    );
    let response = client.chat(&request_with_history()).unwrap();
    let (head, body) = split_request(&server.take_request());
    server.stop();

    assert!(head.starts_with("POST /v1/responses HTTP/1.1"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer sk-responses"),
        "{head}"
    );
    assert_eq!(
        body.get("model").and_then(Json::as_str),
        Some("gpt-4o-mini")
    );
    assert_eq!(
        body.get("instructions").and_then(Json::as_str),
        Some("sys prompt")
    );
    assert_eq!(body.get("stream").and_then(Json::as_bool), Some(false));
    assert_eq!(
        body.get("max_output_tokens").and_then(Json::as_u64),
        Some(4096)
    );
    assert_eq!(
        body.get_path(&["reasoning", "effort"])
            .and_then(Json::as_str),
        Some("high")
    );
    assert!(body.get("thinking").is_none());
    let input = body.get("input").and_then(Json::as_array).unwrap();
    assert_eq!(input.len(), 4);
    assert_eq!(input[0].get("role").and_then(Json::as_str), Some("user"));
    assert_eq!(
        input[0].get("content").and_then(Json::as_str),
        Some("user goal")
    );
    assert_eq!(input[1].get("type").and_then(Json::as_str), Some("message"));
    assert_eq!(
        input[1].get("role").and_then(Json::as_str),
        Some("assistant")
    );
    let assistant_parts = input[1].get("content").and_then(Json::as_array).unwrap();
    assert_eq!(
        assistant_parts[0].get("type").and_then(Json::as_str),
        Some("output_text")
    );
    assert_eq!(
        assistant_parts[0].get("text").and_then(Json::as_str),
        Some("using tool")
    );
    assert_eq!(
        input[2].get("type").and_then(Json::as_str),
        Some("function_call")
    );
    assert_eq!(
        input[2].get("call_id").and_then(Json::as_str),
        Some("call_1")
    );
    assert_eq!(
        input[2].get("name").and_then(Json::as_str),
        Some("worker_tool")
    );
    assert_eq!(
        input[2].get("arguments").and_then(Json::as_str),
        Some("{\"worker_id\":\"w1\"}")
    );
    assert_eq!(
        input[3].get("type").and_then(Json::as_str),
        Some("function_call_output")
    );
    assert_eq!(
        input[3].get("call_id").and_then(Json::as_str),
        Some("call_1")
    );
    assert_eq!(
        input[3].get("output").and_then(Json::as_str),
        Some("{\"ok\":true}")
    );

    let tools = body.get("tools").and_then(Json::as_array).unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(
        tools[0].get("type").and_then(Json::as_str),
        Some("function")
    );
    assert_eq!(
        tools[0].get("name").and_then(Json::as_str),
        Some("list_workers")
    );
    assert!(tools[0].get("function").is_none());
    assert_eq!(
        body.get_path(&["tool_choice", "type"])
            .and_then(Json::as_str),
        Some("function")
    );
    assert_eq!(
        body.get_path(&["tool_choice", "name"])
            .and_then(Json::as_str),
        Some("worker_tool")
    );

    assert_eq!(response.model, "gpt-4o-mini");
    assert_eq!(response.content.as_deref(), Some("hello responses"));
    assert_eq!(response.reasoning_content.as_deref(), Some("先想一想"));
    assert!(response.tool_calls.is_empty());
    assert_eq!(response.finish_reason.as_deref(), Some("stop"));
    assert_eq!(response.usage.prompt_tokens, 11);
    assert_eq!(response.usage.completion_tokens, 7);
    assert_eq!(response.usage.total_tokens, 18);
}

#[test]
fn openai_responses_function_call_parse() {
    let server = MockServer::start(vec![json_response(200, RESPONSES_TOOL_CALL)]);
    let mut client = client_with(
        LlmApi::OpenAiResponses,
        &format!("{}/v1", server.url),
        "gpt-4o-mini",
        "sk-test",
        None,
    );
    let response = client.chat(&request_with_history()).unwrap();
    server.stop();
    assert!(response.content.is_none());
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].id, "call_9");
    assert_eq!(response.tool_calls[0].name, "worker_tool");
    let arguments = Json::parse(&response.tool_calls[0].arguments).unwrap();
    assert_eq!(
        arguments.get("worker_id").and_then(Json::as_str),
        Some("w1")
    );
    assert_eq!(response.usage.total_tokens, 50);
}

#[test]
fn openai_responses_image_input_and_protocol_errors() {
    let server = MockServer::start(vec![
        json_response(200, RESPONSES_ANSWER),
        json_response(200, r#"{"output":[]}"#),
    ]);
    let mut client = client_with(
        LlmApi::OpenAiResponses,
        &format!("{}/v1", server.url),
        "gpt-4o-mini",
        "sk-test",
        None,
    );
    let mut request = request_with_history();
    request.messages = vec![
        Message::system("sys"),
        Message::user_with_images(
            "看图",
            vec![MessageImage::new("image/png", b"abc".to_vec())],
        ),
    ];
    request.tools.clear();
    request.tool_choice = ToolChoice::Auto;
    client.chat(&request).unwrap();
    let (_, body) = split_request(&server.take_request());
    let input = body.get("input").and_then(Json::as_array).unwrap();
    let parts = input[0].get("content").and_then(Json::as_array).unwrap();
    assert_eq!(
        parts[0].get("type").and_then(Json::as_str),
        Some("input_text")
    );
    assert_eq!(
        parts[1].get("type").and_then(Json::as_str),
        Some("input_image")
    );
    assert_eq!(
        parts[1].get("image_url").and_then(Json::as_str),
        Some("data:image/png;base64,YWJj")
    );
    assert!(body.get("tools").is_none());

    let error = client.chat(&request).unwrap_err();
    server.stop();
    assert!(matches!(error, LlmError::Protocol(_)), "got {error:?}");
}

#[test]
fn anthropic_request_shape_and_text_parse() {
    let server = MockServer::start(vec![json_response(200, ANTHROPIC_ANSWER)]);
    let mut client = client_with(
        LlmApi::Anthropic,
        &format!("{}/v1", server.url),
        "claude-test",
        "sk-ant-secret",
        None,
    );
    let mut request = request_with_history();
    request.messages = vec![
        Message::system("sys one"),
        Message::system("sys two"),
        Message::user("hi"),
        Message::assistant(
            Some(String::from("using tool")),
            vec![ToolCall {
                id: String::from("toolu_1"),
                name: String::from("worker_tool"),
                arguments: String::from("{\"worker_id\":\"w1\"}"),
            }],
            None,
        ),
        Message::tool("toolu_1", "{\"ok\":true}"),
        Message::tool("toolu_2", "{\"ok\":false}"),
        Message::user_with_images(
            "看图",
            vec![MessageImage::new("image/png", b"abc".to_vec())],
        ),
    ];
    let response = client.chat(&request).unwrap();
    let (head, body) = split_request(&server.take_request());
    server.stop();

    assert!(head.starts_with("POST /v1/messages HTTP/1.1"), "{head}");
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("x-api-key: sk-ant-secret"), "{head}");
    assert!(lower.contains("anthropic-version: 2023-06-01"), "{head}");
    assert!(!lower.contains("authorization:"), "{head}");
    assert!(lower.contains("content-type: application/json"), "{head}");

    assert_eq!(
        body.get("model").and_then(Json::as_str),
        Some("claude-test")
    );
    assert_eq!(body.get("max_tokens").and_then(Json::as_u64), Some(4096));
    assert_eq!(
        body.get("system").and_then(Json::as_str),
        Some("sys one\n\nsys two")
    );
    assert!(body.get("thinking").is_none());
    let messages = body.get("messages").and_then(Json::as_array).unwrap();
    assert_eq!(messages.len(), 4, "system 消息不进 messages：{messages:?}");
    assert_eq!(messages[0].get("role").and_then(Json::as_str), Some("user"));
    assert_eq!(
        messages[0].get("content").and_then(Json::as_str),
        Some("hi")
    );

    assert_eq!(
        messages[1].get("role").and_then(Json::as_str),
        Some("assistant")
    );
    let blocks = messages[1].get("content").and_then(Json::as_array).unwrap();
    assert_eq!(blocks[0].get("type").and_then(Json::as_str), Some("text"));
    assert_eq!(
        blocks[1].get("type").and_then(Json::as_str),
        Some("tool_use")
    );
    assert_eq!(blocks[1].get("id").and_then(Json::as_str), Some("toolu_1"));
    assert_eq!(
        blocks[1].get("name").and_then(Json::as_str),
        Some("worker_tool")
    );
    assert_eq!(
        blocks[1]
            .get_path(&["input", "worker_id"])
            .and_then(Json::as_str),
        Some("w1")
    );

    // 连续 tool 消息合并为一条 user 消息的两个 tool_result 块。
    assert_eq!(messages[2].get("role").and_then(Json::as_str), Some("user"));
    let results = messages[2].get("content").and_then(Json::as_array).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(
        results[0].get("type").and_then(Json::as_str),
        Some("tool_result")
    );
    assert_eq!(
        results[0].get("tool_use_id").and_then(Json::as_str),
        Some("toolu_1")
    );
    assert_eq!(
        results[0].get("content").and_then(Json::as_str),
        Some("{\"ok\":true}")
    );
    assert_eq!(
        results[1].get("tool_use_id").and_then(Json::as_str),
        Some("toolu_2")
    );

    // 图片使用 base64 source 块。
    let image_parts = messages[3].get("content").and_then(Json::as_array).unwrap();
    assert_eq!(
        image_parts[0].get("type").and_then(Json::as_str),
        Some("text")
    );
    assert_eq!(
        image_parts[1].get("type").and_then(Json::as_str),
        Some("image")
    );
    assert_eq!(
        image_parts[1]
            .get_path(&["source", "type"])
            .and_then(Json::as_str),
        Some("base64")
    );
    assert_eq!(
        image_parts[1]
            .get_path(&["source", "media_type"])
            .and_then(Json::as_str),
        Some("image/png")
    );
    assert_eq!(
        image_parts[1]
            .get_path(&["source", "data"])
            .and_then(Json::as_str),
        Some("YWJj")
    );

    let tools = body.get("tools").and_then(Json::as_array).unwrap();
    assert_eq!(
        tools[0].get("name").and_then(Json::as_str),
        Some("list_workers")
    );
    assert_eq!(
        tools[0].get("description").and_then(Json::as_str),
        Some("desc")
    );
    assert_eq!(
        tools[0]
            .get_path(&["input_schema", "type"])
            .and_then(Json::as_str),
        Some("object")
    );
    assert!(tools[0].get("function").is_none());
    assert_eq!(
        body.get_path(&["tool_choice", "type"])
            .and_then(Json::as_str),
        Some("tool")
    );
    assert_eq!(
        body.get_path(&["tool_choice", "name"])
            .and_then(Json::as_str),
        Some("worker_tool")
    );

    assert_eq!(response.model, "claude-test");
    assert_eq!(response.content.as_deref(), Some("hello anthropic"));
    assert!(response.tool_calls.is_empty());
    assert_eq!(response.finish_reason.as_deref(), Some("stop"));
    assert_eq!(response.usage.prompt_tokens, 10);
    assert_eq!(response.usage.completion_tokens, 5);
    assert_eq!(response.usage.total_tokens, 15);
}

#[test]
fn anthropic_tool_use_parse_and_url_without_v1_base() {
    let server = MockServer::start(vec![json_response(200, ANTHROPIC_TOOL_CALL)]);
    // base 不带 /v1：客户端补全 /v1/messages。
    let mut client = client_with(
        LlmApi::Anthropic,
        &server.url,
        "claude-test",
        "sk-ant",
        None,
    );
    let mut request = request_with_history();
    request.tool_choice = ToolChoice::Auto;
    let response = client.chat(&request).unwrap();
    let (head, body) = split_request(&server.take_request());
    server.stop();
    assert!(head.starts_with("POST /v1/messages HTTP/1.1"), "{head}");
    assert_eq!(
        body.get_path(&["tool_choice", "type"])
            .and_then(Json::as_str),
        Some("auto")
    );
    assert_eq!(response.content.as_deref(), Some("调用工具"));
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].id, "toolu_abc");
    assert_eq!(response.tool_calls[0].name, "worker_tool");
    let arguments = Json::parse(&response.tool_calls[0].arguments).unwrap();
    assert_eq!(
        arguments.get("worker_id").and_then(Json::as_str),
        Some("host-gpio")
    );
    assert_eq!(
        arguments.get("tool").and_then(Json::as_str),
        Some("gpio.info")
    );
    assert_eq!(response.usage.total_tokens, 30);
}

#[test]
fn anthropic_tool_choice_none_and_list_models() {
    let server = MockServer::start(vec![
        json_response(200, ANTHROPIC_ANSWER),
        json_response(
            200,
            r#"{"data":[{"id":"claude-a","type":"model"},{"id":"claude-b","type":"model"}]}"#,
        ),
    ]);
    let mut client = client_with(
        LlmApi::Anthropic,
        &server.url,
        "claude-test",
        "sk-models",
        None,
    );
    let mut request = request_with_history();
    request.tool_choice = ToolChoice::None;
    client.chat(&request).unwrap();
    let (_, body) = split_request(&server.take_request());
    assert_eq!(
        body.get_path(&["tool_choice", "type"])
            .and_then(Json::as_str),
        Some("none")
    );

    let models = client.list_models().unwrap();
    let request = server.take_request();
    server.stop();
    assert_eq!(models, vec!["claude-a", "claude-b"]);
    let head = request.split("\r\n\r\n").next().unwrap_or_default();
    assert!(head.starts_with("GET /v1/models HTTP/1.1"), "{head}");
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("x-api-key: sk-models"), "{head}");
    assert!(lower.contains("anthropic-version: 2023-06-01"), "{head}");
}
