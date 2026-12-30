//! 内置 shell 的内置命令。都在控制面上直接做：读写文件的那些读写控制面上的卷（emptyDir、PVC、ConfigMap、
//! Secret），卷在节点本地磁盘上（hostPath、local PV）时翻译成 AgentScript 的文件工具到节点上做。
//! 输入输出走命令的描述符表（`shell_io.rs`），所以都能放进管道、能重定向；过滤命令一行一行地处理
//! （`grep`、`head` 读够了就不读了，`yes | head` 能结束）。
use crate::shell_exec::{
    quote, resolve, resume_job, signal_job, stop_job, Flow, Interp, JState, SIGNALS, X,
};
use crate::shell_io::Fd;
use crate::shparse::aslit;
use std::time::Duration;

pub const BUILTINS: &[&str] = &[
    "help",
    "exit",
    "logout",
    "clear",
    "history",
    "cd",
    "pwd",
    "ls",
    "cat",
    "echo",
    "rm",
    "env",
    "hostname",
    "whoami",
    "uname",
    "export",
    "unset",
    "set",
    "true",
    "false",
    "sleep",
    "jobs",
    "fg",
    "bg",
    "kill",
    "wait",
    "grep",
    "wc",
    "head",
    "tail",
    "sort",
    "uniq",
    "tee",
    "test",
    "[",
    "printf",
    ":",
    "read",
    "local",
    "return",
    "break",
    "continue",
    "shift",
    "eval",
    "source",
    ".",
    "trap",
    "exec",
    "readonly",
    "declare",
    "typeset",
    "type",
    "command",
    "builtin",
    "let",
    "getopts",
    "nohup",
    "disown",
    "yes",
    "seq",
    "basename",
    "dirname",
    "touch",
    "tr",
    "cut",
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

pub fn is_builtin(w: &str) -> bool {
    BUILTINS.contains(&w)
}

const HELP: &str = "\
This is the agent-kernel shell. Lines that are not built-in commands run as AgentScript
in this pod (same ServiceAccount, env, capabilities and volumes), for example:
  \"hello\" emit          node emit          \"GREETING\" env@ emit
Shell syntax: a | b   a ; b   a && b   a || b   ! a   a &   ( a )   { a; }   X=1   $X ${X}
  $? $! $# $@ $1   $(cmd) `cmd`   $((N + 1))   ~   * ? [abc]   'single' \"double $X\" $'\\t'
  ${X:-d} ${X:=d} ${X:+a} ${X:?m} ${#X} ${X#p} ${X%p} ${X/a/b} ${X:1:2}
  < F  > F  >> F  2> F  2>&1  &> F  n<&m  <<EOF here-doc  <<< here-string
  if/elif/else/fi  for/while/until … do … done  case … in p) …;; esac  [[ … ]]  (( … ))
  name() { …; }  local  return  break  continue  trap CMD EXIT INT  set -e -u -x -o pipefail
  Pipeline stages run at the same time; AgentScript reads its input with stdin@.
Built-in commands:
  ls [dir]   cat [FILE…]   echo [-ne] TEXT   rm FILE…   cd [dir|-]   pwd   tee [-a] FILE…
  grep [-vicnqFE] PAT   wc [-lwc]   head|tail [-n N]   sort [-rnu]   uniq [-c]   cut -d -f
  tr SET1 SET2   seq   yes   basename   dirname   touch   read [-r] [-p P] [-s] NAME…
  env   export   unset   set   readonly   local   declare   shift   eval   source FILE   . FILE
  true   false   :   sleep SECS   test EXPR   [ EXPR ]   printf FORMAT [ARG…]   let EXPR
  getopts   type   command   exec   trap   sh -c CMD | sh FILE
  jobs [-lp]   fg [%n]   bg [%n]   kill [-SIG] %n|pid   wait [%n…]   disown   nohup CMD
  hostname   whoami   uname [-a]   history   clear   help   exit [code]
Keys: arrows and Home/End edit the line, Up/Down walk the history, Tab completes,
Ctrl-C stops the foreground job, Ctrl-Z suspends it, Ctrl-D on an empty line exits.
";

/// `sleep` 的参数：秒，可以是小数，可以带 s / m / h。
fn parse_duration(a: &str) -> Option<Duration> {
    let (num, mul) = match a.chars().last()? {
        's' => (&a[..a.len() - 1], 1.0),
        'm' => (&a[..a.len() - 1], 60.0),
        'h' => (&a[..a.len() - 1], 3600.0),
        _ => (a, 1.0),
    };
    let v: f64 = num.parse().ok()?;
    (v.is_finite() && v >= 0.0).then(|| Duration::from_secs_f64((v * mul).min(1e7)))
}

/// 选项：-abc 这样的一串字母（遇到 -- 或者不是选项的就停）。
fn flags<'a>(name: &str, args: &[&'a str], known: &str) -> Result<(String, Vec<&'a str>), String> {
    let mut f = String::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a.len() < 2
            || !a.starts_with('-')
            || a.chars().nth(1).is_some_and(|c| c.is_ascii_digit())
        {
            break;
        }
        for c in a[1..].chars() {
            if !known.contains(c) {
                return Err(format!("{name}: -{c}: unknown option"));
            }
            f.push(c);
        }
        i += 1;
    }
    Ok((f, args[i..].to_vec()))
}

