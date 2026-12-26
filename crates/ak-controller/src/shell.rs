//! Pod 里的交互式 shell：`kubectl exec -it POD -- sh`（`bash`、`ash`、`zsh`、`aksh` 也行）。
//!
//! Agent 的 Pod 里没有 /bin/sh，跑的是 AgentScript，所以这里在控制面上给每个会话做一个 shell：
//! 终端（`pty.rs`）负责按键、行编辑、历史和 Tab 补全，回车后的一行：
//!
//! - 是内置命令（`help`、`ls`、`cat`、`echo … > 文件`、`rm`、`cd`、`pwd`、`env`、`hostname`、`whoami`、
//!   `uname`、`history`、`clear`、`exit`）就按命令处理，读写文件的那些翻译成 AgentScript 的文件工具；
//! - 否则整行当作一段 AgentScript，在目标 Pod 的节点上起一个伴随 Pod 跑（和 `kubectl exec` 一样：同样的
//!   ServiceAccount、环境变量、能力和卷），输出实时写到终端；跑着的时候终端的输入交给它的 `stdin@` / `key@`，
//!   它可以用 `tty!` 切原始模式、用 `tty@` 读终端大小；Ctrl-C 停掉它回到提示符。
//!
//! 不带 `-t`、stdin 是管道时（`kubectl exec -i POD -- sh < script`），每一行是一条命令，没有提示符和回显。
use crate::exec::{chan, finish_code, frame, start, Frames, ShortReads};
use crate::pty::{Ev, Pty};
use crate::Shared;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

/// 当作 shell 处理的命令名。
pub const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "ash",
    "zsh",
    "dash",
    "aksh",
    "/bin/sh",
    "/bin/bash",
    "/bin/ash",
    "/bin/zsh",
];

/// 空闲多久没输入就关掉会话。
const IDLE: Duration = Duration::from_secs(1800);

const BUILTINS: &[&str] = &[
    "help", "exit", "logout", "clear", "history", "cd", "pwd", "ls", "cat", "echo", "rm", "env",
    "hostname", "whoami", "uname",
];

/// Tab 补全的词：内置命令、AgentScript 的工具和常用的词。
fn words() -> Vec<String> {
    let tools = [
        "node", "clock", "kv!", "kv@", "ask", "notify", "env@", "call", "api", "http", "tcp",
        "udp", "file@", "file!", "file-", "files", "stdin@", "key@", "tty!", "tty@",
    ];
    let core = [
        "emit", "dup", "drop", "swap", "over", "rot", "cat", "len", "num", "if", "then", "else",
        "times", "loop",
    ];
    BUILTINS
        .iter()
        .chain(tools.iter())
        .chain(core.iter())
        .map(|s| s.to_string())
        .collect()
}

/// 会话的状态。
struct Sh {
    ns: String,
    pod: String,
    cwd: String,
    tty: bool,
    /// 上一条命令成功了吗（提示符的颜色）
    last_ok: bool,
    /// 正在跑的伴随 Pod 和已经送到终端的输出长度
    running: Option<(u64, usize)>,
    /// 还没执行的命令（第二项：提前敲的，执行时在提示符后面再显示一次，和 readline 一样）
    queue: Vec<(String, bool)>,
    /// exit 的退出码
    exit: Option<i64>,
}

/// AgentScript 的字符串字面量：带 `"` 或换行的不行。
fn lit(s: &str) -> Result<String, String> {
    if s.contains('"') || s.contains('\n') {
        return Err(format!("{s}: quotes and newlines are not supported here"));
    }
    Ok(format!("\"{s}\""))
}

