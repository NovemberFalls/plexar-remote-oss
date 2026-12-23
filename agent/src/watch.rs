//! Devices this computer keeps pinging for its server, and the web addresses it calls when one goes down or comes back.
//! It runs in the agent, so it goes on while the server is off, and can reach things only this network can.
use crate::exec::{CREATE_NO_WINDOW, system32};
use crate::fleet::now;
use crate::lan::{self, each, ping};
use crate::{Res, home, read_config, write_config};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The settings hold the keys of the services they call, so only the server may read them back.
pub const PLAN: &str = "watch.json";
const STATE: &str = "watch-state.json";
const EVENTS: usize = 200;
/// Before each try. Only a call that never got through is tried again, because the others may have done their work.
const TRIES: [u64; 4] = [0, 10, 60, 300];

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub devices: Vec<Target>,
    pub actions: Vec<Action>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Target {
    pub id: String,
    pub name: String,
    /// IPv4, or a name.
    pub address: String,
    pub every_secs: u64,
    /// This many pings in a row must fail before it counts as down.
    pub misses: u32,
    /// For the map only, as the person set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
    /// The id of the device it is plugged in to or gets its Wi-Fi from. `None` is the router.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    Cable,
    Wifi,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum When {
    Down,
    Up,
    Both,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Action {
    pub name: String,
    pub when: When,
    /// For every device, also ones added later. Otherwise only for `devices`, by id.
    pub all: bool,
    pub devices: Vec<String>,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Plan {
    fn check(&self) -> Res<()> {
        if self.devices.len() > 500 || self.actions.len() > 50 {
            return Err("that is too much for one computer: 500 devices and 50 actions at most".into());
        }
        let host = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
        let mut ids = HashSet::new();
        for d in &self.devices {
            if d.name.trim().is_empty() || !ids.insert(&d.id) {
                return Err("give every device a name".into());
            }
            if d.address.is_empty() || d.address.len() > 253 || !d.address.chars().all(host) {
                return Err(format!("{} needs an IPv4 address or a network name", d.name).into());
            }
            if !(5..=86_400).contains(&d.every_secs) || !(1..=100).contains(&d.misses) {
                return Err(format!("{}: ping every 5 seconds to 24 hours, and allow 1 to 100 misses", d.name).into());
            }
        }
        let via: HashMap<&str, &str> = self.devices.iter().filter_map(|d| Some((&*d.id, d.via.as_deref()?))).collect();
        for d in &self.devices {
            // Longer than the number of devices means it goes round.
            if std::iter::successors(via.get(&*d.id), |id| via.get(*id)).nth(self.devices.len()).is_some() {
                return Err(format!("{} would be connected to itself", d.name).into());
            }
        }
        self.actions.iter().try_for_each(Action::check)
    }
}

impl Action {
    fn check(&self) -> Res<()> {
        let url = self.url.to_ascii_lowercase();
        let token = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
        let bad = |(k, v): &(String, String)| k.is_empty() || !k.chars().all(token) || v.chars().any(char::is_control);
        let wrong = if self.name.trim().is_empty() {
            return Err("give every action a name".into());
        } else if !(url.starts_with("https://") || url.starts_with("http://")) || url.chars().any(char::is_control) {
            "the address must start with https:// or http://"
        } else if !["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&&*self.method) {
            "unknown method"
        } else if self.headers.iter().any(bad) {
            "write each header as Name: value"
        } else if self.body.contains('\0') || self.body.len() > 100_000 {
            "the body is too long"
        } else {
            return Ok(());
        };
        Err(format!("{}: {wrong}", self.name).into())
    }

    fn is_for(&self, id: &str, up: bool) -> bool {
        (self.all || self.devices.iter().any(|d| d == id)) && self.when != if up { When::Down } else { When::Up }
    }
}

/// What is known about one device. The skipped fields start again with the agent.
#[derive(Deserialize, Serialize, Clone, Default)]
struct State {
    address: String,
    /// `None` until it has answered, or failed often enough.
    up: Option<bool>,
    since: u64,
    #[serde(skip)]
    missed: u32,
    #[serde(skip)]
    ms: Option<u32>,
    #[serde(skip)]
    checked: u64,
    #[serde(skip)]
    next: Option<Instant>,
}

enum Answer {
    In(u32),
    Nothing,
    /// The device may be fine: this computer itself is off the network.
    NoNetwork,
}

impl State {
    fn heard(&mut self, answer: Answer, misses: u32) {
        (self.missed, self.ms) = match answer {
            Answer::NoNetwork => return,
            Answer::In(ms) => (0, Some(ms)),
            Answer::Nothing => (self.missed.saturating_add(1), None),
        };
        self.checked = now();
        let up = self.ms.is_some();
        if self.up != Some(up) && (up || self.missed >= misses) {
            (self.up, self.since) = (Some(up), self.checked);
        }
    }
}

#[derive(Deserialize, Serialize, Clone)]
struct Event {
    time: u64,
    /// "up", "down", or "called" and "failed" for an action.
    kind: String,
    device: String,
    text: String,
}

#[derive(Deserialize, Serialize, Default)]
struct Kept {
    devices: HashMap<String, State>,
    /// Newest first.
    events: VecDeque<Event>,
}

impl Kept {
    fn note(&mut self, kind: &str, device: &str, text: String) {
        self.events.push_front(Event { time: now(), kind: kind.into(), device: device.into(), text });
        self.events.truncate(EVENTS);
        self.save();
    }

    fn save(&self) {
        if let Err(e) = write_config(STATE, self) {
            eprintln!("could not save what is up and down: {e}");
        }
    }
}

struct Watching {
    plan: Plan,
    kept: Kept,
}

static WATCHING: Mutex<Option<Watching>> = Mutex::new(None);

fn with<T>(work: impl FnOnce(&mut Watching) -> T) -> Res<T> {
    let mut all = WATCHING.lock().unwrap();
    if all.is_none() {
        let plan = if home()?.join(PLAN).exists() { read_config(PLAN)? } else { Plan::default() };
        plan.check()?;
        *all = Some(Watching { plan, kept: read_config(STATE).unwrap_or_default() });
    }
    Ok(work(all.as_mut().expect("just loaded")))
}

/// Another server that manages this computer later must not find these.
pub fn forget(folder: &Path) {
    for name in [PLAN, STATE] {
        let _ = std::fs::remove_file(folder.join(name));
    }
}

// ---- requests ----

/// The settings, secrets included. With a `new` one, replaces them.
pub fn plan(new: Option<Plan>) -> Res<Value> {
    let Some(plan) = new else { return Ok(with(|w| serde_json::to_value(&w.plan))??) };
    plan.check()?;
    let mut all = WATCHING.lock().unwrap();
    write_config(PLAN, &plan)?;
    let mut kept = all.take().map_or_else(|| read_config(STATE).unwrap_or_default(), |w| w.kept);
    kept.devices.retain(|id, s| plan.devices.iter().any(|d| d.id == *id && d.address == s.address));
    // Asks every device again at once, so a new timing takes effect now.
    kept.devices.values_mut().for_each(|s| s.next = None);
    kept.save();
    *all = Some(Watching { plan, kept });
    Ok(json!({ "saved": true }))
}

/// What is up and down. Nothing about the actions but their results.
pub fn report(mut warn: impl FnMut(&str, &str)) -> Res<Value> {
    let here = lan::here().ok();
    let this_computer = here.as_ref().map(lan::Here::describe);
    with(|w| {
        let line = |d: &Target| {
            let s = w.kept.devices.get(&d.id).cloned().unwrap_or_default();
            if s.up == Some(false) {
                warn("device_down", &format!("{} ({}) does not answer", d.name, d.address));
            }
            json!({
                "id": d.id, "name": d.name, "address": d.address, "up": s.up, "since": s.since,
                "ping_ms": s.ms, "checked": s.checked, "link": d.link, "via": d.via,
                "elsewhere": here.as_ref().zip(d.address.parse().ok()).is_some_and(|(h, ip)| h.source(ip).is_none()),
            })
        };
        let devices: Vec<Value> = w.plan.devices.iter().map(line).collect();
        json!({ "devices": devices, "events": w.kept.events, "this_computer": this_computer })
    })
}

/// Makes the call for real, about a device that does not exist.
pub fn try_out(action: &Action) -> Res<Value> {
    action.check()?;
    let state = if action.when == When::Up { "up" } else { "down" };
    Ok(match send(action, &about("Test device", "192.0.2.1", state, now())) {
        Ok(code) => json!({ "ok": code < 400, "message": format!("It answered with status {code}") }),
        Err(e) => json!({ "ok": false, "message": e.text }),
    })
}

// ---- watching ----

/// Runs until the agent ends.
pub fn keep() {
    std::thread::spawn(|| {
        loop {
            if let Err(e) = round() {
                eprintln!("cannot watch devices: {e}");
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

// shortcut: a name that is slow to look up holds up the others in its round. Give each its own thread if that is seen.
fn round() -> Res<()> {
    let due = with(|w| {
        let mut due = Vec::new();
        for d in &w.plan.devices {
            let s = w.kept.devices.entry(d.id.clone()).or_default();
            s.address.clone_from(&d.address);
            if s.next.is_none_or(|t| t <= Instant::now()) {
                s.next = Some(Instant::now() + Duration::from_secs(d.every_secs));
                due.push(d.clone());
            }
        }
        due
    })?;
    if due.is_empty() {
        return Ok(());
    }
    let here = lan::here().ok();
    let answers = each(&due, |d| Some((d.id.clone(), d.address.clone(), listen(&d.address, here.as_ref()))));
    let calls = with(|w| {
        let mut calls = Vec::new();
        for (id, address, answer) in answers {
            // The settings may have changed meanwhile.
            let Some(d) = w.plan.devices.iter().find(|d| d.id == id && d.address == address) else { continue };
            let Some(s) = w.kept.devices.get_mut(&id) else { continue };
            let before = s.up;
            s.heard(answer, d.misses);
            let Some(up) = s.up.filter(|_| s.up != before) else { continue };
            let since = s.since;
            w.kept.note(if up { "up" } else { "down" }, &d.name, String::new());
            // A device that is up when it is first seen is no news.
            if before.is_some() || !up {
                let actions = w.plan.actions.iter().filter(|a| a.is_for(&id, up));
                calls.extend(actions.map(|a| (a.clone(), d.clone(), up, since)));
            }
        }
        calls
    })?;
    for (action, device, up, since) in calls {
        std::thread::spawn(move || deliver(&action, &device, up, since));
    }
    Ok(())
}

fn listen(address: &str, here: Option<&lan::Here>) -> Answer {
    let v4 = |a| if let SocketAddr::V4(a) = a { Some(*a.ip()) } else { None };
    let ip = (address, 0).to_socket_addrs().ok().and_then(|mut all| all.find_map(v4));
    if !lan::has_route(ip.unwrap_or(Ipv4Addr::new(1, 1, 1, 1))) {
        return Answer::NoNetwork;
    }
    // The name of a device that is off often stops existing, so that counts as no answer.
    ip.and_then(|ip| ping(ip, here.and_then(|h| h.source(ip)), 1).average_ms).map_or(Answer::Nothing, Answer::In)
}

// ---- actions ----

fn deliver(action: &Action, d: &Target, up: bool, since: u64) {
    let note = |kind: &str, text: &str| {
        let _ = with(|w| w.kept.note(kind, &d.name, format!("{}: {text}", action.name)));
    };
    let words = about(&d.name, &d.address, if up { "up" } else { "down" }, since);
    let mut problem = "";
    for wait in TRIES {
        std::thread::sleep(Duration::from_secs(wait));
        // Restarting a device that came back by itself would do harm.
        let same = |w: &mut Watching| w.kept.devices.get(&d.id).is_some_and(|s| s.up == Some(up) && s.since == since);
        if !with(same).unwrap_or(false) {
            return note("failed", "not called, because the device changed again first");
        }
        match send(action, &words) {
            Ok(code) if code < 400 => return note("called", &format!("answered with status {code}")),
            Ok(code) => return note("failed", &format!("refused with status {code}")),
            Err(e) if e.reached => return note("failed", e.short),
            Err(e) => problem = e.short,
        }
    }
    note("failed", problem);
}

type Words = [(&'static str, String); 5];

fn about(name: &str, address: &str, state: &str, time: u64) -> Words {
    let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
    [
        ("{name}", name.into()),
        ("{address}", address.into()),
        ("{state}", state.into()),
        ("{time}", time.to_string()),
        ("{computer}", computer),
    ]
}

/// Puts the words in. One pass, so a device called "{address}" stays that.
fn fill(text: &str, words: &Words, escape: impl Fn(&str) -> String) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let (value, len) = match words.iter().find(|(k, _)| rest.starts_with(k)) {
            Some((k, v)) => (escape(v), k.len()),
            None => ("{".into(), 1),
        };
        out.push_str(&value);
        rest = &rest[len..];
    }
    out + rest
}

fn in_url(s: &str) -> String {
    let keep = |b: u8| b.is_ascii_alphanumeric() || b"-._~".contains(&b);
    s.bytes().map(|b| if keep(b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

fn in_json(s: &str) -> String {
    let quoted = Value::from(s).to_string();
    quoted[1..quoted.len() - 1].into()
}

#[derive(Debug, PartialEq)]
struct Failed {
    /// Without the address, for the history that every helper can read.
    short: &'static str,
    text: String,
    /// It may have arrived and done its work.
    reached: bool,
}

/// Returns the HTTP status. The settings go through stdin, because arguments are visible to every program.
fn send(action: &Action, words: &Words) -> Result<u16, Failed> {
    let run = || -> Res<std::process::Output> {
        let mut curl = Command::new(system32("curl.exe")?)
            // First, so that no settings file of the user's is read.
            .args(["-q", "--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        curl.stdin.take().ok_or("no input")?.write_all(settings(action, words).as_bytes())?;
        Ok(curl.wait_with_output()?)
    };
    let done = run().map_err(|e| Failed { text: e.to_string(), short: "it could not be started", reached: false })?;
    let said = String::from_utf8_lossy(&done.stdout);
    let (code, connected) = said.trim().split_once(' ').unwrap_or_default();
    match code.parse() {
        Ok(code) if done.status.success() => Ok(code),
        _ => {
            let text = String::from_utf8_lossy(&done.stderr).trim().chars().take(200).collect();
            let short = match done.status.code() {
                Some(6) => "its address was not found",
                Some(7) => "nothing accepted the connection",
                Some(28) => "it did not answer in time",
                Some(35 | 60) => "a secure connection was not possible",
                _ => "it did not work",
            };
            Err(Failed { text, short, reached: connected.parse::<f64>().is_ok_and(|t| t > 0.0) })
        }
    }
}

/// In the format of curl's own settings file.
fn settings(action: &Action, words: &Words) -> String {
    let mut out = String::from("silent\nshow-error\ngloboff\nproto = \"=http,https\"\noutput = \"NUL\"\n");
    out += "connect-timeout = 10\nmax-time = 30\nwrite-out = \"%{http_code} %{time_connect}\"\n";
    let mut set = |key: &str, value: &str| {
        let value = value.replace('\\', "\\\\").replace('"', "\\\"");
        let value = value.replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t");
        out += &format!("{key} = \"{value}\"\n");
    };
    set("request", &action.method);
    set("url", &fill(&action.url, words, in_url));
    for (k, v) in &action.headers {
        set("header", &format!("{k}: {v}"));
    }
    if !action.body.is_empty() || ["POST", "PUT", "PATCH"].contains(&&*action.method) {
        if !action.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
            set("header", "Content-Type: application/json");
        }
        set("data-raw", &fill(&action.body, words, in_json));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    fn action(url: String) -> Action {
        Action {
            name: "Tell".into(),
            when: When::Down,
            all: false,
            devices: vec!["a".into()],
            method: "POST".into(),
            url,
            headers: vec![("X-Key".into(), "s\\e\"c".into())],
            body: "@{\"text\":\"{name} is {state}\",\n\"x\":{}}".into(),
        }
    }

    #[test]
    fn down_needs_several_misses_and_no_network_is_not_down() {
        let mut s = State::default();
        let mut hear = |a| {
            s.heard(a, 2);
            s.up
        };
        assert_eq!(hear(Answer::Nothing), None);
        assert_eq!(hear(Answer::In(3)), Some(true));
        assert_eq!(hear(Answer::Nothing), Some(true));
        assert_eq!(hear(Answer::NoNetwork), Some(true));
        assert_eq!(hear(Answer::In(3)), Some(true));
        assert_eq!(hear(Answer::Nothing), Some(true));
        assert_eq!(hear(Answer::Nothing), Some(false));
        assert_eq!(hear(Answer::NoNetwork), Some(false));
        assert_eq!(hear(Answer::In(3)), Some(true));
    }

    #[test]
    fn an_action_is_only_for_its_devices_and_direction() {
        let mut a = action("http://x".into());
        assert!(a.is_for("a", false) && !a.is_for("a", true) && !a.is_for("b", false));
        a.when = When::Both;
        assert!(a.is_for("a", false) && a.is_for("a", true));
        // Its last device was removed: that must not make it apply to all.
        a.devices.clear();
        assert!(!a.is_for("b", true));
        a.all = true;
        assert!(a.is_for("b", true));
    }

    #[test]
    fn settings_that_could_do_something_else_are_refused() {
        assert!(action("https://x/y".into()).check().is_ok());
        assert!(action("file:///c:/x".into()).check().is_err());
        assert!(action("http://x\noutput = y".into()).check().is_err());
        let with = |k: &str, v: &str| Action { headers: vec![(k.into(), v.into())], ..action("http://x".into()) };
        assert!(with("@file", "x").check().is_err() && with("A", "b\nC: d").check().is_err());
        let plan = |address: &str| {
            let (id, name, address) = ("a".into(), "A".into(), address.into());
            let d = Target { id, name, address, every_secs: 30, misses: 3, link: None, via: None };
            Plan { devices: vec![d], actions: Vec::new() }
        };
        assert!(plan("10.0.0.1").check().is_ok() && plan("nas.local").check().is_ok());
        assert!(plan("").check().is_err() && plan("a b").check().is_err() && plan("::1").check().is_err());
        // Two devices, each behind the other. A parent that is gone does no harm.
        let mut both = plan("10.0.0.1");
        both.devices.push(Target { id: "b".into(), via: Some("a".into()), ..both.devices[0].clone() });
        assert!(both.check().is_ok());
        both.devices[0].via = Some("b".into());
        assert!(both.check().is_err());
        both.devices[0].via = Some("gone".into());
        assert!(both.check().is_ok());
    }

    #[test]
    fn the_call_arrives_as_written() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a%20b?d={{name}}&[1-3]", server.local_addr().unwrap());
        let got = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            let (mut got, mut buf) = (Vec::new(), [0; 4096]);
            while !got.ends_with(b"{}}") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "{}", String::from_utf8_lossy(&got));
                got.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 503 No\r\nContent-Length: 2\r\n\r\nno").unwrap();
            String::from_utf8(got).unwrap()
        });
        assert_eq!(send(&action(url), &about("Caf\u{e9} \"{address}\" & co", "10.0.0.9", "down", 5)), Ok(503));
        let got = got.join().unwrap();
        assert!(got.starts_with("POST /a%20b?d=Caf%C3%A9%20%22%7Baddress%7D%22%20%26%20co&[1-3] HTTP"), "{got}");
        assert!(got.contains("X-Key: s\\e\"c\r\n") && got.contains("Content-Type: application/json\r\n"), "{got}");
        assert!(got.ends_with("@{\"text\":\"Caf\u{e9} \\\"{address}\\\" & co is down\",\n\"x\":{}}"), "{got}");
    }

    #[test]
    fn only_a_call_that_never_arrived_may_be_repeated() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let words = about("A", "10.0.0.9", "down", 5);
        let hangs_up = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            let _ = s.read(&mut [0; 4096]);
        });
        assert!(send(&action(url.clone()), &words).unwrap_err().reached);
        hangs_up.join().unwrap();
        // The listener is gone now.
        assert!(!send(&action(url), &words).unwrap_err().reached);
    }
}
