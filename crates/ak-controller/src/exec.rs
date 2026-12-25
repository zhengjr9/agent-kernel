//! `kubectl exec`：WebSocket 子协议 `v5.channel.k8s.io` / `v4.channel.k8s.io`。
//!
//! Pod 是一段 AgentScript，不是容器里的进程，所以 exec 的命令也是一段 AgentScript：
//! 控制面在目标 Pod 所在的节点上起一个短命的伴随 Pod（同一个 ServiceAccount、环境变量、
//! 能力和卷），跑完把输出放到 stdout 通道（1），失败原因放到 stderr 通道（2），
//! 最后在状态通道（3）报告成功或 `NonZeroExitCode`，然后删掉伴随 Pod。
//! `-i` 时先读完客户端的 stdin（通道 0，v5 的关闭流消息为止），作为环境变量 `STDIN` 给命令。
//!
//! 和 Kubernetes 不一样的地方：命令不在原 Pod 的进程里跑（看不到它内存里的变量），
//! emptyDir 卷不共享（每个 Pod 一份），没有 TTY（`-t` 会被忽略）。
use crate::api::Req;
use crate::json::Obj;
use crate::state::Phase;
use crate::Shared;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// 命令最长跑多久
const EXEC_TIMEOUT: Duration = Duration::from_secs(300);
/// stdin 最多读多少
const MAX_STDIN: usize = 4 << 20;

/// `/api/v1/namespaces/{ns}/pods/{name}/exec` → (ns, name)
pub fn parse(path: &str) -> Option<(String, String)> {
    parse_sub(path, "exec")
}

/// `/api/v1/namespaces/{ns}/pods/{name}/attach` → (ns, name)
pub fn parse_attach(path: &str) -> Option<(String, String)> {
    parse_sub(path, "attach")
}

fn parse_sub(path: &str, sub: &str) -> Option<(String, String)> {
    let p = path.trim_end_matches('/');
    let rest = p.strip_prefix("/api/v1/namespaces/")?;
    let segs: Vec<&str> = rest.split('/').collect();
    match segs.as_slice() {
        [ns, "pods", name, s] if *s == sub => Some((ns.to_string(), name.to_string())),
        _ => None,
    }
}

/// 查询串里重复出现的参数（`command=a&command=b`）。
fn query_all(target: &str, key: &str) -> Vec<String> {
    let Some((_, q)) = target.split_once('?') else {
        return Vec::new();
    };
    q.split('&')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (k == key).then(|| url_decode(v))
        })
        .collect()
}

fn url_decode(s: &str) -> String {
    crate::api::url_decode(s)
}

pub fn accept_key(key: &str) -> String {
    let d = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{key}{GUID}").as_bytes(),
    );
    crate::json::b64_encode(d.as_ref())
}

/// 服务端发出的帧不加掩码。
pub fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = vec![0x80 | opcode];
    let n = payload.len();
    if n < 126 {
        f.push(n as u8);
    } else if n <= 0xffff {
        f.push(126);
        f.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        f.push(127);
        f.extend_from_slice(&(n as u64).to_be_bytes());
    }
    f.extend_from_slice(payload);
    f
}

fn chan(c: u8, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(data.len() + 1);
    p.push(c);
    p.extend_from_slice(data);
    frame(2, &p)
}

/// 读一个客户端帧（客户端的帧都带掩码）：(opcode, payload)。
pub(crate) fn read_frame<S: Read>(s: &mut S) -> std::io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 2];
    s.read_exact(&mut h)?;
    let op = h[0] & 0x0f;
    let masked = h[1] & 0x80 != 0;
    let mut n = (h[1] & 0x7f) as u64;
    if n == 126 {
        let mut b = [0u8; 2];
        s.read_exact(&mut b)?;
        n = u16::from_be_bytes(b) as u64;
    } else if n == 127 {
        let mut b = [0u8; 8];
        s.read_exact(&mut b)?;
        n = u64::from_be_bytes(b);
    }
    if n > (MAX_STDIN as u64) * 2 {
        return Err(std::io::Error::other("websocket frame too large"));
    }
    let mut mask = [0u8; 4];
    if masked {
        s.read_exact(&mut mask)?;
    }
    let mut p = vec![0u8; n as usize];
    s.read_exact(&mut p)?;
    if masked {
        for (i, b) in p.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok((op, p))
}

