#!/usr/bin/env python3
"""Run the same official etcdctl commands (gRPC) against two fresh clusters and compare the output:
akv-etcdctl.py ETCDCTL ENDPOINT_A ENDPOINT_B   (for example an etcd and an akv)

Run it after akv-compat.py, on both clusters, so that both start from the same revision.
Cluster and member IDs, raft terms, lease IDs, hashes and timings are masked; everything else
(keys, values, revisions, versions, counts, error messages, exit codes) must be identical.
Prints each step, and exits 1 if any output differs."""
import json, os, re, subprocess, sys, tempfile

ETCDCTL, A, B = sys.argv[1], sys.argv[2], sys.argv[3]


def run(ep, args, stdin=None, timeout=10, kill_after=None):
    cmd = [ETCDCTL, f"--endpoints={ep}", "--command-timeout=5s"] + args
    if stdin is not None and kill_after:
        # watch -i：输入不关（关了 etcdctl 就退出），跑一会儿后杀掉
        with tempfile.TemporaryFile("w+") as f:
            p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=f, stderr=subprocess.STDOUT, text=True)
            p.stdin.write(stdin)
            p.stdin.flush()
            try:
                rc = p.wait(timeout=kill_after)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
                rc = "killed"
            p.stdin.close()
            f.seek(0)
            return f.read(), rc
    try:
        p = subprocess.run(cmd, input=stdin, capture_output=True, text=True,
                           timeout=kill_after or timeout)
        out, rc = p.stdout + p.stderr, p.returncode
    except subprocess.TimeoutExpired as e:
        # watch 不会自己退出：跑一会儿后杀掉，比较到那时的输出
        dec = lambda x: x.decode() if isinstance(x, bytes) else (x or "")
        out, rc = dec(e.stdout) + dec(e.stderr), "killed"
    return out, rc


def norm(out, ep):
    lines = []
    for line in out.splitlines():
        if line.startswith('{"level":'):  # clientv3 的日志
            continue
        line = re.sub(r'"(cluster_id|member_id|raft_term)":\d+,?', "", line)
        line = re.sub(r'^"(ClusterID|MemberID|RaftTerm)" : \d+$', r'"\1" : N', line)
        line = re.sub(r",}", "}", line)
        line = re.sub(r"took (= )?[0-9.]+[µnm]?s", "took T", line)
        line = line.replace(ep, "EP")
        line = re.sub(r"lease [0-9a-f]{16}", "lease L", line)
        line = re.sub(r"^[0-9a-f]{16}$", "L", line)
        line = re.sub(r"\(\d+s\)", "(Ns)", line)
        lines.append(line)
    return "\n".join(lines)


state = {A: {}, B: {}}


def lease_of(out):
    m = re.search(r"lease ([0-9a-f]{16}) granted", out)
    return m.group(1) if m else "0"


