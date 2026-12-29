//! `ask` 工具的后端：内核里的任务调用 `ask`，问题经节点链路送到这里回答。
//!
//! 设置环境变量 `AK_LLM_CMD` 后，每个问题都会作为 stdin 交给这条 shell 命令，
//! 命令的 stdout 就是答案（可以接任何模型 CLI 或本地推理服务）。
//! 未设置时返回一个确定性的模拟答案，方便开发和测试。
//!
//! 原生的模型提供方（Anthropic / OpenAI 兼容）、多轮对话和 Agent 循环见 `model.rs` 和 `harness.rs`；
//! 没有配置 `ak-model` ConfigMap 时它们回落到这里的命令或模拟答案。
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(90);
const MAX_ANSWER: usize = 3500;

pub fn answer(node: &str, task: u64, prompt: &str) -> String {
    match std::env::var("AK_LLM_CMD") {
        Ok(cmd) if !cmd.trim().is_empty() => run_cmd(&cmd, node, task, prompt),
        _ => format!("[mock-llm] {prompt}"),
    }
}

fn run_cmd(cmd: &str, node: &str, task: u64, prompt: &str) -> String {
    run_cmd_timeout(cmd, node, task, prompt, TIMEOUT)
}

/// 跑一次命令：问题从 stdin 进去，stdout 是回答（最多 [`MAX_ANSWER`] 字节）；出错时以 `[llm error] ` 开头。
pub fn run_cmd_timeout(
    cmd: &str,
    node: &str,
    task: u64,
    prompt: &str,
    timeout: Duration,
) -> String {
    run_cmd_env(cmd, node, task, prompt, timeout, &[], MAX_ANSWER)
}

/// 同上，多给几个环境变量（Agent 循环里给命令工具定义和完整的请求），回答最多 `max` 字节
pub fn run_cmd_env(
    cmd: &str,
    node: &str,
    task: u64,
    prompt: &str,
    timeout: Duration,
    env: &[(String, String)],
    max: usize,
) -> String {
    let child = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .env("AK_NODE", node)
        .env("AK_TASK", task.to_string())
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return format!("[llm error] {e}"),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(prompt.as_bytes());
    }
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                return "[llm error] timeout".into();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return format!("[llm error] {e}"),
        }
    }
    let mut out = String::new();
    if let Some(mut so) = child.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    let mut out = out.trim_end().to_string();
    if out.len() > max {
        let mut cut = max;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    out
}
