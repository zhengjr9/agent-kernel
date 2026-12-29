//! 小型评测框架（`akctl eval`）：一组 Agent 任务，每个任务跑一个 Pod，按输出和执行记录打分。
//!
//! 评测文件的格式（`#` 开头是注释）：
//!
//! ```text
//! == kv-roundtrip                     任务名
//! caps: ask, kv                       Pod 的 caps
//! annotation: model.ak.dev/tools=kv   Pod 注解（可以多行）
//! program: "…" agent .                程序（一行；或者 `program: |` 后面跟缩进的多行）
//! expect: 42                          输出里要有这段文字（可以多行，都要满足）
//! expect-re: ^\[mock-llm\]            输出要匹配的正则
//! expect-tool: kv_set                 执行记录里模型调用过这个工具
//! expect-no-tool: http_request        执行记录里模型没有调用过这个工具
//! expect-fail: budget exhausted       Pod 要失败，输出里有这段文字
//! timeout: 60                         最多等几秒（默认 120）
//! judge: 答案说出了首都是东京            让模型按这段评分标准打分（0–10；可以 `judge: |` 写多行）
//! judge-min: 0.7                      模型打分（换算到 0–1）至少多少才算通过（默认 0.7）
//! samples: 5                          这个任务跑几次（默认 1，最多 50）：统计通过率和打分的均值、标准差
//! pass-rate: 0.8                      几次里通过的比例至少多少，这个任务才算通过（默认 1）
//! ```
//!
//! 模型打分（LLM-as-judge）由 akd 做（`POST /judge/<命名空间>`）：用这个命名空间的模型配置，
//! 记进命名空间的账本（Pod 账本叫 `eval-judge`），预算和限速照常生效。评分标准里 `REQUIRE 文字`
//! 这样的行给模拟模型看：它按输出里有几条这样的文字打分，所以整套评测用 mock 也能跑。
use crate::json::{esc, Json, Obj};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Task {
    pub name: String,
    pub caps: Vec<String>,
    pub annotations: Vec<(String, String)>,
    pub program: String,
    pub expect: Vec<String>,
    pub expect_re: Vec<String>,
    pub expect_tool: Vec<String>,
    pub expect_no_tool: Vec<String>,
    pub expect_fail: Option<String>,
    pub timeout: u64,
    /// 模型打分的评分标准
    pub judge: Option<String>,
    /// 打分（0–1）至少多少
    pub judge_min: f64,
    /// 跑几次
    pub samples: u32,
    /// 几次里至少通过的比例
    pub pass_rate: f64,
}

