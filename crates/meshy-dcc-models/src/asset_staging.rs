//! Generic safe local archive extraction and asset staging.
//!
//! Shared between local file/archive imports (`meshy-dcc import --path`) and
//! Meshy cloud asset transfers so disabling `meshy-cloud` keeps safe local
//! archive staging, texture discovery, and handoff receipts available without
//! pulling OAuth, Hosted MCP, or CDN download code.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Default maximum asset size (1 GiB).
pub const DEFAULT_MAX_ASSET_BYTES: u64 = 1024 * 1024 * 1024;

/// Empty file that marks a staging directory this version created, so the
/// cleanup of leftover directories never removes one an earlier release
/// left for a scene that may still refer to it.
pub const STAGING_MARKER: &str = ".import-staging";

/// Maximum files permitted inside a single zip archive.
pub const MAX_ZIP_ENTRIES: usize = 1024;

/// Formats whose files are zip archives themselves.
pub const ZIP_CONTAINER_FORMATS: &[&str] = &["usdz", "3mf"];

/// Texture image file extensions recognized during staging.
pub const TEXTURE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "tga", "exr", "webp", "bmp", "tif", "tiff",
];

/// Directory name kept from earlier releases, so assets they staged stay in
/// the directory this version uses.
const STAGING_DIR_NAME: &str = "webapp-staging";

/// Removes a staging directory when staging into it fails.
pub struct StagingCleanup(Option<PathBuf>);

impl StagingCleanup {
    #[must_use]
    pub const fn new(dir: PathBuf) -> Self {
        Self(Some(dir))
    }

    #[must_use]
    pub const fn empty() -> Self {
        Self(None)
    }

    /// Staging succeeded: keep the directory.
    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Asset staged on disk with its verified SHA-256 digest.
#[derive(Debug, Clone)]
pub struct StagedAsset {
    /// Directory containing the staged asset and `handoff-receipt.json`.
    pub staging_dir: PathBuf,
    /// Primary model file path passed to the adapter's import tool.
    pub primary_file: PathBuf,
    /// Optional directory containing extracted textures.
    pub texture_dir: Option<PathBuf>,
    /// Texture images extracted next to the model, sorted.
    pub texture_files: Vec<PathBuf>,
    /// Verified lowercase hex SHA-256 of the source payload.
    pub sha256: String,
    /// Normalized format string (e.g. `"glb"`, `"fbx"`, `"obj"`).
    pub format: String,
    /// Total source bytes.
    pub bytes: u64,
    /// Path to the written `handoff-receipt.json`.
    pub receipt_path: PathBuf,
}

/// Receipt written atomically into each unique staging directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffReceipt {
    pub schema_version: u32,
    pub request_id: String,
    pub sha256: String,
    pub format: String,
    pub primary_file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub texture_dir: Option<String>,
    pub bytes: u64,
    pub staged_at_unix: u64,
}

/// Errors produced by local archive extraction and staging.
#[derive(Debug, thiserror::Error)]
pub enum AssetStagingError {
    #[error("asset exceeds maximum allowed size ({limit_bytes} bytes)")]
    FileTooLarge { limit_bytes: u64 },
    #[error("unsafe archive rejected: {0}")]
    UnsafeArchive(String),
    #[error("archive exceeded decompression size limit ({limit_bytes} bytes)")]
    DecompressionBomb { limit_bytes: u64 },
    #[error("staging I/O failed: {0}")]
    Io(String),
    #[error("archive does not hold exactly one model of the requested format: {0}")]
    AssetFormatMismatch(String),
}

/// Default staging root directory (`$MESHY_DCC_DATA_DIR/webapp-staging` or
/// user cache directory).
#[must_use]
pub fn default_staging_root() -> PathBuf {
    if let Some(root) = std::env::var_os("MESHY_DCC_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(root).join(STAGING_DIR_NAME);
    }
    dirs::cache_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("meshy-dcc")
        .join(STAGING_DIR_NAME)
}

/// Write `receipt` atomically into its parent directory.
pub fn write_receipt_atomic(
    path: &Path,
    receipt: &HandoffReceipt,
) -> Result<(), AssetStagingError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|err| AssetStagingError::Io(format!("create receipt temp file: {err}")))?;
    serde_json::to_writer_pretty(&mut tmp, receipt)
        .map_err(|err| AssetStagingError::Io(format!("serialize receipt: {err}")))?;
    tmp.persist(path)
        .map_err(|err| AssetStagingError::Io(format!("persist receipt: {}", err.error)))?;
    Ok(())
}

