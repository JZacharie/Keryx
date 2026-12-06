mod application;
mod domain;
mod infrastructure;
mod interfaces;

use axum::{
    http::{header, HeaderValue, Method, StatusCode},
    middleware::from_fn_with_state,
    routing::{get, post},
    Router,
};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tower::Service;
use tower_http::services::ServeDir;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::domain::ports::job_repository::JobRepository;
use crate::infrastructure::auth::verifier::JwtVerifier;
use crate::infrastructure::docker::ContainerManager;
use crate::infrastructure::repositories::s3_job_repository::S3JobRepository;
use crate::interfaces::http::job_handlers::{create_job_handler, get_job_handler};
use crate::interfaces::http::middleware::auth::auth_middleware;

#[derive(Clone)]
pub struct AppState {
    pub jwt_verifier: Arc<JwtVerifier>,
    pub job_repository: Arc<dyn JobRepository>,
    pub container_manager: Arc<ContainerManager>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let public_key_pem = std::env::var("JWT_PUBLIC_KEY")
        .unwrap_or_else(|_| include_str!("../test_public_key.pem").to_string());

    let jwt_verifier = Arc::new(JwtVerifier::new(&public_key_pem)?);

    let s3_bucket = std::env::var("S3_BUCKET").unwrap_or_else(|_| "keryx-jobs".to_string());
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await;
    let mut s3_config_builder = aws_sdk_s3::config::Builder::from(&config);
    if let Ok(endpoint) = std::env::var("S3_ENDPOINT") {
        s3_config_builder = s3_config_builder
            .endpoint_url(endpoint)
            .force_path_style(true);
    }
    let s3_config = s3_config_builder.build();
    let s3_client = aws_sdk_s3::Client::from_conf(s3_config);
    let job_repository = Arc::new(S3JobRepository::new(s3_client, s3_bucket));

    let docker_network =
        std::env::var("DOCKER_NETWORK").unwrap_or_else(|_| "keryx_keryx-net".to_string());
    let container_manager = Arc::new(ContainerManager::new(&docker_network)?);
    tracing::info!(
        "ContainerManager initialized on network: {}",
        docker_network
    );

    let state = AppState {
        jwt_verifier,
        job_repository,
        container_manager,
    };

    let router = build_router(state);

    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "3000".to_string())
        .parse::<u16>()
        .expect("PORT must be a number");

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("Listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(
        listener,
        CorsMakeService {
            inner: router.into_make_service(),
        },
    )
    .await?;

    Ok(())
}

struct CorsMakeService<S> {
    inner: S,
}

impl<S, Target> Service<Target> for CorsMakeService<S>
where
    S: Service<Target>,
    S::Future: Send + 'static,
{
    type Response = CorsService<S::Response>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, target: Target) -> Self::Future {
        let fut = self.inner.call(target);
        Box::pin(async move {
            let inner_svc = fut.await?;
            Ok(CorsService { inner: inner_svc })
        })
    }
}

impl<S: Clone> Clone for CorsMakeService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

#[derive(Clone)]
struct CorsService<S> {
    inner: S,
}

impl<S, ResBody> Service<axum::http::Request<axum::body::Body>> for CorsService<S>
where
    S: Service<axum::http::Request<axum::body::Body>, Response = axum::http::Response<ResBody>>,
    S::Future: Send + 'static,
    ResBody: Default + Send + 'static,
{
    type Response = axum::http::Response<ResBody>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: axum::http::Request<axum::body::Body>) -> Self::Future {
        let is_options = req.method() == Method::OPTIONS;
        let origin = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_owned());

        if is_options {
            let mut resp = axum::http::Response::new(ResBody::default());
            *resp.status_mut() = StatusCode::OK;
            set_cors_headers(resp.headers_mut(), &origin);
            return Box::pin(async { Ok(resp) });
        }

        let fut = self.inner.call(req);
        Box::pin(async move {
            let mut resp = fut.await?;
            set_cors_headers(resp.headers_mut(), &origin);
            Ok(resp)
        })
    }
}

