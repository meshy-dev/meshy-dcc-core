//! Recognize the texture images of an asset package by name.
//!
//! A package beside a model `<name>.<ext>` holds images named
//! `<name>.png` (base color) and `<name>_<channel>.png`, and older packages
//! use channel names alone (`base_color.png`, `texture_normal.png`). An image
//! of another prefix is known by its `_<channel>` ending. Each staged image
//! is mapped into a generic material channel for the connector's import
//! request, so connectors need none of these names.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Channel name spellings in asset packages, by generic channel.
const CHANNEL_NAMES: &[(&str, &[&str])] = &[
    (
        "base_color",
        &["base_color", "basecolor", "albedo", "diffuse", "color"],
    ),
    ("normal", &["normal", "normal_map", "normalgl"]),
    (
        "metallic_roughness",
        &["metallic_roughness", "metallicroughness", "orm"],
    ),
    ("metallic", &["metallic", "metalness"]),
    ("roughness", &["roughness"]),
    ("emission", &["emission", "emissive"]),
    ("height", &["height", "displacement"]),
];

/// The material channels of `textures` for the model `model`. An image is
/// skipped when its name says nothing, or names a channel already taken.
#[must_use]
pub fn meshy_texture_channels(model: &Path, textures: &[PathBuf]) -> BTreeMap<String, PathBuf> {
    let stem = model
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut channels = BTreeMap::new();
    for texture in textures {
        let Some(name) = texture
            .file_stem()
            .and_then(|name| name.to_str())
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        if let Some(channel) = channel_of(&name, &stem) {
            channels
                .entry(channel.to_string())
                .or_insert_with(|| texture.clone());
        }
    }
    channels
}

/// The material channels of loose sibling `textures` for a standalone local
/// `model` file (outside a single-asset archive).
///
/// Unlike [`meshy_texture_channels`] for archives, a loose folder often holds
/// multiple models. This helper therefore:
/// 1. Prefers textures matching `model`'s file stem (case-insensitive exact
///    stem `<stem>.png` as `base_color`, or `<stem>[_-.]<channel>.<ext>`).
/// 2. Never binds textures prefixed with another model's name (such as
///    `Crate_normal.png` when importing `Hero.fbx`).
/// 3. Allows bare channel names (such as `normal.png` or `base_color.png`)
///    only when unambiguous: no other model files sit beside `model`, no
///    foreign-prefixed textures are present, and only one bare image maps to
///    that channel.
#[must_use]
pub fn loose_local_texture_channels(
    model: &Path,
    textures: &[PathBuf],
) -> BTreeMap<String, PathBuf> {
    let stem = model
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut channels = BTreeMap::new();

    // Pass 1: textures explicitly tied to this model's stem.
    for texture in textures {
        let Some(name) = texture
            .file_stem()
            .and_then(|name| name.to_str())
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        if let Some(channel) = stem_matched_channel(&name, &stem) {
            channels
                .entry(channel.to_string())
                .or_insert_with(|| texture.clone());
        }
    }

    // Pass 2: bare channel names only when the directory unambiguously holds
    // one model's textures.
    if has_other_model_files(model) || has_foreign_prefixed_textures(textures, &stem) {
        return channels;
    }
    let mut bare_candidates: BTreeMap<&'static str, Vec<&PathBuf>> = BTreeMap::new();
    for texture in textures {
        let Some(name) = texture
            .file_stem()
            .and_then(|name| name.to_str())
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        if stem_matched_channel(&name, &stem).is_some() {
            continue;
        }
        if let Some(channel) = bare_channel_name(&name) {
            bare_candidates.entry(channel).or_default().push(texture);
        }
    }
    for (channel, matches) in bare_candidates {
        if matches.len() == 1 {
            channels
                .entry(channel.to_string())
                .or_insert_with(|| matches[0].clone());
        }
    }
    channels
}

fn stem_matched_channel(name: &str, stem: &str) -> Option<&'static str> {
    if stem.is_empty() {
        return None;
    }
    if name == stem {
        return Some("base_color");
    }
    let suffix = name
        .strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix(['_', '-', '.']))?;
    CHANNEL_NAMES
        .iter()
        .find(|(_, spellings)| spellings.contains(&suffix))
        .map(|(channel, _)| *channel)
}

fn bare_channel_name(name: &str) -> Option<&'static str> {
    let suffix = ["texture", "tex"]
        .iter()
        .find_map(|prefix| {
            name.strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix(['_', '-', '.']))
        })
        .unwrap_or(name);
    CHANNEL_NAMES
        .iter()
        .find(|(_, spellings)| spellings.contains(&suffix))
        .map(|(channel, _)| *channel)
}

fn has_foreign_prefixed_textures(textures: &[PathBuf], stem: &str) -> bool {
    textures.iter().any(|texture| {
        let Some(name) = texture
            .file_stem()
            .and_then(|name| name.to_str())
            .map(str::to_ascii_lowercase)
        else {
            return false;
        };
        stem_matched_channel(&name, stem).is_none()
            && bare_channel_name(&name).is_none()
            && channel_ending(&name).is_some()
    })
}

fn has_other_model_files(model: &Path) -> bool {
    const MODEL_EXTS: &[&str] = &[
        "glb", "gltf", "fbx", "obj", "usd", "usda", "usdc", "usdz", "stl", "ply", "3mf", "dae",
    ];
    let Some(parent) = model.parent() else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    let target_name = model.file_name();
    entries.flatten().any(|entry| {
        let path = entry.path();
        if !path.is_file() || path.file_name() == target_name {
            return false;
        }
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                let lower = ext.to_ascii_lowercase();
                MODEL_EXTS.contains(&lower.as_str())
            })
    })
}

