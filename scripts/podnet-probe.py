#!/usr/bin/env python3
"""覆盖网络加密的测试工具（scripts/podnet-crypto-test.sh 和 smoke.sh 用）。

子命令：
  relay      在两台交换机的覆盖端口之间转发 UDP 包，并把经过的字节记到文件里（证明线上有没有明文）；
             收到 SIGUSR1 时把记下的 A→B 的包原样再发一遍（重放），SIGUSR2 切换“篡改 A→B 的包”。
  exchange   两个假节点（UDP 套接字，像 QEMU 的 -netdev dgram 一样）分别接两台交换机，互发带标记的以太网帧。
  grep       看抓包文件里有没有某个字符串。
  rotate     一边持续互发帧，一边分几步改两台交换机的密钥文件，最后数丢了多少。
  ping       测单播帧经两台交换机来回的延迟。
  arp        假节点发 ARP 请求，看有没有节点回答（smoke.sh 里用来证明密钥不对的交换机够不着 Pod）。
"""
import argparse
import os
import select
import signal
import socket
import struct
import sys
import threading
import time

BCAST = b"\xff" * 6
M1 = bytes([0x52, 0x54, 0, 0xA4, 0xFF, 0x01])
M2 = bytes([0x52, 0x54, 0, 0xA4, 0xFF, 0x02])


def addr(s):
    h, p = s.rsplit(":", 1)
    return (h, int(p))


def frame(dst, src, payload, ethertype=b"\x88\xb5"):
    return dst + src + ethertype + payload


def relay(a):
    # 交换机 A 的对等地址是 a_side，交换机 B 的对等地址是 b_side：A 发到 a_side 的包从 b_side 转给 B，反之亦然，
    # 所以两边看到的来源地址正好是各自配置的对等地址
    sa = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sa.bind(addr(a.a_side))
    sb = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sb.bind(addr(a.b_side))
    a_target, b_target = addr(a.a_target), addr(a.b_target)
    cap = open(a.capture, "ab", buffering=0)
    saved = []
    flags = {"replay": False, "tamper": False}
    signal.signal(signal.SIGUSR1, lambda *_: flags.__setitem__("replay", True))
    signal.signal(signal.SIGUSR2, lambda *_: flags.__setitem__("tamper", not flags["tamper"]))
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    while True:
        try:
            r, _, _ = select.select([sa, sb], [], [], 0.2)
        except InterruptedError:
            r = []
        if flags["replay"]:
            flags["replay"] = False
            for p in saved:
                sb.sendto(p, b_target)
            print(f"replayed {len(saved)} packets A->B", flush=True)
        for s in r:
            p, _ = s.recvfrom(65536)
            cap.write(struct.pack(">I", len(p)) + p)
            if s is sa:
                saved = (saved + [p])[-200:]
                if flags["tamper"]:
                    p = p[:-1] + bytes([p[-1] ^ 1])
                sb.sendto(p, b_target)
            else:
                sa.sendto(p, a_target)


def node(bind):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(addr(bind))
    return s


def wait_for(s, needle, timeout):
    """收帧，直到某帧里有 needle（返回 True）或超时。"""
    end = time.time() + timeout
    while time.time() < end:
        r, _, _ = select.select([s], [], [], max(0.0, end - time.time()))
        if not r:
            break
        f, _ = s.recvfrom(65536)
        if needle in f:
            return True
    return False


def drain(s):
    while select.select([s], [], [], 0.05)[0]:
        s.recvfrom(65536)


def exchange(a):
    n1, n2 = node(a.n1), node(a.n2)
    sw1, sw2 = addr(a.sw1), addr(a.sw2)
    # 两个节点先各发一个广播帧，让交换机记住它们（交换机只往发过帧的本地节点转）
    n1.sendto(frame(BCAST, M1, b"hello-1"), sw1)
    n2.sendto(frame(BCAST, M2, b"hello-2"), sw2)
    time.sleep(0.3)
    drain(n1)
    drain(n2)
    p1 = a.payload.encode() + b"-from-node-1"
    p2 = a.payload.encode() + b"-from-node-2"
    n1.sendto(frame(BCAST, M1, p1), sw1)
    got1 = wait_for(n2, p1, a.timeout)
    n2.sendto(frame(M1, M2, p2), sw2)  # 单播回去
    got2 = wait_for(n1, p2, a.timeout)
    print(f"node-1 -> node-2 delivered={got1}, node-2 -> node-1 delivered={got2}")
    ok = (got1 and got2) if a.expect == "yes" else (not got1 and not got2)
    sys.exit(0 if ok else 1)


