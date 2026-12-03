use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use rquickjs::{
    CatchResultExt, Context, Ctx, Exception, Function, Object, Runtime, Value,
    function::{Constructor, Rest},
    qjs,
};
use serde::Deserialize;

use crate::responses::FunctionOutput;

use super::ToolHandle;

const MAX_CALLS: usize = 32;
const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_VALUE_BYTES: usize = 256 * 1024;
const MAX_STORE_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
struct CodeModeArgs {
    code: String,
}

pub type CodeModeStore = BTreeMap<String, String>;

pub struct CodeMode {
    pub tools: HashMap<String, ToolHandle>,
}

impl CodeMode {
    pub const NAME: &str = "codemode";

    pub fn json(&self) -> serde_json::Value {
        let mut names: Vec<_> = self.tools.keys().map(String::as_str).collect();
        names.sort_unstable();

        serde_json::json!({
            "type": "function",
            "strict": false,
            "name": Self::NAME,
            "description": format!(
                "Run synchronous JavaScript to combine up to {MAX_CALLS} tool calls. \
                 Call tools.<name>(args) with the tool's usual argument object; it returns text and throws on errors. \
                 Available tools: {}. Example: return tools.bash({{command: 'pwd'}}).trim(); \
                 text(value) and a non-undefined return value both append text or JSON to the output. console.log(...values) records diagnostics. \
                 exit() stops successfully. store(key, value) saves small JSON values for the session on success; \
                 store(key, undefined) deletes a key and load(key) returns the value or undefined.",
                names.join(", ")
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "JavaScript function body. No async or imports."
                    }
                },
                "required": ["code"]
            }
        })
    }

    pub fn run(
        &self,
        args: &str,
        cancelled: &Arc<AtomicBool>,
        store: CodeModeStore,
    ) -> anyhow::Result<(FunctionOutput, Option<CodeModeStore>)> {
        let args: CodeModeArgs = serde_json::from_str(args)?;
        let deadline = Instant::now() + Duration::from_secs(120);
        let interrupt_cancelled = Arc::clone(cancelled);
        let interrupted =
            move || interrupt_cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline;

        let runtime = Runtime::new()?;
        runtime.set_memory_limit(32 * 1024 * 1024);
        let exited = Rc::new(Cell::new(false));
        runtime.set_interrupt_handler(Some(Box::new({
            let exited = Rc::clone(&exited);
            let interrupted = interrupted.clone();
            move || exited.get() || interrupted()
        })));
        let context = Context::full(&runtime)?;
        let store = Rc::new(RefCell::new(store));
        let output = Rc::new(RefCell::new((String::new(), String::new())));

        let result = context.with(|ctx| {
            let active = Rc::new(Cell::new(true));
            let check = {
                let active = Rc::clone(&active);
                let exited = Rc::clone(&exited);
                let interrupted = interrupted.clone();
                move |ctx: &Ctx<'_>| {
                    if active.get() && !exited.get() && !interrupted() {
                        Ok(())
                    } else {
                        Err(Exception::throw_message(ctx, "script has stopped"))
                    }
                }
            };
            let emit = {
                let output = Rc::clone(&output);
                let check = check.clone();
                move |ctx: &Ctx<'_>, line: String, log: bool| {
                    check(ctx)?;
                    let mut output = output.borrow_mut();
                    if output.0.len() + output.1.len() + line.len() + 1 > MAX_OUTPUT_BYTES {
                        return Err(Exception::throw_range(
                            ctx,
                            "codemode output exceeds 128 KiB",
                        ));
                    }
                    let buffer = if log { &mut output.1 } else { &mut output.0 };
                    buffer.push_str(&line);
                    buffer.push('\n');
                    Ok(())
                }
            };
            let result = (|| -> rquickjs::Result<()> {
                let globals = ctx.globals();
                let tools = Object::new(ctx.clone())?;
                let calls = Rc::new(Cell::new(0));
                for (name, tool) in &self.tools {
                    let calls = Rc::clone(&calls);
                    let tool = Arc::clone(tool);
                    let cancelled = Arc::clone(cancelled);
                    let check = check.clone();
                    tools.set(
                        name.as_str(),
                        Function::new(ctx.clone(), move |args: Value<'_>| {
                            let ctx = args.ctx();
                            check(ctx)?;
                            if calls.get() >= MAX_CALLS {
                                return Err(Exception::throw_range(ctx, "tool call limit reached"));
                            }
                            calls.set(calls.get() + 1);
                            let args = ctx
                                .json_stringify(&args)?
                                .map(|text| text.to_string())
                                .transpose()?
                                .filter(|text| text.starts_with('{'))
                                .ok_or_else(|| {
                                    Exception::throw_type(ctx, "expected a tool argument object")
                                })?;
                            check(ctx)?;
                            let output = tool
                                .try_lock()
                                .map_err(|_| Exception::throw_message(ctx, "tool is still busy"))?
                                .call_cancellable(&args, &cancelled)
                                .map_err(|e| Exception::throw_message(ctx, &e.to_string()))?;
                            match output {
                                FunctionOutput::Text(text) => Ok(text),
                                FunctionOutput::Parts(_) => {
                                    Err(Exception::throw_type(ctx, "expected text output"))
                                }
                            }
                        })?,
                    )?;
                }
                globals.set("tools", tools)?;

                let text = {
                    let emit = emit.clone();
                    Function::new(ctx.clone(), move |value: Value<'_>| {
                        emit(value.ctx(), display(&value)?, false)
                    })?
                };
                globals.set("text", text)?;
                let console = Object::new(ctx.clone())?;
                console.set(
                    "log",
                    Function::new(ctx.clone(), {
                        let emit = emit.clone();
                        move |ctx: Ctx<'_>, Rest(values): Rest<Value<'_>>| {
                            let mut line = String::new();
                            for (i, value) in values.iter().enumerate() {
                                let text = display(value)?;
                                if line.len() + text.len() + 1 > MAX_OUTPUT_BYTES {
                                    return Err(Exception::throw_range(
                                        &ctx,
                                        "codemode output exceeds 128 KiB",
                                    ));
                                }
                                if i != 0 {
                                    line.push(' ');
                                }
                                line.push_str(&text);
                            }
                            emit(&ctx, line, true)
                        }
                    })?,
                )?;
                globals.set("console", console)?;

                globals.set(
                    "exit",
                    Function::new(ctx.clone(), {
                        let exited = Rc::clone(&exited);
                        let check = check.clone();
                        move |ctx: Ctx<'_>| -> rquickjs::Result<()> {
                            check(&ctx)?;
                            let signal = Exception::from_message(ctx.clone(), "exit")?;
                            unsafe {
                                qjs::JS_SetUncatchableError(
                                    ctx.as_raw().as_ptr(),
                                    signal.as_value().as_raw(),
                                )
                            };
                            exited.set(true);
                            Err(signal.throw())
                        }
                    })?,
                )?;

                globals.set(
                    "store",
                    Function::new(ctx.clone(), {
                        let store = Rc::clone(&store);
                        let check = check.clone();
                        move |key: String, value: Value<'_>| {
                            let ctx = value.ctx();
                            check(ctx)?;
                            if value.is_undefined() {
                                store.borrow_mut().remove(&key);
                                return Ok(());
                            }
                            let json = ctx
                                .json_stringify(&value)?
                                .ok_or_else(|| Exception::throw_type(ctx, "expected a JSON value"))?
                                .to_string()?;
                            check(ctx)?;
                            if json.len() > MAX_VALUE_BYTES {
                                return Err(Exception::throw_range(
                                    ctx,
                                    "stored value exceeds 256 KiB",
                                ));
                            }
                            let mut store = store.borrow_mut();
                            let bytes: usize = store.iter().map(|(k, v)| k.len() + v.len()).sum();
                            let previous = store.get(&key).map_or(0, |v| key.len() + v.len());
                            if bytes - previous + key.len() + json.len() > MAX_STORE_BYTES {
                                return Err(Exception::throw_range(
                                    ctx,
                                    "codemode store exceeds 1 MiB",
                                ));
                            }
                            store.insert(key, json);
                            Ok(())
                        }
                    })?,
                )?;
                let read = Function::new(ctx.clone(), {
                    let store = Rc::clone(&store);
                    move |key: String| store.borrow().get(&key).cloned()
                })?;
                let load: Function = ctx.eval(
                    "(read, parse = JSON.parse) => key => { const json = read(key); return json === undefined ? undefined : parse(json); }",
                )?;
                globals.set("load", load.call::<_, Function>((read,))?)?;

                let constructor: Constructor = globals.get("Function")?;
                let script: Function = constructor.construct((args.code,))?;
                let value: Value = script.call(())?;
                if value.is_promise() {
                    return Err(Exception::throw_type(&ctx, "return a value, not a Promise"));
                }
                if !value.is_undefined() {
                    emit(&ctx, display(&value)?, false)?;
                }
                Ok(())
            })();
            active.set(false);
            if exited.get() {
                Ok(())
            } else {
                result.catch(&ctx).map_err(|e| e.to_string())
            }
        });

        anyhow::ensure!(!interrupted(), "codemode interrupted or timed out");
        let (mut text, log) = output.take();
        if !log.is_empty() {
            text.push_str("<console_output>\n");
            text.push_str(&log);
            text.push_str("</console_output>\n");
        }
        let store = match result {
            Ok(()) => Some(store.take()),
            Err(error) => {
                text.push_str("Script error: ");
                text.push_str(&error);
                None
            }
        };
        anyhow::ensure!(
            text.len() <= MAX_OUTPUT_BYTES,
            "codemode output exceeds 128 KiB"
        );
        if text.is_empty() {
            text.push_str("No value returned");
        } else if text.ends_with('\n') {
            text.pop();
        }
        Ok((FunctionOutput::Text(text), store))
    }
}

fn display(value: &Value<'_>) -> rquickjs::Result<String> {
    if let Some(text) = value.as_string() {
        return text.to_string();
    }
    match value.ctx().json_stringify(value)? {
        Some(text) => text.to_string(),
        None => Ok("undefined".into()),
    }
}
