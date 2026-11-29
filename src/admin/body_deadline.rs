//! A total deadline for reading request bodies on the admin listener.
//!
//! The listener bounds the time for a request head, but a client could otherwise send a body one
//! byte at a time and hold a connection slot indefinitely. Handlers read bodies through their
//! extractors; this layer makes the body stream end with an error once the deadline passes, so
//! the extractor rejects the request and the connection is released. Backup uploads keep their
//! own, longer transfer deadline.

use std::{io, time::Duration};

use axum::{body::Body, extract::Request, http::Method, middleware::Next, response::Response};
use futures_util::{StreamExt, stream};
use tokio::time::{Instant, timeout_at};

/// Total time a client may take to send a request body to the admin listener.
pub(super) const BODY_DEADLINE: Duration = Duration::from_secs(30);

/// The backup upload, which streams large files under its own transfer deadline.
const UPLOAD_PATH: &str = "/api/v1/system/restore";

pub(super) async fn limit_body_time(request: Request, next: Next, deadline: Duration) -> Response {
    if request.method() == Method::POST && request.uri().path() == UPLOAD_PATH {
        return next.run(request).await;
    }
    let until = Instant::now() + deadline;
    let (parts, body) = request.into_parts();
    let timed = stream::unfold(Some(body.into_data_stream()), move |state| async move {
        let mut data = state?;
        match timeout_at(until, data.next()).await {
            Ok(Some(chunk)) => Some((chunk, Some(data))),
            Ok(None) => None,
            Err(_) => Some((
                Err(axum::Error::new(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "request body deadline reached",
                ))),
                None,
            )),
        }
    });
    next.run(Request::from_parts(parts, Body::from_stream(timed)))
        .await
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use axum::{
        Json, Router,
        body::{Body, Bytes},
        http::{Request, StatusCode},
        middleware,
        routing::post,
    };
    use futures_util::stream;
    use tower::ServiceExt;

    use super::*;

    fn router(deadline: Duration) -> Router {
        Router::new()
            .route(
                "/api/v1/echo",
                post(|Json(value): Json<serde_json::Value>| async move { Json(value) }),
            )
            .route(
                UPLOAD_PATH,
                post(|body: Bytes| async move { body.len().to_string() }),
            )
            .layer(middleware::from_fn(move |request, next| {
                limit_body_time(request, next, deadline)
            }))
    }

    /// A body that sends one byte and then never finishes.
    fn stalled() -> Body {
        let first = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"{"))]);
        Body::from_stream(first.chain(stream::pending()))
    }

    fn post_to(path: &str, body: Body) -> Request<Body> {
        Request::post(path)
            .header("content-type", "application/json")
            .body(body)
            .unwrap()
    }

    #[tokio::test]
    async fn a_stalled_body_is_rejected_when_the_deadline_passes() {
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            router(Duration::from_millis(50)).oneshot(post_to("/api/v1/echo", stalled())),
        )
        .await
        .expect("the deadline ends the request")
        .unwrap();
        assert!(response.status().is_client_error(), "{}", response.status());
    }

    #[tokio::test]
    async fn complete_bodies_pass_unchanged() {
        let response = router(Duration::from_millis(500))
            .oneshot(post_to("/api/v1/echo", Body::from(r#"{"a":1}"#)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], br#"{"a":1}"#);
    }

    #[tokio::test]
    async fn the_backup_upload_keeps_its_own_deadline() {
        // The upload route is not wrapped, so a body slower than the general deadline still
        // arrives completely.
        let slow = stream::unfold(0u8, |sent| async move {
            if sent == 3 {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            Some((Ok::<_, Infallible>(Bytes::from_static(b"x")), sent + 1))
        });
        let response = router(Duration::from_millis(50))
            .oneshot(post_to(UPLOAD_PATH, Body::from_stream(slow)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64)
            .await
            .unwrap();
        assert_eq!(&body[..], b"3");
    }
}
