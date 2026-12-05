//! WebSocket relay hub for paired mod clients.
//!
//! Port of `panel/internal/relay/hub.go`: authenticated sockets, the hello and
//! welcome handshake, coalesced telemetry, command correlation, panel requests,
//! replacement connections, heartbeat shutdown, and an SSE notification stream.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::crypto::{hash_token, random_token};
use crate::error::Error;
use crate::model::{Command, Telemetry};
use crate::protocol;
use crate::store::Store;

pub const HEARTBEAT_SECONDS: i64 = 20;
pub const TELEMETRY_MIN_INTERVAL: Duration = Duration::from_secs(1);
pub const MAX_MESSAGE_BYTES: usize = 32_768;
pub const PANEL_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_PANEL_IN_FLIGHT: usize = 8;

const HEARTBEAT_SWEEP: Duration = Duration::from_secs(5);
const TELEMETRY_FLUSH: Duration = Duration::from_secs(1);
const PERSIST_EVERY: Duration = Duration::from_secs(5);
const MAX_READ_BYTES: usize = 1 << 20;
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const CLIENT_SILENCE: Duration = Duration::from_secs(80);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_BUFFER: usize = 16;
const COMMAND_TTL: Duration = Duration::from_secs(30);
const PANEL_EXPIRY: Duration = Duration::from_secs(10);

const CLOSE_GOING_AWAY: u16 = 1001;
const CLOSE_INTERNAL: u16 = 1011;
const CLOSE_PROTOCOL: u16 = 4400;
const CLOSE_FORBIDDEN: u16 = 4403;
const CLOSE_HEARTBEAT: u16 = 4408;
const CLOSE_REPLACED: u16 = 4409;

const WELCOME_COMMANDS: &[&str] = &["pause", "resume", "snapshot", "panel"];

static ID_FALLBACK: AtomicU64 = AtomicU64::new(1);

type OnConnect = Arc<dyn Fn(i64) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum RelayError {
    Offline,
    Timeout,
    Busy,
    NoPanel,
    Store(String),
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            RelayError::Offline => "relay: client is offline",
            RelayError::Timeout => "relay: panel request timed out",
            RelayError::Busy => "relay: panel request limit reached",
            RelayError::NoPanel => "relay: client does not support the panel",
            RelayError::Store(message) => message,
        })
    }
}

impl std::error::Error for RelayError {}

impl From<Error> for RelayError {
    fn from(error: Error) -> Self {
        RelayError::Store(error.to_string())
    }
}

/// Decoded panel response returned to the web layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelResult {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub encoding: String,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub heartbeat_seconds: i64,
    pub telemetry_min_interval: Duration,
    pub max_message_bytes: usize,
    pub panel_timeout: Duration,
    pub max_panel_in_flight: usize,
    pub ranking_salt: String,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            heartbeat_seconds: HEARTBEAT_SECONDS,
            telemetry_min_interval: TELEMETRY_MIN_INTERVAL,
            max_message_bytes: MAX_MESSAGE_BYTES,
            panel_timeout: PANEL_TIMEOUT,
            max_panel_in_flight: MAX_PANEL_IN_FLIGHT,
            ranking_salt: String::new(),
        }
    }
}

impl Options {
    fn normalize(mut self) -> Self {
        if self.heartbeat_seconds <= 0 {
            self.heartbeat_seconds = HEARTBEAT_SECONDS;
        }
        if self.telemetry_min_interval.is_zero() {
            self.telemetry_min_interval = TELEMETRY_MIN_INTERVAL;
        }
        if self.max_message_bytes == 0 {
            self.max_message_bytes = MAX_MESSAGE_BYTES;
        }
        if self.panel_timeout.is_zero() {
            self.panel_timeout = PANEL_TIMEOUT;
        }
        if self.max_panel_in_flight == 0 {
            self.max_panel_in_flight = MAX_PANEL_IN_FLIGHT;
        }
        self
    }
}

/// Owns the live installations and their sockets.
pub struct RelayHub {
    store: Arc<Store>,
    opts: Options,
    clients: Mutex<HashMap<i64, Arc<Client>>>,
    stopping: AtomicBool,
    started: AtomicBool,
    stop: watch::Sender<bool>,
    updates: broadcast::Sender<()>,
    on_connect: Mutex<Option<OnConnect>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    active: AtomicUsize,
    active_notify: tokio::sync::Notify,
    command_ttl: Duration,
    telemetry_flush: Duration,
    persist_every: Duration,
}

