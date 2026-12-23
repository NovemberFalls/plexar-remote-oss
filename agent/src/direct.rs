//! A direct connection between the two computers, so that pictures and input skip the hub. Both sides learn their own
//! addresses, swap them over the encrypted channel and send to each other at once, which opens the firewalls and
//! routers on both ends. When that fails, the session simply stays on the hub.
//! This is only a shorter pipe: everything in it is still encrypted and proven by the channel in `wire`.
use crate::Res;
use crate::wire::{hash, hex};
use quinn::crypto::rustls::QuicClientConfig;
use quinn::{ClientConfig, Endpoint, EndpointConfig, RecvStream, SendStream, ServerConfig, TransportConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{interval, timeout};

/// Tells a computer which address the internet sees it at. It learns nothing else.
const STUN: &str = "stun.cloudflare.com:3478";
const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
/// How long both sides try before they settle for the hub.
const TRY: Duration = Duration::from_secs(8);
/// The other side names the addresses, so it must not be able to make this computer send to many.
const MAX_ADDRESSES: usize = 4;

/// What the agent tells the viewer, over the encrypted channel.
#[derive(Serialize, Deserialize)]
pub struct Offer {
    addrs: Vec<SocketAddr>,
    /// The hash of the certificate made for this session only.
    cert: String,
    /// Shows the agent that whoever arrives is this session's viewer.
    token: String,
}

/// What the loop that sends must do next.
pub enum Step {
    /// Tell the other side, over the hub.
    Say(Value),
    /// Send everything from here on through this.
    Move(SendStream),
}

struct Door {
    endpoint: Endpoint,
    /// The same socket, for sending the bytes that open the way.
    knock: UdpSocket,
    addrs: Vec<SocketAddr>,
}

// shortcut: IPv4 only, add IPv6 when someone is stuck on the hub because of it.
fn open(server: Option<ServerConfig>) -> Res<Door> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    let mut addrs = Vec::new();
    // Connecting a UDP socket sends nothing. It only makes Windows choose the network it would use.
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    if probe.connect((Ipv4Addr::new(1, 1, 1, 1), 9)).is_ok() {
        addrs.push(SocketAddr::new(probe.local_addr()?.ip(), socket.local_addr()?.port()));
    }
    if let Some(a) = public_address(&socket).filter(|a| !addrs.contains(a)) {
        addrs.push(a);
    }
    if addrs.is_empty() {
        return Err("this computer has no network address".into());
    }
    let knock = socket.try_clone()?;
    let runtime = quinn::default_runtime().ok_or("no runtime")?;
    let endpoint = Endpoint::new(EndpointConfig::default(), server, socket, runtime)?;
    Ok(Door { endpoint, knock, addrs })
}

/// Asked through `socket` itself, because a router gives every socket its own outside port.
fn public_address(socket: &UdpSocket) -> Option<SocketAddr> {
    let server = STUN.to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)?;
    let mut ask = [0u8; 20];
    ask[1] = 1;
    ask[4..8].copy_from_slice(&STUN_COOKIE);
    getrandom::fill(&mut ask[8..]).ok()?;
    socket.set_read_timeout(Some(Duration::from_millis(400))).ok()?;
    let mut reply = [0u8; 512];
    let found = (0..2).find_map(|_| {
        socket.send_to(&ask, server).ok()?;
        let (n, from) = socket.recv_from(&mut reply).ok()?;
        (from == server).then(|| stun_address(&reply[..n], &ask[8..])).flatten()
    });
    socket.set_read_timeout(None).ok()?;
    found
}

/// Reads XOR-MAPPED-ADDRESS (RFC 8489) from the answer to the question with this `id`.
fn stun_address(reply: &[u8], id: &[u8]) -> Option<SocketAddr> {
    if reply.get(..2)? != [1, 1] || reply.get(4..8)? != STUN_COOKIE || reply.get(8..20)? != id {
        return None;
    }
    let mut rest = &reply[20..];
    loop {
        let len = usize::from(u16::from_be_bytes([*rest.get(2)?, *rest.get(3)?]));
        let value = rest.get(4..4 + len)?;
        if rest[..2] == [0, 0x20] && len == 8 && value[1] == 1 {
            let port = u16::from_be_bytes([value[2] ^ STUN_COOKIE[0], value[3] ^ STUN_COOKIE[1]]);
            let ip: [u8; 4] = std::array::from_fn(|i| value[4 + i] ^ STUN_COOKIE[i]);
            return Some((ip, port).into());
        }
        rest = rest.get(4 + len.next_multiple_of(4)..)?;
    }
}

fn transport() -> Res<Arc<TransportConfig>> {
    let mut t = TransportConfig::default();
    t.max_idle_timeout(Some(Duration::from_secs(10).try_into()?));
    t.keep_alive_interval(Some(Duration::from_secs(3)));
    // The first tries often arrive before the way is open, so they must be repeated quickly.
    t.initial_rtt(Duration::from_millis(100));
    Ok(Arc::new(t))
}

