//! Only a dedicated gateway may supply identity. No end-user credentials here.
use axum::http::HeaderMap;
use serde::Serialize;
use uuid::Uuid;

#[derive(Serialize)]
pub(crate) struct Identity {
    pub issuer: String,
    pub subject: String,
    pub session_id: Option<String>,
    pub delegated_by: Option<Uuid>,
}

pub(crate) fn gateway_key(secret: &str) -> anyhow::Result<blake3::Hash> {
    if let (Ok(file), Ok(record)) =
        (std::env::var("TARBOX_FILE_GATEWAY_TOKEN"), std::env::var("TARBOX_RECORD_GATEWAY_TOKEN"))
    {
        anyhow::ensure!(file != record, "File and record gateways require distinct tokens");
    }
    anyhow::ensure!(
        secret.len() >= 32
            && secret.bytes().all(|b| b.is_ascii_graphic())
            && ["TARBOX_API_TOKEN", "TARBOX_ADMIN_TOKEN"]
                .iter()
                .all(|name| std::env::var(name).as_deref() != Ok(secret)),
        "Use a dedicated gateway token of at least 32 printable non-space ASCII characters"
    );
    Ok(blake3::hash(format!("Bearer {secret}").as_bytes()))
}

pub(crate) fn trusted(headers: &HeaderMap, expected: blake3::Hash) -> bool {
    let mut values = headers.get_all("authorization").iter();
    matches!(values.next(),Some(v) if blake3::hash(v.as_bytes())==expected)
        && values.next().is_none()
}

impl Identity {
    pub fn read(h: &HeaderMap, tenant: Uuid) -> Option<Self> {
        // Reject ambiguous proxy chains, including comma-folded headers.
        let field = |name: &str| {
            let mut values = h.get_all(name).iter();
            let value = values.next()?.to_str().ok()?;
            (values.next().is_none()
                && (1..=256).contains(&value.len())
                && value.bytes().all(|b| b.is_ascii_graphic() && b != b','))
            .then(|| value.to_owned())
        };
        if Uuid::parse_str(&field("x-tarbox-tenant")?).ok()? != tenant {
            return None;
        }
        let session_id = if h.contains_key("x-tarbox-session") {
            Some(field("x-tarbox-session")?)
        } else {
            None
        };
        let delegated_by = if h.contains_key("x-tarbox-delegated-by") {
            let id = Uuid::parse_str(&field("x-tarbox-delegated-by")?).ok()?;
            if id.is_nil() {
                return None;
            }
            Some(id)
        } else {
            None
        };
        Some(Self {
            issuer: field("x-tarbox-issuer")?,
            subject: field("x-tarbox-subject")?,
            session_id,
            delegated_by,
        })
    }
}
