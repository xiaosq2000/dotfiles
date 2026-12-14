//! Upgrade data shared by the CLI, inline picker and dashboard.

mod catalog;
// Exercise the native planner in tests until all four adapters can switch together.
#[cfg(test)]
mod selection;

pub use catalog::{Catalog, Layer};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct PlanItemDto {
    pub key: String,
    pub layer: String,
    pub id: String,
    #[serde(default)]
    pub old: Option<String>,
    #[serde(default)]
    pub new: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub bump: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub release_url: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub default_selected: bool,
}

impl PlanItemDto {
    pub fn is_selectable(&self) -> bool {
        matches!(
            self.status.as_str(),
            "available" | "estimated" | "live_check" | "rolling" | "cooldown"
        )
    }

    pub fn is_eligible(&self) -> bool {
        matches!(
            self.status.as_str(),
            "available" | "estimated" | "live_check" | "rolling"
        )
    }

    pub fn is_held(&self) -> bool {
        matches!(self.status.as_str(), "cooldown" | "pinned")
    }
}
