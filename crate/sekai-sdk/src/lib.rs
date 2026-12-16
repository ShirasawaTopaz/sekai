//! Public contracts for standalone Sekai plugins.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::path::{Component, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub mod protocol;
pub mod runtime;

pub const SDK_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    #[default]
    Application,
    Workspace,
    Session,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Tools,
    Model,
    Panels,
    Events,
    Services,
    DesktopUi,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceSpec {
    pub id: String,
    pub version: u32,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub version: String,
    pub sdk_version: u32,
    pub entry: PathBuf,
    #[serde(default)]
    pub scope: Scope,
    #[serde(default)]
    pub permissions: Vec<Permission>,
    #[serde(default)]
    pub provides: Vec<ServiceSpec>,
    #[serde(default)]
    pub requires: Vec<ServiceSpec>,
    #[serde(default)]
    pub optional_services: Vec<ServiceSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_ui: Option<DesktopUi>,
    #[serde(default = "object")]
    pub config: Value,
    #[serde(default = "object_schema")]
    pub config_schema: Value,
}

pub const DESKTOP_UI_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopUi {
    pub version: u32,
    pub resources: PathBuf,
    pub contributions: Vec<DesktopContribution>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopContribution {
    pub id: String,
    pub title: String,
    pub slot: DesktopSlot,
    pub entry: PathBuf,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopSlot {
    Navigation,
    Toolbar,
    Statusbar,
    Sidebar,
}

pub fn desktop_resource_path(path: &std::path::Path) -> bool {
    // Only portable URL segments are accepted by the desktop protocol.
    path.to_str().is_some_and(|path| {
        !path.is_empty()
            && path.len() <= 512
            && path.split('/').all(|segment| {
                !segment.is_empty()
                    && segment != "."
                    && segment != ".."
                    && !segment.ends_with('.')
                    && segment
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            })
    })
}

fn object() -> Value {
    serde_json::json!({})
}
fn object_schema() -> Value {
    serde_json::json!({"type": "object"})
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

/// Validates the JSON Schema keywords supported by IPC v1 configuration.
pub fn validate_config(schema: &Value, value: &Value) -> io::Result<()> {
    fn validate(schema: &Value, value: &Value, path: &str) -> io::Result<()> {
        let fail = |message| io::Error::other(format!("configuration {path}: {message}"));
        let fields = schema
            .as_object()
            .ok_or_else(|| fail("expected a schema object"))?;
        if fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "type"
                    | "properties"
                    | "required"
                    | "additionalProperties"
                    | "items"
                    | "enum"
                    | "description"
                    | "title"
                    | "default"
                    | "$schema"
            )
        }) {
            return Err(fail("unsupported schema keyword"));
        }
        let matches_type = match fields.get("type").and_then(Value::as_str) {
            Some("object") => value.is_object(),
            Some("array") => value.is_array(),
            Some("string") => value.is_string(),
            Some("boolean") => value.is_boolean(),
            Some("number") => value.is_number(),
            Some("integer") => value.is_i64() || value.is_u64(),
            Some("null") => value.is_null(),
            None if !fields.contains_key("type") => true,
            _ => return Err(fail("unsupported schema type")),
        };
        if !matches_type {
            return Err(fail("type does not match schema"));
        }
        if let Some(variants) = fields.get("enum")
            && !variants
                .as_array()
                .is_some_and(|variants| variants.contains(value))
        {
            return Err(fail("value is absent from the schema enum"));
        }
        if let Some(values) = value.as_array()
            && let Some(items) = fields.get("items")
        {
            for (index, value) in values.iter().enumerate() {
                validate(items, value, &format!("{path}[{index}]"))?;
            }
        }
        if let Some(values) = value.as_object() {
            if let Some(required) = fields.get("required") {
                let required = required
                    .as_array()
                    .ok_or_else(|| fail("required must be an array"))?;
                if required
                    .iter()
                    .any(|key| !key.as_str().is_some_and(|key| values.contains_key(key)))
                {
                    return Err(fail("required property is missing"));
                }
            }
            let properties = fields
                .get("properties")
                .map(|properties| {
                    properties
                        .as_object()
                        .ok_or_else(|| fail("properties must be an object"))
                })
                .transpose()?;
            for (key, value) in values {
                if let Some(property) = properties.and_then(|properties| properties.get(key)) {
                    validate(property, value, &format!("{path}.{key}"))?;
                } else {
                    match fields.get("additionalProperties") {
                        Some(Value::Bool(false)) => {
                            return Err(fail("additional property is present"));
                        }
                        Some(schema @ Value::Object(_)) => {
                            validate(schema, value, &format!("{path}.{key}"))?
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }
    validate(schema, value, "$")
}

impl Manifest {
    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        let manifest: Self = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        if manifest.sdk_version != SDK_VERSION {
            return Err(io::Error::other("incompatible SDK version"));
        }
        if !valid_id(&manifest.id)
            || manifest.id.contains("__")
            || manifest.version.is_empty()
            || manifest.version.len() > 64
            || manifest.entry.as_os_str().is_empty()
            || manifest
                .entry
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            || !manifest.config.is_object()
            || manifest.config_schema["type"] != "object"
        {
            return Err(io::Error::other("invalid plugin manifest"));
        }
        if let Some(ui) = &manifest.desktop_ui {
            let mut ids = std::collections::HashSet::new();
            if ui.version != DESKTOP_UI_VERSION
                || !manifest.permissions.contains(&Permission::DesktopUi)
                || !desktop_resource_path(&ui.resources)
                || ui.contributions.is_empty()
                || ui.contributions.len() > 16
                || ui.contributions.iter().any(|item| {
                    !valid_id(&item.id)
                        || !ids.insert(&item.id)
                        || item.title.trim().is_empty()
                        || item.title.len() > 120
                        || !desktop_resource_path(&item.entry)
                        || item.entry.extension().and_then(|value| value.to_str()) != Some("html")
                })
            {
                return Err(io::Error::other("invalid desktop UI manifest"));
            }
        }
        Ok(manifest)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolSpec {
    pub id: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub side_effects: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallContext {
    pub workspace_id: String,
    pub run_id: String,
    pub call_id: String,
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    pub arguments: Value,
    pub context: CallContext,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ToolResult {
    pub data: Value,
    pub display: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PluginError {
    pub code: String,
    pub message: String,
}

impl PluginError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModelRequest {
    pub model: String,
    pub messages: Vec<ModelMessage>,
    pub tools: Vec<ToolSpec>,
    pub tool_choice: Option<String>,
    pub max_tokens: u32,
    pub temperature: f64,
    pub context: CallContext,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModelMessage {
    pub role: Role,
    pub text: Option<String>,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ModelToolCall>,
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModelToolCall {
    pub id: String,
    pub tool: String,
    pub arguments: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModelResponse {
    pub model: String,
    pub text: Option<String>,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ModelToolCall>,
    pub usage: Usage,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Panel {
    pub id: String,
    pub title: String,
    pub text: String,
    #[serde(default)]
    pub actions: Vec<PanelAction>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PanelAction {
    pub label: String,
    pub tool: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Run {
        context: CallContext,
        status: String,
    },
    Tool {
        context: CallContext,
        name: String,
        status: String,
    },
    Worker {
        id: String,
        online: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginContext {
    pub scope: Scope,
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
    pub config: Value,
    pub services: Vec<ServiceSpec>,
    #[serde(default)]
    pub permissions: Vec<Permission>,
}

impl PluginContext {
    pub fn service(&self, id: &str, version: u32) -> Option<&ServiceSpec> {
        self.services
            .iter()
            .find(|service| service.id == id && service.version == version)
    }
}

#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Registration {
    pub tools: Vec<ToolSpec>,
    pub models: Vec<ModelInfo>,
    pub panels: Vec<Panel>,
}

pub trait Plugin: Send + Sync + 'static {
    fn activate(&self, context: PluginContext) -> Result<Registration, PluginError>;
    fn call(&self, call: ToolCall, cancel: Cancellation) -> Result<ToolResult, PluginError>;
    fn call_with_services(
        &self,
        call: ToolCall,
        cancel: Cancellation,
        _: &mut runtime::ServiceClient,
    ) -> Result<ToolResult, PluginError> {
        self.call(call, cancel)
    }
    fn model(
        &self,
        _: ModelRequest,
        _: Cancellation,
        _: &mut dyn FnMut(String),
    ) -> Result<ModelResponse, PluginError> {
        Err(PluginError::new("unsupported", "model service unavailable"))
    }
    fn model_with_services(
        &self,
        request: ModelRequest,
        cancel: Cancellation,
        emit: &mut dyn FnMut(String),
        _: &mut runtime::ServiceClient,
    ) -> Result<ModelResponse, PluginError> {
        self.model(request, cancel, emit)
    }
    fn event(&self, _: Event) {}
    fn deactivate(&self) {}
}
