//! 检查点和幂等键（Pod 的 `spec.agent.checkpoint: true`）。
//!
//! 节点在每次工具调用成功之后发 `CKPT`：虚拟机的完整状态（栈、命名值、循环、异常处理、程序计数器、
//! 输出、燃料）、这是第几次调用（`seq`）、每种工具的调用次数（预算用）。控制面只留最新的一个
//! （持久化、随高可用复制）。Pod 因为节点掉线等原因重新调度时，RUN 带上 `resume=` 检查点，
//! 新节点从那里接着跑，不从头来。
//!
//! 有副作用的工具（`kv!`、`notify`、`call`、非 GET 的 `api` / `http`、`tcp`、`udp`、`file!`……）
//! 调用前节点先发 `BEGIN 编号`，做完发 `DONE 编号 结果`。控制面按 (Pod, 编号) 记在日志里：
//! 恢复后重放到一个已经做完的编号时直接回缓存的结果，不再做一遍；开始了但没报告结果的
//! （节点在调用中途掉了）回“结果未知”的错误，程序可以用 `try` 接住自己决定，绝不悄悄重做。
//! 检查点覆盖的编号（≤ 检查点的 seq）不会再被问到，日志里删掉。
use crate::json::{Json, Obj};
use crate::state::{unix_now, Phase, State};
use ak_proto::{Line, Msg};
use std::collections::BTreeMap;

/// 缓存结果的上限：更大的结果不缓存，重放到这里算“结果未知”
pub const MAX_CACHED: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    /// 来自 Pod 的第几次运行
    pub run: u64,
    pub seq: u64,
    pub counts: String,
    pub state: String,
    pub node: String,
    pub ts: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub tool: String,
    /// 在 Pod 的第几次运行里开始的
    pub run: u64,
    /// 做完了：(成功, 结果或错误)
    pub done: Option<(bool, String)>,
}

/// 一个 Pod 的调用日志：编号 → 调用
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Journal {
    pub calls: BTreeMap<u64, Call>,
}

fn running_here(s: &State, task: u64, node: &str) -> Option<u64> {
    s.tasks
        .get(&task)
        .filter(|t| t.phase == Phase::Running && t.node.as_deref() == Some(node))
        .filter(|t| t.spec.agent.checkpoint)
        .map(|t| u64::from(t.attempts))
}

/// 拼不出来、没用上的增量检查点（测试和指标用）
pub static DELTA_MISSED: std::sync::Mutex<u64> = std::sync::Mutex::new(0);

/// `CKPT task= run= seq= counts= state=`（整份），或者 `base= blen= mid= sum=`（增量）
pub fn on_ckpt(s: &mut State, node: &str, m: &Msg) {
    let Some(task) = m.get_u64("task") else {
        return;
    };
    let Some(run) = running_here(s, task, node) else {
        return;
    };
    // 旧一次运行发来的不要（Pod 已经在别处重跑了）
    if m.get_u64("run").is_some_and(|r| r != run) {
        return;
    }
    let seq = m.get_u64("seq").unwrap_or(0);
    if s.checkpoints
        .get(&task)
        .is_some_and(|c| c.run == run && c.seq >= seq)
    {
        return;
    }
    // 增量的检查点（base= blen= mid= sum=，见 ak_proto::delta）：按手里的那一份拼出来，对不上就不要
    // （留着原来那个更早的检查点；节点每隔几次发一次整份）
    let state = match m.get_text("state") {
        Some(st) => st,
        None => {
            let base = m.get_u64("base");
            let prev = s
                .checkpoints
                .get(&task)
                .filter(|c| c.run == run && Some(c.seq) == base)
                .filter(|c| Some(c.state.len() as u64) == m.get_u64("blen"));
            let built = prev.and_then(|c| {
                ak_proto::delta::apply_obj(&c.state, &m.get_text("mid").unwrap_or_default())
            });
            match built {
                Some(st) if Some(ak_proto::delta::fnv64(&st)) == m.get_u64("sum") => st,
                _ => {
                    *DELTA_MISSED.lock().unwrap() += 1;
                    return;
                }
            }
        }
    };
    s.checkpoints.insert(
        task,
        Checkpoint {
            run,
            seq,
            counts: m.get_text("counts").unwrap_or_default(),
            state,
            node: node.to_string(),
            ts: unix_now(),
        },
    );
    // 检查点以前的调用不会再被问到
    if s.journal
        .get(&task)
        .is_some_and(|j| j.calls.keys().next().is_some_and(|k| *k <= seq))
    {
        if let Some(j) = s.journal.get_mut(&task) {
            j.calls.retain(|k, _| *k > seq);
        }
    }
}

