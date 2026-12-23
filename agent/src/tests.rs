//! Real hub, real agent, real handshake, all on loopback.
use crate::agent::{Consent, Managed, run_managed, run_support};
use crate::direct::{self, Step};
use crate::exec::{Request, Shell};
use crate::fleet::{self, About, Level, Reach};
use crate::operator::{Operator, call, connect, devices, set_hub};
use crate::wire::{Channel, Receiver, Secret, Sender, hex, hub_ask, hub_connect, keypair, new_code, next_binary};
use crate::{invite, read_config};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

const TOKEN: &str = "test-token-that-is-long-enough-0000";

async fn hub() -> String {
    static HOME: Once = Once::new();
    // SAFETY: runs once, before any test starts an agent that reads the environment.
    HOME.call_once(|| unsafe { std::env::set_var("PLEXAR_HOME", std::env::temp_dir().join("plexar-remote-tests")) });
    // Set by hub-worker/test.ts, to run the same tests against the Cloudflare hub.
    if let Ok(url) = std::env::var("PLEXAR_TEST_HUB") {
        return url;
    }
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", l.local_addr().unwrap());
    let file = std::env::temp_dir().join(format!("plexar-hub-{}.json", new_code().unwrap()));
    tokio::spawn(async move { plexar_hub::serve(l, TOKEN, file).await });
    url
}

/// Tests that change `fleet.json`, which they share, take turns.
static FLEET: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn keys() -> (String, String) {
    let (a, b) = keypair().unwrap();
    (hex(&a), hex(&b))
}

fn operator(hub: &str) -> Operator {
    let (private, public) = keys();
    let signer = Some(fleet::random_key().unwrap());
    Operator { hub: hub.into(), token: TOKEN.into(), private, public, name: "Ada".into(), signer, from: None }
}

fn run(shell: Shell, command: &str, timeout_secs: u64) -> Request {
    Request::Run { shell, command: command.into(), timeout_secs, admin: false }
}

