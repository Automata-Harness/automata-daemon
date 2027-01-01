use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::{Value, json};

use crate::extensions::{
    ActionHandler, ActionResult, AutomationHandler, DaemonError, DaemonEvent, HttpRequest,
    HttpResponse, HttpRoute, Registry,
};
use crate::transport::{self, Transport, TransportEndpoint};

/// Static configuration for an embedded daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonConfig {
    workspace: PathBuf,
    state_dir: Option<PathBuf>,
    name: String,
}

impl DaemonConfig {
    /// Create a configuration for a workspace directory.
    #[must_use]
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            state_dir: None,
            name: String::from("replen"),
        }
    }

    /// Set the daemon state directory.
    #[must_use]
    pub fn with_state_dir(mut self, state_dir: impl Into<PathBuf>) -> Self {
        self.state_dir = Some(state_dir.into());
        self
    }

    /// Set the daemon name.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Workspace root this daemon serves.
    #[must_use]
    pub fn workspace(&self) -> &std::path::Path {
        &self.workspace
    }

    /// Configured state directory, when one was supplied.
    #[must_use]
    pub fn state_dir(&self) -> Option<&std::path::Path> {
        self.state_dir.as_deref()
    }

    /// Daemon name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::new(workspace)
    }
}

/// Builder for an embedded Replen daemon.
pub struct DaemonBuilder {
    config: DaemonConfig,
    transport: Transport,
    registry: Registry,
    extensions: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl fmt::Debug for DaemonBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DaemonBuilder")
            .field("config", &self.config)
            .field("transport", &self.transport)
            .field("registry", &self.registry)
            .field("extensions", &self.extensions.len())
            .finish()
    }
}

impl DaemonBuilder {
    /// Create a builder with the given configuration.
    #[must_use]
    pub fn new(config: DaemonConfig) -> Self {
        Self {
            config,
            transport: Transport::InMemory,
            registry: Registry::default(),
            extensions: HashMap::new(),
        }
    }

    /// Replace the configuration.
    pub fn config(&mut self, config: DaemonConfig) -> &mut Self {
        self.config = config;
        self
    }

    /// Set the workspace root.
    pub fn workspace(&mut self, workspace: impl Into<PathBuf>) -> &mut Self {
        self.config.workspace = workspace.into();
        self
    }

    /// Set the state directory.
    pub fn state_dir(&mut self, state_dir: impl Into<PathBuf>) -> &mut Self {
        self.config.state_dir = Some(state_dir.into());
        self
    }

    /// Set the daemon name.
    pub fn name(&mut self, name: impl Into<String>) -> &mut Self {
        self.config.name = name.into();
        self
    }

    /// Select the transport used when the daemon starts.
    pub fn transport(&mut self, transport: Transport) -> &mut Self {
        self.transport = transport;
        self
    }

    /// Register a JSON action callable through [`Daemon::call_action`] or the
    /// transport action endpoint.
    pub fn register_action<F>(&mut self, name: impl Into<String>, handler: F) -> &mut Self
    where
        F: Fn(Value) -> ActionResult + Send + Sync + 'static,
    {
        self.registry.actions.insert(name.into(), Arc::new(handler));
        self
    }

    /// Register a protocol method. This is an alias for [`Self::register_action`]
    /// so host applications can expose custom methods beside Replen verbs.
    pub fn register_protocol_method<F>(&mut self, name: impl Into<String>, handler: F) -> &mut Self
    where
        F: Fn(Value) -> ActionResult + Send + Sync + 'static,
    {
        self.register_action(name, handler)
    }

    /// Register an action that durable Replen automations can invoke.
    pub fn register_automation_action<F>(
        &mut self,
        name: impl Into<String>,
        handler: F,
    ) -> &mut Self
    where
        F: Fn(Value) -> ActionResult + Send + Sync + 'static,
    {
        self.registry
            .automation_actions
            .insert(name.into(), Arc::new(handler));
        self
    }

    /// Register a custom HTTP route.
    pub fn register_http_route<F>(
        &mut self,
        method: impl Into<String>,
        path: impl Into<String>,
        handler: F,
    ) -> &mut Self
    where
        F: Fn(&HttpRequest) -> Result<HttpResponse, String> + Send + Sync + 'static,
    {
        self.registry.routes.push(HttpRoute {
            method: method.into().to_ascii_uppercase(),
            path: path.into(),
            handler: Arc::new(handler),
        });
        self
    }

    /// Register a listener for one event name.
    pub fn on_event<F>(&mut self, name: impl Into<String>, handler: F) -> &mut Self
    where
        F: Fn(&DaemonEvent) + Send + Sync + 'static,
    {
        self.registry
            .event_hooks
            .entry(name.into())
            .or_default()
            .push(Arc::new(handler));
        self
    }

