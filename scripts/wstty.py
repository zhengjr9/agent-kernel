#!/usr/bin/env python3
"""Minimal terminal client for the smoke test (no kubectl there):
wstty.py HOST:PORT TOKEN PATH STEP...

Opens PATH (an exec or attach URL with stdin=true&tty=true) over v5.channel.k8s.io and runs
the steps: `>text` sends text on stdin (`\\r`, `\\x1b` escapes are honored), `~text` waits up to
30 s until stdout after the previous match contains text, `#COLSxROWS` sends a resize on
channel 4. Then reads until the status channel and prints stdout. Exits with the exit code
from the status (0 on Success), or 3 if a `~` step timed out.
"""
import base64, json, os, re, socket, sys, time

host, token, path, steps = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4:]
h, p = host.rsplit(":", 1)
s = socket.create_connection((h, int(p)), timeout=20)
key = base64.b64encode(os.urandom(16)).decode()
s.sendall((f"GET {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n"
           f"Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
           "Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: v5.channel.k8s.io\r\n\r\n").encode())
buf = b""
while b"\r\n\r\n" not in buf:
    buf += s.recv(4096)
head, buf = buf.split(b"\r\n\r\n", 1)
if b" 101 " not in head.split(b"\r\n")[0]:
    print(head.decode(), buf.decode()); sys.exit(2)

def send(data):
    m = os.urandom(4)
    n = len(data)
    hdr = bytes([0x82]) + (bytes([0x80 | n]) if n < 126 else bytes([0x80 | 126]) + n.to_bytes(2, "big"))
    s.sendall(hdr + m + bytes(b ^ m[i % 4] for i, b in enumerate(data)))

out, status, closed = b"", b"", False
def read_frames(deadline, until):
    global buf, out, status, closed
    while time.time() < deadline and not until():
        while len(buf) >= 2:
            n, at = buf[1] & 0x7f, 2
            if n == 126: n, at = int.from_bytes(buf[2:4], "big"), 4
            elif n == 127: n, at = int.from_bytes(buf[2:10], "big"), 10
            if len(buf) < at + n: break
            op, pl, buf = buf[0] & 0x0f, buf[at:at + n], buf[at + n:]
            if op == 2 and pl:
                if pl[0] == 1: out += pl[1:]
                elif pl[0] == 3: status += pl[1:]
            if op == 8:
                closed = True
                return
        if until(): return
        s.settimeout(max(0.1, deadline - time.time()))
        try:
            b = s.recv(65536)
        except socket.timeout:
            return
        if not b:
            closed = True
            return
        buf += b

def unescape(t):
    return t.encode().decode("unicode_escape").encode("latin-1")

mark = 0
for st in steps:
    if st.startswith(">"):
        send(b"\x00" + unescape(st[1:]))
    elif st.startswith("#"):
        c, r = st[1:].split("x")
        send(b"\x04" + json.dumps({"Width": int(c), "Height": int(r)}).encode())
    elif st.startswith("~"):
        want = unescape(st[1:])
        read_frames(time.time() + 30, lambda: want in out[mark:])
        if want not in out[mark:]:
            print(out.decode(errors="replace")); print("wstty.py: timed out waiting for %r" % want, file=sys.stderr); sys.exit(3)
        mark = out.index(want, mark) + len(want)
read_frames(time.time() + 30, lambda: closed or b"Success" in status or b"Failure" in status)
print(out.decode(errors="replace"), end="")
if b"Success" in status:
    sys.exit(0)
m = re.search(rb'"ExitCode","message":"(\d+)"', status)
sys.exit(int(m.group(1)) if m else 4)
