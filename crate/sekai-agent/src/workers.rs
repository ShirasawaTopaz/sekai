use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cordis::BoxError;
use sekai::sekai_wire::ErrorCode;
use sekai_router::agent::AgentConfig;
use sekai_router::control::{CommandRequest, ControlPlaneConfig};
use sekai_router::direct_gateway::{DirectGateway, DirectGatewayConfig, DirectMode};
use sekai_router::gateway::{GatewayHandle, WorkerGateway};
use sekai_router::http::StdHttpClient;
use sekai_router::link_builder::handle_of;
use sekai_router::llm::{LlmClient, LlmConfig};
use sekai_router::prompt_server::{IngressSecurity, PromptCore, start_ingress_with};
use sekai_router::tools::{ParsedCall, Policy, authorize_worker_call, command_result_json};
use sekai_router::topic::TopicRoot;
use sekai_router::trace::TraceWriter;
use sekai_router::worker::WorkerInfo;
use sekai_worker::capability::ManagedChild;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;

use crate::migration::ImportedWorker;
use crate::store::Store;

pub(crate) struct Workers {
    gateway: GatewayHandle,
    addr: String,
    program: PathBuf,
    prompt: Option<(SocketAddr, String)>,
    local: AsyncMutex<LocalWorkers>,
    store: Arc<Store>,
    task_updates: Arc<Mutex<()>>,
    gateway_started_at_ms: u64,
    changes: Arc<crate::console_events::ConsoleEvents>,
}

#[derive(Default)]
struct LocalWorkers {
    closed: bool,
    processes: HashMap<String, LocalProcess>,
}

struct LocalProcess {
    stop: oneshot::Sender<()>,
    completion: JoinHandle<()>,
    connect_to: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Target {
    id: String,
    boot: String,
}

#[derive(Deserialize)]
pub(crate) struct TaskInput {
    #[serde(flatten)]
    target: Target,
    request_id: String,
    name: String,
    args: String,
}

impl Workers {
    pub(crate) fn online(&self) -> HashMap<String, u64> {
        self.gateway
            .clone()
            .list_workers()
            .into_iter()
            .filter(|worker| worker.online)
            .map(|worker| (worker.worker_id, worker.boot_id))
            .collect()
    }

    pub(crate) fn new(
        model: Option<&(LlmConfig, AgentConfig)>,
        store: Arc<Store>,
        changes: Arc<crate::console_events::ConsoleEvents>,
    ) -> Result<Self, BoxError> {
        let bind =
            std::env::var("SEKAI_AGENT_WORKER_LISTEN").unwrap_or_else(|_| "127.0.0.1:0".into());
        let bind: SocketAddr = bind.parse()?;
        if !bind.ip().is_loopback() {
            return Err(
                io::Error::other("SEKAI_AGENT_WORKER_LISTEN must be a loopback address").into(),
            );
        }
        let plane = ControlPlaneConfig::new("sekai-agent", TopicRoot::new("sekai/v1")?);
        let gateway_started_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let gateway = DirectGateway::listen_tcp(
            &bind.to_string(),
            DirectGatewayConfig::new(plane, "worker"),
        )?;
        let DirectMode::TcpListen { addr } = gateway.mode() else {
            unreachable!()
        };
        let addr = addr.clone();
        let gateway = handle_of(gateway);
        let prompt = if let Some((model, config)) = model {
            let model = model.clone();
            let core = Arc::new(PromptCore::lazy(
                Box::new(move || {
                    Some(LlmClient::new(
                        Box::new(StdHttpClient::new()),
                        model.clone(),
                    ))
                }),
                Policy::default(),
                config.clone(),
                TraceWriter::disabled(),
            ));
            core.set_gateway(Some(gateway.clone()));
            let token = crate::random_id()?;
            let policy = IngressSecurity {
                token: Some(token.clone()),
                ..Default::default()
            };
            Some((start_ingress_with(core, "127.0.0.1:0", policy)?, token))
        } else {
            None
        };
        let program = std::env::var_os("SEKAI_AGENT_WORKER_BIN")
            .map(PathBuf::from)
            .unwrap_or(
                std::env::current_exe()?
                    .with_file_name(format!("sekai-worker{}", std::env::consts::EXE_SUFFIX)),
            );
        Ok(Self {
            gateway,
            addr,
            program,
            prompt,
            local: AsyncMutex::default(),
            store,
            task_updates: Arc::default(),
            gateway_started_at_ms,
            changes,
        })
    }

