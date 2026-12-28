//! Single-threaded metadata executor. SQLite is single-writer, so all metadata
//! access funnels through one actor owning the sole `Dao`; commands run serially,
//! making multi-step ops (dedup, refcounts, link updates) atomic. Object file IO
//! stays out of here so workers can do it concurrently.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::dao::{Dao, Link};

pub type BoxError = Box<dyn Error + Send + Sync>;

#[derive(Clone)]
pub struct GetMetaOut {
    pub source_id: String,
    pub compressed: bool,
    pub size: u64,
    pub hash256: String,
    pub crc32: Option<u32>,
}

const META_CACHE_SHARDS: usize = 16;
const META_MAX_ENTRIES_PER_SHARD: usize = 4096;

#[derive(Default)]
struct MetaShard {
    version: u64,
    entries: HashMap<String, GetMetaOut>,
}

pub(crate) struct MetaCache {
    shards: [RwLock<MetaShard>; META_CACHE_SHARDS],
}

impl MetaCache {
    pub(crate) fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(MetaShard::default())),
        }
    }

    fn shard_idx(key: &str) -> usize {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        (h.finish() as usize) % META_CACHE_SHARDS
    }

    fn get_with_version(&self, key: &str) -> (Option<GetMetaOut>, u64) {
        let idx = Self::shard_idx(key);
        match self.shards[idx].read() {
            Ok(guard) => (guard.entries.get(key).cloned(), guard.version),
            Err(_) => (None, 0),
        }
    }

    fn insert_if_version(&self, key: &str, val: GetMetaOut, expected_ver: u64) {
        let idx = Self::shard_idx(key);
        if let Ok(mut guard) = self.shards[idx].write() {
            if guard.version == expected_ver {
                if guard.entries.len() >= META_MAX_ENTRIES_PER_SHARD {
                    guard.entries.clear();
                }
                guard.entries.insert(key.to_string(), val);
            }
        }
    }

    fn set(&self, key: &str, val: GetMetaOut) {
        let idx = Self::shard_idx(key);
        if let Ok(mut guard) = self.shards[idx].write() {
            guard.version = guard.version.wrapping_add(1);
            if guard.entries.len() >= META_MAX_ENTRIES_PER_SHARD {
                guard.entries.clear();
            }
            guard.entries.insert(key.to_string(), val);
        }
    }

    fn invalidate(&self, key: &str) {
        let idx = Self::shard_idx(key);
        if let Ok(mut guard) = self.shards[idx].write() {
            guard.version = guard.version.wrapping_add(1);
            guard.entries.remove(key);
        }
    }
}

pub struct PutMetaOut {
    /// Keep the worker's persisted file; `false` when dedup reused a source.
    pub keep_new: bool,
    /// Source ids now unreferenced; the worker must delete their files.
    pub released: Vec<String>,
}

pub(crate) enum DbCmd {
    PutMeta {
        file_name: String,
        new_source_id: String,
        hash256: String,
        compressed: bool,
        size: u64,
        crc32: Option<u32>,
        reply: oneshot::Sender<Result<PutMetaOut, BoxError>>,
    },
    /// Pre-write dedup check: if no link exists for `file_name` and a source
    /// with this hash (and compression flag) already exists, add a link to it
    /// and return its id — letting the caller skip the file write entirely.
    DedupOrLink {
        file_name: String,
        hash256: String,
        compressed: bool,
        reply: oneshot::Sender<Result<Option<String>, BoxError>>,
    },
    DeleteMeta {
        pattern: String,
        use_regex: bool,
        reply: oneshot::Sender<Result<Vec<String>, BoxError>>,
    },
    List {
        pattern: String,
        n: u64,
        isext: bool,
        use_regex: bool,
        reply: oneshot::Sender<Result<Vec<Link>, BoxError>>,
    },
    ListSourceIds {
        reply: oneshot::Sender<Result<Vec<String>, BoxError>>,
    },
    /// Stop accepting commands and exit after replying.
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Client handle kept by `StoreManager`. Cloning shares the same queue.
#[derive(Clone)]
pub struct DbClient {
    tx: mpsc::Sender<DbCmd>,
    dao: Dao,
    cache: Arc<MetaCache>,
}

impl std::fmt::Debug for DbClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DbClient")
    }
}

