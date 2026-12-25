use crate::config::AgentSpec;
use crate::runner::{RunResult, StreamEvent};
use anyhow::{Context, Result, bail};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc::UnboundedSender;

/// Persistent warm `agy --input-format stream-json --output-format stream-json` worker.
/// Eliminates the ~8-10s Go/language-server cold-start penalty on every turn.
pub struct WarmAgy {
    pub provider: String,
    pub command: String,
    pub model: Option<String>,
    pub agent_id: Option<String>,
    pub turns_sent: usize,
    child: Child,
    stdin: ChildStdin,
    stdout_lines: Lines<BufReader<ChildStdout>>,
}

impl WarmAgy {
    pub fn matches(&self, provider: &str, model: Option<&str>, agent_id: Option<&str>) -> bool {
        self.provider == provider
            && self.model.as_deref() == model
            && self.agent_id.as_deref() == agent_id
    }

    pub fn spawn(
        provider: &str,
        spec: &AgentSpec,
        model: Option<&str>,
        agent_id: Option<&str>,
    ) -> Result<Self> {
        let mut cmd = Command::new(&spec.command);
        cmd.args(&spec.args)
            .args(["--input-format", "stream-json", "--output-format", "stream-json"]);

        if let Some(m) = model {
            cmd.args(["--model", m]);
        }
        if let Some(aid) = agent_id {
            cmd.args(["--agent", aid]);
        }
        if let Some(dir) = &spec.workdir {
            cmd.current_dir(dir);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn warm agy session (`{}`)", spec.command))?;
        let stdin = child.stdin.take().context("missing stdin pipe on warm agy")?;
        let stdout = child
            .stdout
            .take()
            .context("missing stdout pipe on warm agy")?;

        Ok(Self {
            provider: provider.to_string(),
            command: spec.command.clone(),
            model: model.map(|s| s.to_string()),
            agent_id: agent_id.map(|s| s.to_string()),
            turns_sent: 0,
            child,
            stdin,
            stdout_lines: BufReader::new(stdout).lines(),
        })
    }

    /// Returns true if the underlying process has exited.
    pub fn is_dead(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)) | Err(_))
    }

    /// Send a single prompt turn and stream `text_delta` chunks until `result` arrives.
    pub async fn send_turn(
        &mut self,
        prompt: &str,
        timeout: Duration,
        tx: UnboundedSender<StreamEvent>,
    ) -> Result<RunResult> {
        let start = Instant::now();
        let payload = serde_json::json!({
            "event": "user",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": prompt }]
            }
        });
        let mut line = serde_json::to_string(&payload)?;
        line.push('\n');

        self.stdin
            .write_all(line.as_bytes())
            .await
            .context("failed to write prompt to warm agy stdin")?;
        self.stdin.flush().await?;

        let mut full_text = String::new();
        let mut err_text = String::new();
        let mut exit_code = 0i32;

        let read_res = tokio::time::timeout(timeout, async {
            while let Some(raw_line) = self.stdout_lines.next_line().await? {
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_line) else {
                    continue;
                };
                match val.get("event").and_then(|v| v.as_str()) {
                    Some("step_update") => {
                        if let Some(su) = val.get("step_update")
                            && su.get("step_type").and_then(|v| v.as_str()) == Some("agent_response")
                            && let Some(delta) = su.get("text_delta").and_then(|v| v.as_str())
                        {
                            full_text.push_str(delta);
                            let _ = tx.send(StreamEvent::StdoutDelta {
                                agent: self.provider.clone(),
                                delta: delta.to_string(),
                            });
                        }
                    }
                    Some("result") => {
                        if let Some(r) = val.get("result") {
                            let status = r.get("status").and_then(|v| v.as_str()).unwrap_or("SUCCESS");
                            if status != "SUCCESS" {
                                exit_code = 1;
                                if let Some(msg) = r.get("error").and_then(|v| v.as_str()) {
                                    err_text.push_str(msg);
                                    let _ = tx.send(StreamEvent::StderrLine {
                                        agent: self.provider.clone(),
                                        line: msg.to_string(),
                                    });
                                }
                            }
                            if full_text.is_empty()
                                && let Some(resp) = r.get("response").and_then(|v| v.as_str())
                                && !resp.is_empty()
                            {
                                full_text.push_str(resp);
                                let _ = tx.send(StreamEvent::StdoutDelta {
                                    agent: self.provider.clone(),
                                    delta: resp.to_string(),
                                });
                            }
                        }
                        self.turns_sent += 1;
                        return Ok::<bool, anyhow::Error>(false);
                    }
                    _ => {}
                }
            }
            bail!("warm agy stream closed unexpectedly")
        })
        .await;

        let timed_out = match read_res {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                exit_code = 124;
                true
            }
        };

        let result = RunResult {
            agent: self.provider.clone(),
            command: self.command.clone(),
            exit_code,
            stdout: full_text,
            stderr: err_text,
            duration_ms: start.elapsed().as_millis(),
            timed_out,
        };
        let _ = tx.send(StreamEvent::Finished(result.clone()));
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn builds_valid_user_ndjson_event() {
        let payload = serde_json::json!({
            "event": "user",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": "hi" }]
            }
        });
        assert_eq!(payload["event"], "user");
        assert_eq!(payload["message"]["content"][0]["text"], "hi");
    }
}
