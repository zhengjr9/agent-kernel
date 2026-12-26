//! 覆盖网络（overlay）的加密和认证：宿主机之间的 VXLAN 包用预共享的集群密钥封成 AEAD 包。
//!
//! 所有宿主机的交换机读同一个密钥文件（`akd --pod-net-key FILE` / `ak-podnet --key FILE`，或者环境变量
//! `AK_PODNET_KEY_FILE` / `AK_PODNET_KEY`）。文件里每个非空、不以 `#` 开头的行是一个密钥（至少 32 个字节，
//! 建议 `openssl rand -base64 32`），最多两行：**第一行是发送用的当前密钥**，第二行（可选）只用来接收，
//! 换密钥时用。真正的 AEAD 密钥和密钥编号都用 HKDF-SHA256 从这一行派生出来。
//!
//! 线上格式（UDP 载荷，大端序）：
//!
//! ```text
//!  0      1        4          8                    16        20              末尾 16 字节
//! +------+--------+----------+--------------------+---------+---------------+------------+
//! | 0xA1 | 0 0 0  | 密钥编号 | 发送方纪元（8 字节）| 计数器  | 密文          | Poly1305   |
//! | 类型 | 保留   | (4 字节) | 秒(4)+随机数(4)    | (4 字节)| =VXLAN头+帧   | 标签       |
//! +------+--------+----------+--------------------+---------+---------------+------------+
//!                             \______________ 96 位 nonce ______________/
//! ```
//!
//! - 算法是 ChaCha20-Poly1305（ring），前 20 字节是附加数据（AAD），一起认证；比明文的 VXLAN 包多 36 字节；
//! - nonce = 发送方纪元 + 每包加一的 32 位计数器。纪元在交换机启动时取（当时的 Unix 秒数 + 32 位随机数），
//!   计数器用完时换一个新纪元（秒数至少加一），所以同一个密钥下 nonce 不会重复（除非两台机器在同一秒启动且
//!   32 位随机数也一样）；
//! - 接收方先认证再查重放：每台对等宿主机记“当前纪元”和“上一个纪元”，每个纪元一个 2048 包的滑动窗口；
//!   比当前纪元早（秒数更小）的纪元当作重放丢掉，秒数不小于当前纪元的新纪元表示对方重启或计数器用完，切过去；
//! - 类型字节 0xA1 没有 VXLAN 的 I 位（0x08），所以没配密钥的交换机会把加密包当成“不是 VXLAN”丢掉；
//!   配了密钥的交换机不收明文 VXLAN 包。
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305, NONCE_LEN};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// 加密包的类型字节。
pub const SEALED_TYPE: u8 = 0xA1;
/// 加密包的头（类型、保留、密钥编号、nonce）。
pub const HDR: usize = 20;
/// 认证标签的长度。
pub const TAG: usize = 16;
/// 加密比明文 VXLAN 包多出来的字节数。
pub const OVERHEAD: usize = HDR + TAG;
/// 一行密钥至少多长（字节）。
pub const MIN_KEY_LEN: usize = 32;
/// 滑动窗口的大小（包）。
pub const WINDOW: u64 = 2048;
const SALT: &[u8] = b"ak-podnet overlay v1";
const INFO_KEY: &[u8] = b"ak-podnet chacha20-poly1305 key";
const INFO_ID: &[u8] = b"ak-podnet key id";

struct Len(usize);
impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

/// 一个派生好的密钥。
pub struct Key {
    /// 密钥编号（HKDF 派生，不泄露密钥本身），写在每个包的头里
    pub id: [u8; 4],
    aead: LessSafeKey,
}

impl Key {
    /// 从密钥文件的一行派生。
    pub fn derive(secret: &[u8]) -> Key {
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, SALT).extract(secret);
        let okm = prk
            .expand(&[INFO_KEY], &CHACHA20_POLY1305)
            .expect("hkdf key length");
        let aead = LessSafeKey::new(UnboundKey::from(okm));
        let mut id = [0u8; 4];
        prk.expand(&[INFO_ID], Len(4))
            .expect("hkdf id length")
            .fill(&mut id)
            .expect("hkdf fill");
        Key { id, aead }
    }

    pub fn id_text(&self) -> String {
        self.id.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl std::fmt::Debug for Key {
    // 只打印编号，不打印密钥
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Key({})", self.id_text())
    }
}

