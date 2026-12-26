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
//! ```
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
            "program" if v == "|" => {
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
                task.program = p;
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
    c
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
