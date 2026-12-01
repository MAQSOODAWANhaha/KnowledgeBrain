//! Tender bridge envelope and HTTP error mapping.
use super::ApiErr;
use crate::err::{fail, validation};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) async fn bridge(
    project: Uuid,
    owner: Uuid,
    action: &str,
    extra: Value,
    blob: Vec<u8>,
) -> Result<(Value, Vec<u8>), ApiErr> {
    let mut payload = extra
        .as_object()
        .cloned()
        .ok_or_else(|| validation("command body must be an object"))?;
    payload.insert("action".into(), json!(action));
    payload.insert("project_id".into(), json!(project));
    payload.insert("owner_user_id".into(), json!(owner));
    let encoded = serde_json::to_vec(&payload).map_err(|_| validation("invalid command"))?;
    let (data, bytes) = docparser::tender_command(encoded, blob)
        .await
        .map_err(|_| {
            fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "TENDER_BRIDGE_UNAVAILABLE",
                "招标服务暂不可用；请检查DocReader桥接、认证及工作进程配置",
            )
        })?;
    let value: Value = serde_json::from_slice(&data).map_err(|_| {
        fail(
            StatusCode::BAD_GATEWAY,
            "TENDER_BRIDGE_PROTOCOL",
            "招标服务返回了无效结果",
        )
    })?;
    if let Some(error) = value.get("error") {
        let status = error
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .and_then(|n| StatusCode::from_u16(n).ok())
            .filter(StatusCode::is_client_error)
            .unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
        return Err(fail(
            status,
            error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("TENDER_OPERATION_FAILED"),
            error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("招标操作失败，请使用相同请求标识重试"),
        ));
    }
    Ok((value, bytes))
}
