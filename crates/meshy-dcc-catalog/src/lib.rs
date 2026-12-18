//! Public Meshy DCC catalog for ecosystem discovery.
//!
//! Provides [`CatalogEntry`] (a typed YAML/JSON record), lightweight
//! [`CatalogSearchHit`] results, and two discovery functions — [`search`] and
//! [`describe`] — that can be wired up as
//! gateway MCP tools (`dcc_catalog__search` / `dcc_catalog__describe`).
//!
//! # YAML format (`meshy-dcc-catalog.yml`)
//!
//! ```yaml
//! version: "1"
//! entries:
//!   - name: "meshy-dcc-maya-skills"
//!     description: "Maya skill pack for Meshy DCC"
//!     dcc: ["maya"]
//!     url: "https://example.com/meshy-dcc-maya-skills"
//!     tags: ["skills", "maya", "official"]
//! ```

use std::collections::BTreeMap;
use std::path::Path;

use meshy_dcc_gateway_search::{SearchQuery, SearchRecord, rank_all};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod error;
pub use error::{CatalogError, CatalogValidationError};
mod validation;
pub use validation::{validate_catalog_entries, validate_entry, validate_local_catalog_entries};

// ── types ─────────────────────────────────────────────────────────────────────

/// A single entry in the public Meshy DCC catalog.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CatalogEntry {
    /// Unique package / adapter name (e.g. `"meshy-dcc-maya-skills"`).
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// DCC application(s) this entry targets (e.g. `["maya", "blender"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dcc: Vec<String>,
    /// Generic application targets for this package.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<CatalogTarget>,
    /// Canonical URL (GitHub repo, docs site, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Canonical public GitHub issues URL for machine-readable feedback routing.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "issuesUrl")]
    pub issues_url: Option<String>,
    /// Searchable tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Package version advertised by a marketplace catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Minimum meshy-dcc-core version required by this package.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "minCoreVersion"
    )]
    pub min_core_version: Option<String>,
    /// Installation metadata for CLI-driven marketplace installs.
    ///
    /// Also deserializes from `source` (marketplace.json format) so that
    /// the same `CatalogEntry` struct can ingest both catalog.yml (`install`)
    /// and marketplace.json (`source`) install metadata.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "source")]
    pub install: Option<CatalogInstall>,
    /// Portable package metadata used to display Agent Plugins and multi-skill bundles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<CatalogPackage>,
    /// Maintainer or publishing organization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintainer: Option<String>,
    /// Marketplace category used for curation and browse UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Installation availability policy declared by the marketplace publisher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<CatalogPolicy>,
    /// External runtime prerequisites declared by the package publisher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<CatalogRequirements>,
    /// Icon path or URL (e.g. `"icon.png"` for repo-relative, or an absolute URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// 16:9 showcase image or animated GIF path relative to the repository root,
    /// or an absolute URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub showcase: Option<String>,
}

/// Portable package shape advertised by a marketplace entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogPackage {
    /// Package format. `agent-plugin` follows agent-plugins.org; `skill-bundle`
    /// is the legacy Meshy DCC multi-skill layout.
    pub format: CatalogPackageFormat,
    /// Agent Skill names included in the package.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Typed installable components contained by this package.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<CatalogComponent>,
}

/// A generic marketplace target, independent from DCC adapters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct CatalogTarget {
    pub kind: CatalogTargetKind,
    pub id: String,
}

impl std::fmt::Display for CatalogTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}:{}", self.kind, self.id)
    }
}

/// Supported target namespaces.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogTargetKind {
    Dcc,
    Application,
    Game,
    Web,
}

impl std::fmt::Display for CatalogTargetKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Dcc => "dcc",
            Self::Application => "application",
            Self::Game => "game",
            Self::Web => "web",
        })
    }
}

/// Portable package formats with explicit install semantics.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogPackageFormat {
    Skill,
    SkillBundle,
    AgentPlugin,
    CuaProfile,
    Composite,
}

/// A typed package component and its safe package-relative root.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogComponent {
    pub kind: CatalogComponentKind,
    pub id: String,
    pub root: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogComponentKind {
    Skill,
    CuaProfile,
}

/// Installation policy attached to a marketplace package.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogPolicy {
    /// Whether a package may be installed by the current marketplace.
    pub installation: String,
    /// Publisher explanation for a curated version hold or installation withdrawal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// External prerequisites needed to use a marketplace package.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CatalogRequirements {
    /// Required environment variable names. Values are never stored in the catalog.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// Required executable names that must be available on PATH.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bins: Vec<String>,
    /// Required Python package or import-module names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub python: Vec<String>,
    /// Required Meshy DCC skill names supplied by another package or adapter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
}

/// Installation metadata for a marketplace catalog entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogInstall {
    /// Install source type (`git`, `zip`, `path`, `pip`, ...).
    #[serde(rename = "type")]
    pub install_type: String,
    /// Source URL or local path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Full 40-character Git commit object ID for `git` installs.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_: Option<String>,
    /// Required SHA-256 content hash for `zip` and `pip` artifact installs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Repository-relative roots that contain the skills this package is allowed to install.
    #[serde(
        default,
        rename = "skillRoots",
        alias = "skill_roots",
        skip_serializing_if = "Option::is_none"
    )]
    pub skill_roots: Option<Vec<String>>,
    /// Pip package name (required when type is `pip`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pip_package: Option<String>,
    /// Optional pip extras (e.g. `["maya", "blender"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pip_extras: Option<Vec<String>>,
    /// Python interpreter path for per-DCC installation (e.g. mayapy, hython, blender python).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "mayapy_path"
    )]
    pub python_path: Option<String>,
    /// Python entry point for running the adapter (e.g. `meshy_dcc_maya.cli:main`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_point: Option<String>,
    /// Agent-facing installation runbook, usually the adapter repo's raw install.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions_url: Option<String>,
    /// Install SOP schema version this adapter's runbook targets.
    ///
    /// Mirrors `INSTALL_SOP_SCHEMA_VERSION` from
    /// `meshy_dcc_core.deployment.install_sop`. Absent means the adapter has not
    /// reported a version yet, which keeps every pre-existing entry valid.
    ///
    /// This is a declaration by the adapter author, not a verified conformance
    /// result: nothing here checks the runbook against the schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sop_version: Option<u32>,
    /// Lowercase hex SHA-256 digest of the Install SOP schema *document*.
    ///
    /// Lets a consumer pin the exact schema bytes an adapter was authored
    /// against instead of trusting [`CatalogInstall::sop_version`] alone. It
    /// anchors the schema file's bytes only; it is not evidence that the
    /// adapter's runbook conforms to that schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sop_schema_digest: Option<String>,
    /// Optional Adobe host plugin installation metadata for debug-link installs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adobe: Option<CatalogAdobeInstall>,
    /// Host commands for `host-package` installs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<CatalogHostInstall>,
    /// Per-platform builds keyed by release platform (`macos-arm64`,
    /// `windows-x86_64`); see [`CatalogInstall::select_platform`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub platforms: BTreeMap<String, CatalogArtifact>,
    /// Other URLs serving the same bytes as `url`, tried in order when a
    /// download fails (set from the selected platform's build).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<String>,
}

