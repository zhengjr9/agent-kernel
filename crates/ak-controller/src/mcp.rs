//! MCP（Model Context Protocol）客户端，Streamable HTTP 传输：JSON-RPC 2.0 用 POST 发过去，
//! 响应是 `application/json` 或者 `text/event-stream`（SSE 里的 JSON-RPC 消息）。
//! 服务器给了 `Mcp-Session-Id` 就在后面的请求里带上。
//!
//! 老的 HTTP+SSE 传输（先 GET 一条 SSE 流拿到 endpoint，再往 endpoint POST）还不支持。
use crate::json::{esc, Json};
use crate::model::{request, SseParser, ToolSpec};
use std::time::{Duration, Instant};

pub const PROTOCOL: &str = "2025-06-18";

#[derive(Debug, Clone)]
pub struct Session {
    pub name: String,
    pub url: String,
    pub session: Option<String>,
    /// NetworkPolicy 的出站白名单（Pod 的；None 不限）
    pub egress: Option<String>,
    /// JSON-RPC 编号：克隆出来的会话（并行调用）共用一个计数器
    next_id: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub trace: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub schema: Json,
}

const TIMEOUT: Duration = Duration::from_secs(30);

impl Session {
    pub fn new(name: &str, url: &str, egress: Option<String>, trace: &str) -> Session {
        Session {
            name: name.into(),
            url: url.into(),
            session: None,
            egress,
            next_id: Default::default(),
            trace: trace.into(),
        }
    }

    fn post(&mut self, body: &str, want: Option<u64>) -> Result<Option<Json>, String> {
        let mut headers: Vec<(&str, String)> = vec![
            ("Content-Type", "application/json".into()),
            ("Accept", "application/json, text/event-stream".into()),
            ("MCP-Protocol-Version", PROTOCOL.into()),
            ("X-AK-Trace-Id", self.trace.clone()),
        ];
        if let Some(s) = &self.session {
            headers.push(("Mcp-Session-Id", s.clone()));
        }
        let mut parser = SseParser::default();
        let mut found: Option<Json> = None;
        let resp = {
            let mut on_line = |l: &str| -> bool {
                if let Some((_, data)) = parser.line(l) {
                    if let Ok(j) = Json::parse(&data) {
                        if want.is_some() && j.get("id").and_then(Json::u64) == want {
                            found = Some(j);
                            return false;
                        }
                    }
                }
                true
            };
            request(
                "POST",
                &self.url,
                &headers,
                body,
                Instant::now() + TIMEOUT,
                self.egress.as_deref(),
                Some(&mut on_line),
            )
            .map_err(|f| format!("MCP server {}: {}", self.name, f.msg))?
        };
        if let Some(sid) = resp.header("mcp-session-id") {
            self.session = Some(sid.to_string());
        }
        if !(200..300).contains(&resp.code) {
            return Err(format!(
                "MCP server {}: HTTP {}: {}",
                self.name,
                resp.code,
                crate::model::clip(resp.body.trim(), 200)
            ));
        }
        if want.is_none() {
            return Ok(None);
        }
        if found.is_none() && !resp.body.trim().is_empty() {
            let j = Json::parse(&resp.body)
                .map_err(|e| format!("MCP server {}: bad response: {e}", self.name))?;
            // 也可能是一批（数组）
            found = match j {
                Json::Arr(a) => a
                    .into_iter()
                    .find(|m| m.get("id").and_then(Json::u64) == want),
                j => Some(j),
            };
        }
        let j = found.ok_or_else(|| format!("MCP server {}: no response", self.name))?;
        if let Some(e) = j.get("error") {
            return Err(format!(
                "MCP server {}: {}",
                self.name,
                e.get("message").and_then(Json::str).unwrap_or("error")
            ));
        }
        Ok(j.get("result").cloned())
    }

