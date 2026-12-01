//! Authentication and API credential HTTP use cases.
use super::{ApiErr, pg, pg_err};
use crate::AppState;
use crate::err::{fail, not_found, unauthorized, validation};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use platform::ApiKey;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) enum Actor {
    User(Uuid),
    Key(ApiKey),
}

impl Actor {
    pub(crate) fn user_id(&self) -> Uuid {
        match self {
            Self::User(id) => *id,
            Self::Key(key) => key.owner_user_id,
        }
    }
}

pub(crate) async fn actor_from(headers: &HeaderMap, state: &AppState) -> Result<Actor, ApiErr> {
    if let Some(raw) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if !state.bootstrap_key.is_empty() && raw == state.bootstrap_key {
            let username = std::env::var("KB_ADMIN_USERNAME").map_err(|_| unauthorized())?;
            let pool = pg().await?;
            let (id, _, _) = platform::find_user_by_email(&pool, username.trim())
                .await
                .map_err(pg_err)?
                .ok_or_else(unauthorized)?;
            return Ok(Actor::User(id));
        }
        let hash = platform::hash_password(raw);
        let Ok(pool) = platform::connect().await else {
            return Err(unauthorized());
        };
        let key = platform::find_api_key_by_hash(&pool, &hash)
            .await
            .map_err(pg_err)?
            .ok_or_else(unauthorized)?;
        return Ok(Actor::Key(key));
    }
    let raw = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(unauthorized)?;
    let token = raw.strip_prefix("Bearer ").ok_or_else(unauthorized)?;
    let uid = platform::parse_jwt(token, &state.jwt_secret).map_err(|_| unauthorized())?;
    Ok(Actor::User(uid))
}

pub(super) async fn user_from(headers: &HeaderMap, state: &AppState) -> Result<Uuid, ApiErr> {
    Ok(actor_from(headers, state).await?.user_id())
}
#[derive(Deserialize)]
pub(super) struct AuthBody {
    #[serde(default, alias = "username")]
    email: String,
    #[serde(default)]
    password: String,
}

#[derive(Serialize)]
pub(super) struct TokenBody {
    token: String,
    user_id: Uuid,
}

pub(super) async fn register(
    State(_state): State<AppState>,
    Json(_body): Json<AuthBody>,
) -> Result<Json<TokenBody>, ApiErr> {
    Err(fail(
        StatusCode::GONE,
        "GONE",
        "registration is disabled; use the configured account",
    ))
}

pub(super) async fn login(
    State(state): State<AppState>,
    Json(body): Json<AuthBody>,
) -> Result<Json<TokenBody>, ApiErr> {
    if body.email.trim().is_empty() || body.password.is_empty() {
        return Err(unauthorized());
    }
    let email = body.email.trim().to_owned();
    if !platform::ldap_url().is_empty() {
        let ldap_email = email.clone();
        let password = body.password.clone();
        tokio::task::spawn_blocking(move || platform::ldap_bind(&ldap_email, &password))
            .await
            .map_err(|_| unauthorized())?
            .map_err(|_| unauthorized())?;
        let pool = pg().await?;
        let id = if let Some((id, _, _)) = platform::find_user_by_email(&pool, &email)
            .await
            .map_err(pg_err)?
        {
            id
        } else {
            let id = Uuid::new_v4();
            platform::insert_user(&pool, id, &email, None)
                .await
                .map_err(pg_err)?;
            id
        };
        let token =
            platform::issue_jwt(id, &state.jwt_secret).map_err(|e| validation(&e.to_string()))?;
        return Ok(Json(TokenBody { token, user_id: id }));
    }
    let pool = pg().await?;
    let (id, _email, password_hash) = platform::find_user_by_email(&pool, &email)
        .await
        .map_err(pg_err)?
        .ok_or_else(unauthorized)?;
    let valid = tokio::task::spawn_blocking(move || {
        platform::verify_password(&body.password, &password_hash)
    })
    .await
    .map_err(|_| unauthorized())?;
    if !valid {
        return Err(unauthorized());
    }
    let token =
        platform::issue_jwt(id, &state.jwt_secret).map_err(|e| validation(&e.to_string()))?;
    Ok(Json(TokenBody { token, user_id: id }))
}

#[derive(Serialize)]
pub(super) struct MeBody {
    id: Uuid,
    email: String,
}

pub(super) async fn me(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<MeBody>, ApiErr> {
    let uid = user_from(&headers, &state).await?;
    let pool = pg().await?;
    let (id, email) = platform::find_user_by_id(&pool, uid)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("user"))?;
    Ok(Json(MeBody { id, email }))
}

#[derive(Deserialize)]
pub(super) struct PatchMe {
    email: Option<String>,
}