/// One platform's build of a package.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogArtifact {
    pub url: String,
    pub sha256: String,
    /// Other URLs serving the same bytes, tried in order when `url` cannot be
    /// downloaded (for example the GitHub Release where the CDN is blocked).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<String>,
    /// Host commands for this platform, when they differ from the entry's
    /// (for example a `.cmd` launcher on Windows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<CatalogHostInstall>,
    /// Where the host executable usually is on this platform, as glob
    /// patterns (`~/` is the home directory). Used for `{dcc_path}` when the
    /// operator passes none; see [`CatalogHostInstall::dcc_paths`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dcc_paths: Vec<String>,
}

impl CatalogInstall {
    /// Use `platform`'s build as this install's `url` and `sha256`. An entry
    /// without `platforms` is the same everywhere and is left as it is; one
    /// that lists platforms but not this one cannot be installed here.
    pub fn select_platform(&mut self, platform: &str) -> Result<(), String> {
        if self.platforms.is_empty() {
            return Ok(());
        }
        let Some(build) = self.platforms.get(platform) else {
            let published: Vec<&str> = self.platforms.keys().map(String::as_str).collect();
            return Err(format!(
                "no build for {platform}; published for {}",
                published.join(", ")
            ));
        };
        self.url = Some(build.url.clone());
        self.sha256 = Some(build.sha256.clone());
        self.mirrors = build.mirrors.clone();
        if let Some(host) = &build.host {
            self.host = Some(host.clone());
        }
        if !build.dcc_paths.is_empty() {
            self.host.get_or_insert_with(Default::default).dcc_paths = build.dcc_paths.clone();
        }
        Ok(())
    }
}

/// Host-side commands for a `host-package` install.
///
/// Each command is an argv list run without a shell. A command's program is
/// `{dcc_path}` (the host executable the operator supplied) or, when
/// `extract` is set, `{package_dir}/<relative path>` (a file inside the
/// extracted package). Arguments may use `{dcc_path}`, `{package}` (the
/// downloaded, SHA-256 verified file) and `{package_dir}`; `project_steps`
/// may also use `{project}`. `launch` is the start-instance argv template and
/// must start with `{executable}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogHostInstall {
    /// Optional vendor software download/help page. This is distinct from the adapter homepage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software_homepage: Option<String>,
    /// Extract the package (a zip) into the Meshy DCC adapters directory and
    /// expose it as `{package_dir}`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub extract: bool,
    /// Commands that install or replace the package, run in order.
    #[serde(default)]
    pub steps: Vec<Vec<String>>,
    /// Commands run only for `install --project`, after `steps`, to set up
    /// one project (for hosts whose plugins live in the project).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_steps: Vec<Vec<String>>,
    /// Native host commands remove the previous extension before installing
    /// an archive. Extracted installers manage replacement themselves.
    /// In both cases the first command supplies rollback for a completed step.
    #[serde(default)]
    pub uninstall: Vec<Vec<String>>,
    /// start-instance argv template written to the launch plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<Vec<String>>,
    /// Paths a project must contain before start-instance binds to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_markers: Vec<String>,
    /// Where to look for the host executable when `{dcc_path}` is needed and
    /// the operator passed none; filled from the selected platform's build.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dcc_paths: Vec<String>,
}

/// Adobe host-side plugin metadata.
///
/// The CLI receives source and debug-root paths from the operator. Catalogs
/// describe adapter-owned relative paths only, so public catalogs never embed
/// a developer workstation or studio mount.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogAdobeInstall {
    /// Adobe product identifier, for example `premierepro` or `aftereffects`.
    pub product: String,
    /// Host extension family (`uxp` or `cep`).
    #[serde(rename = "extensionType", alias = "extension_type")]
    pub extension_type: String,
    /// Plugin directory name under the configured Adobe debug root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    /// Relative plugin directory under the supplied source root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_subpath: Option<String>,
    /// Optional relative manifest path used for local verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    /// Optional relative target path under the configured Adobe debug root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_subpath: Option<String>,
}

/// Top-level catalog document.
#[derive(Debug, Deserialize)]
struct CatalogDoc {
    #[allow(dead_code)]
    #[serde(default)]
    version: Option<String>,
    #[serde(default, alias = "items", alias = "skills")]
    entries: Vec<CatalogEntry>,
}

// ── loading ───────────────────────────────────────────────────────────────────

/// Load catalog entries from a YAML file on disk.
///
/// Returns an empty `Vec` if the file does not exist (so callers that embed a
/// bundled catalog path don't hard-fail when the file is absent in tests or
/// minimal installs).
pub fn load_from_file(path: impl AsRef<Path>) -> Result<Vec<CatalogEntry>, CatalogError> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(vec![]);
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| CatalogError::Io(path.display().to_string(), e))?;
    load_from_str(&text)
}

/// Load a catalog file that must exist and hold exactly one entry list.
///
/// [`load_from_file`] reads a missing file, or a document whose list key is
/// misspelled, as an empty catalog. A catalog the operator names must not
/// shrink to nothing that way, so here a missing or unreadable file, a
/// document that is not a mapping, and one without exactly one `entries`,
/// `items` or `skills` list are errors.
pub fn load_strict_from_file(path: impl AsRef<Path>) -> Result<Vec<CatalogEntry>, CatalogError> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path)
        .map_err(|e| CatalogError::Io(path.display().to_string(), e))?;
    load_strict_from_str(&text)
}

