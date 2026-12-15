use std::collections::HashMap;
use std::time::Duration;

use zbus::blocking::{connection::Builder, Connection, Proxy};
use zbus::proxy::CacheProperties;
use zbus::zvariant::OwnedValue;
use zbus::{Error, Result};

use crate::models::Profile;

const ENDPOINTS: [(&str, &str); 2] = [
    (
        "org.freedesktop.UPower.PowerProfiles",
        "/org/freedesktop/UPower/PowerProfiles",
    ),
    ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
];

/// Freedesktop `power-profiles-daemon` / `tuned-ppd` client supporting non-ASUS Linux laptops and desktops.
pub struct PowerProfilesClient {
    conn: Connection,
}

impl PowerProfilesClient {
    pub fn new() -> Result<Self> {
        let conn = Builder::system()?
            .method_timeout(Duration::from_secs(2))
            .build()?;
        Ok(Self { conn })
    }

    pub fn from_connection(conn: Connection) -> Self {
        Self { conn }
    }

    pub fn is_available(&self) -> bool {
        self.proxy().is_ok()
    }

    pub fn active_profile(&self) -> Result<Profile> {
        let proxy = self.proxy()?;
        let name: String = proxy.get_property("ActiveProfile")?;
        profile_from_ppd_name(&name)
            .ok_or_else(|| Error::Failure(format!("Unrecognized UPower profile '{name}'")))
    }

    pub fn available_profiles(&self) -> Result<Vec<Profile>> {
        let proxy = self.proxy()?;
        let entries: Vec<HashMap<String, OwnedValue>> = proxy.get_property("Profiles")?;
        let mut out = Vec::new();
        for item in entries {
            if let Some(name) = item.get("Profile").and_then(|v| <&str>::try_from(v).ok()) {
                if let Some(profile) = profile_from_ppd_name(name) {
                    if !out.contains(&profile) {
                        out.push(profile);
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn set_profile(&self, profile: Profile) -> Result<()> {
        let target_name = profile_to_ppd_name(profile)
            .ok_or_else(|| Error::Failure("Unsupported profile for PowerProfiles".into()))?;
        let proxy = self.proxy()?;
        proxy.set_property("ActiveProfile", target_name)?;
        let confirmed: String = proxy.get_property("ActiveProfile")?;
        if confirmed == target_name {
            Ok(())
        } else {
            Err(Error::Failure(
                "Power profile change was rejected by PowerProfiles daemon".into(),
            ))
        }
    }

    fn proxy(&self) -> Result<Proxy<'_>> {
        for (dest, path) in ENDPOINTS {
            let built: Result<Proxy<'_>> = zbus::blocking::proxy::Builder::new(&self.conn)
                .destination(dest)?
                .path(path)?
                .interface(dest)?
                .cache_properties(CacheProperties::No)
                .build();
            if let Ok(proxy) = built {
                if proxy.get_property::<String>("ActiveProfile").is_ok() {
                    return Ok(proxy);
                }
            }
        }
        Err(Error::Failure(
            "Neither UPower.PowerProfiles nor net.hadess.PowerProfiles is available".into(),
        ))
    }
}

pub fn profile_from_ppd_name(name: &str) -> Option<Profile> {
    match name {
        "power-saver" => Some(Profile::Quiet),
        "balanced" => Some(Profile::Balanced),
        "performance" => Some(Profile::Performance),
        _ => None,
    }
}

pub fn profile_to_ppd_name(profile: Profile) -> Option<&'static str> {
    match profile {
        Profile::Quiet | Profile::LowPower => Some("power-saver"),
        Profile::Balanced => Some("balanced"),
        Profile::Performance => Some("performance"),
        Profile::Custom => None,
    }
}
