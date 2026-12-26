#!/usr/bin/env python3
"""Minimal v5.channel.k8s.io client for the smoke test (no kubectl there):
wsattach.py HOST:PORT TOKEN PATH LINE...

Opens PATH (an exec or attach URL with stdin=true) over WebSocket, sends each LINE on
channel 0 and waits until the stdout channel shows "got LINE", then closes stdin and reads
until the status channel. Prints stdout and exits 0 when the status is Success.
"""
import base64, os, socket, sys, time

host, token, path, lines = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4:]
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

out, status = b"", b""
def read_frames(deadline, until):
    global buf, out, status
    while time.time() < deadline and not until():
        while True:
            if len(buf) < 2: break
            n, at = buf[1] & 0x7f, 2
            if n == 126: n, at = int.from_bytes(buf[2:4], "big"), 4
            elif n == 127: n, at = int.from_bytes(buf[2:10], "big"), 10
            if len(buf) < at + n: break
            op, pl, buf = buf[0] & 0x0f, buf[at:at + n], buf[at + n:]
            if op == 2 and pl:
                if pl[0] == 1: out += pl[1:]
                elif pl[0] == 3: status += pl[1:]
            if op == 8: return
        if until(): return
        s.settimeout(max(0.1, deadline - time.time()))
        try:
            b = s.recv(65536)
        except socket.timeout:
            return
        if not b: return
        buf += b

for l in lines:
    send(b"\x00" + l.encode() + b"\n")
    want = ("got " + l).encode()
    read_frames(time.time() + 30, lambda: want in out)
    if want not in out:
        print(out.decode(errors="replace")); sys.exit(3)
send(b"\xff\x00")
read_frames(time.time() + 30, lambda: b"Success" in status or b"Failure" in status)
print(out.decode(errors="replace"), end="")
sys.exit(0 if b"Success" in status else 4)
