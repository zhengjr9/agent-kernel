#!/usr/bin/env python3
"""本地的假 SMTP 服务器（测批准的邮件通知用，不连任何真的邮件服务）。

用法：fake-smtp.py <端口> <记录文件> [--fail-first N]
  每收到一封邮件往记录文件追加一行 JSON：{"from", "to": [...], "auth": "用户" 或 "", "data": 邮件原文}。
  --fail-first N：前 N 条连接一开始就回 421（暂时不行），测重试。
  AUTH PLAIN 收任何用户和密码（记下用户名）。
"""
import base64
import json
import socketserver
import sys
import threading

PORT = int(sys.argv[1])
LOG = sys.argv[2]
FAIL_FIRST = int(sys.argv[sys.argv.index("--fail-first") + 1]) if "--fail-first" in sys.argv else 0
lock = threading.Lock()
conns = [0]


class H(socketserver.StreamRequestHandler):
    def send(self, s):
        self.wfile.write(s.encode() + b"\r\n")
        self.wfile.flush()

    def handle(self):
        with lock:
            conns[0] += 1
            n = conns[0]
        if n <= FAIL_FIRST:
            self.send("421 fake: try again later")
            return
        self.send("220 fake ESMTP")
        mail = {"from": "", "to": [], "auth": "", "data": ""}
        while True:
            line = self.rfile.readline()
            if not line:
                return
            cmd = line.decode("utf-8", "replace").rstrip("\r\n")
            up = cmd.upper()
            if up.startswith("EHLO") or up.startswith("HELO"):
                self.wfile.write(b"250-fake\r\n250 AUTH PLAIN\r\n")
                self.wfile.flush()
            elif up.startswith("AUTH PLAIN"):
                parts = base64.b64decode(cmd.split()[2]).split(b"\0")
                mail["auth"] = parts[1].decode() if len(parts) > 1 else ""
                self.send("235 ok")
            elif up.startswith("MAIL FROM:"):
                mail["from"] = cmd[10:].strip("<> ")
                self.send("250 ok")
            elif up.startswith("RCPT TO:"):
                mail["to"].append(cmd[8:].strip("<> "))
                self.send("250 ok")
            elif up == "DATA":
                self.send("354 end with .")
                data = []
                while True:
                    l = self.rfile.readline()
                    if not l or l == b".\r\n":
                        break
                    data.append(l.decode("utf-8", "replace"))
                mail["data"] = "".join(data)
                with lock, open(LOG, "a") as f:
                    f.write(json.dumps(mail) + "\n")
                self.send("250 queued")
                mail = {"from": "", "to": [], "auth": mail["auth"], "data": ""}
            elif up == "QUIT":
                self.send("221 bye")
                return
            else:
                self.send("250 ok")


class S(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


S(("127.0.0.1", PORT), H).serve_forever()
