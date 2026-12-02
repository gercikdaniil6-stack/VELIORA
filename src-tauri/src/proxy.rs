//! Windows system proxy (WinINet, per-user) with snapshot/restore.
//!
//! `apply` remembers the user's previous proxy settings the first time it runs,
//! so a stored lease can check whether VELIORA still owns the settings before restoring.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyState {
    pub enabled: bool,
    pub server: Option<String>,
    pub bypass: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    enable: Option<u32>,
    server: Option<String>,
    bypass: Option<String>,
}

/// The intended settings are persisted before touching Windows.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    pub previous: Snapshot,
    pub applied: Snapshot,
    pub switching_from: Option<Snapshot>,
}

impl Snapshot {
    pub fn enabled(server: &str, bypass: &str) -> Self {
        Self { enable: Some(1), server: Some(server.into()), bypass: Some(bypass.into()) }
    }
}

impl Lease {
    pub fn owns(&self, current: &Snapshot) -> bool {
        current != &self.previous &&
            (current == &self.applied || self.switching_from.as_ref() == Some(current))
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
    use winreg::RegKey;

    const PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    const INTERNET_OPTION_REFRESH: u32 = 37;
    const INTERNET_OPTION_SETTINGS_CHANGED: u32 = 39;

    fn key(write: bool) -> Result<RegKey, String> {
        let flags = if write { KEY_READ | KEY_WRITE } else { KEY_READ };
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(PATH, flags)
            .map_err(|e| format!("Не удалось открыть настройки Интернета: {e}"))
    }

    /// Tell WinINet consumers (browsers, apps) that settings changed.
    fn notify() {
        unsafe {
            use windows_sys::Win32::Networking::WinInet::InternetSetOptionW;
            InternetSetOptionW(std::ptr::null(), INTERNET_OPTION_SETTINGS_CHANGED, std::ptr::null(), 0);
            InternetSetOptionW(std::ptr::null(), INTERNET_OPTION_REFRESH, std::ptr::null(), 0);
        }
    }

    pub fn read() -> Result<ProxyState, String> {
        let k = key(false)?;
        Ok(ProxyState {
            enabled: k.get_value::<u32, _>("ProxyEnable").unwrap_or(0) == 1,
            server: k.get_value::<String, _>("ProxyServer").ok(),
            bypass: k.get_value::<String, _>("ProxyOverride").ok(),
        })
    }

    pub fn snapshot() -> Result<Snapshot, String> {
        read_snapshot(&key(false)?)
    }

    fn optional<T: winreg::types::FromRegValue>(key: &RegKey, name: &str) -> Result<Option<T>, String> {
        match key.get_value(name) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("Не удалось прочитать {name}: {error}")),
        }
    }

    fn read_snapshot(key: &RegKey) -> Result<Snapshot, String> {
        Ok(Snapshot {
            enable: optional(key, "ProxyEnable")?,
            server: optional(key, "ProxyServer")?,
            bypass: optional(key, "ProxyOverride")?,
        })
    }

    fn write_value<T: winreg::types::ToRegValue>(key: &RegKey, name: &str, value: &Option<T>) -> std::io::Result<()> {
        match value {
            Some(value) => key.set_value(name, value),
            None => match key.delete_value(name) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                result => result,
            },
        }
    }

    fn write(key: &RegKey, before: &Snapshot, next: &Snapshot, committed: &mut Snapshot) -> std::io::Result<()> {
        if before.server != next.server {
            write_value(key, "ProxyServer", &next.server)?;
            committed.server.clone_from(&next.server);
        }
        if before.bypass != next.bypass {
            write_value(key, "ProxyOverride", &next.bypass)?;
            committed.bypass.clone_from(&next.bypass);
        }
        if before.enable != next.enable {
            write_value(key, "ProxyEnable", &next.enable)?;
            committed.enable = next.enable;
        }
        Ok(())
    }

    pub fn replace(expected: &Snapshot, next: &Snapshot) -> Result<bool, String> {
        replace_values(&key(true)?, expected, next, notify)
    }

    fn replace_values(k: &RegKey, expected: &Snapshot, next: &Snapshot, notify: impl Fn()) -> Result<bool, String> {
        if read_snapshot(k)? != *expected {
            return Ok(false);
        }
        let mut committed = expected.clone();
        if let Err(error) = write(k, expected, next, &mut committed) {
            if committed != *expected && read_snapshot(k)? == committed {
                let mut rolled_back = committed.clone();
                let rollback = write(k, &committed, expected, &mut rolled_back);
                notify();
                if let Err(rollback) = rollback {
                    return Err(format!("Не удалось записать прокси: {error}. Ошибка отката: {rollback}"));
                }
            }
            return Err(format!("Не удалось записать прокси: {error}"));
        }
        if expected != next { notify(); }
        Ok(true)
    }

    #[cfg(test)]
    #[test]
    fn registry_restore_preserves_external_settings_and_missing_values() {
        let path = format!("Software\\VELIORA-proxy-test-{}", crate::win::random_hex(8));
        let root = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = root.create_subkey(&path).unwrap();
        struct Cleanup(RegKey, String);
        impl Drop for Cleanup {
            fn drop(&mut self) { let _ = self.0.delete_subkey(&self.1); }
        }
        let _cleanup = Cleanup(root, path);
        let previous = read_snapshot(&key).unwrap();
        let first = Snapshot::enabled("127.0.0.1:8000", "");
        let external = Snapshot::enabled("127.0.0.1:9000", "localhost");
        assert!(replace_values(&key, &previous, &first, || {}).unwrap());
        assert!(replace_values(&key, &first, &external, || {}).unwrap());
        assert!(!replace_values(&key, &first, &previous, || {}).unwrap());
        assert_eq!(read_snapshot(&key).unwrap(), external);
        assert!(replace_values(&key, &external, &previous, || {}).unwrap());
        assert_eq!(read_snapshot(&key).unwrap(), previous);
    }

}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn read() -> Result<ProxyState, String> { Ok(ProxyState::default()) }
    pub fn snapshot() -> Result<Snapshot, String> { Ok(Snapshot { enable: None, server: None, bypass: None }) }
    pub fn replace(_: &Snapshot, _: &Snapshot) -> Result<bool, String> { Err("Системный прокси поддерживается только в Windows".into()) }
}

