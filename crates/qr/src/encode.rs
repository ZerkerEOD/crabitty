//! Byte-mode segment, Reed-Solomon codewords and version choice (WP-QR).

use crate::{QrError, QrMatrix};

pub(crate) fn encode(_data: &[u8]) -> Result<QrMatrix, QrError> {
    Err(QrError::NotBuilt)
}
