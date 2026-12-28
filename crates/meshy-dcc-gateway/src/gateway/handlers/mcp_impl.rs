use super::*;
use crate::gateway::capability::parse_slug;
use crate::gateway::response_codec::{
    ResponseFormat, TOON_MIME, compact_call_batch_payload, compact_describe_payload,
    compact_search_payload, encode_response, explicit_format, token_telemetry_for_response,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use std::time::{Duration, Instant};

/// Log when gateway `/mcp` dispatch exceeds this threshold (issue #1009).
const GATEWAY_MCP_SLOW_DISPATCH_MS: u128 = 250;

/// Server-side deadline for `initialize` before returning `gateway-busy` (#1009).
const GATEWAY_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_INLINE_IMAGE_BASE64_BYTES: usize = 32 * 1024 * 1024;
const NATIVE_IMAGE_PLACEHOLDER: &str = "<omitted; see native MCP image content>";
const INVALID_IMAGE_PLACEHOLDER: &str = "<omitted; invalid inline image data>";

fn log_gateway_mcp_slow_dispatch(started: Instant, method: &str) {
    let elapsed_ms = started.elapsed().as_millis();
    if elapsed_ms > GATEWAY_MCP_SLOW_DISPATCH_MS {
        tracing::warn!(
            elapsed_ms = elapsed_ms as u64,
            method = method,
            "gateway MCP dispatch slow"
        );
    }
}

/// Extract native images embedded in an MCP tool-call result JSON payload.
///
/// DCC tool servers can embed images in two ways inside a JSON response body:
///
/// ## 1. MCP image content blocks
///
/// An element of a `"content"` array whose `"type"` is `"image"`
/// (case-insensitive) is treated as a native image; an object saying
/// `"type": "image"` anywhere else is tool data and is left untouched.
/// The `"data"` value is replaced with
/// `NATIVE_IMAGE_PLACEHOLDER` in the returned text so the payload remains
/// valid UTF-8 JSON, and the full image object is appended to the returned
/// `Vec<Value>` for separate MCP content transport.
///
/// ## 2. `__rich__` sidecar objects
///
/// A JSON object may carry a `"__rich__"` key whose value is an object with
/// the shape `{ "kind": "image", "data": "<base64>", "mime": "<mime-type>" }`.
/// This is the **`__rich__` protocol**: a skill-server–to–gateway convention
/// that allows a DCC tool to attach a native image to any response object
/// without changing the object's primary schema.  The gateway strips the
/// `"__rich__"` sidecar from the serialized text (its `"data"` is replaced
/// with `NATIVE_IMAGE_PLACEHOLDER`) and promotes the image content to the
/// MCP `content` list alongside the text.
///
/// Both extraction paths recurse into nested arrays and objects.  The
/// `__rich__` key itself is never recursed into (only the top-level
/// `"__rich__"` on each object is inspected).
fn extract_native_rich_images(text: String) -> (String, Vec<Value>) {
    let Ok(mut payload) = serde_json::from_str::<Value>(&text) else {
        return (text, Vec::new());
    };
    let mut images = Vec::new();
    if !extract_native_rich_images_from_value(&mut payload, &mut images) {
        return (text, images);
    }
    let safe_text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    (safe_text, images)
}

fn extract_native_rich_images_from_value(value: &mut Value, images: &mut Vec<Value>) -> bool {
    match value {
        Value::Object(object) => {
            let mut extracted = false;
            // Only MCP content blocks are images; any other object saying
            // `"type": "image"` is tool data (a Material Maker image node).
            if let Some(Value::Array(blocks)) = object.get_mut("content") {
                for block in blocks.iter_mut().filter_map(Value::as_object_mut) {
                    if block
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.eq_ignore_ascii_case("image"))
                    {
                        let mime_key = if block.contains_key("mimeType") {
                            "mimeType"
                        } else {
                            "mime_type"
                        };
                        extracted |= extract_native_image(block, mime_key, images);
                    }
                }
            }
            if let Some(rich) = object.get_mut("__rich__").and_then(Value::as_object_mut) {
                extracted |= extract_native_rich_image(rich, images);
            }
            for (key, child) in object.iter_mut() {
                if key != "__rich__" {
                    extracted |= extract_native_rich_images_from_value(child, images);
                }
            }
            extracted
        }
        Value::Array(items) => {
            let mut extracted = false;
            for item in items {
                extracted |= extract_native_rich_images_from_value(item, images);
            }
            extracted
        }
        _ => false,
    }
}

fn extract_native_rich_image(
    rich: &mut serde_json::Map<String, Value>,
    images: &mut Vec<Value>,
) -> bool {
    if rich.get("kind").and_then(Value::as_str) != Some("image") {
        return false;
    }

    extract_native_image(rich, "mime", images)
}

