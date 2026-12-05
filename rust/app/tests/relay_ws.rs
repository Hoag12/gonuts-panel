//! End-to-end WebSocket relay tests against a real Axum server and mod-like
//! client. These exercise the handshake, welcome, telemetry, command
//! correlation, presence, and browser-origin rejection over the wire.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::extract::WebSocketUpgrade;
use axum::http::HeaderMap;
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use gonuts_panel::model::User;
use gonuts_panel::relay::{Options, RelayHub};
use gonuts_panel::store::Store;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

fn fixture() -> (tempfile::TempDir, Arc<Store>, i64, String) {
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

async fn serve(hub: Arc<RelayHub>) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/dashboard/ws/client",
        get({
            let hub = Arc::clone(&hub);
            move |ws: WebSocketUpgrade, headers: HeaderMap| {
                let hub = Arc::clone(&hub);
                async move { hub.serve_ws(ws, headers).await }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("server");
    });
    (format!("ws://{address}/dashboard/ws/client"), handle)
}

async fn connect(
    url: &str,
    credential: &str,
    origin: Option<&str>,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let mut request = url.into_client_request().expect("request");
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {credential}")).expect("authorization"),
    );
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert("Origin", HeaderValue::from_str(origin).expect("origin"));
    }
    connect_async(request).await.expect("connect").0
}

async fn next_json(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    let message = timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("frame timeout")
        .expect("socket closed")
        .expect("socket error");
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str()).expect("json"),
        other => panic!("unexpected message: {other:?}"),
    }
}

async fn wait_for(mut check: impl FnMut() -> bool) {
    for _ in 0..100 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition was not reached");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_socket_handshakes_telemetries_and_commands() {
    let (_dir, store, installation_id, credential) = fixture();
    let hub = Arc::new(RelayHub::new(Arc::clone(&store), Options::default()));
    hub.start();
    let (url, server) = serve(Arc::clone(&hub)).await;
    let mut socket = connect(&url, &credential, None).await;

    socket
        .send(Message::Text(
            json!({
                "type": "hello",
                "protocols": [1],
                "capabilities": ["panel", "pricing_sync"]
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("hello");
    let welcome = next_json(&mut socket).await;
    assert_eq!(welcome["type"].as_str(), Some("welcome"));
    assert_eq!(welcome["protocol"].as_i64(), Some(1));
    assert_eq!(welcome["installationId"].as_i64(), Some(installation_id));
    wait_for(|| hub.online(installation_id)).await;

    socket
        .send(Message::Text(
            json!({
                "type": "telemetry",
                "at": 123,
                "state": "BUYING",
                "account": "Account"
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("telemetry");
    wait_for(|| {
        store
            .installation(installation_id)
            .and_then(|installation| installation.telemetry)
            .is_some_and(|telemetry| telemetry.at == 123)
    })
    .await;

    let command_id = hub
        .send_command(installation_id, "pause")
        .await
        .expect("command");
    let frame = next_json(&mut socket).await;
    assert_eq!(frame["type"].as_str(), Some("command"));
    assert_eq!(frame["id"].as_str(), Some(command_id.as_str()));
    socket
        .send(Message::Text(
            json!({"type": "ack", "id": command_id}).to_string().into(),
        ))
        .await
        .expect("ack");
    socket
        .send(Message::Text(
            json!({"type": "result", "id": command_id, "status": "completed"})
                .to_string()
                .into(),
        ))
        .await
        .expect("result");
    wait_for(|| {
        store
            .last_command(installation_id)
            .is_some_and(|command| command.state == "completed")
    })
    .await;

    socket.close(None).await.expect("close");
    wait_for(|| !hub.online(installation_id)).await;
    hub.stop().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_origin_is_closed_with_4403() {
    let (_dir, store, _installation_id, credential) = fixture();
    let hub = Arc::new(RelayHub::new(Arc::clone(&store), Options::default()));
    let (url, server) = serve(Arc::clone(&hub)).await;
    let mut socket = connect(&url, &credential, Some("https://evil.example")).await;

    let close = timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("close timeout")
        .expect("socket closed")
        .expect("socket error");
    match close {
        Message::Close(Some(frame)) => assert_eq!(u16::from(frame.code), 4403),
        other => panic!("unexpected message: {other:?}"),
    }
    hub.stop().await;
    server.abort();
}
