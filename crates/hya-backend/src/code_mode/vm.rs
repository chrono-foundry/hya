use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::tool::{
    NAMESPACE_SEPARATOR, NestedToolPlane, ToolError, ToolNamespace,
    declaration::identifier as tool_identifier,
};
use futures::{StreamExt, stream::FuturesUnordered};
use hya_native_v3_wire::domain::ToolSchema;
use rquickjs::{
    CatchResultExt, CaughtError, Context, Ctx, Error, FromJs, Function, Promise, Runtime,
    Value as JsValue, context::EvalOptions,
};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::LocalSet};
use tokio_util::sync::CancellationToken;

use crate::code_mode::{
    CodeModeTool, agent, check, judge,
    trace::{Entry, Kind, RunLog},
};

const SCRIPT_FILENAME: &str = "code-mode-script.js";

#[derive(Clone)]
pub(crate) struct Deadline {
    cancel: CancellationToken,
    expires: Instant,
    timeout_ms: u64,
    stopped: Arc<AtomicBool>,
}

impl Deadline {
    pub(crate) fn new(cancel: CancellationToken, timeout_ms: u64) -> Self {
        Self {
            cancel,
            expires: Instant::now() + Duration::from_millis(timeout_ms),
            timeout_ms,
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    fn interrupted(&self) -> bool {
        if self.cancel.is_cancelled() || Instant::now() >= self.expires {
            self.stopped.store(true, Ordering::Relaxed);
        }
        self.stopped.load(Ordering::Relaxed)
    }

    fn failure(&self) -> String {
        if self.cancel.is_cancelled() {
            "Script cancelled".into()
        } else {
            format!("Script timed out after {} ms", self.timeout_ms)
        }
    }

    async fn wait(&self) -> String {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => {},
            () = tokio::time::sleep_until(self.expires.into()) => {},
        }
        self.stopped.store(true, Ordering::Relaxed);
        self.failure()
    }
}

struct Request {
    index: usize,
    kind: Kind,
    name: String,
    raw: String,
}

enum Update {
    Before(usize, Option<String>),
    After(usize, Option<String>),
    Done(Request, Value, Result<Value, ToolError>),
}

struct Vm<'a> {
    tool: &'a CodeModeTool,
    deadline: Deadline,
    log: Rc<RefCell<RunLog>>,
    /// What the callable tools' sources say about their namespaces.
    namespaces: Vec<ToolNamespace>,
}

pub(crate) fn execute(
    script: &str,
    args: &Value,
    schemas: &[ToolSchema],
    tool: &CodeModeTool,
    nested: &NestedToolPlane,
    deadline: Deadline,
) -> (Result<(), String>, RunLog) {
    let vm = Vm {
        tool,
        deadline,
        log: Rc::new(RefCell::new(RunLog::default())),
        namespaces: nested.namespaces(),
    };
    let result = vm.execute(script, args, schemas, nested);
    (result, std::mem::take(&mut vm.log.borrow_mut()))
}

