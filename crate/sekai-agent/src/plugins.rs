use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError, mpsc};
use std::time::{Duration, Instant};

use sekai_router::agent::{CancelToken, WorkspaceTool};
use sekai_router::json::Json;
use sekai_router::llm::{self, ChatClient, ChatRequest, ChatResponse, LlmError, ToolDef};
use sekai_sdk::protocol::{IPC_VERSION, Request, Response, ServiceCall, read_line, write_line};
use sekai_sdk::{
    CallContext, Manifest, Permission, PluginContext, PluginError, Registration, Scope,
    ServiceSpec, ToolResult,
};
use sekai_worker::capability::ManagedChild;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const CALL_LIMIT: Duration = Duration::from_secs(30);
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(3);
const DRAIN_LIMIT: Duration = Duration::from_millis(500);
const WAITING: &str = "waiting for required services";
type TextSink = Arc<dyn Fn(&str) + Send + Sync>;
type ServiceHandler<'a> = dyn FnMut(ServiceCall, Instant) -> Result<ToolResult, PluginError> + 'a;

pub(crate) struct Plugins {
    root: PathBuf,
    state: Mutex<BTreeMap<String, Entry>>,
    scopes: Mutex<BTreeMap<ScopeKey, BTreeMap<String, Entry>>>,
}

#[derive(Clone, Copy, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct ScopeKey {
    pub workspace: Option<i64>,
    pub session: Option<i64>,
}

impl ScopeKey {
    fn kind(self) -> Scope {
        match (self.workspace, self.session) {
            (_, Some(_)) => Scope::Session,
            (Some(_), None) => Scope::Workspace,
            _ => Scope::Application,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Settings {
    manifest: Manifest,
    executable: PathBuf,
    enabled: bool,
    grants: Vec<Permission>,
    #[serde(default)]
    config: Option<Value>,
    #[serde(default)]
    workspaces: BTreeMap<i64, WorkspaceConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    desktop_resources: Option<PathBuf>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct WorkspaceConfig {
    config: Option<Value>,
    grants: Option<Vec<Permission>>,
}

impl Settings {
    fn has_workspace_override(&self, key: ScopeKey) -> bool {
        self.manifest.scope == Scope::Application
            && key
                .workspace
                .is_some_and(|id| self.workspaces.contains_key(&id))
    }

    fn matches_scope(&self, key: ScopeKey) -> bool {
        self.manifest.scope == key.kind()
            || (key.kind() == Scope::Workspace && self.has_workspace_override(key))
    }

    fn effective(&self, key: ScopeKey) -> io::Result<(Value, Vec<Permission>)> {
        let mut config = self.manifest.config.clone();
        let mut grants = self.grants.clone();
        if let Some(user) = &self.config {
            merge_config(&mut config, user)?;
        }
        if let Some(workspace) = key.workspace.and_then(|id| self.workspaces.get(&id)) {
            if let Some(values) = &workspace.config {
                merge_config(&mut config, values)?;
            }
            if let Some(restricted) = &workspace.grants {
                if restricted.iter().any(|grant| !grants.contains(grant)) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "workspace cannot expand plugin grants",
                    ));
                }
                grants = restricted.clone();
            }
        }
        sekai_sdk::validate_config(&self.manifest.config_schema, &config)?;
        Ok((config, grants))
    }
}

fn merge_config(defaults: &mut Value, overrides: &Value) -> io::Result<()> {
    let values = overrides
        .as_object()
        .ok_or_else(|| io::Error::other("plugin configuration must be an object"))?;
    let defaults = defaults
        .as_object_mut()
        .expect("manifest configuration is an object");
    for (key, value) in values {
        if let Some(previous) = defaults.get_mut(key)
            && previous.is_object()
            && value.is_object()
        {
            merge_config(previous, value)?;
        } else {
            defaults.insert(key.clone(), value.clone());
        }
    }
    Ok(())
}

struct Entry {
    settings: Settings,
    instance: Option<Arc<Instance>>,
    error: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Install {
    pub manifest: PathBuf,
    pub trusted: bool,
    pub grants: Vec<Permission>,
    pub config: Option<Value>,
    #[serde(default)]
    pub workspaces: BTreeMap<i64, WorkspaceConfig>,
}

struct Instance {
    generation: String,
    registration: Registration,
    transport: Mutex<Option<Transport>>,
    error: Mutex<Option<String>>,
    events: Option<mpsc::SyncSender<Request>>,
    accepting: AtomicBool,
    service_access: bool,
}

#[derive(Clone, Default)]
struct ServiceAccess {
    providers: Vec<(ServiceSpec, Arc<Instance>)>,
}

struct Invocation<'a> {
    deadline: Instant,
    cancel: &'a CancelToken,
    text_sink: Option<&'a TextSink>,
    service: Option<&'a mut ServiceHandler<'a>>,
    caller: Option<&'a AtomicBool>,
}

impl ServiceAccess {
    fn for_consumer(entries: &[(&String, &Entry)], consumer: &Entry) -> Self {
        let manifest = &consumer.settings.manifest;
        if !consumer
            .instance
            .as_ref()
            .is_some_and(|instance| instance.service_access)
        {
            return Self::default();
        }
        let mut providers = Vec::new();
        for (_, provider) in entries.iter().rev() {
            let Some(instance) = &provider.instance else {
                continue;
            };
            let source = &provider.settings.manifest;
            if source.id == manifest.id || source.scope as u8 > manifest.scope as u8 {
                continue;
            }
            for service in &source.provides {
                for required in manifest.requires.iter().chain(&manifest.optional_services) {
                    if satisfies_service(required, service) {
                        providers.push((required.clone(), instance.clone()));
                    }
                }
            }
        }
        Self { providers }
    }

