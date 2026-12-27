//! CSI 的单元测试：纯函数，和一个进程内的假驱动（最小的 gRPC 服务端，回答的 HPACK 用 ak-kv 的编码器，
//! 带动态表）上的建卷、扩容、快照、从快照恢复、删卷和出错的事件。
use super::*;
use crate::api::{Req, Resp};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

#[test]
fn sources_modes_and_paths() {
    let j = Json::parse(
        r#"{"driver":"d.example.com","volumeHandle":"v1","fsType":"xfs","volumeAttributes":{"a":"b"},"readOnly":true}"#,
    )
    .unwrap();
    let c = CsiSource::parse(&j).unwrap();
    assert_eq!(c.handle, "v1");
    assert!(c.read_only);
    assert_eq!(CsiSource::parse(&Json::parse(&c.json()).unwrap()), Some(c));
    assert!(CsiSource::parse(&Json::parse(r#"{"volumeHandle":"x"}"#).unwrap()).is_none());
    // dataSourceRef 优先于 dataSource
    let spec = Json::parse(r#"{"dataSource":{"kind":"PersistentVolumeClaim","name":"a"},"dataSourceRef":{"apiGroup":"snapshot.storage.k8s.io","kind":"VolumeSnapshot","name":"s"}}"#).unwrap();
    let d = DataSource::parse(&spec).unwrap();
    assert_eq!(
        (d.group.as_str(), d.kind.as_str(), d.name.as_str()),
        ("snapshot.storage.k8s.io", "VolumeSnapshot", "s")
    );
    assert_eq!(
        DataSource::parse(&Json::parse(r#"{"dataSource":null}"#).unwrap()),
        None
    );
    // 访问模式
    let m = |v: &[&str]| access_mode(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(m(&["ReadWriteOnce"]), 1);
    assert_eq!(m(&["ReadOnlyMany"]), 3);
    assert_eq!(m(&["ReadWriteMany", "ReadOnlyMany"]), 5);
    // 给 sidecar 的参数不传给驱动
    let p = driver_params(&[
        ("csi.storage.k8s.io/fstype".into(), "ext4".into()),
        ("type".into(), "fast".into()),
    ]);
    assert_eq!(p, vec![("type".to_string(), "fast".to_string())]);
    // kubelet 一样的目录结构；名字里的奇怪字符换掉，不能跳出目录
    let t = target_path("n/../x", "uid-1", "pv-1");
    assert!(
        t.ends_with("nodes/n~..~x/pods/uid-1/volumes/kubernetes.io~csi/pv-1/mount"),
        "{t:?}"
    );
    let sp = staging_path("n", "d.example.com", "vol");
    assert!(sp
        .to_string_lossy()
        .contains("/plugins/kubernetes.io/csi/d.example.com/"));
    assert_eq!(va_name("d", "n", "p"), va_name("d", "n", "p"));
    assert_ne!(va_name("d", "n", "p"), va_name("d", "m", "p"));
    assert!(add_flag_driver("x").is_err() && add_flag_driver("x=ftp://y").is_err());
}

#[test]
fn backoff_doubles_up_to_fifteen_seconds() {
    let k = "test-backoff-key";
    assert!(due(k));
    failed(k);
    assert!(!due(k));
    for _ in 0..10 {
        failed(k);
    }
    let left = rt(|r| r.retry[k].0.saturating_duration_since(Instant::now()));
    assert!(
        left <= Duration::from_secs(15) && left > Duration::from_secs(10),
        "{left:?}"
    );
    succeeded(k);
    assert!(due(k));
}

// ------------------------------------------------------------------ 进程内的假驱动

type Calls = Arc<Mutex<Vec<(String, Vec<u8>)>>>;
type Answer = dyn Fn(&str, &[u8]) -> Result<Vec<u8>, (u32, String)> + Send + Sync;

fn frame(out: &mut Vec<u8>, kind: u8, flags: u8, sid: u32, p: &[u8]) {
    let n = p.len();
    out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8, kind, flags]);
    out.extend_from_slice(&sid.to_be_bytes());
    out.extend_from_slice(p);
}

/// 一条连接上的一次调用：读到请求的 END_STREAM，回 HEADERS + DATA + 尾部
fn serve_one(mut s: std::net::TcpStream, name: &str, calls: &Calls, answer: &Answer) {
    let mut pre = [0u8; 24];
    if s.read_exact(&mut pre).is_err() {
        return;
    }
    let mut dec = ak_kv::hpack::Decoder::new(4096);
    let mut path = String::new();
    let mut data = Vec::new();
    loop {
        let mut h = [0u8; 9];
        if s.read_exact(&mut h).is_err() {
            return;
        }
        let len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | h[2] as usize;
        let mut p = vec![0u8; len];
        if s.read_exact(&mut p).is_err() {
            return;
        }
        match h[3] {
            1 => {
                path = dec
                    .decode(&p)
                    .unwrap()
                    .into_iter()
                    .find(|(n, _)| n == ":path")
                    .unwrap()
                    .1
            }
            0 => data.extend_from_slice(&p),
            _ => {}
        }
        if h[3] == 0 && h[4] & 1 != 0 {
            break;
        }
    }
    let body = data.get(5..).unwrap_or(&[]).to_vec();
    calls.lock().unwrap().push((path.clone(), body.clone()));
    let r = if path == "/csi.v1.Identity/GetPluginInfo" {
        Ok(pb::W::new().str(1, name).str(2, "1.0").0)
    } else {
        answer(&path, &body)
    };
    // 回答的头部用带动态表的 HPACK（和 Go 的 grpc 服务端一样）
    let mut enc = ak_kv::hpack::Encoder::new();
    let mut out = Vec::new();
    frame(&mut out, 4, 0, 0, &[]);
    let mut hb = Vec::new();
    enc.encode(
        &[
            (":status", "200", true),
            ("content-type", "application/grpc", true),
        ],
        &mut hb,
    );
    frame(&mut out, 1, 4, 1, &hb);
    let mut tb = Vec::new();
    match r {
        Ok(m) => {
            let mut d = vec![0];
            d.extend_from_slice(&(m.len() as u32).to_be_bytes());
            d.extend_from_slice(&m);
            frame(&mut out, 0, 0, 1, &d);
            enc.encode(&[("grpc-status", "0", true)], &mut tb);
        }
        Err((code, msg)) => {
            let c = code.to_string();
            enc.encode(
                &[("grpc-status", &c, true), ("grpc-message", &msg, false)],
                &mut tb,
            );
        }
    }
    frame(&mut out, 1, 5, 1, &tb);
    let _ = s.write_all(&out);
}

/// 假驱动：回答由 `answer(方法, 请求)` 给出（Err 是 gRPC 的状态码和消息）
fn fake_driver(
    name: &'static str,
    answer: impl Fn(&str, &[u8]) -> Result<Vec<u8>, (u32, String)> + Send + Sync + 'static,
) -> (String, Calls) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let c2 = calls.clone();
    let answer: Arc<Answer> = Arc::new(answer);
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let (calls, answer) = (c2.clone(), answer.clone());
            std::thread::spawn(move || serve_one(s, name, &calls, &*answer));
        }
    });
    (addr, calls)
}

/// Controller 能建卷、快照、扩容（没有 attach）
fn caps_answer(path: &str) -> Option<Vec<u8>> {
    let rpc = |types: &[u64]| {
        let mut w = pb::W::new();
        for t in types {
            w = w.msg(1, pb::W::new().msg(1, pb::W::new().int(1, *t)));
        }
        w.0
    };
    match path {
        "/csi.v1.Identity/GetPluginCapabilities" => Some(
            pb::W::new()
                .msg(1, pb::W::new().msg(1, pb::W::new().int(1, 1)))
                .0,
        ),
        "/csi.v1.Controller/ControllerGetCapabilities" => Some(rpc(&[1, 5, 9])),
        _ => None,
    }
}

fn call(st: &Shared, method: &str, path: &str, body: &str) -> Resp {
    let r = Req {
        method: method.into(),
        path: path.into(),
        body: body.into(),
        raw: body.as_bytes().to_vec(),
        ctype: if method == "PATCH" {
            "application/merge-patch+json".into()
        } else {
            "application/json".into()
        },
        ..Req::default()
    };
    crate::api::route(&r, st)
}

fn steps(st: &Shared, n: usize) {
    for _ in 0..n {
        step(st);
    }
}

fn events(st: &Shared, reason: &str) -> Vec<String> {
    st.lock()
        .unwrap()
        .events
        .iter()
        .filter(|e| e.point == reason)
        .map(|e| e.text.clone())
        .collect()
}

fn key(n: &str) -> (String, String) {
    ("default".to_string(), n.to_string())
}

#[test]
fn provision_expand_snapshot_restore_and_delete() {
    const NAME: &str = "unit.csi.example.com";
    let (addr, calls) = fake_driver(NAME, |path, body| {
        if let Some(c) = caps_answer(path) {
            return Ok(c);
        }
        let m = pb::M::parse(body).map_err(|e| (3, e.to_string()))?;
        match path {
            "/csi.v1.Controller/CreateVolume" => {
                let bytes = m.msg(2).map(|c| c.int(1)).unwrap_or(0);
                let from = m
                    .msg(6)
                    .and_then(|s| s.msg(1))
                    .map(|s| s.str(1))
                    .unwrap_or_default();
                Ok(pb::W::new()
                    .msg(
                        1,
                        pb::W::new()
                            .int(1, bytes)
                            .str(2, &format!("h-{}", m.str(1)))
                            .map(3, &[("from".into(), from)]),
                    )
                    .0)
            }
            "/csi.v1.Controller/ControllerExpandVolume" => {
                Ok(pb::W::new().int(1, m.msg(2).unwrap().int(1)).0)
            }
            "/csi.v1.Controller/CreateSnapshot" => Ok(pb::W::new()
                .msg(
                    1,
                    pb::W::new()
                        .int(1, 5 << 20)
                        .str(2, &format!("s-{}", m.str(2)))
                        .str(3, &m.str(1))
                        .msg(4, pb::W::new().int(1, 1_700_000_000))
                        .bool(5, true),
                )
                .0),
            "/csi.v1.Controller/DeleteVolume" | "/csi.v1.Controller/DeleteSnapshot" => {
                Ok(Vec::new())
            }
            p => Err((12, format!("{p} not implemented"))),
        }
    });
    add_flag_driver(&format!("{NAME}=tcp://{addr}")).unwrap();
    let st = crate::new_state();
    for (p, b) in [
        ("/apis/storage.k8s.io/v1/storageclasses", format!(r#"{{"metadata":{{"name":"unit"}},"provisioner":"{NAME}","reclaimPolicy":"Delete","parameters":{{"kind":"x","csi.storage.k8s.io/fstype":"xfs"}}}}"#)),
        ("/api/v1/namespaces/default/persistentvolumeclaims", r#"{"metadata":{"name":"c1"},"spec":{"storageClassName":"unit","accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"4Gi"}}}}"#.into()),
        ("/apis/snapshot.storage.k8s.io/v1/volumesnapshotclasses", format!(r#"{{"metadata":{{"name":"vsc","annotations":{{"snapshot.storage.kubernetes.io/is-default-class":"true"}}}},"driver":"{NAME}","deletionPolicy":"Delete"}}"#)),
    ] {
        let r = call(&st, "POST", p, &b);
        assert_eq!(r.code, 201, "{p}: {}", r.body);
    }
    steps(&st, 2);
    let (pv, handle) = {
        let s = st.lock().unwrap();
        let c = &s.pvcs[&key("c1")];
        let pv = c.volume.clone().expect("bound");
        assert_eq!(pv, format!("pvc-{}", c.meta.uid));
        let p = &s.pvs[&pv];
        assert_eq!(p.capacity, 4 << 30);
        let src = p.csi.clone().unwrap();
        assert_eq!((src.driver.as_str(), src.fs_type.as_str()), (NAME, "xfs"));
        (pv.clone(), src.handle)
    };
    assert_eq!(handle, format!("h-{pv}"));
    // CreateVolume 的参数里没有 csi.storage.k8s.io/ 开头的
    let create = calls
        .lock()
        .unwrap()
        .iter()
        .find(|(p, _)| p.ends_with("/CreateVolume"))
        .cloned()
        .unwrap();
    let m = pb::M::parse(&create.1).unwrap();
    assert_eq!(m.map(4), vec![("kind".to_string(), "x".to_string())]);
    assert!(!events(&st, "ProvisioningSucceeded").is_empty());
    // 扩容：PVC 改大，PV 等 ControllerExpandVolume 以后才变大
    let r = call(
        &st,
        "PATCH",
        "/api/v1/namespaces/default/persistentvolumeclaims/c1",
        r#"{"spec":{"resources":{"requests":{"storage":"6Gi"}}}}"#,
    );
    assert_eq!(r.code, 200, "{}", r.body);
    assert_eq!(st.lock().unwrap().pvs[&pv].capacity, 4 << 30);
    steps(&st, 1);
    assert_eq!(st.lock().unwrap().pvs[&pv].capacity, 6 << 30);
    // 快照，然后从快照恢复
    let r = call(
        &st,
        "POST",
        "/apis/snapshot.storage.k8s.io/v1/namespaces/default/volumesnapshots",
        r#"{"metadata":{"name":"s1"},"spec":{"source":{"persistentVolumeClaimName":"c1"}}}"#,
    );
    assert_eq!(r.code, 201, "{}", r.body);
    steps(&st, 2);
    let vs = custom_get(&st.lock().unwrap(), SNAPSHOT_RES, "default", "s1").unwrap();
    assert_eq!(
        vs.obj.at(&["status", "readyToUse"]),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        vs.obj.at(&["status", "restoreSize"]).and_then(Json::str),
        Some("5Mi")
    );
    assert_eq!(
        vs.obj
            .at(&["spec", "volumeSnapshotClassName"])
            .and_then(Json::str),
        Some("vsc")
    );
    let content = vs
        .obj
        .at(&["status", "boundVolumeSnapshotContentName"])
        .and_then(Json::str)
        .unwrap()
        .to_string();
    let r = call(
        &st,
        "POST",
        "/api/v1/namespaces/default/persistentvolumeclaims",
        r#"{"metadata":{"name":"c2"},"spec":{"storageClassName":"unit","accessModes":["ReadWriteOnce"],"dataSource":{"apiGroup":"snapshot.storage.k8s.io","kind":"VolumeSnapshot","name":"s1"},"resources":{"requests":{"storage":"6Gi"}}}}"#,
    );
    assert_eq!(r.code, 201, "{}", r.body);
    steps(&st, 2);
    let pv2 = {
        let s = st.lock().unwrap();
        let v = s.pvcs[&key("c2")]
            .volume
            .clone()
            .expect("restored claim bound");
        let attrs = s.pvs[&v].csi.clone().unwrap().attrs;
        assert_eq!(
            attrs,
            vec![("from".to_string(), format!("s-snapshot-{}", vs.uid))]
        );
        v
    };
    // 删 PVC：PV 先 Released，DeleteVolume 以后才没
    let r = call(
        &st,
        "DELETE",
        "/api/v1/namespaces/default/persistentvolumeclaims/c1",
        "",
    );
    assert_eq!(r.code, 200, "{}", r.body);
    assert_eq!(st.lock().unwrap().pvs[&pv].phase, "Released");
    steps(&st, 1);
    assert!(!st.lock().unwrap().pvs.contains_key(&pv));
    assert!(st.lock().unwrap().pvs.contains_key(&pv2));
    // 删快照：DeleteSnapshot，VolumeSnapshotContent 跟着删
    let r = call(
        &st,
        "DELETE",
        "/apis/snapshot.storage.k8s.io/v1/namespaces/default/volumesnapshots/s1",
        "",
    );
    assert_eq!(r.code, 200, "{}", r.body);
    steps(&st, 1);
    assert!(custom_get(&st.lock().unwrap(), SNAP_CONTENT, "", &content).is_none());
    let deleted: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p.ends_with("/DeleteSnapshot") || p.ends_with("/DeleteVolume"))
        .map(|(p, b)| {
            format!(
                "{} {}",
                p.rsplit('/').next().unwrap(),
                pb::M::parse(b).unwrap().str(1)
            )
        })
        .collect();
    assert_eq!(
        deleted,
        vec![
            format!("DeleteVolume h-{pv}"),
            format!("DeleteSnapshot s-snapshot-{}", vs.uid)
        ]
    );
}

#[test]
fn driver_errors_become_warning_events_and_back_off() {
    const NAME: &str = "broken.csi.example.com";
    let (addr, calls) = fake_driver(NAME, |path, _| {
        if let Some(c) = caps_answer(path) {
            return Ok(c);
        }
        Err((8, "no space left (fake)".into()))
    });
    add_flag_driver(&format!("{NAME}=tcp://{addr}")).unwrap();
    let st = crate::new_state();
    let r = call(
        &st,
        "POST",
        "/apis/storage.k8s.io/v1/storageclasses",
        &format!(r#"{{"metadata":{{"name":"broken"}},"provisioner":"{NAME}"}}"#),
    );
    assert_eq!(r.code, 201, "{}", r.body);
    let r = call(
        &st,
        "POST",
        "/api/v1/namespaces/default/persistentvolumeclaims",
        r#"{"metadata":{"name":"c"},"spec":{"storageClassName":"broken","accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Gi"}}}}"#,
    );
    assert_eq!(r.code, 201, "{}", r.body);
    steps(&st, 3);
    let ev = events(&st, "ProvisioningFailed");
    // 退避：连着三轮只调了一次 CreateVolume
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert!(
        ev[0].contains("rpc error: code = ResourceExhausted desc = no space left (fake)"),
        "{ev:?}"
    );
    let creates = |c: &Calls| {
        c.lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with("/CreateVolume"))
            .count()
    };
    assert_eq!(creates(&calls), 1);
    assert!(WARNING_REASONS.contains(&"ProvisioningFailed"));
    assert!(st.lock().unwrap().pvcs[&key("c")].volume.is_none());
    // 驱动报的名字不对：不调 CreateVolume，记一个错误
    let (addr2, calls2) = fake_driver("someone-else.example.com", |path, _| {
        caps_answer(path).ok_or((12, "x".into()))
    });
    add_flag_driver(&format!("impostor.csi.example.com=tcp://{addr2}")).unwrap();
    call(
        &st,
        "POST",
        "/apis/storage.k8s.io/v1/storageclasses",
        r#"{"metadata":{"name":"imp"},"provisioner":"impostor.csi.example.com"}"#,
    );
    call(
        &st,
        "POST",
        "/api/v1/namespaces/default/persistentvolumeclaims",
        r#"{"metadata":{"name":"i"},"spec":{"storageClassName":"imp","accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Gi"}}}}"#,
    );
    steps(&st, 1);
    assert!(events(&st, "ProvisioningFailed")
        .iter()
        .any(|m| m.contains("reports name \"someone-else.example.com\"")));
    assert_eq!(creates(&calls2), 0);
}
