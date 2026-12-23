//! Who may reach which computer. One computer, the server, keeps the whole list and signs a page of it for every
//! computer and helper. The hub stores the pages sealed: it can hold one back, but not read, change or invent one.
use crate::operator::Operator;
use crate::wire::{Secret, hash, hex, hub_ask, keypair, parse_code, unhex, unhex_key};
use crate::{Res, home, read_config, write_config};
use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use aws_lc_rs::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::collections::HashSet;
use std::time::SystemTime;

/// What the owner sees and can edit about a computer.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct About {
    pub name: String,
    pub user: String,
    pub kind: String,
    pub group: String,
    pub location: String,
    /// Someone using the computer must agree first. Without this, helpers get in at any time.
    pub ask: bool,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct Device {
    /// Stays the same when a new installer gives the computer new keys.
    pub id: String,
    pub key: String,
    pub secret: String,
    #[serde(flatten)]
    pub about: About,
    /// When its installer was made. 0 for one from before this was kept.
    #[serde(default)]
    pub created: u64,
    /// When its installer stops working. 0 once the computer has been online.
    #[serde(default)]
    pub expires: u64,
}

/// The computers a helper may use.
#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Reach {
    /// What they may do there.
    #[serde(default)]
    pub level: Level,
    pub all: bool,
    pub groups: Vec<String>,
    /// Device ids.
    pub devices: Vec<String>,
}

/// What a helper may do on a computer. Each level includes the ones before it. The computer itself enforces it.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// See the screen, run the health checks and chat.
    View,
    /// Also the mouse, keyboard, clipboard and sound.
    Control,
    /// Also files, programs and commands, as the person who is signed in.
    Full,
    /// Also commands as administrator, the lock screen and administrator prompts. Lists from before 0.11 name no level,
    /// and gave everyone this.
    #[default]
    Admin,
}

impl Reach {
    fn covers(&self, d: &Device) -> bool {
        let group = |g: &String| !d.about.group.is_empty() && g.eq_ignore_ascii_case(&d.about.group);
        self.all || self.devices.contains(&d.id) || self.groups.iter().any(group)
    }
}

#[derive(Deserialize, Serialize, Clone)]
pub struct Helper {
    pub key: String,
    pub secret: String,
    pub name: String,
    pub reach: Reach,
    /// When their link was made.
    #[serde(default)]
    pub created: u64,
}

#[derive(Deserialize, Serialize, Clone, Default)]
pub struct Fleet {
    pub seq: u64,
    /// Also those without any computer yet.
    #[serde(default)]
    pub groups: Vec<String>,
    pub devices: Vec<Device>,
    pub helpers: Vec<Helper>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Person {
    pub name: String,
    pub key: String,
    #[serde(default)]
    pub level: Level,
}

/// A computer's page.
#[derive(Deserialize, Serialize, Debug, PartialEq)]
pub struct Access {
    pub ask: bool,
    pub people: Vec<Person>,
}

/// One line of a helper's page.
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Listed {
    pub key: String,
    /// What the reader of this page may do there.
    #[serde(default)]
    pub level: Level,
    #[serde(flatten)]
    pub about: About,
}

/// Where a computer or helper finds its page, and how it knows the page is real.
#[derive(Deserialize, Serialize, Clone)]
pub struct Source {
    /// The server's public signing key.
    pub owner: String,
    /// Opens this one's pages only.
    pub secret: String,
    /// The server's owner, in words.
    pub by: String,
}

#[derive(Deserialize, Serialize, Clone)]
struct Page {
    owner: String,
    name: String,
    seq: u64,
    data: String,
    sig: String,
}

impl Page {
    /// Both hubs build this same text.
    fn signed(&self) -> String {
        format!("plexar-remote/page/1\n{}\n{}\n{}\n{}", self.owner, self.name, self.seq, self.data)
    }

    fn new(signer: &Ed25519KeyPair, seq: u64, key: &str, secret: &str, content: &impl Serialize) -> Res<Self> {
        let data = seal(&unhex_key(secret)?, &serde_json::to_vec(content)?)?;
        let owner = hex(signer.public_key().as_ref());
        let mut page = Self { owner, name: room(key)?, seq, data, sig: String::new() };
        page.sig = hex(signer.sign(page.signed().as_bytes()).as_ref());
        Ok(page)
    }