/// [`load_strict_from_file`] for text that is already read.
pub fn load_strict_from_str(text: &str) -> Result<Vec<CatalogEntry>, CatalogError> {
    const LIST_KEYS: [&str; 3] = ["entries", "items", "skills"];
    let lists: Option<Vec<bool>> = match serde_json::from_str::<serde_json::Value>(text) {
        Ok(document) => document.as_object().map(|object| {
            object
                .iter()
                .filter(|(key, _)| LIST_KEYS.contains(&key.as_str()))
                .map(|(_, value)| value.is_array())
                .collect()
        }),
        Err(_) => {
            let document: serde_yaml_ng::Value =
                serde_yaml_ng::from_str(text).map_err(|e| CatalogError::Parse(e.to_string()))?;
            untag_yaml(&document).as_mapping().map(|mapping| {
                mapping
                    .iter()
                    .filter(|(key, _)| {
                        untag_yaml(key)
                            .as_str()
                            .is_some_and(|key| LIST_KEYS.contains(&key))
                    })
                    .map(|(_, value)| untag_yaml(value).is_sequence())
                    .collect()
            })
        }
    };
    if !matches!(lists.as_deref(), Some([true])) {
        return Err(CatalogError::Invalid(
            "a catalog needs exactly one entries, items or skills list".into(),
        ));
    }
    load_from_str(text)
}

/// The value under any YAML tags (`!tag value`), which the typed parser ignores.
fn untag_yaml(mut value: &serde_yaml_ng::Value) -> &serde_yaml_ng::Value {
    while let serde_yaml_ng::Value::Tagged(tagged) = value {
        value = &tagged.value;
    }
    value
}

/// Parse catalog entries from a JSON or YAML string.
///
/// Tries JSON first (marketplace repo uses `marketplace.json`), then falls
/// back to YAML for backward compatibility with `meshy-dcc-catalog.yml`.
pub fn load_from_str(text: &str) -> Result<Vec<CatalogEntry>, CatalogError> {
    let trimmed = text.trim();
    // JSON detection: starts with `{` or `[` and doesn't start with `---`.
    let looks_like_json = trimmed.starts_with('{') || trimmed.starts_with('[');
    if looks_like_json && let Ok(doc) = serde_json::from_str::<CatalogDoc>(trimmed) {
        return Ok(doc.entries);
    }
    let doc: CatalogDoc =
        serde_yaml_ng::from_str(text).map_err(|e| CatalogError::Parse(e.to_string()))?;
    Ok(doc.entries)
}

// ── search / describe ─────────────────────────────────────────────────────────

/// A scored reference into the catalog entry slice.
///
/// Storing indices instead of full [`CatalogEntry`] clones avoids allocating
/// hundreds of entries before the caller trims to a paginated page.
#[derive(Debug, Clone, Copy)]
pub struct CatalogSearchHit {
    /// Index into the source `&[CatalogEntry]` slice.
    pub index: usize,
    /// Match quality score (higher = better match).
    pub score: u32,
}

/// Deprecated name for [`CatalogSearchHit`].
///
/// This catalog-local index reference is intentionally distinct from the
/// record-bearing `meshy_dcc_gateway_search::SearchHit` ranking result.
#[deprecated(since = "0.20.9", note = "use CatalogSearchHit")]
pub type SearchHit = CatalogSearchHit;

#[derive(Clone, Copy)]
struct CatalogSearchRecord<'a> {
    index: usize,
    entry: &'a CatalogEntry,
    search_tokens: &'a [String],
}

impl SearchRecord for CatalogSearchRecord<'_> {
    fn tool_slug(&self) -> &str {
        &self.entry.name
    }

    fn backend_tool(&self) -> &str {
        &self.entry.name
    }

    fn summary(&self) -> &str {
        &self.entry.description
    }

    fn skill_name(&self) -> Option<&str> {
        None
    }

    fn tags(&self) -> &[String] {
        &self.entry.tags
    }

    fn search_tokens(&self) -> &[String] {
        self.search_tokens
    }

    fn dcc_type(&self) -> &str {
        self.entry.dcc.first().map_or("", String::as_str)
    }

    fn instance_id(&self) -> Uuid {
        Uuid::nil()
    }

    fn loaded(&self) -> bool {
        true
    }
}

fn catalog_search_tokens(entry: &CatalogEntry) -> Vec<String> {
    let mut tokens = entry.dcc.clone();
    tokens.extend(
        entry
            .targets
            .iter()
            .flat_map(|target| [target.kind.to_string(), target.id.clone()]),
    );
    tokens.extend(entry.url.iter().cloned());
    tokens.extend(entry.version.iter().cloned());
    tokens.extend(entry.min_core_version.iter().cloned());
    tokens.extend(entry.maintainer.iter().cloned());
    tokens.extend(entry.category.iter().cloned());
    if let Some(policy) = &entry.policy {
        tokens.push(policy.installation.clone());
    }
    if let Some(requires) = &entry.requires {
        tokens.extend(requires.env.iter().cloned());
        tokens.extend(requires.bins.iter().cloned());
        tokens.extend(requires.python.iter().cloned());
        tokens.extend(requires.skills.iter().cloned());
    }
    if let Some(package) = &entry.package {
        tokens.extend(package.skills.iter().cloned());
        tokens.extend(
            package
                .components
                .iter()
                .flat_map(|component| [component.id.clone(), component.root.clone()]),
        );
    }

    if let Some(install) = &entry.install {
        tokens.push(install.install_type.clone());
        tokens.extend(install.url.iter().cloned());
        tokens.extend(install.instructions_url.iter().cloned());
        tokens.extend(install.pip_package.iter().cloned());
        if let Some(extras) = &install.pip_extras {
            tokens.extend(extras.iter().cloned());
        }
    }

    tokens
}

