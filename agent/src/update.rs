//! Keeps the managed agent up to date by itself. The app has its own updater. Both read the same list of downloads and
//! trust only files signed with the release key.
use crate::exec::{CREATE_NO_WINDOW, system32};
use crate::{Res, agent, home, service};
use serde::Deserialize;
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::time::sleep;

/// Set `PLEXAR_FEED` when you build your own copy, and change `KEY` and `app/src-tauri/tauri.conf.json` with it.
const FEED: &str = match option_env!("PLEXAR_FEED") {
    Some(feed) => feed,
    None => "https://remote.plexar.tech/latest.json",
};
pub const KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAyOEE3MUMwMUQ4QUIwQUYKUldTdnNJb2R3SEdLQXEreGNJM3ljUWVUcFJXWHBiVmQ1TmZiNVBWL3A2RS80eGpOYVlwQWJidCsK";

const FIRST: Duration = Duration::from_secs(60);
const EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// Tells the service that its program file was replaced.
pub const REPLACED: u32 = 77;
/// Sessions open right now. An update waits for them.
static BUSY: AtomicUsize = AtomicUsize::new(0);

#[derive(Deserialize)]
struct Feed {
    version: String,
    agent: Signed,
    platforms: HashMap<String, Signed>,
}

#[derive(Deserialize)]
struct Signed {
    url: String,
    signature: String,
}

/// Counts a session while it lives.
pub struct Busy(());

pub fn busy() -> Busy {
    BUSY.fetch_add(1, Ordering::SeqCst);
    Busy(())
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.fetch_sub(1, Ordering::SeqCst);
    }
}

fn is_busy() -> bool {
    BUSY.load(Ordering::SeqCst) > 0
}

fn parts(version: &str) -> Option<[u64; 3]> {
    version.split('.').map(|p| p.parse().ok()).collect::<Option<Vec<_>>>()?.try_into().ok()
}

fn is_newer(offered: &str, than: &str) -> bool {
    matches!((parts(offered), parts(than)), (Some(o), Some(t)) if o > t)
}

/// Windows ships curl. Whatever it downloads is checked by `verify` before use.
fn download(url: &str, to: &Path) -> Res<Vec<u8>> {
    let _ = std::fs::remove_file(to);
    let done = Command::new(system32("curl.exe")?)
        .args(["--fail", "--silent", "--show-error", "--location", "--proto", "=https", "--max-time", "600"])
        .args(["--max-filesize", "200000000", "--output"])
        .arg(to)
        .arg(url)
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    if !done.status.success() {
        return Err(format!("the download failed: {}", String::from_utf8_lossy(&done.stderr).trim()).into());
    }
    Ok(std::fs::read(to)?)
}

/// The signed comment names the file, so neither an old release nor another program can be passed off as this one.
pub fn verify(key: &str, data: &[u8], signature: &str, name: &str) -> Res<()> {
    let text = |s: &str| -> Res<String> { Ok(String::from_utf8(base64(s)?)?) };
    let key = minisign_verify::PublicKey::decode(&text(key)?).map_err(|e| e.to_string())?;
    let signature = minisign_verify::Signature::decode(&text(signature)?).map_err(|e| e.to_string())?;
    key.verify(data, &signature, false).map_err(|_| "the download is not signed with the release key")?;
    if !signature.trusted_comment().split('\t').any(|part| part.strip_prefix("file:") == Some(name)) {
        return Err("the download is another file or version".into());
    }
    Ok(())
}

fn base64(s: &str) -> Res<Vec<u8>> {
    let (mut out, mut bits, mut count) = (Vec::new(), 0u32, 0);
    for c in s.trim().trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("the signature is damaged".into()),
        };
        bits = bits << 6 | u32::from(v);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    Ok(out)
}

fn feed(folder: &Path) -> Res<Feed> {
    let file = folder.join("latest.json");
    let read = download(FEED, &file);
    let _ = std::fs::remove_file(&file);
    Ok(serde_json::from_slice(&read?)?)
}

/// The installed agent's own file. `None` for a copy that runs from somewhere else, such as a test.
fn installed() -> Res<Option<PathBuf>> {
    let exe = std::env::current_exe()?;
    Ok((service::is_service_agent() || exe == home()?.join("plexar-remote.exe")).then_some(exe))
}