    fn call(&mut self, method: &str, params: &str) -> Result<Json, String> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let body =
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#);
        Ok(self.post(&body, Some(id))?.unwrap_or(Json::Null))
    }

    /// initialize + notifications/initialized
    pub fn initialize(&mut self) -> Result<(), String> {
        let params = format!(
            r#"{{"protocolVersion":"{PROTOCOL}","capabilities":{{}},"clientInfo":{{"name":"akd","version":{}}}}}"#,
            esc(ak_proto::VERSION)
        );
        self.call("initialize", &params)?;
        self.post(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            None,
        )?;
        Ok(())
    }

    /// tools/list（跟着 nextCursor 翻页，最多 10 页）
    pub fn list_tools(&mut self) -> Result<Vec<McpTool>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..10 {
            let params = match &cursor {
                Some(c) => format!(r#"{{"cursor":{}}}"#, esc(c)),
                None => "{}".into(),
            };
            let r = self.call("tools/list", &params)?;
            for t in r.get("tools").and_then(Json::arr).unwrap_or(&[]) {
                let Some(name) = t.get("name").and_then(Json::str) else {
                    continue;
                };
                out.push(McpTool {
                    name: name.into(),
                    description: t
                        .get("description")
                        .and_then(Json::str)
                        .unwrap_or("")
                        .into(),
                    schema: t.get("inputSchema").cloned().unwrap_or_else(|| {
                        Json::parse(r#"{"type":"object","properties":{}}"#).unwrap()
                    }),
                });
            }
            cursor = r.get("nextCursor").and_then(Json::str).map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// tools/call：返回 (文本, 是不是错误)
    pub fn call_tool(&mut self, tool: &str, args: &Json) -> Result<(String, bool), String> {
        let params = format!(r#"{{"name":{},"arguments":{args}}}"#, esc(tool));
        let r = self.call("tools/call", &params)?;
        let mut text = String::new();
        for c in r.get("content").and_then(Json::arr).unwrap_or(&[]) {
            if !text.is_empty() {
                text.push('\n');
            }
            match c.get("type").and_then(Json::str) {
                Some("text") => text.push_str(c.get("text").and_then(Json::str).unwrap_or("")),
                Some(other) => text.push_str(&format!("[{other} content]")),
                None => {}
            }
        }
        if text.is_empty() {
            if let Some(sc) = r.get("structuredContent") {
                text = sc.to_string();
            }
        }
        let err = r.get("isError").and_then(Json::bool).unwrap_or(false);
        Ok((text, err))
    }
}

/// 工具名只能是 `[a-zA-Z0-9_-]`，最长 64（两家 API 都这么要求）。
pub fn sanitize(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    s.truncate(64);
    s
}

/// MCP 服务器的一个工具给模型时的样子：名字是 `mcp_<服务器>_<工具>`。
pub fn spec_of(server: &str, t: &McpTool) -> ToolSpec {
    ToolSpec {
        name: sanitize(&format!("mcp_{server}_{}", t.name)),
        description: if t.description.is_empty() {
            format!("Tool {} on MCP server {server}", t.name)
        } else {
            t.description.clone()
        },
        schema: t.schema.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// 一个按顺序回答的假 MCP 服务器（第一个回答带会话编号，tools/list 用 SSE 回）
    fn fake() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            let answers = [
                ("application/json", r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}"#.to_string(), true),
                ("", String::new(), false),
                ("text/event-stream", "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"add\",\"description\":\"adds\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"a\":{\"type\":\"number\"}}}}]}}\n\n".to_string(), false),
                ("application/json", r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"5"}],"isError":false}}"#.to_string(), false),
            ];
            for (ct, body, sid) in answers {
                let (mut s, _) = l.accept().unwrap();
                // 请求头和请求体是分两次写的：读到 Content-Length 那么多为止
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = s.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let txt = String::from_utf8_lossy(&buf).to_string();
                    if let Some(i) = txt.find("\r\n\r\n") {
                        let len = txt[..i]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buf.len() >= i + 4 + len {
                            break;
                        }
                    }
                }
                seen2
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf).to_string());
                let resp = if ct.is_empty() {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\n{}Content-Length: {}\r\n\r\n{body}",
                        if sid { "Mcp-Session-Id: sess-7\r\n" } else { "" },
                        body.len()
                    )
                };
                s.write_all(resp.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}/mcp"), seen)
    }

    #[test]
    fn initialize_list_and_call() {
        let (url, seen) = fake();
        let mut s = Session::new("calc", &url, None, "tr");
        s.initialize().unwrap();
        let tools = s.list_tools().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(spec_of("calc", &tools[0]).name, "mcp_calc_add");
        let (text, err) = s
            .call_tool("add", &Json::parse(r#"{"a":2}"#).unwrap())
            .unwrap();
        assert_eq!((text.as_str(), err), ("5", false));
        let seen = seen.lock().unwrap();
        assert!(seen[0].contains(r#""method":"initialize""#));
        assert!(!seen[0].contains("Mcp-Session-Id"));
        assert!(seen[1].contains("Mcp-Session-Id: sess-7\r\n"));
        assert!(seen[3].contains(r#""name":"add","arguments":{"a":2}"#));
    }

    #[test]
    fn egress_policy_applies() {
        let mut s = Session::new(
            "x",
            "http://127.0.0.1:9/mcp",
            Some("10.0.0.0/8:*".into()),
            "",
        );
        let e = s.initialize().unwrap_err();
        assert!(e.contains("denied by NetworkPolicy"), "{e}");
    }

    #[test]
    fn names() {
        assert_eq!(sanitize("a.b c"), "a_b_c");
        assert_eq!(sanitize(&"x".repeat(80)).len(), 64);
    }
}