impl DbClient {
    pub(crate) fn new(tx: mpsc::Sender<DbCmd>, dao: Dao, cache: Arc<MetaCache>) -> Self {
        Self { tx, dao, cache }
    }

    async fn call<T, F>(&self, make: F) -> Result<T, BoxError>
    where
        F: FnOnce(oneshot::Sender<Result<T, BoxError>>) -> DbCmd,
    {
        let (rtx, rrx) = oneshot::channel();
        self.tx
            .send(make(rtx))
            .await
            .map_err(|_| boxed_io_error(io::ErrorKind::Other, "DB executor not running"))?;
        rrx
            .await
            .map_err(|_| boxed_io_error(io::ErrorKind::Other, "DB executor closed"))?
    }

    pub async fn get_meta(&self, file_name: &str) -> Result<Option<GetMetaOut>, BoxError> {
        let (cached, ver) = self.cache.get_with_version(file_name);
        if let Some(meta) = cached {
            return Ok(Some(meta));
        }
        let fetched = get_meta(&self.dao, file_name).await?;
        if let Some(ref meta) = fetched {
            self.cache
                .insert_if_version(file_name, meta.clone(), ver);
        }
        Ok(fetched)
    }

    pub async fn put_meta(
        &self,
        file_name: &str,
        new_source_id: &str,
        hash256: &str,
        compressed: bool,
        size: u64,
        crc32: Option<u32>,
    ) -> Result<PutMetaOut, BoxError> {
        let (n, id, h) = (
            file_name.to_string(),
            new_source_id.to_string(),
            hash256.to_string(),
        );
        self.call(move |reply| DbCmd::PutMeta {
            file_name: n,
            new_source_id: id,
            hash256: h,
            compressed,
            size,
            crc32,
            reply,
        })
        .await
    }

    pub async fn delete_meta(&self, pattern: &str, use_regex: bool) -> Result<Vec<String>, BoxError> {
        let p = pattern.to_string();
        self.call(move |reply| DbCmd::DeleteMeta {
            pattern: p,
            use_regex,
            reply,
        })
        .await
    }

    pub async fn dedup_or_link(
        &self,
        file_name: &str,
        hash256: &str,
        compressed: bool,
    ) -> Result<Option<String>, BoxError> {
        let (n, h) = (file_name.to_string(), hash256.to_string());
        self.call(move |reply| DbCmd::DedupOrLink {
            file_name: n,
            hash256: h,
            compressed,
            reply,
        })
        .await
    }

    pub async fn list(
        &self,
        pattern: &str,
        n: u64,
        isext: bool,
        use_regex: bool,
    ) -> Result<Vec<Link>, BoxError> {
        let p = pattern.to_string();
        self.call(move |reply| DbCmd::List {
            pattern: p,
            n,
            isext,
            use_regex,
            reply,
        })
        .await
    }

    pub async fn list_source_ids(&self) -> Result<Vec<String>, BoxError> {
        self.call(|reply| DbCmd::ListSourceIds { reply }).await
    }

    /// Ask the executor to finish its current command and exit.
    pub async fn shutdown(&self) -> Result<(), BoxError> {
        let (reply, reply_rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Shutdown { reply })
            .await
            .map_err(|_| boxed_io_error(io::ErrorKind::Other, "DB executor not running"))?;
        reply_rx
            .await
            .map_err(|_| boxed_io_error(io::ErrorKind::Other, "DB executor closed"))
    }
}

pub struct DbExecutor;