fn extract_native_image(
    image: &mut serde_json::Map<String, Value>,
    mime_key: &str,
    images: &mut Vec<Value>,
) -> bool {
    let data = image.remove("data");
    image.insert(
        "data".to_string(),
        Value::String(INVALID_IMAGE_PLACEHOLDER.to_string()),
    );
    let encoded = match data {
        Some(Value::String(data)) => data,
        Some(_) => {
            record_native_image_error(image, "image data must be a base64 string");
            return true;
        }
        None => {
            record_native_image_error(image, "missing image data");
            return true;
        }
    };
    let Some(mime_type) = image
        .get(mime_key)
        .and_then(Value::as_str)
        .map(|mime| mime.trim().to_ascii_lowercase())
        .filter(|mime| {
            matches!(
                mime.as_str(),
                "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
            )
        })
    else {
        record_native_image_error(image, "unsupported or missing image MIME type");
        return true;
    };
    let encoded = encoded.trim();
    if encoded.is_empty() {
        record_native_image_error(image, "image data is empty");
        return true;
    }
    if encoded.len() > MAX_INLINE_IMAGE_BASE64_BYTES {
        record_native_image_error(image, "inline image exceeds the 32 MiB base64 limit");
        return true;
    }
    match BASE64_STANDARD.decode(encoded) {
        Ok(bytes) if !bytes.is_empty() => {}
        Ok(_) => {
            record_native_image_error(image, "decoded image data is empty");
            return true;
        }
        Err(_) => {
            record_native_image_error(image, "invalid base64 image data");
            return true;
        }
    }

    image.insert(
        "data".to_string(),
        Value::String(NATIVE_IMAGE_PLACEHOLDER.to_string()),
    );
    image.remove("native_image_error");
    images.push(json!({
        "type": "image",
        "data": encoded,
        "mimeType": mime_type,
    }));
    true
}

fn record_native_image_error(rich: &mut serde_json::Map<String, Value>, message: &str) {
    rich.insert(
        "native_image_error".to_string(),
        Value::String(message.to_string()),
    );
}

/// Minimal JSON-RPC 2.0 request shape accepted by the gateway `/mcp` endpoint.
#[derive(Debug, Deserialize)]
pub(crate) struct JsonRpcRequest {
    #[allow(dead_code)]
    pub jsonrpc: Option<String>,
    pub id: Option<Value>,
    pub method: String,
    pub params: Option<Value>,
}

/// `POST /mcp` — gateway's own MCP endpoint (facade over every live DCC).
pub async fn handle_gateway_mcp(
    State(gs): State<GatewayState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let dispatch_started = Instant::now();
    let client_session_id = headers
        .get("Mcp-Session-Id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("gw-{}", uuid::Uuid::new_v4().simple()));

    let body_value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(err) => {
            let response = parse_error_response(&client_session_id, format!("Parse error: {err}"));
            log_gateway_mcp_slow_dispatch(dispatch_started, "parse_error");
            return response;
        }
    };

    if let Some(batch) = body_value.as_array() {
        let label = format!("batch[{}]", batch.len());
        let response = handle_batch_request(&gs, &client_session_id, batch, &headers).await;
        log_gateway_mcp_slow_dispatch(dispatch_started, &label);
        return response;
    }

    let req = match serde_json::from_value::<JsonRpcRequest>(body_value) {
        Ok(req) => req,
        Err(err) => {
            let response = parse_error_response(&client_session_id, format!("Parse error: {err}"));
            log_gateway_mcp_slow_dispatch(dispatch_started, "parse_error");
            return response;
        }
    };

    let method_label = req.method.clone();

    if req.id.is_none() {
        handle_notification(&gs, &req, &client_session_id).await;
        log_gateway_mcp_slow_dispatch(dispatch_started, &method_label);
        return StatusCode::ACCEPTED.into_response();
    }

    let response = if let Some(response) =
        dispatch_single_request(&gs, &req, &client_session_id, &headers).await
    {
        let mut response = Json(response).into_response();
        attach_session_header(&mut response, &client_session_id);
        response
    } else {
        StatusCode::ACCEPTED.into_response()
    };
    log_gateway_mcp_slow_dispatch(dispatch_started, &method_label);
    response
}

async fn handle_batch_request(
    gs: &GatewayState,
    client_session_id: &str,
    batch: &[Value],
    headers: &HeaderMap,
) -> Response {
    let mut responses = Vec::with_capacity(batch.len());

    for item in batch {
        let req = match serde_json::from_value::<JsonRpcRequest>(item.clone()) {
            Ok(req) => req,
            Err(_) => {
                responses.push(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {"code": -32700, "message": "Parse error"}
                }));
                continue;
            }
        };

        if req.id.is_none() {
            handle_notification(gs, &req, client_session_id).await;
            continue;
        }

        if let Some(response) = dispatch_single_request(gs, &req, client_session_id, headers).await
        {
            responses.push(response);
        }
    }

    if responses.is_empty() {
        return StatusCode::ACCEPTED.into_response();
    }

    let mut response = Json(responses).into_response();
    attach_session_header(&mut response, client_session_id);
    response
}