fn set_cors_headers(headers: &mut axum::http::HeaderMap, origin: &Option<String>) {
    let allowed_origin = origin
        .as_deref()
        .and_then(|o| HeaderValue::from_str(o).ok())
        .unwrap_or(HeaderValue::from_static("*"));

    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, allowed_origin);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, DELETE, PATCH, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization, X-Requested-With"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .nest_service("/", ServeDir::new("static"))
        .route("/health", get(interfaces::http::health::health_check))
        .nest(
            "/api",
            Router::new()
                .route("/secure-ping", get(interfaces::http::health::health_check))
                .route("/jobs", post(create_job_handler))
                .route("/jobs/:job_id", get(get_job_handler))
                .layer(from_fn_with_state(
                    state.jwt_verifier.clone(),
                    auth_middleware,
                )),
        )
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::use_cases::create_job::CreateJobInput;
    use crate::domain::entities::job::{Job, JobStatus};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use tokio::sync::RwLock;
    use tower::ServiceExt;

    struct InMemoryJobRepository {
        jobs: RwLock<HashMap<String, Job>>,
    }

    impl InMemoryJobRepository {
        fn new() -> Self {
            Self {
                jobs: RwLock::new(HashMap::new()),
            }
        }
    }

    #[async_trait]
    impl JobRepository for InMemoryJobRepository {
        async fn save(&self, job: &Job) -> anyhow::Result<()> {
            self.jobs.write().await.insert(job.id.clone(), job.clone());
            Ok(())
        }

        async fn get_by_id(&self, job_id: &str) -> anyhow::Result<Option<Job>> {
            Ok(self.jobs.read().await.get(job_id).cloned())
        }

        async fn exists(&self, job_id: &str) -> anyhow::Result<bool> {
            Ok(self.jobs.read().await.contains_key(job_id))
        }
    }

    fn test_app_state(repo: Arc<dyn JobRepository>) -> AppState {
        let public_key_pem = include_str!("../test_public_key.pem");
        let jwt_verifier = Arc::new(JwtVerifier::new(public_key_pem).expect("valid test key"));
        let container_manager =
            Arc::new(ContainerManager::new("keryx_test_net").expect("container manager"));
        AppState {
            jwt_verifier,
            job_repository: repo,
            container_manager,
        }
    }

    #[tokio::test]
    async fn health_endpoint_returns_ok() {
        let app = build_router(test_app_state(Arc::new(InMemoryJobRepository::new())));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["service"], "keryx-orchestrator");
    }

    #[tokio::test]
    async fn secure_ping_rejects_missing_and_invalid_tokens() {
        let app = build_router(test_app_state(Arc::new(InMemoryJobRepository::new())));

        let missing_auth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/secure-ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_auth.status(), StatusCode::UNAUTHORIZED);

        let invalid_auth = app
            .oneshot(
                Request::builder()
                    .uri("/api/secure-ping")
                    .header(header::AUTHORIZATION, "Bearer invalid-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid_auth.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn get_job_returns_404_when_missing_and_200_when_present() {
        let repo = Arc::new(InMemoryJobRepository::new());
        repo.save(&Job {
            id: "job-123".to_string(),
            status: JobStatus::Completed,
        })
        .await
        .unwrap();

        std::env::set_var("API_KEY", "test-api-key-123");
        let app = build_router(test_app_state(repo));

        let not_found = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/jobs/non-existent")
                    .header(header::AUTHORIZATION, "Bearer test-api-key-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

        let found = app
            .oneshot(
                Request::builder()
                    .uri("/api/jobs/job-123")
                    .header(header::AUTHORIZATION, "Bearer test-api-key-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(found.status(), StatusCode::OK);
        let body = found.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["id"], "job-123");
        assert_eq!(json["status"], "Completed");
    }

    #[test]
    fn create_job_input_accepts_readme_and_native_aliases() {
        let readme_payload =
            r#"{"video_url":"https://youtube.com/watch?v=abc","target_langs":["fr","es"]}"#;
        let parsed: CreateJobInput = serde_json::from_str(readme_payload).unwrap();
        assert_eq!(parsed.media_url, "https://youtube.com/watch?v=abc");
        assert_eq!(parsed.language, serde_json::json!(["fr", "es"]));

        let native_payload = r#"{"media_url":"https://youtube.com/watch?v=xyz","language":"fr"}"#;
        let parsed_native: CreateJobInput = serde_json::from_str(native_payload).unwrap();
        assert_eq!(parsed_native.media_url, "https://youtube.com/watch?v=xyz");
        assert_eq!(parsed_native.language, serde_json::json!("fr"));
    }
}
