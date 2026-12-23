//! Blind relay. Pairs an operator with a waiting agent and copies encrypted bytes between them. Also keeps the
//! server's signed pages and its invitations, all sealed. It holds no keys. The worst a compromised hub can do is
//! drop, delay or count connections, and hold back pages.
mod store;
use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::routing::get;
use axum::serve::ListenerExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::{Instant, interval, timeout};

const MAX_FRAME: usize = 65_535;
/// The first message may carry a whole list.
const MAX_HELLO: usize = 1 << 20;
/// Rooms in no server's list, such as support codes. Anyone can open these, so they must not crowd out the others.
const MAX_STRANGERS: usize = 1_000;
const FIRST_FRAME: Duration = Duration::from_secs(10);
const PING: Duration = Duration::from_secs(30);
const DEAD_AFTER: Duration = Duration::from_secs(75);
const MAX_SESSION: Duration = Duration::from_secs(12 * 60 * 60);

struct Waiting {
    id: u64,
    known: bool,
    take: oneshot::Sender<oneshot::Sender<WebSocket>>,
}

struct Hub {
    token_hash: [u8; 32],
    waiting: Mutex<HashMap<String, Waiting>>,
    next_id: AtomicU64,
    store: Mutex<store::Store>,
}

/// `file` is where pages and invitations are kept.
pub async fn serve(listener: TcpListener, token: &str, file: PathBuf) -> std::io::Result<()> {
    let hub = Arc::new(Hub {
        token_hash: Sha256::digest(token).into(),
        waiting: Mutex::default(),
        next_id: AtomicU64::new(0),
        store: Mutex::new(store::Store::open(file)?),
    });
    let app = Router::new().route("/ws", get(upgrade)).route("/health", get(|| async { "ok" })).with_state(hub);
    // Small messages, such as a key press, must not wait for the one before them to be confirmed.
    let listener = listener.tap_io(|s| drop(s.set_nodelay(true)));
    axum::serve(listener, app).await
}

async fn upgrade(ws: WebSocketUpgrade, State(hub): State<Arc<Hub>>) -> axum::response::Response {
    ws.max_message_size(MAX_HELLO).max_frame_size(MAX_HELLO).on_upgrade(move |ws| handle(ws, hub))
}

async fn handle(mut ws: WebSocket, hub: Arc<Hub>) {
    let Ok(Some(Ok(Message::Text(text)))) = timeout(Duration::from_secs(10), ws.recv()).await else {
        return;
    };
    let Ok(hello) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    if let Some(room) = hello["wait"].as_str().filter(|r| is_room(r)) {
        hub.store.lock().unwrap().touch(room, 0);
        wait(ws, hub.clone(), room.to_string()).await;
        return hub.store.lock().unwrap().touch(room, 0);
    }
    let answer = hub.store.lock().unwrap().read(&hello);
    if let Some(answer) = answer {
        return reply(&mut ws, answer).await;
    }
    // Comparing hashes keeps the comparison time independent of the token itself.
    let token: [u8; 32] = Sha256::digest(hello["token"].as_str().unwrap_or("")).into();
    if token != hub.token_hash {
        return reply(&mut ws, json!({ "error": "wrong hub token" })).await;
    }
    let answer = hub.store.lock().unwrap().write(&hello);
    if let Some(answer) = answer {
        return reply(&mut ws, answer).await;
    }
    if let Some(rooms) = hello["online"].as_array() {
        let online: Vec<bool> = {
            let waiting = hub.waiting.lock().unwrap();
            rooms.iter().map(|r| r.as_str().is_some_and(|r| waiting.contains_key(r))).collect()
        };
        let seen = hub.store.lock().unwrap().seen(rooms);
        return reply(&mut ws, json!({ "online": online, "seen": seen })).await;
    }
    let agent = hello["connect"].as_str().and_then(|r| hub.waiting.lock().unwrap().remove(r));
    let (tx, rx) = oneshot::channel();
    if let Some(agent) = agent
        && agent.take.send(tx).is_ok()
        && let Ok(agent_ws) = rx.await
    {
        reply(&mut ws, json!({ "ok": true })).await;
        let _ = timeout(MAX_SESSION, pump(ws, agent_ws)).await;
    } else {
        reply(&mut ws, json!({ "error": "that machine is offline, or the code is wrong or expired" })).await;
    }
}

pub(crate) fn is_room(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn reply(ws: &mut WebSocket, v: Value) {
    let _ = ws.send(Message::Text(v.to_string().into())).await;
}

/// Holds an agent's socket until an operator takes it. A newer socket for the same room replaces this one,
/// so a reconnect after a network drop is not blocked by the stale socket.
async fn wait(mut ws: WebSocket, hub: Arc<Hub>, room: String) {
    let id = hub.next_id.fetch_add(1, Ordering::Relaxed);
    let (take, mut taken) = oneshot::channel();
    let known = hub.store.lock().unwrap().knows(&room);
    {
        let mut waiting = hub.waiting.lock().unwrap();
        let strangers = || waiting.values().filter(|w| !w.known).count();
        if !known && !waiting.contains_key(&room) && strangers() >= MAX_STRANGERS {
            return;
        }
        waiting.insert(room.clone(), Waiting { id, known, take });
    }
    let mut tick = interval(PING);
    let mut seen = Instant::now();
    loop {
        tokio::select! {
            to = &mut taken => {
                if let Ok(to) = to { let _ = to.send(ws); }
                return;
            }
            msg = ws.recv() => match msg {
                Some(Ok(Message::Pong(_) | Message::Ping(_))) => seen = Instant::now(),
                Some(Ok(Message::Text(t))) if t == "ping" => {
                    seen = Instant::now();
                    if ws.send(Message::Text("pong".into())).await.is_err() { break }
                }
                _ => break,
            },
            _ = tick.tick() => {
                if seen.elapsed() > DEAD_AFTER || ws.send(Message::Ping(Default::default())).await.is_err() { break }
            }
        }
    }
    let mut waiting = hub.waiting.lock().unwrap();
    if waiting.get(&room).is_some_and(|w| w.id == id) {
        waiting.remove(&room);
    }
}

/// `a` is the operator. One that connects and says nothing would keep the agent from everyone else.
async fn pump(mut a: WebSocket, mut b: WebSocket) {
    let mut tick = interval(PING);
    let start = Instant::now();
    let mut spoke = false;
    loop {
        let (msg, from, to) = tokio::select! {
            m = a.recv() => {
                spoke |= matches!(m, Some(Ok(Message::Binary(_))));
                (m, &mut a, &mut b)
            }
            m = b.recv() => (m, &mut b, &mut a),
            _ = tokio::time::sleep_until(start + FIRST_FRAME), if !spoke => return,
            // Keeps proxies from closing the connection while a slow command runs.
            _ = tick.tick() => {
                let ping = || Message::Ping(Default::default());
                if a.send(ping()).await.is_err() || b.send(ping()).await.is_err() { return }
                continue;
            }
        };
        match msg {
            Some(Ok(Message::Binary(b))) if b.len() > MAX_FRAME => return,
            Some(Ok(m @ Message::Binary(_))) => {
                if to.send(m).await.is_err() {
                    return;
                }
            }
            Some(Ok(Message::Text(t))) if t == "ping" => {
                if from.send(Message::Text("pong".into())).await.is_err() {
                    return;
                }
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            _ => return,
        }
    }
}
