#!/usr/bin/env python3
"""从 k8s.io/api 和 k8s.io/apimachinery 的源码（generated.proto 和 Go 的结构体标签）生成
crates/ak-controller/src/pbschema.txt：akd 的 protobuf 编解码（pbx.rs）用的消息表。

用法：python3 -I scripts/gen-pbschema.py <k8s.io/api 的目录> <apimachinery 的目录> <apiextensions-apiserver 的目录> <kube-aggregator 的目录> > crates/ak-controller/src/pbschema.txt
（都是解开的模块源码包，可以从 Go 模块代理下，比如 https://proxy.golang.org/k8s.io/api/@v/v0.35.0.zip；
后两个给出 apiextensions.k8s.io/v1 和 apiregistration.k8s.io/v1 的消息，可以不给。）

输出一行一个消息：`包.名字[!特殊] 字段 字段 …`，字段是 `json名=号:类型`，`*` 开头是 repeated，
`^` 开头是 Go 的 `json:",inline"`（字段直接放在外层），`~` 开头是解码时零值省掉（omitempty 的非指针标量）；类型是 s（string）、i32、i64、u32、u64、b（bool）、
y（bytes，JSON 里是 base64）、d（double）、f（float）、`包.名字`（消息），`{v}` 是 map<string, v>。
"""
import os
import re
import sys

PKGS = [
    "admission/v1", "admissionregistration/v1", "apidiscovery/v2", "apps/v1",
    "authentication/v1", "authorization/v1", "autoscaling/v1", "autoscaling/v2", "batch/v1",
    "certificates/v1", "coordination/v1", "core/v1", "discovery/v1", "events/v1",
    "flowcontrol/v1", "networking/v1", "node/v1", "policy/v1", "rbac/v1", "resource/v1",
    "scheduling/v1", "storage/v1",
]
MACH = {
    "pkg/apis/meta/v1": "meta/v1",
    "pkg/runtime": "runtime",
    "pkg/runtime/schema": "schema",
    "pkg/util/intstr": "intstr",
    "pkg/api/resource": "resource",
}
SPECIAL = {
    "meta/v1.Time": "time",
    "meta/v1.MicroTime": "microtime",
    "meta/v1.Duration": "duration",
    "meta/v1.FieldsV1": "fieldsv1",
    "resource.Quantity": "quantity",
    "intstr.IntOrString": "intorstr",
    "runtime.RawExtension": "raw",
    # apiextensions 的 JSON（原样的 JSON 值）和 JSON schema 里“对象或数组 / 布尔”的写法
    "apiextensions/v1.JSON": "raw",
    "apiextensions/v1.JSONSchemaPropsOrArray": "orarray",
    "apiextensions/v1.JSONSchemaPropsOrBool": "orbool",
    "apiextensions/v1.JSONSchemaPropsOrStringArray": "orstrarr",
}
# 不在 k8s.io/api 里的组：模块里的目录 → 消息表里的包名
EXT = {"pkg/apis/apiextensions/v1": "apiextensions/v1"}
AGG = {"pkg/apis/apiregistration/v1": "apiregistration/v1"}
SCALAR = {
    "string": "s", "int32": "i32", "int64": "i64", "uint32": "u32", "uint64": "u64",
    "bool": "b", "bytes": "y", "double": "d", "float": "f",
}


def pkg_of(proto_pkg):
    p = proto_pkg.strip(".")
    if p.startswith("k8s.io.api."):
        return p[len("k8s.io.api."):].replace(".", "/")
    if p.startswith("k8s.io.apimachinery."):
        rest = p[len("k8s.io.apimachinery."):].replace(".", "/")
        return MACH.get(rest)
    if p.startswith("k8s.io.apiextensions_apiserver."):
        return EXT.get(p[len("k8s.io.apiextensions_apiserver."):].replace(".", "/"))
    if p.startswith("k8s.io.kube_aggregator."):
        return AGG.get(p[len("k8s.io.kube_aggregator."):].replace(".", "/"))
    return None


