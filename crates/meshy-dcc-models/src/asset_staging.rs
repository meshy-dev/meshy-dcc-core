//! Generic safe local archive extraction and asset staging.
//!
//! Shared between local file/archive imports (`meshy-dcc import --path`) and
//! Meshy cloud asset transfers so disabling `meshy-cloud` keeps safe local
//! archive staging, texture discovery, and handoff receipts available without
//! pulling OAuth, Hosted MCP, or CDN download code.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::textures::meshy_texture_channels;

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

/// Directory a zip archive is unpacked into, inside its staging directory.
pub const UNPACK_DIR_NAME: &str = "x";

/// The longest path of a staged model, in UTF-16 units, or `None` for no
/// limit. Some importers on Windows crash on a model with a long path. A
/// `<model path>.fbm\` folder with a 64-character texture name in it stays
/// within 240.
pub const MODEL_PATH_BUDGET: Option<usize> = if cfg!(windows) {
    Some(240 - ".fbm\\".len() - 64)
} else {
    None
};

/// A model's name is never shortened below this many UTF-16 units.
const SHORTEST_STEM: usize = 16;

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
    /// The model's file name before any shortening. Its textures are named
    /// after it.
    pub model_name: String,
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

impl StagedAsset {
    /// The material channels of the textures staged with the model.
    #[must_use]
    pub fn texture_channels(&self) -> BTreeMap<String, PathBuf> {
        meshy_texture_channels(Path::new(&self.model_name), &self.texture_files)
    }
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

/// Create a marked staging directory of its own under `staging_root`. The
/// name is short, because some importers crash on long paths; `create_dir`
/// refuses one that is taken. The returned cleanup removes the directory unless
/// staging disarms it.
pub fn create_staging_dir(
    staging_root: &Path,
) -> Result<(PathBuf, StagingCleanup), AssetStagingError> {
    let failed = |err: io::Error| AssetStagingError::Io(format!("create staging dir: {err}"));
    fs::create_dir_all(staging_root).map_err(failed)?;
    let dir = loop {
        let id = Uuid::new_v4().simple().to_string();
        let dir = staging_root.join(&id[..8]);
        match fs::create_dir(&dir) {
            Ok(()) => break dir,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(failed(err)),
        }
    };
    let cleanup = StagingCleanup::new(dir.clone());
    fs::write(dir.join(STAGING_MARKER), b"")
        .map_err(|err| AssetStagingError::Io(format!("mark staging dir: {err}")))?;
    Ok((dir, cleanup))
}

/// `file_name`, shortened when its path in `dir` would exceed `budget`. A
/// shortened name ends in a hash of the full one, and no file or folder in
/// `dir` shares its stem. When even the shortest name is too long, the path
/// stays over the budget and a warning is logged.
#[must_use]
pub fn fit_model_name(dir: &Path, file_name: &str, budget: Option<usize>) -> String {
    let units = |text: &str| text.encode_utf16().count();
    let dir_units = units(&dir.to_string_lossy()) + 1;
    let Some(budget) = budget.filter(|budget| dir_units + units(file_name) > *budget) else {
        return file_name.to_string();
    };
    let Some((stem, extension)) = file_name.rsplit_once('.') else {
        return file_name.to_string();
    };
    let room = budget
        .saturating_sub(dir_units + units(extension) + 1)
        .max(SHORTEST_STEM);
    let fitted = if units(stem) <= room {
        file_name.to_string()
    } else {
        let taken: Vec<String> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| Some(entry.path().file_stem()?.to_string_lossy().to_lowercase()))
            .collect();
        let mut hash = hex_encode(&Sha256::digest(file_name));
        loop {
            let tag = &hash[..6];
            let mut used = tag.len() + 1;
            let kept: String = stem
                .chars()
                .take_while(|ch| {
                    used += ch.len_utf16();
                    used <= room
                })
                .collect();
            let short = format!("{kept}_{tag}");
            if !taken.contains(&short.to_lowercase()) {
                break format!("{short}.{extension}");
            }
            hash = hex_encode(&Sha256::digest(&hash));
        }
    };
    let length = dir_units + units(&fitted);
    if length > budget {
        tracing::warn!(
            length,
            budget,
            "the path of a staged model is long and some applications may fail to import it; \
             set MESHY_DCC_DATA_DIR to a shorter directory"
        );
    }
    fitted
}