/// 相对 cwd 的路径 → 绝对路径（处理 `.` 和 `..`）。
fn resolve(cwd: &str, p: &str) -> String {
    let full = if p.starts_with('/') {
        p.to_string()
    } else {
        format!("{cwd}/{p}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for c in full.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("/{}", parts.join("/"))
}

/// 一条命令要做的事。
#[derive(Debug)]
enum Cmd {
    /// 直接写到终端的文字
    Print(String),
    /// 跑一段 AgentScript
    Run(String),
    Clear,
    Exit(i64),
    Nothing,
}

impl Sh {
    fn prompt(&self) -> String {
        if !self.tty {
            return String::new();
        }
        let mark = if self.last_ok { "32" } else { "31" };
        format!(
            "\x1b[1;{mark}m{}\x1b[0m:\x1b[1;34m{}\x1b[0m$ ",
            self.pod, self.cwd
        )
    }

    /// 一行命令 → 要做什么。
    fn parse(&mut self, st: &Shared, line: &str, history: &[String]) -> Result<Cmd, String> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return Ok(Cmd::Nothing);
        }
        let mut it = line.split_whitespace();
        let first = it.next().unwrap_or("");
        let args: Vec<&str> = it.collect();
        let path = |p: &str| resolve(&self.cwd, p);
        Ok(match first {
            "help" => Cmd::Print(HELP.into()),
            "exit" | "logout" => Cmd::Exit(args.first().and_then(|a| a.parse().ok()).unwrap_or(0)),
            "clear" => Cmd::Clear,
            "history" => Cmd::Print(
                history
                    .iter()
                    .enumerate()
                    .map(|(i, h)| format!("{:>5}  {h}\n", i + 1))
                    .collect(),
            ),
            "pwd" => Cmd::Print(format!("{}\n", self.cwd)),
            "cd" => {
                self.cwd = path(args.first().copied().unwrap_or("/"));
                Cmd::Nothing
            }
            "ls" => {
                let dir = path(args.first().copied().unwrap_or("."));
                // 根目录下面只有卷的挂载点
                let mounts: Vec<String> = {
                    let s = st.lock().unwrap();
                    s.find_pod(&self.ns, &self.pod)
                        .and_then(|id| s.tasks.get(&id))
                        .map(|t| t.spec.mounts.iter().map(|m| m.path.clone()).collect())
                        .unwrap_or_default()
                };
                if !mounts
                    .iter()
                    .any(|m| dir == *m || dir.starts_with(&format!("{m}/")))
                {
                    let pre = if dir == "/" {
                        "/".to_string()
                    } else {
                        format!("{dir}/")
                    };
                    let mut below: Vec<String> = mounts
                        .iter()
                        .filter_map(|m| m.strip_prefix(&pre))
                        .map(|r| r.split('/').next().unwrap_or(r).to_string() + "/")
                        .collect();
                    below.sort();
                    below.dedup();
                    if below.is_empty() {
                        return Err(format!("ls: {dir}: no volume is mounted here"));
                    }
                    return Ok(Cmd::Print(below.join("\n") + "\n"));
                }
                Cmd::Run(format!("{} files emit", lit(&dir)?))
            }
            "cat" => {
                if args.is_empty() {
                    return Err("cat: missing file name".into());
                }
                let mut src = String::new();
                for a in &args {
                    src.push_str(&format!("{} file@ emit ", lit(&path(a))?));
                }
                Cmd::Run(src)
            }
            "rm" => {
                if args.is_empty() {
                    return Err("rm: missing file name".into());
                }
                let mut src = String::new();
                for a in &args {
                    src.push_str(&format!("{} file- ", lit(&path(a))?));
                }
                Cmd::Run(src)
            }
            "echo" => {
                // echo 文字 [> 文件 | >> 文件]
                let rest = line[4..].trim_start();
                let (text, redir) = match rest.find(">>") {
                    Some(i) => (&rest[..i], Some((true, rest[i + 2..].trim()))),
                    None => match rest.find('>') {
                        Some(i) => (&rest[..i], Some((false, rest[i + 1..].trim()))),
                        None => (rest, None),
                    },
                };
                let text = format!("{}\n", text.trim_end());
                match redir {
                    None => Cmd::Print(text),
                    Some((_, "")) => return Err("echo: missing file after >".into()),
                    Some((append, f)) => {
                        let f = lit(&path(f))?;
                        let body = lit(text.trim_end_matches('\n'))?;
                        if append {
                            Cmd::Run(format!("{f} {f} file@ {body} cat \"\n\" cat file!"))
                        } else {
                            Cmd::Run(format!("{f} {body} \"\n\" cat file!"))
                        }
                    }
                }
            }
            "env" => {
                let s = st.lock().unwrap();
                let t = s
                    .find_pod(&self.ns, &self.pod)
                    .and_then(|id| s.tasks.get(&id))
                    .ok_or("pod is gone")?;
                let mut out = format!("POD_NAME={}\nPOD_NAMESPACE={}\n", self.pod, self.ns);
                if let Ok(vars) = crate::k8s::resolve_env(&s, &self.ns, &t.spec.env) {
                    for (k, v) in vars {
                        out.push_str(&format!("{k}={v}\n"));
                    }
                }
                Cmd::Print(out)
            }
            "hostname" => Cmd::Print(format!("{}\n", self.pod)),
            "whoami" => {
                let s = st.lock().unwrap();
                let sa = s
                    .find_pod(&self.ns, &self.pod)
                    .and_then(|id| s.tasks.get(&id))
                    .and_then(|t| t.spec.service_account.clone())
                    .unwrap_or_else(|| "default".into());
                Cmd::Print(format!("system:serviceaccount:{}:{sa}\n", self.ns))
            }
            "uname" => {
                let s = st.lock().unwrap();
                let node = s
                    .find_pod(&self.ns, &self.pod)
                    .and_then(|id| s.tasks.get(&id))
                    .and_then(|t| t.node.clone())
                    .unwrap_or_default();
                let kind = s
                    .nodes
                    .get(&node)
                    .map(|n| format!("virt={} {}", n.virt, n.version))
                    .unwrap_or_default();
                Cmd::Print(if args.first() == Some(&"-a") {
                    format!("AgentKernel {node} {kind} x86_64 AgentScript\n")
                } else {
                    "AgentKernel\n".into()
                })
            }
            // 其余的整行是 AgentScript
            _ => Cmd::Run(line.to_string()),
        })
    }
}