fn parse_error_response(client_session_id: &str, message: String) -> Response {
    let mut response = (
        StatusCode::BAD_REQUEST,
        Json(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":message}})),
    )
        .into_response();
    attach_session_header(&mut response, client_session_id);
    response
}

fn attach_session_header(response: &mut Response, client_session_id: &str) {
    if let Ok(header_value) = client_session_id.parse() {
        response
            .headers_mut()
            .insert("Mcp-Session-Id", header_value);
    }
}

/// Dispatch one JSON-RPC request (not notification) and return the response value.
pub(crate) async fn dispatch_single_request(
    gs: &GatewayState,
    req: &JsonRpcRequest,
    session_id: &str,
    headers: &HeaderMap,
) -> Option<Value> {
    let id = req.id.clone()?;
    let id_str = serde_json::to_string(&id).unwrap_or_default();

    let response = match req.method.as_str() {
        "initialize" => Some(handle_initialize_with_timeout(gs, id, req, session_id).await),
        "ping" => Some(json!({"jsonrpc":"2.0","id":id,"result":{}})),
        "notifications/initialized" => Some(json!({"jsonrpc":"2.0","id":id,"result":{}})),
        "tools/list" => Some(handle_tools_list(gs, id, req).await),
        "resources/list" => Some(handle_resources_list(gs, id).await),
        "resources/read" => Some(handle_resources_read(gs, id, req).await),
        "resources/subscribe" => {
            Some(handle_resource_subscription(gs, id, req, session_id, true).await)
        }
        "resources/unsubscribe" => {
            Some(handle_resource_subscription(gs, id, req, session_id, false).await)
        }
        "prompts/list" => Some(handle_prompts_list(gs, id).await),
        "prompts/get" => Some(handle_prompts_get(gs, id, &id_str, req).await),
        "tools/call" => Some(handle_tools_call(gs, id, &id_str, req, session_id, headers).await),
        other => Some(json!({
            "jsonrpc": "2.0", "id": id,
            "error": {"code": -32601, "message": format!("Method not found: {other}")}
        })),
    };
    response.map(|response| apply_mcp_compact_response(req, response))
}

async fn handle_initialize_with_timeout(
    gs: &GatewayState,
    id: Value,
    req: &JsonRpcRequest,
    session_id: &str,
) -> Value {
    match tokio::time::timeout(
        GATEWAY_INITIALIZE_TIMEOUT,
        handle_initialize(gs, id.clone(), req, session_id),
    )
    .await
    {
        Ok(response) => response,
        Err(_) => gateway_busy_initialize_response(id),
    }
}

fn gateway_busy_initialize_response(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": meshy_dcc_jsonrpc::error_codes::GATEWAY_BUSY,
            "message": "gateway-busy: initialize did not complete within 5s; \
                the gateway may be starved by a busy DCC host — retry with fewer \
                concurrent MCP clients or connect directly to a per-instance port",
            "data": {
                "reason": "gateway-busy",
                "timeout_secs": GATEWAY_INITIALIZE_TIMEOUT.as_secs()
            }
        }
    })
}