fn valid_name(k: &str) -> bool {
    k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 跑一个内置命令。
pub fn run(it: &mut Interp, argv: &[String]) -> X {
    let name = argv[0].as_str();
    let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    match builtin(it, name, &args) {
        Ok(s) => Ok(s),
        Err(Fail::Msg(m)) => {
            it.err(&m);
            Ok(if name == "[" || name == "test" { 2 } else { 1 })
        }
        Err(Fail::Usage(m, code)) => {
            it.err(&m);
            Ok(code)
        }
        Err(Fail::Flow(f)) => Err(f),
    }
}

enum Fail {
    Msg(String),
    Usage(String, i32),
    Flow(Flow),
}

impl From<String> for Fail {
    fn from(m: String) -> Fail {
        Fail::Msg(m)
    }
}

impl From<&str> for Fail {
    fn from(m: &str) -> Fail {
        Fail::Msg(m.into())
    }
}

impl From<Flow> for Fail {
    fn from(f: Flow) -> Fail {
        Fail::Flow(f)
    }
}

type B = Result<i32, Fail>;

/// 过滤命令的输入：文件（读完）或者标准输入。
fn input_text(it: &mut Interp, name: &str, files: &[&str]) -> Result<String, Fail> {
    if files.is_empty() || files == ["-"] {
        let fd = it.fds.get(0).cloned().unwrap_or(Fd::Null);
        return Ok(fd.read_all(&it.ctx.clone(), &it.job.clone())?);
    }
    let mut all = String::new();
    for f in files {
        let p = it.path(f);
        match it.ctx.read_file(&p) {
            Ok(t) => all.push_str(&t),
            Err(e) => return Err(Fail::Msg(format!("{name}: {e}"))),
        }
    }
    Ok(all)
}

/// 一行一行地处理输入（文件或者标准输入）；f 返回 false 就不读了。
fn each_line(
    it: &mut Interp,
    name: &str,
    files: &[&str],
    f: &mut dyn FnMut(&mut Interp, &str) -> Result<bool, Flow>,
) -> Result<(), Fail> {
    if files.is_empty() || files == ["-"] {
        let fd = it.fds.get(0).cloned().unwrap_or(Fd::Null);
        let (ctx, job) = (it.ctx.clone(), it.job.clone());
        while let Some(b) = fd.read(&ctx, &job, true)? {
            let l = String::from_utf8_lossy(&b).into_owned();
            let l = l.strip_suffix('\n').unwrap_or(&l).to_string();
            if !f(it, &l)? {
                break;
            }
        }
        return Ok(());
    }
    let text = input_text(it, name, files)?;
    for l in text.lines() {
        if !f(it, l)? {
            break;
        }
    }
    Ok(())
}

fn builtin(it: &mut Interp, name: &str, args: &[&str]) -> B {
    match name {
        "help" => {
            it.out(HELP)?;
            Ok(0)
        }
        ":" | "true" => Ok(0),
        "false" => Ok(1),
        "exit" | "logout" => {
            let code = match args.first() {
                Some(a) => match a.parse::<i64>() {
                    Ok(c) => (c & 255) as i32,
                    Err(_) => {
                        it.err(&format!("sh: exit: {a}: numeric argument required"));
                        2
                    }
                },
                None => it.status,
            };
            // 交互式会话的最外层：有挂起的 / 在跑的作业时第一次只警告
            if it.sub == 0 && it.interactive {
                let warn = live_jobs(it);
                if let Some(w) = warn {
                    if !it
                        .ctx
                        .exit_warned
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        it.errw(w);
                        return Ok(1);
                    }
                }
            }
            Err(Fail::Flow(Flow::Exit(code)))
        }
        "return" => {
            if !it.can_return() {
                return Err("return: can only `return' from a function or sourced script".into());
            }
            let code = match args.first() {
                Some(a) => a
                    .parse::<i64>()
                    .map(|c| (c & 255) as i32)
                    .map_err(|_| format!("return: {a}: numeric argument required"))?,
                None => it.status,
            };
            Err(Fail::Flow(Flow::Return(code)))
        }
        "break" | "continue" => {
            let n = match args.first() {
                Some(a) => a
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("{name}: {a}: loop count out of range"))?,
                None => 1,
            };
            if it.in_loop() == 0 {
                return Err(format!(
                    "{name}: only meaningful in a `for', `while', or `until' loop"
                )
                .into());
            }
            let n = n.min(it.in_loop());
            Err(Fail::Flow(if name == "break" {
                Flow::Break(n)
            } else {
                Flow::Continue(n)
            }))
        }
        "clear" => {
            it.out("\x1b[H\x1b[2J")?;
            Ok(0)
        }
        "history" => {
            let h = it.ctx.history.lock().unwrap().clone();
            let t: String = h
                .iter()
                .enumerate()
                .map(|(i, l)| format!("{:>5}  {l}\n", i + 1))
                .collect();
            it.out(&t)?;
            Ok(0)
        }
        "pwd" => {
            let c = it.cwd();
            it.out(&format!("{c}\n"))?;
            Ok(0)
        }
        "cd" => {
            let (to, show) = match args.first().copied() {
                None => {
                    let h = it.var("HOME");
                    (if h.is_empty() { "/".into() } else { h }, false)
                }
                Some("-") => (it.var("OLDPWD"), true),
                Some(d) => (it.path(d), false),
            };
            let to = if to.is_empty() { "/".into() } else { to };
            {
                let mut g = it.g.lock().unwrap();
                let old = std::mem::replace(&mut g.cwd, to.clone());
                let _ = g.set("OLDPWD", &old);
                let _ = g.set("PWD", &to);
            }
            if show {
                it.out(&format!("{to}\n"))?;
            }
            Ok(0)
        }
        "ls" => {
            let (f, dirs) = flags(name, args, "1laAF")?;
            let dirs: Vec<String> = if dirs.is_empty() {
                vec![".".into()]
            } else {
                dirs.iter().map(|s| s.to_string()).collect()
            };
            let mut status = 0;
            let many = dirs.len() > 1;
            for (k, d) in dirs.iter().enumerate() {
                let p = it.path(d);
                match it.ctx.list_dir(&p) {
                    Ok(entries) => {
                        let mut t = String::new();
                        if many {
                            if k > 0 {
                                t.push('\n');
                            }
                            t.push_str(&format!("{d}:\n"));
                        }
                        for (n, dir) in entries {
                            if n.starts_with('.') && !f.contains('a') && !f.contains('A') {
                                continue;
                            }
                            t.push_str(&n);
                            if dir {
                                t.push('/');
                            }
                            t.push('\n');
                        }
                        it.out(&t)?;
                    }
                    Err(e) => {
                        // 是一个文件：列出它自己
                        if it.ctx.stat(&p).is_some_and(|(d, _)| !d) {
                            it.out(&format!("{d}\n"))?;
                            continue;
                        }
                        it.err(&format!("ls: {e}"));
                        status = 1;
                    }
                }
            }
            Ok(status)
        }
        "cat" => {
            let files: Vec<&str> = args.to_vec();
            if files.is_empty() || files == ["-"] {
                let fd = it.fds.get(0).cloned().unwrap_or(Fd::Null);
                let (ctx, job) = (it.ctx.clone(), it.job.clone());
                let line = matches!(fd, Fd::TermIn);
                while let Some(b) = fd.read(&ctx, &job, line)? {
                    it.out(&String::from_utf8_lossy(&b))?;
                }
                return Ok(0);
            }
            let mut status = 0;
            for a in files {
                if a == "-" {
                    let fd = it.fds.get(0).cloned().unwrap_or(Fd::Null);
                    let t = fd.read_all(&it.ctx.clone(), &it.job.clone())?;
                    it.out(&t)?;
                    continue;
                }
                let p = it.path(a);
                match it.ctx.read_file(&p) {
                    Ok(t) => it.out(&t)?,
                    Err(e) => {
                        it.err(&format!("cat: {e}"));
                        status = 1;
                    }
                }
            }
            Ok(status)
        }
        "rm" => {
            let (f, files) = flags(name, args, "rfv")?;
            if files.is_empty() {
                return Err("rm: missing file name".into());
            }
            let mut status = 0;
            for a in files {
                let p = it.path(a);
                if let Err(e) = it.ctx.delete_file(&p) {
                    if !(f.contains('f') && e.contains("no such file")) {
                        it.err(&format!("rm: {e}"));
                        status = 1;
                    }
                }
            }
            Ok(status)
        }
        "touch" => {
            if args.is_empty() {
                return Err("touch: missing file operand".into());
            }
            for a in args {
                let p = it.path(a);
                if it.ctx.stat(&p).is_none() {
                    it.ctx
                        .write_file(&p, "")
                        .map_err(|e| format!("touch: {e}"))?;
                }
            }
            Ok(0)
        }
        "echo" => {
            let mut nl = true;
            let mut esc = false;
            let mut i = 0;
            while i < args.len() {
                let a = args[i];
                if a.len() > 1 && a.starts_with('-') && a[1..].chars().all(|c| "neE".contains(c)) {
                    for c in a[1..].chars() {
                        match c {
                            'n' => nl = false,
                            'e' => esc = true,
                            _ => esc = false,
                        }
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            let mut t = args[i..].join(" ");
            if esc {
                let (s, stop) = echo_escapes(&t);
                t = s;
                if stop {
                    nl = false;
                }
            }
            if nl {
                t.push('\n');
            }
            it.out(&t)?;
            Ok(0)
        }
        "printf" => {
            let (var, rest) = match args {
                ["-v", v, rest @ ..] => (Some(*v), rest),
                _ => (None, args),
            };
            let fmt = rest
                .first()
                .ok_or("printf: usage: printf [-v var] format [arguments]")?;
            let t = crate::shexp::printf(fmt, &rest[1..])?;
            match var {
                Some(v) => it.g.lock().unwrap().set(v, &t)?,
                None => it.out(&t)?,
            }
            Ok(0)
        }
        "test" | "[" => {
            let a: Vec<&str> = if name == "[" {
                match args.split_last() {
                    Some((&"]", rest)) => rest.to_vec(),
                    _ => return Err("[: missing `]'".into()),
                }
            } else {
                args.to_vec()
            };
            let ctx = it.ctx.clone();
            let cwd = it.cwd();
            let stat = |p: &str| ctx.stat(&resolve(&cwd, p));
            match crate::shexp::test(&a, &stat) {
                Ok(true) => Ok(0),
                Ok(false) => Ok(1),
                Err(e) => Err(Fail::Usage(e, 2)),
            }
        }
        "let" => {
            if args.is_empty() {
                return Err("let: expression expected".into());
            }
            let mut v = 0;
            for a in args {
                v = it.arith(a)?;
            }
            Ok(i32::from(v == 0))
        }
        "sleep" => {
            let a = args.first().ok_or("sleep: missing operand")?;
            let d =
                parse_duration(a).ok_or_else(|| format!("sleep: invalid time interval '{a}'"))?;
            let job = it.job.clone();
            job.sleep(d)?;
            Ok(0)
        }
        "yes" => {
            let word = if args.is_empty() {
                "y".to_string()
            } else {
                args.join(" ")
            };
            let chunk = format!("{word}\n").repeat((4096 / (word.len() + 1)).max(1));
            loop {
                it.out(&chunk)?;
                it.job.poll(it.job.gen())?;
            }
        }
        "seq" => {
            let n: Vec<i64> = args
                .iter()
                .map(|a| {
                    a.parse::<i64>()
                        .map_err(|_| format!("seq: invalid argument: {a}"))
                })
                .collect::<Result<_, _>>()?;
            let (first, step, last) = match n.as_slice() {
                [l] => (1, 1, *l),
                [f, l] => (*f, 1, *l),
                [f, s, l] => (*f, *s, *l),
                _ => return Err("seq: usage: seq [FIRST [STEP]] LAST".into()),
            };
            if step == 0 {
                return Err("seq: step must not be 0".into());
            }
            let mut i = first;
            let mut t = String::new();
            while (step > 0 && i <= last) || (step < 0 && i >= last) {
                t.push_str(&format!("{i}\n"));
                if t.len() > 32 * 1024 {
                    it.out(&std::mem::take(&mut t))?;
                }
                i += step;
            }
            it.out(&t)?;
            Ok(0)
        }
        "basename" => {
            let p = args.first().ok_or("basename: missing operand")?;
            let t = p.trim_end_matches('/');
            let mut b = t.rsplit('/').next().unwrap_or("").to_string();
            if b.is_empty() && p.starts_with('/') {
                b = "/".into();
            }
            if let Some(suf) = args.get(1) {
                if b != *suf {
                    if let Some(s) = b.strip_suffix(suf) {
                        b = s.to_string();
                    }
                }
            }
            it.out(&format!("{b}\n"))?;
            Ok(0)
        }
        "dirname" => {
            let p = args.first().ok_or("dirname: missing operand")?;
            let t = p.trim_end_matches('/');
            let d = match t.rfind('/') {
                Some(0) => "/".to_string(),
                Some(i) => t[..i].trim_end_matches('/').to_string(),
                None if p.starts_with('/') => "/".into(),
                None => ".".into(),
            };
            it.out(&format!("{d}\n"))?;
            Ok(0)
        }
        "env" => {
            if !args.is_empty() {
                return Err(
                    "env: running a command is not supported (write NAME=value command)".into(),
                );
            }
            let t: String =
                it.g.lock()
                    .unwrap()
                    .vars
                    .iter()
                    .filter(|(_, v)| v.exported)
                    .map(|(k, v)| format!("{k}={}\n", v.val))
                    .collect();
            it.out(&t)?;
            Ok(0)
        }
        "set" => set_builtin(it, args),
        "shift" => {
            let n: usize = match args.first() {
                Some(a) => a
                    .parse()
                    .map_err(|_| format!("shift: {a}: numeric argument required"))?,
                None => 1,
            };
            if n > it.args.len() {
                return Ok(1);
            }
            it.args.drain(..n);
            Ok(0)
        }
        "export" | "readonly" | "declare" | "typeset" | "local" => declare(it, name, args),
        "unset" => {
            let (f, names) = flags(name, args, "vf")?;
            let mut g = it.g.lock().unwrap();
            for n in names {
                if f.contains('f') {
                    g.funcs.remove(n);
                    continue;
                }
                if g.vars.get(n).is_some_and(|v| v.readonly) {
                    return Err(format!("unset: {n}: cannot unset: readonly variable").into());
                }
                if g.vars.remove(n).is_none() && !f.contains('v') {
                    g.funcs.remove(n);
                }
            }
            Ok(0)
        }
        "eval" => {
            let src = args.join(" ");
            let l = it.parse(&src).map_err(|e| format!("eval: {e}"))?;
            Ok(it.run_list(&l)?)
        }
        "source" | "." => {
            let f = args
                .first()
                .ok_or_else(|| format!("{name}: filename argument required"))?;
            let p = it.path(f);
            let src = it.ctx.read_file(&p).map_err(|e| format!("{name}: {e}"))?;
            let a = (args.len() > 1).then(|| args[1..].iter().map(|s| s.to_string()).collect());
            Ok(it.source(&src, a)?)
        }
        "trap" => trap(it, args),
        "exec" => {
            // 只带重定向的 exec 在 run_simple 里处理；带命令：跑完就退出
            let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let s = it.exec_argv(&argv, true)?;
            Err(Fail::Flow(Flow::Exit(s)))
        }
        "command" | "builtin" => {
            let (f, rest) = flags(name, args, "vVp")?;
            if f.contains('v') || f.contains('V') {
                let mut status = 0;
                for n in rest {
                    if is_builtin(n) || it.g.lock().unwrap().funcs.contains_key(n) {
                        it.out(&format!("{n}\n"))?;
                    } else {
                        status = 1;
                    }
                }
                return Ok(status);
            }
            if rest.is_empty() {
                return Ok(0);
            }
            let argv: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            Ok(it.exec_argv(&argv, false)?)
        }
        "type" => {
            let mut status = 0;
            for n in args {
                let t = if it.g.lock().unwrap().funcs.contains_key(*n) {
                    format!("{n} is a function\n")
                } else if is_builtin(n) {
                    format!("{n} is a shell builtin\n")
                } else if [
                    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done",
                    "case", "esac", "function", "[[", "]]", "{", "}", "!",
                ]
                .contains(n)
                {
                    format!("{n} is a shell keyword\n")
                } else {
                    status = 1;
                    it.err(&format!("type: {n}: not found (lines that are not built-in commands run as AgentScript)"));
                    continue;
                };
                it.out(&t)?;
            }
            Ok(status)
        }
        "getopts" => getopts(it, args),
        "read" => read(it, args),
        "hostname" => {
            let p = it.ctx.pod.clone();
            it.out(&format!("{p}\n"))?;
            Ok(0)
        }
        "whoami" => {
            let t = {
                let s = it.ctx.st.lock().unwrap();
                let sa = s
                    .find_pod(&it.ctx.ns, &it.ctx.pod)
                    .and_then(|id| s.tasks.get(&id))
                    .and_then(|t| t.spec.service_account.clone())
                    .unwrap_or_else(|| "default".into());
                format!("system:serviceaccount:{}:{sa}\n", it.ctx.ns)
            };
            it.out(&t)?;
            Ok(0)
        }
        "uname" => {
            let t = {
                let s = it.ctx.st.lock().unwrap();
                let node = s
                    .find_pod(&it.ctx.ns, &it.ctx.pod)
                    .and_then(|id| s.tasks.get(&id))
                    .and_then(|t| t.node.clone())
                    .unwrap_or_default();
                let kind = s
                    .nodes
                    .get(&node)
                    .map(|n| format!("virt={} {}", n.virt, n.version))
                    .unwrap_or_default();
                if args.first() == Some(&"-a") {
                    format!("AgentKernel {node} {kind} x86_64 AgentScript\n")
                } else {
                    "AgentKernel\n".into()
                }
            };
            it.out(&t)?;
            Ok(0)
        }
        "grep" => {
            let (f, rest) = flags(name, args, "vicnqFEhH")?;
            let (pat, files) = rest.split_first().ok_or("grep: missing pattern")?;
            let icase = f.contains('i');
            let re = if f.contains('F') {
                None
            } else {
                let p = if icase {
                    format!("(?i){pat}")
                } else {
                    pat.to_string()
                };
                Some(crate::regex::Regex::new(&p).map_err(|e| format!("grep: {e}"))?)
            };
            let needle = pat.to_lowercase();
            let mut n = 0usize;
            let mut i = 0usize;
            let (count, quiet, number, invert) = (
                f.contains('c'),
                f.contains('q'),
                f.contains('n'),
                f.contains('v'),
            );
            let mut bad: Option<String> = None;
            each_line(it, name, files, &mut |it, line| {
                i += 1;
                let hit = match &re {
                    Some(r) => match r.is_match(line) {
                        Ok(m) => m,
                        Err(e) => {
                            bad = Some(e);
                            return Ok(false);
                        }
                    },
                    None if icase => line.to_lowercase().contains(&needle),
                    None => line.contains(pat),
                };
                if hit != invert {
                    n += 1;
                    if quiet {
                        return Ok(false);
                    }
                    if !count {
                        let l = if number {
                            format!("{i}:{line}\n")
                        } else {
                            format!("{line}\n")
                        };
                        it.out(&l)?;
                    }
                }
                Ok(true)
            })?;
            if let Some(e) = bad {
                return Err(Fail::Usage(format!("grep: {e}"), 2));
            }
            if count {
                it.out(&format!("{n}\n"))?;
            }
            Ok(i32::from(n == 0))
        }
        "wc" => {
            let (f, files) = flags(name, args, "lwc")?;
            let text = input_text(it, name, &files)?;
            let counts = [
                ('l', text.matches('\n').count()),
                ('w', text.split_whitespace().count()),
                ('c', text.len()),
            ];
            let cols: Vec<usize> = counts
                .iter()
                .filter(|(c, _)| f.is_empty() || f.contains(*c))
                .map(|(_, n)| *n)
                .collect();
            let t = if cols.len() == 1 {
                format!("{}\n", cols[0])
            } else {
                cols.iter()
                    .map(|n| format!("{n:>7}"))
                    .collect::<Vec<_>>()
                    .join(" ")
                    + "\n"
            };
            it.out(&t)?;
            Ok(0)
        }
        "head" | "tail" => {
            // -n N、-nN、-N
            let mut n = 10usize;
            let mut files = Vec::new();
            let mut i = 0;
            while i < args.len() {
                let a = args[i];
                if a == "-n" {
                    i += 1;
                    n = args
                        .get(i)
                        .and_then(|v| v.parse().ok())
                        .ok_or_else(|| format!("{name}: -n needs a number"))?;
                } else if let Some(v) = a
                    .strip_prefix("-n")
                    .or_else(|| a.strip_prefix('-'))
                    .filter(|v| !v.is_empty())
                {
                    n = v
                        .parse()
                        .map_err(|_| format!("{name}: {a}: invalid number of lines"))?;
                } else {
                    files.push(a);
                }
                i += 1;
            }
            if name == "head" {
                let mut k = 0;
                if n == 0 {
                    return Ok(0);
                }
                each_line(it, name, &files, &mut |it, l| {
                    it.out(&format!("{l}\n"))?;
                    k += 1;
                    Ok(k < n)
                })?;
                return Ok(0);
            }
            let mut last: std::collections::VecDeque<String> = Default::default();
            each_line(it, name, &files, &mut |_, l| {
                last.push_back(l.to_string());
                if last.len() > n {
                    last.pop_front();
                }
                Ok(true)
            })?;
            let t: String = last.iter().map(|l| format!("{l}\n")).collect();
            it.out(&t)?;
            Ok(0)
        }
        "sort" => {
            let (f, files) = flags(name, args, "rnu")?;
            let text = input_text(it, name, &files)?;
            let mut lines: Vec<&str> = text.lines().collect();
            if f.contains('n') {
                let key = |l: &str| -> f64 {
                    let t = l.trim_start();
                    let end = t
                        .char_indices()
                        .find(|(i, c)| !(c.is_ascii_digit() || *c == '.' || (*i == 0 && *c == '-')))
                        .map_or(t.len(), |(i, _)| i);
                    t[..end].parse().unwrap_or(0.0)
                };
                lines.sort_by(|a, b| key(a).total_cmp(&key(b)).then(a.cmp(b)));
            } else {
                lines.sort();
            }
            if f.contains('r') {
                lines.reverse();
            }
            if f.contains('u') {
                lines.dedup();
            }
            let t: String = lines.iter().map(|l| format!("{l}\n")).collect();
            it.out(&t)?;
            Ok(0)
        }
        "uniq" => {
            let (f, files) = flags(name, args, "c")?;
            let text = input_text(it, name, &files)?;
            let mut out = String::new();
            let mut lines = text.lines().peekable();
            while let Some(l) = lines.next() {
                let mut n = 1;
                while lines.peek() == Some(&l) {
                    lines.next();
                    n += 1;
                }
                if f.contains('c') {
                    out.push_str(&format!("{n:>7} {l}\n"));
                } else {
                    out.push_str(&format!("{l}\n"));
                }
            }
            it.out(&out)?;
            Ok(0)
        }
        "cut" => {
            let mut delim = '\t';
            let mut fields: Option<String> = None;
            let mut chars: Option<String> = None;
            let mut files = Vec::new();
            let mut i = 0;
            while i < args.len() {
                let a = args[i];
                let take = |i: &mut usize, rest: &str| -> Result<String, String> {
                    if rest.is_empty() {
                        *i += 1;
                        args.get(*i)
                            .map(|s| s.to_string())
                            .ok_or_else(|| "cut: option requires an argument".to_string())
                    } else {
                        Ok(rest.to_string())
                    }
                };
                if let Some(r) = a.strip_prefix("-d") {
                    delim = take(&mut i, r)?.chars().next().unwrap_or('\t');
                } else if let Some(r) = a.strip_prefix("-f") {
                    fields = Some(take(&mut i, r)?);
                } else if let Some(r) = a.strip_prefix("-c") {
                    chars = Some(take(&mut i, r)?);
                } else {
                    files.push(a);
                }
                i += 1;
            }
            let list = fields
                .clone()
                .or(chars.clone())
                .ok_or("cut: you must specify a list of fields (-f) or characters (-c)")?;
            let ranges = parse_ranges(&list)?;
            let pick = |n: usize| ranges.iter().any(|(a, b)| n >= *a && n <= *b);
            let by_char = chars.is_some();
            each_line(it, name, &files, &mut |it, l| {
                let t = if by_char {
                    l.chars()
                        .enumerate()
                        .filter(|(k, _)| pick(k + 1))
                        .map(|(_, c)| c)
                        .collect::<String>()
                } else if !l.contains(delim) {
                    l.to_string()
                } else {
                    l.split(delim)
                        .enumerate()
                        .filter(|(k, _)| pick(k + 1))
                        .map(|(_, s)| s)
                        .collect::<Vec<_>>()
                        .join(&delim.to_string())
                };
                it.out(&format!("{t}\n"))?;
                Ok(true)
            })?;
            Ok(0)
        }
        "tr" => {
            let (f, sets) = flags(name, args, "ds")?;
            let expand = |s: &str| -> Vec<char> {
                let (e, _) = echo_escapes(s);
                let c: Vec<char> = e.chars().collect();
                let mut out = Vec::new();
                let mut i = 0;
                while i < c.len() {
                    if i + 2 < c.len() && c[i + 1] == '-' {
                        let (a, b) = (c[i] as u32, c[i + 2] as u32);
                        for x in a..=b {
                            if let Some(ch) = char::from_u32(x) {
                                out.push(ch);
                            }
                        }
                        i += 3;
                    } else {
                        out.push(c[i]);
                        i += 1;
                    }
                }
                out
            };
            let s1 = expand(sets.first().ok_or("tr: missing operand")?);
            let s2 = sets.get(1).map(|s| expand(s)).unwrap_or_default();
            let delete = f.contains('d');
            if !delete && s2.is_empty() {
                return Err("tr: missing operand after the first set".into());
            }
            let squeeze = f.contains('s');
            let fd = it.fds.get(0).cloned().unwrap_or(Fd::Null);
            let (ctx, job) = (it.ctx.clone(), it.job.clone());
            let mut prev: Option<char> = None;
            while let Some(b) = fd.read(&ctx, &job, false)? {
                let mut t = String::new();
                for c in String::from_utf8_lossy(&b).chars() {
                    let o = match s1.iter().position(|x| *x == c) {
                        Some(_) if delete => continue,
                        Some(k) => *s2.get(k).or(s2.last()).unwrap_or(&c),
                        None => c,
                    };
                    let target = if delete { &s1 } else { &s2 };
                    if squeeze && prev == Some(o) && target.contains(&o) {
                        continue;
                    }
                    prev = Some(o);
                    t.push(o);
                }
                it.out(&t)?;
            }
            Ok(0)
        }
        "tee" => {
            let (f, files) = flags(name, args, "a")?;
            let mut outs = Vec::new();
            for p in &files {
                let path = it.path(p);
                outs.push(
                    crate::shell_io::FileOut::open(&it.ctx, &path, f.contains('a'))
                        .map_err(|e| format!("tee: {e}"))?,
                );
            }
            let sinks: Vec<Fd> = outs.iter().map(|o| Fd::File(o.clone())).collect();
            let fd = it.fds.get(0).cloned().unwrap_or(Fd::Null);
            let (ctx, job) = (it.ctx.clone(), it.job.clone());
            let line = matches!(fd, Fd::TermIn);
            while let Some(b) = fd.read(&ctx, &job, line)? {
                let t = String::from_utf8_lossy(&b).into_owned();
                for s in &sinks {
                    let _ = s.write(&ctx, &job, &t);
                }
                it.out(&t)?;
            }
            drop(sinks);
            let mut status = 0;
            for o in outs {
                if let Err(e) = o.flush() {
                    it.err(&format!("tee: {e}"));
                    status = 1;
                }
            }
            Ok(status)
        }
        "jobs" => {
            let (f, _) = flags(name, args, "lp")?;
            let mut jobs = it.ctx.jobs.lock().unwrap();
            let mut keys: Vec<(u32, u64)> = jobs
                .map
                .iter()
                .filter(|(k, j)| {
                    **k != it.job.key && {
                        let s = j.m.lock().unwrap();
                        s.num > 0 && !s.disowned
                    }
                })
                .map(|(k, j)| (j.m.lock().unwrap().num, *k))
                .collect();
            keys.sort();
            let mut out = String::new();
            for (_, k) in keys {
                let j = jobs.map[&k].clone();
                if f.contains('p') {
                    out.push_str(&format!("{}\n", j.m.lock().unwrap().pid));
                } else {
                    out.push_str(&jobs.line(k, f.contains('l')));
                    out.push('\n');
                }
                // 列出来就算报告过了
                let mut s = j.m.lock().unwrap();
                s.report = false;
                if s.state == JState::Done {
                    drop(s);
                    jobs.reap(k);
                }
            }
            drop(jobs);
            it.out(&out)?;
            Ok(0)
        }
        "fg" | "bg" => fg_bg(it, name, args),
        "kill" => kill(it, args),
        "wait" => wait(it, args),
        "disown" => {
            let (f, specs) = flags(name, args, "ah")?;
            let mut jobs = it.ctx.jobs.lock().unwrap();
            let keys: Vec<u64> = if f.contains('a') {
                jobs.map
                    .keys()
                    .copied()
                    .filter(|k| *k != it.job.key)
                    .collect()
            } else if specs.is_empty() {
                vec![jobs.find(None).map_err(|e| format!("disown: {e}"))?]
            } else {
                specs
                    .iter()
                    .map(|s| jobs.find(Some(s)))
                    .collect::<Result<_, _>>()
                    .map_err(|e| format!("disown: {e}"))?
            };
            for k in keys {
                if let Some(j) = jobs.map.get(&k).cloned() {
                    let mut s = j.m.lock().unwrap();
                    s.nohup = true;
                    if !f.contains('h') {
                        s.disowned = true;
                        drop(s);
                        jobs.map.remove(&k);
                        jobs.recent.retain(|x| *x != k);
                    }
                }
            }
            Ok(0)
        }
        "nohup" => {
            if args.is_empty() {
                return Err(Fail::Usage("nohup: missing operand".into(), 125));
            }
            it.job.m.lock().unwrap().nohup = true;
            // 标准输出是终端：接到当前目录的 nohup.out 后面
            if matches!(it.fds.get(1), Some(Fd::Term)) {
                let p = it.path("nohup.out");
                match crate::shell_io::FileOut::open(&it.ctx, &p, true) {
                    Ok(f) => {
                        it.errw("nohup: ignoring input and appending output to 'nohup.out'\n");
                        it.fds.set(1, Fd::File(f));
                    }
                    Err(e) => return Err(Fail::Usage(format!("nohup: {e}"), 125)),
                }
            }
            if matches!(it.fds.get(2), Some(Fd::TermErr)) {
                let o = it.fds.get(1).cloned().unwrap_or(Fd::Null);
                it.fds.set(2, o);
            }
            if matches!(it.fds.get(0), Some(Fd::TermIn)) {
                it.fds.set(0, Fd::Null);
            }
            let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            Ok(it.exec_argv(&argv, true)?)
        }
        n if crate::shell::SHELLS.contains(&n) => sh(it, args),
        _ => Err(format!("{name}: not implemented").into()),
    }
}

/// `echo -e` 的转义；`\c` 后面的不要了（返回 true）。
fn echo_escapes(s: &str) -> (String, bool) {
    let mut out = String::new();
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] != '\\' || i + 1 >= cs.len() {
            out.push(cs[i]);
            i += 1;
            continue;
        }
        let c = cs[i + 1];
        i += 2;
        match c {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'e' => out.push('\x1b'),
            'f' => out.push('\x0c'),
            'v' => out.push('\x0b'),
            '\\' => out.push('\\'),
            'c' => return (out, true),
            '0' => {
                let mut v = 0u32;
                let mut k = 0;
                while k < 3 && i < cs.len() && cs[i].is_digit(8) {
                    v = v * 8 + cs[i].to_digit(8).unwrap();
                    i += 1;
                    k += 1;
                }
                out.push(char::from_u32(v).unwrap_or('\0'));
            }
            o => {
                out.push('\\');
                out.push(o);
            }
        }
    }
    (out, false)
}