impl DbExecutor {
    /// Owns the `Dao`, runs startup reconciliation, then serves commands until
    /// the queue is dropped.
    pub(crate) async fn spawn(
        root: PathBuf,
        rx: mpsc::Receiver<DbCmd>,
        cache: Arc<MetaCache>,
        ready: oneshot::Sender<Result<Dao, BoxError>>,
    ) {
        let result = async {
            tokio::fs::create_dir_all(root.join("linadata"))
                .await
                .map_err(|e| boxed_io_error(e.kind(), format!("create linadata: {}", e)))?;
            let dao = Dao::new(root.join("linadata").join("meta.db"))
                .await
                .map_err(dao_to_io_error)?;
            reconcile_startup(&dao, &root).await?;
            Ok::<_, BoxError>((dao, root))
        }
        .await;

        let (dao, root) = match result {
            Ok((dao, root)) => {
                let _ = ready.send(Ok(dao.clone()));
                (dao, root)
            }
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };

        Self::run(dao, root, cache, rx).await;
    }

    async fn run(dao: Dao, root: PathBuf, cache: Arc<MetaCache>, mut rx: mpsc::Receiver<DbCmd>) {
        let _ = &root;
        while let Some(cmd) = rx.recv().await {
            if !handle(&dao, &cache, cmd).await {
                break;
            }
        }
    }
}

async fn reconcile_startup(dao: &Dao, root: &Path) -> Result<(), BoxError> {
    let known_ids: HashSet<String> = dao
        .list_source_ids()
        .await
        .map_err(dao_to_io_error)?
        .into_iter()
        .collect();
    reconcile_orphans_files(&known_ids, root).await
}

/// Handle one command. Returns `false` when the executor should stop.
async fn handle(dao: &Dao, cache: &MetaCache, cmd: DbCmd) -> bool {
    match cmd {
        DbCmd::Shutdown { reply } => {
            let _ = reply.send(());
            return false;
        }
        DbCmd::PutMeta {
            file_name,
            new_source_id,
            hash256,
            compressed,
            size,
            crc32,
            reply,
        } => {
            let _ = reply.send(
                put_meta(
                    dao,
                    cache,
                    &file_name,
                    &new_source_id,
                    &hash256,
                    compressed,
                    size,
                    crc32,
                )
                .await,
            );
        }
        DbCmd::DedupOrLink {
            file_name,
            hash256,
            compressed,
            reply,
        } => {
            let _ = reply.send(
                dedup_or_link(dao, cache, &file_name, &hash256, compressed).await,
            );
        }
        DbCmd::DeleteMeta {
            pattern,
            use_regex,
            reply,
        } => {
            let _ = reply.send(delete_meta(dao, cache, &pattern, use_regex).await);
        }
        DbCmd::List {
            pattern,
            n,
            isext,
            use_regex,
            reply,
        } => {
            let _ = reply.send(list_locked(dao, &pattern, n, isext, use_regex).await);
        }
        DbCmd::ListSourceIds { reply } => {
            let _ = reply.send(dao.list_source_ids().await.map_err(dao_to_boxed_error));
        }
    }
    true
}

async fn get_meta(dao: &Dao, file_name: &str) -> Result<Option<GetMetaOut>, BoxError> {
    let links = dao
        .get_links_by_name(file_name, false)
        .await
        .map_err(dao_to_io_error)?;
    let link = match links.first() {
        Some(l) => l,
        None => return Ok(None),
    };
    let source = dao
        .get_source_by_id(&link.source_id)
        .await
        .map_err(dao_to_io_error)?
        .ok_or_else(|| boxed_io_error(io::ErrorKind::NotFound, "File not found"))?;
    Ok(Some(GetMetaOut {
        source_id: source.id,
        compressed: source.compressed,
        size: source.size,
        hash256: source.hash256,
        crc32: source.crc32,
    }))
}

