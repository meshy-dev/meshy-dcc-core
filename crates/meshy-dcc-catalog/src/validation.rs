use super::{CatalogEntry, CatalogInstall};
use crate::CatalogValidationError;

// ── schema validation ─────────────────────────────────────────────────────────

/// JSON Schema (Draft 2020-12) for marketplace-v2 catalog entries.
///
/// Each entry must declare at least `name` and `description`; all other
/// fields are optional.  `additionalProperties: false` on both the top-level
/// document and each entry catches typos early.
const MARKETPLACE_V2_SCHEMA_JSON: &str = r##"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "https://www.meshy.ai/meshy-dcc/schemas/marketplace-v2.schema.json",
  "title": "Meshy DCC Marketplace Catalog",
  "description": "Schema for marketplace.json catalog entries",
  "type": "object",
  "required": ["entries"],
  "properties": {
    "version": { "type": "string" },
    "entries": {
      "type": "array",
      "items": { "$ref": "#/$defs/entry" }
    }
  },
  "additionalProperties": false,
  "$defs": {
    "entry": {
      "type": "object",
      "required": ["name", "description"],
      "properties": {
        "name":        { "type": "string", "minLength": 1 },
        "description": { "type": "string", "minLength": 1 },
        "dcc":         { "type": "array", "items": { "type": "string" }, "uniqueItems": true },
        "targets": {
          "type": "array",
          "minItems": 1,
          "items": {
            "type": "object",
            "required": ["kind", "id"],
            "properties": {
              "kind": { "type": "string", "enum": ["dcc", "application", "game", "web"] },
              "id": { "type": "string", "minLength": 1 }
            },
            "additionalProperties": false
          },
          "uniqueItems": true
        },
        "url":         { "type": "string" },
        "issues_url":  { "type": "string", "pattern": "^https://github\\.com/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+/issues/?$" },
        "tags":        { "type": "array", "items": { "type": "string" }, "uniqueItems": true },
        "version":          { "type": "string" },
        "min_core_version": { "type": "string" },
        "maintainer":       { "type": "string" },
        "category":         { "type": "string" },
        "policy": {
          "type": "object",
          "required": ["installation"],
          "properties": {
            "installation": { "type": "string" },
            "reason": { "type": "string", "minLength": 1 }
          },
          "additionalProperties": false
        },
        "requires": {
          "type": "object",
          "properties": {
            "env": { "type": "array", "items": { "type": "string" }, "uniqueItems": true },
            "bins": { "type": "array", "items": { "type": "string" }, "uniqueItems": true },
            "python": { "type": "array", "items": { "type": "string" }, "uniqueItems": true },
            "skills": { "type": "array", "items": { "type": "string" }, "uniqueItems": true }
          },
          "additionalProperties": false
        },
        "icon":        { "type": "string" },
        "showcase": {
          "type": "string",
          "pattern": "^(https?://[^\\s]+|[A-Za-z0-9][A-Za-z0-9._-]*(/[A-Za-z0-9][A-Za-z0-9._-]*)*\\.(png|jpg|jpeg|webp|avif|gif))$"
        },
        "package": {
          "type": "object",
          "required": ["format"],
          "properties": {
            "format": { "type": "string", "enum": ["skill", "agent-plugin", "skill-bundle", "cua-profile", "composite"] },
            "skills": {
              "type": "array",
              "items": { "type": "string", "minLength": 1 },
              "uniqueItems": true
            },
            "components": {
              "type": "array",
              "items": {
                "type": "object",
                "required": ["kind", "id", "root"],
                "properties": {
                  "kind": { "type": "string", "enum": ["skill", "cua-profile"] },
                  "id": { "type": "string", "minLength": 1 },
                  "root": { "type": "string", "minLength": 1 }
                },
                "additionalProperties": false
              }
            }
          },
          "allOf": [
            {
              "if": { "properties": { "format": { "enum": ["skill", "agent-plugin", "skill-bundle"] } } },
              "then": { "required": ["skills"], "properties": { "skills": { "minItems": 1 } } }
            },
            {
              "if": { "properties": { "format": { "const": "skill-bundle" } } },
              "then": { "properties": { "skills": { "minItems": 2 } } }
            },
            {
              "if": { "properties": { "format": { "const": "cua-profile" } } },
              "then": { "required": ["components"], "properties": { "components": { "minItems": 1, "maxItems": 1 } } }
            }
          ],
          "additionalProperties": false
        },
        "install": {
          "type": "object",
          "required": ["type"],
          "properties": {
            "type":        { "type": "string", "enum": ["git", "zip", "path", "pip", "host-package"] },
            "url":         { "type": "string" },
            "ref":         { "type": "string" },
            "sha256":      { "type": "string" },
            "mirrors":     { "type": "array", "items": { "type": "string", "pattern": "^https://[^?#]+$" } },
            "skillRoots":  { "type": "array", "items": { "type": "string" }, "uniqueItems": true },
            "pip_package": { "type": "string", "pattern": "^[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?$" },
            "pip_extras":  { "type": "array", "items": { "type": "string", "pattern": "^[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?$" }, "uniqueItems": true },
            "python_path": { "type": "string" },
            "entry_point": { "type": "string" },
            "instructions_url": { "type": "string" },
            "sop_version": { "type": "integer", "minimum": 1 },
            "sop_schema_digest": { "type": "string", "pattern": "^[0-9a-f]{64}$" },
            "platforms": {
              "type": "object",
              "minProperties": 1,
              "propertyNames": { "enum": ["macos-arm64", "windows-x86_64", "linux-x86_64"] },
              "additionalProperties": {
                "type": "object",
                "required": ["url", "sha256"],
                "properties": {
                  "url": { "type": "string", "pattern": "^https://[^?#]+$" },
                  "sha256": { "type": "string", "pattern": "^(sha256:)?[0-9a-fA-F]{64}$" },
                  "mirrors": { "type": "array", "items": { "type": "string", "pattern": "^https://[^?#]+$" } },
                  "dcc_paths": { "type": "array", "items": { "type": "string", "minLength": 1 } },
                  "host": {
                  "type": "object",
                  "properties": {
                      "software_homepage": { "type": "string", "format": "uri" },
                    "extract": { "type": "boolean" },
                    "steps": { "type": "array", "items": { "type": "array", "minItems": 1, "prefixItems": [{ "type": "string", "pattern": "^(\\{dcc_path\\}|\\{package_dir\\}/.+)$" }], "items": { "type": "string" } } },
                    "project_steps": { "type": "array", "items": { "type": "array", "minItems": 1, "prefixItems": [{ "type": "string", "pattern": "^(\\{dcc_path\\}|\\{package_dir\\}/.+)$" }], "items": { "type": "string" } } },
                    "uninstall": { "type": "array", "items": { "type": "array", "minItems": 1, "prefixItems": [{ "type": "string", "pattern": "^(\\{dcc_path\\}|\\{package_dir\\}/.+)$" }], "items": { "type": "string" } } },
                    "launch": {
                      "type": "array",
                      "minItems": 1,
                      "prefixItems": [{ "const": "{executable}" }],
                      "items": { "type": "string" }
                    },
                    "project_markers": { "type": "array", "items": { "type": "string", "minLength": 1 } }
                  },
                  "additionalProperties": false
                }
                },
                "additionalProperties": false
              }
            },
            "adobe": {
              "type": "object",
              "required": ["product", "extensionType"],
              "properties": {
                "product": { "type": "string", "minLength": 1 },
                "extensionType": { "type": "string", "enum": ["uxp", "cep"] },
                "plugin_id": { "type": "string", "minLength": 1 },
                "source_subpath": { "type": "string", "minLength": 1 },
                "manifest_path": { "type": "string", "minLength": 1 },
                "target_subpath": { "type": "string", "minLength": 1 }
              },
              "additionalProperties": false
            },
            "host": {
              "type": "object",
              "properties": {
                "software_homepage": { "type": "string", "format": "uri" },
                "extract": { "type": "boolean" },
                "steps": { "type": "array", "items": { "type": "array", "minItems": 1, "prefixItems": [{ "type": "string", "pattern": "^(\\{dcc_path\\}|\\{package_dir\\}/.+)$" }], "items": { "type": "string" } } },
                "project_steps": { "type": "array", "items": { "type": "array", "minItems": 1, "prefixItems": [{ "type": "string", "pattern": "^(\\{dcc_path\\}|\\{package_dir\\}/.+)$" }], "items": { "type": "string" } } },
                "uninstall": { "type": "array", "items": { "type": "array", "minItems": 1, "prefixItems": [{ "type": "string", "pattern": "^(\\{dcc_path\\}|\\{package_dir\\}/.+)$" }], "items": { "type": "string" } } },
                "launch": {
                  "type": "array",
                  "minItems": 1,
                  "prefixItems": [{ "const": "{executable}" }],
                  "items": { "type": "string" }
                },
                "project_markers": { "type": "array", "items": { "type": "string", "minLength": 1 } },
                "dcc_paths": { "type": "array", "items": { "type": "string", "minLength": 1 } }
              },
              "additionalProperties": false
            }
          },
          "allOf": [
            {
              "if": { "properties": { "type": { "const": "git" } } },
              "then": {
                "required": ["url", "ref"],
                "properties": { "ref": { "pattern": "^[0-9a-fA-F]{40}$" } }
              }
            },
            {
              "if": { "properties": { "type": { "const": "zip" } } },
              "then": {
                "required": ["url", "sha256"],
                "properties": { "sha256": { "pattern": "^(sha256:)?[0-9a-fA-F]{64}$" } }
              }
            },
            {
              "if": { "properties": { "type": { "const": "host-package" } } },
              "then": {
                "required": ["host"],
                "anyOf": [{ "required": ["url", "sha256"] }, { "required": ["platforms"] }],
                "properties": {
                  "url": { "pattern": "^https://[^?#]+$" },
                  "sha256": { "pattern": "^(sha256:)?[0-9a-fA-F]{64}$" }
                }
              }
            },
            {
              "if": { "properties": { "type": { "const": "pip" } } },
              "then": {
                "required": ["url", "sha256", "pip_package"],
                "properties": {
                  "url": { "pattern": "^https://" },
                  "sha256": { "pattern": "^(sha256:)?[0-9a-fA-F]{64}$" },
                  "pip_package": { "minLength": 1 }
                }
              }
            }
          ],
          "additionalProperties": false
        }
      },
      "additionalProperties": false
    }
  }
}"##;