/// Score every matching entry and return lightweight index references.
///
/// `query` is matched case-insensitively with fuzzy, token-aware ranking across
/// `name`, `description`, `dcc`, `tags`, version/maintainer/category metadata,
/// runtime requirements, and package URLs. An empty or whitespace-only query
/// returns all entries in source order with a score of 1.
///
/// Non-empty results are already ordered by descending relevance. Callers can
/// paginate the lightweight hits before cloning entries via [`materialise_page`].
pub fn search_hits(entries: &[CatalogEntry], query: &str) -> Vec<CatalogSearchHit> {
    if query.trim().is_empty() {
        return entries
            .iter()
            .enumerate()
            .map(|(i, _)| CatalogSearchHit { index: i, score: 1 })
            .collect();
    }

    let search_tokens: Vec<Vec<String>> = entries.iter().map(catalog_search_tokens).collect();
    let records: Vec<CatalogSearchRecord<'_>> = entries
        .iter()
        .enumerate()
        .zip(&search_tokens)
        .map(|((index, entry), tokens)| CatalogSearchRecord {
            index,
            entry,
            search_tokens: tokens,
        })
        .collect();
    let ranked = rank_all(
        &records,
        &SearchQuery {
            query: query.to_owned(),
            ..Default::default()
        },
    );

    ranked
        .into_iter()
        .map(|hit| CatalogSearchHit {
            index: hit.record.index,
            score: hit.score,
        })
        .collect()
}

/// Clone entries for a sorted page of [`CatalogSearchHit`]s.
///
/// `hits` is typically the result of [`search_hits`] after sorting and
/// slicing to `offset..offset+limit`. Only the entries referenced by the
/// final window are cloned.
pub fn materialise_page(entries: &[CatalogEntry], hits: &[CatalogSearchHit]) -> Vec<CatalogEntry> {
    hits.iter().map(|h| entries[h.index].clone()).collect()
}

/// Search catalog entries (backward-compatible convenience wrapper).
///
/// Returns cloned entries for every match.  Prefer [`search_hits`] +
/// [`materialise_page`] for paginated or score-aware callers.
pub fn search(entries: &[CatalogEntry], query: &str) -> Vec<CatalogEntry> {
    let hits = search_hits(entries, query);
    materialise_page(entries, &hits)
}