/// `cut` 的列表：`1,3-5,7-`。
fn parse_ranges(s: &str) -> Result<Vec<(usize, usize)>, String> {
    s.split(',')
        .map(|p| {
            let bad = || format!("cut: invalid field range: {p}");
            match p.split_once('-') {
                Some((a, b)) => {
                    let a = if a.is_empty() {
                        1
                    } else {
                        a.parse().map_err(|_| bad())?
                    };
                    let b = if b.is_empty() {
                        usize::MAX
                    } else {
                        b.parse().map_err(|_| bad())?
                    };
                    Ok((a, b))
                }
                None => {
                    let n = p.parse().map_err(|_| bad())?;
                    Ok((n, n))
                }
            }
        })
        .collect()
}

/// 还有挂起的 / 在跑的作业吗（exit 之前警告）。
fn live_jobs(it: &Interp) -> Option<&'static str> {
    let jobs = it.ctx.jobs.lock().unwrap();
    let mut running = false;
    for (k, j) in &jobs.map {
        if *k == it.job.key {
            continue;
        }
        let s = j.m.lock().unwrap();
        if s.disowned {
            continue;
        }
        match s.state {
            JState::Stopped(_) => return Some("There are stopped jobs.\n"),
            JState::Running => running = true,
            JState::Done => {}
        }
    }
    running.then_some("There are running jobs.\n")
}