/// 读 stdin：通道 0 的数据，直到 v5 的关闭流消息（通道 255，内容 0）或客户端关闭连接。
#[cfg(test)]
fn read_stdin<S: Read + Write>(s: &mut S) -> std::io::Result<String> {
    read_stdin_bytes(s).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn read_stdin_bytes<S: Read + Write>(s: &mut S) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        let (op, p) = read_frame(s)?;
        match op {
            8 => break,
            9 => {
                s.write_all(&frame(10, &p))?;
            }
            1 | 2 => match p.split_first() {
                Some((0, data)) => {
                    buf.extend_from_slice(data);
                    if buf.len() > MAX_STDIN {
                        return Err(std::io::Error::other("stdin too large"));
                    }
                }
                Some((255, rest)) if rest.first() == Some(&0) => break,
                _ => {}
            },
            _ => {}
        }
    }
    Ok(buf)
}

fn status_ok() -> String {
    r#"{"metadata":{},"status":"Success"}"#.to_string()
}

fn status_fail(msg: &str) -> String {
    Obj::new()
        .raw("metadata", "{}")
        .s("status", "Failure")
        .s("message", msg)
        .s("reason", "NonZeroExitCode")
        .raw(
            "details",
            r#"{"causes":[{"reason":"ExitCode","message":"1"}]}"#,
        )
        .finish()
}