    fn is_from(&self, owner: &str, name: &str) -> bool {
        let (Ok(key), Ok(sig)) = (unhex(owner), unhex(&self.sig)) else { return false };
        self.owner == owner
            && self.name == name
            && UnparsedPublicKey::new(&ED25519, key).verify(self.signed().as_bytes(), &sig).is_ok()
    }
}

/// Where a key's owner is found on the hub.
pub fn room(key: &str) -> Res<String> {
    Ok(Secret::Key { private: &[], device: &unhex_key(key)? }.room())
}

pub fn random_key() -> Res<String> {
    let mut raw = [0; 32];
    getrandom::fill(&mut raw)?;
    Ok(hex(&raw))
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn seal(key: &[u8], plain: &[u8]) -> Res<String> {
    let mut data = plain.to_vec();
    let nonce = RandomizedNonceKey::new(&AES_256_GCM, key)
        .and_then(|k| k.seal_in_place_append_tag(Aad::empty(), &mut data))
        .map_err(|_| "could not encrypt")?;
    Ok(hex(nonce.as_ref()) + &hex(&data))
}

pub fn open<T: DeserializeOwned>(key: &[u8], sealed: &str) -> Res<T> {
    let bad = "the data from the hub could not be opened";
    let mut data = unhex(sealed)?;
    let (nonce, data) = data.split_at_mut_checked(NONCE_LEN).ok_or(bad)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| bad)?;
    let key = RandomizedNonceKey::new(&AES_256_GCM, key).map_err(|_| bad)?;
    let plain = key.open_in_place(nonce, Aad::empty(), data).map_err(|_| bad)?;
    Ok(serde_json::from_slice(plain)?)
}

/// The key an invitation is sealed with. The hub knows only its room, which says nothing about this.
pub fn code_key(code: &str) -> [u8; 32] {
    hash("invite", code.as_bytes())
}

/// The newest page for `key`. The last one seen is kept in the file `cache`: it is used when the hub does not answer,
/// and a hub that sends an older page is not believed. A hub that answers that it has no page at all has had it
/// deleted, so the kept one is not used either: otherwise a removed helper would stay in for as long as that lasts.
pub async fn fetch<T: DeserializeOwned>(hub: &str, from: &Source, key: &str, cache: &str) -> Res<T> {
    let name = room(key)?;
    let real = |p: &Page| p.is_from(&from.owner, &name);
    let mut kept = read_config::<Page>(cache).ok().filter(real);
    let asked = hub_ask(hub, json!({ "get": { "owner": from.owner, "name": name } })).await;
    let sent = asked.and_then(|(_, v)| Ok(serde_json::from_value::<Option<Page>>(v["page"].clone())?));
    let (sent, problem) = match sent {
        Ok(None) => {
            kept = None;
            (None, "the hub has no list for this computer".into())
        }
        Ok(p) => (p.filter(real), "the hub sent a list that is not for this computer".into()),
        Err(e) => (None, e),
    };
    let newest = match (sent, kept) {
        (Some(s), Some(k)) if s.seq <= k.seq => k,
        (Some(s), _) => {
            write_config(cache, &s)?;
            s
        }
        (None, Some(k)) => k,
        (None, None) => return Err(problem),
    };
    open(&unhex_key(&from.secret)?, &newest.data)
}

// ---- on the server ----

fn signer(op: &Operator) -> Res<Ed25519KeyPair> {
    let seed = op.signer.as_ref().ok_or("only the server can change who has access")?;
    Ok(Ed25519KeyPair::from_seed_unchecked(&unhex_key(seed)?).map_err(|_| "the signing key is damaged")?)
}

/// The server's public signing key.
pub fn owner(op: &Operator) -> Res<String> {
    Ok(hex(signer(op)?.public_key().as_ref()))
}

pub fn load() -> Res<Fleet> {
    if home()?.join("fleet.json").exists() { read_config("fleet.json") } else { Ok(Fleet::default()) }
}

impl Fleet {
    fn check(&mut self) -> Res<()> {
        let mut groups: Vec<String> = Vec::new();
        // One spelling for each group, wherever it is named.
        let mut known = |g: &mut String| {
            tidy(g);
            match groups.iter().find(|k| k.to_lowercase() == g.to_lowercase()) {
                Some(k) => *g = k.clone(),
                None if !g.is_empty() => groups.push(g.clone()),
                None => {}
            }
        };
        self.groups.iter_mut().for_each(&mut known);
        self.devices.iter_mut().for_each(|d| known(&mut d.about.group));
        self.helpers.iter_mut().flat_map(|h| &mut h.reach.groups).for_each(&mut known);
        self.groups = groups;
        let mut names = HashSet::new();
        for d in &mut self.devices {
            let a = &mut d.about;
            for field in [&mut a.name, &mut a.user, &mut a.kind, &mut a.location] {
                tidy(field);
            }
            if a.name.is_empty() {
                return Err("give the computer a name".into());
            }
            if parse_code(&a.name).is_some() {
                return Err("that name looks like a support code; choose another".into());
            }
            if !names.insert(a.name.to_lowercase()) {
                return Err(format!("there is already a computer called {}", a.name).into());
            }
        }
        let ids: HashSet<&String> = self.devices.iter().map(|d| &d.id).collect();
        for h in &mut self.helpers {
            h.reach.devices.retain(|id| ids.contains(id));
            h.reach.groups.retain(|g| !g.is_empty());
            tidy(&mut h.name);
            if h.name.is_empty() {
                return Err("give the person a name".into());
            }
        }
        Ok(())
    }

