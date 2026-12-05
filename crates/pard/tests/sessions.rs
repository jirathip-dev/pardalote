#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "a test fails loudly on a broken setup"
)]

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use pard::store::{Store, StoreError};
use pard_model::types::{Block, Call, Item};
use serde_json::{Value, json};

fn home(name: &str) -> PathBuf {
    let home = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    if home.exists() {
        fs::remove_dir_all(&home).unwrap();
    }
    fs::create_dir_all(&home).unwrap();
    home
}

fn log(home: &std::path::Path, id: &str) -> PathBuf {
    home.join("sessions").join(format!("{id}.jsonl"))
}

fn text(items: &[Item]) -> String {
    serde_json::to_string(items).unwrap()
}

struct Pard {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Pard {
    fn start(home: &std::path::Path, env: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pard"))
            .env_clear()
            .env("PARD_HOME", home)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut pard = Self {
            child,
            stdin,
            stdout,
            next: 0,
        };
        let init = pard.call("initialize", &json!({"protocolVersion": 1}));
        assert_eq!(init["result"]["protocolVersion"], 1);
        pard
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        self.next += 1;
        let id = self.next;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{line}").unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(
                self.stdout.read_line(&mut line).unwrap(),
                0,
                "pard closed stdout"
            );
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id {
                return message;
            }
        }
    }

    fn new_session(&mut self, cwd: &std::path::Path, extra: &Value) -> Value {
        let mut params = json!({"cwd": cwd, "mcpServers": []});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.call("session/new", &params)
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

const DEEPSEEK: (&str, &str) = ("DEEPSEEK_API_KEY", "sk-test");

#[test]
fn initialize_offers_load_and_close_and_no_mcp() {
    let home = home("initialize");
    let mut pard = Pard::start(&home, &[DEEPSEEK]);
    let init = pard.call("initialize", &json!({"protocolVersion": 1}));
    let caps = &init["result"]["agentCapabilities"];
    assert_eq!(caps["loadSession"], true);
    assert!(caps["sessionCapabilities"]["close"].is_object());
    assert_eq!(caps["mcpCapabilities"]["http"], false);
    assert_eq!(caps["promptCapabilities"]["image"], false);
    let auth = pard.call("authenticate", &json!({"methodId": "none"}));
    assert_eq!(auth["error"]["code"], -32601);
    pard.kill();
}

#[test]
fn new_session_with_mcp_servers_is_refused_and_logs_nothing() {
    let home = home("mcp");
    let mut pard = Pard::start(&home, &[DEEPSEEK]);
    let server = json!({"name": "files", "command": "/bin/mcp-files", "args": [], "env": []});
    let answer = pard.new_session(&home, &json!({"mcpServers": [server]}));
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("pard: MCP servers are not supported"),
        "{answer}"
    );
    assert_eq!(fs::read_dir(home.join("sessions")).unwrap().count(), 0);
    pard.kill();
}

#[test]
fn new_session_without_a_key_is_an_auth_error() {
    let home = home("nokey");
    let mut pard = Pard::start(&home, &[]);
    let answer = pard.new_session(&home, &json!({}));
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("pard: auth:"), "{answer}");
    let mut pard2 = Pard::start(&home, &[("PARD_MODEL", "kimi/kimi-k3.1-pro"), DEEPSEEK]);
    let answer = pard2.new_session(&home, &json!({}));
    assert_eq!(
        answer["error"]["message"],
        "pard: auth: MOONSHOT_API_KEY is not set"
    );
    pard.kill();
    pard2.kill();
}

