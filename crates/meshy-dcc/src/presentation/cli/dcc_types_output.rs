use std::path::Path;

use serde_json::Value;

pub(super) async fn run(
    catalog: Option<&Path>,
    dcc_type: Option<&str>,
    offline: bool,
    project: Option<&Path>,
) -> anyhow::Result<Value> {
    meshy_dcc_ops::connectors::list_dcc_types(catalog, dcc_type, offline, project).await
}