/// Shorten the name of the unpacked `model` to fit `budget`. Only the model
/// is renamed: it may refer to the files around it by their names. Returns
/// its path and its name before.
pub fn fit_unpacked_model(
    model: PathBuf,
    budget: Option<usize>,
) -> Result<(PathBuf, String), AssetStagingError> {
    let dir = model.parent().unwrap_or_else(|| Path::new(""));
    let name = model.file_name().unwrap_or_default().to_string_lossy();
    let fitted = dir.join(fit_model_name(dir, &name, budget));
    if fitted != model {
        fs::rename(&model, &fitted)
            .map_err(|err| AssetStagingError::Io(format!("shorten model name: {err}")))?;
    }
    Ok((fitted, name.into_owned()))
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

/// The folders around every file in `archive` that can be left out, or an
/// empty path. A folder that a file refers to, as in `../Pack/hero.mtl`,
/// cannot, nor can those below it. Folders the archive lists do not count,
/// only the files do. An entry that cannot be read is left for the
/// extraction to refuse.
fn wrapping_folder(archive: &mut zip::ZipArchive<File>, max_extracted_bytes: u64) -> PathBuf {
    let mut files = Vec::new();
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index_raw(i) else {
            return PathBuf::new();
        };
        let Some(path) = entry.enclosed_name() else {
            return PathBuf::new();
        };
        if !entry.is_dir() {
            files.push((i, path));
        }
    }
    let wrapper = files
        .iter()
        .map(|(_, path)| path.parent().unwrap_or_else(|| Path::new("")).to_path_buf())
        .reduce(|common, folder| {
            common
                .components()
                .zip(folder.components())
                .take_while(|(ours, theirs)| ours == theirs)
                .map(|(ours, _)| ours)
                .collect()
        })
        .unwrap_or_default();
    if wrapper.as_os_str().is_empty() {
        return wrapper;
    }

    let normalized = |path: &Path| {
        let names: Vec<_> = path
            .components()
            .map(|name| name.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        names.join("/").into_bytes()
    };
    let mut folders = normalized(&wrapper);
    folders.push(b'/');
    let mut names: Vec<Vec<u8>> = files
        .iter()
        .filter_map(|(_, path)| Some(normalized(path.strip_prefix(&wrapper).ok()?)))
        .collect();
    names.sort();
    let mut left_out = wrapper.components().count();
    let mut unread = max_extracted_bytes;
    for (i, path) in &files {
        let is_image = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                TEXTURE_EXTENSIONS
                    .iter()
                    .any(|image| image.eq_ignore_ascii_case(ext))
            });
        if is_image {
            continue;
        }
        let Ok(entry) = archive.by_index(*i) else {
            return PathBuf::new();
        };
        let mut content = entry.take(unread);
        let Ok(referenced) = outermost_reference(&mut content, &folders, &names) else {
            return PathBuf::new();
        };
        unread = content.limit();
        left_out = left_out.min(referenced.unwrap_or(left_out));
    }
    wrapper.components().take(left_out).collect()
}

/// The first of `folders` (`outer/pack/`) that `content` refers to a file
/// through: `../`, that folder, those below it and one of the sorted
/// `names`. Either slash separates, once or repeated, and case is ignored.
fn outermost_reference(
    content: &mut impl Read,
    folders: &[u8],
    names: &[Vec<u8>],
) -> io::Result<Option<usize>> {
    const UP: &[u8] = b"../";
    let starts: Vec<usize> = std::iter::once(0)
        .chain((1..folders.len()).filter(|at| folders[at - 1] == b'/'))
        .collect();
    let longest = UP.len() + folders.len() + names.iter().map(Vec::len).max().unwrap_or(0);
    let mut found: Option<usize> = None;
    let mut text = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let read = content.read(&mut chunk)?;
        for byte in &chunk[..read] {
            let byte = if *byte == b'\\' { b'/' } else { *byte };
            if byte != b'/' || text.last() != Some(&b'/') {
                text.push(byte.to_ascii_lowercase());
            }
        }
        // What a reference starting later needs is not all read yet.
        let end = if read == 0 {
            text.len()
        } else {
            text.len().saturating_sub(longest)
        };
        for at in 0..end {
            let Some(target) = text[at..].strip_prefix(UP) else {
                continue;
            };
            for (depth, start) in starts.iter().enumerate() {
                let Some(target) = target.strip_prefix(&folders[*start..]) else {
                    continue;
                };
                let after = names.partition_point(|name| name.as_slice() <= target);
                if after > 0 && target.starts_with(&names[after - 1]) {
                    found = Some(found.map_or(depth, |found| found.min(depth)));
                }
            }
        }
        if read == 0 {
            return Ok(found);
        }
        text.drain(..end);
    }
}

