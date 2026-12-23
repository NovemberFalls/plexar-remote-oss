//! End-to-end encrypted channel between operator and agent, through the untrusted hub.
use crate::Res;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use quinn::{RecvStream, SendStream};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use snow::{Builder, HandshakeState, TransportState};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
/// The two halves of a connection to the hub.
pub type Ws = (SplitSink<Socket, Message>, SplitStream<Socket>);

const MAX_NOISE: usize = 65_535;
const CHUNK: usize = 60_000;
/// The first byte of each chunk.
const MORE: u8 = 0;
const LAST: u8 = 1;
/// Everything after this chunk comes by the direct connection. Sent only when both sides have one.
const MOVED: u8 = 2;
const MAX_MESSAGE: usize = 4 << 20;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 20;
/// Cloudflare drops a connection after about 100 s of silence, and its hub cannot ping us.
pub const PING: Duration = Duration::from_secs(30);

/// What proves identity: pinned keys for managed machines, a one-time code for support sessions.
/// A code carries 100 random bits, so the hub cannot guess it from the traffic it relays.
pub enum Secret<'a> {
    Code(&'a str),
    Key { private: &'a [u8], device: &'a [u8] },
}

impl Secret<'_> {
    /// The hub only sees this hash, never the code or the key.
    pub fn room(&self) -> String {
        match self {
            Secret::Code(c) => hex(&hash("room-code", c.as_bytes())),
            Secret::Key { device, .. } => hex(&hash("room-key", device)),
        }
    }

    fn handshake(&self, initiator: bool) -> Res<HandshakeState> {
        let prologue = format!("plexar-remote/1:{}", self.room());
        let psk;
        let builder = match self {
            Secret::Code(c) => {
                psk = hash("psk", c.as_bytes());
                Builder::new("Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s".parse()?).psk(0, &psk)?
            }
            Secret::Key { private, device } => {
                let b = Builder::new("Noise_IK_25519_ChaChaPoly_BLAKE2s".parse()?).local_private_key(private)?;
                if initiator { b.remote_public_key(device)? } else { b }
            }
        };
        let builder = builder.prologue(prologue.as_bytes())?;
        Ok(if initiator { builder.build_initiator()? } else { builder.build_responder()? })
    }
}

pub fn hash(label: &str, data: &[u8]) -> [u8; 32] {
    Sha256::new().chain_update(label).chain_update([0]).chain_update(data).finalize().into()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Res<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("that is not hex".into());
    }
    Ok((0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16)).collect::<Result<_, _>>()?)
}

pub fn unhex_key(s: &str) -> Res<Vec<u8>> {
    if s.len() != 64 {
        return Err("a key is 64 hex characters".into());
    }
    unhex(s)
}

pub fn keypair() -> Res<(Vec<u8>, Vec<u8>)> {
    let k = Builder::new("Noise_IK_25519_ChaChaPoly_BLAKE2s".parse()?).generate_keypair()?;
    Ok((k.private, k.public))
}

pub fn new_code() -> Res<String> {
    let mut raw = [0u8; CODE_LEN];
    getrandom::fill(&mut raw)?;
    Ok(raw.iter().map(|b| ALPHABET[(b & 31) as usize] as char).collect())
}

pub fn parse_code(s: &str) -> Option<String> {
    let c: String = s.chars().filter(|c| !matches!(c, '-' | ' ')).map(|c| c.to_ascii_uppercase()).collect();
    (c.len() == CODE_LEN && c.bytes().all(|b| ALPHABET.contains(&b))).then_some(c)
}

pub fn check_hub(hub: &str) -> Res<()> {
    let local = ["ws://127.0.0.1:", "ws://localhost:"].iter().any(|p| hub.starts_with(p));
    if !hub.starts_with("wss://") && !local {
        return Err("the hub address must start with wss://".into());
    }
    Ok(())
}

pub async fn hub_connect(hub: &str, hello: Value) -> Res<Ws> {
    check_hub(hub)?;
    // rustls panics on the first wss:// connection unless a provider is chosen. Choosing twice is harmless.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let url = format!("{}/ws", hub.trim_end_matches('/'));
    // `true` sends small messages at once. Otherwise a key press waits until the one before it is confirmed.
    let (socket, _) = timeout(Duration::from_secs(15), connect_async_with_config(url, None, true)).await??;
    let mut ws = socket.split();
    ws.0.send(Message::text(hello.to_string())).await?;
    Ok(ws)
}

