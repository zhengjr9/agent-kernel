//! 决策回放：从执行记录里的决策重放一个 Agent 循环，看模型（或者换一份配置、换一个系统提示词）在同样的
//! 历史下会不会做同样的决定。
//!
//! **记录**：Agent 循环每次模型回答以后在执行记录里写一步 `decision`（`harness.rs` 的 `run_agent`）：
//! 这一步模型看到的新消息（任务，或者上一轮的工具结果）、模型的回答（文字和工具调用），第一步和工具列表
//! 变了的时候还有工具定义和系统提示词。每块文字最多 [`MAX_BLOCK`] 字节（长的工具结果截断），
//! 所以记录和执行记录一起持久化、复制、按 `transcriptMaxSteps` 裁剪。
//!
//! **回放**（`POST /replay/<ns>/<pod>[?trace=T&loop=N&config=CM&steps=K]`，请求体可以是
//! `{"system":"…","config":"…"}`；`akctl replay <pod> [--config CM] [--trace T] [--system S]`）：
//! 选一个循环（默认最后一个顶层的循环；`trace=` 选那个 trace 里开始的、`loop=` 按序号），按记录重建每一步
//! 之前的消息，用这份配置（默认是 Pod 还在时它自己的配置、否则命名空间的；`config=` 是命名空间里另一个
//! ConfigMap，和注解 `model.ak.dev/config` 一样叠加）再问一次模型，和记录下来的决定比：
//! 同样的工具调用（名字和参数，不管顺序）或者同样的最终回答是 `same`，否则是 `different-args`、
//! `different-tools`、`different-answer`、`answer-instead-of-tools`、`tools-instead-of-answer`。
//! **不执行任何工具**：每一步都用记录下来的工具结果，所以回放没有副作用。
//! 回放的模型调用记进命名空间的账本（Pod 账本叫 `replay:<pod>`），预算和限速照常。
use crate::hstore::Step;
use crate::json::{self, Json, Obj};
use crate::model::{Block, Message, ToolSpec};
use crate::Shared;
use std::fmt::Write as _;

/// 决策记录里每块文字的上限
pub const MAX_BLOCK: usize = 2048;
/// 一次回放最多问几步
pub const MAX_STEPS: usize = 50;

fn clip_msg(m: &Message) -> Message {
    let c = |t: &str| crate::model::clip(t, MAX_BLOCK);
    Message {
        role: m.role,
        blocks: m
            .blocks
            .iter()
            .map(|b| match b {
                Block::Text(t) => Block::Text(c(t)),
                Block::ToolResult { id, content, error } => Block::ToolResult {
                    id: id.clone(),
                    content: c(content),
                    error: *error,
                },
                other => other.clone(),
            })
            .collect(),
    }
}

pub fn spec_json(t: &ToolSpec) -> String {
    Obj::new()
        .s("name", &t.name)
        .s("description", &t.description)
        .raw("schema", &t.schema.to_string())
        .finish()
}

fn spec_from(j: &Json) -> ToolSpec {
    ToolSpec {
        name: j.get("name").and_then(Json::str).unwrap_or("").into(),
        description: j
            .get("description")
            .and_then(Json::str)
            .unwrap_or("")
            .into(),
        schema: j.get("schema").cloned().unwrap_or(Json::Obj(vec![])),
    }
}

/// 一步决策的记录（执行记录里 `decision` 那一步的 detail）
#[allow(clippy::too_many_arguments)]
pub fn decision_detail(
    step: u32,
    depth: u32,
    model: &str,
    input: &[Message],
    output: &Message,
    tools: Option<&[ToolSpec]>,
    system: Option<&str>,
) -> String {
    let mut o = Obj::new()
        .n("step", step as u64)
        .n("depth", depth as u64)
        .s("model", model)
        .raw(
            "input",
            &json::arr(
                input
                    .iter()
                    .map(|m| crate::hstore::message_json(&clip_msg(m))),
            ),
        )
        .raw("output", &crate::hstore::message_json(&clip_msg(output)));
    if let Some(t) = tools {
        o = o.raw("tools", &json::arr(t.iter().map(spec_json)));
    }
    if let Some(s) = system {
        o = o.s("system", s);
    }
    o.finish()
}

