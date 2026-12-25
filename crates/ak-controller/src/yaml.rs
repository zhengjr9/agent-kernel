//! 够用的 YAML 子集解析器：把 k8s 风格的 YAML 清单转成 [`Json`]。
//!
//! 支持：块映射、块序列（`- `，含 `- key: v` 的紧凑写法）、标量（数字/布尔/null/带引号字符串）、
//! `|` `|-` `>` 块文本（方便直接在清单里写 AgentScript）、行内 JSON 风格的 `[...]` `{...}`、
//! `#` 注释、`---` 多文档。不支持锚点、别名、标签、复杂键。
use crate::json::Json;

#[derive(Debug)]
struct Line<'a> {
    indent: usize,
    text: &'a str,
    no: usize,
}

/// 解析一个或多个文档；多文档返回数组。
pub fn parse_documents(src: &str) -> Result<Vec<Json>, String> {
    let mut docs = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    for l in src.lines() {
        if l.trim_end() == "---" || l.starts_with("--- ") {
            docs.push(std::mem::take(&mut cur));
        } else if l.trim_end() == "..." {
            continue;
        } else {
            cur.push(l);
        }
    }
    docs.push(cur);
    let mut out = Vec::new();
    for d in docs {
        let raw: Vec<&str> = d;
        if raw.iter().all(|l| strip_comment(l).trim().is_empty()) {
            continue;
        }
        out.push(parse_lines(&raw)?);
    }
    Ok(out)
}

pub fn parse(src: &str) -> Result<Json, String> {
    let mut docs = parse_documents(src)?;
    match docs.len() {
        0 => Err("yaml: empty document".into()),
        1 => Ok(docs.remove(0)),
        _ => Ok(Json::Arr(docs)),
    }
}

fn strip_comment(l: &str) -> &str {
    // 引号外的 " #" 或行首 # 开始注释
    let b = l.as_bytes();
    let (mut sq, mut dq) = (false, false);
    for i in 0..b.len() {
        match b[i] {
            b'\'' if !dq => sq = !sq,
            b'"' if !sq => dq = !dq,
            b'#' if !sq && !dq && (i == 0 || b[i - 1] == b' ' || b[i - 1] == b'\t') => {
                return &l[..i]
            }
            _ => {}
        }
    }
    l
}

fn parse_lines(raw: &[&str]) -> Result<Json, String> {
    let mut p = Parser { raw, i: 0 };
    p.skip_blank();
    let ind = p.peek().map(|l| l.indent).unwrap_or(0);
    let v = p.block(ind)?;
    p.skip_blank();
    if let Some(l) = p.peek() {
        return Err(format!("yaml: line {}: unexpected content", l.no));
    }
    Ok(v)
}

struct Parser<'a> {
    raw: &'a [&'a str],
    i: usize,
}

