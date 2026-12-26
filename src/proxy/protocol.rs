//! One-hop provenance. The request marker grants no permissions.
use axum::{
    extract::{Request, State},
    http::HeaderValue,
    middleware::Next,
    response::Response,
};

use crate::AppState;

pub(super) const HOP: &str = "x-registryproxy-bridge";
pub(super) const RESULT: &str = "x-registryproxy-result";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Entry,
    Unsupported,
    Origin,
    Transport,
    Proxy,
    Request,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Entry => "entry",
            Self::Unsupported => "unsupported",
            Self::Origin => "origin",
            Self::Transport => "transport",
            Self::Proxy => "proxy",
            Self::Request => "request",
        }
    }

    pub(crate) fn mark(self, mut response: Response) -> Response {
        response.extensions_mut().insert(self);
        response
    }
}

pub(crate) async fn classify(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let peer = req.headers().get(HOP).is_some_and(|value| value == "1")
        && req.headers().get_all(HOP).iter().count() == 1
        && state.config.bridge.is_none();
    let mut response = next.run(req).await;
    response.headers_mut().remove(HOP);
    response.headers_mut().remove(RESULT);
    if peer {
        let source = response
            .extensions()
            .get::<Source>()
            .copied()
            .unwrap_or(Source::Request);
        response
            .headers_mut()
            .insert(RESULT, HeaderValue::from_static(source.name()));
    }
    response
}
