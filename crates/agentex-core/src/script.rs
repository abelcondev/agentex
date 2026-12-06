//! The sandbox a dynamic workflow script runs in, like ZCode's script
//! workflow child: QuickJS on a thread of its own, with `agent()`,
//! `parallel()`, `pipeline()`, `phase()`, `log()`, `args` and `budget` as
//! globals. `agent()` calls go out as [`Out::Agent`] requests and come back
//! through [`Sandbox::deliver`]; everything else stays inside. As in ZCode,
//! `Date.now()`, argless `new Date()` and `Math.random()` throw, so a resumed
//! run makes the same calls in the same order and finds them cached.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use rquickjs::{CatchResultExt, Context, Function, Runtime};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `meta` block a script starts with.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub phases: Vec<MetaPhase>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MetaPhase {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A script split into its `meta` literal and its body.
#[derive(Debug, PartialEq)]
pub struct Parts<'a> {
    pub meta: &'a str,
    pub body: &'a str,
}

/// Splits a script into its `export const meta = {...}` object literal and
/// the body after it (ZCode's `extractWorkflowScriptParts`).
pub fn split(script: &str) -> Result<Parts<'_>> {
    let re = regex::Regex::new(r"export\s+const\s+meta\s*=").expect("valid regex");
    let m = re
        .find(script)
        .ok_or_else(|| anyhow!("Workflow script must begin with `export const meta = {{...}}`."))?;
    if !script[..m.start()].trim().is_empty() && !only_comments(&script[..m.start()]) {
        bail!("Workflow script must begin with `export const meta = {{...}}`.");
    }
    let bytes = script.as_bytes();
    let mut start = m.end();
    while start < bytes.len() && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    if bytes.get(start) != Some(&b'{') {
        bail!("Workflow meta must be an object literal.");
    }
    let end = object_end(script, start)?;
    let mut rest = end + 1;
    while rest < bytes.len() && bytes[rest].is_ascii_whitespace() {
        rest += 1;
    }
    if bytes.get(rest) == Some(&b';') {
        rest += 1;
    }
    Ok(Parts {
        meta: &script[start..=end],
        body: script[rest..].trim_start(),
    })
}

fn only_comments(text: &str) -> bool {
    let mut rest = text.trim();
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix("//") {
            rest = r.split_once('\n').map_or("", |(_, r)| r).trim();
        } else if let Some(r) = rest.strip_prefix("/*") {
            match r.split_once("*/") {
                Some((_, r)) => rest = r.trim(),
                None => return false,
            }
        } else {
            return false;
        }
    }
    true
}

/// Where the object literal opening at `start` closes, skipping strings and
/// comments.
fn object_end(text: &str, start: usize) -> Result<usize> {
    let b = text.as_bytes();
    let mut depth = 0usize;
    let mut i = start;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                if i >= b.len() {
                    bail!("Workflow meta string literal is not closed.");
                }
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let close = text[i + 2..]
                    .find("*/")
                    .ok_or_else(|| anyhow!("Workflow meta block comment is not closed."))?;
                i += 2 + close + 1;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    bail!("Workflow meta object literal is not closed.")
}

/// How long the `meta` literal may take to evaluate and the body to compile.
const CHECK_TIME: Duration = Duration::from_secs(2);
/// How long a script may run without yielding (awaiting an `agent()` call):
/// longer is a runaway loop.
const SLICE_TIME: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(30)
};

/// Interrupts QuickJS when told to stop or when a slice of synchronous work
/// runs past its deadline. QuickJS polls it, and the error it raises can't
/// be caught by the script.
#[derive(Clone, Default)]
struct Watchdog {
    stop: Arc<AtomicBool>,
    deadline: Arc<Mutex<Option<Instant>>>,
    timed_out: Arc<AtomicBool>,
}

impl Watchdog {
    fn install(&self, rt: &Runtime) {
        let w = self.clone();
        rt.set_interrupt_handler(Some(Box::new(move || {
            if w.stop.load(Ordering::Relaxed) {
                return true;
            }
            let late = w
                .deadline
                .lock()
                .unwrap()
                .is_some_and(|d| Instant::now() > d);
            if late {
                w.timed_out.store(true, Ordering::Relaxed);
            }
            late
        })));
    }

