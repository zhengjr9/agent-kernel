#!/usr/bin/env python3
"""测试用的小镜像仓库（Docker Registry v2 / OCI distribution 的只读部分，只用标准库）。

启动时按 --spec 的 JSON 现场造镜像（层是 tar.gz 或者不压缩的 tar，配置、清单、多架构索引），
然后在 127.0.0.1:--port 上回答：

  GET/HEAD /v2/                           （要 Bearer 令牌：401 + WWW-Authenticate）
  GET/HEAD /v2/<repo>/manifests/<tag|digest>
  GET/HEAD /v2/<repo>/blobs/<digest>      （不同仓库的 blob 也按摘要共享）
  GET      /token?service=…&scope=repository:<repo>:pull   （Basic 认证换令牌；公开仓库匿名也给）
  GET      /_stats                        （每个路径被 GET 了几次，测试看缓存用）

spec 的格式：
  {"users": {"alice": "s3cret"},
   "images": [{"repo": "test/hello", "tags": ["v1"], "private": false,
               "index": "oci" | "docker" | null,      多架构索引（linux/arm64 的假镜像 + linux/amd64）
               "media": "oci" | "docker",             镜像清单的类型
               "corrupt": false,                      第一层的内容和摘要对不上
               "config": {"Entrypoint": [...], "Cmd": [...], "Env": [...], "WorkingDir": "/", "User": ""},
               "layers": [{"gzip": true, "entries": [
                   ["file", "bin/hello", {"src": "/path"} | {"text": "..."}, "755"],
                   ["dir", "etc", "755"], ["symlink", "bin/sh", "busybox"], ["hardlink", "a", "b"],
                   ["whiteout", "etc/old"], ["opaque", "var/lib"]]}]}]}
"""
import argparse
import base64
import gzip
import hashlib
import io
import json
import secrets
import sys
import tarfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

OCI_INDEX = "application/vnd.oci.image.index.v1+json"
OCI_MANIFEST = "application/vnd.oci.image.manifest.v1+json"
OCI_CONFIG = "application/vnd.oci.image.config.v1+json"
OCI_LAYER = "application/vnd.oci.image.layer.v1.tar"
DOCKER_LIST = "application/vnd.docker.distribution.manifest.list.v2+json"
DOCKER_MANIFEST = "application/vnd.docker.distribution.manifest.v2+json"
DOCKER_CONFIG = "application/vnd.docker.container.image.v1+json"
DOCKER_LAYER = "application/vnd.docker.image.rootfs.diff.tar.gzip"

blobs = {}  # 摘要 → 内容
manifests = {}  # (仓库, tag 或摘要) → (内容, 类型)
private = set()
stats = {}
lock = threading.Lock()
tokens = {}  # 令牌 → (用户, 允许的仓库集合；None 表示只给公开仓库)


def digest(b):
    return "sha256:" + hashlib.sha256(b).hexdigest()


def put(b):
    d = digest(b)
    blobs[d] = b
    return d


def tar_layer(entries):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as t:
        for e in entries:
            kind, path = e[0], e[1]
            ti = tarfile.TarInfo(path)
            ti.mtime = 1700000000
            ti.uid = ti.gid = 0
            data = None
            if kind == "file":
                src = e[2]
                data = open(src["src"], "rb").read() if "src" in src else src["text"].encode()
                ti.size = len(data)
                ti.mode = int(e[3] if len(e) > 3 else "644", 8)
                ti.type = tarfile.REGTYPE
            elif kind == "dir":
                ti.type = tarfile.DIRTYPE
                ti.mode = int(e[2] if len(e) > 2 else "755", 8)
            elif kind == "symlink":
                ti.type = tarfile.SYMTYPE
                ti.linkname = e[2]
                ti.mode = 0o777
            elif kind == "hardlink":
                ti.type = tarfile.LNKTYPE
                ti.linkname = e[2]
            elif kind == "whiteout":
                d, _, base = path.rpartition("/")
                ti.name = (d + "/" if d else "") + ".wh." + base
                ti.size = 0
            elif kind == "opaque":
                ti.name = path.rstrip("/") + "/.wh..wh..opq"
                ti.size = 0
            else:
                raise SystemExit(f"unknown layer entry kind {kind}")
            t.addfile(ti, io.BytesIO(data) if data is not None else None)
    return buf.getvalue()