/// One live socket. All outbound frames pass through `send`; `closed` tells
/// every waiter that this socket has been replaced, swept, or disconnected.
struct Client {
    id: i64,
    send: mpsc::Sender<Outbound>,
    closed: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
    last_seen: AtomicI64,
    pending: Mutex<Pending>,
    command_ids: Mutex<HashSet<String>>,
    telemetry: Mutex<TelemetryQueue>,
}

struct Pending {
    answers: HashMap<String, oneshot::Sender<Option<PanelResult>>>,
    closed: bool,
}

#[derive(Default)]
struct TelemetryQueue {
    pending: Option<Telemetry>,
    last_at: Option<Instant>,
}

enum Outbound {
    Text(String),
    Close(CloseFrame),
    Pong(Vec<u8>),
}

impl RelayHub {
    /// Builds the hub and clears stale persisted presence flags (`NewHub`).
    pub fn new(store: Arc<Store>, options: Options) -> RelayHub {
        let _ = store.clear_online();
        let (stop, _) = watch::channel(false);
        let (updates, _) = broadcast::channel(16);
        RelayHub {
            store,
            opts: options.normalize(),
            clients: Mutex::new(HashMap::new()),
            stopping: AtomicBool::new(false),
            started: AtomicBool::new(false),
            stop,
            updates,
            on_connect: Mutex::new(None),
            tasks: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            active_notify: tokio::sync::Notify::new(),
            command_ttl: COMMAND_TTL,
            telemetry_flush: TELEMETRY_FLUSH,
            persist_every: PERSIST_EVERY,
        }
    }

    /// Registers the post-hello warm-up callback (`SetOnConnect`).
    pub fn set_on_connect(&self, callback: OnConnect) {
        *lock(&self.on_connect) = Some(callback);
    }

    /// Starts the heartbeat, telemetry, and persistence loops once.
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut handles = lock(&self.tasks);

