//! What the server leaves on the hub, in one JSON file. All of it is sealed: the hub cannot read it.
use crate::is_room;
use aws_lc_rs::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Deserialize, Serialize, Clone)]
struct Page {
    owner: String,
    name: String,
    seq: u64,
    data: String,
    sig: String,
}

#[derive(Deserialize, Serialize, Clone)]
struct Offer {
    /// What the link does.
    data: String,
    /// What it takes to do it. Handed out once.
    keys: String,
    expires: u64,
}

/// When a computer or helper first and last reached the hub, in seconds.
#[derive(Deserialize, Serialize, Clone, Copy, Default)]
struct Seen {
    first: u64,
    last: u64,
}

#[derive(Deserialize, Serialize, Default)]
struct Kept {
    pages: BTreeMap<String, Page>,
    #[serde(deserialize_with = "whole_offers")]
    offers: BTreeMap<String, Offer>,
    /// By room, only for those in a server's list.
    #[serde(default)]
    seen: BTreeMap<String, Seen>,
}

/// Links from before 0.11 handed out their keys any number of times, so they end here.
fn whole_offers<'de, D: serde::Deserializer<'de>>(from: D) -> Result<BTreeMap<String, Offer>, D::Error> {
    let all = BTreeMap::<String, Value>::deserialize(from)?;
    Ok(all.into_iter().filter_map(|(room, o)| Some((room, serde_json::from_value(o).ok()?))).collect())
}

pub struct Store {
    file: PathBuf,
    kept: Kept,
}

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

impl Page {
    /// Signed by the owner it names, so the hub token alone does not let anyone replace another server's pages.
    fn is_real(&self) -> bool {
        let text = format!("plexar-remote/page/1\n{}\n{}\n{}\n{}", self.owner, self.name, self.seq, self.data);
        let (Some(key), Some(sig)) = (unhex(&self.owner), unhex(&self.sig)) else { return false };
        is_room(&self.owner)
            && is_room(&self.name)
            && UnparsedPublicKey::new(&ED25519, key).verify(text.as_bytes(), &sig).is_ok()
    }

    fn place(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

impl Store {
    pub fn open(file: PathBuf) -> std::io::Result<Self> {
        let kept = match std::fs::read(&file) {
            Ok(text) => serde_json::from_slice(&text)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Kept::default(),
            Err(e) => return Err(e),
        };
        Ok(Self { file, kept })
    }

    /// Written beside the old file first, so a crash half way loses nothing.
    fn save(&self) -> Value {
        let new = self.file.with_extension("new");
        let saved = serde_json::to_vec(&self.kept)
            .map_err(std::io::Error::from)
            .and_then(|text| std::fs::write(&new, text))
            .and_then(|()| std::fs::rename(&new, &self.file));
        match saved {
            Ok(()) => json!({ "ok": true }),
            Err(_) => json!({ "error": "the hub could not save that" }),
        }
    }

    /// `every` skips the write when the last one is that recent. Strangers' rooms are not kept.
    pub fn touch(&mut self, room: &str, every: u64) {
        let now = now();
        let Some(seen) = self.kept.seen.get_mut(room) else { return };
        if seen.first == 0 || now > seen.last + every {
            *seen = Seen { first: if seen.first == 0 { now } else { seen.first }, last: now };
            self.save();
        }
    }

    /// Whether a room belongs to someone in a server's list.
    pub fn knows(&self, room: &str) -> bool {
        self.kept.seen.contains_key(room)
    }

    pub fn seen(&self, rooms: &[Value]) -> Value {
        rooms.iter().map(|r| json!(r.as_str().and_then(|r| self.kept.seen.get(r)))).collect()
    }

    /// Requests that need no token. A page is sealed, and an invitation's room is known only to its link.
    pub fn read(&mut self, hello: &Value) -> Option<Value> {
        if let (Some(owner), Some(name)) = (hello["get"]["owner"].as_str(), hello["get"]["name"].as_str()) {
            // A helper's app has no other contact without a token.
            self.touch(name, 300);
            return Some(json!({ "page": self.kept.pages.get(&format!("{owner}/{name}")) }));
        }
        if let Some(room) = hello["open"].as_str() {
            let offer = self.kept.offers.get(room).filter(|o| o.expires > now());
            return Some(json!({ "data": offer.map(|o| &o.data) }));
        }
        // Anyone may ask, so only a real removal costs a write. Gone before it is handed out, so nobody gets it twice.
        let Some(offer) = self.kept.offers.remove(hello["take"].as_str()?) else {
            return Some(json!({ "keys": null }));
        };
        let saved = self.save();
        if !saved["error"].is_null() {
            return Some(saved);
        }
        Some(json!({ "keys": (offer.expires > now()).then_some(offer.keys) }))
    }

    /// Requests that need the token.
    pub fn write(&mut self, hello: &Value) -> Option<Value> {
        if !hello["put"].is_null() {
            let Ok(pages) = serde_json::from_value::<Vec<Page>>(hello["put"].clone()) else {
                return Some(json!({ "error": "the list is damaged" }));
            };
            let old = |p: &Page| self.kept.pages.get(&p.place()).is_some_and(|k| k.seq >= p.seq);
            if !pages.iter().all(Page::is_real) || pages.iter().any(old) {
                return Some(json!({ "error": "the hub has a newer list, or the signature is wrong" }));
            }
            for p in &pages {
                self.kept.seen.entry(p.name.clone()).or_default();
            }
            self.kept.pages.extend(pages.into_iter().map(|p| (p.place(), p)));
            return Some(self.save());
        }
        let offer = serde_json::from_value::<Offer>(hello["offer"].clone()).ok()?;
        let room = hello["offer"]["room"].as_str().filter(|r| is_room(r))?;
        self.kept.offers.retain(|_, o| o.expires > now());
        self.kept.offers.insert(room.into(), offer);
        Some(self.save())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offer_is_taken_once_and_an_unknown_one_writes_nothing() {
        let file = std::env::temp_dir().join(format!("plexar-hub-close-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let mut store = Store::open(file.clone()).unwrap();
        assert_eq!(store.read(&json!({ "take": "nothing" })), Some(json!({ "keys": null })));
        assert!(!file.exists());
        let offer = |expires| Offer { data: String::new(), keys: "k".into(), expires };
        store.kept.offers.insert("old".into(), offer(0));
        store.kept.offers.insert("a".into(), offer(u64::MAX));
        assert_eq!(store.read(&json!({ "take": "old" })), Some(json!({ "keys": null })));
        assert_eq!(store.read(&json!({ "take": "a" })), Some(json!({ "keys": "k" })));
        assert_eq!(store.read(&json!({ "take": "a" })), Some(json!({ "keys": null })));
        assert!(file.exists());
        std::fs::remove_file(&file).unwrap();
    }
}
