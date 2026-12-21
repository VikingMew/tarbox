//! Walk each component from a directory descriptor, never following links.
//! Host access is disabled unless the operator explicitly exports a root.
use super::*;
use rustix::fs::{self as f, AtFlags, Mode, OFlags};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Component,
};

fn error(e: rustix::io::Errno) -> E {
    match e {
        rustix::io::Errno::NOENT => E::PathNotFound("host".into()),
        rustix::io::Errno::EXIST => E::AlreadyExists("host".into()),
        rustix::io::Errno::NOTDIR => E::NotDirectory("host".into()),
        rustix::io::Errno::NOTEMPTY => E::DirectoryNotEmpty("host".into()),
        _ => E::Denied,
    }
}
#[derive(serde::Deserialize)]
struct HostConfig {
    security: Security,
}
#[derive(serde::Deserialize)]
struct Security {
    host_mounts: Policy,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    allowed_paths: Vec<std::path::PathBuf>,
    #[serde(default)]
    denied_paths: Vec<std::path::PathBuf>,
}
impl Policy {
    fn allows(&self, p: &Path) -> bool {
        let matches = |root: &std::path::PathBuf| root.is_absolute() && p.starts_with(root);
        self.allowed_paths.iter().any(matches) && !self.denied_paths.iter().any(matches)
    }
}
fn allowed(p: &Path) -> bool {
    if let Some(file) = std::env::var_os("TARBOX_HOST_CONFIG") {
        // Read the operator policy once per process, never from tenant input.
        static CONFIG: std::sync::OnceLock<Option<HostConfig>> = std::sync::OnceLock::new();
        return CONFIG
            .get_or_init(|| toml::from_str(&std::fs::read_to_string(file).ok()?).ok())
            .as_ref()
            .is_some_and(|c| c.security.host_mounts.allows(p));
    }
    let matches = |var: &str| {
        std::env::var_os(var).is_some_and(|v| {
            std::env::split_paths(&v).any(|root| root.is_absolute() && p.starts_with(root))
        })
    };
    matches("TARBOX_HOST_ALLOWED_PATHS") && !matches("TARBOX_HOST_DENIED_PATHS")
}
const SAFE: OFlags = OFlags::NOFOLLOW.union(OFlags::CLOEXEC).union(OFlags::NONBLOCK);
fn location(root: &Path, key: &str) -> Result<(File, String)> {
    let p = if key.is_empty() { root.to_owned() } else { root.join(key) };
    if !allowed(&p) || p.components().any(|c| c == Component::ParentDir) {
        return Err(E::Denied);
    }
    let mut dir = File::open("/").map_err(|_| E::Denied)?;
    for part in p.parent().ok_or(E::Denied)?.components() {
        if let Component::Normal(s) = part {
            dir = f::openat(dir, s, SAFE | OFlags::DIRECTORY | OFlags::RDONLY, Mode::empty())
                .map_err(error)?
                .into();
        }
    }
    Ok((dir, p.file_name().and_then(|v| v.to_str()).ok_or(E::Denied)?.to_owned()))
}
fn open(root: &Path, key: &str, flags: OFlags) -> Result<File> {
    let (dir, base) = location(root, key)?;
    let file: File =
        f::openat(dir, base, SAFE | flags, Mode::from_raw_mode(0o644)).map_err(error)?.into();
    let m = file.metadata().map_err(|_| E::Denied)?;
    if !(m.is_dir() || m.is_file() && m.nlink() == 1) {
        return Err(E::Denied);
    }
    Ok(file)
}
fn add(root: &Path, key: &str, tree: &mut Tree, recurse: bool, children: bool) -> Result<()> {
    let file = open(root, key, OFlags::RDONLY)?;
    let m = file.metadata().map_err(|_| E::Denied)?;
    let mut n = Node::new(m.is_file());
    n.path = key.into();
    n.size = m.len() as i64;
    n.uid = m.uid() as i32;
    n.gid = m.gid() as i32;
    n.mode = (m.mode() & 0o777) as i32;
    n.modified = m.modified().map_err(|_| E::Denied)?.into();
    tree.insert(key.into(), n);
    if m.is_dir() && children {
        for entry in f::Dir::new(file).map_err(error)? {
            let entry = entry.map_err(error)?;
            let part = entry.file_name().to_str().map_err(|_| E::Denied)?;
            if matches!(part, "." | "..") {
                continue;
            }
            let child = if key.is_empty() { part.into() } else { format!("{key}/{part}") };
            if let Err(e) = add(root, &child, tree, recurse, recurse)
                && (recurse || !matches!(e, E::Denied))
            {
                return Err(e);
            }
        }
    }
    Ok(())
}
pub(super) fn load(
    root: &Path,
    key: &str,
    dest: Option<&str>,
    op: Op<'_>,
    tree: &mut Tree,
) -> Result<()> {
    add(root, "", tree, false, false)?;
    for k in [Some(parent(key)), Some(key), dest.map(parent), dest].into_iter().flatten() {
        let deep = k == key && matches!(op, Op::Rename(_));
        if let Err(e) =
            add(root, k, tree, deep, deep || k == key && matches!(op, Op::List | Op::Delete(true)))
            && !matches!(e, E::PathNotFound(_))
        {
            return Err(e);
        }
    }
    Ok(())
}
pub(super) fn read(root: &Path, key: &str) -> Result<Vec<u8>> {
    let mut file = open(root, key, OFlags::RDONLY)?;
    let mut b = Vec::new();
    if !file.metadata().map_err(|_| E::Denied)?.is_dir() {
        file.read_to_end(&mut b).map_err(anyhow::Error::from)?;
    }
    Ok(b)
}
pub(super) fn mutate(root: &Path, key: &str, dest: Option<&str>, op: Op<'_>) -> Result<()> {
    let (dir, base) = location(root, key)?;
    match op {
        Op::Create(true, _) => f::mkdirat(dir, base, Mode::from_raw_mode(0o755)).map_err(error)?,
        Op::Create(false, data) | Op::Write(data) => {
            let flags = if matches!(op, Op::Create(..)) {
                OFlags::CREATE | OFlags::EXCL
            } else {
                OFlags::empty()
            };
            let mut file = open(root, key, flags | OFlags::WRONLY)?;
            file.set_len(0).map_err(anyhow::Error::from)?;
            file.write_all(data).map_err(anyhow::Error::from)?;
        }
        Op::Delete(d) => {
            f::unlinkat(dir, base, if d { AtFlags::REMOVEDIR } else { AtFlags::empty() })
                .map_err(error)?
        }
        Op::Rename(_) => {
            let (to, name) = location(root, dest.ok_or(E::Denied)?)?;
            f::renameat_with(dir, base, to, name, f::RenameFlags::NOREPLACE).map_err(error)?;
        }
        Op::Chmod(mode) => {
            f::fchmod(open(root, key, OFlags::RDONLY)?, Mode::from_raw_mode(mode as u32 & 0o777))
                .map_err(error)?
        }
        Op::Chown(uid, gid) if uid >= 0 && gid >= 0 => f::fchown(
            open(root, key, OFlags::RDONLY)?,
            Some(f::Uid::from_raw(uid as u32)),
            Some(f::Gid::from_raw(gid as u32)),
        )
        .map_err(error)?,
        _ => return Err(E::Denied),
    }
    Ok(())
}

pub(super) fn capture(path: &Path, tree: &mut Tree) -> Result<()> {
    add(path, "", tree, true, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allow_and_deny() {
        let c: HostConfig = toml::from_str(
            "[security.host_mounts]\nallowed_paths=['/shared']\ndenied_paths=['/shared/private']",
        )
        .unwrap();
        let p = c.security.host_mounts;
        assert!(p.allows(Path::new("/shared/data")));
        assert!(!p.allows(Path::new("/shared/private/id")));
        assert!(!p.allows(Path::new("/shared-other")));
    }
    #[test]
    fn deny_unknown_policy_keys() {
        assert!(
            toml::from_str::<HostConfig>(
                "[security.host_mounts]\nallowed_paths=['/shared']\ndeny_paths=['/shared/private']"
            )
            .is_err()
        );
    }
}