def build(img):
    media = img.get("media", "oci")
    layers, diff_ids = [], []
    for i, l in enumerate(img["layers"]):
        raw = tar_layer(l["entries"])
        diff_ids.append(digest(raw))
        if l.get("gzip", True):
            body = gzip.compress(raw, mtime=0)
            mt = DOCKER_LAYER if media == "docker" else OCI_LAYER + "+gzip"
        else:
            body = raw
            mt = OCI_LAYER
        d = put(body)
        if img.get("corrupt") and i == 0:
            # 仓库给出的内容和清单里的摘要对不上（传输里坏了、仓库被篡改）
            blobs[d] = body[:-1] + bytes([body[-1] ^ 0xFF])
        layers.append({"mediaType": mt, "digest": d, "size": len(body)})
    cfg = {
        "architecture": "amd64",
        "os": "linux",
        "config": img.get("config", {}),
        "rootfs": {"type": "layers", "diff_ids": diff_ids},
    }
    cfg_b = json.dumps(cfg).encode()
    man = {
        "schemaVersion": 2,
        "mediaType": DOCKER_MANIFEST if media == "docker" else OCI_MANIFEST,
        "config": {
            "mediaType": DOCKER_CONFIG if media == "docker" else OCI_CONFIG,
            "digest": put(cfg_b),
            "size": len(cfg_b),
        },
        "layers": layers,
    }
    man_b = json.dumps(man, indent=2).encode()
    man_t = man["mediaType"]
    repo = img["repo"]
    manifests[(repo, digest(man_b))] = (man_b, man_t)
    top_b, top_t = man_b, man_t
    if img.get("index"):
        # 假的 arm64 镜像：配置说 arm64，层是一个写着 "wrong arch" 的文件（选错了就跑不起来）
        acfg = json.dumps({"architecture": "arm64", "os": "linux", "config": {"Cmd": ["/wrong-arch"]},
                           "rootfs": {"type": "layers", "diff_ids": []}}).encode()
        alayer = gzip.compress(tar_layer([["file", "wrong-arch", {"text": "wrong arch"}, "755"]]), mtime=0)
        aman = {"schemaVersion": 2, "mediaType": man_t,
                "config": {"mediaType": man["config"]["mediaType"], "digest": put(acfg), "size": len(acfg)},
                "layers": [{"mediaType": layers[0]["mediaType"], "digest": put(alayer), "size": len(alayer)}]}
        aman_b = json.dumps(aman).encode()
        manifests[(repo, digest(aman_b))] = (aman_b, man_t)
        it = DOCKER_LIST if img["index"] == "docker" else OCI_INDEX
        idx = {
            "schemaVersion": 2,
            "mediaType": it,
            "manifests": [
                {"mediaType": man_t, "digest": digest(aman_b), "size": len(aman_b),
                 "platform": {"architecture": "arm64", "os": "linux", "variant": "v8"}},
                {"mediaType": man_t, "digest": digest(man_b), "size": len(man_b),
                 "platform": {"architecture": "amd64", "os": "linux"}},
            ],
        }
        top_b = json.dumps(idx, indent=2).encode()
        top_t = it
        manifests[(repo, digest(top_b))] = (top_b, top_t)
    for tag in img.get("tags", ["latest"]):
        manifests[(repo, tag)] = (top_b, top_t)
    if img.get("private"):
        private.add(repo)
    return digest(top_b)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *a):
        sys.stderr.write("[registry] " + (fmt % a) + "\n")

    def send(self, code, body=b"", ctype="application/json", headers=(), head=False):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Docker-Distribution-API-Version", "registry/2.0")
        for k, v in headers:
            self.send_header(k, v)
        self.end_headers()
        if not head:
            self.wfile.write(body)

    def err(self, code, ecode, msg, headers=()):
        self.send(code, json.dumps({"errors": [{"code": ecode, "message": msg}]}).encode(), headers=headers)

    def challenge(self, repo):
        host = self.headers.get("Host", "127.0.0.1")
        ch = f'Bearer realm="http://{host}/token",service="oci-test"'
        if repo:
            ch += f',scope="repository:{repo}:pull"'
        self.err(401, "UNAUTHORIZED", "authentication required", [("WWW-Authenticate", ch)])

    def allowed(self, repo):
        a = self.headers.get("Authorization", "")
        if not a.startswith("Bearer "):
            return False
        t = tokens.get(a[7:])
        if t is None:
            return False
        user, repos = t
        return repo is None or repo not in private or (user is not None and repo in repos)

    def do_HEAD(self):
        self.handle_get(head=True)

    def do_GET(self):
        self.handle_get(head=False)

    def handle_get(self, head):
        u = urlparse(self.path)
        p = u.path
        if not head:
            with lock:
                stats[p] = stats.get(p, 0) + 1
        if p == "/_stats":
            return self.send(200, json.dumps(stats).encode())
        if p == "/token":
            return self.token(parse_qs(u.query))
        if p in ("/v2", "/v2/"):
            if not self.allowed(None):
                return self.challenge(None)
            return self.send(200, b"{}")
        if not p.startswith("/v2/"):
            return self.err(404, "NOT_FOUND", "not found")
        rest = p[4:]
        for kind in ("/manifests/", "/blobs/"):
            if kind in rest:
                repo, ref = rest.rsplit(kind, 1)
                break
        else:
            return self.err(404, "NOT_FOUND", "not found")
        if not self.allowed(repo):
            return self.challenge(repo)
        if kind == "/manifests/":
            m = manifests.get((repo, ref))
            if m is None:
                return self.err(404, "MANIFEST_UNKNOWN", f"manifest unknown: {repo}:{ref}")
            body, mt = m
            return self.send(200, body, mt, [("Docker-Content-Digest", digest(body))], head)
        b = blobs.get(ref)
        if b is None:
            return self.err(404, "BLOB_UNKNOWN", f"blob unknown: {ref}")
        return self.send(200, b, "application/octet-stream", [("Docker-Content-Digest", ref)], head)

    def token(self, q):
        scope = (q.get("scope") or [""])[0]
        repo = scope.split(":")[1] if scope.count(":") >= 2 else None
        a = self.headers.get("Authorization", "")
        user = None
        if a.startswith("Basic "):
            try:
                u, _, pw = base64.b64decode(a[6:]).decode().partition(":")
            except Exception:
                return self.err(401, "UNAUTHORIZED", "bad basic auth")
            if USERS.get(u) != pw:
                return self.err(401, "UNAUTHORIZED", "incorrect username or password")
            user = u
        if repo in private and user is None:
            # 和 Docker Hub 一样：匿名也给令牌，但令牌拉不了私有仓库（拉的时候 401）
            pass
        tok = secrets.token_hex(16)
        tokens[tok] = (user, {repo} if user else set())
        self.send(200, json.dumps({"token": tok, "expires_in": 300}).encode())


USERS = {}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--spec", required=True)
    ap.add_argument("--digests", help="写出每个镜像的顶层摘要（仓库:tag 摘要）")
    a = ap.parse_args()
    spec = json.load(open(a.spec))
    USERS.update(spec.get("users", {}))
    out = []
    for img in spec["images"]:
        d = build(img)
        for tag in img.get("tags", ["latest"]):
            out.append(f"{img['repo']}:{tag} {d}")
    if a.digests:
        open(a.digests, "w").write("\n".join(out) + "\n")
    srv = ThreadingHTTPServer(("127.0.0.1", a.port), H)
    sys.stderr.write(f"[registry] {len(manifests)} manifest(s), {len(blobs)} blob(s) on 127.0.0.1:{a.port}\n")
    sys.stderr.flush()
    srv.serve_forever()


if __name__ == "__main__":
    main()
