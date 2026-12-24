//! Runs `browser.*` control requests that read or drive a page.
//!
//! The work inside the page is done by `browser_automation/page.js`, which runs
//! in its own script world. This module checks the request, waits for a page
//! that is still being loaded, and turns the outcome into a reply.

use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::control_bridge::BridgeError;

/// How long an operation waits for a page that is on its way.
const SETTLE_LIMIT: Duration = Duration::from_secs(10);
const DEFAULT_WAIT: Duration = Duration::from_secs(10);
/// Below the socket's idle limit, so that the caller always gets an answer.
const MAX_WAIT: Duration = Duration::from_secs(240);
/// Added to the time the work itself may take before the caller gives up.
const REPLY_MARGIN: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PageRequest {
    /// An operation in `page.js`, with checked parameters.
    Operation {
        name: String,
        params: Value,
    },
    /// Runs the caller's script in the page itself.
    Evaluate {
        script: String,
    },
    Wait {
        condition: WaitCondition,
        timeout: Duration,
    },
    Screenshot {
        full_page: bool,
    },
    /// What the page wrote to its console, or its uncaught errors.
    Log(LogRequest),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogRequest {
    Console,
    Errors,
    Clear,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WaitCondition {
    /// Checked by `page.js`: a selector, text, address or load state.
    Page(Value),
    /// A script that is true once the page is ready.
    Script(String),
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    /// Text that can be empty, such as the new value of a field.
    AnyText,
    Number,
    Index,
    Flag,
}

/// A parameter: its name in `page.js`, other accepted names, its kind, and
/// whether it is required.
type Param = (&'static str, &'static [&'static str], Kind, bool);

const SELECTOR: Param = ("selector", &[], Kind::Text, true);
const OPTIONAL_SELECTOR: Param = ("selector", &[], Kind::Text, false);
const EXACT: Param = ("exact", &[], Kind::Flag, false);
const KEY: Param = ("key", &[], Kind::AnyText, true);
const STORAGE_TYPE: Param = ("type", &[], Kind::Text, false);

fn operation_params(name: &str) -> Option<&'static [Param]> {
    Some(match name {
        "click" | "dblclick" | "hover" | "focus" | "check" | "uncheck" | "scroll_into_view"
        | "highlight" | "get.text" | "get.value" | "get.count" | "get.box" | "is.visible"
        | "is.enabled" | "is.checked" | "find.first" | "find.last" => &[SELECTOR],
        "snapshot" => &[OPTIONAL_SELECTOR, ("interactive", &[], Kind::Flag, false)],
        "fill" => &[SELECTOR, ("text", &["value"], Kind::AnyText, true)],
        "type" => &[OPTIONAL_SELECTOR, ("text", &[], Kind::AnyText, true)],
        "press" => &[OPTIONAL_SELECTOR, KEY],
        "keydown" | "keyup" => &[KEY],
        "select" => &[SELECTOR, ("value", &[], Kind::AnyText, true)],
        "scroll" => &[
            OPTIONAL_SELECTOR,
            ("dx", &[], Kind::Number, false),
            ("dy", &[], Kind::Number, false),
        ],
        "addstyle" => &[("css", &["style"], Kind::Text, true)],
        "get.title" => &[],
        "get.html" => &[OPTIONAL_SELECTOR],
        "get.attr" => &[SELECTOR, ("name", &["attr"], Kind::Text, true)],
        "get.styles" => &[SELECTOR, ("property", &["name"], Kind::Text, false)],
        "find.role" => &[
            ("role", &[], Kind::Text, true),
            ("name", &[], Kind::Text, false),
            EXACT,
        ],
        "find.text" => &[("text", &[], Kind::Text, true), EXACT],
        "find.label" => &[("label", &[], Kind::Text, true), EXACT],
        "find.placeholder" => &[("placeholder", &[], Kind::Text, true), EXACT],
        "find.alt" => &[("alt", &[], Kind::Text, true), EXACT],
        "find.title" => &[("title", &[], Kind::Text, true), EXACT],
        "find.testid" => &[("testid", &[], Kind::Text, true)],
        "find.nth" => &[SELECTOR, ("index", &[], Kind::Index, true)],
        "storage.get" => &[STORAGE_TYPE, ("key", &[], Kind::Text, true)],
        "storage.set" => &[
            STORAGE_TYPE,
            ("key", &[], Kind::Text, true),
            ("value", &[], Kind::AnyText, true),
        ],
        "storage.clear" => &[STORAGE_TYPE, ("key", &[], Kind::Text, false)],
        _ => return None,
    })
}

impl PageRequest {
    /// The request behind a `browser.*` method. `None` for a method that this
    /// module does not handle.
    pub fn parse(method: &str, params: &Map<String, Value>) -> Option<Result<Self, BridgeError>> {
        let name = method.strip_prefix("browser.")?;
        Some(match name {
            "eval" | "addscript" => required_text(params, "script")
                .map(|script| Self::Evaluate { script })
                .map_err(|message| invalid(method, &message)),
            "console.list" => Ok(Self::Log(LogRequest::Console)),
            "errors.list" => Ok(Self::Log(LogRequest::Errors)),
            "console.clear" => Ok(Self::Log(LogRequest::Clear)),
            "wait" => parse_wait(params).map_err(|message| invalid(method, &message)),
            "screenshot" => read_param(params, &("full_page", &[], Kind::Flag, false))
                .map(|full_page| Self::Screenshot {
                    full_page: full_page == Some(Value::Bool(true)),
                })
                .map_err(|message| invalid(method, &message)),
            _ => read_params(params, operation_params(name)?)
                .map(|params| Self::Operation {
                    name: name.to_string(),
                    params,
                })
                .map_err(|message| invalid(method, &message)),
        })
    }

    /// How long the caller should wait for the reply.
    pub fn reply_deadline(&self) -> Duration {
        let work = match self {
            Self::Wait { timeout, .. } => *timeout,
            _ => SETTLE_LIMIT,
        };
        work + REPLY_MARGIN
    }
}

fn invalid(method: &str, message: &str) -> BridgeError {
    BridgeError::invalid_params(format!("{method}: {message}"))
}

fn required_text(params: &Map<String, Value>, name: &'static str) -> Result<String, String> {
    match read_param(params, &(name, &[], Kind::Text, true))? {
        Some(Value::String(text)) => Ok(text),
        _ => Err(format!("{name} is required")),
    }
}

fn read_params(params: &Map<String, Value>, wanted: &[Param]) -> Result<Value, String> {
    let mut checked = Map::new();
    for param in wanted {
        if let Some(value) = read_param(params, param)? {
            checked.insert(param.0.to_string(), value);
        }
    }
    Ok(Value::Object(checked))
}

fn read_param(params: &Map<String, Value>, param: &Param) -> Result<Option<Value>, String> {
    let (name, aliases, kind, required) = param;
    let value = std::iter::once(name)
        .chain(aliases.iter())
        .find_map(|key| params.get(*key))
        .filter(|value| !value.is_null());
    let Some(value) = value else {
        return if *required {
            Err(format!("{name} is required"))
        } else {
            Ok(None)
        };
    };
    let (fits, expected) = match kind {
        Kind::Text => (
            value.as_str().is_some_and(|text| !text.trim().is_empty()),
            "a non-empty string",
        ),
        Kind::AnyText => (value.is_string(), "a string"),
        Kind::Number => (value.is_number(), "a number"),
        Kind::Index => (value.is_u64(), "a whole number from 0"),
        Kind::Flag => (value.is_boolean(), "true or false"),
    };
    if fits {
        Ok(Some(value.clone()))
    } else {
        Err(format!("{name} must be {expected}"))
    }
}

fn parse_wait(params: &Map<String, Value>) -> Result<PageRequest, String> {
    let timeout = match read_param(params, &("timeout_ms", &[], Kind::Index, false))? {
        Some(value) => Duration::from_millis(value.as_u64().unwrap_or_default()),
        None => DEFAULT_WAIT,
    };
    if timeout > MAX_WAIT {
        return Err(format!(
            "timeout_ms can be at most {}",
            MAX_WAIT.as_millis()
        ));
    }
    let conditions = read_params(
        params,
        &[
            OPTIONAL_SELECTOR,
            ("text_contains", &[], Kind::Text, false),
            ("url_contains", &[], Kind::Text, false),
            ("function", &[], Kind::Text, false),
            ("load_state", &[], Kind::Text, false),
        ],
    )?;
    let given = conditions.as_object().map_or(0, Map::len);
    if given > 1 {
        return Err("give one condition at a time".to_string());
    }
    let load_state = conditions.get("load_state").and_then(Value::as_str);
    if load_state.is_some_and(|state| !["interactive", "complete"].contains(&state)) {
        return Err("load_state must be interactive or complete".to_string());
    }
    let condition = match conditions.get("function").and_then(Value::as_str) {
        Some(script) => WaitCondition::Script(script.to_string()),
        None => WaitCondition::Page(conditions),
    };
    Ok(PageRequest::Wait { condition, timeout })
}

#[cfg(not(feature = "webkit"))]
#[derive(Clone, Default)]
pub struct PageAutomation;

#[cfg(feature = "webkit")]
pub use live::PageAutomation;

#[cfg(feature = "webkit")]
mod live {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::time::Instant;

    use gtk::prelude::*;
    use gtk4 as gtk;
    use gtk4::glib;
    use webkit6::prelude::WebViewExt;

    use super::*;

    const PAGE_SCRIPT: &str = include_str!("browser_automation/page.js");
    const BLANK: &str = "about:blank";
    const SCRIPT_WORLD: &str = "limux-automation";
    const CONSOLE_SCRIPT: &str = include_str!("browser_automation/console.js");
    const CONSOLE_HANDLER: &str = "limuxConsole";
    /// Older messages are dropped beyond this many of each kind.
    const MAX_LOG_ENTRIES: usize = 500;
    const MAX_LOG_TEXT: usize = 4000;

    const POLL_INTERVAL: Duration = Duration::from_millis(50);
    /// How often a request looks for a dialog that holds the page up.
    const DIALOG_INTERVAL: Duration = Duration::from_millis(50);
    /// Time for a dialog that was open already to be found answered.
    const DIALOG_GRACE: Duration = Duration::from_secs(1);

    /// The most element references one operation gives out: one for each line
    /// of a snapshot.
    const MAX_NEW_REFS: u64 = 2000;

    thread_local! {
        /// The number of the next element reference. All tabs share it, so a
        /// reference never names an element of another tab or a later page.
        static NEXT_REF: Cell<u64> = const { Cell::new(1) };
    }

    /// Numbers set aside for one operation. Another tab can run one meanwhile.
    fn reserve_refs() -> u64 {
        let first = NEXT_REF.get();
        NEXT_REF.set(first + MAX_NEW_REFS);
        first
    }

    /// Give back what the operation did not use, unless later numbers are out.
    fn return_refs(first: u64, next: u64) {
        if NEXT_REF.get() == first + MAX_NEW_REFS && next >= first {
            NEXT_REF.set(next);
        }
    }

    /// What automation remembers about one browser tab.
    #[derive(Clone)]
    pub struct PageAutomation {
        /// A dialog the page waits on, until a script runs again.
        dialog: Rc<RefCell<Option<String>>>,
        /// Why the page that was asked for is not there.
        load_error: Rc<RefCell<Option<String>>>,
        /// The address whose error page WebKit is about to show. It counts as
        /// one more load of that address.
        error_page: Rc<RefCell<Option<String>>>,
        /// The address asked for last, until its page arrives.
        requested: Rc<RefCell<Option<String>>>,
        /// Console messages and errors, oldest first. `None` until the tab is
        /// first used through the control socket.
        log: Rc<RefCell<Option<Log>>>,
    }

    /// Kept apart, so that a chatty page does not push its errors out.
    #[derive(Default)]
    struct Log {
        console: VecDeque<LogEntry>,
        errors: VecDeque<LogEntry>,
    }

    impl Log {
        fn push(&mut self, entry: LogEntry) {
            let list = if entry.uncaught {
                &mut self.errors
            } else {
                &mut self.console
            };
            if list.len() == MAX_LOG_ENTRIES {
                list.pop_front();
            }
            list.push_back(entry);
        }
    }

    struct LogEntry {
        uncaught: bool,
        level: String,
        text: String,
        url: String,
    }

    impl LogEntry {
        /// The page can send anything here, so take only what is expected.
        fn parse(message: &str) -> Option<Self> {
            let message: Value = serde_json::from_str(message).ok()?;
            let field = |name: &str| {
                let text = message[name].as_str()?;
                Some(text.chars().take(MAX_LOG_TEXT).collect::<String>())
            };
            Some(Self {
                uncaught: message["kind"] == "error",
                level: field("level")?,
                text: field("text")?,
                url: field("url")?,
            })
        }
    }

    impl PageAutomation {
        pub fn attach(webview: &webkit6::WebView) -> Self {
            // Keeps the script world, and with it the element references, for
            // as long as the page. WebKit drops a world that has nothing
            // registered in it.
            if let Some(content) = webview.user_content_manager() {
                content.add_script(&webkit6::UserScript::for_world(
                    "",
                    webkit6::UserContentInjectedFrames::TopFrame,
                    webkit6::UserScriptInjectionTime::Start,
                    SCRIPT_WORLD,
                    &[],
                    &[],
                ));
            }

            let dialog = Rc::new(RefCell::new(None));
            webview.connect_script_dialog({
                let dialog = dialog.clone();
                move |_, shown| {
                    let message = shown.message().unwrap_or_default();
                    dialog.replace(Some(message.to_string()));
                    false
                }
            });

            let load_error = Rc::new(RefCell::new(None));
            let error_page = Rc::new(RefCell::new(None));
            webview.connect_load_failed({
                let load_error = load_error.clone();
                let error_page = error_page.clone();
                move |_, _, uri, error| {
                    let replaced = error.matches(webkit6::NetworkError::Cancelled)
                        || error.matches(webkit6::PolicyError::FrameLoadInterruptedByPolicyChange);
                    if !replaced {
                        let reason = error.message();
                        load_error.replace(Some(format!("could not load {uri}: {reason}")));
                        error_page.replace(Some(uri.to_string()));
                    }
                    false
                }
            });
            let requested = Rc::new(RefCell::new(None));
            let started = RefCell::new(None);
            webview.connect_load_changed({
                let dialog = dialog.clone();
                let load_error = load_error.clone();
                let error_page = error_page.clone();
                let requested = requested.clone();
                move |webview, event| {
                    let uri = WebViewExt::uri(webview);
                    let expected = match event {
                        webkit6::LoadEvent::Started => {
                            started.replace(uri.clone());
                            error_page.borrow().clone()
                        }
                        webkit6::LoadEvent::Committed => {
                            requested.take();
                            let started = started.take().filter(|started| started != BLANK);
                            if let (Some(started), Some(BLANK)) = (started, uri.as_deref()) {
                                // WebKit has no other sign of this.
                                load_error.replace(Some(format!(
                                    "could not load {started}: the browser blocks this address \
                                     or its port"
                                )));
                                return;
                            }
                            error_page.take()
                        }
                        _ => return,
                    };
                    if expected.is_none() || expected.as_deref() != uri.as_deref() {
                        dialog.take();
                        load_error.take();
                    }
                }
            });
            // A script that never ends also keeps the next page from loading.
            webview.connect_is_web_process_responsive_notify({
                let requested = requested.clone();
                move |webview| {
                    if webview.is_web_process_responsive() {
                        return;
                    }
                    // Once only: a slow machine may need longer to start the
                    // new process.
                    let waiting: Option<String> = requested.take();
                    if let Some(url) = waiting {
                        webview.terminate_web_process();
                        webview.load_uri(&url);
                    }
                }
            });

            Self {
                dialog,
                load_error,
                error_page,
                requested,
                log: Rc::default(),
            }
        }

        /// Start to record the console of a tab that automation uses. Tabs
        /// that only the user works with keep their console untouched.
        pub fn record_console(&self, webview: &webkit6::WebView) {
            if self.log.borrow().is_some() {
                return;
            }
            let Some(content) = webview.user_content_manager() else {
                return;
            };
            self.log.replace(Some(Log::default()));
            content.connect_script_message_received(Some(CONSOLE_HANDLER), {
                let log = Rc::downgrade(&self.log);
                move |_, message| {
                    let (Some(log), Some(entry)) =
                        (log.upgrade(), LogEntry::parse(&message.to_str()))
                    else {
                        return;
                    };
                    if let Some(log) = log.borrow_mut().as_mut() {
                        log.push(entry);
                    };
                }
            });
            content.register_script_message_handler(CONSOLE_HANDLER, None);
            content.add_script(&webkit6::UserScript::new(
                CONSOLE_SCRIPT,
                webkit6::UserContentInjectedFrames::AllFrames,
                webkit6::UserScriptInjectionTime::Start,
                &[],
                &[],
            ));
            // The page that is open already.
            webview.evaluate_javascript(
                CONSOLE_SCRIPT,
                None,
                None,
                None::<&gtk::gio::Cancellable>,
                |_| {},
            );
        }

        fn read_log(&self, request: LogRequest) -> Value {
            let mut log = self.log.borrow_mut();
            let log = log.get_or_insert_with(Log::default);
            let (name, list) = match request {
                LogRequest::Console => ("entries", &log.console),
                LogRequest::Errors => ("errors", &log.errors),
                LogRequest::Clear => {
                    *log = Log::default();
                    return json!({ "ok": true });
                }
            };
            let entries: Vec<_> = list
                .iter()
                .map(|entry| json!({"level": entry.level, "text": entry.text, "url": entry.url}))
                .collect();
            json!({ "count": entries.len(), name: entries })
        }

        /// The caller is about to load `url`.
        pub fn navigating(&self, webview: &webkit6::WebView, url: &str) {
            self.load_error.take();
            self.error_page.take();
            if !webview.is_web_process_responsive() {
                webview.terminate_web_process();
            }
            self.requested.replace(Some(url.to_string()));
        }
    }

    enum Outcome {
        Done(Value),
        /// The page a navigation asked for is not there yet.
        Loading,
    }

    impl PageAutomation {
        /// Run `request` and hand its result to `done`.
        pub fn run(
            &self,
            webview: &webkit6::WebView,
            screenshot_name: &str,
            request: PageRequest,
            done: impl FnOnce(Result<Value, BridgeError>) + 'static,
        ) {
            let done = Rc::new(Cell::new(Some(done)));
            let context = glib::MainContext::default();
            context.spawn_local({
                let this = self.clone();
                let done = done.clone();
                // A long wait must not keep the page of a closed tab running.
                let webview = webview.downgrade();
                let screenshot_name = screenshot_name.to_string();
                async move {
                    let result = this.perform(&webview, &screenshot_name, request).await;
                    if let Some(done) = done.take() {
                        done(result);
                    }
                }
            });

            // No script runs while the page shows a dialog, so the request
            // would not be answered before someone closes it.
            let dialog = self.dialog.clone();
            let grace = if dialog.borrow().is_some() {
                DIALOG_GRACE
            } else {
                DIALOG_INTERVAL
            };
            context.spawn_local(async move {
                glib::timeout_future(grace).await;
                while let Some(waiting) = done.take() {
                    let shown = dialog.borrow().clone();
                    if let Some(message) = shown {
                        waiting(Err(BridgeError::conflict(format!(
                            "the page shows a dialog that has to be answered in the Limux \
                             window first: {message}"
                        ))));
                        return;
                    }
                    done.set(Some(waiting));
                    glib::timeout_future(DIALOG_INTERVAL).await;
                }
            });
        }

        /// Hand `done` an error if a dialog keeps the page from being replaced.
        pub fn before_navigation(
            &self,
            webview: &webkit6::WebView,
            done: impl FnOnce(Result<(), BridgeError>) + 'static,
        ) {
            if self.dialog.borrow().is_none() {
                done(Ok(()));
                return;
            }
            // Someone may have answered it; then a script runs again.
            let probe = PageRequest::Operation {
                name: "get.title".to_string(),
                params: json!({}),
            };
            self.run(webview, "", probe, move |result| {
                done(match result {
                    Err(error) if error.is_conflict() => Err(error),
                    _ => Ok(()),
                });
            });
        }

        fn check_loaded(&self) -> Result<(), BridgeError> {
            match self.load_error.borrow().as_ref() {
                Some(message) => Err(BridgeError::internal(message.clone())),
                None => Ok(()),
            }
        }

        async fn perform(
            &self,
            webview: &glib::WeakRef<webkit6::WebView>,
            screenshot_name: &str,
            request: PageRequest,
        ) -> Result<Value, BridgeError> {
            match request {
                PageRequest::Operation { name, params } => {
                    self.settled(webview, &name, &params).await
                }
                PageRequest::Evaluate { script } => {
                    self.settle(webview).await?;
                    let value = evaluate(&open(webview)?, &script).await?;
                    Ok(json!({ "ok": true, "value": value }))
                }
                PageRequest::Wait { condition, timeout } => {
                    self.wait(webview, &condition, timeout).await
                }
                PageRequest::Log(request) => {
                    // Messages sent before this answer have arrived with it.
                    self.settle(webview).await?;
                    Ok(self.read_log(request))
                }
                PageRequest::Screenshot { full_page } => {
                    self.settle(webview).await?;
                    screenshot(&open(webview)?, screenshot_name, full_page).await
                }
            }
        }

        async fn settle(
            &self,
            webview: &glib::WeakRef<webkit6::WebView>,
        ) -> Result<(), BridgeError> {
            self.settled(webview, "get.title", &json!({})).await?;
            Ok(())
        }

        /// Run an operation once the page that was asked for has arrived.
        async fn settled(
            &self,
            webview: &glib::WeakRef<webkit6::WebView>,
            name: &str,
            params: &Value,
        ) -> Result<Value, BridgeError> {
            let deadline = Instant::now() + SETTLE_LIMIT;
            loop {
                self.check_loaded()?;
                let last_try = Instant::now() >= deadline;
                match self.call(&open(webview)?, name, params, !last_try).await? {
                    Outcome::Done(value) => {
                        // The load can have failed in the meantime.
                        self.check_loaded()?;
                        return Ok(value);
                    }
                    Outcome::Loading if last_try => {
                        return Err(BridgeError::timeout("the page is still loading"));
                    }
                    Outcome::Loading => glib::timeout_future(POLL_INTERVAL).await,
                }
            }
        }

        async fn wait(
            &self,
            webview: &glib::WeakRef<webkit6::WebView>,
            condition: &WaitCondition,
            timeout: Duration,
        ) -> Result<Value, BridgeError> {
            let started = Instant::now();
            loop {
                self.check_loaded()?;
                let page = open(webview)?;
                let met = match condition {
                    WaitCondition::Page(params) => {
                        match self.call(&page, "wait", params, false).await? {
                            Outcome::Done(value) => value["ready"] == true,
                            Outcome::Loading => false,
                        }
                    }
                    WaitCondition::Script(script) => {
                        let arrived = self.call(&page, "get.title", &json!({}), true).await?;
                        // Until its page is complete, a script can fail on
                        // what is not there yet.
                        matches!(arrived, Outcome::Done(_))
                            && evaluate(&page, script)
                                .await
                                .is_ok_and(|value| truthy(&value))
                    }
                };
                drop(page);
                if met {
                    self.check_loaded()?;
                    let waited = started.elapsed().as_millis() as u64;
                    return Ok(json!({ "ok": true, "waited_ms": waited }));
                }
                if started.elapsed() >= timeout {
                    return Err(BridgeError::timeout(format!(
                        "the page was not ready after {} ms",
                        timeout.as_millis()
                    )));
                }
                glib::timeout_future(POLL_INTERVAL).await;
            }
        }

        /// Run one operation of `page.js`. With `parsed`, a document that is
        /// still being read counts as loading.
        async fn call(
            &self,
            webview: &webkit6::WebView,
            name: &str,
            params: &Value,
            parsed: bool,
        ) -> Result<Outcome, BridgeError> {
            let expected = webview
                .is_loading()
                .then(|| WebViewExt::uri(webview))
                .flatten();
            let gives_refs = name == "snapshot" || name.starts_with("find.");
            let first_ref = gives_refs.then(reserve_refs);
            let request = json!({
                "op": name,
                "params": params,
                "next_ref": first_ref,
                "expected_url": expected.as_deref(),
                "parsed": parsed,
            });
            let arguments = glib::VariantDict::new(None);
            arguments.insert("request", request.to_string());
            let reply = webview
                .call_async_javascript_function_future(
                    PAGE_SCRIPT,
                    Some(&arguments.end()),
                    Some(SCRIPT_WORLD),
                    None,
                )
                .await;
            let reply = match reply {
                Ok(reply) => reply.to_str(),
                // The page was replaced while the script ran.
                Err(_) if webview.is_loading() => return Ok(Outcome::Loading),
                Err(error) => return Err(script_error(&error)),
            };
            self.dialog.take();
            let mut reply: Value = serde_json::from_str(&reply)
                .map_err(|error| BridgeError::internal(format!("unreadable reply: {error}")))?;
            if let Some(first) = first_ref {
                return_refs(first, reply["next_ref"].as_u64().unwrap_or(first));
            }
            if reply["loading"] == true {
                return Ok(Outcome::Loading);
            }
            if let Some(message) = reply["error"]["message"].as_str() {
                return Err(match reply["error"]["kind"].as_str() {
                    Some("not_found") => BridgeError::not_found(message),
                    Some("invalid") => BridgeError::invalid_params(message),
                    _ => BridgeError::internal(message),
                });
            }
            Ok(Outcome::Done(reply["result"].take()))
        }
    }

    fn open(webview: &glib::WeakRef<webkit6::WebView>) -> Result<webkit6::WebView, BridgeError> {
        webview
            .upgrade()
            .ok_or_else(|| BridgeError::not_found("the browser tab was closed"))
    }

    fn truthy(value: &Value) -> bool {
        match value {
            Value::Null => false,
            Value::Bool(value) => *value,
            Value::Number(number) => number.as_f64() != Some(0.0),
            Value::String(text) => !text.is_empty(),
            Value::Array(_) | Value::Object(_) => true,
        }
    }

    /// Run a script in the page's own world. A promise is awaited when the
    /// script is a single expression.
    async fn evaluate(webview: &webkit6::WebView, script: &str) -> Result<Value, BridgeError> {
        let expression = script.trim().trim_end_matches(';');
        let value = if is_expression(expression) {
            let body = format!("return ({expression}\n);");
            webview
                .call_async_javascript_function_future(&body, None, None, None)
                .await
        } else {
            webview.evaluate_javascript_future(script, None, None).await
        };
        let value = value.map_err(|error| script_error(&error))?;
        Ok(value
            .to_json(0)
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or(Value::Null))
    }

    /// Parse only, in a context of our own that has no page.
    fn is_expression(script: &str) -> bool {
        use webkit6::javascriptcore::{Context, Value as ScriptValue};

        let context = Context::new();
        context.set_value("source", &ScriptValue::new_string(&context, Some(script)));
        context
            .evaluate(
                "(() => { try { \
                   new (Object.getPrototypeOf(async () => {}).constructor)(\
                     'return (' + source + '\\n);'); \
                   return true; \
                 } catch { return false; } })()",
            )
            .is_some_and(|value| value.to_boolean())
    }

    fn script_error(error: &glib::Error) -> BridgeError {
        BridgeError::internal(format!("script failed: {}", error.message().trim()))
    }

    async fn screenshot(
        webview: &webkit6::WebView,
        name: &str,
        full_page: bool,
    ) -> Result<Value, BridgeError> {
        let region = if full_page {
            webkit6::SnapshotRegion::FullDocument
        } else {
            webkit6::SnapshotRegion::Visible
        };
        let image = webview
            .snapshot_future(region, webkit6::SnapshotOptions::NONE)
            .await
            .map_err(|error| BridgeError::internal(format!("no screenshot: {error}")))?;
        let png = image.save_to_png_bytes();
        let path = save_screenshot(name, &png)
            .map_err(|error| BridgeError::internal(format!("could not save: {error}")))?;
        let path = path.to_string_lossy();
        Ok(json!({
            "ok": true,
            "format": "png",
            "bytes": png.len(),
            "width": image.width(),
            "height": image.height(),
            "path": path,
            "url": format!("file://{path}"),
        }))
    }

    /// Each tab has one file, which its next screenshot replaces.
    fn save_screenshot(name: &str, png: &[u8]) -> std::io::Result<std::path::PathBuf> {
        let dir = limux_control::socket_path::ensure_private_runtime_dir()?;
        let name: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let path = dir.join(format!("browser-{name}.png"));
        let partial = path.with_extension("partial");
        std::fs::write(&partial, png)?;
        std::fs::rename(&partial, &path)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(method: &str, params: Value) -> Result<PageRequest, BridgeError> {
        PageRequest::parse(method, params.as_object().unwrap()).expect("a page method")
    }

    #[test]
    fn parameters_are_checked_before_they_reach_the_page() {
        for (method, params) in [
            ("browser.click", json!({})),
            ("browser.click", json!({"selector": " "})),
            ("browser.click", json!({"selector": 3})),
            ("browser.type", json!({"selector": "#a"})),
            ("browser.scroll", json!({"dy": "10"})),
            ("browser.find.nth", json!({"selector": "a", "index": -1})),
            ("browser.eval", json!({})),
            ("browser.wait", json!({"timeout_ms": 10_000_000})),
            ("browser.wait", json!({"load_state": "done"})),
            ("browser.wait", json!({"selector": "a", "function": "b"})),
        ] {
            assert!(parse(method, params.clone()).is_err(), "{method} {params}");
        }
        assert_eq!(
            parse(
                "browser.fill",
                json!({"selector": "#a", "value": "", "other": 1})
            ),
            Ok(PageRequest::Operation {
                name: "fill".to_string(),
                params: json!({"selector": "#a", "text": ""}),
            })
        );
        assert!(PageRequest::parse("browser.cookies.get", &Map::new()).is_none());
        assert!(PageRequest::parse("pane.list", &Map::new()).is_none());
    }

    #[test]
    fn a_reply_is_awaited_for_longer_than_the_wait_itself() {
        let wait = parse("browser.wait", json!({"timeout_ms": 60_000})).unwrap();
        assert!(wait.reply_deadline() > Duration::from_secs(60));
    }

    #[cfg(feature = "webkit")]
    mod page {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::time::Instant;

        use gtk4 as gtk;
        use gtk4::{glib, prelude::*};
        use webkit6::prelude::WebViewExt;

        use super::*;

        extern "C" {
            fn on_exit(
                function: extern "C" fn(libc::c_int, *mut libc::c_void),
                argument: *mut libc::c_void,
            ) -> libc::c_int;
        }

        extern "C" fn leave(status: libc::c_int, _: *mut libc::c_void) {
            // SAFETY: `_exit` ends the process and can be called anywhere.
            unsafe { libc::_exit(status) }
        }

        /// WebKit aborts when it is torn down on another thread than the one
        /// it ran on, and here that is the thread of the test, not the main
        /// one. Handlers run last to first, so this one ends the process, with
        /// the status it has, before WebKit's.
        fn leave_without_teardown() {
            // SAFETY: `leave` matches the signature and ignores its argument.
            assert_eq!(unsafe { on_exit(leave, std::ptr::null_mut()) }, 0);
        }

        struct Page {
            webview: webkit6::WebView,
            automation: PageAutomation,
            window: gtk::Window,
        }

        impl Page {
            fn open(html: &str) -> Self {
                std::env::set_var("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS", "1");
                gtk::init().expect("GTK display required");
                let webview = webkit6::WebView::builder()
                    .network_session(&webkit6::NetworkSession::new_ephemeral())
                    .build();
                let window = gtk::Window::builder()
                    .child(&webview)
                    .default_width(800)
                    .default_height(600)
                    .build();
                window.present();
                let automation = PageAutomation::attach(&webview);
                automation.record_console(&webview);
                let page = Self {
                    webview,
                    automation,
                    window,
                };
                page.load(html);
                page
            }

            fn go(&self, url: &str) {
                self.automation.navigating(&self.webview, url);
                self.webview.load_uri(url);
            }

            /// Let WebKit finish on the running loop. What it still has queued
            /// when the test's thread ends can block that thread for good.
            fn close(self) {
                let Self {
                    webview, window, ..
                } = self;
                std::mem::forget(WebViewExt::network_session(&webview));
                window.close();
                drop((webview, window));
                let until = Instant::now() + Duration::from_millis(200);
                while Instant::now() < until {
                    glib::MainContext::default().iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
                leave_without_teardown();
            }

            fn load(&self, html: &str) {
                self.automation
                    .navigating(&self.webview, "https://limux.test/");
                self.webview.load_html(html, Some("https://limux.test/"));
            }

            fn run(&self, method: &str, params: Value) -> Result<Value, BridgeError> {
                let outcome = Rc::new(RefCell::new(None));
                let slot = outcome.clone();
                self.automation.run(
                    &self.webview,
                    "test",
                    parse(method, params)?,
                    move |result| {
                        slot.replace(Some(result));
                    },
                );
                let deadline = Instant::now() + Duration::from_secs(30);
                let context = glib::MainContext::default();
                let tick = glib::timeout_add_local(Duration::from_millis(20), || {
                    glib::ControlFlow::Continue
                });
                while outcome.borrow().is_none() {
                    assert!(Instant::now() < deadline, "{method} never answered");
                    context.iteration(true);
                }
                tick.remove();
                outcome.take().unwrap()
            }

            fn ok(&self, method: &str, params: Value) -> Value {
                self.run(method, params.clone())
                    .unwrap_or_else(|error| panic!("{method} {params}: {error:?}"))
            }
        }

        const FORM: &str = r#"<title>Order</title>
            <h1>Order <small>form</small></h1>
            <form onsubmit="event.preventDefault(); log.textContent = 'sent ' + who.value">
              <label>Name <input id="who" placeholder="Your name"></label>
              <label>Code <input id="code" type="password" value="hidden-code"></label>
              <select id="size"><option value="s">Small</option><option value="l">Large</option></select>
              <label><input id="gift" type="checkbox">Gift</label>
              <input name="localName" type="hidden"><input name="getAttribute" type="hidden">
              <button>Send</button> <button type="button" id="off" disabled>Off</button>
            </form>
            <p id="log"></p>
            <iframe srcdoc="<button onclick='parent.log.textContent = 1'>Framed</button>"></iframe>
            <button id="later" onclick="setTimeout(() => log.innerHTML = '<b id=done>ok</b>', 200)">Later</button>
            <script>
              // A page must not be able to change what automation sees.
              JSON.stringify = () => 'tampered';
              window.typed = [];
              who.addEventListener('input', () => typed.push(who.value));
            </script>"#;

        #[test]
        #[ignore = "requires a graphical display"]
        fn a_page_can_be_read_and_driven() {
            let page = Page::open(FORM);
            page.ok("browser.wait", json!({"load_state": "complete"}));

            let snapshot = page.ok("browser.snapshot", json!({}));
            let text = snapshot["snapshot"].as_str().unwrap();
            assert!(text.contains("heading \"Order form\""), "{text}");
            assert!(text.contains("textbox \"Name\""), "{text}");
            assert!(text.contains("button \"Framed\""), "{text}");
            assert!(text.contains("button \"Off\" [ref=e"), "{text}");
            assert!(!text.contains("hidden-code"), "{text}");

            page.ok("browser.fill", json!({"selector": "#who", "text": "Ad"}));
            page.ok(
                "browser.type",
                json!({"selector": "#who", "text": "a \"'<é😀"}),
            );
            let value = page.ok("browser.get.value", json!({"selector": "#who"}));
            assert_eq!(value["value"], "Ada \"'<é😀");
            let typed = page.ok("browser.eval", json!({"script": "typed.length"}));
            assert_eq!(typed["value"], 8, "one input event per change");

            page.ok(
                "browser.select",
                json!({"selector": "#size", "value": "Large"}),
            );
            page.ok("browser.check", json!({"selector": "#gift"}));
            page.ok("browser.check", json!({"selector": "#gift"}));
            let checked = page.ok("browser.is.checked", json!({"selector": "#gift"}));
            assert_eq!(checked["value"], true);
            page.ok("browser.press", json!({"selector": "#who", "key": "Enter"}));
            let log = page.ok("browser.get.text", json!({"selector": "#log"}));
            assert_eq!(log["text"], "sent Ada \"'<é😀");

            let framed = page.ok(
                "browser.find.role",
                json!({"role": "button", "name": "framed"}),
            );
            page.ok("browser.click", json!({"selector": framed["element_ref"]}));
            let log = page.ok("browser.get.text", json!({"selector": "#log"}));
            assert_eq!(log["text"], "1");

            let off = page.run("browser.click", json!({"selector": "#off"}));
            assert!(off.is_err(), "a disabled button cannot be clicked");
            assert!(page
                .run("browser.click", json!({"selector": "#none"}))
                .is_err());
            assert!(page
                .run("browser.click", json!({"selector": "a[["}))
                .is_err());

            page.ok("browser.click", json!({"selector": "#later"}));
            page.ok("browser.wait", json!({"selector": "#done"}));
            let late = page.run(
                "browser.wait",
                json!({"selector": "#never", "timeout_ms": 100}),
            );
            assert!(late.is_err());
            page.close();
        }

        #[test]
        #[ignore = "requires a graphical display"]
        fn element_references_stay_valid_until_the_page_changes() {
            let page = Page::open("<title>One</title><button>First</button>");
            let find = json!({"role": "button"});
            let first = page.ok("browser.find.role", find.clone())["element_ref"].clone();
            page.ok("browser.snapshot", json!({}));
            let again = page.ok("browser.find.role", find.clone())["element_ref"].clone();
            assert_eq!(first, again);

            page.load("<title>Two</title><button>Second</button>");
            page.ok(
                "browser.wait",
                json!({"function": "document.title === 'Two'"}),
            );
            assert!(page
                .run("browser.click", json!({"selector": first}))
                .is_err());
            let second = page.ok("browser.find.role", find.clone())["element_ref"].clone();
            assert_ne!(first, second);

            // Another tab must not take a reference for one of its own.
            let other = Page::open("<button>Other</button>");
            let third = other.ok("browser.find.role", find)["element_ref"].clone();
            assert!(![first, second.clone()].contains(&third));
            assert!(other
                .run("browser.click", json!({"selector": second}))
                .is_err());
            page.ok("browser.click", json!({"selector": second}));
            other.close();
            page.close();
        }

        #[test]
        #[ignore = "requires a graphical display"]
        fn a_dialog_or_a_failed_load_is_reported() {
            let page = Page::open("<button onclick=\"alert('Save first?')\">Close</button>");
            let click = page.run("browser.click", json!({"selector": "button"}));
            let error = format!("{:?}", click.unwrap_err());
            assert!(error.contains("Save first?"), "{error}");
            let refused = Rc::new(RefCell::new(None));
            page.automation.before_navigation(&page.webview, {
                let refused = refused.clone();
                move |result| {
                    refused.replace(Some(result.is_err()));
                }
            });
            while refused.borrow().is_none() {
                glib::MainContext::default().iteration(true);
            }
            assert_eq!(refused.take(), Some(true));
            page.close();

            let page = Page::open("<title>One</title>");
            // A port that nothing listens on once the listener is gone.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            drop(listener);
            // Browsers refuse to open the second port at all.
            for url in [url.as_str(), "http://127.0.0.1:1/"] {
                page.go(url);
                for method in ["browser.wait", "browser.snapshot"] {
                    let error = format!("{:?}", page.run(method, json!({})).unwrap_err());
                    assert!(error.contains(&format!("could not load {url}")), "{error}");
                }
            }
            page.load("<title>Two</title>");
            page.ok(
                "browser.wait",
                json!({"function": "document.title === 'Two'"}),
            );
            page.close();
        }

        #[test]
        #[ignore = "requires a graphical display"]
        fn a_click_reaches_only_what_the_user_could_click() {
            let page = Page::open(
                "<style>#cover { position: fixed; inset: 0 }</style>\
                 <button id=under onclick='clicked = 1'>Under</button>\
                 <label><input id=box type=checkbox style='opacity: 0'><b>Box</b></label>\
                 <p style='width: 9em'><a id=wrapped href='#there' onclick='event.preventDefault()'>\
                 A link that takes more than one line to read</a></p>\
                 <iframe id=frame srcdoc='<button>Framed</button>'></iframe>\
                 <div id=cover>Accept cookies</div>",
            );
            page.ok("browser.wait", json!({"load_state": "complete"}));
            let framed = json!({"role": "button", "name": "Framed"});
            let framed = page.ok("browser.find.role", framed)["element_ref"].clone();
            for selector in [&json!("#under"), &framed] {
                let error = page.run("browser.click", json!({ "selector": selector }));
                let error = format!("{:?}", error.unwrap_err());
                assert!(error.contains("Accept cookies"), "{error}");
            }
            let clicked = json!({"script": "typeof clicked"});
            assert_eq!(page.ok("browser.eval", clicked)["value"], "undefined");

            page.ok("browser.eval", json!({"script": "cover.remove()"}));
            for selector in [&json!("#under"), &json!("#wrapped"), &framed] {
                page.ok("browser.click", json!({ "selector": selector }));
            }
            page.ok("browser.check", json!({"selector": "#box"}));

            page.ok("browser.eval", json!({"script": "frame.remove()"}));
            let gone = page.run("browser.click", json!({ "selector": framed }));
            let gone = format!("{:?}", gone.unwrap_err());
            assert!(gone.contains("take a new snapshot"), "{gone}");
            page.close();
        }

        #[test]
        #[ignore = "requires a graphical display"]
        fn a_script_that_never_ends_does_not_stop_the_next_page() {
            let page = Page::open("<title>One</title>");
            page.ok("browser.wait", json!({"load_state": "complete"}));
            page.webview.evaluate_javascript(
                "for (;;) {}",
                None,
                None,
                None::<&gtk::gio::Cancellable>,
                |_| {},
            );
            page.go("data:text/html,<title>Two</title>");
            let two = json!({"function": "document.title === 'Two'", "timeout_ms": 25000});
            page.ok("browser.wait", two);
            page.close();
        }

        #[test]
        #[ignore = "requires a graphical display"]
        fn console_messages_and_errors_are_recorded() {
            let page = Page::open(
                "<title>One</title><script>\
                 console.log('started', {port: 1}); console.warn('careful');\
                 setTimeout(() => missing(), 0); Promise.reject(new Error('refused'));\
                 </script>",
            );
            page.ok("browser.wait", json!({"load_state": "complete"}));
            page.ok(
                "browser.eval",
                json!({"script": "new Promise(r => setTimeout(r, 50))"}),
            );
            let entries = page.ok("browser.console.list", json!({}))["entries"].clone();
            assert_eq!(entries[0]["text"], "started {\"port\":1}");
            assert_eq!(entries[1]["level"], "warn");
            assert_eq!(entries.as_array().map(Vec::len), Some(2));

            let errors = page.ok("browser.errors.list", json!({}))["errors"].clone();
            let text = errors.to_string();
            assert!(text.contains("missing"), "{text}");
            assert!(
                text.contains("Unhandled rejection: Error: refused"),
                "{text}"
            );

            page.ok("browser.console.clear", json!({}));
            page.ok("browser.eval", json!({"script": "console.error('later')"}));
            let entries = page.ok("browser.console.list", json!({}))["entries"].clone();
            assert_eq!(entries[0]["text"], "later");
            assert_eq!(entries.as_array().map(Vec::len), Some(1));

            // Values that cannot be read, and more lines than are kept.
            let script = "setTimeout(() => lost(), 0); const loop = {a: 1}; loop.self = loop;\
                 const bad = new Error(); \
                 Object.defineProperty(bad, 'name', {get() { throw 1 }});\
                 for (let i = 0; i < 600; i++) console.log(i);\
                 console.log(bad); console.log(loop); 'ran'";
            let ran = page.ok("browser.eval", json!({ "script": script }));
            assert_eq!(ran["value"], "ran");
            page.ok(
                "browser.eval",
                json!({"script": "new Promise(r => setTimeout(r, 50))"}),
            );
            let entries = page.ok("browser.console.list", json!({}))["entries"].clone();
            assert_eq!(entries.as_array().map(Vec::len), Some(500));
            assert_eq!(entries[498]["text"], "[unreadable]");
            assert_eq!(entries[499]["text"], "{\"a\":1,\"self\":\"[circular]\"}");
            let errors = page.ok("browser.errors.list", json!({}))["errors"].to_string();
            assert!(errors.contains("lost"), "{errors}");
            page.close();
        }

        #[test]
        #[ignore = "requires a graphical display"]
        fn scripts_return_values_promises_and_errors() {
            // A strict policy applies to the page, not to automation.
            let page = Page::open(
                "<meta http-equiv=Content-Security-Policy content=\"default-src 'none'\">\
                 <title>One</title>",
            );
            page.ok(
                "browser.addstyle",
                json!({"css": "body { color: rgb(1, 2, 3) }"}),
            );
            let color = json!({"selector": "body", "property": "color"});
            let color = page.ok("browser.get.styles", color);
            assert_eq!(color["value"], "rgb(1, 2, 3)");
            let eval = |script: &str| page.run("browser.eval", json!({"script": script}));
            for (script, expected) in [
                ("document.title;", json!("One")),
                ("var a = 1; a + 2", json!(3)),
                (
                    "new Promise(done => setTimeout(() => done({x: [1]}), 50))",
                    json!({"x": [1]}),
                ),
                ("undefined", Value::Null),
            ] {
                assert_eq!(eval(script).unwrap()["value"], expected, "{script}");
            }
            assert!(eval("missing.value").is_err());
            assert!(eval("this is not a script").is_err());
            page.close();
        }
    }
}
