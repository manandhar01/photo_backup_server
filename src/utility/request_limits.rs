//! How long requests may take. Each route is one of two kinds:
//!
//! - ordinary: the answer must come within [`ANSWER_WITHIN`];
//! - files: sending or receiving one may take hours, so there is no overall limit, but what the
//!   client sends must keep coming.

use axum::{
    Router,
    body::Body,
    extract::Request,
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use hyper::body::{Bytes, Frame, SizeHint};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::time::{Instant, Sleep, sleep, timeout, timeout_at};
use tokio_util::task::TaskTracker;

use crate::errors::app_error::AppError;

/// Under the 30 s the phone app waits, or it would never get the answer.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(25);
/// Longest pause in what a client sends to a file route.
pub const LONGEST_PAUSE: Duration = Duration::from_secs(60);
/// Largest body of an ordinary request; axum's own default.
const MAX_BODY: usize = 2 * 1024 * 1024;

/// For ordinary routes. The work runs in a task of its own, so neither the limit nor a client
/// that leaves can stop a change halfway: emptying the trash first marks the rows, and nothing
/// would remove the files later. `tasks` knows of the work still going on.
pub fn ordinary(router: Router, tasks: TaskTracker, limit: Duration) -> Router {
    router.layer(middleware::from_fn(move |req: Request, next: Next| {
        answer_in_time(req, next, tasks.clone(), limit)
    }))
}

async fn answer_in_time(req: Request, next: Next, tasks: TaskTracker, limit: Duration) -> Response {
    let deadline = Instant::now() + limit;

    // Read here: in the task, a client that never sends the rest would keep it for ever.
    let (parts, body) = req.into_parts();
    let body = match timeout_at(deadline, axum::body::to_bytes(body, MAX_BODY)).await {
        Ok(Ok(body)) => body,
        Ok(Err(e)) if is_too_large(&e) => {
            return AppError::PayloadTooLarge("The request is too large".into()).into_response();
        }
        Ok(Err(_)) => {
            return AppError::BadRequest("The request didn't arrive whole".into()).into_response();
        }
        Err(_) => return AppError::RequestTimeout.into_response(),
    };

    let work = tasks.spawn(next.run(Request::from_parts(parts, Body::from(body))));
    match timeout_at(deadline, work).await {
        Ok(Ok(response)) => response,
        // The panic itself has been reported.
        Ok(Err(_)) => AppError::internal().into_response(),
        Err(_) => AppError::ServiceUnavailable(
            "The server is taking too long. What you asked for may still finish; check again in \
             a moment"
                .into(),
        )
        .into_response(),
    }
}

fn is_too_large(error: &axum::Error) -> bool {
    use std::error::Error;
    error
        .source()
        .is_some_and(|e| e.is::<http_body_util::LengthLimitError>())
}

/// For routes that send or receive files.
pub fn files(router: Router, longest_pause: Duration) -> Router {
    router.layer(middleware::from_fn(move |req: Request, next: Next| {
        keep_coming(req, next, longest_pause)
    }))
}

async fn keep_coming(req: Request, next: Next, longest_pause: Duration) -> Response {
    let stalled = Arc::new(AtomicBool::new(false));
    let req = req.map(|body| {
        Body::new(Watched {
            body,
            longest_pause,
            pause: None,
            stalled: stalled.clone(),
        })
    });
    let response = next.run(req).await;
    if stalled.load(Ordering::Relaxed) {
        // The handler only knows that the body broke off.
        return AppError::RequestTimeout.into_response();
    }
    response
}

/// A request body that ends with an error when nothing arrives for too long.
struct Watched {
    body: Body,
    longest_pause: Duration,
    /// Set while waiting for more; time the handler spends on other things doesn't count.
    pause: Option<Pin<Box<Sleep>>>,
    stalled: Arc<AtomicBool>,
}

impl hyper::body::Body for Watched {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        if let Poll::Ready(frame) = Pin::new(&mut self.body).poll_frame(cx) {
            self.pause = None;
            return Poll::Ready(frame);
        }
        let longest = self.longest_pause;
        let pause = self.pause.get_or_insert_with(|| Box::pin(sleep(longest)));
        if pause.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.stalled.store(true, Ordering::Relaxed);
        Poll::Ready(Some(Err(axum::Error::new("nothing arrived for too long"))))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Waits, up to `limit`, for work whose client is gone or was told to check later.
pub async fn finish(tasks: TaskTracker, limit: Duration) {
    tasks.close();
    if timeout(limit, tasks.wait()).await.is_err() {
        tracing::warn!("{} change(s) cut off by the shutdown", tasks.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::StatusCode,
        routing::{get, post},
    };
    use tower::ServiceExt;

    const SECOND: Duration = Duration::from_secs(1);

    /// Sends `pieces` with `gap` before each, then nothing more; `ends` is whether it says so.
    fn slow_body(pieces: usize, gap: Duration, ends: bool) -> Body {
        let (mut tx, rx) = tokio::io::duplex(64);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for _ in 0..pieces {
                sleep(gap).await;
                let _ = tx.write_all(b"x").await;
            }
            if !ends {
                std::future::pending::<()>().await;
            }
        });
        Body::from_stream(tokio_util::io::ReaderStream::new(rx))
    }

    async fn send(router: &Router, body: Body) -> (StatusCode, String) {
        let req = Request::post("/").body(body).unwrap();
        let res = router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    fn echo_length() -> Router {
        Router::new().route("/", post(async |body: Bytes| body.len().to_string()))
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_outlives_the_limit_and_the_client() {
        let tasks = TaskTracker::new();
        let done = Arc::new(AtomicBool::new(false));
        let router = Router::new().route(
            "/",
            post({
                let done = done.clone();
                async move || {
                    sleep(SECOND * 30).await;
                    done.store(true, Ordering::Relaxed);
                }
            }),
        );
        let router = ordinary(router, tasks.clone(), ANSWER_WITHIN);

        let started = Instant::now();
        let (status, body) = send(&router, Body::empty()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("may still finish"), "{body}");
        assert_eq!(started.elapsed().as_secs(), 25);
        assert!(!done.load(Ordering::Relaxed));
        finish(tasks.clone(), SECOND * 10).await;
        assert!(done.swap(false, Ordering::Relaxed));

        // The client leaves.
        let left = timeout(SECOND, send(&router, Body::empty())).await;
        assert!(left.is_err());
        finish(tasks, SECOND * 60).await;
        assert!(done.load(Ordering::Relaxed));
    }

    #[tokio::test(start_paused = true)]
    async fn an_ordinary_body_must_arrive_in_time() {
        let tasks = TaskTracker::new();
        let router = ordinary(echo_length(), tasks.clone(), ANSWER_WITHIN);
        // Never idle for long, but never done.
        let (status, _) = send(&router, slow_body(1000, SECOND, true)).await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert!(tasks.is_empty(), "nothing was started");

        let whole = Body::from(vec![b'x'; MAX_BODY]);
        assert_eq!(send(&router, whole).await.1, MAX_BODY.to_string());
        let too_large = Body::from(vec![b'x'; MAX_BODY + 1]);
        assert_eq!(
            send(&router, too_large).await.0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_may_take_long_but_must_keep_coming() {
        let router = files(echo_length(), LONGEST_PAUSE);
        // Nearly three hours.
        let slow = slow_body(200, SECOND * 50, true);
        assert_eq!(send(&router, slow).await, (StatusCode::OK, "200".into()));

        let started = Instant::now();
        let (status, body) = send(&router, slow_body(3, SECOND, false)).await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{body}");
        assert_eq!(started.elapsed().as_secs(), 63);
    }

    #[tokio::test(start_paused = true)]
    async fn sending_a_file_has_no_limit() {
        let handler = async || slow_body(100, SECOND * 90, true).into_response();
        let router = files(Router::new().route("/", get(handler)), LONGEST_PAUSE);
        let req = Request::get("/").body(Body::empty()).unwrap();
        let res = router.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(res.into_body(), 1000).await.unwrap();
        assert_eq!(body.len(), 100);
    }
}
