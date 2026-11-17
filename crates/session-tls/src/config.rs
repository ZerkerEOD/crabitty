//! The client and server configurations and the verifiers of spec 5.1
//! (`PinnedServer`, `Registry`). Stub (WP-TLS); `tests/rpk_spike.rs` holds
//! working versions of every piece.

use std::sync::Arc;

use hermitty_crypto::KeySigner;

use crate::{NOT_BUILT, PinnedKeys, TlsError};

pub(crate) fn client(
    _device: Arc<dyn KeySigner>,
    _daemon: PinnedKeys,
) -> Result<Arc<rustls::ClientConfig>, TlsError> {
    Err(TlsError::Policy(NOT_BUILT))
}

pub(crate) fn server(_daemon: Arc<dyn KeySigner>) -> Result<Arc<rustls::ServerConfig>, TlsError> {
    Err(TlsError::Policy(NOT_BUILT))
}