        let mut stop = self.stop.subscribe();
        let hub = Arc::clone(self);
        handles.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() { break; }
                    }
                    _ = tokio::time::sleep(HEARTBEAT_SWEEP) => hub.sweep().await,
                }
            }
        }));

        let mut stop = self.stop.subscribe();
        let hub = Arc::clone(self);
        handles.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() { break; }
                    }
                    _ = tokio::time::sleep(hub.telemetry_flush) => hub.flush_telemetry(),
                }
            }
        }));

        let mut stop = self.stop.subscribe();
        let hub = Arc::clone(self);
        handles.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() { break; }
                    }
                    _ = tokio::time::sleep(hub.persist_every) => {
                        let _ = hub.store.save_now();
                    }
                }
            }
        }));
    }

    /// Stops loops, closes sockets, flushes coalesced telemetry, and saves.
    pub async fn stop(self: &Arc<Self>) {
        self.stopping.store(true, Ordering::SeqCst);
        self.stop.send_replace(true);
        let tasks: Vec<_> = std::mem::take(&mut *lock(&self.tasks));
        for task in tasks {
            let _ = task.await;
        }

        let clients: Vec<Arc<Client>> = {
            let mut map = lock(&self.clients);
            let clients = map.values().cloned().collect();
            for id in map.keys() {
                let _ = self.store.set_online(*id, false, SystemTime::now());
            }
            map.clear();
            clients
        };
        for client in &clients {
            client
                .close_with(CLOSE_GOING_AWAY, "server shutting down")
                .await;
            client.fail_pending();
            let _ = client.fail_commands(&self.store);
            self.flush_client(client);
        }
        let deadline = tokio::time::Instant::now() + WRITE_TIMEOUT;
        while self.active.load(Ordering::SeqCst) != 0 && tokio::time::Instant::now() < deadline {
            let _ = tokio::time::timeout(Duration::from_millis(20), self.active_notify.notified())
                .await;
        }
        let _ = self.store.save_now();
    }

    /// Returns a subscriber for dashboard change notifications.
    pub fn updates(&self) -> broadcast::Receiver<()> {
        self.updates.subscribe()
    }

    /// Whether an installation currently has a live socket.
    pub fn online(&self, id: i64) -> bool {
        lock(&self.clients).contains_key(&id)
    }

    /// Closes one installation's socket and marks it offline (`CloseInstallation`).
    pub async fn close_installation(&self, id: i64, code: u16, reason: &str) {
        let code = if (3000..=4999).contains(&code) {
            code
        } else {
            CLOSE_FORBIDDEN
        };
        let client = {
            let mut clients = lock(&self.clients);
            let client = clients.remove(&id);
            let _ = self.store.set_online(id, false, SystemTime::now());
            client
        };
        if let Some(client) = client {
            client.close_with(code, reason).await;
            client.fail_pending();
            let _ = client.fail_commands(&self.store);
            self.flush_client(&client);
            self.notify();
        }
    }

    /// Authenticates and upgrades one client socket (`ServeWS`).
    pub async fn serve_ws(self: Arc<Self>, ws: WebSocketUpgrade, headers: HeaderMap) -> Response {
        let Some(credential) = bearer_credential(&headers) else {
            return unauthorized();
        };
        let Some(installation) = self
            .store
            .installation_by_credential(&hash_token(&credential))
        else {
            return unauthorized();
        };
        let browser_origin = headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|origin| !origin.is_empty());
        ws.on_upgrade(move |socket| async move {
            self.run_socket(socket, installation.id, browser_origin)
                .await;
        })
    }

    async fn run_socket(
        self: &Arc<Self>,
        socket: WebSocket,
        installation_id: i64,
        browser_origin: bool,
    ) {
        let (mut sink, mut stream) = socket.split();
        if browser_origin {
            let _ = sink
                .send(Message::Close(Some(close_frame(
                    CLOSE_FORBIDDEN,
                    "origin not allowed",
                ))))
                .await;
            return;
        }
        if self.stopping.load(Ordering::SeqCst) {
            let _ = sink
                .send(Message::Close(Some(close_frame(
                    CLOSE_GOING_AWAY,
                    "server shutting down",
                ))))
                .await;
            return;
        }

        let (send, receive) = mpsc::channel(SEND_BUFFER);
        let (closed, closed_rx) = watch::channel(false);
        let client = Arc::new(Client {
            id: installation_id,
            send,
            closed,
            closed_rx,
            last_seen: AtomicI64::new(unix_millis()),
            pending: Mutex::new(Pending {
                answers: HashMap::new(),
                closed: false,
            }),
            command_ids: Mutex::new(HashSet::new()),
            telemetry: Mutex::new(TelemetryQueue::default()),
        });

        let old = {
            let mut clients = lock(&self.clients);
            if self.stopping.load(Ordering::SeqCst) {
                drop(clients);
                let _ = sink
                    .send(Message::Close(Some(close_frame(
                        CLOSE_GOING_AWAY,
                        "server shutting down",
                    ))))
                    .await;
                return;
            }
            let old = clients.insert(installation_id, Arc::clone(&client));
            let _ = self
                .store
                .set_online(installation_id, true, SystemTime::now());
            old
        };
        self.active.fetch_add(1, Ordering::SeqCst);
        let _guard = ActiveGuard {
            hub: Arc::clone(self),
        };
        let writer_client = Arc::clone(&client);
        tokio::spawn(async move {
            writer_loop(writer_client, receive, sink).await;
        });

        if let Some(old) = old {
            old.close_with(CLOSE_REPLACED, "replaced by a newer connection")
                .await;
            old.fail_pending();
            let _ = old.fail_commands(&self.store);
            self.flush_client(&old);
        }
        self.notify();

        let hello = tokio::time::timeout(HELLO_TIMEOUT, stream.next()).await;
        let data = match hello {
            Ok(Some(Ok(Message::Text(text)))) => text.to_string(),
            Ok(Some(Ok(Message::Binary(bytes)))) => String::from_utf8_lossy(&bytes).into_owned(),
            _ => {
                self.drop_client(&client).await;
                return;
            }
        };
        if data.len() > MAX_READ_BYTES {
            client
                .close_with(CLOSE_PROTOCOL, "protocol 1 required")
                .await;
            self.drop_client(&client).await;
            return;
        }
        client.last_seen.store(unix_millis(), Ordering::SeqCst);
        let Ok(hello) = serde_json::from_str::<Hello>(&data) else {
            client
                .close_with(CLOSE_PROTOCOL, "protocol 1 required")
                .await;
            self.drop_client(&client).await;
            return;
        };
        if hello.kind != "hello"
            || !hello.protocols.contains(&1)
            || !protocol::valid_caps(&hello.capabilities)
        {
            client
                .close_with(CLOSE_PROTOCOL, "protocol 1 required")
                .await;
            self.drop_client(&client).await;
            return;
        }
        if self
            .store
            .set_capabilities(installation_id, &hello.capabilities)
            .is_err()
        {
            client
                .close_with(CLOSE_INTERNAL, "capabilities unavailable")
                .await;
            self.drop_client(&client).await;
            return;
        }
        if !client
            .send_json(&welcome(installation_id, &self.opts))
            .await
        {
            self.drop_client(&client).await;
            return;
        }
        let callback = lock(&self.on_connect).clone();
        if let Some(callback) = callback {
            tokio::spawn(async move {
                callback(installation_id);
            });
        }

        let mut closed = client.closed_rx.clone();
        loop {
            tokio::select! {
                biased;
                _ = wait_closed(&mut closed) => break,
                message = stream.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            if text.len() > MAX_READ_BYTES { break; }
                            client.last_seen.store(unix_millis(), Ordering::SeqCst);
                            self.handle_frame(&client, text.as_bytes()).await;
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            if bytes.len() > MAX_READ_BYTES { break; }
                            client.last_seen.store(unix_millis(), Ordering::SeqCst);
                            self.handle_frame(&client, &bytes).await;
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = client.send_pong(payload.to_vec()).await;
                        }
                        Some(Ok(Message::Pong(_))) => {
                            client.last_seen.store(unix_millis(), Ordering::SeqCst);
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    }
                }
            }
        }
        self.drop_client(&client).await;
    }

    async fn drop_client(&self, client: &Client) {
        client.mark_closed();
        {
            let mut clients = lock(&self.clients);
            if clients
                .get(&client.id)
                .is_some_and(|current| std::ptr::eq(Arc::as_ptr(current), client))
            {
                clients.remove(&client.id);
                let _ = self.store.set_online(client.id, false, SystemTime::now());
            }
        }
        client.fail_pending();
        let _ = client.fail_commands(&self.store);
        self.flush_client(client);
        self.notify();
    }

    async fn handle_frame(&self, client: &Client, data: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(data) else {
            let _ = client.send_json(&error_frame("invalid frame")).await;
            return;
        };
        let Some(object) = value.as_object() else {
            let _ = client.send_json(&error_frame("invalid frame")).await;
            return;
        };
        let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "ping" => {
                let mut pong = json!({"type": "pong"});
                if let Some(at) = object.get("at")
                    && at.is_number()
                {
                    pong["at"] = at.clone();
                }
                let _ = client.send_json(&pong).await;
            }
            "telemetry" => match protocol::parse_telemetry(data) {
                Ok(telemetry) => self.queue_telemetry(client, telemetry),
                Err(protocol::TelemetryError::Sensitive) => {
                    let _ = client
                        .send_json(&error_frame(
                            "telemetry looks like a credential or a local path and was refused",
                        ))
                        .await;
                }
                Err(_) => {
                    let _ = client
                        .send_json(&error_frame("telemetry frame refused"))
                        .await;
                }
            },
            "ack" => {
                if let Some(id) = object.get("id").and_then(Value::as_str)
                    && self
                        .store
                        .transition_command(id, client.id, &["delivered"], "received", "")
                {
                    self.notify();
                }
            }
            "result" => {
                let id = object.get("id").and_then(Value::as_str).unwrap_or("");
                let status = object.get("status").and_then(Value::as_str).unwrap_or("");
                if !id.is_empty() && (status == "completed" || status == "rejected") {
                    let raw = object.get("reason").and_then(Value::as_str).unwrap_or("");
                    let reason = safe_reason(raw);
                    if self
                        .store
                        .transition_command(id, client.id, &["received"], status, &reason)
                    {
                        self.notify();
                    }
                }
            }
            "panel_result" => self.handle_panel_result(client, &value).await,
            "pong" | "error" => {}
            _ => {
                let _ = client
                    .send_json(&error_frame("unsupported frame type"))
                    .await;
            }
        }
    }

    async fn handle_panel_result(&self, client: &Client, value: &Value) {
        let Some(id) = value.get("id").and_then(Value::as_str) else {
            return;
        };
        if id.is_empty() {
            return;
        }
        let status = panel_status(value.get("status"));
        let content_type = value
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let body = value
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .as_bytes()
            .to_vec();
        let encoding = value
            .get("encoding")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        client.resolve_panel(
            id,
            PanelResult {
                status,
                content_type,
                body,
                encoding,
            },
        );
    }

    /// Sends one stored command to an online installation.
    pub async fn send_command(
        self: &Arc<Self>,
        id: i64,
        command: &str,
    ) -> Result<String, RelayError> {
        let client = lock(&self.clients)
            .get(&id)
            .cloned()
            .ok_or(RelayError::Offline)?;
        let installation = self.store.installation(id).ok_or(RelayError::Offline)?;
        let now = SystemTime::now();
        let now_ms = unix_millis_from(now);
        let command_id = new_id("cmd_");
        let record = Command {
            id: command_id.clone(),
            installation_id: id,
            discord_id: installation.discord_id,
            command: command.to_owned(),
            created_at: now_ms,
            expires_at: now_ms + self.command_ttl.as_millis() as i64,
            state: "accepted".into(),
            reason: String::new(),
        };
        self.store
            .add_command(record.clone(), now)
            .map_err(RelayError::from)?;
        client.track_command(&command_id);
        if !self
            .store
            .transition_command(&command_id, id, &["accepted"], "delivered", "")
        {
            client.untrack_command(&command_id);
            return Err(RelayError::Store(
                "relay: command state could not be recorded".into(),
            ));
        }
        let frame = json!({
            "type": "command",
            "id": &command_id,
            "command": command,
            "createdAt": record.created_at,
            "expiresAt": record.expires_at,
        });
        if !client.send_json(&frame).await {
            client.untrack_command(&command_id);
            if self
                .store
                .transition_command(&command_id, id, &["delivered"], "unknown", "")
            {
                self.notify();
            }
            return Err(RelayError::Offline);
        }
        self.notify();

        let hub = Arc::clone(self);
        let client = Arc::clone(&client);
        let ttl = self.command_ttl;
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            if hub.store.transition_command(
                &command_id,
                id,
                &["accepted", "delivered", "received"],
                "expired",
                "",
            ) {
                client.untrack_command(&command_id);
                hub.notify();
            }
        });
        Ok(record.id)
    }

    /// Sends one panel frame and waits for the matching result (`PanelRequest`).
    pub async fn panel_request(
        self: &Arc<Self>,
        id: i64,
        frame: Value,
    ) -> Result<PanelResult, RelayError> {
        let client = lock(&self.clients)
            .get(&id)
            .cloned()
            .ok_or(RelayError::Offline)?;
        let installation = self.store.installation(id).ok_or(RelayError::Offline)?;
        let capabilities = installation.capabilities.unwrap_or_default();
        if !capabilities.iter().any(|cap| cap == "panel") {
            return Err(RelayError::NoPanel);
        }
        let request_id = new_id("pr_");
        let mut out = if frame.is_object() { frame } else { json!({}) };
        out["type"] = json!("panel");
        out["id"] = json!(request_id);
        out["expiresAt"] = json!(unix_millis() + PANEL_EXPIRY.as_millis() as i64);

        let (answer_tx, mut answer_rx) = oneshot::channel();
        client.register_pending(&request_id, answer_tx, self.opts.max_panel_in_flight)?;
        if !client.send_json(&out).await {
            client.forget_pending(&request_id);
            return Err(RelayError::Offline);
        }
        let mut closed = client.closed_rx.clone();
        let timeout = tokio::time::sleep(self.opts.panel_timeout);
        tokio::pin!(timeout);
        let answer = tokio::select! {
            answer = &mut answer_rx => answer.ok().flatten(),
            _ = &mut timeout => {
                client.forget_pending(&request_id);
                return Err(RelayError::Timeout);
            }
            _ = wait_closed(&mut closed) => {
                client.forget_pending(&request_id);
                return Err(RelayError::Offline);
            }
        };
        client.forget_pending(&request_id);
        let mut answer = answer.ok_or(RelayError::Offline)?;
        if answer.encoding == "base64" {
            answer.body = decode_panel_body(&answer.body)?;
        }
        Ok(answer)
    }
}