impl Vm<'_> {
    fn execute(
        &self,
        script: &str,
        args: &Value,
        schemas: &[ToolSchema],
        nested: &NestedToolPlane,
    ) -> Result<(), String> {
        let deadline = self.deadline.clone();
        if deadline.interrupted() {
            return Err(deadline.failure());
        }
        let runtime = Runtime::new().map_err(|error| error.to_string())?;
        runtime.set_memory_limit(self.tool.config.memory_limit_bytes);
        runtime.set_max_stack_size(self.tool.config.max_stack_bytes);
        runtime.set_interrupt_handler(Some(Box::new(move || deadline.interrupted())));
        let context = Context::full(&runtime).map_err(|error| error.to_string())?;
        let local_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let local = LocalSet::new();

        // The host stays on the caller runtime so it can progress even while
        // QuickJS is executing a synchronous section on the blocking worker.
        let finished = Arc::new(AtomicBool::new(false));
        let (requests, request_rx) = mpsc::unbounded_channel();
        let (updates, mut update_rx) = mpsc::unbounded_channel();
        let host = Host {
            tool: self.tool.clone(),
            nested: nested.clone(),
            deadline: self.deadline.clone(),
            finished: Arc::clone(&finished),
            updates,
        };
        let driver = tokio::spawn(host.drive(request_rx));

        let result = context.with(|ctx| {
            local.block_on(
                &local_runtime,
                self.run(ctx, script, args, schemas, requests, &mut update_rx),
            )
        });
        let interrupted = self.deadline.interrupted();
        finished.store(true, Ordering::Release);
        // Drop the bridge's request sender, then join so all pending host
        // futures have been cancelled before the trace is finalized.
        drop(context);
        drop(runtime);
        local_runtime
            .block_on(driver)
            .map_err(|error| format!("Code Mode host: {error}"))?;
        while let Ok(update) = update_rx.try_recv() {
            self.apply(update);
        }
        if interrupted {
            Err(self.deadline.failure())
        } else {
            result
        }
    }

    fn setup<'js>(
        &self,
        ctx: &Ctx<'js>,
        args: &Value,
        schemas: &[ToolSchema],
        requests: mpsc::UnboundedSender<Request>,
    ) -> Result<Function<'js>, String> {
        let catalog = schemas
            .iter()
            .map(|schema| {
                json!({
                    "name": schema.name, "description": schema.description,
                    "declaration": crate::tool::declaration::signature(schema),
                })
            })
            .collect::<Vec<_>>();
        let index = Rc::new(crate::code_mode::search::Index::new(schemas));
        let hits = Rc::new(
            schemas
                .iter()
                .map(|schema| json!({"name": schema.name, "description": crate::code_mode::search::summary(&schema.description)}))
                .collect::<Vec<_>>(),
        );
        let namespaces = self.namespaces.clone();
        let mut identifiers = HashSet::new();
        let names = schemas
            .iter()
            .map(|schema| {
                let name = tool_identifier(schema.name.as_str());
                if identifiers.insert(name.clone()) {
                    Ok(name)
                } else {
                    Err(format!("tool identifier collision: {name}"))
                }
            })
            .collect::<Result<Vec<_>, _>>()?;

        let install = || -> rquickjs::Result<Function<'js>> {
            let log = Rc::clone(&self.log);
            let enqueue = Function::new(
                ctx.clone(),
                move |kind: String, name: String, line: usize, raw: String| {
                    let kind = match kind.as_str() {
                        "tool" => Kind::Tool,
                        "agent" => Kind::Agent,
                        _ => Kind::Classify,
                    };
                    let mut log = log.borrow_mut();
                    let index = log.entries.len();
                    log.entries
                        .push(Entry::new(index + 1, line, kind, name.clone(), &raw));
                    // A closed receiver means the deadline has already fired.
                    let _ = requests.send(Request {
                        index,
                        kind,
                        name,
                        raw,
                    });
                    index + 1
                },
            )?;
            let log = Rc::clone(&self.log);
            let emit = Function::new(ctx.clone(), move |is_log: bool, value: String| {
                let mut log = log.borrow_mut();
                if is_log {
                    log.logs.push(value);
                } else {
                    log.items.push(value);
                }
            })?;
            let (found, listed) = (Rc::clone(&index), Rc::clone(&hits));
            let search = Function::new(
                ctx.clone(),
                move |query: String, limit: usize, namespace: Option<String>| {
                    let found = found.search(&query, limit, namespace.as_deref());
                    json!(found.into_iter().map(|at| &listed[at]).collect::<Vec<_>>()).to_string()
                },
            )?;
            // A namespace is what tool names share before the last separator;
            // its source may describe it.
            let describe_namespace = Function::new(ctx.clone(), move |name: String| {
                let members = index.members(&name);
                let tool = hits[*members.first()?]["name"].as_str()?;
                let (prefix, _) = tool.rsplit_once(NAMESPACE_SEPARATOR)?;
                let mut described = namespaces
                    .iter()
                    .find(|namespace| namespace.name == prefix)
                    .map_or_else(|| json!({ "name": prefix }), |namespace| json!(namespace));
                described["tools"] = json!(members.iter().map(|at| &hits[*at]).collect::<Vec<_>>());
                Some(described.to_string())
            })?;
            let setup: Function = ctx.eval(include_str!("bridge.js"))?;
            setup.call((
                enqueue,
                emit,
                vec![search, describe_namespace],
                ctx.json_parse(args.to_string())?,
                ctx.json_parse(json!(catalog).to_string())?,
                names,
                self.tool.config.agent_run,
            ))
        };
        install().catch(ctx).map_err(located)
    }

    async fn run<'js>(
        &self,
        ctx: Ctx<'js>,
        script: &str,
        args: &Value,
        schemas: &[ToolSchema],
        requests: mpsc::UnboundedSender<Request>,
        updates: &mut mpsc::UnboundedReceiver<Update>,
    ) -> Result<(), String> {
        let settle = self.setup(&ctx, args, schemas, requests)?;
        let mut eval = EvalOptions::default();
        eval.filename = Some(SCRIPT_FILENAME.to_owned());
        eval.strict = false;
        let execution: Promise = ctx
            .eval_with_options(check::wrap_script(script), eval)
            .catch(&ctx)
            .map_err(located)?;

        let mut overloads = Vec::new();
        loop {
            match execution.finish::<JsValue>() {
                Err(Error::WouldBlock) => {}
                done => {
                    let value = done.catch(&ctx).map_err(|error| {
                        let rejected = match &error {
                            CaughtError::Exception(error) => Some(error.as_value()),
                            CaughtError::Value(value) => Some(value),
                            CaughtError::Error(_) => None,
                        };
                        self.log.borrow_mut().overloaded =
                            rejected.is_some_and(|value| overloads.contains(value));
                        located(error)
                    })?;
                    if !value.is_undefined() {
                        let output = display(&ctx, value).catch(&ctx).map_err(located)?;
                        self.log.borrow_mut().items.push(output);
                    }
                    return Ok(());
                }
            }

            let update = tokio::select! {
                biased;
                failure = self.deadline.wait() => return Err(failure),
                update = updates.recv() => update.ok_or("Code Mode host disconnected")?,
            };
            let Some((index, result, overloaded)) = self.apply(update) else {
                continue;
            };
            let (ok, value) = match result {
                Ok(value) => (
                    true,
                    ctx.json_parse(value.to_string())
                        .catch(&ctx)
                        .map_err(located)?,
                ),
                Err(error) => (
                    false,
                    rquickjs::String::from_str(ctx.clone(), &error)
                        .catch(&ctx)
                        .map_err(located)?
                        .into_value(),
                ),
            };
            let rejection = settle
                .call::<_, JsValue>((index + 1, ok, value))
                .catch(&ctx)
                .map_err(located)?;
            if overloaded {
                overloads.push(rejection);
            }
        }
    }

    fn apply(&self, update: Update) -> Option<(usize, Result<Value, String>, bool)> {
        let mut log = self.log.borrow_mut();
        match update {
            Update::Before(index, before) => {
                if let Some(agent) = &mut log.entries[index].agent {
                    agent.state_before = before;
                }
                None
            }
            Update::After(index, after) => {
                if let Some(agent) = &mut log.entries[index].agent {
                    agent.state_after = after;
                }
                None
            }
            Update::Done(request, input, result) => {
                let overloaded = matches!(&result, Err(ToolError::Overloaded(_)));
                let result = result.map_err(|error| error.to_string());
                log.entries[request.index].complete(&input, &result);
                Some((request.index, result, overloaded))
            }
        }
    }
}