def parse_go(dirpath):
    """Go 结构体：名字 → {字段号: (json 名, 是否 inline, 解码时省掉零值)}；以及切片类型的名字"""
    structs, slices = {}, set()
    for fn in sorted(os.listdir(dirpath)):
        if not fn.endswith(".go") or fn.endswith("_test.go"):
            continue
        src = open(os.path.join(dirpath, fn), encoding="utf-8").read()
        for m in re.finditer(r"^type (\w+) \[\]", src, re.M):
            slices.add(m.group(1))
        for m in re.finditer(r"^type (\w+) struct \{\n(.*?)^\}", src, re.M | re.S):
            fields = {}
            for line in m.group(2).splitlines():
                t = re.search(r'`(.*)`', line)
                if not t:
                    continue
                tag = t.group(1)
                # 按字段号对上 .proto（内嵌的 `EphemeralContainerCommon` 这种标签里没有 name=）
                pb = re.search(r'protobuf:"\w+,(\d+),', tag)
                js = re.search(r'json:"([^"]*)"', tag)
                if not pb or not js:
                    continue
                jname = js.group(1).split(",")[0]
                opts = js.group(1).split(",")[1:]
                inline = "inline" in opts and jname == ""
                words = line.split()
                gotype = words[1] if len(words) > 1 and not words[0].startswith("`") else ""
                # 解码时省掉零值：Go 里不是指针、JSON 标签带 omitempty 的标量（和 encoding/json 一样）
                omit = "omitempty" in opts and not gotype.startswith("*")
                fields[int(pb.group(1))] = (jname, inline, omit)
            structs[m.group(1)] = fields
    return structs, slices


def parse_proto(path):
    src = open(path, encoding="utf-8").read()
    src = re.sub(r"//[^\n]*", "", src)
    pkg = pkg_of(re.search(r"^package ([\w.]+);", src, re.M).group(1))
    msgs = []
    for m in re.finditer(r"^message (\w+) \{(.*?)^\}", src, re.M | re.S):
        fields = []
        for f in re.finditer(r"(optional|repeated)?\s*(map<\s*([\w.]+)\s*,\s*([\w.]+)\s*>|[\w.]+)\s+(\w+)\s*=\s*(\d+)\s*;", m.group(2)):
            label, ty, mk, mv, name, num = f.groups()
            fields.append((label or "optional", ty, mk, mv, name, int(num)))
        msgs.append((m.group(1), fields))
    return pkg, msgs


def type_ref(ty, pkg):
    if ty in SCALAR:
        return SCALAR[ty]
    if "." in ty:
        p, _, n = ty.strip(".").rpartition(".")
        q = pkg_of(p)
        if q is None:
            raise SystemExit(f"unknown package {p}")
        return f"{q}.{n}"
    return f"{pkg}.{ty}"


def main():
    api, mach = sys.argv[1], sys.argv[2]
    files = [(os.path.join(api, p), p) for p in PKGS]
    files += [(os.path.join(mach, d), q) for d, q in MACH.items()]
    if len(sys.argv) > 4:
        files += [(os.path.join(sys.argv[3], d), q) for d, q in EXT.items()]
        files += [(os.path.join(sys.argv[4], d), q) for d, q in AGG.items()]
    print("# 由 scripts/gen-pbschema.py 从 k8s.io/api、k8s.io/apimachinery、k8s.io/apiextensions-apiserver 和 k8s.io/kube-aggregator v0.35.0 生成，不要手改")
    for d, short in files:
        proto = os.path.join(d, "generated.proto")
        if not os.path.exists(proto):
            continue
        pkg, msgs = parse_proto(proto)
        assert pkg == short, (pkg, short)
        structs, slices = parse_go(d)
        for name, fields in msgs:
            full = f"{pkg}.{name}"
            head = full
            if full in SPECIAL:
                head += "!" + SPECIAL[full]
            elif name in slices and len(fields) == 1 and fields[0][4] == "items":
                head += "!list"
            out = [head]
            go = structs.get(name, {})
            for label, ty, mk, mv, fname, num in fields:
                jname, inline, omit = go.get(num, (fname, False, False))
                if mk is not None:
                    if mk != "string":
                        raise SystemExit(f"{full}.{fname}: map key {mk}")
                    t = "{" + type_ref(mv, pkg) + "}"
                else:
                    t = type_ref(ty, pkg)
                pre = ("*" if label == "repeated" else "") + ("^" if inline else "")
                if omit and label != "repeated" and mk is None and t in SCALAR.values():
                    pre += "~"
                out.append(f"{pre}{jname if not inline else fname}={num}:{t}")
            print(" ".join(out))


main()