/// Apply a put to metadata. Runs serially on the executor; the caller already
/// persisted the object file, so this decides keep-vs-dedup and returns sources
/// that became unreferenced.
async fn put_meta(
    dao: &Dao,
    cache: &MetaCache,
    file_name: &str,
    new_source_id: &str,
    hash256: &str,
    compressed: bool,
    size: u64,
    crc32: Option<u32>,
) -> Result<PutMetaOut, BoxError> {
    let ext = Path::new(file_name)
        .extension()
        .unwrap_or_default()
        .to_str()
        .unwrap_or("")
        .to_string();

    let mut out = PutMetaOut {
        keep_new: true,
        released: Vec::new(),
    };

    let mut tx = dao.pool().begin().await.map_err(dao_to_io_error)?;

    let links = Dao::get_links_by_name_exec(&mut *tx, file_name, false)
        .await
        .map_err(dao_to_io_error)?;

    if let Some(link) = links.first() {
        let source = Dao::get_source_by_id_exec(&mut *tx, &link.source_id)
            .await
            .map_err(dao_to_io_error)?
            .ok_or_else(|| boxed_io_error(io::ErrorKind::NotFound, "Source not found"))?;

        // Identical content already stored: nothing to replace.
        if source.hash256 == hash256 && source.compressed == compressed {
            out.keep_new = false;
            tx.commit().await.map_err(dao_to_io_error)?;
            cache.set(
                file_name,
                GetMetaOut {
                    source_id: source.id,
                    compressed: source.compressed,
                    size: source.size,
                    hash256: source.hash256,
                    crc32: source.crc32,
                },
            );
            return Ok(out);
        }

        // New version: reference the new file, repoint the link, release the
        // old source if its refcount hits zero.
        Dao::insert_source_with_count_exec(
            &mut *tx,
            new_source_id,
            hash256,
            compressed,
            size,
            1,
            crc32,
        )
        .await
        .map_err(dao_to_io_error)?;
        Dao::update_link_source_id_exec(&mut *tx, &link.id, new_source_id)
            .await
            .map_err(dao_to_io_error)?;

        let new_count = source
            .count
            .checked_sub(1)
            .ok_or_else(|| boxed_io_error(io::ErrorKind::Other, "Source count is 0"))?;
        if new_count > 0 {
            Dao::update_source_exec(
                &mut *tx,
                &source.id,
                &source.hash256,
                source.compressed,
                source.size,
                new_count,
            )
            .await
            .map_err(dao_to_io_error)?;
        } else {
            Dao::delete_source_by_id_exec(&mut *tx, &source.id)
                .await
                .map_err(dao_to_io_error)?;
            out.released.push(source.id.clone());
        }
        tx.commit().await.map_err(dao_to_io_error)?;
        cache.set(
            file_name,
            GetMetaOut {
                source_id: new_source_id.to_string(),
                compressed,
                size,
                hash256: hash256.to_string(),
                crc32,
            },
        );
        return Ok(out);
    }

    // New file: dedup against existing sources by content hash.
    if let Some(existing) = Dao::get_source_by_hash256_exec(&mut *tx, hash256)
        .await
        .map_err(dao_to_io_error)?
    {
        if existing.compressed == compressed {
            let link_id = Uuid::new_v4().to_string();
            Dao::insert_link_with_id_exec(&mut *tx, &link_id, file_name, &ext, &existing.id)
                .await
                .map_err(dao_to_io_error)?;
            Dao::update_source_exec(
                &mut *tx,
                &existing.id,
                &existing.hash256,
                existing.compressed,
                existing.size,
                existing.count + 1,
            )
            .await
            .map_err(dao_to_io_error)?;
            tx.commit().await.map_err(dao_to_io_error)?;
            cache.set(
                file_name,
                GetMetaOut {
                    source_id: existing.id,
                    compressed: existing.compressed,
                    size: existing.size,
                    hash256: existing.hash256,
                    crc32: existing.crc32,
                },
            );
            out.keep_new = false; // reuse existing source; worker deletes the new file
            return Ok(out);
        }
    }

    let link_id = Uuid::new_v4().to_string();
    Dao::insert_source_with_count_exec(
        &mut *tx,
        new_source_id,
        hash256,
        compressed,
        size,
        1,
        crc32,
    )
    .await
    .map_err(dao_to_io_error)?;
    Dao::insert_link_with_id_exec(&mut *tx, &link_id, file_name, &ext, new_source_id)
        .await
        .map_err(dao_to_io_error)?;
    tx.commit().await.map_err(dao_to_io_error)?;
    cache.set(
        file_name,
        GetMetaOut {
            source_id: new_source_id.to_string(),
            compressed,
            size,
            hash256: hash256.to_string(),
            crc32,
        },
    );
    Ok(out)
}