struct Host {
    tool: CodeModeTool,
    nested: NestedToolPlane,
    deadline: Deadline,
    finished: Arc<AtomicBool>,
    updates: mpsc::UnboundedSender<Update>,
}

impl Host {
    async fn drive(self, mut requests: mpsc::UnboundedReceiver<Request>) {
        let mut pending = FuturesUnordered::new();
        loop {
            tokio::select! {
                biased;
                _ = self.deadline.wait() => return,
                request = requests.recv() => {
                    let Some(request) = request else { return };
                    let mut invoke = Box::pin(self.invoke(request));
                    // Initial polls occur in script order. Closing the request
                    // stream still starts queued calls, then drops in-flight work.
                    if futures::poll!(&mut invoke).is_pending() {
                        pending.push(invoke);
                    }
                }
                Some(()) = pending.next() => {}
            }
        }
    }

    fn send(&self, update: Update) {
        if !self.finished.load(Ordering::Acquire) && !self.deadline.interrupted() {
            let _ = self.updates.send(update);
        }
    }

    async fn invoke(&self, request: Request) {
        let (input, result) = match serde_json::from_str::<Value>(&request.raw) {
            Ok(input) => {
                let result = self.dispatch(&request, &input).await;
                (input, result)
            }
            Err(error) => (Value::Null, Err(error.into())),
        };
        self.send(Update::Done(request, input, result));
    }

