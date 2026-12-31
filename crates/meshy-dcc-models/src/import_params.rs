//! The rules for import parameters (DCC type, format, name, conflict policy,
//! import ticket and request or task IDs), how a connector's `scene_import` declaration is
//! read, and the request its declared tool takes.
//!
//! The gateway's import routes, its pending-import queue and the CLI's
//! `meshy-dcc://import` link parser check the same parameters; each keeps its
//! own error codes and messages and applies the rules from here.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Longest accepted DCC type identifier.
pub const MAX_IDENTIFIER_LEN: usize = 64;

/// Longest accepted asset format (file extension).
pub const MAX_FORMAT_LEN: usize = 16;

/// Longest accepted display name, request ID or task ID.
pub const MAX_TEXT_LEN: usize = 128;

/// What a host does when a project is already open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    Ask,
    CloseAndNew,
    ImportResource,
}

/// Every accepted conflict policy, in its wire spelling.
pub const ALLOWED_CONFLICT_POLICIES: &[&str] = &["ask", "close_and_new", "import_resource"];

impl ConflictPolicy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::CloseAndNew => "close_and_new",
            Self::ImportResource => "import_resource",
        }
    }

    /// Parse a policy, ignoring case and surrounding whitespace.
    #[must_use]
    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "close_and_new" => Some(Self::CloseAndNew),
            "import_resource" => Some(Self::ImportResource),
            _ => None,
        }
    }
}

/// A letter or digit, then letters, digits, `_` or `-`, at most `max_len` bytes.
#[must_use]
pub fn is_identifier(value: &str, max_len: usize) -> bool {
    value.len() <= max_len
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Letters, digits, `_` or `-` only, at most `max_len` bytes; may be empty.
#[must_use]
pub fn is_slug_chars(value: &str, max_len: usize) -> bool {
    value.len() <= max_len
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A non-empty alphanumeric file extension of at most [`MAX_FORMAT_LEN`] bytes.
#[must_use]
pub fn is_format(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_FORMAT_LEN
        && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Whether `raw` has the import ticket format `^mdt_[A-Za-z0-9_-]{43}$`.
#[must_use]
pub fn is_import_ticket(raw: &str) -> bool {
    raw.len() == 47
        && raw.starts_with("mdt_")
        && raw[4..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// At most [`MAX_TEXT_LEN`] bytes and no control characters.
#[must_use]
pub fn is_printable_text(value: &str) -> bool {
    value.len() <= MAX_TEXT_LEN && !value.chars().any(char::is_control)
}

/// A display name that cannot be read as a path: at most [`MAX_TEXT_LEN`]
/// bytes, without `/`, `\`, `..` or NUL. Expects the trimmed name.
#[must_use]
pub fn is_safe_name(value: &str) -> bool {
    value.len() <= MAX_TEXT_LEN
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains("..")
        && !value.contains('\0')
}

/// The names of a model file's animations. Users may have chosen them, so
/// `Debug` shows only how many there are.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AnimationNames(pub Vec<String>);

impl fmt::Debug for AnimationNames {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{} names]", self.0.len())
    }
}

/// What a model file holds, as far as Meshy said.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileContents {
    /// Whether it carries animation.
    pub animation: Option<bool>,
    /// Whether it holds a mesh skinned to a skeleton.
    pub skeletal: Option<bool>,
    /// The names of its animations: empty when it has none, `None` when they
    /// are not known.
    pub animation_names: Option<AnimationNames>,
}

/// JSON from a connector, which may hold names the user chose (nodes,
/// animations): it reads and serializes as the value, and `Debug` shows
/// nothing of it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PrivateValue(Value);

impl fmt::Debug for PrivateValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl From<Value> for PrivateValue {
    fn from(value: Value) -> Self {
        Self(value)
    }
}

impl Deref for PrivateValue {
    type Target = Value;

    fn deref(&self) -> &Value {
        &self.0
    }
}

/// Newest `scene_import` declaration version this core reads.
pub const SCENE_IMPORT_VERSION: u64 = 1;

/// Largest asset a declaration may accept, in megabytes, and the default.
pub const MAX_IMPORT_FILE_SIZE_MB: u64 = 1024;

/// A connector's valid `capabilities.scene_import` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneImport {
    /// Skill loaded before the import tool is called.
    pub skill: String,
    /// Backend tool name, without an instance prefix.
    pub tool: String,
    /// Lowercase formats in the connector's order of preference.
    pub formats: Vec<String>,
    pub accepts_animation: bool,
    /// Whether every animation of a file is imported; `None` when the
    /// connector does not say.
    pub accepts_multiple_animations: Option<bool>,
    pub max_file_size_mb: u64,
    pub supports_project_open_options: bool,
}

/// Why a registry row does not declare a usable scene import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneImportRefusal {
    /// No `scene_import` key: an older connector.
    Missing,
    /// `scene_import: false`: the host does not import models.
    NotSupported,
    /// The declaration is malformed.
    Invalid,
    /// The declaration's version is newer than [`SCENE_IMPORT_VERSION`].
    NewerVersion,
}