impl PatchMe {
    fn validate(&self) -> Result<(), ApiErr> {
        if self.email.is_some() {
            return Err(fail(
                StatusCode::CONFLICT,
                "LOGIN_IDENTITY_IMMUTABLE",
                "the login identity cannot be changed through profile updates",
            ));
        }
        Ok(())
    }
}

pub(super) async fn patch_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PatchMe>,
) -> Result<Json<MeBody>, ApiErr> {
    let uid = user_from(&headers, &state).await?;
    // Both LDAP login and configured administrator ownership use this identity.
    body.validate()?;
    let pool = pg().await?;
    let (id, email) = platform::find_user_by_id(&pool, uid)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("user"))?;
    Ok(Json(MeBody { id, email }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewApiKey {
    name: String,
}

#[derive(Serialize)]
pub(super) struct ApiKeyView {
    id: Uuid,
    name: String,
    prefix: String,
    owner_user_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

pub(super) async fn create_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<NewApiKey>,
) -> Result<(StatusCode, Json<ApiKeyView>), ApiErr> {
    let uid = user_from(&headers, &state).await?;
    if body.name.trim().is_empty() {
        return Err(validation("name required"));
    }
    let pool = pg().await?;
    let raw = format!("kb_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let key = ApiKey {
        id: Uuid::new_v4(),
        name: body.name,
        key_hash: platform::hash_password(&raw),
        prefix: raw.chars().take(10).collect(),
        owner_user_id: uid,
    };
    platform::insert_api_key(
        &pool,
        platform::NewApiKey {
            id: key.id,
            name: &key.name,
            key_hash: &key.key_hash,
            prefix: &key.prefix,
            owner_user_id: uid,
        },
    )
    .await
    .map_err(pg_err)?;
    Ok((
        StatusCode::CREATED,
        Json(ApiKeyView {
            id: key.id,
            name: key.name,
            prefix: key.prefix,
            owner_user_id: uid,
            token: Some(raw),
        }),
    ))
}

pub(super) async fn list_api_keys(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ApiKeyView>>, ApiErr> {
    let uid = user_from(&headers, &state).await?;
    let pool = pg().await?;
    let keys = platform::list_api_keys_for_user(&pool, uid)
        .await
        .map_err(pg_err)?;
    Ok(Json(
        keys.into_iter()
            .map(|key| ApiKeyView {
                id: key.id,
                name: key.name,
                prefix: key.prefix,
                owner_user_id: uid,
                token: None,
            })
            .collect(),
    ))
}

pub(super) async fn delete_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key_id): Path<Uuid>,
) -> Result<StatusCode, ApiErr> {
    let uid = user_from(&headers, &state).await?;
    let pool = pg().await?;
    if !platform::delete_owned_api_key(&pool, key_id, uid)
        .await
        .map_err(pg_err)?
    {
        return Err(not_found("api_key"));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod local_auth_contract_tests {
    use super::*;
    use serde_json::json;

    fn state() -> State<AppState> {
        State(AppState {
            jwt_secret: "synthetic-auth-test-secret".into(),
            bootstrap_key: String::new(),
        })
    }

    #[test]
    fn profile_updates_cannot_rename_login_identity() {
        for email in ["another-admin", "", " fixture-admin "] {
            let update = PatchMe {
                email: Some(email.into()),
            };
            let error = update.validate().expect_err("login is immutable");
            assert_eq!(error.0, StatusCode::CONFLICT);
            assert_eq!(error.1.0.error.code, "LOGIN_IDENTITY_IMMUTABLE");
        }
        assert!(PatchMe { email: None }.validate().is_ok());
    }

    #[tokio::test]
    async fn empty_credentials_are_rejected_before_database_or_ldap_access() {
        for (email, password) in [("", ""), ("fixture-user", ""), ("  ", "fixture-password")] {
            let result = login(
                state(),
                Json(AuthBody {
                    email: email.into(),
                    password: password.into(),
                }),
            )
            .await;
            assert!(matches!(result, Err((StatusCode::UNAUTHORIZED, _))));
        }
    }

    #[tokio::test]
    async fn public_registration_remains_disabled() {
        let result = register(
            state(),
            Json(AuthBody {
                email: "fixture-user".into(),
                password: "fixture-password".into(),
            }),
        )
        .await;
        assert!(matches!(result, Err((StatusCode::GONE, _))));
    }

    #[test]
    fn username_login_field_is_supported_without_an_email_requirement() {
        let body: AuthBody = serde_json::from_value(
            json!({"username":"fixture-admin","password":"fixture-password"}),
        )
        .unwrap();
        assert_eq!(body.email, "fixture-admin");
    }
}
