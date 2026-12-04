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

#[test]
fn the_gateway_launcher_strips_the_request_the_updater_defines() {
    assert_eq!(
        meshy_dcc_gateway_ensure::LEAVE_STAGED_UPDATE_ENV,
        meshy_dcc_updater::leave_staged::LEAVE_STAGED_UPDATE_ENV
    );
}

#[test]
fn only_helper_invocations_honour_an_inherited_request() {
    let parse = |args: &[&str]| {
        Args::try_parse_from(std::iter::once("meshy-dcc").chain(args.iter().copied()))
    };
    assert!(is_staged_update_helper(&parse(&["--version"])));
    assert!(is_staged_update_helper(&parse(&[
        "gateway", "--port", "29999"
    ])));
    for args in [
        &["--help"][..],
        &["call", "blender.abcd1234.x", "--json", "{}"],
        &["gateway", "restart"],
        &["gateway", "start"],
        &["install", "--dcc-type", "blender"],
        &["update", "apply", "--yes"],
        // A foreground check acts like any command; only the background one helps.
        &["update", "check"],
    ] {
        assert!(!is_staged_update_helper(&parse(args)), "{args:?}");
    }
}
