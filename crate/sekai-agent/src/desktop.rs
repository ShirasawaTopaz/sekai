use std::convert::Infallible;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cordis::service::ServicePublishError;
use cordis::{BoxError, Context, FiberHandle, FiberState, Plugin, PreparedPlugin, Service};
use sekai_router::agent::{
    Agent, AgentConfig, AgentError, AgentOutcome, CancelToken, ConversationContext, WorkspaceTool,
};
use sekai_router::control::CommandRequest;
use sekai_router::gateway::{CommandReceipt, GatewayError, WorkerGateway};
use sekai_router::http::StdHttpClient;
use sekai_router::llm::{ChatClient, ChatRequest, ChatResponse, LlmClient, LlmConfig, LlmError};
use sekai_router::tools::Policy;
use sekai_router::trace::TraceWriter;
use sekai_router::worker::WorkerInfo;
use serde::Serialize;

use crate::AgentHost;
use crate::approvals::Approvals;
use crate::plugins::{ExternalModel, Plugins, ScopeKey};
use crate::workspace_tools::WorkspaceFiles;

struct ToolCatalog {
    files: Arc<WorkspaceFiles>,
    read_tools: Vec<WorkspaceTool>,
}

impl Service for ToolCatalog {
    const NAME: &'static str = "sekai.workspace.tools";
}

struct ModelProvider(Box<dyn Fn() -> Chat + Send + Sync>);

#[derive(Clone, Serialize)]
pub(crate) struct BuiltinContribution {
    id: &'static str,
    slot: &'static str,
    title: &'static str,
    version: u32,
}

struct DesktopUi(Vec<BuiltinContribution>);

impl Service for DesktopUi {
    const NAME: &'static str = "sekai.desktop.ui";
}

impl Service for ModelProvider {
    const NAME: &'static str = "sekai.model";
}

struct Chat(Box<dyn ChatClient + Send>);

impl ChatClient for Chat {
    fn chat(&mut self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        self.0.chat(request)
    }
}

struct BuiltinService<S>(Arc<S>);

impl<S: Service> Plugin for BuiltinService<S> {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = ServicePublishError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Self::ApplyError> {
        let _publication = context.provide(self.0.clone())?;
        Ok(())
    }
}

async fn publish<S: Service>(ctx: &Context, service: S) -> Result<FiberHandle, BoxError> {
    let handle = ctx
        .spawn(PreparedPlugin::from_input(
            BuiltinService(Arc::new(service)),
            (),
        ))
        .await?;
    match handle.ready().await {
        Ok(FiberState::Active) => Ok(handle),
        state => {
            handle.dispose().await?;
            Err(io::Error::other(format!(
                "Cordis service {} did not activate: {state:?}",
                S::NAME
            ))
            .into())
        }
    }
}

impl AgentHost {
    pub(crate) async fn register_desktop_ui(&self) -> Result<FiberHandle, BoxError> {
        publish(
            &self.root,
            DesktopUi(vec![
                BuiltinContribution {
                    id: "compact",
                    slot: "workspace.layout",
                    title: "紧凑工作区",
                    version: 1,
                },
                BuiltinContribution {
                    id: "layout-picker",
                    slot: "toolbar",
                    title: "切换工作区布局",
                    version: 1,
                },
            ]),
        )
        .await
    }

    pub(crate) fn desktop_ui(&self, scope: ScopeKey) -> Vec<BuiltinContribution> {
        if scope.workspace.is_none() {
            return Vec::new();
        }
        self.root
            .try_service::<DesktopUi>()
            .map_or_else(|_| Vec::new(), |plugin| plugin.0.clone())
    }

    pub(crate) async fn open_workspace_with_model(
        &self,
        path: &Path,
        model: ExternalModel,
    ) -> Result<DesktopWorkspace, BoxError> {
        self.open_workspace_with_provider(
            path,
            ModelProvider(Box::new(move || Chat(Box::new(model.clone())))),
        )
        .await
    }

