pub mod acp;
pub mod api;
pub mod auth;
pub mod backup;
pub mod client_update;
pub mod config;
pub mod db;
pub mod domain;
pub mod error;
mod fcm;
pub mod media;
pub mod model;
pub mod personal_agent;
pub mod push;
pub mod sessions;
pub mod settings;
pub mod state;
pub mod supervisor;
pub mod ws;

use axum::extract::Request;
use axum::http::{header, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;
use config::Config;
use state::{AppState, SharedState};
use std::net::SocketAddr;
use std::time::Instant;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

/// 构建完整路由（API + 可选静态托管）。测试复用。
pub fn build_router(state: SharedState, cfg: &Config) -> Router {
    // V2 P4-1：维护模式闸。恢复进行中除当前恢复请求外所有 /v1 请求（含 WS 升级）503。
    // 未知的 /v1 路径回 JSON 404（带 CORS）：客户端比服务端新时能说清楚是版本问题。
    // 不设这个会落到下面的静态托管兜底，POST 回一个不带 CORS 的 405，客户端只看到 Failed to fetch。
    let v1 = api::router(cfg, &state)
        .fallback(|| async { error::AppError::not_found("unknown_api") })
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            backup::maintenance_gate,
        ));
    let mut app = Router::new()
        .nest("/v1", v1)
        // panic 也回 JSON 500：放在 CORS 内侧，响应穿过 CORS 层照常补头。
        // （500 不在 CF Error Pages 替换列表内，body 能透传给客户端。）
        .layer(CatchPanicLayer::custom(
            |err: Box<dyn std::any::Any + Send>| {
                let msg = err
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| err.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown");
                error::AppError::internal(format!("handler panic: {msg}")).into_response()
            },
        ))
        .layer(axum::middleware::from_fn(log_http_anomalies))
        .layer(CorsLayer::permissive())
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<_>| {
                // Authenticated media and WebSocket upgrades can carry short-lived tickets in the query.
                tracing::debug_span!("request", method = %req.method(), path = %req.uri().path())
            }),
        )
        .with_state(state);
    if let Some(dist) = &cfg.app_dist {
        let index = format!("{dist}/index.html");
        let pages = ServeDir::new(dist).not_found_service(ServeFile::new(index));
        // 网页端的 CSP 与 Tauri 壳一致（tauri.conf.json）。登录凭据存在 localStorage，
        // 一旦有 XSS 就能拿走：CSP 只允许本站脚本，是最后一道闸。
        let headers = tower::ServiceBuilder::new()
            .layer(SetResponseHeaderLayer::if_not_present(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(WEB_CSP),
            ))
            .layer(SetResponseHeaderLayer::if_not_present(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ))
            .layer(SetResponseHeaderLayer::if_not_present(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ));
        app = app.fallback_service(headers.service(pages));
    }
    app
}

/// 和 app/src-tauri/tauri.conf.json 的 csp 保持一致，另加不许被别的站点嵌进 iframe（点击劫持）。
const WEB_CSP: &str = "default-src 'self'; connect-src 'self' http: https: ws: wss:; img-src 'self' data: blob: http: https:; media-src 'self' http: https: blob:; frame-src 'self' http: https: blob:; object-src 'none'; style-src 'self' 'unsafe-inline'; script-src 'self'; base-uri 'self'; frame-ancestors 'self'";

/// HTTP 慢请求阈值（毫秒）；长轮询与 WS 升级接口不计入慢请求告警。
const HTTP_SLOW_THRESHOLD_MS: u64 = 1000;

fn is_long_poll_path(path: &str) -> bool {
    path.ends_with("/bot/updates")
}

/// 记录 HTTP 4xx/5xx 与慢请求的结构化日志（仅记录 method/path/status/latency_ms，绝不记录 query，避免 ticket/token 泄漏）。
pub(crate) async fn log_http_anomalies(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let started = Instant::now();
    let res = next.run(req).await;
    let status = res.status().as_u16();
    let latency_ms = started.elapsed().as_millis() as u64;

    if status >= 500 {
        tracing::error!(%method, %path, status, latency_ms, "http server error");
    } else if status >= 400 {
        tracing::warn!(%method, %path, status, latency_ms, "http client error");
    } else if status != 101 && latency_ms >= HTTP_SLOW_THRESHOLD_MS && !is_long_poll_path(&path) {
        tracing::warn!(%method, %path, status, latency_ms, "http slow request");
    }

    res
}

