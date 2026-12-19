use std::collections::HashMap;
use std::io::{self, Write as _};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::{Path as RoutePath, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cordis::BoxError;
use sekai_router::agent::{AgentConfig, CancelToken, ConversationContext};
use sekai_router::llm::LlmConfig;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::AgentHost;
use crate::approvals::{ApprovalView, Approvals};
use crate::console_events::ConsoleEvents;
use crate::desktop::RunTools;
use crate::migration::ImportedWorker;
use crate::plugins::{Install, Plugins, ScopeKey};
use crate::store::{self, Store};
use crate::workers::{self, Workers};

#[cfg(test)]
#[path = "console_tests.rs"]
mod tests;

const PAGE: &str = include_str!("../../../apps/sekai-console/sessions.html");
const CSS: &str = include_str!("../../../apps/sekai-console/style.css");
const SCRIPT: &str = include_str!("../../../apps/sekai-console/sessions.js");
const DEVICES: &str = include_str!("../../../apps/sekai-console/index.html");
const DEVICE_SCRIPT: &str = include_str!("../../../apps/sekai-console/app.js");
const DESKTOP_SCRIPT: &str = include_str!("../../../apps/sekai-console/desktop.js");
const PROFILE_SCRIPT: &str = include_str!("../../../apps/sekai-console/profile.js");
const VIRTUAL_LIST_SCRIPT: &str = include_str!("../../../apps/sekai-console/virtual-list.js");
const DESKTOP_PORT: u16 = 4174;

struct Console {
    host: AgentHost,
    store: Arc<Store>,
    workers: Workers,
    imported_worker: Option<ImportedWorker>,
    plugins: Arc<Plugins>,
    token: String,
    model: Option<(LlmConfig, AgentConfig)>,
    desktop_model: Mutex<Option<(LlmConfig, AgentConfig)>>,
    desktop_profile: Option<PathBuf>,
    active: Mutex<Active>,
    finished: Notify,
    changes: Arc<ConsoleEvents>,
}

#[derive(Default)]
struct Active {
    closed: bool,
    runs: HashMap<i64, ActiveRun>,
}

struct ActiveRun {
    scope: ScopeKey,
    writable: bool,
    cancel: CancelToken,
    approvals: Arc<Approvals>,
    text: Arc<Mutex<String>>,
}

pub async fn serve(data: &Path, model: Option<(LlmConfig, AgentConfig)>) -> Result<(), BoxError> {
    serve_inner(data, model, None, false).await
}

pub async fn serve_managed(
    data: &Path,
    model: Option<(LlmConfig, AgentConfig)>,
) -> Result<(), BoxError> {
    serve_inner(data, model, None, true).await
}

pub async fn serve_desktop(
    data: &Path,
    model: Option<(LlmConfig, AgentConfig)>,
    quick: bool,
) -> Result<(), BoxError> {
    serve_inner(data, model, Some(quick), false).await
}

async fn serve_inner(
    data: &Path,
    model: Option<(LlmConfig, AgentConfig)>,
    desktop: Option<bool>,
    managed: bool,
) -> Result<(), BoxError> {
    std::fs::create_dir_all(data)?;
    let store = Arc::new(Store::open(&data.join("sessions.sqlite3"))?);
    let absolute_data = data.canonicalize()?;
    let plugins = Arc::new(Plugins::open(&absolute_data.join("plugins"))?);
    let profile = std::path::absolute(data)?.join("desktop-browser");
    let token = crate::random_id()?;
    let imported_worker = store.imported_worker()?;
    let changes = Arc::new(ConsoleEvents::new(crate::random_id()?));
    let workers = Workers::new(model.as_ref(), store.clone(), changes.clone())?;
    let host = AgentHost::new();
    let layout = if managed {
        Some(host.register_desktop_ui().await?)
    } else {
        None
    };
    let state = Arc::new(Console {
        host,
        store,
        workers,
        imported_worker,
        plugins,
        token,
        model,
        desktop_model: Mutex::new(None),
        desktop_profile: (desktop.is_some() && cfg!(windows)).then(|| profile.clone()),
        active: Mutex::new(Active::default()),
        finished: Notify::new(),
        changes,
    });
    let port = if desktop.is_some() { DESKTOP_PORT } else { 0 };
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
    if let Some(quick) = desktop {
        crate::platform::open_window(
            &desktop_url(&state.token, quick, None, None),
            quick,
            &profile,
        )?;
        #[cfg(windows)]
        crate::platform::register_quick_window(
            desktop_url(&state.token, true, None, None),
            profile,
        );
    }
    let worker_events = tokio::spawn(watch_worker_events(state.clone()));
    let imported = state.clone();
    let auto_connect = tokio::spawn(async move {
        if let Some(config) = &imported.imported_worker
            && config.enabled
            && config.auto_connect
            && let Err(error) = imported.workers.start_imported(config).await
        {
            eprintln!("Unable to start imported Worker: {error}");
        }
    });
    if managed {
        let mut stdout = io::stdout().lock();
        writeln!(
            stdout,
            "{}",
            json!({
                "version": 1, "port": listener.local_addr()?.port(), "token": state.token
            })
        )?;
        stdout.flush()?;
    } else {
        println!("http://{}/#token={}", listener.local_addr()?, state.token);
    }
    let result = axum::serve(listener, app(state.clone()))
        .with_graceful_shutdown(async move {
            if managed {
                let (eof, closed) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
                    let _ = eof.send(());
                });
                tokio::select! {
                    _ = closed => {},
                    _ = tokio::signal::ctrl_c() => {},
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
            worker_events.abort();
            auto_connect.abort();
            state.shutdown().await;
            if let Some(layout) = layout
                && let Err(error) = layout.dispose().await
            {
                eprintln!("Unable to dispose desktop layout: {error}");
            }
        })
        .await;
    result?;
    Ok(())
}

fn app(state: Arc<Console>) -> Router {
    let api = Router::new()
        .route("/workspaces", get(workspaces).post(add_workspace))
        .route("/workspaces/pick", post(pick_workspace))
        .route("/workspaces/{id}/relocate", post(relocate_workspace))
        .route("/workspaces/{id}/file", get(preview_file).post(open_file))
        .route("/settings/model", get(model_status).post(set_model))
        .route("/desktop/window", post(open_desktop_window))
        .route("/runs", get(recent_runs))
        .route("/host-events", get(host_events))
        .route("/workspaces/{id}/close", post(close_workspace))
        .route("/workspaces/{id}/sessions", get(sessions).post(add_session))
        .route("/sessions/{id}", get(snapshot))
        .route("/sessions/{id}/requests", get(registered_run))
        .route("/sessions/{id}/rename", post(rename_session))
        .route("/runs/{id}/evidence", get(run_evidence))
        .route("/sessions/{id}/close", post(close_session))
        .route("/sessions/{id}/events", get(events))
        .route("/sessions/{id}/runs", post(start))
        .route("/runs/{id}/cancel", post(cancel))
        .route("/runs/{id}/text", get(run_text))
        .route("/state", get(worker_state))
        .route("/local/start", post(start_worker))
        .route("/local/imported", post(start_imported_worker))
        .route("/local/stop", post(stop_worker))
        .route("/inspect", post(inspect_worker))
        .route(
            "/device-tasks",
            get(recent_device_tasks).post(start_device_task),
        )
        .route("/plugins", get(list_plugins).post(install_plugin))
        .route("/plugin-changes", get(plugin_changes))
        .route("/plugins/{id}", post(change_plugin))
        .route("/plugins/{id}/panels/{panel}", post(plugin_panel_action))
        .route("/desktop-ui/{id}/view/{entry}", get(desktop_view))
        .route("/desktop-extensions", get(desktop_extensions))
        .route("/desktop-ui/{id}/asset", get(desktop_asset))
        .route("/desktop-ui/{id}/action/{panel}", post(desktop_action))
        .route(
            "/device-tasks/{id}",
            get(device_task).post(cancel_device_task),
        )
        .route(
            "/runs/{id}/approval",
            get(pending_approval).post(decide_approval),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            publish_mutation,
        ))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate));
    Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/devices", get(|| async { Html(DEVICES) }))
        .route("/desktop.js", get(|| async { javascript(DESKTOP_SCRIPT) }))
        .route("/profile.js", get(|| async { javascript(PROFILE_SCRIPT) }))
        .route(
            "/virtual-list.js",
            get(|| async { javascript(VIRTUAL_LIST_SCRIPT) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    DEVICE_SCRIPT,
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], CSS) }),
        )
        .route(
            "/sessions.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    SCRIPT,
                )
            }),
        )
        .nest("/api", api)
        .with_state(state)
        .layer(middleware::from_fn(response_headers))
}