    /// Starts a slice of at most `limit`.
    fn arm(&self, limit: Duration) {
        *self.deadline.lock().unwrap() = Some(Instant::now() + limit);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn explain_check(&self, e: anyhow::Error) -> anyhow::Error {
        if self.timed_out.load(Ordering::Relaxed) {
            anyhow!(
                "Workflow meta must be a pure literal: evaluating it took over {}s.",
                CHECK_TIME.as_secs()
            )
        } else {
            e
        }
    }

    /// The error to report instead of QuickJS's bare "interrupted".
    fn explain(&self, e: anyhow::Error, limit: Duration) -> anyhow::Error {
        if self.timed_out.load(Ordering::Relaxed) {
            anyhow!(
                "the workflow script ran for over {}s without awaiting anything (an endless loop?)",
                limit.as_secs()
            )
        } else {
            e
        }
    }
}

/// Reads a script's `meta` (a pure literal, evaluated alone) and checks
/// that the body compiles.
pub fn check(script: &str) -> Result<(Meta, String)> {
    let parts = split(script)?;
    let rt = Runtime::new()?;
    rt.set_memory_limit(64 << 20);
    let watchdog = Watchdog::default();
    watchdog.install(&rt);
    watchdog.arm(CHECK_TIME);
    let ctx = Context::full(&rt)?;
    let meta = ctx
        .with(|ctx| -> Result<Value> {
            let json: String = ctx
                .eval(format!("JSON.stringify(({}))", parts.meta))
                .catch(&ctx)
                .map_err(|e| anyhow!("Workflow meta is not a pure literal: {e}"))?;
            Ok(serde_json::from_str(&json)?)
        })
        .map_err(|e| watchdog.explain_check(e))?;
    let meta: Meta = serde_json::from_value(meta).context("Workflow meta needs a string `name`")?;
    if meta.name.trim().is_empty() {
        bail!("Workflow meta needs a non-empty `name`.");
    }
    ctx.with(|ctx| -> Result<()> {
        // Compiles without running.
        let f: Function = ctx
            .eval(format!(
                "(function(){{ return new (Object.getPrototypeOf(async function(){{}}).constructor)({}); }})",
                serde_json::to_string(parts.body)?
            ))
            .catch(&ctx)
            .map_err(|e| anyhow!("{e}"))?;
        f.call::<_, ()>(())
            .catch(&ctx)
            .map_err(|e| anyhow!("The workflow script does not compile: {e}"))?;
        Ok(())
    })
    .map_err(|e| watchdog.explain_check(e))?;
    Ok((meta, parts.body.to_string()))
}

/// A request from the script.
#[derive(Debug)]
pub enum Out {
    /// `agent(prompt, opts)`: answer with [`Sandbox::deliver`] and the same id.
    Agent {
        id: u64,
        prompt: String,
        opts: Value,
        phase: Option<String>,
    },
    Phase(String),
    Log(String),
    /// The script settled: its return value, or why it failed.
    Done(Result<Value, String>),
}

enum In {
    Deliver {
        id: u64,
        result: Result<Value, String>,
    },
    Stop,
}

/// A script running on its own thread.
pub struct Sandbox {
    tx: std_mpsc::Sender<In>,
    pub rx: tokio::sync::mpsc::UnboundedReceiver<Out>,
    watchdog: Watchdog,
}

impl Sandbox {
    /// Starts `body` (a script without its `meta`) with `args` as its
    /// `args` global.
    pub fn start(body: String, args: Value) -> Self {
        let (in_tx, in_rx) = std_mpsc::channel();
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
        let watchdog = Watchdog::default();
        let w = watchdog.clone();
        std::thread::Builder::new()
            .name("agentex-workflow".into())
            .spawn(move || {
                let done = match run(&body, &args, &in_rx, &out_tx, &w) {
                    _ if w.stopped() => return,
                    Ok(Some(v)) => Ok(v),
                    Ok(None) => return,
                    Err(e) => Err(format!("{e:#}")),
                };
                let _ = out_tx.send(Out::Done(done));
            })
            .expect("spawn workflow thread");
        Self {
            tx: in_tx,
            rx: out_rx,
            watchdog,
        }
    }

    pub fn deliver(&self, id: u64, result: Result<Value, String>) {
        let _ = self.tx.send(In::Deliver { id, result });
    }