    /// Renames a group and sets which computers are in it. An empty `old` makes a new one.
    pub fn set_group(&mut self, old: &str, name: &str, devices: &[String]) -> Res<()> {
        let mut name = name.to_string();
        tidy(&mut name);
        if name.is_empty() {
            return Err("give the group a name".into());
        }
        let same = name.to_lowercase() == old.to_lowercase();
        if !same && self.groups.iter().any(|g| g.to_lowercase() == name.to_lowercase()) {
            return Err(format!("there is already a group called {name}").into());
        }
        self.groups.retain(|g| g != old);
        self.groups.push(name.clone());
        for d in &mut self.devices {
            if devices.contains(&d.id) {
                d.about.group = name.clone();
            } else if d.about.group == old {
                d.about.group.clear();
            }
        }
        self.helpers.iter_mut().flat_map(|h| &mut h.reach.groups).filter(|g| *g == old).for_each(|g| *g = name.clone());
        Ok(())
    }

    /// Its computers stay, without a group. Helpers who reached them through it no longer do.
    pub fn remove_group(&mut self, name: &str) {
        self.groups.retain(|g| g != name);
        self.devices.iter_mut().filter(|d| d.about.group == name).for_each(|d| d.about.group.clear());
        self.helpers.iter_mut().for_each(|h| h.reach.groups.retain(|g| g != name));
    }

    /// `name`, with a number when it is taken.
    pub fn free_name(&self, name: &str) -> String {
        let taken = |n: &String| self.devices.iter().any(|d| d.about.name.eq_ignore_ascii_case(n));
        let more = (2..).map(|i| format!("{name} {i}"));
        std::iter::once(name.to_string()).chain(more).find(|n| !taken(n)).expect("endless")
    }

    /// Everyone who may reach a computer, the server's owner first.
    fn people(&self, me: &Operator, d: &Device) -> Vec<Person> {
        let helpers = self.helpers.iter().filter(|h| h.reach.covers(d));
        let mine = Person { name: me.name.clone(), key: me.public.clone(), level: Level::Admin };
        let theirs = |h: &Helper| Person { name: h.name.clone(), key: h.key.clone(), level: h.reach.level };
        std::iter::once(mine).chain(helpers.map(theirs)).collect()
    }

    /// A page for everyone in the list, and an empty one for everyone who was in `before` only.
    fn pages(&self, op: &Operator, before: &Fleet) -> Res<Vec<Page>> {
        let signer = signer(op)?;
        let mut pages = Vec::new();
        for d in &self.devices {
            let access = Access { ask: d.about.ask, people: self.people(op, d) };
            pages.push(Page::new(&signer, self.seq, &d.key, &d.secret, &access)?);
        }
        for h in &self.helpers {
            let list: Vec<Listed> =
                self.devices.iter().filter(|d| h.reach.covers(d)).map(|d| d.listed(h.reach.level)).collect();
            pages.push(Page::new(&signer, self.seq, &h.key, &h.secret, &list)?);
        }
        for d in before.devices.iter().filter(|d| !self.devices.iter().any(|n| n.key == d.key)) {
            let nobody = Access { ask: true, people: Vec::new() };
            pages.push(Page::new(&signer, self.seq, &d.key, &d.secret, &nobody)?);
        }
        for h in before.helpers.iter().filter(|h| !self.helpers.iter().any(|n| n.key == h.key)) {
            pages.push(Page::new(&signer, self.seq, &h.key, &h.secret, &Vec::<Listed>::new())?);
        }
        Ok(pages)
    }
}

impl Device {
    /// With new keys. Also returns the private one, which is not kept.
    pub fn new(id: Option<String>, about: About, expires: u64) -> Res<(Vec<u8>, Self)> {
        let (private, public) = keypair()?;
        let key = hex(&public);
        let id = id.unwrap_or_else(|| key[..16].into());
        Ok((private, Self { id, key, secret: random_key()?, about, created: now(), expires }))
    }

