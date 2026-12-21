//! Copy-on-Write (COW) handler module.
//!
//! Implements write-time copy semantics for both binary and text files.
//! Binary files use block-level COW, text files use line-level diff.

use anyhow::Result;
#[cfg(test)]
use similar::ChangeTag;
use similar::TextDiff;
use sqlx::{PgConnection, PgPool};

use crate::layer::detection::{FileTypeDetector, FileTypeInfo, LineEnding, TextEncoding};
use crate::storage::{ChangeType, TextBlock, TextBlockOperations, TextFileMetadata, TextLineMap};
use crate::types::{InodeId, LayerId, TenantId};

/// Result of a COW operation.
#[derive(Debug)]
pub struct CowResult {
    /// The change type (Add, Modify).
    pub change_type: ChangeType,
    /// Size delta (bytes changed).
    pub size_delta: i64,
    /// Text changes if applicable.
    pub text_changes: Option<TextChanges>,
    /// Whether the file is stored as text.
    pub is_text: bool,
}

/// Text file change statistics.
#[derive(Debug, Clone)]
pub struct TextChanges {
    pub lines_added: i32,
    pub lines_deleted: i32,
    pub lines_modified: i32,
    pub total_lines: i32,
}

impl TextChanges {
    /// Convert to JSON value.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "lines_added": self.lines_added,
            "lines_deleted": self.lines_deleted,
            "lines_modified": self.lines_modified,
            "is_text_file":true,"old_line_count":self.total_lines-self.lines_added+self.lines_deleted,
            "new_line_count":self.total_lines,"total_lines": self.total_lines
        })
    }
}

/// COW handler for managing copy-on-write operations.
pub struct CowHandler<'a> {
    pool: &'a PgPool,
    tenant_id: TenantId,
    current_layer_id: LayerId,
    detector: FileTypeDetector,
}

impl<'a> CowHandler<'a> {
    /// Create a new COW handler.
    pub fn new(pool: &'a PgPool, tenant_id: TenantId, current_layer_id: LayerId) -> Self {
        Self { pool, tenant_id, current_layer_id, detector: FileTypeDetector::new() }
    }