def grep(a):
    data = open(a.capture, "rb").read()
    n = data.count(a.needle.encode())
    print(f"{a.capture}: {len(data)} bytes captured, {n} occurrences of {a.needle!r}")
    if a.expect == "absent":
        sys.exit(0 if n == 0 and len(data) >= a.min_bytes else 1)
    sys.exit(0 if n > 0 else 1)


def write_atomic(path, text):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        f.write(text)
    os.replace(tmp, path)


def rotate(a):
    n1, n2 = node(a.n1), node(a.n2)
    sw1, sw2 = addr(a.sw1), addr(a.sw2)
    n1.sendto(frame(BCAST, M1, b"hello-1"), sw1)
    n2.sendto(frame(BCAST, M2, b"hello-2"), sw2)
    time.sleep(0.3)
    drain(n1)
    drain(n2)
    # 先单播一来一回，让两边都学到对方的 MAC
    n1.sendto(frame(BCAST, M1, b"learn-1"), sw1)
    wait_for(n2, b"learn-1", 2)
    n2.sendto(frame(M1, M2, b"learn-2"), sw2)
    wait_for(n1, b"learn-2", 2)
    f1, f2 = a.files.split(",")
    k1, k2 = a.old, a.new
    phases = [
        ("both hosts accept old+new, send old", {f1: f"{k1}\n{k2}\n", f2: f"{k1}\n{k2}\n"}),
        ("host A sends with new, host B still sends old", {f1: f"{k2}\n{k1}\n"}),
        ("both hosts send with new", {f2: f"{k2}\n{k1}\n"}),
        ("old key removed everywhere", {f1: f"{k2}\n", f2: f"{k2}\n"}),
    ]
    stop = threading.Event()
    sent = {"1": 0, "2": 0}
    got = {"1": set(), "2": set()}

    def sender():
        i = 0
        while not stop.is_set():
            n1.sendto(frame(M2, M1, b"rot-1-%08d" % i), sw1)
            n2.sendto(frame(M1, M2, b"rot-2-%08d" % i), sw2)
            i += 1
            sent["1"] = sent["2"] = i
            time.sleep(0.01)

    def receiver(s, tag, other):
        while not stop.is_set() or select.select([s], [], [], 0.5)[0]:
            if not select.select([s], [], [], 0.1)[0]:
                continue
            f, _ = s.recvfrom(65536)
            p = f[14:]
            if p.startswith(b"rot-%s-" % other.encode()):
                got[tag].add(int(p[6:14]))

    ts = [threading.Thread(target=sender), threading.Thread(target=receiver, args=(n2, "2", "1")),
          threading.Thread(target=receiver, args=(n1, "1", "2"))]
    for t in ts:
        t.start()
    time.sleep(1)
    for what, files in phases:
        for p, text in files.items():
            write_atomic(p, text)
        print(f"  phase: {what}", flush=True)
        time.sleep(a.phase_secs)
    stop.set()
    for t in ts:
        t.join()
    lost1 = sent["1"] - len(got["2"])
    lost2 = sent["2"] - len(got["1"])
    print(f"sent {sent['1']} frames each way during the rotation; lost A->B {lost1}, B->A {lost2}")
    sys.exit(0 if lost1 <= a.max_lost and lost2 <= a.max_lost else 1)


