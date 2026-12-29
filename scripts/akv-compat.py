#!/usr/bin/env python3
"""Send the same etcd v3 JSON-gateway requests to two fresh clusters and compare the answers:
akv-compat.py ENDPOINT_A ENDPOINT_B   (for example an etcd and an akv)

Headers are compared without cluster_id, member_id and raft_term; lease TTLs that tick down are
dropped. Prints each step, and exits 1 if any answer differs."""
import base64, json, socket, sys, urllib.request

A, B = sys.argv[1], sys.argv[2]


def b(s):
    return base64.b64encode(s.encode()).decode()


def post(ep, path, body):
    req = urllib.request.Request(f"http://{ep}{path}", data=json.dumps(body).encode(), method="POST",
                                 headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status, json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"{}")


def watch(ep, body, n):
    """Open a watch stream and read n result objects."""
    h, p = ep.rsplit(":", 1)
    s = socket.create_connection((h, int(p)), timeout=5)
    data = json.dumps(body)
    s.sendall(f"POST /v3/watch HTTP/1.1\r\nHost: {ep}\r\nContent-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n{data}".encode())
    buf = b""
    out = []
    try:
        while len(out) < n:
            c = s.recv(65536)
            if not c:
                break
            buf += c
            # 去掉分块编码的长度行，按行拆出 JSON 对象
            text = buf.split(b"\r\n\r\n", 1)[1] if b"\r\n\r\n" in buf else b""
            out = []
            for line in text.split(b"\n"):
                line = line.strip()
                if line.startswith(b"{"):
                    out.append(json.loads(line))
    except socket.timeout:
        pass
    s.close()
    return 200, out[:n]


def norm(x):
    if isinstance(x, dict):
        r = {}
        for k, v in x.items():
            if k in ("cluster_id", "member_id", "raft_term"):
                continue
            if k == "TTL" and "grantedTTL" in x:
                continue
            r[k] = norm(v)
        return r
    if isinstance(x, list):
        return [norm(v) for v in x]
    return x