pub fn parse(src: &str) -> Result<Vec<Task>, String> {
    let mut out: Vec<Task> = Vec::new();
    let mut lines = src.lines().enumerate().peekable();
    while let Some((no, raw)) = lines.next() {
        let line = raw.trim_end();
        let t = line.trim_start();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(name) = t.strip_prefix("==") {
            let name = name.trim();
            if name.is_empty() {
                return Err(format!("line {}: task without a name", no + 1));
            }
            out.push(Task {
                name: name.into(),
                timeout: 120,
                judge_min: 0.7,
                samples: 1,
                pass_rate: 1.0,
                ..Task::default()
            });
            continue;
        }
        let Some(task) = out.last_mut() else {
            return Err(format!("line {}: expected '== <task name>' first", no + 1));
        };
        let (k, v) = t
            .split_once(':')
            .ok_or_else(|| format!("line {}: expected 'key: value'", no + 1))?;
        let v = v.trim();
        match k.trim() {
            "caps" => {
                task.caps = v
                    .split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(String::from)
                    .collect()
            }
            "annotation" => {
                let (a, b) = v
                    .split_once('=')
                    .ok_or_else(|| format!("line {}: annotation wants key=value", no + 1))?;
                task.annotations.push((a.trim().into(), b.trim().into()));
            }
            "program" | "judge" if v == "|" => {
                let mut p = String::new();
                while let Some((_, l)) = lines.peek() {
                    if l.starts_with("  ") || l.trim().is_empty() {
                        p.push_str(l.strip_prefix("  ").unwrap_or(l.trim()));
                        p.push('\n');
                        lines.next();
                    } else {
                        break;
                    }
                }
                if k.trim() == "judge" {
                    task.judge = Some(p);
                } else {
                    task.program = p;
                }
            }
            "judge" => task.judge = Some(v.into()),
            "judge-min" | "pass-rate" => {
                let x: f64 = v
                    .parse()
                    .ok()
                    .filter(|x: &f64| (0.0..=1.0).contains(x))
                    .ok_or_else(|| {
                        format!("line {}: {} wants a number from 0 to 1", no + 1, k.trim())
                    })?;
                if k.trim() == "judge-min" {
                    task.judge_min = x;
                } else {
                    task.pass_rate = x;
                }
            }
            "samples" => {
                task.samples = v
                    .parse()
                    .ok()
                    .filter(|n| (1..=50).contains(n))
                    .ok_or_else(|| format!("line {}: samples wants 1 to 50", no + 1))?
            }
            "program" => task.program = v.into(),
            "expect" => task.expect.push(v.into()),
            "expect-re" => {
                crate::regex::Regex::new(v).map_err(|e| format!("line {}: {e}", no + 1))?;
                task.expect_re.push(v.into())
            }
            "expect-tool" => task.expect_tool.push(v.into()),
            "expect-no-tool" => task.expect_no_tool.push(v.into()),
            "expect-fail" => task.expect_fail = Some(v.into()),
            "timeout" => {
                task.timeout = v
                    .parse()
                    .map_err(|_| format!("line {}: bad timeout", no + 1))?
            }
            other => return Err(format!("line {}: unknown key {other:?}", no + 1)),
        }
    }
    for t in &out {
        if t.program.trim().is_empty() {
            return Err(format!("task {}: no program", t.name));
        }
    }
    Ok(out)
}

/// Pod 清单（JSON）
pub fn manifest(t: &Task, pod: &str) -> String {
    let ann: Vec<(String, String)> = t
        .annotations
        .iter()
        .map(|(k, v)| (k.clone(), esc(v)))
        .collect();
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "Pod")
        .raw(
            "metadata",
            &Obj::new()
                .s("name", pod)
                .raw("labels", r#"{"app":"ak-eval"}"#)
                .raw("annotations", &Obj::new().raw_items(ann).finish())
                .finish(),
        )
        .raw(
            "spec",
            &Obj::new()
                .s("program", &t.program)
                .raw("caps", &crate::json::str_arr(&t.caps))
                .n("fuel", 1_000_000)
                .finish(),
        )
        .finish()
}

/// 一个任务跑完的结果
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub phase: String,
    pub log: String,
    pub tools: Vec<String>,
    pub steps: u64,
    pub tokens: u64,
    pub cost: f64,
    pub secs: f64,
    /// 模型打分（0–1）和理由
    pub judge: Option<f64>,
    pub judge_reason: String,
}

impl Outcome {
    /// 从执行记录（`/transcripts/<ns>/<pod>` 的 JSON）里取工具调用、token 和费用
    pub fn add_transcript(&mut self, body: &str) {
        let Ok(j) = Json::parse(body) else { return };
        for s in j.get("steps").and_then(Json::arr).unwrap_or(&[]) {
            self.steps += 1;
            let kind = s.get("kind").and_then(Json::str).unwrap_or("");
            if kind == "tool" {
                if let Some(n) = s.get("name").and_then(Json::str) {
                    self.tools.push(n.into());
                }
            }
            self.tokens += s.get("inputTokens").and_then(Json::u64).unwrap_or(0)
                + s.get("outputTokens").and_then(Json::u64).unwrap_or(0);
            if let Some(Json::Num(c)) = s.get("costUSD") {
                self.cost += c;
            }
        }
    }
}