async fn handle_initialize(
    gs: &GatewayState,
    id: Value,
    req: &JsonRpcRequest,
    session_id: &str,
) -> Value {
    let client_version = req
        .params
        .as_ref()
        .and_then(|params| params.get("protocolVersion"))
        .and_then(|value| value.as_str());
    let negotiated = negotiate_protocol_version(client_version);
    gs.client_attribution
        .record_mcp_initialize(session_id, req.params.as_ref())
        .await;
    match gs.protocol_version.try_write() {
        Ok(mut protocol_version) => {
            *protocol_version = Some(negotiated.to_string());
        }
        Err(_) => {
            tracing::warn!(
                protocol_version = negotiated,
                "gateway initialize: protocol version lock busy; continuing without updating cached value"
            );
        }
    }

    json!({
        "jsonrpc": "2.0", "id": id,
        "result": {
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {"listChanged": true},
                "resources": {"listChanged": true, "subscribe": true},
                "prompts": {"listChanged": true},
                "experimental": {
                    "meshy-dcc": {
                        "compactResponses": {
                            "formats": ["json", "toon"],
                            "default": "json-rpc-json",
                            "request": "Compact-capable clients should set params._meta.response_format=\"toon\" or params._meta.compact=true on high-token requests. Set params._meta.response_format=\"json\" to opt out. The JSON-RPC envelope stays JSON."
                        }
                    }
                }
            },
            "serverInfo": {"name": gs.server_name, "version": gs.server_version},
            "instructions":
                "Meshy DCC Core discovers, opens and controls Blender, Godot, Unity and other DCC apps across projects and processes.\n\
                 \n\
                 tools/list is intentionally bounded. It returns four host gateway\n\
                 workflow tools: search, describe, load_skill, and call, plus lifecycle for project configuration, open/reuse, operation status and safe stop. It never\n\
                 fans out every backend action. Instance registry, diagnostics,\n\
                 and catalog views are MCP resources such as gateway://instances,\n\
                 gateway://diagnostics/*, gateway://catalog, and gateway://docs/agent-workflows.\n\
                 \n\
                 For an application task, use the live host through Core and verify the result with native readback. Reuse the indicated native project, or first inspect the current workspace for a compatible native project; create one with ordinary authorized file/code tools only when none exists. Ask the user when the target is ambiguous. An explicit code-only request may omit host launch.\n\
                 \n\
                 Workflow:\n\
                 0. For project-bound work, use lifecycle configure_project after adapter preparation, then lifecycle start to open or reuse the exact native project. Keep its operation_id and query operation/wait; use the same request_id to reconcile a lost admission reply, never submit duplicate work. Create a missing native project with ordinary authorized file/code tools first.\n\
                 1. Optional: resources/read uri=gateway://instances to inspect live DCCs\n\
                 1b. Optional: resources/read uri=gateway://docs/agent-workflows (MCP+REST patterns, path /v1/dcc/.../call, re-list instances after DCC restart)\n\
                 2. search(kind=\"skill\", ...) then load_skill(skill_name=..., instance_id=... when needed)\n\
                 3. Run one narrow search(kind=\"tool\", ...), then follow the selected hit's next_step. Describe only when requested; schema-free hits can call directly, and correlated load may return compact_schema plus next_step=call. Never put code/python/mel at the call top level\n\
                 4. Optional: call({calls:[{tool_slug, arguments}, ...], stop_on_error?}) for ordered batches (max 25)\n\
                 5. Compact-capable clients should request compact TOON payloads on high-token calls with params._meta.response_format=\"toon\" or params._meta.compact=true; use params._meta.response_format=\"json\" to opt out. JSON-RPC jsonrpc/id/result/error stay JSON.\n\
                 \n\
                 Subscribe to GET /mcp (SSE) for push notifications."
        }
    })
}

fn apply_mcp_compact_response(req: &JsonRpcRequest, response: Value) -> Value {
    if matches!(
        req.method.as_str(),
        "initialize" | "ping" | "notifications/initialized"
    ) {
        return response;
    }
    if !matches!(mcp_requested_response_format(req), ResponseFormat::Toon)
        || response.get("error").is_some()
    {
        return response;
    }

    let Some(result) = response.get("result") else {
        return response;
    };
    let Some(compact_result) = (match req.method.as_str() {
        "tools/call" => compact_mcp_tool_result(req, result),
        _ => compact_mcp_result(result, result),
    }) else {
        return response;
    };

    let mut compact_response = response;
    if let Some(obj) = compact_response.as_object_mut() {
        obj.insert("result".to_string(), compact_result);
    }
    compact_response
}

fn mcp_requested_response_format(req: &JsonRpcRequest) -> ResponseFormat {
    let Some(params) = req.params.as_ref() else {
        return ResponseFormat::Json;
    };

    [
        Some(params),
        params.get("_meta"),
        params.get("meta"),
        params.get("arguments"),
        params.get("arguments").and_then(|args| args.get("_meta")),
        params.get("arguments").and_then(|args| args.get("meta")),
    ]
    .into_iter()
    .flatten()
    .find_map(explicit_format)
    .unwrap_or(ResponseFormat::Json)
}

fn compact_mcp_result(legacy_result: &Value, compact_result: &Value) -> Option<Value> {
    let encoded =
        encode_response(legacy_result, Some(compact_result), ResponseFormat::Toon).ok()?;
    let text = String::from_utf8(encoded.body).ok()?;
    Some(json!({
        "response_format": "toon",
        "mimeType": TOON_MIME,
        "text": text,
        "_meta": mcp_compact_meta(encoded.accounting.to_json(encoded.format))
    }))
}

fn compact_mcp_tool_result(req: &JsonRpcRequest, result: &Value) -> Option<Value> {
    let mut compact_result = result.clone();
    let content = compact_result
        .get_mut("content")
        .and_then(Value::as_array_mut)?;
    let text_content = content
        .iter_mut()
        .find(|entry| entry.get("type").and_then(Value::as_str) == Some("text"))?;
    let legacy_text = text_content.get("text").and_then(Value::as_str)?;
    let legacy_payload =
        serde_json::from_str::<Value>(legacy_text).unwrap_or_else(|_| json!({"text": legacy_text}));
    let compact_payload = compact_tool_text_payload(tool_name_from_request(req), &legacy_payload);
    let encoded = encode_response(
        &legacy_payload,
        Some(&compact_payload),
        ResponseFormat::Toon,
    )
    .ok()?;
    let text = String::from_utf8(encoded.body).ok()?;

    if let Some(obj) = text_content.as_object_mut() {
        obj.insert("mimeType".to_string(), Value::String(TOON_MIME.to_string()));
        obj.insert("text".to_string(), Value::String(text));
    }
    if let Some(obj) = compact_result.as_object_mut() {
        obj.insert(
            "_meta".to_string(),
            mcp_compact_meta(encoded.accounting.to_json(encoded.format)),
        );
    }
    Some(compact_result)
}