/// `BEGIN task= seq= tool=`：回 `new`、`ok\n结果` / `err\n错误`，或者“结果未知”的错误。
/// 记录先提交（高可用时复制给多数副本）再回答，节点拿到 `new` 时这条记录已经不会丢。
pub fn on_begin(s: &mut State, node: &str, m: &Msg) {
    let Some(task) = m.get_u64("task") else {
        return;
    };
    let seq = m.get_u64("seq").unwrap_or(0);
    let tool = m.get("tool").unwrap_or("?").to_string();
    let l = Line::new("ANSWER").num("task", task);
    let Some(run) = running_here(s, task, node) else {
        if let Some(n) = s.nodes.get(node) {
            n.send(l.text("error", "task is not running on this node").finish());
        }
        return;
    };
    let prev = s
        .journal
        .get(&task)
        .and_then(|j| j.calls.get(&seq))
        .cloned();
    let answer = match prev {
        Some(Call {
            done: Some((ok, text)),
            ..
        }) => l.text(
            "text",
            &format!("{}\n{text}", if ok { "ok" } else { "err" }),
        ),
        // 同一次运行又问一遍（控制面换了主副本，节点重发）：接着做
        Some(c) if c.run == run => l.text("text", "new"),
        // 模型的 agent / chat：harness 自己按（任务、编号、内容）认请求，没做完的从持久状态接着做、
        // 做完的回保存的答案，所以 Pod 重新调度以后再发一遍是安全的（工具调用的“结果未知”在 harness 里判断）
        Some(c) if harness_run(s, task, seq, &c.tool) => {
            if let Some(x) = s.journal.get_mut(&task).and_then(|j| j.calls.get_mut(&seq)) {
                x.run = run;
            }
            l.text("text", "new")
        }
        Some(c) => {
            let obj = s.tasks.get(&task).map(crate::state::ObjRef::pod);
            s.event_for(
                obj,
                node,
                "checkpoint",
                "call.outcome-unknown",
                &format!("call #{seq} ({}) started on run {} and never reported its result; not repeating it", c.tool, c.run),
            );
            l.text(
                "error",
                &format!(
                    "outcome unknown: call #{seq} ({}) was started before the pod was rescheduled and did not report a result; it is not repeated",
                    c.tool
                ),
            )
        }
        None => {
            s.journal.entry(task).or_default().calls.insert(
                seq,
                Call {
                    tool,
                    run,
                    done: None,
                },
            );
            l.text("text", "new")
        }
    };
    s.send_after_commit(node, answer.finish());
}

/// harness 里有这个任务这个编号的 agent / chat 请求
fn harness_run(s: &State, task: u64, seq: u64, tool: &str) -> bool {
    // 委派和请求 / 回答也能接着等（子 Pod、回信地址按调用编号定）
    if crate::agentbus::resumable(s, task, seq, tool) {
        return true;
    }
    let verb = match tool {
        "agent" => "AGENT",
        "chat" | "chat-sys" | "chat-reset" => "CHAT",
        _ => return false,
    };
    s.model_runs
        .get(&(task, verb.to_string()))
        .is_some_and(|r| r.seq == Some(seq))
}

/// `DONE task= seq= status= text=`
pub fn on_done(s: &mut State, node: &str, m: &Msg) {
    let Some(task) = m.get_u64("task") else {
        return;
    };
    if running_here(s, task, node).is_none() {
        return;
    }
    let seq = m.get_u64("seq").unwrap_or(0);
    let text = m.get_text("text").unwrap_or_default();
    if text.len() > MAX_CACHED {
        return;
    }
    let ok = m.get("status") == Some("ok");
    if let Some(j) = s.journal.get_mut(&task) {
        if let Some(c) = j.calls.get_mut(&seq) {
            c.done = Some((ok, text));
        }
    }
}