    fn invoke(
        &self,
        instance: &Instance,
        context: &CallContext,
        cancel: &CancelToken,
        text_sink: Option<&TextSink>,
        request: impl FnOnce(u64) -> Request,
    ) -> io::Result<(Response, String)> {
        let mut service = |call: ServiceCall, deadline: Instant| {
            let (_, provider) = self
                .providers
                .iter()
                .find(|(service, provider)| {
                    service.id == call.service
                        && service.version == call.version
                        && service.capabilities.contains(&call.method)
                        && provider.accepting.load(Ordering::Acquire)
                        && provider
                            .registration
                            .tools
                            .iter()
                            .any(|tool| tool.id == call.method)
                })
                .ok_or_else(|| {
                    PluginError::new("permission_denied", "service method unavailable")
                })?;
            let mut context = context.clone();
            context.timeout_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            context.call_id = crate::random_id()
                .map_err(|error| PluginError::new("transport", error.to_string()))?;
            let invocation = Invocation {
                deadline,
                cancel,
                text_sink: None,
                service: None,
                caller: Some(&instance.accepting),
            };
            let (reply, _) = provider
                .invoke(invocation, |id| Request::Tool {
                    id,
                    call: sekai_sdk::ToolCall {
                        tool: call.method,
                        arguments: call.arguments,
                        context,
                    },
                })
                .map_err(|error| PluginError::new("service_unavailable", error.to_string()))?;
            match reply {
                Response::ToolResult { result, .. } => Ok(result),
                Response::Error { error, .. } => Err(error),
                _ => unreachable!(),
            }
        };
        instance.invoke(
            Invocation {
                deadline: call_deadline(context),
                cancel,
                text_sink,
                service: Some(&mut service),
                caller: None,
            },
            request,
        )
    }
}

struct Transport {
    child: ManagedChild,
    send: mpsc::SyncSender<Request>,
    receive: mpsc::Receiver<io::Result<Response>>,
    next_id: u64,
}

impl Transport {
    fn spawn(path: &Path) -> io::Result<Self> {
        let mut command = Command::new(path);
        command
            .current_dir(path.parent().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        for key in ["SystemRoot", "WINDIR", "TMP", "TEMP", "TMPDIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let mut child = ManagedChild::spawn(&mut command)?;
        let mut stdin = child.child().stdin.take().unwrap();
        let mut stdout = BufReader::new(child.child().stdout.take().unwrap());
        let (send, writes) = mpsc::sync_channel(32);
        let (reads, receive) = mpsc::sync_channel(16);
        std::thread::spawn(move || {
            while let Ok(request) = writes.recv() {
                if write_line(&mut stdin, &request).is_err() || matches!(request, Request::Shutdown)
                {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            loop {
                match read_line(&mut stdout) {
                    Ok(Some(response)) => {
                        if reads.send(Ok(response)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = reads.send(Err(error));
                        break;
                    }
                }
            }
        });
        Ok(Self {
            child,
            send,
            receive,
            next_id: 1,
        })
    }

    fn send(&self, request: Request) -> io::Result<()> {
        self.send.try_send(request).map_err(io::Error::other)
    }

    fn reply(
        &self,
        id: u64,
        mut invocation: Invocation<'_>,
        accepting: Option<&AtomicBool>,
    ) -> io::Result<(Response, String)> {
        let mut text = String::new();
        loop {
            let now = Instant::now();
            if [accepting, invocation.caller]
                .into_iter()
                .flatten()
                .any(|flag| !flag.load(Ordering::Acquire))
            {
                invocation.deadline = invocation.deadline.min(now + DRAIN_LIMIT);
            }
            if invocation.cancel.is_cancelled() || now >= invocation.deadline {
                let _ = self.send(Request::Cancel { id });
                let _ = self.receive.recv_timeout(Duration::from_millis(100));
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "plugin call cancelled or expired",
                ));
            }
            match self
                .receive
                .recv_timeout((invocation.deadline - now).min(Duration::from_millis(25)))
            {
                Ok(Ok(Response::Text {
                    id: response_id,
                    delta,
                })) if response_id == id => {
                    if text.len().saturating_add(delta.len()) > 1024 * 1024 {
                        return Err(io::Error::other("plugin text stream exceeds size limit"));
                    }
                    text.push_str(&delta);
                    if let Some(sink) = invocation.text_sink {
                        sink(&delta);
                    }
                }
                Ok(Ok(Response::ServiceCall {
                    id: request_id,
                    call,
                })) if request_id == id => {
                    let result = match invocation.service.as_deref_mut() {
                        Some(handle) => handle(call, invocation.deadline),
                        None => Err(PluginError::new(
                            "permission_denied",
                            "service access unavailable",
                        )),
                    };
                    self.send(Request::ServiceReply { id, result })?;
                }
                Ok(Ok(response)) if response.id() == id => return Ok((response, text)),
                Ok(Ok(_)) => return Err(io::Error::other("unexpected plugin response ID")),
                Ok(Err(error)) => return Err(error),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("plugin process exited"));
                }
            }
        }
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.send(Request::Shutdown);
        let deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < deadline {
            if self.child.child().try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Instance {
    fn start(settings: &Settings, services: Vec<ServiceSpec>, key: ScopeKey) -> io::Result<Self> {
        let (config, grants) = settings.effective(key)?;
        let mut transport = Transport::spawn(&settings.executable)?;
        let id = 0;
        transport.send(Request::Hello {
            id,
            version: IPC_VERSION,
            context: PluginContext {
                scope: settings.manifest.scope,
                workspace_id: key.workspace.map(|id| id.to_string()),
                session_id: key.session.map(|id| id.to_string()),
                config,
                services: services
                    .into_iter()
                    .filter(|available| declared_service(&settings.manifest, available))
                    .collect(),
                permissions: grants.clone(),
            },
        })?;
        let registration = match transport
            .reply(
                id,
                Invocation {
                    deadline: Instant::now() + HANDSHAKE_LIMIT,
                    cancel: &CancelToken::new(),
                    text_sink: None,
                    service: None,
                    caller: None,
                },
                None,
            )?
            .0
        {
            Response::Ready {
                id: 0,
                version: IPC_VERSION,
                registration,
            } => registration,
            Response::Error { id: 0, error } => return Err(io::Error::other(error.message)),
            _ => return Err(io::Error::other("invalid plugin handshake")),
        };
        if (!registration.tools.is_empty() && !settings.grants.contains(&Permission::Tools))
            || (!registration.models.is_empty() && !settings.grants.contains(&Permission::Model))
            || (!registration.panels.is_empty() && !settings.grants.contains(&Permission::Panels))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "plugin registered a capability without a grant",
            ));
        }
        let mut registration = registration;
        if !grants.contains(&Permission::Tools) {
            registration.tools.clear();
        }
        if !grants.contains(&Permission::Model) {
            registration.models.clear();
        }
        if !grants.contains(&Permission::Panels) {
            registration.panels.clear();
        }
        if !grants.contains(&Permission::Tools) {
            for panel in &mut registration.panels {
                panel.actions.clear();
            }
        }
        let mut names = HashSet::new();
        if registration.tools.len() > 32
            || registration.models.len() > 16
            || registration.panels.len() > 16
            || registration.tools.iter().any(|tool| {
                !sekai_sdk::valid_id(&tool.id)
                    || settings.manifest.id.len() + 2 + tool.id.len() > 64
                    || !names.insert(tool.id.clone())
                    || tool.input_schema["type"] != "object"
                    || tool.side_effects
            })
            || registration
                .models
                .iter()
                .any(|model| !sekai_sdk::valid_id(&model.id) || !names.insert(model.id.clone()))
            || registration.panels.iter().any(|panel| {
                !sekai_sdk::valid_id(&panel.id)
                    || panel
                        .actions
                        .iter()
                        .any(|action| !registration.tools.iter().any(|tool| tool.id == action.tool))
            })
        {
            return Err(io::Error::other(
                "invalid registration or unsupported plugin side effects",
            ));
        }
        transport.next_id = 1;
        let events = grants
            .contains(&Permission::Events)
            .then(|| transport.send.clone());
        Ok(Self {
            generation: crate::random_id()?,
            registration,
            transport: Mutex::new(Some(transport)),
            error: Mutex::new(None),
            events,
            accepting: AtomicBool::new(true),
            service_access: grants.contains(&Permission::Services),
        })
    }

    fn invoke(
        &self,
        invocation: Invocation<'_>,
        request: impl FnOnce(u64) -> Request,
    ) -> io::Result<(Response, String)> {
        let mut transport = loop {
            if !self.accepting.load(Ordering::Acquire) {
                return Err(io::Error::other("plugin is inactive"));
            }
            if invocation.cancel.is_cancelled()
                || Instant::now() >= invocation.deadline
                || invocation
                    .caller
                    .is_some_and(|caller| !caller.load(Ordering::Acquire))
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "plugin call cancelled or expired",
                ));
            }
            match self.transport.try_lock() {
                Ok(transport) => break transport,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => return Err(io::Error::other(error.to_string())),
            }
        };
        if !self.accepting.load(Ordering::Acquire) {
            return Err(io::Error::other("plugin is inactive"));
        }
        let ipc = transport
            .as_mut()
            .ok_or_else(|| io::Error::other("plugin is inactive"))?;
        let id = ipc.next_id;
        ipc.next_id += 1;
        let request = request(id);
        let is_tool = matches!(request, Request::Tool { .. });
        let result = ipc
            .send(request)
            .and_then(|()| ipc.reply(id, invocation, Some(&self.accepting)))
            .and_then(|reply| match &reply.0 {
                Response::Error { .. } => Ok(reply),
                Response::ToolResult { .. } if is_tool && reply.1.is_empty() => Ok(reply),
                Response::ModelResult { .. } if !is_tool => Ok(reply),
                _ => Err(io::Error::other("unexpected plugin response method")),
            });
        match result {
            Ok(reply) => Ok(reply),
            Err(error) => {
                *self.error.lock().unwrap() = Some(error.to_string());
                self.accepting.store(false, Ordering::Release);
                transport.take();
                Err(error)
            }
        }
    }

    fn event(&self, event: sekai_sdk::Event) {
        if self.accepting.load(Ordering::Acquire)
            && let Some(events) = &self.events
        {
            let _ = events.try_send(Request::Event { event });
        }
    }

    fn health(&self) -> Option<String> {
        if let Ok(mut guard) = self.transport.try_lock()
            && let Some(transport) = guard.as_mut()
            && let Some(error) = match transport.child.child().try_wait() {
                Ok(Some(status)) => Some(format!("plugin process exited: {status}")),
                Ok(None) => None,
                Err(error) => Some(error.to_string()),
            }
        {
            *self.error.lock().unwrap() = Some(error);
            self.accepting.store(false, Ordering::Release);
            guard.take();
        }
        self.error.lock().unwrap().clone()
    }

    fn retire(self: Arc<Self>, executable: Option<PathBuf>) {
        self.accepting.store(false, Ordering::Release);
        std::thread::spawn(move || {
            self.transport.lock().unwrap().take();
            if let Some(executable) = executable {
                let _ = fs::remove_file(executable);
            }
        });
    }
}