pub async fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let cfg = Config::from_env();
    std::fs::create_dir_all(&cfg.files_dir).expect("create files dir failed");
    let pool = db::connect(&cfg.database_url).await;
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("migrations failed");
    backup::recover_interrupted_restore(&pool, std::path::Path::new(&cfg.files_dir))
        .await
        .expect("interrupted backup restore recovery failed");
    if let Err(e) = acp::reset_stale_acp_state(&pool).await {
        tracing::warn!(error = %e, "failed to reset stale acp state on startup");
    }

    let state = AppState::new_with_fcm(pool.clone(), cfg.clone(), fcm::FcmFile::from_env());
    supervisor::spawn_background_loops(state.clone());
    spawn_record_preview_backfill(state.clone());
    personal_agent::spawn_internal_listener(state.clone()).await;
    personal_agent::spawn_task_dispatcher(state.clone());
    let app = build_router(state.clone(), &cfg);

    // 撤回附件 & 未关联的过期 ACP 附件定时清扫（默认每小时）：
    // 过保留期的附件行删除、无引用的物理文件清掉。
    // 首轮立即执行——停机期间过期的行不该等到下一个整点。
    {
        let files_dir = cfg.files_dir.clone();
        let ttl = std::time::Duration::from_secs(cfg.recall_attachment_ttl_secs);
        let every = std::time::Duration::from_secs(cfg.recall_sweep_interval_secs);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            loop {
                tick.tick().await;
                let Some(_storage) = backup::storage_operation(&state) else {
                    continue;
                };
                match domain::sweep_recalled_attachments(&pool, &files_dir, ttl).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(swept = n, "recalled attachments swept"),
                    Err(e) => tracing::error!(error = %e, "recalled attachment sweep failed"),
                }
                match domain::sweep_unattached_attachments(
                    &pool,
                    &files_dir,
                    std::time::Duration::from_secs(86400),
                )
                .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(swept = n, "abandoned uploads swept"),
                    Err(e) => tracing::error!(error = %e, "abandoned upload sweep failed"),
                }
                match acp::sweep_orphan_acp_attachments(&pool, &files_dir).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(swept = n, "orphan acp attachments swept"),
                    Err(e) => tracing::error!(error = %e, "orphan acp attachment sweep failed"),
                }
                match api::harness::sweep_expired_harness_sessions(&pool, &files_dir).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(swept = n, "expired harness notifications and tasks swept"),
                    Err(e) => tracing::error!(error = %e, "harness cleanup failed"),
                }
            }
        });
    }

    let addr: SocketAddr = format!("{}:{}", cfg.bind, cfg.port).parse().unwrap();
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind failed");
    tracing::info!(%addr, "chat-server listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .expect("server error");
}

/// 启动后异步分批回填历史 `messages.record_preview`，避免在 0055 迁移事务里长时间持锁或阻塞启动。
/// 回填完成前 `message_views` 对未回填行从 `m.record` 兼容计算；每批只持有短时行锁，
/// 遇到备份恢复维护窗口会自动让出，全部扫描完成后退出。
fn spawn_record_preview_backfill(state: SharedState) {
    tokio::spawn(async move {
        const BATCH_SIZE: i64 = 100;
        const MAX_CONSECUTIVE_ERRORS: usize = 10;

        let mut last_id = None;
        let mut total_updated = 0usize;
        let mut consecutive_errors = 0usize;

        loop {
            let batch_res = {
                let Some(_storage) = backup::storage_operation(&state) else {
                    // 维护模式（备份恢复）进行中：让出锁并稍后重试
                    last_id = None;
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                };
                match state.pool.acquire().await {
                    Ok(mut conn) => {
                        domain::backfill_record_previews_batch(&mut conn, last_id, BATCH_SIZE).await
                    }
                    Err(e) => Err(error::AppError::from(e)),
                }
            };

            match batch_res {
                Ok(batch) => {
                    consecutive_errors = 0;
                    total_updated += batch.updated;
                    if (batch.scanned as i64) < BATCH_SIZE {
                        if total_updated > 0 {
                            tracing::info!(
                                updated = total_updated,
                                "record_preview background backfill completed"
                            );
                        } else {
                            tracing::debug!("record_preview background backfill: nothing to update");
                        }
                        break;
                    }
                    last_id = batch.last_id;
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(e) => {
                    consecutive_errors += 1;
                    tracing::warn!(
                        error = ?e,
                        attempt = consecutive_errors,
                        "record_preview background backfill batch failed"
                    );
                    if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                        tracing::error!(
                            updated = total_updated,
                            "record_preview background backfill stopped after repeated errors; message_views fallback remains active"
                        );
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::is_long_poll_path;

    #[test]
    fn long_poll_paths_are_excluded_from_slow_request_warnings() {
        assert!(is_long_poll_path("/v1/bot/updates"));
        assert!(!is_long_poll_path("/v1/messages"));
        assert!(!is_long_poll_path("/v1/server-info"));
    }
}