/// Safely extract a zip archive into `dest_dir`, defending against zip-slip,
/// symlinks, file count explosions, and decompression size bombs. Folders
/// around all of its files are left out, which keeps paths short, unless a
/// file refers to another through them.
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

    let wrapper = wrapping_folder(&mut archive, max_extracted_bytes);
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

        let Ok(rel_path) = rel_path.strip_prefix(&wrapper) else {
            // A listed folder outside those around the files: nothing is in it.
            continue;
        };
        let out_path = canonical_root.join(rel_path);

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
    stage_archive_within(
        archive_path,
        staging_root,
        request_id,
        format,
        max_file_bytes,
        max_extracted_bytes,
        MODEL_PATH_BUDGET,
    )
}

fn stage_archive_within(
    archive_path: &Path,
    staging_root: &Path,
    request_id: &str,
    format: &str,
    max_file_bytes: u64,
    max_extracted_bytes: u64,
    model_path_budget: Option<usize>,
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

    let (staging_dir, mut cleanup) = create_staging_dir(staging_root)?;
    let extracted_dir = staging_dir.join(UNPACK_DIR_NAME);
    let normalized_format = format.trim().to_ascii_lowercase();
    extract_zip_safely(
        archive_path,
        &extracted_dir,
        max_extracted_bytes,
        MAX_ZIP_ENTRIES,
    )?;
    let (primary_file, texture_files, effective_format) =
        locate_extracted_assets(&extracted_dir, &normalized_format)?;
    let (primary_file, model_name) = fit_unpacked_model(primary_file, model_path_budget)?;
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
        model_name,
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
    use crate::import_params::SceneImportRequest;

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
        let channels = staged.texture_channels();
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

    /// The default staging root of a Windows user with a 20-character name.
    const WINDOWS_ROOT: &str =
        r"C:\Users\ABCDEFGHIJKLMNOPQRST\AppData\Local\meshy-dcc\webapp-staging";

    /// `.fbm\` and a 64-character texture name.
    const BESIDE_MODEL: usize = 5 + 64;

    fn units(text: &str) -> usize {
        text.encode_utf16().count()
    }

    /// The budget that leaves the paths below `staging_root` what
    /// [`MODEL_PATH_BUDGET`] on Windows leaves them below [`WINDOWS_ROOT`].
    fn windows_budget(staging_root: &Path) -> Option<usize> {
        let root = units(&staging_root.to_string_lossy());
        Some(240 - BESIDE_MODEL - WINDOWS_ROOT.len() + root)
    }

    fn stage(archive: &Path, staging_root: &Path, budget: Option<usize>) -> StagedAsset {
        let request = "0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9";
        stage_archive_within(
            archive,
            staging_root,
            request,
            "fbx",
            1 << 20,
            1 << 21,
            budget,
        )
        .unwrap()
    }

    /// A package has its name on its folder, its model and its images. Only
    /// the model is renamed, and only when it has to be: the images keep
    /// their names and places, and still get their channels.
    #[test]
    fn a_packaged_model_has_a_short_path_and_its_textures() {
        for (stem, kept) in [
            ("Knight_1".repeat(7), true),
            ("Knight_".repeat(12), true),
            ("Knight_1".repeat(11), false),
            ("Knight_1".repeat(15), false),
            ("机甲战士".repeat(14), true),
            ("机甲战士Knight_1".repeat(10), false),
            // Two UTF-16 units a character.
            ("𠮷".repeat(56), false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let staging_root = root.path().join("staging");
            let pack = |name: &str| {
                let archive = root.path().join("pack.zip");
                make_zip(
                    &archive,
                    &[
                        (&format!("{name}/{name}.fbx"), b"model"),
                        (&format!("{name}/{name}.png"), b"base"),
                        (&format!("{name}/textures/a_normal.png"), b"normal"),
                    ],
                );
                stage(&archive, &staging_root, windows_budget(&staging_root))
            };
            let staged = pack(&stem);
            let below = staged.primary_file.strip_prefix(&staging_root).unwrap();
            let below = below.to_string_lossy();
            let length = WINDOWS_ROOT.len() + 1 + units(&below) + BESIDE_MODEL;
            assert!(length <= 240, "{length}: {below}");

            let name = staged.primary_file.file_name().unwrap().to_str().unwrap();
            assert_eq!(staged.model_name, format!("{stem}.fbx"));
            assert_eq!(name == staged.model_name, kept, "{name}");
            assert!(name.starts_with(&stem.chars().take(8).collect::<String>()));
            assert!(name.ends_with(".fbx"));
            assert_eq!(fs::read(&staged.primary_file).unwrap(), b"model");

            let dir = staged.primary_file.parent().unwrap();
            let channels = staged.texture_channels();
            assert_eq!(channels["base_color"], dir.join(format!("{stem}.png")));
            assert_eq!(channels["normal"], dir.join("textures/a_normal.png"));
            assert!(channels.values().all(|path| path.is_file()));
            let receipt: HandoffReceipt =
                serde_json::from_slice(&fs::read(&staged.receipt_path).unwrap()).unwrap();
            assert_eq!(Path::new(&receipt.primary_file), staged.primary_file);

            // Another name with the same beginning stays another name.
            let other = pack(&format!("{stem}2"));
            assert_ne!(
                other.primary_file.file_name(),
                staged.primary_file.file_name()
            );
        }
    }

    #[test]
    fn a_shortened_name_is_not_one_already_in_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("{}.fbx", "a".repeat(100));
        let budget = Some(units(&dir.path().to_string_lossy()) + 40);
        let first = fit_model_name(dir.path(), &name, budget);
        assert_eq!(first.len(), 39);
        fs::create_dir(dir.path().join(first.replace(".fbx", ".FBM"))).unwrap();
        let second = fit_model_name(dir.path(), &name, budget);
        assert_eq!(second.len(), 39);
        assert_ne!(first, second);
    }

    /// A data directory, or folders in the package, too deep for any name.
    #[test]
    fn a_path_that_cannot_fit_is_staged_whole() {
        let folder = "f".repeat(80);
        let model = format!("{folder}/{folder}/{}.fbx", "m".repeat(80));
        let root = tempfile::tempdir().unwrap();
        let staging_root = root.path().join("staging");
        let archive = root.path().join("pack.zip");
        make_zip(
            &archive,
            &[(&model, b"model"), ("textures/a_normal.png", b"normal")],
        );

        for budget in [windows_budget(&staging_root), Some(10)] {
            let staged = stage(&archive, &staging_root, budget);
            assert_eq!(fs::read(&staged.primary_file).unwrap(), b"model");
            let unpacked = staged.staging_dir.join(UNPACK_DIR_NAME);
            assert_eq!(
                staged.primary_file.parent().unwrap(),
                unpacked.join(&folder).join(&folder)
            );
            assert_eq!(
                fs::read(unpacked.join("textures/a_normal.png")).unwrap(),
                b"normal"
            );
            let name = staged.primary_file.file_stem().unwrap().to_str().unwrap();
            assert_eq!(name.len(), SHORTEST_STEM);
        }
    }

    #[test]
    fn only_folders_around_the_whole_archive_are_left_out() {
        let root = tempfile::tempdir().unwrap();
        for (entries, model) in [
            (
                &["Pack/source/m.fbx", "Pack/textures/a.png"][..],
                "source/m.fbx",
            ),
            (&["Pack/v1/m.fbx", "Pack/v1/a.png"], "m.fbx"),
            (&["Pack/m.fbx", "readme.txt"], "Pack/m.fbx"),
            (&["Pack/m.fbx", "Pack2/a.png"], "Pack/m.fbx"),
        ] {
            let archive = root.path().join("pack.zip");
            let files: Vec<(&str, &[u8])> = entries.iter().map(|name| (*name, &b"x"[..])).collect();
            make_zip(&archive, &files);
            let staged = stage(&archive, &root.path().join("staging"), None);
            let unpacked = staged.staging_dir.join(UNPACK_DIR_NAME);
            assert_eq!(staged.primary_file, unpacked.join(model), "{entries:?}");
        }
    }

    #[test]
    fn imports_at_the_same_time_get_directories_of_their_own() {
        let root = tempfile::tempdir().unwrap();
        let staging_root = root.path().join("staging");
        let dirs: std::collections::BTreeSet<PathBuf> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        let (dir, mut cleanup) = create_staging_dir(&staging_root).unwrap();
                        cleanup.disarm();
                        dir
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(dirs.len(), 16);
        assert!(dirs.iter().all(|dir| dir.join(STAGING_MARKER).is_file()));
    }

    /// Archives list their folders or leave them to the file paths. Either
    /// way every folder around the files is left out.
    #[test]
    fn listed_folders_do_not_keep_the_folders_around_the_files() {
        let root = tempfile::tempdir().unwrap();
        let staging_root = root.path().join("staging");
        let inner = format!("Pack/{}", "Knight_1".repeat(12));
        let model = format!("{inner}/{}.fbx", "Knight_1".repeat(7));
        let texture = format!("{inner}/textures/a_normal.png");
        for folders in [
            &[][..],
            &["Pack/"],
            &["Pack/", &format!("{inner}/")],
            &["Pack/", &format!("{inner}/"), &format!("{inner}/textures/")],
            // Nothing is in this one.
            &["Pack/", "Pack/empty/"],
        ] {
            let archive = root.path().join("pack.zip");
            let mut writer = zip::ZipWriter::new(File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            for folder in folders {
                writer.add_directory(*folder, options).unwrap();
            }
            for name in [&model, &texture] {
                writer.start_file(name.as_str(), options).unwrap();
                writer.write_all(b"x").unwrap();
            }
            writer.finish().unwrap();

            let staged = stage(&archive, &staging_root, windows_budget(&staging_root));
            let unpacked = staged.staging_dir.join(UNPACK_DIR_NAME);
            assert_eq!(staged.primary_file.parent(), Some(unpacked.as_path()));
            assert_eq!(
                staged.primary_file.file_name().unwrap().to_str(),
                Some(staged.model_name.as_str()),
                "{folders:?}"
            );
            assert!(unpacked.join("textures/a_normal.png").is_file());
        }
    }

    /// A file may name another through the folder around both. That folder
    /// stays, and those around it are still left out.
    #[test]
    fn a_folder_that_a_file_refers_to_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let pack = |folder: &str, model: &[u8]| {
            let archive = root.path().join("pack.zip");
            make_zip(
                &archive,
                &[
                    (&format!("{folder}/hero.fbx"), model),
                    (&format!("{folder}/hero.mtl"), b"newmtl hero"),
                ],
            );
            let staged = stage(&archive, &root.path().join("staging"), None);
            let unpacked = staged.staging_dir.join(UNPACK_DIR_NAME);
            let below = staged.primary_file.strip_prefix(unpacked).unwrap();
            (staged.primary_file.clone(), below.to_path_buf())
        };
        for (folder, reference, kept) in [
            ("Pack", "../Pack/hero.mtl", "Pack"),
            ("Pack", r"..\Pack\hero.mtl", "Pack"),
            ("Pack", r"..\\pack\\hero.mtl", "Pack"),
            ("外层 1", "../外层 1/hero.mtl", "外层 1"),
            ("Outer/Pack", "../Pack/hero.mtl", "Pack"),
            ("Outer/Pack", "../../Outer/Pack/hero.mtl", "Outer/Pack"),
            // Neither leads to a file of the archive.
            ("Pack", "../Pack/other.mtl", ""),
            ("Pack", "../../work/hero.mtl", ""),
            ("Pack", "hero.mtl", ""),
        ] {
            let (_, below) = pack(folder, format!("mtllib {reference}\nv 0 0 0").as_bytes());
            assert_eq!(below, Path::new(kept).join("hero.fbx"), "{reference}");
        }
        // Wherever in the file the reference is.
        for at in (64 * 1024 - 24)..(64 * 1024 + 4) {
            let mut model = vec![b'#'; at];
            model.extend_from_slice(b"../Pack/hero.mtl");
            let (model, _) = pack("Pack", &model);
            assert!(model.with_file_name("../Pack/hero.mtl").is_file(), "{at}");
        }
    }

    /// Without a name, the asset is named after the model in the package,
    /// also where that name is shortened.
    #[test]
    fn a_shortened_model_keeps_its_asset_id() {
        let stem = "Knight_1".repeat(15);
        let root = tempfile::tempdir().unwrap();
        let staging_root = root.path().join("staging");
        let archive = root.path().join("pack.zip");
        make_zip(&archive, &[(&format!("{stem}.fbx"), b"model")]);
        for budget in [None, windows_budget(&staging_root)] {
            let staged = stage(&archive, &staging_root, budget);
            let arguments = SceneImportRequest {
                local_path: &staged.primary_file,
                model_name: &staged.model_name,
                format: &staged.format,
                name: None,
                animation: None,
                skeletal: None,
                animation_names: None,
                conflict_policy: None,
                textures: &BTreeMap::new(),
            }
            .to_arguments();
            assert_eq!(arguments["descriptor"]["asset_id"], stem);
        }
    }
}
