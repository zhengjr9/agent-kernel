#!/usr/bin/env python3
"""Tiny DNS client for the tests: dnsq.py SERVER:PORT NAME TYPE [tcp]  (TYPE = A, CNAME, SRV, PTR, AAAA).
Prints one line per answer record: "SRV 0 100 80 target", "PTR name", "A 1.2.3.4", or the rcode."""
import ipaddress, socket, struct, sys

TYPES = {"A": 1, "CNAME": 5, "PTR": 12, "AAAA": 28, "SRV": 33}

def name_at(b, i):
    out, jumped, end = [], False, None
    while True:
        n = b[i]
        if n == 0:
            return ".".join(out), (end if jumped else i + 1)
        if n & 0xC0 == 0xC0:
            if not jumped:
                end = i + 2
            jumped, i = True, struct.unpack(">H", b[i:i + 2])[0] & 0x3FFF
            continue
        out.append(b[i + 1:i + 1 + n].decode())
        i += 1 + n

def main():
    host, port = sys.argv[1].rsplit(":", 1)
    name, ty = sys.argv[2], TYPES[sys.argv[3]]
    q = struct.pack(">HHHHHH", 0x4242, 0x0100, 1, 0, 0, 0)
    q += b"".join(bytes([len(l)]) + l.encode() for l in name.split(".")) + b"\0" + struct.pack(">HH", ty, 1)
    if len(sys.argv) > 4 and sys.argv[4] == "tcp":
        s = socket.create_connection((host, int(port)), timeout=3)
        s.sendall(struct.pack(">H", len(q)) + q)
        def rd(n):
            out = b""
            while len(out) < n:
                c = s.recv(n - len(out))
                if not c:
                    raise SystemExit("connection closed")
                out += c
            return out
        b = rd(struct.unpack(">H", rd(2))[0])
    else:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.settimeout(3)
        s.sendto(q, (host, int(port)))
        b, _ = s.recvfrom(4096)
        if b[2] & 2:
            print("TRUNCATED")
    rcode, an = b[3] & 15, struct.unpack(">H", b[6:8])[0]
    if rcode:
        print({3: "NXDOMAIN", 2: "SERVFAIL"}.get(rcode, f"RCODE{rcode}"))
        return
    i = name_at(b, 12)[1] + 4
    for _ in range(an):
        i = name_at(b, i)[1]
        rt, _, _, ln = struct.unpack(">HHIH", b[i:i + 10])
        d = i + 10
        if rt == 1:
            print("A", ".".join(map(str, b[d:d + 4])))
        elif rt == 28:
            print("AAAA", ipaddress.IPv6Address(b[d:d + 16]).compressed)
        elif rt == 5:
            print("CNAME", name_at(b, d)[0])
        elif rt == 12:
            print("PTR", name_at(b, d)[0])
        elif rt == 33:
            pr, w, p = struct.unpack(">HHH", b[d:d + 6])
            print("SRV", pr, w, p, name_at(b, d + 6)[0])
        i = d + ln
    if an == 0:
        print("NOERROR-EMPTY")

main()