fn javascript(script: &'static str) -> ([(header::HeaderName, &'static str); 1], &'static str) {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        script,
    )
}

async fn response_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"
            .parse()
            .unwrap(),
    );
    response
}

async fn authenticate(State(state): State<Arc<Console>>, request: Request, next: Next) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if token != Some(state.token.as_str()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}

async fn host_events(
    State(state): State<Arc<Console>>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    state.changes.clone().stream(
        headers
            .get("last-event-id")
            .and_then(|value| value.to_str().ok()),
    )
}

async fn publish_mutation(
    State(state): State<Arc<Console>>,
    request: Request,
    next: Next,
) -> Response {
    let kind = if request.method() == axum::http::Method::POST {
        let path = request.uri().path();
        if path.starts_with("/plugins") {
            Some("plugins")
        } else if path.starts_with("/local/") {
            Some("devices")
        } else if path.starts_with("/device-tasks") {
            Some("device-tasks")
        } else if path.starts_with("/workspaces")
            || path.ends_with("/rename")
            || path.ends_with("/close")
        {
            Some("selection")
        } else if path == "/settings/model" {
            Some("model")
        } else {
            None
        }
    } else {
        None
    };
    let response = next.run(request).await;
    if let Some(kind) = kind
        && response.status().is_success()
    {
        state.changes.publish(kind, None);
    }
    response
}

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(ErrorBody { error: self.1 })).into_response()
    }
}

