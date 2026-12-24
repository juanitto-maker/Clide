//! The agent loop against a local stand-in for a model API.

use clide::agent::Agent;
use clide::config::Config;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Answers with `replies` in order and keeps every request body.
async fn model_api(replies: Vec<Value>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        let mut replies = replies.into_iter();
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut data = Vec::new();
            let mut buf = [0u8; 8192];
            let body = loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                data.extend_from_slice(&buf[..n]);
                if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    if let Ok(v) = serde_json::from_slice::<Value>(&data[end + 4..]) {
                        break v;
                    }
                }
                if n == 0 {
                    break Value::Null;
                }
            };
            log.lock().unwrap().push(body);
            let reply = replies.next().unwrap_or(Value::Null).to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = sock.write_all(http.as_bytes()).await;
        }
    });
    (base, seen)
}

#[tokio::test]
async fn every_parallel_tool_call_runs_and_is_answered() {
    let home = std::env::temp_dir().join(format!("clide-loop-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    // This test is alone in its process, so changing HOME is safe.
    std::env::set_var("HOME", &home);

    let call = |id: &str, cmd: &str| {
        json!({"id": id, "type": "function",
               "function": {"name": "run_command", "arguments": json!({"command": cmd}).to_string()}})
    };
    let (base, seen) = model_api(vec![
        json!({"choices": [{"message": {"content": null,
               "tool_calls": [call("a", "echo first-$((1+1))"), call("", "echo second-$((2+2))")]}}]}),
        json!({"choices": [{"message": {"content": "done"}}]}),
    ])
    .await;

    let mut config: Config = serde_yaml::from_str(&format!(
        "matrix_homeserver: x\n\
         matrix_user: x\n\
         matrix_access_token: x\n\
         matrix_room_id: x\n\
         gemini_api_key: \"\"\n\
         require_confirmation: false\n\
         authorized_users: []\n\
         enable_reflection: false\n\
         enable_fact_extraction: false\n\
         providers:\n  - name: Mock\n    api_type: openai\n    api_base: {base}\n    api_key_env: MOCK_KEY\n    model: m\n"
    ))
    .unwrap();
    config.secrets.insert("MOCK_KEY".into(), "k".into());

    let mut agent = Agent::new(&config);
    let answer = agent.run("say two things", "tester", None, None).await.unwrap();
    assert_eq!(answer, "done");

    let requests = seen.lock().unwrap();
    let messages = requests[1]["messages"].as_array().unwrap();
    let results: Vec<&Value> = messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(results.len(), 2);
    assert!(results[0]["content"].as_str().unwrap().contains("first-2"));
    assert!(results[1]["content"].as_str().unwrap().contains("second-4"));
    assert_eq!(results[1]["tool_call_id"], "call_0_1");
    let _ = std::fs::remove_dir_all(&home);
}