/// Look up a single entry by exact name.
pub fn describe(entries: &[CatalogEntry], name: &str) -> Option<CatalogEntry> {
    entries.iter().find(|e| e.name == name).cloned()
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_YAML: &str = r#"
version: "1"
entries:
  - name: "meshy-dcc-maya-skills"
    description: "Maya skill pack for Meshy DCC"
    dcc: ["maya"]
    url: "https://example.com/meshy-dcc-maya-skills"
    tags: ["skills", "maya", "official"]
  - name: "meshy-dcc-blender-skills"
    description: "Blender skill pack for Meshy DCC"
    dcc: ["blender"]
    url: "https://example.com/meshy-dcc-blender-skills"
    tags: ["skills", "blender", "official"]
  - name: "meshy-dcc-houdini-vfx"
    description: "Houdini VFX tools"
    dcc: ["houdini"]
    tags: ["vfx", "houdini"]
"#;

    fn sample_entries() -> Vec<CatalogEntry> {
        load_from_str(SAMPLE_YAML).unwrap()
    }

    #[test]
    fn test_load_from_str() {
        let entries = sample_entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "meshy-dcc-maya-skills");
    }

    #[test]
    fn test_search_by_dcc_type() {
        let entries = sample_entries();
        let results = search(&entries, "maya");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "meshy-dcc-maya-skills");
    }

    #[test]
    fn test_search_by_tag() {
        let entries = sample_entries();
        let results = search(&entries, "official");
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_search_by_packaged_skill() {
        let mut entry = make_entry("maya-mgear", "Maya rigging bundle");
        entry.package = Some(CatalogPackage {
            format: CatalogPackageFormat::SkillBundle,
            skills: vec!["maya-mgear".into(), "mgear-import-to-scene".into()],
            components: vec![],
        });

        let results = search(&[entry], "mgear-import-to-scene");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "maya-mgear");
    }

    #[test]
    fn test_search_empty_returns_all() {
        let entries = sample_entries();
        let results = search(&entries, "");
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn test_search_case_insensitive() {
        let entries = sample_entries();
        let results = search(&entries, "MAYA");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_search_hits_scored() {
        let entries = sample_entries();
        let hits = search_hits(&entries, "maya");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].index, 0);
        assert!(hits[0].score > 0);
    }

    #[test]
    fn test_search_hits_empty_query_scores_all() {
        let entries = sample_entries();
        let hits = search_hits(&entries, "");
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().all(|h| h.score == 1));
        assert_eq!(
            hits.iter().map(|hit| hit.index).collect::<Vec<_>>(),
            [0, 1, 2]
        );

        let whitespace_hits = search_hits(&entries, "   ");
        assert_eq!(whitespace_hits.len(), 3);
        assert!(whitespace_hits.iter().all(|hit| hit.score == 1));
    }

    #[test]
    fn test_materialise_page_respects_order() {
        let entries = sample_entries();
        let mut hits = search_hits(&entries, "");
        // Reverse: houdini (idx 2), blender (idx 1), maya (idx 0)
        hits.sort_by_key(|h| std::cmp::Reverse(h.index));
        let page = materialise_page(&entries, &hits);
        assert_eq!(page[0].name, "meshy-dcc-houdini-vfx");
        assert_eq!(page[1].name, "meshy-dcc-blender-skills");
        assert_eq!(page[2].name, "meshy-dcc-maya-skills");
    }

    #[test]
    fn test_materialise_page_clones_only_window() {
        let entries = sample_entries();
        let mut hits = search_hits(&entries, "");
        hits.sort_by(|a, b| entries[a.index].name.cmp(&entries[b.index].name));
        // YAML order: maya(0), blender(1), houdini(2)
        // Sorted alphabetically: blender(1), houdini(2), maya(0)
        let page_hits = &hits[0..2];
        let page = materialise_page(&entries, page_hits);
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].name, "meshy-dcc-blender-skills");
        assert_eq!(page[1].name, "meshy-dcc-houdini-vfx");
    }

    #[test]
    fn test_search_backward_compat() {
        let entries = sample_entries();
        let results = search(&entries, "blender");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "meshy-dcc-blender-skills");
    }

    #[test]
    fn test_search_hits_score_multiple_fields() {
        // An entry where "maya" appears in name, description, dcc, AND tags
        let entries = vec![CatalogEntry {
            name: "maya-toolkit".into(),
            description: "Advanced Maya pipeline tools".into(),
            dcc: vec!["maya".into()],
            targets: vec![],
            url: None,
            issues_url: None,
            tags: vec!["maya".into(), "official".into()],
            version: None,
            min_core_version: None,
            install: None,
            package: None,
            maintainer: None,
            category: None,
            policy: None,
            requires: None,
            icon: None,
            showcase: None,
        }];
        let hits = search_hits(&entries, "maya");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].score > 0);
    }

    #[test]
    fn test_search_hits_matches_natural_multiword_query_across_fields() {
        let mut entry = make_entry(
            "skin-weight-painter",
            "Paint smooth character deformation weights",
        );
        entry.dcc = vec!["maya".into()];
        entry.tags = vec!["rigging".into()];

        let hits = search_hits(&[entry], "maya rigging");

        assert_eq!(hits.len(), 1);
        assert!(hits[0].score > 0);
    }

    #[test]
    fn test_search_hits_tolerates_spelling_error() {
        let mut entry = make_entry("character-rigging", "Build production character rigs");
        entry.tags = vec!["rigging".into()];

        let hits = search_hits(&[entry], "riggng");

        assert_eq!(hits.len(), 1);
        assert!(hits[0].score > 0);
    }

    #[test]
    fn test_describe_not_found() {
        let entries = sample_entries();
        assert!(describe(&entries, "does-not-exist").is_none());
    }

    #[test]
    fn test_load_from_file_missing() {
        let entries = load_from_file("/nonexistent/path/catalog.yml").unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn test_load_from_file_exists() {
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(SAMPLE_YAML.as_bytes()).unwrap();
        let entries = load_from_file(f.path()).unwrap();
        assert_eq!(entries.len(), 3);
    }

    #[test]
    fn test_load_marketplace_json_with_install_metadata() {
        let json = r#"
{
  "version": "1",
  "entries": [{
    "name": "dcc-asset-hunyuan-download",
    "description": "Search and download Hunyuan 3D models",
    "dcc": ["maya", "blender"],
    "tags": ["asset", "hunyuan", "download"],
    "version": "0.1.0",
    "min_core_version": "0.17.0",
    "maintainer": "meshy-dcc",
    "install": {
      "type": "git",
      "url": "https://github.com/meshy-dev/dcc-asset-hunyuan-download",
      "ref": "v0.1.0"
    }
  }]
}
"#;

        let entries = load_from_str(json).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].version.as_deref(), Some("0.1.0"));
        let install = entries[0].install.as_ref().unwrap();
        assert_eq!(install.install_type, "git");
        assert_eq!(install.ref_.as_deref(), Some("v0.1.0"));
    }

    #[test]
    fn marketplace_v1_aliases_preserve_curation_and_runtime_metadata() {
        let json = r#"
{
  "name": "meshy-dcc-official",
  "version": "1.0.0",
  "skills": [{
    "name": "maya-rig-tools",
    "description": "Rigging tools for Maya",
    "dcc": ["maya"],
    "tags": ["rigging", "domain"],
    "version": "1.2.3",
    "minCoreVersion": "0.19.0",
    "category": "Skills",
    "maintainer": "meshy-dcc",
    "source": {
      "type": "git",
      "url": "https://github.com/meshy-dev/maya-rig-tools",
      "ref": "0123456789012345678901234567890123456789",
      "skillRoots": ["skill/maya-rig-tools"]
    },
    "package": {
      "format": "agent-plugin",
      "skills": ["maya-rig-tools", "rig-review"]
    },
    "policy": { "installation": "available" },
    "requires": {
      "env": ["RIG_TOKEN"],
      "bins": ["rigctl"],
      "python": ["MaterialX"],
      "skills": ["maya-rigging"]
    }
  }]
}
"#;

        let entries = load_from_str(json).unwrap();
        let entry = entries.first().unwrap();
        assert_eq!(entry.min_core_version.as_deref(), Some("0.19.0"));
        assert_eq!(entry.category.as_deref(), Some("Skills"));
        assert_eq!(
            entry
                .package
                .as_ref()
                .map(|package| package.skills.as_slice()),
            Some(["maya-rig-tools".to_string(), "rig-review".to_string()].as_slice())
        );
        assert_eq!(
            entry
                .policy
                .as_ref()
                .map(|policy| policy.installation.as_str()),
            Some("available")
        );
        assert_eq!(
            entry
                .requires
                .as_ref()
                .map(|requires| requires.env.as_slice()),
            Some(["RIG_TOKEN".to_string()].as_slice())
        );
        assert_eq!(
            entry
                .requires
                .as_ref()
                .map(|requires| requires.python.as_slice()),
            Some(["MaterialX".to_string()].as_slice())
        );
        assert_eq!(
            entry
                .requires
                .as_ref()
                .map(|requires| requires.skills.as_slice()),
            Some(["maya-rigging".to_string()].as_slice())
        );
        assert_eq!(
            entry
                .install
                .as_ref()
                .and_then(|install| install.ref_.as_deref()),
            Some("0123456789012345678901234567890123456789")
        );
        assert_eq!(
            entry
                .install
                .as_ref()
                .and_then(|install| install.skill_roots.as_deref()),
            Some(["skill/maya-rig-tools".to_string()].as_slice())
        );
        assert!(validate_entry(entry).is_ok());
    }

    // -- schema validation tests ------------------------------------------------

    fn make_entry(name: &str, description: &str) -> CatalogEntry {
        CatalogEntry {
            name: name.into(),
            description: description.into(),
            dcc: vec![],
            targets: vec![],
            url: None,
            issues_url: None,
            tags: vec![],
            version: None,
            min_core_version: None,
            install: None,
            package: None,
            maintainer: None,
            category: None,
            policy: None,
            requires: None,
            icon: None,
            showcase: None,
        }
    }

    #[test]
    fn test_validate_entry_minimal_valid() {
        let entry = make_entry("my-skill", "A useful skill");
        assert!(validate_entry(&entry).is_ok());
    }

    #[test]
    fn test_validate_entry_rejects_single_skill_bundle() {
        let mut entry = make_entry("my-bundle", "A bundle");
        entry.package = Some(CatalogPackage {
            format: CatalogPackageFormat::SkillBundle,
            skills: vec!["only-one".into()],
            components: vec![],
        });
        assert!(validate_entry(&entry).is_err());
    }

    #[test]
    fn test_validate_entry_empty_name_fails() {
        let entry = make_entry("", "A useful skill");
        let err = validate_entry(&entry).unwrap_err();
        assert!(
            matches!(err, CatalogValidationError::ValidationFailed { .. }),
            "expected ValidationFailed, got {err}"
        );
    }

    #[test]
    fn test_validate_entry_empty_description_fails() {
        let entry = make_entry("my-skill", "");
        let err = validate_entry(&entry).unwrap_err();
        assert!(
            matches!(err, CatalogValidationError::ValidationFailed { .. }),
            "expected ValidationFailed, got {err}"
        );
    }

    #[test]
    fn test_validate_entry_with_full_install_metadata_passes() {
        let entry = CatalogEntry {
            name: "zip-skill".into(),
            description: "A zip-installed skill".into(),
            dcc: vec!["maya".into()],
            targets: vec![],
            url: Some("https://example.com/skill".into()),
            issues_url: None,
            tags: vec!["test".into()],
            version: Some("0.1.0".into()),
            min_core_version: Some("0.17.0".into()),
            package: None,
            maintainer: Some("meshy-dcc".into()),
            category: None,
            policy: None,
            requires: None,
            install: Some(CatalogInstall {
                install_type: "zip".into(),
                url: Some("https://example.com/skill.zip".into()),
                ref_: Some("v0.1.0".into()),
                sha256: Some("a".repeat(64)),
                skill_roots: None,
                pip_package: None,
                pip_extras: None,
                python_path: None,
                entry_point: None,
                instructions_url: Some("https://example.com/install.md".into()),
                adobe: None,
                host: None,
                sop_version: None,
                sop_schema_digest: None,
                platforms: Default::default(),
                mirrors: Default::default(),
            }),
            icon: None,
            showcase: None,
        };
        assert!(validate_entry(&entry).is_ok());
    }

    #[test]
    fn test_validate_entry_requires_immutable_git_commit() {
        let mut entry = make_entry("git-skill", "A Git-installed skill");
        entry.install = Some(CatalogInstall {
            install_type: "git".into(),
            url: Some("https://github.com/meshy-dev/example".into()),
            ref_: Some("main".into()),
            sha256: None,
            skill_roots: None,
            pip_package: None,
            pip_extras: None,
            python_path: None,
            entry_point: None,
            instructions_url: None,
            adobe: None,
            host: None,
            sop_version: None,
            sop_schema_digest: None,
            platforms: Default::default(),
            mirrors: Default::default(),
        });

        assert!(validate_entry(&entry).is_err());
        entry.install.as_mut().unwrap().ref_ = Some("a".repeat(40));
        assert!(validate_entry(&entry).is_ok());
    }

    #[test]
    fn test_validate_entry_requires_well_formed_zip_sha256() {
        let mut entry = make_entry("zip-skill", "A ZIP-installed skill");
        entry.install = Some(CatalogInstall {
            install_type: "zip".into(),
            url: Some("https://example.com/skill.zip".into()),
            ref_: None,
            sha256: None,
            skill_roots: None,
            pip_package: None,
            pip_extras: None,
            python_path: None,
            entry_point: None,
            instructions_url: None,
            adobe: None,
            host: None,
            sop_version: None,
            sop_schema_digest: None,
            platforms: Default::default(),
            mirrors: Default::default(),
        });

        assert!(validate_entry(&entry).is_err());
        entry.install.as_mut().unwrap().sha256 = Some("abc123".into());
        assert!(validate_entry(&entry).is_err());
        entry.install.as_mut().unwrap().sha256 = Some(format!("sha256:{}", "A".repeat(64)));
        assert!(validate_entry(&entry).is_ok());
    }

    #[test]
    fn test_validate_entry_with_pip_install_passes() {
        let entry = CatalogEntry {
            name: "pip-skill".into(),
            description: "A pip-installed skill".into(),
            dcc: vec!["maya".into()],
            targets: vec![],
            url: Some("https://pypi.org/project/meshy-dcc-maya".into()),
            issues_url: None,
            tags: vec!["pip".into(), "maya".into()],
            version: Some("0.3.0".into()),
            min_core_version: Some("0.18.0".into()),
            package: None,
            maintainer: Some("meshy-dcc".into()),
            category: None,
            policy: None,
            requires: None,
            install: Some(CatalogInstall {
                install_type: "pip".into(),
                url: Some("https://files.pythonhosted.org/packages/example/meshy_dcc_maya-0.3.0-py3-none-any.whl".into()),
                ref_: None,
                sha256: Some("a".repeat(64)),
                skill_roots: None,
                pip_package: Some("meshy-dcc-maya".into()),
                pip_extras: Some(vec!["maya".into()]),
                python_path: Some("/usr/autodesk/maya2026/bin/mayapy".into()),
                entry_point: Some("meshy_dcc_maya.cli:main".into()),
                instructions_url: None,
                adobe: None,
                host: None,
                sop_version: None,
                sop_schema_digest: None,
                platforms: Default::default(),
                mirrors: Default::default(),
            }),
            icon: None,
            showcase: None,
        };
        assert!(validate_entry(&entry).is_ok());
    }

    #[test]
    fn test_load_marketplace_json_with_pip_install() {
        let json = r#"
{
  "version": "1",
  "entries": [{
    "name": "meshy-dcc-maya-pip",
    "description": "Maya adapter installed via pip",
    "dcc": ["maya"],
    "tags": ["adapter", "maya", "pip"],
    "version": "0.3.0",
    "min_core_version": "0.18.0",
    "maintainer": "meshy-dcc",
    "install": {
      "type": "pip",
      "pip_package": "meshy-dcc-maya",
      "pip_extras": ["maya"],
      "mayapy_path": "/usr/autodesk/maya2026/bin/mayapy",
      "entry_point": "meshy_dcc_maya.cli:main",
      "instructions_url": "https://raw.githubusercontent.com/meshy-dev/meshy-dcc-maya/main/install.md"
    }
  }]
}
"#;
        let entries = load_from_str(json).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].version.as_deref(), Some("0.3.0"));
        let install = entries[0].install.as_ref().unwrap();
        assert_eq!(install.install_type, "pip");
        assert_eq!(install.pip_package.as_deref(), Some("meshy-dcc-maya"));
        assert_eq!(
            install.pip_extras.as_deref(),
            Some(vec!["maya".to_string()].as_slice())
        );
        assert_eq!(
            install.python_path.as_deref(),
            Some("/usr/autodesk/maya2026/bin/mayapy")
        );
        assert_eq!(
            install.entry_point.as_deref(),
            Some("meshy_dcc_maya.cli:main")
        );
        assert_eq!(
            install.instructions_url.as_deref(),
            Some("https://raw.githubusercontent.com/meshy-dev/meshy-dcc-maya/main/install.md")
        );
    }

    /// The digest of the Install SOP schema document (`adapter-install-sop-v1`),
    /// matching `INSTALL_SOP_SCHEMA_VERSION = 1` in
    /// `meshy_dcc_core.deployment.install_sop`.
    const SOP_V1_DIGEST: &str = "78271120374b0e23e47097de168d99a025671d913454884d28cf650bbc10a10f";

    #[test]
    fn test_validate_entry_requires_pinned_pip_artifact() {
        let mut entry = CatalogEntry {
            name: "minimal-pip".into(),
            description: "A minimal pip-installed adapter".into(),
            dcc: vec![],
            targets: vec![],
            url: None,
            issues_url: None,
            tags: vec![],
            version: None,
            min_core_version: None,
            package: None,
            maintainer: None,
            category: None,
            policy: None,
            requires: None,
            install: Some(CatalogInstall {
                install_type: "pip".into(),
                url: None,
                ref_: None,
                sha256: None,
                skill_roots: None,
                pip_package: Some("meshy-dcc-core".into()),
                pip_extras: None,
                python_path: None,
                entry_point: None,
                instructions_url: None,
                adobe: None,
                host: None,
                sop_version: None,
                sop_schema_digest: None,
                platforms: Default::default(),
                mirrors: Default::default(),
            }),
            icon: None,
            showcase: None,
        };
        assert!(validate_entry(&entry).is_err());
        let install = entry.install.as_mut().unwrap();
        install.url = Some(
            "https://files.pythonhosted.org/packages/example/meshy_dcc_core-0.20.8-py3-none-any.whl"
                .into(),
        );
        install.sha256 = Some("a".repeat(64));
        entry.version = Some("0.20.8".into());
        assert!(validate_entry(&entry).is_ok());
        entry.version = Some("0.20.9".into());
        assert!(validate_entry(&entry).is_err());
        entry.version = Some("0.20.8".into());
        entry.install.as_mut().unwrap().pip_package = Some("bad package".into());
        assert!(validate_entry(&entry).is_err());
    }

    #[test]
    fn test_validate_entry_with_icon_passes() {
        let entry = CatalogEntry {
            name: "icon-skill".into(),
            description: "A skill with an icon".into(),
            dcc: vec![],
            targets: vec![],
            url: None,
            issues_url: None,
            tags: vec![],
            version: None,
            min_core_version: None,
            install: None,
            package: None,
            maintainer: None,
            category: None,
            policy: None,
            requires: None,
            icon: Some("icon.png".into()),
            showcase: None,
        };
        assert!(validate_entry(&entry).is_ok());
    }

    #[test]
    fn test_load_and_validate_entry_with_showcase_passes() {
        let entries = load_from_str(
            r#"{
              "skills": [{
                "name": "showcase-skill",
                "description": "A skill with a marketplace cover",
                "showcase": "https://raw.githubusercontent.com/meshy-dev/example/0123456789012345678901234567890123456789/docs/images/showcase.webp"
              }]
            }"#,
        )
        .unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].showcase.as_deref(),
            Some(
                "https://raw.githubusercontent.com/meshy-dev/example/0123456789012345678901234567890123456789/docs/images/showcase.webp"
            )
        );
        assert!(validate_entry(&entries[0]).is_ok());
    }

    #[test]
    fn test_load_and_validate_entry_with_repo_relative_gif_showcase_passes() {
        let entries = load_from_str(
            r#"{
              "entries": [{
                "name": "animated-showcase-skill",
                "description": "A skill with an animated marketplace cover",
                "showcase": "docs/showcase/procedural-demo.gif"
              }]
            }"#,
        )
        .unwrap();

        assert_eq!(
            entries[0].showcase.as_deref(),
            Some("docs/showcase/procedural-demo.gif")
        );
        assert!(validate_entry(&entries[0]).is_ok());
    }

    #[test]
    fn test_validate_catalog_entries_all_valid() {
        let entries = vec![
            make_entry("skill-a", "First skill"),
            make_entry("skill-b", "Second skill"),
        ];
        assert!(validate_catalog_entries(&entries).is_ok());
    }

    #[test]
    fn test_validate_catalog_entries_mixed() {
        let entries = vec![
            make_entry("valid-skill", "A valid skill"),
            make_entry("", "Missing name"),
            make_entry("valid-2", ""),
        ];
        let err = validate_catalog_entries(&entries).unwrap_err();
        match err {
            CatalogValidationError::MultipleFailures { count, failures } => {
                assert_eq!(count, 2);
                assert_eq!(failures.len(), 2);
            }
            other => panic!("expected MultipleFailures, got {other}"),
        }
    }

    #[test]
    fn test_validate_entry_rejects_non_github_issue_tracker() {
        let mut entry = make_entry("skill-a", "First skill");
        entry.issues_url = Some("https://example.com/issues".to_string());

        assert!(validate_entry(&entry).is_err());
    }

    #[test]
    fn bundled_pip_adapters_bind_published_wheels_and_entry_points() {
        let entries = load_from_str(include_str!(
            "../../../tests/fixtures/pip-adapter-catalog.yml"
        ))
        .unwrap();
        validate_catalog_entries(&entries).unwrap();

        let pip_entries = entries
            .iter()
            .filter(|entry| {
                entry
                    .install
                    .as_ref()
                    .is_some_and(|install| install.install_type == "pip")
            })
            .collect::<Vec<_>>();
        assert_eq!(pip_entries.len(), 34);
        assert!(pip_entries.iter().all(|entry| {
            let install = entry.install.as_ref().unwrap();
            install
                .url
                .as_deref()
                .is_some_and(|url| url.ends_with(".whl"))
                && install.sha256.as_deref().is_some_and(|sha| sha.len() == 64)
        }));

        for (name, dcc, entry_point) in [
            (
                "meshy-dcc-aftereffects",
                "aftereffects",
                "meshy_dcc_aftereffects.cli:main",
            ),
            (
                "meshy-dcc-illustrator",
                "illustrator",
                "meshy_dcc_illustrator.cli:main",
            ),
            ("meshy-dcc-comfyui", "comfyui", "meshy_dcc_comfyui.cli:main"),
            ("meshy-dcc-obs", "obs", "meshy_dcc_obs:ObsMcpServer"),
            (
                "meshy-dcc-touchdesigner",
                "touchdesigner",
                "meshy_dcc_touchdesigner:TouchDesignerMcpServer",
            ),
            (
                "meshy-dcc-shogun",
                "shogun",
                "meshy_dcc_shogun:ShogunMcpServer",
            ),
            (
                "meshy-dcc-liquigen",
                "liquigen",
                "meshy_dcc_liquigen.server:main",
            ),
            ("meshy-dcc-krita", "krita", "meshy_dcc_krita.server:main"),
            ("meshy-dcc-gimp", "gimp", "meshy_dcc_gimp.server:main"),
            (
                "meshy-dcc-kdenlive",
                "kdenlive",
                "meshy_dcc_kdenlive.cli:main",
            ),
        ] {
            let entry = entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("bundled catalog is missing {name}"));
            assert!(entry.dcc.iter().any(|candidate| candidate == dcc));

            let install = entry
                .install
                .as_ref()
                .unwrap_or_else(|| panic!("{name} is missing install metadata"));
            assert_eq!(install.pip_package.as_deref(), Some(name));
            assert_eq!(install.entry_point.as_deref(), Some(entry_point));
        }

        let kdenlive_install = entries
            .iter()
            .find(|entry| entry.name == "meshy-dcc-kdenlive")
            .and_then(|entry| entry.install.as_ref())
            .expect("meshy-dcc-kdenlive must publish install metadata");
        assert_eq!(
            kdenlive_install.instructions_url.as_deref(),
            Some(concat!(
                "https://raw.githubusercontent.com/meshy-dev/meshy-dcc-kdenlive/",
                "b73753fda1d492b57e1805930f9c60a4b46d3510/install.md"
            ))
        );

        // Entries that adopted the Install SOP fields report them verbatim.
        for name in ["meshy-dcc-kdenlive", "meshy-dcc-maya"] {
            let install = entries
                .iter()
                .find(|entry| entry.name == name)
                .and_then(|entry| entry.install.as_ref())
                .unwrap_or_else(|| panic!("{name} must publish install metadata"));
            assert_eq!(
                install.sop_version,
                Some(1),
                "{name} must report Install SOP schema version 1"
            );
            assert_eq!(
                install.sop_schema_digest.as_deref(),
                Some(SOP_V1_DIGEST),
                "{name} must pin the Install SOP schema digest"
            );
            assert!(
                validate_entry(entries.iter().find(|entry| entry.name == name).unwrap()).is_ok(),
                "{name} must validate with Install SOP metadata"
            );
        }

        // Entries that did not adopt the fields keep working unchanged.
        let legacy = entries
            .iter()
            .filter(|entry| {
                entry
                    .install
                    .as_ref()
                    .is_some_and(|install| install.sop_version.is_none())
            })
            .count();
        assert!(
            legacy > 0,
            "the bundled catalog must keep entries that omit sop_version"
        );

        for name in [
            "meshy-dcc-tiled",
            "meshy-dcc-material-maker",
            "meshy-dcc-wwise",
        ] {
            let entry = entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("bundled catalog is missing {name}"));
            assert!(
                entry.install.is_none(),
                "{name} must not advertise automatic installation before an artifact is published"
            );
        }
    }

    #[test]
    fn strict_loading_refuses_what_lenient_loading_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.yml");
        assert!(load_from_file(&missing).unwrap().is_empty());
        assert!(matches!(
            load_strict_from_file(&missing),
            Err(CatalogError::Io(_, _))
        ));
        for text in [
            "{}",
            r#"{"version": "1"}"#,
            r#"{"version": "1", "entires": [{"name": "a", "description": "b"}]}"#,
            r#"{"entries": null}"#,
            r#"{"entries": {"name": "a", "description": "b"}}"#,
            r#"["1", [{"name": "a", "description": "b"}]]"#,
            "version: \"1\"\n",
            "version: \"1\"\nentires:\n  - name: a\n    description: b\n",
            "entries:\n",
            "- name: a\n  description: b\n",
        ] {
            assert!(
                matches!(load_strict_from_str(text), Err(CatalogError::Invalid(_))),
                "{text}"
            );
        }
        for text in [
            r#"{"entries": [{"name": "a", "description": "b"}], "items": []}"#,
            "entries: []\nskills:\n  - name: a\n    description: b\n",
            "items: []\nentries: []\n",
        ] {
            assert!(load_strict_from_str(text).is_err(), "{text}");
        }
    }

    #[test]
    fn strict_loading_reads_what_lenient_loading_reads() {
        for text in [
            SAMPLE_YAML,
            r#"{"entries": []}"#,
            r#"{"name": "x", "$schema": "s", "items": [{"name": "a", "description": "b"}]}"#,
            "skills:\n  - name: a\n    description: b\nmetadata:\n  42: kept\n",
            "!catalog\nentries: !list\n  - name: a\n    description: b\n",
            include_str!("../../../meshy-dcc-catalog.yml"),
        ] {
            assert_eq!(
                load_strict_from_str(text).unwrap(),
                load_from_str(text).unwrap(),
                "{text}"
            );
        }
    }
}
