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
//!
//! **控制面上也是增量的**：检查点的内容不放在概要（`checkpoints`）里，而是拆成几块放在 `ckpt_parts` 里：
//! 一份底（整份，节点发整份时换掉）和其后按顺序的增量（节点发来的 `mid`，原样存）。持久化（`state.log`）和
//! 高可用复制都按对象记改动，所以节点发来一个增量时只写这一块（几十到几百字节）和很小的概要，
//! 不再每次写整份。要用整份时（RUN 的 `resume=`、拼下一个增量）按底和增量拼出来，每块都核对校验和。
//! 增量攒多了（超过 [`MAX_CHAIN`] 块，或者加起来比底的一半还大）时控制面自己合成一份新的底。
use crate::json::{Json, Obj};
use crate::state::{unix_now, Phase, State};
use ak_proto::{Line, Msg};
use std::collections::BTreeMap;

/// 缓存结果的上限：更大的结果不缓存，重放到这里算“结果未知”
pub const MAX_CACHED: usize = 256 * 1024;

/// 一个 Pod 最新检查点的概要（内容在 `ckpt_parts` 里：底 `base` 加上 `chain` 里那几个增量）
#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    /// 来自 Pod 的第几次运行
    pub run: u64,
    pub seq: u64,
    pub counts: String,
    pub node: String,
    pub ts: u64,
    /// 底是第几次调用之后的检查点
    pub base: u64,
    /// 底之后的增量（按顺序的调用编号）
    pub chain: Vec<u64>,
    /// 整份有多长、增量加起来多长
    pub bytes: u64,
    pub delta_bytes: u64,
}

/// 检查点内容的一块
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    /// 整份：第 `seq` 次调用之后的状态
    Base { task: u64, seq: u64, state: String },
    /// 增量：在前一块拼出来的状态上 `ak_proto::delta::apply_obj(…, mid)`，拼出来的校验和是 `sum`
    Delta {
        task: u64,
        seq: u64,
        mid: String,
        sum: u64,
    },
}

/// 增量最多攒几块（节点每 8 个发一次整份，正常不到这么多）
pub const MAX_CHAIN: usize = 16;

/// `ckpt_parts` 的键：`<任务>/b`（底）、`<任务>/d<编号>`（增量，编号补零，按顺序排）
pub fn base_key(task: u64) -> String {
    format!("{task}/b")
}
pub fn delta_key(task: u64, seq: u64) -> String {
    format!("{task}/d{seq:020}")
}

/// 拼出 Pod 最新检查点的整份内容（底加上增量，每块核对校验和）；缺了块、对不上时 None
pub fn full_state(s: &State, task: u64) -> Option<String> {
    let c = s.checkpoints.get(&task)?;
    let mut st = match s.ckpt_parts.get(&base_key(task))? {
        Part::Base { seq, state, .. } if *seq == c.base => state.clone(),
        _ => return None,
    };
    for seq in &c.chain {
        match s.ckpt_parts.get(&delta_key(task, *seq))? {
            Part::Delta { mid, sum, .. } => {
                st = ak_proto::delta::apply_obj(&st, mid)?;
                if ak_proto::delta::fnv64(&st) != *sum {
                    return None;
                }
            }
            Part::Base { .. } => return None,
        }
    }
    Some(st)
}

/// 去掉一个 Pod 的增量块
fn drop_deltas(s: &mut State, task: u64, chain: &[u64]) {
    for seq in chain {
        s.ckpt_parts.remove(&delta_key(task, *seq));
    }
}

