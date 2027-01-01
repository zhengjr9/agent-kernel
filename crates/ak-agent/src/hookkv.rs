//! Hook 的 kv（`kv!` `kv@` `kv-` `kvs`）：还是节点上的一张表（Hook 在拦截路径上同步执行，读写不等网络），
//! 但每次改动都顺手告诉控制面（`HKV op=set|del`，不等回答），控制面按节点存（持久化、随高可用复制）：
//!
//! - **持久化**：节点重启以后内存里的表是空的，注册时控制面把存着的那份发回来（`HKV op=put load=1`），
//!   Hook 接着用上次的计数、状态。控制面重启（节点没重启）时节点手里的表是最新的：注册时节点把整张表
//!   交给控制面（`HKV op=replace` 再一个个 `set`），控制面发回来的那份旧的不用。
//! - **共享**：`cluster/` 开头的键在所有节点之间共享（最终一致）：写的节点照常先改自己的表，控制面
//!   记下以后转给别的在线节点（`HKV op=put`），几个节点同时写同一个键时按控制面收到的先后，后到的赢。
//!   节点注册时拿到全集群的那份。
//!
//! 限制：每个节点最多 [`MAX_KEYS`] 个键、[`MAX_BYTES`] 字节（共享的键也算在里面）；控制面不在的时候的改动
//! 只在节点上（节点那时重启就丢了；共享的键那时不转给别的节点，控制面回来以后节点交上去的是本地的键）；
//! 节点的表被 Hook 删空了以后再连上控制面时，按“节点重启过”处理，控制面存的那份会回来。
use super::*;

/// 在节点之间共享的键的前缀
pub const CLUSTER_PREFIX: &str = "cluster/";
/// 每个节点最多几个键、多少字节（键和值的长度加起来）
pub const MAX_KEYS: usize = 1024;
pub const MAX_BYTES: usize = 1 << 20;

fn bytes(kv: &BTreeMap<String, String>) -> usize {
    kv.iter().map(|(k, v)| k.len() + v.len()).sum()
}

/// Hook 的 `kv!`：先检查配额，改本地的表，再告诉控制面
pub(crate) fn set(
    kv: &mut BTreeMap<String, String>,
    link: &mut dyn Link,
    k: String,
    v: String,
) -> Result<(), String> {
    let old = kv.get(&k).map(|o| k.len() + o.len());
    if old.is_none() && kv.len() >= MAX_KEYS {
        return Err(format!("hook memory full ({MAX_KEYS} keys)"));
    }
    if bytes(kv) - old.unwrap_or(0) + k.len() + v.len() > MAX_BYTES {
        return Err(format!("hook memory full ({MAX_BYTES} bytes)"));
    }
    link.write_str(
        &Line::new("HKV")
            .kv("op", "set")
            .text("key", &k)
            .text("val", &v)
            .finish(),
    );
    kv.insert(k, v);
    Ok(())
}

/// Hook 的 `kv-`
pub(crate) fn del(kv: &mut BTreeMap<String, String>, link: &mut dyn Link, k: &str) {
    if kv.remove(k).is_some() {
        link.write_str(&Line::new("HKV").kv("op", "del").text("key", k).finish());
    }
}

impl Agent {
    /// 注册成功（WELCOME）：节点手里有表（控制面重启、切换过）时交上去，自己的为准；
    /// 空的（节点刚开机）时等控制面发回来
    pub(crate) fn hkv_welcome(&mut self, link: &mut dyn Link) {
        let local: Vec<(&String, &String)> = self
            .kv
            .iter()
            .filter(|(k, _)| !k.starts_with(CLUSTER_PREFIX))
            .collect();
        self.hkv_own = !local.is_empty();
        if !self.hkv_own {
            return;
        }
        link.write_str(&Line::new("HKV").kv("op", "replace").finish());
        for (k, v) in local {
            link.write_str(
                &Line::new("HKV")
                    .kv("op", "set")
                    .text("key", k)
                    .text("val", v)
                    .finish(),
            );
        }
    }

    /// 控制面发来的 `HKV op=put|del`：恢复的（`load=1`）和别的节点写的共享键
    pub(crate) fn hkv_apply(&mut self, m: &Msg) {
        let Some(k) = m.get_text("key") else { return };
        let shared = k.starts_with(CLUSTER_PREFIX);
        // 节点自己的键：恢复的（load=1）只在节点手里没有表时用（有表时以节点为准，控制面的是旧份）；
        // API 删的（force=1）照做
        let force = m.get("force") == Some("1");
        let load = m.get("load") == Some("1");
        if !shared && !force && (self.hkv_own || !load) {
            return;
        }
        match m.get("op") {
            Some("put") => {
                let v = m.get_text("val").unwrap_or_default();
                let old = self.kv.get(&k).map(|o| k.len() + o.len()).unwrap_or(0);
                let room = self.kv.contains_key(&k) || self.kv.len() < MAX_KEYS;
                if room && bytes(&self.kv) - old + k.len() + v.len() <= MAX_BYTES {
                    self.kv.insert(k, v);
                }
            }
            Some("del") => {
                self.kv.remove(&k);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Out(String);
    impl Link for Out {
        fn read_byte(&mut self) -> Option<u8> {
            None
        }
        fn write_str(&mut self, s: &str) {
            self.0.push_str(s);
        }
    }

    #[test]
    fn changes_go_to_the_control_plane_and_limits_hold() {
        let (mut kv, mut o) = (BTreeMap::new(), Out::default());
        set(&mut kv, &mut o, "n".into(), "1".into()).unwrap();
        del(&mut kv, &mut o, "n");
        del(&mut kv, &mut o, "n");
        let lines: Vec<Msg> = o.0.lines().filter_map(Msg::parse).collect();
        assert_eq!(
            lines.len(),
            2,
            "a second delete of a missing key sends nothing"
        );
        assert_eq!(
            (lines[0].get("op"), lines[0].get_text("val").as_deref()),
            (Some("set"), Some("1"))
        );
        assert_eq!(lines[1].get("op"), Some("del"));
        let big = "x".repeat(MAX_BYTES);
        assert!(set(&mut kv, &mut o, "k".into(), big)
            .unwrap_err()
            .contains("bytes"));
        for i in 0..MAX_KEYS {
            set(&mut kv, &mut o, format!("{i}"), String::new()).unwrap();
        }
        assert!(set(&mut kv, &mut o, "one more".into(), String::new())
            .unwrap_err()
            .contains("keys"));
    }
}
