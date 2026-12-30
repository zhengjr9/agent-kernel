#!/usr/bin/env python3
"""Run the same etcdctl user / role / auth commands (and reads and writes as different users) against
two fresh clusters and compare the output: akv-auth.py ETCDCTL ENDPOINT_A ENDPOINT_B

The clusters must be fresh (no users, auth disabled). Cluster and member IDs, raft terms, lease IDs,
tokens and timings are masked; everything else, including error messages and exit codes, must be
identical. Leaves auth disabled at the end. Exits 1 if any output differs."""
import os, re, subprocess, sys, tempfile

ETCDCTL, A, B = sys.argv[1], sys.argv[2], sys.argv[3]


def run(ep, args, stdin=None, kill_after=None):
    cmd = [ETCDCTL, f"--endpoints={ep}", "--command-timeout=5s", "--dial-timeout=3s"] + args
    try:
        p = subprocess.run(cmd, input=stdin, capture_output=True, text=True, timeout=kill_after or 15)
        return p.stdout + p.stderr, p.returncode
    except subprocess.TimeoutExpired as e:
        dec = lambda x: x.decode() if isinstance(x, bytes) else (x or "")
        return dec(e.stdout) + dec(e.stderr), "killed"


def norm(out, ep):
    lines = []
    for line in out.splitlines():
        if line.startswith('{"level":'):
            continue
        line = re.sub(r'"(cluster_id|member_id|raft_term)":\d+,?', "", line)
        line = re.sub(r",}", "}", line)
        line = line.replace(ep, "EP")
        line = re.sub(r"lease [0-9a-f]{16}", "lease L", line)
        line = re.sub(r"--lease=[0-9a-f]+", "--lease=L", line)
        line = re.sub(r"took (= )?[0-9.]+[µnm]?s", "took T", line)
        # member list / status 的编号和地址
        line = re.sub(r"^[0-9a-f]{1,16}, started, [^,]*, ", "ID, started, NAME, ", line)
        line = re.sub(r"http://127\.0\.0\.1:\d+", "URL", line)
        line = re.sub(r", [0-9a-f]{1,16}, ", ", ID, ", line)
        lines.append(line)
    return "\n".join(lines)


R = ["--user", "root:rootpw"]
AL = ["--user", "alice:alicepw"]
state = {A: {}, B: {}}

