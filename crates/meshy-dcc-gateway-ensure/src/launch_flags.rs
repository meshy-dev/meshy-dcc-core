//! On/off gateway options that someone set, by flag or environment variable.
//!
//! A restart replaces the process, not the choice: the running gateway records
//! the options that were set (its `__gateway__` registry row carries them under
//! [`LAUNCH_FLAGS_METADATA`]) and the restart passes them on, `false` included,
//! so the replacement does not fall back to its own environment or defaults.

use std::ffi::OsString;

/// Registry metadata key for [`LaunchFlags`].
pub const LAUNCH_FLAGS_METADATA: &str = "gateway_launch_flags";

pub const NO_ADMIN: &str = "--no-admin";
pub const DISCOVER_MDNS: &str = "--discover-mdns";
pub const GATEWAY_PERSIST: &str = "--gateway-persist";
pub const SEMANTIC_SEARCH: &str = "--semantic-search-enabled";

/// Every flag with the environment variable that also sets it.
const FLAGS: [(&str, &str); 4] = [
    (NO_ADMIN, "MESHY_DCC_NO_ADMIN"),
    (DISCOVER_MDNS, "MESHY_DCC_DISCOVER_MDNS"),
    (GATEWAY_PERSIST, "MESHY_DCC_GATEWAY_PERSIST"),
    (SEMANTIC_SEARCH, "MESHY_DCC_SEMANTIC_SEARCH_ENABLED"),
];

/// The flags that were set, with their values. A flag nobody set is absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchFlags(Vec<(&'static str, bool)>);

impl LaunchFlags {
    #[must_use]
    pub fn new(values: impl IntoIterator<Item = (&'static str, Option<bool>)>) -> Self {
        Self(
            values
                .into_iter()
                .filter_map(|(flag, value)| Some((flag, value?)))
                .collect(),
        )
    }

    /// The flags this process's environment sets for a gateway it starts.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(
            FLAGS.map(|(flag, var)| (flag, std::env::var(var).ok().and_then(|v| boolish(&v)))),
        )
    }

    /// Read what [`Self::metadata`] wrote; anything unknown is ignored.
    #[must_use]
    pub fn parse(metadata: &str) -> Self {
        Self::new(metadata.split_whitespace().filter_map(|arg| {
            let (name, value) = arg.split_once('=').unwrap_or((arg, "true"));
            let (flag, _) = FLAGS.into_iter().find(|(flag, _)| *flag == name)?;
            Some((flag, boolish(value)))
        }))
    }

    /// The registry metadata value; empty when nothing was set.
    #[must_use]
    pub fn metadata(&self) -> String {
        self.rendered().collect::<Vec<_>>().join(" ")
    }

    /// Command-line arguments that set the same flags.
    #[must_use]
    pub fn args(&self) -> Vec<OsString> {
        self.rendered().map(OsString::from).collect()
    }

    fn rendered(&self) -> impl Iterator<Item = String> + '_ {
        self.0.iter().map(|(flag, on)| render(flag, *on))
    }

    /// The value `flag` was set to, if it was.
    #[must_use]
    pub fn get(&self, flag: &str) -> Option<bool> {
        self.0
            .iter()
            .find(|(set, _)| *set == flag)
            .map(|(_, on)| *on)
    }

    /// These flags, and those of `other` that are not set here.
    #[must_use]
    pub fn or(mut self, other: Self) -> Self {
        for (flag, on) in other.0 {
            if !self.0.iter().any(|(set, _)| *set == flag) {
                self.0.push((flag, on));
            }
        }
        self
    }

    /// Whether a gateway started with `args` and the environment `env` has each
    /// of these flags set to the same value. Off has to be set as well: left
    /// out, the next restart would not know that it was chosen.
    /// Persistence is left out: it is compared through the idle timeout.
    pub(crate) fn match_service(
        &self,
        args: &[String],
        env: impl Fn(&str) -> Option<String>,
    ) -> bool {
        let from_args = Self::parse(&args.join(" "));
        let from_env = FLAGS.map(|(flag, var)| (flag, env(var).and_then(|v| boolish(&v))));
        let service = from_args.or(Self::new(from_env));
        self.0
            .iter()
            .filter(|(flag, _)| *flag != GATEWAY_PERSIST)
            .all(|set| service.0.contains(set))
    }
}

fn render(flag: &str, on: bool) -> String {
    match on {
        true => flag.to_string(),
        false => format!("{flag}=false"),
    }
}

/// The values clap's `BoolishValueParser` accepts, as every on/off variable
/// of Meshy DCC does.
#[must_use]
pub fn boolish(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" | "t" | "true" | "on" | "1" => Some(true),
        "n" | "no" | "f" | "false" | "off" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_flags_survive_the_registry_and_unset_ones_stay_out() {
        let flags = LaunchFlags::new([
            (NO_ADMIN, Some(true)),
            (GATEWAY_PERSIST, Some(false)),
            (SEMANTIC_SEARCH, None),
        ]);
        assert_eq!(flags.metadata(), "--no-admin --gateway-persist=false");
        assert_eq!(flags.args(), ["--no-admin", "--gateway-persist=false"]);
        assert_eq!(LaunchFlags::parse(&flags.metadata()), flags);
        assert_eq!(
            LaunchFlags::parse("--host=evil --bogus"),
            LaunchFlags::default()
        );
    }

    #[test]
    fn a_command_matches_only_with_the_same_flags_set() {
        let command = ["gateway".to_string(), GATEWAY_PERSIST.to_string()];
        let set = |on| LaunchFlags::new([(NO_ADMIN, Some(on))]);
        let unset = |_: &str| None;
        assert!(LaunchFlags::default().match_service(&command, unset));
        assert!(!set(true).match_service(&command, unset));
        assert!(!set(false).match_service(&command, unset));
        assert!(set(true).match_service(&[NO_ADMIN.to_string()], unset));
        // The service's own environment sets it too; its command wins.
        let env = |name: &str| (name == "MESHY_DCC_NO_ADMIN").then(|| "1".to_string());
        assert!(set(true).match_service(&command, env));
        assert!(!set(false).match_service(&command, env));
        assert!(set(false).match_service(&[format!("{NO_ADMIN}=false")], env));
    }

    #[test]
    fn the_first_setting_of_a_flag_wins() {
        let running = LaunchFlags::new([(NO_ADMIN, Some(false))]);
        let env = LaunchFlags::new([(NO_ADMIN, Some(true)), (SEMANTIC_SEARCH, Some(true))]);
        assert_eq!(
            running.or(env).metadata(),
            "--no-admin=false --semantic-search-enabled"
        );
    }
}