/// 一组密钥：第一个用来发，全部都用来收。
#[derive(Debug)]
pub struct KeySet {
    pub keys: Vec<Key>,
}

impl KeySet {
    /// 解析密钥文件的内容：每个非空、不以 `#` 开头的行是一个密钥（去掉两头的空白），一到两行。
    pub fn parse(text: &str) -> Result<KeySet, String> {
        let mut keys: Vec<Key> = Vec::new();
        let mut seen: Vec<&str> = Vec::new();
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') || seen.contains(&line) {
                // 同一行写了两次只算一把
                continue;
            }
            seen.push(line);
            if line.len() < MIN_KEY_LEN {
                return Err(format!(
                    "pod network key too short ({} bytes, need at least {MIN_KEY_LEN}; \
                     make one with `openssl rand -base64 32`)",
                    line.len()
                ));
            }
            let k = Key::derive(line.as_bytes());
            if let Some(old) = keys.iter().find(|o| o.id == k.id) {
                // 不同的密钥撞了编号（概率 2^-32）：换一把
                return Err(format!(
                    "two pod network keys share key id {}; use another key",
                    old.id_text()
                ));
            }
            keys.push(k);
        }
        match keys.len() {
            0 => Err("no pod network key in the key file".into()),
            1 | 2 => Ok(KeySet { keys }),
            n => Err(format!(
                "{n} pod network keys; at most 2 (the current one first, then the next or previous one)"
            )),
        }
    }

    pub fn describe(&self) -> String {
        let mut s = format!("sending with key {}", self.keys[0].id_text());
        if let Some(k) = self.keys.get(1) {
            s.push_str(&format!(", also accepting key {}", k.id_text()));
        }
        s
    }
}

/// 密钥从哪来。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// 文件（每隔几秒重新读一次，内容变了就换上，换密钥不用重启）
    File(std::path::PathBuf),
    /// 直接给的内容（环境变量 `AK_PODNET_KEY`，不能热更新）
    Value(String),
}

impl KeySource {
    /// 命令行没写时看环境变量：`AK_PODNET_KEY_FILE` 优先，其次 `AK_PODNET_KEY`。
    pub fn from_env() -> Option<KeySource> {
        if let Some(f) = std::env::var_os("AK_PODNET_KEY_FILE").filter(|v| !v.is_empty()) {
            return Some(KeySource::File(f.into()));
        }
        std::env::var("AK_PODNET_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(KeySource::Value)
    }

    pub fn read(&self) -> Result<String, String> {
        match self {
            KeySource::File(p) => std::fs::read_to_string(p)
                .map_err(|e| format!("pod network key file {}: {e}", p.display())),
            KeySource::Value(v) => Ok(v.clone()),
        }
    }

    pub fn load(&self) -> Result<KeySet, String> {
        KeySet::parse(&self.read()?).map_err(|e| match self {
            KeySource::File(p) => format!("{}: {e}", p.display()),
            KeySource::Value(_) => format!("AK_PODNET_KEY: {e}"),
        })
    }
}

/// 加密相关的计数。
#[derive(Debug, Default)]
pub struct Counters {
    /// 封好发出去的包
    pub sealed: AtomicU64,
    /// 认证通过、收下的包
    pub opened: AtomicU64,
    /// 认证失败（密钥不对、被改过、密钥编号不认识、太短、配了密钥却收到明文包）
    pub dropped_auth: AtomicU64,
    /// 认证通过但是重放（窗口里见过、太旧、纪元比当前的早）
    pub dropped_replay: AtomicU64,
}

/// 发送方的纪元和计数器。
struct SendState {
    epoch: [u8; 8],
    counter: u64,
}

/// 交换机的加密状态：密钥（可以热更新）、发送计数器、计数。发送和接收两个线程共用。
pub struct Crypto {
    keys: RwLock<Arc<KeySet>>,
    send: Mutex<SendState>,
    rng: SystemRandom,
    pub counters: Counters,
}

fn now_secs() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

/// 纪元里的秒数。
fn epoch_secs(e: &[u8; 8]) -> u32 {
    u32::from_be_bytes([e[0], e[1], e[2], e[3]])
}

impl Crypto {
    pub fn new(keys: KeySet) -> Crypto {
        let rng = SystemRandom::new();
        let epoch = Self::fresh_epoch(&rng, now_secs());
        Crypto {
            keys: RwLock::new(Arc::new(keys)),
            send: Mutex::new(SendState { epoch, counter: 0 }),
            rng,
            counters: Counters::default(),
        }
    }