pub use imp::{read, replace, snapshot};

/// Builds the WinINet `ProxyServer` value for a profile.
pub fn server_string(kind: &str, host: &str, port: u16) -> Result<String, String> {
    let host = host.trim();
    if host.is_empty() || host.contains(|c: char| c.is_whitespace() || c == ';' || c == '=') {
        return Err("Некорректный адрес сервера".into());
    }
    Ok(match kind {
        "socks5" | "socks" => format!("socks={host}:{port}"),
        _ => format!("{host}:{port}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lease_ignores_external_changes_and_understands_restart_during_switch() {
        let previous = Snapshot { enable: None, server: None, bypass: None };
        let active = Snapshot::enabled("active.example:8080", "localhost");
        let switching_from = Snapshot::enabled("old.example:8080", "localhost");
        let lease = Lease { previous: previous.clone(), applied: active.clone(), switching_from: Some(switching_from.clone()) };
        assert!(lease.owns(&active));
        assert!(lease.owns(&switching_from));
        assert!(!lease.owns(&previous));
        assert!(!lease.owns(&Snapshot::enabled("external.example:80", "localhost")));
        assert!(!lease.owns(&Snapshot::enabled("active.example:8080", "*.external.example")));
        let restored: Lease = serde_json::from_slice(&serde_json::to_vec(&lease).unwrap()).unwrap();
        assert!(restored.owns(&active));
    }

    #[test]
    fn formats_server() {
        assert_eq!(server_string("http", "1.2.3.4", 8080).unwrap(), "1.2.3.4:8080");
        assert_eq!(server_string("socks5", "proxy.local", 1080).unwrap(), "socks=proxy.local:1080");
        assert!(server_string("http", "bad host", 1).is_err());
        assert!(server_string("http", "a;b", 1).is_err());
    }
}
