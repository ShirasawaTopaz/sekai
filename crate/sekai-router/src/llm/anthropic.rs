//! Anthropic Messages API 请求序列化与响应解析。
//!
//! 端点：`POST {base}/v1/messages`（base 末尾已带 `/v1` 时只追加 `/messages`）。
//! 约定：
//! - 所有 system 消息合并为顶层 `system` 字符串；
//! - assistant 的 tool_calls 序列化为 `tool_use` 内容块（arguments 解析为
//!   input 对象；非法 JSON 退化为空对象）；
//! - 连续 tool 消息合并为一条 user 消息中的多个 `tool_result` 块；
//! - user 图片使用 base64 source 块（非 OpenAI data URL）；
//! - 响应 text 块拼接为 content，tool_use 块转为 ToolCall（input 紧凑 JSON 为
//!   arguments），thinking 块文本提取到 reasoning_content；
//! - stop_reason 归一化为 `stop` / `tool_calls` / `length`。

use super::{
    ChatRequest, ChatResponse, Json, LlmConfig, LlmError, Message, Role, ToolCall, ToolChoice,
    Usage, base64_encode, resolve_max_tokens, resolve_model, resolve_temperature,
};

/// 构造 Anthropic Messages API 请求体。
pub(super) fn build_body(config: &LlmConfig, request: &ChatRequest) -> Result<Json, LlmError> {
    if request.messages.is_empty() {
        return Err(LlmError::Config(String::from("messages 不能为空")));
    }
    let model = resolve_model(config, request)?;
    let max_tokens = resolve_max_tokens(config, request);
    let temperature = resolve_temperature(config, request);
    let mut system_parts: Vec<String> = Vec::new();
    let mut messages: Vec<Json> = Vec::new();
    let mut index = 0;
    while index < request.messages.len() {
        let message = &request.messages[index];
        match message.role {
            Role::System => {
                if let Some(text) = &message.content
                    && !text.is_empty()
                {
                    system_parts.push(text.clone());
                }
                index += 1;
            }
            Role::User => {
                messages.push(user_message_json(message));
                index += 1;
            }
            Role::Assistant => {
                messages.push(assistant_message_json(message));
                index += 1;
            }
            Role::Tool => {
                // Anthropic 用 user 消息里的 tool_result 块回填工具结果；
                // 连续的 tool 消息合并到同一条 user 消息。
                let mut results: Vec<Json> = Vec::new();
                while index < request.messages.len() && request.messages[index].role == Role::Tool {
                    let tool_message = &request.messages[index];
                    results.push(Json::object(vec![
                        ("type", Json::string("tool_result")),
                        (
                            "tool_use_id",
                            Json::string(tool_message.tool_call_id.clone().unwrap_or_default()),
                        ),
                        (
                            "content",
                            Json::string(tool_message.content.clone().unwrap_or_default()),
                        ),
                    ]));
                    index += 1;
                }
                messages.push(Json::object(vec![
                    ("role", Json::string("user")),
                    ("content", Json::Array(results)),
                ]));
            }
        }
    }
    let mut body = Json::object(Vec::new());
    body.set("model", Json::string(model));
    body.set("max_tokens", Json::num(i64::from(max_tokens)));
    if !system_parts.is_empty() {
        body.set("system", Json::string(system_parts.join("\n\n")));
    }
    body.set("messages", Json::Array(messages));
    if !request.tools.is_empty() {
        let tools: Vec<Json> = request
            .tools
            .iter()
            .map(|tool| {
                Json::object(vec![
                    ("name", Json::string(tool.name.as_str())),
                    ("description", Json::string(tool.description.as_str())),
                    ("input_schema", tool.parameters.clone()),
                ])
            })
            .collect();
        body.set("tools", Json::Array(tools));
        body.set("tool_choice", tool_choice_json(&request.tool_choice));
    }
    body.set("temperature", Json::float(temperature));
    Ok(body)
}

fn user_message_json(message: &Message) -> Json {
    let text = message.content.clone().unwrap_or_default();
    if message.images.is_empty() {
        return Json::object(vec![
            ("role", Json::string("user")),
            ("content", Json::string(text)),
        ]);
    }
    let mut parts = Vec::with_capacity(message.images.len() + 1);
    if !text.is_empty() {
        parts.push(Json::object(vec![
            ("type", Json::string("text")),
            ("text", Json::string(text)),
        ]));
    }
    for image in &message.images {
        parts.push(Json::object(vec![
            ("type", Json::string("image")),
            (
                "source",
                Json::object(vec![
                    ("type", Json::string("base64")),
                    ("media_type", Json::string(image.mime.as_str())),
                    ("data", Json::string(base64_encode(&image.bytes))),
                ]),
            ),
        ]));
    }
    Json::object(vec![
        ("role", Json::string("user")),
        ("content", Json::Array(parts)),
    ])
}

