#!/usr/bin/env python3
"""假的 CSI 驱动（只给 scripts/csi-test.sh 用）：CSI v1 的 gRPC（Identity、Controller、Node），
HTTP/2 明文（h2c）、HPACK 和 protobuf 都是手写的（不需要 grpcio）。

  fake-csi.py --name NAME --endpoint unix:///路径.sock|tcp://127.0.0.1:端口 --state DIR --log FILE
              [--node-id ID] [--no-attach] [--no-expand] [--no-snapshot] [--control FILE]

- 卷是 DIR/vols/<卷 id>/ 目录；NodePublishVolume 把目标路径做成指向它的符号链接（不用 mount，不需要 root），
  所以 Pod 写的文件留在卷里，下一个 Pod 还能读到；快照是 DIR/snaps/<快照 id>/ 里的一份拷贝。
- 存储类参数 `fail: "yes"` 时 CreateVolume 回 RESOURCE_EXHAUSTED。
- --control FILE（JSON）：{"fail": {"方法名": "消息"}}，每个请求都重新读，用来让某个方法失败。
- 每个调用一行 JSON 记在 --log 里：方法和主要参数。
"""
import json
import os
import shutil
import socket
import struct
import sys
import threading
import time

ARGS = sys.argv[1:]


def opt(name, default=None):
    if name in ARGS:
        return ARGS[ARGS.index(name) + 1]
    return default


NAME = opt("--name", "fake.csi.example.com")
STATE = opt("--state", "/tmp/fake-csi")
LOG = opt("--log")
NODE_ID = opt("--node-id", "fake-node")
CONTROL = opt("--control")
ATTACH = "--no-attach" not in ARGS
EXPAND = "--no-expand" not in ARGS
SNAPSHOT = "--no-snapshot" not in ARGS
LOCK = threading.Lock()

# ------------------------------------------------------------------ protobuf


def varint(v):
    out = bytearray()
    while v >= 0x80:
        out.append((v & 0x7F) | 0x80)
        v >>= 7
    out.append(v)
    return bytes(out)


class W:
    """消息编码器（proto3：零值省略）"""

    def __init__(self):
        self.b = bytearray()

    def key(self, f, wt):
        self.b += varint((f << 3) | wt)

    def bytes(self, f, v):
        if v:
            self.key(f, 2)
            self.b += varint(len(v)) + v
        return self

    def str(self, f, s):
        return self.bytes(f, s.encode())

    def msg(self, f, m):
        self.key(f, 2)
        self.b += varint(len(m.b)) + m.b
        return self

    def int(self, f, v):
        if v:
            self.key(f, 0)
            self.b += varint(v)
        return self

    def map(self, f, d):
        for k, v in d.items():
            self.msg(f, W().str(1, k).str(2, v))
        return self


def parse(b):
    """字段号 → 值的列表（varint 是整数，长度前缀的是 bytes）"""
    out = {}
    i = 0
    while i < len(b):
        k, i = rd(b, i)
        f, wt = k >> 3, k & 7
        if wt == 0:
            v, i = rd(b, i)
        elif wt == 2:
            n, i = rd(b, i)
            v = bytes(b[i:i + n])
            i += n
        elif wt == 1:
            v = b[i:i + 8]
            i += 8
        elif wt == 5:
            v = b[i:i + 4]
            i += 4
        else:
            raise ValueError("bad wire type %d" % wt)
        out.setdefault(f, []).append(v)
    return out


def rd(b, i):
    v = 0
    s = 0
    while True:
        c = b[i]
        i += 1
        v |= (c & 0x7F) << s
        s += 7
        if c < 0x80:
            return v, i


def s(m, f):
    return m.get(f, [b""])[0].decode()


def n(m, f):
    return m.get(f, [0])[0]


def sub(m, f):
    v = m.get(f)
    return parse(v[0]) if v else None


def strmap(m, f):
    out = {}
    for e in m.get(f, []):
        e = parse(e)
        out[s(e, 1)] = s(e, 2)
    return out


def cap_json(c):
    """VolumeCapability → 记日志用的字典"""
    if c is None:
        return None
    mount = sub(c, 2)
    mode = sub(c, 3)
    return {"fsType": s(mount, 1) if mount else "", "mode": n(mode, 1) if mode else 0}


class Err(Exception):
    def __init__(self, code, msg):
        super().__init__(msg)
        self.code = code
        self.msg = msg


# ------------------------------------------------------------------ 状态


def path(*p):
    return os.path.join(STATE, *p)