impl Plugins {
    pub(crate) fn open(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let root = root.canonicalize()?;
        let mut state = BTreeMap::new();
        let path = root.join("plugins.json");
        match fs::read(path) {
            Ok(bytes) => {
                let settings: BTreeMap<String, Settings> =
                    serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                for (id, settings) in settings {
                    state.insert(
                        id,
                        Entry {
                            settings,
                            instance: None,
                            error: None,
                        },
                    );
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        start_waiting(&mut state, ScopeKey::default(), &[]);
        Ok(Self {
            root,
            state: Mutex::new(state),
            scopes: Mutex::default(),
        })
    }

    pub(crate) fn list(&self, key: ScopeKey) -> Value {
        self.scoped_entries(key, |entries| json!(entries.into_iter().collect::<BTreeMap<_, _>>().into_values().map(|entry| {
            let instance_error = entry.instance.as_ref().and_then(|instance| instance.error.lock().unwrap().clone());
            let active = entry.instance.is_some() && instance_error.is_none();
            json!({ "id": entry.settings.manifest.id, "version": entry.settings.manifest.version,
                "scope": entry.settings.manifest.scope,
                "source": entry.settings.executable,
                "grants": entry.settings.effective(key).map(|(_, grants)| grants).unwrap_or_else(|_| entry.settings.grants.clone()),
                "enabled": entry.settings.enabled, "active": active,
                "desktop_ui": desktop_entry(entry, key).map(|(_, ui, _)| ui),
                "error": instance_error.or_else(|| entry.error.clone()),
                "registration": entry.instance.as_ref().filter(|_| active).map(|instance| &instance.registration) })
        }).collect::<Vec<_>>()))
    }

    pub(crate) fn close_scope(&self, key: ScopeKey) {
        let mut scopes = self.scopes.lock().unwrap();
        let mut instances = Vec::new();
        for (scope, entries) in std::mem::take(&mut *scopes) {
            if scope.workspace == key.workspace && (key.session.is_none() || scope == key) {
                instances.extend(entries.into_values().filter_map(|entry| entry.instance));
            } else {
                scopes.insert(scope, entries);
            }
        }
        self.retire_all(instances, None);
    }

    fn parent_services(
        &self,
        key: ScopeKey,
        scopes: &BTreeMap<ScopeKey, BTreeMap<String, Entry>>,
        entries: &BTreeMap<String, Entry>,
        exclude: Option<&str>,
    ) -> Vec<ServiceSpec> {
        let mut provided = services(entries, exclude);
        if key.session.is_some()
            && let Some(workspace) = scopes.get(&ScopeKey {
                session: None,
                ..key
            })
        {
            provided.extend(services(workspace, exclude));
        }
        provided
    }

    fn reconcile_scopes(
        &self,
        state: &BTreeMap<String, Entry>,
        scopes: &mut BTreeMap<ScopeKey, BTreeMap<String, Entry>>,
    ) {
        for key in scopes.keys().copied().collect::<Vec<_>>() {
            let mut inherited = services_for_scope(state, key, None);
            if key.session.is_some()
                && let Some(parent) = scopes.get(&ScopeKey {
                    session: None,
                    ..key
                })
            {
                inherited.extend(services(parent, None));
            }
            let entries = scopes.get_mut(&key).unwrap();
            for (id, entry) in state {
                if entry.settings.matches_scope(key) && entry.settings.enabled {
                    entries.entry(id.clone()).or_insert_with(|| Entry {
                        settings: entry.settings.clone(),
                        instance: None,
                        error: None,
                    });
                }
            }
            check_health(entries);
            start_waiting(entries, key, &inherited);
        }
    }

    fn retire_all(&self, mut instances: Vec<Arc<Instance>>, old: Option<Entry>) {
        let cleanup = old.map(|old| {
            instances.extend(old.instance);
            (
                old.settings.executable,
                old.settings.desktop_resources.is_some(),
            )
        });
        for instance in &instances {
            instance.accepting.store(false, Ordering::Release);
        }
        if instances.is_empty() && cleanup.is_none() {
            return;
        }
        std::thread::spawn(move || {
            for instance in instances {
                instance.transport.lock().unwrap().take();
            }
            if let Some((executable, versioned)) = cleanup {
                if versioned {
                    let _ = fs::remove_dir_all(executable.parent().unwrap());
                } else {
                    let _ = fs::remove_file(executable);
                }
            }
        });
    }

    fn scoped_entries<T>(
        &self,
        key: ScopeKey,
        read: impl FnOnce(Vec<(&String, &Entry)>) -> T,
    ) -> T {
        let state = self.state.lock().unwrap();
        let mut scopes = self.scopes.lock().unwrap();
        let workspace = ScopeKey {
            session: None,
            ..key
        };
        let activate = |scopes: &mut BTreeMap<_, _>, key: ScopeKey| {
            if key.workspace.is_some() && !scopes.contains_key(&key) && scopes.len() < 128 {
                scopes.insert(key, BTreeMap::new());
                true
            } else {
                false
            }
        };
        if activate(&mut scopes, workspace) | activate(&mut scopes, key) {
            self.reconcile_scopes(&state, &mut scopes);
        }
        let mut entries: BTreeMap<_, _> = state
            .iter()
            .filter(|(_, entry)| !entry.settings.has_workspace_override(key))
            .collect();
        if let Some(scoped) = scopes.get(&workspace) {
            entries.extend(scoped);
        }
        if key.session.is_some()
            && let Some(scoped) = scopes.get(&key)
        {
            entries.extend(scoped);
        }
        read(entries.into_iter().collect())
    }

    pub(crate) fn install(&self, input: Install) -> io::Result<()> {
        if !input.trusted || !input.manifest.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "installation requires an absolute manifest path and explicit trust",
            ));
        }
        let mut bytes = Vec::new();
        fs::File::open(&input.manifest)?
            .take(64 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 64 * 1024 {
            return Err(io::Error::other("manifest exceeds size limit"));
        }
        let manifest = Manifest::parse(&bytes)?;
        if manifest
            .permissions
            .iter()
            .any(|permission| !input.grants.contains(permission))
            || input
                .grants
                .iter()
                .any(|permission| !manifest.permissions.contains(permission))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "requested capabilities and user grants must match",
            ));
        }
        let parent = input.manifest.parent().unwrap().canonicalize()?;
        let source = parent.join(&manifest.entry).canonicalize()?;
        if !source.starts_with(&parent) || !source.is_file() {
            return Err(io::Error::other(
                "plugin executable must reside alongside its manifest",
            ));
        }
        let version = self.root.join(format!("plugin-{}", crate::random_id()?));
        let versioned = manifest.desktop_ui.is_some();
        let executable = if versioned {
            version.join("plugin")
        } else {
            version.clone()
        }
        .with_extension(std::env::consts::EXE_EXTENSION);
        let stage = || -> io::Result<Option<PathBuf>> {
            if let Some(ui) = &manifest.desktop_ui {
                fs::create_dir(&version)?;
                let resource_root = parent.join(&ui.resources).canonicalize()?;
                if !resource_root.starts_with(&parent) || !resource_root.is_dir() {
                    return Err(io::Error::other("invalid desktop resource directory"));
                }
                let resources = version.join("ui");
                copy_desktop_resources(&resource_root, &resources, &mut (0, 0), 0)?;
                for item in &ui.contributions {
                    if !resources.join(&item.entry).is_file() {
                        return Err(io::Error::other("desktop entry file is missing"));
                    }
                }
                fs::copy(&source, &executable)?;
                Ok(Some(resources))
            } else {
                fs::copy(&source, &executable)?;
                Ok(None)
            }
        };
        let cleanup = || {
            if versioned {
                let _ = fs::remove_dir_all(&version);
            } else {
                let _ = fs::remove_file(&executable);
            }
        };
        let desktop_resources = stage().inspect_err(|_| cleanup())?;
        let id = manifest.id.clone();
        let settings = Settings {
            manifest,
            executable: executable.clone(),
            enabled: true,
            grants: input.grants,
            config: input.config,
            workspaces: input.workspaces,
            desktop_resources,
        };
        let result = self.install_candidate(id.clone(), settings);
        if let Err(error) = &result {
            cleanup();
            if let Some(entry) = self.state.lock().unwrap().get_mut(&id) {
                entry.error = Some(format!("upgrade failed: {error}"));
            }
        }
        result
    }

    fn install_candidate(&self, id: String, settings: Settings) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        settings.effective(ScopeKey::default())?;
        for workspace in settings.workspaces.keys() {
            settings.effective(ScopeKey {
                workspace: Some(*workspace),
                session: None,
            })?;
        }
        let global_services = services(&state, Some(&id));
        let ready = has_dependencies(&settings, &global_services);
        let mut scopes = self.scopes.lock().unwrap();
        let mut replacements = BTreeMap::new();
        for (key, entries) in scopes.iter() {
            if !settings.matches_scope(*key) {
                continue;
            }
            let mut available = services_for_scope(&state, *key, Some(&id));
            available.extend(self.parent_services(*key, &scopes, entries, Some(&id)));
            if has_dependencies(&settings, &available) {
                replacements.insert(*key, Arc::new(Instance::start(&settings, available, *key)?));
            } else if entries
                .get(&id)
                .is_some_and(|entry| entry.instance.is_some())
            {
                return Err(io::Error::other(
                    "upgrade requires unavailable scoped services",
                ));
            }
        }
        let instance = if ready {
            if settings.manifest.scope == Scope::Application {
                Some(Arc::new(Instance::start(
                    &settings,
                    global_services,
                    ScopeKey::default(),
                )?))
            } else {
                None
            }
        } else if state.get(&id).is_some_and(|entry| entry.instance.is_some()) {
            return Err(io::Error::other("upgrade requires unavailable services"));
        } else {
            None
        };
        self.save(&state, &id, Some(&settings))?;
        let old = state.insert(
            id.clone(),
            Entry {
                settings: settings.clone(),
                instance,
                error: (!ready && settings.manifest.scope == Scope::Application)
                    .then(|| WAITING.into()),
            },
        );
        let mut retired = Vec::new();
        for (key, entries) in scopes.iter_mut() {
            if let Some(previous) = entries.remove(&id).and_then(|entry| entry.instance) {
                retired.push(previous);
            }
            if settings.matches_scope(*key) {
                entries.insert(
                    id.clone(),
                    Entry {
                        settings: settings.clone(),
                        instance: replacements.remove(key),
                        error: None,
                    },
                );
            }
        }
        self.retire_all(retired, old);
        start_waiting(&mut state, ScopeKey::default(), &[]);
        self.reconcile_scopes(&state, &mut scopes);
        Ok(())
    }

    pub(crate) fn change(&self, id: &str, action: &str) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let entry = state
            .get(id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "plugin not found"))?;
        let mut settings = entry.settings.clone();
        let mut scopes = self.scopes.lock().unwrap();
        if !matches!(action, "remove" | "enable" | "disable") {
            return Err(io::Error::other("invalid plugin operation"));
        }
        settings.enabled = action == "enable";
        self.save(&state, id, (action != "remove").then_some(&settings))?;
        let retired: Vec<_> = scopes
            .values_mut()
            .filter_map(|entries| entries.remove(id)?.instance)
            .collect();
        match action {
            "remove" => {
                let old = state.remove(id).unwrap();
                self.retire_all(retired, Some(old));
            }
            "enable" | "disable" => {
                let entry = state.get_mut(id).unwrap();
                if !settings.enabled
                    || entry
                        .instance
                        .as_ref()
                        .is_some_and(|instance| instance.error.lock().unwrap().is_some())
                {
                    if let Some(instance) = entry.instance.take() {
                        instance.retire(None);
                    }
                }
                entry.settings = settings;
                entry.error = None;
                self.retire_all(retired, None);
            }
            _ => unreachable!(),
        };
        start_waiting(&mut state, ScopeKey::default(), &[]);
        self.reconcile_scopes(&state, &mut scopes);
        Ok(())
    }

    fn save(
        &self,
        state: &BTreeMap<String, Entry>,
        id: &str,
        settings: Option<&Settings>,
    ) -> io::Result<()> {
        let mut configured: BTreeMap<_, _> = state
            .iter()
            .filter(|(key, _)| key.as_str() != id)
            .map(|(key, entry)| (key.as_str(), &entry.settings))
            .collect();
        if let Some(settings) = settings {
            configured.insert(id, settings);
        }
        let temporary = self.root.join("plugins.json.tmp");
        let mut file = fs::File::create(&temporary)?;
        serde_json::to_writer(&mut file, &configured).map_err(io::Error::other)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, self.root.join("plugins.json"))
    }

    pub(crate) fn publish(&self, key: ScopeKey, event: sekai_sdk::Event) {
        self.scoped_entries(key, |entries| {
            for (_, entry) in entries {
                if let Some(instance) = &entry.instance {
                    instance.event(event.clone());
                }
            }
        });
        if matches!(event, sekai_sdk::Event::Worker { .. }) {
            for entries in self.scopes.lock().unwrap().values() {
                for instance in entries.values().filter_map(|entry| entry.instance.as_ref()) {
                    instance.event(event.clone());
                }
            }
        }
    }

    pub(crate) fn refresh(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        let mut scopes = self.scopes.lock().unwrap();
        let generations = |entries: &BTreeMap<String, Entry>| {
            entries
                .values()
                .filter_map(|entry| {
                    entry
                        .instance
                        .as_ref()
                        .filter(|instance| {
                            instance.accepting.load(Ordering::Acquire)
                                && instance.error.lock().unwrap().is_none()
                        })
                        .map(|instance| instance.generation.clone())
                })
                .collect::<Vec<_>>()
        };
        let before: Vec<_> = generations(&state)
            .into_iter()
            .chain(scopes.values().flat_map(generations))
            .collect();
        check_health(&mut state);
        start_waiting(&mut state, ScopeKey::default(), &[]);
        self.reconcile_scopes(&state, &mut scopes);
        before.into_iter().ne(generations(&state)
            .into_iter()
            .chain(scopes.values().flat_map(generations)))
    }

    pub(crate) fn panel(
        &self,
        id: &str,
        panel: &str,
        action: usize,
        key: ScopeKey,
    ) -> io::Result<Value> {
        let (instance, services) = self
            .lookup(key, id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "plugin is inactive"))?;
        Self::invoke_panel(instance, services, panel, action, key)
    }

    pub(crate) fn desktop_view(
        &self,
        id: &str,
        contribution: &str,
        key: ScopeKey,
    ) -> io::Result<Value> {
        self.with_desktop(id, None, key, |instance, ui, _, _| {
            let entry = ui
                .contributions
                .iter()
                .find(|item| item.id == contribution)
                .ok_or_else(desktop_unavailable)?;
            Ok(json!({
                "generation": instance.generation, "entry": entry.entry, "title": entry.title,
                "scope": { "workspace_id": key.workspace, "session_id": key.session },
                "panels": instance.registration.panels.iter().map(|panel| json!({
                    "id": panel.id, "title": panel.title,
                    "actions": panel.actions.iter().map(|action| &action.label).collect::<Vec<_>>()
                })).collect::<Vec<_>>()
            }))
        })
    }

    pub(crate) fn desktop_asset(
        &self,
        id: &str,
        generation: &str,
        path: &Path,
        key: ScopeKey,
    ) -> io::Result<Vec<u8>> {
        let root = self.with_desktop(id, Some(generation), key, |_, _, root, _| {
            Ok(root.to_path_buf())
        })?;
        if !sekai_sdk::desktop_resource_path(path) {
            return Err(desktop_unavailable());
        }
        let target = root.join(path).canonicalize()?;
        let canonical_root = root.canonicalize()?;
        if !target.starts_with(&canonical_root) || !target.is_file() {
            return Err(desktop_unavailable());
        }
        let mut bytes = Vec::new();
        fs::File::open(target)?
            .take(MAX_RESOURCE + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RESOURCE {
            return Err(desktop_unavailable());
        }
        Ok(bytes)
    }

    pub(crate) fn desktop_action(
        &self,
        id: &str,
        generation: &str,
        panel: &str,
        action: usize,
        key: ScopeKey,
    ) -> io::Result<Value> {
        let (instance, services) =
            self.with_desktop(id, Some(generation), key, |instance, _, _, services| {
                Ok((instance.clone(), services))
            })?;
        Self::invoke_panel(instance, services, panel, action, key)
    }

    fn with_desktop<T>(
        &self,
        id: &str,
        generation: Option<&str>,
        key: ScopeKey,
        read: impl FnOnce(&Arc<Instance>, &sekai_sdk::DesktopUi, &Path, ServiceAccess) -> io::Result<T>,
    ) -> io::Result<T> {
        self.scoped_entries(key, |entries| {
            let (_, entry) = entries
                .iter()
                .find(|(name, _)| name.as_str() == id)
                .ok_or_else(desktop_unavailable)?;
            let (instance, ui, root) = desktop_entry(entry, key).ok_or_else(desktop_unavailable)?;
            if generation.is_some_and(|generation| generation != instance.generation) {
                return Err(desktop_unavailable());
            }
            read(
                instance,
                ui,
                root,
                ServiceAccess::for_consumer(&entries, entry),
            )
        })
    }

    fn invoke_panel(
        instance: Arc<Instance>,
        services: ServiceAccess,
        panel: &str,
        action: usize,
        key: ScopeKey,
    ) -> io::Result<Value> {
        let action = instance
            .registration
            .panels
            .iter()
            .find(|entry| entry.id == panel)
            .and_then(|entry| entry.actions.get(action))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "panel action not found"))?;
        let call = sekai_sdk::ToolCall {
            tool: action.tool.clone(),
            arguments: action.arguments.clone(),
            context: CallContext {
                workspace_id: key.workspace.map(|id| id.to_string()).unwrap_or_default(),
                run_id: String::new(),
                call_id: crate::random_id()?,
                timeout_ms: CALL_LIMIT.as_millis() as u64,
            },
        };
        let context = call.context.clone();
        let (response, _) =
            services.invoke(&instance, &context, &CancelToken::new(), None, |id| {
                Request::Tool { id, call }
            })?;
        Ok(match response {
            Response::ToolResult { result, .. } => json!({ "ok": true, "result": result }),
            Response::Error { error, .. } => json!({ "ok": false, "error": error }),
            _ => unreachable!(),
        })
    }

    pub(crate) fn tools(&self, key: ScopeKey, context: CallContext) -> Vec<WorkspaceTool> {
        self.scoped_entries(key, |entries| {
            let mut tools = Vec::new();
            for (id, entry) in &entries {
                if let Some(instance) = &entry.instance
                    && instance.accepting.load(Ordering::Acquire)
                {
                    let services = ServiceAccess::for_consumer(&entries, entry);
                    tools.extend(instance.registration.tools.iter().map(|tool| {
                        wrap_tool(
                            id,
                            instance.clone(),
                            tool,
                            context.clone(),
                            services.clone(),
                        )
                    }));
                }
            }
            tools
        })
    }

    fn lookup(&self, key: ScopeKey, id: &str) -> Option<(Arc<Instance>, ServiceAccess)> {
        self.scoped_entries(key, |entries| {
            let (_, entry) = entries.iter().rev().find(|(name, _)| name.as_str() == id)?;
            let instance = entry.instance.as_ref()?.clone();
            instance
                .accepting
                .load(Ordering::Acquire)
                .then(|| (instance, ServiceAccess::for_consumer(&entries, entry)))
        })
    }

    pub(crate) fn model(
        &self,
        id: &str,
        model: &str,
        key: ScopeKey,
        context: CallContext,
        cancel: CancelToken,
        text_sink: TextSink,
    ) -> io::Result<ExternalModel> {
        let (instance, services) = self
            .lookup(key, id)
            .filter(|(instance, _)| {
                instance
                    .registration
                    .models
                    .iter()
                    .any(|entry| entry.id == model)
            })
            .ok_or_else(|| io::Error::other("plugin model is unavailable"))?;
        Ok(ExternalModel {
            model: model.to_owned(),
            instance,
            services,
            context,
            cancel,
            text_sink,
        })
    }
}

