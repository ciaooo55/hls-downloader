//! Handoff state.

use crate::*;

#[derive(Deserialize)]
pub(crate) struct PersistedHandoff {
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) presentation: String,
    #[serde(default)]
    pub(crate) task_id: Option<String>,
    #[serde(default)]
    pub(crate) created_at_ms: u64,
    pub(crate) offer: ResourceOffer,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VariantSelection {
    pub(crate) preferred_variant_id: String,
    pub(crate) preferred_height: u32,
    pub(crate) preferred_bandwidth: u64,
}

impl VariantSelection {
    pub(crate) fn from_offer(offer: &ResourceOffer) -> Self {
        Self {
            preferred_variant_id: offer.preferred_variant_id.trim().to_string(),
            preferred_height: offer.preferred_height,
            preferred_bandwidth: offer.preferred_bandwidth,
        }
    }

    pub(crate) fn is_explicit(&self) -> bool {
        !self.preferred_variant_id.is_empty()
            || self.preferred_height > 0
            || self.preferred_bandwidth > 0
    }
}
