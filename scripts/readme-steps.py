#!/usr/bin/env python3
"""Turn the README's Quick start (through the akv section) into a bash script, command by command.

readme-steps.py README.md > steps.sh
readme-steps.py --compare README.zh-CN.md   # 只有命令本身：没有标题和行尾注释，三种语言的 README 应该一样

- ```bash blocks: every command, as written (lines ending in `\\` are joined). `git clone … && cd …` is
  skipped (the test already runs in a checkout). Commands that never end on their own
  (`kubectl get … -w`, `akctl events --follow`) run under `timeout`.
- ```yaml blocks whose first line is `# NAME.yaml`: written to that file, as a reader would save it.
- ```console blocks: a terminal session (`$ cmd` starts it, `prompt$ input` lines are typed,
  the other lines are the output to expect); passed to `console_session` in the test.
Each block starts with `step "<the heading above it>"`, and each command is wrapped in `run '<cmd>'`
so the test can log and check it.
"""
import re
import shlex
import sys

compare = sys.argv[1] == "--compare"
text = open(sys.argv[-1], encoding="utf-8").read()
# 三种语言的标题不一样：从“### 1.”之前的那个“## ”标题（快速开始）到“## AgentScript”之前
first = text.index("\n### 1.")
start = text.rindex("\n## ", 0, first) + 1
end = text.index("\n## AgentScript", first) + 1
lines = text[start:end].split("\n")


def strip_comment(c):
    # 行尾注释在不同语言的 README 里是翻译过的，比较时去掉（命令里本身没有 “ # ”）
    return re.sub(r"\s+#\s.*$", "", c, flags=re.M).rstrip() if compare else c


out = []
heading = ""
i = 0
while i < len(lines):
    ln = lines[i]
    if ln.startswith("#") and not ln.startswith("#!"):
        heading = ln.lstrip("#").strip()
    m = re.match(r"^```(\w+)", ln)
    if not m:
        i += 1
        continue
    lang = m.group(1)
    body = []
    i += 1
    while not lines[i].startswith("```"):
        body.append(lines[i])
        i += 1
    i += 1
    if not compare:
        out.append(f"step {shlex.quote(heading)}")
    if lang == "bash":
        cmd = ""
        depth = 0
        for b in body:
            if b.rstrip().endswith("\\"):
                cmd += b.rstrip()[:-1] + " "
                continue
            word = b.strip().split(" ")[0]
            if word in ("for", "while", "until", "if", "case"):
                depth += 1
            elif word in ("done", "fi", "esac"):
                depth -= 1
            cmd += b
            if depth > 0:
                cmd += "\n"  # 循环和条件：整段作为一条命令
                continue
            c = cmd.strip()
            cmd = ""
            if not c or c.startswith("#"):
                continue
            if c.startswith("git clone"):
                continue
            if re.search(r"\s-w(\s|$)|--follow", c.split("#")[0]):
                c = "timeout 8 " + c
            out.append(f"run {shlex.quote(strip_comment(c))}")
    elif lang == "yaml" and body and re.match(r"^# [\w.-]+\.ya?ml$", body[0]):
        name = body[0][2:].strip()
        out.append(f"cat > {name} <<'AK_EOF'")
        out.extend(body)
        out.append("AK_EOF")
    elif lang == "console":
        out.append("console_session <<'AK_EOF'")
        out.extend(body)
        out.append("AK_EOF")
print("\n".join(out))