/// The agent's side. `theirs` brings the viewer's addresses; `arrives` takes what the viewer sends from then on.
pub async fn host(
    theirs: oneshot::Receiver<Vec<SocketAddr>>,
    steps: mpsc::Sender<Step>,
    arrives: oneshot::Sender<RecvStream>,
) -> Res<()> {
    let made = rcgen::generate_simple_self_signed(vec!["plexar".into()])?;
    let cert = made.cert.der().clone();
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret)?;
    let (pin, token) = (hex(&hash("direct", &cert)), hex(&secret));
    let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let mut server = ServerConfig::with_single_cert(vec![cert], key.into())?;
    server.transport_config(transport()?);
    let door = tokio::task::spawn_blocking(move || open(Some(server))).await??;
    let offer = Offer { addrs: door.addrs.clone(), cert: pin, token: token.clone() };
    steps.send(Step::Say(json!({ "direct": offer }))).await?;
    let theirs = theirs.await?;
    let (send, receive) = timeout(TRY, admit(&door, &theirs, &token)).await??;
    let _ = arrives.send(receive);
    steps.send(Step::Move(send)).await?;
    Ok(())
}

/// Knocks until the viewer is in. Strangers may arrive too, so each one is heard on its own.
async fn admit(door: &Door, theirs: &[SocketAddr], token: &str) -> Res<(SendStream, RecvStream)> {
    let (mut knocks, mut guests) = (interval(Duration::from_millis(100)), JoinSet::new());
    loop {
        tokio::select! {
            _ = knocks.tick() => {
                for a in theirs.iter().take(MAX_ADDRESSES) {
                    let _ = door.knock.send_to(&[0], a);
                }
            }
            Some(guest) = door.endpoint.accept() => {
                let token = token.to_string();
                guests.spawn(async move {
                    let (mut send, mut receive) = guest.await?.accept_bi().await?;
                    let mut said = vec![0; token.len()];
                    receive.read_exact(&mut said).await?;
                    // Hashed, so the time it takes says nothing about the token.
                    if hash("token", &said) != hash("token", token.as_bytes()) {
                        return Err("a stranger".into());
                    }
                    send.write_all(&[1]).await?;
                    Res::Ok((send, receive))
                });
            }
            Some(Ok(Ok(pipe))) = guests.join_next() => return Ok(pipe),
        }
    }
}

/// The viewer's side: the mirror image of [`host`].
pub async fn join(
    offer: oneshot::Receiver<Offer>,
    steps: mpsc::Sender<Step>,
    arrives: oneshot::Sender<RecvStream>,
) -> Res<()> {
    let offer = offer.await?;
    let door = tokio::task::spawn_blocking(|| open(None)).await??;
    steps.send(Step::Say(json!({ "t": "direct", "addrs": door.addrs }))).await?;
    let provider = Arc::new(aws_lc_rs::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { cert: offer.cert, provider }))
        .with_no_client_auth();
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(transport()?);
    let mut tries = JoinSet::new();
    for a in offer.addrs.into_iter().take(MAX_ADDRESSES) {
        // An address of a kind this computer cannot reach must not stop the others.
        if let Ok(c) = door.endpoint.connect_with(config.clone(), a, "plexar") {
            tries.spawn(c);
        }
    }
    let first = async {
        while let Some(done) = tries.join_next().await {
            if let Ok(Ok(c)) = done {
                return Ok(c);
            }
        }
        Res::Err("no direct way".into())
    };
    let connection = timeout(TRY, first).await??;
    let (mut send, mut receive) = connection.open_bi().await?;
    send.write_all(offer.token.as_bytes()).await?;
    // Without a time limit of its own: once the agent has said yes it moves, and this side must follow.
    receive.read_exact(&mut [0]).await?;
    let _ = arrives.send(receive);
    steps.send(Step::Move(send)).await?;
    Ok(())
}

/// Accepts exactly the certificate the agent named.
#[derive(Debug)]
struct Pinned {
    cert: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if hex(&hash("direct", cert)) != self.cert {
            return Err(rustls::Error::General("not the agent's certificate".into()));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outside_address_is_read_and_junk_is_not() {
        let id = [7u8; 12];
        let mut reply = vec![1, 1, 0, 20, 0x21, 0x12, 0xa4, 0x42];
        reply.extend(id);
        // Another attribute first, padded to four bytes.
        reply.extend([0x80, 0x22, 0, 3, b'a', b'b', b'c', 0]);
        reply.extend([0, 0x20, 0, 8, 0, 1, 0x32, 0x45, 0xea, 0x12, 0xd5, 0x46]);
        assert_eq!(stun_address(&reply, &id), Some("203.0.113.4:4951".parse().unwrap()));
        assert_eq!(stun_address(&reply, &[8; 12]), None);
        for n in 0..reply.len() {
            assert_eq!(stun_address(&reply[..n], &id), None, "{n}");
        }
    }
}
