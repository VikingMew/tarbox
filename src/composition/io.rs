//! Route a single operation against one consistent mount map. A configured
//! tenant never falls back to the legacy namespace, even with all mounts off.
#[path = "host.rs"]
mod host;
use crate::Timestamp;
use crate::{
    audit::Details,
    fs::{FileSystem, FsError as E, FsResult as Result, path::normalize_path},
    storage::{Inode, InodeType, PgMountEntryRepository, models::mount_entry::*},
};
use sqlx::PgConnection;
use std::{collections::BTreeMap, path::Path};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(crate) enum Op<'a> {
    Stat,
    List,
    Read,
    Checkpoint(Uuid),
    Create(bool, &'a [u8]),
    Write(&'a [u8]),
    Delete(bool),
    Rename(&'a str),
    Chmod(i32),
    Chown(i32, i32),
}
impl Op<'_> {
    fn writes(self) -> bool {
        !matches!(self, Self::Stat | Self::List | Self::Read | Self::Checkpoint(_))
    }
}
pub(crate) struct Reply {
    pub inode: Inode,
    pub children: Vec<Inode>,
    pub bytes: Vec<u8>,
    pub details: Details,
}
impl Reply {
    fn new(inode: Inode) -> Self {
        Self { inode, children: vec![], bytes: vec![], details: Details::default() }
    }
}
pub(crate) fn clean(p: &str) -> Result<String> {
    let p = normalize_path(p)?;
    if p.split('/').any(|c| matches!(c, "." | "..")) {
        return Err(E::InvalidPath(p));
    }
    Ok(p)
}
fn join(prefix: &str, key: &str) -> String {
    match (prefix, key) {
        ("", k) => k.into(),
        (p, "") => p.into(),
        (p, k) => format!("{p}/{k}"),
    }
}
fn parent(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |s| s.0)
}
fn name(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or_default()
}
fn ino(tenant: Uuid, path: &str) -> i64 {
    let mut h = blake3::Hasher::new();
    h.update(tenant.as_bytes()).update(path.as_bytes());
    (i64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap()) & 0x3fff_ffff_ffff_ffff)
        | 0x4000_0000_0000_0000
}
fn attr(fs: &FileSystem<'_>, p: &str, file: bool) -> Inode {
    let t = fs.tenant_id;
    let now = Timestamp::now();
    Inode {
        inode_id: if p == "/" { fs.root_inode_id } else { ino(t, p) },
        tenant_id: t,
        parent_id: (p != "/")
            .then(|| if parent(p).is_empty() { fs.root_inode_id } else { ino(t, parent(p)) }),
        name: name(p).to_owned(),
        inode_type: if file { InodeType::File } else { InodeType::Dir },
        mode: if file { 0o644 } else { 0o755 },
        uid: 0,
        gid: 0,
        size: 0,
        atime: now,
        mtime: now,
        ctime: now,
    }
}

#[derive(sqlx::FromRow, Clone)]
pub(super) struct Node {
    path: String,
    kind: String,
    mode: i32,
    uid: i32,
    gid: i32,
    modified: Timestamp,
    size: i64,
    layer_id: Option<Uuid>,
    #[sqlx(default)]
    frozen: bool,
}
type Tree = BTreeMap<String, Node>;
impl Node {
    fn new(file: bool) -> Self {
        Self {
            path: String::new(),
            kind: if file { "file" } else { "dir" }.into(),
            mode: if file { 0o644 } else { 0o755 },
            uid: 0,
            gid: 0,
            modified: Timestamp::now(),
            size: 0,
            layer_id: None,
            frozen: false,
        }
    }
    fn inode(&self, fs: &FileSystem<'_>, p: &str, ro: bool) -> Inode {
        let mut i = attr(fs, p, self.kind == "file");
        i.mode = if ro { self.mode & !0o222 } else { self.mode };
        i.uid = self.uid;
        i.gid = self.gid;
        i.size = self.size;
        i.mtime = self.modified;
        i.ctime = self.modified;
        i.atime = self.modified;
        i
    }
    async fn read(&self, c: &mut PgConnection, host: Option<&Path>) -> Result<Vec<u8>> {
        if let Some(id) = self.layer_id {
            return Ok(sqlx::query_scalar(if self.frozen {
                "SELECT content FROM mount_lower WHERE layer_id=$1 AND path=$2"
            } else {
                "SELECT content FROM mount_nodes WHERE layer_id=$1 AND path=$2"
            })
            .bind(id)
            .bind(&self.path)
            .fetch_one(c)
            .await?);
        }
        if let Some(root) = host {
            return host::read(root, &self.path);
        }
        Ok(vec![])
    }
}

