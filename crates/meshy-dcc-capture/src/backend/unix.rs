//! Placeholder for a Linux X11 XShmGetImage capture backend.

use crate::capture::DccCapture;
use crate::error::{CaptureError, CaptureResult};
use crate::types::{CaptureBackendKind, CaptureConfig, CaptureFrame};

// ── X11Backend ─────────────────────────────────────────────────────────────

/// Linux X11 XShmGetImage capture backend, not implemented yet.
#[derive(Debug, Default)]
pub struct X11Backend;

impl X11Backend {
    /// Create a new X11 backend.
    pub fn new() -> Self {
        X11Backend
    }
}

impl DccCapture for X11Backend {
    fn backend_kind(&self) -> CaptureBackendKind {
        CaptureBackendKind::X11Xshm
    }

    /// Never, so that [`super::best_available`] picks a backend that works.
    fn is_available(&self) -> bool {
        false
    }

    fn capture(&self, _config: &CaptureConfig) -> CaptureResult<CaptureFrame> {
        Err(CaptureError::BackendNotSupported(
            "X11 capture is not implemented".to_string(),
        ))
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_x11_not_available() {
        let b = X11Backend::new();
        assert!(!b.is_available());
    }

    #[test]
    fn test_x11_capture_returns_not_supported() {
        let b = X11Backend;
        let result = b.capture(&CaptureConfig::default());
        assert!(matches!(
            result.unwrap_err(),
            CaptureError::BackendNotSupported(_)
        ));
    }

    #[test]
    fn test_x11_backend_kind() {
        let b = X11Backend::new();
        assert_eq!(b.backend_kind(), CaptureBackendKind::X11Xshm);
    }
}