/// The agent needs a moment to appear on the hub, at the start and between sessions.
async fn ask(op: &Operator, target: &str, req: Request) -> Result<Value, String> {
    let mut last = String::new();
    for _ in 0..50 {
        match call(op, target, &req).await {
            Ok(v) => return Ok(v),
            Err(e) if e.to_string().contains("offline") => last = e.to_string(),
            Err(e) => return Err(e.to_string()),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(last)
}

fn support(hub: &str, allow: bool) -> (String, Arc<AtomicU32>, tokio::task::JoinHandle<()>) {
    let (code, asked) = (new_code().unwrap(), Arc::new(AtomicU32::new(0)));
    let (h, c, a) = (hub.to_string(), code.clone(), asked.clone());
    let ask = move || {
        a.fetch_add(1, Ordering::SeqCst);
        allow
    };
    let consent = Consent::new(ask, |_| {});
    (code, asked, tokio::spawn(async move { run_support(&h, &c, consent).await }))
}

#[tokio::test(flavor = "multi_thread")]
async fn support_asks_once_then_runs_commands() {
    let hub = hub().await;
    let (code, asked, _task) = support(&hub, true);
    let op = operator(&hub);
    let typed = format!("{}-{}", code[..5].to_lowercase(), &code[5..]);
    let out = ask(&op, &typed, run(Shell::Powershell, "Write-Output 'h\u{e9} \"q\"'; exit 3", 30)).await.unwrap();
    assert_eq!((out["stdout"].as_str().unwrap().trim(), &out["exit_code"]), ("h\u{e9} \"q\"", &json!(3)), "{out}");
    let out = ask(&op, &code, run(Shell::Cmd, "echo \"a b\" & echo c", 30)).await.unwrap();
    assert_eq!(out["stdout"].as_str().unwrap().split_whitespace().collect::<String>(), "\"ab\"c", "{out}");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn refusal_runs_nothing_and_ends_the_session() {
    let hub = hub().await;
    let (code, _, task) = support(&hub, false);
    let marker = std::env::temp_dir().join(format!("plexar-{code}"));
    let req = run(Shell::Cmd, &format!("echo x> {}", marker.display()), 30);
    let out = ask(&operator(&hub), &code, req).await.unwrap();
    assert!(out["error"].as_str().unwrap().contains("did not allow"), "{out}");
    tokio::time::timeout(Duration::from_secs(5), task).await.expect("agent kept running").unwrap();
    assert!(!marker.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_code_or_token_never_reaches_the_prompt() {
    let hub = hub().await;
    let (code, asked, _task) = support(&hub, true);
    let op = operator(&hub);
    assert!(call(&op, &new_code().unwrap(), &Request::Processes {}).await.is_err());
    let bad = Operator { token: "nope".into(), ..op };
    assert!(call(&bad, &code, &Request::Processes {}).await.unwrap_err().to_string().contains("token"));
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

/// The whole life of an invitation: the server invites, the computer and a helper use their links, and the server
/// changes its mind.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_decides_who_reaches_what() {
    let _alone = FLEET.lock().await;
    let hub = hub().await;
    let _ = std::fs::remove_file(crate::home().unwrap().join("fleet.json"));
    let server = operator(&hub);
    let about = |name: &str, group: &str| About { name: name.into(), group: group.into(), ..Default::default() };
    let link = invite::computer(&server, about("Laptop - Alberto", "Leadership"), None).await.unwrap();
    invite::computer(&server, about("off", ""), None).await.unwrap();
    assert!(invite::computer(&server, about("laptop - alberto", ""), None).await.is_err(), "two with one name");

    // The computer needs nothing but the link, and one that only receives help gets nothing that lets it give help.
    let shown = invite::read(&link.link).await.unwrap();
    assert!(shown.from == "Ada" && shown.device && !shown.helper);
    assert_eq!(shown.about.unwrap(), about("Laptop - Alberto", "Leadership"));
    let room = Secret::Code(&link.code).room();
    let (_, sealed) = hub_ask(&hub, json!({ "open": room })).await.unwrap();
    assert!(sealed["keys"].is_null(), "looking must not hand out the keys");
    // Two people with the same link: one gets the keys, and the other is told.
    let (a, b) = tokio::join!(invite::take(&link.link), invite::take(&link.link));
    assert!(a.is_ok() != b.is_ok());
    let got = a.or(b).unwrap();
    assert!(got.by == "Ada" && got.helper.is_none());
    assert!(invite::read(&link.link).await.err().unwrap().to_string().contains("used"));
    let cfg: Managed = got.device.unwrap();
    tokio::spawn(run_managed(move || Ok(cfg.clone())));
    let processes = || Request::Processes {};
    assert!(ask(&server, "Laptop - Alberto", processes()).await.unwrap()["total"].as_u64().unwrap() > 5);

    // It is in the list, and once it has been online its invitation no longer shows.
    let online = async |op: &Operator| {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let list = devices(op).await.unwrap()["devices"].as_array().unwrap().clone();
        list.into_iter().map(|d| (d["name"].as_str().unwrap().to_string(), d["online"] == true)).collect::<Vec<_>>()
    };
    assert_eq!(online(&server).await, [("Laptop - Alberto".into(), true), ("off".into(), false)]);
    let times = devices(&server).await.unwrap()["devices"].clone();
    assert!(times[0]["created"].as_u64() > Some(0) && times[0]["first_seen"].as_u64() >= times[0]["created"].as_u64());
    assert!(times[1]["first_seen"] == 0 && times[1]["last_seen"] == 0 && times[1]["invited_until"].as_u64() > Some(0));
    let list = fleet::load().unwrap();
    assert!(list.devices[0].expires == 0 && list.devices[1].expires > 0);

    // A helper sees and reaches their group only, under the name the server gave them.
    let reach = |group: &str| Reach { groups: vec![group.into()], ..Default::default() };
    let theirs = invite::person(&server, "Maria".into(), reach("Leadership"), None).await.unwrap();
    let maria = invite::take(&theirs.link).await.unwrap().helper.unwrap();
    assert!(maria.signer.is_none() && !maria.is_server());
    assert_eq!(crate::operator::people(&server).await.unwrap()[0]["first_seen"], 0);
    assert_eq!(online(&maria).await, [("Laptop - Alberto".into(), true)]);
    ask(&maria, "Laptop - Alberto", processes()).await.unwrap();
    assert!(crate::operator::people(&server).await.unwrap()[0]["first_seen"].as_u64() > Some(0));
    assert!(fleet::edit(&maria, |_| Ok(())).await.is_err(), "only the server may change the list");
    let key = list.devices[0].key.clone();

    // Only the server says what the computer watches. The computer finds out what is up, and tells a helper that much.
    let web = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/{{name}}/{{state}}?secret", web.local_addr().unwrap());
    let device = |id: &str, ip: &str| json!({ "id": id, "name": id, "address": ip, "every_secs": 5, "misses": 1 });
    let mut action = json!({ "name": "Tell", "when": "down", "all": true, "devices": [], "headers": [], "body": "" });
    (action["method"], action["url"]) = ("GET".into(), url.into());
    // The second is an address nobody may use.
    let mut plan =
        json!({ "devices": [device("here", "127.0.0.1"), device("gone", "192.0.2.1")], "actions": [action] });
    (plan["devices"][1]["via"], plan["devices"][1]["link"]) = ("here".into(), "wifi".into());
    let watch = |plan: &Value| serde_json::from_value::<Request>(json!({ "op": "watch", "plan": plan })).unwrap();
    for asked in [watch(&plan), watch(&Value::Null)] {
        let refused = ask(&maria, "Laptop - Alberto", asked).await.unwrap();
        assert!(refused["error"].as_str().unwrap().contains("only the server"), "{refused}");
    }
    assert_eq!(ask(&server, "Laptop - Alberto", watch(&plan)).await.unwrap()["saved"], true);
    assert_eq!(ask(&server, "Laptop - Alberto", watch(&Value::Null)).await.unwrap(), plan);
    crate::watch::keep();
    let (mut call, _) = tokio::time::timeout(Duration::from_secs(20), web.accept()).await.expect("no call").unwrap();
    let mut buf = [0; 1024];
    let n = tokio::io::AsyncReadExt::read(&mut call, &mut buf).await.unwrap();
    assert!(buf[..n].starts_with(b"GET /gone/down?secret "), "{}", String::from_utf8_lossy(&buf[..n]));
    let seen = ask(&maria, "Laptop - Alberto", Request::Diagnose { check: "watched".into() }).await.unwrap();
    let up: Vec<_> = seen["facts"]["devices"].as_array().unwrap().iter().map(|d| d["up"].clone()).collect();
    assert_eq!((up, &seen["findings"][0]["code"]), (vec![json!(true), json!(false)], &json!("device_down")));
    let gone = &seen["facts"]["devices"][1];
    assert_eq!((&gone["via"], &gone["link"]), (&json!("here"), &json!("wifi")));
    let log = std::fs::read_to_string(crate::home().unwrap().join("audit.jsonl")).unwrap();
    assert!(!seen.to_string().contains("?secret") && !log.contains("?secret"), "{seen}");
    crate::watch::plan(Some(Default::default())).unwrap();

    // Less than everything: she may look and check, and the computer refuses the rest.
    let level = async |level: Level| {
        fleet::edit(&server, |f| Ok(std::mem::replace(&mut f.helpers[0].reach.level, level))).await.unwrap()
    };
    level(Level::View).await;
    assert_eq!(devices(&maria).await.unwrap()["devices"][0]["level"], "view");
    let refused = ask(&maria, "Laptop - Alberto", processes()).await.unwrap();
    assert!(refused["error"].as_str().unwrap().contains("not given access"), "{refused}");
    let check = Request::Diagnose { check: "watched".into() };
    assert!(ask(&maria, "Laptop - Alberto", check).await.unwrap()["error"].is_null());
    level(Level::Full).await;
    assert!(ask(&maria, "Laptop - Alberto", processes()).await.unwrap()["error"].is_null());
    let admin = Request::Run { shell: Shell::Cmd, command: "whoami".into(), timeout_secs: 9, admin: true };
    let refused = ask(&maria, "Laptop - Alberto", admin).await.unwrap();
    assert!(refused["error"].as_str().unwrap().contains("not given access"), "{refused}");

    // Moved to another group, then removed: out, though she still has the hub token and the key. What she had running
    // ends too.
    let slow = run(Shell::Powershell, "Start-Sleep 15", 30);
    let mut open = connect(&maria, "Laptop - Alberto", &slow).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let moved = fleet::edit(&server, |f| Ok(std::mem::replace(&mut f.helpers[0].reach, reach("Kitchen")))).await;
    assert_eq!(moved.unwrap().groups, ["Leadership"]);
    let ended = tokio::time::timeout(Duration::from_secs(10), open.recv()).await.expect("the session went on");
    assert!(ended.is_err());
    assert_eq!(online(&maria).await, []);
    let mut stubborn = server.clone();
    (stubborn.private, stubborn.public) = (maria.private.clone(), maria.public.clone());
    assert!(ask(&stubborn, "Laptop - Alberto", processes()).await.is_err());
    ask(&server, "Laptop - Alberto", processes()).await.unwrap();

    // The hub cannot bring an old page back, and nobody else can write one.
    let place = json!({ "owner": fleet::owner(&server).unwrap(), "name": fleet::room(&key).unwrap() });
    let (_, v) = hub_ask(&hub, json!({ "get": place })).await.unwrap();
    let page = v["page"].clone();
    assert!(hub_ask(&hub, json!({ "token": TOKEN, "put": [page] })).await.is_err(), "the same page again");
    let mut forged = page.clone();
    forged["seq"] = (page["seq"].as_u64().unwrap() + 1).into();
    assert!(hub_ask(&hub, json!({ "token": TOKEN, "put": [forged] })).await.is_err(), "signature ignored");
    assert!(hub_ask(&hub, json!({ "token": "nope", "put": [] })).await.is_err(), "token ignored");
    assert!(!page.to_string().contains(&hex(b"Ada")));

    // A new link for the same computer ends the old keys. A removed computer lets nobody in.
    let id = list.devices[1].id.clone();
    invite::computer_again(&server, &id).await.unwrap();
    let now = fleet::load().unwrap();
    assert!(now.devices[1].id == id && now.devices[1].key != list.devices[1].key);
    let before = server.clone();
    assert_eq!(fleet::edit(&server, |f| Ok(f.devices.remove(0))).await.unwrap().key, key);
    assert!(ask(&before, "Laptop - Alberto", processes()).await.is_err());
}

#[tokio::test]
async fn hub_address_must_be_encrypted_and_tls_is_set_up() {
    let plain = crate::wire::hub_connect("ws://example.com", json!({})).await.unwrap_err();
    assert!(plain.to_string().contains("wss://"));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("wss://{}", l.local_addr().unwrap());
    tokio::spawn(async move { drop(l.accept().await) });
    // An error is right, since nothing speaks TLS there. A missing crypto provider would panic instead.
    assert!(crate::wire::hub_connect(&url, json!({})).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn administrator_commands_need_the_service() {
    let hub = hub().await;
    let (code, _, _task) = support(&hub, true);
    let req = Request::Run { shell: Shell::Cmd, command: "whoami".into(), timeout_secs: 9, admin: true };
    let out = ask(&operator(&hub), &code, req).await.unwrap();
    assert!(out["error"].as_str().unwrap().contains("not turned on"), "{out}");
    // Agents from before this existed refuse fields they do not know.
    assert!(!serde_json::to_string(&run(Shell::Cmd, "x", 1)).unwrap().contains("admin"));
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_hold() {
    let hub = hub().await;
    let (code, _, _task) = support(&hub, true);
    let op = operator(&hub);
    let start = std::time::Instant::now();
    let out = ask(&op, &code, run(Shell::Powershell, "Start-Sleep 60", 2)).await.unwrap();
    assert!(out["timed_out"] == true && start.elapsed() < Duration::from_secs(20), "{out}");
    // Larger than one encrypted frame, and over the output cap.
    let out = ask(&op, &code, run(Shell::Powershell, "'x' * 300000", 30)).await.unwrap();
    assert_eq!((out["stdout"].as_str().unwrap().len(), &out["truncated"]), (100_000, &json!(true)));
    // A process ID that belongs to another program is not closed.
    let mut child = std::process::Command::new("ping")
        .args(["-n", "60", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let close = |name: &str| Request::Close { pid, name: name.into(), force: true };
    assert!(ask(&op, &code, close("excel.exe")).await.unwrap()["error"].is_string());
    let out = ask(&op, &code, close("PING.EXE")).await.unwrap();
    assert_eq!(out["ok"], true, "{out}");
    child.wait().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn ending_a_support_session_stops_everything_waiting_on_it() {
    let hub = hub().await;
    let (code, seen) = (new_code().unwrap(), Arc::new(Mutex::new(Vec::new())));
    let log = seen.clone();
    let consent = Consent::new(|| true, move |v| log.lock().unwrap().push(v.clone()));
    let (h, c) = (hub.clone(), code.clone());
    let task = tokio::spawn(async move { run_support(&h, &c, consent).await });
    let op = operator(&hub);
    ask(&op, &code, Request::Processes {}).await.unwrap();
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(seen[0], json!({ "ready": true }));
    assert!(seen.iter().any(|v| v["request"]["op"] == "processes"), "{seen:?}");
    let running = tokio::spawn({
        let (op, code) = (op.clone(), code.clone());
        async move { call(&op, &code, &run(Shell::Powershell, "Start-Sleep 20", 30)).await.is_err() }
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    task.abort();
    let cut = tokio::time::timeout(Duration::from_secs(5), running).await.expect("the operator stayed connected");
    assert!(cut.unwrap());
    assert!(call(&op, &code, &Request::Processes {}).await.is_err());
}

/// Needs a signed-in desktop: `cargo test -- --ignored`.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn the_screen_streams_and_switches_monitor() {
    use std::sync::atomic::AtomicUsize;
    let hub = hub().await;
    let (code, _, _task) = support(&hub, true);
    let op = operator(&hub);
    // Wait until the agent is on the hub.
    ask(&op, &code, Request::Processes {}).await.unwrap();
    let ch = crate::operator::connect(&op, &code, &Request::Screen { monitor: None, max_side: 1280 }).await.unwrap();
    let (events, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let infos = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (keys, total) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (i, k, t, answer) = (infos.clone(), keys.clone(), total.clone(), events.clone());
    let show = move |m: Vec<u8>| {
        if m[0] == 0 {
            return i.lock().unwrap().push(serde_json::from_slice(&m[1..]).unwrap());
        }
        k.fetch_add(usize::from(m[0] == 2), Ordering::SeqCst);
        t.fetch_add(1, Ordering::SeqCst);
        let _ = answer.send(r#"{"t":"shown"}"#.into());
    };
    let viewer = tokio::spawn(crate::screen::view(ch, show, rx));
    tokio::time::sleep(Duration::from_secs(3)).await;
    let first = infos.lock().unwrap().iter().find(|i| i["monitors"].is_array()).expect("no monitors").clone();
    assert!(infos.lock().unwrap().iter().any(|i| i["path"] == "direct"), "stayed on the hub");
    assert!(first["monitors"].as_array().is_some_and(|m| !m.is_empty()), "{first}");
    assert_eq!(keys.load(Ordering::SeqCst), 1);
    // More than the pictures allowed on their way, so the answers were counted.
    assert!(total.load(Ordering::SeqCst) > 8, "{total:?}");
    let last = first["monitors"].as_array().unwrap().last().unwrap()["id"].clone();
    events.send(json!({ "t": "watch", "monitor": last, "max_side": 1920 }).to_string()).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(infos.lock().unwrap().iter().any(|i| i["watching"] == last && i["width"] != first["width"]));
    assert_eq!(keys.load(Ordering::SeqCst), 2);
    assert!(!viewer.is_finished());
    println!("{total:?} pictures in 6 s");
}

#[test]
fn codes_are_found_in_links_and_installer_names() {
    let code = new_code().unwrap();
    let read = invite::parse(&format!(" https://hub.example.com/join#{code}\n")).unwrap();
    assert_eq!(read, ("wss://hub.example.com".into(), code.clone()));
    assert_eq!(invite::parse(&code).unwrap().0, crate::HOME_HUB);
    assert!(invite::parse(&format!("http://example.com/join#{code}")).is_err());
    assert!(invite::parse("https://example.com/join#SHORT").is_err());
    for name in [format!("PlexarRemote_{code}.exe"), format!("PlexarRemote_for-Alberto_{code} (1).exe")] {
        assert_eq!(invite::code_in_file_name(&name).as_ref(), Some(&code), "{name}");
    }
    assert_eq!(invite::code_in_file_name("PlexarRemoteSetup_0.5.0.exe"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn hub_is_saved_only_when_it_accepts_the_token() {
    let hub = hub().await;
    let _alone = FLEET.lock().await;
    let file = crate::home().unwrap().join("operator.json");
    let _ = std::fs::remove_file(&file);
    assert!(set_hub(&hub, Some("nope")).await.is_err());
    assert!(!file.exists());
    set_hub(&hub, Some(TOKEN)).await.unwrap();
    let first: Operator = read_config("operator.json").unwrap();
    set_hub(&hub, None).await.unwrap();
    assert!(set_hub("ws://127.0.0.1:1", None).await.unwrap_err().to_string().contains("token"));
    let again: Operator = read_config("operator.json").unwrap();
    assert_eq!((first.public, again.hub), (again.public, hub));
}

/// Sends numbered messages and moves to the direct path somewhere in between.
async fn count_up(mut tx: Sender, mut todo: tokio::sync::mpsc::Receiver<Step>, say: tokio::sync::mpsc::Sender<Value>) {
    let (mut n, mut left) = (0u32, u32::MAX);
    while left > 0 {
        while let Ok(step) = todo.try_recv() {
            match step {
                Step::Say(v) => say.send(v).await.unwrap(),
                Step::Move(direct) => {
                    tx.switch(direct).await.unwrap();
                    left = 200;
                }
            }
        }
        let mut message = n.to_le_bytes().to_vec();
        // Every tenth needs more than one chunk.
        message.resize(if n.is_multiple_of(10) { 150_000 } else { 500 }, 7);
        tx.send(&message).await.unwrap();
        (n, left) = (n + 1, left - 1);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    tx.send(b"end").await.unwrap();
    // The other side still has to read it all.
    tokio::time::sleep(Duration::from_secs(5)).await;
}

async fn check_order(mut rx: Receiver) -> u32 {
    for n in 0.. {
        let message = rx.recv().await.unwrap();
        if message == b"end" {
            return n;
        }
        assert_eq!(message[..4], n.to_le_bytes());
    }
    unreachable!()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_moves_to_the_direct_path() {
    let (hub, code) = (hub().await, new_code().unwrap());
    let secret = Secret::Code(&code);
    let mut ws = hub_connect(&hub, json!({ "wait": secret.room() })).await.unwrap();
    let agent = async {
        let first = next_binary(None, &mut ws.1).await.unwrap();
        Channel::accept(ws, &first, &secret, &[]).await.unwrap().0
    };
    let viewer = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        Channel::initiate(&hub, TOKEN, &secret).await.unwrap()
    };
    let (agent, viewer) = tokio::join!(agent, viewer);
    let ((atx, mut arx), (vtx, mut vrx)) = (agent.split(), viewer.split());
    let ((asteps, atodo), (vsteps, vtodo)) = (tokio::sync::mpsc::channel(2), tokio::sync::mpsc::channel(2));
    let ((asay, mut asaid), (vsay, mut vsaid)) = (tokio::sync::mpsc::channel(2), tokio::sync::mpsc::channel(2));
    let ((theirs, viewer_at), (offers, offer)) = (tokio::sync::oneshot::channel(), tokio::sync::oneshot::channel());
    let host = tokio::spawn(direct::host(viewer_at, asteps, arx.will_move()));
    let join = tokio::spawn(direct::join(offer, vsteps, vrx.will_move()));
    let _sends = [tokio::spawn(count_up(atx, atodo, asay)), tokio::spawn(count_up(vtx, vtodo, vsay))];
    let reads = (tokio::spawn(check_order(arx)), tokio::spawn(check_order(vrx)));
    let all = async {
        assert!(offers.send(serde_json::from_value(asaid.recv().await.unwrap()["direct"].take()).unwrap()).is_ok());
        theirs.send(serde_json::from_value(vsaid.recv().await.unwrap()["addrs"].take()).unwrap()).unwrap();
        host.await.unwrap().unwrap();
        join.await.unwrap().unwrap();
        assert!(reads.0.await.unwrap() > 200 && reads.1.await.unwrap() > 200);
    };
    tokio::time::timeout(Duration::from_secs(30), all).await.unwrap();
}