    pub(crate) async fn state(&self) -> Value {
        let local = self.local.lock().await;
        let mut gateway = self.gateway.clone();
        let mut devices: Vec<_> = gateway.list_workers().into_iter()
            .map(|worker| {
                let managed = local.processes.contains_key(&worker.worker_id);
                json!({ "id": worker.worker_id, "online": worker.online, "boot": boot(&worker),
                    "firmware": worker.firmware, "canInspect": worker.has_tool("pc.info"), "local": managed,
                    "tasks": worker.tasks, "tools": worker.tools,
                    "lastSeen": self.gateway_started_at_ms.saturating_add(worker.last_seen_mono_ms),
                    "address": (worker.online && managed).then_some(&self.addr) })
            }).collect();
        for (id, process) in &local.processes {
            if !devices.iter().any(|device| device["id"] == id.as_str()) {
                devices.push(json!({ "id": id, "online": false, "local": true,
                    "externalRouter": process.connect_to }));
            }
        }
        json!({ "devices": devices, "workerAddress": self.addr, "native": true })
    }

    pub(crate) async fn start(&self) -> Result<String, BoxError> {
        self.spawn(format!("local-{}", &crate::random_id()?[..12]), None)
            .await
    }

    pub(crate) async fn start_imported(&self, config: &ImportedWorker) -> Result<String, BoxError> {
        self.spawn(config.id.clone(), Some(config.address.clone()))
            .await
    }

    async fn spawn(&self, id: String, connect_to: Option<String>) -> Result<String, BoxError> {
        let mut local = self.local.lock().await;
        if local.processes.contains_key(&id) {
            return Ok(id);
        }
        if local.closed || local.processes.len() >= 16 {
            return Err(io::Error::other("Worker supervisor unavailable or at capacity").into());
        }
        let mut command = Command::new(&self.program);
        command
            .args([
                "connect",
                connect_to.as_deref().unwrap_or(&self.addr),
                "--worker-id",
                &id,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env_remove("SEKAI_LLM_API_KEY")
            .env_remove("DEEPSEEK_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("API_KEY")
            .env_remove("SEKAI_WORKER_PROMPT_TOKEN");
        if connect_to.is_none()
            && let Some((address, token)) = &self.prompt
        {
            command
                .args(["--llm", "router", "--prompt-addr", &address.to_string()])
                .env("SEKAI_WORKER_PROMPT_TOKEN", token);
        } else {
            command.args(["--llm", "off"]);
        }
        let mut child = ManagedChild::spawn(&mut command)?;
        let (stop, mut stopped) = oneshot::channel();
        let completion = tokio::spawn(async move {
            let mut delay = Duration::from_millis(250);
            let mut poll = tokio::time::interval(Duration::from_millis(50));
            loop {
                let started = Instant::now();
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut stopped => return,
                        _ = poll.tick() => match child.child().try_wait() {
                            Ok(None) => {},
                            Ok(Some(_)) => break,
                            Err(error) => {
                                eprintln!("Worker wait failed: {error}");
                                break;
                            }
                        }
                    }
                }
                drop(child);
                if started.elapsed() >= Duration::from_secs(15) {
                    delay = Duration::from_millis(250);
                }
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut stopped => return,
                        _ = tokio::time::sleep(delay) => {}
                    }
                    delay = (delay * 2).min(Duration::from_secs(15));
                    match ManagedChild::spawn(&mut command) {
                        Ok(next) => {
                            child = next;
                            break;
                        }
                        Err(error) => eprintln!("Worker restart failed: {error}"),
                    }
                }
            }
        });
        local.processes.insert(
            id.clone(),
            LocalProcess {
                stop,
                completion,
                connect_to,
            },
        );
        Ok(id)
    }

    pub(crate) async fn stop(&self, id: &str) -> bool {
        let mut local = self.local.lock().await;
        let Some(process) = local.processes.remove(id) else {
            return false;
        };
        let _ = process.stop.send(());
        let _ = process.completion.await;
        true
    }

    pub(crate) async fn close(&self) {
        let mut local = self.local.lock().await;
        local.closed = true;
        for (_, process) in local.processes.drain() {
            let _ = process.stop.send(());
            let _ = process.completion.await;
        }
    }

    pub(crate) fn inspect(&self, target: Target) -> Result<Value, BoxError> {
        let call = ParsedCall::WorkerTool {
            worker_id: target.id,
            name: "pc.info".into(),
            args: String::new(),
            ddl_ms: Some(3000),
        };
        let receipt = {
            let mut gateway = self.gateway.lock().unwrap();
            let request = Self::authorize(&mut **gateway, &target.boot, call, &Policy::default())?;
            gateway.submit(request)?
        };
        let result = receipt.wait()?;
        if let Some(error) = result.failure {
            return Err(io::Error::other(error.message).into());
        }
        Ok(
            json!({ "payload": String::from_utf8_lossy(&result.payload), "elapsedMs": result.elapsed_ms }),
        )
    }

