use serde::{Deserialize, Serialize};
/// Configuration for advancements
///
/// Controls whether the advancements should be saved and loaded
#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct AdvancementConfig {
    /// Whether playing earns advancements. When off, no criteria are listened for, so nothing is
    /// awarded by play (commands and plugins still can).
    pub enabled: bool,
    /// Whether saving advancements is enabled.
    pub save_advancements: bool,
}

impl Default for AdvancementConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            save_advancements: true,
        }
    }
}