#[derive(serde::Serialize)]
struct ErrorBody {
    error: String,
}

impl From<rusqlite::Error> for ApiError {
    fn from(error: rusqlite::Error) -> Self {
        eprintln!("Session store: {error}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "无法访问会话存储".into())
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

async fn workspaces(State(state): State<Arc<Console>>) -> ApiResult<Vec<store::Workspace>> {
    Ok(Json(state.store.workspaces()?))
}

#[derive(Deserialize)]
struct WorkspaceInput {
    path: PathBuf,
}

fn workspace_path(path: &Path) -> Result<PathBuf, ApiError> {
    if !path.is_absolute() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "请输入工作区的绝对路径".into(),
        ));
    }
    path.canonicalize()
        .ok()
        .filter(|path| path.is_dir() && path.to_str().is_some())
        .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "工作区必须是可访问的目录".into()))
}

async fn add_workspace(
    State(state): State<Arc<Console>>,
    Json(input): Json<WorkspaceInput>,
) -> ApiResult<store::Workspace> {
    let path = workspace_path(&input.path)?;
    Ok(Json(state.store.add_workspace(path.to_str().unwrap())?))
}

async fn pick_workspace() -> ApiResult<Option<String>> {
    tokio::task::spawn_blocking(crate::platform::pick_folder)
        .await
        .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
        .map(Json)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error.to_string()))
}

async fn relocate_workspace(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
    Json(input): Json<WorkspaceInput>,
) -> ApiResult<Value> {
    let path = workspace_path(&input.path)?;
    let active = state.active.lock().unwrap();
    if active
        .runs
        .values()
        .any(|run| run.scope.workspace == Some(id))
    {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "请先结束这个工作区中的运行".into(),
        ));
    }
    let path = path.to_str().unwrap();
    if state
        .store
        .workspaces()?
        .iter()
        .any(|item| item.id != id && item.path == path)
    {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "该目录已登记为其他工作区".into(),
        ));
    }
    if !state.store.relocate_workspace(id, path)? {
        return Err(ApiError(StatusCode::NOT_FOUND, "工作区不存在".into()));
    }
    Ok(Json(json!({ "path": path })))
}

fn workspace_file(store: &Store, id: i64, path: &Path) -> Result<(PathBuf, PathBuf), ApiError> {
    use std::path::Component;
    if path.as_os_str().is_empty()
        || path.components().any(|part| {
            !matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(".git")
            && !(cfg!(windows) && name.to_string_lossy().contains(':')))
        })
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "请选择工作区中的文件".into(),
        ));
    }
    let workspace = store
        .workspaces()?
        .into_iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "工作区不存在".into()))?;
    let root = workspace_path(Path::new(&workspace.path))?;
    let target = root
        .join(path)
        .canonicalize()
        .ok()
        .filter(|target| target.starts_with(&root) && target.is_file())
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "工作区文件已移动、删除或不可访问".into(),
            )
        })?;
    Ok((root, target))
}

async fn preview_file(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
    Query(input): Query<WorkspaceInput>,
) -> ApiResult<Value> {
    let (root, target) = workspace_file(&state.store, id, &input.path)?;
    let relative = target.strip_prefix(&root).unwrap();
    let files = crate::workspace_tools::WorkspaceFiles::open(&root)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error.to_string()))?;
    let text = files.read_text(relative).map_err(|_| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "只能预览 1 MiB 以内的 UTF-8 文件".into(),
        )
    })?;
    Ok(Json(json!({ "text": text })))
}

async fn open_file(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
    Json(input): Json<WorkspaceInput>,
) -> ApiResult<Value> {
    let (_, target) = workspace_file(&state.store, id, &input.path)?;
    crate::platform::reveal_file(&target)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error.to_string()))?;
    Ok(Json(json!({ "opened": true })))
}

async fn model_status(State(state): State<Arc<Console>>) -> Json<Value> {
    let local = state.desktop_model.lock().unwrap();
    let model = local.as_ref().or(state.model.as_ref());
    Json(
        json!({ "configured": model.is_some(), "provider": model.map(|(model, _)| model.base_url.as_str()), "desktopWindow": state.desktop_profile.is_some() }),
    )
}