/// Asks the hub a question and returns its JSON reply, keeping the socket open.
pub async fn hub_ask(hub: &str, hello: Value) -> Res<(Ws, Value)> {
    let mut ws = hub_connect(hub, hello).await?;
    let reply = timeout(Duration::from_secs(15), async {
        loop {
            match ws.1.next().await {
                Some(Ok(Message::Text(t))) => return Res::Ok(serde_json::from_str::<Value>(&t)?),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return Err("the hub closed the connection".into()),
            }
        }
    })
    .await??;
    match reply["error"].as_str() {
        Some(e) => Err(e.into()),
        None => Ok((ws, reply)),
    }
}

pub struct Sender {
    ws: SplitSink<Socket, Message>,
    noise: Arc<Mutex<TransportState>>,
    /// Used instead of the hub once it is there; see `direct`.
    direct: Option<SendStream>,
}

pub struct Receiver {
    ws: SplitStream<Socket>,
    noise: Arc<Mutex<TransportState>>,
    direct: Option<RecvStream>,
    /// Brings the direct connection, before or just after the other side says it moved there.
    next: Option<oneshot::Receiver<RecvStream>>,
}

impl Sender {
    pub async fn send(&mut self, bytes: &[u8]) -> Res<()> {
        let count = bytes.chunks(CHUNK).len();
        for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
            let mut plain = vec![if i + 1 == count { LAST } else { MORE }];
            plain.extend_from_slice(chunk);
            self.put(&plain).await?;
        }
        Ok(())
    }

    async fn put(&mut self, plain: &[u8]) -> Res<()> {
        let mut buf = vec![0; 2 + MAX_NOISE];
        let n = self.noise.lock().unwrap().write_message(plain, &mut buf[2..])?;
        match &mut self.direct {
            Some(direct) => {
                buf[..2].copy_from_slice(&(n as u16).to_be_bytes());
                direct.write_all(&buf[..2 + n]).await?;
            }
            None => self.ws.send(Message::binary(buf[2..2 + n].to_vec())).await?,
        }
        Ok(())
    }

    /// Sends everything from here on through `direct`. Nothing overtakes what is still on its way through the hub,
    /// because the other side reads that first.
    pub async fn switch(&mut self, direct: SendStream) -> Res<()> {
        self.put(&[MOVED]).await?;
        self.direct = Some(direct);
        Ok(())
    }

    pub async fn ping(&mut self) -> Res<()> {
        if self.direct.is_some() {
            // It keeps itself open.
            return Ok(());
        }
        Ok(self.ws.send(Message::text("ping")).await?)
    }
}

impl Receiver {
    /// `ping` sends a ping when nothing arrives; see [`next_binary`].
    async fn read(&mut self, ping: Option<&mut SplitSink<Socket, Message>>) -> Res<Vec<u8>> {
        let (mut out, mut buf) = (Vec::new(), vec![0; MAX_NOISE]);
        let mut ping = ping;
        loop {
            let msg = match &mut self.direct {
                Some(direct) => {
                    let mut len = [0; 2];
                    direct.read_exact(&mut len).await?;
                    let mut msg = vec![0; u16::from_be_bytes(len).into()];
                    direct.read_exact(&mut msg).await?;
                    msg
                }
                None => next_binary(ping.as_deref_mut(), &mut self.ws).await?,
            };
            let n = self.noise.lock().unwrap().read_message(&msg, &mut buf)?;
            let (last, data) = buf[..n].split_first().ok_or("empty message")?;
            if *last == MOVED {
                self.direct = Some(self.next.take().ok_or("the other side moved without asking")?.await?);
                continue;
            }
            out.extend_from_slice(data);
            if out.len() > MAX_MESSAGE {
                return Err("message too large".into());
            }
            if *last == LAST {
                return Ok(out);
            }
        }
    }

    /// The caller must ping with the [`Sender`], or a quiet connection counts as dead.
    pub async fn recv(&mut self) -> Res<Vec<u8>> {
        self.read(None).await
    }

    /// Give what this returns the direct connection, before the other side starts to use it.
    pub fn will_move(&mut self) -> oneshot::Sender<RecvStream> {
        let (arrives, next) = oneshot::channel();
        self.next = Some(next);
        arrives
    }
}

