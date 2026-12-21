use anyhow::Result;
use tarbox::{
    composition::catalog::Catalog, storage::models::published_mount::PublishedMountFilter,
};
pub(crate) fn print(v: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}
pub(crate) async fn list(c: &Catalog<'_>, filter: PublishedMountFilter, json: bool) -> Result<()> {
    let rows = c.list(filter).await?;
    if json {
        return print(&rows);
    }
    println!("MOUNT\tPUBLISH_NAME\tTARGET\tSCOPE\tPUBLISHED");
    for row in rows {
        println!(
            "{}",
            ["mount_name", "publish_name", "target_type", "scope", "published_at"]
                .map(|k| row[k].as_str().unwrap_or_default())
                .join("\t")
        )
    }
    Ok(())
}