impl RelayHub {
    fn queue_telemetry(&self, client: &Client, telemetry: Telemetry) {
        let now = Instant::now();
        {
            let mut queue = lock(&client.telemetry);
            if queue
                .last_at
                .is_some_and(|last| now.duration_since(last) < self.opts.telemetry_min_interval)
            {
                queue.pending = Some(telemetry);
                return;
            }
            queue.pending = None;
            queue.last_at = Some(now);
        }
        if self
            .store
            .set_telemetry(client.id, Some(&telemetry), SystemTime::now())
            .is_ok()
        {
            self.notify();
        }
    }

    fn flush_client(&self, client: &Client) {
        let telemetry = {
            let mut queue = lock(&client.telemetry);
            let telemetry = queue.pending.take();
            if telemetry.is_some() {
                queue.last_at = Some(Instant::now());
            }
            telemetry
        };
        let Some(telemetry) = telemetry else {
            return;
        };
        if self
            .store
            .set_telemetry(client.id, Some(&telemetry), SystemTime::now())
            .is_ok()
        {
            self.notify();
        }
    }

    fn flush_telemetry(&self) {
        let clients: Vec<_> = lock(&self.clients).values().cloned().collect();
        for client in clients {
            self.flush_client(&client);
        }
    }

    async fn sweep(&self) {
        let cutoff = unix_millis() - CLIENT_SILENCE.as_millis() as i64;
        let stale: Vec<_> = lock(&self.clients)
            .values()
            .filter(|client| client.last_seen.load(Ordering::SeqCst) < cutoff)
            .cloned()
            .collect();
        for client in stale {
            client.close_with(CLOSE_HEARTBEAT, "no heartbeat").await;
        }
    }