/// 握手之前的检查：返回 Err 时直接回 HTTP 错误。
fn prepare(
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> Result<(String, Vec<String>), crate::api::Resp> {
    use crate::k8s_api::status_err;
    let upgrade = req
        .header("upgrade")
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    if !upgrade || req.header("sec-websocket-key").is_none() {
        return Err(status_err(
            400,
            "BadRequest",
            "Upgrade request required (exec only supports WebSocket: v5.channel.k8s.io / v4.channel.k8s.io)",
        ));
    }
    let offered: Vec<String> = req
        .headers_all("sec-websocket-protocol")
        .iter()
        .flat_map(|v| v.split(','))
        .map(|p| p.trim().to_string())
        .collect();
    let proto = ["v5.channel.k8s.io", "v4.channel.k8s.io"]
        .into_iter()
        .find(|p| offered.iter().any(|o| o == p))
        .ok_or_else(|| {
            status_err(
                400,
                "BadRequest",
                "unsupported websocket subprotocol (want v5.channel.k8s.io or v4.channel.k8s.io)",
            )
        })?;
    let command = query_all(&req.target, "command");
    if command.is_empty() {
        return Err(status_err(
            400,
            "BadRequest",
            "you must specify at least 1 command",
        ));
    }
    let s = st.lock().unwrap();
    let t = s
        .find_pod(ns, name)
        .and_then(|id| s.tasks.get(&id))
        .ok_or_else(|| status_err(404, "NotFound", &format!("pods \"{name}\" not found")))?;
    if t.phase != Phase::Running {
        return Err(status_err(
            400,
            "BadRequest",
            &format!(
                "cannot exec into a container in a {} pod; current phase is {:?}",
                if matches!(t.phase, Phase::Succeeded | Phase::Failed) {
                    "completed"
                } else {
                    "pending"
                },
                t.phase
            ),
        ));
    }
    Ok((proto.to_string(), command))
}

/// 在目标 Pod 的节点上起伴随 Pod。
fn start(st: &Shared, ns: &str, name: &str, src: &str, stdin: Option<&str>) -> Result<u64, String> {
    let mut s = st.lock().unwrap();
    let id = s.find_pod(ns, name).ok_or("pod is gone")?;
    let t = s.tasks.get(&id).ok_or("pod is gone")?;
    let node = t.node.clone().ok_or("pod has no node")?;
    let mut spec = t.spec.clone();
    spec.src = src.to_string();
    spec.ports.clear();
    spec.node = Some(node);
    if let Some(input) = stdin {
        spec.env.push(crate::state::EnvVar::Value {
            name: "STDIN".into(),
            value: input.into(),
        });
    }
    let mut n = 0;
    let exec_name = loop {
        n += 1;
        let c = format!("{name}-exec-{n}");
        if s.find_pod(ns, &c).is_none() {
            break c;
        }
    };
    let meta = crate::state::Meta {
        name: exec_name,
        namespace: ns.into(),
        labels: vec![("ak.agent/exec-of".into(), name.into())],
        owner: Some(("Pod".into(), name.into())),
    };
    let eid = s
        .create_pod(meta, spec)
        .map_err(|e| e.trim_start_matches("FORBIDDEN:").to_string())?;
    let who = s.tasks[&id].node.clone().unwrap_or_default();
    s.event(
        &who,
        &format!("task:{id}"),
        "pod.exec",
        &format!("{ns}/{name}: exec as pod task {eid}"),
    );
    Ok(eid)
}

/// 等伴随 Pod 结束：(成功, 输出, 原因)。
fn wait(st: &Shared, id: u64) -> (bool, String, String) {
    let deadline = Instant::now() + EXEC_TIMEOUT;
    loop {
        {
            let s = st.lock().unwrap();
            match s.tasks.get(&id) {
                None => return (false, String::new(), "exec pod was deleted".into()),
                Some(t) if t.phase == Phase::Succeeded => {
                    return (true, t.output.clone(), String::new())
                }
                Some(t) if t.phase == Phase::Failed => {
                    return (false, t.output.clone(), t.reason.clone())
                }
                _ => {}
            }
        }
        if Instant::now() > deadline {
            return (false, String::new(), "exec timed out".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn serve<S: Read + Write>(
    stream: &mut S,
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> std::io::Result<()> {
    let (proto, command) = match prepare(req, st, ns, name) {
        Ok(x) => x,
        Err(r) => return crate::api::write_resp(stream, &r),
    };
    let key = req.header("sec-websocket-key").unwrap_or("").to_string();
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\nSec-WebSocket-Protocol: {proto}\r\n\r\n",
        accept_key(&key)
    )?;
    stream.flush()?;
    let want_stdin = req
        .query
        .get("stdin")
        .is_some_and(|v| v == "true" || v == "1");
    let stdin = if want_stdin {
        Some(read_stdin_bytes(stream)?)
    } else {
        None
    };
    let (ok, out, why) = if command.first().map(String::as_str) == Some("tar") {
        // kubectl cp：在 Pod 的卷上打包 / 解包
        match tar_cmd(st, ns, name, &command, stdin.as_deref()) {
            Ok(out) => (true, out, String::new()),
            Err(e) => (false, Vec::new(), e),
        }
    } else {
        let src = command.join(" ");
        let input = stdin.map(|b| String::from_utf8_lossy(&b).into_owned());
        let (ok, out, why) = match start(st, ns, name, &src, input.as_deref()) {
            Ok(id) => {
                let r = wait(st, id);
                st.lock().unwrap().delete_pod(id);
                r
            }
            Err(e) => (false, String::new(), e),
        };
        let mut o = out.into_bytes();
        if !o.is_empty() && !o.ends_with(b"\n") {
            o.push(b'\n');
        }
        (ok, o, why)
    };
    for chunk in out.chunks(32 * 1024) {
        stream.write_all(&chan(1, chunk))?;
    }
    if !ok {
        stream.write_all(&chan(2, format!("{why}\n").as_bytes()))?;
    }
    let status = if ok { status_ok() } else { status_fail(&why) };
    stream.write_all(&chan(3, status.as_bytes()))?;
    stream.write_all(&frame(8, &1000u16.to_be_bytes()))?;
    stream.flush()?;
    // 等客户端回关闭帧（最多读几个帧），然后断开
    for _ in 0..4 {
        match read_frame(stream) {
            Ok((8, _)) | Err(_) => break,
            _ => {}
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ kubectl attach

/// `kubectl attach`：同样的 WebSocket 子协议。Agent Pod 的输出是跑完时由节点一次交回的，
/// 所以 attach 等到 Pod 结束，把它的输出发到 stdout 通道，再在状态通道报告退出情况；
/// 服务型 Pod 不会结束，连接一直保持到客户端断开（每 15 秒发一次 ping 来发现断开）。
/// Pod 没有 stdin（`-i` 时客户端发来的数据被丢掉），没有 TTY。
pub fn serve_attach<S: Read + Write>(
    stream: &mut S,
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> std::io::Result<()> {
    use crate::k8s_api::status_err;
    let upgrade = req
        .header("upgrade")
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    let offered: Vec<String> = req
        .headers_all("sec-websocket-protocol")
        .iter()
        .flat_map(|v| v.split(','))
        .map(|p| p.trim().to_string())
        .collect();
    let proto = ["v5.channel.k8s.io", "v4.channel.k8s.io"]
        .into_iter()
        .find(|p| offered.iter().any(|o| o == p));
    let Some(proto) = proto.filter(|_| upgrade && req.header("sec-websocket-key").is_some()) else {
        return crate::api::write_resp(
            stream,
            &status_err(
                400,
                "BadRequest",
                "Upgrade request required (attach only supports WebSocket: v5.channel.k8s.io / v4.channel.k8s.io)",
            ),
        );
    };
    {
        let s = st.lock().unwrap();
        let t = s.find_pod(ns, name).and_then(|id| s.tasks.get(&id));
        let err = match t {
            None => Some(status_err(
                404,
                "NotFound",
                &format!("pods \"{name}\" not found"),
            )),
            Some(t) if t.phase.finished() => Some(status_err(
                400,
                "BadRequest",
                &format!(
                    "cannot attach a container in a completed pod; current phase is {:?}",
                    t.phase
                ),
            )),
            _ => None,
        };
        if let Some(e) = err {
            drop(s);
            return crate::api::write_resp(stream, &e);
        }
    }
    let key = req.header("sec-websocket-key").unwrap_or("").to_string();
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\nSec-WebSocket-Protocol: {proto}\r\n\r\n",
        accept_key(&key)
    )?;
    stream.flush()?;
    let mut last_ping = Instant::now();
    let (ok, out, why) = loop {
        {
            let s = st.lock().unwrap();
            let Some(t) = s.find_pod(ns, name).and_then(|id| s.tasks.get(&id)) else {
                break (false, String::new(), "pod was deleted".to_string());
            };
            if t.phase.finished() {
                break (
                    t.phase == Phase::Succeeded,
                    t.output.clone(),
                    if t.reason.is_empty() {
                        "task error".to_string()
                    } else {
                        t.reason.clone()
                    },
                );
            }
        }
        if last_ping.elapsed() > Duration::from_secs(15) {
            stream.write_all(&frame(9, b""))?;
            stream.flush()?;
            last_ping = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let mut o = out.into_bytes();
    if !o.is_empty() && !o.ends_with(b"\n") {
        o.push(b'\n');
    }
    for chunk in o.chunks(32 * 1024) {
        stream.write_all(&chan(1, chunk))?;
    }
    if !ok {
        stream.write_all(&chan(2, format!("{why}\n").as_bytes()))?;
    }
    let status = if ok { status_ok() } else { status_fail(&why) };
    stream.write_all(&chan(3, status.as_bytes()))?;
    stream.write_all(&frame(8, &1000u16.to_be_bytes()))?;
    stream.flush()?;
    for _ in 0..4 {
        match read_frame(stream) {
            Ok((8, _)) | Err(_) => break,
            _ => {}
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ kubectl cp（tar）

/// `tar cf - 路径…`（kubectl cp 从 Pod 往外拷）和 `tar xmf - -C 目录`（往 Pod 里拷）。
/// 文件在 Pod 的卷上（ConfigMap / Secret / emptyDir / PVC，经控制面的文件工具），
/// 节点本地的卷（hostPath、local PV）不在控制面上，拷不了。
fn tar_cmd(
    st: &Shared,
    ns: &str,
    name: &str,
    cmd: &[String],
    stdin: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mut create = false;
    let mut extract = false;
    let mut dir: Option<String> = None;
    let mut paths = Vec::new();
    let mut it = cmd.iter().skip(1).peekable();
    let mut first = true;
    while let Some(a) = it.next() {
        if a == "-C" {
            dir = it.next().cloned();
        } else if a.starts_with("--") {
            // --no-same-permissions、--no-same-owner 之类：忽略
        } else if a.starts_with('-') && a.len() > 1
            || first && !a.starts_with('/') && a.chars().all(|c| "cxvmfzop".contains(c))
        {
            create |= a.contains('c');
            extract |= a.contains('x');
        } else if a != "-" {
            paths.push(a.clone());
        }
        first = false;
    }
    let mut s = st.lock().unwrap();
    let task = s.find_pod(ns, name).ok_or("pod is gone")?;
    if create {
        let mut out = Vec::new();
        for p in &paths {
            let mut files = Vec::new();
            walk(&mut s, task, p, &mut files)?;
            for (path, data) in files {
                tar_entry(&mut out, path.trim_start_matches('/'), data.as_bytes())?;
            }
        }
        out.extend_from_slice(&[0u8; 1024]);
        Ok(out)
    } else if extract {
        let dir = dir.unwrap_or_else(|| "/".into());
        let data =
            stdin.ok_or("tar: no input (use kubectl cp, which sends the archive on stdin)")?;
        let mut n = 0;
        for (path, body) in untar(data)? {
            let full = format!(
                "{}/{}",
                dir.trim_end_matches('/'),
                path.trim_start_matches("./")
            );
            let text = String::from_utf8(body)
                .map_err(|_| format!("{path}: only text files can be copied into a pod"))?;
            crate::storage::file_op(&mut s, task, "write", &full, &text)?;
            n += 1;
        }
        let _ = n;
        Ok(Vec::new())
    } else {
        Err("tar: only `tar cf -` and `tar xf -` (what kubectl cp runs) are supported".into())
    }
}

/// 递归列出路径下的文件：(完整路径, 内容)
fn walk(
    s: &mut crate::state::State,
    task: u64,
    path: &str,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    match crate::storage::file_op(s, task, "list", path, "") {
        Ok(list) => {
            for n in list.lines().filter(|l| !l.is_empty()) {
                let child = format!("{}/{}", path.trim_end_matches('/'), n.trim_end_matches('/'));
                walk(s, task, &child, out)?;
            }
            Ok(())
        }
        Err(e) if e.contains("not a directory") => {
            let data = crate::storage::file_op(s, task, "read", path, "")?;
            out.push((path.to_string(), data));
            Ok(())
        }
        Err(e) => Err(format!("tar: {e}")),
    }
}

fn octal(field: &mut [u8], v: u64) {
    let s = format!("{:0width$o}\0", v, width = field.len() - 1);
    field.copy_from_slice(s.as_bytes());
}

/// 一个 ustar 文件项
fn tar_entry(out: &mut Vec<u8>, name: &str, data: &[u8]) -> Result<(), String> {
    let mut h = [0u8; 512];
    let (prefix, base) = if name.len() <= 100 {
        ("", name)
    } else {
        let cut = name[..name.len().min(155)]
            .rfind('/')
            .ok_or("tar: path too long")?;
        (&name[..cut], &name[cut + 1..])
    };
    if base.len() > 100 || prefix.len() > 155 {
        return Err(format!("tar: path too long: {name}"));
    }
    h[..base.len()].copy_from_slice(base.as_bytes());
    octal(&mut h[100..108], 0o644);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], data.len() as u64);
    octal(&mut h[136..148], crate::state::unix_now());
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    h[148..156].fill(b' ');
    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    let c = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(c.as_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(data);
    let pad = (512 - data.len() % 512) % 512;
    out.extend(std::iter::repeat_n(0u8, pad));
    Ok(())
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// 读 tar：普通文件的 (路径, 内容)
fn untar(mut b: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut out = Vec::new();
    let mut long_name: Option<String> = None;
    while b.len() >= 512 {
        let h = &b[..512];
        if h.iter().all(|&c| c == 0) {
            break;
        }
        let size = u64::from_str_radix(cstr(&h[124..136]).trim(), 8).map_err(|_| "tar: bad size")?
            as usize;
        let kind = h[156];
        let mut name = cstr(&h[..100]);
        let prefix = cstr(&h[345..500]);
        if &h[257..262] == b"ustar" && !prefix.is_empty() {
            name = format!("{prefix}/{name}");
        }
        let body_end = 512 + size;
        let padded = 512 + size.div_ceil(512) * 512;
        let body = b.get(512..body_end).ok_or("tar: truncated archive")?;
        match kind {
            b'L' => long_name = Some(cstr(body)),
            b'0' | 0 => {
                let n = long_name.take().unwrap_or(name);
                out.push((n, body.to_vec()));
            }
            _ => {
                long_name = None;
            }
        }
        b = b.get(padded..).unwrap_or(&[]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_and_frames() {
        // RFC 6455 的例子
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        assert_eq!(frame(2, b"hi"), vec![0x82, 2, b'h', b'i']);
        let big = frame(2, &vec![0u8; 300]);
        assert_eq!(&big[..4], &[0x82, 126, 1, 44]);
        assert_eq!(
            parse("/api/v1/namespaces/a/pods/p/exec"),
            Some(("a".into(), "p".into()))
        );
        assert_eq!(parse("/api/v1/namespaces/a/pods/p/log"), None);
        assert_eq!(
            query_all("/x?command=1%20emit&stdout=true&command=b+c", "command"),
            vec!["1 emit", "b c"]
        );
    }

    #[test]
    fn tar_round_trip() {
        let mut t = Vec::new();
        tar_entry(&mut t, "data/a.txt", b"hello").unwrap();
        let long = format!("{}/b.txt", "d".repeat(120));
        tar_entry(&mut t, &long, b"world").unwrap();
        t.extend_from_slice(&[0u8; 1024]);
        let files = untar(&t).unwrap();
        assert_eq!(files[0], ("data/a.txt".into(), b"hello".to_vec()));
        assert_eq!(files[1].0, long);
        assert_eq!(t.len() % 512, 0);
    }

    #[test]
    fn reads_masked_stdin() {
        let mask = [1u8, 2, 3, 4];
        let mut wire = Vec::new();
        for payload in [vec![0u8, b'h', b'i'], vec![255u8, 0]] {
            wire.push(0x82);
            wire.push(0x80 | payload.len() as u8);
            wire.extend_from_slice(&mask);
            wire.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        }
        struct Rw(std::io::Cursor<Vec<u8>>, Vec<u8>);
        impl Read for Rw {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(b)
            }
        }
        impl Write for Rw {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.1.extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut rw = Rw(std::io::Cursor::new(wire), Vec::new());
        assert_eq!(read_stdin(&mut rw).unwrap(), "hi");
    }
}