/// 逐项检查：(说明, 通过没有)
pub fn checks(t: &Task, o: &Outcome) -> Vec<(String, bool)> {
    let mut c = Vec::new();
    match &t.expect_fail {
        Some(f) => {
            c.push(("pod failed".into(), o.phase == "Failed"));
            c.push((format!("output contains {f:?}"), o.log.contains(f.as_str())));
        }
        None => c.push(("pod succeeded".into(), o.phase == "Succeeded")),
    }
    for e in &t.expect {
        c.push((format!("output contains {e:?}"), o.log.contains(e.as_str())));
    }
    for r in &t.expect_re {
        let ok = crate::regex::Regex::new(r)
            .and_then(|re| re.is_match(&o.log))
            .unwrap_or(false);
        c.push((format!("output matches /{r}/"), ok));
    }
    for tool in &t.expect_tool {
        c.push((
            format!("model called {tool}"),
            o.tools.iter().any(|x| x == tool),
        ));
    }
    for tool in &t.expect_no_tool {
        c.push((
            format!("model did not call {tool}"),
            !o.tools.iter().any(|x| x == tool),
        ));
    }
    if t.judge.is_some() {
        let ok = o.judge.is_some_and(|x| x >= t.judge_min);
        c.push((
            match o.judge {
                Some(x) => format!("judge score {:.2} >= {:.2}", x, t.judge_min),
                None => "judge gave a score".into(),
            },
            ok,
        ));
    }
    c
}

/// 模型打分的系统提示词（模拟模型认这个开头）
pub const JUDGE_SYSTEM: &str = "You are an impartial evaluator grading the output of an AI agent. \
Read the task, the grading rubric and the agent's output. Reply with one JSON object only: \
{\"score\": <integer 0-10>, \"reason\": \"<one short sentence>\"}. 10 means the output fully meets the rubric, 0 means not at all.";

/// 给打分模型的消息
pub fn judge_prompt(task: &str, rubric: &str, output: &str) -> String {
    format!(
        "TASK:\n{}\n\nRUBRIC:\n{}\n\nOUTPUT:\n{}\n",
        task.trim(),
        rubric.trim(),
        crate::model::clip(output.trim(), 12_000)
    )
}

/// 模拟模型的打分：评分标准里 `REQUIRE 文字` 的行在输出里出现了几成
pub fn mock_judgement(prompt: &str) -> String {
    let (rubric, output) = match (prompt.find("RUBRIC:\n"), prompt.find("\n\nOUTPUT:\n")) {
        (Some(a), Some(b)) if a < b => (&prompt[a + 8..b], &prompt[b + 10..]),
        _ => ("", prompt),
    };
    let req: Vec<&str> = rubric
        .lines()
        .filter_map(|l| l.trim().strip_prefix("REQUIRE "))
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .collect();
    let hit = req.iter().filter(|r| output.contains(**r)).count();
    let score = if req.is_empty() {
        5
    } else {
        (hit * 10 + req.len() / 2) / req.len()
    };
    let missing: Vec<&str> = req
        .iter()
        .filter(|r| !output.contains(**r))
        .copied()
        .collect();
    let reason = if missing.is_empty() {
        format!("{hit} of {} requirement(s) met", req.len())
    } else {
        format!("missing: {}", missing.join(", "))
    };
    Obj::new().n("score", score).s("reason", &reason).finish()
}

