//! Device seeds never travel in HTTP. Both peers independently derive a UTC day's bearer key.
use avs_chat::{
    access::{self, Decision, Request},
    store::{self, Config},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::PathBuf,
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Devices {
    local: String,
    legacy: bool,
    seeds: BTreeMap<String, String>,
}
fn path() -> PathBuf {
    store::config_path().with_extension("devices.json")
}
// Serialize offline pairing with startup and with other CLI writers.
pub fn writer_lock() -> io::Result<std::fs::File> {
    let f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path().with_extension("lock"))?;
    f.try_lock().map_err(io::Error::other)?;
    Ok(f)
}
pub fn local_token(cfg: &Config) -> String {
    // Offline enrollment may already have created the registry before the first upgrade.
    if !store::config_path().with_extension("control.sock").exists() {
        return cfg.token().to_owned();
    }
    std::fs::read(path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Devices>(&b).ok())
        .map(|d| d.local)
        .unwrap_or_else(|| cfg.token().to_owned())
}
fn daily(seed: &str, day: u64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(seed.as_bytes()).expect("HMAC key");
    mac.update(format!("avs/access/v1/{day}").as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}
impl Devices {
    pub fn load(cfg: &Config) -> io::Result<Self> {
        match std::fs::read(path()) {
            Ok(bytes) => {
                let mut devices: Self = serde_json::from_slice(&bytes)?;
                if cfg.flag("device_only")
                    || path().with_extension("legacy-revoked").try_exists()?
                {
                    devices.legacy = false;
                }
                Ok(devices)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let d = Self {
                    local: store::token_urlsafe::<32>(),
                    // A lost registry must never re-enable an explicitly revoked shared key.
                    legacy: !cfg.flag("device_only")
                        && !path().with_extension("legacy-revoked").try_exists()?,
                    seeds: BTreeMap::new(),
                };
                d.save()?;
                Ok(d)
            }
            Err(e) => Err(e),
        }
    }
    fn save(&self) -> io::Result<()> {
        let p = path();
        let dir = p.parent().unwrap();
        let mut f = tempfile::NamedTempFile::new_in(dir)?;
        f.write_all(&serde_json::to_vec(self)?)?;
        f.as_file().sync_all()?;
        f.persist(&p).map_err(|e| e.error)?;
        Ok(())
    }
    pub fn command(&mut self, cfg: &Config, cmd: &str) -> Result<String, String> {
        if cmd == "devices" {
            return Ok(self.list());
        }
        if let Some(name) = cmd.strip_prefix("pair ") {
            return self.pair(cfg, name);
        }
        if let Some(name) = cmd.strip_prefix("revoke ") {
            self.revoke(name)?;
            return Ok(format!("Revoked {name}"));
        }
        Err("Unknown device command".into())
    }
    pub fn list(&self) -> String {
        let mut names = Vec::new();
        if self.legacy {
            names.push("legacy (shared, static)".to_owned())
        }
        names.extend(self.seeds.keys().map(|n| format!("{n} (daily)")));
        if names.is_empty() {
            "No paired devices".into()
        } else {
            names.join("\n")
        }
    }
    pub fn pair(&mut self, cfg: &Config, name: &str) -> Result<String, String> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || matches!(name, "local" | "legacy")
        {
            return Err("Use 1–64 letters, digits, dots, hyphens or underscores. local and legacy are reserved.".into());
        }
        if self.seeds.contains_key(name) {
            return Err(
                "Device name already exists. Choose another name or revoke it first.".into(),
            );
        }
        let seed = store::token_urlsafe::<32>();
        let link = store::pairing_link(cfg, &seed)?;
        let mut next = self.clone();
        next.seeds.insert(name.into(), seed);
        next.save().map_err(|e| e.to_string())?;
        *self = next;
        Ok(link)
    }
    pub fn revoke(&mut self, name: &str) -> Result<(), String> {
        let mut next = self.clone();
        if name == "legacy" && next.legacy {
            std::fs::File::create(path().with_extension("legacy-revoked"))
                .map_err(|e| e.to_string())?
                .sync_all()
                .map_err(|e| e.to_string())?;
            next.legacy = false
        } else if next.seeds.remove(name).is_none() {
            return Err("Unknown device".into());
        }
        next.save().map_err(|e| e.to_string())?;
        *self = next;
        Ok(())
    }
    pub fn authorize(
        &self,
        legacy: &str,
        local: bool,
        r: &Request,
        now: f64,
    ) -> Option<(String, String, Decision, u64)> {
        let check = |name: &str, key: &str| {
            let result = access::authorize(key, r, now);
            (!matches!(result, Decision::Deny(_)))
                .then(|| (name.to_string(), key.to_string(), result))
        };
        if local {
            if let Some(ok) = check("local", &self.local) {
                return Some((ok.0, ok.1, ok.2, u64::MAX));
            }
        }
        if self.legacy {
            if let Some(ok) = check("legacy", legacy) {
                return Some((ok.0, ok.1, ok.2, u64::MAX));
            }
        }
        let seconds = now as u64;
        for (name, seed) in &self.seeds {
            for d in seconds.saturating_sub(120) / 86400..=(seconds + 120) / 86400 {
                if let Some(ok) = check(name, &daily(seed, d)) {
                    return Some((ok.0, ok.1, ok.2, (d + 1) * 86400 + 120));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rollover_and_scope() {
        let d = Devices {
            local: "internal".into(),
            legacy: false,
            seeds: BTreeMap::from([("phone".into(), "daily-test-fixture".into())]),
        };
        let mut r = Request {
            method: "GET".into(),
            path: "/api/state".into(),
            upgrade: false,
            host: "host".into(),
            cookie: daily("daily-test-fixture", 20600),
            hook: String::new(),
            query_token: String::new(),
            ping: String::new(),
        };
        // Independent HMAC-SHA256 test vector for day 20600.
        let digest = [
            234, 252, 39, 200, 189, 106, 153, 121, 194, 221, 199, 102, 149, 37, 140, 53, 149, 92,
            219, 216, 245, 12, 162, 169, 81, 106, 180, 52, 155, 110, 31, 72,
        ];
        assert_eq!(r.cookie, URL_SAFE_NO_PAD.encode(digest));
        let midnight = 20601. * 86400.;
        assert!(d.authorize("old", false, &r, midnight + 119.).is_some());
        assert!(d.authorize("old", false, &r, midnight + 121.).is_none());
        r.cookie = daily("daily-test-fixture", 20601);
        assert!(d.authorize("old", false, &r, midnight - 121.).is_none());
        assert!(d.authorize("old", false, &r, midnight).is_some());
        for raw in ["daily-test-fixture", "old", "internal"] {
            r.cookie = raw.into();
            assert!(d.authorize("old", false, &r, midnight).is_none());
        }
        assert!(d.authorize("old", true, &r, midnight).is_some());
    }
}