    pub fn listed(&self, level: Level) -> Listed {
        Listed { key: self.key.clone(), level, about: self.about.clone() }
    }
}

fn tidy(s: &mut String) {
    *s = s.chars().filter(|c| !c.is_control()).take(60).collect::<String>().trim().into();
}

/// Changes the list, tells the hub, then saves. Nothing is saved when the hub cannot be told.
/// shortcut: sends every page each time, send only the changed ones past a few hundred computers.
pub async fn edit<T>(op: &Operator, change: impl FnOnce(&mut Fleet) -> Res<T>) -> Res<T> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let before = load()?;
    let mut fleet = before.clone();
    let done = change(&mut fleet)?;
    fleet.check()?;
    // The clock keeps the number growing even after this file is restored from a backup.
    let clock = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_millis() as u64;
    fleet.seq = clock.max(before.seq + 1);
    let pages = fleet.pages(op, &before)?;
    if !pages.is_empty() {
        drop(hub_ask(&op.hub, json!({ "token": op.token, "put": pages })).await?);
    }
    write_config("fleet.json", &fleet)?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_cannot_be_read_changed_or_swapped() {
        let signer = Ed25519KeyPair::generate().unwrap();
        let (key, secret) = (random_key().unwrap(), random_key().unwrap());
        let access =
            Access { ask: true, people: vec![Person { name: "Alberto".into(), key: key.clone(), level: Level::View }] };
        let page = Page::new(&signer, 7, &key, &secret, &access).unwrap();
        let (owner, name) = (page.owner.clone(), room(&key).unwrap());
        assert!(page.is_from(&owner, &name));
        assert_eq!(open::<Access>(&unhex_key(&secret).unwrap(), &page.data).unwrap(), access);
        assert!(open::<Access>(&unhex_key(&key).unwrap(), &page.data).is_err());
        assert!(!page.data.contains(&hex(b"Alberto")));
        assert!(!page.is_from(&random_key().unwrap(), &name));
        assert!(!page.is_from(&owner, &room(&secret).unwrap()));
        assert!(!Page { seq: 8, ..page.clone() }.is_from(&owner, &name));
        assert!(!Page { data: format!("{}00", page.data), ..page }.is_from(&owner, &name));
    }

    #[test]
    fn levels_are_ordered_and_old_lists_keep_everything() {
        assert!(Level::View < Level::Control && Level::Control < Level::Full && Level::Full < Level::Admin);
        let old: Reach = serde_json::from_str(r#"{"all":true,"groups":[],"devices":[]}"#).unwrap();
        assert_eq!(old.level, Level::Admin);
        assert!(serde_json::from_str::<Level>(r#""owner""#).is_err(), "an unknown level must not let anyone in");
    }

    #[test]
    fn groups_can_be_made_first_renamed_and_removed() {
        let device = |id: &str, group: &str| {
            let about = About { name: id.into(), group: group.into(), ..Default::default() };
            Device::new(Some(id.into()), about, 0).unwrap().1
        };
        let reach =
            Reach { groups: vec!["leadership".into()], devices: vec!["a".into(), "gone".into()], ..Default::default() };
        let helper = Helper { key: "k".into(), secret: "s".into(), name: "Sam".into(), reach, created: 0 };
        let mut f = Fleet { groups: vec!["Leadership".into()], helpers: vec![helper], ..Default::default() };
        f.devices = vec![device("a", " LEADERSHIP "), device("b", "Stores"), device("c", "")];
        f.check().unwrap();
        let groups = |f: &Fleet| f.devices.iter().map(|d| d.about.group.clone()).collect::<Vec<_>>();
        assert_eq!(
            (f.groups.clone(), groups(&f)),
            (vec!["Leadership".into(), "Stores".into()], vec!["Leadership".into(), "Stores".into(), String::new()])
        );
        assert_eq!(
            (&*f.helpers[0].reach.groups, &*f.helpers[0].reach.devices),
            (&["Leadership".to_string()][..], &["a".to_string()][..])
        );
        assert!(f.set_group("", "stores", &[]).is_err() && f.set_group("", " ", &[]).is_err());
        f.set_group("", "Empty", &[]).unwrap();
        // Renamed, with "a" taken out and "c" put in. The helper follows the group.
        f.set_group("Leadership", "Board", &["c".into()]).unwrap();
        f.check().unwrap();
        assert_eq!(groups(&f), ["", "Stores", "Board"]);
        assert!(f.helpers[0].reach.groups == ["Board"] && f.groups.contains(&"Empty".into()));
        f.remove_group("Board");
        f.check().unwrap();
        assert!(f.groups == ["Stores", "Empty"] && groups(&f)[2].is_empty() && f.helpers[0].reach.groups.is_empty());
    }

    #[test]
    fn helpers_reach_only_what_they_were_given() {
        let device = |id: &str, group: &str| {
            let about = About { group: group.into(), ..Default::default() };
            Device::new(Some(id.into()), about, 0).unwrap().1
        };
        let (a, b, none) = (device("a", "Leadership"), device("b", "Kitchen"), device("c", ""));
        let reach = Reach { groups: vec!["leadership".into(), String::new()], ..Default::default() };
        assert!(reach.covers(&a) && !reach.covers(&b) && !reach.covers(&none));
        assert!(Reach { devices: vec!["b".into()], ..Default::default() }.covers(&b));
        assert!(Reach { all: true, ..Default::default() }.covers(&none) && !Reach::default().covers(&a));
    }
}
