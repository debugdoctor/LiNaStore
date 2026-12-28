use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::RwLock;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

pub const DEFAULT_BUCKET: &str = "default";
const CACHE_SHARDS: usize = 16;
const MAX_ENTRIES_PER_SHARD: usize = 4096;

struct ShardedMapCache {
    shards: [RwLock<HashMap<(String, String), String>>; CACHE_SHARDS],
}

impl ShardedMapCache {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(HashMap::new())),
        }
    }

    fn shard_idx(bucket: &str, key: &str) -> usize {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bucket.hash(&mut h);
        key.hash(&mut h);
        (h.finish() as usize) % CACHE_SHARDS
    }

    fn get(&self, bucket: &str, key: &str) -> Option<String> {
        let idx = Self::shard_idx(bucket, key);
        let guard = self.shards[idx].read().ok()?;
        // Avoid allocating Strings on cache hit by looking up? HashMap<(String, String), _>
        // requires &(String, String) unless we wrap key or allocate; small key alloc is negligible
        // compared to SQLite round-trip.
        guard
            .get(&(bucket.to_string(), key.to_string()))
            .cloned()
    }

    fn insert(&self, bucket: &str, key: &str, val: String) {
        let idx = Self::shard_idx(bucket, key);
        if let Ok(mut guard) = self.shards[idx].write() {
            if guard.len() >= MAX_ENTRIES_PER_SHARD {
                guard.clear();
            }
            guard.insert((bucket.to_string(), key.to_string()), val);
        }
    }

    fn remove(&self, bucket: &str, key: &str) {
        let idx = Self::shard_idx(bucket, key);
        if let Ok(mut guard) = self.shards[idx].write() {
            guard.remove(&(bucket.to_string(), key.to_string()));
        }
    }
}

pub struct BucketMapper {
    pub pool: sqlx::SqlitePool,
    cache: ShardedMapCache,
}

impl BucketMapper {
    pub async fn new(db_path: &Path) -> Result<Self, sqlx::Error> {
        let opts = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5));

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .min_connections(1)
            .connect_with(opts)
            .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS bucket_mappings (
                bucket TEXT NOT NULL,
                key    TEXT NOT NULL,
                internal_name TEXT NOT NULL UNIQUE,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                PRIMARY KEY (bucket, key)
            )",
        )
        .execute(&pool)
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_mappings_internal ON bucket_mappings(internal_name)",
        )
        .execute(&pool)
        .await?;

        Ok(Self {
            pool,
            cache: ShardedMapCache::new(),
        })
    }

    pub async fn resolve(&self, bucket: &str, key: &str) -> Result<Option<String>, sqlx::Error> {
        if let Some(cached) = self.cache.get(bucket, key) {
            return Ok(Some(cached));
        }
        let found: Option<String> = sqlx::query_scalar(
            "SELECT internal_name FROM bucket_mappings WHERE bucket = ?1 AND key = ?2",
        )
        .bind(bucket)
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(ref val) = found {
            self.cache.insert(bucket, key, val.clone());
        }
        Ok(found)
    }

    /// Get-or-create a mapping. Reusing the same internal name across
    /// overwrites lets the store version in place instead of leaking an
    /// orphaned link + blob per write.
    pub async fn register(
        &self,
        bucket: &str,
        key: &str,
        internal_name: &str,
    ) -> Result<String, sqlx::Error> {
        if let Some(existing) = self.resolve(bucket, key).await? {
            return Ok(existing);
        }

        sqlx::query(
            "INSERT OR IGNORE INTO bucket_mappings (bucket, key, internal_name) VALUES (?1, ?2, ?3)",
        )
        .bind(bucket)
        .bind(key)
        .bind(internal_name)
        .execute(&self.pool)
        .await?;

        // Racy first-writes: return whichever name won the insert.
        let resolved: Option<String> = sqlx::query_scalar(
            "SELECT internal_name FROM bucket_mappings WHERE bucket = ?1 AND key = ?2",
        )
        .bind(bucket)
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        let winner = resolved.unwrap_or_else(|| internal_name.to_string());
        self.cache.insert(bucket, key, winner.clone());
        Ok(winner)
    }

    pub async fn delete(&self, bucket: &str, key: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM bucket_mappings WHERE bucket = ?1 AND key = ?2")
            .bind(bucket)
            .bind(key)
            .execute(&self.pool)
            .await?;
        self.cache.remove(bucket, key);
        Ok(())
    }

    pub async fn list_buckets(&self) -> Result<Vec<String>, sqlx::Error> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT bucket FROM bucket_mappings ORDER BY bucket",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn list_bucket(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<(String, String)>, sqlx::Error> {
        let pattern = format!("{}%", prefix);
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT key, internal_name FROM bucket_mappings WHERE bucket = ?1 AND key LIKE ?2 ORDER BY key",
        )
        .bind(bucket)
        .bind(&pattern)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }
}