/// The `scene_import` value in a row's `capabilities` extra, if any.
#[must_use]
pub fn scene_import_value(capabilities: Option<&Value>) -> Option<&Value> {
    capabilities?.as_object()?.get("scene_import")
}

/// How long after registering a connector may still be about to declare:
/// it writes `scene_import` on a heartbeat (every 5 seconds) after it
/// starts, so two heartbeats.
pub const DECLARATION_GRACE: Duration = Duration::from_secs(10);

/// Whether a connector that registered at `registered_at` may still declare
/// `scene_import`, so that a missing declaration does not mean an old one.
#[must_use]
pub fn in_declaration_grace(registered_at: SystemTime, now: SystemTime) -> bool {
    now.duration_since(registered_at)
        .map_or(true, |age| age < DECLARATION_GRACE)
}

/// Read a `scene_import` declaration. Formats are trimmed, lowercased and
/// deduplicated in order; each is 1..=16 letters or digits and not `zip`.
/// Unknown keys are ignored.
///
/// # Errors
///
/// What makes the declaration unusable.
pub fn parse_scene_import(value: Option<&Value>) -> Result<SceneImport, SceneImportRefusal> {
    let value = value.ok_or(SceneImportRefusal::Missing)?;
    if value == &Value::Bool(false) {
        return Err(SceneImportRefusal::NotSupported);
    }
    let object = value.as_object().ok_or(SceneImportRefusal::Invalid)?;
    if let Some(version) = object.get("version") {
        match version.as_u64() {
            Some(v) if v > SCENE_IMPORT_VERSION => return Err(SceneImportRefusal::NewerVersion),
            Some(v) if v >= 1 => {}
            _ => return Err(SceneImportRefusal::Invalid),
        }
    }
    scene_import_v1(object).ok_or(SceneImportRefusal::Invalid)
}