/// 解析出来的一步决策
#[derive(Debug, Clone)]
pub struct Decision {
    pub step: u32,
    pub depth: u32,
    pub task: u64,
    pub trace: String,
    pub seq: u64,
    pub model: String,
    pub input: Vec<Message>,
    pub output: Message,
    pub tools: Option<Vec<ToolSpec>>,
    pub system: Option<String>,
}

fn parse(s: &Step) -> Option<Decision> {
    if s.kind != "decision" {
        return None;
    }
    let j = Json::parse(&s.detail).ok()?;
    let msgs = |k: &str| -> Vec<Message> {
        j.get(k)
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .map(crate::hstore::message_from)
            .collect()
    };
    Some(Decision {
        step: j.get("step").and_then(Json::u64)? as u32,
        depth: j.get("depth").and_then(Json::u64).unwrap_or(0) as u32,
        task: s.task,
        trace: s.trace.clone(),
        seq: s.seq,
        model: j.get("model").and_then(Json::str).unwrap_or("").into(),
        input: msgs("input"),
        output: crate::hstore::message_from(j.get("output")?),
        tools: j
            .get("tools")
            .and_then(Json::arr)
            .map(|a| a.iter().map(spec_from).collect()),
        system: j.get("system").and_then(Json::str).map(String::from),
    })
}

/// 把执行记录里的决策分成一个个循环：同一个任务、同一层，从第 1 步开始到下一个第 1 步之前
pub fn loops<'a>(steps: impl Iterator<Item = &'a Step>) -> Vec<Vec<Decision>> {
    let mut done: Vec<Vec<Decision>> = Vec::new();
    // (任务, 层) → done 里的下标
    let mut open: std::collections::BTreeMap<(u64, u32), usize> = Default::default();
    for d in steps.filter_map(parse) {
        let k = (d.task, d.depth);
        match open.get(&k) {
            Some(&i) if d.step != 1 && done[i].last().is_some_and(|x| x.step < d.step) => {
                done[i].push(d)
            }
            _ => {
                open.insert(k, done.len());
                done.push(vec![d]);
            }
        }
    }
    done
}

/// 一次决定：要的工具调用（名字、参数）和回答的文字
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub calls: Vec<(String, Json)>,
    pub text: String,
}

impl Choice {
    fn of_message(m: &Message) -> Choice {
        let mut c = Choice {
            calls: Vec::new(),
            text: String::new(),
        };
        for b in &m.blocks {
            match b {
                Block::ToolUse { name, input, .. } => c.calls.push((name.clone(), input.clone())),
                Block::Text(t) => c.text.push_str(t),
                _ => {}
            }
        }
        c
    }
    fn json(&self) -> String {
        Obj::new()
            .raw(
                "calls",
                &json::arr(
                    self.calls
                        .iter()
                        .map(|(n, a)| Obj::new().s("name", n).raw("args", &a.to_string()).finish()),
                ),
            )
            .s("answer", &self.text)
            .finish()
    }
    fn short(&self) -> String {
        if self.calls.is_empty() {
            format!("answer {:?}", crate::model::clip(self.text.trim(), 80))
        } else {
            self.calls
                .iter()
                .map(|(n, a)| format!("{n}{}", crate::model::clip(&canon(a).to_string(), 60)))
                .collect::<Vec<_>>()
                .join(" ")
        }
    }
}

/// 对象的键按名字排好（比较参数时不管键的顺序）
fn canon(j: &Json) -> Json {
    match j {
        Json::Obj(kv) => {
            let mut v: Vec<(String, Json)> =
                kv.iter().map(|(k, v)| (k.clone(), canon(v))).collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            Json::Obj(v)
        }
        Json::Arr(a) => Json::Arr(a.iter().map(canon).collect()),
        o => o.clone(),
    }
}

