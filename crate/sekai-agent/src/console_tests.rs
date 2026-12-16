use super::*;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use serde_json::{Value, json};
use std::time::Duration;
use tower::ServiceExt;

async fn request(
    app: &Router,
    path: &str,
    authenticated: bool,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().uri(path);
    if authenticated {
        builder = builder.header(header::AUTHORIZATION, "Bearer test-token");
    }
    let method = if body.is_some() { "POST" } else { "GET" };
    let body = body.map_or(Body::empty(), |value| Body::from(value.to_string()));
    let response = app
        .clone()
        .oneshot(
            builder
                .method(method)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn api(app: &Router, path: &str, body: Option<Value>) -> Value {
    let (status, value) = request(app, &format!("/api/{path}"), true, body).await;
    assert!(status.is_success(), "{path}: {status} {value}");
    value
}

async fn fake_model(Json(request): Json<Value>) -> Json<Value> {
    let messages = request["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let goal = messages
        .iter()
        .rfind(|message| message["role"] == "user")
        .unwrap();
    let calls = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .count();
    let tool = |name: &str, arguments: &str| {
        json!({
            "role": "assistant",
            "tool_calls": [{
                "id": format!("call-{calls}"),
                "type": "function",
                "function": { "name": name, "arguments": arguments }
            }]
        })
    };
    let patch = r#"{"files":[{"path":"notes.txt","contents":"updated"}]}"#;
    let command = r#"{"command":"echo verified","timeout_ms":3000}"#;
    let response = if goal["content"] == "Change notes and test" {
        match calls {
            0 => tool("apply_patch", patch),
            1 if !last["content"].as_str().unwrap().contains("plan_mode") => {
                tool("run_command", command)
            }
            _ => json!({ "role": "assistant", "content": last["content"] }),
        }
    } else if last["role"] == "tool" {
        json!({ "role": "assistant", "content": last["content"] })
    } else {
        tool("read", r#"{"path":"notes.txt"}"#)
    };
    Json(json!({ "model": "fake", "choices": [{ "message": response }] }))
}

async fn wait_for(app: &Router, path: &str, condition: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let value = api(app, path, None).await;
            if condition(&value) {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn console_isolates_workspaces_and_recovers_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("sessions.sqlite3");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/chat/completions", post(fake_model)),
        )
        .await
        .unwrap();
    });
    let config = AgentConfig {
        model: "fake".into(),
        max_steps: Some(3),
        ddl_ms: 1000,
        timeout_ms: None,
        temperature: 0.0,
        max_tokens: 256,
        context: Default::default(),
    };
    let store = Arc::new(Store::open(&database).unwrap());
    let changes = Arc::new(ConsoleEvents::new("test".into()));
    let state = Arc::new(Console {
        host: AgentHost::new(),
        store: store.clone(),
        workers: Workers::new(None, store, changes.clone()).unwrap(),
        changes,
        imported_worker: None,
        plugins: Arc::new(Plugins::open(&temp.path().join("plugins")).unwrap()),
        token: "test-token".into(),
        model: Some((LlmConfig::new(base_url, "fake", "fake"), config)),
        desktop_model: Mutex::new(None),
        desktop_profile: None,
        active: Mutex::new(Active::default()),
        finished: Notify::new(),
    });
    assert!(Store::open(&database).is_err());
    let http = app(state.clone());
    assert_eq!(request(&http, "/", false, None).await.0, StatusCode::OK);
    assert_eq!(
        request(&http, "/api/workspaces", false, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let mut sessions = Vec::new();
    for marker in ["first_workspace", "second_workspace"] {
        let path = temp.path().join(marker);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("notes.txt"), marker).unwrap();
        let workspace = api(&http, "workspaces", Some(json!({ "path": path }))).await;
        let list = format!("workspaces/{}/sessions", workspace["id"]);
        let session = api(&http, &list, Some(json!({ "title": marker }))).await;
        assert_eq!(api(&http, &list, None).await, json!([session]));
        sessions.push(session["id"].as_i64().unwrap());
    }
    for id in &sessions {
        let path = format!("sessions/{id}/runs");
        let input = json!({ "request_id": "once", "prompt": "Read notes" });
        let run = api(&http, &path, Some(input.clone())).await;
        assert_eq!(api(&http, &path, Some(input)).await["id"], run["id"]);
    }
    let mut cursors = Vec::new();
    for (id, marker) in sessions.iter().zip(["first_workspace", "second_workspace"]) {
        let path = format!("sessions/{id}");
        let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = api(&http, &path, None).await;
                if snapshot["runs"][0]["status"] != "running" {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(snapshot["runs"][0]["status"], "completed", "{snapshot}");
        assert_eq!(snapshot["runs"].as_array().unwrap().len(), 1);
        assert!(
            snapshot["messages"][1]["text"]
                .as_str()
                .unwrap()
                .contains(marker)
        );
        let events = api(&http, &format!("{path}/events?after=0"), None).await;
        let cursor = events["events"][0]["seq"].as_i64().unwrap();
        let missed = api(&http, &format!("{path}/events?after={cursor}"), None).await;
        assert_eq!(missed["events"][0]["status"], "completed");
        assert_eq!(missed["reset"], false);
        cursors.push(snapshot["cursor"].as_i64().unwrap());
    }
    let id = sessions[0];
    let invalid = api(
        &http,
        &format!("sessions/{id}/events?after={}", cursors[1]),
        None,
    )
    .await;
    assert_eq!(invalid["reset"], true);
    let path = format!("sessions/{id}");
    let work = api(
        &http,
        &format!("{path}/runs"),
        Some(json!({
            "request_id": "work", "prompt": "Change notes and test", "allow_changes": true
        })),
    )
    .await;
    let endpoint = format!("runs/{}/approval", work["id"]);
    let patch = wait_for(&http, &endpoint, |value| value["kind"] == "patch").await;
    assert!(patch["preview"].as_str().unwrap().contains("+updated"));
    let invalid = request(
        &http,
        &format!("/api/{endpoint}"),
        true,
        Some(json!({
            "id": "different", "approved": true
        })),
    )
    .await;
    assert_eq!(invalid.0, StatusCode::CONFLICT);
    api(
        &http,
        &endpoint,
        Some(json!({"id": patch["id"], "approved": true})),
    )
    .await;
    let command = wait_for(&http, &endpoint, |value| value["kind"] == "command").await;
    assert!(
        command["preview"]
            .as_str()
            .unwrap()
            .contains("echo verified")
    );
    api(
        &http,
        &endpoint,
        Some(json!({"id": command["id"], "approved": true})),
    )
    .await;
    let completed = wait_for(&http, &path, |value| {
        value["runs"][1]["status"] == "completed"
    })
    .await;
    let output = completed["messages"][3]["text"].as_str().unwrap();
    assert!(
        output.contains(r#""exit_code":0"#) && output.contains("verified"),
        "{output}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("first_workspace/notes.txt")).unwrap(),
        "updated"
    );

    api(
        &http,
        &format!("{path}/runs"),
        Some(json!({
            "request_id": "plan", "prompt": "Change notes and test"
        })),
    )
    .await;
    let completed = wait_for(&http, &path, |value| {
        value["runs"][2]["status"] == "completed"
    })
    .await;
    assert!(
        completed["messages"][5]["text"]
            .as_str()
            .unwrap()
            .contains("plan_mode")
    );
    let Some(store::Start::Created { run, history, .. }) =
        state.store.start(id, "in-flight", "next").unwrap()
    else {
        panic!("expected a new run");
    };
    assert_eq!(history[0].user, "Read notes");
    state.store.request_cancel(run.id).unwrap();
    drop(http);
    drop(state);
    server.abort();

    let reopened = Store::open(&database).unwrap();
    let snapshot = reopened.snapshot(id).unwrap().unwrap();
    assert_eq!(snapshot.runs[0].status, "completed");
    assert_eq!(snapshot.runs[3].status, "interrupted");
    assert_eq!(snapshot.messages.len(), 7);
    assert!(matches!(
        reopened.start(id, "in-flight", "next").unwrap(),
        Some(store::Start::Existing(run)) if run.status == "interrupted"
    ));
    assert!(matches!(
        reopened.start(id, "new-run", "continue").unwrap(),
        Some(store::Start::Created { .. })
    ));
}
