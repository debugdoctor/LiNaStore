use std::sync::Arc;
use tracing::{event, instrument};

use crate::state::AppState;

use super::advanced_service::run_advanced_server;
use super::http_service::run_http_server;
use super::s3_service::run_s3_server;

#[instrument(skip_all)]
pub async fn front(state: Arc<AppState>) {
    event!(tracing::Level::INFO, "Front started");

    let ip = state.env.ip_address.clone();
    let http_port = state.env.http_port.clone();
    let advanced_port = state.env.advanced_port.clone();
    let s3_port = state.env.s3_port.clone();

    let http_addr = format!("{}:{}", ip, http_port);
    let advanced_addr = format!("{}:{}", ip, advanced_port);
    let s3_addr = format!("{}:{}", ip, s3_port);

    tokio::join!(
        async {
            run_http_server(&http_addr, Arc::clone(&state)).await;
            event!(tracing::Level::WARN, "HTTP server exited");
        },
        async {
            run_advanced_server(&advanced_addr, Arc::clone(&state)).await;
            event!(tracing::Level::WARN, "Advanced server exited");
        },
        async {
            run_s3_server(&s3_addr, Arc::clone(&state)).await;
            event!(tracing::Level::WARN, "S3 server exited");
        },
    );
}
