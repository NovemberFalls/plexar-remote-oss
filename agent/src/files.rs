//! Where files sent to and from the remote computer live: the signed-in user's Downloads and profile folders.
use crate::Res;
use crate::service::is_service_agent;
use serde_json::{Value, json};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Profile, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::GUID;

const MAX_ENTRIES: usize = 2000;

thread_local! {
    /// The token `AsUser` holds, so `known_folder` need not ask Windows for it while impersonating (it may not then).
    static USER: Cell<Option<HANDLE>> = const { Cell::new(None) };
}

/// While this lives, the thread opens, writes, lists and deletes files as the person signed in at the screen, not as
/// SYSTEM. Their Downloads folder is theirs to redirect or replace with a junction, so as SYSTEM a write or delete
/// there could land in a protected folder. As them, Windows refuses it. Outside the service agent it does nothing.
pub struct AsUser(Option<HANDLE>);

pub fn as_user() -> Res<AsUser> {
    if !is_service_agent() {
        return Ok(AsUser(None));
    }
    // SAFETY: the token is ours until `AsUser` is dropped, which reverts first and then closes it.
    unsafe {
        let mut token = HANDLE::default();
        WTSQueryUserToken(WTSGetActiveConsoleSessionId(), &mut token)
            .map_err(|_| "nobody is signed in to Windows there")?;
        if let Err(e) = ImpersonateLoggedOnUser(token) {
            let _ = CloseHandle(token);
            return Err(e.into());
        }
        USER.set(Some(token));
        Ok(AsUser(Some(token)))
    }
}

impl Drop for AsUser {
    fn drop(&mut self) {
        if let Some(token) = self.0 {
            USER.set(None);
            // SAFETY: undoes the impersonation on this thread (it is not Send), then closes the token we own.
            unsafe {
                // If this fails the thread stays the user, which has less access, not more.
                let _ = RevertToSelf();
                let _ = CloseHandle(token);
            }
        }
    }
}

/// Network paths are refused: opening `\\server\x` would hand that server the computer's or the user's sign-in.
fn local(path: &str) -> Res<&str> {
    let slash = ['\\', '/'];
    if path.starts_with(slash) && path[1..].starts_with(slash) {
        return Err("network folders cannot be opened from here".into());
    }
    Ok(path)
}

/// A local file, opened for reading.
pub fn open(path: &str) -> Res<std::fs::File> {
    Ok(std::fs::File::open(local(path)?)?)
}

/// The signed-in user's Downloads\Plexar Remote, made if missing.
pub fn downloads() -> Res<PathBuf> {
    let dir = known_folder(&FOLDERID_Downloads)?.join("Plexar Remote");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The folder the viewer chose for a file, or `downloads` when it chose none.
pub fn destination(folder: Option<&str>) -> Res<PathBuf> {
    let Some(folder) = folder else { return downloads() };
    let dir = PathBuf::from(local(folder)?);
    if dir.is_absolute() && dir.is_dir() { Ok(dir) } else { Err("that folder does not exist".into()) }
}

/// Shortcuts for the side of the file browser: the signed-in user's usual folders, then every drive.
fn places() -> Vec<Value> {
    let folders = [
        ("Home", FOLDERID_Profile),
        ("Desktop", FOLDERID_Desktop),
        ("Documents", FOLDERID_Documents),
        ("Downloads", FOLDERID_Downloads),
    ];
    let folders = folders.iter().filter_map(|(name, id)| {
        let path = known_folder(id).ok()?;
        Some(json!({ "name": name, "path": path.to_string_lossy() }))
    });
    // SAFETY: takes nothing and returns one bit per drive letter.
    let mask = unsafe { GetLogicalDrives() };
    let drives = ('A'..='Z').enumerate().filter(|(i, _)| mask >> i & 1 == 1);
    folders.chain(drives.map(|(_, c)| json!({ "name": format!("{c}:"), "path": format!("{c}:\\") }))).collect()
}

/// The signed-in user's own folder, where browsing starts.
pub fn profile() -> Res<PathBuf> {
    known_folder(&FOLDERID_Profile)
}

/// As SYSTEM the answer would be the service's own folders, so ask for the person at the screen instead.
fn known_folder(id: &GUID) -> Res<PathBuf> {
    // SAFETY: the token is a handle we own and close; the returned string is copied and then freed once.
    unsafe {
        let held = USER.get();
        let token = if held.is_some() || !is_service_agent() {
            held
        } else {
            let mut token = HANDLE::default();
            WTSQueryUserToken(WTSGetActiveConsoleSessionId(), &mut token)
                .map_err(|_| "nobody is signed in to Windows there")?;
            Some(token)
        };
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, token);
        if let Some(token) = token.filter(|_| held.is_none()) {
            let _ = CloseHandle(token);
        }
        let path = path?;
        let out = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(PathBuf::from(out?))
    }
}