// Point lookups probe the (layer_id,path) index for the mount root, parent and leaf.
// Directory listing and subtree moves also need the descendants.
async fn merge(
    c: &mut PgConnection,
    tree: &mut Tree,
    layer: Uuid,
    prefix: &str,
    key: Option<&str>,
) -> Result<()> {
    // Include ancestors so a private whiteout also masks new lower descendants.
    let paths = key.map(|k| {
        Path::new(k)
            .ancestors()
            .map(|part| join(prefix, &part.to_string_lossy()))
            .collect::<Vec<_>>()
    });
    let rows: Vec<Node> = sqlx::query_as(
        "WITH RECURSIVE chain(id,mount,depth) AS (
        SELECT layer_id,mount_entry_id,0 FROM layers WHERE layer_id=$1
        UNION ALL SELECT l.parent_layer_id,c.mount,c.depth+1 FROM chain c JOIN layers l
        ON l.layer_id=c.id AND l.mount_entry_id=c.mount WHERE l.parent_layer_id IS NOT NULL)
        SELECT DISTINCT ON(n.path) layer_id,path,kind,mode,uid,gid,modified,octet_length(content)::bigint size
        FROM chain c JOIN mount_nodes n ON n.layer_id=c.id
        WHERE CASE WHEN $3::text[] IS NULL THEN $2='' OR path=$2 OR starts_with(path,$2||'/')
        ELSE path=ANY($3) END ORDER BY n.path,c.depth",
    )
    .bind(layer)
    .bind(prefix).bind(paths)
    .fetch_all(c)
    .await?;
    for n in rows {
        let key = n.path[prefix.len()..].trim_start_matches('/').to_owned();
        if n.kind != "dir" && !tree.is_empty() {
            let start = format!("{key}/");
            let hidden: Vec<_> = tree
                .range(start.clone()..)
                .take_while(|(p, _)| p.starts_with(&start))
                .map(|(p, _)| p.clone())
                .collect();
            for path in hidden {
                tree.remove(&path);
            }
        }
        if n.kind == "deleted" {
            tree.remove(&key);
        } else {
            tree.insert(key, n);
        }
    }
    Ok(())
}