/// Validate a single [`CatalogEntry`] against the marketplace-v2 JSON Schema.
///
/// Returns `Ok(())` if the entry is valid, or a
/// [`CatalogValidationError::ValidationFailed`] with a human-readable message
/// describing what failed.
pub fn validate_entry(entry: &CatalogEntry) -> Result<(), CatalogValidationError> {
    validate_entry_with(entry, &entry_schema(false)?)
}

fn validate_entry_with(
    entry: &CatalogEntry,
    schema: &jsonschema::Validator,
) -> Result<(), CatalogValidationError> {
    let value = serde_json::to_value(entry).map_err(|e| {
        CatalogValidationError::SchemaError(format!(
            "failed to serialize entry '{}' for validation: {e}",
            entry.name
        ))
    })?;

    let validation = schema.validate(&value);
    if let Err(err) = validation {
        return Err(CatalogValidationError::ValidationFailed {
            name: entry.name.clone(),
            message: format!("  - {}: {}", err.instance_path, err),
        });
    }
    if let Some(install) = entry
        .install
        .as_ref()
        .filter(|install| install.install_type == "pip")
    {
        validate_pip_artifact_binding(entry, install)?;
    }
    Ok(())
}

fn validate_pip_artifact_binding(
    entry: &CatalogEntry,
    install: &CatalogInstall,
) -> Result<(), CatalogValidationError> {
    let package = install.pip_package.as_deref().unwrap_or_default().trim();
    let version = entry.version.as_deref().unwrap_or_default().trim();
    let artifact_url = install.url.as_deref().unwrap_or_default().trim();
    let filename = artifact_url.rsplit('/').next().unwrap_or_default();
    let normalized_package = package
        .chars()
        .map(|character| match character {
            '-' | '.' => '_',
            other => other.to_ascii_lowercase(),
        })
        .collect::<String>();
    let expected_prefix = format!("{normalized_package}-{version}-");
    let valid = !version.is_empty()
        && !artifact_url.contains('#')
        && !artifact_url.contains('?')
        && filename
            .to_ascii_lowercase()
            .starts_with(&expected_prefix.to_ascii_lowercase())
        && filename.ends_with("-py3-none-any.whl");
    if valid {
        return Ok(());
    }
    Err(CatalogValidationError::ValidationFailed {
        name: entry.name.clone(),
        message: format!(
            "  - /install/url: pip artifact must be an immutable py3-none-any wheel for {package}=={version}"
        ),
    })
}

