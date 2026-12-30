use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// The launch packet names an engine. Only the worker knows which library to open.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    #[default]
    Ladybird,
    Chromium,
}

impl Backend {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Ladybird => "ladybird",
            Self::Chromium => "chromium",
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Ladybird => "Ladybird",
            Self::Chromium => "Chromium",
        }
    }

    pub const fn version(self) -> &'static str {
        match self {
            Self::Ladybird => "2026.50.2",
            Self::Chromium => "158.0.8127.108",
        }
    }

    pub const fn revision(self) -> &'static str {
        match self {
            Self::Ladybird => "d43b0f6e43e4be440db2fd6a34e4b9d38c64eaf4",
            Self::Chromium => "158.0.7+g8900448+chromium-158.0.8127.108",
        }
    }

    pub const fn protocol(self) -> &'static str {
        match self {
            Self::Ladybird => "62929acd172c36d2e2c9fbe342594b1049064ade27141586c94c78015e0852dd",
            Self::Chromium => "olo-chromium-v3",
        }
    }

    // The Ladybird worker links its adapter at startup for initial-exec TLS.
    // Chromium has its own copy of the worker without that dependency.
    pub(crate) const fn worker(self) -> &'static str {
        match self {
            Self::Ladybird => "bin/olo-browser-engine",
            Self::Chromium => "lib/chromium/olo-browser-engine",
        }
    }

    pub(crate) const fn adapter(self) -> &'static str {
        match self {
            Self::Ladybird => "lib/libolo-ladybird.so",
            Self::Chromium => "lib/chromium/libolo-chromium.so",
        }
    }
}

impl FromStr for Backend {
    type Err = String;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        [Self::Ladybird, Self::Chromium].into_iter().find(|backend| backend.id() == id).ok_or_else(|| format!("Unknown Browser engine {id:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Launch;

    #[test]
    fn launch_accepts_older_packets_and_rejects_unknown_engines() {
        let mut packet = serde_json::json!({
            "root": "/browser", "profile": "/profile", "private": false, "agent": false,
            "spelling": true, "language": "en", "dark": false, "modifiers": [], "memory_limit_mib": 512
        });
        let mut launch: Launch = serde_json::from_value(packet.clone()).unwrap();
        assert_eq!(launch.backend, Backend::Ladybird);
        launch.backend = "chromium".parse().unwrap();
        packet["backend"] = "chromium".into();
        assert_eq!(launch.software, None);
        assert_eq!(serde_json::to_value(&launch).unwrap(), packet);
        assert_eq!(serde_json::from_value::<Launch>(packet.clone()).unwrap().backend, Backend::Chromium);
        packet["backend"] = "/other/libengine.so".into();
        assert!(serde_json::from_value::<Launch>(packet).is_err());
    }
}
