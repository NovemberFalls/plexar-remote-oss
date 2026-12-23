//! Ctrl+Alt+Del on the remote computer, which Windows only allows from the service agent.
use crate::{Res, service};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Registry::*;
use windows::core::{s, w};

/// Sends Ctrl+Alt+Del to the session on the monitors.
pub fn send() -> Res<()> {
    if !service::is_service_agent() {
        return Err("Ctrl+Alt+Del needs administrator access at that computer. \
             Someone there can turn it on under Managed access."
            .into());
    }
    allow()?;
    let missing = "this edition of Windows cannot send Ctrl+Alt+Del remotely";
    // SAFETY: sas.dll is loaded from System32 only; SendSAS has the signature `void SendSAS(BOOL AsUser)`.
    unsafe {
        let dll = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(|_| missing)?;
        let proc = GetProcAddress(dll, s!("SendSAS")).ok_or(missing)?;
        let send_sas: unsafe extern "system" fn(i32) = std::mem::transmute(proc);
        // As a service, not as the user.
        send_sas(0);
    }
    Ok(())
}

/// Lets services send Ctrl+Alt+Del. 1, 2 and 3 are the owner's choice and stay; 0 or no value becomes 1 (services
/// only), so ease-of-access apps do not get it too. A 2 (ease-of-access only) keeps Ctrl+Alt+Del from the service.
pub fn allow() -> Res<()> {
    let mut key = HKEY::default();
    // SAFETY: every pointer is a live local, and the key is closed once.
    unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System"),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
        .ok()?;
        let name = w!("SoftwareSASGeneration");
        let (mut now, mut size) = (0u32, 4u32);
        let read = RegGetValueW(key, None, name, RRF_RT_REG_DWORD, None, Some((&raw mut now).cast()), Some(&mut size));
        let set = if read.is_ok() && matches!(now, 1..=3) {
            Ok(())
        } else {
            RegSetValueExW(key, name, None, REG_DWORD, Some(&1u32.to_le_bytes())).ok()
        };
        let _ = RegCloseKey(key);
        Ok(set?)
    }
}