/// 换成一份新的整份（节点发来整份，或者控制面自己合成）
fn put_full(s: &mut State, task: u64, c: Checkpoint, state: String) {
    if let Some(old) = s.checkpoints.get(&task) {
        let chain = old.chain.clone();
        drop_deltas(s, task, &chain);
    }
    let bytes = state.len() as u64;
    s.ckpt_parts.insert(
        base_key(task),
        Part::Base {
            task,
            seq: c.seq,
            state,
        },
    );
    s.checkpoints.insert(
        task,
        Checkpoint {
            base: c.seq,
            chain: Vec::new(),
            bytes,
            delta_bytes: 0,
            ..c
        },
    );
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
    let head = Checkpoint {
        run,
        seq,
        counts: m.get_text("counts").unwrap_or_default(),
        node: node.to_string(),
        ts: unix_now(),
        base: seq,
        chain: Vec::new(),
        bytes: 0,
        delta_bytes: 0,
    };
    match m.get_text("state") {
        Some(st) => put_full(s, task, head, st),
        None => {
            // 增量的检查点（base= blen= mid= sum=，见 ak_proto::delta）：按手里的那一份拼出来，对不上就不要
            // （留着原来那个更早的检查点；节点每隔几次发一次整份）
            let base = m.get_u64("base");
            let mid = m.get_text("mid").unwrap_or_default();
            let sum = m.get_u64("sum");
            let prev = s
                .checkpoints
                .get(&task)
                .filter(|c| c.run == run && Some(c.seq) == base)
                .filter(|c| Some(c.bytes) == m.get_u64("blen"))
                .cloned();
            let built = prev
                .as_ref()
                .and_then(|_| full_state(s, task))
                .and_then(|old| {
                    ak_proto::delta::apply_obj(&old, &mid)
                        .filter(|st| Some(ak_proto::delta::fnv64(st)) == sum)
                });
            let (Some(prev), Some(st), Some(sum)) = (prev, built, sum) else {
                *DELTA_MISSED.lock().unwrap() += 1;
                return;
            };
            let delta_bytes = prev.delta_bytes + mid.len() as u64;
            if prev.chain.len() >= MAX_CHAIN || delta_bytes * 2 > st.len() as u64 {
                // 增量攒多了：自己合成一份新的底（只这一次写整份）
                put_full(s, task, head, st);
            } else {
                s.ckpt_parts.insert(
                    delta_key(task, seq),
                    Part::Delta {
                        task,
                        seq,
                        mid,
                        sum,
                    },
                );
                let mut chain = prev.chain;
                chain.push(seq);
                s.checkpoints.insert(
                    task,
                    Checkpoint {
                        base: prev.base,
                        chain,
                        bytes: st.len() as u64,
                        delta_bytes,
                        ..head
                    },
                );
            }
        }
    }
    // 检查点以前的调用不会再被问到
    if s.journal
        .get(&task)
        .is_some_and(|j| j.calls.keys().next().is_some_and(|k| *k <= seq))
    {
        if let Some(j) = s.journal.get_mut(&task) {
            j.calls.retain(|k, _| *k > seq);
        }
        crate::bigresult::forget(s, task, |q| q <= seq);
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
    // 分块存的大结果（bigresult.rs）：`part=` 是节点来要其中一块；不带 `part=` 时先回块数
    if let Some(part) = m.get_u64("part") {
        let line = crate::bigresult::on_fetch(s, task, seq, part, l);
        if let Some(n) = s.nodes.get(node) {
            n.send(line);
        }
        return;
    }
    if let (Some(Call { done: Some(_), .. }), Some((n, sum, ok))) =
        (&prev, crate::bigresult::meta(s, task, seq))
    {
        let line = l
            .text("text", &crate::bigresult::replay_head(n, sum, ok))
            .finish();
        if let Some(nd) = s.nodes.get(node) {
            nd.send(line);
        }
        return;
    }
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
    let ok = m.get("status") == Some("ok");
    // 分块报的大结果：最后一块到了、拼得对才算做完（bigresult.rs）
    if m.get("parts").is_some() {
        let started = s
            .journal
            .get(&task)
            .is_some_and(|j| j.calls.contains_key(&seq));
        if started && crate::bigresult::on_part(s, task, seq, m) {
            if let Some(c) = s.journal.get_mut(&task).and_then(|j| j.calls.get_mut(&seq)) {
                c.done = Some((ok, String::new()));
            }
        }
        return;
    }
    let text = m.get_text("text").unwrap_or_default();
    if text.len() > MAX_CACHED {
        return;
    }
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
    // 拼不出整份时（缺了块）不带检查点：从头跑
    if let (Some(c), Some(st)) = (s.checkpoints.get(&t.id), full_state(s, t.id)) {
        line = line
            .num("seq", c.seq)
            .text("counts", &c.counts)
            .text("resume", &st);
    }
    line
}

/// Pod 结束或删掉：检查点和日志都不要了
pub fn forget(s: &mut State, task: u64) {
    if let Some(c) = s.checkpoints.remove(&task) {
        drop_deltas(s, task, &c.chain);
    }
    s.ckpt_parts.remove(&base_key(task));
    s.journal.remove(&task);
    crate::bigresult::forget(s, task, |_| true);
}

// ------------------------------------------------------------------ 持久化

pub fn ckpt_json(id: &u64, c: &Checkpoint) -> String {
    Obj::new()
        .n("task", *id)
        .n("run", c.run)
        .n("seq", c.seq)
        .s("counts", &c.counts)
        .s("node", &c.node)
        .n("ts", c.ts)
        .n("base", c.base)
        .raw(
            "chain",
            &crate::json::arr(c.chain.iter().map(|x| x.to_string())),
        )
        .n("bytes", c.bytes)
        .n("deltaBytes", c.delta_bytes)
        .finish()
}

pub fn restore_ckpt(s: &mut State, j: &Json) -> Result<(), String> {
    let n = |k: &str| j.get(k).and_then(Json::u64).unwrap_or(0);
    let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    let task = n("task");
    let mut c = Checkpoint {
        run: n("run"),
        seq: n("seq"),
        counts: g("counts"),
        node: g("node"),
        ts: n("ts"),
        base: n("base"),
        chain: j
            .get("chain")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(Json::u64)
            .collect(),
        bytes: n("bytes"),
        delta_bytes: n("deltaBytes"),
    };
    // 老的格式：整份就在概要里，变成一份底
    if let Some(st) = j.get("state").and_then(Json::str) {
        c.base = c.seq;
        c.chain.clear();
        c.bytes = st.len() as u64;
        s.ckpt_parts.insert(
            base_key(task),
            Part::Base {
                task,
                seq: c.seq,
                state: st.to_string(),
            },
        );
    }
    s.checkpoints.insert(task, c);
    Ok(())
}

pub fn part_json(k: &String, p: &Part) -> String {
    match p {
        Part::Base { task, seq, state } => Obj::new()
            .s("name", k)
            .s("kind", "base")
            .n("task", *task)
            .n("seq", *seq)
            .s("state", state)
            .finish(),
        Part::Delta {
            task,
            seq,
            mid,
            sum,
        } => Obj::new()
            .s("name", k)
            .s("kind", "delta")
            .n("task", *task)
            .n("seq", *seq)
            .s("mid", mid)
            // 64 位的校验和超出 JSON 数字的精度：写成十六进制
            .s("sum", &format!("{sum:016x}"))
            .finish(),
    }
}

pub fn restore_part(s: &mut State, j: &Json) -> Result<(), String> {
    let name = j.get("name").and_then(Json::str).ok_or("ckpt part: name")?;
    let n = |k: &str| j.get(k).and_then(Json::u64).unwrap_or(0);
    let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    let p = match j.get("kind").and_then(Json::str) {
        Some("base") => Part::Base {
            task: n("task"),
            seq: n("seq"),
            state: g("state"),
        },
        Some("delta") => Part::Delta {
            task: n("task"),
            seq: n("seq"),
            mid: g("mid"),
            sum: u64::from_str_radix(&g("sum"), 16).map_err(|_| "ckpt part: sum")?,
        },
        _ => return Err("ckpt part: kind".into()),
    };
    s.ckpt_parts.insert(name.to_string(), p);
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
            .n("bytes", c.bytes)
            .n("base", c.base)
            .n("deltas", c.chain.len() as u64)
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
            (s.checkpoints[&id].seq, full_state(&s, id).unwrap().as_str()),
            (2, r#"{"a":1}"#)
        );
    }

    /// 控制面上的增量：节点发来一个增量时，持久化（state.log）和高可用复制只写这一块和概要，不写整份；
    /// 拼出来的整份和节点那份一样；攒多了自己合成新的底；持久化来回以后照样拼得出来；老格式（整份在概要里）读得回来
    #[test]
    fn incremental_checkpoints_are_stored_incrementally() {
        use crate::persist::{field, Ch, Kind};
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
                    name: "big".into(),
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
        // 写进日志 / 复制出去的字节数（这一轮里改了的对象）
        let written = |s: &mut State| -> usize {
            ["checkpoints", "ckptparts"]
                .iter()
                .map(|f| match &field(f).unwrap().kind {
                    Kind::Keyed { take, .. } => take(s, false, Ch::Log)
                        .changed
                        .iter()
                        .map(|(_, v)| v.as_ref().map_or(0, String::len))
                        .sum::<usize>(),
                    _ => 0,
                })
                .sum()
        };
        let state = |i: usize| {
            format!(
                r#"{{"out":"{}","pc":{i},"named":["{}"]}}"#,
                "step ".repeat(i),
                "x".repeat(60_000)
            )
        };
        let send = |s: &mut State, seq: u64, prev: Option<&str>, st: &str| {
            let l = Line::new("CKPT")
                .num("task", id)
                .num("run", 1)
                .num("seq", seq)
                .text("counts", "*=1");
            let l = match prev {
                None => l.text("state", st),
                Some(old) => l
                    .num("base", seq - 1)
                    .num("blen", old.len() as u64)
                    .text("mid", &ak_proto::delta::diff_obj(old, st).unwrap())
                    .num("sum", ak_proto::delta::fnv64(st)),
            };
            on_ckpt(s, "n1", &Msg::parse(&l.finish()).unwrap());
        };
        send(&mut s, 1, None, &state(1));
        let full = written(&mut s);
        assert!(full > 60_000, "the first one is written whole ({full})");
        for i in 2..=8 {
            send(&mut s, i as u64, Some(&state(i - 1)), &state(i));
            let w = written(&mut s);
            assert!(
                w < 1_000,
                "checkpoint {i}: only the delta is written ({w} bytes)"
            );
            assert_eq!(full_state(&s, id).as_deref(), Some(state(i).as_str()));
        }
        assert_eq!(s.checkpoints[&id].chain.len(), 7);
        // 持久化来回：照样拼得出来
        let snap = crate::persist::snapshot(&s);
        let mut s2 = State::default();
        crate::persist::restore(&mut s2, &snap).unwrap();
        assert_eq!(full_state(&s2, id).as_deref(), Some(state(8).as_str()));
        let run = run_fields(&s2, &s2.tasks[&id], Line::new("RUN")).finish();
        assert_eq!(
            Msg::parse(&run).unwrap().get_text("resume").as_deref(),
            Some(state(8).as_str())
        );
        // 增量攒到 MAX_CHAIN 块：控制面合成一份新的底，旧的增量删掉
        for i in 9..=(MAX_CHAIN + 2) {
            send(&mut s, i as u64, Some(&state(i - 1)), &state(i));
        }
        let c = &s.checkpoints[&id];
        assert!(
            c.chain.len() < MAX_CHAIN,
            "compacted: {} deltas",
            c.chain.len()
        );
        assert_eq!(
            s.ckpt_parts.keys().filter(|k| k.contains("/d")).count(),
            c.chain.len()
        );
        assert_eq!(
            full_state(&s, id).as_deref(),
            Some(state(MAX_CHAIN + 2).as_str())
        );
        // 一块对不上（坏了、丢了）：拼不出来，RUN 不带检查点（从头跑）
        let k = delta_key(id, s.checkpoints[&id].chain.last().copied().unwrap_or(0));
        if let Some(Part::Delta { sum, .. }) = s.ckpt_parts.get_mut(&k) {
            *sum ^= 1;
        }
        if !s.checkpoints[&id].chain.is_empty() {
            assert!(full_state(&s, id).is_none());
            let run = run_fields(&s, &s.tasks[&id], Line::new("RUN")).finish();
            assert!(Msg::parse(&run).unwrap().get_text("resume").is_none());
        }
        // Pod 跑完：概要和所有的块都删掉
        forget(&mut s, id);
        assert!(s.ckpt_parts.is_empty() && s.checkpoints.is_empty());
        // 老格式：整份在概要里
        let mut s3 = State::default();
        restore_ckpt(
            &mut s3,
            &Json::parse(
                r#"{"task":7,"run":1,"seq":3,"counts":"","state":"{\"a\":1}","node":"n","ts":1}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(full_state(&s3, 7).as_deref(), Some(r#"{"a":1}"#));
    }
}