/// RUN 里的检查点字段（Pod 开了检查点时）
pub fn run_fields(s: &State, t: &crate::state::Task, mut line: Line) -> Line {
    // 跨 Pod、按时间窗的工具配额（toolquota.rs）：节点要先问控制面的工具
    line = crate::toolquota::run_fields(s, t, line);
    // L2 沙箱（`runtimeClassName: l2`）里的任务也做：guest 里的虚拟机自己序列化成同样的检查点；
    // 别的运行时和服务型 Pod 不做
    let other_runtime = t.spec.runtime.as_deref().is_some_and(|r| r != "l2");
    if !t.spec.agent.checkpoint || other_runtime || !t.spec.ports.is_empty() {
        return line;
    }
    line = line.kv("ckpt", "1");
    if let Some(c) = s.checkpoints.get(&t.id) {
        line = line
            .num("seq", c.seq)
            .text("counts", &c.counts)
            .text("resume", &c.state);
    }
    line
}

/// Pod 结束或删掉：检查点和日志都不要了
pub fn forget(s: &mut State, task: u64) {
    s.checkpoints.remove(&task);
    s.journal.remove(&task);
}

// ------------------------------------------------------------------ 持久化

pub fn ckpt_json(id: &u64, c: &Checkpoint) -> String {
    Obj::new()
        .n("task", *id)
        .n("run", c.run)
        .n("seq", c.seq)
        .s("counts", &c.counts)
        .s("state", &c.state)
        .s("node", &c.node)
        .n("ts", c.ts)
        .finish()
}

pub fn restore_ckpt(s: &mut State, j: &Json) -> Result<(), String> {
    let n = |k: &str| j.get(k).and_then(Json::u64).unwrap_or(0);
    let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    s.checkpoints.insert(
        n("task"),
        Checkpoint {
            run: n("run"),
            seq: n("seq"),
            counts: g("counts"),
            state: g("state"),
            node: g("node"),
            ts: n("ts"),
        },
    );
    Ok(())
}

pub fn journal_json(id: &u64, j: &Journal) -> String {
    let calls = crate::json::arr(j.calls.iter().map(|(seq, c)| {
        let o = Obj::new().n("seq", *seq).s("tool", &c.tool).n("run", c.run);
        match &c.done {
            Some((ok, text)) => o.b("ok", *ok).s("result", text).finish(),
            None => o.finish(),
        }
    }));
    Obj::new().n("task", *id).raw("calls", &calls).finish()
}

pub fn restore_journal(s: &mut State, j: &Json) -> Result<(), String> {
    let task = j.get("task").and_then(Json::u64).ok_or("journal.task")?;
    let mut out = Journal::default();
    for c in j.get("calls").and_then(Json::arr).unwrap_or(&[]) {
        let seq = c.get("seq").and_then(Json::u64).unwrap_or(0);
        let done = c.get("ok").and_then(Json::bool).map(|ok| {
            (
                ok,
                c.get("result")
                    .and_then(Json::str)
                    .unwrap_or("")
                    .to_string(),
            )
        });
        out.calls.insert(
            seq,
            Call {
                tool: c.get("tool").and_then(Json::str).unwrap_or("").into(),
                run: c.get("run").and_then(Json::u64).unwrap_or(0),
                done,
            },
        );
    }
    s.journal.insert(task, out);
    Ok(())
}

