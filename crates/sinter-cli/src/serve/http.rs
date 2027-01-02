//! Request/response mapping between `hyper` and the serve JS harness.
//!
//! Split out of the original single-file `serve.rs`; the mapping contract is
//! unchanged:
//!
//! * request bodies are limited to 1 MiB and must be valid UTF-8 (413 / 400);
//! * the JS spec URL is `http://<Host><path?query>` (400 on invalid targets
//!   or non-text headers);
//! * handler replies map to responses with status 200..=599 (500 otherwise),
//!   no body on 204/304, hop-by-hop headers stripped, `Connection: close`
//!   imposed by the connection builder;
//! * handler `PermissionDenied` / `ERR_PERMISSION_DENIED` errors map to 403,
//!   any other failure maps to 500 with details on stderr, and per-request
//!   timeouts map to 504.

use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HOST, HeaderName, HeaderValue};
use hyper::{Request, Response, StatusCode};
use serde_json::{Value as JsonValue, json};

use crate::serve::harness::start_handler_script;
use crate::serve::worker::{HandlerOutcome, ServeRuntime};

/// Maximum accepted request body size (1 MiB).
pub(crate) const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

pub(super) async fn handle_request(
    runtime: Rc<RefCell<ServeRuntime>>,
    request: Request<Incoming>,
    listen: SocketAddr,
) -> Response<Full<Bytes>> {
    let (parts, body) = request.into_parts();
    let body_bytes = match Limited::new(body, MAX_REQUEST_BODY_BYTES).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) => {
            if error.downcast_ref::<LengthLimitError>().is_some() {
                return plain_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
            }
            return plain_response(StatusCode::BAD_REQUEST, "failed to read request body");
        }
    };
    let body_text = match std::str::from_utf8(&body_bytes) {
        Ok("") => None,
        Ok(text) => Some(text.to_owned()),
        Err(_) => {
            return plain_response(StatusCode::BAD_REQUEST, "request body is not valid UTF-8");
        }
    };

    // An unspecified listen address (`0.0.0.0` / `[::]`) is not a routable
    // host: a missing Host header falls back to loopback so the JS spec URL
    // stays meaningful.
    let fallback_host = fallback_host_for(listen);
    let host = match parts.headers.get(HOST) {
        Some(value) => match value.to_str() {
            Ok(host) if !host.is_empty() => host,
            _ => return plain_response(StatusCode::BAD_REQUEST, "invalid Host header"),
        },
        None => fallback_host.as_str(),
    };
    let url = if parts.uri.scheme().is_some() {
        parts.uri.to_string()
    } else {
        let Some(path) = parts.uri.path_and_query().map(|path| path.as_str()) else {
            return plain_response(StatusCode::BAD_REQUEST, "invalid request target");
        };
        if !path.starts_with('/') {
            return plain_response(StatusCode::BAD_REQUEST, "unsupported request target");
        }
        format!("http://{host}{path}")
    };

    let mut headers = serde_json::Map::new();
    for (name, value) in &parts.headers {
        let Ok(value_str) = value.to_str() else {
            return plain_response(
                StatusCode::BAD_REQUEST,
                "request header value is not valid text",
            );
        };
        match headers.get_mut(name.as_str()) {
            Some(JsonValue::String(existing)) => {
                if !existing.is_empty() {
                    existing.push_str(", ");
                }
                existing.push_str(value_str);
            }
            _ => {
                headers.insert(
                    name.as_str().to_owned(),
                    JsonValue::String(value_str.to_owned()),
                );
            }
        }
    }

    let spec = json!({
        "method": parts.method.as_str(),
        "url": url,
        "headers": JsonValue::Object(headers),
        "body": body_text,
    });
    let spec_text = spec.to_string();
    let script = start_handler_script(&spec_text);

    let worker = runtime.borrow().worker;
    let outcome = runtime.borrow_mut().dispatch_script(&script);
    match outcome {
        Ok(HandlerOutcome::Reply(reply_text)) => response_from_reply(worker, &reply_text),
        Ok(HandlerOutcome::Timeout) => {
            plain_response(StatusCode::GATEWAY_TIMEOUT, "request timed out")
        }
        Err(message) => {
            eprintln!("sinter serve worker {worker}: {message}");
            plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
        }
    }
}