fn assistant_message_json(message: &Message) -> Json {
    let text = message.content.clone().unwrap_or_default();
    if message.tool_calls.is_empty() {
        return Json::object(vec![
            ("role", Json::string("assistant")),
            ("content", Json::string(text)),
        ]);
    }
    let mut blocks: Vec<Json> = Vec::new();
    if !text.is_empty() {
        blocks.push(Json::object(vec![
            ("type", Json::string("text")),
            ("text", Json::string(text)),
        ]));
    }
    for call in &message.tool_calls {
        let input = match Json::parse(&call.arguments) {
            Ok(value) if value.as_object().is_some() => value,
            _ => Json::object(Vec::new()),
        };
        blocks.push(Json::object(vec![
            ("type", Json::string("tool_use")),
            ("id", Json::string(call.id.as_str())),
            ("name", Json::string(call.name.as_str())),
            ("input", input),
        ]));
    }
    Json::object(vec![
        ("role", Json::string("assistant")),
        ("content", Json::Array(blocks)),
    ])
}

fn tool_choice_json(choice: &ToolChoice) -> Json {
    match choice {
        ToolChoice::Auto => Json::object(vec![("type", Json::string("auto"))]),
        ToolChoice::None => Json::object(vec![("type", Json::string("none"))]),
        ToolChoice::Function(name) => Json::object(vec![
            ("type", Json::string("tool")),
            ("name", Json::string(name.as_str())),
        ]),
    }
}

/// 解析 Anthropic Messages API 响应。
pub(super) fn parse_response(value: &Json) -> Result<ChatResponse, LlmError> {
    if value.as_object().is_none() {
        return Err(LlmError::Protocol(String::from("响应根不是 JSON 对象")));
    }
    let is_error_type = value.get("type").and_then(Json::as_str) == Some("error");
    if let Some(error) = value.get("error")
        && !matches!(error, Json::Null)
    {
        let message = error
            .get("message")
            .and_then(Json::as_str)
            .unwrap_or("未知错误");
        return Err(LlmError::Protocol(format!("Anthropic API 错误：{message}")));
    }
    if is_error_type {
        return Err(LlmError::Protocol(String::from(
            "Anthropic API 错误：响应标记为 error",
        )));
    }
    let model = match value.get("model") {
        Some(Json::String(text)) => text.clone(),
        None | Some(Json::Null) => String::new(),
        Some(_) => return Err(LlmError::Protocol(String::from("model 必须是字符串"))),
    };
    let content_items = value
        .get("content")
        .and_then(Json::as_array)
        .ok_or_else(|| LlmError::Protocol(String::from("响应缺少 content 数组")))?;
    let mut text_parts: Vec<String> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    for item in content_items {
        if item.as_object().is_none() {
            return Err(LlmError::Protocol(String::from("content 项不是对象")));
        }
        let kind = item.get("type").and_then(Json::as_str).unwrap_or("");
        match kind {
            "text" => {
                if let Some(text) = item.get("text").and_then(Json::as_str) {
                    text_parts.push(String::from(text));
                }
            }
            "tool_use" => {
                let id = item
                    .get("id")
                    .and_then(Json::as_str)
                    .ok_or_else(|| LlmError::Protocol(String::from("tool_use 项缺少 id")))?;
                let name = item
                    .get("name")
                    .and_then(Json::as_str)
                    .ok_or_else(|| LlmError::Protocol(String::from("tool_use 项缺少 name")))?;
                let arguments = match item.get("input") {
                    None | Some(Json::Null) => String::from("{}"),
                    Some(input) => input.to_compact_string(),
                };
                tool_calls.push(ToolCall {
                    id: String::from(id),
                    name: String::from(name),
                    arguments,
                });
            }
            "thinking" => {
                if let Some(thinking) = item.get("thinking").and_then(Json::as_str) {
                    reasoning_parts.push(String::from(thinking));
                }
            }
            _ => {}
        }
    }
    let content = if text_parts.is_empty() {
        None
    } else {
        Some(text_parts.concat())
    };
    let reasoning_content = if reasoning_parts.is_empty() {
        None
    } else {
        Some(reasoning_parts.join("\n"))
    };
    let finish_reason = match value.get("stop_reason") {
        None | Some(Json::Null) => None,
        Some(Json::String(reason)) => Some(match reason.as_str() {
            "end_turn" | "stop_sequence" => String::from("stop"),
            "tool_use" => String::from("tool_calls"),
            "max_tokens" => String::from("length"),
            other => String::from(other),
        }),
        Some(_) => {
            return Err(LlmError::Protocol(String::from(
                "stop_reason 必须是字符串或 null",
            )));
        }
    };
    let usage = parse_usage(value.get("usage"))?;
    let content_is_empty = content.as_deref().map(str::is_empty).unwrap_or(true);
    if content_is_empty && tool_calls.is_empty() {
        return Err(LlmError::Protocol(String::from(
            "响应既无 content 也无 tool_calls",
        )));
    }
    Ok(ChatResponse {
        model,
        content,
        reasoning_content,
        tool_calls,
        finish_reason,
        usage,
    })
}

fn parse_usage(value: Option<&Json>) -> Result<Usage, LlmError> {
    match value {
        None | Some(Json::Null) => Ok(Usage::default()),
        Some(usage) if usage.as_object().is_some() => {
            let input_tokens = usage
                .get("input_tokens")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let cache_read = usage
                .get("cache_read_input_tokens")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let cache_creation = usage
                .get("cache_creation_input_tokens")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let prompt_tokens = input_tokens
                .saturating_add(cache_read)
                .saturating_add(cache_creation);
            let completion_tokens = usage
                .get("output_tokens")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            Ok(Usage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens.saturating_add(completion_tokens),
            })
        }
        Some(_) => Err(LlmError::Protocol(String::from("usage 必须是对象或 null"))),
    }
}
