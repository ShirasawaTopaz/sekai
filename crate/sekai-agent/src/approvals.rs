use crate::patch::{Edit, Patch};
use crate::workspace_tools::WorkspaceFiles;
use sekai_router::agent::{CancelToken, WorkspaceTool};
use sekai_router::json::Json;
use sekai_router::llm::ToolDef;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const APPROVAL_LIMIT: Duration = Duration::from_secs(180);
const COMMAND_LIMIT_MS: u64 = 120_000;

pub(crate) struct Approvals {
    pending: Mutex<Option<Pending>>,
    changed: Condvar,
    store: Arc<crate::store::Store>,
    run: i64,
    session: i64,
    events: Arc<crate::console_events::ConsoleEvents>,
}

struct Pending {
    view: ApprovalView,
    decision: Option<bool>,
}

#[derive(Clone, Serialize)]
pub(crate) struct ApprovalView {
    id: String,
    kind: &'static str,
    preview: String,
}

impl Approvals {
    pub(crate) fn new(
        store: Arc<crate::store::Store>,
        run: i64,
        session: i64,
        events: Arc<crate::console_events::ConsoleEvents>,
    ) -> Self {
        Self {
            pending: Mutex::new(None),
            changed: Condvar::new(),
            store,
            run,
            session,
            events,
        }
    }

    fn record(&self, kind: &str, label: &str, detail: Value) {
        if let Err(error) = self.store.record(self.run, kind, label, detail) {
            eprintln!("Unable to save desktop evidence: {error}");
        }
        self.events.publish(
            if kind == "approval" {
                "approval"
            } else {
                "evidence"
            },
            Some(self.session),
        );
    }

    pub(crate) fn observe(&self, name: &str, status: &str) {
        self.record("activity", name, json!({ "status": status }));
    }

    pub(crate) fn current(&self) -> Option<ApprovalView> {
        self.pending
            .lock()
            .unwrap()
            .as_ref()
            .filter(|pending| pending.decision.is_none())
            .map(|pending| pending.view.clone())
    }

    pub(crate) fn decide(&self, id: &str, approved: bool) -> bool {
        let mut pending = self.pending.lock().unwrap();
        let Some(pending) = pending
            .as_mut()
            .filter(|request| request.view.id == id && request.decision.is_none())
        else {
            return false;
        };
        pending.decision = Some(approved);
        self.changed.notify_one();
        true
    }

