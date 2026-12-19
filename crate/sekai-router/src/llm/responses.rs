//! OpenAI Responses API 请求序列化与响应解析。
//!
//! 端点：`POST {base}/responses`（base 通常已含 `/v1`）。
//! 多轮工具调用通过 input 中的 `function_call` / `function_call_output`
//! 条目回放；系统消息映射为顶层 `instructions`。

use super::{
    ChatRequest, ChatResponse, Json, LlmConfig, LlmError, Role, ToolCall, ToolChoice, Usage,
    resolve_max_tokens, resolve_model, resolve_temperature,
};

/// 构造 Responses API 请求体。
pub(super) fn build_body(config: &LlmConfig, request: &ChatRequest) -> Result<Json, LlmError> {
    if request.messages.is_empty() {
        return Err(LlmError::Config(String::from("messages 不能为空")));
    }
    let model = resolve_model(config, request)?;
    let max_tokens = resolve_max_tokens(config, request);
    let temperature = resolve_temperature(config, request);
    let mut instructions: Vec<String> = Vec::new();
    let mut input: Vec<Json> = Vec::new();
    for message in &request.messages {
        match message.role {
            Role::System => {
                if let Some(text) = &message.content
                    && !text.is_empty()
                {
                    instructions.push(text.clone());
                }
            }
            Role::User => {
                let text = message.content.clone().unwrap_or_default();
                if message.images.is_empty() {
                    input.push(Json::object(vec![
                        ("role", Json::string("user")),
                        ("content", Json::string(text)),
                    ]));
                } else {
                    let mut parts = Vec::with_capacity(message.images.len() + 1);
                    if !text.is_empty() {
                        parts.push(Json::object(vec![
                            ("type", Json::string("input_text")),
                            ("text", Json::string(text)),
                        ]));
                    }
                    for image in &message.images {
                        parts.push(Json::object(vec![
                            ("type", Json::string("input_image")),
                            ("image_url", Json::string(image.data_url())),
                        ]));
                    }
                    input.push(Json::object(vec![
                        ("role", Json::string("user")),
                        ("content", Json::Array(parts)),
                    ]));
                }
            }
            Role::Assistant => {
                if let Some(text) = &message.content
                    && !text.is_empty()
                {
                    input.push(Json::object(vec![
                        ("type", Json::string("message")),
                        ("role", Json::string("assistant")),
                        (
                            "content",
                            Json::Array(vec![Json::object(vec![
                                ("type", Json::string("output_text")),
                                ("text", Json::string(text.as_str())),
                            ])]),
                        ),
                    ]));
                }
                for call in &message.tool_calls {
                    input.push(Json::object(vec![
                        ("type", Json::string("function_call")),
                        ("call_id", Json::string(call.id.as_str())),
                        ("name", Json::string(call.name.as_str())),
                        ("arguments", Json::string(call.arguments.as_str())),
                    ]));
                }
            }
            Role::Tool => {
                input.push(Json::object(vec![
                    ("type", Json::string("function_call_output")),
                    (
                        "call_id",
                        Json::string(message.tool_call_id.clone().unwrap_or_default()),
                    ),
                    (
                        "output",
                        Json::string(message.content.clone().unwrap_or_default()),
                    ),
                ]));
            }
        }
    }
    let mut body = Json::object(Vec::new());
    body.set("model", Json::string(model));
    if !instructions.is_empty() {
        body.set("instructions", Json::string(instructions.join("\n\n")));
    }
    body.set("input", Json::Array(input));
    if !request.tools.is_empty() {
        let tools: Vec<Json> = request
            .tools
            .iter()
            .map(|tool| {
                Json::object(vec![
                    ("type", Json::string("function")),
                    ("name", Json::string(tool.name.as_str())),
                    ("description", Json::string(tool.description.as_str())),
                    ("parameters", tool.parameters.clone()),
                ])
            })
            .collect();
        body.set("tools", Json::Array(tools));
        body.set("tool_choice", tool_choice_json(&request.tool_choice));
    }
    body.set("stream", Json::Bool(false));
    body.set("temperature", Json::float(temperature));
    body.set("max_output_tokens", Json::num(i64::from(max_tokens)));
    if let Some(effort) = &config.reasoning_effort {
        body.set(
            "reasoning",
            Json::object(vec![("effort", Json::string(effort.as_str()))]),
        );
    }
    Ok(body)
}

fn tool_choice_json(choice: &ToolChoice) -> Json {
    match choice {
        ToolChoice::Auto => Json::string("auto"),
        ToolChoice::None => Json::string("none"),
        ToolChoice::Function(name) => Json::object(vec![
            ("type", Json::string("function")),
            ("name", Json::string(name.as_str())),
        ]),
    }
}

