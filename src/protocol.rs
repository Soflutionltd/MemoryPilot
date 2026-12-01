/// MCP JSON-RPC protocol types for MemoryPilot.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
}
impl JsonRpcResponse {
    pub fn success(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Option<Value>, code: i64, message: String) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcError { code, message }),
        }
    }
}

/// JSON-RPC "internal error".
pub const INTERNAL_ERROR: i64 = -32603;

thread_local! {
    /// Set while this thread answers a request inside [`catch_request`].
    static IN_REQUEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a panic now, on this thread, is caught as a request's error.
pub fn panic_is_caught() -> bool {
    IN_REQUEST.with(|flag| flag.get())
}

/// Makes a panic outside a request end the process, as `panic = "abort"`
/// did: a background thread (embedding, watcher, index) must not die in
/// silence. The default hook prints the message first.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        if !panic_is_caught() {
            std::process::abort();
        }
    }));
}

/// Runs a request's handler with the request marker set: a panic in it is
/// returned instead of ending the process.
pub fn catch_request<T>(handle: impl FnOnce() -> T) -> std::thread::Result<T> {
    struct Marker(bool);
    impl Drop for Marker {
        fn drop(&mut self) {
            IN_REQUEST.with(|flag| flag.set(self.0));
        }
    }
    let _marker = Marker(IN_REQUEST.with(|flag| flag.replace(true)));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(handle))
}

/// Runs `handle`, a panic becoming an internal error (-32603) answered to
/// `id`: one failing tool must not end the server or the HTTP worker.
/// `Err` holds that answer, so the caller knows the request did panic.
pub fn guarded(id: Option<Value>, handle: impl FnOnce() -> JsonRpcResponse) -> Result<JsonRpcResponse, JsonRpcResponse> {
    catch_request(handle).map_err(|panic| {
        JsonRpcResponse::error(id, INTERNAL_ERROR, format!("Internal error: {}", panic_message(panic.as_ref())))
    })
}

/// The text a panic was raised with.
pub fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|text| text.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic without a message".to_string())
}

/// Build MCP tool call success response with text content.
pub fn tool_result(text: &str) -> Value {
    serde_json::json!({ "content": [{ "type": "text", "text": text }] })
}

/// Build MCP tool call error response.
pub fn tool_error(text: &str) -> Value {
    serde_json::json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a panic inside a request is caught; anywhere else the hook ends
    /// the process (the marker is what it reads).
    #[test]
    fn only_a_request_marks_its_panics_as_caught() {
        assert!(!panic_is_caught(), "outside a request");
        let inside = catch_request(|| {
            let nested = catch_request(panic_is_caught).expect("nested");
            (panic_is_caught(), nested)
        })
        .expect("no panic");
        assert_eq!(inside, (true, true));
        assert!(!panic_is_caught(), "reset after the request");
        assert!(catch_request(|| panic!("tool exploded")).is_err());
        assert!(!panic_is_caught(), "reset after a panicking request");
        let background = std::thread::spawn(panic_is_caught).join().expect("thread");
        assert!(!background, "another thread is never inside the request");
    }

    #[test]
    fn a_panic_becomes_an_internal_error_for_its_request() {
        let answer = guarded(Some(Value::from(7)), || panic!("tool exploded")).expect_err("panicked");
        let error = answer.error.expect("error");
        assert_eq!(error.code, INTERNAL_ERROR);
        assert!(error.message.contains("tool exploded"), "{}", error.message);
        assert_eq!(answer.id, Some(Value::from(7)));
        let fine = guarded(None, || JsonRpcResponse::success(None, Value::Null)).expect("no panic");
        assert!(fine.error.is_none());
    }
}
