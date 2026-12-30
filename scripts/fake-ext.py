#!/usr/bin/env python3
"""假的扩展服务器（只给 scripts/k8s-api-test.sh 用）：HTTPS，测试用的 CA。

  fake-ext.py PORT --cert C --key K --log FILE

- POST /convert   CRD 的 conversion webhook（ConversionReview v1）：conv.example.com 的 CronTab，
                  v1 的 spec.cronSpec <-> v2 的 spec.schedule；标签 break 存在时回 Failure
- 其余路径        聚合的 API 服务器（APIService 的后端），组 wardle.example.com/v1alpha1：
                  发现文档、flunders 的 list / get / create（存在内存里），请求头里的
                  X-Remote-User / X-Remote-Group 记进日志，/healthz 回 ok；名字以 slow 开头的 flunder 睡 3 秒
每个请求一行 JSON 记在 --log 里。
"""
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
GV = "wardle.example.com/v1alpha1"
FLUNDERS = {}
RV = [100]


def log(rec):
    if LOG:
        with LOCK, open(LOG, "a") as f:
            f.write(json.dumps(rec) + "\n")


def convert(review):
    req = review["request"]
    want = req["desiredAPIVersion"]
    out = []
    for o in req["objects"]:
        if "break" in ((o.get("metadata") or {}).get("labels") or {}):
            return {"uid": req["uid"], "result": {"status": "Failure", "message": "cannot convert broken things"}}
        spec = dict(o.get("spec") or {})
        if want.endswith("/v2") and "cronSpec" in spec:
            spec["schedule"] = spec.pop("cronSpec")
        elif want.endswith("/v1") and "schedule" in spec:
            spec["cronSpec"] = spec.pop("schedule")
        o = dict(o)
        o["spec"] = spec
        o["apiVersion"] = want
        out.append(o)
    return {"uid": req["uid"], "result": {"status": "Success"}, "convertedObjects": out}