fn mcp_tool_token_telemetry(
    req: &JsonRpcRequest,
    result: &Value,
) -> Option<crate::gateway::admin::trace::TokenTelemetry> {
    let text_content = result
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .find(|entry| entry.get("type").and_then(Value::as_str) == Some("text"))?;
    let legacy_text = text_content.get("text").and_then(Value::as_str)?;
    let legacy_payload =
        serde_json::from_str::<Value>(legacy_text).unwrap_or_else(|_| json!({"text": legacy_text}));
    let format = mcp_requested_response_format(req);
    let compact_payload = if matches!(format, ResponseFormat::Toon) {
        Some(compact_tool_text_payload(
            tool_name_from_request(req),
            &legacy_payload,
        ))
    } else {
        None
    };
    token_telemetry_for_response(&legacy_payload, compact_payload.as_ref(), format)
}

fn compact_tool_text_payload(tool_name: Option<&str>, legacy_payload: &Value) -> Value {
    match tool_name {
        Some("search" | "search_tools") => {
            if let Some(hits) = legacy_payload.get("hits").and_then(Value::as_array) {
                // Single-kind path (kind=tool|skill): compact hits array.
                let total = legacy_payload
                    .get("total")
                    .and_then(Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok())
                    .unwrap_or(hits.len());
                compact_search_payload(total, hits)
            } else if legacy_payload.get("tools").is_some()
                || legacy_payload.get("skills").is_some()
            {
                // kind=all path: nested { tools: {hits: [...]}, skills: {skills: [...]} }.
                // The tools/skills subtrees are already compacted in tools.rs;
                // just strip the metadata fields that tools.rs already injected.
                let mut out = serde_json::Map::new();
                for key in &[
                    "search_id",
                    "ranker_version",
                    "index_generation",
                    "tools",
                    "skills",
                ] {
                    if let Some(v) = legacy_payload.get(*key) {
                        out.insert(key.to_string(), v.clone());
                    }
                }
                Value::Object(out)
            } else {
                legacy_payload.clone()
            }
        }
        Some("describe" | "describe_tool")
            if legacy_payload.get("record").is_some() || legacy_payload.get("tool").is_some() =>
        {
            compact_describe_payload(legacy_payload)
        }
        Some("call" | "call_tools") if legacy_payload.get("results").is_some() => {
            compact_call_batch_payload(legacy_payload)
        }
        _ => legacy_payload.clone(),
    }
}

fn tool_name_from_request(req: &JsonRpcRequest) -> Option<&str> {
    req.params
        .as_ref()
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
}

fn mcp_compact_meta(token_accounting: Value) -> Value {
    json!({
        "schema_version": "meshy-dcc.mcp.compact-result.v1",
        "response_format": "toon",
        "token_accounting": token_accounting,
    })
}

