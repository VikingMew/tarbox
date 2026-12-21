use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tarbox::{api::router, storage::*};
use tower::ServiceExt;
use uuid::Uuid;

struct Client {
    app: Router,
    t: Uuid,
}
impl Client {
    async fn new(pool: &PgPool) -> Self {
        let t = TenantOperations::new(pool)
            .create(CreateTenantInput { tenant_name: Uuid::new_v4().to_string() })
            .await
            .unwrap()
            .tenant_id;
        Self { app: router(pool.clone(), t, "token").unwrap(), t }
    }
    async fn call(&self, verb: &str, path: &str, body: Value, status: u16) -> Value {
        let path = path.replace("@", &format!("/tenants/{}", self.t));
        let r = Request::builder()
            .method(verb)
            .uri(&path)
            .header("authorization", "Bearer token")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(r).await.unwrap();
        let code = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        assert_eq!(code, status, "{verb} {path} {}", String::from_utf8_lossy(&bytes));
        if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() }
    }
    async fn get(&self, url: &str) -> Value {
        self.call("GET", url, Value::Null, 200).await
    }
    async fn post(&self, url: &str, b: Value) -> Value {
        self.call("POST", url, b, 200).await
    }
    async fn live(&self) -> Value {
        self.post("@/mounts/a/publish", live()).await
    }
    async fn snap(&self) -> Value {
        self.post("@/mounts/a/snapshot", json!({"name":"v1"})).await
    }
}
fn live() -> Value {
    json!({"publish_name":"shared","target":"working_layer","scope":"public"})
}
fn work(name: &str) -> Value {
    json!({"name":name,"virtual_path":format!("/{name}"),"source_type":"working_layer","mode":"rw"})
}
macro_rules! case{
 ($name:ident,|$c:ident,$other:ident,$id:ident|$body:block)=>{
 #[sqlx::test]
 async fn $name(pool:PgPool){
 let $c=Client::new(&pool).await;
 let $other=Client::new(&pool).await;
 let result=$c.call("PUT","@/mounts",json!({"mounts":[work("a"),work("b")]}),200).await;
 let $id=result["mounts"][0]["mount_entry_id"].as_str().unwrap();
 $body
 }
 }
}
case!(list, |c, _o, _id| {
    assert_eq!(c.get("@/mounts").await["mounts"].as_array().unwrap().len(), 2);
});
case!(replace, |c, _o, id| {
    let r = c.call("PUT", "@/mounts", json!({"mounts":[work("a")]}), 200).await;
    assert_eq!(r["mounts"][0]["mount_entry_id"], id);
});
case!(add, |c, _o, _id| {
    assert_eq!(c.post("@/mounts", work("c")).await["name"], "c");
});
case!(nested, |c, _o, _id| {
    let mut req = work("c");
    req["virtual_path"] = json!("/a/sub");
    c.call("POST", "@/mounts", req, 409).await;
});
case!(bad_mode, |c, _o, _id| {
    let mut req = work("c");
    req["mode"] = json!("cow");
    c.call("POST", "@/mounts", req, 400).await;
});
case!(import, |c, _o, _id| {
    let r = c
        .post(
            "@/mounts/import",
            json!({"mounts":[{"path":"/x","source":"working_layer","mode":"rw","enabled":false}]}),
        )
        .await;
    assert_eq!(r["mounts"][0]["enabled"], false);
});
case!(export, |c, _o, _id| {
    let r = c.get("@/mounts/export").await;
    assert_eq!(r["mounts"][0]["source"], "working_layer");
    c.post("@/mounts/import", r).await;
});
case!(edit, |c, _o, id| {
    let r = c
        .call("PUT", &format!("@/mounts/{id}"), json!({"mode":"ro","metadata":{"x":1}}), 200)
        .await;
    assert_eq!(r["mode"], "ro");
    assert_eq!(r["metadata"]["x"], 1);
});
case!(delete, |c, _o, id| {
    c.call("DELETE", &format!("@/mounts/{id}"), Value::Null, 204).await;
    assert_eq!(c.get("@/mounts").await["mounts"].as_array().unwrap().len(), 1);
});
case!(toggle, |c, _o, id| {
    for (op, b) in [("disable", false), ("enable", true)] {
        assert_eq!(c.post(&format!("@/mounts/{id}/{op}"), Value::Null).await["enabled"], b)
    }
});
case!(resolve, |c, _o, id| {
    let r = c.get("@/resolve?path=/a/x").await;
    assert_eq!(r["resolved"]["mount_entry_id"], id);
    assert_eq!(r["resolved"]["relative_path"], "x");
});
case!(unresolved, |c, _o, _id| {
    c.call("GET", "@/resolve?path=/unknown", Value::Null, 404).await;
});
case!(wrong_tenant, |c, o, id| {
    o.call("DELETE", &format!("/tenants/{}/mounts/{id}", c.t), Value::Null, 403).await;
    o.call("DELETE", &format!("@/mounts/{id}"), Value::Null, 404).await;
});
case!(snapshot, |c, _o, id| {
    let r = c.snap().await;
    assert_eq!(r["mount_entry_id"], id);
    assert_ne!(r["layer_id"], r["working_layer_id"]);
});
case!(missing, |c, _o, _id| {
    c.call("POST", "@/mounts/x/snapshot", json!({"name":"v"}), 404).await;
});
case!(same_name, |c, _o, _id| {
    c.snap().await;
    c.call("POST", "@/mounts/a/snapshot", json!({"name":"v1"}), 409).await;
});
case!(multiple, |c, _o, _id| {
    let r = c.post("@/snapshot", json!({"name":"v","mounts":["a","b"]})).await;
    assert!(r["snapshots"].as_array().unwrap().iter().all(|v| v["layer_id"].is_string()));
});
case!(all, |c, _o, _id| {
    let r = c.post("@/snapshot", json!({"name":"v"})).await;
    assert_eq!(r["snapshots"].as_array().unwrap().len(), 2);
});
case!(partial, |c, _o, _id| {
    c.post("/fs/create?path=/a/file", Value::Null).await;
    let r = c.post("@/snapshot", json!({"name":"v","skip_unchanged":true})).await;
    for v in r["snapshots"].as_array().unwrap() {
        assert_eq!(v["skipped"], v["mount_name"] == "b")
    }
});
case!(atomic, |c, _o, _id| {
    let old = c.get("@/mounts").await;
    c.call("POST", "@/snapshot", json!({"name":"v","mounts":["a","missing"]}), 404).await;
    assert_eq!(old, c.get("@/mounts").await);
});
case!(restore, |c, _o, _id| {
    let r = c.snap().await;
    let new = c.post("@/mounts/a/restore", json!({"layer_id":r["layer_id"]})).await;
    assert_eq!(new["parent_layer_id"], r["layer_id"]);
});
case!(publish, |c, _o, _id| {
    assert_eq!(c.live().await["target_type"], "working_layer");
});
case!(fixed, |c, _o, _id| {
    let id = c.snap().await["layer_id"].clone();
    let r = c
        .post(
            "@/mounts/a/publish",
            json!({"publish_name":"s","scope":"public","target":"layer","layer_id":id}),
        )
        .await;
    assert_eq!(r["layer_id"], id);
});
case!(duplicate, |c, _o, _id| {
    c.live().await;
    c.call("POST", "@/mounts/b/publish", live(), 409).await;
});
case!(unpublish, |c, o, _id| {
    c.live().await;
    c.call("DELETE", "@/mounts/a/publish", Value::Null, 204).await;
    o.call("GET", "/published-layers/shared", Value::Null, 404).await;
});
case!(discovery, |c, o, _id| {
    c.live().await;
    assert_eq!(
        o.get("/published-layers?scope=public").await["published_layers"][0]["tenant_id"],
        c.t.to_string()
    );
});
case!(owner_filter, |c, o, _id| {
    c.live().await;
    let url = format!("/published-layers?owner_tenant_id={}", o.t);
    assert_eq!(o.get(&url).await["published_layers"], json!([]));
});
case!(own, |c, o, _id| {
    c.live().await;
    assert_eq!(c.get("@/published-mounts").await["published_mounts"][0]["mount_name"], "a");
    assert_eq!(o.get("@/published-mounts").await["published_mounts"], json!([]));
});
case!(public_access, |c, o, _id| {
    c.live().await;
    o.post(
        "@/mounts",
        json!({"name":"share","path":"/share","mode":"ro","source":"published:shared"}),
    )
    .await;
    assert_eq!(
        o.get("@/resolve?path=/share").await["resolved"]["source_tenant_id"],
        c.t.to_string()
    );
});
case!(access_denied, |c, o, _id| {
    let mut req = live();
    req["scope"] = json!("allow_list");
    c.post("@/mounts/a/publish", req).await;
    o.call("GET", "/published-layers/shared", Value::Null, 403).await;
    o.call("POST", "@/mounts", json!({"path":"/x","mode":"ro","source":"published:shared"}), 403)
        .await;
});
case!(update_scope, |c, o, _id| {
    let r = c.live().await;
    let path = format!("@/layers/{}/publish", r["layer_info"]["layer_id"].as_str().unwrap());
    c.call("PUT", &path, json!({"scope":"allow_list","allowed_tenants":[o.t]}), 200).await;
    assert!(o.get("/published-layers/shared").await["allowed_tenants"].is_null());
});
case!(layer_publication_alias, |c, o, _id| {
    let id = c.snap().await["layer_id"].as_str().unwrap().to_owned();
    let url = format!("@/layers/{id}/publish");
    c.post(&url, json!({"publish_name":"frozen","scope":"public"})).await;
    let r = o
        .post("@/mounts", json!({"path":"/data","mode":"ro","published_layer_name":"frozen"}))
        .await;
    assert_eq!(r["published_layer_name"], "frozen");
    assert_eq!(c.get("@/mounts/a/layers").await["layers"].as_array().unwrap().len(), 3);
    c.call("DELETE", &url, Value::Null, 204).await;
    o.call("GET", "/fs/stat?path=/data", Value::Null, 403).await;
});
case!(published_by_tenant_layer, |c, o, _id| {
    let id = c.snap().await["layer_id"].clone();
    let dto = json!({"name":"models","virtual_path":"/models","mode":"ro","source_type":"layer","source_tenant_id":c.t,"source_layer_id":id});
    o.call("POST", "@/mounts", dto.clone(), 403).await;
    c.post(
        "@/mounts/a/publish",
        json!({"publish_name":"bert","target":"layer","layer_id":id,"scope":"public"}),
    )
    .await;
    o.post("@/mounts", dto).await;
    assert_eq!(o.get("@/resolve?path=/models").await["resolved"]["source_layer_id"], id);
});
case!(openapi, |c, _o, _id| {
    let doc = c.get("/openapi.json").await;
    assert_eq!(doc["paths"]["/tenants/{tenant}/mounts"]["get"]["parameters"][0]["name"], "tenant");
    assert!(doc["paths"]["/published-layers"]["get"].is_object());
});

case!(snapshot_history, |c, _o, _id| {
    c.post("/fs/create?path=/a/file", Value::Null).await;
    let id = c.snap().await["layer_id"].clone();
    let history = c.get("/files/history?path=/a/file").await;
    assert_eq!(history[0]["layer_id"], id);
    assert_eq!(c.get("/files/history?path=/b/file").await, json!([]));
});
