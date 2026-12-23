use serde_json::{Value, json};
use std::io::{Error, ErrorKind, Result};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use sysinfo::{Disks, ProcessesToUpdate, System};
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use winreg::types::FromRegValue;
use winreg::{HKEY, RegKey};

const GIB: u64 = 1 << 30;
const LOW_DISK: u64 = 5 * GIB;

pub fn run(name: &str) -> Result<Value> {
    let mut findings = Vec::new();
    let facts = match name {
        "system" => system(&mut findings)?,
        "network" => network(&mut findings)?,
        "devices" => crate::lan::devices(|code, message| finding(&mut findings, "warning", code, message))?,
        "watched" => crate::watch::report(|code, message| finding(&mut findings, "error", code, message))
            .map_err(|e| Error::other(e.to_string()))?,
        "onedrive" => onedrive(&mut findings)?,
        "dropbox" => dropbox(&mut findings)?,
        "excel" => excel(&mut findings)?,
        "teams" => teams(&mut findings)?,
        _ => return Err(Error::new(ErrorKind::InvalidInput, "unknown check")),
    };
    Ok(json!({ "check": name, "facts": facts, "findings": findings }))
}

fn finding(out: &mut Vec<Value>, severity: &str, code: &str, message: impl Into<String>) {
    out.push(json!({ "severity": severity, "code": code, "message": message.into() }));
}

// ---- checks ----

fn system(f: &mut Vec<Value>) -> Result<Value> {
    let mut sys = System::new().map_err(Error::other)?;
    sys.refresh_memory();
    let disks: Vec<Value> = Disks::new_with_refreshed_list().map_err(Error::other)?
        .iter()
        .map(|d| {
            let mount = d.mount_point().display().to_string();
            if !d.is_removable() && d.available_space() < LOW_DISK {
                finding(f, "warning", "low_disk", format!("{mount} has under 5 GiB free"));
            }
            json!({ "mount": mount, "free_gib": d.available_space() / GIB, "total_gib": d.total_space() / GIB })
        })
        .collect();

    let cv = r"SOFTWARE\Microsoft\Windows\CurrentVersion";
    let pending = key(HKEY_LOCAL_MACHINE, &format!(r"{cv}\Component Based Servicing\RebootPending"))?.is_some()
        || key(HKEY_LOCAL_MACHINE, &format!(r"{cv}\WindowsUpdate\Auto Update\RebootRequired"))?.is_some();
    if pending {
        finding(f, "warning", "reboot_pending", "Windows is waiting for a restart to finish updates");
    }
    Ok(json!({
        "os": System::long_os_version().map_err(Error::other)?,
        "build": System::kernel_version().map_err(Error::other)?,
        "uptime_hours": System::uptime().map_err(Error::other)? / 3600,
        "memory_total_mib": sys.total_memory() >> 20,
        "memory_available_mib": sys.available_memory() >> 20,
        "reboot_pending": pending,
        "disks": disks,
    }))
}