async fn handle_tools_list(gs: &GatewayState, id: Value, req: &JsonRpcRequest) -> Value {
    let cursor = req
        .params
        .as_ref()
        .and_then(|params| params.get("cursor"))
        .and_then(|value| value.as_str());
    let result = aggregator::aggregate_tools_list(gs, cursor).await;
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

async fn handle_resources_list(gs: &GatewayState, id: Value) -> Value {
    super::resources::handle_resources_list(gs, id).await
}

async fn handle_resources_read(gs: &GatewayState, id: Value, req: &JsonRpcRequest) -> Value {
    super::resources::handle_resources_read(gs, id, req).await
}

async fn handle_resource_subscription(
    gs: &GatewayState,
    id: Value,
    req: &JsonRpcRequest,
    session_id: &str,
    subscribe: bool,
) -> Value {
    super::resources::handle_resource_subscription(gs, id, req, session_id, subscribe).await
}

async fn handle_tools_call(
    gs: &GatewayState,
    id: Value,
    id_str: &str,
    req: &JsonRpcRequest,
    session_id: &str,
    headers: &HeaderMap,
) -> Value {
    let lifecycle_ingress = Instant::now();
    let tool = req
        .params
        .as_ref()
        .and_then(|params| params.get("name"))
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let args_raw = req
        .params
        .as_ref()
        .and_then(|params| params.get("arguments"))
        .cloned();
    let args = match meshy_dcc_jsonrpc::coerce_tool_arguments_object(args_raw) {
        Ok(v) => v,
        Err(message) => {
            return json!({
                "jsonrpc": "2.0", "id": id,
                "error": {
                    "code": meshy_dcc_jsonrpc::error_codes::INVALID_PARAMS,
                    "message": message
                }
            });
        }
    };
    let meta = req
        .params
        .as_ref()
        .and_then(|params| params.get("_meta"))
        .cloned();
    let agent_context =
        crate::gateway::admin::trace::AgentContext::from_request_parts_with_server_network(
            headers,
            req.params.as_ref(),
            meta.as_ref(),
        );
    let agent_context = gs
        .client_attribution
        .augment_mcp_context(session_id, agent_context)
        .await;
    let trace_context = crate::gateway::admin::trace::TraceContext::from_headers_with_request_id(
        headers,
        id_str.to_string(),
    );
    let first_batch_slug = || {
        args.get("calls")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|obj| obj.get("tool_slug"))
            .and_then(Value::as_str)
    };
    let resolved_slug = match tool {
        "call" => args
            .get("tool_slug")
            .and_then(Value::as_str)
            .or_else(first_batch_slug),
        "call_tool" => args.get("tool_slug").and_then(Value::as_str),
        "call_tools" => first_batch_slug(),
        _ => None,
    };

    {
        let mut pending = gs.pending_calls.write().await;
        pending.insert(
            id_str.to_string(),
            super::super::state::PendingCall {
                agent_context: agent_context
                    .as_ref()
                    .and_then(|c| serde_json::to_value(c).ok()),
                work: tool != "lifecycle"
                    || matches!(
                        args["action"].as_str(),
                        Some("configure_project" | "start" | "stop")
                    ),
                backend_url: String::new(),
                backend_request_id: id_str.to_string(),
            },
        );
    }

    // ── Middleware: BeforeCall ────────────────────────────────────────────
    let mut ctx = crate::gateway::middleware::CallContext::new("tools/call", id_str, args.clone())
        .with_tool_slug(resolved_slug.unwrap_or(tool))
        .with_session_id(session_id)
        .with_transport("mcp")
        .with_agent_context(agent_context)
        .with_trace_context(trace_context);
    if let Some((dcc_type, instance_hint, _)) = resolved_slug.and_then(parse_slug) {
        ctx = ctx.with_backend(dcc_type, instance_hint);
    } else if let Some(dcc_type) = args
        .get("dcc_type")
        .or_else(|| args.get("dcc"))
        .and_then(Value::as_str)
    {
        ctx.dcc_type = Some(dcc_type.to_string());
    }

    // Keep the middleware-approved path for dispatch only. Audit and traffic
    // capture use the redacted copy even when policy rejects the request.
    let before = gs.middleware_chain.run_before(&mut ctx).await;
    let effective_args = if gs.middleware_chain.is_empty() {
        args
    } else {
        ctx.args.clone()
    };
    if tool == "lifecycle" {
        for key in ["project", "dcc_path"] {
            if let Some(path) = ctx.args.get_mut(key) {
                *path = json!(crate::gateway::admin::trace::SENSITIVE_INPUT_PLACEHOLDER);
            }
        }
    }
    if let Err(e) = before {
        let mut pending = gs.pending_calls.write().await;
        pending.remove(id_str);
        let msg = e.to_string();
        crate::gateway::metrics::record_gateway_governance_event(e.governance_category(), e.kind());
        crate::gateway::agent_telemetry::AgentWorkflowEvent::new("gateway.call", "mcp")
            .with_trace_context(Some(&ctx.trace_context))
            .with_agent_context(ctx.agent_context.as_ref())
            .with_session_id(ctx.session_id.as_deref())
            .with_route(
                ctx.tool_slug.as_deref(),
                None,
                ctx.dcc_type.as_deref(),
                ctx.instance_id.as_deref(),
            )
            .with_outcome(false, Some(e.kind()))
            .with_policy_reason(Some(e.governance_category()))
            .emit();
        {
            use crate::gateway::admin::trace::{MAX_INPUT_BYTES, MAX_OUTPUT_BYTES, TracePayload};
            ctx.input_payload = Some(TracePayload::from_input_value(&ctx.args, MAX_INPUT_BYTES));
            let recorded = if tool == "lifecycle" {
                crate::gateway::admin::trace::SENSITIVE_INPUT_PLACEHOLDER
            } else {
                &msg
            };
            ctx.output_payload = Some(TracePayload::from_str(recorded, MAX_OUTPUT_BYTES));
        }
        let rejected_result =
            json!({"content": [{"type": "text", "text": msg.clone()}], "isError": true});
        ctx.token_accounting = mcp_tool_token_telemetry(req, &rejected_result);
        let mut rejected = crate::gateway::middleware::CallResult::from_tuple(&msg, true);
        if let Err(after_err) = gs.middleware_chain.run_after(&ctx, &mut rejected).await {
            tracing::warn!(error = %after_err, "gateway middleware after-call failed for rejected MCP call");
        }
        return json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"content": [{"type": "text", "text": msg}], "isError": true}
        });
    }

    // Capture input after before-middlewares so trace storage sees redacted args.
    {
        use crate::gateway::admin::trace::{MAX_INPUT_BYTES, TracePayload};
        ctx.input_payload = Some(TracePayload::from_input_value(&ctx.args, MAX_INPUT_BYTES));
    }

    emit_mcp_traffic_frame(
        gs,
        &ctx,
        headers,
        McpTrafficFrame {
            id: &id,
            direction: "inbound",
            leg: "client_to_gateway",
            status: None,
            body: json!({
            "jsonrpc": req.jsonrpc.clone().unwrap_or_else(|| "2.0".to_string()),
            "id": id.clone(),
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": ctx.args,
                "_meta": meta.clone(),
            },
            }),
        },
    );

    // Phase 2: backend.execute span
    let dispatch_ns = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    let mut lifecycle_value = None;
    let (raw_text, is_error) = if tool == "lifecycle" {
        let aged_meta = crate::gateway::request_meta::meta_after_elapsed(
            meta.clone(),
            lifecycle_ingress.elapsed(),
        );
        let (value, failed) = crate::gateway::lifecycle::dispatch_value(
            gs,
            &effective_args,
            aged_meta.as_ref(),
            session_id,
            ctx.agent_context.as_ref(),
        )
        .await;
        let text = value.to_string();
        lifecycle_value = Some(value);
        (text, failed)
    } else {
        aggregator::route_tools_call(
            gs,
            tool,
            &effective_args,
            meta.as_ref(),
            Some(session_id),
            Some(&ctx.trace_context),
            ctx.agent_context.as_ref(),
        )
        .await
    };
    let (text, native_images) = extract_native_rich_images(raw_text);
    let recorded = lifecycle_value.as_ref().map(|value| {
        let copy = recorded_lifecycle_reply(&effective_args, value);
        (copy.to_string(), copy)
    });
    let recorded_text = recorded.as_ref().map_or(text.as_str(), |(s, _)| s.as_str());

    crate::gateway::agent_telemetry::emit_mcp_tool_event(
        crate::gateway::agent_telemetry::McpToolTelemetryInput {
            search_telemetry: &gs.search_telemetry,
            tool,
            args: &ctx.args,
            meta: meta.as_ref(),
            trace_context: Some(&ctx.trace_context),
            agent_context: ctx.agent_context.as_ref(),
            session_id: Some(session_id),
            text: recorded_text,
            is_error,
        },
    );

    {
        use crate::gateway::admin::trace::{MAX_OUTPUT_BYTES, TracePayload};
        let response_ns = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let span = ctx
            .trace_context
            .child_span(
                "backend.execute",
                dispatch_ns,
                response_ns.saturating_sub(dispatch_ns),
            )
            .with_attr("tool_slug", tool)
            .with_attr("ok", !is_error);
        // Redact before truncation so a long path cannot leave a partial prefix.
        let payload = TracePayload::from_str(recorded_text, MAX_OUTPUT_BYTES);
        ctx.push_span(crate::gateway::telemetry::capture_timeout_if_truncated(
            span,
            is_error,
            &text,
            payload.truncated,
        ));
        ctx.output_payload = Some(payload);
    }

    // ── Middleware: AfterCall ────────────────────────────────────────────
    let mut call_result = crate::gateway::middleware::CallResult::from_tuple(&text, is_error);
    let audit_result = json!({
        "content": [{"type": "text", "text": call_result.text.clone()}],
        "isError": call_result.is_error,
    });
    ctx.token_accounting = mcp_tool_token_telemetry(req, &audit_result);

    if !gs.middleware_chain.is_empty()
        && let Err(e) = gs.middleware_chain.run_after(&ctx, &mut call_result).await
    {
        let mut pending = gs.pending_calls.write().await;
        pending.remove(id_str);
        let msg = e.to_string();
        return json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"content": [{"type": "text", "text": msg}], "isError": true}
        });
    }

    let retain_native_images = call_result.text == text && call_result.is_error == is_error;
    let (final_text, final_is_error) = call_result.into_tuple();
    let mut content = vec![json!({"type": "text", "text": final_text})];
    if retain_native_images {
        content.extend(native_images);
    }

    {
        let mut pending = gs.pending_calls.write().await;
        pending.remove(id_str);
    }

    let mut response = json!({
        "jsonrpc": "2.0", "id": id,
        "result": {"content": content, "isError": final_is_error}
    });
    // Preserve the typed lifecycle result. A middleware-redacted response must
    // never regain its original unredacted values through structuredContent.
    if retain_native_images && let Some(value) = lifecycle_value {
        response["result"]["structuredContent"] = value;
    }
    let mut captured = response.clone();
    if let Some((saved, value)) = recorded {
        // Both representations must come from the same protected value.
        // Never restore a response that an after-call hook replaced.
        let saved_text = if retain_native_images {
            captured["result"]["structuredContent"] = value;
            saved
        } else {
            crate::gateway::admin::trace::SENSITIVE_INPUT_PLACEHOLDER.to_owned()
        };
        captured["result"]["content"] = json!([{"type":"text","text":saved_text}]);
    }
    emit_mcp_traffic_frame(
        gs,
        &ctx,
        headers,
        McpTrafficFrame {
            id: response.get("id").unwrap_or(&Value::Null),
            direction: "outbound",
            leg: "gateway_to_client",
            status: Some(200),
            body: captured,
        },
    );
    response
}