steps = [
    ("put", ["put", "e/1", "one"]),
    ("put", ["put", "e/2", "two"]),
    ("put --prev-kv", ["put", "e/3", "three", "--prev-kv"]),
    ("put over an existing key, --prev-kv", ["put", "e/1", "uno", "--prev-kv"]),
    ("put -w json", ["put", "e/4", "four", "-w", "json"]),
    ("get", ["get", "e/1"]),
    ("get -w json", ["get", "e/1", "-w", "json"]),
    ("get --prefix", ["get", "e/", "--prefix"]),
    ("get --prefix --keys-only", ["get", "e/", "--prefix", "--keys-only"]),
    ("get --prefix --limit 2", ["get", "e/", "--prefix", "--limit", "2"]),
    ("get --prefix --limit 2 -w json", ["get", "e/", "--prefix", "--limit", "2", "-w", "json"]),
    ("get --prefix --count-only -w fields", ["get", "e/", "--prefix", "--count-only", "-w", "fields"]),
    ("get -w fields", ["get", "e/1", "-w", "fields"]),
    ("get --print-value-only", ["get", "e/", "--prefix", "--print-value-only"]),
    ("get --sort-by=VALUE", ["get", "e/", "--prefix", "--sort-by=VALUE"]),
    ("get --sort-by=CREATE --order=DESCEND", ["get", "e/", "--prefix", "--sort-by=CREATE", "--order=DESCEND"]),
    ("get --sort-by=VERSION --order=DESCEND --limit 1", ["get", "e/", "--prefix", "--sort-by=VERSION", "--order=DESCEND", "--limit", "1"]),
    ("get --sort-by=MODIFY --order=DESCEND --keys-only", ["get", "e/", "--prefix", "--sort-by=MODIFY", "--order=DESCEND", "--keys-only"]),
    ("get --min-mod-rev / --max-create-rev", ["get", "e/", "--prefix", "--min-mod-rev", "{rev1}", "--max-create-rev", "{rev3}"]),
    ("get --from-key", ["get", "e/2", "--from-key", "--keys-only"]),
    ("get an old revision", ["get", "e/1", "--rev", "{rev1}"]),
    ("get a future revision", ["get", "e/1", "--rev", "99999"]),
    ("get --consistency=s", ["get", "e/2", "--consistency=s"]),
    ("get a missing key", ["get", "e/nope"]),
    ("txn -i: success branch", ["txn", "-i"], 'value("e/2") = "two"\nmod("e/1") > "0"\n\nput e/5 five\nget e/2\n\nget e/1\n\n'),
    ("txn -i: failure branch", ["txn", "-i"], 'version("e/3") = "9"\n\ndel e/3\n\nput e/6 six\nget e/6\n\n'),
    ("txn -i -w json", ["txn", "-i", "-w", "json"], 'create("e/nope") = "0"\n\nput e/7 seven\ndel e/6\n\n\n'),
    ("txn -i: sorted and filtered gets inside a txn", ["txn", "-i"],
     'mod("e/1") > "0"\n\nput e/8 eight\nget e/ --prefix --sort-by=VALUE --order=DESCEND --limit 3\nget e/ --prefix --min-mod-rev {rev3} --sort-by=CREATE --keys-only\n\n\n'),
    ("read-only txn -i -w json: sorted get", ["txn", "-i", "-w", "json"],
     '\nget e/ --prefix --sort-by=MODIFY --order=DESCEND --limit 2\n\n\n'),
    ("endpoint hashkv (etcd's algorithm)", ["endpoint", "hashkv", "-w", "json"]),
    ("endpoint hashkv --rev", ["endpoint", "hashkv", "--rev", "{rev3}", "-w", "json"]),
    ("del", ["del", "e/7"]),
    ("del a missing key", ["del", "e/nope"]),
    ("del --prefix --prev-kv", ["del", "e/5", "e/6", "--prev-kv"]),
    ("watch --rev (history, then killed)", ["watch", "e/", "--prefix", "--rev", "{rev1}"], None, 2),
    ("watch --rev --prev-kv -w json", ["watch", "e/1", "--rev", "{rev1}", "--prev-kv", "-w", "json"], None, 2),
    ("watch -i: two watches on one stream", ["watch", "-i"], "watch e/2\nwatch e/4 --rev {rev1}\n", 2),
    ("lease grant", ["lease", "grant", "60"]),
    ("put --lease", ["put", "e/leased", "v", "--lease={lease}"]),
    ("lease timetolive --keys", ["lease", "timetolive", "{lease}", "--keys"]),
    ("lease keep-alive --once", ["lease", "keep-alive", "--once", "{lease}"]),
    ("lease list", ["lease", "list"]),
    ("lease revoke", ["lease", "revoke", "{lease}"]),
    ("the leased key is gone", ["get", "e/leased"]),
    ("lease timetolive of a revoked lease", ["lease", "timetolive", "{lease}"]),
    ("lease revoke a missing lease", ["lease", "revoke", "1234"]),
    ("lease keep-alive --once a missing lease", ["lease", "keep-alive", "--once", "1234"]),
    ("put on a missing lease", ["put", "e/x", "v", "--lease=1234"]),
    ("compaction", ["compaction", "{rev3}"]),
    ("compaction again (already compacted)", ["compaction", "{rev1}"]),
    ("get a compacted revision", ["get", "e/1", "--rev", "{rev1}"]),
    # 之后写过带租约的键，租约编号两边不一样，所以在压缩点上比
    ("endpoint hashkv at the compaction revision", ["endpoint", "hashkv", "--rev", "{rev3}", "-w", "json"]),
    ("endpoint hashkv at a compacted revision", ["endpoint", "hashkv", "--rev", "{rev1}"]),
    ("watch from a compacted revision", ["watch", "e/", "--prefix", "--rev", "{rev1}"], None, 3),
    ("endpoint health", ["endpoint", "health"]),
    ("alarm list", ["alarm", "list"]),
    ("auth status", ["auth", "status"]),
    ("final get", ["get", "e/", "--prefix", "-w", "json"]),
]

bad = 0
for step in steps:
    name, args = step[0], step[1]
    stdin = step[2] if len(step) > 2 else None
    kill = step[3] if len(step) > 3 else None
    res = []
    for ep in (A, B):
        st = state[ep]
        fill = lambda s: s.format(**st) if isinstance(s, str) else s
        out, rc = run(ep, [fill(a) for a in args], fill(stdin), kill_after=kill)
        if name == "lease grant":
            st["lease"] = lease_of(out)
        res.append((rc, norm(out, ep)))
        # 记下修订号：第一次 put 的修订号是 rev1，第三次是 rev3
        if args[:2] == ["put", "e/1"] and "rev1" not in st:
            o, _ = run(ep, ["get", "e/1", "-w", "json"])
            st["rev1"] = json.loads(o.splitlines()[-1])["header"]["revision"]
        if args[:2] == ["put", "e/3"]:
            o, _ = run(ep, ["get", "e/3", "-w", "json"])
            st["rev3"] = json.loads(o.splitlines()[-1])["header"]["revision"]
    if res[0] == res[1]:
        print(f"  SAME {name}")
        if os.environ.get("VERBOSE"):
            print("    " + res[0][1].replace("\n", "\n    "))
    else:
        bad += 1
        print(f"  DIFF {name}\n    A (rc {res[0][0]}):\n{res[0][1]}\n    B (rc {res[1][0]}):\n{res[1][1]}")
print(f"{len(steps) - bad}/{len(steps)} etcdctl outputs identical")
sys.exit(1 if bad else 0)
