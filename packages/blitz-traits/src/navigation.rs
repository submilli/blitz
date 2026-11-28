//! Abstractions allow embedders to handle link clicks and form submissions

use http::{HeaderMap, Method};
use url::Url;

use crate::net::{Body, Request};

/// An abstraction to allow embedders to hook into "navigation events" such as clicking a link
/// or submitting a form.
pub trait NavigationProvider: Send + Sync + 'static {
    fn navigate_to(&self, options: NavigationOptions);
    /// Follow a hyperlink with its canonical referrer policy. An empty policy
    /// inherits the initiating document's policy.
    fn navigate_link(&self, options: NavigationOptions, _referrer_policy: &str) {
        self.navigate_to(options);
    }

    /// Request navigation of another browsing context. Only an embedder with a
    /// browsing-context tree can resolve the name and authorize the navigation.
    fn navigate_target(&self, _target: &crate::DomString, _options: NavigationOptions) {}

    /// Let an embedder own same-document fragment navigation, including URL and
    /// history updates. Return true when handled; false retains native scrolling.
    fn navigate_fragment(&self, _url: Url, _source_document: usize) -> bool {
        false
    }

    /// A rejected submission must not be replaced with a partial request.
    fn submission_failed(&self, _error: crate::net::FormDataLimit) {}
}

pub struct DummyNavigationProvider;

impl NavigationProvider for DummyNavigationProvider {
    fn navigate_to(&self, _options: NavigationOptions) {
        // Default impl: do nothing
    }
}

#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct NavigationOptions {
    /// The URL to navigate to
    pub url: Url,

    pub content_type: Option<String>,

    /// Source document for the navigation
    pub source_document: usize,

    pub method: Method,

    pub document_resource: Body,
}

impl NavigationOptions {
    pub fn new(url: Url, content_type: Option<String>, source_document: usize) -> Self {
        Self {
            url,
            content_type,
            source_document,
            method: Method::GET,
            document_resource: Body::Empty,
        }
    }
    pub fn set_document_resource(mut self, document_resource: Body) -> Self {
        self.document_resource = document_resource;
        self
    }

    pub fn set_method(mut self, method: Method) -> Self {
        self.method = method;
        self
    }

    pub fn into_request(self) -> Request {
        Request {
            url: self.url,
            method: self.method,
            content_type: self.content_type,
            headers: HeaderMap::new(),
            body: self.document_resource,
            signal: None,
            stylesheet: None,
            image: None,
            initiator: crate::net::ResourceInitiator::Other,
        }
    }
}