impl<'a> Parser<'a> {
    fn line(&self, i: usize) -> Option<Line<'a>> {
        let r = *self.raw.get(i)?;
        let t = strip_comment(r).trim_end();
        let indent = t.len() - t.trim_start().len();
        Some(Line {
            indent,
            text: t.trim_start(),
            no: i + 1,
        })
    }
    fn skip_blank(&mut self) {
        while let Some(l) = self.line(self.i) {
            if !l.text.is_empty() {
                break;
            }
            self.i += 1;
        }
    }
    fn peek(&mut self) -> Option<Line<'a>> {
        self.skip_blank();
        self.line(self.i)
    }

    /// 解析缩进为 `ind` 的块（映射或序列）。
    fn block(&mut self, ind: usize) -> Result<Json, String> {
        let Some(first) = self.peek() else {
            return Ok(Json::Null);
        };
        if first.text == "-" || first.text.starts_with("- ") {
            self.seq(ind)
        } else {
            self.map(ind)
        }
    }

    fn seq(&mut self, ind: usize) -> Result<Json, String> {
        let mut items = Vec::new();
        while let Some(l) = self.peek() {
            if l.indent < ind {
                break;
            }
            if l.indent > ind {
                return Err(format!("yaml: line {}: bad indentation", l.no));
            }
            if !(l.text == "-" || l.text.starts_with("- ")) {
                break;
            }
            let rest = l.text[1..].trim_start();
            self.i += 1;
            if rest.is_empty() {
                let child = self.peek().filter(|c| c.indent > ind).map(|c| c.indent);
                items.push(match child {
                    Some(ci) => self.block(ci)?,
                    None => Json::Null,
                });
            } else if is_map_entry(rest) {
                // `- key: value` 紧凑映射：后续同级键缩进 = ind + 2（按 "- " 后的位置）
                let inner = ind + (l.text.len() - rest.len());
                items.push(self.map_from(inner, Some(rest), l.no)?);
            } else {
                items.push(self.scalar_or_text(rest, ind, l.no)?);
            }
        }
        Ok(Json::Arr(items))
    }

    fn map(&mut self, ind: usize) -> Result<Json, String> {
        self.map_from(ind, None, 0)
    }

    /// 解析映射；`first` 是已经从 "- " 后面取出的第一项。
    fn map_from(
        &mut self,
        ind: usize,
        first: Option<&'a str>,
        first_no: usize,
    ) -> Result<Json, String> {
        let mut obj: Vec<(String, Json)> = Vec::new();
        let mut pending = first.map(|t| (t, first_no));
        loop {
            let (text, no) = match pending.take() {
                Some(x) => x,
                None => {
                    let Some(l) = self.peek() else { break };
                    if l.indent < ind {
                        break;
                    }
                    if l.indent > ind {
                        return Err(format!("yaml: line {}: bad indentation", l.no));
                    }
                    if l.text.starts_with("- ") || l.text == "-" {
                        break;
                    }
                    self.i += 1;
                    (l.text, l.no)
                }
            };
            let (k, v) =
                split_key(text).ok_or_else(|| format!("yaml: line {no}: expected 'key: value'"))?;
            let key = unquote(k);
            let val = if v.is_empty() {
                match self.peek() {
                    Some(c) if c.indent > ind => self.block(c.indent)?,
                    // 序列可以和键同缩进
                    Some(c) if c.indent == ind && (c.text.starts_with("- ") || c.text == "-") => {
                        self.seq(ind)?
                    }
                    _ => Json::Null,
                }
            } else {
                self.scalar_or_text(v, ind, no)?
            };
            if obj.iter().any(|(kk, _)| *kk == key) {
                return Err(format!("yaml: line {no}: duplicate key {key:?}"));
            }
            obj.push((key, val));
        }
        Ok(Json::Obj(obj))
    }

    fn scalar_or_text(&mut self, v: &str, ind: usize, no: usize) -> Result<Json, String> {
        if v == "|" || v == "|-" || v == "|+" || v == ">" || v == ">-" {
            return Ok(Json::Str(self.block_text(v, ind)));
        }
        if v.starts_with('[') || v.starts_with('{') {
            return flow(v).map_err(|e| format!("yaml: line {no}: {e}"));
        }
        Ok(scalar(v))
    }

    /// 块文本：取所有比 `ind` 缩进更深的行（空行保留）。
    fn block_text(&mut self, style: &str, ind: usize) -> String {
        let mut lines: Vec<&str> = Vec::new();
        let mut base: Option<usize> = None;
        while let Some(&r) = self.raw.get(self.i) {
            let trimmed = r.trim_end();
            if trimmed.trim().is_empty() {
                lines.push("");
                self.i += 1;
                continue;
            }
            let indent = trimmed.len() - trimmed.trim_start().len();
            if indent <= ind {
                break;
            }
            let b = *base.get_or_insert(indent);
            lines.push(if indent >= b {
                &trimmed[b..]
            } else {
                trimmed.trim_start()
            });
            self.i += 1;
        }
        while lines.last() == Some(&"") {
            lines.pop();
        }
        let mut s = if style.starts_with('>') {
            let mut out = String::new();
            for (i, l) in lines.iter().enumerate() {
                if i > 0 {
                    out.push(if l.is_empty() || lines[i - 1].is_empty() {
                        '\n'
                    } else {
                        ' '
                    });
                }
                out.push_str(l);
            }
            out
        } else {
            lines.join("\n")
        };
        if !style.ends_with('-') {
            s.push('\n');
        }
        s
    }
}

fn is_map_entry(t: &str) -> bool {
    split_key(t).is_some()
}

