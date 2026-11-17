//! An in-process fake grant service for unit tests that need no Go (spec
//! 9.7, 23.3). Stub (WP-GRANTC): it answers every request `503
//! unavailable` until built.

use hermitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse};

/// The fake grant service: an [`Exchange`] answering `/v1/grant`,
/// `/v1/deny` and `/v1/grant-key` in process.
#[derive(Debug, Default)]
pub struct FakeGrantService {
    _private: (),
}

impl FakeGrantService {
    /// A fake service. Stub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Exchange for FakeGrantService {
    fn exchange(&self, _r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        Ok(HttpResponse {
            status: 503,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: br#"{"error":"unavailable"}"#.to_vec(),
        })
    }
}
