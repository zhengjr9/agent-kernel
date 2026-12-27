#!/usr/bin/env python3
"""假的模型服务器和 MCP 服务器（给 scripts/agent-harness-test.sh 和 scripts/harness-persist-test.sh 用，
不连任何真的模型 API）。

  fake-llm.py PORT [--tls-port P --cert C --key-file K] [--log FILE] [--key API_KEY]

- POST /v1/messages              Anthropic Messages API（检查 x-api-key、anthropic-version）
- POST /v1/chat/completions      OpenAI 兼容的 Chat Completions（检查 Authorization: Bearer）
- POST /mcp                      MCP Streamable HTTP：initialize、tools/list（SSE 回答）、tools/call
- GET  /requests                 收到过的模型请求（JSON 数组，去掉了密钥）
- POST /tool/<名字>[?sleep=秒]   假的有副作用的工具（数调用次数），GET /toolcount 看次数

回答是确定性的：
- 最后一条用户消息里有 `TOOL 名字 {参数}` 行、请求带了工具、还没有工具结果：按这些行发起工具调用（多行就是并行）
- 最后一条消息是工具结果：回 `done: 名字=结果; …`
- 否则回 `echo: <最后一条用户消息>`，有历史时加 `(turn N; first: <第一条用户消息>)`；带 [sys:<系统提示词开头>]

模型名决定故障：
- flaky：每个请求先回 429（Retry-After: 0），下一次成功
- slow：每个请求先睡 3 秒（客户端超时会触发），下一次成功
- down：总是 503
- stream 请求（"stream": true）用 SSE + chunked 编码一段一段地发，每段之间停 0.2 秒
"""
import json
import ssl
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ARGS = sys.argv[1:]
PORT = int(ARGS[0])


def opt(name, default=None):
    if name in ARGS:
        return ARGS[ARGS.index(name) + 1]
    return default


KEY = opt("--key", "sk-fake-test")
LOG = opt("--log")
LOCK = threading.Lock()
REQUESTS = []
FAULTS = {}  # (model) -> 下一次要不要出错
TOOLCOUNT = {}  # 假工具（POST /tool/<名字>）被调用了几次


def log(entry):
    with LOCK:
        REQUESTS.append(entry)
        if LOG:
            with open(LOG, "a") as f:
                f.write(json.dumps(entry) + "\n")


def fault_now(model):
    """flaky / slow：交替出错和成功"""
    with LOCK:
        bad = not FAULTS.get(model, False)
        FAULTS[model] = bad
        return bad


def text_of(content):
    if isinstance(content, str):
        return content
    out = []
    for b in content or []:
        if b.get("type") == "text":
            out.append(b.get("text", ""))
    return "".join(out)


SLEPT = set()  # (任务的哈希, 第几轮)：SLEEP<n> 只睡一次（akd 重启以后重发的同一轮马上回答）


def tool_lines(text, prefix):
    out = []
    for i, line in enumerate(l.strip()[len(prefix):] for l in text.splitlines() if l.strip().startswith(prefix)):
        name, _, args = line.partition(" ")
        try:
            a = json.loads(args or "{}")
        except ValueError:
            a = {}
        out.append((name, a))
    return out


def decide(system, msgs, tools):
    """msgs: [(role, text, tool_results[(name, content)], tool_uses[(id,name)])] → (text, calls)

    多轮的工具调用：任务（第一条用户消息）里写 `R<n> TOOL 名字 {参数}`，第 n 轮（前面有 n-1 轮工具结果）
    就调这些；`SLEEP<n> 秒` 让第 n 轮的回答先睡这么久（同一个任务同一轮只睡一次）。"""
    last = msgs[-1] if msgs else ("user", "", [], [])
    goal = next((m[1] for m in msgs if m[0] == "user" and not m[2]), "")
    rnd = 1 + sum(1 for m in msgs if m[0] == "assistant" and m[3])
    for line in goal.splitlines():
        if line.strip().startswith("SLEEP%d " % rnd):
            key = (hash(goal), rnd)
            with LOCK:
                first = key not in SLEPT
                SLEPT.add(key)
            if first:
                time.sleep(float(line.split()[1]))
    if tools:
        planned = tool_lines(goal, "R%d TOOL " % rnd)
        if planned:
            return "", [("call_%d_%d" % (rnd, i), n, a) for i, (n, a) in enumerate(planned)]
    if last[2]:
        parts = ["%s=%s" % (n, c.strip()) for n, c in last[2]]
        return "done: " + "; ".join(parts), []
    text = last[1]
    calls = []
    if tools:
        for i, (name, a) in enumerate(tool_lines(text, "TOOL ")):
            calls.append(("call_%d_%d" % (len(msgs), i), name, a))
    if calls:
        return "", calls
    users = [m for m in msgs if m[0] == "user" and not m[2]]
    reply = "echo: " + text
    if len(users) > 1:
        reply += " (turn %d; first: %s)" % (len(users), users[0][1][:60])
    if system:
        reply += " [sys:%s]" % system[:40].replace("\n", " ")
    return reply, []