def ping(a):
    n1, n2 = node(a.n1), node(a.n2)
    sw1, sw2 = addr(a.sw1), addr(a.sw2)
    n1.sendto(frame(BCAST, M1, b"hello-1"), sw1)
    n2.sendto(frame(BCAST, M2, b"hello-2"), sw2)
    time.sleep(0.3)
    drain(n1)
    drain(n2)
    stop = threading.Event()

    def echo():
        while not stop.is_set():
            if select.select([n2], [], [], 0.1)[0]:
                f, _ = n2.recvfrom(65536)
                if f[14:18] == b"ping":
                    n2.sendto(frame(M1, M2, b"pong" + f[18:]), sw2)

    t = threading.Thread(target=echo)
    t.start()
    pad = b"x" * a.size
    rtts = []
    for i in range(a.count):
        tag = b"%08d" % i
        t0 = time.perf_counter()
        n1.sendto(frame(M2, M1, b"ping" + tag + pad), sw1)
        end = t0 + 1
        while time.perf_counter() < end:
            if select.select([n1], [], [], 0.5)[0]:
                f, _ = n1.recvfrom(65536)
                if f[14:26] == b"pong" + tag:
                    rtts.append(time.perf_counter() - t0)
                    break
    stop.set()
    t.join()
    rtts.sort()
    if not rtts:
        print("no replies")
        sys.exit(1)
    med = rtts[len(rtts) // 2] * 1e6
    p99 = rtts[min(len(rtts) - 1, int(len(rtts) * 0.99))] * 1e6
    print(f"{a.label}: {len(rtts)}/{a.count} replies, {14 + 12 + a.size}-byte frames, "
          f"median RTT {med:.0f} us, p99 {p99:.0f} us")


def arp(a):
    # ARP 请求：谁是 target？从 sender_ip 问
    n = node(a.node)
    sw = addr(a.sw)
    tip = socket.inet_aton(a.target)
    sip = socket.inet_aton(a.sender_ip)
    req = (BCAST + M1 + b"\x08\x06" + b"\x00\x01\x08\x00\x06\x04\x00\x01" + M1 + sip
           + b"\x00" * 6 + tip)
    end = time.time() + a.timeout
    answered = False
    while time.time() < end and not answered:
        n.sendto(req, sw)
        t = time.time() + 1
        while time.time() < t:
            if not select.select([n], [], [], 0.2)[0]:
                continue
            f, _ = n.recvfrom(65536)
            if f[12:14] == b"\x08\x06" and f[20:22] == b"\x00\x02" and f[28:32] == tip:
                answered = True
                break
    print(f"ARP who-has {a.target}: {'answered' if answered else 'no answer'}")
    ok = answered if a.expect == "yes" else not answered
    sys.exit(0 if ok else 1)


def main():
    p = argparse.ArgumentParser()
    sp = p.add_subparsers(dest="cmd", required=True)
    r = sp.add_parser("relay")
    for k in ("a-side", "a-target", "b-side", "b-target", "capture"):
        r.add_argument("--" + k, required=True)
    for name in ("exchange", "rotate", "ping"):
        e = sp.add_parser(name)
        for k in ("n1", "sw1", "n2", "sw2"):
            e.add_argument("--" + k, required=True)
    ex = sp.choices["exchange"]
    ex.add_argument("--payload", required=True)
    ex.add_argument("--expect", choices=["yes", "no"], default="yes")
    ex.add_argument("--timeout", type=float, default=2.0)
    ro = sp.choices["rotate"]
    ro.add_argument("--files", required=True)
    ro.add_argument("--old", required=True)
    ro.add_argument("--new", required=True)
    ro.add_argument("--phase-secs", type=float, default=4.0)
    ro.add_argument("--max-lost", type=int, default=0)
    pi = sp.choices["ping"]
    pi.add_argument("--count", type=int, default=1000)
    pi.add_argument("--size", type=int, default=64)
    pi.add_argument("--label", default="ping")
    g = sp.add_parser("grep")
    g.add_argument("--capture", required=True)
    g.add_argument("--needle", required=True)
    g.add_argument("--expect", choices=["present", "absent"], required=True)
    g.add_argument("--min-bytes", type=int, default=1)
    ar = sp.add_parser("arp")
    for k in ("node", "sw", "target"):
        ar.add_argument("--" + k, required=True)
    ar.add_argument("--sender-ip", default="10.244.250.9")
    ar.add_argument("--expect", choices=["yes", "no"], required=True)
    ar.add_argument("--timeout", type=float, default=5.0)
    a = p.parse_args()
    {"relay": relay, "exchange": exchange, "grep": grep, "rotate": rotate, "ping": ping,
     "arp": arp}[a.cmd](a)


if __name__ == "__main__":
    main()