    pub async fn open_workspace(
        &self,
        path: &Path,
        config: LlmConfig,
    ) -> Result<DesktopWorkspace, BoxError> {
        let provider = ModelProvider(Box::new(move || {
            Chat(Box::new(LlmClient::new(
                Box::new(StdHttpClient::new()),
                config.clone(),
            )))
        }));
        self.open_workspace_with_provider(path, provider).await
    }

    async fn open_workspace_with_provider(
        &self,
        path: &Path,
        provider: ModelProvider,
    ) -> Result<DesktopWorkspace, BoxError> {
        let path = path.canonicalize()?;
        let files = Arc::new(WorkspaceFiles::open(&path)?);
        let read_tools = files.clone().tools();
        let ctx = self
            .root
            .with_child_scope()
            .with_isolated_service(ToolCatalog::NAME)
            .with_isolated_service(ModelProvider::NAME);
        let tool_plugin = publish(&ctx, ToolCatalog { files, read_tools }).await?;
        let model_plugin = match publish(&ctx, provider).await {
            Ok(plugin) => plugin,
            Err(error) => {
                tool_plugin.dispose().await?;
                return Err(error);
            }
        };
        Ok(DesktopWorkspace {
            ctx,
            path,
            tool_plugin,
            model_plugin,
        })
    }
}

#[must_use = "call close to release the workspace's plugin fibers"]
pub struct DesktopWorkspace {
    ctx: Context,
    path: PathBuf,
    tool_plugin: FiberHandle,
    model_plugin: FiberHandle,
}

#[derive(Default)]
pub(crate) struct RunTools {
    pub approvals: Option<(Arc<Approvals>, bool)>,
    pub plugins: Option<(Arc<Plugins>, ScopeKey, sekai_sdk::CallContext)>,
}

impl DesktopWorkspace {
    /// Run a turn synchronously. Call from a worker thread in an async frontend.
    pub fn run(
        &self,
        goal: &str,
        config: AgentConfig,
        history: Option<ConversationContext>,
        cancel: CancelToken,
    ) -> Result<AgentOutcome, AgentError> {
        self.run_console(goal, config, history, cancel, RunTools::default())
    }

    pub(crate) fn run_console(
        &self,
        goal: &str,
        config: AgentConfig,
        history: Option<ConversationContext>,
        cancel: CancelToken,
        run_tools: RunTools,
    ) -> Result<AgentOutcome, AgentError> {
        let provider = self
            .ctx
            .try_service::<ModelProvider>()
            .map_err(|error| AgentError::Llm(error.to_string()))?;
        let tools = self
            .ctx
            .try_service::<ToolCatalog>()
            .map_err(|error| AgentError::Gateway(error.to_string()))?;
        let mut catalog = tools.read_tools.clone();
        let plan_mode = run_tools
            .approvals
            .as_ref()
            .is_none_or(|(_, plan_mode)| *plan_mode);
        let observer = run_tools
            .approvals
            .as_ref()
            .map(|(approvals, _)| approvals.clone());
        if let Some((approvals, _)) = run_tools.approvals {
            let deadline = config
                .timeout_ms
                .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
            catalog.extend(approvals.tools(tools.files.clone(), self.path.clone(), deadline));
        }
        if let Some((plugins, scope, context)) = run_tools.plugins {
            catalog.extend(plugins.tools(scope, context.clone()));
            for tool in &mut catalog {
                let plugins = plugins.clone();
                let context = context.clone();
                *tool = tool.clone().with_observer(move |name| {
                    let mut context = context.clone();
                    context.call_id = crate::random_id().unwrap_or_default();
                    let name = name.to_owned();
                    plugins.publish(
                        scope,
                        sekai_sdk::Event::Tool {
                            context: context.clone(),
                            name: name.clone(),
                            status: "started".into(),
                        },
                    );
                    let plugins = plugins.clone();
                    Box::new(move |ok| {
                        plugins.publish(
                            scope,
                            sekai_sdk::Event::Tool {
                                context,
                                name,
                                status: if ok { "completed" } else { "failed" }.into(),
                            },
                        );
                    })
                });
            }
        }
        if let Some(observer) = observer {
            for tool in &mut catalog {
                let observer = observer.clone();
                *tool = tool.clone().with_observer(move |name| {
                    observer.observe(name, "started");
                    let name = name.to_owned();
                    let observer = observer.clone();
                    Box::new(move |ok| {
                        observer.observe(&name, if ok { "completed" } else { "failed" })
                    })
                });
            }
        }
        let mut agent = Agent::new(
            (provider.0)(),
            NoWorkers,
            Policy::default(),
            config,
            TraceWriter::disabled(),
        )
        .with_workspace_tools(catalog)
        .with_plan_mode(plan_mode)
        .with_cancel(cancel);
        if let Some(history) = history {
            agent = agent.with_conversation_context(history);
        }
        agent.run(goal)
    }