fn scene_import_v1(object: &Map<String, Value>) -> Option<SceneImport> {
    let text = |key: &str| {
        object
            .get(key)?
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let flag = |key: &str| match object.get(key) {
        None => Some(false),
        Some(value) => value.as_bool(),
    };
    let skill = text("skill")?;
    let tool = text("tool")?;
    let mut formats: Vec<String> = Vec::new();
    for item in object.get("formats")?.as_array()? {
        let format = item.as_str()?.trim().to_ascii_lowercase();
        if !is_format(&format) || format == "zip" {
            return None;
        }
        if !formats.contains(&format) {
            formats.push(format);
        }
    }
    if formats.is_empty() {
        return None;
    }
    let max_file_size_mb = match object.get("max_file_size_mb") {
        None => MAX_IMPORT_FILE_SIZE_MB,
        Some(value) => value
            .as_u64()
            .filter(|mb| *mb > 0)?
            .min(MAX_IMPORT_FILE_SIZE_MB),
    };
    Some(SceneImport {
        skill,
        tool,
        formats,
        accepts_animation: flag("accepts_animation")?,
        accepts_multiple_animations: match object.get("accepts_multiple_animations") {
            None => None,
            Some(value) => Some(value.as_bool()?),
        },
        max_file_size_mb,
        supports_project_open_options: flag("supports_project_open_options")?,
    })
}

/// The spelling of a local path handed to a host application.
///
/// On Windows `std::fs::canonicalize` returns extended-length paths such as
/// `\\?\C:\Assets\model.obj`, and some hosts mangle that prefix when they
/// resolve files the model references. A path with an exact plain spelling is
/// therefore delivered without the prefix. A path that has none (too long, a
/// reserved device name, a trailing dot or space, a UNC share or a device
/// path) is delivered unchanged, so it is still checked by the same rules.
/// Other platforms deliver every path unchanged.
///
/// Only the delivered argument changes: callers keep the canonical path for
/// their own checks, receipts and cleanup.
#[must_use]
pub fn host_delivery_path(path: &Path) -> &Path {
    #[cfg(windows)]
    {
        dunce::simplified(path)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// One file to import, as a `meshy_dcc_core.asset_import` v1
/// `ImportToSceneRequest` for a connector's declared tool.
#[derive(Debug, Clone, Copy)]
pub struct SceneImportRequest<'a> {
    pub local_path: &'a Path,
    /// The model's file name, which `local_path` may have shortened.
    pub model_name: &'a str,
    pub format: &'a str,
    /// Display name; the stem of `model_name` names the asset otherwise.
    pub name: Option<&'a str>,
    /// Set only for a connector that accepts animation.
    pub animation: Option<bool>,
    /// Whether the file holds a mesh skinned to a skeleton, when known.
    pub skeletal: Option<bool>,
    /// The names of the file's animations, when known. Set only for a
    /// connector that accepts animation.
    pub animation_names: Option<&'a AnimationNames>,
    /// Set only for a connector that supports project open options.
    pub conflict_policy: Option<&'a str>,
    /// Texture files by channel.
    pub textures: &'a BTreeMap<String, PathBuf>,
}

impl SceneImportRequest<'_> {
    /// The tool arguments. Host hints go in `extra`; there are no other
    /// top-level keys.
    #[must_use]
    pub fn to_arguments(&self) -> Value {
        let asset_id = self.name.map_or_else(
            || {
                Path::new(self.model_name)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .filter(|stem| !stem.is_empty())
                    .unwrap_or("asset")
                    .to_string()
            },
            str::to_string,
        );
        let mut descriptor_extra = Map::new();
        if let Some(name) = self.name {
            descriptor_extra.insert("display_name".into(), Value::String(name.to_string()));
        }
        if !self.textures.is_empty() {
            let channels: Map<String, Value> = self
                .textures
                .iter()
                .map(|(channel, path)| {
                    (
                        channel.clone(),
                        Value::String(host_delivery_path(path).to_string_lossy().into_owned()),
                    )
                })
                .collect();
            descriptor_extra.insert("textures".into(), Value::Object(channels));
        }
        let mut extra = Map::new();
        if let Some(animation) = self.animation {
            extra.insert("animation".into(), Value::Bool(animation));
        }
        if let Some(skeletal) = self.skeletal {
            extra.insert("skeletal".into(), Value::Bool(skeletal));
        }
        if let Some(names) = self.animation_names {
            extra.insert("animation_names".into(), json!(names));
        }
        if let Some(policy) = self.conflict_policy {
            extra.insert("conflict_policy".into(), Value::String(policy.to_string()));
        }
        json!({
            "descriptor": {
                "asset_id": asset_id,
                "variants": [{
                    "local_path": host_delivery_path(self.local_path).to_string_lossy(),
                    "format": self.format,
                    "preferred": true,
                }],
                "extra": descriptor_extra,
            },
            "material_mode": "as_authored",
            "extra": extra,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_start_with_a_letter_or_digit() {
        assert!(is_identifier("blender", MAX_IDENTIFIER_LEN));
        assert!(is_identifier("substance3d-painter", MAX_IDENTIFIER_LEN));
        assert!(is_identifier("3ds_max", MAX_IDENTIFIER_LEN));
        for bad in ["", "-blender", "_x", "Bad Type!", "a/b", &"a".repeat(65)] {
            assert!(!is_identifier(bad, MAX_IDENTIFIER_LEN), "{bad}");
        }
        assert!(is_slug_chars("-x_", 64));
        assert!(is_slug_chars("", 64));
        assert!(!is_slug_chars("a b", 64));
    }

    #[test]
    fn formats_names_and_text() {
        assert!(is_format("glb"));
        for bad in ["", "g.lb", "a b", &"a".repeat(17)] {
            assert!(!is_format(bad), "{bad}");
        }
        assert!(is_safe_name("Hero Model"));
        for bad in ["../x", "a/b", "a\\b", "a\0b", &"n".repeat(129)] {
            assert!(!is_safe_name(bad), "{bad:?}");
        }
        assert!(is_printable_text("req-1"));
        assert!(!is_printable_text("a\nb"));
        assert!(!is_printable_text(&"r".repeat(129)));
    }

    #[test]
    fn conflict_policies_round_trip() {
        for raw in ALLOWED_CONFLICT_POLICIES {
            let policy = ConflictPolicy::parse_str(raw).unwrap();
            assert_eq!(policy.as_str(), *raw);
        }
        assert_eq!(
            ConflictPolicy::parse_str(" Close_And_New "),
            Some(ConflictPolicy::CloseAndNew)
        );
        assert_eq!(ConflictPolicy::parse_str("maybe"), None);
    }

    #[test]
    fn scene_import_declarations_are_read_as_documented() {
        use serde_json::json;
        let parse = |value: Value| parse_scene_import(Some(&value));
        let base = json!({"skill": "s", "tool": "t", "formats": [" FBX", "glb", "fbx", "USDZ"]});
        let declared = parse(base.clone()).unwrap();
        assert_eq!(
            declared.formats,
            ["fbx", "glb", "usdz"],
            "lowercased, deduped, in order"
        );
        assert!(!declared.accepts_animation);
        assert!(!declared.supports_project_open_options);
        assert_eq!(declared.max_file_size_mb, 1024);

        let mut big = base.clone();
        big["max_file_size_mb"] = json!(4096);
        big["version"] = json!(1);
        big["future_key"] = json!({"ignored": true});
        assert_eq!(parse(big).unwrap().max_file_size_mb, 1024);

        assert_eq!(parse_scene_import(None), Err(SceneImportRefusal::Missing));
        assert_eq!(parse(json!(false)), Err(SceneImportRefusal::NotSupported));
        let mut newer = base.clone();
        newer["version"] = json!(2);
        assert_eq!(parse(newer), Err(SceneImportRefusal::NewerVersion));
        for invalid in [
            json!(true),
            json!(null),
            json!("blender"),
            json!({"skill": "", "tool": "t", "formats": ["glb"]}),
            json!({"skill": "s", "tool": " ", "formats": ["glb"]}),
            json!({"skill": "s", "tool": "t"}),
            json!({"skill": "s", "tool": "t", "formats": []}),
            json!({"skill": "s", "tool": "t", "formats": ["glb", "zip"]}),
            json!({"skill": "s", "tool": "t", "formats": ["gl b"]}),
            json!({"skill": "s", "tool": "t", "formats": ["abcdefghijklmnopq"]}),
            json!({"skill": "s", "tool": "t", "formats": ["glb", 3]}),
            json!({"skill": "s", "tool": "t", "formats": ["glb"], "version": 0}),
            json!({"skill": "s", "tool": "t", "formats": ["glb"], "version": "1"}),
            json!({"skill": "s", "tool": "t", "formats": ["glb"], "max_file_size_mb": 0}),
            json!({"skill": "s", "tool": "t", "formats": ["glb"], "accepts_animation": "yes"}),
            json!({"skill": "s", "tool": "t", "formats": ["glb"], "accepts_multiple_animations": "yes"}),
            json!({"skill": "s", "tool": "t", "formats": ["glb"], "accepts_multiple_animations": null}),
        ] {
            assert_eq!(
                parse(invalid.clone()),
                Err(SceneImportRefusal::Invalid),
                "{invalid}"
            );
        }
        assert_eq!(
            scene_import_value(Some(&json!({"scene_import": false, "other": 1}))),
            Some(&json!(false))
        );
        assert_eq!(scene_import_value(Some(&json!([1]))), None);
    }

    /// Not saying is neither yes nor no.
    #[test]
    fn a_declaration_may_say_whether_it_takes_multiple_animations() {
        for (declared, expected) in [
            (None, None),
            (Some(true), Some(true)),
            (Some(false), Some(false)),
        ] {
            let mut value = json!({"skill": "s", "tool": "t", "formats": ["glb"]});
            if let Some(declared) = declared {
                value["accepts_multiple_animations"] = json!(declared);
            }
            assert_eq!(
                parse_scene_import(Some(&value))
                    .unwrap()
                    .accepts_multiple_animations,
                expected
            );
        }
    }

    /// An unknown list of animations is left out; an empty one is sent.
    #[test]
    fn the_request_names_the_file_animations_only_when_they_are_known() {
        let textures = BTreeMap::new();
        let extra = |skeletal, names: Option<&AnimationNames>| {
            SceneImportRequest {
                local_path: Path::new("model.fbx"),
                model_name: "model.fbx",
                format: "fbx",
                name: None,
                animation: None,
                skeletal,
                animation_names: names,
                conflict_policy: None,
                textures: &textures,
            }
            .to_arguments()["extra"]
                .clone()
        };
        let names = |names: &[&str]| AnimationNames(names.iter().map(|n| n.to_string()).collect());
        assert_eq!(extra(None, None), json!({}));
        assert_eq!(
            extra(Some(true), Some(&names(&[]))),
            json!({"skeletal": true, "animation_names": []})
        );
        assert_eq!(
            extra(Some(false), Some(&names(&["Walking", "我的动作"]))),
            json!({"skeletal": false, "animation_names": ["Walking", "我的动作"]})
        );
    }

    #[test]
    fn debug_output_shows_no_animation_name() {
        let contents = FileContents {
            animation: Some(true),
            skeletal: Some(true),
            animation_names: Some(AnimationNames(vec!["Secret dance".into(), "b".into()])),
        };
        let shown = format!("{contents:?}");
        assert!(shown.contains("[2 names]"), "{shown}");
        assert!(!shown.contains("Secret"), "{shown}");
        let shown = format!("{:?}", PrivateValue::from(json!(["Secret dance"])));
        assert_eq!(shown, "[REDACTED]");
    }

    fn delivered(request_path: &str, textures: &[(&str, &str)]) -> Value {
        let textures: BTreeMap<String, PathBuf> = textures
            .iter()
            .map(|(channel, path)| ((*channel).to_string(), PathBuf::from(path)))
            .collect();
        SceneImportRequest {
            local_path: Path::new(request_path),
            model_name: "model.obj",
            format: "obj",
            name: None,
            animation: None,
            skeletal: None,
            animation_names: None,
            conflict_policy: None,
            textures: &textures,
        }
        .to_arguments()
    }

    #[cfg(not(windows))]
    #[test]
    fn other_platforms_deliver_paths_unchanged() {
        for path in [
            "/tmp/assets/model.obj",
            "/tmp/资产 目录/模型 1.obj",
            r"\\?\C:\Temp\model.obj",
        ] {
            assert_eq!(host_delivery_path(Path::new(path)), Path::new(path));
            let args = delivered(path, &[("base_color", path)]);
            assert_eq!(args["descriptor"]["variants"][0]["local_path"], path);
            assert_eq!(args["descriptor"]["extra"]["textures"]["base_color"], path);
        }
    }

    /// A canonical path to a GLB with no separate textures: the model file
    /// itself is the only path the host reads.
    #[cfg(windows)]
    #[test]
    fn windows_delivers_a_plain_main_model_path_without_textures() {
        let args = SceneImportRequest {
            local_path: Path::new(r"\\?\C:\Temp\qa-040\qa_textured_cube.glb"),
            model_name: "qa_textured_cube.glb",
            format: "glb",
            name: None,
            animation: None,
            skeletal: None,
            animation_names: None,
            conflict_policy: None,
            textures: &BTreeMap::new(),
        }
        .to_arguments();

        assert_eq!(
            args["descriptor"]["variants"][0]["local_path"],
            r"C:\Temp\qa-040\qa_textured_cube.glb"
        );
        assert_eq!(args["descriptor"]["variants"][0]["format"], "glb");
        assert!(args["descriptor"]["extra"].get("textures").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_drops_the_extended_prefix_only_when_the_plain_path_is_exact() {
        let long_dir = "d".repeat(250);
        let long = format!(r"\\?\C:\{long_dir}\model.obj");
        let cases: Vec<(&str, &str)> = vec![
            (r"\\?\C:\Temp\model.obj", r"C:\Temp\model.obj"),
            (r"\\?\C:\资产 目录\模型 1.obj", r"C:\资产 目录\模型 1.obj"),
            (r"C:\Temp\model.obj", r"C:\Temp\model.obj"),
            // No exact plain spelling: delivered as given.
            (
                r"\\?\UNC\server\share\model.obj",
                r"\\?\UNC\server\share\model.obj",
            ),
            (r"\\server\share\model.obj", r"\\server\share\model.obj"),
            (r"\\.\C:\Temp\model.obj", r"\\.\C:\Temp\model.obj"),
            (
                r"\\?\GLOBALROOT\Device\HarddiskVolume1\model.obj",
                r"\\?\GLOBALROOT\Device\HarddiskVolume1\model.obj",
            ),
            (r"\\?\C:\Temp\CON", r"\\?\C:\Temp\CON"),
            (r"\\?\C:\Temp\nul.obj", r"\\?\C:\Temp\nul.obj"),
            (r"\\?\C:\Temp\model.obj.", r"\\?\C:\Temp\model.obj."),
            (r"\\?\C:\Temp\model.obj ", r"\\?\C:\Temp\model.obj "),
            (long.as_str(), long.as_str()),
        ];
        for (given, expected) in cases {
            assert_eq!(
                host_delivery_path(Path::new(given)),
                Path::new(expected),
                "{given}"
            );
            let args = delivered(given, &[("base_color", given), ("normal", given)]);
            assert_eq!(
                args["descriptor"]["variants"][0]["local_path"], expected,
                "{given}"
            );
            for channel in ["base_color", "normal"] {
                assert_eq!(
                    args["descriptor"]["extra"]["textures"][channel], expected,
                    "{given} {channel}"
                );
            }
        }
    }
}
