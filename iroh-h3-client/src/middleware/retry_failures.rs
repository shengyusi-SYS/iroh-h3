//! Bounded retries for requests explicitly declared to be replayable reads.
//! HTTP responses are returned unchanged. Only typed transport failures are retried;
//! cancellation, validation, local shutdown and request middleware timeouts are not.

use crate::{
    body::Body,
    error::{Error, MiddlewareError, TransportError},
    middleware::{Middleware, Service},
};
use http::{Request, Response};
use n0_future::time;

/// Explicitly declares that this request is a read safe to replay, including its body.
/// Method names alone cannot establish this contract (some reads use POST).
#[derive(Copy, Clone, Debug)]
pub struct ReplayableRead;

/// Always disables replay, even when [`ReplayableRead`] is also present.
#[derive(Copy, Clone, Debug)]
pub struct DisableRetry;

/// Bounded transport retries for explicitly replayable fixed-body reads.
/// Streaming bodies and unmarked requests are sent exactly once.
pub struct RetryFailures {
    /// Maximum number of additional attempts.
    pub max_retries: usize,
    /// Exponential backoff base in milliseconds.
    pub base_delay_ms: u64,
}

impl RetryFailures {
    /// Construct a bounded retry policy.
    pub fn new(max_retries: usize, base_delay_ms: u64) -> Self {
        Self {
            max_retries,
            base_delay_ms,
        }
    }
}

fn retryable(error: &Error) -> bool {
    match error {
        Error::Transport(
            TransportError::Connect(_)
            | TransportError::Connection(_)
            | TransportError::Stream(_)
            | TransportError::SetupTimeout,
        ) => true,
        Error::Shared(error) => retryable(error),
        _ => false,
    }
}

impl Middleware for RetryFailures {
    async fn handle(
        &self,
        request: Request<Body>,
        next: &impl Service,
    ) -> Result<Response<Body>, Error> {
        if request.extensions().get::<DisableRetry>().is_some()
            || request.extensions().get::<ReplayableRead>().is_none()
            || self.max_retries == 0
        {
            return next.handle(request).await;
        }
        let (parts, body) = request.into_parts();
        let Some(replay) = body.try_clone() else {
            return next.handle(Request::from_parts(parts, body)).await;
        };
        let mut request = Request::from_parts(parts.clone(), body);
        for attempt in 0..=self.max_retries {
            match next.handle(request).await {
                Ok(response) => return Ok(response),
                Err(error) if retryable(&error) => {
                    if attempt == self.max_retries {
                        return Err(MiddlewareError::RetryLimitExceeded(Box::new(error)).into());
                    }
                    let delay = self
                        .base_delay_ms
                        .saturating_mul(1u64.checked_shl(attempt as u32).unwrap_or(u64::MAX));
                    if delay > 0 {
                        time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                    request = Request::from_parts(
                        parts.clone(),
                        replay.try_clone().expect("fixed replay body"),
                    );
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("bounded retry loop returns on its last attempt")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{Response, StatusCode};
    use std::sync::{Arc, Mutex};

    struct MockService {
        results: Arc<Mutex<Vec<Result<Response<Body>, Error>>>>,
    }

    impl MockService {
        fn new(results: Vec<Result<Response<Body>, Error>>) -> Self {
            Self {
                results: Arc::new(Mutex::new(results)),
            }
        }
    }

    impl Service for MockService {
        async fn handle(&self, _req: Request<Body>) -> Result<Response<Body>, Error> {
            self.results.lock().unwrap().remove(0)
        }
    }

    fn ok_response() -> Response<Body> {
        Response::builder()
            .status(StatusCode::OK)
            .body(Body::empty())
            .unwrap()
    }

    fn status_response(code: StatusCode) -> Response<Body> {
        Response::builder()
            .status(code)
            .body(Body::empty())
            .unwrap()
    }

    fn err() -> Error {
        TransportError::SetupTimeout.into()
    }

    #[tokio::test]
    async fn success_without_retry() {
        let service = MockService::new(vec![Ok(ok_response())]);
        let retry = RetryFailures::new(3, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(ReplayableRead);

        let resp = retry.handle(req, &service).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn http_error_is_returned_without_replay() {
        let service = MockService::new(vec![
            Ok(status_response(StatusCode::INTERNAL_SERVER_ERROR)),
            Ok(ok_response()),
        ]);

        let retry = RetryFailures::new(5, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(ReplayableRead);
        let resp = retry.handle(req, &service).await.unwrap();

        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn retries_on_error_then_succeeds() {
        let service = MockService::new(vec![Err(err()), Err(err()), Ok(ok_response())]);

        let retry = RetryFailures::new(5, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(ReplayableRead);
        let resp = retry.handle(req, &service).await.unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn cancelled_error_is_not_retried() {
        let service = MockService::new(vec![Err(Error::Cancelled), Ok(ok_response())]);
        let retry = RetryFailures::new(5, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(ReplayableRead);

        let result = retry.handle(req, &service).await;

        assert!(matches!(result, Err(Error::Cancelled)));
    }

    #[tokio::test]
    async fn body_not_cancellable_error_is_not_retried() {
        let service = MockService::new(vec![Err(Error::BodyNotCancellable), Ok(ok_response())]);
        let retry = RetryFailures::new(5, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(ReplayableRead);

        let result = retry.handle(req, &service).await;

        assert!(matches!(result, Err(Error::BodyNotCancellable)));
    }

    #[tokio::test]
    async fn request_body_not_cancellable_error_is_not_retried() {
        let service = MockService::new(vec![
            Err(Error::RequestBodyNotCancellable),
            Ok(ok_response()),
        ]);
        let retry = RetryFailures::new(5, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(ReplayableRead);

        let result = retry.handle(req, &service).await;

        assert!(matches!(result, Err(Error::RequestBodyNotCancellable)));
    }

    #[tokio::test]
    async fn stops_on_gone_status() {
        let service = MockService::new(vec![
            Ok(status_response(StatusCode::GONE)),
            Ok(ok_response()),
        ]);

        let retry = RetryFailures::new(5, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(ReplayableRead);
        let resp = retry.handle(req, &service).await.unwrap();

        assert_eq!(resp.status(), StatusCode::GONE);
    }

    #[tokio::test]
    async fn gives_up_after_max_retries() {
        let service = MockService::new(vec![Err(err()), Err(err()), Err(err())]);

        let retry = RetryFailures::new(2, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(ReplayableRead);
        let result = retry.handle(req, &service).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn disable_retry_extension_skips_retries_on_error() {
        let service = MockService::new(vec![Err(err()), Ok(ok_response())]);

        let retry = RetryFailures::new(5, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(DisableRetry);

        let result = retry.handle(req, &service).await;
        // First call errors; with DisableRetry attempts > 0 ⇒ retry budget exhausted.
        // Original error is returned as-is, NOT wrapped in RetryLimitExceeded.
        let err = result.unwrap_err();
        assert!(
            !matches!(
                err,
                Error::Middleware(MiddlewareError::RetryLimitExceeded(_))
            ),
            "DisableRetry should not wrap error in RetryLimitExceeded, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn disable_retry_extension_returns_first_non_success() {
        let service = MockService::new(vec![
            Ok(status_response(StatusCode::CONFLICT)),
            Ok(ok_response()),
        ]);

        let retry = RetryFailures::new(5, 0);
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(DisableRetry);

        let resp = retry.handle(req, &service).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }
}