/// A bare file name that cannot climb out of the folder or name a device.
pub fn safe_name(name: &str) -> Res<String> {
    let bad = name.is_empty()
        || name.chars().count() > 200
        || name.contains("..")
        || name.chars().any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
        || is_device(name);
    if bad {
        return Err("that file name cannot be used".into());
    }
    Ok(name.into())
}

/// CON, NUL.txt, com1.log...: Windows opens the device, whatever follows the first dot.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']));
    ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) || numbered("COM") || numbered("LPT")
}

/// `name` in `dir`, or "name (2).ext", "name (3).ext"... when it is taken, so nothing is overwritten.
pub fn unique(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    (2..).map(|n| dir.join(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).expect("endless range")
}

/// One folder for the viewer's file browser: folders first, then names, entries that cannot be read left out.
pub fn list(path: &str) -> Res<Value> {
    let dir = if path.is_empty() { profile()? } else { PathBuf::from(local(path)?) };
    let mut entries: Vec<(bool, String, u64, Option<u64>)> = std::fs::read_dir(&dir)?
        .filter_map(|e| {
            let e = e.ok()?;
            let meta = e.metadata().ok()?;
            let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            let name = e.file_name().to_string_lossy().into_owned();
            Some((meta.is_dir(), name, meta.len(), modified.map(|d| d.as_secs())))
        })
        .collect();
    entries.sort_by_key(|(dir, name, ..)| (!dir, name.to_lowercase()));
    entries.truncate(MAX_ENTRIES);
    let entries: Vec<Value> = entries
        .into_iter()
        .map(|(dir, name, size, modified)| json!({ "name": name, "dir": dir, "size": size, "modified": modified }))
        .collect();
    let parent = dir.parent().map(|p| p.to_string_lossy().into_owned());
    Ok(json!({ "path": dir.to_string_lossy(), "parent": parent, "entries": entries, "places": places() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_name_accepts_plain_names_only() {
        assert_eq!(safe_name("report.pdf").unwrap(), "report.pdf");
        assert_eq!(safe_name("console.txt").unwrap(), "console.txt");
        assert_eq!(safe_name("com10.txt").unwrap(), "com10.txt");
        for bad in ["..\\x", "a/b", "con:", "", &"a".repeat(201), "a\u{7}", "CON", "nul.txt", "Com3.log", "lpt1 .x"] {
            assert!(safe_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn network_paths_are_refused() {
        for bad in [r"\\server\share", "//server/share", r"\\?\C:\x", r"\/server"] {
            assert!(local(bad).is_err(), "{bad:?}");
            assert!(list(bad).is_err(), "{bad:?}");
        }
        assert!(local(r"C:\Users").is_ok());
        assert!(local(r"\Windows").is_ok());
    }

    #[test]
    fn a_file_goes_only_to_a_local_folder_that_exists() {
        let dir = std::env::temp_dir();
        assert_eq!(destination(dir.to_str()).unwrap(), dir);
        for bad in [r"\\server\share", r"C:\no such folder", "", "src"] {
            assert!(destination(Some(bad)).is_err(), "{bad:?}");
        }
        let shown = list(dir.to_str().unwrap()).unwrap();
        assert!(shown["places"].as_array().unwrap().iter().any(|p| p["name"] == "C:" && p["path"] == "C:\\"));
    }

    /// Outside the service agent, working "as the user" changes nothing: files are made and removed as before.
    #[test]
    fn as_user_outside_the_service_is_the_same_user() {
        let me = as_user().unwrap();
        assert!(me.0.is_none());
        let path = std::env::temp_dir().join(format!("plexar-as-user-{}", std::process::id()));
        std::fs::write(&path, "x").unwrap();
        assert!(open(&path.to_string_lossy()).is_ok());
        std::fs::remove_file(&path).unwrap();
        drop(me);
        assert!(USER.get().is_none());
    }

    #[test]
    fn unique_numbers_before_the_extension() {
        let dir = std::env::temp_dir().join(format!("plexar-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        assert_eq!(unique(&dir, "a.txt"), dir.join("a (2).txt"));
        std::fs::write(dir.join("a (2).txt"), "x").unwrap();
        assert_eq!(unique(&dir, "a.txt"), dir.join("a (3).txt"));
        assert_eq!(unique(&dir, "b.txt"), dir.join("b.txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
