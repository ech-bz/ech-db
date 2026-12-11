use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Deserialize;

use ech_db_protocol::error::Reject;
use ech_db_protocol::id::{Root, Txid};
use ech_db_protocol::value::{Esid, Request};

use crate::error::PlatformError;
use crate::log::{Dir, History};
use crate::server::Server;
use crate::timing::{self, Timer};

const CONTENT_TYPE: &str = "application/octet-stream";
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);

impl Server {
    pub const BODY_LIMIT: usize = 12 * 1024 * 1024;
    pub const MAX_LIMIT: u64 = 1024;

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/{root}/append", post(Server::append_request))
            .route(
                "/{root}/query",
                post(Server::query_request).layer(axum::middleware::from_fn(timing::middleware)),
            )
            .route("/{root}/tx", get(Server::history_request))
            .layer(DefaultBodyLimit::max(Self::BODY_LIMIT))
            .with_state(self.clone())
    }

    async fn append_request(
        State(server): State<Arc<Server>>,
        Path(root): Path<String>,
        body: Bytes,
    ) -> Response {
        let root = match root.parse::<Root>() {
            Ok(root) => root,
            Err(_) => return ApiError::reject(Reject::BadRequest).into_response(),
        };
        let requests = match bcs::from_bytes::<Vec<Request>>(&body) {
            Ok(requests) => requests,
            Err(_) => return ApiError::reject(Reject::BadRequest).into_response(),
        };
        match tokio::time::timeout(REQUEST_DEADLINE, server.append(root, requests)).await {
            Ok(Ok(outcomes)) => Self::encoded(&outcomes),
            Ok(Err(error)) => ApiError::from(error).into_response(),
            Err(_) => Self::deadline("append"),
        }
    }

    #[tracing::instrument(target = "latency", level = "debug", name = "query.server", skip_all,
        fields(root = %root, requests = tracing::field::Empty, input_bytes = body.len()))]
    async fn query_request(
        State(server): State<Arc<Server>>,
        Path(root): Path<String>,
        body: Bytes,
    ) -> Response {
        let _handler = Timer::new("db_handler");
        let decode = Timer::new("db_decode");
        let root = match root.parse::<Root>() {
            Ok(root) => root,
            Err(_) => return ApiError::reject(Reject::BadRequest).into_response(),
        };
        let requests = match tracing::debug_span!(target: "latency", "query.decode_request")
            .in_scope(|| bcs::from_bytes::<Vec<Request>>(&body))
        {
            Ok(requests) => requests,
            Err(_) => return ApiError::reject(Reject::BadRequest).into_response(),
        };
        tracing::Span::current().record("requests", requests.len());
        drop(decode);
        let outcome = tokio::time::timeout(REQUEST_DEADLINE, server.query(root, requests)).await;
        let _encode = Timer::new("db_encode");
        match outcome {
            Ok(Ok(outcomes)) => {
                let bytes = outcomes
                    .iter()
                    .map(|outcome| outcome.result.len())
                    .sum::<usize>();
                tracing::debug_span!(target: "latency", "query.encode_response",
                    result_bytes = bytes)
                .in_scope(|| Self::encoded(&outcomes))
            }
            Ok(Err(error)) => ApiError::from(error).into_response(),
            Err(_) => Self::deadline("query"),
        }
    }

    async fn history_request(
        State(server): State<Arc<Server>>,
        Path(root): Path<String>,
        Query(params): Query<HistoryQuery>,
    ) -> Response {
        let root = match root.parse::<Root>() {
            Ok(root) => root,
            Err(_) => return ApiError::reject(Reject::BadRequest).into_response(),
        };
        let dir = match params.dir.as_deref().and_then(Dir::parse) {
            Some(dir) => dir,
            None => return ApiError::reject(Reject::BadRequest).into_response(),
        };
        let from = match params.from.as_deref() {
            None => None,
            Some(text) => match text.parse::<Txid>() {
                Ok(txid) => Some(txid),
                Err(_) => return ApiError::reject(Reject::BadRequest).into_response(),
            },
        };
        let limit = match params.limit.as_deref() {
            None => return ApiError::reject(Reject::BadRequest).into_response(),
            Some(text) => match text.parse::<u64>() {
                Ok(limit) if limit > 0 && limit <= Self::MAX_LIMIT => limit,
                _ => return ApiError::reject(Reject::BadRequest).into_response(),
            },
        };
        let esid = match params.esid.as_deref() {
            None => None,
            Some(text) => match text.parse::<Esid>() {
                Ok(esid) => Some(esid),
                Err(_) => return ApiError::reject(Reject::BadRequest).into_response(),
            },
        };
        let outcome = tokio::time::timeout(
            REQUEST_DEADLINE,
            server.history(
                root,
                History {
                    dir,
                    from,
                    limit,
                    esid,
                },
            ),
        )
        .await;
        match outcome {
            Ok(Ok((records, length))) => {
                let mut response = Self::encoded(&records);
                if let Some(length) = length {
                    response.headers_mut().insert(
                        "x-history-length",
                        length.to_string().parse().expect("u64 header"),
                    );
                }
                response
            }
            Ok(Err(error)) => ApiError::from(error).into_response(),
            Err(_) => Self::deadline("history"),
        }
    }

    fn deadline(operation: &'static str) -> Response {
        tracing::warn!(operation, deadline_ms = REQUEST_DEADLINE.as_millis() as u64,
            "request deadline exceeded");
        ApiError::reject(Reject::Unavailable).into_response()
    }

    fn encoded<T: serde::Serialize>(value: &T) -> Response {
        match bcs::to_bytes(value) {
            Ok(bytes) => ([(header::CONTENT_TYPE, CONTENT_TYPE)], bytes).into_response(),
            Err(_) => ApiError::reject(Reject::Integrity).into_response(),
        }
    }
}

#[derive(Deserialize)]
struct HistoryQuery {
    dir: Option<String>,
    from: Option<String>,
    limit: Option<String>,
    esid: Option<String>,
}

struct ApiError(PlatformError);

impl ApiError {
    fn reject(reject: Reject) -> Self {
        Self(PlatformError::Reject(reject))
    }

    fn status(reject: &Reject) -> StatusCode {
        match reject {
            Reject::BadSignature => StatusCode::FORBIDDEN,
            Reject::Duplicate => StatusCode::CONFLICT,
            Reject::NotFound | Reject::ProgramNotFound | Reject::NotAProgram => {
                StatusCode::NOT_FOUND
            }
            Reject::Integrity => StatusCode::INTERNAL_SERVER_ERROR,
            Reject::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::BAD_REQUEST,
        }
    }
}

impl From<PlatformError> for ApiError {
    fn from(error: PlatformError) -> Self {
        Self(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, reject) = match self.0 {
            PlatformError::Reject(reject) => (Self::status(&reject), reject),
            PlatformError::Fdb(error) => {
                tracing::warn!(error = %error, "fdb failure");
                (StatusCode::SERVICE_UNAVAILABLE, Reject::Unavailable)
            }
        };
        let bytes = bcs::to_bytes(&reject).expect("reject encodes");
        (status, [(header::CONTENT_TYPE, CONTENT_TYPE)], bytes).into_response()
    }
}