/// 从打分模型的回答里取分数（换算到 0–1）和理由：先找 JSON 对象，再找 `score: N`，再找 `N/10`
pub fn parse_judgement(text: &str) -> Option<(f64, String)> {
    // 要的是 0–10 的整数；带小数又不超过 1 的按 0–1 理解
    let norm = |x: f64| {
        if x.fract() != 0.0 && x <= 1.0 {
            x.clamp(0.0, 1.0)
        } else {
            (x / 10.0).clamp(0.0, 1.0)
        }
    };
    if let (Some(a), Some(b)) = (text.find('{'), text.rfind('}')) {
        if a < b {
            if let Ok(j) = Json::parse(&text[a..=b]) {
                let score = match j.get("score") {
                    Some(Json::Num(n)) => Some(*n),
                    Some(Json::Str(s)) => s.trim().parse().ok(),
                    _ => None,
                };
                if let Some(x) = score {
                    let reason = j
                        .get("reason")
                        .and_then(Json::str)
                        .unwrap_or("")
                        .to_string();
                    return Some((norm(x), reason));
                }
            }
        }
    }
    // 数字：从 i 开始的 12.5 这样的写法
    let num_at = |b: &[u8], i: usize| -> Option<(f64, usize)> {
        let mut j = i;
        while j < b.len() && (b[j].is_ascii_digit() || (b[j] == b'.' && j > i)) {
            j += 1;
        }
        let t = std::str::from_utf8(&b[i..j]).ok()?.trim_end_matches('.');
        t.parse::<f64>().ok().map(|x| (x, j))
    };
    let reason: String = text.trim().chars().take(200).collect();
    let low = text.to_ascii_lowercase();
    let b = low.as_bytes();
    if let Some(at) = low.find("score") {
        let mut i = at + 5;
        let mut skipped = 0;
        while i < b.len() && !b[i].is_ascii_digit() && skipped < 3 {
            i += 1;
            skipped += 1;
        }
        if let Some((x, _)) = num_at(b, i) {
            return Some((norm(x), reason));
        }
    }
    // N/10
    for (i, c) in b.iter().enumerate() {
        if c.is_ascii_digit() && (i == 0 || !b[i - 1].is_ascii_digit() && b[i - 1] != b'.') {
            if let Some((x, j)) = num_at(b, i) {
                let rest = low[j..].trim_start();
                if let Some(r) = rest.strip_prefix('/') {
                    let r = r.trim_start();
                    if r.starts_with("10") && !r[2..].starts_with(|c: char| c.is_ascii_digit()) {
                        return Some(((x / 10.0).clamp(0.0, 1.0), reason));
                    }
                }
            }
        }
    }
    None
}

/// 多次采样的统计
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub n: usize,
    pub passed: usize,
    pub rate: f64,
    /// 通过率的 95% Wilson 区间
    pub ci_low: f64,
    pub ci_high: f64,
    /// 模型打分的均值和标准差（有打分时）
    pub judge_mean: Option<f64>,
    pub judge_std: Option<f64>,
}

/// 每次的（通过没有，模型打分）→ 统计
pub fn summarize(samples: &[(bool, Option<f64>)]) -> Stats {
    let n = samples.len();
    let passed = samples.iter().filter(|s| s.0).count();
    if n == 0 {
        return Stats::default();
    }
    let p = passed as f64 / n as f64;
    let z = 1.96f64;
    let nf = n as f64;
    let denom = 1.0 + z * z / nf;
    let centre = (p + z * z / (2.0 * nf)) / denom;
    let half = z * ((p * (1.0 - p) / nf + z * z / (4.0 * nf * nf)).sqrt()) / denom;
    let scores: Vec<f64> = samples.iter().filter_map(|s| s.1).collect();
    let (mean, std) = if scores.is_empty() {
        (None, None)
    } else {
        let m = scores.iter().sum::<f64>() / scores.len() as f64;
        let var = if scores.len() > 1 {
            scores.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / (scores.len() - 1) as f64
        } else {
            0.0
        };
        (Some(m), Some(var.sqrt()))
    };
    Stats {
        n,
        passed,
        rate: p,
        ci_low: (centre - half).max(0.0),
        ci_high: (centre + half).min(1.0),
        judge_mean: mean,
        judge_std: std,
    }
}

