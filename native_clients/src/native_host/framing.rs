//! Framing.

use super::*;

pub(super) fn read_message(input: &mut impl Read) -> Result<Option<Value>, String> {
    let mut header = [0u8; 4];
    let read = input.read(&mut header).map_err(|error| error.to_string())?;
    if read == 0 {
        return Ok(None);
    }
    if read != header.len() {
        input
            .read_exact(&mut header[read..])
            .map_err(|error| error.to_string())?;
    }
    let length = u32::from_le_bytes(header) as usize;
    if length > MAX_MESSAGE_BYTES {
        return Err("Native Messaging 消息过大".into());
    }
    let mut payload = vec![0u8; length];
    input
        .read_exact(&mut payload)
        .map_err(|error| error.to_string())?;
    serde_json::from_slice(&payload).map_err(|error| format!("Native Messaging JSON 无效: {error}"))
}

pub(super) fn write_response(output: &mut impl Write, response: &Value) -> Result<(), String> {
    let mut payload = serde_json::to_vec(response).map_err(|error| error.to_string())?;
    if payload.len() > MAX_OUTBOUND_MESSAGE_BYTES {
        // 超限响应会让浏览器断开端口；改为回一条可关联的错误，保持会话存活。
        let mut fallback = json!({"ok": false, "error": "Native Messaging 响应过大"});
        if let Some(request_id) = response.get("__request_id") {
            fallback["__request_id"] = request_id.clone();
        }
        payload = serde_json::to_vec(&fallback).map_err(|error| error.to_string())?;
        if payload.len() > MAX_OUTBOUND_MESSAGE_BYTES {
            return Err("Native Messaging 响应过大".into());
        }
    }
    output
        .write_all(&(payload.len() as u32).to_le_bytes())
        .and_then(|_| output.write_all(&payload))
        .and_then(|_| output.flush())
        .map_err(|error| error.to_string())
}
