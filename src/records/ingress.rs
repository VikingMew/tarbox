use super::*;
use axum::{extract::Request, middleware::Next};

pub(super) async fn observe(
    State(store): State<Store>,
    mut req: Request,
    next: Next,
) -> Result<Response> {
    let id = Uuid::new_v4();
    let t = store.tenant;
    tracing::info!(tenant=%t,ingress=%id,"record request received");
    sqlx::query("INSERT INTO record_ingress(tenant_id,ingress_id,phase) VALUES($1,$2,'received')")
        .bind(t)
        .bind(id)
        .execute(&store.pool)
        .await?;
    req.extensions_mut().insert(id);
    let mut response = next.run(req).await;
    let status = response.status().as_u16() as i16;
    if status >= 400 {
        tracing::warn!(tenant=%t,ingress=%id,status,"record request rejected");
    }
    // A missing response leaves an open request for reconciliation. Do
    // not contradict an already committed operation with a spurious failure.
    if let Err(e) = sqlx::query(
        "INSERT INTO record_ingress(tenant_id,ingress_id,phase,status) VALUES($1,$2,'response',$3)",
    )
    .bind(t)
    .bind(id)
    .bind(status)
    .execute(&store.pool)
    .await
    {
        tracing::error!(tenant=%t,ingress=%id,status,error=%e,"record response evidence unavailable");
    }
    response.headers_mut().insert("x-tarbox-ingress", id.to_string().parse().expect("UUID header"));
    Ok(response)
}