def meta_load():
    try:
        with open(path("meta.json")) as f:
            return json.load(f)
    except FileNotFoundError:
        return {"vols": {}, "snaps": {}, "attached": {}}


def meta_save(m):
    tmp = path("meta.json.tmp")
    with open(tmp, "w") as f:
        json.dump(m, f)
    os.replace(tmp, path("meta.json"))


def du(d):
    t = 0
    for root, _, files in os.walk(d):
        for fn in files:
            try:
                t += os.path.getsize(os.path.join(root, fn))
            except OSError:
                pass
    return t


def fail_check(method):
    if not CONTROL:
        return
    try:
        with open(CONTROL) as f:
            c = json.load(f)
    except (FileNotFoundError, ValueError):
        return
    msg = (c.get("fail") or {}).get(method)
    if msg:
        raise Err(13, msg)


# ------------------------------------------------------------------ 方法

GiB = 1 << 30


def h_plugin_info(m, rec):
    return W().str(1, NAME).str(2, "0.1.0")


def h_plugin_caps(m, rec):
    w = W()
    w.msg(1, W().msg(1, W().int(1, 1)))  # CONTROLLER_SERVICE
    if EXPAND:
        w.msg(1, W().msg(2, W().int(1, 1)))  # VolumeExpansion ONLINE
    return w


def h_probe(m, rec):
    return W().msg(1, W().int(1, 1))


def h_ctrl_caps(m, rec):
    types = [1, 7]  # CREATE_DELETE_VOLUME, CLONE_VOLUME
    if ATTACH:
        types.append(2)
    if SNAPSHOT:
        types.append(5)
    if EXPAND:
        types.append(9)
    w = W()
    for t in types:
        w.msg(1, W().msg(1, W().int(1, t)))
    return w


def h_node_caps(m, rec):
    w = W()
    for t in [1, 3]:  # STAGE_UNSTAGE_VOLUME, EXPAND_VOLUME
        w.msg(1, W().msg(1, W().int(1, t)))
    return w


def h_node_info(m, rec):
    return W().str(1, NODE_ID).int(2, 16)


def vol_msg(v):
    return W().int(1, v["capacity"]).str(2, v["id"]).map(3, {"fake/name": v["name"]})


def h_create_volume(m, rec):
    name = s(m, 1)
    cr = sub(m, 2)
    want = n(cr, 1) if cr else GiB
    params = strmap(m, 4)
    caps = [cap_json(parse(c)) for c in m.get(3, [])]
    src = sub(m, 6)
    rec.update(name=name, bytes=want, params=params, caps=caps)
    if not name:
        raise Err(3, "name is required")
    if params.get("fail") == "yes":
        raise Err(8, "fake driver is out of space")
    with LOCK:
        meta = meta_load()
        vid = "vol-" + name
        if vid in meta["vols"]:
            return W().msg(1, vol_msg(meta["vols"][vid]))
        d = path("vols", vid)
        if src is not None:
            snap = sub(src, 1)
            vol = sub(src, 2)
            if snap is not None:
                sid = s(snap, 1)
                rec["fromSnapshot"] = sid
                if sid not in meta["snaps"]:
                    raise Err(5, "snapshot %s not found" % sid)
                shutil.copytree(path("snaps", sid), d)
            elif vol is not None:
                svid = s(vol, 1)
                rec["fromVolume"] = svid
                if svid not in meta["vols"]:
                    raise Err(5, "volume %s not found" % svid)
                shutil.copytree(path("vols", svid), d)
        else:
            os.makedirs(d)
        v = {"id": vid, "name": name, "capacity": want}
        meta["vols"][vid] = v
        meta_save(meta)
        return W().msg(1, vol_msg(v))


def h_delete_volume(m, rec):
    vid = s(m, 1)
    rec.update(volume=vid)
    with LOCK:
        meta = meta_load()
        if any(a == vid for a in meta["attached"].values()):
            raise Err(9, "volume %s is still attached" % vid)
        meta["vols"].pop(vid, None)
        shutil.rmtree(path("vols", vid), ignore_errors=True)
        meta_save(meta)
    return W()


def h_publish(m, rec):
    vid, node = s(m, 1), s(m, 2)
    rec.update(volume=vid, node=node, readonly=bool(n(m, 4)), cap=cap_json(sub(m, 3)))
    with LOCK:
        meta = meta_load()
        if vid not in meta["vols"]:
            raise Err(5, "volume %s not found" % vid)
        meta["attached"][vid + "@" + node] = vid
        meta_save(meta)
    return W().map(1, {"devicePath": "/dev/fake/" + vid})