/// 解析 Responses API 响应。
///
/// `output` 中 `message` 的 `output_text` 拼接为 content；`function_call`
/// 转为 ToolCall（id 使用 `call_id`）；`reasoning` 的 summary 文本提取到
/// reasoning_content；finish_reason 归一化为 `stop` / `tool_calls` / `length`。
pub(super) fn parse_response(value: &Json) -> Result<ChatResponse, LlmError> {
    if value.as_object().is_none() {
        return Err(LlmError::Protocol(String::from("响应根不是 JSON 对象")));
    }
    if let Some(error) = value.get("error")
        && !matches!(error, Json::Null)
    {
        let message = error
            .get("message")
            .and_then(Json::as_str)
            .unwrap_or("未知错误");
        return Err(LlmError::Protocol(format!("Responses API 错误：{message}")));
    }
    let model = match value.get("model") {
        Some(Json::String(text)) => text.clone(),
        None | Some(Json::Null) => String::new(),
        Some(_) => return Err(LlmError::Protocol(String::from("model 必须是字符串"))),
    };
    let output = value
        .get("output")
        .and_then(Json::as_array)
        .ok_or_else(|| LlmError::Protocol(String::from("响应缺少 output 数组")))?;
    let mut content_parts: Vec<String> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    for item in output {
        if item.as_object().is_none() {
            return Err(LlmError::Protocol(String::from("output 项不是对象")));
        }
        let kind = item.get("type").and_then(Json::as_str).unwrap_or("");
        match kind {
            "message" => match item.get("content") {
                Some(Json::Array(parts)) => {
                    for part in parts {
                        let part_type = part.get("type").and_then(Json::as_str).unwrap_or("");
                        match part_type {
                            "output_text" | "text" => {
                                if let Some(text) = part.get("text").and_then(Json::as_str) {
                                    content_parts.push(String::from(text));
                                }
                            }
                            "refusal" => {
                                if let Some(text) = part.get("refusal").and_then(Json::as_str) {
                                    content_parts.push(String::from(text));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Some(Json::String(text)) => content_parts.push(text.clone()),
                _ => {}
            },
            "function_call" => {
                let id = item
                    .get("call_id")
                    .and_then(Json::as_str)
                    .filter(|id| !id.is_empty())
                    .or_else(|| item.get("id").and_then(Json::as_str))
                    .ok_or_else(|| {
                        LlmError::Protocol(String::from("function_call 项缺少 call_id"))
                    })?;
                let name = item
                    .get("name")
                    .and_then(Json::as_str)
                    .ok_or_else(|| LlmError::Protocol(String::from("function_call 项缺少 name")))?;
                let arguments = match item.get("arguments") {
                    None | Some(Json::Null) => String::new(),
                    Some(Json::String(text)) => text.clone(),
                    Some(_) => {
                        return Err(LlmError::Protocol(String::from(
                            "function_call 项 arguments 必须是字符串",
                        )));
                    }
                };
                tool_calls.push(ToolCall {
                    id: String::from(id),
                    name: String::from(name),
                    arguments,
                });
            }
            "reasoning" => {
                if let Some(summary) = item.get("summary").and_then(Json::as_array) {
                    for part in summary {
                        if let Some(text) = part.get("text").and_then(Json::as_str) {
                            reasoning_parts.push(String::from(text));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let content = if content_parts.is_empty() {
        None
    } else {
        Some(content_parts.concat())
    };
    let reasoning_content = if reasoning_parts.is_empty() {
        None
    } else {
        Some(reasoning_parts.join("\n"))
    };
    let finish_reason = if !tool_calls.is_empty() {
        Some(String::from("tool_calls"))
    } else {
        match value.get("status").and_then(Json::as_str) {
            Some("incomplete") => Some(
                value
                    .get_path(&["incomplete_details", "reason"])
                    .and_then(Json::as_str)
                    .map(|reason| {
                        if reason == "max_output_tokens" {
                            String::from("length")
                        } else {
                            String::from(reason)
                        }
                    })
                    .unwrap_or_else(|| String::from("incomplete")),
            ),
            Some("failed") => Some(String::from("error")),
            Some("completed") | None => Some(String::from("stop")),
            Some(other) => Some(String::from(other)),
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
            let prompt_tokens = usage
                .get("input_tokens")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let completion_tokens = usage
                .get("output_tokens")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let total_tokens = usage
                .get("total_tokens")
                .and_then(Json::as_u64)
                .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));
            Ok(Usage {
                prompt_tokens,
                completion_tokens,
                total_tokens,
            })
        }
        Some(_) => Err(LlmError::Protocol(String::from("usage 必须是对象或 null"))),
    }
}