fn channel_of(name: &str, stem: &str) -> Option<&'static str> {
    if !stem.is_empty() && name == stem {
        return Some("base_color");
    }
    // `<stem>_<channel>`, `texture_<channel>`, or the channel alone.
    let suffix = [stem, "texture", "tex"]
        .iter()
        .filter(|prefix| !prefix.is_empty())
        .find_map(|prefix| {
            name.strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix(['_', '-', '.']))
        })
        .unwrap_or(name);
    CHANNEL_NAMES
        .iter()
        .find(|(_, spellings)| spellings.contains(&suffix))
        .map(|(channel, _)| *channel)
        .or_else(|| channel_ending(name))
}

/// The channel a name like `<anything>_<channel>` ends with; the longest
/// spelling wins (`_metallic_roughness` over `_roughness`).
fn channel_ending(name: &str) -> Option<&'static str> {
    CHANNEL_NAMES
        .iter()
        .flat_map(|(channel, spellings)| {
            spellings.iter().map(move |spelling| (*channel, *spelling))
        })
        .filter(|(_, spelling)| {
            name.strip_suffix(spelling)
                .and_then(|head| head.strip_suffix(['_', '-', '.']))
                .is_some_and(|head| !head.is_empty())
        })
        .max_by_key(|(_, spelling)| spelling.len())
        .map(|(channel, _)| channel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| PathBuf::from(format!("/s/{name}")))
            .collect()
    }

    #[test]
    fn meshy_package_images_get_their_channels() {
        let channels = meshy_texture_channels(
            Path::new("/s/Golem.fbx"),
            &paths(&[
                "Golem.png",
                "Golem_normal.png",
                "Golem_metallic.png",
                "Golem_roughness.png",
                "Golem_emission.jpg",
                "preview.png",
            ]),
        );
        let named: Vec<(&str, &str)> = channels
            .iter()
            .map(|(channel, path)| {
                (
                    channel.as_str(),
                    path.file_name().unwrap().to_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            named,
            [
                ("base_color", "Golem.png"),
                ("emission", "Golem_emission.jpg"),
                ("metallic", "Golem_metallic.png"),
                ("normal", "Golem_normal.png"),
                ("roughness", "Golem_roughness.png"),
            ]
        );
    }

    #[test]
    fn channel_named_images_without_the_model_name_are_recognized() {
        let channels = meshy_texture_channels(
            Path::new("/s/model.glb"),
            &paths(&[
                "texture_0.png",
                "base_color.png",
                "texture_normal.png",
                "Metallic_Roughness.png",
                "height.png",
            ]),
        );
        assert_eq!(
            channels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["base_color", "height", "metallic_roughness", "normal"]
        );
    }

    #[test]
    fn images_of_another_prefix_are_known_by_their_channel_ending() {
        let channels = meshy_texture_channels(
            Path::new("/s/model.fbx"),
            &paths(&[
                "Stone Golem_base_color.png",
                "Stone Golem_metallic_roughness.png",
                "Stone Golem_normal.png",
                "Stone Golem_preview.png",
                "_normal.png",
            ]),
        );
        let named: Vec<(&str, &str)> = channels
            .iter()
            .map(|(channel, path)| {
                (
                    channel.as_str(),
                    path.file_name().unwrap().to_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            named,
            [
                ("base_color", "Stone Golem_base_color.png"),
                ("metallic_roughness", "Stone Golem_metallic_roughness.png"),
                ("normal", "Stone Golem_normal.png"),
            ]
        );
    }

    #[test]
    fn loose_local_textures_prefer_matching_stem_and_ignore_other_models() {
        let channels = loose_local_texture_channels(
            Path::new("/s/Hero.fbx"),
            &paths(&[
                "Crate_base_color.png",
                "Crate_normal.png",
                "Hero-normal.png",
                "Hero.roughness.png",
                "hero_albedo.png",
            ]),
        );
        let named: Vec<(&str, &str)> = channels
            .iter()
            .map(|(channel, path)| {
                (
                    channel.as_str(),
                    path.file_name().unwrap().to_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            named,
            [
                ("base_color", "hero_albedo.png"),
                ("normal", "Hero-normal.png"),
                ("roughness", "Hero.roughness.png"),
            ]
        );

        // Even if Hero has no normal map, Crate_normal.png must never be bound.
        let no_hero_normal = loose_local_texture_channels(
            Path::new("/s/Hero.fbx"),
            &paths(&["Crate_normal.png", "normal.png"]),
        );
        assert!(no_hero_normal.is_empty(), "{no_hero_normal:?}");
    }

    #[test]
    fn loose_local_textures_allow_bare_channel_names_when_unambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let hero = dir.path().join("Hero.fbx");
        std::fs::write(&hero, b"fbx").unwrap();
        let normal = dir.path().join("normal.png");
        let base_color = dir.path().join("base_color.png");
        std::fs::write(&normal, b"n").unwrap();
        std::fs::write(&base_color, b"b").unwrap();

        let single = loose_local_texture_channels(&hero, &[base_color.clone(), normal.clone()]);
        assert_eq!(single.get("normal"), Some(&normal));
        assert_eq!(single.get("base_color"), Some(&base_color));

        // Adding a second model in the same folder makes bare channel names ambiguous.
        std::fs::write(dir.path().join("Crate.fbx"), b"fbx").unwrap();
        let multi = loose_local_texture_channels(&hero, &[base_color, normal]);
        assert!(multi.is_empty(), "{multi:?}");
    }
}
