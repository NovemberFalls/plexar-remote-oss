//! Both sides of a session: `agent` is the machine being helped, `operator` is the helper.
//! Used by the command line program (`main.rs`) and the desktop app.
pub mod agent;
mod capture;
mod chat;
mod checks;
mod clip;
mod desktop;
mod direct;
mod encode;
pub mod exec;
pub mod files;
pub mod fleet;
mod input;
pub mod invite;
mod lan;
pub mod operator;
mod pace;
mod presence;
mod sas;
pub mod screen;
pub mod service;
mod sound;
#[cfg(test)]
mod tests;
pub mod update;
pub mod watch;
mod wire;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Compiled in for the file you send to people, so it needs no setup and cannot be pointed at another hub.
pub const BUILT_IN_HUB: Option<&str> = option_env!("PLEXAR_HUB_URL");

/// The hub that codes in installer names belong to. Set `PLEXAR_HUB` when you build your own copy.
pub const HOME_HUB: &str = match option_env!("PLEXAR_HUB") {
    Some(hub) => hub,
    None => "wss://remote.plexar.tech",
};

pub fn home() -> Res<PathBuf> {
    if let Some(dir) = std::env::var_os("PLEXAR_HOME") {
        return Ok(dir.into());
    }
    Ok(PathBuf::from(std::env::var("LOCALAPPDATA")?).join("PlexarRemote"))
}

pub fn read_config<T: DeserializeOwned>(name: &str) -> Res<T> {
    let text = std::fs::read_to_string(home()?.join(name)).map_err(|e| format!("{name}: {e}"))?;
    Ok(serde_json::from_str(&text)?)
}

/// Leaves the settings folder, with the keys in it, to this Windows user, administrators and Windows itself. A profile
/// can let other accounts in, such as those some developer tools make for their sandbox.
pub fn keep_private() -> Res<()> {
    // Another folder was chosen on purpose. The service protects its own.
    if std::env::var_os("PLEXAR_HOME").is_some() {
        return Ok(());
    }
    std::fs::create_dir_all(home()?)?;
    let me = format!("{}\\{}:(OI)(CI)F", std::env::var("USERDOMAIN")?, std::env::var("USERNAME")?);
    let done = std::process::Command::new(exec::system32("icacls.exe")?)
        .arg(home()?)
        .args(["/inheritance:r", "/grant:r", &me, "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F"])
        .creation_flags(exec::CREATE_NO_WINDOW)
        .output()?;
    if done.status.success() { Ok(()) } else { Err("the settings folder could not be protected".into()) }
}

pub fn write_config(name: &str, v: &impl Serialize) -> Res<()> {
    if !home()?.exists() {
        keep_private()?;
    }
    std::fs::create_dir_all(home()?)?;
    Ok(std::fs::write(home()?.join(name), serde_json::to_string_pretty(v)?)?)
}

/// Every string leaves through here, so a new check cannot forget to redact.
/// shortcut: covers emails and the current profile path only, extend before collecting free text.
pub fn redact(v: &mut Value, profile: &str) {
    match v {
        Value::String(s) => *s = redact_emails(&redact_profile(s, profile)),
        Value::Array(a) => a.iter_mut().for_each(|v| redact(v, profile)),
        Value::Object(o) => o.values_mut().for_each(|v| redact(v, profile)),
        _ => {}
    }
}

fn redact_profile(s: &str, profile: &str) -> String {
    if profile.is_empty() {
        return s.into();
    }
    // ASCII lowercasing keeps byte offsets identical to the original string.
    let (hay, needle) = (s.to_ascii_lowercase(), profile.to_ascii_lowercase());
    let (mut out, mut pos) = (String::new(), 0);
    while let Some(i) = hay[pos..].find(&needle) {
        out.push_str(&s[pos..pos + i]);
        out.push_str("%USERPROFILE%");
        pos += i + needle.len();
    }
    out + &s[pos..]
}

/// Keeps the domain, which helps diagnose wrong-tenant sign-ins.
fn redact_emails(s: &str) -> String {
    let mut out = String::new();
    for (i, part) in s.split('@').enumerate() {
        if i > 0 {
            let local = |c: char| c.is_alphanumeric() || "._%+-'".contains(c);
            let keep = out.trim_end_matches(local).len();
            if keep < out.len() {
                out.truncate(keep);
                out.push_str("***");
            }
            out.push('@');
        }
        out.push_str(part);
    }
    out
}

#[cfg(test)]
mod redaction_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_nested_strings() {
        let mut v = json!({ "a": [r"c:\users\JO\OneDrive", "mail jo.o'x+1@corp.com, b@d.io"], "n": 1 });
        redact(&mut v, r"C:\Users\jo");
        assert_eq!(v, json!({ "a": [r"%USERPROFILE%\OneDrive", "mail ***@corp.com, ***@d.io"], "n": 1 }));
    }

    #[test]
    fn rejects_unknown_checks() {
        assert!(checks::run("system & calc").is_err());
    }
}
