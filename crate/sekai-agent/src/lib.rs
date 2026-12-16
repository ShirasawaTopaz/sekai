use cordis::Context;

mod approvals;
pub mod console;
mod console_events;
mod desktop;
pub mod migration;
mod patch;
mod platform;
mod plugins;
pub mod probe;
mod store;
mod workers;
mod workspace_tools;

pub use desktop::DesktopWorkspace;

fn random_id() -> std::io::Result<String> {
    use std::fmt::Write as _;
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    let mut id = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(id, "{byte:02x}").expect("writing into a string cannot fail");
    }
    Ok(id)
}

pub struct AgentHost {
    root: Context,
}

impl Default for AgentHost {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentHost {
    pub fn new() -> Self {
        Self {
            root: Context::new(),
        }
    }

    pub async fn open_probe_workspace(&self) -> Result<probe::ProbeWorkspace, cordis::BoxError> {
        probe::ProbeWorkspace::open(&self.root).await
    }
}