fn set_builtin(it: &mut Interp, args: &[&str]) -> B {
    if args.is_empty() {
        let t: String =
            it.g.lock()
                .unwrap()
                .vars
                .iter()
                .map(|(k, v)| format!("{k}={}\n", quote(&v.val)))
                .collect();
        it.out(&t)?;
        return Ok(0);
    }
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a == "--" {
            it.args = args[i + 1..].iter().map(|s| s.to_string()).collect();
            return Ok(0);
        }
        let (on, letters) = match (a.strip_prefix('-'), a.strip_prefix('+')) {
            (Some(l), _) if !l.is_empty() => (true, l),
            (_, Some(l)) if !l.is_empty() => (false, l),
            _ => {
                it.args = args[i..].iter().map(|s| s.to_string()).collect();
                return Ok(0);
            }
        };
        for c in letters.chars() {
            let mut g = it.g.lock().unwrap();
            let o = &mut g.opts;
            match c {
                'e' => o.errexit = on,
                'u' => o.nounset = on,
                'x' => o.xtrace = on,
                'f' => o.noglob = on,
                'C' => o.noclobber = on,
                'o' => {
                    i += 1;
                    let Some(name) = args.get(i) else {
                        let t = format!(
                            "errexit\t{}\nnounset\t{}\nxtrace\t{}\nnoglob\t{}\nnoclobber\t{}\npipefail\t{}\n",
                            onoff(o.errexit), onoff(o.nounset), onoff(o.xtrace), onoff(o.noglob), onoff(o.noclobber), onoff(o.pipefail)
                        );
                        drop(g);
                        it.out(&t)?;
                        return Ok(0);
                    };
                    match *name {
                        "errexit" => o.errexit = on,
                        "nounset" => o.nounset = on,
                        "xtrace" => o.xtrace = on,
                        "noglob" => o.noglob = on,
                        "noclobber" => o.noclobber = on,
                        "pipefail" => o.pipefail = on,
                        n => return Err(format!("set: {n}: invalid option name").into()),
                    }
                }
                c => return Err(Fail::Usage(format!("set: -{c}: invalid option"), 2)),
            }
        }
        i += 1;
    }
    Ok(0)
}