/// Safely extract a zip archive into `dest_dir`, defending against zip-slip,
/// symlinks, file count explosions, and decompression size bombs.
pub fn extract_zip_safely(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    max_entries: usize,
) -> Result<(), AssetStagingError> {
    fs::create_dir_all(dest_dir)
        .map_err(|err| AssetStagingError::Io(format!("create extract dir: {err}")))?;
    let canonical_root = fs::canonicalize(dest_dir)
        .map_err(|err| AssetStagingError::Io(format!("canonicalize extract dir: {err}")))?;

    let file = File::open(archive_path)
        .map_err(|err| AssetStagingError::Io(format!("open archive: {err}")))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|err| AssetStagingError::UnsafeArchive(format!("invalid zip archive: {err}")))?;

    if archive.len() > max_entries {
        return Err(AssetStagingError::UnsafeArchive(format!(
            "archive contains {} entries (limit {max_entries})",
            archive.len()
        )));
    }

    let mut total_written: u64 = 0;

    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|err| {
            AssetStagingError::UnsafeArchive(format!("failed to read archive entry {i}: {err}"))
        })?;

        let raw_name = entry
            .name()
            .map_err(|err| {
                AssetStagingError::UnsafeArchive(format!(
                    "invalid archive entry name at {i}: {err}"
                ))
            })?
            .into_owned();
        if raw_name.contains('\0')
            || raw_name.starts_with('/')
            || raw_name.starts_with('\\')
            || raw_name.contains("..")
            || raw_name.contains(':')
        {
            return Err(AssetStagingError::UnsafeArchive(format!(
                "unsafe archive entry path: {raw_name}"
            )));
        }

        // Reject symlink entries (Unix mode S_IFLNK = 0o120000 or zip crate helper).
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|mode| (mode & 0o170000) == 0o120000)
        {
            return Err(AssetStagingError::UnsafeArchive(format!(
                "symlink entry is not allowed: {raw_name}"
            )));
        }

        let Some(rel_path) = entry.enclosed_name() else {
            return Err(AssetStagingError::UnsafeArchive(format!(
                "entry escapes archive root: {raw_name}"
            )));
        };

        if !rel_path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err(AssetStagingError::UnsafeArchive(format!(
                "entry contains non-normal path component: {raw_name}"
            )));
        }

        let out_path = canonical_root.join(&rel_path);

        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|err| AssetStagingError::Io(format!("create subdir: {err}")))?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| AssetStagingError::Io(format!("create parent dir: {err}")))?;
            let canonical_parent = fs::canonicalize(parent)
                .map_err(|err| AssetStagingError::Io(format!("canonicalize parent: {err}")))?;
            if !canonical_parent.starts_with(&canonical_root) {
                return Err(AssetStagingError::UnsafeArchive(format!(
                    "resolved parent escapes staging root: {raw_name}"
                )));
            }
        }

        // Pre-check declared uncompressed size before decompressing.
        if entry.size() > max_extracted_bytes.saturating_sub(total_written) {
            return Err(AssetStagingError::DecompressionBomb {
                limit_bytes: max_extracted_bytes,
            });
        }

        let remaining = max_extracted_bytes.saturating_sub(total_written);
        let mut out = File::create(&out_path)
            .map_err(|err| AssetStagingError::Io(format!("create extracted file: {err}")))?;
        let mut limited = entry.take(remaining.saturating_add(1));
        let copied = io::copy(&mut limited, &mut out)
            .map_err(|err| AssetStagingError::Io(format!("extract file bytes: {err}")))?;
        if copied > remaining {
            drop(out);
            let _ = fs::remove_file(&out_path);
            return Err(AssetStagingError::DecompressionBomb {
                limit_bytes: max_extracted_bytes,
            });
        }
        total_written = total_written.saturating_add(copied);
    }

    Ok(())
}

/// The one model file of `format` in `extracted_dir`, and the texture images
/// beside it. Core does not pick a main file among several models.
pub fn locate_extracted_assets(
    extracted_dir: &Path,
    format: &str,
) -> Result<(PathBuf, Vec<PathBuf>, String), AssetStagingError> {
    let mut files = Vec::new();
    collect_files(extracted_dir, &mut files)?;
    files.sort();
    let has_extension = |path: &Path, extensions: &[&str]| {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| extensions.iter().any(|want| want.eq_ignore_ascii_case(ext)))
    };
    let models: Vec<&PathBuf> = files
        .iter()
        .filter(|path| has_extension(path, &[format]))
        .collect();
    let [primary] = models.as_slice() else {
        return Err(AssetStagingError::AssetFormatMismatch(format!(
            "the archive holds {} .{format} files",
            models.len()
        )));
    };
    let textures = files
        .iter()
        .filter(|path| has_extension(path, TEXTURE_EXTENSIONS))
        .cloned()
        .collect();
    Ok(((*primary).clone(), textures, format.to_string()))
}

/// Collect non-symlink regular texture files sitting directly beside `model_path`
/// (same directory only, sorted).
#[must_use]
pub fn sibling_texture_files(model_path: &Path) -> Vec<PathBuf> {
    let Some(parent) = model_path.parent() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut textures = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let is_texture = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                TEXTURE_EXTENSIONS
                    .iter()
                    .any(|want| want.eq_ignore_ascii_case(ext))
            });
        if is_texture {
            textures.push(path);
        }
    }
    textures.sort();
    textures
}