    /// Stops the script, even one busy in a loop.
    pub fn stop(&self) {
        self.watchdog.stop.store(true, Ordering::Relaxed);
        let _ = self.tx.send(In::Stop);
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.stop();
    }
}

const PRELUDE: &str = r#"
"use strict";
(() => {
  const pending = new Map();
  let next = 0;
  let currentPhase;
  let spent = 0;
  const host = globalThis.__host;
  delete globalThis.__host;
  globalThis.__deliver = (id, ok, json) => {
    const w = pending.get(id);
    if (!w) return;
    pending.delete(id);
    if (ok) {
      const r = JSON.parse(json);
      spent += Number(r.tokens || 0);
      w.resolve(r.value);
    } else {
      w.reject(new Error(json));
    }
  };
  globalThis.agent = function agent(prompt, opts) {
    if (typeof prompt !== "string" || !prompt.trim()) {
      return Promise.reject(new Error("agent() needs a non-empty prompt string"));
    }
    const id = ++next;
    const phase = (opts && opts.phase) || currentPhase;
    host.send(JSON.stringify({ id, prompt, opts: opts === undefined ? null : opts, phase: phase === undefined ? null : String(phase) }));
    return new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
  };
  globalThis.parallel = async function parallel(thunks) {
    if (!Array.isArray(thunks)) throw new Error("parallel() expects an array of thunks");
    return Promise.all(thunks.map((t) => Promise.resolve().then(() => t()).catch(() => null)));
  };
  globalThis.pipeline = async function pipeline(items, ...stages) {
    if (!Array.isArray(items)) throw new Error("pipeline() expects an array of items");
    return Promise.all(items.map((item, index) => (async () => {
      let previous = item;
      for (const stage of stages) previous = await stage(previous, item, index);
      return previous;
    })().catch(() => null)));
  };
  globalThis.log = function log(message) { host.log(String(message)); };
  globalThis.phase = function phase(title) { currentPhase = String(title); host.phase(currentPhase); };
  globalThis.budget = {
    total: null,
    spent() { return spent; },
    remaining() { return Infinity; },
  };
  const NativeDate = Date;
  class WorkflowDate extends NativeDate {
    constructor(...a) {
      if (a.length === 0) throw new Error("argless new Date() is disabled in workflows");
      super(...a);
    }
    static now() { throw new Error("Date.now() is disabled in workflows"); }
    static parse(v) { return NativeDate.parse(v); }
    static UTC(...a) { return NativeDate.UTC(...a); }
  }
  globalThis.Date = WorkflowDate;
  Math.random = function random() { throw new Error("Math.random() is disabled in workflows"); };
  globalThis.console = { log: globalThis.log, info: globalThis.log, warn: globalThis.log, error: globalThis.log };
})();
"#;

/// Runs the script to the end. `Ok(None)` when told to stop.
fn run(
    body: &str,
    args: &Value,
    rx: &std_mpsc::Receiver<In>,
    tx: &tokio::sync::mpsc::UnboundedSender<Out>,
    watchdog: &Watchdog,
) -> Result<Option<Value>> {
    let rt = Runtime::new()?;
    rt.set_memory_limit(512 << 20);
    rt.set_max_stack_size(4 << 20);
    watchdog.install(&rt);
    watchdog.arm(SLICE_TIME);
    run_loop(&rt, body, args, rx, tx, watchdog).map_err(|e| watchdog.explain(e, SLICE_TIME))
}

fn run_loop(
    rt: &Runtime,
    body: &str,
    args: &Value,
    rx: &std_mpsc::Receiver<In>,
    tx: &tokio::sync::mpsc::UnboundedSender<Out>,
    watchdog: &Watchdog,
) -> Result<Option<Value>> {
    let ctx = Context::full(rt)?;
    let sent: Rc<RefCell<Vec<Out>>> = Rc::default();
    let outcome: Rc<RefCell<Option<Result<Value, String>>>> = Rc::default();
    ctx.with(|ctx| -> Result<()> {
        let host = rquickjs::Object::new(ctx.clone())?;
        let s = sent.clone();
        host.set(
            "send",
            Function::new(ctx.clone(), move |json: String| {
                let v: Value = serde_json::from_str(&json).unwrap_or_default();
                s.borrow_mut().push(Out::Agent {
                    id: v["id"].as_u64().unwrap_or_default(),
                    prompt: v["prompt"].as_str().unwrap_or_default().to_string(),
                    opts: v["opts"].clone(),
                    phase: v["phase"].as_str().map(str::to_string),
                });
            })?,
        )?;
        let s = sent.clone();
        host.set(
            "log",
            Function::new(ctx.clone(), move |m: String| {
                s.borrow_mut().push(Out::Log(m));
            })?,
        )?;
        let s = sent.clone();
        host.set(
            "phase",
            Function::new(ctx.clone(), move |t: String| {
                s.borrow_mut().push(Out::Phase(t));
            })?,
        )?;
        let o = outcome.clone();
        ctx.globals().set(
            "__done",
            Function::new(ctx.clone(), move |ok: bool, json: String| {
                *o.borrow_mut() = Some(if ok {
                    Ok(serde_json::from_str(&json).unwrap_or(Value::Null))
                } else {
                    Err(json)
                });
            })?,
        )?;
        ctx.globals().set("__host", host)?;
        ctx.eval::<(), _>(PRELUDE)
            .catch(&ctx)
            .map_err(|e| anyhow!("{e}"))?;
        let args_json = serde_json::to_string(args)?;
        let program = format!(
            r#"globalThis.args = JSON.parse({args});
(async () => {{
{body}
}})().then(
  (v) => __done(true, v === undefined ? "null" : JSON.stringify(v)),
  (e) => __done(false, e && e.stack ? String(e) + "\n" + e.stack : String(e)),
);"#,
            args = serde_json::to_string(&args_json)?,
        );
        ctx.eval::<(), _>(program)
            .catch(&ctx)
            .map_err(|e| anyhow!("The workflow script does not compile: {e}"))?;
        Ok(())
    })?;
    let mut waiting = 0usize;
    loop {
        // Run every job the last step queued.
        ctx.with(|ctx| {
            ctx.drain_jobs()
                .map_err(|e| anyhow!("workflow job failed: {e}"))
        })?;
        for out in sent.borrow_mut().drain(..) {
            if matches!(out, Out::Agent { .. }) {
                waiting += 1;
            }
            if tx.send(out).is_err() {
                return Ok(None);
            }
        }
        if let Some(done) = outcome.borrow_mut().take() {
            return done.map(Some).map_err(|e| anyhow!(e));
        }
        if waiting == 0 {
            bail!("the workflow script stalled: it awaits something that never settles");
        }
        match rx.recv() {
            Ok(In::Deliver { id, result }) => {
                waiting -= 1;
                watchdog.arm(SLICE_TIME);
                ctx.with(|ctx| -> Result<()> {
                    let deliver: Function = ctx.globals().get("__deliver")?;
                    let (ok, json) = match result {
                        Ok(v) => (true, serde_json::to_string(&v)?),
                        Err(e) => (false, e),
                    };
                    deliver
                        .call::<_, ()>((id, ok, json))
                        .catch(&ctx)
                        .map_err(|e| anyhow!("{e}"))?;
                    Ok(())
                })?;
            }
            Ok(In::Stop) | Err(_) => return Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = r#"// leading comment
export const meta = {
  name: "demo",
  description: "a { brace } in a string",
  phases: [{ title: "Find" }, { title: "Fix", detail: "edit" }],
};
phase("Find");
const found = await parallel([() => agent("a"), () => agent("b", { label: "B" })]);
log("found " + found.length);
const out = await pipeline([1, 2], (x) => agent("p" + x), (r, item) => r + ":" + item);
return { found, out };
"#;

    #[test]
    fn splits_and_checks_meta() {
        let parts = split(SCRIPT).unwrap();
        assert!(parts.meta.starts_with('{') && parts.meta.ends_with('}'));
        assert!(parts.body.starts_with("phase(\"Find\")"));
        let (meta, _) = check(SCRIPT).unwrap();
        assert_eq!(meta.name, "demo");
        assert_eq!(meta.phases.len(), 2);
        assert_eq!(meta.phases[1].detail.as_deref(), Some("edit"));
        assert!(check("const x = 1;").is_err());
        assert!(check("export const meta = { name: 'x' };\nawait (;").is_err());
        assert!(check("export const meta = { name: foo() };").is_err());
    }

    async fn drive(
        body: &str,
        answer: impl Fn(&str) -> Result<Value, String>,
    ) -> (Result<Value, String>, Vec<String>) {
        let mut sb = Sandbox::start(body.to_string(), serde_json::json!({ "n": 2 }));
        let mut seen = Vec::new();
        while let Some(out) = sb.rx.recv().await {
            match out {
                Out::Agent {
                    id, prompt, phase, ..
                } => {
                    seen.push(format!("{prompt}@{}", phase.unwrap_or_default()));
                    let r = answer(&prompt);
                    sb.deliver(
                        id,
                        r.map(|v| serde_json::json!({ "value": v, "tokens": 1 })),
                    );
                }
                Out::Log(m) => seen.push(format!("log {m}")),
                Out::Phase(p) => seen.push(format!("phase {p}")),
                Out::Done(r) => return (r, seen),
            }
        }
        panic!("no result");
    }

    #[tokio::test]
    async fn runs_agents_parallel_and_pipeline() {
        let body = split(SCRIPT).unwrap().body.to_string();
        let (result, seen) = drive(&body, |p| Ok(Value::String(p.to_uppercase()))).await;
        assert_eq!(
            result.unwrap(),
            serde_json::json!({ "found": ["A", "B"], "out": ["P1:1", "P2:2"] })
        );
        assert_eq!(seen[0], "phase Find");
        assert!(seen.contains(&"a@Find".to_string()));
        assert!(seen.contains(&"log found 2".to_string()));
    }

    #[tokio::test]
    async fn failures_and_determinism_guards() {
        // A failed agent rejects; parallel() turns it into null.
        let (r, _) = drive(
            "const x = await parallel([() => agent('bad'), () => agent('ok')]); return x;",
            |p| {
                if p == "bad" {
                    Err("boom".into())
                } else {
                    Ok("fine".into())
                }
            },
        )
        .await;
        assert_eq!(r.unwrap(), serde_json::json!([null, "fine"]));
        let (r, _) = drive("await agent('bad');", |_| Err("boom".into())).await;
        assert!(r.unwrap_err().contains("boom"));
        let (r, _) = drive("return Math.random();", |_| Ok(Value::Null)).await;
        assert!(r.unwrap_err().contains("disabled"));
        let (r, _) = drive("return Date.now();", |_| Ok(Value::Null)).await;
        assert!(r.unwrap_err().contains("disabled"));
        let (r, _) = drive("return args.n * 2;", |_| Ok(Value::Null)).await;
        assert_eq!(r.unwrap(), serde_json::json!(4));
        let (r, _) = drive("await new Promise(() => {});", |_| Ok(Value::Null)).await;
        assert!(r.unwrap_err().contains("stalled"));
    }

    #[test]
    fn endless_meta_is_refused_quickly() {
        let t = Instant::now();
        let err = check("export const meta = { name: (() => { for (;;); })() };").unwrap_err();
        assert!(err.to_string().contains("pure literal"), "{err}");
        assert!(t.elapsed() < CHECK_TIME * 3);
    }

    #[tokio::test]
    async fn endless_loops_are_interrupted() {
        // Uncatchable, even by a try/catch around the loop.
        let body = "try { while (true) {} } catch (e) { return 'caught'; }";
        let (r, _) = drive(body, |_| Ok(Value::Null)).await;
        assert!(r.unwrap_err().contains("endless loop"));
        // After an agent() call, too: each slice gets its own deadline.
        let (r, seen) = drive("await agent('a'); for (;;) {}", |_| Ok(Value::Null)).await;
        assert!(r.unwrap_err().contains("endless loop"));
        assert_eq!(seen, ["a@"]);
    }

    #[tokio::test]
    async fn stop_ends_a_busy_script() {
        let mut sb = Sandbox::start("for (;;) {}".into(), Value::Null);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let t = Instant::now();
        sb.stop();
        // The thread ends without a result and drops its sender.
        let next = tokio::time::timeout(Duration::from_secs(5), sb.rx.recv()).await;
        assert!(matches!(next, Ok(None)), "the thread kept running");
        assert!(t.elapsed() < SLICE_TIME);
    }
}