def anthropic_msgs(body):
    names = {}
    out = []
    for m in body.get("messages", []):
        c = m.get("content")
        results, uses = [], []
        if isinstance(c, list):
            for b in c:
                if b.get("type") == "tool_use":
                    names[b["id"]] = b["name"]
                    uses.append((b["id"], b["name"]))
                if b.get("type") == "tool_result":
                    content = b.get("content")
                    if isinstance(content, list):
                        content = text_of(content)
                    prefix = "error: " if b.get("is_error") else ""
                    results.append((names.get(b.get("tool_use_id"), "?"), prefix + str(content)))
        out.append((m["role"], text_of(c), results, uses))
    return out


def openai_msgs(body):
    names = {}
    out = []
    system = ""
    for m in body.get("messages", []):
        role = m.get("role")
        if role == "system":
            system = m.get("content") or ""
            continue
        if role == "assistant":
            uses = []
            for tc in m.get("tool_calls") or []:
                names[tc["id"]] = tc["function"]["name"]
                uses.append((tc["id"], tc["function"]["name"]))
            out.append(("assistant", m.get("content") or "", [], uses))
        elif role == "tool":
            r = (names.get(m.get("tool_call_id"), "?"), m.get("content") or "")
            if out and out[-1][0] == "user" and out[-1][2]:
                out[-1][2].append(r)
            else:
                out.append(("user", "", [r], []))
        else:
            out.append(("user", text_of(m.get("content")), [], []))
    return system, out


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def send(self, code, body, ctype="application/json", headers=()):
        data = body.encode() if isinstance(body, str) else body
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        for k, v in headers:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def chunk(self, data):
        data = data.encode()
        self.wfile.write(b"%x\r\n%s\r\n" % (len(data), data))
        self.wfile.flush()

    def do_GET(self):
        if self.path == "/requests":
            with LOCK:
                self.send(200, json.dumps(REQUESTS))
        elif self.path == "/toolcount":
            with LOCK:
                self.send(200, json.dumps(TOOLCOUNT))
        else:
            self.send(404, "{}")

    def tool(self, raw):
        """假的有副作用的工具：POST /tool/<名字>[?sleep=秒] 数调用次数（`GET /toolcount` 看），可以先睡一会儿"""
        path, _, query = self.path.partition("?")
        name = path[len("/tool/"):]
        with LOCK:
            TOOLCOUNT[name] = TOOLCOUNT.get(name, 0) + 1
            n = TOOLCOUNT[name]
        log({"path": "/tool", "tool": name, "body": raw, "n": n, "t": time.time()})
        for kv in query.split("&"):
            k, _, v = kv.partition("=")
            if k == "sleep":
                time.sleep(float(v))
        self.send(200, "ok %s #%d" % (name, n), ctype="text/plain")

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n).decode()
        if self.path.startswith("/tool/"):
            return self.tool(raw)
        try:
            body = json.loads(raw) if raw else {}
        except ValueError:
            return self.send(400, '{"error":{"message":"bad json"}}')
        if self.path == "/mcp":
            return self.mcp(body)
        anthropic = self.path == "/v1/messages"
        if not anthropic and self.path not in ("/v1/chat/completions", "/chat/completions"):
            return self.send(404, '{"error":{"message":"no such endpoint"}}')
        if anthropic:
            auth_ok = self.headers.get("x-api-key") == KEY and self.headers.get("anthropic-version")
        else:
            auth_ok = self.headers.get("Authorization") == "Bearer " + KEY
        model = body.get("model", "")
        log({
            "path": self.path,
            "model": model,
            "auth_ok": bool(auth_ok),
            "trace": self.headers.get("X-AK-Trace-Id", ""),
            "system": body.get("system") if anthropic else next(
                (m.get("content") for m in body.get("messages", []) if m.get("role") == "system"), None),
            "temperature": body.get("temperature"),
            "max_tokens": body.get("max_tokens"),
            "stream": bool(body.get("stream")),
            "tools": [t.get("name") or t.get("function", {}).get("name") for t in body.get("tools", [])],
            "messages": len(body.get("messages", [])),
        })
        if not auth_ok:
            kind = "authentication_error"
            return self.send(401, json.dumps({"type": "error", "error": {"type": kind, "message": "invalid api key"}}))
        if model == "down":
            return self.send(503, '{"error":{"message":"service unavailable"}}')
        if model == "flaky" and fault_now(model):
            return self.send(429, '{"error":{"message":"rate limited, slow down"}}', headers=[("Retry-After", "0")])
        if model == "slow" and fault_now(model):
            time.sleep(3)
            try:
                self.send(200, "{}")
            except OSError:
                pass
            return
        if anthropic:
            system = body.get("system") or ""
            msgs = anthropic_msgs(body)
        else:
            system, msgs = openai_msgs(body)
        text, calls = decide(system, msgs, body.get("tools"))
        tin = max(1, len(raw) // 4)
        tout = max(1, len(text) // 4 + 8 * len(calls))
        if body.get("stream"):
            return self.stream(anthropic, text, calls, tin, tout)
        if anthropic:
            content = []
            if text:
                content.append({"type": "text", "text": text})
            for cid, name, args in calls:
                content.append({"type": "tool_use", "id": cid, "name": name, "input": args})
            self.send(200, json.dumps({
                "id": "msg_fake", "type": "message", "role": "assistant", "model": model,
                "content": content, "stop_reason": "tool_use" if calls else "end_turn",
                "usage": {"input_tokens": tin, "output_tokens": tout}}))
        else:
            msg = {"role": "assistant", "content": text or None}
            if calls:
                msg["tool_calls"] = [{"id": cid, "type": "function",
                                      "function": {"name": name, "arguments": json.dumps(args)}}
                                     for cid, name, args in calls]
            self.send(200, json.dumps({
                "id": "chatcmpl-fake", "object": "chat.completion", "model": model,
                "choices": [{"index": 0, "message": msg, "finish_reason": "tool_calls" if calls else "stop"}],
                "usage": {"prompt_tokens": tin, "completion_tokens": tout}}))

    def stream(self, anthropic, text, calls, tin, tout):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        pieces = [text[i:i + 8] for i in range(0, len(text), 8)] if text else []

        def ev(name, obj):
            if anthropic:
                self.chunk("event: %s\ndata: %s\n\n" % (name, json.dumps(obj)))
            else:
                self.chunk("data: %s\n\n" % json.dumps(obj))

        if anthropic:
            ev("message_start", {"type": "message_start", "message": {
                "id": "msg_fake", "role": "assistant", "content": [],
                "usage": {"input_tokens": tin, "output_tokens": 1}}})
            idx = 0
            if pieces:
                ev("content_block_start", {"type": "content_block_start", "index": 0,
                                           "content_block": {"type": "text", "text": ""}})
                for p in pieces:
                    time.sleep(0.2)
                    ev("content_block_delta", {"type": "content_block_delta", "index": 0,
                                               "delta": {"type": "text_delta", "text": p}})
                ev("content_block_stop", {"type": "content_block_stop", "index": 0})
                idx = 1
            self.chunk(": keep-alive comment\n\n")
            for cid, name, args in calls:
                ev("content_block_start", {"type": "content_block_start", "index": idx,
                                           "content_block": {"type": "tool_use", "id": cid, "name": name, "input": {}}})
                a = json.dumps(args)
                for part in (a[:len(a) // 2], a[len(a) // 2:]):
                    ev("content_block_delta", {"type": "content_block_delta", "index": idx,
                                               "delta": {"type": "input_json_delta", "partial_json": part}})
                ev("content_block_stop", {"type": "content_block_stop", "index": idx})
                idx += 1
            ev("message_delta", {"type": "message_delta",
                                 "delta": {"stop_reason": "tool_use" if calls else "end_turn"},
                                 "usage": {"output_tokens": tout}})
            ev("message_stop", {"type": "message_stop"})
        else:
            for p in pieces:
                time.sleep(0.2)
                ev("", {"choices": [{"index": 0, "delta": {"content": p}, "finish_reason": None}]})
            for i, (cid, name, args) in enumerate(calls):
                a = json.dumps(args)
                ev("", {"choices": [{"index": 0, "delta": {"tool_calls": [
                    {"index": i, "id": cid, "type": "function", "function": {"name": name, "arguments": a[:3]}}]}}]})
                ev("", {"choices": [{"index": 0, "delta": {"tool_calls": [
                    {"index": i, "function": {"arguments": a[3:]}}]}}]})
            ev("", {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls" if calls else "stop"}]})
            ev("", {"choices": [], "usage": {"prompt_tokens": tin, "completion_tokens": tout}})
            self.chunk("data: [DONE]\n\n")
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()

    # ---------------------------------------------------------------- MCP
    TOOLS = [
        {"name": "add", "description": "Add two numbers a and b.",
         "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                         "required": ["a", "b"]}},
        {"name": "upper", "description": "Upper-case a text.",
         "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
        {"name": "sleep", "description": "Sleep for a second, then say how long it slept.",
         "inputSchema": {"type": "object", "properties": {}}},
    ]

    def mcp(self, msg):
        method = msg.get("method")
        mid = msg.get("id")
        if method == "initialize":
            return self.send(200, json.dumps({"jsonrpc": "2.0", "id": mid, "result": {
                "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake-mcp", "version": "1"}}}),
                headers=[("Mcp-Session-Id", "fake-session-1")])
        if self.headers.get("Mcp-Session-Id") != "fake-session-1":
            return self.send(400, '{"jsonrpc":"2.0","error":{"code":-32600,"message":"missing session"}}')
        if mid is None:  # 通知
            return self.send(202, "")
        if method == "tools/list":
            data = "event: message\ndata: %s\n\n" % json.dumps(
                {"jsonrpc": "2.0", "id": mid, "result": {"tools": self.TOOLS}})
            return self.send(200, data, ctype="text/event-stream")
        if method == "tools/call":
            p = msg.get("params", {})
            name, a = p.get("name"), p.get("arguments") or {}
            log({"path": "/mcp", "tool": name, "args": a, "t": time.time()})
            if name == "add":
                try:
                    v = float(a.get("a")) + float(a.get("b"))
                    res = {"content": [{"type": "text", "text": ("%g" % v)}], "isError": False}
                except (TypeError, ValueError):
                    res = {"content": [{"type": "text", "text": "a and b must be numbers"}], "isError": True}
            elif name == "upper":
                res = {"content": [{"type": "text", "text": str(a.get("text", "")).upper()}], "isError": False}
            elif name == "sleep":
                time.sleep(1)
                res = {"content": [{"type": "text", "text": "slept 1s"}], "isError": False}
            else:
                return self.send(200, json.dumps({"jsonrpc": "2.0", "id": mid,
                                                  "error": {"code": -32602, "message": "unknown tool"}}))
            return self.send(200, json.dumps({"jsonrpc": "2.0", "id": mid, "result": res}))
        return self.send(200, json.dumps({"jsonrpc": "2.0", "id": mid,
                                          "error": {"code": -32601, "message": "method not found"}}))


def serve(port, tls=None):
    srv = ThreadingHTTPServer(("127.0.0.1", port), H)
    srv.daemon_threads = True
    if tls:
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(tls[0], tls[1])
        srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    srv.serve_forever()


if __name__ == "__main__":
    tls_port = opt("--tls-port")
    if tls_port:
        t = threading.Thread(target=serve, args=(int(tls_port), (opt("--cert"), opt("--key-file"))), daemon=True)
        t.start()
    serve(PORT)