/// Safely stage a local `.zip` archive into a unique staging directory under
/// `staging_root`, validating SHA-256, zip-slip/symlink/bomb defenses, and
/// locating the unique model of `format` plus its extracted textures.
pub fn stage_local_archive(
    archive_path: &Path,
    staging_root: &Path,
    request_id: &str,
    format: &str,
    max_file_bytes: u64,
    max_extracted_bytes: u64,
) -> Result<StagedAsset, AssetStagingError> {
    let meta = fs::metadata(archive_path)
        .map_err(|err| AssetStagingError::Io(format!("stat local archive: {err}")))?;
    if meta.len() > max_file_bytes {
        return Err(AssetStagingError::FileTooLarge {
            limit_bytes: max_file_bytes,
        });
    }

    let mut file = File::open(archive_path)
        .map_err(|err| AssetStagingError::Io(format!("open local archive: {err}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total_bytes: u64 = 0;
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|err| AssetStagingError::Io(format!("read local archive: {err}")))?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(read as u64);
        if total_bytes > max_file_bytes {
            return Err(AssetStagingError::FileTooLarge {
                limit_bytes: max_file_bytes,
            });
        }
        hasher.update(&buf[..read]);
    }
    let sha256 = hex_encode(&hasher.finalize());

    let safe_req = sanitize_filename_component(request_id, "local");
    let staging_dir = staging_root.join(format!("{safe_req}-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&staging_dir)
        .map_err(|err| AssetStagingError::Io(format!("create staging dir: {err}")))?;
    let mut cleanup = StagingCleanup::new(staging_dir.clone());
    fs::write(staging_dir.join(STAGING_MARKER), b"")
        .map_err(|err| AssetStagingError::Io(format!("mark staging dir: {err}")))?;

    let extracted_dir = staging_dir.join("extracted");
    let normalized_format = format.trim().to_ascii_lowercase();
    extract_zip_safely(
        archive_path,
        &extracted_dir,
        max_extracted_bytes,
        MAX_ZIP_ENTRIES,
    )?;
    let (primary_file, texture_files, effective_format) =
        locate_extracted_assets(&extracted_dir, &normalized_format)?;
    let texture_dir = texture_files
        .first()
        .and_then(|path| path.parent().map(Path::to_path_buf));

    let receipt_path = staging_dir.join("handoff-receipt.json");
    let receipt = HandoffReceipt {
        schema_version: 1,
        request_id: request_id.to_string(),
        sha256: sha256.clone(),
        format: effective_format.clone(),
        primary_file: primary_file.to_string_lossy().into_owned(),
        texture_dir: texture_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        bytes: total_bytes,
        staged_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    };
    write_receipt_atomic(&receipt_path, &receipt)?;
    cleanup.disarm();

    Ok(StagedAsset {
        staging_dir,
        primary_file,
        texture_dir,
        texture_files,
        sha256,
        format: effective_format,
        bytes: total_bytes,
        receipt_path,
    })
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), AssetStagingError> {
    let entries = fs::read_dir(dir)
        .map_err(|err| AssetStagingError::Io(format!("read extracted dir: {err}")))?;
    for entry in entries {
        let entry = entry.map_err(|err| AssetStagingError::Io(err.to_string()))?;
        let path = entry.path();
        let meta =
            fs::symlink_metadata(&path).map_err(|err| AssetStagingError::Io(err.to_string()))?;
        if meta.file_type().is_symlink() {
            return Err(AssetStagingError::UnsafeArchive(
                "extracted tree contains symlink".to_string(),
            ));
        }
        if meta.is_dir() {
            collect_files(&path, out)?;
        } else if meta.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

#[must_use]
pub fn sanitize_filename_component(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::textures::meshy_texture_channels;

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, content) in entries {
            writer.start_file(*name, opts).unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn stage_local_archive_extracts_model_and_maps_textures() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("golem.zip");
        make_zip(
            &archive,
            &[
                ("Golem.fbx", b"fbx-bytes"),
                ("Golem.png", b"base-color"),
                ("Golem_normal.png", b"normal-map"),
                ("Golem_roughness.png", b"roughness-map"),
            ],
        );

        let staged = stage_local_archive(
            &archive,
            &root.path().join("staging"),
            "req-local-1",
            "fbx",
            1024 * 1024,
            2 * 1024 * 1024,
        )
        .unwrap();

        assert_eq!(staged.format, "fbx");
        assert!(staged.primary_file.is_file());
        assert!(staged.receipt_path.is_file());
        assert!(staged.staging_dir.join(STAGING_MARKER).is_file());
        let channels = meshy_texture_channels(&staged.primary_file, &staged.texture_files);
        assert_eq!(
            channels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["base_color", "normal", "roughness"]
        );
    }

    #[test]
    fn stage_local_archive_rejects_zip_slip_without_leaving_staging_dir() {
        let root = tempfile::tempdir().unwrap();
        let staging_root = root.path().join("staging");
        let archive = root.path().join("evil.zip");
        make_zip(&archive, &[("../escape.fbx", b"nope")]);

        let err = stage_local_archive(
            &archive,
            &staging_root,
            "req-evil",
            "fbx",
            1024 * 1024,
            2 * 1024 * 1024,
        )
        .unwrap_err();
        assert!(matches!(err, AssetStagingError::UnsafeArchive(_)));
        let remaining: Vec<_> = fs::read_dir(&staging_root)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(remaining.is_empty());
    }
}
