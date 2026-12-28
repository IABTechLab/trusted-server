// Unit tests may buffer bodies with `Body::into_bytes`; production code must not.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

// The `cloudflare` feature activates the `worker` crate which requires
// wasm-bindgen and only compiles for `wasm32-unknown-unknown`. Enabling it on
// a native target produces cryptic linker errors — catch it early instead.
#[cfg(all(feature = "cloudflare", not(target_arch = "wasm32")))]
compile_error!(
    "The `cloudflare` feature requires `--target wasm32-unknown-unknown`. \
     Run: cargo check -p trusted-server-adapter-cloudflare \
     --features cloudflare --target wasm32-unknown-unknown"
);

pub mod app;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod identity_conformance;
pub mod middleware;
pub mod platform;

#[cfg(target_arch = "wasm32")]
use worker::{Context, Env, Request, Response, Result, event};

#[cfg(target_arch = "wasm32")]
#[event(fetch)]
/// Dispatches an incoming Cloudflare Worker fetch event.
///
/// # Errors
///
/// Returns a Workers runtime error when the fallback error response cannot be
/// constructed.
pub async fn main(req: Request, env: Env, ctx: Context) -> Result<Response> {
    match app::fetch(req, env, ctx).await {
        Ok(resp) => Ok(resp),
        Err(e) => {
            log::error!("worker dispatch error: {e:?}");
            Response::error("internal server error", 500)
        }
    }
}