const MAX_RESOURCE: u64 = 8 * 1024 * 1024;

fn copy_desktop_resources(
    src: &Path,
    dest: &Path,
    totals: &mut (usize, u64),
    depth: usize,
) -> io::Result<()> {
    if depth > 16 {
        return Err(io::Error::other("desktop resources are nested too deeply"));
    }
    fs::create_dir(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(io::Error::other("desktop resource uses a reparse point"));
            }
        }
        let name = entry.file_name();
        if !sekai_sdk::desktop_resource_path(Path::new(&name)) {
            return Err(io::Error::other("invalid desktop resource name"));
        }
        let target = dest.join(name);
        totals.0 += 1;
        if totals.0 > 512 {
            return Err(io::Error::other("too many desktop resources"));
        }
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            copy_desktop_resources(&entry.path(), &target, totals, depth + 1)?;
        } else if metadata.is_file() && metadata.len() <= MAX_RESOURCE {
            totals.1 += metadata.len();
            if totals.1 > 32 * 1024 * 1024 {
                return Err(io::Error::other("desktop resources exceed size limit"));
            }
            fs::copy(entry.path(), target)?;
        } else {
            return Err(io::Error::other("unsupported desktop resource"));
        }
    }
    Ok(())
}

fn desktop_unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "desktop plugin page is unavailable",
    )
}

