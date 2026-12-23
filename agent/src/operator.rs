//! The helper's side: knows the hub, its own key and the computers it may use.
use crate::agent;
use crate::exec::{MAX_TIMEOUT, Request};
use crate::fleet::{self, Level, Listed, Source};
use crate::wire::{Channel, Secret, check_hub, hex, hub_ask, keypair, parse_code, unhex_key};
use crate::{Res, home, read_config, write_config};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{sleep, timeout};

/// shortcut: the keys and token are protected only by Windows profile permissions, use DPAPI before wider rollout.
#[derive(Deserialize, Serialize, Clone)]
pub struct Operator {
    pub hub: String,
    pub token: String,
    pub private: String,
    pub public: String,
    /// What people see when this helper connects.
    #[serde(default = "windows_user")]
    pub name: String,
    /// Signs the list of who may reach what. Only the server has it.
    #[serde(default)]
    pub signer: Option<String>,
    /// Where a helper's list comes from. The server has its own.
    #[serde(default)]
    pub from: Option<Source>,
}

fn windows_user() -> String {
    std::env::var("USERNAME").unwrap_or_else(|_| "The owner".into())
}

impl Operator {
    pub fn is_server(&self) -> bool {
        self.from.is_none()
    }

    /// A server without any computers or helpers, which an invitation may replace.
    pub fn is_unused(&self) -> Res<bool> {
        let f = fleet::load()?;
        Ok(self.is_server() && f.devices.is_empty() && f.helpers.is_empty())
    }
}

pub fn exists() -> Res<bool> {
    Ok(home()?.join("operator.json").exists())
}

/// Also makes a setup from before 0.5.0 a server.
pub fn load() -> Res<Operator> {
    let mut op: Operator = read_config("operator.json")?;
    if op.is_server() && op.signer.is_none() {
        op.signer = Some(fleet::random_key()?);
        write_config("operator.json", &op)?;
    }
    Ok(op)
}

/// Makes this computer a server.
pub fn init(hub: &str, token: &str) -> Res<Operator> {
    if exists()? {
        return Err("operator.json already exists; delete it first if you really want a new key".into());
    }
    check_hub(hub)?;
    let (private, public) = keypair()?;
    let op = Operator {
        hub: hub.into(),
        token: token.into(),
        private: hex(&private),
        public: hex(&public),
        name: windows_user(),
        signer: Some(fleet::random_key()?),
        from: None,
    };
    write_config("operator.json", &op)?;
    Ok(op)
}

/// Saves the hub only after it accepts the token. The keys and list are kept.
pub async fn set_hub(hub: &str, token: Option<&str>) -> Res<()> {
    let old = if exists()? { Some(load()?) } else { None };
    if let Some(from) = old.as_ref().and_then(|o| o.from.as_ref()) {
        return Err(format!("{} chooses the hub for this app", from.by).into());
    }
    let token = match (token, &old) {
        (Some(t), _) => t,
        // A saved token is never sent to a different hub.
        (None, Some(o)) if o.hub == hub => &o.token,
        _ => return Err("enter the hub token".into()),
    };
    drop(hub_ask(hub, json!({ "token": token, "online": [] })).await?);
    let Some(old) = &old else { return init(hub, token).map(drop) };
    let op = Operator { hub: hub.into(), token: token.into(), ..old.clone() };
    write_config("operator.json", &op)?;
    // A new hub has none of the pages yet.
    fleet::edit(&op, |_| Ok(())).await
}

/// Changes the name people see.
pub async fn rename(name: &str) -> Res<()> {
    let op = Operator { name: name.trim().into(), ..load()? };
    if op.name.is_empty() {
        return Err("enter your name".into());
    }
    fleet::edit(&op, |_| Ok(())).await?;
    write_config("operator.json", &op)
}

/// Stops this app from controlling others. The files are set aside, because a server's cannot be made again.
pub fn forget() -> Res<()> {
    for name in ["operator", "fleet", "list"] {
        let file = home()?.join(format!("{name}.json"));
        if file.exists() {
            std::fs::rename(&file, home()?.join(format!("{name}-{}.old.json", fleet::now())))?;
        }
    }
    Ok(())
}

async fn known(op: &Operator) -> Res<Vec<Listed>> {
    match &op.from {
        Some(from) => fleet::fetch(&op.hub, from, &op.public, "list.json").await,
        None => Ok(fleet::load()?.devices.iter().map(|d| d.listed(Level::Admin)).collect()),
    }
}