    fn fresh_epoch(rng: &SystemRandom, secs: u32) -> [u8; 8] {
        let mut e = [0u8; 8];
        e[..4].copy_from_slice(&secs.to_be_bytes());
        rng.fill(&mut e[4..]).expect("system random");
        e
    }

    /// 换上新的一组密钥（密钥文件变了）。
    pub fn set_keys(&self, keys: KeySet) {
        *self.keys.write().unwrap() = Arc::new(keys);
    }

    pub fn keys(&self) -> Arc<KeySet> {
        self.keys.read().unwrap().clone()
    }

    /// 取下一个 nonce（纪元 + 计数器），计数器用完就换纪元。
    fn next_nonce(&self) -> [u8; NONCE_LEN] {
        let mut s = self.send.lock().unwrap();
        if s.counter > u64::from(u32::MAX) {
            let secs = now_secs().max(epoch_secs(&s.epoch).saturating_add(1));
            s.epoch = Self::fresh_epoch(&self.rng, secs);
            s.counter = 0;
        }
        let mut n = [0u8; NONCE_LEN];
        n[..8].copy_from_slice(&s.epoch);
        n[8..].copy_from_slice(&(s.counter as u32).to_be_bytes());
        s.counter += 1;
        n
    }

    /// 测试用：把计数器拨到某个值。
    #[cfg(test)]
    fn set_counter(&self, c: u64) {
        self.send.lock().unwrap().counter = c;
    }

    /// 用当前密钥封一个 VXLAN 包。
    pub fn seal(&self, vxlan: &[u8]) -> Vec<u8> {
        let keys = self.keys();
        let key = &keys.keys[0];
        let nonce = self.next_nonce();
        let mut out = Vec::with_capacity(OVERHEAD + vxlan.len());
        out.extend_from_slice(&[SEALED_TYPE, 0, 0, 0]);
        out.extend_from_slice(&key.id);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(vxlan);
        let (hdr, body) = out.split_at_mut(HDR);
        let tag = key
            .aead
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&hdr[..]),
                body,
            )
            .expect("chacha20-poly1305 seal");
        out.extend_from_slice(tag.as_ref());
        self.counters.sealed.fetch_add(1, Ordering::Relaxed);
        out
    }
}

/// 收包时为什么丢掉。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drop {
    /// 不是配置过的对等宿主机（不解密，也不建窗口）
    NotPeer,
    /// 明文的 VXLAN 包（这台交换机要求加密）
    Plaintext,
    /// 认证失败：密钥不对、被改过、密钥编号不认识、格式不对
    Auth,
    /// 重放
    Replay,
}

impl Drop {
    pub fn text(self) -> &'static str {
        match self {
            Drop::NotPeer => "not a configured peer",
            Drop::Plaintext => {
                "plaintext VXLAN packet, but this switch requires encryption (--pod-net-key)"
            }
            Drop::Auth => "authentication failed (different key, unknown key id or tampered)",
            Drop::Replay => "replayed or too old",
        }
    }
}

/// 一个纪元的滑动窗口。
#[derive(Debug, Clone)]
struct Window {
    epoch: [u8; 8],
    /// 见过的最大计数器 + 1（0 表示还没收过）
    top: u64,
    bits: [u64; (WINDOW / 64) as usize],
}

impl Window {
    fn new(epoch: [u8; 8]) -> Window {
        Window {
            epoch,
            top: 0,
            bits: [0; (WINDOW / 64) as usize],
        }
    }