pub struct Channel {
    tx: Sender,
    rx: Receiver,
}

impl Channel {
    fn new(ws: Ws, hs: HandshakeState) -> Res<Self> {
        let noise = Arc::new(Mutex::new(hs.into_transport_mode()?));
        Ok(Self {
            tx: Sender { ws: ws.0, noise: noise.clone(), direct: None },
            rx: Receiver { ws: ws.1, noise, direct: None, next: None },
        })
    }

    /// For sending and receiving at the same time.
    pub fn split(self) -> (Sender, Receiver) {
        (self.tx, self.rx)
    }

    pub async fn initiate(hub: &str, token: &str, secret: &Secret<'_>) -> Res<Self> {
        let (mut ws, _) = hub_ask(hub, json!({ "token": token, "connect": secret.room() })).await?;
        let mut hs = secret.handshake(true)?;
        let mut buf = vec![0; MAX_NOISE];
        let n = hs.write_message(&[], &mut buf)?;
        ws.0.send(Message::binary(buf[..n].to_vec())).await?;
        let answer = timeout(Duration::from_secs(15), next_binary(None, &mut ws.1)).await??;
        hs.read_message(&answer, &mut buf)?;
        Self::new(ws, hs)
    }

    /// Returns the operator's proven public key for managed machines, or `None` for a support code.
    pub async fn accept(
        mut ws: Ws,
        first: &[u8],
        secret: &Secret<'_>,
        allowed: &[String],
    ) -> Res<(Self, Option<String>)> {
        let mut hs = secret.handshake(false)?;
        let mut buf = vec![0; MAX_NOISE];
        hs.read_message(first, &mut buf)?;
        let operator = hs.get_remote_static().map(hex);
        if matches!(secret, Secret::Key { .. }) && !operator.as_ref().is_some_and(|o| allowed.contains(o)) {
            return Err("refused an operator key that is not on this machine's list".into());
        }
        let n = hs.write_message(&[], &mut buf)?;
        ws.0.send(Message::binary(buf[..n].to_vec())).await?;
        Ok((Self::new(ws, hs)?, operator))
    }

    pub async fn send(&mut self, v: &Value) -> Res<()> {
        self.tx.send(v.to_string().as_bytes()).await
    }

    /// Keeps the connection open while `work` runs. A failed ping is ignored, so a lost operator cannot
    /// cancel the prompt and make it appear twice.
    pub async fn keep_alive<T>(&mut self, work: impl Future<Output = T>) -> T {
        let mut work = std::pin::pin!(work);
        loop {
            match timeout(PING, &mut work).await {
                Ok(done) => return done,
                Err(_) => drop(self.tx.ping().await),
            }
        }
    }

    /// Sends the final reply, then waits for the operator to hang up. Closing first can reset the connection
    /// while the reply is still on its way, which loses it.
    pub async fn finish(mut self, v: &Value) -> Res<()> {
        self.send(v).await?;
        let _ = timeout(Duration::from_secs(30), async { while let Some(Ok(_)) = self.rx.ws.next().await {} }).await;
        Ok(())
    }

    pub async fn recv(&mut self) -> Res<Value> {
        Ok(serde_json::from_slice(&self.rx.read(Some(&mut self.tx.ws)).await?)?)
    }
}

/// The hub answers each "ping" with "pong", so silence means the connection is dead.
/// Without `tx`, something else must be sending the pings.
pub async fn next_binary(
    mut tx: Option<&mut SplitSink<Socket, Message>>,
    rx: &mut SplitStream<Socket>,
) -> Res<Vec<u8>> {
    let mut unanswered = 0;
    loop {
        match timeout(PING, rx.next()).await {
            Err(_) if unanswered == 2 => return Err("the hub stopped answering".into()),
            Err(_) => {
                unanswered += 1;
                if let Some(tx) = &mut tx {
                    tx.send(Message::text("ping")).await?;
                }
            }
            Ok(Some(Ok(Message::Binary(b)))) => return Ok(b.to_vec()),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Text(_)))) => unanswered = 0,
            Ok(Some(Err(e))) => return Err(e.into()),
            Ok(_) => return Err("the connection was closed".into()),
        }
    }
}