/// The computers this app may use. The server also gets what it needs to edit them.
pub async fn devices(op: &Operator) -> Res<Value> {
    let known = known(op).await?;
    let rooms = known.iter().map(|d| fleet::room(&d.key)).collect::<Res<Vec<_>>>()?;
    let (_, reply) = hub_ask(&op.hub, json!({ "token": op.token, "online": rooms })).await?;
    let fleet = if op.is_server() { fleet::load()? } else { Default::default() };
    let here = agent::device()?.map(|d| d.public);
    let (mut list, mut arrived) = (Vec::new(), Vec::new());
    for (i, d) in known.iter().enumerate() {
        let online = reply["online"][i] == true;
        let first = reply["seen"][i]["first"].as_u64().unwrap_or(0);
        let mut v = serde_json::to_value(&d.about)?;
        v["level"] = serde_json::to_value(d.level)?;
        v["online"] = online.into();
        v["first_seen"] = first.into();
        v["last_seen"] = if online { fleet::now() } else { reply["seen"][i]["last"].as_u64().unwrap_or(0) }.into();
        v["this_computer"] = (here.as_ref() == Some(&d.key)).into();
        if let Some(own) = fleet.devices.iter().find(|x| x.key == d.key) {
            v["id"] = own.id.clone().into();
            v["created"] = own.created.into();
            let here = online || first > 0;
            v["invited_until"] = if here { 0 } else { own.expires }.into();
            if here && own.expires > 0 {
                arrived.push(own.key.clone());
            }
        }
        list.push(v);
    }
    if !arrived.is_empty() {
        fleet::edit(op, |f| {
            f.devices.iter_mut().filter(|d| arrived.contains(&d.key)).for_each(|d| d.expires = 0);
            Ok(())
        })
        .await?;
    }
    Ok(json!({ "devices": list }))
}

/// The helpers, with when they first and last used their access. Nothing secret.
pub async fn people(op: &Operator) -> Res<Value> {
    let helpers = fleet::load()?.helpers;
    let rooms = helpers.iter().map(|h| fleet::room(&h.key)).collect::<Res<Vec<_>>>()?;
    let (_, reply) = hub_ask(&op.hub, json!({ "token": op.token, "online": rooms })).await?;
    let person = |(i, h): (usize, &fleet::Helper)| {
        let seen = &reply["seen"][i];
        json!({
            "key": h.key, "name": h.name, "reach": h.reach, "created": h.created,
            "first_seen": seen["first"].as_u64().unwrap_or(0), "last_seen": seen["last"].as_u64().unwrap_or(0),
        })
    };
    Ok(helpers.iter().enumerate().map(person).collect())
}

/// `target` is a managed machine's name or a support code.
pub async fn call(op: &Operator, target: &str, req: &Request) -> Res<Value> {
    if matches!(req, Request::Screen { .. }) {
        return Err("the screen can only be viewed in the app".into());
    }
    let mut ch = connect(op, target, req).await?;
    // Longest command, plus time for the person to answer the prompt.
    timeout(Duration::from_secs(MAX_TIMEOUT + 90), ch.recv()).await?
}

/// Opens a connection and sends the request.
pub async fn connect(op: &Operator, target: &str, req: &Request) -> Res<Channel> {
    let (private, device);
    let code;
    let secret = if let Some(c) = parse_code(target) {
        code = c;
        Secret::Code(&code)
    } else if let Some(d) = known(op).await?.into_iter().find(|d| d.about.name == target) {
        (private, device) = (unhex_key(&op.private)?, unhex_key(&d.key)?);
        Secret::Key { private: &private, device: &device }
    } else {
        return Err("unknown machine: use a name from the device list or a full support code".into());
    };
    // An agent is off the hub for a moment after each session starts. Nothing has been sent yet, so retrying is safe.
    let mut tries = 0;
    let mut ch = loop {
        match Channel::initiate(&op.hub, &op.token, &secret).await {
            Err(e) if tries < 4 && e.to_string().contains("offline") => tries += 1,
            other => break other?,
        }
        sleep(Duration::from_millis(500)).await;
    };
    ch.send(&serde_json::to_value(req)?).await?;
    Ok(ch)
}
