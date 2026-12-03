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
    CatchResultExt, CaughtError, Context, Ctx, Exception, Function, Object, Runtime, Value,
    function::{Constructor, Opt, Rest},
    qjs,
};
use serde::Deserialize;

use crate::responses::{FunctionOutput, FunctionOutputPart};

use super::ToolHandle;

const JS_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CALLS: usize = 32;
const MAX_ATTACHMENT_PARTS: usize = 4;
const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const OUTPUT_LIMIT_ERROR: &str = "codemode output exceeds 128 KiB";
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
                 Use try/catch per call to continue after an error, or text(tools.edit(args)) to report progress as edits happen. Tool side effects are not rolled back. \
                 Available tools: {}. Example: return tools.bash({{command: 'pwd'}}).trim(); \
                 text(value) appends text or JSON to the output, as does a non-undefined return value. console.log(...values) records diagnostics. \
                 If available, tools.read_image({{path}}) attaches the image to the output and returns a placeholder (up to {MAX_ATTACHMENT_PARTS} attachments). \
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
        let deadline = Rc::new(Cell::new(Instant::now() + JS_TIMEOUT));
        let interrupted = {
            let deadline = Rc::clone(&deadline);
            let cancelled = Arc::clone(cancelled);
            move || cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline.get()
        };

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
        let attachments = Rc::new(RefCell::new(Vec::new()));
        let completed_calls = Rc::new(Cell::new(0));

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
                        return Err(Exception::throw_range(ctx, OUTPUT_LIMIT_ERROR));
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
                    let completed_calls = Rc::clone(&completed_calls);
                    let tool = Arc::clone(tool);
                    let cancelled = Arc::clone(cancelled);
                    let check = check.clone();
                    let deadline = Rc::clone(&deadline);
                    let attachments = Rc::clone(&attachments);
                    let call = move |ctx: Ctx<'_>, Opt(args): Opt<Value<'_>>| {
                        check(&ctx)?;
                        if calls.get() >= MAX_CALLS {
                            return Err(Exception::throw_range(&ctx, "tool call limit reached"));
                        }
                        calls.set(calls.get() + 1);
                        let argument_error = || {
                            Exception::throw_type(&ctx, "expected a tool argument object")
                        };
                        let args = args.ok_or_else(argument_error)?;
                        let args = args.ctx()
                            .json_stringify(&args)?
                            .map(|text| text.to_string())
                            .transpose()?
                            .filter(|text| text.starts_with('{'))
                            .ok_or_else(argument_error)?;
                        check(&ctx)?;
                        let output = tool
                            .try_lock()
                            .map_err(|_| Exception::throw_message(&ctx, "tool is still busy"))?
                            .call_cancellable(&args, &cancelled);
                        deadline.set(Instant::now() + JS_TIMEOUT);
                        check(&ctx)?;
                        let text = match output.map_err(|e| Exception::throw_message(&ctx, &e.to_string()))? {
                            FunctionOutput::Text(text) => text,
                            FunctionOutput::Parts(parts) => {
                                let mut attachments = attachments.borrow_mut();
                                if attachments.len() + parts.len() > MAX_ATTACHMENT_PARTS {
                                    return Err(Exception::throw_range(&ctx, "attachment limit reached"));
                                }
                                attachments.extend(parts);
                                "[image attached]".into()
                            }
                        };
                        completed_calls.set(completed_calls.get() + 1);
                        Ok(text)
                    };
                    tools.set(name.as_str(), Function::new(ctx.clone(), call)?)?;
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
                                if i != 0 {
                                    line.push(' ');
                                }
                                if line.len() + text.len() + 1 > MAX_OUTPUT_BYTES {
                                    return Err(Exception::throw_range(&ctx, OUTPUT_LIMIT_ERROR));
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
                            // A JS catch block must not let the script continue after exit().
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
                result.catch(&ctx).map_err(|error| {
                    let CaughtError::Exception(error) = error else {
                        return error.to_string();
                    };
                    let mut message = format!("Error: {}", error.message().unwrap_or_default());
                    if let Some(stack) = error.stack() {
                        for frame in stack.lines() {
                            message.push('\n');
                            // QuickJS prepends two lines in the Function constructor.
                            if let Some((prefix, location)) = frame.rsplit_once("<input>:")
                                && let Some((line, column)) = location.split_once(':')
                                && let Ok(line) = line.parse::<usize>()
                                && line > 2
                            {
                                message.push_str(&format!("{prefix}<input>:{}:{column}", line - 2));
                            } else {
                                message.push_str(frame);
                            }
                        }
                    }
                    message
                })
            }
        });

        anyhow::ensure!(!cancelled.load(Ordering::Relaxed), "codemode interrupted");
        let (mut text, log) = output.take();
        let output_bytes = text.len() + log.len();
        if !log.is_empty() {
            text.push_str("<console_output>\n");
            text.push_str(&log);
            text.push_str("</console_output>\n");
        }
        let store = if let Err(error) = result {
            let prefix = "Script error: ";
            let error_output_bytes = output_bytes + prefix.len() + error.len();
            anyhow::ensure!(error_output_bytes <= MAX_OUTPUT_BYTES, OUTPUT_LIMIT_ERROR);
            text.push_str(prefix);
            text.push_str(&error);

            let completed = completed_calls.get();
            if completed > 0 {
                let note = format!(
                    "\nCompleted tool calls: {completed}. Tool side effects were not rolled back."
                );
                if error_output_bytes + note.len() <= MAX_OUTPUT_BYTES {
                    text.push_str(&note);
                }
            }
            None
        } else {
            Some(store.take())
        };
        if text.is_empty() {
            text.push_str("No value returned");
        } else if text.ends_with('\n') {
            text.pop();
        }
        let mut parts = attachments.take();
        let output = if parts.is_empty() {
            FunctionOutput::Text(text)
        } else {
            parts.insert(0, FunctionOutputPart::InputText { text });
            FunctionOutput::Parts(parts)
        };
        Ok((output, store))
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use base64::{Engine, engine::general_purpose::STANDARD};

    use super::*;
    use crate::tool::ReadImage;

    fn run(
        mode: &CodeMode,
        code: &str,
        store: CodeModeStore,
    ) -> (FunctionOutput, Option<CodeModeStore>) {
        mode.run(
            &serde_json::json!({"code": code}).to_string(),
            &Arc::new(AtomicBool::new(false)),
            store,
        )
        .unwrap()
    }

    fn image_mode() -> CodeMode {
        let tool: ToolHandle = Arc::new(Mutex::new(Box::new(ReadImage)));
        CodeMode {
            tools: HashMap::from([("read_image".into(), tool)]),
        }
    }

    #[test]
    fn exit_preserves_output_and_store() {
        let mode = CodeMode {
            tools: HashMap::new(),
        };
        let (output, store) = run(
            &mode,
            "text('before'); store('value', 1); try { exit(); } catch {} text('after');",
            CodeModeStore::new(),
        );
        assert_eq!(output.display_text(), "before");
        assert_eq!(store.unwrap()["value"], "1");
    }

    #[test]
    fn store_persists_only_on_success() {
        let mode = CodeMode {
            tools: HashMap::new(),
        };
        let (_, store) = run(&mode, "store('value', {count: 1});", CodeModeStore::new());
        let store = store.unwrap();

        let (output, updated) = run(
            &mode,
            "store('value', {count: 2}); throw new Error('rollback');",
            store.clone(),
        );
        assert!(output.display_text().contains("rollback"));
        assert!(updated.is_none());

        let (output, _) = run(&mode, "return load('value').count;", store);
        assert_eq!(output.display_text(), "1");
    }

    #[test]
    fn console_wrapper_does_not_count_toward_shared_output_limit() {
        let mode = CodeMode {
            tools: HashMap::new(),
        };
        let len = MAX_OUTPUT_BYTES - 3;
        let code = format!(
            "text('x'); console.log('y'.repeat({len})); \
             try {{ text('overflow'); }} catch (e) {{ store('overflow', e instanceof RangeError); }}"
        );
        let (output, store) = run(&mode, &code, CodeModeStore::new());
        assert_eq!(
            output.display_text(),
            format!(
                "x\n<console_output>\n{}\n</console_output>",
                "y".repeat(len)
            )
        );
        assert_eq!(store.unwrap()["overflow"], "true");
    }

    #[test]
    fn missing_tool_args_report_the_script_line() {
        let (output, store) = run(
            &image_mode(),
            "text('first line');\ntools.read_image();",
            CodeModeStore::new(),
        );
        let text = output.display_text();
        assert!(text.contains("expected a tool argument object"), "{text}");
        assert!(text.contains("<input>:2:"), "{text}");
        assert!(store.is_none());
    }

    #[test]
    fn read_image_returns_text_first_and_caps_attachments() {
        let gif = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pixel.gif");
        std::fs::write(&path, STANDARD.decode(gif).unwrap()).unwrap();

        let args = serde_json::json!({"path": path});
        let code = format!(
            "for (let i = 0; i <= {MAX_ATTACHMENT_PARTS}; i++) text(tools.read_image({args}));"
        );
        let (output, store) = run(&image_mode(), &code, CodeModeStore::new());
        assert!(store.is_none());
        let FunctionOutput::Parts(parts) = output else {
            panic!("expected multipart output");
        };
        assert_eq!(parts.len(), MAX_ATTACHMENT_PARTS + 1);
        let FunctionOutputPart::InputText { text } = &parts[0] else {
            panic!("expected text before attachments");
        };
        assert!(text.starts_with(&"[image attached]\n".repeat(MAX_ATTACHMENT_PARTS)));
        assert!(text.contains("attachment limit reached"));
        let expected_url = format!("data:image/gif;base64,{gif}");
        for part in &parts[1..] {
            assert!(
                matches!(part, FunctionOutputPart::InputImage { image_url, .. } if image_url == &expected_url)
            );
        }
    }
}