fn desktop_url(token: &str, quick: bool, workspace: Option<i64>, session: Option<i64>) -> String {
    let mut url = format!("http://127.0.0.1:{DESKTOP_PORT}/?quick={}", u8::from(quick));
    if let Some(id) = workspace {
        url.push_str(&format!("&workspace={id}"));
    }
    if let Some(id) = session {
        url.push_str(&format!("&session={id}"));
    }
    url.push_str("#token=");
    url.push_str(token);
    url
}

#[derive(Deserialize)]
struct DesktopWindowInput {
    quick: bool,
    workspace: Option<i64>,
    session: Option<i64>,
}

async fn open_desktop_window(
    State(state): State<Arc<Console>>,
    Json(input): Json<DesktopWindowInput>,
) -> ApiResult<Value> {
    let profile = state
        .desktop_profile
        .as_ref()
        .ok_or_else(|| ApiError(StatusCode::CONFLICT, "当前宿主使用浏览器窗口".into()))?;
    let url = desktop_url(&state.token, input.quick, input.workspace, input.session);
    crate::platform::open_window(&url, input.quick, profile)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error.to_string()))?;
    Ok(Json(json!({ "opened": true })))
}

#[derive(Deserialize)]
struct ModelInput {
    key: String,
}

async fn set_model(
    State(state): State<Arc<Console>>,
    Json(input): Json<ModelInput>,
) -> ApiResult<Value> {
    let key = input.key.trim();
    if key.is_empty() || key.len() > 512 || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "请输入有效的 API Key".into(),
        ));
    }
    let config = sekai_router::config::Config::from_env()
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error.to_string()))?;
    let mut model = LlmConfig::new(config.base_url.clone(), config.model.clone(), key);
    model.api = config.api;
    model.timeout = std::time::Duration::from_millis(config.http_timeout_ms);
    model.reasoning_effort = config.reasoning_effort.clone();
    let options = AgentConfig {
        model: config.model.clone(),
        max_steps: Some(
            config
                .max_steps
                .unwrap_or(sekai_router::config::DEFAULT_MAX_STEPS),
        ),
        ddl_ms: config.ddl_ms,
        timeout_ms: config.timeout_ms,
        temperature: 0.0,
        max_tokens: 4096,
        context: config.context_policy(),
    };
    *state.desktop_model.lock().unwrap() = Some((model, options));
    Ok(Json(
        json!({ "configured": true, "provider": config.base_url, "desktopWindow": state.desktop_profile.is_some() }),
    ))
}

async fn sessions(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
) -> ApiResult<Vec<store::Session>> {
    Ok(Json(state.store.sessions(id)?))
}

#[derive(Deserialize)]
struct SessionInput {
    title: String,
}

async fn add_session(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
    Json(input): Json<SessionInput>,
) -> ApiResult<store::Session> {
    let title = input.title.trim();
    if title.is_empty() || title.chars().count() > 120 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "会话名称须包含 1–120 个字符".into(),
        ));
    }
    state
        .store
        .add_session(id, title.into())?
        .map(Json)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "工作区不存在".into()))
}

async fn snapshot(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
) -> ApiResult<store::Snapshot> {
    state
        .store
        .snapshot(id)?
        .map(Json)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "会话不存在".into()))
}

async fn rename_session(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
    Json(input): Json<SessionInput>,
) -> ApiResult<Value> {
    let title = input.title.trim();
    if title.is_empty() || title.chars().count() > 120 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "会话名称须包含 1–120 个字符".into(),
        ));
    }
    if !state.store.rename_session(id, title)? {
        return Err(ApiError(StatusCode::NOT_FOUND, "会话不存在".into()));
    }
    Ok(Json(json!({ "title": title })))
}

#[derive(Deserialize)]
struct RecentLimit {
    limit: Option<u32>,
}

impl RecentLimit {
    fn limit(&self) -> u32 {
        self.limit.unwrap_or(100).clamp(1, 1000)
    }
}

async fn recent_runs(
    State(state): State<Arc<Console>>,
    Query(query): Query<RecentLimit>,
) -> ApiResult<Value> {
    let runs = state.store.recent_runs(query.limit())?;
    let active = state.active.lock().unwrap();
    Ok(Json(Value::Array(runs.into_iter().map(|run| json!({
        "waiting": active.runs.get(&run.id).is_some_and(|run| run.approvals.current().is_some()),
        "run": run,
    })).collect())))
}

async fn run_evidence(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
) -> ApiResult<Vec<store::Evidence>> {
    Ok(Json(state.store.evidence(id)?))
}

#[derive(Deserialize)]
struct RunRequest {
    id: String,
}