def h_unpublish(m, rec):
    vid, node = s(m, 1), s(m, 2)
    rec.update(volume=vid, node=node)
    with LOCK:
        meta = meta_load()
        meta["attached"].pop(vid + "@" + node, None)
        meta_save(meta)
    return W()


def h_expand(m, rec):
    vid = s(m, 1)
    want = n(sub(m, 2) or {}, 1)
    rec.update(volume=vid, bytes=want)
    with LOCK:
        meta = meta_load()
        v = meta["vols"].get(vid)
        if v is None:
            raise Err(5, "volume %s not found" % vid)
        v["capacity"] = max(v["capacity"], want)
        meta_save(meta)
        return W().int(1, v["capacity"]).int(2, 1)


def h_create_snapshot(m, rec):
    src, name = s(m, 1), s(m, 2)
    rec.update(source=src, name=name, params=strmap(m, 4))
    with LOCK:
        meta = meta_load()
        sid = "snap-" + name
        if sid not in meta["snaps"]:
            if src not in meta["vols"]:
                raise Err(5, "volume %s not found" % src)
            shutil.copytree(path("vols", src), path("snaps", sid))
            meta["snaps"][sid] = {"id": sid, "source": src, "size": meta["vols"][src]["capacity"],
                                  "created": int(time.time())}
            meta_save(meta)
        sn = meta["snaps"][sid]
        ts = W().int(1, sn["created"])
        return W().msg(1, W().int(1, sn["size"]).str(2, sid).str(3, src).msg(4, ts).int(5, 1))


def h_delete_snapshot(m, rec):
    sid = s(m, 1)
    rec.update(snapshot=sid)
    with LOCK:
        meta = meta_load()
        meta["snaps"].pop(sid, None)
        shutil.rmtree(path("snaps", sid), ignore_errors=True)
        meta_save(meta)
    return W()


def h_stage(m, rec):
    vid, staging = s(m, 1), s(m, 3)
    pctx = strmap(m, 2)
    rec.update(volume=vid, staging=staging, publishContext=pctx, cap=cap_json(sub(m, 4)))
    if ATTACH and pctx.get("devicePath") != "/dev/fake/" + vid:
        raise Err(9, "volume %s is not attached to this node (no devicePath)" % vid)
    if not os.path.isdir(staging):
        raise Err(9, "staging path %s does not exist" % staging)
    with open(os.path.join(staging, ".fake-staged"), "w") as f:
        f.write(vid)
    return W()


def h_unstage(m, rec):
    vid, staging = s(m, 1), s(m, 2)
    rec.update(volume=vid, staging=staging)
    try:
        os.remove(os.path.join(staging, ".fake-staged"))
    except FileNotFoundError:
        pass
    return W()


def h_node_publish(m, rec):
    vid, staging, target = s(m, 1), s(m, 3), s(m, 4)
    rec.update(volume=vid, staging=staging, target=target, readonly=bool(n(m, 6)),
               context=strmap(m, 8), cap=cap_json(sub(m, 5)))
    if not os.path.exists(os.path.join(staging, ".fake-staged")):
        raise Err(9, "volume %s is not staged at %s" % (vid, staging))
    if not os.path.isdir(path("vols", vid)):
        raise Err(5, "volume %s not found" % vid)
    if os.path.islink(target):
        if os.readlink(target) == path("vols", vid):
            return W()
        os.remove(target)
    if not os.path.isdir(os.path.dirname(target)):
        raise Err(9, "parent of target path %s does not exist" % target)
    os.symlink(path("vols", vid), target)
    return W()


def h_node_unpublish(m, rec):
    vid, target = s(m, 1), s(m, 2)
    rec.update(volume=vid, target=target)
    if os.path.islink(target):
        os.remove(target)
    return W()


def h_node_expand(m, rec):
    vid, p = s(m, 1), s(m, 2)
    want = n(sub(m, 3) or {}, 1)
    rec.update(volume=vid, path=p, bytes=want)
    return W().int(1, want)


