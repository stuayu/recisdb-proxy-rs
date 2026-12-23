//! `/bndp` のトークン管理と選局の監査ログ (`/api/*` の認証の内側)。

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use super::ApiError;
use crate::web::state::WebState;

#[derive(Deserialize)]
pub struct CreateToken {
    /// 拠点名や利用者名。
    name: String,
}

pub async fn list_bndp_tokens(
    State(web_state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let tokens = web_state.database.lock().await.list_bndp_tokens()?;
    Ok(Json(json!({ "success": true, "tokens": tokens })))
}

/// 平文のトークンはこの応答でしか返さない。
pub async fn create_bndp_token(
    State(web_state): State<Arc<WebState>>,
    Json(body): Json<CreateToken>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(ApiError::bad_request("name must be 1-64 printable characters"));
    }
    let token = crate::web::auth::generate_token();
    let id = web_state.database.lock().await.create_bndp_token(name, &token)?;
    log::info!("[audit] bndp token issued id={id} name={name:?}");
    Ok(Json(json!({ "success": true, "id": id, "name": name, "token": token })))
}

/// 失効させ、そのトークンで接続中のセッションも切断する。
pub async fn revoke_bndp_token(
    State(web_state): State<Arc<WebState>>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !web_state.database.lock().await.revoke_bndp_token(id)? {
        return Err(ApiError::not_found("no active token with that id"));
    }
    let mut disconnected = 0;
    for session in web_state.session_registry.get_all().await {
        if session.token_id == Some(id) && web_state.session_registry.request_shutdown(session.id).await
        {
            disconnected += 1;
        }
    }
    log::info!("[audit] bndp token revoked id={id} disconnected={disconnected}");
    Ok(Json(json!({ "success": true, "disconnected": disconnected })))
}

#[derive(Deserialize)]
pub struct AuditQuery {
    token_id: Option<i64>,
    page: Option<u32>,
    per_page: Option<u32>,
}

pub async fn get_channel_audit(
    State(web_state): State<Arc<WebState>>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let per_page = query.per_page.unwrap_or(100).clamp(1, 500);
    let offset = (query.page.unwrap_or(1).max(1) - 1).saturating_mul(per_page);
    let entries = web_state
        .database
        .lock()
        .await
        .get_channel_audit(query.token_id, per_page, offset)?;
    Ok(Json(json!({ "success": true, "entries": entries })))
}
