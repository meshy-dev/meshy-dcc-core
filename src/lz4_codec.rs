//! Bounded LZ4 frame codec exposed to Python (`lz4_compress` / `lz4_decompress`).
//!
//! Kept independent of the opt-in `shm` feature so skill helpers remain fully
//! functional in the slim default wheel without pulling in shared-memory IPC.

use std::io::{Read, Write};

use lz4_flex::frame::{FrameDecoder, FrameEncoder};
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
#[cfg(feature = "stub-gen")]
use pyo3_stub_gen_derive::gen_stub_pyfunction;

fn ensure_bounded(len: usize, max_bytes: Option<usize>, label: &str) -> PyResult<()> {
    if let Some(max_bytes) = max_bytes
        && len > max_bytes
    {
        return Err(PyValueError::new_err(format!(
            "{label} is {len} bytes, exceeding max_bytes={max_bytes}"
        )));
    }
    Ok(())
}

fn compress_frame(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = FrameEncoder::new(Vec::new());
    encoder.write_all(data).map_err(|e| e.to_string())?;
    encoder.finish().map_err(|e| e.to_string())
}

fn decompress_frame(data: &[u8], max_output_bytes: Option<usize>) -> Result<Vec<u8>, String> {
    let mut decoder = FrameDecoder::new(data);
    let mut out = Vec::new();
    match max_output_bytes {
        Some(max_output_bytes) => {
            let limit = u64::try_from(max_output_bytes)
                .unwrap_or(u64::MAX)
                .saturating_add(1);
            decoder
                .by_ref()
                .take(limit)
                .read_to_end(&mut out)
                .map_err(|e| e.to_string())?;
            if out.len() > max_output_bytes {
                return Err(format!(
                    "decompressed payload exceeds max_bytes={max_output_bytes}"
                ));
            }
        }
        None => {
            decoder.read_to_end(&mut out).map_err(|e| e.to_string())?;
        }
    }
    Ok(out)
}

/// Compress ``data`` using LZ4 frame encoding.
#[cfg_attr(feature = "stub-gen", gen_stub_pyfunction)]
#[pyfunction(name = "lz4_compress")]
#[pyo3(signature = (data, max_bytes=None))]
fn py_lz4_compress(py: Python<'_>, data: Vec<u8>, max_bytes: Option<usize>) -> PyResult<Py<PyAny>> {
    ensure_bounded(data.len(), max_bytes, "byte payload")?;
    let compressed = compress_frame(&data).map_err(PyRuntimeError::new_err)?;
    Ok(PyBytes::new(py, &compressed).unbind().into_any())
}

/// Decompress LZ4 frame-encoded ``data`` with an output size guard.
#[cfg_attr(feature = "stub-gen", gen_stub_pyfunction)]
#[pyfunction(name = "lz4_decompress")]
#[pyo3(signature = (data, max_bytes=None))]
fn py_lz4_decompress(
    py: Python<'_>,
    data: Vec<u8>,
    max_bytes: Option<usize>,
) -> PyResult<Py<PyAny>> {
    let decompressed = decompress_frame(&data, max_bytes).map_err(PyRuntimeError::new_err)?;
    Ok(PyBytes::new(py, &decompressed).unbind().into_any())
}

/// Register the LZ4 frame codec functions on `meshy_dcc_core._core`.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(py_lz4_compress, m)?)?;
    m.add_function(wrap_pyfunction!(py_lz4_decompress, m)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lz4_frame_roundtrip_and_output_limit() {
        let payload = b"payload-".repeat(256);
        let compressed = compress_frame(&payload).unwrap();
        assert_eq!(decompress_frame(&compressed, None).unwrap(), payload);
        assert_eq!(
            decompress_frame(&compressed, Some(payload.len())).unwrap(),
            payload
        );
        let err = decompress_frame(&compressed, Some(16)).unwrap_err();
        assert!(err.contains("exceeds max_bytes=16"), "{err}");
    }
}
