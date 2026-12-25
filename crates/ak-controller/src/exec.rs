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
const MAX_STDIN: usize = 64 * 1024;

/// `/api/v1/namespaces/{ns}/pods/{name}/exec` → (ns, name)
pub fn parse(path: &str) -> Option<(String, String)> {
    let p = path.trim_end_matches('/');
    let rest = p.strip_prefix("/api/v1/namespaces/")?;
    let segs: Vec<&str> = rest.split('/').collect();
    match segs.as_slice() {
        [ns, "pods", name, "exec"] => Some((ns.to_string(), name.to_string())),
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
fn read_frame<S: Read>(s: &mut S) -> std::io::Result<(u8, Vec<u8>)> {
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
fn read_stdin<S: Read + Write>(s: &mut S) -> std::io::Result<String> {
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
    Ok(String::from_utf8_lossy(&buf).into_owned())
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
        Some(read_stdin(stream)?)
    } else {
        None
    };
    let src = command.join(" ");
    let (ok, out, why) = match start(st, ns, name, &src, stdin.as_deref()) {
        Ok(id) => {
            let r = wait(st, id);
            st.lock().unwrap().delete_pod(id);
            r
        }
        Err(e) => (false, String::new(), e),
    };
    if !out.is_empty() {
        let mut o = out;
        if !o.ends_with('\n') {
            o.push('\n');
        }
        stream.write_all(&chan(1, o.as_bytes()))?;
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
