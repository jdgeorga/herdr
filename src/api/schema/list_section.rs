//! Parameters for the polled list section (SLURM jobs in this fork).
//!
//! The section's rows reach clients through the `endpoint.list-section.v1`
//! projection; these methods carry the client's requests back to the server
//! that owns the provider.

use serde::{Deserialize, Serialize};

/// Switch the list section's provider mode (one of `ui.sidebar.list.modes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListSectionModeSetParams {
    pub mode: String,
}

/// Resolve and freeze a configured action against one row. The result carries
/// an opaque token for `list_section.action.run` and the confirmation prompt,
/// if the action has one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListSectionActionPrepareParams {
    pub action_id: String,
    pub row_id: String,
}

/// Run an action frozen by `list_section.action.prepare`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListSectionActionRunParams {
    pub token: String,
}
