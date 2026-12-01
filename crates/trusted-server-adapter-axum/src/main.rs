use edgezero_adapter_axum::dev_server::run_production_app_with_initializer;
use trusted_server_adapter_axum::app::TrustedServerApp;
use trusted_server_adapter_axum::startup::initialize_native;

/// Runs Trusted Server on `EdgeZero`'s native Axum server with prepared stores.
///
/// `EdgeZero` owns startup: it installs the logger at
/// `EDGEZERO__LOGGING__LEVEL`, reads the ingress limits from
/// `EDGEZERO__ADAPTER__INGRESS__*`, prepares declared stores, runs
/// [`initialize_native`] before readiness, and binds the listener. A settings,
/// store, ingress, or bind failure returns before any request is served, and
/// the process exits non-zero.
fn main() {
    if let Err(error) = run_production_app_with_initializer::<TrustedServerApp, _>(|app, stores| {
        Box::pin(async move {
            initialize_native(app, stores).await.inspect_err(|error| {
                // RC classifies callback errors without their details. This safe
                // application diagnostic tells operators which input to fix.
                log::error!("Trusted Server initialization failed: {error}");
            })
        })
    }) {
        if log::log_enabled!(log::Level::Error) {
            log::error!("trusted-server-adapter-axum failed: {error:#}");
        } else {
            #[allow(clippy::print_stderr)]
            {
                eprintln!("trusted-server-adapter-axum failed: {error:#}");
            }
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn crate_compiles() {}
}