/// A lifecycle observation may contain a project even when the request only
/// named the operation. Scrub the typed copy before serializing JSON text.
fn recorded_lifecycle_reply(args: &Value, reply: &Value) -> Value {
    use crate::gateway::admin::trace::SENSITIVE_INPUT_PLACEHOLDER;

    let paths = [
        &args["project"],
        &args["dcc_path"],
        &reply["project"],
        &reply["result"]["project"],
        &reply["result"]["project_canonical"],
    ];
    let private = |text: &str| {
        // A new diagnostic can embed an unrelated path or escaped Windows
        // JSON. A separator in a free-form string is enough to omit it.
        text.contains(['/', '\\'])
            || paths
                .iter()
                .filter_map(|v| v.as_str())
                .any(|path| !path.is_empty() && text.contains(path))
    };

    fn scrub(value: &mut Value, private: &impl Fn(&str) -> bool) {
        match value {
            Value::Object(fields) => {
                fields.retain(|key, _| !key.contains(['/', '\\']));
                for (key, child) in fields {
                    if child.is_string()
                        && (matches!(
                            key.as_str(),
                            "project" | "project_canonical" | "binding_key" | "executable"
                        ) || key.ends_with("_path")
                            || key.ends_with("_dir"))
                    {
                        *child = json!(SENSITIVE_INPUT_PLACEHOLDER);
                    } else {
                        scrub(child, private);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    scrub(item, private);
                }
            }
            Value::String(text) if private(text) => *value = json!(SENSITIVE_INPUT_PLACEHOLDER),
            _ => {}
        }
    }

    let mut copy = reply.clone();
    scrub(&mut copy, &private);
    copy
}

struct McpTrafficFrame<'a> {
    id: &'a Value,
    direction: &'static str,
    leg: &'static str,
    status: Option<u16>,
    body: Value,
}