    fn notify(&self) {
        let _ = self.updates.send(());
    }
}

impl Client {
    async fn send_json(&self, value: &Value) -> bool {
        let Ok(text) = serde_json::to_string(value) else {
            return false;
        };
        let mut closed = self.closed_rx.clone();
        if *closed.borrow() {
            return false;
        }
        tokio::select! {
            result = self.send.send(Outbound::Text(text)) => result.is_ok(),
            _ = wait_closed(&mut closed) => false,
        }
    }

    async fn send_pong(&self, payload: Vec<u8>) -> bool {
        let mut closed = self.closed_rx.clone();
        tokio::select! {
            result = self.send.send(Outbound::Pong(payload)) => result.is_ok(),
            _ = wait_closed(&mut closed) => false,
        }
    }

    async fn close_with(&self, code: u16, reason: &str) {
        let frame = close_frame(code, reason);
        let _ = tokio::time::timeout(WRITE_TIMEOUT, self.send.send(Outbound::Close(frame))).await;
        self.mark_closed();
    }

    fn mark_closed(&self) {
        self.closed.send_replace(true);
    }

    fn register_pending(
        &self,
        id: &str,
        answer: oneshot::Sender<Option<PanelResult>>,
        limit: usize,
    ) -> Result<(), RelayError> {
        let mut pending = lock(&self.pending);
        if pending.closed {
            return Err(RelayError::Offline);
        }
        if pending.answers.len() >= limit {
            return Err(RelayError::Busy);
        }
        pending.answers.insert(id.to_owned(), answer);
        Ok(())
    }

