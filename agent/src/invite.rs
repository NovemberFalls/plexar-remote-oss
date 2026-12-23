//! Invitations. The server prepares a computer's keys and place in the list, seals them with a one-time code and leaves
//! them on the hub. Whoever has the code can pick them up once, whether or not the server is on at that moment. What the
//! link does can be read any number of times; the keys are handed out once, so a link somebody else used first says so.
use crate::agent::{self, Managed};
use crate::fleet::{self, About, Device, Helper, Reach, Source};
use crate::operator::{self, Operator};
use crate::wire::{Secret, check_hub, hex, hub_ask, keypair, new_code, parse_code};
use crate::{HOME_HUB, Res, read_config, write_config};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;

const DAY: u64 = 24 * 60 * 60;

#[derive(Deserialize, Serialize)]
pub struct Invite {
    /// The server's owner, in words.
    pub by: String,
    /// Makes the computer that opens it managed.
    pub device: Option<Managed>,
    pub about: Option<About>,
    /// Lets that computer control others. This hands over the hub token.
    pub helper: Option<Operator>,
}

/// What a link does, without the keys that do it.
#[derive(Deserialize, Serialize)]
pub struct Preview {
    /// The server's owner, in words.
    pub from: String,
    owner: String,
    hub: String,
    pub about: Option<About>,
    pub device: bool,
    pub helper: bool,
}

#[derive(Serialize)]
pub struct Link {
    pub link: String,
    pub code: String,
    pub days: u64,
}

/// Adds a computer to the list and invites it. With `reach` its user can also control others.
pub async fn computer(op: &Operator, about: About, reach: Option<Reach>) -> Res<Link> {
    // The hub token is inside when they can control others, so that link is kept short-lived.
    let days = if reach.is_some() { 1 } else { 7 };
    let (private, device) = Device::new(None, about, fleet::now() + days * DAY)?;
    let user = if device.about.user.is_empty() { &device.about.name } else { &device.about.user }.clone();
    let (theirs, helper) = reach.map(|r| new_helper(op, user, r)).transpose()?.unzip();
    let invite = for_device(op, &private, &device, theirs)?;
    fleet::edit(op, |f| {
        f.devices.push(device);
        f.helpers.extend(helper);
        Ok(())
    })
    .await?;
    leave(op, &invite, days).await
}

/// A new invitation for a computer already in the list. Its old keys stop working.
pub async fn computer_again(op: &Operator, id: &str) -> Res<Link> {
    let days = 7;
    let (private, device) = fleet::edit(op, |f| {
        let old = f.devices.iter_mut().find(|d| d.id == id).ok_or("that computer is no longer in the list")?;
        let new = Device::new(Some(old.id.clone()), old.about.clone(), fleet::now() + days * DAY)?;
        *old = new.1.clone();
        Ok(new)
    })
    .await?;
    leave(op, &for_device(op, &private, &device, None)?, days).await
}

/// Invites a person to help. With `old`, that helper's present key stops working.
pub async fn person(op: &Operator, name: String, reach: Reach, old: Option<&str>) -> Res<Link> {
    let (theirs, helper) = new_helper(op, name, reach)?;
    fleet::edit(op, |f| {
        f.helpers.retain(|h| Some(&*h.key) != old);
        f.helpers.push(helper);
        Ok(())
    })
    .await?;
    let invite = Invite { by: op.name.clone(), device: None, about: None, helper: Some(theirs) };
    leave(op, &invite, 1).await
}

/// Adds the computer the server itself runs on. Windows asks for approval. `program` is the command line exe.
pub async fn this_computer(op: &Operator, program: &Path) -> Res<()> {
    let kind = if has_battery() { "Laptop" } else { "Desktop" };
    let name = fleet::load()?.free_name(&format!("{kind} - {}", op.name));
    let about = About { name, user: op.name.clone(), kind: kind.into(), ..Default::default() };
    let (private, device) = Device::new(None, about, 0)?;
    let cfg = managed(op, &private, &device)?;
    tokio::task::block_in_place(|| agent::enroll(program, &cfg))?;
    fleet::edit(op, |f| {
        f.devices.push(device);
        Ok(())
    })
    .await
}

fn has_battery() -> bool {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    const NONE: u8 = 128;
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: fills in the struct it is given.
    unsafe { GetSystemPowerStatus(&mut status) }.is_ok() && status.BatteryFlag & NONE == 0
}

fn source(op: &Operator, secret: &str) -> Res<Source> {
    Ok(Source { owner: fleet::owner(op)?, secret: secret.into(), by: op.name.clone() })
}

fn managed(op: &Operator, private: &[u8], d: &Device) -> Res<Managed> {
    Ok(Managed {
        hub: op.hub.clone(),
        private: hex(private),
        public: d.key.clone(),
        from: Some(source(op, &d.secret)?),
    })
}

fn for_device(op: &Operator, private: &[u8], d: &Device, helper: Option<Operator>) -> Res<Invite> {
    let device = Some(managed(op, private, d)?);
    Ok(Invite { by: op.name.clone(), device, about: Some(d.about.clone()), helper })
}

