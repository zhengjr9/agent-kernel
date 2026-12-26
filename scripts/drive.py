#!/usr/bin/env python3
"""Drive an interactive command: drive.py [--pty] CMD STEP...

STEP is `>text` (write text plus a newline; `\\r`, `\\x04` escapes are honored),
`?text` (wait up to 15 s until the output so far contains text), `~text` (the same, but only
output after the previous `?`/`~` match counts), `@SECS` (keep reading output for SECS seconds),
`#COLSxROWS` (with --pty: resize the terminal, which sends the command SIGWINCH) `.` (close stdin)
or `!` (stop the command now, exit 0).
Prints the whole output on stdout and exits with the command's exit code,
or 99 if an expectation timed out.
"""
import os, select, subprocess, sys, time

args = sys.argv[1:]
use_pty = args and args[0] == "--pty"
if use_pty:
    args = args[1:]
cmd, steps = args[0], args[1:]
if use_pty:
    import pty
    pid, fd = pty.fork()
    if pid == 0:
        os.execvp("bash", ["bash", "-c", cmd])
    rfd = wfd = fd
else:
    p = subprocess.Popen(["bash", "-c", cmd], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    rfd, wfd = p.stdout.fileno(), p.stdin.fileno()
out = b""

def pump(timeout):
    global out
    r, _, _ = select.select([rfd], [], [], timeout)
    if r:
        try:
            b = os.read(rfd, 65536)
        except OSError:
            b = b""
        if not b:
            return False
        out += b
    return True

def unescape(s):
    return s.encode().decode("unicode_escape").encode("latin-1")

code = 0
mark = 0
for st in steps:
    if st.startswith(">"):
        data = unescape(st[1:])
        if not use_pty:
            data += b"\n"
        os.write(wfd, data)
    elif st[:1] in "?~":
        want = unescape(st[1:])
        start = mark if st[0] == "~" else 0
        end = time.time() + 15
        while want not in out[start:] and time.time() < end:
            if not pump(0.2):
                break
        if want in out[start:]:
            mark = out.index(want, start) + len(want)
        else:
            code = 99
            if use_pty:
                os.kill(pid, 15)
            else:
                p.kill()
            sys.stdout.write(out.decode(errors="replace"))
            sys.stderr.write("drive.py: timed out waiting for %r\n" % want)
            sys.exit(code)
    elif st.startswith("@"):
        end = time.time() + float(st[1:])
        while time.time() < end and pump(0.05):
            pass
    elif st.startswith("#") and use_pty:
        import fcntl, struct, termios
        c, r = st[1:].split("x")
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", int(r), int(c), 0, 0))
    elif st == "!":
        if use_pty:
            os.kill(pid, 15)
        else:
            p.kill()
        sys.stdout.write(out.decode(errors="replace"))
        sys.exit(code)
    elif st == ".":
        if use_pty:
            os.write(wfd, b"\x04")
        else:
            os.close(wfd)
end = time.time() + 20
while time.time() < end and pump(0.2):
    pass
if use_pty:
    try:
        _, status = os.waitpid(pid, 0)
        rc = os.waitstatus_to_exitcode(status)
    except ChildProcessError:
        rc = 0
else:
    try:
        rc = p.wait(timeout=10)
    except subprocess.TimeoutExpired:
        p.kill(); rc = 98
sys.stdout.write(out.decode(errors="replace"))
sys.exit(code or rc)