async fn source(
    c: &mut PgConnection,
    m: &MountEntry,
    audit: bool,
) -> Result<Option<(Uuid, bool, String)>> {
    let (row,sub)=match &m.source{
 MountSource::Layer{source_mount_id,layer_id,subpath}=>{
 (sqlx::query_as::<_,(Uuid,bool,Uuid)>("SELECT l.layer_id,s.is_file,s.tenant_id FROM mount_entries s JOIN layers l USING(mount_entry_id,tenant_id)
 WHERE s.enabled AND s.source_type='working_layer' AND s.tenant_id=$1 AND s.mount_entry_id=$2 AND l.layer_id=coalesce($3,s.current_layer_id)")
 .bind(m.tenant_id).bind(source_mount_id).bind(layer_id).fetch_optional(c).await?,subpath)
 }
 MountSource::Published{publish_name,subpath}=>{
 (sqlx::query_as("SELECT l.layer_id,s.is_file,s.tenant_id FROM published_mounts p JOIN mount_entries s USING(mount_entry_id,tenant_id)
 JOIN layers l USING(mount_entry_id,tenant_id) WHERE s.enabled AND s.source_type='working_layer' AND p.publish_name=$1
 AND (p.scope='public' OR p.tenant_id=$2 OR $2=ANY(p.allowed_tenants))
 AND ((p.target_type='layer' AND NOT l.is_working AND p.layer_id=l.layer_id) OR
 (p.target_type='working_layer' AND l.is_working AND s.current_layer_id=l.layer_id))")
 .bind(publish_name).bind(m.tenant_id).fetch_optional(c).await?,subpath)
 }
 _=>return Ok(None)
 };
    let (layer, file, owner) = row.ok_or(E::Denied)?;
    if audit {
        let publication = match &m.source {
            MountSource::Published { publish_name, .. } => Some(publish_name),
            _ => None,
        };
        crate::audit::route(
            serde_json::json!({"mount_entry_id":m.mount_entry_id,"mode":m.mode,"publication":publication,"working_layer":m.current_layer_id,"source_tenant_id":owner,"source_layer_id":layer}),
        );
    }
    let prefix = clean(&format!("/{}", sub.as_deref().unwrap_or(Path::new("")).display()))?;
    Ok(Some((layer, file, prefix.trim_start_matches('/').to_owned())))
}

async fn save(c: &mut PgConnection, layer: Uuid, key: &str, n: &Node, bytes: &[u8]) -> Result<()> {
    sqlx::query("INSERT INTO mount_nodes(layer_id,path,kind,mode,uid,gid,content) VALUES($1,$2,$3,$4,$5,$6,$7)
 ON CONFLICT(layer_id,path) DO UPDATE SET kind=excluded.kind,mode=excluded.mode,uid=excluded.uid,gid=excluded.gid,modified=clock_timestamp(),content=excluded.content")
 .bind(layer).bind(key).bind(&n.kind).bind(n.mode).bind(n.uid).bind(n.gid).bind(bytes).execute(c).await?;
    Ok(())
}
fn check_kind(n: &Node, dir: bool, path: &str) -> Result<()> {
    match (dir, n.kind.as_str()) {
        (true, "dir") | (false, "file") => Ok(()),
        (true, _) => Err(E::NotDirectory(path.into())),
        _ => Err(E::IsDirectory(path.into())),
    }
}

async fn load_tree<'a>(
    tx: &mut PgConnection,
    m: &'a MountEntry,
    key: &str,
    dest: Option<&str>,
    op: Op<'_>,
    point: Option<&str>,
    audit: bool,
) -> Result<(Tree, Option<&'a Path>, Option<Uuid>)> {
    let mut tree = Tree::new();
    let mut host_root = None;
    let mut head = if matches!(m.source, MountSource::Host { .. }) && m.mode == MountMode::ReadWrite
    {
        None
    } else {
        m.current_layer_id
    };
    if let Op::Checkpoint(layer) = op {
        if !sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM layers WHERE layer_id=$1 AND mount_entry_id=$2 AND NOT is_working)")
 .bind(layer).bind(m.mount_entry_id).fetch_one(&mut *tx).await?{return Err(E::Denied)}
        head = Some(layer);
    }
    let base = if let Some(id) = head { lower_ref(tx, id).await? } else { None };
    if let Some(base) = base {
        // A frozen view still needs the original access grant.
        if let MountSource::Host { path } = &m.source {
            check_host(path, m.is_file)?;
        } else {
            source(tx, m, audit).await?;
        }
        let nodes:Vec<Node>=sqlx::query_as("SELECT layer_id,path,kind,mode,uid,gid,modified,octet_length(content)::bigint size,true AS frozen FROM mount_lower WHERE layer_id=$1").bind(base).fetch_all(&mut *tx).await?;
        for node in nodes {
            tree.insert(node.path.clone(), node);
        }
    } else {
        match &m.source {
            MountSource::WorkingLayer => {
                tree.insert(String::new(), Node::new(m.is_file));
            }
            MountSource::Host { path } => {
                host_root = Some(path.as_path());
                host::load(path, key, dest, op, &mut tree)?;
            }
            _ => {
                let (layer, file, prefix) = source(tx, m, audit).await?.ok_or(E::Denied)?;
                if prefix.is_empty() {
                    tree.insert(String::new(), Node::new(file));
                }
                merge(tx, &mut tree, layer, &prefix, point).await?;
            }
        }
    }
    if let Some(id) = head {
        merge(tx, &mut tree, id, "", point).await?;
    }
    Ok((tree, host_root, head))
}

async fn virtual_dir(
    tx: &mut PgConnection,
    fs: &FileSystem<'_>,
    p: &str,
    mounts: &[MountEntry],
    op: Op<'_>,
) -> Result<Reply> {
    let mut r = Reply::new(attr(fs, p, false));
    r.inode.mode = 0o555;
    let mut children = BTreeMap::new();
    for m in mounts.iter().filter(|m| m.enabled) {
        if let Ok(s) = m.virtual_path.strip_prefix(p)
            && let Some(part) = s.iter().next()
        {
            let path = format!("{}/{}", p.trim_end_matches('/'), part.to_string_lossy());
            let exact = m.virtual_path == Path::new(&path);
            let mut i = attr(fs, &path, exact && m.is_file);
            if !exact || m.mode == MountMode::ReadOnly {
                i.mode &= !0o222
            }
            if exact && matches!(op, Op::List) {
                // Unavailable mounts keep their configured name, never stale source metadata.
                match load_tree(tx, m, "", None, Op::Stat, Some(""), false).await {
                    Ok((nodes, _, _)) => {
                        if let Some(root) = nodes.get("") {
                            i = root.inode(fs, &path, m.mode == MountMode::ReadOnly);
                        }
                    }
                    Err(E::Denied | E::PathNotFound(_)) => (),
                    Err(e) => return Err(e),
                }
            }
            children.insert(path, i);
        }
    }
    if children.is_empty() && p != "/" {
        return Err(E::PathNotFound(p.into()));
    }
    match op {
        Op::List => r.children = children.into_values().collect(),
        Op::Stat => (),
        Op::Read | Op::Checkpoint(_) => return Err(E::IsDirectory(p.into())),
        _ => return Err(E::ReadOnly),
    }
    Ok(r)
}

pub(crate) async fn run(fs: &FileSystem<'_>, path: &str, op: Op<'_>) -> Result<Option<Reply>> {
    let t = fs.tenant_id;
    if !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM mount_entries WHERE tenant_id=$1)")
        .bind(t)
        .fetch_one(fs.pool)
        .await?
    {
        return Ok(None);
    }
    let p = clean(path)?;
    let mut tx = fs.pool.begin().await?;
    if op.writes() {
        sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR NO KEY UPDATE")
            .bind(t)
            .fetch_one(&mut *tx)
            .await?;
    } else {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
    }
    let rows = if op.writes() {
        sqlx::query(
            "SELECT * FROM mount_entries WHERE tenant_id=$1 ORDER BY mount_entry_id FOR UPDATE",
        )
        .bind(t)
        .fetch_all(&mut *tx)
        .await?
    } else {
        sqlx::query("SELECT * FROM mount_entries WHERE tenant_id=$1")
            .bind(t)
            .fetch_all(&mut *tx)
            .await?
    };
    let mounts = rows
        .iter()
        .map(PgMountEntryRepository::row_to_mount_entry)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let Some(m) = mounts.iter().find(|m| m.enabled && Path::new(&p).starts_with(&m.virtual_path))
    else {
        return virtual_dir(&mut tx, fs, &p, &mounts, op).await.map(Some);
    };
    let publication = match &m.source {
        MountSource::Published { publish_name, .. } => Some(publish_name),
        _ => None,
    };
    crate::audit::route(
        serde_json::json!({"mount_entry_id":m.mount_entry_id,"mode":m.mode,"publication":publication,"working_layer":m.current_layer_id}),
    );
    let relative = |path: &str| -> Result<String> {
        let path = clean(path)?;
        let key = Path::new(&path)
            .strip_prefix(&m.virtual_path)
            .map_err(|_| E::CrossDevice)?
            .to_string_lossy()
            .to_string();
        if m.is_file && !key.is_empty() {
            return Err(E::NotDirectory(path));
        }
        Ok(key)
    };
    let key = relative(&p)?;
    let point =
        (!matches!(op, Op::List | Op::Delete(true) | Op::Rename(_))).then_some(key.as_str());
    let ro = m.mode == MountMode::ReadOnly;
    if op.writes()
        && (ro
            || matches!(m.source, MountSource::Layer { .. } | MountSource::Published { .. })
                && m.mode != MountMode::CopyOnWrite)
    {
        return Err(E::ReadOnly);
    }
    if key.is_empty() && matches!(op, Op::Rename(_) | Op::Delete(_)) {
        return Err(E::Denied);
    }
    let dest = if let Op::Rename(to) = op { Some(relative(to)?) } else { None };
    let (tree, host_root, head) =
        load_tree(&mut tx, m, &key, dest.as_deref(), op, point, true).await?;
    let missing = || E::PathNotFound(p.clone());
    check_kind(tree.get("").ok_or_else(missing)?, !m.is_file, &p)?;
    let mut node = if let Op::Create(dir, _) = op {
        if tree.contains_key(&key) {
            return Err(E::AlreadyExists(p));
        }
        check_kind(tree.get(parent(&key)).ok_or_else(missing)?, true, &p)?;
        Node::new(!dir)
    } else {
        tree.get(&key).cloned().ok_or_else(missing)?
    };
    let mut reply = Reply::new(node.inode(fs, &p, ro));
    reply.details.inode = Some(reply.inode.inode_id);
    reply.details.layer = head;
    let direct = host_root.filter(|_| m.mode == MountMode::ReadWrite);
    let mut bytes = Vec::new();
    match op {
        Op::Stat => return Ok(Some(reply)),
        Op::Read | Op::Checkpoint(_) => {
            check_kind(&node, false, &p)?;
            reply.bytes = node.read(&mut tx, host_root).await?;
            return Ok(Some(reply));
        }
        Op::List => {
            check_kind(&node, true, &p)?;
            for (k, n) in &tree {
                if !k.is_empty() && parent(k) == key {
                    reply.children.push(n.inode(
                        fs,
                        &format!("{}/{}", p.trim_end_matches('/'), name(k)),
                        ro,
                    ))
                }
            }
            return Ok(Some(reply));
        }
        Op::Create(_, data) | Op::Write(data) => {
            if matches!(op, Op::Write(_)) {
                check_kind(&node, false, &p)?;
                let old = node.read(&mut tx, host_root).await?;
                if crate::audit::full() {
                    reply.details.before = Some(blake3::hash(&old).to_string());
                    if fs.audit.diff_enabled(old.len().max(data.len()))
                        && !old.contains(&0)
                        && !data.contains(&0)
                        && let (Ok(before), Ok(after)) =
                            (std::str::from_utf8(&old), std::str::from_utf8(data))
                    {
                        reply.details.diff = Some(
                            crate::layer::CowHandler::calculate_line_diff(
                                &before.lines().collect::<Vec<_>>(),
                                &after.lines().collect::<Vec<_>>(),
                            )
                            .to_json(),
                        );
                    }
                }
            }
            bytes = data.to_vec();
            node.size = bytes.len() as i64;
            reply.details.written = Some(node.size);
            reply.details.after = Some(blake3::hash(&bytes).to_string());
        }
        Op::Delete(dir) => {
            check_kind(&node, dir, &p)?;
            if dir && tree.keys().any(|k| parent(k) == key) {
                return Err(E::DirectoryNotEmpty(p));
            }
            node.kind = "deleted".into();
        }
        Op::Rename(to) => {
            let d = dest.as_deref().unwrap();
            if key == d {
                return Ok(Some(reply));
            }
            if tree.contains_key(d) {
                return Err(E::AlreadyExists(to.into()));
            }
            if Path::new(d).starts_with(&key) {
                return Err(E::InvalidPath(to.into()));
            }
            check_kind(tree.get(parent(d)).ok_or_else(|| E::PathNotFound(to.into()))?, true, to)?;
            if direct.is_none() {
                let id = head.ok_or(E::ReadOnly)?;
                for (k, n) in tree.iter().filter(|(k, _)| Path::new(k).starts_with(&key)) {
                    let content = n.read(&mut tx, host_root).await?;
                    save(&mut tx, id, &format!("{}{}", d, &k[key.len()..]), n, &content).await?;
                    let mut gone = n.clone();
                    gone.kind = "deleted".into();
                    save(&mut tx, id, k, &gone, &[]).await?;
                }
            }
        }
        Op::Chmod(mode) => {
            node.mode = mode & 0o777;
            if direct.is_none() {
                bytes = node.read(&mut tx, host_root).await?
            }
        }
        Op::Chown(uid, gid) => {
            node.uid = uid;
            node.gid = gid;
            if direct.is_none() {
                bytes = node.read(&mut tx, host_root).await?
            }
        }
    }
    if let Some(root) = direct {
        host::mutate(root, &key, dest.as_deref(), op)?;
    } else {
        let id = head.ok_or(E::ReadOnly)?;
        if dest.is_none() {
            save(&mut tx, id, &key, &node, &bytes).await?
        }
        sqlx::query(
            "UPDATE layers SET file_count=(SELECT count(*) FROM mount_nodes WHERE layer_id=$1),
 total_size=(SELECT coalesce(sum(octet_length(content)),0) FROM mount_tree($1))
 WHERE layer_id=$1 AND mount_entry_id=$2 AND is_working AND NOT is_readonly RETURNING layer_id",
        )
        .bind(id)
        .bind(m.mount_entry_id)
        .fetch_one(&mut *tx)
        .await?;
        let exceeded:bool=sqlx::query_scalar("SELECT quota_bytes IS NOT NULL AND quota_bytes <
 (SELECT coalesce(sum(total_size),0) FROM layers WHERE tenant_id=$1 AND is_working)+
 (SELECT coalesce(sum(size),0) FROM inodes WHERE tenant_id=$1 AND inode_type='file') FROM tenants WHERE tenant_id=$1")
 .bind(t).fetch_one(&mut *tx).await?;
        if exceeded {
            return Err(E::Storage(anyhow::anyhow!("Tenant quota exceeded")));
        }
    }
    if direct.is_none() {
        if let Op::Rename(to) = op {
            reply.details.destination = Some(to.into())
        }
        if matches!(op, Op::Create(..)) {
            reply.details.destination = Some(p.clone());
        }
        crate::audit::persist(&mut tx, t, reply.details.clone()).await?;
    }
    tx.commit().await?;
    Ok(Some(reply))
}

pub(crate) fn check_host(path: &Path, file: bool) -> Result<()> {
    let mut tree = Tree::new();
    host::load(path, "", None, Op::Stat, &mut tree)?;
    check_kind(tree.get("").ok_or(E::Denied)?, !file, "host")
}

async fn lower_ref(c: &mut PgConnection, head: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar("SELECT base_id FROM mount_lower_refs WHERE layer_id=$1")
        .bind(head)
        .fetch_optional(c)
        .await?)
}
/// Rotate within the caller's transaction. Keep the old lower image separate
/// from private deltas, so a normal snapshot never detaches the live head.
pub(crate) async fn rotate(
    c: &mut PgConnection,
    id: Uuid,
    label: &str,
    note: Option<&str>,
    restore: Option<Uuid>,
) -> anyhow::Result<crate::storage::Layer> {
    anyhow::ensure!(!label.trim().is_empty() && label.len() <= 255, "Invalid snapshot name");
    let row =
        sqlx::query("SELECT * FROM mount_entries WHERE mount_entry_id=$1 AND enabled FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *c)
            .await?;
    let m = PgMountEntryRepository::row_to_mount_entry(&row)?;
    let head = m.current_layer_id.ok_or_else(|| anyhow::anyhow!("No working layer"))?;
    let prior = lower_ref(c, head).await?;
    if !matches!(m.source, MountSource::WorkingLayer) && prior.is_none() {
        let mut tree = Tree::new();
        let host = match &m.source {
            MountSource::Host { path } => {
                host::capture(path, &mut tree)?;
                Some(path.as_path())
            }
            _ => {
                let (layer, file, prefix) = source(c, &m, false).await?.ok_or(E::Denied)?;
                if prefix.is_empty() {
                    tree.insert(String::new(), Node::new(file));
                }
                merge(c, &mut tree, layer, &prefix, None).await?;
                None
            }
        };
        anyhow::ensure!(tree.contains_key(""), "Source not found");
        for (key, node) in tree {
            let data = node.read(c, host).await?;
            sqlx::query("INSERT INTO mount_lower(layer_id,path,kind,mode,uid,gid,modified,content) VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
 .bind(head).bind(key).bind(node.kind).bind(node.mode).bind(node.uid).bind(node.gid).bind(node.modified).bind(data).execute(&mut *c).await?;
        }
        sqlx::query("INSERT INTO mount_lower_refs VALUES($1,$1)")
            .bind(head)
            .execute(&mut *c)
            .await?;
    }
    let fresh: crate::storage::Layer = sqlx::query_as("SELECT * FROM rotate_mount($1,$2,$3,$4)")
        .bind(id)
        .bind(label)
        .bind(note)
        .bind(restore)
        .fetch_one(&mut *c)
        .await?;
    let base = match restore {
        Some(old) => lower_ref(c, old).await?,
        None => prior,
    };
    if let Some(base) = base {
        sqlx::query("INSERT INTO mount_lower_refs VALUES($1,$2)")
            .bind(fresh.layer_id)
            .bind(base)
            .execute(c)
            .await?;
    }
    Ok(fresh)
}

pub(crate) async fn validate_source(c: &mut PgConnection, m: &MountEntry) -> Result<()> {
    match &m.source {
        MountSource::Host { path } => check_host(path, m.is_file),
        MountSource::WorkingLayer => Ok(()),
        _ => {
            let (layer, file, prefix) = source(c, m, false).await?.ok_or(E::Denied)?;
            let mut nodes = Tree::new();
            if prefix.is_empty() {
                nodes.insert(String::new(), Node::new(file));
            }
            merge(c, &mut nodes, layer, &prefix, Some("")).await?;
            check_kind(
                nodes.get("").ok_or_else(|| E::PathNotFound(prefix))?,
                !m.is_file,
                "mount root",
            )
        }
    }
}