async fn registered_run(
    State(state): State<Arc<Console>>,
    RoutePath(session): RoutePath<i64>,
    Query(query): Query<RunRequest>,
) -> ApiResult<Option<store::Run>> {
    Ok(Json(state.store.registered_run(session, &query.id)?))
}

#[derive(Deserialize)]
struct EventCursor {
    #[serde(default)]
    after: i64,
}

async fn events(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
    Query(cursor): Query<EventCursor>,
) -> ApiResult<store::Events> {
    Ok(Json(state.store.events(id, cursor.after)?))
}

#[derive(Deserialize)]
struct RunInput {
    request_id: String,
    prompt: String,
    #[serde(default)]
    allow_changes: bool,
    model: Option<PluginModel>,
}

#[derive(Deserialize)]
struct PluginModel {
    plugin: String,
    model: String,
}

async fn start(
    State(state): State<Arc<Console>>,
    RoutePath(session): RoutePath<i64>,
    Json(input): Json<RunInput>,
) -> ApiResult<store::Run> {
    if input.request_id.is_empty()
        || input.request_id.len() > 128
        || input.prompt.trim().is_empty()
        || input.prompt.len() > 16 * 1024
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "请输入有效的任务（最多 16 KiB）".into(),
        ));
    }
    let mut active = state.active.lock().unwrap();
    if active.closed {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "宿主正在关闭".into(),
        ));
    }
    if let Some(run) = state.store.registered_run(session, &input.request_id)? {
        return Ok(Json(run));
    }
    let model = state
        .desktop_model
        .lock()
        .unwrap()
        .clone()
        .or_else(|| state.model.clone());
    if input.model.is_none() && model.is_none() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "请选择插件模型或在启动前配置 API key（SEKAI_LLM_API_KEY 或提供方 API key）".into(),
        ));
    }
    if input.allow_changes {
        let target = state.store.session(session)?.map(|item| item.workspace_id);
        if let Some((id, _)) = active
            .runs
            .iter()
            .find(|(_, run)| run.writable && run.scope.workspace == target)
        {
            return Err(ApiError(
                StatusCode::CONFLICT,
                format!("本机工作区已有写入任务 #{id}，可在运行记录中查看或取消"),
            ));
        }
    }
    let (run, path, workspace_id, history) =
        match state
            .store
            .start(session, &input.request_id, &input.prompt)?
        {
            Some(store::Start::Existing(run)) => return Ok(Json(run)),
            Some(store::Start::Running) => {
                return Err(ApiError(
                    StatusCode::CONFLICT,
                    "此会话已有运行中的任务".into(),
                ));
            }
            Some(store::Start::Created {
                run,
                path,
                workspace_id,
                history,
            }) => (run, path, workspace_id, history),
            None => return Err(ApiError(StatusCode::NOT_FOUND, "会话不存在".into())),
        };
    let id = run.id;
    let cancel = CancelToken::new();
    let approvals = Arc::new(Approvals::new(
        state.store.clone(),
        id,
        session,
        state.changes.clone(),
    ));
    let text = Arc::new(Mutex::new(String::new()));
    let scope = ScopeKey {
        workspace: Some(workspace_id),
        session: Some(session),
    };
    active.runs.insert(
        id,
        ActiveRun {
            scope,
            writable: input.allow_changes,
            cancel: cancel.clone(),
            approvals: approvals.clone(),
            text: text.clone(),
        },
    );
    state.changes.publish("runs", Some(session));
    let state = state.clone();
    tokio::spawn(async move {
        let timeout_ms = model
            .as_ref()
            .and_then(|(_, config)| config.timeout_ms)
            .or_else(|| sekai_router::config::Config::from_env().ok()?.timeout_ms);
        let context = sekai_sdk::CallContext {
            workspace_id: workspace_id.to_string(),
            run_id: id.to_string(),
            call_id: String::new(),
            timeout_ms: timeout_ms.unwrap_or(30_000).min(30_000),
        };
        let worker_state = state.clone();
        let worker_cancel = cancel.clone();
        let run_context = context.clone();
        let result = tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Handle::current();
            worker_state.plugins.publish(
                scope,
                sekai_sdk::Event::Run {
                    context: run_context.clone(),
                    status: "running".into(),
                },
            );
            let (workspace, config) = if let Some(selected) = input.model {
                let changes = worker_state.changes.clone();
                let plugin_model = worker_state.plugins.model(
                    &selected.plugin,
                    &selected.model,
                    scope,
                    run_context.clone(),
                    worker_cancel.clone(),
                    Arc::new(move |delta| {
                        let mut current = text.lock().unwrap();
                        if current.len() + delta.len() <= 1024 * 1024 {
                            current.push_str(delta);
                            changes.publish("text", Some(session));
                        }
                    }),
                )?;
                let mut config = model
                    .as_ref()
                    .map(|(_, config)| config.clone())
                    .unwrap_or_else(|| AgentConfig {
                        model: selected.model.clone(),
                        max_steps: Some(sekai_router::config::DEFAULT_MAX_STEPS),
                        ddl_ms: 30_000,
                        timeout_ms: timeout_ms.or(Some(120_000)),
                        temperature: 0.0,
                        max_tokens: 4096,
                        context: Default::default(),
                    });
                config.model = selected.model;
                (
                    runtime.block_on(
                        worker_state
                            .host
                            .open_workspace_with_model(&path, plugin_model),
                    )?,
                    config,
                )
            } else {
                let (model, config) = model.expect("default model checked");
                (
                    runtime.block_on(worker_state.host.open_workspace(&path, model))?,
                    config,
                )
            };
            let history = ConversationContext {
                turns: history,
                ..Default::default()
            };
            let outcome = workspace.run_console(
                &input.prompt,
                config,
                Some(history),
                worker_cancel,
                RunTools {
                    approvals: Some((approvals, !input.allow_changes)),
                    plugins: Some((worker_state.plugins.clone(), scope, run_context)),
                },
            );
            runtime.block_on(workspace.close())?;
            let outcome = outcome?;
            outcome
                .final_text
                .ok_or_else(|| io::Error::other(format!("运行结束（{:?}）", outcome.status)).into())
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|outcome: Result<String, BoxError>| outcome.map_err(|error| error.to_string()));
        let status = if cancel.is_cancelled() {
            "cancelled"
        } else if result.is_ok() {
            "completed"
        } else {
            "failed"
        };
        let plugins = state.plugins.clone();
        let publish = tokio::task::spawn_blocking(move || {
            plugins.publish(
                scope,
                sekai_sdk::Event::Run {
                    context,
                    status: status.into(),
                },
            );
        });
        let _ = publish.await;
        let mut active = state.active.lock().unwrap();
        if let Err(error) = state
            .store
            .finish(session, id, cancel.is_cancelled(), result)
        {
            eprintln!("Unable to record run {id}: {error}");
        }
        active.runs.remove(&id);
        state.changes.publish("runs", Some(session));
        state.finished.notify_one();
    });
    Ok(Json(run))
}

