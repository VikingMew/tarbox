//! OpenAPI request contracts for the two ordinary HTTP listeners.
use axum::Json;
use serde_json::{Value, json};

fn field(name: &str) -> Value {
    match name {
        "id" | "layer_id" | "tenant" | "owner_tenant_id" | "source_layer_id"
        | "source_mount_id" | "source_tenant_id" => json!({"type":"string","format":"uuid"}),
        "layer_ids" => {
            json!({"type":"array","items":{"type":"string","format":"uuid"},"minItems":2})
        }
        "start_time" | "end_time" | "before_time" => json!({"type":"string","format":"date-time"}),
        "uid" | "limit" | "before_id" => json!({"type":"integer"}),
        "mounts" => json!({"type":"array","items":{"type":"object"}}),
        "allowed_tenants" => json!({"type":"array","items":field("id")}),
        "metadata" => json!({}),
        "mode" => json!({"enum":["ro","rw","cow"]}),
        "ascending" | "text_file_only" | "anomalies" | "success" | "enabled" | "is_file"
        | "skip_unchanged" => json!({"type":"boolean"}),
        _ => json!({"type":"string"}),
    }
}

fn schema(admin: bool) -> Value {
    let mut doc = json!({"openapi":"3.1.0","info":{"title":if admin{"Tarbox tenant administration"}else{"Tarbox filesystem"},"version":env!("CARGO_PKG_VERSION")},
        "security":[{"bearer":[]}],"components":{"securitySchemes":{"bearer":{"type":"http","scheme":"bearer"}}},"paths":{}});
    let mut route = |method: &str, url: &str, query: &str, body: &str, status: &str| {
        let mut params = vec![];
        for part in url.split('/').filter(|p| p.starts_with('{')) {
            let key = part.trim_matches(['{', '}']);
            params.push(json!({"in":"path","name":key,"required":true,"schema":field(key)}));
        }
        for raw in query.split_whitespace() {
            let name = raw.trim_end_matches('?');
            let ty = if matches!(name, "from" | "to") { field("id") } else { field(name) };
            params.push(json!({"in":"query","name":name,"required":raw==name,"schema":ty}));
        }
        let mut op = json!({"parameters":params,"responses":{(status):{"description":"Success"},"default":{"description":"Request rejected or backend error"}}});
        if url == "/health" {
            op["security"] = json!([]);
        }
        if body == "binary" {
            op["requestBody"] = json!({"content":{"application/octet-stream":{"schema":{"type":"string","format":"binary"}}}});
        } else if !body.is_empty() {
            let mut props = json!({});
            let mut required = vec![];
            for raw in body.split_whitespace() {
                let name = raw.trim_end_matches('?');
                if raw == name {
                    required.push(name)
                }
                props[name] = if name == "mounts" && url.ends_with("/snapshot") {
                    json!({"type":"array","items":{"type":"string"}})
                } else {
                    field(name)
                };
            }
            op["requestBody"] = json!({"required":true,"content":{"application/json":{"schema":{"type":"object","properties":props,"required":required}}}});
        }
        let mime = match url {
            "/fs/read" | "/files/content" => "application/octet-stream",
            "/files/diff" | "/health" => "text/plain",
            "/audit/metrics" => "text/plain",
            "/audit/stream" => "text/event-stream",
            _ => "application/json",
        };
        op["responses"]["default"]["content"]["application/json"] = json!({"schema":{"type":"object","required":["status","error"],"properties":{"status":{"type":"integer"},"error":{"type":"string"}}}});
        if status != "204" {
            op["responses"][status]["content"][mime] = json!({"schema":{}})
        }
        doc["paths"][url][method] = op;
    };
    if admin {
        route("get", "/tenants", "", "", "200");
        route("post", "/tenants", "", "name", "201");
        route("get", "/tenants/{id}", "", "", "200");
        route("delete", "/tenants/{id}", "", "name", "204");
    } else {
        let mounts = "/tenants/{tenant}/mounts";
        route("get", mounts, "", "", "200");
        route("put", mounts, "", "mounts", "200");
        route(
            "post",
            mounts,
            "",
            "name? virtual_path? path? source? source_type? mode enabled? is_file? host_path? published_layer_name? source_mount_id? source_layer_id? source_tenant_id? source_subpath? metadata?",
            "200",
        );
        route("post", "/tenants/{tenant}/mounts/import", "", "mounts", "200");
        route("get", "/tenants/{tenant}/mounts/export", "", "", "200");
        route("put", "/tenants/{tenant}/mounts/{id}", "", "mode? enabled? metadata?", "200");
        route("delete", "/tenants/{tenant}/mounts/{id}", "", "", "204");
        for action in ["enable", "disable"] {
            route("post", &format!("{mounts}/{{id}}/{action}"), "", "", "200");
        }
        route("post", "/tenants/{tenant}/mounts/{mount}/snapshot", "", "name description?", "200");
        route("post", "/tenants/{tenant}/mounts/{mount}/restore", "", "layer_id", "200");
        route("get", "/tenants/{tenant}/mounts/{mount}/layers", "", "", "200");
        route("post", "/tenants/{tenant}/snapshot", "", "name mounts? skip_unchanged?", "200");
        route(
            "post",
            "/tenants/{tenant}/mounts/{mount}/publish",
            "",
            "publish_name description? target layer_id? scope allowed_tenants?",
            "200",
        );
        route("delete", "/tenants/{tenant}/mounts/{mount}/publish", "", "", "204");
        route("get", "/tenants/{tenant}/published-mounts", "", "", "200");
        route("get", "/published-layers", "scope? owner_tenant_id?", "", "200");
        route("get", "/published-layers/{name}", "", "", "200");
        route(
            "put",
            "/tenants/{tenant}/layers/{id}/publish",
            "",
            "description? scope? allowed_tenants?",
            "200",
        );
        route(
            "post",
            "/tenants/{tenant}/layers/{id}/publish",
            "",
            "publish_name description? scope allowed_tenants?",
            "200",
        );
        route("delete", "/tenants/{tenant}/layers/{id}/publish", "", "", "204");
        route("get", "/tenants/{tenant}/resolve", "path", "", "200");
        for path in [
            "/health",
            "/system/status",
            "/system/metrics",
            "/layers",
            "/layers/current",
            "/layers/{id}",
            "/layers/{id}/changes",
        ] {
            route("get", path, "", "", "200");
        }
        for path in ["/fs/stat", "/fs/list", "/fs/read", "/files/history"] {
            route("get", path, "path", "", "200");
        }
        for path in ["/fs/create", "/fs/mkdir"] {
            route("post", path, "path", "", "200");
        }
        for path in ["/fs/copy", "/fs/rename"] {
            route("post", path, "", "from to", "204");
        }
        route("post", "/fs/write", "path", "binary", "204");
        route("delete", "/fs/remove", "path", "", "204");
        route("get", "/files/content", "path layer_id?", "", "200");
        route("get", "/files/diff", "path from to?", "", "200");
        route("post", "/layers/checkpoint", "", "name description?", "200");
        route("post", "/layers/switch", "", "layer_id", "200");
        route("post", "/layers/squash", "", "layer_ids new_name new_description?", "200");
        route("delete", "/layers/{id}", "", "", "204");
        route("post", "/system/cache/flush", "", "", "204");
        route(
            "get",
            "/audit/query",
            "start_time? end_time? operation? uid? path_pattern? success? limit? before_time? before_id? ascending? text_file_only?",
            "",
            "200",
        );
        route("get", "/audit/stream", "operation? uid? success?", "", "200");
        route(
            "get",
            "/audit/analysis",
            "start_time end_time group_by? bucket? anomalies?",
            "",
            "200",
        );
        route("get", "/audit/metrics", "", "", "200");
        route("get", "/audit/stats", "start_time end_time", "", "200");
        route("get", "/audit/user-activity", "uid time_range?", "", "200");
    }
    doc
}
pub(super) async fn files() -> Json<Value> {
    Json(schema(false))
}
pub(super) async fn tenants() -> Json<Value> {
    Json(schema(true))
}
