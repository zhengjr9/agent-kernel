#!/usr/bin/env python3
"""假的准入 webhook 服务器（只给 scripts/webhook-test.sh 用）：HTTPS，收 AdmissionReview v1，按路径回答。

  fake-webhook.py PORT --cert C --key K --log FILE

路径：
- /mutate       加标签 `webhook: mutated` 和注解 `fake-webhook/seen`（JSONPatch），带一条警告；
                对象有标签 `bump: "yes"` 时再加注解 `fake-webhook/bump`（给 reinvocationPolicy 用）
- /bump         只在对象有标签 `webhook: mutated` 时加标签 `bump: "yes"`（第二个修改型 webhook）
- /validate     名字以 bad 开头、或者标签 `deny: "yes"` 时拒绝（403，消息里写原因）；
                DELETE 时旧对象有标签 `protected: "yes"` 就拒绝；带一条警告
- /require      看到的对象没有 `webhook: mutated` 标签就拒绝（检查修改型的在校验型之前）
- /slow         睡 3 秒再放行（超时测试）
- /status       放行，并把 status.phase 改成 Mutated（自定义资源的 status 子资源）
- /bad-uid      回答里的 uid 不对
- /scale        把 Scale 的 spec.replicas 封顶到 2（deployments/scale 子资源）
每个请求一行 JSON 记在 --log 里：路径、operation、resource、subResource、namespace、name、dryRun、
对象和旧对象的标签。
"""
import base64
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


LOG = opt("--log")
LOCK = threading.Lock()


def labels(o):
    if not isinstance(o, dict):
        return {}
    return (o.get("metadata") or {}).get("labels") or {}


def patch_resp(uid, ops, warnings=None):
    r = {"uid": uid, "allowed": True}
    if ops:
        r["patchType"] = "JSONPatch"
        r["patch"] = base64.b64encode(json.dumps(ops).encode()).decode()
    if warnings:
        r["warnings"] = warnings
    return r


def deny(uid, msg, code=403):
    return {
        "uid": uid,
        "allowed": False,
        "status": {"code": code, "reason": "Forbidden", "message": msg},
        "warnings": ["denied by fake webhook"],
    }


def answer(path, req):
    uid = req.get("uid", "")
    obj = req.get("object")
    old = req.get("oldObject")
    lb = labels(obj)
    if obj is None and path in ("/mutate", "/bump", "/require", "/status", "/scale"):
        # DELETE：没有新对象，放行
        return patch_resp(uid, [])
    if path == "/mutate":
        ops = []
        if not lb:
            ops.append({"op": "add", "path": "/metadata/labels", "value": {}})
        ops.append({"op": "add", "path": "/metadata/labels/webhook", "value": "mutated"})
        ann = (obj.get("metadata") or {}).get("annotations")
        if not ann:
            ops.append({"op": "add", "path": "/metadata/annotations", "value": {}})
        ops.append({"op": "add", "path": "/metadata/annotations/fake-webhook~1seen", "value": "yes"})
        if lb.get("bump") == "yes":
            ops.append({"op": "add", "path": "/metadata/annotations/fake-webhook~1bump", "value": "yes"})
        return patch_resp(uid, ops, ["fake webhook mutated %s" % (req.get("name") or "object")])
    if path == "/bump":
        if lb.get("webhook") == "mutated" and lb.get("bump") != "yes":
            return patch_resp(uid, [{"op": "add", "path": "/metadata/labels/bump", "value": "yes"}])
        return patch_resp(uid, [])
    if path == "/validate":
        name = req.get("name") or ""
        if req.get("operation") == "DELETE":
            if labels(old).get("protected") == "yes":
                return deny(uid, "object %s is protected" % name)
            return patch_resp(uid, [])
        if name.startswith("bad"):
            return deny(uid, "names starting with bad are not allowed (%s)" % name)
        if lb.get("deny") == "yes":
            return deny(uid, "label deny=yes is not allowed")
        return patch_resp(uid, [], ["validated by fake webhook"])
    if path == "/require":
        if lb.get("webhook") != "mutated":
            return deny(uid, "the mutating webhook did not run first")
        return patch_resp(uid, [])
    if path == "/slow":
        time.sleep(3)
        return patch_resp(uid, [])
    if path == "/status":
        return patch_resp(uid, [{"op": "add", "path": "/status", "value": {"phase": "Mutated"}}])
    if path == "/bad-uid":
        return patch_resp("not-" + uid, [])
    if path == "/scale":
        if ((obj or {}).get("spec") or {}).get("replicas", 0) > 2:
            return patch_resp(uid, [{"op": "replace", "path": "/spec/replicas", "value": 2}], ["replicas capped at 2"])
        return patch_resp(uid, [])
    return deny(uid, "unknown path " + path, 404)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n)
        path = self.path.split("?")[0]
        try:
            review = json.loads(body)
            req = review["request"]
        except Exception as e:  # noqa: BLE001
            self.send_response(400)
            msg = ("bad request: %s" % e).encode()
            self.send_header("Content-Length", str(len(msg)))
            self.end_headers()
            self.wfile.write(msg)
            return
        if LOG:
            rec = {
                "path": path,
                "query": self.path.partition("?")[2],
                "apiVersion": review.get("apiVersion"),
                "operation": req.get("operation"),
                "resource": (req.get("resource") or {}).get("resource"),
                "group": (req.get("resource") or {}).get("group"),
                "kind": (req.get("kind") or {}).get("kind"),
                "subResource": req.get("subResource", ""),
                "namespace": req.get("namespace", ""),
                "name": req.get("name", ""),
                "dryRun": req.get("dryRun", False),
                "user": (req.get("userInfo") or {}).get("username"),
                "labels": labels(req.get("object")),
                "oldLabels": labels(req.get("oldObject")),
            }
            with LOCK, open(LOG, "a") as f:
                f.write(json.dumps(rec) + "\n")
        out = json.dumps({
            "apiVersion": "admission.k8s.io/v1",
            "kind": "AdmissionReview",
            "response": answer(path, req),
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    srv.daemon_threads = True
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(opt("--cert"), opt("--key"))
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    print("fake webhook on https://127.0.0.1:%d" % PORT, flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