fn new_helper(op: &Operator, name: String, reach: Reach) -> Res<(Operator, Helper)> {
    let (private, public) = keypair()?;
    let helper = Helper { key: hex(&public), secret: fleet::random_key()?, name, reach, created: fleet::now() };
    let theirs = Operator {
        hub: op.hub.clone(),
        token: op.token.clone(),
        private: hex(&private),
        public: helper.key.clone(),
        name: helper.name.clone(),
        signer: None,
        from: Some(source(op, &helper.secret)?),
    };
    Ok((theirs, helper))
}

async fn leave(op: &Operator, invite: &Invite, days: u64) -> Res<Link> {
    let code = new_code()?;
    let preview = Preview {
        from: invite.by.clone(),
        owner: fleet::owner(op)?,
        hub: op.hub.clone(),
        about: invite.about.clone(),
        device: invite.device.is_some(),
        helper: invite.helper.is_some(),
    };
    let key = fleet::code_key(&code);
    let data = fleet::seal(&key, &serde_json::to_vec(&preview)?)?;
    let keys = fleet::seal(&key, &serde_json::to_vec(invite)?)?;
    let expires = fleet::now() + days * DAY;
    let offer = json!({ "room": Secret::Code(&code).room(), "data": data, "keys": keys, "expires": expires });
    drop(hub_ask(&op.hub, json!({ "token": op.token, "offer": offer })).await?);
    let site = op.hub.replacen("ws", "http", 1);
    Ok(Link { link: format!("{}/join#{code}", site.trim_end_matches('/')), code, days })
}

/// Reads a link, or the bare code from an installer's file name, which is always for [`HOME_HUB`].
pub fn parse(link: &str) -> Res<(String, String)> {
    let bad = "that is not a join link";
    let link = link.trim();
    if let Some(code) = parse_code(link) {
        return Ok((HOME_HUB.into(), code));
    }
    let (site, code) = link.split_once("/join#").ok_or(bad)?;
    if !site.starts_with("http") {
        return Err(bad.into());
    }
    let hub = site.replacen("http", "ws", 1);
    check_hub(&hub)?;
    Ok((hub, parse_code(code).ok_or(bad)?))
}

/// `PlexarRemote_for-Alberto_<code> (1).exe` holds a code.
pub fn code_in_file_name(name: &str) -> Option<String> {
    name.rsplit(|c: char| !c.is_ascii_alphanumeric()).find_map(parse_code)
}

/// Looks at an invitation without using it up.
pub async fn read(link: &str) -> Res<Preview> {
    let (hub, code) = parse(link)?;
    let (_, reply) = hub_ask(&hub, json!({ "open": Secret::Code(&code).room() })).await?;
    let data = reply["data"].as_str().ok_or(USED)?;
    let preview: Preview = fleet::open(&fleet::code_key(&code), data)
        .map_err(|_| "this link is damaged or was made by an older version; ask for a new one")?;
    if preview.hub.trim_end_matches('/') != hub {
        return Err(LIES.into());
    }
    Ok(preview)
}

const USED: &str = "this link has been used or has expired; ask for a new one. If you did not use it yourself, tell \
    the person who sent it, because somebody else may have";
const LIES: &str = "the link does not do what it says; ask for a new one";

/// Uses the invitation up. The hub hands out the keys once.
pub(crate) async fn take(link: &str) -> Res<Invite> {
    let (hub, code) = parse(link)?;
    let preview = read(link).await?;
    let (_, reply) = hub_ask(&hub, json!({ "take": Secret::Code(&code).room() })).await?;
    let invite: Invite = fleet::open(&fleet::code_key(&code), reply["keys"].as_str().ok_or(USED)?)?;
    let hubs = [invite.device.as_ref().map(|d| &d.hub), invite.helper.as_ref().map(|o| &o.hub)];
    let same = (invite.device.is_some(), invite.helper.is_some()) == (preview.device, preview.helper);
    if !same || hubs.into_iter().flatten().any(|h| *h != preview.hub) {
        return Err(LIES.into());
    }
    Ok(invite)
}

/// Uses the invitation up and does what it says. Returns what happened, in words. `program` is the command line exe.
pub async fn join(link: &str, program: &Path) -> Res<String> {
    let preview = read(link).await?;
    if preview.helper && operator::exists()? && !read_config::<Operator>("operator.json")?.is_unused()? {
        return Err("this app already controls other computers. Choose Forget this hub under Settings first".into());
    }
    if preview.device {
        agent::check_owner(&preview.owner)?;
    }
    let invite = take(link).await?;
    let mut news = Vec::new();
    if let Some(cfg) = &invite.device {
        let admin = tokio::task::block_in_place(|| agent::enroll(program, cfg))
            .map_err(|e| format!("{e}. The link is used up now, so ask for a new one to try again"))?;
        news.push(format!("{} can now help on this computer.", invite.by));
        if !admin {
            news.push("Without an administrator's approval, they cannot help at the lock screen.".into());
        }
    }
    if let Some(op) = &invite.helper {
        write_config("operator.json", op)?;
        news.push("You can now control the computers you were given.".into());
    }
    Ok(news.join(" "))
}
