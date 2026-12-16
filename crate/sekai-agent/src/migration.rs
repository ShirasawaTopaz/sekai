use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use cordis::BoxError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::store::Store;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ImportedWorker {
    pub id: String,
    pub address: String,
    pub enabled: bool,
    pub auto_connect: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyWorker {
    router_addr: Option<String>,
    worker_id: Option<String>,
    enabled: Option<bool>,
    auto_connect: Option<bool>,
}

pub fn import(data: &Path, profile: &Path, state: Option<&Path>) -> Result<(), BoxError> {
    let profile = read_config(profile)?;
    let yaml: serde_yaml::Value = serde_yaml::from_slice(&profile)?;
    let direct_worker = yaml.get("routerAddr").is_some()
        || yaml.get("workerId").is_some()
        || yaml.get("autoConnect").is_some();
    let worker: LegacyWorker = if direct_worker {
        serde_yaml::from_value(yaml)?
    } else {
        let mut config = serde_yaml::Mapping::new();
        if !merge_worker(&yaml, &mut config) {
            return Err(io::Error::other("profile has no Sekai Worker entry").into());
        }
        serde_yaml::from_value(serde_yaml::Value::Mapping(config))?
    };
    let id = worker.worker_id.unwrap_or_else(|| "pc-worker".into());
    if !sekai_sdk::valid_id(&id) {
        return Err(io::Error::other("invalid Worker ID").into());
    }
    let mut address = worker
        .router_addr
        .unwrap_or_else(|| "127.0.0.1:7421".into());
    if let Some(state) = state {
        let value: Value = serde_json::from_slice(&read_config(state)?)?;
        if let Some(remembered) = value["workers"][&id]["lastRouterAddr"].as_str() {
            if valid_address(remembered.trim()) {
                address = remembered.trim().to_owned();
            }
        }
    }
    address = address.trim().to_owned();
    if !valid_address(&address) {
        return Err(io::Error::other("invalid Router address").into());
    }
    let worker = ImportedWorker {
        id,
        address,
        enabled: worker.enabled.unwrap_or(true),
        auto_connect: worker.auto_connect.unwrap_or(true),
    };
    std::fs::create_dir_all(data)?;
    let store = Store::open(&data.join("sessions.sqlite3"))?;
    if !store.import_worker(&serde_json::to_string(&worker)?)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "DSH configuration was already imported",
        )
        .into());
    }
    Ok(())
}

fn read_config(path: &Path) -> io::Result<Vec<u8>> {
    const LIMIT: usize = 1024 * 1024;
    let mut bytes = Vec::new();
    File::open(path)?
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::other("legacy configuration exceeds 1 MiB"));
    }
    Ok(bytes)
}

fn merge_worker(value: &serde_yaml::Value, config: &mut serde_yaml::Mapping) -> bool {
    if let Some(entries) = value.as_sequence() {
        return entries
            .iter()
            .fold(false, |found, entry| merge_worker(entry, config) || found);
    }
    if let Some(entries) = value.get("insert") {
        return merge_worker(entries, config);
    }
    let worker = value.get("id").and_then(serde_yaml::Value::as_str) == Some("sekai-worker")
        || value.get("name").and_then(serde_yaml::Value::as_str)
            == Some("@sekai/dsh-plugin/worker");
    if worker && let Some(fields) = value.get("config").and_then(serde_yaml::Value::as_mapping) {
        for key in ["routerAddr", "workerId", "enabled", "autoConnect"] {
            if let Some(value) = fields.get(key) {
                config.insert(serde_yaml::Value::String(key.into()), value.clone());
            }
        }
    }
    worker
}

fn valid_address(value: &str) -> bool {
    if let Ok(address) = value.parse::<std::net::SocketAddr>() {
        return address.port() != 0;
    }
    value.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty()
            && host.len() <= 253
            && host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
            && port.parse::<u16>().is_ok_and(|port| port != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_only_selected_fields_and_prefers_the_remembered_router() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile.yml");
        let state = temp.path().join("worker-state.json");
        let data = temp.path().join("data");
        std::fs::write(
            &profile,
            "
- insert:
    - id: sekai-worker
      config:
        routerAddr: localhost:7421
        workerId: box
        autoConnect: true
- id: sekai-worker
  config:
    autoConnect: false
    apiKey: should-stay-in-dsh
",
        )
        .unwrap();
        std::fs::write(
            &state,
            r#"{"workers":{"box":{"lastRouterAddr":"[::1]:7423"}}}"#,
        )
        .unwrap();
        import(&data, &profile, Some(&state)).unwrap();
        assert!(import(&data, &profile, None).is_err());
        let store = Store::open(&data.join("sessions.sqlite3")).unwrap();
        let config = store.imported_worker().unwrap().unwrap();
        assert_eq!(config.id, "box");
        assert_eq!(config.address, "[::1]:7423");
        assert!(config.enabled);
        assert!(!config.auto_connect);
        assert!(
            !serde_json::to_string(&config)
                .unwrap()
                .contains("should-stay-in-dsh")
        );
    }
}