METHODS = {
    "/csi.v1.Identity/GetPluginInfo": h_plugin_info,
    "/csi.v1.Identity/GetPluginCapabilities": h_plugin_caps,
    "/csi.v1.Identity/Probe": h_probe,
    "/csi.v1.Controller/ControllerGetCapabilities": h_ctrl_caps,
    "/csi.v1.Controller/CreateVolume": h_create_volume,
    "/csi.v1.Controller/DeleteVolume": h_delete_volume,
    "/csi.v1.Controller/ControllerPublishVolume": h_publish,
    "/csi.v1.Controller/ControllerUnpublishVolume": h_unpublish,
    "/csi.v1.Controller/ControllerExpandVolume": h_expand,
    "/csi.v1.Controller/CreateSnapshot": h_create_snapshot,
    "/csi.v1.Controller/DeleteSnapshot": h_delete_snapshot,
    "/csi.v1.Node/NodeGetCapabilities": h_node_caps,
    "/csi.v1.Node/NodeGetInfo": h_node_info,
    "/csi.v1.Node/NodeStageVolume": h_stage,
    "/csi.v1.Node/NodeUnstageVolume": h_unstage,
    "/csi.v1.Node/NodePublishVolume": h_node_publish,
    "/csi.v1.Node/NodeUnpublishVolume": h_node_unpublish,
    "/csi.v1.Node/NodeExpandVolume": h_node_expand,
}


def dispatch(method, body):
    rec = {"method": method.rsplit("/", 1)[-1], "ts": time.time()}
    try:
        h = METHODS.get(method)
        if h is None:
            raise Err(12, "unknown method " + method)
        m = parse(body)
        fail_check(rec["method"])
        out = h(m, rec)
        rec["ok"] = True
        return 0, "", bytes(out.b)
    except Err as e:
        rec["ok"] = False
        rec["error"] = e.msg
        return e.code, e.msg, b""
    except Exception as e:  # noqa: BLE001
        rec["ok"] = False
        rec["error"] = repr(e)
        return 13, repr(e), b""
    finally:
        if LOG:
            with LOCK, open(LOG, "a") as f:
                f.write(json.dumps(rec) + "\n")


# ------------------------------------------------------------------ HPACK（解码不支持哈夫曼；编码只用字面值）

STATIC = [None, (":authority", ""), (":method", "GET"), (":method", "POST"), (":path", "/"),
          (":path", "/index.html"), (":scheme", "http"), (":scheme", "https"), (":status", "200"),
          (":status", "204"), (":status", "206"), (":status", "304"), (":status", "400"),
          (":status", "404"), (":status", "500"), ("accept-charset", ""),
          ("accept-encoding", "gzip, deflate"), ("accept-language", ""), ("accept-ranges", ""),
          ("accept", ""), ("access-control-allow-origin", ""), ("age", ""), ("allow", ""),
          ("authorization", ""), ("cache-control", ""), ("content-disposition", ""),
          ("content-encoding", ""), ("content-language", ""), ("content-length", ""),
          ("content-location", ""), ("content-range", ""), ("content-type", ""), ("cookie", ""),
          ("date", ""), ("etag", ""), ("expect", ""), ("expires", ""), ("from", ""), ("host", ""),
          ("if-match", ""), ("if-modified-since", ""), ("if-none-match", ""), ("if-range", ""),
          ("if-unmodified-since", ""), ("last-modified", ""), ("link", ""), ("location", ""),
          ("max-forwards", ""), ("proxy-authenticate", ""), ("proxy-authorization", ""),
          ("range", ""), ("referer", ""), ("refresh", ""), ("retry-after", ""), ("server", ""),
          ("set-cookie", ""), ("strict-transport-security", ""), ("transfer-encoding", ""),
          ("user-agent", ""), ("vary", ""), ("via", ""), ("www-authenticate", "")]


class Hpack:
    def __init__(self):
        self.dyn = []

    def entry(self, i):
        if i < len(STATIC):
            return STATIC[i]
        return self.dyn[i - len(STATIC)]

    @staticmethod
    def int(b, i, bits):
        mask = (1 << bits) - 1
        v = b[i] & mask
        i += 1
        if v < mask:
            return v, i
        m = 0
        while True:
            c = b[i]
            i += 1
            v += (c & 0x7F) << m
            m += 7
            if c < 0x80:
                return v, i

    def string(self, b, i):
        huff = b[i] & 0x80
        n, i = self.int(b, i, 7)
        raw = bytes(b[i:i + n])
        if huff:
            raise ValueError("huffman-coded header (not supported by the fake driver)")
        return raw.decode(), i + n

    def decode(self, b):
        out = []
        i = 0
        while i < len(b):
            c = b[i]
            if c & 0x80:
                idx, i = self.int(b, i, 7)
                out.append(self.entry(idx))
            elif c & 0x40 or (c & 0xF0) in (0x00, 0x10):
                index = bool(c & 0x40)
                idx, i = self.int(b, i, 6 if index else 4)
                name = self.entry(idx)[0] if idx else None
                if name is None:
                    name, i = self.string(b, i)
                val, i = self.string(b, i)
                out.append((name, val))
                if index:
                    self.dyn.insert(0, (name, val))
            elif c & 0x20:
                _, i = self.int(b, i, 5)  # 动态表大小更新
            else:
                raise ValueError("bad hpack byte %d" % c)
        return out


