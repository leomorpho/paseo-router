//! Paseo's local WebSocket protocol, limited to the messages the router needs.
use crate::model::{Agent, Model, Report, Tail};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use tungstenite::{Error as WsError, Message, WebSocket};

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// The connection failed, so the outcome of a request is unknown.
    Lost(String),
    /// Paseo answered and refused.
    Rejected(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Lost(e) => write!(f, "connection lost: {e}"),
            Error::Rejected(e) => write!(f, "rejected: {e}"),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Target {
    /// Paseo provider ID.
    pub provider: String,
    pub model: String,
    pub mode: Option<String>,
    pub effort: Option<String>,
}

pub enum Event {
    Agent(Box<Agent>),
    Removed(String),
    Usage(Report),
}

/// Everything the engine may ask of Paseo. Tests replace it with a mock.
pub trait Paseo {
    fn tail(&mut self, agent: &str) -> Result<Tail>;
    fn usage(&mut self, force: bool, ids: &[String]) -> Result<Vec<Report>>;
    fn models(&mut self, provider: &str) -> Result<Vec<Model>>;
    /// Queues `text` once per `message_id`, moving the conversation to `switch` first when given.
    fn resume(&mut self, agent: &str, message_id: &str, text: &str, switch: Option<&Target>) -> Result<()>;
    fn profiles(&mut self) -> Result<Vec<Value>>;
    fn set_profiles(&mut self, profiles: Vec<Value>) -> Result<()>;
}

pub struct Client {
    ws: WebSocket<TcpStream>,
    events: VecDeque<Event>,
    next_id: u64,
    pub version: String,
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

fn lost(e: impl std::fmt::Display) -> Error {
    Error::Lost(e.to_string())
}

impl Client {
    pub fn connect(address: &str, client_id: &str) -> Result<Client> {
        let addr: std::net::SocketAddr = address.parse().map_err(lost)?;
        if !addr.ip().is_loopback() {
            return Err(Error::Rejected("paseo_address must be a loopback address".into()));
        }
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(lost)?;
        stream.set_read_timeout(Some(Duration::from_secs(10))).map_err(lost)?;
        stream.set_write_timeout(Some(Duration::from_secs(10))).map_err(lost)?;
        let (ws, _) = tungstenite::client(format!("ws://{address}/ws"), stream).map_err(lost)?;
        let mut client = Client { ws, events: VecDeque::new(), next_id: 0, version: String::new() };
        client.write(json!({
            "type": "hello", "clientId": client_id, "clientType": "cli", "protocolVersion": 1,
            "appVersion": "0.23.0",
            "capabilities": {
                "hello_rejection": true, "evolvable_hello_rejection": true, "all_providers": true,
                "explicit_event_subscriptions": true, "owned_subscriptions": true,
                "selective_agent_timeline": true, "bounded_timeline_pages": true,
                "timeline_notifications": true, "timeline_provider_switches": true
            }
        }))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Some(m) = client.read(deadline)? {
            if m["type"] == "hello.rejected" {
                return Err(Error::Rejected(format!("Paseo refused the connection: {}", m["reason"])));
            }
            let p = &m["message"]["payload"];
            if p["status"] == "server_info" {
                client.version = p["version"].as_str().unwrap_or("unknown").into();
                if p["features"]["imperativeProviderSwitch"] != true {
                    return Err(Error::Rejected(format!(
                        "Paseo {} cannot queue a provider switch; 0.23.0 or later is required",
                        client.version
                    )));
                }
                return Ok(client);
            }
        }
        Err(lost("no server_info within 10 s"))
    }

    fn write(&mut self, v: Value) -> Result<()> {
        self.ws.send(Message::text(v.to_string())).map_err(lost)
    }

    /// The next JSON message, or None at the deadline.
    fn read(&mut self, deadline: Instant) -> Result<Option<Value>> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.ws.get_ref().set_read_timeout(Some(left)).map_err(lost)?;
            match self.ws.read() {
                Ok(Message::Text(t)) => return serde_json::from_str(&t).map(Some).map_err(lost),
                Ok(Message::Close(_)) => return Err(lost("closed by Paseo")),
                Ok(_) => {}
                Err(WsError::Io(e))
                    if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(lost(e)),
            }
        }
    }

    fn event(m: &Value) -> Option<Event> {
        let m = &m["message"];
        let p = &m["payload"];
        match m["type"].as_str()? {
            "agent_update" if p["kind"] == "remove" => Some(Event::Removed(p["agentId"].as_str()?.into())),
            "agent_update" => Agent::parse(&p["agent"]).map(|a| Event::Agent(Box::new(a))),
            "status" if p["status"] == "usage_report_changed" => Report::parse(&p["report"]).map(Event::Usage),
            _ => None,
        }
    }

    /// Sends a request and hands every reply to `on` until it returns a value.
    fn request<T>(&mut self, mut msg: Value, mut on: impl FnMut(&str, &Value) -> Option<Result<T>>) -> Result<T> {
        self.next_id += 1;
        let id = format!("r{}", self.next_id);
        msg["requestId"] = json!(id);
        self.write(json!({ "type": "session", "message": msg }))?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        while let Some(m) = self.read(deadline)? {
            let p = &m["message"]["payload"];
            if p["requestId"] == json!(id) {
                let kind = m["message"]["type"].as_str().unwrap_or("");
                if kind == "rpc_error" {
                    return Err(Error::Rejected(p["error"].as_str().unwrap_or("rpc error").into()));
                }
                if let Some(result) = on(kind, p) {
                    return result;
                }
            } else if let Some(e) = Self::event(&m) {
                self.events.push_back(e);
            }
        }
        Err(lost("no reply within 30 s"))
    }

    pub fn next_event(&mut self, wait: Duration) -> Result<Option<Event>> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(e) = self.events.pop_front() {
                return Ok(Some(e));
            }
            match self.read(deadline)? {
                Some(m) => self.events.extend(Self::event(&m)),
                None => return Ok(None),
            }
        }
    }

    /// Fails when the connection died without closing, which a write to a dead socket reveals.
    pub fn ping(&mut self) -> Result<()> {
        self.write(json!({ "type": "ping" }))
    }

    pub fn subscribe_usage(&mut self) -> Result<()> {
        self.request(
            json!({ "type": "session.events.set_subscription.request", "events": ["status.usage_report_changed"] }),
            |_, _| Some(Ok(())),
        )
    }

    /// Lists every unarchived conversation. `subscribe` also starts `agent_update` events.
    pub fn agents(&mut self, subscribe: bool) -> Result<Vec<Agent>> {
        let (mut agents, mut cursor) = (Vec::new(), Value::Null);
        loop {
            let mut msg = json!({ "type": "fetch_agents_request", "page": { "limit": 100 } });
            if cursor.is_string() {
                msg["page"]["cursor"] = cursor.clone();
            } else if subscribe {
                msg["subscribe"] = json!({});
            }
            cursor = self.request(msg, |_, p| {
                let entries = p["entries"].as_array().into_iter().flatten();
                agents.extend(entries.filter_map(|e| Agent::parse(&e["agent"])));
                Some(Ok(p["pageInfo"]["nextCursor"].clone()))
            })?;
            if !cursor.is_string() {
                return Ok(agents);
            }
        }
    }
}

