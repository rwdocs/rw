//! Error types for the HTTP server.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rw_error::error_chain;
use rw_site::NavigationError;
use rw_storage::StorageError;
use serde_json::json;
use tokio::task::JoinError;

/// Error returned when the server fails to start.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// Failed to start file watching for live reload.
    #[error("failed to start file watcher")]
    Watch(#[from] StorageError),

    /// Bind host is not an IP literal; hostnames are not resolved.
    #[error("invalid bind address {host:?}: host must be an IP literal such as 127.0.0.1 or ::1")]
    InvalidAddress {
        /// Host as configured.
        host: String,
    },

    /// The requested port is in use and port fallback was not allowed (an
    /// explicitly-configured port is treated as a hard requirement).
    #[error("port {0} is already in use")]
    PortInUse(u16),

    /// No free port was found in the fallback range starting at the default.
    #[error("no free port available in {start}-{end} (all in use)")]
    NoFreePort {
        /// First port tried (the default).
        start: u16,
        /// Last port tried.
        end: u16,
    },

    /// I/O error (bind or serve failure).
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// Failed to initialize comment store.
    #[error("failed to initialize comment store")]
    CommentStore(#[from] rw_comments::StoreError),
}

/// Handler error type (internal).
#[derive(Debug, thiserror::Error)]
pub(crate) enum HandlerError {
    /// Page not found at the given path.
    #[error("Page not found: {0}")]
    PageNotFound(String),

    /// Section not found for a scoped navigation request.
    #[error("Section not found: {0}")]
    SectionNotFound(String),

    /// Storage backend unavailable.
    #[error("Storage error")]
    Storage(#[from] StorageError),

    /// The blocking task running the site call was cancelled.
    #[error("Request task failed")]
    Join(#[from] JoinError),
}

impl From<NavigationError> for HandlerError {
    fn from(error: NavigationError) -> Self {
        match error {
            NavigationError::SectionNotFound(section_ref) => Self::SectionNotFound(section_ref),
            NavigationError::Storage(error) => Self::Storage(error),
        }
    }
}

impl IntoResponse for HandlerError {
    fn into_response(self) -> Response {
        let (status, body) = match &self {
            Self::PageNotFound(path) => (
                StatusCode::NOT_FOUND,
                json!({"error": "Page not found", "path": path}),
            ),
            Self::SectionNotFound(section_ref) => (
                StatusCode::NOT_FOUND,
                json!({"error": "Section not found", "sectionRef": section_ref}),
            ),
            Self::Storage(e) => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "Storage unavailable", "detail": error_chain(e)}),
            ),
            Self::Join(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "Internal server error", "detail": error_chain(e)}),
            ),
        };

        (status, axum::Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    #[test]
    fn test_storage_error_returns_503() {
        let err = HandlerError::Storage(
            rw_storage::StorageError::new(rw_storage::StorageErrorKind::Unavailable)
                .with_backend("S3"),
        );
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn test_join_error_returns_500() {
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        let err = HandlerError::from(task.await.unwrap_err());

        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