/// Pre-write dedup: if no link exists yet and a source with this content hash
/// (and compression flag) is already stored, add a link to it and return its
/// id so the caller can skip writing a duplicate object file.
async fn dedup_or_link(
    dao: &Dao,
    cache: &MetaCache,
    file_name: &str,
    hash256: &str,
    compressed: bool,
) -> Result<Option<String>, BoxError> {
    let mut tx = dao.pool().begin().await.map_err(dao_to_io_error)?;
    let links = Dao::get_links_by_name_exec(&mut *tx, file_name, false)
        .await
        .map_err(dao_to_io_error)?;
    if !links.is_empty() {
        return Ok(None); // put_meta will handle the versioning path
    }
    let existing = match Dao::get_source_by_hash256_exec(&mut *tx, hash256)
        .await
        .map_err(dao_to_io_error)?
    {
        Some(src) if src.compressed == compressed => src,
        _ => return Ok(None),
    };
    let ext = Path::new(file_name)
        .extension()
        .unwrap_or_default()
        .to_str()
        .unwrap_or("")
        .to_string();
    let link_id = Uuid::new_v4().to_string();
    Dao::insert_link_with_id_exec(&mut *tx, &link_id, file_name, &ext, &existing.id)
        .await
        .map_err(dao_to_io_error)?;
    Dao::update_source_exec(
        &mut *tx,
        &existing.id,
        &existing.hash256,
        existing.compressed,
        existing.size,
        existing.count + 1,
    )
    .await
    .map_err(dao_to_io_error)?;
    tx.commit().await.map_err(dao_to_io_error)?;
    cache.set(
        file_name,
        GetMetaOut {
            source_id: existing.id.clone(),
            compressed: existing.compressed,
            size: existing.size,
            hash256: existing.hash256.clone(),
            crc32: existing.crc32,
        },
    );
    Ok(Some(existing.id))
}

/// Delete matching links, decrement refcounts, return unreferenced source ids.
async fn delete_meta(
    dao: &Dao,
    cache: &MetaCache,
    pattern: &str,
    use_regex: bool,
) -> Result<Vec<String>, BoxError> {
    let links = list_locked(dao, pattern, 0, false, use_regex).await?;
    let mut released = Vec::new();
    let mut deleted_names = Vec::with_capacity(links.len());

    let mut tx = dao.pool().begin().await.map_err(dao_to_io_error)?;
    for link in links {
        let source = Dao::get_source_by_id_exec(&mut *tx, &link.source_id)
            .await
            .map_err(dao_to_io_error)?
            .ok_or_else(|| boxed_io_error(io::ErrorKind::NotFound, "File not found"))?;
        Dao::delete_link_by_id_exec(&mut *tx, &link.id)
            .await
            .map_err(dao_to_io_error)?;
        deleted_names.push(link.name);

        let new_count = source
            .count
            .checked_sub(1)
            .ok_or_else(|| boxed_io_error(io::ErrorKind::Other, "Source count is 0"))?;
        if new_count > 0 {
            Dao::update_source_exec(
                &mut *tx,
                &source.id,
                &source.hash256,
                source.compressed,
                source.size,
                new_count,
            )
            .await
            .map_err(dao_to_io_error)?;
        } else {
            Dao::delete_source_by_id_exec(&mut *tx, &source.id)
                .await
                .map_err(dao_to_io_error)?;
            released.push(source.id.clone());
        }
    }
    tx.commit().await.map_err(dao_to_io_error)?;
    for name in &deleted_names {
        cache.invalidate(name);
    }

    Ok(released)
}