    /// Subscribe to every event emitted by the daemon.
    pub fn subscribe<F>(&mut self, handler: F) -> &mut Self
    where
        F: Fn(&DaemonEvent) + Send + Sync + 'static,
    {
        self.registry.subscribers.push(Arc::new(handler));
        self
    }

    /// Store a host-specific typed extension value.
    pub fn with_extension<T>(&mut self, value: T) -> &mut Self
    where
        T: Any + Send + Sync,
    {
        self.extensions.insert(TypeId::of::<T>(), Arc::new(value));
        self
    }

    /// Build the daemon without starting a transport.
    #[must_use]
    pub fn build(self) -> Daemon {
        Daemon {
            inner: Arc::new(DaemonInner {
                config: self.config,
                registry: self.registry,
                extensions: self.extensions,
            }),
            transport: self.transport,
        }
    }

    /// Build and start the daemon on its selected transport.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::Transport`] or [`DaemonError::Io`] when the
    /// selected listener cannot be bound or spawned.
    pub fn start(self) -> Result<DaemonHandle, DaemonError> {
        self.build().start()
    }
}

impl Default for DaemonBuilder {
    fn default() -> Self {
        Self::new(DaemonConfig::default())
    }
}

pub struct DaemonInner {
    config: DaemonConfig,
    registry: Registry,
    extensions: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl fmt::Debug for DaemonInner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DaemonInner")
            .field("config", &self.config)
            .field("registry", &self.registry)
            .field("extensions", &self.extensions.len())
            .finish()
    }
}

impl DaemonInner {
    pub(crate) fn call_action(&self, name: &str, params: Value) -> Result<Value, DaemonError> {
        let handler: ActionHandler = self
            .registry
            .actions
            .get(name)
            .cloned()
            .ok_or_else(|| DaemonError::UnknownAction(name.to_owned()))?;
        handler(params).map_err(|message| DaemonError::ActionFailed {
            name: name.to_owned(),
            message,
        })
    }

    pub(crate) fn call_automation_action(
        &self,
        name: &str,
        params: Value,
    ) -> Result<Value, DaemonError> {
        let handler: AutomationHandler = self
            .registry
            .automation_actions
            .get(name)
            .cloned()
            .ok_or_else(|| DaemonError::UnknownAutomationAction(name.to_owned()))?;
        handler(params).map_err(|message| DaemonError::ActionFailed {
            name: name.to_owned(),
            message,
        })
    }

    pub(crate) fn handle_http(&self, request: &HttpRequest) -> Result<HttpResponse, DaemonError> {
        if request.method == "GET" && request.path == "/health" {
            return Ok(HttpResponse::json(
                &json!({"ok": true, "name": self.config.name}),
            ));
        }
        if request.method == "POST" {
            if let Some(name) = request.path.strip_prefix("/actions/") {
                let params = parse_body(&request.body)?;
                return self
                    .call_action(name, params)
                    .map(|value| HttpResponse::json(&value));
            }
            if let Some(name) = request.path.strip_prefix("/automations/") {
                let params = parse_body(&request.body)?;
                return self
                    .call_automation_action(name, params)
                    .map(|value| HttpResponse::json(&value));
            }
        }
        let Some(route) = self.registry.routes.iter().find(|route| {
            route.path == request.path && route.method.eq_ignore_ascii_case(&request.method)
        }) else {
            return Err(DaemonError::NotFound(format!(
                "no route for {} {}",
                request.method, request.path
            )));
        };
        (route.handler)(request).map_err(|message| DaemonError::ActionFailed {
            name: format!("http {} {}", request.method, request.path),
            message,
        })
    }

    pub(crate) fn emit_event(&self, event: &DaemonEvent) {
        if let Some(hooks) = self.registry.event_hooks.get(&event.name) {
            for hook in hooks {
                hook(event);
            }
        }
        for subscriber in &self.registry.subscribers {
            subscriber(event);
        }
    }
}

fn parse_body(body: &str) -> Result<Value, DaemonError> {
    if body.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(body)
        .map_err(|error| DaemonError::InvalidConfig(format!("invalid JSON body: {error}")))
}

/// A built embedded daemon that has not started a transport yet.
pub struct Daemon {
    inner: Arc<DaemonInner>,
    transport: Transport,
}

impl fmt::Debug for Daemon {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Daemon")
            .field("inner", &self.inner)
            .field("transport", &self.transport)
            .finish()
    }
}