    fn wait(
        &self,
        kind: &'static str,
        preview: String,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> io::Result<()> {
        let mut pending = self.pending.lock().unwrap();
        if pending.is_some() {
            return Err(io::Error::other("another approval is pending"));
        }
        *pending = Some(Pending {
            view: ApprovalView {
                id: crate::random_id()?,
                kind,
                preview,
            },
            decision: None,
        });
        self.record("approval", kind, json!({ "status": "pending" }));
        let result = loop {
            if cancel.is_cancelled() || Instant::now() >= deadline {
                break Err(io::Error::other("approval cancelled or expired"));
            }
            if let Some(approved) = pending.as_ref().and_then(|request| request.decision) {
                break if approved {
                    Ok(())
                } else {
                    Err(io::Error::other("user declined approval"))
                };
            }
            pending = self
                .changed
                .wait_timeout(pending, Duration::from_millis(50))
                .unwrap()
                .0;
        };
        *pending = None;
        self.record(
            "approval",
            kind,
            json!({
                "status": if result.is_ok() { "approved" } else { "rejected" },
                "error": result.as_ref().err().map(ToString::to_string)
            }),
        );
        result
    }

    pub(crate) fn tools(
        self: &Arc<Self>,
        files: Arc<WorkspaceFiles>,
        workspace: PathBuf,
        run_deadline: Option<Instant>,
    ) -> Vec<WorkspaceTool> {
        let patch_approvals = self.clone();
        let command_approvals = self.clone();
        vec![
            effect_tool(
                "apply_patch",
                "Propose UTF-8 file additions, replacements or deletions. Waits for the user to approve the diff.",
                json!({ "type": "object", "additionalProperties": false, "required": ["files"], "properties": {
                    "files": { "type": "array", "minItems": 1, "maxItems": 8, "items": {
                        "type": "object", "additionalProperties": false, "required": ["path"], "properties": {
                            "path": {"type": "string"}, "contents": {"type": "string"}, "delete": {"type": "boolean"}
                        }
                    }}
                }}),
                move |args: PatchArgs, cancel| {
                    let deadline = capped_deadline(run_deadline, APPROVAL_LIMIT);
                    let mut patch = Patch::prepare(&files.0, args.files.clone())?;
                    let mut diff = patch.diff();
                    loop {
                        patch_approvals.wait("patch", diff.clone(), deadline, cancel)?;
                        let revised = Patch::prepare(&files.0, args.files.clone())?;
                        let revised_diff = revised.diff();
                        if revised_diff == diff {
                            break;
                        }
                        patch_approvals.record("approval", "patch", json!({ "status": "stale" }));
                        patch = revised;
                        diff = revised_diff;
                    }
                    let outcomes = patch.apply(&files.0, || {
                        cancel.is_cancelled() || Instant::now() >= deadline
                    });
                    let result = json!({ "files": outcomes });
                    patch_approvals.record(
                        "changes",
                        "文件变更",
                        json!({ "diff": diff, "result": result }),
                    );
                    Ok(result)
                },
            ),
            effect_tool(
                "run_command",
                "Propose a shell command in the workspace. Describe its purpose and set verification when it checks the requested result. Waits for the user to approve the exact command.",
                json!({ "type": "object", "additionalProperties": false, "required": ["command"], "properties": {
                    "command": { "type": "string" }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": COMMAND_LIMIT_MS },
                    "purpose": { "type": "string", "maxLength": 250 }, "verification": { "type": "boolean" }
                }}),
                move |args: CommandArgs, cancel| {
                    if args.command.trim().is_empty()
                        || args.command.len() > 8192
                        || args.command.contains('\0')
                    {
                        return Err(io::Error::other(
                            "expected a non-empty command up to 8192 bytes",
                        ));
                    }
                    let timeout = args.timeout_ms.unwrap_or(30_000);
                    if !(1..=COMMAND_LIMIT_MS).contains(&timeout) {
                        return Err(io::Error::other(
                            "command timeout must be between 1 and 120000 ms",
                        ));
                    }
                    let purpose = args
                        .purpose
                        .as_deref()
                        .filter(|purpose| !purpose.is_empty())
                        .map(|purpose| {
                            purpose
                                .chars()
                                .filter(|character| !character.is_control())
                                .take(250)
                                .collect::<String>()
                        })
                        .unwrap_or_else(|| {
                            if args.verification {
                                "验证".into()
                            } else {
                                "执行工作区命令".into()
                            }
                        });
                    let display = format!(
                        "工作目录 {}\n用途 {purpose}\n截止时间 {timeout} ms\n\n{}",
                        workspace.display(),
                        args.command
                    );
                    command_approvals.wait(
                        "command",
                        display,
                        capped_deadline(run_deadline, APPROVAL_LIMIT),
                        cancel,
                    )?;
                    let deadline = capped_deadline(run_deadline, Duration::from_millis(timeout));
                    let result = sekai_worker::capability::run_workspace_command(
                        &workspace,
                        &args.command,
                        deadline,
                        || cancel.is_cancelled(),
                    )
                    .inspect_err(|error| {
                        command_approvals.record(
                            "command",
                            &args.command,
                            json!({
                                "directory": workspace, "verification": args.verification,
                                "result": { "error": error.to_string() }
                            }),
                        );
                    })?;
                    let result = json!({ "exit_code": result.exit_code, "output": result.output,
                        "truncated": result.truncated, "timed_out": result.timed_out, "cancelled": result.cancelled });
                    command_approvals.record(
                        "command",
                        &args.command,
                        json!({
                            "directory": workspace, "verification": args.verification, "result": result
                        }),
                    );
                    Ok(result)
                },
            ),
        ]
    }
}

fn capped_deadline(run: Option<Instant>, limit: Duration) -> Instant {
    let deadline = Instant::now() + limit;
    run.map_or(deadline, |run| run.min(deadline))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchArgs {
    files: Vec<Edit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandArgs {
    command: String,
    timeout_ms: Option<u64>,
    purpose: Option<String>,
    #[serde(default)]
    verification: bool,
}

fn effect_tool<T: serde::de::DeserializeOwned>(
    name: &str,
    description: &str,
    schema: Value,
    execute: impl Fn(T, &CancelToken) -> io::Result<Value> + Send + Sync + 'static,
) -> WorkspaceTool {
    let definition = ToolDef {
        name: name.into(),
        description: description.into(),
        parameters: Json::parse(&schema.to_string()).expect("static JSON schema"),
    };
    WorkspaceTool::new(definition, move |args, cancel| {
        let response = match serde_json::from_str::<T>(args) {
            Ok(args) => match execute(args, cancel) {
                Ok(result) => json!({ "ok": true, "result": result }),
                Err(error) => json!({ "ok": false, "error": { "code": "operation_failed", "message": error.to_string() } }),
            },
            Err(error) => json!({ "ok": false, "error": { "code": "invalid_arguments", "message": error.to_string() } }),
        };
        Json::parse(&response.to_string()).expect("serialized tool result")
    }).with_side_effects()
}
