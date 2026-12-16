//! Built-in plugins used to verify the desktop host's Cordis lifecycle.

use std::convert::Infallible;
use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cordis::event::observer_sync;
use cordis::service::ServicePublication;
use cordis::{BoxError, Context, Event, FiberHandle, FiberState, InjectSpec, Plugin};
use cordis::{PreparedPlugin, Routing, Scope, Service};
use tokio::sync::{Notify, oneshot};

#[derive(Debug)]
struct Greeting(String);

impl Greeting {
    fn prepare(config: &str) -> io::Result<Arc<Self>> {
        if config.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "greeting is empty",
            ));
        }
        Ok(Arc::new(Self(config.to_owned())))
    }
}

impl Service for Greeting {
    const NAME: &'static str = "sekai.probe.greeting";
}

struct GreetingPlugin {
    publication: Mutex<Option<oneshot::Sender<ServicePublication<Greeting>>>>,
}

impl Plugin for GreetingPlugin {
    type Config = String;
    type Input = Arc<Greeting>;
    type PrepareError = io::Error;
    type ApplyError = cordis::service::ServicePublishError;

    fn prepare(&self, config: String) -> Result<Self::Input, Self::PrepareError> {
        Greeting::prepare(&config)
    }

    async fn apply(&self, ctx: Context, value: &Self::Input) -> Result<(), Self::ApplyError> {
        let publication = ctx.provide(value.clone())?;
        if let Some(sender) = self.publication.lock().unwrap().take() {
            let _ = sender.send(publication);
        }
        Ok(())
    }
}

struct GreetingTool(Scope);

impl Service for GreetingTool {
    const NAME: &'static str = "sekai.probe.greet";
}

struct Ping;

impl Event for Ping {
    const NAME: &'static str = "sekai.probe.ping";
    type Args = ();
    type Output = ();
}

#[derive(Default)]
struct Activity {
    registrations: AtomicUsize,
    pings: AtomicUsize,
    ticks: AtomicUsize,
    finished: AtomicUsize,
    first_tick: Notify,
}

struct ToolPlugin(Arc<Activity>);

impl Plugin for ToolPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = io::Error;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(Greeting::NAME)
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        let activity = self.0.clone();
        let _listener = ctx
            .on::<Ping, _>(observer_sync(move |_, ()| {
                activity.pings.fetch_add(1, Ordering::Relaxed);
                Ok::<_, Infallible>(())
            }))
            .map_err(io::Error::other)?;

        let (stop, mut stopped) = oneshot::channel::<()>();
        let activity = self.0.clone();
        ctx.run(async move {
            let mut timer = tokio::time::interval(Duration::from_millis(20));
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => break,
                    _ = timer.tick() => {
                        activity.ticks.fetch_add(1, Ordering::Relaxed);
                        activity.first_tick.notify_one();
                    }
                }
            }
            drop(timer);
            activity.finished.fetch_add(1, Ordering::Relaxed);
        })
        .map_err(io::Error::other)?;
        // Cordis drains effects in reverse registration order. Close the stop
        // channel before the effect installed by Context::run joins the task.
        let _stop = ctx
            .effect_sync(move || drop(stop))
            .map_err(io::Error::other)?;
        let _tool = ctx
            .provide(Arc::new(GreetingTool(ctx.scope())))
            .map_err(io::Error::other)?;
        self.0.registrations.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

struct Provider {
    fiber: FiberHandle,
    publication: Option<ServicePublication<Greeting>>,
}

/// An isolated workspace with the two lifecycle verification plugins.
#[must_use = "call close to release the workspace's plugin fibers"]
pub struct ProbeWorkspace {
    ctx: Context,
    dependent: FiberHandle,
    provider: Option<Provider>,
    activity: Arc<Activity>,
}

impl ProbeWorkspace {
    pub(crate) async fn open(root: &Context) -> Result<Self, BoxError> {
        let ctx = root
            .with_child_scope()
            .with_isolated_service(Greeting::NAME)
            .with_isolated_service(GreetingTool::NAME);
        let activity = Arc::new(Activity::default());
        let dependent = ctx
            .spawn(PreparedPlugin::from_input(ToolPlugin(activity.clone()), ()))
            .await?;
        Ok(Self {
            ctx,
            dependent,
            provider: None,
            activity,
        })
    }

    pub fn tool_ready(&self) -> bool {
        self.dependent.state() == FiberState::Active
            && self.ctx.try_service::<Greeting>().is_ok()
            && self.ctx.try_service::<GreetingTool>().is_ok()
    }

