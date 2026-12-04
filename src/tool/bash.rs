use std::{
    fs,
    io::{Read, Seek},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use serde::Deserialize;

use crate::responses::FunctionOutput;

use super::Tool;

#[derive(Deserialize)]
struct BashToolArgs {
    command: String,
    cwd: Option<String>,
    timeout: Option<u64>,
    #[serde(default)]
    full_output: bool,
}

pub struct BashTool {
    stdout_last_n_lines: usize,
    stderr_last_n_lines: usize,
}

impl BashTool {
    pub fn new(stdout_n: usize, stderr_n: usize) -> Self {
        Self {
            stdout_last_n_lines: stdout_n,
            stderr_last_n_lines: stderr_n,
        }
    }
}

impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn json(&self) -> serde_json::Value {
        serde_json::json! {
            {
                "type": "function",
                "strict": false,
                "name": "bash",
                "description": "Run a shell command via `bash -c ...`. Returns combined stdout+stderr plus exit code. If the output is too long, it will save full output to temp file and leave a mark `|Omitted N lines(s)|` in the result, use `read` tool to read it if you need to.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "shell command to run"
                        },
                        "cwd": {
                            "type": "string",
                            "description": "Working directory to run the command in. Omitted or empty uses the current directory"
                        },
                        "full_output": {
                            "type": "boolean",
                            "description": "Return output without line truncation up to 64 KiB of stdout and stderr combined; above that, return the full output file path instead. Defaults to false."
                        },
                        "timeout": {
                            "type": "integer",
                            "description": "Timeout in seconds in range 1..360. Defaults to 120. Command is killed when it exceeds the timeout"
                        }
                    },
                    "required": ["command"]
                }
            }
        }
    }

    fn call(&mut self, args: &str) -> anyhow::Result<FunctionOutput> {
        self.call_cancellable(args, &AtomicBool::new(false))
    }

    fn call_cancellable(
        &mut self,
        args: &str,
        cancelled: &AtomicBool,
    ) -> anyhow::Result<FunctionOutput> {
        let args: BashToolArgs = serde_json::from_str(args)?;
        let timeout = args.timeout.unwrap_or(120);
        if !(1..=360).contains(&timeout) {
            anyhow::bail!("timeout must be in range 1..360, got {timeout}");
        }
        let mut cmd = Command::new("timeout");
        cmd.arg("-s").arg("KILL");
        cmd.arg(format!("{timeout}s"));
        cmd.arg("bash").arg("-c").arg(&args.command);
        if let Some(cwd) = args.cwd.filter(|cwd| !cwd.is_empty()) {
            cmd.current_dir(cwd);
        }
        let mut stdout_file = tempfile::tempfile()?;
        let mut stderr_file = tempfile::tempfile()?;
        cmd.stdin(Stdio::null())
            .stdout(stdout_file.try_clone()?)
            .stderr(stderr_file.try_clone()?)
            .process_group(0);
        if cancelled.load(Ordering::Relaxed) {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
        }
        let mut child = cmd.spawn()?;
        let status = loop {
            if cancelled.load(Ordering::Relaxed) {
                let killed = Command::new("kill")
                    .args(["-KILL", "--", &format!("-{}", child.id())])
                    .status();
                let _ = child.kill();
                let _ = child.wait();
                anyhow::ensure!(killed?.success(), "failed to kill command process group");
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
            }
            if let Some(status) = child.try_wait()? {
                break status;
            }
            thread::sleep(Duration::from_millis(10));
        };
        stdout_file.rewind()?;
        stderr_file.rewind()?;
        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();
        stdout_file.read_to_end(&mut stdout_bytes)?;
        stderr_file.read_to_end(&mut stderr_bytes)?;
        let mut stdout = String::from_utf8_lossy(&stdout_bytes);
        let mut stderr = String::from_utf8_lossy(&stderr_bytes);
        let exit = match status.signal() {
            Some(signal) => format!("Killed by signal: {signal}"),
            None => format!("Exit code: {}", status.code().unwrap_or(-1)),
        };

        let should_cut_stdout =
            !args.full_output && stdout.lines().count() > self.stdout_last_n_lines;
        let should_cut_stderr =
            !args.full_output && stderr.lines().count() > self.stderr_last_n_lines;
        let file_only = args.full_output && stdout.len() + stderr.len() > 64 * 1024;

        let combined = if should_cut_stdout || should_cut_stderr || file_only {
            let temp_file_path = tempfile::NamedTempFile::new()?.into_temp_path().keep()?;
            fs::write(
                &temp_file_path,
                [stdout.as_ref(), stderr.as_ref()].join("\n"),
            )?;

            if file_only {
                return Ok(FunctionOutput::Text(format_output(
                    Some(&temp_file_path),
                    &exit,
                    "Output exceeds 64 KiB; read the file for full output.",
                    "",
                )));
            }

            if should_cut_stdout {
                stdout = format_cut(&stdout, self.stdout_last_n_lines).into();
            }

            if should_cut_stderr {
                stderr = format_cut(&stderr, self.stderr_last_n_lines).into();
            }

            format_output(Some(&temp_file_path), &exit, &stdout, &stderr)
        } else {
            format_output(None, &exit, &stdout, &stderr)
        };

        Ok(FunctionOutput::Text(combined))
    }
}

fn format_output(path: Option<&Path>, exit: &str, stdout: &str, stderr: &str) -> String {
    let header = match path {
        Some(path) => format!("Full output file path: {}\n{exit}", path.display()),
        None => exit.to_owned(),
    };
    if stdout.is_empty() && stderr.is_empty() {
        header
    } else if stdout.is_empty() {
        format!("{}\n{}", header, stderr)
    } else if stderr.is_empty() {
        format!("{}\n{}", header, stdout)
    } else {
        format!("{}\nSTDOUT:\n{}\nSTDERR:\n{}", header, stdout, stderr)
    }
}

fn format_cut(s: &str, cut: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let n = lines.len() - cut;
    let s = lines[lines.len() - cut..].join("\n");
    let line_str = if n == 1 {
        "1 line".to_string()
    } else {
        format!("{n} lines")
    };
    format!("|Omitted {line_str}|\n...\n{s}")
}