    pub(crate) fn start_task(&self, input: TaskInput) -> Result<Value, BoxError> {
        if input.request_id.len() != 36 || !input.request_id.is_ascii() || input.args.len() > 3500 {
            return Err(io::Error::other("invalid request ID or task arguments").into());
        }
        let _update = self.task_updates.lock().unwrap();
        if let Some(task) = self.store.device_task(&input.request_id)? {
            return Ok(json!(task));
        }
        let mut policy = Policy::default();
        policy.set_allowed_tasks(["pc.ask", "sleep", "echo"]);
        let worker_id = input.target.id.clone();
        let task_name = input.name.clone();
        let call = if input.name == "pc.info" && input.args.is_empty() {
            ParsedCall::WorkerTool {
                worker_id: input.target.id,
                name: input.name,
                args: input.args,
                ddl_ms: Some(3000),
            }
        } else {
            ParsedCall::WorkerTask {
                worker_id: input.target.id,
                name: input.name,
                args: input.args,
                ddl_ms: Some(120_000),
            }
        };
        let id = input.request_id;
        let receipt = {
            let mut gateway = self.gateway.lock().unwrap();
            let request = Self::authorize(&mut **gateway, &input.target.boot, call, &policy)?;
            // Commit the request ID before a command can reach the Worker.
            if !self
                .store
                .reserve_device_task(&id, &worker_id, &input.target.boot, &task_name)?
            {
                return Err(io::Error::other("too many in-flight device tasks").into());
            }
            gateway.submit(request)
        };
        let receipt = match receipt {
            Ok(receipt) => receipt,
            Err(error) => {
                self.store.finish_device_task(
                    &id,
                    "unknown",
                    Some(json!({ "error": error.message })),
                )?;
                return Ok(json!(self.store.device_task(&id)?));
            }
        };
        let accepted = self.store.accept_device_task(&id, receipt.cmd_id());
        let store = self.store.clone();
        let task_updates = self.task_updates.clone();
        let request_id = id.clone();
        let changes = self.changes.clone();
        tokio::task::spawn_blocking(move || {
            let result = receipt.wait();
            let (status, result) = match result {
                Ok(result) => {
                    let phases = result.phase_names();
                    let status = if result
                        .failure
                        .as_ref()
                        .and_then(|failure| failure.worker_code)
                        == Some(ErrorCode::Cancelled)
                    {
                        "cancelled"
                    } else if result.ok() {
                        "completed"
                    } else if phases.contains(&"failed") {
                        "failed"
                    } else {
                        "unknown"
                    };
                    (
                        status,
                        serde_json::from_str(&command_result_json(&result).to_compact_string())
                            .ok(),
                    )
                }
                Err(error) => ("unknown", Some(json!({ "error": error.message }))),
            };
            let _update = task_updates.lock().unwrap();
            if let Err(error) = store.finish_device_task(&request_id, status, result) {
                eprintln!("Unable to store device task result: {error}");
            }
            changes.publish("device-tasks", None);
        });
        accepted?;
        Ok(json!(self.store.device_task(&id)?))
    }

    pub(crate) fn cancel(&self, id: &str) -> Result<Value, BoxError> {
        let _update = self.task_updates.lock().unwrap();
        let mut task = self
            .store
            .device_task(id)?
            .ok_or_else(|| io::Error::other("unknown device task"))?;
        if task.status == "running" && !task.cancel_requested {
            let cmd_id = task.cmd_id.parse()?;
            if cmd_id == 0 {
                return Err(io::Error::other("Worker command ID unavailable").into());
            }
            self.gateway.clone().cancel_worker(
                &task.worker_id,
                u64::from_str_radix(&task.boot, 16)?,
                cmd_id,
            )?;
            self.store.cancel_device_task(id)?;
            task.cancel_requested = true;
        }
        Ok(json!(task))
    }

    fn authorize(
        gateway: &mut dyn WorkerGateway,
        expected_boot: &str,
        call: ParsedCall,
        policy: &Policy,
    ) -> Result<CommandRequest, BoxError> {
        let (id, name, args, ddl) = match &call {
            ParsedCall::WorkerTool {
                worker_id,
                name,
                args,
                ddl_ms,
            }
            | ParsedCall::WorkerTask {
                worker_id,
                name,
                args,
                ddl_ms,
            } => (worker_id, name, args, ddl_ms),
            ParsedCall::ListWorkers => unreachable!(),
        };
        let worker = gateway
            .list_workers()
            .into_iter()
            .find(|worker| worker.worker_id == *id && worker.online)
            .ok_or_else(|| io::Error::other("设备已离线"))?;
        if boot(&worker) != expected_boot {
            return Err(io::Error::other("设备已重新连接，请重新确认目标").into());
        }
        let kind = authorize_worker_call(policy, &call, Some(&worker))?.unwrap();
        Ok(CommandRequest {
            worker_id: id.clone(),
            kind,
            name: name.clone(),
            args: args.as_bytes().to_vec(),
            ddl_ms: ddl.unwrap_or_default(),
            timeout_ms: None,
        })
    }
}

fn boot(worker: &WorkerInfo) -> String {
    format!("{:016x}", worker.boot_id)
}
