use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use sekai_sdk::{
    Cancellation, Event, ModelInfo, ModelRequest, ModelResponse, ModelToolCall, Panel, PanelAction,
    Plugin, PluginContext, PluginError, Registration, Role, ServiceSpec, ToolCall, ToolResult,
    ToolSpec, Usage, runtime::ServiceClient,
};
use serde_json::json;

#[derive(Default)]
struct Example {
    events: AtomicUsize,
    behavior: OnceLock<String>,
    scope: OnceLock<String>,
    status_service: OnceLock<ServiceSpec>,
}

impl Plugin for Example {
    fn activate(&self, context: PluginContext) -> Result<Registration, PluginError> {
        let label = context.config["label"].as_str().unwrap_or("Example");
        let behavior = context.config["test_behavior"].as_str().unwrap_or_default();
        if behavior == "reject" {
            return Err(PluginError::new(
                "bad_config",
                "Example activation rejected",
            ));
        }
        let _ = self.behavior.set(behavior.into());
        if let Some(service) = context.service("example-status", 1) {
            let _ = self.status_service.set(service.clone());
        }
        let _ = self.scope.set(
            context
                .session_id
                .or(context.workspace_id)
                .unwrap_or_default(),
        );
        Ok(Registration {
            tools: vec![ToolSpec {
                id: "status".into(),
                description: "Return the example plugin status.".into(),
                input_schema: json!({"type": "object", "additionalProperties": false}),
                side_effects: false,
            }],
            models: vec![ModelInfo {
                id: "demo".into(),
                label: label.into(),
            }],
            panels: vec![Panel {
                id: "status".into(),
                title: label.into(),
                text: "Check the example plugin process.".into(),
                actions: vec![PanelAction {
                    label: "Check status".into(),
                    tool: "status".into(),
                    arguments: json!({}),
                }],
            }],
        })
    }

    fn call(&self, call: ToolCall, cancel: Cancellation) -> Result<ToolResult, PluginError> {
        if call.tool != "status" {
            return Err(PluginError::new("not_found", "Unknown tool"));
        }
        if cancel.is_cancelled() {
            return Err(PluginError::new("cancelled", "Call cancelled"));
        }
        Ok(ToolResult {
            data: json!({"pid": std::process::id(), "workspace": call.context.workspace_id,
                "run": call.context.run_id, "call": call.context.call_id, "scope": self.scope.get(),
                "events": self.events.load(Ordering::Relaxed)}),
            display: Some("Example plugin is ready.".into()),
        })
    }

    fn model(
        &self,
        request: ModelRequest,
        cancel: Cancellation,
        emit: &mut dyn FnMut(String),
    ) -> Result<ModelResponse, PluginError> {
        match self.behavior.get().map(String::as_str) {
            Some("crash") => std::process::exit(23),
            Some("stall") => {
                emit("Waiting for cancellation.".into());
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            _ => {}
        }
        let mut tool_calls = Vec::new();
        if cancel.is_cancelled() {
            return Err(PluginError::new("cancelled", "Call cancelled"));
        }
        if request
            .messages
            .last()
            .is_some_and(|message| matches!(message.role, Role::Tool))
        {
            emit("Example model ".into());
            emit("received the tool result.".into());
        } else if request
            .tools
            .iter()
            .any(|tool| tool.id == "example__status")
        {
            tool_calls.push(ModelToolCall {
                id: "status-1".into(),
                tool: "example__status".into(),
                arguments: "{}".into(),
            });
        } else {
            emit("Example model is ready.".into());
        }
        Ok(ModelResponse {
            model: request.model,
            text: None,
            reasoning: None,
            tool_calls,
            usage: Usage::default(),
        })
    }

    fn call_with_services(
        &self,
        call: ToolCall,
        cancel: Cancellation,
        services: &mut ServiceClient,
    ) -> Result<ToolResult, PluginError> {
        if call.tool == "status"
            && let Some(service) = self.status_service.get()
        {
            return services.call(service, "status", call.arguments);
        }
        self.call(call, cancel)
    }

    fn event(&self, _: Event) {
        self.events.fetch_add(1, Ordering::Relaxed);
    }
}

fn main() -> std::io::Result<()> {
    sekai_sdk::runtime::run(Example::default())
}