    fn bit(c: u64) -> (usize, u64) {
        let i = c % WINDOW;
        ((i / 64) as usize, 1u64 << (i % 64))
    }

    /// 计数器 c 能不能收（不改状态）。
    fn fresh(&self, c: u64) -> bool {
        if c >= self.top {
            return true;
        }
        if self.top - c > WINDOW {
            return false;
        }
        let (w, m) = Self::bit(c);
        self.bits[w] & m == 0
    }

    /// 记下计数器 c（调用前先 fresh 过）。
    fn mark(&mut self, c: u64) {
        if c >= self.top {
            // 窗口往前移：清掉 top..=c 之间（新进窗口）的位
            if c + 1 - self.top >= WINDOW {
                self.bits = [0; (WINDOW / 64) as usize];
            } else {
                for x in self.top..=c {
                    let (w, m) = Self::bit(x);
                    self.bits[w] &= !m;
                }
            }
            self.top = c + 1;
        }
        let (w, m) = Self::bit(c);
        self.bits[w] |= m;
    }
}

/// 一台对等宿主机的重放状态：当前纪元和上一个纪元。
#[derive(Debug, Clone)]
struct PeerState {
    cur: Window,
    prev: Option<Window>,
}

/// 接收方：认证、解密、查重放。只在收覆盖端口的那个线程里用。
pub struct Opener {
    peers: Vec<SocketAddr>,
    state: HashMap<SocketAddr, PeerState>,
}

impl Opener {
    pub fn new(peers: Vec<SocketAddr>) -> Opener {
        Opener {
            peers,
            state: HashMap::new(),
        }
    }

    /// 拆开一个加密包，返回里面的 VXLAN 包；丢掉时返回原因（并记到计数里）。
    pub fn open(&mut self, crypto: &Crypto, from: SocketAddr, pkt: &[u8]) -> Result<Vec<u8>, Drop> {
        let r = self.open_inner(crypto, from, pkt);
        match r {
            Ok(_) => &crypto.counters.opened,
            Err(Drop::Replay) => &crypto.counters.dropped_replay,
            Err(Drop::NotPeer) => return r,
            Err(_) => &crypto.counters.dropped_auth,
        }
        .fetch_add(1, Ordering::Relaxed);
        r
    }