fn onoff(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

/// export / readonly / declare / typeset / local。
fn declare(it: &mut Interp, name: &str, args: &[&str]) -> B {
    let (f, names) = flags(name, args, "nprxfgi")?;
    let local = name == "local"
        || (matches!(name, "declare" | "typeset") && it.in_function() && !f.contains('g'));
    let export = name == "export" || f.contains('x');
    let readonly = name == "readonly" || f.contains('r');
    if names.is_empty() {
        let g = it.g.lock().unwrap();
        let t: String = g
            .vars
            .iter()
            .filter(|(_, v)| (!export || v.exported) && (!readonly || v.readonly))
            .map(|(k, v)| {
                let kw = if name == "export" {
                    "export".to_string()
                } else if name == "readonly" {
                    "readonly".to_string()
                } else {
                    format!("declare -{}", if v.exported { "x" } else { "-" })
                };
                format!("{kw} {k}={}\n", quote(&v.val))
            })
            .collect();
        drop(g);
        it.out(&t)?;
        return Ok(0);
    }
    for a in names {
        let (k, v) = match a.split_once('=') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (a, None),
        };
        if !valid_name(k) {
            return Err(format!("{name}: `{a}': not a valid identifier").into());
        }
        if local {
            it.make_local(k, v.clone()).map_err(Fail::Msg)?;
        } else if let Some(v) = &v {
            it.g.lock().unwrap().set(k, v)?;
        }
        let mut g = it.g.lock().unwrap();
        let var = g
            .vars
            .entry(k.to_string())
            .or_insert(crate::shell_exec::Var {
                val: String::new(),
                exported: false,
                readonly: false,
            });
        if export {
            var.exported = !f.contains('n');
        }
        if readonly {
            var.readonly = true;
        }
    }
    Ok(0)
}

