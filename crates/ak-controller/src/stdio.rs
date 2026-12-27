//! Pod 的实时输出和标准输入（`kubectl exec -i/-t`、`attach -i`、`logs -f`）。
//!
//! - 输出：节点上的 agent 在程序调工具之前和每 4096 条指令时把新的输出发上来（`OUT task=N text=…`），
//!   控制面记在 [`Stdio::live`] 里；exec / attach / `logs -f` 按自己读到的位置往外送。Pod 跑完时
//!   `RESULT` 带着完整输出，`live` 总是它的前缀。只有被要求的任务才实时发（RUN 带 `stream=1`，
//!   或者跑着的时候控制面发 `STREAM task=N`），平时的 Pod 不多占链路。
//! - 输入：程序调 `stdin@` 时节点发 `READ task=N`，控制面有一整行（或者输入已经结束）就回
//!   `ANSWER`，否则记下来，等 exec / attach 的客户端送来数据再回。Pod 规格里没写 `stdin: true`、
//!   也不是 `exec -i` 的伴随 Pod 时，`stdin@` 马上读到结束。
use crate::state::{Phase, State};

/// 一个任务的实时输出和输入缓冲。
#[derive(Debug, Default)]
pub struct Stdio {
    /// 到目前为止送上来的输出
    pub live: String,
    /// 已经让节点实时发输出
    pub streaming: bool,
    /// 还没被程序读走的输入
    pub input: Vec<u8>,
    /// 任务结束时没读走的输入
    pub left: Vec<u8>,
    /// 输入结束了（客户端关了 stdin）
    pub eof: bool,
    /// 程序在等一行输入（节点发了 READ，还没回）
    pub waiting: bool,
    /// 等的是按键（`key@`）：有多少字节就回多少，不等换行
    pub key: bool,
    /// 程序设的终端模式和 kubectl 报上来的终端大小（见 `pty.rs`）
    pub tty: Tty,
    /// `live` 里有多少字节是控制面加进去的模型流式输出（不在程序的输出里）：
    /// 任务结束后 `logs -f` 从程序输出的哪里接着发要减掉它
    pub model: usize,
}

/// 终端状态：程序用 `tty!` 改模式，kubectl 的 resize 通道改大小。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tty {
    /// 原始模式：按键原样逐个送给程序，不回显，Ctrl-C 也是按键
    pub raw: bool,
    /// 按行编辑时回显
    pub echo: bool,
    pub cols: u16,
    pub rows: u16,
}

impl Default for Tty {
    fn default() -> Tty {
        Tty {
            raw: false,
            echo: true,
            cols: 80,
            rows: 24,
        }
    }
}

/// 程序的 `tty!`：`raw` / `cooked` / `echo` / `noecho`。
pub fn set_mode(s: &mut State, id: u64, mode: &str) -> Result<(), String> {
    let t = &mut s.stdio.entry(id).or_default().tty;
    match mode {
        "raw" => t.raw = true,
        "cooked" => {
            t.raw = false;
            t.echo = true;
        }
        "echo" => t.echo = true,
        "noecho" => t.echo = false,
        o => {
            return Err(format!(
                "tty!: unknown mode {o:?} (raw, cooked, echo, noecho)"
            ))
        }
    }
    Ok(())
}

/// kubectl 报上来的终端大小（resize 通道）。
pub fn resize(s: &mut State, id: u64, cols: u16, rows: u16) {
    let t = &mut s.stdio.entry(id).or_default().tty;
    if cols > 0 && rows > 0 {
        t.cols = cols;
        t.rows = rows;
    }
}

/// 程序没读走的输入（shell 在命令结束时收回来，当作下一条命令；和真终端里提前敲的字一样）。
pub fn take_input(s: &mut State, id: u64) -> Vec<u8> {
    s.stdio
        .get_mut(&id)
        .map(|x| {
            let mut v = std::mem::take(&mut x.left);
            v.append(&mut x.input);
            v
        })
        .unwrap_or_default()
}

/// 程序正在用 `key@` 等一个按键。
pub fn wants_key(s: &State, id: u64) -> bool {
    s.stdio.get(&id).is_some_and(|x| x.waiting && x.key)
}

pub fn tty(s: &State, id: u64) -> Tty {
    s.stdio.get(&id).map(|x| x.tty).unwrap_or_default()
}

/// 实时输出最多攒这么多（再多的部分等 Pod 跑完从完整输出里拿）
const MAX_LIVE: usize = 256 * 1024;
/// 输入最多攒这么多
const MAX_INPUT: usize = 1 << 20;

