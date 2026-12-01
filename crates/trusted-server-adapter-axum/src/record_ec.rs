//! Declare native EC placement before preparing the selected `EdgeZero` binding.

use edgezero_adapter_axum::dev_server::PreparedStores;
use edgezero_core::EdgeError;
use edgezero_core::app::{App, StoreMetadata};
use trusted_server_core::ec::record_backend::{EcRecordLayout, RecordEcKvStore};

pub(crate) const STORE_ID: &str = "trusted_server_kv";

const UNPREPARED_STORE: &str = "configured EC record store is not prepared; \
    declare it at native boot before provider preparation";

fn declared() -> Result<bool, EdgeError> {
    match trusted_server_core::runtime_env!("TRUSTED_SERVER__EC_DYNAMODB_ENABLED") {
        Err(std::env::VarError::NotPresent) => {}
        Ok(value) if value == "false" => {}
        _ => {
            return Err(EdgeError::validation(
                "legacy TRUSTED_SERVER__EC_DYNAMODB_ENABLED is obsolete; declare TRUSTED_SERVER__EC_RECORDS_ENABLED and select an EdgeZero record binding",
            ));
        }
    }
    match trusted_server_core::runtime_env!("TRUSTED_SERVER__EC_RECORDS_ENABLED") {
        Err(std::env::VarError::NotPresent) => Ok(false),
        Ok(value) if value == "false" => Ok(false),
        Ok(value) if value == "true" => Ok(true),
        _ => Err(EdgeError::validation(
            "invalid TRUSTED_SERVER__EC_RECORDS_ENABLED declaration",
        )),
    }
}

pub(crate) fn configure(app: &mut App) -> Result<(), EdgeError> {
    if declared().inspect_err(|error| log::error!("native EC declaration failed: {error}"))? {
        app.require_record_store(STORE_ID, EcRecordLayout)
            .map_err(|_| EdgeError::validation("invalid native EC record declaration"))?;
    }
    Ok(())
}

pub(crate) fn metadata() -> Option<StoreMetadata> {
    declared()
        .ok()
        .filter(|enabled| *enabled)
        .map(|_| StoreMetadata {
            default: STORE_ID,
            ids: &[STORE_ID],
        })
}

pub(crate) fn acquire(
    stores: &PreparedStores,
    store_id: &str,
) -> Result<RecordEcKvStore, EdgeError> {
    let handle = stores
        .kv()
        .and_then(|registry| registry.named_ref(store_id))
        .ok_or_else(|| EdgeError::validation(UNPREPARED_STORE))?;
    RecordEcKvStore::new(store_id.to_owned(), handle)
        .map_err(|_| EdgeError::validation("native EC record store capability or layout mismatch"))
}
