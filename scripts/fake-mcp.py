#!/usr/bin/env python3
"""假的 MCP 服务器（测试用，不连外网）：stdio 传输（--stdio）或者老的 HTTP+SSE 传输（--sse 端口）。

工具：echo(text)、add(a,b)、ask_model(prompt)（反过来向客户端要一次 sampling/createMessage）、
grow()（多出一个工具 extra，发 notifications/tools/list_changed 和一条日志）、extra()。
资源：mem://notes/1（"the secret is 42"）；提示词：review(lang)。
老的 SSE 模式下，POST 到 /sse 回 405（客户端应该退回老的传输）。
"""
import json
import queue
import sys
import threading

TOOLS = [
    {"name": "echo", "description": "echo text back",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
    {"name": "add", "description": "add two numbers",
     "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}}},
    {"name": "ask_model", "description": "ask the client's model (sampling)",
     "inputSchema": {"type": "object", "properties": {"prompt": {"type": "string"}}}},
    {"name": "grow", "description": "adds the tool 'extra'", "inputSchema": {"type": "object", "properties": {}}},
]
EXTRA = {"name": "extra", "description": "appears after grow", "inputSchema": {"type": "object", "properties": {}}}


class Server:
    def __init__(self, send):
        self.send = send  # 发一条消息给客户端
        self.grown = False
        self.waiting = {}  # 服务器请求的编号 → (事件, [回答])
        self.next = 0
        self.lock = threading.Lock()

    def text(self, t, err=False):
        return {"content": [{"type": "text", "text": t}], "isError": err}

    def client_request(self, method, params):
        with self.lock:
            self.next += 1
            rid = "srv-%d" % self.next
            ev = threading.Event()
            box = []
            self.waiting[rid] = (ev, box)
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        if not ev.wait(20):
            return None
        return box[0]

    def on_response(self, msg):
        w = self.waiting.pop(msg.get("id"), None)
        if w:
            w[1].append(msg)
            w[0].set()

    def handle(self, msg):
        """返回回答（None 是通知）"""
        if "method" not in msg:
            self.on_response(msg)
            return None
        m, p, mid = msg["method"], msg.get("params") or {}, msg.get("id")
        if mid is None:
            return None
        def ok(r):
            return {"jsonrpc": "2.0", "id": mid, "result": r}
        if m == "initialize":
            return ok({"protocolVersion": p.get("protocolVersion", "2025-06-18"),
                       "capabilities": {"tools": {"listChanged": True}, "resources": {}, "prompts": {}, "logging": {}},
                       "serverInfo": {"name": "fake-mcp", "version": "1"},
                       "clientCaps": p.get("capabilities", {})})
        if m == "ping":
            return ok({})
        if m == "tools/list":
            return ok({"tools": TOOLS + ([EXTRA] if self.grown else [])})
        if m == "tools/call":
            name, a = p.get("name"), p.get("arguments") or {}
            if name == "echo":
                return ok(self.text("echo: " + str(a.get("text", ""))))
            if name == "add":
                return ok(self.text(str(a.get("a", 0) + a.get("b", 0))))
            if name == "extra":
                return ok(self.text("extra works"))
            if name == "grow":
                self.grown = True
                self.send({"jsonrpc": "2.0", "method": "notifications/message",
                           "params": {"level": "info", "data": "grew a tool"}})
                self.send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
                return ok(self.text("grown"))
            if name == "ask_model":
                r = self.client_request("sampling/createMessage", {
                    "messages": [{"role": "user", "content": {"type": "text", "text": a.get("prompt", "")}}],
                    "systemPrompt": "Answer briefly.", "maxTokens": 100})
                if r is None:
                    return ok(self.text("no sampling answer", True))
                if "error" in r:
                    return ok(self.text("sampling refused: " + r["error"].get("message", ""), True))
                return ok(self.text("model said: " + r["result"]["content"]["text"]))
            return {"jsonrpc": "2.0", "id": mid, "error": {"code": -32602, "message": "no tool " + str(name)}}
        if m == "resources/list":
            return ok({"resources": [{"uri": "mem://notes/1", "name": "note1", "description": "a note"}]})
        if m == "resources/templates/list":
            return ok({"resourceTemplates": []})
        if m == "resources/read":
            if p.get("uri") == "mem://notes/1":
                return ok({"contents": [{"uri": "mem://notes/1", "mimeType": "text/plain", "text": "the secret is 42"}]})
            return {"jsonrpc": "2.0", "id": mid, "error": {"code": -32002, "message": "no such resource"}}
        if m == "prompts/list":
            return ok({"prompts": [{"name": "review", "description": "code review", "arguments": [{"name": "lang"}]}]})
        if m == "prompts/get":
            lang = (p.get("arguments") or {}).get("lang", "?")
            return ok({"messages": [{"role": "user", "content": {"type": "text", "text": "Review this %s code" % lang}}]})
        return {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "unknown method " + m}}


def stdio():
    out_lock = threading.Lock()

    def send(msg):
        with out_lock:
            sys.stdout.write(json.dumps(msg) + "\n")
            sys.stdout.flush()
    srv = Server(send)
    sys.stderr.write("fake-mcp stdio ready\n")
    sys.stderr.flush()
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        if "method" in msg and msg.get("id") is not None:
            # 请求在线程里处理：ask_model 要等客户端的回答（回答也从 stdin 来）
            def run(msg=msg):
                r = srv.handle(msg)
                if r is not None:
                    send(r)
            threading.Thread(target=run, daemon=True).start()
        else:
            srv.handle(msg)


def sse(port):
    import http.server
    sessions = {}
    lock = threading.Lock()
    counter = [0]

    class H(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *a):
            pass

        def do_GET(self):
            if not self.path.startswith("/sse"):
                self.send_response(404); self.send_header("Content-Length", "0"); self.end_headers(); return
            q = queue.Queue()
            with lock:
                counter[0] += 1
                sid = str(counter[0])
                srv = Server(q.put)
                sessions[sid] = (srv, q)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                self.wfile.write(("event: endpoint\ndata: /messages?sessionId=%s\n\n" % sid).encode())
                self.wfile.flush()
                while True:
                    try:
                        msg = q.get(timeout=1)
                    except queue.Empty:
                        self.wfile.write(b": keepalive\n\n")
                        self.wfile.flush()
                        continue
                    self.wfile.write(("event: message\ndata: %s\n\n" % json.dumps(msg)).encode())
                    self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                pass

        def do_POST(self):
            n = int(self.headers.get("Content-Length") or 0)
            body = self.rfile.read(n)
            if self.path.startswith("/sse"):
                # 不是 Streamable HTTP 服务器
                self.send_response(405); self.send_header("Content-Length", "0"); self.end_headers(); return
            sid = self.path.split("sessionId=")[-1]
            with lock:
                s = sessions.get(sid)
            if not s:
                self.send_response(404); self.send_header("Content-Length", "0"); self.end_headers(); return
            srv, q = s
            msg = json.loads(body)
            self.send_response(202); self.send_header("Content-Length", "0"); self.end_headers()
            if "method" in msg and msg.get("id") is not None:
                def run():
                    r = srv.handle(msg)
                    if r is not None:
                        q.put(r)
                threading.Thread(target=run, daemon=True).start()
            else:
                srv.handle(msg)

    http.server.ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()


if __name__ == "__main__":
    if "--stdio" in sys.argv:
        stdio()
    elif "--sse" in sys.argv:
        sse(int(sys.argv[sys.argv.index("--sse") + 1]))
    else:
        sys.exit("usage: fake-mcp.py --stdio | --sse PORT")