/// API 的视图（不带状态本身，只有大小）
pub fn summary_json(s: &State, id: u64) -> Option<String> {
    let c = s.checkpoints.get(&id)?;
    let pending = s
        .journal
        .get(&id)
        .map(|j| j.calls.values().filter(|c| c.done.is_none()).count())
        .unwrap_or(0);
    Some(
        Obj::new()
            .n("task", id)
            .n("run", c.run)
            .n("seq", c.seq)
            .s("node", &c.node)
            .n("bytes", c.state.len())
            .n("ts", c.ts)
            .n("unfinishedCalls", pending)
            .finish(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Meta, TaskSpec};

    #[test]
    fn begin_done_and_resume_fields() {
        let mut s = State::default();
        let mut spec = TaskSpec {
            src: "1".into(),
            fuel: 10,
            ..Default::default()
        };
        spec.agent.checkpoint = true;
        let id = s
            .create_pod(
                Meta {
                    name: "p".into(),
                    namespace: "default".into(),
                    ..Meta::default()
                },
                spec,
            )
            .unwrap();
        {
            let t = s.tasks.get_mut(&id).unwrap();
            t.phase = Phase::Running;
            t.node = Some("n1".into());
            t.attempts = 1;
        }
        let msg = |l: Line| l.finish();
        let begin = msg(Line::new("BEGIN")
            .num("task", id)
            .num("seq", 1)
            .kv("tool", "http"));
        on_begin(&mut s, "n1", &Msg::parse(&begin).unwrap());
        on_done(
            &mut s,
            "n1",
            &Msg::parse(&msg(Line::new("DONE")
                .num("task", id)
                .num("seq", 1)
                .kv("status", "ok")
                .text("text", "201")))
            .unwrap(),
        );
        let begin2 = msg(Line::new("BEGIN")
            .num("task", id)
            .num("seq", 2)
            .kv("tool", "tcp"));
        on_begin(&mut s, "n1", &Msg::parse(&begin2).unwrap());
        on_ckpt(
            &mut s,
            "n1",
            &Msg::parse(&msg(Line::new("CKPT")
                .num("task", id)
                .num("run", 1)
                .num("seq", 1)
                .text("counts", "*=1")
                .text("state", "{}")))
            .unwrap(),
        );
        assert_eq!(s.checkpoints[&id].seq, 1);
        // 检查点覆盖了 #1：日志里只剩 #2
        assert_eq!(
            s.journal[&id].calls.keys().copied().collect::<Vec<_>>(),
            [2]
        );
        // 重新调度到 n2（第二次运行）：RUN 带上检查点
        {
            let t = s.tasks.get_mut(&id).unwrap();
            t.node = Some("n2".into());
            t.attempts = 2;
        }
        let run = run_fields(&s, &s.tasks[&id], Line::new("RUN")).finish();
        let m = Msg::parse(&run).unwrap();
        assert_eq!((m.get("ckpt"), m.get_u64("seq")), (Some("1"), Some(1)));
        assert_eq!(m.get_text("resume").as_deref(), Some("{}"));
        // #2 在上一次运行里开始、没报告结果：结果未知（不重做）
        s.journal.get_mut(&id).unwrap();
        on_begin(&mut s, "n2", &Msg::parse(&begin2).unwrap());
        assert!(s.events.iter().any(|e| e.point == "call.outcome-unknown"));
        // 持久化来回
        let snap = crate::persist::snapshot(&s);
        let mut s2 = State::default();
        crate::persist::restore(&mut s2, &snap).unwrap();
        assert_eq!(*s2.checkpoints, *s.checkpoints);
        assert_eq!(*s2.journal, *s.journal);
        // 第二次运行的增量检查点：按手里的 #1 拼出来（检查点的 run 是新的这次时）；base 对不上的不要
        let ck = |seq: u64, base: u64, blen: u64, old: &str, new: &str| {
            let d = ak_proto::delta::diff_obj(old, new).unwrap();
            msg(Line::new("CKPT")
                .num("task", id)
                .num("run", 2)
                .num("seq", seq)
                .text("counts", "*=1")
                .num("base", base)
                .num("blen", blen)
                .text("mid", &d)
                .num("sum", ak_proto::delta::fnv64(new)))
        };
        on_ckpt(
            &mut s,
            "n2",
            &Msg::parse(&msg(Line::new("CKPT")
                .num("task", id)
                .num("run", 2)
                .num("seq", 1)
                .text("counts", "*=1")
                .text("state", "{}")))
            .unwrap(),
        );
        let missed = *DELTA_MISSED.lock().unwrap();
        on_ckpt(
            &mut s,
            "n2",
            &Msg::parse(&ck(2, 7, 2, "{}", r#"{"a":1}"#)).unwrap(),
        );
        assert_eq!(s.checkpoints[&id].seq, 1);
        assert_eq!(*DELTA_MISSED.lock().unwrap(), missed + 1);
        on_ckpt(
            &mut s,
            "n2",
            &Msg::parse(&ck(2, 1, 2, "{}", r#"{"a":1}"#)).unwrap(),
        );
        assert_eq!(
            (s.checkpoints[&id].seq, s.checkpoints[&id].state.as_str()),
            (2, r#"{"a":1}"#)
        );
    }
}