fn response_from_reply(worker: usize, reply_text: &str) -> Response<Full<Bytes>> {
    let reply: JsonValue = match serde_json::from_str(reply_text) {
        Ok(reply) => reply,
        Err(error) => {
            eprintln!("sinter serve worker {worker}: invalid handler reply: {error}");
            return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
        }
    };
    let JsonValue::Object(mut fields) = reply else {
        eprintln!("sinter serve worker {worker}: handler reply is not a JSON object");
        return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
    };
    if fields.get("ok").and_then(JsonValue::as_bool) != Some(true) {
        let error = fields.get("error");
        let name = error
            .and_then(|error| error.get("name"))
            .and_then(JsonValue::as_str)
            .unwrap_or("Error");
        let code = error
            .and_then(|error| error.get("code"))
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let message = error
            .and_then(|error| error.get("message"))
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        if name == "PermissionDenied" || code == "ERR_PERMISSION_DENIED" {
            return plain_response(StatusCode::FORBIDDEN, "permission denied");
        }
        eprintln!("sinter serve worker {worker}: handler error: {name}: {message}");
        return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
    }

    let Some(status) = fields
        .get("status")
        .and_then(JsonValue::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .filter(|status| (200..=599).contains(status))
        .and_then(|status| StatusCode::from_u16(status).ok())
    else {
        eprintln!("sinter serve worker {worker}: handler returned an invalid status");
        return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
    };
    // Move the body string out of the reply map instead of copying it; the
    // owned string becomes the response `Bytes` directly.
    let body = match fields.remove("body") {
        Some(JsonValue::String(body)) => body,
        _ => {
            eprintln!("sinter serve worker {worker}: handler reply is missing a string body");
            return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
        }
    };
    let body_allowed = !matches!(status.as_u16(), 204 | 304);
    let mut response = Response::builder().status(status);
    if let Some(headers) = fields.get("headers").and_then(JsonValue::as_object) {
        // RFC 7230 §6.1: a `Connection` header nominates additional header
        // names that share its hop-by-hop nature; those must be stripped too.
        let nominated = headers
            .get("connection")
            .and_then(JsonValue::as_str)
            .map(connection_nominated_names)
            .unwrap_or_default();
        for (name, value) in headers {
            if is_hop_by_hop(name) || nominated.contains(&name.to_ascii_lowercase()) {
                continue;
            }
            let Some(value) = value.as_str() else {
                eprintln!("sinter serve worker {worker}: header `{name}` is not a string");
                return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
            };
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
                eprintln!("sinter serve worker {worker}: invalid response header name `{name}`");
                return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
            };
            let Ok(value) = HeaderValue::from_str(value) else {
                eprintln!(
                    "sinter serve worker {worker}: invalid value for response header `{name}`"
                );
                return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
            };
            response = response.header(name, value);
        }
    }
    let body = if body_allowed {
        Bytes::from(body)
    } else {
        Bytes::new()
    };
    response.body(Full::new(body)).unwrap_or_else(|_| {
        plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    })
}

fn is_hop_by_hop(name: &str) -> bool {
    [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "content-length",
    ]
    .iter()
    .any(|hop| name.eq_ignore_ascii_case(hop))
}

/// Parses a `Connection` header value into the lower-cased header names it
/// nominates (RFC 7230 §6.1). Empty and malformed entries are dropped.
fn connection_nominated_names(connection_value: &str) -> Vec<String> {
    connection_value
        .split(',')
        .map(|entry| entry.trim().to_ascii_lowercase())
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// The `Host` used to build the JS spec URL when the request carries none.
/// An unspecified bind address maps to loopback so the URL stays routable.
fn fallback_host_for(listen: SocketAddr) -> String {
    if listen.ip().is_unspecified() {
        SocketAddr::new(
            if listen.is_ipv4() {
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            } else {
                std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
            },
            listen.port(),
        )
        .to_string()
    } else {
        listen.to_string()
    }
}

fn plain_response(status: StatusCode, body: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .unwrap_or_else(|_| {
            let mut fallback =
                Response::new(Full::new(Bytes::from_static(b"internal server error")));
            *fallback.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            fallback
        })
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::{connection_nominated_names, fallback_host_for, is_hop_by_hop};

    #[test]
    fn hop_by_hop_headers_are_matched_case_insensitively() {
        for name in [
            "connection",
            "keep-alive",
            "proxy-authenticate",
            "proxy-authorization",
            "te",
            "trailer",
            "transfer-encoding",
            "upgrade",
            "content-length",
        ] {
            assert!(is_hop_by_hop(name), "{name} is hop-by-hop");
            let upper = name.to_ascii_uppercase();
            assert!(is_hop_by_hop(&upper), "{upper} is hop-by-hop");
        }
        for name in ["x-handler", "content-type", "server", "date", "trailerx"] {
            assert!(!is_hop_by_hop(name), "{name} is end-to-end");
        }
    }

    #[test]
    fn connection_header_nominations_are_parsed_and_normalized() {
        assert_eq!(
            connection_nominated_names("X-Private, TE ,  Upgrade"),
            ["x-private", "te", "upgrade"]
        );
        assert_eq!(connection_nominated_names(""), Vec::<String>::new());
        assert_eq!(connection_nominated_names("  ,  "), Vec::<String>::new());
        assert_eq!(connection_nominated_names("close"), ["close"]);
    }

    #[test]
    fn fallback_host_maps_unspecified_bind_addresses_to_loopback() {
        assert_eq!(
            fallback_host_for(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080)),
            "127.0.0.1:8080"
        );
        assert_eq!(
            fallback_host_for(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080)),
            "127.0.0.1:8080"
        );
        assert_eq!(
            fallback_host_for(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 9000)),
            "[::1]:9000"
        );
    }
}