impl Paseo for Client {
    fn tail(&mut self, agent: &str) -> Result<Tail> {
        self.request(
            json!({ "type": "fetch_agent_timeline_request", "agentId": agent, "direction": "tail", "limit": 40 }),
            |_, p| {
                Some(match (p["error"].as_str(), Tail::parse(p)) {
                    (Some(e), _) => Err(Error::Rejected(e.into())),
                    (None, Some(tail)) => Ok(tail),
                    (None, None) => Err(Error::Rejected("unreadable conversation history".into())),
                })
            },
        )
    }

    fn usage(&mut self, force: bool, ids: &[String]) -> Result<Vec<Report>> {
        let mut msg = json!({ "type": "usage.list_reports.request", "forceRefresh": force });
        if !ids.is_empty() {
            msg["reportIds"] = json!(ids);
        }
        let mut reports = Vec::new();
        self.request(msg, |kind, p| {
            if kind == "usage.list_reports.update" {
                reports.extend(Report::parse(&p["report"]));
                return None;
            }
            Some(p["error"].as_str().map_or(Ok(()), |e| Err(Error::Rejected(e.into()))))
        })?;
        Ok(reports)
    }

    fn models(&mut self, provider: &str) -> Result<Vec<Model>> {
        self.request(json!({ "type": "list_provider_models_request", "provider": provider }), |_, p| {
            if let Some(e) = p["error"].as_str() {
                return Some(Err(Error::Rejected(e.into())));
            }
            let models = p["models"].as_array().into_iter().flatten();
            Some(Ok(models
                .filter_map(|m| {
                    let efforts = m["thinkingOptions"].as_array().into_iter().flatten();
                    Some(Model {
                        id: m["id"].as_str()?.into(),
                        efforts: efforts.filter_map(|o| o["id"].as_str().map(Into::into)).collect(),
                    })
                })
                .collect()))
        })
    }

    fn resume(&mut self, agent: &str, message_id: &str, text: &str, switch: Option<&Target>) -> Result<()> {
        let mut msg = json!({
            "type": "send_agent_message_request", "agentId": agent, "text": text,
            "messageId": message_id, "activeTurnBehavior": "queue"
        });
        if let Some(t) = switch {
            msg["providerSwitch"] = json!({
                "provider": t.provider, "model": t.model, "modeId": t.mode, "thinkingOptionId": t.effort
            });
        }
        self.request(msg, |_, p| {
            Some(if p["accepted"] == true {
                Ok(())
            } else {
                Err(Error::Rejected(p["error"].as_str().unwrap_or("not accepted").into()))
            })
        })
    }

    fn profiles(&mut self) -> Result<Vec<Value>> {
        self.request(json!({ "type": "get_daemon_config_request" }), |_, p| {
            Some(Ok(p["config"]["agentProfiles"].as_array().cloned().unwrap_or_default()))
        })
    }

    fn set_profiles(&mut self, profiles: Vec<Value>) -> Result<()> {
        self.request(
            json!({ "type": "set_daemon_config_request", "config": { "agentProfiles": profiles } }),
            |_, _| Some(Ok(())),
        )
    }
}