fn desktop_entry(
    entry: &Entry,
    key: ScopeKey,
) -> Option<(&Arc<Instance>, &sekai_sdk::DesktopUi, &Path)> {
    let instance = entry.instance.as_ref()?;
    if !instance.accepting.load(Ordering::Acquire)
        || instance.error.lock().unwrap().is_some()
        || !entry
            .settings
            .effective(key)
            .ok()?
            .1
            .contains(&Permission::DesktopUi)
    {
        return None;
    }
    Some((
        instance,
        entry.settings.manifest.desktop_ui.as_ref()?,
        entry.settings.desktop_resources.as_deref()?,
    ))
}

fn check_health(entries: &mut BTreeMap<String, Entry>) {
    for entry in entries.values_mut() {
        if let Some(error) = entry
            .instance
            .as_ref()
            .and_then(|instance| instance.health())
        {
            entry.error = Some(error);
        }
    }
}

fn services(state: &BTreeMap<String, Entry>, exclude: Option<&str>) -> Vec<ServiceSpec> {
    services_for_scope(state, ScopeKey::default(), exclude)
}

fn services_for_scope(
    state: &BTreeMap<String, Entry>,
    key: ScopeKey,
    exclude: Option<&str>,
) -> Vec<ServiceSpec> {
    state
        .iter()
        .filter(|(id, _)| Some(id.as_str()) != exclude)
        .filter(|(_, entry)| !entry.settings.has_workspace_override(key))
        .filter_map(|(_, entry)| {
            let instance = entry.instance.as_ref()?;
            instance
                .accepting
                .load(Ordering::Acquire)
                .then_some((entry, instance))
        })
        .flat_map(|(entry, instance)| {
            entry
                .settings
                .manifest
                .provides
                .iter()
                .cloned()
                .map(|mut service| {
                    service.capabilities.retain(|method| {
                        instance
                            .registration
                            .tools
                            .iter()
                            .any(|tool| tool.id == *method)
                    });
                    service
                })
        })
        .collect()
}