fn trap(it: &mut Interp, args: &[&str]) -> B {
    // 列出 trap（只列 names 里的；names 空时全部）
    let list = |it: &mut Interp, names: &[&str]| -> Result<(), Flow> {
        let want: Vec<&str> = names
            .iter()
            .filter_map(|n| crate::shell_exec::parse_signal(n).map(|(n, _)| n))
            .collect();
        let t: String =
            it.g.lock()
                .unwrap()
                .traps
                .iter()
                .filter(|(s, _)| want.is_empty() || want.contains(&s.as_str()))
                .map(|(s, a)| format!("trap -- {} {s}\n", quote(a)))
                .collect();
        it.out(&t)
    };
    match args {
        [] => {
            list(it, &[])?;
            Ok(0)
        }
        ["-p", names @ ..] => {
            if let Some(bad) = names
                .iter()
                .find(|n| crate::shell_exec::parse_signal(n).is_none())
            {
                return Err(format!("trap: {bad}: invalid signal specification").into());
            }
            list(it, names)?;
            Ok(0)
        }
        ["-l"] => {
            let t: String = SIGNALS
                .iter()
                .map(|(n, k)| format!("{k}) SIG{n}\n"))
                .collect();
            it.out(&t)?;
            Ok(0)
        }
        [action, sigs @ ..] => {
            // 只有信号、没有命令（trap INT）：复位
            let (action, sigs): (Option<&str>, Vec<&str>) =
                if crate::shell_exec::parse_signal(action).is_some()
                    && action.parse::<i32>().is_ok()
                    || *action == "-"
                {
                    (None, sigs.to_vec())
                } else {
                    (Some(*action), sigs.to_vec())
                };
            if sigs.is_empty() {
                return Err("trap: usage: trap [-lp] [[arg] signal_spec ...]".into());
            }
            for s in sigs {
                let Some((n, k)) = crate::shell_exec::parse_signal(s) else {
                    return Err(format!("trap: {s}: invalid signal specification").into());
                };
                if k == 9 || k == 19 {
                    continue;
                }
                let mut g = it.g.lock().unwrap();
                match action {
                    None => {
                        g.traps.remove(n);
                    }
                    Some(a) => {
                        g.traps.insert(n.to_string(), a.to_string());
                    }
                }
            }
            Ok(0)
        }
    }
}

fn getopts(it: &mut Interp, args: &[&str]) -> B {
    let (spec, var, rest) = match args {
        [spec, var, rest @ ..] => (*spec, *var, rest),
        _ => {
            return Err(Fail::Usage(
                "getopts: usage: getopts optstring name [arg ...]".into(),
                2,
            ))
        }
    };
    let argv: Vec<String> = if rest.is_empty() {
        it.args.clone()
    } else {
        rest.iter().map(|s| s.to_string()).collect()
    };
    let silent = spec.starts_with(':');
    let spec = spec.trim_start_matches(':');
    let mut ind: usize = it.var("OPTIND").parse().unwrap_or(1).max(1);
    let set = |it: &mut Interp, k: &str, v: &str| {
        let _ = it.g.lock().unwrap().set(k, v);
    };
    loop {
        let Some(a) = argv.get(ind - 1) else {
            set(it, var, "?");
            return Ok(1);
        };
        if it.optpos == 0 {
            if a == "--" {
                set(it, "OPTIND", &(ind + 1).to_string());
                set(it, var, "?");
                return Ok(1);
            }
            if !a.starts_with('-') || a == "-" {
                set(it, var, "?");
                return Ok(1);
            }
            it.optpos = 1;
        }
        let cs: Vec<char> = a.chars().collect();
        if it.optpos >= cs.len() {
            it.optpos = 0;
            ind += 1;
            set(it, "OPTIND", &ind.to_string());
            continue;
        }
        let c = cs[it.optpos];
        it.optpos += 1;
        let at_end = it.optpos >= cs.len();
        let pos = spec.find(c);
        match pos {
            None => {
                if at_end {
                    it.optpos = 0;
                    ind += 1;
                }
                set(it, "OPTIND", &ind.to_string());
                set(it, var, "?");
                if silent {
                    set(it, "OPTARG", &c.to_string());
                } else {
                    it.err(&format!("sh: illegal option -- {c}"));
                }
                return Ok(0);
            }
            Some(p) => {
                let needs = spec[p + c.len_utf8()..].starts_with(':');
                if needs {
                    let arg = if !at_end {
                        let v: String = cs[it.optpos..].iter().collect();
                        ind += 1;
                        Some(v)
                    } else {
                        ind += 1;
                        let v = argv.get(ind - 1).cloned();
                        if v.is_some() {
                            ind += 1;
                        }
                        v
                    };
                    it.optpos = 0;
                    set(it, "OPTIND", &ind.to_string());
                    match arg {
                        Some(v) => {
                            set(it, "OPTARG", &v);
                            set(it, var, &c.to_string());
                        }
                        None => {
                            if silent {
                                set(it, var, ":");
                                set(it, "OPTARG", &c.to_string());
                            } else {
                                set(it, var, "?");
                                it.err(&format!("sh: option requires an argument -- {c}"));
                            }
                        }
                    }
                    return Ok(0);
                }
                if at_end {
                    it.optpos = 0;
                    ind += 1;
                }
                set(it, "OPTIND", &ind.to_string());
                set(it, var, &c.to_string());
                return Ok(0);
            }
        }
    }
}