    pub async fn close(self) -> Result<(), BoxError> {
        let model = self.model_plugin.dispose().await;
        let tools = self.tool_plugin.dispose().await;
        model?;
        tools?;
        Ok(())
    }
}

struct NoWorkers;

impl WorkerGateway for NoWorkers {
    fn list_workers(&mut self) -> Vec<WorkerInfo> {
        Vec::new()
    }

    fn submit(&mut self, _: CommandRequest) -> Result<CommandReceipt, GatewayError> {
        Err(GatewayError::new(
            "worker_not_found",
            "no Worker is attached",
        ))
    }

    fn wait_ready(&mut self, _: u64) -> Result<(), GatewayError> {
        Err(GatewayError::new(
            "worker_not_found",
            "no Worker is attached",
        ))
    }

    fn is_ready(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sekai_router::agent::AgentStatus;
    use sekai_router::llm::{ToolCall, Usage};

    struct FakeModel(u8);

    impl ChatClient for FakeModel {
        fn chat(&mut self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
            let names: Vec<_> = request
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect();
            assert_eq!(names, ["read", "glob", "grep"]);
            let last = request.messages.last().unwrap().content.as_deref().unwrap();
            let mut response = ChatResponse {
                model: "fake".into(),
                content: None,
                reasoning_content: None,
                tool_calls: Vec::new(),
                finish_reason: None,
                usage: Usage::default(),
            };
            let (name, arguments) = match self.0 {
                0 => ("grep", r#"{"pattern":"answer","glob":"*.txt","limit":1}"#),
                1 => {
                    assert!(last.contains("notes.txt"));
                    assert!(last.contains(r#""truncated":true"#));
                    (
                        "read",
                        r#"{"path":"notes.txt","start_line":2,"end_line":2}"#,
                    )
                }
                2 => {
                    assert!(last.contains("answer: 42"));
                    assert!(!last.contains("secret line"));
                    response.content = Some("42".into());
                    return Ok(response);
                }
                _ => unreachable!(),
            };
            response.tool_calls.push(ToolCall {
                id: self.0.to_string(),
                name: name.into(),
                arguments: arguments.into(),
            });
            self.0 += 1;
            Ok(response)
        }
    }

    #[tokio::test]
    async fn workerless_turn_searches_then_reads_and_answers() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("notes.txt"),
            "secret line\nanswer: 42\nanswer: later",
        )
        .unwrap();
        let host = AgentHost::new();
        let workspace = host
            .open_workspace_with_provider(
                temp.path(),
                ModelProvider(Box::new(|| Chat(Box::new(FakeModel(0))))),
            )
            .await
            .unwrap();
        let agent_config = AgentConfig {
            model: "fake".into(),
            max_steps: Some(3),
            ddl_ms: 1000,
            timeout_ms: None,
            temperature: 0.0,
            max_tokens: 1024,
            context: Default::default(),
        };
        let result = workspace
            .run(
                "What is the answer?",
                agent_config,
                None,
                CancelToken::new(),
            )
            .unwrap();
        assert_eq!(result.status, AgentStatus::Completed);
        assert_eq!(result.final_text.as_deref(), Some("42"));
        assert_eq!(result.tool_calls.len(), 2);
        assert!(result.tool_calls.iter().all(|call| call.ok));
        workspace.close().await.unwrap();
    }
}
