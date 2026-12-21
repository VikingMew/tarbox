use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
pub(super) struct Error(anyhow::Error);
impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Self(e)
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let msg = self.0.to_string();
        let lower = msg.to_lowercase();
        let (code, msg) = match self.0.downcast_ref::<sqlx::Error>() {
            Some(sqlx::Error::RowNotFound) => (StatusCode::NOT_FOUND, "Not found".into()),
            Some(sqlx::Error::Database(db))
                if db.is_unique_violation() || db.is_foreign_key_violation() =>
            {
                (StatusCode::CONFLICT, "Conflicting mount, layer or publication".into())
            }
            Some(sqlx::Error::Database(db)) if db.code().as_deref() == Some("P0001") => {
                (StatusCode::BAD_REQUEST, "Invalid layer operation".into())
            }
            Some(_) => {
                tracing::error!(error=%self.0,"Composition storage error");
                (StatusCode::INTERNAL_SERVER_ERROR, "Storage failure".into())
            }
            None if lower.contains("denied") => (StatusCode::FORBIDDEN, "Access denied".into()),
            None if lower.contains("not found") || lower.contains("no mount") => {
                (StatusCode::NOT_FOUND, msg)
            }
            None if ["conflict", "duplicate", "already", "exists"]
                .iter()
                .any(|v| lower.contains(v)) =>
            {
                (StatusCode::CONFLICT, msg)
            }
            None => (StatusCode::BAD_REQUEST, msg),
        };
        (code, Json(json!({"error":msg}))).into_response()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    macro_rules! check {
        ($name:ident,$msg:literal,$status:literal) => {
            #[test]
            fn $name() {
                assert_eq!(Error(anyhow::anyhow!($msg)).into_response().status(), $status);
            }
        };
    }
    check!(conflict, "MountPathConflict", 409);
    check!(duplicate, "PublishNameExists", 409);
    check!(denied, "Access denied", 403);
    check!(missing, "Mount not found", 404);
    check!(unknown, "No mount entry", 404);
    check!(invalid, "Invalid publication target", 400);
    check!(bad_source, "Invalid mount source", 400);
    #[test]
    fn row_missing() {
        assert_eq!(Error(sqlx::Error::RowNotFound.into()).into_response().status(), 404);
    }
    #[test]
    fn no_connections() {
        assert_eq!(Error(sqlx::Error::PoolTimedOut.into()).into_response().status(), 500);
    }
}
