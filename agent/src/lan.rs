//! What else is on this computer's network, and how quickly each device answers. Nothing is changed or signed in to.
use serde_json::{Value, json};
use std::io::{Error, Result};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use sysinfo::Networks;
use windows::Win32::NetworkManagement::IpHelper::{
    GetBestRoute, GetIfEntry, ICMP_ECHO_REPLY, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IcmpCloseHandle,
    IcmpCreateFile, IcmpSendEcho2Ex, MIB_IFROW, MIB_IPFORWARDROW, SendARP,
};
use windows::Win32::Networking::WinSock::{GetNameInfoW, NI_NAMEREQD, SOCKADDR_IN, socklen_t};

/// Networks larger than this are only searched around this computer, so a search always ends within about 20 seconds.
const SMALLEST_PREFIX: u8 = 23;
/// An address nobody uses takes Windows about 3 seconds to give up on, so many are asked at once.
const AT_ONCE: usize = 256;
const PINGS: u32 = 4;
const INTERNET: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);

pub struct Ping {
    answered: u32,
    /// Of the answers. Windows counts whole milliseconds.
    pub average_ms: Option<u32>,
}

/// This computer's place on its network.
pub struct Here {
    pub address: Ipv4Addr,
    prefix: u8,
    router: Option<Ipv4Addr>,
}

impl Here {
    /// Where to send from, to reach `ip`. A VPN often uses the same addresses as the network here, and would win.
    pub fn source(&self, ip: Ipv4Addr) -> Option<Ipv4Addr> {
        let mask = mask(self.prefix);
        (u32::from(ip) & mask == u32::from(self.address) & mask).then_some(self.address)
    }

    /// Enough for a map: how it is connected, and which network this is. The router's hardware address tells apart
    /// two places that use the same addresses.
    pub fn describe(&self) -> Value {
        let mut card = MIB_IFROW { dwIndex: route(INTERNET).map_or(0, |r| r.dwForwardIfIndex), ..Default::default() };
        // SAFETY: the pointer is a live local.
        let known = unsafe { GetIfEntry(&mut card) } == 0;
        let about = String::from_utf8_lossy(&card.bDescr);
        let link = match card.dwType {
            // A virtual card says Ethernet, whatever is behind it.
            _ if !known || about.contains("Hyper-V") => None,
            IF_TYPE_ETHERNET_CSMACD => Some("cable"),
            IF_TYPE_IEEE80211 => Some("wifi"),
            _ => None,
        };
        json!({
            "address": self.address.to_string(), "link": link, "router": self.router.map(|r| r.to_string()),
            "router_mac": self.router.and_then(|r| mac(r, self.address)),
        })
    }
}

// shortcut: only the network this computer reaches the internet through. Search the others when a site has several.
pub fn here() -> Result<Here> {
    // Connecting a UDP socket sends nothing. It only makes Windows choose the network it would use.
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    probe.connect((INTERNET, 9)).map_err(|_| Error::other("this computer is not on a network"))?;
    let IpAddr::V4(me) = probe.local_addr()?.ip() else { return Err(Error::other("this network has no IPv4")) };
    let networks = Networks::new_with_refreshed_list().map_err(Error::other)?;
    let prefix = networks.values().flat_map(|n| n.ip_networks()).find(|n| n.addr == IpAddr::V4(me));
    Ok(Here { address: me, prefix: prefix.map_or(24, |n| n.prefix), router: router() })
}

pub fn devices(mut warn: impl FnMut(&str, &str)) -> Result<Value> {
    let Here { address: me, prefix, router } = here()?;
    let hosts = hosts(me, prefix);

    // Devices that ignore pings still have to answer this one to be on the network at all.
    let mut macs = each(&hosts, |ip| mac(*ip, me).filter(|_| *ip != me).map(|mac| (*ip, mac)));
    macs.sort();
    // Only now, because a search this busy would make every device look slow.
    let mut found = each(&macs, |(ip, mac)| {
        let p = ping(*ip, Some(me), PINGS);
        let device = json!({
            "address": ip.to_string(), "name": name(*ip), "mac": mac, "router": Some(*ip) == router,
            "answers_ping": p.answered > 0, "ping_ms": p.average_ms,
            // A device that never answers most likely ignores pings, which is not loss.
            "lost_percent": (p.answered > 0).then(|| (PINGS - p.answered) * 100 / PINGS),
        });
        Some((*ip, device))
    });
    found.sort_by_key(|(ip, _)| *ip);
    let internet = ping(INTERNET, None, PINGS);

    if prefix < SMALLEST_PREFIX {
        warn("partly_searched", "This network is large. Only the addresses near this computer were searched");
    }
    for (ip, d) in &found {
        let slow = d["ping_ms"].as_u64().is_some_and(|ms| ms >= 100);
        if slow || d["lost_percent"].as_u64().is_some_and(|l| l > 0) {
            let label = d["name"].as_str().map_or(ip.to_string(), |n| format!("{n} ({ip})"));
            warn("poor_connection", &format!("{label} answers slowly or not every time"));
        }
    }
    if internet.answered == 0 {
        warn("no_internet_ping", "Pings to the internet get no answer. The connection is down or blocks them");
    }
    Ok(json!({
        "this_computer": me.to_string(),
        "network": format!("{}/{prefix}", Ipv4Addr::from(u32::from(me) & mask(prefix))),
        "searched": hosts.len(),
        "router": router.map(|r| r.to_string()),
        "internet_ping_ms": internet.average_ms,
        "internet_lost_percent": (PINGS - internet.answered) * 100 / PINGS,
        "devices": found.into_iter().map(|(_, d)| d).collect::<Vec<_>>(),
    }))
}