/// 要这个任务的实时输出：还没开始跑的，RUN 时带 `stream=1`；跑着的，马上发 `STREAM`。
pub fn want_stream(s: &mut State, id: u64) {
    let Some(t) = s.tasks.get(&id) else { return };
    let (running, node) = (t.phase == Phase::Running, t.node.clone());
    let st = s.stdio.entry(id).or_default();
    if st.streaming {
        return;
    }
    st.streaming = true;
    if running {
        if let Some(n) = node.as_ref().and_then(|n| s.nodes.get(n)) {
            n.send(ak_proto::Line::new("STREAM").num("task", id).finish());
        }
    }
}

/// 作业控制：让节点挂起（`STOP`）或者接着跑（`CONT`）这个任务（shell 里的 Ctrl-Z、`fg`、`bg`）。
/// 任务已经在节点上跑才发得出去，返回发了没有；还没开始跑的由调用方等它跑起来再发。
pub fn signal(s: &State, id: u64, verb: &str) -> bool {
    let Some(t) = s.tasks.get(&id) else {
        return false;
    };
    if t.phase != Phase::Running {
        return false;
    }
    t.node
        .as_ref()
        .and_then(|n| s.nodes.get(n))
        .is_some_and(|n| n.send(ak_proto::Line::new(verb).num("task", id).finish()))
}

/// 程序在等终端输入（`stdin@` / `key@`）。
pub fn wants_input(s: &State, id: u64) -> bool {
    s.stdio.get(&id).is_some_and(|x| x.waiting)
}

/// RUN 要不要带 `stream=1`。
pub fn run_streams(s: &State, id: u64) -> bool {
    // OCI 镜像的容器总是实时送输出（长期跑的服务，kubectl logs 要看得到跑到现在的输出）
    s.stdio.get(&id).is_some_and(|x| x.streaming)
        || s.tasks
            .get(&id)
            .is_some_and(|t| t.spec.stdin || t.spec.image.is_some())
}

/// 任务（重新）开始跑：上一次的输出和输入不要了，是否实时发留着。
pub fn reset(s: &mut State, id: u64) {
    if let Some(x) = s.stdio.get_mut(&id) {
        x.live.clear();
        x.waiting = false;
    }
}

/// 正在跑的任务到现在为止的实时输出（镜像容器的 `kubectl logs`）。
pub fn live(s: &State, id: u64) -> Option<&str> {
    s.stdio.get(&id).map(|x| x.live.as_str())
}

/// 节点送上来的一段输出（`OUT`）。
pub fn on_out(s: &mut State, id: u64, text: &str) {
    if !s.tasks.contains_key(&id) {
        return;
    }
    let x = s.stdio.entry(id).or_default();
    if x.live.len() + text.len() <= MAX_LIVE {
        x.live.push_str(text);
    }
}

/// 节点上的程序要一行输入（`READ`），`key` 时要按键（`READ mode=key`）。
pub fn on_read(s: &mut State, id: u64, key: bool) {
    let wants_input = s.tasks.get(&id).is_some_and(|t| t.spec.stdin);
    let x = s.stdio.entry(id).or_default();
    if !wants_input {
        x.eof = true;
    }
    x.waiting = true;
    x.key = key;
    pump(s, id);
}

/// 客户端送来的输入。
pub fn push(s: &mut State, id: u64, data: &[u8]) {
    let x = s.stdio.entry(id).or_default();
    if x.input.len() + data.len() > MAX_INPUT {
        return;
    }
    x.input.extend_from_slice(data);
    pump(s, id);
}

/// 客户端关了 stdin。
pub fn close(s: &mut State, id: u64) {
    s.stdio.entry(id).or_default().eof = true;
    pump(s, id);
}

/// 程序在等、手上有一整行（或者输入结束了）：回给节点。
fn pump(s: &mut State, id: u64) {
    let Some(x) = s.stdio.get_mut(&id) else {
        return;
    };
    if !x.waiting {
        return;
    }
    // 原始模式下回车是 \r
    let raw = x.tty.raw;
    let line = match x
        .input
        .iter()
        .position(|b| *b == b'\n' || (raw && *b == b'\r'))
    {
        _ if x.key && !x.input.is_empty() => {
            let n = key_len(&x.input);
            x.input.drain(..n).collect::<Vec<u8>>()
        }
        Some(k) => x.input.drain(..=k).collect::<Vec<u8>>(),
        None if x.eof => std::mem::take(&mut x.input),
        None => return,
    };
    x.waiting = false;
    let text = String::from_utf8_lossy(&line).into_owned();
    if let Some(n) = s
        .tasks
        .get(&id)
        .and_then(|t| t.node.as_ref())
        .and_then(|n| s.nodes.get(n))
    {
        n.send(
            ak_proto::Line::new("ANSWER")
                .num("task", id)
                .text("text", &text)
                .finish(),
        );
    }
}

