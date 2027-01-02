use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use serde_json::Value;

/// Result returned by a custom daemon action.
pub type ActionResult = Result<Value, String>;

/// A custom daemon action handler.
pub type ActionHandler = Arc<dyn Fn(Value) -> ActionResult + Send + Sync>;

/// A custom automation action handler.
pub type AutomationHandler = Arc<dyn Fn(Value) -> ActionResult + Send + Sync>;

/// An event subscriber or hook.
pub type EventHandler = Arc<dyn Fn(&DaemonEvent) + Send + Sync>;

/// A custom HTTP route handler.
pub type HttpRouteHandler = Arc<dyn Fn(&HttpRequest) -> Result<HttpResponse, String> + Send + Sync>;

/// One event emitted by an embedded daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonEvent {
    /// Event name, for example `issue.moved`.
    pub name: String,
    /// JSON payload attached to the event.
    pub payload: Value,
}

impl DaemonEvent {
    /// Build an event with a name and payload.
    #[must_use]
    pub fn new(name: impl Into<String>, payload: Value) -> Self {
        Self {
            name: name.into(),
            payload,
        }
    }

    /// Render the event as a JSON envelope.
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::json!({"name": self.name, "payload": self.payload})
    }
}

/// One HTTP request delivered to an embedded custom route or built-in action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    /// HTTP method in upper-case form.
    pub method: String,
    /// Request path without the query string.
    pub path: String,
    /// Optional query string after `?`.
    pub query: Option<String>,
    /// Request headers in wire order.
    pub headers: Vec<(String, String)>,
    /// Request body decoded as UTF-8 lossily.
    pub body: String,
}

impl HttpRequest {
    /// Whether the request carries a header, matching names case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// One HTTP response produced by an embedded route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// MIME type of the body.
    pub content_type: String,
    /// Response body.
    pub body: String,
}

impl HttpResponse {
    /// Build a response with an explicit status, content type and body.
    #[must_use]
    pub fn new(status: u16, content_type: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            body: body.into(),
        }
    }

    /// Build a `200 OK` plain-text response.
    #[must_use]
    pub fn text(body: impl Into<String>) -> Self {
        Self::new(200, "text/plain; charset=utf-8", body)
    }

    /// Build a `200 OK` JSON response.
    #[must_use]
    pub fn json(value: &Value) -> Self {
        Self::new(
            200,
            "application/json",
            serde_json::to_string(value).unwrap_or_else(|_| String::from("null")),
        )
    }
}

/// Typed errors returned by the embedding API.
#[derive(Debug)]
pub enum DaemonError {
    /// No action with that name was registered.
    UnknownAction(String),
    /// No automation action with that name was registered.
    UnknownAutomationAction(String),
    /// A registered handler returned an error.
    ActionFailed {
        /// Name of the failing action.
        name: String,
        /// Message returned by the handler.
        message: String,
    },
    /// A transport could not bind, accept or listen.
    Transport(String),
    /// Filesystem or socket I/O failed.
    Io(std::io::Error),
    /// Configuration or builder input is invalid.
    InvalidConfig(String),
    /// No custom route or built-in endpoint matched an HTTP request.
    NotFound(String),
}

impl fmt::Display for DaemonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAction(name) => write!(formatter, "unknown daemon action `{name}`"),
            Self::UnknownAutomationAction(name) => {
                write!(formatter, "unknown automation action `{name}`")
            }
            Self::ActionFailed { name, message } => {
                write!(formatter, "daemon action `{name}` failed: {message}")
            }
            Self::Transport(message) => write!(formatter, "daemon transport error: {message}"),
            Self::Io(error) => write!(formatter, "daemon I/O error: {error}"),
            Self::InvalidConfig(message) => write!(formatter, "invalid daemon config: {message}"),
            Self::NotFound(message) => write!(formatter, "not found: {message}"),
        }
    }
}

impl std::error::Error for DaemonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for DaemonError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// One registered HTTP route.
#[derive(Clone)]
pub struct HttpRoute {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) handler: HttpRouteHandler,
}

impl fmt::Debug for HttpRoute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpRoute")
            .field("method", &self.method)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Immutable registry of host-supplied extensions.
#[derive(Clone, Default)]
pub struct Registry {
    pub(crate) actions: HashMap<String, ActionHandler>,
    pub(crate) automation_actions: HashMap<String, AutomationHandler>,
    pub(crate) routes: Vec<HttpRoute>,
    pub(crate) event_hooks: HashMap<String, Vec<EventHandler>>,
    pub(crate) subscribers: Vec<EventHandler>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Registry")
            .field("actions", &self.actions.keys().collect::<Vec<_>>())
            .field(
                "automation_actions",
                &self.automation_actions.keys().collect::<Vec<_>>(),
            )
            .field("routes", &self.routes)
            .field("event_hooks", &self.event_hooks.keys().collect::<Vec<_>>())
            .field("subscribers", &self.subscribers.len())
            .finish()
    }
}