/// Replaces `exe` when there is a newer release. Windows lets a running program be renamed, not overwritten.
/// shortcut: a release that starts but cannot connect stays, so try each one on a spare computer before publishing.
fn replace(exe: &Path) -> Res<bool> {
    let folder = exe.parent().ok_or("no folder")?;
    let feed = feed(folder)?;
    if !is_newer(&feed.version, env!("CARGO_PKG_VERSION")) {
        return Ok(false);
    }
    let new = folder.join("plexar-remote.new.exe");
    let data = download(&feed.agent.url, &new)?;
    verify(KEY, &data, &feed.agent.signature, &format!("plexar-remote_{}.exe", feed.version))?;
    // A program that cannot even start here must not replace one that works.
    let says = Command::new(&new).arg("version").creation_flags(CREATE_NO_WINDOW).output()?;
    if String::from_utf8_lossy(&says.stdout).trim() != feed.version {
        return Err("the new version does not start on this computer".into());
    }
    if is_busy() {
        return Ok(false);
    }
    let old = folder.join("plexar-remote.old.exe");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old)?;
    if let Err(e) = std::fs::rename(&new, exe) {
        std::fs::rename(&old, exe)?;
        return Err(e.into());
    }
    Ok(true)
}

/// Runs beside the agent. Ends this program once a new version has taken its place.
pub async fn keep() {
    let Ok(Some(exe)) = installed() else { return std::future::pending().await };
    sleep(FIRST).await;
    loop {
        if !is_busy() {
            let this = exe.clone();
            match tokio::task::spawn_blocking(move || replace(&this)).await {
                Ok(Ok(true)) => {
                    crate::screen::let_go();
                    if service::is_service_agent() {
                        std::process::exit(REPLACED as i32);
                    }
                    let _ = agent::start(&exe);
                    std::process::exit(0);
                }
                Ok(Err(e)) => eprintln!("No update: {e}"),
                _ => {}
            }
        }
        sleep(if is_busy() { FIRST } else { EVERY }).await;
    }
}

/// Puts the newest installer in Downloads, with the invitation in its name. Changing the file itself would break its
/// signature. The hub's download page does the same for people who open the link.
pub fn save_installer(code: &str, user: &str) -> Res<PathBuf> {
    let feed = feed(&home()?)?;
    let signed = feed.platforms.get("windows-x86_64").ok_or("there is no Windows installer to download")?;
    let user: String = user.chars().filter(char::is_ascii_alphanumeric).take(15).collect();
    let whose = if user.is_empty() { String::new() } else { format!("for-{user}_") };
    let downloads = PathBuf::from(std::env::var("USERPROFILE")?).join("Downloads");
    let file = downloads.join(format!("PlexarRemote_{whose}{code}.exe"));
    let data = download(&signed.url, &file)?;
    if let Err(e) = verify(KEY, &data, &signed.signature, &feed.version) {
        let _ = std::fs::remove_file(&file);
        return Err(e);
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_higher_versions_are_newer() {
        assert!(is_newer("0.10.0", "0.9.9") && is_newer("1.0.0", "0.99.99"));
        for other in ["0.9.9", "0.9.8", "0.9", "0.9.10-rc1", "", "x.y.z"] {
            assert!(!is_newer(other, "0.9.9"), "{other}");
        }
    }

    #[test]
    fn the_app_and_the_agent_trust_the_same_releases() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../../app/src-tauri/tauri.conf.json")).unwrap();
        let updater = &config["plugins"]["updater"];
        assert_eq!((updater["pubkey"].as_str(), updater["endpoints"][0].as_str()), (Some(KEY), Some(FEED)));
    }

    /// Signed once by `tauri signer sign`, with a key that was thrown away.
    #[test]
    fn only_the_signed_file_of_that_version_is_accepted() {
        let (key, data) = (include_str!("../test-release/key.pub"), include_bytes!("../test-release/agent_0.5.0.exe"));
        let signature = include_str!("../test-release/agent_0.5.0.exe.sig");
        verify(key, data, signature, "agent_0.5.0.exe").unwrap();
        assert!(verify(key, data, signature, "setup_0.5.0.exe").is_err());
        assert!(verify(key, data, signature, "agent_9.9.9.exe").unwrap_err().to_string().contains("version"));
        assert!(verify(key, b"something else", signature, "agent_0.5.0.exe").is_err());
        assert!(verify(KEY, data, signature, "agent_0.5.0.exe").is_err());
    }
}