/// 两个决定比一比
pub fn compare(rec: &Choice, now: &Choice) -> &'static str {
    match (rec.calls.is_empty(), now.calls.is_empty()) {
        (true, true) if rec.text.trim() == now.text.trim() => "same",
        (true, true) => "different-answer",
        (true, false) => "tools-instead-of-answer",
        (false, true) => "answer-instead-of-tools",
        (false, false) => {
            let key = |c: &Choice| {
                let mut v: Vec<(String, String)> = c
                    .calls
                    .iter()
                    .map(|(n, a)| (n.clone(), canon(a).to_string()))
                    .collect();
                v.sort();
                v
            };
            let (a, b) = (key(rec), key(now));
            if a == b {
                "same"
            } else {
                let names =
                    |v: &[(String, String)]| v.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
                if names(&a) == names(&b) {
                    "different-args"
                } else {
                    "different-tools"
                }
            }
        }
    }
}

/// 回放的选项
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub trace: Option<String>,
    pub index: Option<usize>,
    pub config: Option<String>,
    pub system: Option<String>,
    pub steps: Option<usize>,
}

pub struct StepResult {
    pub step: u32,
    pub recorded: Choice,
    pub replayed: Result<Choice, String>,
    pub verdict: &'static str,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

pub struct Report {
    pub ns: String,
    pub pod: String,
    pub trace: String,
    pub task: u64,
    pub model: String,
    pub recorded_model: String,
    pub config: String,
    pub loops: usize,
    pub index: usize,
    pub steps: Vec<StepResult>,
}

impl Report {
    fn matched(&self) -> usize {
        self.steps.iter().filter(|s| s.verdict == "same").count()
    }
    fn first_divergence(&self) -> Option<u32> {
        self.steps
            .iter()
            .find(|s| s.verdict != "same")
            .map(|s| s.step)
    }
    pub fn json(&self) -> String {
        Obj::new()
            .s("namespace", &self.ns)
            .s("pod", &self.pod)
            .s("trace", &self.trace)
            .n("task", self.task)
            .s("recordedModel", &self.recorded_model)
            .s("model", &self.model)
            .s("config", &self.config)
            .n("loops", self.loops)
            .n("loop", self.index)
            .n("matched", self.matched())
            .n("total", self.steps.len())
            .raw(
                "firstDivergence",
                &self
                    .first_divergence()
                    .map(|x| x.to_string())
                    .unwrap_or_else(|| "null".into()),
            )
            .raw(
                "steps",
                &json::arr(self.steps.iter().map(|s| {
                    let mut o = Obj::new()
                        .n("step", s.step as u64)
                        .s("verdict", s.verdict)
                        .raw("recorded", &s.recorded.json())
                        .n("inputTokens", s.input_tokens)
                        .n("outputTokens", s.output_tokens);
                    o = match &s.replayed {
                        Ok(c) => o.raw("replayed", &c.json()),
                        Err(e) => o.s("error", e),
                    };
                    o.finish()
                })),
            )
            .finish()
    }
    pub fn text(&self) -> String {
        let mut o = format!(
            "replay of {}/{} loop {} of {} (trace {}, task {}): recorded with {}, replayed with {} ({})\n",
            self.ns,
            self.pod,
            self.index,
            self.loops,
            self.trace,
            self.task,
            self.recorded_model,
            self.model,
            self.config
        );
        let _ = writeln!(
            o,
            "{:<5} {:<24} {:<40} REPLAYED",
            "STEP", "VERDICT", "RECORDED"
        );
        for s in &self.steps {
            let now = match &s.replayed {
                Ok(c) => c.short(),
                Err(e) => format!("error: {}", crate::model::clip(e, 80)),
            };
            let _ = writeln!(
                o,
                "{:<5} {:<24} {:<40} {}",
                s.step,
                s.verdict,
                s.recorded.short(),
                now
            );
        }
        let _ = writeln!(
            o,
            "{} of {} step(s) the same{}",
            self.matched(),
            self.steps.len(),
            match self.first_divergence() {
                Some(n) => format!("; first divergence at step {n}"),
                None => String::new(),
            }
        );
        o
    }
}

/// 重放一个 Pod 记录下来的一个 Agent 循环（不执行工具）
pub fn replay(st: &Shared, ns: &str, pod: &str, opts: &Options) -> Result<Report, String> {
    let (all, cfg, source) = {
        let s = st.lock().unwrap();
        let all = loops(crate::hstore::steps(&s, ns, pod));
        let ann: Vec<(String, String)> = match &opts.config {
            Some(c) => vec![("model.ak.dev/config".into(), c.clone())],
            None => s
                .annotations
                .get(&("Pod".to_string(), ns.to_string(), pod.to_string()))
                .cloned()
                .unwrap_or_default(),
        };
        let cfg = crate::modelcfg::resolve_with_annotations(&s, ns, &ann)?;
        let source = cfg.source.clone();
        (all, cfg, source)
    };
    if all.is_empty() {
        return Err(format!(
            "no recorded agent decisions for {ns}/{pod} (the transcript has no agent loop, or it was trimmed)"
        ));
    }
    let top: Vec<(usize, &Vec<Decision>)> = all
        .iter()
        .enumerate()
        .filter(|(_, l)| l[0].depth == 0)
        .collect();
    let pick = match (&opts.trace, opts.index) {
        (_, Some(i)) => all
            .get(i.checked_sub(1).ok_or("loop numbers start at 1")?)
            .map(|l| (i - 1, l)),
        (Some(t), None) => all.iter().enumerate().rev().find(|(_, l)| &l[0].trace == t),
        (None, None) => top
            .last()
            .copied()
            .or_else(|| all.iter().enumerate().last()),
    };
    let (idx, lp) = pick.ok_or_else(|| {
        format!(
            "no such recorded agent loop for {ns}/{pod} ({} loop(s) recorded)",
            all.len()
        )
    })?;
    let mut cfg = cfg;
    cfg.ep.stream = false;
    let model = format!("{}/{}", cfg.ep.provider.name(), cfg.ep.model);
    let limit = opts.steps.unwrap_or(MAX_STEPS).clamp(1, MAX_STEPS);
    let mut history: Vec<Message> = Vec::new();
    let mut tools: Vec<ToolSpec> = Vec::new();
    let mut system: Option<String> = None;
    let mut out = Vec::new();
    let trace = format!("replay-{}", lp[0].trace);
    for d in lp.iter().take(limit) {
        if let Some(t) = &d.tools {
            tools = t.clone();
        }
        if d.system.is_some() {
            system = d.system.clone();
        }
        history.extend(d.input.iter().cloned());
        let sys = opts
            .system
            .clone()
            .or_else(|| opts.config.as_ref().and(cfg.system.clone()))
            .or_else(|| system.clone());
        let mut msgs = history.clone();
        let tool_tokens = crate::tokens::count_request(&cfg.ep.model, None, &[], &tools);
        crate::harness::trim_agent_for(
            &cfg.ep.model,
            sys.as_deref(),
            &mut msgs,
            cfg.context_tokens.saturating_sub(tool_tokens).max(256),
        );
        let recorded = Choice::of_message(&d.output);
        let r = crate::harness::replay_call(
            st,
            ns,
            &format!("replay:{pod}"),
            &cfg,
            &trace,
            &format!("replay step {}", d.step),
            sys.as_deref(),
            &msgs,
            &tools,
        );
        let (replayed, verdict, i, o) = match r {
            Ok(r) => {
                let c = Choice {
                    calls: r
                        .calls
                        .iter()
                        .map(|(_, n, a)| (n.clone(), a.clone()))
                        .collect(),
                    text: r.text.clone(),
                };
                let v = compare(&recorded, &c);
                (Ok(c), v, r.input_tokens, r.output_tokens)
            }
            Err(e) => (Err(e), "error", 0, 0),
        };
        let stop = verdict == "error";
        out.push(StepResult {
            step: d.step,
            recorded,
            replayed,
            verdict,
            input_tokens: i,
            output_tokens: o,
        });
        // 预算用完、模型出错时不再往下问
        if stop {
            break;
        }
        history.push(d.output.clone());
    }
    {
        let mut s = st.lock().unwrap();
        let matched = out.iter().filter(|x| x.verdict == "same").count();
        let msg = format!(
            "replayed {} step(s) of {ns}/{pod} (trace {}) with {model}: {matched} the same",
            out.len(),
            lp[0].trace
        );
        s.event("akd", &format!("pod:{ns}/{pod}"), "agent.replay", &msg);
    }
    Ok(Report {
        ns: ns.into(),
        pod: pod.into(),
        trace: lp[0].trace.clone(),
        task: lp[0].task,
        model,
        recorded_model: lp[0].model.clone(),
        config: source,
        loops: all.len(),
        index: idx + 1,
        steps: out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Role;

    fn st(task: u64, seq: u64, detail: String) -> Step {
        Step {
            seq,
            ts: 0,
            trace: format!("t{task}"),
            task,
            kind: "decision".into(),
            name: "agent".into(),
            detail,
            input_tokens: 0,
            output_tokens: 0,
            cost: 0.0,
            latency_ms: 0,
            ok: true,
        }
    }

    fn use_msg(name: &str, args: &str) -> Message {
        Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolUse {
                id: "c1".into(),
                name: name.into(),
                input: Json::parse(args).unwrap(),
            }],
        }
    }

    #[test]
    fn loops_and_compare() {
        let goal = Message::user("do it");
        let d1 = decision_detail(
            1,
            0,
            "mock",
            &[goal.clone()],
            &use_msg("kv_get", r#"{"key":"a","x":1}"#),
            Some(&[]),
            Some("sys"),
        );
        let res = Message {
            role: Role::User,
            blocks: vec![Block::ToolResult {
                id: "c1".into(),
                content: "x".repeat(5000),
                error: false,
            }],
        };
        let d2 = decision_detail(
            2,
            0,
            "mock",
            &[res],
            &Message::assistant("done"),
            None,
            None,
        );
        let d1b = decision_detail(1, 0, "mock", &[goal], &Message::assistant("hi"), None, None);
        let steps = vec![st(1, 1, d1), st(1, 2, d2), st(2, 3, d1b)];
        let l = loops(steps.iter());
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].len(), 2);
        assert_eq!(l[0][0].system.as_deref(), Some("sys"));
        // 长的工具结果截断了
        match &l[0][1].input[0].blocks[0] {
            Block::ToolResult { content, .. } => assert!(content.len() < 2200),
            _ => panic!(),
        }
        let rec = Choice::of_message(&l[0][0].output);
        let same = Choice {
            calls: vec![(
                "kv_get".into(),
                Json::parse(r#"{"x":1,"key":"a"}"#).unwrap(),
            )],
            text: String::new(),
        };
        assert_eq!(compare(&rec, &same), "same");
        let args = Choice {
            calls: vec![("kv_get".into(), Json::parse(r#"{"key":"b"}"#).unwrap())],
            text: String::new(),
        };
        assert_eq!(compare(&rec, &args), "different-args");
        let ans = Choice {
            calls: vec![],
            text: "no".into(),
        };
        assert_eq!(compare(&rec, &ans), "answer-instead-of-tools");
        assert_eq!(compare(&ans, &rec), "tools-instead-of-answer");
        assert_eq!(
            compare(&Choice::of_message(&l[0][1].output), &ans),
            "different-answer"
        );
    }
}