    /// Write data to a file with COW semantics.
    ///
    /// This detects whether the file is text or binary and uses the appropriate
    /// storage strategy.
    pub async fn write_file(
        &self,
        inode_id: InodeId,
        data: &[u8],
        old_data: Option<&[u8]>,
    ) -> Result<CowResult> {
        let mut tx = self.pool.begin().await?;
        let result = self.write_in(&mut tx, inode_id, data, old_data).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn write_in(
        &self,
        conn: &mut PgConnection,
        inode_id: InodeId,
        data: &[u8],
        old_data: Option<&[u8]>,
    ) -> Result<CowResult> {
        sqlx::query("SELECT 1 FROM inodes WHERE tenant_id=$1 AND inode_id=$2 FOR UPDATE")
            .bind(self.tenant_id)
            .bind(inode_id)
            .fetch_one(&mut *conn)
            .await?;
        sqlx::query(
            "DELETE FROM text_file_metadata WHERE tenant_id=$1 AND inode_id=$2 AND layer_id=$3",
        )
        .bind(self.tenant_id)
        .bind(inode_id)
        .bind(self.current_layer_id)
        .execute(&mut *conn)
        .await?;
        sqlx::query("DELETE FROM data_blocks WHERE tenant_id=$1 AND inode_id=$2")
            .bind(self.tenant_id)
            .bind(inode_id)
            .execute(&mut *conn)
            .await?;
        match self.detector.detect(data) {
            FileTypeInfo::Text { encoding, line_ending, .. } => {
                self.write_text_file(conn, inode_id, data, old_data, encoding, line_ending).await
            }
            FileTypeInfo::Binary => self.write_binary_file(conn, inode_id, data, old_data).await,
        }
    }

    async fn write_binary_file(
        &self,
        conn: &mut PgConnection,
        inode_id: InodeId,
        data: &[u8],
        old_data: Option<&[u8]>,
    ) -> Result<CowResult> {
        for (index, chunk) in data.chunks(4096).enumerate() {
            sqlx::query(
                "INSERT INTO data_blocks(tenant_id,inode_id,block_index,data,size,content_hash)
                VALUES($1,$2,$3,$4,$5,$6)",
            )
            .bind(self.tenant_id)
            .bind(inode_id)
            .bind(i32::try_from(index)?)
            .bind(chunk)
            .bind(chunk.len() as i32)
            .bind(crate::storage::block::compute_content_hash(chunk))
            .execute(&mut *conn)
            .await?;
        }
        let size_delta = data.len() as i64 - old_data.map_or(0, <[u8]>::len) as i64;
        let change_type = if old_data.is_none() { ChangeType::Add } else { ChangeType::Modify };
        Ok(CowResult { change_type, size_delta, text_changes: None, is_text: false })
    }

    async fn write_text_file(
        &self,
        conn: &mut PgConnection,
        inode_id: InodeId,
        data: &[u8],
        old_data: Option<&[u8]>,
        encoding: TextEncoding,
        line_ending: LineEnding,
    ) -> Result<CowResult> {
        // A single line-ending field cannot describe mixed endings. Preserve
        // exact bytes whenever splitting and joining would change the payload.
        let separator = if line_ending == LineEnding::CrLf { "\r\n" } else { "\n" };
        let Some(new_text) = std::str::from_utf8(data).ok().filter(|text| {
            text.split_inclusive('\n').all(|line| {
                !line.ends_with('\n') || line.ends_with("\r\n") == (separator == "\r\n")
            })
        }) else {
            return self.write_binary_file(conn, inode_id, data, old_data).await;
        };
        let old_text = old_data.map(|d| String::from_utf8_lossy(d).into_owned());

        // Split into lines (preserving line endings for accurate diff)
        let new_lines: Vec<&str> = new_text.lines().collect();
        let old_lines: Vec<&str> =
            old_text.as_ref().map(|t| t.lines().collect()).unwrap_or_default();

        let is_new = old_data.is_none();
        let total_lines = new_lines.len() as i32;

        // Calculate diff if not a new file
        let text_changes = if is_new {
            TextChanges {
                lines_added: total_lines,
                lines_deleted: 0,
                lines_modified: 0,
                total_lines,
            }
        } else {
            Self::calculate_line_diff(&old_lines, &new_lines)
        };

        let encoding = encoding.to_string();
        sqlx::query("INSERT INTO text_file_metadata(tenant_id,inode_id,layer_id,total_lines,encoding,line_ending,has_trailing_newline)
            VALUES($1,$2,$3,$4,$5,$6,$7)").bind(self.tenant_id).bind(inode_id).bind(self.current_layer_id)
            .bind(total_lines).bind(&encoding).bind(line_ending.to_string()).bind(new_text.ends_with('\n'))
            .execute(&mut *conn).await?;

        // Deduplicate in a deterministic lock order, including concurrent writers.
        let unique: std::collections::BTreeSet<_> = new_lines.iter().copied().collect();
        let mut ids = std::collections::HashMap::new();
        for line in unique {
            let digest = TextBlockOperations::compute_content_hash(line);
            let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO text_blocks(content_hash,content,line_count,byte_size,encoding)
                VALUES($1,$2,$3,$4,$5) ON CONFLICT(content_hash) DO UPDATE SET last_accessed_at=clock_timestamp()
                WHERE text_blocks.content=excluded.content AND text_blocks.byte_size=excluded.byte_size RETURNING block_id")
                .bind(digest).bind(line).bind(line.lines().count() as i32).bind(i32::try_from(line.len())?).bind(&encoding)
                .fetch_one(&mut *conn).await?;
            ids.insert(line, id);
        }
        let mappings: Vec<_> = new_lines.iter().map(|line| ids[line]).collect();
        sqlx::query("INSERT INTO text_line_map(tenant_id,inode_id,layer_id,line_number,block_id,block_line_offset)
            SELECT $1,$2,$3,(n-1)::int,id,0 FROM unnest($4::uuid[]) WITH ORDINALITY AS m(id,n)")
            .bind(self.tenant_id).bind(inode_id).bind(self.current_layer_id).bind(mappings)
            .execute(&mut *conn).await?;

        let size_delta = data.len() as i64 - old_data.map(|d| d.len()).unwrap_or(0) as i64;
        let change_type = if is_new { ChangeType::Add } else { ChangeType::Modify };

        Ok(CowResult { change_type, size_delta, text_changes: Some(text_changes), is_text: true })
    }

    /// Calculate line-level diff between old and new content.
    pub(crate) fn calculate_line_diff(old_lines: &[&str], new_lines: &[&str]) -> TextChanges {
        let diff = TextDiff::from_slices(old_lines, new_lines);

        let (mut lines_added, mut lines_deleted, mut lines_modified) = (0, 0, 0);
        // Pair replacements only within one contiguous change, never across unchanged lines.
        for op in diff.ops() {
            if op.tag() == similar::DiffTag::Equal {
                continue;
            }
            let old = op.old_range().len() as i32;
            let new = op.new_range().len() as i32;
            let paired = old.min(new);
            lines_modified += paired;
            lines_added += new - paired;
            lines_deleted += old - paired;
        }
        TextChanges {
            lines_added,
            lines_deleted,
            lines_modified,
            total_lines: new_lines.len() as i32,
        }
    }

    /// Read a text file by reconstructing from text blocks.
    pub async fn read_text_file(
        &self,
        inode_id: InodeId,
        layer_id: LayerId,
    ) -> Result<Option<String>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        self.read_text_in(&mut tx, inode_id, layer_id).await
    }

    pub(crate) async fn read_text_in(
        &self,
        conn: &mut PgConnection,
        inode_id: InodeId,
        layer_id: LayerId,
    ) -> Result<Option<String>> {
        let Some(metadata) = sqlx::query_as::<_, TextFileMetadata>(
            "SELECT * FROM text_file_metadata WHERE tenant_id=$1 AND inode_id=$2 AND layer_id=$3",
        )
        .bind(self.tenant_id)
        .bind(inode_id)
        .bind(layer_id)
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Ok(None);
        };
        let mappings=sqlx::query_as::<_,TextLineMap>("SELECT * FROM text_line_map WHERE tenant_id=$1 AND inode_id=$2 AND layer_id=$3 ORDER BY line_number")
            .bind(self.tenant_id).bind(inode_id).bind(layer_id).fetch_all(&mut *conn).await?;

        self.assemble(conn, metadata, mappings).await
    }

    pub(crate) async fn read_sealed(
        &self,
        conn: &mut PgConnection,
        inode_id: InodeId,
        layer: LayerId,
    ) -> Result<Option<String>> {
        let Some(metadata)=sqlx::query_as::<_,TextFileMetadata>("SELECT (item).* FROM csi_metadata WHERE snapshot_id=$1 AND (item).tenant_id=$2 AND (item).inode_id=$3")
            .bind(layer).bind(self.tenant_id).bind(inode_id).fetch_optional(&mut *conn).await? else{return Ok(None)};
        let mappings=sqlx::query_as::<_,TextLineMap>("SELECT (item).* FROM csi_lines WHERE snapshot_id=$1 AND (item).tenant_id=$2 AND (item).inode_id=$3 ORDER BY (item).line_number")
            .bind(layer).bind(self.tenant_id).bind(inode_id).fetch_all(&mut *conn).await?;
        self.assemble(conn, metadata, mappings).await
    }
    async fn assemble(
        &self,
        conn: &mut PgConnection,
        metadata: TextFileMetadata,
        mappings: Vec<TextLineMap>,
    ) -> Result<Option<String>> {
        // Reconstruct file content
        let mut lines = Vec::with_capacity(mappings.len());
        anyhow::ensure!(
            mappings.len() == metadata.total_lines as usize,
            "Missing text line mapping"
        );
        for (index, mapping) in mappings.into_iter().enumerate() {
            anyhow::ensure!(mapping.line_number as usize == index, "Unexpected line number");
            let key = (self.tenant_id, mapping.block_id);
            let line = match crate::cache::TEXT.get(&key) {
                Some(line) => line,
                None => {
                    let block = sqlx::query_as::<_, TextBlock>(
                        "SELECT * FROM text_blocks WHERE block_id=$1",
                    )
                    .bind(mapping.block_id)
                    .fetch_one(&mut *conn)
                    .await?;
                    anyhow::ensure!(
                        TextBlockOperations::compute_content_hash(&block.content)
                            == block.content_hash
                            && block.content.len() == block.byte_size as usize,
                        "Corrupt text block"
                    );
                    let line = std::sync::Arc::<str>::from(block.content);
                    crate::cache::TEXT.insert(key, line.clone());
                    line
                }
            };
            lines.push(line);
        }

        // Join with appropriate line ending
        let line_ending = match metadata.line_ending.as_str() {
            "CRLF" => "\r\n",
            "CR" => "\r",
            _ => "\n",
        };

        let mut result = lines.join(line_ending);
        if metadata.has_trailing_newline {
            result.push_str(line_ending);
        }

        Ok(Some(result))
    }

    /// Delete text file data from a layer.
    pub async fn delete_text_file(&self, inode_id: InodeId, layer_id: LayerId) -> Result<()> {
        // Cascading line deletion invokes the refcount trigger exactly once.
        sqlx::query(
            "DELETE FROM text_file_metadata WHERE tenant_id=$1 AND inode_id=$2 AND layer_id=$3",
        )
        .bind(self.tenant_id)
        .bind(inode_id)
        .bind(layer_id)
        .execute(self.pool)
        .await?;
        Ok(())
    }
}

/// Generate a diff between two text contents.
#[cfg(test)]
pub fn generate_diff(old_content: &str, new_content: &str) -> String {
    let diff = TextDiff::from_lines(old_content, new_content);
    let mut output = String::new();

    for change in diff.iter_all_changes() {
        let sign = match change.tag() {
            ChangeTag::Delete => "-",
            ChangeTag::Insert => "+",
            ChangeTag::Equal => " ",
        };
        output.push_str(sign);
        output.push_str(change.value());
        if change.missing_newline() {
            output.push_str("\n\\ No newline at end of file\n");
        }
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_text_changes_to_json() {
        let changes =
            TextChanges { lines_added: 5, lines_deleted: 2, lines_modified: 3, total_lines: 100 };
        let json = changes.to_json();
        assert_eq!(json["lines_added"], 5);
        assert_eq!(json["lines_deleted"], 2);
        assert_eq!(json["lines_modified"], 3);
        assert_eq!(json["total_lines"], 100);
    }

    #[test]
    fn test_text_changes_zeros() {
        let changes =
            TextChanges { lines_added: 0, lines_deleted: 0, lines_modified: 0, total_lines: 0 };
        assert_eq!(changes.lines_added, 0);
        assert_eq!(changes.lines_deleted, 0);
        assert_eq!(changes.lines_modified, 0);
        assert_eq!(changes.total_lines, 0);
    }

    #[test]
    fn test_text_changes_to_json_zeros() {
        let changes =
            TextChanges { lines_added: 0, lines_deleted: 0, lines_modified: 0, total_lines: 0 };
        let json = changes.to_json();
        assert_eq!(json["lines_added"], 0);
        assert_eq!(json["lines_deleted"], 0);
        assert_eq!(json["lines_modified"], 0);
        assert_eq!(json["total_lines"], 0);
    }

    #[test]
    fn test_text_changes_to_json_large_values() {
        let changes = TextChanges {
            lines_added: 100000,
            lines_deleted: 50000,
            lines_modified: 25000,
            total_lines: 1000000,
        };
        let json = changes.to_json();
        assert_eq!(json["lines_added"], 100000);
        assert_eq!(json["lines_deleted"], 50000);
        assert_eq!(json["lines_modified"], 25000);
        assert_eq!(json["total_lines"], 1000000);
    }

    #[test]
    fn test_generate_diff() {
        let old = "line1\nline2\nline3\n";
        let new = "line1\nmodified\nline3\nline4\n";
        let diff = generate_diff(old, new);
        assert!(diff.contains("-line2"));
        assert!(diff.contains("+modified"));
        assert!(diff.contains("+line4"));
    }

    #[test]
    fn test_generate_diff_empty_to_content() {
        let old = "";
        let new = "line1\nline2\n";
        let diff = generate_diff(old, new);
        assert!(diff.contains("+line1"));
        assert!(diff.contains("+line2"));
    }

    #[test]
    fn test_generate_diff_content_to_empty() {
        let old = "line1\nline2\n";
        let new = "";
        let diff = generate_diff(old, new);
        assert!(diff.contains("-line1"));
        assert!(diff.contains("-line2"));
    }

    #[test]
    fn test_generate_diff_identical() {
        let content = "line1\nline2\nline3\n";
        let diff = generate_diff(content, content);
        // All lines should be equal (space prefix)
        assert!(diff.contains(" line1"));
        assert!(diff.contains(" line2"));
        assert!(diff.contains(" line3"));
        // No additions or deletions
        assert!(!diff.contains("+line"));
        assert!(!diff.contains("-line"));
    }

    #[test]
    fn test_generate_diff_single_line_change() {
        let old = "hello world\n";
        let new = "hello rust\n";
        let diff = generate_diff(old, new);
        assert!(diff.contains("-hello world"));
        assert!(diff.contains("+hello rust"));
    }

    #[test]
    fn test_generate_diff_multiline_addition() {
        let old = "line1\n";
        let new = "line1\nline2\nline3\nline4\n";
        let diff = generate_diff(old, new);
        assert!(diff.contains("+line2"));
        assert!(diff.contains("+line3"));
        assert!(diff.contains("+line4"));
    }

    #[test]
    fn test_compute_text_hash() {
        let hash1 = TextBlockOperations::compute_content_hash("hello");
        let hash2 = TextBlockOperations::compute_content_hash("hello");
        let hash3 = TextBlockOperations::compute_content_hash("world");

        assert_eq!(hash1, hash2);
        assert_ne!(hash1, hash3);
    }

    #[test]
    fn test_compute_text_hash_empty() {
        let hash = TextBlockOperations::compute_content_hash("");
        assert!(!hash.is_empty());
        assert_eq!(hash.len(), 64);
    }

    #[test]
    fn test_compute_text_hash_unicode() {
        let hash1 = TextBlockOperations::compute_content_hash("你好世界");
        let hash2 = TextBlockOperations::compute_content_hash("你好世界");
        let hash3 = TextBlockOperations::compute_content_hash("こんにちは");

        assert_eq!(hash1, hash2);
        assert_ne!(hash1, hash3);
    }

    #[test]
    fn test_compute_text_hash_whitespace_sensitive() {
        let hash1 = TextBlockOperations::compute_content_hash("hello");
        let hash2 = TextBlockOperations::compute_content_hash("hello ");
        let hash3 = TextBlockOperations::compute_content_hash(" hello");

        assert_ne!(hash1, hash2);
        assert_ne!(hash1, hash3);
        assert_ne!(hash2, hash3);
    }

    #[test]
    fn test_compute_text_hash_newline_sensitive() {
        let hash1 = TextBlockOperations::compute_content_hash("hello\n");
        let hash2 = TextBlockOperations::compute_content_hash("hello");
        let hash3 = TextBlockOperations::compute_content_hash("hello\r\n");

        assert_ne!(hash1, hash2);
        assert_ne!(hash1, hash3);
    }

    #[test]
    fn test_cow_result_binary() {
        let result = CowResult {
            change_type: crate::storage::ChangeType::Add,
            size_delta: 1024,
            text_changes: None,
            is_text: false,
        };
        assert!(result.text_changes.is_none());
        assert_eq!(result.size_delta, 1024);
        assert!(!result.is_text);
    }

    #[test]
    fn test_cow_result_text() {
        let changes =
            TextChanges { lines_added: 10, lines_deleted: 5, lines_modified: 3, total_lines: 50 };
        let result = CowResult {
            change_type: crate::storage::ChangeType::Modify,
            size_delta: 100,
            text_changes: Some(changes),
            is_text: true,
        };
        assert!(result.text_changes.is_some());
        assert!(result.is_text);
        let tc = result.text_changes.unwrap();
        assert_eq!(tc.lines_added, 10);
        assert_eq!(tc.lines_deleted, 5);
    }
}
