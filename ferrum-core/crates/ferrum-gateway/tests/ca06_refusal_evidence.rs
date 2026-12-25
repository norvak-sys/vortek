//! When a child refusal is attested as `rejected_by_child`. Mock child only.

use std::sync::{
    mpsc::{self, Sender},
    Arc, Mutex,
};
use std::time::Duration;
use std::{io, path::PathBuf};

use ferrum_gateway::jarvis::{
    EventPoll, IdentityMode, JarvisBridge, JarvisChild, JarvisConfig, JarvisEvent,
};
use serde_json::{json, Value};

struct Child {
    verified: bool,
    script: Vec<(&'static str, &'static str)>,
    lines: Arc<Mutex<Option<Sender<String>>>>,
}

impl JarvisChild for Child {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let request: Value = serde_json::from_str(line).unwrap();
        if request["op"] != "ask" {
            return Ok(());
        }
        for (event, code) in &self.script {
            let reply = json!({"id": request["id"], "event": event, "data": {"code": code, "message": "x", "text": "x"}});
            let _ = self.lines.lock().unwrap().as_ref().unwrap().send(reply.to_string());
        }
        Ok(())
    }
    fn kill(&mut self) {}
    fn provenance_verified(&self) -> bool {
        self.verified
    }
}

fn terminal(verified: bool, script: Vec<(&'static str, &'static str)>) -> JarvisEvent {
    let lines: Arc<Mutex<Option<Sender<String>>>> = Arc::default();
    let config = JarvisConfig {
        enabled: true,
        binary: Some(PathBuf::from("mock")),
        personal: false,
        allow_fcc: false,
        identity_mode: IdentityMode::Legacy,
    };
    let bridge = JarvisBridge::with_spawner(
        config,
        Arc::new(move || {
            let (tx, rx) = mpsc::channel();
            *lines.lock().unwrap() = Some(tx);
            let child = Child { verified, script: script.clone(), lines: lines.clone() };
            Ok((Box::new(child) as Box<dyn JarvisChild>, rx))
        }),
    );
    let mut ask = bridge.ask_channel("frage", false, false).expect("ask");
    for _ in 0..100 {
        if let Ok(EventPoll::Event(event)) = ask.poll_event(Duration::from_millis(50)) {
            if event.event == "error" {
                return event;
            }
        }
    }
    panic!("no terminal event");
}

fn evidence(verified: bool, script: Vec<(&'static str, &'static str)>) -> &'static str {
    terminal(verified, script).dispatch_evidence.as_str()
}

#[test]
fn only_a_verified_child_refusing_before_any_output_is_attested() {
    for code in ["denied", "privacy_denied"] {
        assert_eq!(evidence(true, vec![("error", code)]), "rejected_by_child", "{code}");
        assert_eq!(evidence(false, vec![("error", code)]), "unknown", "unverified {code}");
        assert_eq!(evidence(true, vec![("start", ""), ("error", code)]), "unknown", "after start {code}");
        assert_eq!(evidence(true, vec![("delta", ""), ("error", code)]), "unknown", "after delta {code}");
    }
    for code in ["worker_error", "busy", "mode_blocked", "model_unavailable"] {
        assert_eq!(evidence(true, vec![("error", code)]), "unknown", "{code}");
    }
}