steps = [
    ("auth status (fresh)", ["auth", "status"]),
    ("auth enable without a root user", ["auth", "enable"]),
    ("user add root", ["user", "add", "root:rootpw"]),
    ("user add root again", ["user", "add", "root:other"]),
    ("user add alice", ["user", "add", "alice:alicepw"]),
    ("user add bob --no-password", ["user", "add", "bob", "--no-password"]),
    ("role add reader", ["role", "add", "reader"]),
    ("role add reader again", ["role", "add", "reader"]),
    ("role grant-permission read --prefix", ["role", "grant-permission", "reader", "read", "a/", "--prefix"]),
    ("role grant-permission readwrite --prefix", ["role", "grant-permission", "reader", "readwrite", "b/", "--prefix"]),
    ("role grant-permission write one key", ["role", "grant-permission", "reader", "write", "c"]),
    ("role grant-permission a range", ["role", "grant-permission", "reader", "read", "r1", "r5"]),
    ("role grant-permission --from-key", ["role", "grant-permission", "reader", "read", "z", "--from-key"]),
    ("role grant-permission to a missing role", ["role", "grant-permission", "nope", "read", "x"]),
    ("user grant-role alice reader", ["user", "grant-role", "alice", "reader"]),
    ("user grant-role a missing role", ["user", "grant-role", "alice", "nope"]),
    ("user grant-role a missing user", ["user", "grant-role", "carol", "reader"]),
    ("role get reader", ["role", "get", "reader"]),
    ("role get reader -w json", ["role", "get", "reader", "-w", "json"]),
    ("role get root", ["role", "get", "root"]),
    ("role get a missing role", ["role", "get", "nope"]),
    ("user get alice", ["user", "get", "alice"]),
    ("user get alice --detail", ["user", "get", "alice", "--detail"]),
    ("user get a missing user", ["user", "get", "carol"]),
    ("user list", ["user", "list"]),
    ("role list", ["role", "list"]),
    # etcdctl 的 auth enable 遇到 root 没有 root 角色时自己建 root 角色、授予，再试一次
    ("auth enable (etcdctl adds the root role)", ["auth", "enable"]),
    ("auth status as root", R + ["auth", "status"]),
    ("user get root", R + ["user", "get", "root"]),
    ("auth enable again", R + ["auth", "enable"]),
    ("get without a user", ["get", "a/1"]),
    ("get with a wrong password", ["--user", "alice:wrong", "get", "a/1"]),
    ("get as a user that does not exist", ["--user", "carol:x", "get", "a/1"]),
    ("put a/1 as root", R + ["put", "a/1", "v1"]),
    ("put b/1 as root", R + ["put", "b/1", "v1"]),
    ("put d as root", R + ["put", "d", "v1"]),
    ("get a/1 as alice (read)", AL + ["get", "a/1"]),
    ("get a/ --prefix as alice", AL + ["get", "a/", "--prefix"]),
    ("put a/1 as alice (read only)", AL + ["put", "a/1", "x"]),
    ("put b/2 as alice (readwrite)", AL + ["put", "b/2", "x"]),
    ("put c as alice (write only)", AL + ["put", "c", "x"]),
    ("put c --prev-kv as alice (needs read)", AL + ["put", "c", "y", "--prev-kv"]),
    ("get c as alice (write only)", AL + ["get", "c"]),
    ("get d as alice (no permission)", AL + ["get", "d"]),
    ("get everything as alice", AL + ["get", "", "--prefix"]),
    ("get a range that is covered", AL + ["get", "r1", "r5"]),
    ("get a range that is not covered", AL + ["get", "r1", "r6"]),
    ("get --from-key in the from-key permission", AL + ["get", "zz", "--from-key"]),
    ("del b/2 as alice", AL + ["del", "b/2"]),
    ("del --prefix a/ as alice", AL + ["del", "a/", "--prefix"]),
    ("txn -i as alice: allowed", AL + ["txn", "-i"], 'value("b/1") = "v1"\n\nput b/3 x\n\nget a/1\n\n'),
    ("txn -i as alice: compare needs read", AL + ["txn", "-i"], 'value("d") = "v1"\n\nput b/3 x\n\n\n'),
    ("txn -i as alice: a request is denied", AL + ["txn", "-i"], '\nput b/4 x\nput d x\n\n\n'),
    ("watch d as alice (no permission)", AL + ["watch", "d"], None, 3),
    ("lease grant as alice", AL + ["lease", "grant", "60"]),
    ("put b/l --lease as alice", AL + ["put", "b/l", "v", "--lease={lease}"]),
    ("lease timetolive --keys as alice", AL + ["lease", "timetolive", "{lease}", "--keys"]),
    ("lease revoke as alice", AL + ["lease", "revoke", "{lease}"]),
    ("lease list as alice", AL + ["lease", "list"]),
    ("member list as alice", AL + ["member", "list"]),
    ("endpoint hashkv as alice (admin only)", AL + ["endpoint", "hashkv"]),
    ("defrag as alice (admin only)", AL + ["defrag"]),
    ("member add as alice (admin only)", AL + ["member", "add", "x", "--peer-urls=http://127.0.0.1:1"]),
    ("auth status as alice", AL + ["auth", "status"]),
    ("user get alice as alice (itself)", AL + ["user", "get", "alice"]),
    ("user get root as alice", AL + ["user", "get", "root"]),
    ("role get reader as alice (its own role)", AL + ["role", "get", "reader"]),
    ("role get root as alice", AL + ["role", "get", "root"]),
    ("user list as alice", AL + ["user", "list"]),
    ("user add as alice", AL + ["user", "add", "carol:x"]),
    ("auth disable as alice", AL + ["auth", "disable"]),
    ("bob has no password", ["--user", "bob:", "get", "b/1"]),
    ("user delete root while enabled", R + ["user", "delete", "root"]),
    ("user revoke-role root root while enabled", R + ["user", "revoke-role", "root", "root"]),
    ("role delete root while enabled", R + ["role", "delete", "root"]),
    ("role revoke-permission", R + ["role", "revoke-permission", "reader", "a/", "--prefix"]),
    ("role revoke-permission that is not granted", R + ["role", "revoke-permission", "reader", "a/", "--prefix"]),
    ("get a/1 as alice after the revoke", AL + ["get", "a/1"]),
    ("user revoke-role a role that is not granted", R + ["user", "revoke-role", "alice", "root"]),
    ("user passwd", R + ["user", "passwd", "alice", "--interactive=false"], "newpw\n"),
    ("the old password fails", AL + ["get", "b/1"]),
    ("the new password works", ["--user", "alice:newpw", "get", "b/1"]),
    ("user delete bob", R + ["user", "delete", "bob"]),
    ("user delete bob again", R + ["user", "delete", "bob"]),
    ("role delete reader", R + ["role", "delete", "reader"]),
    ("user get alice after the role was deleted", R + ["user", "get", "alice"]),
    ("auth status before disabling", R + ["auth", "status"]),
    ("auth disable", R + ["auth", "disable"]),
    ("auth status", ["auth", "status"]),
    ("get without a user again", ["get", "b/1"]),
]


def lease_of(out):
    m = re.search(r"lease ([0-9a-f]{16}) granted", out)
    return m.group(1) if m else "0"


bad = 0
for step in steps:
    name, args = step[0], step[1]
    stdin = step[2] if len(step) > 2 else None
    kill = step[3] if len(step) > 3 else None
    res = []
    for ep in (A, B):
        st = state[ep]
        out, rc = run(ep, [a.format(**st) for a in args], stdin, kill)
        if name.startswith("lease grant"):
            st["lease"] = lease_of(out)
        res.append((rc, norm(out, ep)))
    if res[0] == res[1]:
        print(f"  SAME {name}")
        if os.environ.get("VERBOSE"):
            print("    " + res[0][1].replace("\n", "\n    "))
    else:
        bad += 1
        print(f"  DIFF {name}\n    A (rc {res[0][0]}):\n{res[0][1]}\n    B (rc {res[1][0]}):\n{res[1][1]}")
print(f"{len(steps) - bad}/{len(steps)} etcdctl outputs identical")
sys.exit(1 if bad else 0)