    fn open_inner(
        &mut self,
        crypto: &Crypto,
        from: SocketAddr,
        pkt: &[u8],
    ) -> Result<Vec<u8>, Drop> {
        let Some(peer) = self
            .peers
            .iter()
            .copied()
            .find(|p| p.ip() == from.ip() && p.port() == from.port())
        else {
            return Err(Drop::NotPeer);
        };
        if pkt.first().is_some_and(|b| b & 0x08 != 0) {
            return Err(Drop::Plaintext);
        }
        if pkt.len() < OVERHEAD || pkt[0] != SEALED_TYPE || pkt[1..4] != [0, 0, 0] {
            return Err(Drop::Auth);
        }
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&pkt[8..HDR]);
        let mut epoch = [0u8; 8];
        epoch.copy_from_slice(&nonce[..8]);
        let counter = u64::from(u32::from_be_bytes([
            nonce[8], nonce[9], nonce[10], nonce[11],
        ]));
        // 先认证（没认证过的包不许动窗口）
        let keys = crypto.keys();
        let Some(key) = keys.keys.iter().find(|k| k.id[..] == pkt[4..8]) else {
            return Err(Drop::Auth);
        };
        let mut body = pkt[HDR..].to_vec();
        let n = key
            .aead
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&pkt[..HDR]),
                &mut body,
            )
            .map_err(|_| Drop::Auth)?
            .len();
        body.truncate(n);
        // 再查重放
        let st = self.state.entry(peer).or_insert_with(|| PeerState {
            cur: Window::new(epoch),
            prev: None,
        });
        if st.cur.epoch == epoch {
            if !st.cur.fresh(counter) {
                return Err(Drop::Replay);
            }
            st.cur.mark(counter);
        } else if let Some(prev) = st.prev.as_mut().filter(|p| p.epoch == epoch) {
            if !prev.fresh(counter) {
                return Err(Drop::Replay);
            }
            prev.mark(counter);
        } else if epoch_secs(&epoch) >= epoch_secs(&st.cur.epoch) {
            // 对方重启了，或者计数器用完换了纪元
            let mut w = Window::new(epoch);
            w.mark(counter);
            st.prev = Some(std::mem::replace(&mut st.cur, w));
        } else {
            return Err(Drop::Replay);
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K1: &str = "c2VjcmV0LWtleS1vbmUtZm9yLXRoZS1wb2QtbmV0d29yaw==";
    const K2: &str = "c2Vjb25kLWtleS1mb3Itcm90YXRpb24tb2YtdGhlLW5ldA==";

    fn crypto(text: &str) -> Crypto {
        Crypto::new(KeySet::parse(text).unwrap())
    }
    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }
    fn vxlan() -> Vec<u8> {
        let mut f = crate::overlay::encap(42, &[0xff; 6]);
        f.extend_from_slice(&[0x52, 0x54, 0, 0xa4, 0, 1, 0x08, 0x00]);
        f.extend_from_slice(b"hello pod network");
        f
    }

    #[test]
    fn seal_open_round_trip_and_no_plaintext_on_the_wire() {
        let (tx, rx) = (crypto(K1), crypto(K1));
        let from = a("10.0.0.1:4789");
        let mut op = Opener::new(vec![from]);
        let p = vxlan();
        let s = tx.seal(&p);
        assert_eq!(s.len(), p.len() + OVERHEAD);
        assert_eq!(s[0], SEALED_TYPE);
        assert_eq!(
            s[0] & 0x08,
            0,
            "sealed packets are not VXLAN to a switch without a key"
        );
        assert!(crate::overlay::decap(&s).is_none());
        assert!(!s.windows(5).any(|w| w == b"hello"), "payload visible");
        assert_eq!(op.open(&rx, from, &s), Ok(p.clone()));
        // 每个包的 nonce 都不一样
        let s2 = tx.seal(&p);
        assert_ne!(s[8..HDR], s2[8..HDR]);
        assert_ne!(s[HDR..], s2[HDR..]);
        assert_eq!(op.open(&rx, from, &s2), Ok(p));
        assert_eq!(rx.counters.opened.load(Ordering::Relaxed), 2);
        assert_eq!(tx.counters.sealed.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn tampered_wrong_key_plaintext_and_strangers_are_dropped() {
        let (tx, rx, other) = (crypto(K1), crypto(K1), crypto(K2));
        let from = a("10.0.0.1:4789");
        let mut op = Opener::new(vec![from]);
        let s = tx.seal(&vxlan());
        // 改密文、改标签、改头（AAD）里的任何一个字节都认证失败
        for i in [HDR, HDR + 9, s.len() - 1, 1, 9, 19] {
            let mut t = s.clone();
            t[i] ^= 0x40;
            assert_eq!(op.open(&rx, from, &t), Err(Drop::Auth), "byte {i}");
        }
        assert_eq!(op.open(&rx, from, &s[..s.len() - 1]), Err(Drop::Auth));
        assert_eq!(op.open(&rx, from, &s[..10]), Err(Drop::Auth));
        // 密钥不一样
        assert_eq!(op.open(&other, from, &s), Err(Drop::Auth));
        // 明文 VXLAN 包
        assert_eq!(op.open(&rx, from, &vxlan()), Err(Drop::Plaintext));
        // 不是对等宿主机：不解密
        assert_eq!(op.open(&rx, a("10.9.9.9:4789"), &s), Err(Drop::NotPeer));
        assert_eq!(rx.counters.dropped_auth.load(Ordering::Relaxed), 9);
        assert_eq!(other.counters.dropped_auth.load(Ordering::Relaxed), 1);
        // 失败的包没有动窗口：原包还能收
        assert!(op.open(&rx, from, &s).is_ok());
    }

    #[test]
    fn replays_and_old_packets_are_dropped_reordering_is_fine() {
        let (tx, rx) = (crypto(K1), crypto(K1));
        let from = a("10.0.0.1:4789");
        let mut op = Opener::new(vec![from]);
        let pkts: Vec<Vec<u8>> = (0..5).map(|_| tx.seal(&vxlan())).collect();
        // 乱序收
        for i in [2, 0, 4, 1] {
            assert!(op.open(&rx, from, &pkts[i]).is_ok(), "pkt {i}");
        }
        for i in [2, 0, 4, 1] {
            assert_eq!(op.open(&rx, from, &pkts[i]), Err(Drop::Replay), "pkt {i}");
        }
        assert!(op.open(&rx, from, &pkts[3]).is_ok());
        assert_eq!(rx.counters.dropped_replay.load(Ordering::Relaxed), 4);
        // 落在窗口外面的旧包
        let old = tx.seal(&vxlan());
        tx.set_counter(10 + WINDOW + 5);
        assert!(op.open(&rx, from, &tx.seal(&vxlan())).is_ok());
        assert_eq!(op.open(&rx, from, &old), Err(Drop::Replay));
        // 窗口边上的还收
        tx.set_counter(10 + WINDOW + 5 - (WINDOW - 1));
        assert!(op.open(&rx, from, &tx.seal(&vxlan())).is_ok());
    }

    #[test]
    fn sender_restart_and_counter_wrap_start_a_new_epoch() {
        let rx = crypto(K1);
        let from = a("10.0.0.1:4789");
        let mut op = Opener::new(vec![from]);
        let tx = crypto(K1);
        let before = tx.seal(&vxlan());
        assert!(op.open(&rx, from, &before).is_ok());
        // 计数器用完：换纪元，秒数至少加一，对端接着收；旧纪元的包还认（上一个纪元）
        let late = tx.seal(&vxlan());
        tx.set_counter(u64::from(u32::MAX) + 1);
        let wrapped = tx.seal(&vxlan());
        assert_ne!(wrapped[8..16], before[8..16]);
        assert!(
            epoch_secs(&wrapped[8..16].try_into().unwrap())
                > epoch_secs(&before[8..16].try_into().unwrap())
        );
        assert_eq!(wrapped[16..20], [0, 0, 0, 0]);
        assert!(op.open(&rx, from, &wrapped).is_ok());
        assert!(
            op.open(&rx, from, &late).is_ok(),
            "previous epoch still accepted"
        );
        assert_eq!(op.open(&rx, from, &late), Err(Drop::Replay));
        assert_eq!(op.open(&rx, from, &wrapped), Err(Drop::Replay));
        // 再换一次纪元以后，最早那个纪元的包（比当前纪元早）算重放
        tx.set_counter(u64::from(u32::MAX) + 1);
        assert!(op.open(&rx, from, &tx.seal(&vxlan())).is_ok());
        assert_eq!(op.open(&rx, from, &before), Err(Drop::Replay));
    }

    #[test]
    fn sender_restart_is_accepted_older_epochs_are_not() {
        let rx = crypto(K1);
        let from = a("10.0.0.1:4789");
        let mut op = Opener::new(vec![from]);
        let first = crypto(K1);
        let old = first.seal(&vxlan());
        assert!(op.open(&rx, from, &first.seal(&vxlan())).is_ok());
        // 发送方重启（新的 Crypto，同一秒或更晚启动）：新纪元直接收
        let restarted = crypto(K1);
        assert!(op.open(&rx, from, &restarted.seal(&vxlan())).is_ok());
        assert!(op.open(&rx, from, &restarted.seal(&vxlan())).is_ok());
        // 重启前的包还在“上一个纪元”的窗口里，没见过的照收，见过的算重放
        assert!(op.open(&rx, from, &old).is_ok());
        assert_eq!(op.open(&rx, from, &old), Err(Drop::Replay));
        // 一个比当前纪元早的纪元（录下来的旧流量）：重放
        let mut stale = Crypto::new(KeySet::parse(K1).unwrap());
        stale.send = Mutex::new(SendState {
            epoch: Crypto::fresh_epoch(&stale.rng, now_secs() - 100),
            counter: 0,
        });
        assert_eq!(op.open(&rx, from, &stale.seal(&vxlan())), Err(Drop::Replay));
        // 每台对等宿主机各有各的窗口
        let other = a("10.0.0.2:4789");
        let mut op2 = Opener::new(vec![from, other]);
        let p = first.seal(&vxlan());
        assert!(op2.open(&rx, from, &p).is_ok());
        assert!(op2.open(&rx, other, &p).is_ok());
    }

    #[test]
    fn rotation_accepts_two_keys_and_sends_with_the_first() {
        let from = a("10.0.0.1:4789");
        let old_only = crypto(K1);
        let both_old_first = crypto(&format!("{K1}\n{K2}\n"));
        let both_new_first = crypto(&format!("# rotated\n{K2}\n\n{K1}\n"));
        let new_only = crypto(K2);
        let p = vxlan();
        // 第一步：大家都收两把，还用旧的发
        let mut op = Opener::new(vec![from]);
        assert!(op.open(&both_old_first, from, &old_only.seal(&p)).is_ok());
        assert_eq!(both_old_first.seal(&p)[4..8], old_only.keys().keys[0].id);
        // 第二步：有的已经用新的发了，还没换的也收得到（它们收两把）
        let mut op = Opener::new(vec![from]);
        assert!(op
            .open(&both_old_first, from, &both_new_first.seal(&p))
            .is_ok());
        let mut op = Opener::new(vec![from]);
        assert!(op
            .open(&both_new_first, from, &both_old_first.seal(&p))
            .is_ok());
        // 第三步：只留新的；旧密钥封的包认证失败
        let mut op = Opener::new(vec![from]);
        assert!(op.open(&new_only, from, &both_new_first.seal(&p)).is_ok());
        assert_eq!(
            op.open(&new_only, from, &old_only.seal(&p)),
            Err(Drop::Auth)
        );
        // 热更新：换上新的一组
        old_only.set_keys(KeySet::parse(K2).unwrap());
        assert!(op.open(&new_only, from, &old_only.seal(&p)).is_ok());
    }

    #[test]
    fn key_files_are_checked() {
        assert!(KeySet::parse("").is_err());
        assert!(KeySet::parse("# nothing\n\n").is_err());
        assert!(KeySet::parse("short").unwrap_err().contains("too short"));
        assert!(KeySet::parse(&format!("{K1}\n{K2}\n{K1}x")).is_err());
        // 两头的空白和行尾的换行不算（不同机器上的文件差一个换行也是同一把密钥）
        let a = KeySet::parse(&format!("  {K1}\r\n")).unwrap();
        let b = KeySet::parse(K1).unwrap();
        assert_eq!(a.keys[0].id, b.keys[0].id);
        assert_eq!(a.keys.len(), 1);
        assert_eq!(KeySet::parse(&format!("{K1}\n{K1}")).unwrap().keys.len(), 1);
        assert_ne!(Key::derive(K1.as_bytes()).id, Key::derive(K2.as_bytes()).id);
        assert!(KeySet::parse(&format!("{K1}\n{K2}"))
            .unwrap()
            .describe()
            .contains("also accepting"));
    }

    /// 粗测封包 / 拆包的速度：`cargo test --release -p ak-controller overlay_crypto::tests::throughput -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn throughput() {
        let (tx, rx) = (crypto(K1), crypto(K1));
        let from = a("10.0.0.1:4789");
        let mut op = Opener::new(vec![from]);
        let frame = vec![0x5a; 1514 + 8];
        let n = 200_000;
        let t = std::time::Instant::now();
        let mut total = 0;
        for _ in 0..n {
            let s = tx.seal(&frame);
            total += op.open(&rx, from, &s).unwrap().len();
        }
        let dt = t.elapsed().as_secs_f64();
        println!(
            "seal+open {n} x {} B: {:.2} s, {:.0} packets/s, {:.0} MB/s, {:.2} us per packet",
            frame.len(),
            dt,
            n as f64 / dt,
            total as f64 / dt / 1e6,
            dt * 1e6 / n as f64
        );
    }
}