async fn run_text(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
) -> Json<String> {
    Json(
        state
            .active
            .lock()
            .unwrap()
            .runs
            .get(&id)
            .map(|run| run.text.lock().unwrap().clone())
            .unwrap_or_default(),
    )
}

async fn cancel(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
) -> Result<StatusCode, ApiError> {
    let active = state.active.lock().unwrap();
    if let Some(run) = active.runs.get(&id) {
        state.store.request_cancel(id)?;
        run.cancel.cancel();
        state.changes.publish("runs", run.scope.session);
        Ok(StatusCode::ACCEPTED)
    } else {
        Err(ApiError(StatusCode::NOT_FOUND, "运行已结束或不存在".into()))
    }
}

async fn pending_approval(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
) -> Json<Option<ApprovalView>> {
    Json(
        state
            .active
            .lock()
            .unwrap()
            .runs
            .get(&id)
            .and_then(|run| run.approvals.current()),
    )
}

#[derive(Deserialize)]
struct Decision {
    id: String,
    approved: bool,
}

async fn decide_approval(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
    Json(decision): Json<Decision>,
) -> StatusCode {
    let active = state.active.lock().unwrap();
    if active.runs.get(&id).is_some_and(|run| {
        !run.cancel.is_cancelled() && run.approvals.decide(&decision.id, decision.approved)
    }) {
        StatusCode::ACCEPTED
    } else {
        StatusCode::CONFLICT
    }
}

impl Console {
    async fn shutdown(&self) {
        self.changes.close();
        {
            let mut active = self.active.lock().unwrap();
            active.closed = true;
            for run in active.runs.values() {
                run.cancel.cancel();
            }
        }
        self.workers.close().await;
        loop {
            let finished = self.finished.notified();
            if self.active.lock().unwrap().runs.is_empty() {
                break;
            }
            finished.await;
        }
    }
}

use serde_json::{Value, json};

async fn watch_worker_events(state: Arc<Console>) {
    let mut previous: HashMap<String, u64> = HashMap::new();
    let mut timer = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        timer.tick().await;
        let current = state.workers.online();
        let mut changed = Vec::new();
        for (id, boot) in &current {
            if previous.get(id) != Some(boot) {
                changed.push(sekai_sdk::Event::Worker {
                    id: id.clone(),
                    online: true,
                });
            }
        }
        for id in previous.keys() {
            if !current.contains_key(id) {
                changed.push(sekai_sdk::Event::Worker {
                    id: id.clone(),
                    online: false,
                });
            }
        }
        if !changed.is_empty() {
            state.changes.publish("devices", None);
        }
        let plugins = state.plugins.clone();
        let changes = state.changes.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if plugins.refresh() {
                changes.publish("plugin-health", None);
            }
            for event in changed {
                plugins.publish(ScopeKey::default(), event);
            }
        })
        .await;
        previous = current;
    }
}