impl Daemon {
    /// Static configuration of the daemon.
    #[must_use]
    pub fn config(&self) -> &DaemonConfig {
        &self.inner.config
    }

    /// Invoke a registered custom action.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::UnknownAction`] when the action is not registered
    /// or [`DaemonError::ActionFailed`] when the handler rejects the request.
    pub fn call_action(&self, name: &str, params: Value) -> Result<Value, DaemonError> {
        self.inner.call_action(name, params)
    }

    /// Invoke a registered automation action.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::UnknownAutomationAction`] when the action is not
    /// registered or [`DaemonError::ActionFailed`] when the handler rejects the
    /// request.
    pub fn call_automation_action(&self, name: &str, params: Value) -> Result<Value, DaemonError> {
        self.inner.call_automation_action(name, params)
    }

    /// Dispatch one HTTP request against custom routes and built-in action
    /// endpoints without opening a socket.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::NotFound`] when no route matches, or the action
    /// failure when a matched handler or action rejects the request.
    pub fn handle_http(&self, request: &HttpRequest) -> Result<HttpResponse, DaemonError> {
        self.inner.handle_http(request)
    }

    /// Emit an event to registered hooks and subscribers.
    pub fn emit_event(&self, name: impl Into<String>, payload: Value) {
        self.inner
            .emit_event(&DaemonEvent::new(name.into(), payload));
    }

    /// Retrieve a typed extension stored by the builder.
    #[must_use]
    pub fn extension<T>(&self) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        self.inner
            .extensions
            .get(&TypeId::of::<T>())
            .and_then(|value| Arc::clone(value).downcast::<T>().ok())
    }

    /// Start the selected transport and return a controllable handle.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::Transport`] or [`DaemonError::Io`] when the
    /// transport cannot bind, load TLS files or spawn its listener thread.
    pub fn start(self) -> Result<DaemonHandle, DaemonError> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let inner = Arc::clone(&self.inner);
        let started = transport::start(
            self.transport.clone(),
            Arc::clone(&inner),
            Arc::clone(&shutdown),
        )?;
        Ok(DaemonHandle {
            daemon: self,
            inner,
            endpoint: started.endpoint,
            shutdown,
            thread: Mutex::new(started.thread),
        })
    }
}

/// Running embedded daemon handle.
pub struct DaemonHandle {
    daemon: Daemon,
    inner: Arc<DaemonInner>,
    endpoint: TransportEndpoint,
    shutdown: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for DaemonHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DaemonHandle")
            .field("endpoint", &self.endpoint)
            .field("shutdown", &self.shutdown.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl DaemonHandle {
    /// Resolved transport endpoint of the running daemon.
    #[must_use]
    pub const fn endpoint(&self) -> &TransportEndpoint {
        &self.endpoint
    }

    /// Whether shutdown has been requested.
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    /// Request graceful shutdown and wait for the listener thread to stop.
    ///
    /// Calling this method more than once is harmless.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.thread.lock()
            && let Some(handle) = guard.take()
            && let Err(error) = handle.join()
        {
            eprintln!("replen-daemon: listener thread panicked: {error:?}");
        }
    }

    /// Invoke a registered custom action on the running daemon.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::UnknownAction`] when the action is not registered
    /// or [`DaemonError::ActionFailed`] when the handler rejects the request.
    pub fn call_action(&self, name: &str, params: Value) -> Result<Value, DaemonError> {
        self.inner.call_action(name, params)
    }

    /// Invoke a registered automation action on the running daemon.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::UnknownAutomationAction`] when the action is not
    /// registered or [`DaemonError::ActionFailed`] when the handler rejects the
    /// request.
    pub fn call_automation_action(&self, name: &str, params: Value) -> Result<Value, DaemonError> {
        self.inner.call_automation_action(name, params)
    }

    /// Dispatch one HTTP request against custom routes and built-in endpoints.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::NotFound`] when no route matches, or the action
    /// failure when a matched handler or action rejects the request.
    pub fn handle_http(&self, request: &HttpRequest) -> Result<HttpResponse, DaemonError> {
        self.inner.handle_http(request)
    }

    /// Emit an event to registered hooks and subscribers.
    pub fn emit_event(&self, name: impl Into<String>, payload: Value) {
        self.inner
            .emit_event(&DaemonEvent::new(name.into(), payload));
    }

    /// Retrieve a typed extension stored by the builder.
    #[must_use]
    pub fn extension<T>(&self) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        self.daemon.extension::<T>()
    }
}

impl Deref for DaemonHandle {
    type Target = Daemon;

    fn deref(&self) -> &Self::Target {
        &self.daemon
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}