    fn forget_pending(&self, id: &str) {
        lock(&self.pending).answers.remove(id);
    }

    fn resolve_panel(&self, id: &str, result: PanelResult) {
        let sender = lock(&self.pending).answers.remove(id);
        if let Some(sender) = sender {
            let _ = sender.send(Some(result));
        }
    }

    fn fail_pending(&self) {
        let answers = {
            let mut pending = lock(&self.pending);
            if pending.closed {
                return;
            }
            pending.closed = true;
            std::mem::take(&mut pending.answers)
        };
        for (_, sender) in answers {
            let _ = sender.send(None);
        }
    }

    fn track_command(&self, id: &str) {
        lock(&self.command_ids).insert(id.to_owned());
    }

    fn untrack_command(&self, id: &str) {
        lock(&self.command_ids).remove(id);
    }

    fn fail_commands(&self, store: &Store) -> bool {
        let ids = std::mem::take(&mut *lock(&self.command_ids));
        let mut changed = false;
        for id in ids {
            if store.transition_command(&id, self.id, &["delivered", "received"], "unknown", "") {
                changed = true;
            }
        }
        changed
    }
}

struct ActiveGuard {
    hub: Arc<RelayHub>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.hub.active.fetch_sub(1, Ordering::SeqCst);
        self.hub.active_notify.notify_waiters();
    }
}

#[derive(Deserialize)]
struct Hello {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    protocols: Vec<i64>,
    #[serde(default)]
    capabilities: Vec<String>,
}

async fn writer_loop<S>(client: Arc<Client>, mut receive: mpsc::Receiver<Outbound>, mut sink: S)
where
    S: futures_util::Sink<Message> + Unpin,
{
    let mut closed = client.closed_rx.clone();
    loop {
        tokio::select! {
            biased;
            outbound = receive.recv() => {
                let Some(outbound) = outbound else { break };
                let message = match outbound {
                    Outbound::Text(text) => Message::Text(Utf8Bytes::from(text)),
                    Outbound::Pong(payload) => Message::Pong(payload.into()),
                    Outbound::Close(frame) => {
                        let _ = tokio::time::timeout(WRITE_TIMEOUT, sink.send(Message::Close(Some(frame)))).await;
                        break;
                    }
                };
                if tokio::time::timeout(WRITE_TIMEOUT, sink.send(message)).await.is_err() {
                    break;
                }
            }
            _ = wait_closed(&mut closed) => break,
        }
    }
    client.mark_closed();
}

async fn wait_closed(receiver: &mut watch::Receiver<bool>) {
    if *receiver.borrow() {
        return;
    }
    let _ = receiver.wait_for(|closed| *closed).await;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn bearer_credential(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let credential = value.strip_prefix("Bearer ")?.trim();
    if credential.is_empty() {
        return None;
    }
    Some(credential.to_owned())
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"message": "invalid credential", "status": 401})),
    )
        .into_response()
}