/// `key: value` → (key, value)。键可以带引号；值可以为空。
fn split_key(t: &str) -> Option<(&str, &str)> {
    let b = t.as_bytes();
    let end = if b.first() == Some(&b'"') || b.first() == Some(&b'\'') {
        let q = b[0];
        let close = t[1..].find(q as char)? + 1;
        close + 1
    } else {
        let mut i = 0;
        loop {
            let j = t[i..].find(':')? + i;
            if j + 1 == t.len() || b[j + 1] == b' ' {
                break j;
            }
            i = j + 1;
        }
    };
    if t.get(end..end + 1) != Some(":") {
        return None;
    }
    let k = &t[..end];
    if k.is_empty() || k.contains(['[', '{']) {
        return None;
    }
    Some((k.trim(), t[end + 1..].trim()))
}

fn unquote(s: &str) -> String {
    match scalar(s) {
        Json::Str(x) => x,
        other => other.to_string(),
    }
}

fn scalar(v: &str) -> Json {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        return Json::parse(v).unwrap_or_else(|_| Json::Str(v[1..v.len() - 1].to_string()));
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return Json::Str(v[1..v.len() - 1].replace("''", "'"));
    }
    match v {
        "" | "~" | "null" | "Null" | "NULL" => return Json::Null,
        "true" | "True" | "TRUE" => return Json::Bool(true),
        "false" | "False" | "FALSE" => return Json::Bool(false),
        _ => {}
    }
    let numeric = v
        .bytes()
        .all(|c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E'))
        && v.bytes().any(|c| c.is_ascii_digit())
        && !(v.len() > 1 && v.starts_with('0') && !v.starts_with("0."));
    if numeric {
        if let Ok(n) = v.parse::<f64>() {
            return Json::Num(n);
        }
    }
    Json::Str(v.to_string())
}