#[test]
fn load_after_a_kill_keeps_the_session_and_rewrites_nothing() {
    let home = home("kill");
    let cwd = home.join("project");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("AGENTS.md"), "Run just check.\n").unwrap();
    let env = [DEEPSEEK, ("PARD_MODEL", "deepseek/deepseek-flash")];
    let mut pard = Pard::start(&home, &env);
    let meta = json!({"_meta": {"pard": {"instructions": "Be brief."}}});
    let new = pard.new_session(&cwd, &meta);
    let id = new["result"]["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(
        new["result"]["configOptions"][0]["currentValue"],
        "deepseek/deepseek-flash"
    );
    let set = json!({"sessionId": id, "configId": "model", "value": "deepseek/deepseek-v4-pro"});
    let answer = pard.call("session/set_config_option", &set);
    assert_eq!(
        answer["result"]["configOptions"][0]["currentValue"],
        "deepseek/deepseek-v4-pro"
    );
    pard.kill();

    let before = fs::read(log(&home, &id)).unwrap();
    let mut pard = Pard::start(&home, &env);
    let load = json!({"sessionId": id, "cwd": "/elsewhere", "mcpServers": [], "_meta": {"pard": {"instructions": "x"}}});
    let answer = pard.call("session/load", &load);
    assert_eq!(
        answer["result"]["configOptions"][0]["currentValue"],
        "deepseek/deepseek-v4-pro"
    );
    assert_eq!(fs::read(log(&home, &id)).unwrap(), before);

    let session = Store::open(home.join("sessions"))
        .unwrap()
        .load(&id)
        .unwrap();
    assert_eq!(session.cwd(), cwd);
    assert!(session.preamble().contains("Run just check.\n"));
    assert!(session.preamble().ends_with("Be brief."));
    pard.kill();
}

#[test]
fn close_forgets_the_session_and_bad_ids_are_refused() {
    let home = home("close");
    let mut pard = Pard::start(&home, &[DEEPSEEK]);
    let id = pard.new_session(&home, &json!({}))["result"]["sessionId"].clone();
    let closed = pard.call("session/close", &json!({"sessionId": id}));
    assert!(closed["result"].is_object(), "{closed}");
    assert!(log(&home, id.as_str().unwrap()).exists());
    let set = json!({"sessionId": id, "configId": "model", "value": "deepseek/deepseek-flash"});
    let answer = pard.call("session/set_config_option", &set);
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("no open session")
    );
    for bad in ["../../etc/passwd", "6f1c1d6e-0000-4000-8000-000000000000"] {
        let load = json!({"sessionId": bad, "cwd": "/", "mcpServers": []});
        assert_eq!(pard.call("session/load", &load)["error"]["code"], -32602);
    }
    pard.kill();
}

#[test]
fn load_repairs_a_torn_line_and_an_unanswered_call_once() {
    let home = home("repair");
    let store = Store::open(home.join("sessions")).unwrap();
    let mut session = store
        .create(
            home.clone(),
            "deepseek/deepseek-flash".to_owned(),
            "pre".to_owned(),
        )
        .unwrap();
    let call = Call {
        id: "c1".to_owned(),
        tool: "shell".to_owned(),
        input: serde_json::value::RawValue::from_string(r#"{"command":  "ls"}"#.to_owned())
            .unwrap(),
    };
    session.push(Item::User("list it".to_owned())).unwrap();
    session
        .push(Item::Assistant(vec![Block::Call(call)]))
        .unwrap();
    let id = session.id().to_owned();
    let written = text(session.items());
    drop(session);
    let whole = fs::read(log(&home, &id)).unwrap();
    let mut file = OpenOptions::new()
        .append(true)
        .open(log(&home, &id))
        .unwrap();
    file.write_all(br#"{"t":"item","item":{"user":"half"#)
        .unwrap();

    let first = store.load(&id).unwrap();
    let repaired = fs::read(log(&home, &id)).unwrap();
    assert!(repaired.starts_with(&whole));
    assert_eq!(first.items().len(), 3);
    assert!(text(first.items()).starts_with(&written[..written.len() - 1]));
    assert!(text(first.items()).contains(r#"{"command":  "ls"}"#));
    assert!(text(&first.items()[2..]).contains(r#""text":"interrupted","failed":true"#));
    drop(first);

    let second = store.load(&id).unwrap();
    assert_eq!(text(second.items()), text(store.load(&id).unwrap().items()));
    assert_eq!(fs::read(log(&home, &id)).unwrap(), repaired);
}

#[test]
fn a_log_that_is_not_a_session_is_refused() {
    let home = home("corrupt");
    let store = Store::open(home.join("sessions")).unwrap();
    let id = "6f1c1d6e-0000-4000-8000-000000000001";
    fs::write(
        log(&home, id),
        "{\"t\":\"item\",\"item\":{\"user\":\"x\"}}\n",
    )
    .unwrap();
    assert!(matches!(store.load(id), Err(StoreError::Corrupt(_))));
}