fn emit_mcp_traffic_frame(
    gs: &GatewayState,
    ctx: &crate::gateway::middleware::CallContext,
    headers: &HeaderMap,
    frame: McpTrafficFrame<'_>,
) {
    gs.traffic_capture.emit_json_frame(
        crate::gateway::traffic::TrafficFrame::json(
            crate::gateway::traffic::gateway_source(
                &gs.server_name,
                &gs.server_version,
                &gs.own_host,
                gs.own_port,
            ),
            crate::gateway::traffic::correlation(
                Some(&ctx.trace_context.request_id),
                Some(&ctx.trace_context.trace_id),
                ctx.session_id.as_deref(),
            ),
            frame.direction,
            frame.leg,
            "http",
            frame.body,
        )
        .with_session_id(ctx.session_id.as_deref())
        .with_http(crate::gateway::traffic::http_post(
            "/mcp",
            Some(headers),
            frame.status,
        ))
        .with_mcp(crate::gateway::traffic::mcp_message(
            if frame.direction == "inbound" {
                "request"
            } else {
                "response"
            },
            "tools/call",
            Some(frame.id.clone()),
        )),
    );
}

/// `prompts/list` — fan out to every live backend, namespace entries by
/// instance, and return the merged list (issue #731).
///
/// A zero-backend gateway returns `{"prompts": []}` rather than a
/// `Method not found` so MCP clients can uniformly discover prompts
/// through the facade.
async fn handle_prompts_list(gs: &GatewayState, id: Value) -> Value {
    let result = aggregator::aggregate_prompts_list(gs).await;
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// `prompts/get` — decode the namespaced prompt name and forward to the
/// owning backend (issue #731). Errors are surfaced as JSON-RPC errors
/// with codes matching the resolution failure (`-32602` for routing,
/// `-32000` for backend failure).
async fn handle_prompts_get(
    gs: &GatewayState,
    id: Value,
    id_str: &str,
    req: &JsonRpcRequest,
) -> Value {
    let name = req
        .params
        .as_ref()
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if name.is_empty() {
        return json!({
            "jsonrpc": "2.0", "id": id,
            "error": {
                "code": -32602,
                "message": "prompts/get requires a non-empty 'name' parameter"
            }
        });
    }
    let arguments = req
        .params
        .as_ref()
        .and_then(|p| p.get("arguments"))
        .cloned();

    match aggregator::route_prompts_get(gs, name, arguments, Some(id_str.to_string())).await {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(e) => json!({
            "jsonrpc": "2.0", "id": id,
            "error": {"code": e.code(), "message": e.message()}
        }),
    }
}

#[cfg(test)]
#[path = "mcp_impl_tests.rs"]
mod tests;