/// 行内 `[a, b]` / `{k: v}`，可以嵌套（`{labels: {app: web}, ports: [80, 443]}`）。
fn flow(v: &str) -> Result<Json, String> {
    if let Ok(j) = Json::parse(v) {
        return Ok(j);
    }
    let b = v.as_bytes();
    let mut i = 0;
    let j = flow_value(b, &mut i)?;
    skip_ws(b, &mut i);
    if i != b.len() {
        return Err(format!(
            "unexpected text after flow collection: {}",
            &v[i..]
        ));
    }
    Ok(j)
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn flow_value(b: &[u8], i: &mut usize) -> Result<Json, String> {
    skip_ws(b, i);
    match b.get(*i) {
        Some(b'[') => {
            *i += 1;
            let mut out = Vec::new();
            loop {
                skip_ws(b, i);
                match b.get(*i) {
                    None => return Err("unterminated [".into()),
                    Some(b']') => {
                        *i += 1;
                        return Ok(Json::Arr(out));
                    }
                    Some(b',') => *i += 1,
                    _ => out.push(flow_value(b, i)?),
                }
            }
        }
        Some(b'{') => {
            *i += 1;
            let mut out = Vec::new();
            loop {
                skip_ws(b, i);
                match b.get(*i) {
                    None => return Err("unterminated {".into()),
                    Some(b'}') => {
                        *i += 1;
                        return Ok(Json::Obj(out));
                    }
                    Some(b',') => *i += 1,
                    _ => {
                        let k = flow_scalar(b, i, true)?;
                        skip_ws(b, i);
                        if b.get(*i) != Some(&b':') {
                            return Err("bad flow mapping".into());
                        }
                        *i += 1;
                        skip_ws(b, i);
                        let val = match b.get(*i) {
                            Some(b',') | Some(b'}') => Json::Null,
                            _ => flow_value(b, i)?,
                        };
                        let key = match k {
                            Json::Str(s) => s,
                            other => other.to_string(),
                        };
                        out.push((key, val));
                    }
                }
            }
        }
        Some(_) => flow_scalar(b, i, false),
        None => Err("missing value in flow collection".into()),
    }
}

/// 引号字符串或者普通标量；普通标量到 `,` `]` `}`（作键时还有 `:`）为止。
fn flow_scalar(b: &[u8], i: &mut usize, key: bool) -> Result<Json, String> {
    skip_ws(b, i);
    if let Some(&q) = b.get(*i).filter(|c| **c == b'"' || **c == b'\'') {
        let start = *i;
        *i += 1;
        while *i < b.len() && b[*i] != q {
            if q == b'"' && b[*i] == b'\\' {
                *i += 1;
            }
            *i += 1;
        }
        if *i >= b.len() {
            return Err("unterminated string".into());
        }
        *i += 1;
        let raw = core::str::from_utf8(&b[start..*i]).map_err(|e| e.to_string())?;
        return Ok(Json::Str(unquote(raw)));
    }
    let start = *i;
    while *i < b.len() {
        let c = b[*i];
        if c == b',' || c == b']' || c == b'}' {
            break;
        }
        // 键里的 `:` 后面跟空白或结束才算分隔（`http://x` 这样的值里也有冒号）
        if key
            && c == b':'
            && b.get(*i + 1)
                .is_none_or(|n| n.is_ascii_whitespace() || *n == b',' || *n == b'}')
        {
            break;
        }
        *i += 1;
    }
    let raw = core::str::from_utf8(&b[start..*i])
        .map_err(|e| e.to_string())?
        .trim();
    Ok(if key {
        Json::Str(unquote(raw))
    } else {
        scalar(raw)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest() {
        let y = r#"
# 注释
apiVersion: apps/v1
kind: Deployment
metadata:
  name: agents   # 行尾注释
  labels: {app: agent, tier: "ai"}
spec:
  replicas: 3
  template:
    spec:
      caps: [kv, ask]
      env:
      - name: GREETING
        value: "hello # not a comment"
      - name: N
        value: '42'
      program: |
        : sq dup * ;
        "x" emit

        5 sq .
      note: >-
        folded
        text
"#;
        let j = parse(y).unwrap();
        assert_eq!(
            j.at(&["metadata", "name"]).and_then(Json::str),
            Some("agents")
        );
        assert_eq!(
            j.at(&["metadata", "labels", "tier"]).and_then(Json::str),
            Some("ai")
        );
        assert_eq!(j.at(&["spec", "replicas"]).and_then(Json::u64), Some(3));
        let t = j.at(&["spec", "template", "spec"]).unwrap();
        assert_eq!(t.get("caps").and_then(Json::arr).map(|a| a.len()), Some(2));
        let env = t.get("env").and_then(Json::arr).unwrap();
        assert_eq!(
            env[0].get("value").and_then(Json::str),
            Some("hello # not a comment")
        );
        assert_eq!(env[1].get("value").and_then(Json::str), Some("42"));
        assert_eq!(
            t.get("program").and_then(Json::str),
            Some(": sq dup * ;\n\"x\" emit\n\n5 sq .\n")
        );
        assert_eq!(t.get("note").and_then(Json::str), Some("folded text"));
    }

    #[test]
    fn nested_flow() {
        let j = parse("metadata: {name: c, labels: {role: client, tier: \"a,b\"}}\nports: [{port: 80}, 443]\nurl: {u: http://x:1/y}\n").unwrap();
        assert_eq!(
            j.get("metadata")
                .unwrap()
                .get("labels")
                .unwrap()
                .get("role")
                .unwrap()
                .str(),
            Some("client")
        );
        assert_eq!(
            j.get("metadata")
                .unwrap()
                .get("labels")
                .unwrap()
                .get("tier")
                .unwrap()
                .str(),
            Some("a,b")
        );
        assert_eq!(
            j.get("ports").unwrap().arr().unwrap()[0]
                .get("port")
                .unwrap()
                .u64(),
            Some(80)
        );
        assert_eq!(
            j.get("url").unwrap().get("u").unwrap().str(),
            Some("http://x:1/y")
        );
    }

    #[test]
    fn multi_doc_and_lists() {
        let y = "kind: ConfigMap\nmetadata:\n  name: a\ndata:\n  k: v\n---\nkind: Pod\nmetadata:\n  name: b\nitems:\n- 1\n- two\n-\n  nested: true\n";
        let docs = parse_documents(y).unwrap();
        assert_eq!(docs.len(), 2);
        let items = docs[1].get("items").and_then(Json::arr).unwrap();
        assert_eq!(items[0], Json::Num(1.0));
        assert_eq!(items[1], Json::Str("two".into()));
        assert_eq!(items[2].get("nested"), Some(&Json::Bool(true)));
        assert!(parse("a: 1\n  b: 2\n").is_err());
        assert!(parse("a: 1\na: 2\n").is_err());
    }
}