fn satisfies_service(required: &ServiceSpec, available: &ServiceSpec) -> bool {
    available.id == required.id
        && available.version == required.version
        && required
            .capabilities
            .iter()
            .all(|method| available.capabilities.contains(method))
}

fn declared_service(manifest: &Manifest, service: &ServiceSpec) -> bool {
    manifest
        .requires
        .iter()
        .chain(&manifest.optional_services)
        .any(|required| satisfies_service(required, service))
}

fn has_dependencies(settings: &Settings, services: &[sekai_sdk::ServiceSpec]) -> bool {
    settings.manifest.requires.iter().all(|required| {
        services
            .iter()
            .any(|service| satisfies_service(required, service))
    })
}

fn start_waiting(state: &mut BTreeMap<String, Entry>, key: ScopeKey, inherited: &[ServiceSpec]) {
    loop {
        let mut changed = false;
        for (id, entry) in state.iter() {
            if entry.instance.is_some()
                && !has_dependencies(
                    &entry.settings,
                    &[services(state, Some(id)).as_slice(), inherited].concat(),
                )
            {
                let id = id.clone();
                let entry = state.get_mut(&id).unwrap();
                entry.instance.take().unwrap().retire(None);
                entry.error = Some(WAITING.into());
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    let mut attempted = HashSet::new();
    loop {
        let mut available = services(state, None);
        available.extend_from_slice(inherited);
        let mut started = false;
        for (id, entry) in state.iter_mut() {
            if !entry.settings.enabled
                || !entry.settings.matches_scope(key)
                || entry.instance.is_some()
                || attempted.contains(id)
                || entry.error.as_deref().is_some_and(|error| error != WAITING)
            {
                continue;
            }
            if !has_dependencies(&entry.settings, &available) {
                entry.error = Some(WAITING.into());
                continue;
            }
            attempted.insert(id.clone());
            match Instance::start(&entry.settings, available.clone(), key) {
                Ok(instance) => {
                    entry.instance = Some(Arc::new(instance));
                    entry.error = None;
                    started = true;
                }
                Err(error) => entry.error = Some(error.to_string()),
            }
        }
        if !started {
            break;
        }
    }
}

fn wrap_tool(
    id: &str,
    instance: Arc<Instance>,
    tool: &sekai_sdk::ToolSpec,
    context: CallContext,
    services: ServiceAccess,
) -> WorkspaceTool {
    let target = tool.id.clone();
    let name = format!("{id}__{}", tool.id);
    registered_tool(name, tool, move |args, cancel| {
        let mut context = context.clone();
        context.call_id = crate::random_id().unwrap_or_default();
        let result = serde_json::from_str(args)
            .map_err(io::Error::other)
            .and_then(|arguments| {
                let call = sekai_sdk::ToolCall {
                    tool: target.clone(),
                    arguments,
                    context: context.clone(),
                };
                services.invoke(&instance, &context, cancel, None, |id| Request::Tool {
                    id,
                    call,
                })
            });
        let response = match result {
            Ok((Response::ToolResult { result, .. }, _)) => json!({ "ok": true, "result": result }),
            Ok((Response::Error { error, .. }, _)) => json!({ "ok": false, "error": error }),
            other => {
                json!({ "ok": false, "error": { "code": "plugin_failed", "message": other.err().map_or("unexpected plugin response".into(), |error| error.to_string()) } })
            }
        };
        Json::parse(&response.to_string()).expect("valid plugin response JSON")
    })
}

pub(crate) fn registered_tool(
    name: String,
    spec: &sekai_sdk::ToolSpec,
    call: impl Fn(&str, &CancelToken) -> Json + Send + Sync + 'static,
) -> WorkspaceTool {
    let definition = ToolDef {
        name,
        description: spec.description.clone(),
        parameters: Json::parse(&spec.input_schema.to_string()).expect("valid tool schema JSON"),
    };
    let tool = WorkspaceTool::new(definition, call);
    if spec.side_effects {
        tool.with_side_effects()
    } else {
        tool
    }
}

fn call_deadline(context: &CallContext) -> Instant {
    Instant::now() + Duration::from_millis(context.timeout_ms).min(CALL_LIMIT)
}

#[derive(Clone)]
pub(crate) struct ExternalModel {
    model: String,
    instance: Arc<Instance>,
    services: ServiceAccess,
    context: CallContext,
    cancel: CancelToken,
    text_sink: TextSink,
}

impl ChatClient for ExternalModel {
    fn chat(&mut self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        let tool_call = |call: &llm::ToolCall| sekai_sdk::ModelToolCall {
            id: call.id.clone(),
            tool: call.name.clone(),
            arguments: call.arguments.clone(),
        };
        let mut context = self.context.clone();
        context.call_id =
            crate::random_id().map_err(|error| LlmError::Transport(error.to_string()))?;
        let request = sekai_sdk::ModelRequest {
            model: self.model.clone(),
            context: context.clone(),
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            tool_choice: match &request.tool_choice {
                llm::ToolChoice::Function(name) => Some(name.clone()),
                llm::ToolChoice::Auto => None,
                llm::ToolChoice::None => Some(String::new()),
            },
            tools: request
                .tools
                .iter()
                .map(|tool| sekai_sdk::ToolSpec {
                    id: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: serde_json::from_str(&tool.parameters.to_compact_string())
                        .unwrap_or_default(),
                    side_effects: false,
                })
                .collect(),
            messages: request
                .messages
                .iter()
                .map(|message| sekai_sdk::ModelMessage {
                    role: match message.role {
                        llm::Role::System => sekai_sdk::Role::System,
                        llm::Role::User => sekai_sdk::Role::User,
                        llm::Role::Assistant => sekai_sdk::Role::Assistant,
                        llm::Role::Tool => sekai_sdk::Role::Tool,
                    },
                    text: message.content.clone(),
                    reasoning: message.reasoning_content.clone(),
                    tool_calls: message.tool_calls.iter().map(tool_call).collect(),
                    tool_call_id: message.tool_call_id.clone(),
                })
                .collect(),
        };
        let (reply, streamed) = self
            .services
            .invoke(
                &self.instance,
                &context,
                &self.cancel,
                Some(&self.text_sink),
                |id| Request::Model { id, request },
            )
            .map_err(|error| LlmError::Transport(error.to_string()))?;
        match reply {
            Response::ModelResult { result, .. } => Ok(ChatResponse {
                model: result.model,
                content: result
                    .text
                    .or_else(|| (!streamed.is_empty()).then_some(streamed)),
                reasoning_content: result.reasoning,
                finish_reason: None,
                tool_calls: result
                    .tool_calls
                    .into_iter()
                    .map(|call| llm::ToolCall {
                        id: call.id,
                        name: call.tool,
                        arguments: call.arguments,
                    })
                    .collect(),
                usage: llm::Usage {
                    prompt_tokens: result.usage.input_tokens,
                    completion_tokens: result.usage.output_tokens,
                    total_tokens: result.usage.total_tokens,
                },
            }),
            Response::Error { error, .. } => Err(LlmError::Transport(error.message)),
            _ => Err(LlmError::Protocol(
                "unexpected plugin model response".into(),
            )),
        }
    }
}
