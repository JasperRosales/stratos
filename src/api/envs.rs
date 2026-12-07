use crate::error::{find_env, ApiError, ApiResult};
use crate::models::{mask, EnvVar, PutVar, VarOut};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use uuid::Uuid;

/// List environment variables — values are always masked.
pub async fn list_vars(State(state): State<AppState>, Path(env_id): Path<String>) -> ApiResult<Json<Vec<VarOut>>> {
    let env = find_env(&state, &env_id).await?;
    let vars = sqlx::query_as::<_, EnvVar>("SELECT * FROM env_vars WHERE env_id = ? ORDER BY key")
        .bind(&env.id)
        .fetch_all(&state.db)
        .await?;
    Ok(Json(
        vars.into_iter()
            .map(|v| VarOut { id: v.id, env_id: v.env_id, key: v.key, value: mask(&v.value) })
            .collect(),
    ))
}

/// Create or update one environment variable. Changes apply to the next
/// deployment into that environment (running processes are not restarted).
pub async fn put_var(
    State(state): State<AppState>,
    Path(env_id): Path<String>,
    Json(req): Json<PutVar>,
) -> ApiResult<(StatusCode, Json<VarOut>)> {
    let env = find_env(&state, &env_id).await?;
    let key = req.key.trim();
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || key.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return Err(ApiError::bad_request("env var key must be alphanumeric/underscore, not starting with a digit"));
    }

    let id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO env_vars (id, env_id, key, value) VALUES (?, ?, ?, ?) \
         ON CONFLICT(env_id, key) DO UPDATE SET value = excluded.value",
    )
    .bind(&id)
    .bind(&env.id)
    .bind(key)
    .bind(&req.value)
    .execute(&state.db)
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(VarOut { id, env_id: env.id, key: key.to_string(), value: mask(&req.value) }),
    ))
}

pub async fn delete_var(State(state): State<AppState>, Path((env_id, key)): Path<(String, String)>) -> ApiResult<StatusCode> {
    let env = find_env(&state, &env_id).await?;
    sqlx::query("DELETE FROM env_vars WHERE env_id = ? AND key = ?")
        .bind(&env.id)
        .bind(&key)
        .execute(&state.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