    pub async fn start_provider(&mut self, greeting: &str) -> Result<(), BoxError> {
        if self.provider.is_some() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "provider is active").into());
        }
        let (sender, receiver) = oneshot::channel();
        let plugin = GreetingPlugin {
            publication: Mutex::new(Some(sender)),
        };
        let config = plugin.prepare(greeting.to_owned())?;
        let fiber = self
            .ctx
            .spawn(PreparedPlugin::from_input(plugin, config))
            .await?;
        let provider = self.provider.insert(Provider {
            fiber,
            publication: None,
        });
        let result = async {
            if provider.fiber.ready().await? != FiberState::Active {
                return Err(io::Error::other("provider did not activate").into());
            }
            let publication = receiver.await?;
            if self.dependent.ready().await? != FiberState::Active {
                return Err(io::Error::other("greeting tool did not activate").into());
            }
            Ok(publication)
        }
        .await;
        match result {
            Ok(publication) => {
                provider.publication = Some(publication);
                Ok(())
            }
            Err(error) => {
                self.stop_provider().await?;
                Err(error)
            }
        }
    }

    pub fn reload_provider(&self, greeting: &str) -> Result<(), BoxError> {
        let publication = self
            .provider
            .as_ref()
            .and_then(|provider| provider.publication.as_ref())
            .ok_or_else(|| io::Error::other("provider is inactive"))?;
        publication.set(Greeting::prepare(greeting)?)?;
        Ok(())
    }

    pub async fn stop_provider(&mut self) -> Result<(), BoxError> {
        if let Some(provider) = &self.provider {
            provider.fiber.dispose().await?;
            self.provider = None;
        }
        self.dependent.ready().await?;
        Ok(())
    }

    pub fn greet(&self, name: &str) -> Option<String> {
        if !self.tool_ready() {
            return None;
        }
        let greeting = self.ctx.try_service::<Greeting>().ok()?;
        Some(format!("{}, {name}!", greeting.0))
    }

    pub async fn ping(&self) -> Result<bool, BoxError> {
        if !self.tool_ready() {
            return Ok(false);
        }
        let Ok(tool) = self.ctx.try_service::<GreetingTool>() else {
            return Ok(false);
        };
        self.ctx
            .emit::<Ping>(Routing::Scoped(tool.0.clone()), ())
            .await?;
        Ok(true)
    }

    pub fn registrations(&self) -> usize {
        self.activity.registrations.load(Ordering::Relaxed)
    }

    pub async fn close(self) -> Result<(), BoxError> {
        let dependent = self.dependent.dispose().await;
        let provider = match self.provider {
            Some(provider) => provider.fiber.dispose().await,
            None => Ok(()),
        };
        dependent?;
        provider?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentHost;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dependency_activates_once_per_publication_and_reloads_atomically() {
        let host = AgentHost::new();
        let mut workspace = host.open_probe_workspace().await.unwrap();
        assert_eq!(workspace.dependent.state(), FiberState::Pending);
        assert_eq!(workspace.registrations(), 0);
        assert_eq!(workspace.greet("Sekai"), None);

        workspace.start_provider("Hello").await.unwrap();
        assert_eq!(workspace.greet("Sekai").as_deref(), Some("Hello, Sekai!"));
        assert!(workspace.start_provider("duplicate").await.is_err());
        assert!(workspace.reload_provider(" ").is_err());
        assert_eq!(workspace.greet("Sekai").as_deref(), Some("Hello, Sekai!"));
        workspace.reload_provider("Hi").unwrap();
        assert_eq!(workspace.greet("Sekai").as_deref(), Some("Hi, Sekai!"));
        assert_eq!(workspace.registrations(), 1);

        workspace.stop_provider().await.unwrap();
        assert_eq!(workspace.dependent.state(), FiberState::Pending);
        assert_eq!(workspace.greet("Sekai"), None);
        assert!(!workspace.ping().await.unwrap());
        workspace.start_provider("Welcome").await.unwrap();
        assert_eq!(workspace.greet("Sekai").as_deref(), Some("Welcome, Sekai!"));
        assert_eq!(workspace.registrations(), 2);
        workspace.close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sibling_workspaces_isolate_tools_and_close_drains_resources() {
        let host = AgentHost::new();
        let mut first = host.open_probe_workspace().await.unwrap();
        let mut second = host.open_probe_workspace().await.unwrap();
        first.start_provider("First").await.unwrap();
        assert_eq!(second.greet("Sekai"), None);
        second.start_provider("Second").await.unwrap();
        assert_eq!(second.greet("Sekai").as_deref(), Some("Second, Sekai!"));

        let activity = first.activity.clone();
        let dispatch = first.ctx.clone();
        let scope = dispatch.try_service::<GreetingTool>().unwrap().0.clone();
        assert!(first.ping().await.unwrap());
        assert_eq!(activity.pings.load(Ordering::Relaxed), 1);
        assert_eq!(second.activity.pings.load(Ordering::Relaxed), 0);
        let deadline = Duration::from_secs(5);
        tokio::time::timeout(deadline, activity.first_tick.notified())
            .await
            .unwrap();
        tokio::time::timeout(deadline, first.close())
            .await
            .unwrap()
            .unwrap();
        assert!(dispatch.try_service::<Greeting>().is_err());
        assert!(dispatch.try_service::<GreetingTool>().is_err());
        dispatch
            .emit::<Ping>(Routing::Scoped(scope), ())
            .await
            .unwrap();
        assert_eq!(activity.pings.load(Ordering::Relaxed), 1);
        assert_eq!(activity.finished.load(Ordering::Relaxed), 1);
        assert!(activity.ticks.load(Ordering::Relaxed) > 0);
        assert!(second.tool_ready());
        second.close().await.unwrap();
    }
}
