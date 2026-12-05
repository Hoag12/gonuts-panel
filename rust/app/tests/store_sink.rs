//! Store mirror tests. The fake sink models the two observable properties of
//! the PostgreSQL sink: one full JSON snapshot and a best-effort background
//! writer. The real driver path is exercised only when TEST_DATABASE_URL names
//! a disposable database.

use std::fs;
use std::sync::{Arc, Mutex};

use gonuts_panel::error::Error;
use gonuts_panel::model::User;
use gonuts_panel::postgres::PostgresSink;
use gonuts_panel::store::{STATE_FILE_NAME, Sink, SinkFuture, Store};

#[derive(Default)]
struct FakeState {
    body: Option<Vec<u8>>,
    saves: usize,
    closes: usize,
    load_error: bool,
    fail_saves: bool,
}

#[derive(Clone, Default)]
struct FakeSink {
    state: Arc<Mutex<FakeState>>,
}

impl FakeSink {
    fn with_body(body: Vec<u8>) -> FakeSink {
        let sink = FakeSink::default();
        sink.state.lock().expect("fake sink").body = Some(body);
        sink
    }

    fn fail_loads(&self) {
        self.state.lock().expect("fake sink").load_error = true;
    }

    fn fail_saves(&self) {
        self.state.lock().expect("fake sink").fail_saves = true;
    }

    fn body(&self) -> Option<Vec<u8>> {
        self.state.lock().expect("fake sink").body.clone()
    }

    fn saves(&self) -> usize {
        self.state.lock().expect("fake sink").saves
    }

    fn closes(&self) -> usize {
        self.state.lock().expect("fake sink").closes
    }
}

impl Sink for FakeSink {
    fn load_state(&self) -> SinkFuture<'_, Option<Vec<u8>>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let state = state.lock().expect("fake sink");
            if state.load_error {
                return Err(Error::store("fake sink load failed"));
            }
            Ok(state.body.clone())
        })
    }

    fn save_state(&self, body: Vec<u8>) -> SinkFuture<'_, ()> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut state = state.lock().expect("fake sink");
            if state.fail_saves {
                return Err(Error::store("fake sink save failed"));
            }
            state.body = Some(body);
            state.saves += 1;
            Ok(())
        })
    }

    fn close(&self) -> SinkFuture<'_, ()> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            state.lock().expect("fake sink").closes += 1;
            Ok(())
        })
    }
}

fn user(id: &str) -> User {
    User {
        id: id.to_owned(),
        username: format!("{id}-name"),
        ..User::default()
    }
}

fn seeded_state(dir: &std::path::Path) -> Vec<u8> {
    let store = Store::open(dir).expect("open source");
    store.upsert_user(user("u1")).expect("user");
    store.close().expect("close source");
    fs::read(dir.join(STATE_FILE_NAME)).expect("state bytes")
}

fn body_text(body: &[u8]) -> String {
    String::from_utf8(body.to_vec()).expect("utf8 state")
}

#[tokio::test]
async fn remote_snapshot_wins_and_close_mirrors_the_newest_body() {
    let source = tempfile::tempdir().expect("source");
    let sink = Arc::new(FakeSink::with_body(seeded_state(source.path())));
    let target = tempfile::tempdir().expect("target");

    let store = Store::open_with_sink(target.path(), sink.clone())
        .await
        .expect("open with sink");
    assert_eq!(store.user("u1").expect("restored user").username, "u1-name");

    store.upsert_user(user("u2")).expect("second user");
    store.close_async().await.expect("close");

    let saved = sink.body().expect("mirrored body");
    assert!(body_text(&saved).contains("\"u2\""));
    assert!(sink.saves() > 0);
    assert_eq!(sink.closes(), 1);
}

#[tokio::test]
async fn an_empty_sink_is_seeded_from_the_local_snapshot() {
    let source = tempfile::tempdir().expect("source");
    seeded_state(source.path());
    let sink = Arc::new(FakeSink::default());

    let store = Store::open_with_sink(source.path(), sink.clone())
        .await
        .expect("open with sink");
    store.close_async().await.expect("close");

    let saved = sink.body().expect("seeded body");
    assert!(body_text(&saved).contains("\"u1\""));
    assert!(sink.saves() >= 1);
    assert_eq!(sink.closes(), 1);
}

#[tokio::test]
async fn a_corrupt_remote_snapshot_is_refused_and_the_sink_closed() {
    let source = tempfile::tempdir().expect("source");
    let sink = Arc::new(FakeSink::with_body(vec![b'[', b']']));
    let error = match Store::open_with_sink(source.path(), sink.clone()).await {
        Ok(_) => panic!("corrupt remote snapshot must be refused"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("remote state"));
    assert_eq!(sink.closes(), 1);
}

#[tokio::test]
async fn a_remote_load_error_aborts_open_and_closes_the_sink() {
    let source = tempfile::tempdir().expect("source");
    let sink = Arc::new(FakeSink::default());
    sink.fail_loads();
    let error = match Store::open_with_sink(source.path(), sink.clone()).await {
        Ok(_) => panic!("remote load failure must abort open"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("restore remote state"));
    assert_eq!(sink.closes(), 1);
}

#[tokio::test]
async fn a_failed_mirror_save_retains_the_local_snapshot() {
    let source = tempfile::tempdir().expect("source");
    seeded_state(source.path());
    let sink = Arc::new(FakeSink::default());
    sink.fail_saves();

    let store = Store::open_with_sink(source.path(), sink.clone())
        .await
        .expect("open with sink");
    store.upsert_user(user("u2")).expect("second user");
    store
        .close_async()
        .await
        .expect("mirror failure is not fatal");

    let local = body_text(&fs::read(source.path().join(STATE_FILE_NAME)).expect("local"));
    assert!(local.contains("\"u2\""));
    assert_eq!(sink.saves(), 0);
    assert_eq!(sink.closes(), 1);
}

#[tokio::test]
async fn the_real_postgres_sink_roundtrips_when_a_test_database_is_configured() {
    let Ok(dsn) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping PostgreSQL sink test: TEST_DATABASE_URL is not set");
        return;
    };
    let sink = PostgresSink::connect(&dsn)
        .await
        .expect("connect test database");
    let body = format!("{{\"probe\":\"{}\"}}\n", std::process::id()).into_bytes();
    sink.save_state(body.clone()).await.expect("save");
    assert_eq!(sink.load_state().await.expect("load"), Some(body));
    sink.close().await.expect("close");
}