/// `read [-r] [-s] [-p 提示] [-d 分隔符] [名字…]`。
fn read(it: &mut Interp, args: &[&str]) -> B {
    let mut raw = false;
    let mut silent = false;
    let mut prompt: Option<String> = None;
    let mut names: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-r" => raw = true,
            "-s" => silent = true,
            "-rs" | "-sr" => {
                raw = true;
                silent = true;
            }
            "-p" => {
                i += 1;
                prompt = Some(
                    args.get(i)
                        .ok_or("read: -p: option requires an argument")?
                        .to_string(),
                );
            }
            a if a.starts_with("-p") => prompt = Some(a[2..].to_string()),
            "--" => {}
            a if a.starts_with('-') && a.len() > 1 => {
                return Err(Fail::Usage(format!("read: {a}: invalid option"), 2))
            }
            a => names.push(a),
        }
        i += 1;
    }
    for n in &names {
        if !valid_name(n) {
            return Err(format!("read: `{n}': not a valid identifier").into());
        }
    }
    if let Some(p) = prompt {
        if it.fds.get(0).is_some_and(Fd::is_term) {
            it.errw(&p);
        }
    }
    let fd = it.fds.get(0).cloned().unwrap_or(Fd::Null);
    let (ctx, job) = (it.ctx.clone(), it.job.clone());
    if silent {
        job.m.lock().unwrap().noecho = true;
    }
    let mut line = String::new();
    let mut eof = false;
    let r = (|| -> Result<(), Flow> {
        loop {
            match fd.read(&ctx, &job, true)? {
                None => {
                    eof = true;
                    return Ok(());
                }
                Some(b) => {
                    let s = String::from_utf8_lossy(&b).into_owned();
                    let (s, had_nl) = match s.strip_suffix('\n') {
                        Some(x) => (x.to_string(), true),
                        None => (s, false),
                    };
                    // 不带 -r：行尾的 \ 接着读下一行
                    if !raw && s.ends_with('\\') && !s.ends_with("\\\\") && had_nl {
                        line.push_str(&s[..s.len() - 1]);
                        continue;
                    }
                    line.push_str(&s);
                    if !had_nl {
                        eof = true;
                    }
                    return Ok(());
                }
            }
        }
    })();
    if silent {
        job.m.lock().unwrap().noecho = false;
        if fd.is_term() && ctx.tty {
            it.errw("\n");
        }
    }
    r?;
    if eof && line.is_empty() {
        for n in &names {
            let _ = it.g.lock().unwrap().set(n, "");
        }
        return Ok(1);
    }
    // 去掉反斜杠转义（不带 -r）
    let unesc = |s: &str| -> String {
        if raw {
            return s.to_string();
        }
        let mut o = String::new();
        let mut esc = false;
        for c in s.chars() {
            if c == '\\' && !esc {
                esc = true;
                continue;
            }
            esc = false;
            o.push(c);
        }
        o
    };
    let ifs = {
        let g = it.g.lock().unwrap();
        g.vars
            .get("IFS")
            .map(|v| v.val.clone())
            .unwrap_or_else(|| " \t\n".into())
    };
    let mut g = it.g.lock().unwrap();
    if names.is_empty() {
        g.set("REPLY", &unesc(&line))?;
        return Ok(i32::from(eof));
    }
    // 按 IFS 分给各个名字，最后一个拿剩下的
    let is_ifs = |c: char| ifs.contains(c);
    let is_ws = |c: char| ifs.contains(c) && c.is_whitespace();
    let mut rest: &str = line.trim_start_matches(is_ws);
    for (k, n) in names.iter().enumerate() {
        if k + 1 == names.len() {
            let v = rest.trim_end_matches(is_ws);
            g.set(n, &unesc(v))?;
            break;
        }
        let end = rest.find(is_ifs).unwrap_or(rest.len());
        let (w, r) = rest.split_at(end);
        g.set(n, &unesc(w))?;
        let mut r = r.trim_start_matches(is_ws);
        if let Some(c) = r
            .chars()
            .next()
            .filter(|c| is_ifs(*c) && !c.is_whitespace())
        {
            r = r[c.len_utf8()..].trim_start_matches(is_ws);
        }
        rest = r;
    }
    Ok(i32::from(eof))
}

fn fg_bg(it: &mut Interp, name: &str, args: &[&str]) -> B {
    let ctx = it.ctx.clone();
    let (k, j) = {
        let jobs = ctx.jobs.lock().unwrap();
        let k = jobs
            .find(args.first().copied())
            .map_err(|e| format!("{name}: {e}"))?;
        if k == it.job.key {
            return Err(format!("{name}: no current job").into());
        }
        (k, jobs.map[&k].clone())
    };
    let (state, bg, num, text) = {
        let s = j.m.lock().unwrap();
        (s.state, s.bg, s.num, s.text.clone())
    };
    if state == JState::Done {
        return Err(format!("{name}: job has terminated").into());
    }
    if name == "bg" {
        if state == JState::Running && bg {
            it.errw(&format!("bg: job {num} already in background\n"));
            return Ok(0);
        }
        j.m.lock().unwrap().bg = true;
        resume_job(&ctx, &j);
        let mark = {
            let mut jobs = ctx.jobs.lock().unwrap();
            jobs.touch(k);
            jobs.mark(k)
        };
        j.m.lock().unwrap().report = false;
        it.out(&format!("[{num}]{mark} {text} &\n"))?;
        return Ok(0);
    }
    // fg：这个作业到前台，等它结束或者再被挂起
    {
        let mut s = j.m.lock().unwrap();
        s.bg = false;
        s.report = false;
    }
    ctx.jobs.lock().unwrap().recent.retain(|x| *x != k);
    it.out(&format!("{text}\n"))?;
    it.job.m.lock().unwrap().fg_target = Some(k);
    resume_job(&ctx, &j);
    ctx.notify();
    let r = (|| -> Result<i32, Flow> {
        loop {
            {
                let s = j.m.lock().unwrap();
                match s.state {
                    JState::Done => return Ok(s.status),
                    JState::Stopped(_) => return Ok(148),
                    JState::Running => {}
                }
            }
            it.job.poll(it.job.gen())?;
            let s = j.m.lock().unwrap();
            let _ = j.cv.wait_timeout(s, Duration::from_millis(20)).unwrap();
        }
    })();
    it.job.m.lock().unwrap().fg_target = None;
    let st = r?;
    if j.m.lock().unwrap().state == JState::Done {
        ctx.jobs.lock().unwrap().reap(k);
    }
    ctx.notify();
    Ok(st)
}