/// Validate a slice of [`CatalogEntry`] against the marketplace-v2 JSON Schema.
///
/// Returns `Ok(())` if all entries pass, or
/// [`CatalogValidationError::MultipleFailures`] aggregating each failed entry.
pub fn validate_catalog_entries(entries: &[CatalogEntry]) -> Result<(), CatalogValidationError> {
    validate_entries_with(entries, &entry_schema(false)?)
}

/// [`validate_catalog_entries`] for a catalog file on this machine: its
/// packages may also be served over plain HTTP from loopback (`127.0.0.1`,
/// `localhost`, `[::1]`), as the installer allows for testing local builds.
pub fn validate_local_catalog_entries(
    entries: &[CatalogEntry],
) -> Result<(), CatalogValidationError> {
    validate_entries_with(entries, &entry_schema(true)?)
}

fn validate_entries_with(
    entries: &[CatalogEntry],
    schema: &jsonschema::Validator,
) -> Result<(), CatalogValidationError> {
    let mut failures = Vec::new();
    for entry in entries {
        if let Err(err) = validate_entry_with(entry, schema) {
            failures.push(err);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        let count = failures.len();
        Err(CatalogValidationError::MultipleFailures { count, failures })
    }
}

/// The schema's rule for a package download URL (`host-package` url, platform
/// builds and their mirrors).
const PACKAGE_URL: &str = r#""^https://[^?#]+$""#;
/// [`PACKAGE_URL`] for a local catalog, which may also name a loopback HTTP server.
const LOCAL_PACKAGE_URL: &str =
    r#""^(https://[^?#]+|http://(127\\.0\\.0\\.1|localhost|\\[::1\\])(:[0-9]+)?/[^?#]*)$""#;

/// Compile the entry sub-schema from `$defs/entry`; `local` admits loopback
/// HTTP package URLs.
fn entry_schema(local: bool) -> Result<jsonschema::Validator, CatalogValidationError> {
    let schema_text = if local {
        MARKETPLACE_V2_SCHEMA_JSON.replace(PACKAGE_URL, LOCAL_PACKAGE_URL)
    } else {
        MARKETPLACE_V2_SCHEMA_JSON.to_string()
    };
    let schema_value: serde_json::Value = serde_json::from_str(&schema_text).map_err(|e| {
        CatalogValidationError::SchemaError(format!("invalid embedded schema: {e}"))
    })?;
    let entry_schema_value = schema_value
        .pointer("/$defs/entry")
        .cloned()
        .ok_or_else(|| {
            CatalogValidationError::SchemaError("missing $defs/entry in schema".into())
        })?;
    jsonschema::validator_for(&entry_schema_value)
        .map_err(|e| CatalogValidationError::SchemaError(format!("failed to compile schema: {e}")))
}

#[cfg(test)]
mod host_package_schema_tests {
    use super::{validate_catalog_entries, validate_local_catalog_entries};

    fn entries(host: &str) -> Vec<crate::CatalogEntry> {
        crate::load_from_str(&format!(
            "version: \"1\"\nentries:\n  - name: meshy-dcc-blender\n    description: Blender adapter\n    dcc: [blender]\n    install:\n      type: host-package\n      url: https://cdn.meshy.ai/meshy-dcc-core/adapters/blender.zip\n      sha256: \"{}\"\n      host:\n{host}",
            "a".repeat(64)
        ))
        .unwrap()
    }

    #[test]
    fn host_package_entries_validate_only_with_dcc_path_commands() {
        let good = "        steps: [[\"{dcc_path}\", \"-e\", \"{package}\"]]\n        launch: [\"{executable}\"]\n";
        validate_catalog_entries(&entries(good)).unwrap();
        let bad = "        steps: [[\"/bin/sh\", \"-c\", \"echo\"]]\n";
        assert!(validate_catalog_entries(&entries(bad)).is_err());
    }

    #[test]
    fn host_package_entries_accept_package_dir_programs_and_project_steps() {
        let good = "        extract: true\n        project_steps: [[\"{package_dir}/bin/setup\", \"{project}\"]]\n";
        validate_catalog_entries(&entries(good)).unwrap();
        let bad = "        project_steps: [[\"{project}/evil\"]]\n";
        assert!(validate_catalog_entries(&entries(bad)).is_err());
    }

    fn per_platform(install: &str) -> Vec<crate::CatalogEntry> {
        crate::load_from_str(&format!(
            "version: \"1\"\nentries:\n  - name: meshy-dcc-blender\n    description: Blender adapter\n    dcc: [blender]\n    install:\n      type: host-package\n      host:\n        steps: [[\"{{dcc_path}}\", \"-e\", \"{{package}}\"]]\n{install}"
        ))
        .unwrap()
    }

    #[test]
    fn host_package_entries_take_per_platform_builds_instead_of_one_url() {
        let sha = "a".repeat(64);
        let build = |platform: &str| {
            format!(
                "        {platform}:\n          url: https://cdn.example/{platform}.zip\n          sha256: \"{sha}\"\n"
            )
        };
        let good = format!(
            "      platforms:\n{}{}",
            build("macos-arm64"),
            build("windows-x86_64")
        );
        validate_catalog_entries(&per_platform(&good)).unwrap();
        let unknown = format!("      platforms:\n{}", build("macos-universal2"));
        assert!(validate_catalog_entries(&per_platform(&unknown)).is_err());
        assert!(
            validate_catalog_entries(&per_platform("")).is_err(),
            "needs url+sha256 or platforms"
        );

        let mut install = per_platform(&good).remove(0).install.unwrap();
        install.select_platform("windows-x86_64").unwrap();
        assert_eq!(
            install.url.as_deref(),
            Some("https://cdn.example/windows-x86_64.zip")
        );
        let error = install.select_platform("linux-x86_64").unwrap_err();
        assert!(error.contains("no build for linux-x86_64"), "{error}");

        // A platform can bring its own host commands, e.g. a .cmd launcher.
        let windows_host = format!(
            "      platforms:\n{}          host:\n            extract: true\n            project_steps: [[\"{{package_dir}}/bin/setup.cmd\", \"{{project}}\"]]\n",
            build("windows-x86_64")
        );
        let entries = per_platform(&windows_host);
        validate_catalog_entries(&entries).unwrap();
        let mut install = entries[0].install.clone().unwrap();
        install.select_platform("windows-x86_64").unwrap();
        let host = install.host.unwrap();
        assert_eq!(host.project_steps[0][0], "{package_dir}/bin/setup.cmd");
    }

    #[test]
    fn the_local_profile_replaces_every_package_url_rule() {
        assert_eq!(
            super::MARKETPLACE_V2_SCHEMA_JSON
                .matches(super::PACKAGE_URL)
                .count(),
            4,
            "host-package url and mirrors, platform url and mirrors"
        );
    }

    #[test]
    fn local_catalogs_may_serve_packages_from_loopback_http() {
        let sha = "a".repeat(64);
        let build = |url: &str| {
            per_platform(&format!(
                "      platforms:\n        macos-arm64:\n          url: \"{url}\"\n          sha256: \"{sha}\"\n          mirrors: [\"{url}\"]\n"
            ))
        };
        for url in [
            "http://127.0.0.1:8765/meshy-dcc-blender-macos-arm64.zip",
            "http://localhost/meshy-dcc-blender-macos-arm64.zip",
            "http://[::1]:9/meshy-dcc-blender-macos-arm64.zip",
        ] {
            validate_local_catalog_entries(&build(url)).unwrap();
            assert!(validate_catalog_entries(&build(url)).is_err(), "{url}");
        }
        for url in [
            "http://example.com/meshy-dcc-blender-macos-arm64.zip",
            "http://127.0.0.1.example.com/meshy-dcc-blender-macos-arm64.zip",
            "http://127.0.0.1:8765/meshy-dcc-blender-macos-arm64.zip?token=1",
            "ftp://127.0.0.1/meshy-dcc-blender-macos-arm64.zip",
        ] {
            assert!(
                validate_local_catalog_entries(&build(url)).is_err(),
                "{url}"
            );
        }
        let https = build("https://cdn.example/meshy-dcc-blender-macos-arm64.zip");
        validate_catalog_entries(&https).unwrap();
        validate_local_catalog_entries(&https).unwrap();
    }

    #[test]
    fn an_entry_without_platform_builds_takes_the_fields_a_selected_build_sets() {
        // `select_platform` fills `mirrors` and `host.dcc_paths`; an entry
        // with a single build may state them itself.
        let entry = |mirror: &str, dcc_path: &str| {
            crate::load_from_str(&format!(
                "entries:\n  - name: meshy-dcc-blender\n    description: Blender adapter\n    install:\n      type: host-package\n      url: https://cdn.example/blender.zip\n      sha256: \"{}\"\n      mirrors: [\"{mirror}\"]\n      host:\n        dcc_paths: [\"{dcc_path}\"]\n        steps: [[\"{{dcc_path}}\", \"-e\", \"{{package}}\"]]\n",
                "a".repeat(64)
            ))
            .unwrap()
        };
        let blender = "/Applications/Blender.app/Contents/MacOS/Blender";
        validate_catalog_entries(&entry("https://mirror.example/blender.zip", blender)).unwrap();
        assert!(
            validate_catalog_entries(&entry("http://mirror.example/blender.zip", blender)).is_err()
        );
        assert!(
            validate_catalog_entries(&entry("https://mirror.example/blender.zip", "")).is_err()
        );
    }
}
