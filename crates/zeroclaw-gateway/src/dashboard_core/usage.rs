//! Conversation-scoped reads of recorded model requests.

use super::{CoreCaller, CoreFailure, CoreRpc, Reach, core_caller};
use crate::AppState;
use crate::dashboard_session::{DashboardAuth, DashboardCaller, SessionAuth, current_caller};
use axum::{
    Json,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use zeroclaw_api::grants::{Resource, Verb};
use zeroclaw_config::cost::history::{DEFAULT_PAGE_SIZE, HistoryError, request_history};
use zeroclaw_rpc_client::{Method, RpcClient};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

fn unauthorized() -> Box<Response> {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Authentication required" })),
    )
        .into_response()
        .into()
}

enum Access {
    Paired(String),
    Administrator(Arc<DashboardAuth>, Arc<SessionAuth>),
    Scoped(CoreCaller),
}

impl Access {
    fn for_request(
        state: &AppState,
        headers: &HeaderMap,
        core: Option<Extension<CoreRpc>>,
        dashboard: Option<Extension<Arc<DashboardAuth>>>,
    ) -> Result<Self, Box<Response>> {
        if headers.contains_key(header::AUTHORIZATION) {
            let token = crate::api::extract_bearer_token(headers)
                .filter(|t| !t.is_empty())
                .ok_or_else(unauthorized)?;
            return Ok(Self::Paired(
                zeroclaw_config::pairing::PairingGuard::token_hash(token),
            ));
        }
        match current_caller() {
            Some(DashboardCaller::Rejected(rejection)) => {
                Err(rejection.body().into_response().into())
            }
            Some(DashboardCaller::Session(session)) if session.is_admin() => {
                let Extension(auth) = dashboard.ok_or_else(unauthorized)?;
                Ok(Self::Administrator(auth, session))
            }
            Some(DashboardCaller::Session(_)) => {
                core_caller(state, headers, core, dashboard, Reach::ScopedOnly)
                    .map(Self::Scoped)
                    .ok_or_else(|| Box::new(CoreFailure::Unavailable.into_response()))
            }
            None => Err(unauthorized()),
        }
    }

    /// Re-evaluate the exact conversation before reading and again after the
    /// blocking ledger read. The bearer/session that admitted the first page
    /// is never granted continuing access by a cursor.
    async fn conversation(&self, state: &AppState, id: &str) -> Result<String, Box<Response>> {
        match self {
            Self::Paired(hash) if !state.pairing.token_hash_is_paired(hash) => {
                return Err(unauthorized());
            }
            Self::Administrator(auth, session) => {
                let fresh = auth.recheck(state, session).await;
                if auth.is_retired() {
                    return Err(CoreFailure::Unavailable.into_response().into());
                }
                fresh
                    .admit_operator()
                    .map_err(IntoResponse::into_response)?;
            }
            Self::Scoped(caller) => {
                let bound_reader =
                    |session: &SessionAuth| -> Result<Arc<RpcClient>, Box<Response>> {
                        if let Some(rejection) = session.ended_now() {
                            return Err(rejection.body().into_response().into());
                        }
                        if !session.grants.permits(Resource::Sessions, Verb::Read) {
                            return Err(super::chat_not_permitted().into());
                        }
                        let held = caller.binding.held.lock();
                        let chat = held
                            .open
                            .get(id)
                            .filter(|chat| session.grants.may_use_agent(&chat.agent_alias))
                            .ok_or_else(|| CoreFailure::NotFound.into_response())?;
                        Ok(Arc::clone(&chat.client))
                    };
                // This is the chat's own remote-owner connection. The core
                // checks both its principal and the live TUI ownership.
                let client = bound_reader(&caller.session)?;
                client
                    .call::<Value>(Method::SessionState, json!({ "session_id": id }))
                    .await
                    .map_err(|error| match caller.failure(error) {
                        CoreFailure::Forbidden(_) => CoreFailure::NotFound.into_response(),
                        failure => failure.into_response(),
                    })?;
                let fresh = match caller.auth.recheck(state, &caller.session).await {
                    DashboardCaller::Session(fresh) => fresh,
                    DashboardCaller::Rejected(rejection) => {
                        return Err(rejection.body().into_response().into());
                    }
                };
                if caller.auth.is_retired() || !Arc::ptr_eq(&client, &bound_reader(&fresh)?) {
                    return Err(CoreFailure::NotFound.into_response().into());
                }
                return Ok(format!("rpc_{id}"));
            }
            Self::Paired(_) => {}
        }

        let backend = state.session_backend.as_ref().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Session persistence unavailable" })),
            )
                .into_response()
        })?;
        let key = crate::api::resolve_gateway_session_key(id, |key| backend.session_exists(key));
        if !backend.session_exists(&key) {
            return Err(CoreFailure::NotFound.into_response().into());
        }
        // The session list exposes the full storage key. Only RPC Chat stores
        // a prefix that is absent from the accounting scope.
        let other_key = key
            .strip_prefix("rpc_")
            .map_or_else(|| format!("rpc_{key}"), str::to_owned);
        // Two distinct persisted conversations can share one ledger key
        // (e.g. a caller-supplied RPC ID and a gateway key). Their rows
        // carry no namespace with which to separate them.
        if backend.session_exists(&other_key) {
            return Err(CoreFailure::NotFound.into_response().into());
        }
        Ok(key)
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/sessions/{id}/usage/requests",
        axum::routing::get(requests),
    )
}

async fn requests(
    State(state): State<AppState>,
    core: Option<Extension<CoreRpc>>,
    dashboard: Option<Extension<Arc<DashboardAuth>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    let access = match Access::for_request(&state, &headers, core, dashboard) {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let conversation = match access.conversation(&state, &id).await {
        Ok(conversation) => conversation,
        Err(response) => return *response,
    };
    let data_dir = state.config.read().data_dir.clone();
    let key = conversation.clone();
    let page = tokio::task::spawn_blocking(move || {
        // RPC chat persists a prefixed session key but scopes its provider
        // calls to the bare ID. A WebSocket or channel uses its storage key.
        let accounting_id = key.strip_prefix("rpc_").unwrap_or(&key);
        request_history(
            &data_dir,
            accounting_id,
            &key,
            query.limit.unwrap_or(DEFAULT_PAGE_SIZE),
            query.cursor.as_deref(),
        )
    })
    .await;
    match access.conversation(&state, &id).await {
        Ok(current) if current == conversation => {}
        Ok(_) => return CoreFailure::NotFound.into_response(),
        Err(response) => return *response,
    }
    match page {
        Ok(Ok(page)) => {
            ([(header::CACHE_CONTROL, "private, no-store")], Json(page)).into_response()
        }
        Ok(Err(e)) => {
            let status = match e {
                HistoryError::InvalidLimit | HistoryError::InvalidCursor => StatusCode::BAD_REQUEST,
                HistoryError::StaleCursor => StatusCode::CONFLICT,
                HistoryError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(json!({ "error": e.to_string() }))).into_response()
        }
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Request history unavailable" })),
        )
            .into_response(),
    }
}
