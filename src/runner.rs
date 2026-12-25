use crate::config::AgentSpec;
use anyhow::{Context, Result};
use futures::future::join_all;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub cwd: Option<PathBuf>,
    pub timeout: Duration,
    pub model: Option<String>,
    pub agent_id: Option<String>,
    pub effort: Option<String>,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            cwd: None,
            timeout: Duration::from_secs(300),
            model: None,
            agent_id: None,
            effort: None,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum StreamEvent {
    StdoutLine { agent: String, line: String },
    StdoutDelta { agent: String, delta: String },
    StderrLine { agent: String, line: String },
    Finished(RunResult),
}

#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub agent: String,
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u128,
    pub timed_out: bool,
}

/// Run a single agent non-interactively, streaming lines if `tx` is provided.
pub async fn run_agent(
    agent_name: &str,
    spec: &AgentSpec,
    prompt: &str,
    opts: &RunOptions,
    tx: Option<UnboundedSender<StreamEvent>>,
) -> Result<RunResult> {
    let start = Instant::now();
    let (argv, stdin_payload) = spec.build_run_invocation_with_selection(
        prompt,
        opts.model.as_deref(),
        opts.agent_id.as_deref(),
        opts.effort.as_deref(),
        &opts.extra_args,
    );

    let mut cmd = Command::new(&spec.command);
    cmd.args(&argv)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    if let Some(dir) = opts.cwd.as_ref().or(spec.workdir.as_ref()) {
        cmd.current_dir(dir);
    }

    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    for (k, v) in &opts.env {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn agent '{agent_name}' (`{}`)", spec.command))?;

    if let Some(payload) = stdin_payload
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(payload.as_bytes()).await?;
        if !payload.ends_with('\n') {
            stdin.write_all(b"\n").await?;
        }
        stdin.shutdown().await?;
    }

    let stdout_pipe = child.stdout.take().context("missing stdout pipe")?;
    let stderr_pipe = child.stderr.take().context("missing stderr pipe")?;

    let agent_out = agent_name.to_string();
    let tx_out = tx.clone();
    let out_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout_pipe).lines();
        let mut buf = String::new();
        while let Ok(Some(line)) = reader.next_line().await {
            if let Some(sender) = &tx_out {
                let _ = sender.send(StreamEvent::StdoutLine {
                    agent: agent_out.clone(),
                    line: line.clone(),
                });
            }
            buf.push_str(&line);
            buf.push('\n');
        }
        buf
    });

    let agent_err = agent_name.to_string();
    let tx_err = tx.clone();
    let err_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr_pipe).lines();
        let mut buf = String::new();
        while let Ok(Some(line)) = reader.next_line().await {
            if let Some(sender) = &tx_err {
                let _ = sender.send(StreamEvent::StderrLine {
                    agent: agent_err.clone(),
                    line: line.clone(),
                });
            }
            buf.push_str(&line);
            buf.push('\n');
        }
        buf
    });

    let (status_res, timed_out) = match tokio::time::timeout(opts.timeout, child.wait()).await {
        Ok(res) => (Some(res?), false),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            (None, true)
        }
    };

    let stdout = out_task.await.unwrap_or_default();
    let stderr = err_task.await.unwrap_or_default();
    let exit_code = if timed_out {
        124
    } else {
        status_res.and_then(|s| s.code()).unwrap_or(1)
    };

    let result = RunResult {
        agent: agent_name.to_string(),
        command: spec.command.clone(),
        exit_code,
        stdout,
        stderr,
        duration_ms: start.elapsed().as_millis(),
        timed_out,
    };

    if let Some(sender) = tx {
        let _ = sender.send(StreamEvent::Finished(result.clone()));
    }

    Ok(result)
}

/// Run the same prompt across multiple agents concurrently.
pub async fn fanout_run(
    targets: Vec<(String, AgentSpec)>,
    prompt: &str,
    opts: &RunOptions,
    tx: Option<UnboundedSender<StreamEvent>>,
) -> Vec<Result<RunResult>> {
    let futs = targets.into_iter().map(|(name, spec)| {
        let tx_clone = tx.clone();
        async move { run_agent(&name, &spec, prompt, opts, tx_clone).await }
    });
    join_all(futs).await
}

/// Execute an agent interactively with inherited TTY/stdio.
pub fn exec_interactive(
    agent_name: &str,
    spec: &AgentSpec,
    cwd: Option<&PathBuf>,
    extra_args: &[String],
) -> Result<i32> {
    let argv = spec.build_exec_invocation(extra_args);
    let mut cmd = std::process::Command::new(&spec.command);
    cmd.args(&argv)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    if let Some(dir) = cwd.or(spec.workdir.as_ref()) {
        cmd.current_dir(dir);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    let status = cmd
        .status()
        .with_context(|| format!("failed to start interactive session for '{agent_name}'"))?;
    Ok(status.code().unwrap_or(1))
}
