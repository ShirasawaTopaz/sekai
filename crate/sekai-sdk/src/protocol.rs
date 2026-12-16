use crate::{
    Event, ModelRequest, ModelResponse, PluginContext, PluginError, Registration, ToolCall,
    ToolResult,
};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Read, Write};

pub const IPC_VERSION: u32 = 1;
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum Request {
    Hello {
        id: u64,
        version: u32,
        context: PluginContext,
    },
    Tool {
        id: u64,
        call: ToolCall,
    },
    Model {
        id: u64,
        request: ModelRequest,
    },
    Cancel {
        id: u64,
    },
    ServiceReply {
        id: u64,
        result: Result<ToolResult, PluginError>,
    },
    Event {
        event: Event,
    },
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum Response {
    Ready {
        id: u64,
        version: u32,
        registration: Registration,
    },
    ToolResult {
        id: u64,
        result: ToolResult,
    },
    Text {
        id: u64,
        delta: String,
    },
    ModelResult {
        id: u64,
        result: ModelResponse,
    },
    Error {
        id: u64,
        error: PluginError,
    },
    ServiceCall {
        id: u64,
        call: ServiceCall,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceCall {
    pub service: String,
    pub version: u32,
    pub method: String,
    pub arguments: serde_json::Value,
}

impl Response {
    pub fn id(&self) -> u64 {
        match self {
            Self::Ready { id, .. }
            | Self::ToolResult { id, .. }
            | Self::Text { id, .. }
            | Self::ModelResult { id, .. }
            | Self::Error { id, .. }
            | Self::ServiceCall { id, .. } => *id,
        }
    }
}

pub fn read_line<T: serde::de::DeserializeOwned>(
    input: &mut impl BufRead,
) -> io::Result<Option<T>> {
    let mut line = Vec::new();
    if input
        .take((MAX_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)?
        == 0
    {
        return Ok(None);
    }
    if line.len() > MAX_LINE_BYTES || line.last() != Some(&b'\n') {
        return Err(io::Error::other("invalid or oversized plugin IPC frame"));
    }
    serde_json::from_slice(&line)
        .map(Some)
        .map_err(io::Error::other)
}

pub fn write_line(output: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(io::Error::other)?;
    if line.len() >= MAX_LINE_BYTES {
        return Err(io::Error::other("oversized plugin IPC frame"));
    }
    line.push(b'\n');
    output.write_all(&line)?;
    output.flush()
}