def resource_list():
    return {
        "kind": "APIResourceList",
        "apiVersion": "v1",
        "groupVersion": GV,
        "resources": [
            {
                "name": "flunders",
                "singularName": "flunder",
                "namespaced": True,
                "kind": "Flunder",
                "verbs": ["create", "get", "list"],
                "shortNames": ["fl"],
            }
        ],
    }


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, code, obj, ctype="application/json"):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def rec(self, extra=None):
        r = {
            "method": self.command,
            "path": self.path,
            "user": self.headers.get("X-Remote-User"),
            "groups": self.headers.get_all("X-Remote-Group") or [],
        }
        if extra:
            r.update(extra)
        log(r)

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(n) if n else b""

    def do_POST(self):
        raw = self.body()
        path = self.path.split("?")[0]
        if path == "/convert":
            review = json.loads(raw)
            self.rec({"objects": len(review["request"]["objects"]), "desired": review["request"]["desiredAPIVersion"]})
            self.reply(200, {"apiVersion": "apiextensions.k8s.io/v1", "kind": "ConversionReview", "response": convert(review)})
            return
        self.rec()
        parts = path.strip("/").split("/")
        # /apis/wardle.example.com/v1alpha1/namespaces/NS/flunders
        if len(parts) == 6 and parts[:3] == ["apis", "wardle.example.com", "v1alpha1"] and parts[5] == "flunders":
            o = json.loads(raw)
            ns = parts[4]
            name = o["metadata"]["name"]
            if (ns, name) in FLUNDERS:
                self.reply(409, {"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "AlreadyExists", "code": 409,
                                 "message": f'flunders.wardle.example.com "{name}" already exists'})
                return
            RV[0] += 1
            o["metadata"]["namespace"] = ns
            o["metadata"]["resourceVersion"] = str(RV[0])
            o["metadata"]["annotations"] = {"wardle.example.com/created-by": self.headers.get("X-Remote-User") or ""}
            FLUNDERS[(ns, name)] = o
            self.reply(201, o)
            return
        self.reply(404, {"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "NotFound", "code": 404, "message": "not found"})

    def do_GET(self):
        self.rec()
        path = self.path.split("?")[0]
        if path in ("/healthz", "/readyz", "/livez"):
            self.send_response(200)
            self.send_header("Content-Length", "2")
            self.end_headers()
            self.wfile.write(b"ok")
            return
        if path == "/apis":
            self.reply(200, {"kind": "APIGroupList", "apiVersion": "v1", "groups": [
                {"name": "wardle.example.com", "versions": [{"groupVersion": GV, "version": "v1alpha1"}],
                 "preferredVersion": {"groupVersion": GV, "version": "v1alpha1"}}]})
            return
        if path == "/apis/wardle.example.com":
            self.reply(200, {"kind": "APIGroup", "apiVersion": "v1", "name": "wardle.example.com",
                             "versions": [{"groupVersion": GV, "version": "v1alpha1"}],
                             "preferredVersion": {"groupVersion": GV, "version": "v1alpha1"}})
            return
        if path == "/apis/" + GV:
            self.reply(200, resource_list())
            return
        if path == "/openapi/v3/apis/" + GV:
            gvk = {"group": "wardle.example.com", "version": "v1alpha1", "kind": "Flunder"}
            params = [{"name": "fieldValidation", "in": "query", "schema": {"type": "string", "uniqueItems": True}}]
            ref = {"200": {"description": "OK", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/com.example.wardle.v1alpha1.Flunder"}}}}}
            op = lambda a: {"operationId": a + "Flunder", "x-kubernetes-action": a, "x-kubernetes-group-version-kind": gvk,
                            "parameters": params, "responses": ref}
            paths = {"/apis/wardle.example.com/v1alpha1/namespaces/{namespace}/flunders": {"get": op("list"), "post": op("post")},
                     "/apis/wardle.example.com/v1alpha1/namespaces/{namespace}/flunders/{name}": {"get": op("get"), "patch": op("patch")}}
            self.reply(200, {"openapi": "3.0.0", "info": {"title": "wardle", "version": "v1alpha1"}, "paths": paths,
                             "components": {"schemas": {"com.example.wardle.v1alpha1.Flunder": {
                                 "type": "object",
                                 "x-kubernetes-group-version-kind": [{"group": "wardle.example.com", "version": "v1alpha1", "kind": "Flunder"}],
                                 "properties": {"apiVersion": {"type": "string"}, "kind": {"type": "string"},
                                                "metadata": {"type": "object"},
                                                "spec": {"type": "object", "properties": {"reference": {"type": "string",
                                                         "description": "the name of another flunder"}}}}}}}})
            return
        parts = path.strip("/").split("/")
        if parts[:3] == ["apis", "wardle.example.com", "v1alpha1"]:
            rest = parts[3:]
            items = None
            if rest == ["flunders"]:
                items = list(FLUNDERS.values())
            elif len(rest) == 3 and rest[0] == "namespaces" and rest[2] == "flunders":
                items = [o for (ns, _), o in FLUNDERS.items() if ns == rest[1]]
            elif len(rest) == 4 and rest[0] == "namespaces" and rest[2] == "flunders" and rest[3].startswith("slow"):
                # API Priority and Fairness 的测试：慢的请求占着座位
                time.sleep(3)
                self.reply(200, {"kind": "Flunder", "apiVersion": GV, "metadata": {"name": rest[3], "namespace": rest[1]}})
                return
            elif len(rest) == 4 and rest[0] == "namespaces" and rest[2] == "flunders":
                o = FLUNDERS.get((rest[1], rest[3]))
                if o:
                    self.reply(200, o)
                else:
                    self.reply(404, {"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "NotFound", "code": 404,
                                     "message": f'flunders.wardle.example.com "{rest[3]}" not found'})
                return
            if items is not None:
                if "as=Table" in (self.headers.get("Accept") or ""):
                    self.reply(200, {"kind": "Table", "apiVersion": "meta.k8s.io/v1", "metadata": {"resourceVersion": str(RV[0])},
                                     "columnDefinitions": [{"name": "Name", "type": "string", "format": "name"},
                                                           {"name": "Reference", "type": "string"}],
                                     "rows": [{"cells": [o["metadata"]["name"], (o.get("spec") or {}).get("reference", "")],
                                               "object": {"kind": "PartialObjectMetadata", "apiVersion": "meta.k8s.io/v1",
                                                          "metadata": o["metadata"]}} for o in items]})
                    return
                self.reply(200, {"kind": "FlunderList", "apiVersion": GV, "metadata": {"resourceVersion": str(RV[0])}, "items": items})
                return
        self.reply(404, {"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "NotFound", "code": 404, "message": "not found"})


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(opt("--cert"), opt("--key"))
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
