use std::{path::{Path, PathBuf}, sync::Arc, time::Duration};

use linabase::service::StoreManager;

use crate::{
    auth::{AuthManager, HandshakeRateLimiter},
    conveyer::ConveyQueue,
    db::{DbConnection, get_db_connection},
    error::{Context, Result},
    mapper::BucketMapper,
    shutdown::Shutdown,
    vars::EnvVar,
};

/// Process-wide dependencies, constructed once at startup and passed
/// explicitly to the frontends, porter, and background tasks.
pub struct AppState {
    pub env: Arc<EnvVar>,
    pub db: Arc<DbConnection>,
    pub auth: Arc<AuthManager>,
    pub rate_limiter: Arc<HandshakeRateLimiter>,
    pub mapper: Arc<BucketMapper>,
    pub multipart_root: PathBuf,
    pub queue: Arc<ConveyQueue>,
    pub store: Arc<StoreManager>,
    /// Stage signal: stop accepting frontends and drain connections.
    pub front_shutdown: Arc<Shutdown>,
    /// Stage signal: stop the porter after the frontends are drained.
    pub porter_shutdown: Arc<Shutdown>,
    /// Signal for the background session-cleanup task.
    pub cleanup_shutdown: Arc<Shutdown>,
}

impl AppState {
    pub async fn init(root: &Path) -> Result<Arc<Self>> {
        let env = EnvVar::load();
        env.validate()?;

        let db = Arc::new(get_db_connection(&env.db_url).await?);

        let auth = Arc::new(AuthManager::new(
            Some(db.clone()),
            env.auth_required,
            env.admin_password.as_deref(),
        ));

        let rate_limiter = Arc::new(HandshakeRateLimiter::new(Duration::from_secs(60), 5));

        let mapper_path = root.join("linadata").join("mappings.db");
        let mapper = BucketMapper::new(&mapper_path)
            .await
            .context("Failed to initialize bucket mapper")?;

        let store = Arc::new(
            StoreManager::new(root)
                .await
                .map_err(|e| crate::error::err_msg(format!("Failed to initialize store: {}", e)))?,
        );

        Ok(Arc::new(Self {
            env,
            db,
            auth,
            rate_limiter,
            mapper: Arc::new(mapper),
            multipart_root: root.join("linadata").join("multipart"),
            queue: Arc::new(ConveyQueue::new()),
            store,
            front_shutdown: Arc::new(Shutdown::new()),
            porter_shutdown: Arc::new(Shutdown::new()),
            cleanup_shutdown: Arc::new(Shutdown::new()),
        }))
    }
}