/// 一个按键占几个字节：转义序列（方向键之类的 `ESC [ … 字母`、`ESC O 字母`）、`ESC 字符`、
/// 或者一个 UTF-8 字符。
pub fn key_len(b: &[u8]) -> usize {
    match b {
        [] => 0,
        [0x1b, b'[' | b'O', rest @ ..] => rest
            .iter()
            .position(|c| (0x40..=0x7e).contains(c))
            .map(|i| i + 3)
            .unwrap_or(b.len()),
        [0x1b, c, ..] if *c != 0x1b => 1 + key_len(&b[1..]).max(1),
        [c, ..] => {
            let n = match c {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 1,
            };
            n.min(b.len())
        }
    }
}

/// 读这个任务的输出：(从 `from` 起新来的部分, 任务结束了吗, 成功吗, 失败原因)。
/// 跑完了就从完整输出里拿剩下的。
pub fn read_out(s: &State, id: u64, from: usize) -> Option<(String, bool, bool, String)> {
    let t = s.tasks.get(&id)?;
    if t.phase.finished() {
        let skip = s.stdio.get(&id).map(|x| x.model).unwrap_or(0);
        let rest = t
            .output
            .get(from.saturating_sub(skip)..)
            .unwrap_or("")
            .to_string();
        let why = if t.reason.is_empty() {
            "task error".to_string()
        } else {
            t.reason.clone()
        };
        return Some((rest, true, t.phase == Phase::Succeeded, why));
    }
    let live = s.stdio.get(&id).map(|x| x.live.as_str()).unwrap_or("");
    Some((
        live.get(from..).unwrap_or("").to_string(),
        false,
        false,
        String::new(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(key_len(b"xy"), 1);
        assert_eq!(key_len(b"\x1b[Ax"), 3);
        assert_eq!(key_len(b"\x1b[3~"), 4);
        assert_eq!(key_len(b"\x1bOP"), 3);
        assert_eq!(key_len("你好".as_bytes()), 3);
        assert_eq!(key_len(b"\x1bx"), 2);
        assert_eq!(key_len(b"\x1b"), 1);
    }

    #[test]
    fn input_lines_answer_waiting_reads() {
        let mut s = State::default();
        let id = s
            .create_pod(
                crate::state::Meta {
                    name: "p".into(),
                    namespace: "default".into(),
                    ..Default::default()
                },
                crate::state::TaskSpec {
                    src: "x".into(),
                    fuel: 10,
                    stdin: true,
                    ..Default::default()
                },
            )
            .unwrap();
        // 没有节点也照样记账：先等，再送半行、补全一行
        on_read(&mut s, id, false);
        push(&mut s, id, b"ab");
        assert!(s.stdio[&id].waiting);
        push(&mut s, id, b"c\nde");
        assert!(!s.stdio[&id].waiting);
        assert_eq!(s.stdio[&id].input, b"de");
        // 输入结束：剩下的半行，再读就是空的
        close(&mut s, id);
        on_read(&mut s, id, false);
        assert!(s.stdio[&id].input.is_empty() && !s.stdio[&id].waiting);
        on_read(&mut s, id, false);
        assert!(!s.stdio[&id].waiting);
        // key@：不等换行，有多少给多少
        s.stdio.get_mut(&id).unwrap().eof = false;
        on_read(&mut s, id, true);
        push(&mut s, id, b"\x1b[A");
        assert!(!s.stdio[&id].waiting && s.stdio[&id].input.is_empty());
        // 终端模式和大小
        assert!(set_mode(&mut s, id, "raw").is_ok() && tty(&s, id).raw);
        assert!(set_mode(&mut s, id, "bogus").is_err());
        resize(&mut s, id, 120, 40);
        assert_eq!((tty(&s, id).cols, tty(&s, id).rows), (120, 40));
        // 实时输出攒在 live 里，跑完从完整输出里拿剩下的
        on_out(&mut s, id, "hel");
        assert_eq!(read_out(&s, id, 1).unwrap().0, "el");
        let t = s.tasks.get_mut(&id).unwrap();
        t.phase = Phase::Succeeded;
        t.output = "hello\n".into();
        let (rest, done, ok, _) = read_out(&s, id, 3).unwrap();
        assert_eq!((rest.as_str(), done, ok), ("lo\n", true, true));
    }
}
