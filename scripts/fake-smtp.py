#!/usr/bin/env python3
"""本地的假 SMTP 服务器（测批准的邮件通知用，不连任何真的邮件服务）。

用法：fake-smtp.py <端口> <记录文件> [--fail-first N] [--tls-cert 证书 --tls-key 私钥 [--smtps]]
  每收到一封邮件往记录文件追加一行 JSON：{"from", "to": [...], "auth": "用户" 或 "", "tls": 是否在 TLS 里,
  "auth_tls": AUTH 是否在 TLS 里, "data": 邮件原文}。
  --fail-first N：前 N 条连接一开始就回 421（暂时不行），测重试。
  --tls-cert / --tls-key：EHLO 里提供 STARTTLS（用 Python 的 ssl 模块做服务器端的 TLS）；
  再加 --smtps 时一连上就做 TLS 握手（隐式 TLS，不提供 STARTTLS）。
  AUTH PLAIN 收任何用户和密码（记下用户名）。
"""
import base64
import json
import socketserver
import ssl
import sys
import threading


def opt(name, default=None):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


PORT = int(sys.argv[1])
LOG = sys.argv[2]
FAIL_FIRST = int(opt("--fail-first", "0"))
CERT, KEY = opt("--tls-cert"), opt("--tls-key")
SMTPS = "--smtps" in sys.argv
CTX = None
if CERT:
    CTX = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    CTX.load_cert_chain(CERT, KEY)
lock = threading.Lock()
conns = [0]


class H(socketserver.StreamRequestHandler):
    def setup(self):
        self.tls = False
        if SMTPS:
            try:
                self.request = CTX.wrap_socket(self.request, server_side=True)
            except (ssl.SSLError, OSError):
                # 客户端不认证书、断开：这条连接就算了
                self.request = None
                return
            self.tls = True
        self.connection = self.request
        super().setup()

    def send(self, s):
        self.wfile.write(s.encode() + b"\r\n")
        self.wfile.flush()

    def upgrade(self):
        """STARTTLS：回答 220 以后在同一条连接上握手，之后的读写都走 TLS"""
        self.wfile.flush()
        try:
            self.request = CTX.wrap_socket(self.request, server_side=True)
        except (ssl.SSLError, OSError):
            return False
        self.connection = self.request
        self.rfile = self.request.makefile("rb")
        self.wfile = self.request.makefile("wb")
        self.tls = True
        return True

    def handle(self):
        if self.request is None:
            return
        with lock:
            conns[0] += 1
            n = conns[0]
        if n <= FAIL_FIRST:
            self.send("421 fake: try again later")
            return
        self.send("220 fake ESMTP")
        mail = {"from": "", "to": [], "auth": "", "tls": self.tls, "auth_tls": False, "data": ""}
        while True:
            try:
                line = self.rfile.readline()
            except (ssl.SSLError, OSError):
                return
            if not line:
                return
            cmd = line.decode("utf-8", "replace").rstrip("\r\n")
            up = cmd.upper()
            if up.startswith("EHLO") or up.startswith("HELO"):
                ext = b"250-STARTTLS\r\n" if CTX and not self.tls else b""
                self.wfile.write(b"250-fake\r\n" + ext + b"250 AUTH PLAIN\r\n")
                self.wfile.flush()
            elif up == "STARTTLS" and CTX and not self.tls:
                self.send("220 ready to start TLS")
                if not self.upgrade():
                    return
                mail["tls"] = True
            elif up.startswith("AUTH PLAIN"):
                parts = base64.b64decode(cmd.split()[2]).split(b"\0")
                mail["auth"] = parts[1].decode() if len(parts) > 1 else ""
                mail["auth_tls"] = self.tls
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
                mail = {"from": "", "to": [], "auth": mail["auth"], "tls": self.tls,
                        "auth_tls": mail["auth_tls"], "data": ""}
            elif up == "QUIT":
                self.send("221 bye")
                return
            else:
                self.send("250 ok")


class S(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


S(("127.0.0.1", PORT), H).serve_forever()