const HELP: &str = "\
This is the agent-kernel shell. Lines that are not built-in commands run as AgentScript
in this pod (same ServiceAccount, env, capabilities and volumes), for example:
  \"hello\" emit          node emit          \"GREETING\" env@ emit
Built-in commands:
  ls [dir]   cat FILE…   echo TEXT [> FILE | >> FILE]   rm FILE…   cd [dir]   pwd
  env   hostname   whoami   uname [-a]   history   clear   help   exit [code]
Keys: arrows and Home/End edit the line, Up/Down walk the history, Tab completes,
Ctrl-C stops the running command, Ctrl-D on an empty line exits.
";

/// 跑一个 shell 会话，直到 exit、空行上的 Ctrl-D、stdin 结束或客户端断开。
pub fn run<S: Read + Write>(
    stream: &mut S,
    st: &Shared,
    ns: &str,
    name: &str,
    tty: bool,
    stdin: bool,
) -> std::io::Result<()> {
    let _short = ShortReads::on();
    let mut frames = Frames { buf: Vec::new() };
    let mut pty = Pty::new();
    pty.words = words();
    let mut sh = Sh {
        ns: ns.into(),
        pod: name.into(),
        cwd: "/".into(),
        tty,
        last_ok: true,
        running: None,
        queue: Vec::new(),
        exit: None,
    };
    let mut pipe_buf: Vec<u8> = Vec::new();
    let mut stdin_eof = !stdin;
    let mut last_input = Instant::now();
    let mut last_ping = Instant::now();
    // 写到终端：普通模式 \n → \r\n，并记下当前行（重画用）
    let write_out = |stream: &mut S, pty: &mut Pty, text: &str| -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let bytes = if sh_tty(tty) {
            pty.after_output(text);
            pty.output(text)
        } else {
            text.as_bytes().to_vec()
        };
        for c in bytes.chunks(32 * 1024) {
            stream.write_all(&chan(1, c))?;
        }
        Ok(())
    };
    if tty {
        let banner = {
            let s = st.lock().unwrap();
            let node = s
                .find_pod(ns, name)
                .and_then(|id| s.tasks.get(&id))
                .and_then(|t| t.node.clone())
                .unwrap_or_default();
            format!(
                "\x1b[1magent-kernel shell\x1b[0m on pod {ns}/{name} (node {node}). Type help for commands.\n"
            )
        };
        write_out(stream, &mut pty, &banner)?;
        let p = sh.prompt();
        write_out(stream, &mut pty, &p)?;
    }
    loop {
        // 客户端发来的
        let got = match frames.poll(stream) {
            Ok(f) => f,
            Err(_) => {
                if let Some((id, _)) = sh.running {
                    st.lock().unwrap().delete_pod(id);
                }
                return Ok(());
            }
        };
        let mut echo = Vec::new();
        let mut lines: Vec<Ev> = Vec::new();
        for (op, p) in got {
            match op {
                8 => {
                    if let Some((id, _)) = sh.running {
                        st.lock().unwrap().delete_pod(id);
                    }
                    let _ = stream.write_all(&frame(8, &1000u16.to_be_bytes()));
                    return Ok(());
                }
                9 => stream.write_all(&frame(10, &p))?,
                1 | 2 => match p.split_first() {
                    Some((0, data)) => {
                        last_input = Instant::now();
                        if tty {
                            if let Some((id, _)) = sh.running {
                                crate::exec::sync_pty(st, id, &mut pty);
                            } else {
                                pty.raw = false;
                                pty.noecho = false;
                            }
                            lines.extend(pty.feed(data, &mut echo));
                        } else {
                            pipe_buf.extend_from_slice(data);
                            while let Some(k) = pipe_buf.iter().position(|b| *b == b'\n') {
                                let l: Vec<u8> = pipe_buf.drain(..=k).collect();
                                let l = String::from_utf8_lossy(&l).trim_end().to_string();
                                lines.push(Ev::Line(l));
                            }
                        }
                    }
                    Some((255, rest)) if rest.first() == Some(&0) => {
                        if !pipe_buf.is_empty() {
                            let l = String::from_utf8_lossy(&std::mem::take(&mut pipe_buf))
                                .trim_end()
                                .to_string();
                            lines.push(Ev::Line(l));
                        }
                        stdin_eof = true;
                    }
                    Some((4, data)) => {
                        if let Some((w, h)) = crate::exec::parse_resize(data) {
                            pty.cols = w;
                            pty.rows = h;
                            if let Some((id, _)) = sh.running {
                                crate::stdio::resize(&mut st.lock().unwrap(), id, w, h);
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if !echo.is_empty() {
            stream.write_all(&chan(1, &echo))?;
        }
        // 按键的结果
        for ev in lines {
            match (sh.running, ev) {
                // 有命令在跑：输入交给它
                (Some((id, _)), Ev::Line(l)) if tty => {
                    let mut l = l.into_bytes();
                    l.push(b'\n');
                    crate::stdio::push(&mut st.lock().unwrap(), id, &l);
                }
                (Some((id, _)), Ev::Raw(b)) => crate::stdio::push(&mut st.lock().unwrap(), id, &b),
                (Some((id, _)), Ev::Eof) => crate::stdio::close(&mut st.lock().unwrap(), id),
                (Some((id, _)), Ev::Intr) => {
                    st.lock().unwrap().delete_pod(id);
                    sh.running = None;
                    sh.last_ok = false;
                    let p = sh.prompt();
                    write_out(stream, &mut pty, &p)?;
                }
                (Some(_), Ev::Line(l)) => sh.queue.push((l, tty)),
                (None, Ev::Line(l)) => sh.queue.push((l, false)),
                (None, Ev::Eof) => {
                    write_out(stream, &mut pty, "exit\n")?;
                    sh.exit = Some(0);
                }
                (None, Ev::Intr) => {
                    let p = sh.prompt();
                    write_out(stream, &mut pty, &p)?;
                }
                (None, Ev::Raw(_)) => {}
            }
        }
        // 没有命令在跑：执行下一条
        while sh.running.is_none() && sh.exit.is_none() && !sh.queue.is_empty() {
            let (line, again) = sh.queue.remove(0);
            if again {
                write_out(stream, &mut pty, &format!("{line}\n"))?;
            }
            let cmd = sh.parse(st, &line, pty.history());
            let mut show_prompt = true;
            match cmd {
                Err(e) => {
                    sh.last_ok = false;
                    write_out(stream, &mut pty, &format!("{e}\n"))?;
                }
                Ok(Cmd::Nothing) => {}
                Ok(Cmd::Print(t)) => {
                    sh.last_ok = true;
                    write_out(stream, &mut pty, &t)?;
                }
                Ok(Cmd::Clear) => {
                    stream.write_all(&chan(1, b"\x1b[H\x1b[2J"))?;
                    pty.prompt.clear();
                }
                Ok(Cmd::Exit(code)) => {
                    sh.exit = Some(code);
                    show_prompt = false;
                }
                Ok(Cmd::Run(src)) => match start(st, ns, name, &src, None, tty) {
                    Ok(id) => {
                        if tty {
                            crate::stdio::resize(&mut st.lock().unwrap(), id, pty.cols, pty.rows);
                        }
                        sh.running = Some((id, 0));
                        show_prompt = false;
                    }
                    Err(e) => {
                        sh.last_ok = false;
                        write_out(stream, &mut pty, &format!("{e}\n"))?;
                    }
                },
            }
            if show_prompt && sh.exit.is_none() {
                let p = sh.prompt();
                write_out(stream, &mut pty, &p)?;
            }
        }
        // 正在跑的命令的新输出
        if let Some((id, sent)) = sh.running {
            if tty {
                crate::exec::sync_pty(st, id, &mut pty);
            }
            let r = crate::stdio::read_out(&st.lock().unwrap(), id, sent);
            match r {
                None => {
                    // 被删了（比如 Pod 被删）
                    sh.running = None;
                    sh.last_ok = false;
                    let p = sh.prompt();
                    write_out(stream, &mut pty, &p)?;
                }
                Some((text, done, ok, why)) => {
                    pty.raw = crate::stdio::tty(&st.lock().unwrap(), id).raw;
                    write_out(stream, &mut pty, &text)?;
                    sh.running = Some((id, sent + text.len()));
                    if done {
                        let all = crate::stdio::read_out(&st.lock().unwrap(), id, 0)
                            .map(|(a, ..)| a)
                            .unwrap_or_default();
                        pty.raw = false;
                        if !all.is_empty() && !all.ends_with('\n') {
                            write_out(stream, &mut pty, "\n")?;
                        }
                        if !ok && why != "task error" && !all.contains(why.as_str()) {
                            write_out(stream, &mut pty, &format!("{why}\n"))?;
                        }
                        // 命令没读的输入是给 shell 的下一条命令
                        let left = {
                            let mut g = st.lock().unwrap();
                            let left = crate::stdio::take_input(&mut g, id);
                            g.delete_pod(id);
                            left
                        };
                        let text = String::from_utf8_lossy(&left);
                        let mut ahead: Vec<(String, bool)> =
                            text.lines().map(|l| (l.to_string(), tty)).collect();
                        ahead.append(&mut sh.queue);
                        sh.queue = ahead;
                        sh.running = None;
                        sh.last_ok = ok;
                        if !(stdin_eof && !tty) {
                            let p = sh.prompt();
                            write_out(stream, &mut pty, &p)?;
                        }
                    }
                }
            }
        }
        stream.flush()?;
        // 结束：exit、管道输入读完且命令都跑完
        let drained = !tty && stdin_eof && sh.queue.is_empty() && sh.running.is_none();
        if let Some(code) = sh
            .exit
            .or(drained.then_some(if sh.last_ok { 0 } else { 1 }))
        {
            if let Some((id, _)) = sh.running {
                st.lock().unwrap().delete_pod(id);
            }
            return finish_code(stream, code, "", tty);
        }
        if sh.running.is_none() && last_input.elapsed() > IDLE {
            write_out(stream, &mut pty, "\nidle for 30 minutes; logging out\n")?;
            return finish_code(stream, 0, "", tty);
        }
        if last_ping.elapsed() > Duration::from_secs(15) {
            stream.write_all(&frame(9, b""))?;
            last_ping = Instant::now();
        }
    }
}

fn sh_tty(t: bool) -> bool {
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_builtins() {
        assert_eq!(resolve("/a/b", "../c/./d"), "/a/c/d");
        assert_eq!(resolve("/a", "/x"), "/x");
        assert_eq!(resolve("/", ".."), "/");
        let st: Shared = std::sync::Arc::new(std::sync::Mutex::new(crate::state::State::default()));
        let mut sh = Sh {
            ns: "default".into(),
            pod: "p".into(),
            cwd: "/data".into(),
            tty: true,
            last_ok: true,
            running: None,
            queue: Vec::new(),
            exit: None,
        };
        let run = |c: Result<Cmd, String>| match c {
            Ok(Cmd::Run(s)) => s,
            _ => panic!("not a run"),
        };
        // 没挂卷的目录：ls 直接说没有（真的 ls 在 kubectl-test 和冒烟里试）
        assert!(sh.parse(&st, "ls", &[]).unwrap_err().contains("no volume"));
        assert_eq!(
            run(sh.parse(&st, "cat a b", &[])),
            "\"/data/a\" file@ emit \"/data/b\" file@ emit "
        );
        assert_eq!(
            run(sh.parse(&st, "echo hi there > /tmp/x", &[])),
            "\"/tmp/x\" \"hi there\" \"\n\" cat file!"
        );
        assert!(run(sh.parse(&st, "echo more >> log", &[])).contains("\"/data/log\" file@"));
        assert!(matches!(sh.parse(&st, "cd ..", &[]), Ok(Cmd::Nothing)));
        assert_eq!(sh.cwd, "/");
        assert!(matches!(sh.parse(&st, "exit 3", &[]), Ok(Cmd::Exit(3))));
        assert_eq!(run(sh.parse(&st, "\"x\" emit", &[])), "\"x\" emit");
        assert!(sh.parse(&st, "cat \"q\"", &[]).is_err());
        assert!(matches!(
            sh.parse(&st, "  # comment", &[]),
            Ok(Cmd::Nothing)
        ));
        assert!(sh.prompt().contains("p\x1b[0m:\x1b[1;34m/"));
    }
}
