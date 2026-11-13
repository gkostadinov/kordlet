//! The attached-device profile (`ARCHITECTURE.md` 8.2, P8-09).
//!
//! Private configuration, never auto-detected: the port, the expected serial, the blast-radius class and the
//! enrolled argv of the device tool for `read_identity`, `flash` and `dispatch` (with `{port}`, `{serial}` and `{file}`
//! filled in by Kordlet, never by a model; a tool that takes `{serial}` checks the board in the same run). Class `bench` is tier 2 and may sit under a standing grant; every other class, and
//! every `dispatch`, is tier 3.

use serde::Deserialize;

/// A device profile.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProfile {
    /// `device:<site>:<kind>:<serial>`.
    pub uri: String,
    pub port: String,
    pub serial: String,
    /// `bench`, `lab`, `production`, ...
    pub blast_radius: String,
    pub read_identity: Vec<String>,
    pub flash: Vec<String>,
    pub dispatch: Vec<String>,
    /// The read-back that confirms a flash: prints the firmware hash.
    pub read_firmware: Vec<String>,
}

impl DeviceProfile {
    /// The tier of an effect on this device.
    pub fn tier_of(&self, effect_type: &str) -> u8 {
        match effect_type {
            "device.read_identity" => 0,
            "device.flash" if self.blast_radius == "bench" => 2,
            _ => 3,
        }
    }

    /// The enrolled argv of an effect with `{port}`, `{serial}` and `{file}` filled in.
    pub fn argv(&self, effect_type: &str, file: &str) -> Option<Vec<String>> {
        let template = match effect_type {
            "device.read_identity" => &self.read_identity,
            "device.flash" => &self.flash,
            "device.dispatch" => &self.dispatch,
            "device.read_firmware" => &self.read_firmware,
            _ => return None,
        };
        (!template.is_empty()).then(|| {
            template
                .iter()
                .map(|a| {
                    a.replace("{port}", &self.port)
                        .replace("{serial}", &self.serial)
                        .replace("{file}", file)
                })
                .collect()
        })
    }

    /// Whether the URI names this device's serial.
    pub fn uri_ok(&self) -> bool {
        let parts: Vec<&str> = self.uri.split(':').collect();
        parts.len() == 4 && parts[0] == "device" && parts[3] == self.serial
    }
}
