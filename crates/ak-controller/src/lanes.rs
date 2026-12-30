//! 一个任务里并发的“线”（AgentScript 的 `par`、模型一轮里并行的几个工具调用）发来的请求。
//!
//! 节点上同一个任务的几条线同时在等控制面的回答，回答只带 `task=` 分不清是给哪条线的。所以线发的请求
//! 多带一个 `lane=<k>`，控制面回答时原样带上（`ANSWER task=… lane=k`，等模型时的 `KEEPALIVE`、
//! 线里的 `agent` 的 `TOOLCALL` 也带），节点按它放进那条线的信箱。处理器不用一个个改：
//!
//! - 网关处理一条带 `lane=` 的请求时，在这个线程里记下“当前是 (任务, 线)”（[`with`]）：处理器当场经
//!   [`crate::state::Node::send`] / `send_after_commit` 发出的回答自动带上 `lane=`（[`tag_current`]）；
//! - 处理器拿到的 `tx` 换成一个转发的通道（[`wrap`]）：处理器存起来、在别的线程里晚一点用它发的回答也带上；
//! - 少数回答是在别的事件里按记录发的（Service 调用的被调用方跑完、转给服务型 Pod 的请求有了结果、
//!   人工批准有了决定）：建记录时 [`remember`]，发回答时 [`recall`]。
//!
//! 老的节点不发 `lane=`，一切照旧。
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::Mutex;

thread_local! {
    static CURRENT: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
}

/// 按记录晚一点发的回答：记录的键 → (任务, 线)
static LATE: Mutex<BTreeMap<String, (u64, u64)>> = Mutex::new(BTreeMap::new());

/// 这条请求是哪个任务的哪条线发的（没有 `lane=` 或是 0 时是 None）
pub fn of(m: &ak_proto::Msg) -> Option<(u64, u64)> {
    let lane = m.get_u64("lane").filter(|k| *k > 0)?;
    Some((m.get_u64("task")?, lane))
}

/// 处理这条请求时记下当前的线
pub fn with<R>(lane: Option<(u64, u64)>, f: impl FnOnce() -> R) -> R {
    let old = CURRENT.with(|c| c.replace(lane));
    let r = f();
    CURRENT.with(|c| c.set(old));
    r
}

/// 当前在处理哪条线的请求
pub fn current() -> Option<(u64, u64)> {
    CURRENT.with(|c| c.get())
}

/// 给这条线的回答带上 `lane=`：只管 `ANSWER` / `KEEPALIVE` / `TOOLCALL`，`task=` 要对得上，已经带了的不动
pub fn tag(line: String, task: u64, lane: u64) -> String {
    let Some(m) = ak_proto::Msg::parse(&line) else {
        return line;
    };
    if !matches!(m.verb, "ANSWER" | "KEEPALIVE" | "TOOLCALL")
        || m.get_u64("task") != Some(task)
        || m.get("lane").is_some()
    {
        return line;
    }
    let body = line.trim_end_matches('\n');
    format!("{body} lane={lane}\n")
}

/// 当前线程在处理线的请求时给回答带上 `lane=`
pub fn tag_current(line: String) -> String {
    match current() {
        Some((task, lane)) => tag(line, task, lane),
        None => line,
    }
}

/// 给处理器的发送通道：经它发的回答带上 `lane=` 再交给节点的连接。没有线时就是原来的通道
pub fn wrap(tx: &mpsc::Sender<String>, lane: Option<(u64, u64)>) -> mpsc::Sender<String> {
    let Some((task, k)) = lane else {
        return tx.clone();
    };
    let (wtx, wrx) = mpsc::channel::<String>();
    let out = tx.clone();
    // 处理器把通道的拷贝都扔掉以后这个线程就结束
    std::thread::spawn(move || {
        for line in wrx {
            if out.send(tag(line, task, k)).is_err() {
                break;
            }
        }
    });
    wtx
}

/// 建一条以后才回答的记录（键像 `call:<被调用方>`）时，记下当前的线
pub fn remember(key: String) {
    if let Some(l) = current() {
        LATE.lock().unwrap().insert(key, l);
    }
}

/// 按记录发回答：建记录时记下了线就带上 `lane=`
pub fn recall(key: &str, line: String) -> String {
    match LATE.lock().unwrap().remove(key) {
        Some((task, lane)) => tag(line, task, lane),
        None => line,
    }
}

/// 同上，但记录还要再用（批准的决定可能再发一遍）
pub fn peek(key: &str, line: String) -> String {
    match LATE.lock().unwrap().get(key).copied() {
        Some((task, lane)) => tag(line, task, lane),
        None => line,
    }
}

/// 记录不再用了（批准过期删掉）
pub fn forget(key: &str) {
    LATE.lock().unwrap().remove(key);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_carry_the_lane() {
        let a = ak_proto::Line::new("ANSWER")
            .num("task", 7)
            .text("text", "x")
            .finish();
        let t = tag(a.clone(), 7, 3);
        let m = ak_proto::Msg::parse(&t).unwrap();
        assert_eq!(m.get_u64("lane"), Some(3));
        assert_eq!(m.get_text("text").as_deref(), Some("x"));
        assert!(t.ends_with('\n'));
        // 别的任务、别的动词、已经带了的：不动
        assert_eq!(tag(a.clone(), 8, 3), a);
        let run = ak_proto::Line::new("RUN").num("task", 7).finish();
        assert_eq!(tag(run.clone(), 7, 3), run);
        assert_eq!(tag(t.clone(), 7, 5), t);
        // 当前线程记下的线
        let r = with(Some((7, 2)), || tag_current(a.clone()));
        assert_eq!(ak_proto::Msg::parse(&r).unwrap().get_u64("lane"), Some(2));
        assert_eq!(tag_current(a.clone()), a);
        // 记录
        with(Some((7, 4)), || remember("call:99".into()));
        remember("call:100".into());
        let r = recall("call:99", a.clone());
        assert_eq!(ak_proto::Msg::parse(&r).unwrap().get_u64("lane"), Some(4));
        assert_eq!(recall("call:99", a.clone()), a);
        assert_eq!(recall("call:100", a.clone()), a);
        // 包起来的通道
        let (tx, rx) = mpsc::channel();
        let w = wrap(&tx, Some((7, 6)));
        w.send(a.clone()).unwrap();
        let got = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(ak_proto::Msg::parse(&got).unwrap().get_u64("lane"), Some(6));
        let plain = wrap(&tx, None);
        plain.send(a.clone()).unwrap();
        assert_eq!(rx.recv().unwrap(), a);
        assert_eq!(of(&ak_proto::Msg::parse(&t).unwrap()), Some((7, 3)));
        assert_eq!(of(&ak_proto::Msg::parse(&a).unwrap()), None);
    }
}