def lit(name, value):
    def enc(sv):
        b = sv.encode()
        if len(b) < 127:
            return bytes([len(b)]) + b
        v = len(b) - 127
        out = bytearray([127])
        while v >= 128:
            out.append((v & 0x7F) | 0x80)
            v >>= 7
        out.append(v)
        return bytes(out) + b
    return b"\x00" + enc(name) + enc(value)


# ------------------------------------------------------------------ HTTP/2

def frame(kind, flags, sid, payload=b""):
    n = len(payload)
    return struct.pack(">I", n)[1:] + bytes([kind, flags]) + struct.pack(">I", sid) + payload


def read_exact(c, n):
    b = bytearray()
    while len(b) < n:
        x = c.recv(n - len(b))
        if not x:
            raise EOFError
        b += x
    return bytes(b)


def pct(msg):
    out = []
    for ch in msg.encode():
        if 0x20 <= ch < 0x7F and ch != 0x25:
            out.append(chr(ch))
        else:
            out.append("%%%02X" % ch)
    return "".join(out)


def serve_conn(c):
    try:
        if read_exact(c, 24) != b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n":
            return
        c.sendall(frame(4, 0, 0))
        hp = Hpack()
        streams = {}
        wlock = threading.Lock()
        while True:
            h = read_exact(c, 9)
            ln = int.from_bytes(h[0:3], "big")
            kind, flags = h[3], h[4]
            sid = int.from_bytes(h[5:9], "big") & 0x7FFFFFFF
            p = read_exact(c, ln)
            if kind == 4 and not flags & 1:
                with wlock:
                    c.sendall(frame(4, 1, 0))
            elif kind == 6 and not flags & 1:
                with wlock:
                    c.sendall(frame(6, 1, 0, p))
            elif kind == 7:
                return
            elif kind in (1, 9):
                st = streams.setdefault(sid, {"block": b"", "data": b"", "end": False})
                q = p
                if kind == 1:
                    if flags & 0x8:
                        q = q[1:len(q) - q[0]]
                    if flags & 0x20:
                        q = q[5:]
                    st["end"] = bool(flags & 1)
                st["block"] += q
                if flags & 4:
                    st["headers"] = dict(hp.decode(st["block"]))
                if st["end"] and "headers" in st:
                    respond(c, wlock, sid, streams.pop(sid))
            elif kind == 0:
                st = streams.setdefault(sid, {"block": b"", "data": b"", "end": False})
                q = p
                if flags & 0x8:
                    q = q[1:len(q) - q[0]]
                st["data"] += q
                if q:
                    # 连接和流的窗口都还回去
                    with wlock:
                        c.sendall(frame(8, 0, 0, struct.pack(">I", len(q))) + frame(8, 0, sid, struct.pack(">I", len(q))))
                if flags & 1:
                    st["end"] = True
                    if "headers" in st:
                        respond(c, wlock, sid, streams.pop(sid))
    except (EOFError, ConnectionError, OSError):
        pass
    finally:
        c.close()


def respond(c, wlock, sid, st):
    method = st["headers"].get(":path", "")
    data = st["data"]
    body = data[5:5 + int.from_bytes(data[1:5], "big")] if len(data) >= 5 else b""
    code, msg, out = dispatch(method, body)
    hdr = b"\x88" + lit("content-type", "application/grpc")  # :status 200
    frames = frame(1, 4, sid, hdr)
    if code == 0:
        frames += frame(0, 0, sid, b"\x00" + struct.pack(">I", len(out)) + out)
    trailers = lit("grpc-status", str(code))
    if msg:
        trailers += lit("grpc-message", pct(msg))
    frames += frame(1, 4 | 1, sid, trailers)
    with wlock:
        c.sendall(frames)


def main():
    ep = opt("--endpoint")
    os.makedirs(path("vols"), exist_ok=True)
    os.makedirs(path("snaps"), exist_ok=True)
    if ep.startswith("unix://"):
        p = ep[len("unix://"):]
        try:
            os.remove(p)
        except FileNotFoundError:
            pass
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(p)
    else:
        host, port = ep[len("tcp://"):].rsplit(":", 1)
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        srv.bind((host, int(port)))
    srv.listen(64)
    print("fake CSI driver %s on %s" % (NAME, ep), flush=True)
    while True:
        c, _ = srv.accept()
        threading.Thread(target=serve_conn, args=(c,), daemon=True).start()


if __name__ == "__main__":
    main()
