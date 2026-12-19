use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use cordis::BoxError;
use sekai_agent::AgentHost;
use sekai_router::agent::{AgentConfig, CancelToken};
use sekai_router::config::{Config, DEFAULT_MAX_STEPS};
use sekai_router::llm::LlmConfig;

const USAGE: &str = "Usage:
  sekai-agent run [--workspace PATH] PROMPT
  sekai-agent console [--desktop-managed] [--data-dir PATH]
  sekai-agent desktop [--quick] [--data-dir PATH]
  sekai-agent import-dsh PROFILE [--state-file PATH] [--data-dir PATH]";

#[tokio::main]
async fn main() -> ExitCode {
    match entry().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn entry() -> Result<(), BoxError> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    match command.as_deref().and_then(|arg| arg.to_str()) {
        None | Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some("run") => {}
        Some("desktop") => {
            let invalid = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
            let mut quick = false;
            let mut data = None;
            while let Some(option) = args.next() {
                match option.to_str() {
                    Some("--quick") if !quick => quick = true,
                    Some("--data-dir") if data.is_none() => {
                        data = Some(PathBuf::from(args.next().ok_or_else(invalid)?));
                    }
                    Some("--help" | "-h") => {
                        println!("{USAGE}");
                        return Ok(());
                    }
                    _ => return Err(invalid().into()),
                }
            }
            return sekai_agent::console::serve_desktop(
                &data.map_or_else(default_data_dir, Ok)?,
                model_config()?,
                quick,
            )
            .await;
        }
        Some("import-dsh") => {
            let invalid = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
            let profile = PathBuf::from(args.next().ok_or_else(invalid)?);
            if profile == PathBuf::from("--help") || profile == PathBuf::from("-h") {
                println!("{USAGE}");
                return Ok(());
            }
            let mut data = None;
            let mut state = None;
            while let Some(option) = args.next() {
                let destination = match option.to_str() {
                    Some("--data-dir") if data.is_none() => &mut data,
                    Some("--state-file") if state.is_none() => &mut state,
                    _ => return Err(invalid().into()),
                };
                *destination = Some(PathBuf::from(args.next().ok_or_else(invalid)?));
            }
            let data = data.map_or_else(default_data_dir, Ok)?;
            sekai_agent::migration::import(&data, &profile, state.as_deref())?;
            println!("Imported DSH Worker configuration into {}", data.display());
            return Ok(());
        }
        Some("console") => {
            let invalid = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
            let mut managed = false;
            let mut data = None;
            while let Some(option) = args.next() {
                match option.to_str() {
                    Some("--desktop-managed") if !managed => managed = true,
                    Some("--data-dir") if data.is_none() => {
                        data = Some(PathBuf::from(args.next().ok_or_else(invalid)?));
                    }
                    Some("--help" | "-h") => {
                        println!("{USAGE}");
                        return Ok(());
                    }
                    _ => return Err(invalid().into()),
                }
            }
            let data = data.map_or_else(default_data_dir, Ok)?;
            if managed {
                return sekai_agent::console::serve_managed(&data, model_config()?).await;
            }
            return sekai_agent::console::serve(&data, model_config()?).await;
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE).into()),
    }

    let mut next = args.next();
    if next
        .as_deref()
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        println!("{USAGE}");
        return Ok(());
    }
    let path = if next.as_deref().is_some_and(|arg| arg == "--workspace") {
        let path = args
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, USAGE))?;
        next = args.next();
        PathBuf::from(path)
    } else {
        env::current_dir()?
    };
    let goal = next
        .and_then(|arg| arg.into_string().ok())
        .filter(|arg| !arg.trim().is_empty() && args.next().is_none())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, USAGE))?;

    let (model, agent_config) = model_config()?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "set SEKAI_LLM_API_KEY or DEEPSEEK_API_KEY",
        )
    })?;
    let host = AgentHost::new();
    let workspace = host.open_workspace(&path, model).await?;
    let result = workspace.run(&goal, agent_config, None, CancelToken::new());
    workspace.close().await?;
    let outcome = result?;
    match outcome.final_text {
        Some(text) => println!("{text}"),
        None => {
            return Err(io::Error::other(format!("run stopped with {:?}", outcome.status)).into());
        }
    }
    Ok(())
}

fn model_config() -> Result<Option<(LlmConfig, AgentConfig)>, BoxError> {
    let config = Config::from_env()?;
    let agent_config = AgentConfig {
        model: config.model.clone(),
        max_steps: Some(config.max_steps.unwrap_or(DEFAULT_MAX_STEPS)),
        ddl_ms: config.ddl_ms,
        timeout_ms: config.timeout_ms,
        temperature: 0.0,
        max_tokens: 4096,
        context: config.context_policy(),
    };
    let Some(key) = config.api_key else {
        return Ok(None);
    };
    let api = config.api;
    let mut model = LlmConfig::new(config.base_url, config.model, key);
    model.api = api;
    model.timeout = Duration::from_millis(config.http_timeout_ms);
    model.reasoning_effort = config.reasoning_effort;
    Ok(Some((model, agent_config)))
}

fn default_data_dir() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("SEKAI_AGENT_DATA_DIR") {
        return Ok(path.into());
    }
    #[cfg(windows)]
    let path = env::var_os("LOCALAPPDATA").map(|path| PathBuf::from(path).join("Sekai"));
    #[cfg(target_os = "macos")]
    let path = env::var_os("HOME")
        .map(|path| PathBuf::from(path).join("Library/Application Support/Sekai"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let path = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|path| PathBuf::from(path).join(".local/share")))
        .map(|path| path.join("sekai"));
    path.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "pass --data-dir PATH"))
}