fn close_frame(code: u16, reason: &str) -> CloseFrame {
    CloseFrame {
        code,
        reason: Utf8Bytes::from(close_reason(reason)),
    }
}

fn close_reason(reason: &str) -> String {
    let mut end = reason.len().min(120);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_owned()
}

fn welcome(id: i64, options: &Options) -> Value {
    let mut welcome = json!({
        "type": "welcome",
        "protocol": 1,
        "installationId": id,
        "heartbeatSeconds": options.heartbeat_seconds,
        "telemetryMinIntervalMs": options.telemetry_min_interval.as_millis() as i64,
        "maxMessageBytes": options.max_message_bytes,
        "panelTimeoutMs": options.panel_timeout.as_millis() as i64,
        "commands": WELCOME_COMMANDS,
    });
    if !options.ranking_salt.is_empty() {
        welcome["rankingSalt"] = json!(options.ranking_salt);
    }
    welcome
}

fn error_frame(message: &str) -> Value {
    json!({"type": "error", "message": message})
}

fn panel_status(status: Option<&Value>) -> u16 {
    status
        .and_then(Value::as_i64)
        .filter(|value| (100..=599).contains(value))
        .map(|value| value as u16)
        .unwrap_or(502)
}

fn decode_panel_body(body: &[u8]) -> Result<Vec<u8>, RelayError> {
    let Ok(text) = std::str::from_utf8(body) else {
        return Err(RelayError::Store(
            "relay: panel response body is not valid base64".into(),
        ));
    };
    for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(decoded) = engine.decode(text) {
            return Ok(decoded);
        }
    }
    Err(RelayError::Store(
        "relay: panel response body is not valid base64".into(),
    ))
}

fn safe_reason(reason: &str) -> String {
    let reason = protocol::truncate(reason, 160);
    if protocol::sensitive(&reason) {
        String::new()
    } else {
        reason
    }
}

fn new_id(prefix: &str) -> String {
    match random_token(12) {
        Ok(token) => format!("{prefix}{token}"),
        Err(_) => {
            let serial = ID_FALLBACK.fetch_add(1, Ordering::Relaxed);
            format!("{prefix}{serial:016x}{:08x}", unix_millis() as u32)
        }
    }
}

fn unix_millis() -> i64 {
    unix_millis_from(SystemTime::now())
}