    async fn dispatch(&self, request: &Request, input: &Value) -> Result<Value, ToolError> {
        match request.kind {
            Kind::Tool if !input.is_object() => Err(ToolError::Other(format!(
                "tools.{} expects an argument object",
                request.name
            ))),
            Kind::Tool => self.nested.call(&request.name, input.clone()).await,
            Kind::Classify => judge::classify(
                &self.tool.config.judge,
                self.tool.transport.as_ref(),
                input,
                &self.deadline.cancel,
            )
            .await
            .map_err(ToolError::Other),
            Kind::Agent => {
                let before = self.nested.workspace_state().await?;
                self.send(Update::Before(request.index, before));
                let params = agent::prepare(input).map_err(ToolError::Other)?;
                let outcome = self.nested.run_agent(params).await?;
                let after = self.nested.workspace_state().await?;
                self.send(Update::After(request.index, after));
                Ok(agent::output(outcome, input))
            }
        }
    }
}

fn display<'js>(ctx: &Ctx<'js>, value: JsValue<'js>) -> rquickjs::Result<String> {
    if let Some(text) = value.as_string() {
        return text.to_string();
    }
    ctx.json_stringify(value)?
        .map_or_else(|| Ok("undefined".into()), |value| value.to_string())
}

fn located(error: CaughtError<'_>) -> String {
    let (message, stack) = match error {
        CaughtError::Exception(error) => (
            error
                .get::<_, String>("message")
                .unwrap_or_else(|_| error.to_string()),
            error.stack(),
        ),
        CaughtError::Value(value) => {
            let object = value.as_object().filter(|_| !value.is_array());
            let message = object
                .and_then(|obj| obj.get::<_, String>("message").ok())
                .unwrap_or_else(|| {
                    rquickjs::Coerced::<String>::from_js(value.ctx(), value.clone())
                        .map_or_else(|_| format!("{value:?}"), |text| text.0)
                });
            let stack = object.and_then(|obj| obj.get::<_, String>("stack").ok());
            (message, stack)
        }
        CaughtError::Error(error) => return error.to_string(),
    };
    let location = stack.and_then(|stack| {
        let (_, suffix) = stack.split_once(SCRIPT_FILENAME)?;
        let suffix = suffix.strip_prefix(':')?;
        let end = suffix
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(suffix.len());
        suffix[..end].parse::<usize>().ok()
    });
    match location {
        Some(line) => format!("{message} (line {line})"),
        None => message,
    }
}