#[derive(Deserialize, Default)]
struct PluginScope {
    workspace_id: Option<i64>,
    session_id: Option<i64>,
}

fn plugin_scope(store: &Store, selection: PluginScope) -> Result<ScopeKey, ApiError> {
    let workspace = if let Some(session) = selection.session_id {
        let session = store
            .session(session)?
            .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "会话不存在".into()))?;
        if selection
            .workspace_id
            .is_some_and(|workspace| workspace != session.workspace_id)
        {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                "会话不在指定工作区".into(),
            ));
        }
        Some(session.workspace_id)
    } else {
        selection.workspace_id
    };
    if let Some(id) = workspace
        && !store
            .workspaces()?
            .iter()
            .any(|workspace| workspace.id == id)
    {
        return Err(ApiError(StatusCode::NOT_FOUND, "工作区不存在".into()));
    }
    Ok(ScopeKey {
        workspace,
        session: selection.session_id,
    })
}

async fn list_plugins(
    State(state): State<Arc<Console>>,
    Query(selection): Query<PluginScope>,
) -> ApiResult<Value> {
    let key = plugin_scope(&state.store, selection)?;
    plugin_op(move || Ok(state.plugins.list(key))).await
}

async fn close_workspace(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
) -> ApiResult<Value> {
    let key = plugin_scope(
        &state.store,
        PluginScope {
            workspace_id: Some(id),
            session_id: None,
        },
    )?;
    close_plugin_scope(state, key).await
}

async fn close_session(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<i64>,
) -> ApiResult<Value> {
    let key = plugin_scope(
        &state.store,
        PluginScope {
            workspace_id: None,
            session_id: Some(id),
        },
    )?;
    close_plugin_scope(state, key).await
}

async fn close_plugin_scope(state: Arc<Console>, key: ScopeKey) -> ApiResult<Value> {
    plugin_op(move || {
        let active = state.active.lock().unwrap();
        if active.runs.values().any(|run| {
            run.scope.workspace == key.workspace && (key.session.is_none() || run.scope == key)
        }) {
            return Err(io::Error::other("请等待当前任务结束或取消后再关闭"));
        }
        state.plugins.close_scope(key);
        Ok(json!({ "closed": true }))
    })
    .await
}

async fn install_plugin(
    State(state): State<Arc<Console>>,
    Json(input): Json<Install>,
) -> ApiResult<Value> {
    plugin_op(move || {
        let target = input.manifest.to_string_lossy().into_owned();
        let grants = serde_json::to_string(&input.grants).map_err(io::Error::other)?;
        state.plugins.install(input)?;
        log_plugin_change(&state.store, "install", &target, &grants);
        Ok(state.plugins.list(ScopeKey::default()))
    })
    .await
}

#[derive(Deserialize)]
struct PluginAction {
    action: String,
}

async fn change_plugin(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<String>,
    Json(input): Json<PluginAction>,
) -> ApiResult<Value> {
    plugin_op(move || {
        state.plugins.change(&id, &input.action)?;
        log_plugin_change(&state.store, &input.action, &id, "[]");
        Ok(state.plugins.list(ScopeKey::default()))
    })
    .await
}

fn log_plugin_change(store: &Store, action: &str, target: &str, grants: &str) {
    if let Err(error) = store.record_plugin_change(action, target, grants) {
        eprintln!("Unable to record plugin change: {error}");
    }
}

async fn plugin_changes(State(state): State<Arc<Console>>) -> ApiResult<Vec<store::Evidence>> {
    Ok(Json(state.store.plugin_changes()?))
}

#[derive(Deserialize)]
struct PanelAction {
    action: usize,
    #[serde(flatten)]
    scope: PluginScope,
}

async fn plugin_panel_action(
    State(state): State<Arc<Console>>,
    RoutePath((id, panel)): RoutePath<(String, String)>,
    Json(action): Json<PanelAction>,
) -> ApiResult<Value> {
    let scope = plugin_scope(&state.store, action.scope)?;
    plugin_op(move || state.plugins.panel(&id, &panel, action.action, scope)).await
}

async fn plugin_op(op: impl FnOnce() -> io::Result<Value> + Send + 'static) -> ApiResult<Value> {
    run_plugin_op(op).await.map(Json)
}

