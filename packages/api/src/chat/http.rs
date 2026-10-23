//! `GET /api/rides/{ride_id}/chat/messages`: read-only history.
//!
//! An ordinary authenticated route (behind `auth_middleware`), for clients
//! that want history without a socket and for future support tooling. Only a
//! participant gets their own conversation; the ride's other conversations
//! (a previous driver's, say) stay hidden.

use std::sync::Arc;

use axum::Json;
use axum::extract::Extension;
use axum::extract::{Path, Query};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};

use super::frames::ChatMessage;
use crate::APIContext;
use crate::queries::ride_chat::RideChatQueries;
use db_store::Database;

const DEFAULT_LIMIT: u32 = 100;
const MAX_LIMIT: u32 = 500;

#[derive(Debug, Deserialize)]
pub struct ListMessagesQuery {
    #[serde(default)]
    pub after_seq: u32,
    pub limit: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct ListMessagesResponse {
    pub conversation_id: String,
    pub messages: Vec<ChatMessage>,
}

pub async fn list_messages(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(user_id): Extension<String>,
    Path(ride_id): Path<String>,
    Query(query): Query<ListMessagesQuery>,
) -> Result<Json<ListMessagesResponse>, AppError> {
    history(&ctx.db, &ride_id, &user_id, &query).await.map(Json)
}

/// The route's logic, on the database alone.
pub async fn history(
    db: &Database,
    ride_id: &str,
    user_id: &str,
    query: &ListMessagesQuery,
) -> Result<ListMessagesResponse, AppError> {
    let Some(conv) = db.chat_latest_for_participant(ride_id, user_id).await?
    else {
        // Someone else's ride, or one with no chat: indistinguishable from
        // outside, on purpose.
        return Err(AppError::NotFound("No chat for this ride".into()));
    };
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let messages =
        db.chat_messages_after(&conv.id, query.after_seq, limit).await?;
    Ok(ListMessagesResponse {
        conversation_id: conv.id,
        messages,
    })
}