fn unix_millis_from(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::User;

    fn setup() -> (tempfile::TempDir, Arc<Store>, i64, String) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(Store::open(dir.path()).expect("store"));
        store
            .upsert_user(User {
                id: "u1".into(),
                username: "user".into(),
                ..User::default()
            })
            .expect("user");
        let (code, _) = store.create_code("u1", SystemTime::now()).expect("code");
        let (installation, credential) = store
            .redeem_code(
                &code,
                "Bot",
                "1.0",
                "Hive",
                &["panel".into()],
                SystemTime::now(),
            )
            .expect("redeem");
        (dir, store, installation.id, credential)
    }

    fn fake_client(hub: &RelayHub, id: i64) -> (Arc<Client>, mpsc::Receiver<Outbound>) {
        let (send, receive) = mpsc::channel(16);
        let (closed, closed_rx) = watch::channel(false);
        let client = Arc::new(Client {
            id,
            send,
            closed,
            closed_rx,
            last_seen: AtomicI64::new(unix_millis()),
            pending: Mutex::new(Pending {
                answers: HashMap::new(),
                closed: false,
            }),
            command_ids: Mutex::new(HashSet::new()),
            telemetry: Mutex::new(TelemetryQueue::default()),
        });
        lock(&hub.clients).insert(id, Arc::clone(&client));
        (client, receive)
    }

    async fn next_json(receiver: &mut mpsc::Receiver<Outbound>) -> Value {
        let outbound = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("frame timeout")
            .expect("frame");
        match outbound {
            Outbound::Text(text) => serde_json::from_str(&text).expect("json frame"),
            Outbound::Close(_) => panic!("unexpected close frame"),
            Outbound::Pong(_) => panic!("unexpected pong"),
        }
    }

    #[tokio::test]
    async fn commands_follow_ack_then_result() {
        let (_dir, store, id, _) = setup();
        let hub = Arc::new(RelayHub::new(Arc::clone(&store), Options::default()));
        let (client, mut receive) = fake_client(&hub, id);

        let command_id = hub.send_command(id, "pause").await.expect("command");
        let frame = next_json(&mut receive).await;
        assert_eq!(frame["type"].as_str(), Some("command"));
        assert_eq!(frame["id"].as_str(), Some(command_id.as_str()));

        let ack = json!({"type": "ack", "id": command_id}).to_string();
        hub.handle_frame(&client, ack.as_bytes()).await;
        assert_eq!(store.last_command(id).expect("command").state, "received");

        let result = json!({
            "type": "result",
            "id": command_id,
            "status": "completed",
            "reason": "done"
        })
        .to_string();
        hub.handle_frame(&client, result.as_bytes()).await;
        let command = store.last_command(id).expect("command");
        assert_eq!(command.state, "completed");
        assert_eq!(command.reason, "done");
    }

    #[tokio::test]
    async fn a_disconnected_socket_reports_unanswered_commands_unknown() {
        let (_dir, store, id, _) = setup();
        let hub = Arc::new(RelayHub::new(Arc::clone(&store), Options::default()));
        let (client, _receive) = fake_client(&hub, id);
        let command_id = hub.send_command(id, "snapshot").await.expect("command");
        let _ = command_id;
        assert!(client.fail_commands(&store));
        assert_eq!(store.last_command(id).expect("command").state, "unknown");
    }

    #[tokio::test]
    async fn panel_requests_match_one_answer_and_decode_base64() {
        let (_dir, store, id, _) = setup();
        let hub = Arc::new(RelayHub::new(Arc::clone(&store), Options::default()));
        let (client, mut receive) = fake_client(&hub, id);

        let request = hub.panel_request(id, json!({"op": "page"}));
        let responder = async {
            let frame = next_json(&mut receive).await;
            assert_eq!(frame["type"].as_str(), Some("panel"));
            let id = frame["id"].as_str().expect("panel id");
            let body = STANDARD.encode(b"<html>ok</html>");
            let result = json!({
                "type": "panel_result",
                "id": id,
                "status": 200,
                "contentType": "text/html; charset=utf-8",
                "body": body,
                "encoding": "base64"
            });
            hub.handle_frame(&client, result.to_string().as_bytes())
                .await;
        };
        let (result, ()) = tokio::join!(request, responder);
        let result = result.expect("panel result");
        assert_eq!(result.status, 200);
        assert_eq!(result.body.as_slice(), b"<html>ok</html>");
        assert_eq!(result.content_type, "text/html; charset=utf-8");
    }

    #[tokio::test]
    async fn telemetry_is_immediate_then_coalesced() {
        let (_dir, store, id, _) = setup();
        let hub = Arc::new(RelayHub::new(Arc::clone(&store), Options::default()));
        let (client, _receive) = fake_client(&hub, id);

        let first = json!({"type": "telemetry", "at": 1, "state": "IDLE"}).to_string();
        hub.handle_frame(&client, first.as_bytes()).await;
        assert_eq!(
            store
                .installation(id)
                .expect("installation")
                .telemetry
                .expect("telemetry")
                .at,
            1
        );

        let second = json!({"type": "telemetry", "at": 2, "state": "BUYING"}).to_string();
        let third = json!({"type": "telemetry", "at": 3, "state": "REPRICING"}).to_string();
        hub.handle_frame(&client, second.as_bytes()).await;
        hub.handle_frame(&client, third.as_bytes()).await;
        assert_eq!(
            store
                .installation(id)
                .expect("installation")
                .telemetry
                .expect("telemetry")
                .at,
            1
        );
        hub.flush_client(&client);
        let latest = store
            .installation(id)
            .expect("installation")
            .telemetry
            .expect("telemetry");
        assert_eq!(latest.at, 3);
        assert_eq!(latest.state, "REPRICING");
    }

    #[test]
    fn welcome_only_advertises_the_ranking_salt_when_present() {
        let mut options = Options::default();
        let frame = welcome(7, &options);
        assert!(frame.get("rankingSalt").is_none());
        assert_eq!(frame["protocol"].as_i64(), Some(1));
        assert_eq!(frame["commands"].as_array().expect("commands").len(), 4);

        options.ranking_salt = "salt".into();
        assert_eq!(welcome(7, &options)["rankingSalt"].as_str(), Some("salt"));
    }

    #[test]
    fn panel_status_and_base64_helpers_match_the_contract() {
        assert_eq!(panel_status(Some(&json!(204))), 204);
        assert_eq!(panel_status(Some(&json!(99))), 502);
        assert_eq!(panel_status(Some(&json!("200"))), 502);
        assert_eq!(panel_status(None), 502);
        for encoded in [
            STANDARD.encode(b"body"),
            STANDARD_NO_PAD.encode(b"body"),
            URL_SAFE.encode(b"body"),
            URL_SAFE_NO_PAD.encode(b"body"),
        ] {
            assert_eq!(decode_panel_body(encoded.as_bytes()).unwrap(), b"body");
        }
        assert!(decode_panel_body(b"%%%").is_err());
    }
}