async fn desktop_view(
    State(state): State<Arc<Console>>,
    RoutePath((id, entry)): RoutePath<(String, String)>,
    Query(selection): Query<PluginScope>,
) -> ApiResult<Value> {
    let key = plugin_scope(&state.store, selection)?;
    plugin_op(move || state.plugins.desktop_view(&id, &entry, key)).await
}

async fn desktop_extensions(
    State(state): State<Arc<Console>>,
    Query(selection): Query<PluginScope>,
) -> ApiResult<Vec<crate::desktop::BuiltinContribution>> {
    Ok(Json(
        state
            .host
            .desktop_ui(plugin_scope(&state.store, selection)?),
    ))
}

#[derive(Deserialize)]
struct DesktopAsset {
    generation: String,
    path: PathBuf,
    workspace_id: Option<i64>,
    session_id: Option<i64>,
}

async fn desktop_asset(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<String>,
    Query(asset): Query<DesktopAsset>,
) -> Result<Vec<u8>, ApiError> {
    let key = plugin_scope(
        &state.store,
        PluginScope {
            workspace_id: asset.workspace_id,
            session_id: asset.session_id,
        },
    )?;
    run_plugin_op(move || {
        state
            .plugins
            .desktop_asset(&id, &asset.generation, &asset.path, key)
    })
    .await
}

#[derive(Deserialize)]
struct DesktopAction {
    generation: String,
    action: usize,
    #[serde(flatten)]
    scope: PluginScope,
}

async fn desktop_action(
    State(state): State<Arc<Console>>,
    RoutePath((id, panel)): RoutePath<(String, String)>,
    Json(action): Json<DesktopAction>,
) -> ApiResult<Value> {
    let key = plugin_scope(&state.store, action.scope)?;
    plugin_op(move || {
        state
            .plugins
            .desktop_action(&id, &action.generation, &panel, action.action, key)
    })
    .await
}

async fn run_plugin_op<T: Send + 'static>(
    op: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
        .map_err(|error| {
            ApiError(
                match error.kind() {
                    io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
                    io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
                    io::ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
                    _ => StatusCode::CONFLICT,
                },
                error.to_string(),
            )
        })
}

async fn worker_state(State(state): State<Arc<Console>>) -> Json<Value> {
    let mut devices = state.workers.state().await;
    if let Some(config) = &state.imported_worker {
        devices["importedWorker"] = json!({ "id": config.id, "enabled": config.enabled });
    }
    Json(devices)
}

async fn start_worker(State(state): State<Arc<Console>>) -> ApiResult<Value> {
    let id = state.workers.start().await.map_err(worker_error)?;
    Ok(Json(json!({ "id": id })))
}

async fn start_imported_worker(State(state): State<Arc<Console>>) -> ApiResult<Value> {
    let config = state
        .imported_worker
        .as_ref()
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "没有已导入的 Worker 配置".into()))?;
    let id = state
        .workers
        .start_imported(config)
        .await
        .map_err(worker_error)?;
    Ok(Json(json!({ "id": id })))
}

#[derive(Deserialize)]
struct WorkerId {
    id: String,
}

async fn stop_worker(
    State(state): State<Arc<Console>>,
    Json(input): Json<WorkerId>,
) -> ApiResult<Value> {
    if !state.workers.stop(&input.id).await {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "设备未由当前宿主管理".into(),
        ));
    }
    Ok(Json(json!({ "id": input.id })))
}

async fn inspect_worker(
    State(state): State<Arc<Console>>,
    Json(input): Json<workers::Target>,
) -> ApiResult<Value> {
    device_op(move || state.workers.inspect(input)).await
}

async fn start_device_task(
    State(state): State<Arc<Console>>,
    Json(input): Json<workers::TaskInput>,
) -> ApiResult<Value> {
    device_op(move || state.workers.start_task(input)).await
}

async fn recent_device_tasks(
    State(state): State<Arc<Console>>,
    Query(query): Query<RecentLimit>,
) -> ApiResult<Value> {
    Ok(Json(json!(state.store.recent_device_tasks(query.limit())?)))
}

async fn device_task(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<String>,
) -> ApiResult<Value> {
    state
        .store
        .device_task(&id)?
        .map(|task| Json(json!(task)))
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "设备任务不存在".into()))
}

async fn cancel_device_task(
    State(state): State<Arc<Console>>,
    RoutePath(id): RoutePath<String>,
) -> ApiResult<Value> {
    device_op(move || state.workers.cancel(&id)).await
}

async fn device_op(
    op: impl FnOnce() -> Result<Value, BoxError> + Send + 'static,
) -> ApiResult<Value> {
    let value = tokio::task::spawn_blocking(op)
        .await
        .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
        .map_err(worker_error)?;
    Ok(Json(value))
}

fn worker_error(error: BoxError) -> ApiError {
    ApiError(StatusCode::CONFLICT, error.to_string())
}