fn kill(it: &mut Interp, args: &[&str]) -> B {
    let mut sig = 15;
    let mut targets = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a == "-l" {
            let t: String = SIGNALS
                .iter()
                .map(|(n, k)| format!("{k}) SIG{n}\n"))
                .collect();
            it.out(&t)?;
            return Ok(0);
        }
        let s = if a == "-s" {
            i += 1;
            Some(*args.get(i).ok_or("kill: -s needs a signal name")?)
        } else if targets.is_empty() && a.starts_with('-') && a.len() > 1 {
            Some(&a[1..])
        } else {
            None
        };
        match s {
            Some(s) => {
                sig = crate::shell_exec::parse_signal(s)
                    .filter(|(_, k)| *k != 0)
                    .map(|(_, k)| k)
                    .ok_or_else(|| format!("kill: {s}: invalid signal specification"))?;
            }
            None => targets.push(a),
        }
        i += 1;
    }
    if targets.is_empty() {
        return Err("kill: usage: kill [-s sigspec | -signum] %job | pid ...".into());
    }
    let mut status = 0;
    let ctx = it.ctx.clone();
    for t in targets {
        let j = {
            let jobs = ctx.jobs.lock().unwrap();
            jobs.find(Some(t)).map(|k| jobs.map[&k].clone())
        };
        let j = match j {
            Ok(j) => j,
            Err(e) => {
                it.err(&format!("kill: {e}"));
                status = 1;
                continue;
            }
        };
        signal_job(&ctx, &j, sig);
        {
            let mut s = j.m.lock().unwrap();
            if matches!(sig, 19 | 20) {
                if s.num == 0 {
                    drop(s);
                    let n = ctx.jobs.lock().unwrap().next_num();
                    s = j.m.lock().unwrap();
                    s.num = n;
                }
                s.report = ctx.tty;
            } else if sig != 18 {
                s.bg = true;
                s.report = ctx.tty;
            } else {
                s.bg = true;
            }
        }
        if matches!(sig, 19 | 20) {
            stop_job(&ctx, &j, "");
            ctx.jobs.lock().unwrap().touch(j.key);
        }
        // 停掉的作业：等它的线程收尾，下一个提示符之前报告
        if !matches!(sig, 18 | 19 | 20) {
            let t0 = std::time::Instant::now();
            while j.m.lock().unwrap().state != JState::Done && t0.elapsed() < Duration::from_secs(2)
            {
                let has_trap = !j.m.lock().unwrap().sigs.is_empty();
                if has_trap {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    ctx.notify();
    Ok(status)
}

fn wait(it: &mut Interp, args: &[&str]) -> B {
    let ctx = it.ctx.clone();
    let targets: Vec<(u64, std::sync::Arc<crate::shell_exec::JobCtl>)> = {
        let jobs = ctx.jobs.lock().unwrap();
        if args.is_empty() {
            jobs.map
                .iter()
                .filter(|(k, _)| **k != it.job.key)
                .map(|(k, j)| (*k, j.clone()))
                .collect()
        } else {
            let mut v = Vec::new();
            for a in args {
                match jobs.find(Some(a)) {
                    Ok(k) => v.push((k, jobs.map[&k].clone())),
                    Err(e) => {
                        drop(jobs);
                        it.err(&format!("wait: {e}"));
                        return Ok(127);
                    }
                }
            }
            v
        }
    };
    let mut status = 0;
    it.job.m.lock().unwrap().waiting = true;
    let r = wait_for(it, &targets, &mut status);
    it.job.m.lock().unwrap().waiting = false;
    r?;
    if args.is_empty() {
        status = 0;
    }
    // 非交互式时等完就拿掉（交互式的留到下一个提示符报告 Done）
    if !ctx.tty {
        let mut jobs = ctx.jobs.lock().unwrap();
        for (k, j) in &targets {
            if j.m.lock().unwrap().state == JState::Done {
                jobs.reap(*k);
            }
        }
    }
    Ok(status)
}

type Targets = [(u64, std::sync::Arc<crate::shell_exec::JobCtl>)];

fn wait_for(it: &mut Interp, targets: &Targets, status: &mut i32) -> Result<(), Flow> {
    for (_, j) in targets {
        loop {
            {
                let s = j.m.lock().unwrap();
                match s.state {
                    JState::Done => {
                        *status = s.status;
                        break;
                    }
                    JState::Stopped(_) => {
                        *status = 148;
                        break;
                    }
                    JState::Running => {}
                }
            }
            it.job.poll(it.job.gen())?;
            let s = j.m.lock().unwrap();
            let _ = j.cv.wait_timeout(s, Duration::from_millis(20)).unwrap();
        }
    }
    Ok(())
}

/// `sh -c 命令 [$0 参数…]`、`sh 文件 [参数…]`、`sh`（从标准输入读脚本）：新的 shell，只继承 export 的变量。
fn sh(it: &mut Interp, args: &[&str]) -> B {
    let mut opts = crate::shell_exec::Opts::default();
    let mut i = 0;
    let mut cmd: Option<String> = None;
    while i < args.len() {
        let a = args[i];
        if a == "-c" {
            i += 1;
            cmd = Some(
                args.get(i)
                    .ok_or(Fail::Usage("sh: -c: option requires an argument".into(), 2))?
                    .to_string(),
            );
            i += 1;
            break;
        }
        if a == "--" {
            i += 1;
            break;
        }
        if let Some(l) = a.strip_prefix('-').filter(|l| !l.is_empty()) {
            for c in l.chars() {
                match c {
                    'e' => opts.errexit = true,
                    'u' => opts.nounset = true,
                    'x' => opts.xtrace = true,
                    'f' => opts.noglob = true,
                    'c' => {
                        i += 1;
                        cmd = Some(
                            args.get(i)
                                .ok_or(Fail::Usage(
                                    "sh: -c: option requires an argument".into(),
                                    2,
                                ))?
                                .to_string(),
                        );
                    }
                    's' => {}
                    c => return Err(Fail::Usage(format!("sh: -{c}: invalid option"), 2)),
                }
            }
            i += 1;
            if cmd.is_some() {
                break;
            }
            continue;
        }
        break;
    }
    let rest: Vec<String> = args[i..].iter().map(|s| s.to_string()).collect();
    let (src, arg0, params) = match cmd {
        Some(c) => {
            let arg0 = rest.first().cloned().unwrap_or_else(|| "sh".into());
            (c, arg0, rest.iter().skip(1).cloned().collect())
        }
        None if !rest.is_empty() => {
            let p = it.path(&rest[0]);
            let src = it
                .ctx
                .read_file(&p)
                .map_err(|e| Fail::Usage(format!("sh: {}: {e}", rest[0]), 127))?;
            (src, rest[0].clone(), rest[1..].to_vec())
        }
        None => {
            let fd = it.fds.get(0).cloned().unwrap_or(Fd::Null);
            if fd.is_term() {
                return Err(
                    "sh: an interactive shell is already running here (use sh -c CMD or sh FILE)"
                        .into(),
                );
            }
            let src = fd.read_all(&it.ctx.clone(), &it.job.clone())?;
            (src, "sh".into(), Vec::new())
        }
    };
    Ok(run_script(it, &src, &arg0, params, opts)?)
}

/// 新的 shell 跑一段脚本（`sh -c`、`sh 文件`，`kubectl exec POD -- sh -c …` 也是它）：
/// 只继承 export 的变量、当前目录，跑完跑它的 EXIT trap。
pub fn run_script(
    it: &mut Interp,
    src: &str,
    arg0: &str,
    params: Vec<String>,
    opts: crate::shell_exec::Opts,
) -> Result<i32, Flow> {
    let mut sub = it.subshell();
    {
        let mut g = sub.g.lock().unwrap();
        g.vars.retain(|_, v| v.exported);
        g.funcs.clear();
        g.traps.clear();
        g.opts = opts;
    }
    sub.interactive = false;
    sub.arg0 = arg0.into();
    sub.args = params;
    sub.status = 0;
    let l = match sub.parse(src) {
        Ok(l) => l,
        Err(e) => {
            sub.err(&format!("{arg0}: {e}"));
            return Ok(2);
        }
    };
    let r = sub.run_list(&l);
    let r = match r {
        Ok(s) => Ok(s),
        Err(Flow::Exit(c)) => Ok(c),
        Err(Flow::Abort) => Ok(1),
        Err(Flow::Return(c)) => Ok(c),
        Err(Flow::Break(_)) | Err(Flow::Continue(_)) => Ok(sub.status),
        Err(f) => Err(f),
    };
    if let Ok(c) = r {
        sub.status = c;
    }
    match sub.run_trap("EXIT") {
        Err(Flow::Exit(c)) => Ok(c),
        Err(f @ Flow::Killed(_)) => Err(f),
        _ => r,
    }
}

#[allow(dead_code)]
fn lit(s: &str) -> String {
    aslit(s)
}
