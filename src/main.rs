use std::{collections::HashMap, env, sync::Arc};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use closebook::{Error, Ledger, Month, Principal, Request};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

mod demo;

#[derive(Clone)]
struct Api {
    ledger: Ledger,
    credentials: Arc<HashMap<String, Principal>>,
}

struct ApiError(Error);
impl From<Error> for ApiError {
    fn from(value: Error) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.0.to_string()});
        let status = match &self.0 {
            Error::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Error::Forbidden | Error::SelfApproval => StatusCode::FORBIDDEN,
            Error::Missing(_) => StatusCode::NOT_FOUND,
            Error::Gaps(gaps) => {
                body["gaps"] = json!(gaps);
                StatusCode::CONFLICT
            }
            Error::Conflict(_) | Error::Period => StatusCode::CONFLICT,
            Error::Database(error) => {
                eprintln!("database: {error}");
                if matches!(error, sqlx::Error::PoolTimedOut | sqlx::Error::Io(_)) {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            }
            Error::Encoding(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(body)).into_response()
    }
}

impl Api {
    fn principal(&self, headers: &HeaderMap) -> Result<&Principal, ApiError> {
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .and_then(|token| self.credentials.get(token))
            .ok_or(ApiError(Error::Forbidden))
    }
}

async fn command(
    State(api): State<Api>,
    headers: HeaderMap,
    Json(input): Json<Request>,
) -> Result<Json<closebook::Ack>, ApiError> {
    Ok(Json(
        api.ledger.execute(api.principal(&headers)?, &input).await?,
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cut {
    through: Option<i64>,
    recorded_by: Option<chrono::DateTime<chrono::Utc>>,
}
async fn report(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(month): Path<String>,
    Query(cut): Query<Cut>,
) -> Result<Json<closebook::Report>, ApiError> {
    let actor = api.principal(&headers)?;
    let through = match (cut.through, cut.recorded_by) {
        (Some(_), Some(_)) => {
            return Err(ApiError(Error::Invalid("choose through or recorded_by")));
        }
        (None, Some(time)) => Some(api.ledger.sequence_recorded_by(actor, time).await?),
        (sequence, None) => sequence,
    };
    Ok(Json(
        api.ledger
            .report(actor, Month::try_from(month)?, through)
            .await?,
    ))
}
async fn event(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(seq): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(api.ledger.event(api.principal(&headers)?, seq).await?))
}
#[derive(Deserialize)]
struct Page {
    after: Option<i64>,
    limit: Option<i64>,
}
async fn feed(
    State(api): State<Api>,
    headers: HeaderMap,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Value>>, ApiError> {
    Ok(Json(
        api.ledger
            .changes(
                api.principal(&headers)?,
                page.after.unwrap_or(0),
                page.limit.unwrap_or(100),
            )
            .await?,
    ))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let pool = PgPool::connect(&env::var("DATABASE_URL")?).await?;
    let ledger = Ledger::new(pool.clone());
    match args.as_slice() {
        [action] if action == "install" => ledger.install().await?,
        [action, book, first] if action == "init" => {
            ledger
                .create_book(book, Month::try_from(first.clone())?)
                .await?
        }
        [action] if action == "demo" => demo::run(ledger, &pool).await?,
        [action] if action == "serve" => {
            let credentials: HashMap<String, Principal> =
                serde_json::from_str(&env::var("CLOSEBOOK_KEYS")?)?;
            if credentials.is_empty() || credentials.keys().any(|key| key.len() < 16) {
                return Err(
                    "configure at least one bearer key; each must be at least 16 characters".into(),
                );
            }
            let api = Api {
                ledger,
                credentials: Arc::new(credentials),
            };
            let app = Router::new()
                .route("/v1/events", post(command).get(feed))
                .route("/v1/events/{seq}", get(event))
                .route("/v1/months/{month}", get(report))
                .with_state(api);
            let listener = tokio::net::TcpListener::bind(
                env::var("CLOSEBOOK_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into()),
            )
            .await?;
            axum::serve(listener, app).await?;
        }
        _ => return Err("usage: closebook install | init BOOK YYYY-MM | demo | serve".into()),
    }
    Ok(())
}
