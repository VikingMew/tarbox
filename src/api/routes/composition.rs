use crate::api::{App, Router, get, handlers::composition::*, post};
use axum::routing::put;
pub(in crate::api) fn routes() -> Router<App> {
    Router::new()
        .route("/tenants/{tenant}/mounts", get(list).put(set).post(add))
        .route("/tenants/{tenant}/mounts/import", post(set))
        .route("/tenants/{tenant}/mounts/export", get(export))
        .route("/tenants/{tenant}/mounts/{id}", put(edit).delete(remove))
        .route("/tenants/{tenant}/mounts/{id}/enable", post(enable))
        .route("/tenants/{tenant}/mounts/{id}/disable", post(disable))
        .route("/tenants/{tenant}/mounts/{id}/snapshot", post(snapshot))
        .route("/tenants/{tenant}/mounts/{id}/restore", post(restore))
        .route("/tenants/{tenant}/mounts/{id}/layers", get(mount_layers))
        .route("/tenants/{tenant}/snapshot", post(batch))
        .route("/tenants/{tenant}/mounts/{id}/publish", post(publish).delete(unpublish))
        .route("/tenants/{tenant}/published-mounts", get(own))
        .route("/published-layers", get(all))
        .route("/published-layers/{name}", get(info))
        .route(
            "/tenants/{tenant}/layers/{id}/publish",
            put(update).post(publish_layer).delete(withdraw),
        )
        .route("/tenants/{tenant}/resolve", get(resolve))
}
