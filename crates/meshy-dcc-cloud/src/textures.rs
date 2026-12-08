//! Recognize the texture images of a Meshy asset package by name.
//!
//! A Meshy package beside a model `<name>.<ext>` holds images named
//! `<name>.png` (base color) and `<name>_<channel>.png`, and older packages
//! use channel names alone (`base_color.png`, `texture_normal.png`). An image
//! of another prefix is known by its `_<channel>` ending. Each image
//! [`crate::asset::AssetFetcher`] staged is put in a generic material channel
//! for the connector's import request, so connectors need none of these names.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Channel name spellings in Meshy packages, by generic channel.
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
}