/// Runs `job` for every item, many at once. The answers come back in any order.
pub fn each<T: Sync, R: Send>(items: &[T], job: impl Fn(&T) -> Option<R> + Sync) -> Vec<R> {
    let (next, done) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|s| {
        for _ in 0..AT_ONCE.min(items.len()) {
            s.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if let Some(r) = job(item) {
                        done.lock().unwrap().push(r);
                    }
                }
            });
        }
    });
    done.into_inner().unwrap()
}

fn mask(prefix: u8) -> u32 {
    u32::MAX.checked_shl(32 - u32::from(prefix.min(32))).unwrap_or(0)
}

/// Every address a device could have here, without the network's own and the broadcast address.
fn hosts(me: Ipv4Addr, prefix: u8) -> Vec<Ipv4Addr> {
    let mask = mask(if prefix < SMALLEST_PREFIX { 24 } else { prefix });
    let first = u32::from(me) & mask;
    (first + 1..first | !mask).map(Ipv4Addr::from).collect()
}

/// The Windows functions here take the four bytes in the order they are written.
fn raw(ip: Ipv4Addr) -> u32 {
    u32::from_ne_bytes(ip.octets())
}

fn route(to: Ipv4Addr) -> Option<MIB_IPFORWARDROW> {
    let mut route = MIB_IPFORWARDROW::default();
    // SAFETY: the out pointer is a live local.
    let code = unsafe { GetBestRoute(raw(to), None, &mut route) };
    (code == 0).then_some(route)
}

/// False when this computer is on no network that leads there, such as with its cable out.
pub fn has_route(to: Ipv4Addr) -> bool {
    route(to).is_some()
}

fn router() -> Option<Ipv4Addr> {
    let next = Ipv4Addr::from(route(INTERNET)?.dwForwardNextHop.to_ne_bytes());
    (!next.is_unspecified()).then_some(next)
}

fn mac(ip: Ipv4Addr, from: Ipv4Addr) -> Option<String> {
    let (mut mac, mut len) = ([0u8; 8], 8);
    // SAFETY: the buffer's true size is passed along.
    let code = unsafe { SendARP(raw(ip), raw(from), mac.as_mut_ptr().cast(), &mut len) };
    let bytes = mac.get(..len as usize).filter(|b| code == 0 && b.len() == 6)?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":"))
}

pub fn ping(ip: Ipv4Addr, from: Option<Ipv4Addr>, times: u32) -> Ping {
    let (mut answered, mut total) = (0, 0);
    let from = raw(from.unwrap_or(Ipv4Addr::UNSPECIFIED));
    // SAFETY: the handle is closed below. The buffer is aligned for the reply and holds it, the data and an error.
    unsafe {
        if let Ok(icmp) = IcmpCreateFile() {
            let data = [0u8; 32];
            let mut reply = [ICMP_ECHO_REPLY::default(); 4];
            for _ in 0..times {
                let (to, room) = (reply.as_mut_ptr().cast(), size_of_val(&reply) as u32);
                let data = data.as_ptr().cast();
                let n = IcmpSendEcho2Ex(icmp, None, None, None, from, raw(ip), data, 32, None, to, room, 1000);
                if n > 0 && reply[0].Status == 0 {
                    answered += 1;
                    total += reply[0].RoundTripTime;
                } else if answered == 0 {
                    // Most likely it ignores pings, so do not wait for the rest.
                    break;
                }
            }
            let _ = IcmpCloseHandle(icmp);
        }
    }
    Ping { answered, average_ms: (answered > 0).then(|| total / answered) }
}

/// What the network calls the device, if anything.
fn name(ip: Ipv4Addr) -> Option<String> {
    let to = SOCKADDR_IN::from(SocketAddrV4::new(ip, 0));
    let mut name = [0u16; 256];
    // SAFETY: the address and its true size; the buffer's size is part of the slice. `devices` opened a socket, which
    // started Windows' networking.
    let code = unsafe {
        GetNameInfoW(
            (&raw const to).cast(),
            socklen_t(size_of_val(&to) as i32),
            Some(&mut name),
            None,
            NI_NAMEREQD as i32,
        )
    };
    let end = name.iter().position(|c| *c == 0)?;
    (code == 0 && end > 0).then(|| String::from_utf16_lossy(&name[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_of_this_network_are_searched() {
        let of = |prefix| hosts(Ipv4Addr::new(192, 168, 3, 77), prefix);
        let ends = |v: &[Ipv4Addr]| (v[0].to_string(), v[v.len() - 1].to_string(), v.len());
        assert_eq!(ends(&of(24)), ("192.168.3.1".into(), "192.168.3.254".into(), 254));
        assert_eq!(ends(&of(23)), ("192.168.2.1".into(), "192.168.3.254".into(), 510));
        assert_eq!(ends(&of(8)), ("192.168.3.1".into(), "192.168.3.254".into(), 254));
        assert_eq!(ends(&of(30)), ("192.168.3.77".into(), "192.168.3.78".into(), 2));
        // A VPN often gives a network of one.
        assert!(of(32).is_empty() && of(31).is_empty());
    }

    #[test]
    fn only_this_network_is_reached_from_its_own_card() {
        let me = Ipv4Addr::new(192, 168, 3, 77);
        let here = Here { address: me, prefix: 23, router: None };
        assert_eq!(here.source(Ipv4Addr::new(192, 168, 2, 9)), Some(me));
        assert_eq!(here.source(Ipv4Addr::new(192, 168, 4, 9)), None);
        assert_eq!(here.source(INTERNET), None);
    }

    #[test]
    fn this_computer_answers_a_ping() {
        let p = ping(Ipv4Addr::LOCALHOST, None, PINGS);
        assert_eq!((p.answered, p.average_ms.is_some()), (PINGS, true));
    }
}