/// Pod 名：`eval-<任务名>-<后缀>`，只留小写字母、数字和 `-`
pub fn pod_name(task: &str, suffix: &str) -> String {
    let mut n: String = task
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    n.truncate(40);
    format!("eval-{}-{suffix}", n.trim_matches('-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = r#"
# comment
== kv roundtrip
caps: ask, kv
annotation: model.ak.dev/tools=kv
program: |
  "TOOL kv_get {\"key\":\"a\"}" agent .
  cr
expect: 42
expect-re: ^\[mock
expect-tool: kv_get
== budget
caps: ask
program: "q" ask .
expect-fail: budget exhausted
timeout: 30
"#;

    #[test]
    fn parses_and_scores() {
        let t = parse(SRC).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].caps, vec!["ask", "kv"]);
        assert_eq!(
            t[0].program,
            "\"TOOL kv_get {\\\"key\\\":\\\"a\\\"}\" agent .\ncr\n"
        );
        assert_eq!(t[1].timeout, 30);
        assert_eq!(
            (t[0].samples, t[0].pass_rate, t[0].judge_min),
            (1, 1.0, 0.7)
        );
        let m = manifest(&t[0], &pod_name(&t[0].name, "x1"));
        let j = Json::parse(&m).unwrap();
        assert_eq!(
            j.at(&["metadata", "name"]).and_then(Json::str),
            Some("eval-kv-roundtrip-x1")
        );
        assert_eq!(
            j.at(&["metadata", "annotations", "model.ak.dev/tools"])
                .and_then(Json::str),
            Some("kv")
        );
        let mut o = Outcome {
            phase: "Succeeded".into(),
            log: "[mock-llm] done: kv_get=42".into(),
            ..Outcome::default()
        };
        o.add_transcript(r#"{"steps":[{"kind":"tool","name":"kv_get","inputTokens":3,"outputTokens":2,"costUSD":0.5}]}"#);
        assert_eq!((o.tokens, o.cost), (5, 0.5));
        assert!(checks(&t[0], &o).iter().all(|c| c.1));
        o.tools.clear();
        assert!(!checks(&t[0], &o).iter().all(|c| c.1));
        assert!(parse("caps: x").is_err());
        assert!(parse("== a\nbogus: 1\nprogram: 1").is_err());
    }
}

#[cfg(test)]
mod judge_tests {
    use super::*;

    #[test]
    fn judge_keys_and_scoring() {
        let src = "== j\ncaps: ask\nprogram: 1 .\nsamples: 5\npass-rate: 0.6\njudge-min: 0.5\njudge: |\n  REQUIRE Tokyo\n  REQUIRE Japan\n";
        let t = parse(src).unwrap();
        assert_eq!(t[0].samples, 5);
        assert_eq!(t[0].pass_rate, 0.6);
        assert_eq!(
            t[0].judge.as_deref(),
            Some("REQUIRE Tokyo\nREQUIRE Japan\n")
        );
        assert!(parse("== j\nprogram: 1\nsamples: 0").is_err());
        assert!(parse("== j\nprogram: 1\npass-rate: 2").is_err());
        // 模拟模型的打分
        let p = judge_prompt("say where", "REQUIRE Tokyo\nREQUIRE Japan", "It is Tokyo.");
        let j = mock_judgement(&p);
        assert_eq!(parse_judgement(&j), Some((0.5, "missing: Japan".into())));
        // 真模型的各种写法
        assert_eq!(
            parse_judgement("{\"score\": 8, \"reason\": \"ok\"}")
                .unwrap()
                .0,
            0.8
        );
        assert_eq!(parse_judgement("Score: 7\nfine").unwrap().0, 0.7);
        assert_eq!(parse_judgement("I'd give it 9/10.").unwrap().0, 0.9);
        assert_eq!(parse_judgement("{\"score\": 0.75}").unwrap().0, 0.75);
        assert_eq!(parse_judgement("{\"score\": \"10\"}").unwrap().0, 1.0);
        assert!(parse_judgement("no idea").is_none());
        let o = Outcome {
            phase: "Succeeded".into(),
            judge: Some(0.5),
            ..Outcome::default()
        };
        assert!(checks(&t[0], &o).iter().all(|c| c.1));
    }

    #[test]
    fn sample_statistics() {
        let s = summarize(&[
            (true, Some(1.0)),
            (true, Some(0.8)),
            (false, Some(0.2)),
            (true, None),
        ]);
        assert_eq!((s.n, s.passed), (4, 3));
        assert_eq!(s.rate, 0.75);
        assert!(s.ci_low > 0.29 && s.ci_low < 0.31, "{}", s.ci_low);
        assert!(s.ci_high > 0.95 && s.ci_high < 0.96, "{}", s.ci_high);
        let m = s.judge_mean.unwrap();
        assert!((m - 2.0 / 3.0).abs() < 1e-9);
        assert!((s.judge_std.unwrap() - 0.4163).abs() < 1e-3);
        assert_eq!(summarize(&[]).n, 0);
        let all = summarize(&[(true, None); 10]);
        assert_eq!(all.ci_high, 1.0);
        assert!(all.ci_low > 0.69);
    }
}