steps = [
    ("put a", "/v3/kv/put", {"key": b("a"), "value": b("1")}),
    ("put a again, prev_kv", "/v3/kv/put", {"key": b("a"), "value": b("2"), "prev_kv": True}),
    ("put b", "/v3/kv/put", {"key": b("b"), "value": b("x")}),
    ("put c", "/v3/kv/put", {"key": b("c"), "value": b("y")}),
    ("range a", "/v3/kv/range", {"key": b("a")}),
    ("range [a,d) limit 2", "/v3/kv/range", {"key": b("a"), "range_end": b("d"), "limit": 2}),
    ("range count_only", "/v3/kv/range", {"key": b("a"), "range_end": b("d"), "count_only": True}),
    ("range keys_only", "/v3/kv/range", {"key": b("a"), "range_end": b("d"), "keys_only": True}),
    ("range all, descending", "/v3/kv/range", {"key": "AA==", "range_end": "AA==", "sort_order": "DESCEND", "sort_target": "KEY"}),
    ("range sorted by VALUE", "/v3/kv/range", {"key": "AA==", "range_end": "AA==", "sort_target": "VALUE"}),
    ("range sorted by MOD, descending, limit 2", "/v3/kv/range", {"key": "AA==", "range_end": "AA==", "sort_target": "MOD", "sort_order": "DESCEND", "limit": 2}),
    ("range min_mod_revision / max_create_revision", "/v3/kv/range", {"key": "AA==", "range_end": "AA==", "min_mod_revision": "3", "max_create_revision": "4"}),
    ("range without a key", "/v3/kv/range", {"range_end": b("z")}),
    ("put ignore_value with a value", "/v3/kv/put", {"key": b("a"), "value": b("x"), "ignore_value": True}),
    ("range a at revision 2", "/v3/kv/range", {"key": b("a"), "revision": "2"}),
    ("range missing", "/v3/kv/range", {"key": b("zz")}),
    ("serializable range", "/v3/kv/range", {"key": b("b"), "serializable": True}),
    ("txn: version(a)==2 -> put a=3 and range", "/v3/kv/txn", {
        "compare": [{"target": "VERSION", "result": "EQUAL", "key": b("a"), "version": "2"}],
        "success": [{"request_put": {"key": b("a"), "value": b("3")}}, {"request_range": {"key": b("a")}}],
        "failure": [{"request_range": {"key": b("a")}}]}),
    ("txn: failing compare -> failure branch", "/v3/kv/txn", {
        "compare": [{"target": "VALUE", "result": "EQUAL", "key": b("b"), "value": b("nope")}],
        "success": [{"request_delete_range": {"key": b("b")}}],
        "failure": [{"request_range": {"key": b("b")}}, {"request_put": {"key": b("t"), "value": b("f")}}]}),
    ("txn: mod/create/greater/not_equal", "/v3/kv/txn", {
        "compare": [{"target": "MOD", "result": "GREATER", "key": b("a"), "mod_revision": "1"},
                    {"target": "CREATE", "result": "LESS", "key": b("a"), "create_revision": "100"},
                    {"target": "VERSION", "result": "NOT_EQUAL", "key": b("c"), "version": "0"}],
        "success": [{"request_put": {"key": b("d"), "value": b("ok"), "prev_kv": True}}]}),
    ("txn: compare on a missing key", "/v3/kv/txn", {
        "compare": [{"target": "CREATE", "result": "EQUAL", "key": b("missing"), "create_revision": "0"}],
        "success": [{"request_put": {"key": b("missing"), "value": b("now")}}]}),
    ("txn: nested", "/v3/kv/txn", {
        "success": [{"request_txn": {"compare": [{"target": "VERSION", "result": "GREATER", "key": b("d"), "version": "0"}],
                                     "success": [{"request_range": {"key": b("d")}}]}}]}),
    ("read-only txn", "/v3/kv/txn", {"success": [{"request_range": {"key": b("a"), "range_end": b("e")}}]}),
    ("txn with sorted and filtered ranges", "/v3/kv/txn", {
        "success": [{"request_put": {"key": b("s"), "value": b("0")}},
                    {"request_range": {"key": "AA==", "range_end": "AA==", "sort_target": "VALUE", "sort_order": "DESCEND", "limit": 2}},
                    {"request_range": {"key": "AA==", "range_end": "AA==", "min_mod_revision": "4", "sort_target": "MOD", "keys_only": True}},
                    {"request_range": {"key": "AA==", "range_end": "AA==", "max_create_revision": "3", "count_only": True}}]}),
    ("read-only txn, sorted by CREATE", "/v3/kv/txn", {
        "success": [{"request_range": {"key": "AA==", "range_end": "AA==", "sort_target": "CREATE", "sort_order": "DESCEND"}}]}),
    ("put ignore_value", "/v3/kv/put", {"key": b("c"), "ignore_value": True, "prev_kv": True}),
    ("put ignore_value on a missing key", "/v3/kv/put", {"key": b("nokey"), "ignore_value": True}),
    ("delete [b,d) prev_kv", "/v3/kv/deleterange", {"key": b("b"), "range_end": b("d"), "prev_kv": True}),
    ("delete missing", "/v3/kv/deleterange", {"key": b("nothing")}),
    ("lease grant", "/v3/lease/grant", {"TTL": "60", "ID": "4242"}),
    ("lease grant again", "/v3/lease/grant", {"TTL": "60", "ID": "4242"}),
    ("put on lease", "/v3/kv/put", {"key": b("leased"), "value": b("v"), "lease": "4242"}),
    ("put on a missing lease", "/v3/kv/put", {"key": b("x"), "value": b("v"), "lease": "999"}),
    ("lease timetolive with keys", "/v3/lease/timetolive", {"ID": "4242", "keys": True}),
    ("lease leases", "/v3/lease/leases", {}),
    ("lease revoke", "/v3/lease/revoke", {"ID": "4242"}),
    ("leased key is gone", "/v3/kv/range", {"key": b("leased")}),
    ("lease timetolive after revoke", "/v3/lease/timetolive", {"ID": "4242"}),
    ("lease revoke missing", "/v3/lease/revoke", {"ID": "4242"}),
    ("watch history from revision 3", "WATCH", ({"create_request": {"key": "AA==", "range_end": "AA==", "start_revision": "3", "prev_kv": True}}, 8)),
    ("watch with a NOPUT filter", "WATCH", ({"create_request": {"key": b("a"), "range_end": b("e"), "start_revision": "2", "filters": ["NOPUT"]}}, 3)),
    ("compaction", "/v3/kv/compaction", {"revision": "6"}),
    ("compaction again", "/v3/kv/compaction", {"revision": "5"}),
    ("range at a compacted revision", "/v3/kv/range", {"key": b("a"), "revision": "4"}),
    ("range at the compaction revision", "/v3/kv/range", {"key": b("a"), "range_end": b("z"), "revision": "6"}),
    ("range at a future revision", "/v3/kv/range", {"key": b("a"), "revision": "1000"}),
    ("watch from a compacted revision", "WATCH", ({"create_request": {"key": b("a"), "start_revision": "2"}}, 2)),
    ("final range", "/v3/kv/range", {"key": "AA==", "range_end": "AA=="}),
]

bad = 0
for name, path, body in steps:
    if path == "WATCH":
        ra = watch(A, body[0], body[1])
        rb = watch(B, body[0], body[1])
    else:
        ra = post(A, path, body)
        rb = post(B, path, body)
    na, nb = (ra[0], norm(ra[1])), (rb[0], norm(rb[1]))
    if na == nb:
        print(f"  SAME {name}")
    else:
        bad += 1
        print(f"  DIFF {name}\n    A: {json.dumps(na)}\n    B: {json.dumps(nb)}")
print(f"{len(steps) - bad}/{len(steps)} answers identical")
sys.exit(1 if bad else 0)
