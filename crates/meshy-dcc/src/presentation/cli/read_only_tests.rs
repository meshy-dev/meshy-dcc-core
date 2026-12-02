use super::*;

fn command(args: &[&str]) -> Command {
    Args::try_parse_from(std::iter::once("meshy-dcc").chain(args.iter().copied()))
        .unwrap_or_else(|error| panic!("parse {args:?}: {error}"))
        .command
}

#[test]
fn read_only_commands_leave_a_staged_update_alone() {
    for args in [
        &["doctor"][..],
        &["list"],
        &["dcc-types"],
        &["dcc-types", "--dcc-type", "blender"],
        &["health"],
        &["gateway", "status"],
        &["gateway", "daemon", "status"],
        &["software"],
        &["active-work"],
        &["prepare-adapter", "--dcc-type", "blender"],
    ] {
        assert!(leaves_staged_update_alone(&command(args)), "{args:?}");
    }
}

#[test]
fn commands_that_act_still_apply_a_staged_update() {
    for args in [
        &["call", "blender.abcd1234.x", "--json", "{}"][..],
        &[
            "start-instance",
            "--dcc-type",
            "blender",
            "--project",
            "/projects/demo",
        ],
        &["install", "--dcc-type", "blender"],
        &["gateway", "start"],
        &["gateway", "daemon", "start"],
        &["gateway"],
        &["prepare-adapter", "--dcc-type", "blender", "--execute"],
        &["search", "sphere"],
        &["update", "check"],
    ] {
        assert!(!leaves_staged_update_alone(&command(args)), "{args:?}");
    }
}

#[test]
fn only_project_free_observations_skip_the_command_path() {
    for args in [
        &["doctor"][..],
        &["list"],
        &["dcc-types"],
        &["health"],
        &["gateway", "status"],
    ] {
        assert!(!is_read_only_inspection(&command(args)), "{args:?}");
    }
}
