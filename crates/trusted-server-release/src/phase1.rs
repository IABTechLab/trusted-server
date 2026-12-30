//! Checks the ordinary release binaries and their Phase 1 dependency inventory.

mod binary;
mod inventory;

pub(crate) use binary::{check, smoke};
pub(crate) use inventory::{merge, validate_spdx};