async fn list_locked(
    dao: &Dao,
    pattern: &str,
    n: u64,
    isext: bool,
    use_regex: bool,
) -> Result<Vec<Link>, BoxError> {
    let links = if isext {
        dao.get_links_by_ext(pattern).await.map_err(dao_to_io_error)?
    } else if (pattern == "" || pattern == "*") && use_regex {
        dao.get_n_links(n).await.map_err(dao_to_io_error)?
    } else if pattern.contains('*') && use_regex {
        let sql_pattern = pattern.replace('*', "%");
        dao.get_links_by_name(&sql_pattern, true)
            .await
            .map_err(dao_to_io_error)?
    } else {
        dao.get_links_by_name(pattern, false)
            .await
            .map_err(dao_to_io_error)?
    };
    Ok(links)
}

/// Filesystem cleanup against a set of known source ids. Pure file IO; used at
/// startup and by `StoreManager::reconcile_orphans`.
pub async fn reconcile_orphans_files(
    known_ids: &HashSet<String>,
    root: &Path,
) -> Result<(), BoxError> {
    let linadata_root = root.join("linadata");
    let mut removed_tmp = 0u64;
    let mut removed_tombstone = 0u64;
    let mut removed_orphan = 0u64;

    // The expected layout is linadata/<id[0..4]>/<id[4..6]>/<id>. Only
    // descend two levels so we don't accidentally chew on meta.db / logs.
    let mut top = match std::fs::read_dir(&linadata_root) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(Box::new(err)),
    };

    while let Some(top_entry) = top.next() {
        let top_entry = top_entry?;
        let top_path = top_entry.path();
        let top_meta = match top_entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !top_meta.is_dir() {
            continue;
        }
        if top_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.len() != 4)
            .unwrap_or(true)
        {
            continue;
        }

        let mid = match std::fs::read_dir(&top_path) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for mid_entry in mid {
            let mid_entry = mid_entry?;
            let mid_path = mid_entry.path();
            let mid_meta = match mid_entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if !mid_meta.is_dir() {
                continue;
            }
            if mid_path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.len() != 2)
                .unwrap_or(true)
            {
                continue;
            }

            let leaves = match std::fs::read_dir(&mid_path) {
                Ok(rd) => rd,
                Err(_) => continue,
            };
            for leaf in leaves {
                let leaf = leaf?;
                let leaf_path = leaf.path();
                let leaf_meta = match leaf.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if !leaf_meta.is_file() {
                    continue;
                }
                let name = match leaf_path.file_name().and_then(|n| n.to_str()) {
                    Some(s) => s.to_string(),
                    None => continue,
                };

                if name.contains(".tmp-") {
                    if tokio::fs::remove_file(&leaf_path).await.is_ok() {
                        removed_tmp += 1;
                    }
                    continue;
                }
                if let Some(stem) = name.strip_suffix(".deleting") {
                    if known_ids.contains(stem) {
                        let restored = mid_path.join(stem);
                        let _ = tokio::fs::rename(&leaf_path, &restored).await;
                    } else if tokio::fs::remove_file(&leaf_path).await.is_ok() {
                        removed_tombstone += 1;
                    }
                    continue;
                }

                if !known_ids.contains(&name) {
                    if tokio::fs::remove_file(&leaf_path).await.is_ok() {
                        removed_orphan += 1;
                    }
                }
            }
        }
    }

    if removed_tmp | removed_tombstone | removed_orphan > 0 {
        eprintln!(
            "[linastore] reconcile: removed_tmp={} removed_tombstone={} removed_orphan={}",
            removed_tmp, removed_tombstone, removed_orphan
        );
    }
    Ok(())
}

fn boxed_io_error(kind: io::ErrorKind, message: impl Into<String>) -> BoxError {
    Box::new(io::Error::new(kind, message.into()))
}

fn dao_to_io_error<E: std::fmt::Display>(err: E) -> io::Error {
    io::Error::other(err.to_string())
}

fn dao_to_boxed_error(err: anyhow::Error) -> BoxError {
    Box::new(io::Error::other(err.to_string()))
}