fn network(f: &mut Vec<Value>) -> Result<Value> {
    let proxy = key(HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")?;
    let proxy_enabled = value::<u32>(&proxy, "ProxyEnable")?.unwrap_or(0) != 0;
    let pac = value::<String>(&proxy, "AutoConfigURL")?.is_some();

    let hosts = ["login.microsoftonline.com", "teams.microsoft.com", "officecdn.microsoft.com", "www.dropbox.com"];
    let results: Vec<Value> = std::thread::scope(|s| {
        let jobs = hosts.map(|h| s.spawn(move || probe(h)));
        jobs.into_iter().map(|j| j.join().expect("probe panicked")).collect()
    });
    let failed: Vec<&str> = results.iter().filter(|r| r["status"] != "ok").filter_map(|r| r["host"].as_str()).collect();
    if !failed.is_empty() {
        let note = if proxy_enabled || pac { " (a proxy is configured, so direct failures may be expected)" } else { "" };
        finding(f, "warning", "unreachable", format!("No direct connection on port 443: {}{note}", failed.join(", ")));
    }
    Ok(json!({ "proxy_enabled": proxy_enabled, "proxy_script_configured": pac, "port_443": results }))
}

fn probe(host: &str) -> Value {
    let status = match (host, 443).to_socket_addrs() {
        Err(_) => "dns_failed",
        // Try at most one IPv4 and one IPv6 address, so broken IPv6 alone is not reported as an outage.
        Ok(addrs) => {
            let addrs: Vec<_> = addrs.collect();
            let picks = [addrs.iter().find(|a| a.is_ipv4()), addrs.iter().find(|a| a.is_ipv6())];
            let ok = picks.into_iter().flatten().any(|a| TcpStream::connect_timeout(a, Duration::from_secs(3)).is_ok());
            if ok { "ok" } else { "connect_failed" }
        }
    };
    json!({ "host": host, "status": status })
}

fn onedrive(f: &mut Vec<Value>) -> Result<Value> {
    let root = key(HKEY_CURRENT_USER, r"Software\Microsoft\OneDrive")?;
    let procs = processes(&["onedrive.exe"])?;
    let mut accounts = Vec::new();
    let mut folders = Vec::new();
    for (name, k) in subkeys(HKEY_CURRENT_USER, r"Software\Microsoft\OneDrive\Accounts")? {
        let k = Some(k);
        let Some(folder) = value::<String>(&k, "UserFolder")?.filter(|s| !s.is_empty()) else { continue };
        let exists = Path::new(&folder).is_dir();
        if !exists {
            finding(f, "error", "folder_missing", format!("OneDrive account {name} points to a folder that does not exist"));
        }
        accounts.push(json!({ "account": name, "email": value::<String>(&k, "UserEmail")?, "folder": folder, "folder_exists": exists }));
        folders.push(folder);
    }
    if accounts.is_empty() {
        finding(f, "warning", "not_signed_in", "No OneDrive account is set up for this Windows user");
    } else if procs.is_empty() {
        finding(f, "error", "not_running", "OneDrive has an account but is not running, so nothing is syncing");
    }
    low_disk_for(f, &folders)?;

    let policy = key(HKEY_LOCAL_MACHINE, r"SOFTWARE\Policies\Microsoft\Windows\OneDrive")?;
    let blocked = value::<u32>(&policy, "DisableFileSyncNGSC")?.unwrap_or(0) != 0;
    if blocked {
        finding(f, "error", "blocked_by_policy", "Group Policy blocks OneDrive file sync");
    }
    // Known folders inside OneDrive explain most "my desktop files vanished" tickets.
    let shell = key(HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders")?;
    let mut backed_up = serde_json::Map::new();
    for (label, reg) in [("desktop", "Desktop"), ("documents", "Personal"), ("pictures", "My Pictures")] {
        let path = value::<String>(&shell, reg)?;
        backed_up.insert(label.into(), json!(path.is_some_and(|p| folders.iter().any(|d| Path::new(&p).starts_with(d)))));
    }
    Ok(json!({
        "version": value::<String>(&root, "Version")?,
        "accounts": accounts,
        "known_folders_in_onedrive": backed_up,
        "blocked_by_policy": blocked,
        "processes": procs,
        "crashes_14d": crashes(f, "OneDrive.exe")?,
    }))
}

fn dropbox(f: &mut Vec<Value>) -> Result<Value> {
    let procs = processes(&["dropbox.exe"])?;
    let mut accounts = Vec::new();
    let mut folders = Vec::new();
    // Documented location: https://help.dropbox.com/installs/locate-dropbox-folder
    for var in ["APPDATA", "LOCALAPPDATA"] {
        let Some(base) = std::env::var_os(var) else { continue };
        let text = match std::fs::read_to_string(Path::new(&base).join(r"Dropbox\info.json")) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let info: Value = serde_json::from_str(&text)?;
        for (name, a) in info.as_object().into_iter().flatten() {
            let Some(folder) = a["path"].as_str() else { continue };
            let exists = Path::new(folder).is_dir();
            if !exists {
                finding(f, "error", "folder_missing", format!("Dropbox account {name} points to a folder that does not exist"));
            }
            accounts.push(json!({ "account": name, "team": a["is_team"], "folder": folder, "folder_exists": exists }));
            folders.push(folder.to_string());
        }
        break;
    }
    if accounts.is_empty() {
        finding(f, "warning", "not_linked", "No linked Dropbox account was found for this Windows user");
    } else if procs.is_empty() {
        finding(f, "error", "not_running", "Dropbox is linked but not running, so nothing is syncing");
    }
    low_disk_for(f, &folders)?;
    Ok(json!({ "accounts": accounts, "processes": procs, "crashes_14d": crashes(f, "Dropbox.exe")? }))
}

fn excel(f: &mut Vec<Value>) -> Result<Value> {
    let c2r = key(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Office\ClickToRun\Configuration")?;
    if c2r.is_none() {
        finding(f, "info", "no_click_to_run", "No Click-to-Run Office found; Office may be MSI-based or not installed");
    }
    let mut addins = Vec::new();
    for (scope, hive, path) in [
        ("user", HKEY_CURRENT_USER, r"Software\Microsoft\Office\Excel\Addins"),
        ("machine", HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Office\Excel\Addins"),
        ("machine_32bit", HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Microsoft\Office\Excel\Addins"),
        ("office", HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Office\ClickToRun\REGISTRY\MACHINE\Software\Microsoft\Office\Excel\Addins"),
    ] {
        for (name, k) in subkeys(hive, path)? {
            let load = value::<u32>(&Some(k), "LoadBehavior")?;
            addins.push(json!({ "name": name, "scope": scope, "load_behavior": load }));
        }
    }
    let disabled = match key(HKEY_CURRENT_USER, r"Software\Microsoft\Office\16.0\Excel\Resiliency\DisabledItems")? {
        Some(k) => k.query_info()?.values,
        None => 0,
    };
    if disabled > 0 {
        finding(f, "warning", "disabled_items", format!("Excel has disabled {disabled} item(s) after problems"));
    }
    Ok(json!({
        "office_version": value::<String>(&c2r, "VersionToReport")?,
        "platform": value::<String>(&c2r, "Platform")?,
        "products": value::<String>(&c2r, "ProductReleaseIds")?,
        "update_channel": value::<String>(&c2r, "UpdateChannel")?,
        "addins": addins,
        "disabled_items": disabled,
        "processes": processes(&["excel.exe"])?,
        "crashes_14d": crashes(f, "EXCEL.EXE")?,
    }))
}

fn teams(f: &mut Vec<Value>) -> Result<Value> {
    let packages = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";
    let versions: Vec<String> = subkeys(HKEY_CURRENT_USER, packages)?
        .into_iter()
        .filter_map(|(n, _)| Some(n.strip_prefix("MSTeams_")?.split('_').next()?.to_string()))
        .collect();
    let classic = std::env::var_os("LOCALAPPDATA")
        .is_some_and(|d| Path::new(&d).join(r"Microsoft\Teams\current\Teams.exe").is_file());
    if versions.is_empty() {
        finding(f, "warning", "not_installed", "The current Teams app is not installed for this Windows user");
    }
    if classic {
        finding(f, "warning", "classic_teams", "Retired classic Teams is still installed");
    }
    let client = r"Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
    let mut webview = None;
    for (hive, prefix) in [(HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node"), (HKEY_CURRENT_USER, "Software")] {
        let found = value::<String>(&key(hive, &format!(r"{prefix}\{client}"))?, "pv")?;
        webview = webview.or(found.filter(|v| !v.is_empty() && v != "0.0.0.0"));
    }
    if webview.is_none() {
        finding(f, "error", "webview2_missing", "The WebView2 runtime that Teams needs was not found");
    }
    Ok(json!({
        "versions": versions,
        "classic_installed": classic,
        "webview2_version": webview,
        "processes": processes(&["ms-teams.exe", "teams.exe"])?,
        "crashes_14d": crashes(f, "ms-teams.exe")?,
    }))
}

// ---- helpers ----

/// Absent is `None`. Anything else, such as access denied, is an error: "could not read" is not "not there".
fn absent_ok<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn key(hive: HKEY, path: &str) -> Result<Option<RegKey>> {
    absent_ok(RegKey::predef(hive).open_subkey(path))
}

fn value<T: FromRegValue>(k: &Option<RegKey>, name: &str) -> Result<Option<T>> {
    k.as_ref().map_or(Ok(None), |k| absent_ok(k.get_value(name)))
}

fn subkeys(hive: HKEY, path: &str) -> Result<Vec<(String, RegKey)>> {
    let Some(k) = key(hive, path)? else { return Ok(Vec::new()) };
    k.enum_keys().map(|n| n.and_then(|n| Ok((n.clone(), k.open_subkey(&n)?)))).collect()
}

fn processes(names: &[&str]) -> Result<Vec<Value>> {
    let mut sys = System::new().map_err(Error::other)?;
    sys.refresh_processes(ProcessesToUpdate::All, true);
    Ok(sys
        .processes()
        .values()
        .filter(|p| names.iter().any(|n| p.name().eq_ignore_ascii_case(n)))
        .map(|p| json!({ "name": p.name().to_string_lossy(), "pid": p.pid().as_u32(), "memory_mib": p.memory() >> 20, "running_minutes": p.run_time() / 60 }))
        .collect())
}

fn low_disk_for(f: &mut Vec<Value>, folders: &[String]) -> Result<()> {
    for d in Disks::new_with_refreshed_list().map_err(Error::other)?.iter() {
        if d.available_space() < LOW_DISK && folders.iter().any(|p| Path::new(p).starts_with(d.mount_point())) {
            finding(f, "error", "low_disk", format!("The sync folder's drive {} has under 5 GiB free", d.mount_point().display()));
        }
    }
    Ok(())
}

/// Crashes and hangs of one fixed executable, newest first, 20 at most.
fn crashes(f: &mut Vec<Value>, exe: &'static str) -> Result<Vec<Value>> {
    let query = format!(
        "*[System[((Provider[@Name='Application Error'] and EventID=1000) or (Provider[@Name='Application Hang'] and EventID=1002)) \
         and TimeCreated[timediff(@SystemTime) <= 1209600000]] and EventData[Data='{exe}']]"
    );
    let root = std::env::var("SystemRoot").map_err(Error::other)?;
    let out = Command::new(Path::new(&root).join(r"System32\wevtutil.exe"))
        .args(["qe", "Application", &format!("/q:{query}"), "/c:20", "/rd:true", "/f:xml"])
        .output()?;
    if !out.status.success() {
        return Err(Error::other("could not read the Application event log"));
    }
    let events = parse_events(&String::from_utf8_lossy(&out.stdout));
    if !events.is_empty() {
        finding(f, "warning", "recent_crashes", format!("{exe} crashed or hung {} time(s) in 14 days (counted up to 20)", events.len()));
    }
    Ok(events)
}

/// Reads fields by position because older Windows versions omit the `Name` attributes.
fn parse_events(xml: &str) -> Vec<Value> {
    xml.split("<Event ")
        .skip(1)
        .map(|e| {
            let time = e.split("SystemTime='").nth(1).and_then(|s| s.split('\'').next());
            let data: Vec<&str> = e
                .split("<Data")
                .skip(1)
                .filter_map(|d| {
                    let (tag, rest) = d.split_once('>')?;
                    Some(if tag.ends_with('/') { "" } else { rest.split("</Data>").next()? })
                })
                .collect();
            if e.contains("Name='Application Hang'") {
                json!({ "kind": "hang", "time": time, "app_version": data.get(1) })
            } else {
                json!({ "kind": "crash", "time": time, "app_version": data.get(1), "module": data.get(3), "module_version": data.get(4), "exception": data.get(6) })
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_named_and_unnamed_event_data() {
        let xml = "<Event xmlns='x'><System><Provider Name='Application Error'/><TimeCreated SystemTime='T1'/></System><EventData>\
            <Data Name='AppName'>EXCEL.EXE</Data><Data Name='V'>16.0</Data><Data Name='S'/><Data Name='M'>bad.dll</Data><Data>2.1</Data><Data>0</Data><Data>c0000005</Data></EventData></Event>\n\
            <Event xmlns='x'><System><Provider Name='Application Hang'/><TimeCreated SystemTime='T2'/></System><EventData><Data>EXCEL.EXE</Data><Data>16.1</Data></EventData></Event>";
        assert_eq!(parse_events(xml), vec![
            json!({ "kind": "crash", "time": "T1", "app_version": "16.0", "module": "bad.dll", "module_version": "2.1", "exception": "c0000005" }),
            json!({ "kind": "hang", "time": "T2", "app_version": "16.1" }),
        ]);
        assert!(parse_events("").is_empty());
    }
}
