//! The TLS provider shirabe installs as the process default.
//!
//! reqwest is built with `rustls-no-provider`, so nothing is installed until
//! one of the entry points calls [`install_ring_provider`]. Keeping the call
//! in one place means the deprecation allowance below covers every library,
//! binary and test caller. The build script is the one exception: Cargo
//! compiles it as its own crate with only `[build-dependencies]`, before
//! this library exists, so it keeps its own scoped copy of the call.
//! (and a future deprecation elsewhere still fails the build).

/// Install the `ring` crypto provider as the process default.
///
/// rustls deprecated the `ring` provider in 0.23.48 because it has no
/// post-quantum key exchange. shirabe ships it deliberately: the `ring`
/// feature is what every published target (including the static-musl
/// release lanes) already builds against, while a post-quantum provider
/// would add a second crypto stack for a driver whose traffic is a local
/// devtools socket plus well-known servers. The allowance is scoped to this
/// function.
///
/// Idempotent: a second call is a no-op (`install_default` returns `Err`).
#[allow(deprecated)]
pub fn install_ring_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
